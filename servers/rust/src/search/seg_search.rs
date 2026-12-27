//! Memtable-to-segment flushing and disk-backed segment search/aggregation execution.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::io;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::jsonv::to_f64;
use crate::mapping::fields::value_scalar_string;
use crate::mapping::{mapping_field_def, resolve_alias_field};
use crate::model::segments::{
    bit_is_set, write_segment, FieldTokensInput, Segment, SegmentBuildInput,
};
use crate::model::Index;
use crate::search::analyzed::Side;
use crate::search::eval::{match_idf, QueryCtx};

static NULL: Value = Value::Null;

fn is_numeric_type(ft: &str) -> bool {
    matches!(
        ft,
        "long" | "integer" | "short" | "byte" | "unsigned_long" | "float" | "double" | "half_float" | "scaled_float" | "date"
    )
}

fn is_int_type(ft: &str) -> bool {
    matches!(ft, "long" | "integer" | "short" | "byte" | "unsigned_long" | "date")
}

/// Immutable snapshot of an unrefreshed memtable detached under `store.write()`
/// so segment building & disk I/O run completely outside the store write lock.
pub struct DetachedMemtable {
    pub idx_name: String,
    pub seg_dir: std::path::PathBuf,
    pub seg_id: u64,
    pub batch: Arc<crate::model::FlushingBatch>,
    pub ids: Vec<String>,
    pub sources: Vec<Vec<u8>>,
    pub doc_values: crate::model::inverted::TrackedMap<Map<String, Value>>,
    pub seq_nos: crate::model::tracked::SeqNos,
    pub versions: crate::model::shared::Shared<HashMap<String, i64>>,
    pub routing: crate::model::shared::Shared<HashMap<String, String>>,
    pub settings: crate::model::tracked::Tracked<Map<String, Value>>,
    pub num_fields: Vec<String>,
    pub kw_fields: Vec<String>,
    pub geo_fields: Vec<String>,
    pub text_analyzers: Vec<(String, String, Arc<crate::search::analyzed::FieldAnalyzer>)>,
}

fn seg_field_prop<'a>(mappings: &'a Value, field: &str) -> Option<&'a Map<String, Value>> {
    let mut props = mappings.get("properties")?.as_object()?;
    let parts: Vec<&str> = field.split('.').collect();
    let mut cur = None;
    for (i, part) in parts.iter().enumerate() {
        let next = props.get(*part)?.as_object()?;
        cur = Some(next);
        if i + 1 < parts.len() {
            if let Some(sub) = next.get("properties").and_then(Value::as_object) {
                props = sub;
            } else if let Some(sub) = next.get("fields").and_then(Value::as_object) {
                props = sub;
            } else {
                return None;
            }
        }
    }
    cur
}

fn seg_prop_bool(prop: &Map<String, Value>, key: &str, def: bool) -> bool {
    match prop.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) if s.eq_ignore_ascii_case("false") => false,
        Some(Value::String(s)) if s.eq_ignore_ascii_case("true") => true,
        _ => def,
    }
}

fn seg_skip_field(idx: &Index, field: &str, ft: &str) -> bool {
    let Some(prop) = seg_field_prop(&idx.mappings, field) else {
        return false;
    };
    if !seg_prop_bool(prop, "enabled", true) {
        return true;
    }
    let indexed = seg_prop_bool(prop, "index", true);
    if ft == "text" {
        return !indexed;
    }
    let doc_values = seg_prop_bool(prop, "doc_values", true);
    !indexed && !doc_values
}

/// Atomically detaches `idx`'s memtable when all memtable documents are unrefreshed
/// (`pending`), reserving `seg_id` and resetting `idx`'s maps in O(1) under `store.write()`.
pub fn detach_pending_memtable(idx: &mut Index, seg_root: &Path) -> Option<DetachedMemtable> {
    if idx.docs.is_empty()
        || idx.docs.len() != idx.pending.len()
        || idx.searcher.has_stale_documents()
        || !idx.flushing.is_empty()
    {
        return None;
    }
    let idx_dir = seg_root.join(&idx.uuid);
    if idx.segments.dir.is_none() {
        idx.segments.dir = Some(idx_dir.clone());
        if idx.segments.next_seg_id == 0 {
            idx.segments.next_seg_id = 1;
        }
    }
    let mut seen: hashbrown::HashSet<&str> = hashbrown::HashSet::with_capacity(idx.docs.len());
    let mut ids: Vec<String> = Vec::with_capacity(idx.docs.len());
    for id in idx.order.iter() {
        if idx.docs.contains_key(id) && seen.insert(id.as_str()) {
            ids.push(id.clone());
        }
    }
    for id in idx.docs.keys() {
        if seen.insert(id.as_str()) {
            ids.push(id.clone());
        }
    }
    if ids.is_empty() {
        return None;
    }
    drop(seen);

    let mut sources = Vec::with_capacity(ids.len());
    for id in &ids {
        if let Some(raw) = idx.raw_sources.get(id) {
            sources.push(raw.to_vec());
        } else if let Some(doc) = idx.docs.get(id) {
            sources.push(serde_json::to_vec(doc).unwrap_or_else(|_| b"{}".to_vec()));
        } else {
            sources.push(b"{}".to_vec());
        }
    }

    idx.ensure_field_types();
    let mut text_fields: Vec<String> = Vec::new();
    let mut kw_fields: Vec<String> = Vec::new();
    let mut num_fields: Vec<String> = Vec::new();
    let mut geo_fields: Vec<String> = Vec::new();
    for (field, ft) in idx.field_types.iter() {
        if seg_skip_field(idx, field, ft) {
            continue;
        }
        match ft.as_str() {
            "text" => text_fields.push(field.clone()),
            "keyword" => kw_fields.push(field.clone()),
            "geo_point" => geo_fields.push(field.clone()),
            t if is_numeric_type(t) => num_fields.push(field.clone()),
            _ => {}
        }
    }
    text_fields.sort();
    kw_fields.sort();
    num_fields.sort();
    geo_fields.sort();

    let ctx = QueryCtx::new(idx, "", &NULL);
    let text_analyzers: Vec<(String, String, Arc<crate::search::analyzed::FieldAnalyzer>)> = text_fields
        .iter()
        .map(|f| (f.clone(), resolve_alias_field(idx, f), ctx.field_analyzer(f, None, Side::Index)))
        .collect();

    let seg_id = idx.segments.next_seg_id.max(1);
    idx.segments.next_seg_id = seg_id + 1;
    let seg_dir = idx.segments.dir.clone().unwrap();

    let doc_values = std::mem::take(&mut idx.doc_values);
    let seq_nos = std::mem::take(&mut idx.seq_nos);
    let versions = std::mem::take(&mut idx.versions);
    let routing = std::mem::take(&mut idx.routing);
    let settings = idx.settings.clone();

    let mut id_index = HashMap::with_capacity(ids.len());
    for (pos, id) in ids.iter().enumerate() {
        id_index.insert(id.clone(), pos);
    }
    let mut seq_map = HashMap::with_capacity(ids.len());
    for id in &ids {
        if let Some(&s) = seq_nos.get(id) {
            seq_map.insert(id.clone(), s);
        }
    }
    let batch = Arc::new(crate::model::FlushingBatch {
        seg_id,
        ids: ids.clone(),
        id_index,
        sources: sources.clone(),
        versions: (*versions).clone(),
        seq_nos: seq_map,
        routing: (*routing).clone(),
        killed: std::sync::RwLock::new(std::collections::HashSet::new()),
    });
    idx.flushing.push(batch.clone());

    idx.docs = Default::default();
    idx.order = Vec::new().into();
    idx.raw_sources = HashMap::new().into();
    idx.doc_ignored = HashMap::new().into();
    idx.pending = Default::default();
    idx.inverted = Default::default();
    idx.memtable_bytes = 0;

    Some(DetachedMemtable {
        idx_name: idx.name.clone(),
        seg_dir,
        seg_id,
        batch,
        ids,
        sources,
        doc_values,
        seq_nos,
        versions,
        routing,
        settings,
        num_fields,
        kw_fields,
        geo_fields,
        text_analyzers,
    })
}

impl DetachedMemtable {
    /// Builds columns & inverted postings and writes the immutable segment to disk.
    /// Runs completely outside the store write lock!
    pub fn write(self) -> io::Result<(Vec<String>, Arc<Segment>)> {
        let n = self.ids.len();
        let mut seq_nos = Vec::with_capacity(n);
        let mut versions = Vec::new();
        let mut routing = Vec::new();
        let mut num_cols_vec: Vec<Vec<f64>> = self.num_fields.iter().map(|_| vec![f64::NAN; n]).collect();
        let mut kw_cols_vec: Vec<Vec<Vec<String>>> = self.kw_fields.iter().map(|_| vec![Vec::new(); n]).collect();
        let mut geo_cols_vec: Vec<Vec<(f64, f64)>> = self.geo_fields.iter().map(|_| vec![(f64::NAN, f64::NAN); n]).collect();
        let mut inv_kw: Vec<FieldTokensInput> = self
            .kw_fields
            .iter()
            .map(|_| FieldTokensInput {
                is_text: false,
                postings: hashbrown::HashMap::new(),
                lens: Vec::new(),
                docs_with: 0,
                sum_len: 0,
            })
            .collect();

        for (doc_i, id) in self.ids.iter().enumerate() {
            let doc_u32 = doc_i as u32;
            if let Some(dv) = self.doc_values.get(id) {
                for (fi, f) in self.num_fields.iter().enumerate() {
                    if let Some(raw) = dv.get(f) {
                        let vals = match raw {
                            Value::Array(a) => a.as_slice(),
                            other => std::slice::from_ref(other),
                        };
                        if vals.len() == 1 {
                            if let Some(v) = to_f64(&vals[0]) {
                                num_cols_vec[fi][doc_i] = v;
                            }
                        }
                    }
                }
                for (fi, f) in self.kw_fields.iter().enumerate() {
                    if let Some(raw) = dv.get(f) {
                        let vals = match raw {
                            Value::Array(a) => a.as_slice(),
                            other => std::slice::from_ref(other),
                        };
                        let mut doc_terms = Vec::with_capacity(vals.len());
                        let fin = &mut inv_kw[fi];
                        for v in vals {
                            if let Some(s) = value_scalar_string(v) {
                                // Lucene ByteBlockPool::MAX_TERM_LENGTH = 32766 bytes.
                                if s.len() > 32_766 {
                                    continue;
                                }
                                doc_terms.push(s.clone());
                                match fin.postings.get_mut(&s) {
                                    Some(list) => {
                                        if list.last().map_or(true, |&(d, _)| d != doc_u32) {
                                            list.push((doc_u32, 1));
                                        }
                                    }
                                    None => {
                                        fin.postings.insert(s, vec![(doc_u32, 1)]);
                                    }
                                }
                            }
                        }
                        if !doc_terms.is_empty() {
                            fin.docs_with += 1;
                        }
                        kw_cols_vec[fi][doc_i] = doc_terms;
                    }
                }
                for (fi, f) in self.geo_fields.iter().enumerate() {
                    if let Some(raw) = dv.get(f) {
                        let vals = match raw {
                            Value::Array(a) => a.as_slice(),
                            other => std::slice::from_ref(other),
                        };
                        if vals.len() == 1 {
                            if let Some((lat, lon)) = crate::mapping::geo::geo_point_of(&vals[0]) {
                                geo_cols_vec[fi][doc_i] = (lat, lon);
                            }
                        }
                    }
                }
            }
            seq_nos.push(self.seq_nos.get(id).copied().unwrap_or(0));
            let ver = self.versions.get(id).copied().unwrap_or(1);
            if ver != 1 {
                versions.push((doc_u32, ver));
            }
            if let Some(r) = self.routing.get(id) {
                if !r.is_empty() {
                    routing.push((doc_u32, r.clone()));
                }
            }
        }

        let mut inv_fields: HashMap<String, FieldTokensInput> =
            HashMap::with_capacity(self.text_analyzers.len() + self.kw_fields.len());
        for (f, fin) in self.kw_fields.iter().zip(inv_kw.into_iter()) {
            inv_fields.insert(format!("k\u{1}{}", f), fin);
        }
        {
            use rayon::prelude::*;
            let mut skel = Index::skeleton(&self.idx_name);
            skel.settings = self.settings.clone();
            let text_results: Vec<(String, FieldTokensInput)> = self
                .text_analyzers
                .par_iter()
                .map(|(f, path, analyzer)| {
                    let lctx = QueryCtx::new(&skel, "", &NULL);
                    let mut fin = FieldTokensInput {
                        is_text: true,
                        postings: hashbrown::HashMap::new(),
                        lens: vec![0u32; n],
                        docs_with: 0,
                        sum_len: 0,
                    };
                    for (doc_i, id) in self.ids.iter().enumerate() {
                        let doc_u32 = doc_i as u32;
                        let Some(dv) = self.doc_values.get(id) else { continue };
                        let Some(raw) = dv.get(path) else { continue };
                        let vals = match raw {
                            Value::Array(a) => a.as_slice(),
                            other => std::slice::from_ref(other),
                        };
                        let mut tokens = Vec::new();
                        for v in vals {
                            let s = match v {
                                Value::String(s) => std::borrow::Cow::Borrowed(s.as_str()),
                                other => std::borrow::Cow::Owned(value_scalar_string(other).unwrap_or_default()),
                            };
                            tokens.extend(lctx.terms_ref(analyzer, &s));
                        }
                        let len = tokens.len() as u32;
                        if len > 0 {
                            fin.lens[doc_i] = len;
                            fin.docs_with += 1;
                            fin.sum_len += len as u64;
                            for t in tokens {
                                match fin.postings.get_mut(&t) {
                                    Some(list) => match list.last_mut() {
                                        Some(last) if last.0 == doc_u32 => last.1 += 1,
                                        _ => list.push((doc_u32, 1)),
                                    },
                                    None => {
                                        fin.postings.insert(t, vec![(doc_u32, 1)]);
                                    }
                                }
                            }
                        }
                    }
                    (format!("t\u{1}{}", f), fin)
                })
                .collect();
            for (k, v) in text_results {
                inv_fields.insert(k, v);
            }
        }

        let num_cols: HashMap<String, Vec<f64>> = self.num_fields.into_iter().zip(num_cols_vec.into_iter()).collect();
        let kw_cols: HashMap<String, Vec<Vec<String>>> = self.kw_fields.into_iter().zip(kw_cols_vec.into_iter()).collect();
        let geo_cols: HashMap<String, Vec<(f64, f64)>> = self.geo_fields.into_iter().zip(geo_cols_vec.into_iter()).collect();

        let ids_copy = self.ids.clone();
        let seg = write_segment(
            &self.seg_dir,
            self.seg_id,
            0,
            SegmentBuildInput {
                ids: self.ids,
                sources: self.sources,
                seq_nos,
                versions,
                routing,
                num_cols,
                kw_cols,
                geo_cols,
                inv_fields,
            },
        )?;
        Ok((ids_copy, seg))
    }
}

/// Flushes the current in-memory documents of `idx` into an immutable disk segment,
/// freeing the memtable maps so anonymous RSS stays bounded.
pub fn flush_memtable(idx: &mut Index, seg_root: &Path) -> io::Result<bool> {
    if idx.docs.is_empty() || idx.searcher.has_stale_documents() {
        return Ok(false);
    }
    let idx_dir = seg_root.join(&idx.uuid);
    if idx.segments.dir.is_none() {
        idx.segments.dir = Some(idx_dir.clone());
        if idx.segments.next_seg_id == 0 {
            idx.segments.next_seg_id = 1;
        }
    }
    let visible = idx.pending.is_empty();

    // Collect live memtable document IDs in insertion order.
    let mut seen: hashbrown::HashSet<&str> = hashbrown::HashSet::with_capacity(idx.docs.len());
    let mut ids: Vec<String> = Vec::with_capacity(idx.docs.len());
    for id in idx.order.iter() {
        if idx.docs.contains_key(id) && seen.insert(id.as_str()) {
            ids.push(id.clone());
        }
    }
    for id in idx.docs.keys() {
        if seen.insert(id.as_str()) {
            ids.push(id.clone());
        }
    }
    if ids.is_empty() {
        return Ok(false);
    }
    drop(seen);

    let n = ids.len();
    let mut sources = Vec::with_capacity(n);
    let mut seq_nos = Vec::with_capacity(n);
    let mut versions = Vec::new();
    let mut routing = Vec::new();

    // Determine field types from mapping / field_types
    idx.ensure_field_types();
    let mut text_fields: Vec<String> = Vec::new();
    let mut kw_fields: Vec<String> = Vec::new();
    let mut num_fields: Vec<String> = Vec::new();
    let mut geo_fields: Vec<String> = Vec::new();
    for (field, ft) in idx.field_types.iter() {
        if seg_skip_field(idx, field, ft) {
            continue;
        }
        match ft.as_str() {
            "text" => text_fields.push(field.clone()),
            "keyword" => kw_fields.push(field.clone()),
            "geo_point" => geo_fields.push(field.clone()),
            t if is_numeric_type(t) => num_fields.push(field.clone()),
            _ => {}
        }
    }
    text_fields.sort();
    kw_fields.sort();
    num_fields.sort();
    geo_fields.sort();

    let mut num_cols_vec: Vec<Vec<f64>> = num_fields.iter().map(|_| vec![f64::NAN; n]).collect();
    let mut kw_cols_vec: Vec<Vec<Vec<String>>> = kw_fields.iter().map(|_| vec![Vec::new(); n]).collect();
    let mut geo_cols_vec: Vec<Vec<(f64, f64)>> = geo_fields.iter().map(|_| vec![(f64::NAN, f64::NAN); n]).collect();
    let mut inv_kw: Vec<FieldTokensInput> = kw_fields
        .iter()
        .map(|_| FieldTokensInput {
            is_text: false,
            postings: hashbrown::HashMap::new(),
            lens: Vec::new(),
            docs_with: 0,
            sum_len: 0,
        })
        .collect();

    // Resolve text analyzers once for the flush
    let ctx = QueryCtx::new(idx, "", &NULL);
    let text_analyzers: Vec<(String, String, Arc<crate::search::analyzed::FieldAnalyzer>)> = text_fields
        .iter()
        .map(|f| (f.clone(), resolve_alias_field(idx, f), ctx.field_analyzer(f, None, Side::Index)))
        .collect();

    for (doc_i, id) in ids.iter().enumerate() {
        let doc_u32 = doc_i as u32;
        if let Some(raw) = idx.raw_sources.get(id) {
            sources.push(raw.to_vec());
        } else if let Some(doc) = idx.docs.get(id) {
            sources.push(serde_json::to_vec(doc).unwrap_or_else(|_| b"{}".to_vec()));
        } else {
            sources.push(b"{}".to_vec());
        }
        if let Some(dv) = idx.doc_values.get(id) {
            // Numeric columns
            for (fi, f) in num_fields.iter().enumerate() {
                if let Some(raw) = dv.get(f) {
                    let vals = match raw {
                        Value::Array(a) => a.as_slice(),
                        other => std::slice::from_ref(other),
                    };
                    if vals.len() == 1 {
                        if let Some(v) = to_f64(&vals[0]) {
                            num_cols_vec[fi][doc_i] = v;
                        }
                    }
                }
            }
            // Keyword columns & inverted postings
            for (fi, f) in kw_fields.iter().enumerate() {
                if let Some(raw) = dv.get(f) {
                    let vals = match raw {
                        Value::Array(a) => a.as_slice(),
                        other => std::slice::from_ref(other),
                    };
                    let mut doc_terms = Vec::with_capacity(vals.len());
                    let fin = &mut inv_kw[fi];
                    for v in vals {
                        if let Some(s) = value_scalar_string(v) {
                            // Lucene ByteBlockPool::MAX_TERM_LENGTH = 32766 bytes.
                            if s.len() > 32_766 {
                                continue;
                            }
                            doc_terms.push(s.clone());
                            match fin.postings.get_mut(&s) {
                                Some(list) => {
                                    if list.last().map_or(true, |&(d, _)| d != doc_u32) {
                                        list.push((doc_u32, 1));
                                    }
                                }
                                None => {
                                    fin.postings.insert(s, vec![(doc_u32, 1)]);
                                }
                            }
                        }
                    }
                    if !doc_terms.is_empty() {
                        fin.docs_with += 1;
                    }
                    kw_cols_vec[fi][doc_i] = doc_terms;
                }
            }
            // Geo columns
            for (fi, f) in geo_fields.iter().enumerate() {
                if let Some(raw) = dv.get(f) {
                    let vals = match raw {
                        Value::Array(a) => a.as_slice(),
                        other => std::slice::from_ref(other),
                    };
                    if vals.len() == 1 {
                        if let Some((lat, lon)) = crate::mapping::geo::geo_point_of(&vals[0]) {
                            geo_cols_vec[fi][doc_i] = (lat, lon);
                        }
                    }
                }
            }
        }
        seq_nos.push(idx.seq_nos.get(id).copied().unwrap_or(0));
        let ver = idx.versions.get(id).copied().unwrap_or(1);
        if ver != 1 {
            versions.push((doc_u32, ver));
        }
        if let Some(r) = idx.routing.get(id) {
            if !r.is_empty() {
                routing.push((doc_u32, r.clone()));
            }
        }
    }

    // Build text inverted postings in parallel across text fields with rayon!
    let mut inv_fields: HashMap<String, FieldTokensInput> =
        HashMap::with_capacity(text_fields.len() + kw_fields.len());
    for (f, fin) in kw_fields.iter().zip(inv_kw.into_iter()) {
        inv_fields.insert(format!("k\u{1}{}", f), fin);
    }
    {
        use rayon::prelude::*;
        let text_results: Vec<(String, FieldTokensInput)> = text_analyzers
            .par_iter()
            .map(|(f, path, analyzer)| {
                let lctx = QueryCtx::new(idx, "", &NULL);
                let mut fin = FieldTokensInput {
                    is_text: true,
                    postings: hashbrown::HashMap::new(),
                    lens: vec![0u32; n],
                    docs_with: 0,
                    sum_len: 0,
                };
                for (doc_i, id) in ids.iter().enumerate() {
                    let doc_u32 = doc_i as u32;
                    let Some(dv) = idx.doc_values.get(id) else { continue };
                    let Some(raw) = dv.get(path) else { continue };
                    let vals = match raw {
                        Value::Array(a) => a.as_slice(),
                        other => std::slice::from_ref(other),
                    };
                    let mut tokens = Vec::new();
                    for v in vals {
                        let s = match v {
                            Value::String(s) => std::borrow::Cow::Borrowed(s.as_str()),
                            other => std::borrow::Cow::Owned(value_scalar_string(other).unwrap_or_default()),
                        };
                        tokens.extend(lctx.terms_ref(analyzer, &s));
                    }
                    let len = tokens.len() as u32;
                    if len > 0 {
                        fin.lens[doc_i] = len;
                        fin.docs_with += 1;
                        fin.sum_len += len as u64;
                        for t in tokens {
                            match fin.postings.get_mut(&t) {
                                Some(list) => match list.last_mut() {
                                    Some(last) if last.0 == doc_u32 => last.1 += 1,
                                    _ => list.push((doc_u32, 1)),
                                },
                                None => {
                                    fin.postings.insert(t, vec![(doc_u32, 1)]);
                                }
                            }
                        }
                    }
                }
                (format!("t\u{1}{}", f), fin)
            })
            .collect();
        for (k, v) in text_results {
            inv_fields.insert(k, v);
        }
    }

    let num_cols: HashMap<String, Vec<f64>> = num_fields.into_iter().zip(num_cols_vec.into_iter()).collect();
    let kw_cols: HashMap<String, Vec<Vec<String>>> = kw_fields.into_iter().zip(kw_cols_vec.into_iter()).collect();
    let geo_cols: HashMap<String, Vec<(f64, f64)>> = geo_fields.into_iter().zip(geo_cols_vec.into_iter()).collect();

    let seg_id = idx.segments.next_seg_id.max(1);
    idx.segments.next_seg_id = seg_id + 1;
    let seg_dir = idx.segments.dir.clone().unwrap();
    let ids_for_kill = ids.clone();
    let input = SegmentBuildInput {
        ids,
        sources,
        seq_nos,
        versions,
        routing,
        num_cols,
        kw_cols,
        geo_cols,
        inv_fields,
    };
    let seg = write_segment(&seg_dir, seg_id, 0, input)?;
    // Kill overwritten IDs in older segments only AFTER the new segment is durably on disk.
    idx.segments.kill_ids(&ids_for_kill);
    idx.segments.add_and_maybe_merge(seg, visible)?;

    // Release all memtable memory cleanly.
    idx.docs = Default::default();
    idx.doc_values = Default::default();
    idx.order = Vec::new().into();
    idx.versions = HashMap::new().into();
    idx.seq_nos = Default::default();
    idx.raw_sources = HashMap::new().into();
    idx.routing = HashMap::new().into();
    idx.doc_ignored = HashMap::new().into();
    idx.pending = Default::default();
    idx.inverted = Default::default();
    idx.memtable_bytes = 0;
    Ok(true)
}

// ------------------------------------------------------------------ Segment Search Executor

enum SegQuery {
    MatchAll,
    Term { field: String, value: String, is_text: bool },
    Terms { field: String, values: Vec<String>, is_text: bool },
    MatchText { field: String, tokens: Vec<String>, and_op: bool, boost: f64 },
    RangeNum { field: String, gte: Option<f64>, gt: Option<f64>, lte: Option<f64>, lt: Option<f64> },
    Bool { must: Vec<SegQuery>, filter: Vec<SegQuery>, should: Vec<SegQuery>, must_not: Vec<SegQuery> },
}

#[derive(Clone)]
struct SortSpec {
    field: String, // "_score", "_doc", or numeric field
    desc: bool,
    is_int: bool,
}

enum AggSpec {
    Terms { name: String, field: String, size: usize },
    Cardinality { name: String, field: String },
    Histogram { name: String, field: String, interval: f64, min_doc_count: u64 },
    Metric { name: String, kind: &'static str, field: String },
}

fn parse_seg_query(idx: &Index, q: &Map<String, Value>) -> Option<SegQuery> {
    if q.is_empty() || q.contains_key("match_all") {
        if let Some(ma) = q.get("match_all") {
            if let Some(obj) = ma.as_object() {
                if obj.contains_key("boost") {
                    return None;
                }
            }
        }
        return Some(SegQuery::MatchAll);
    }
    if q.len() != 1 {
        return None;
    }
    let (k, v) = q.iter().next()?;
    match k.as_str() {
        "term" => {
            let obj = v.as_object()?;
            if obj.len() != 1 {
                return None;
            }
            let (field, val) = obj.iter().next()?;
            let resolved = resolve_alias_field(idx, field);
            let ft = idx.field_types.get(&resolved).map(String::as_str).unwrap_or("");
            let is_text = ft == "text";
            if !is_text && ft != "keyword" {
                return None;
            }
            let raw = match val {
                Value::Object(m) => {
                    if m.contains_key("boost") || m.contains_key("case_insensitive") {
                        return None;
                    }
                    m.get("value")?
                }
                other => other,
            };
            let s = value_scalar_string(raw)?;
            Some(SegQuery::Term { field: resolved, value: s, is_text })
        }
        "terms" => {
            let obj = v.as_object()?;
            if obj.len() != 1 {
                return None;
            }
            let (field, val) = obj.iter().next()?;
            let resolved = resolve_alias_field(idx, field);
            let ft = idx.field_types.get(&resolved).map(String::as_str).unwrap_or("");
            let is_text = ft == "text";
            if !is_text && ft != "keyword" {
                return None;
            }
            let arr = val.as_array()?;
            let mut values = Vec::with_capacity(arr.len());
            for item in arr {
                values.push(value_scalar_string(item)?);
            }
            Some(SegQuery::Terms { field: resolved, values, is_text })
        }
        "match" => {
            let obj = v.as_object()?;
            if obj.len() != 1 {
                return None;
            }
            let (field, val) = obj.iter().next()?;
            let resolved = resolve_alias_field(idx, field);
            if idx.field_types.get(&resolved).map(String::as_str) != Some("text") {
                return None;
            }
            let (qstr, and_op, boost) = match val {
                Value::String(s) => (s.as_str(), false, 1.0),
                Value::Object(m) => {
                    for mk in m.keys() {
                        if !matches!(mk.as_str(), "query" | "operator" | "boost") {
                            return None;
                        }
                    }
                    let qs = m.get("query")?.as_str()?;
                    let op = m.get("operator").and_then(Value::as_str).unwrap_or("or");
                    let and_op = op.eq_ignore_ascii_case("and");
                    let boost = m.get("boost").and_then(to_f64).unwrap_or(1.0);
                    (qs, and_op, boost)
                }
                _ => return None,
            };
            let ctx = QueryCtx::new(idx, "", &NULL);
            let analyzer = ctx.field_analyzer(&resolved, None, Side::Search);
            let tokens = ctx.terms_ref(&analyzer, qstr);
            Some(SegQuery::MatchText { field: resolved, tokens, and_op, boost })
        }
        "range" => {
            let obj = v.as_object()?;
            if obj.len() != 1 {
                return None;
            }
            let (field, val) = obj.iter().next()?;
            let resolved = resolve_alias_field(idx, field);
            let ft = idx.field_types.get(&resolved).map(String::as_str).unwrap_or("");
            if !is_numeric_type(ft) || ft == "date" {
                return None;
            }
            let m = val.as_object()?;
            let mut gte = None;
            let mut gt = None;
            let mut lte = None;
            let mut lt = None;
            for (rk, rv) in m {
                if !matches!(rk.as_str(), "gte" | "gt" | "lte" | "lt") {
                    return None;
                }
                if rv.is_null() {
                    continue;
                }
                let parsed = to_f64(rv)?;
                match rk.as_str() {
                    "gte" => gte = Some(parsed),
                    "gt" => gt = Some(parsed),
                    "lte" => lte = Some(parsed),
                    "lt" => lt = Some(parsed),
                    _ => return None,
                }
            }
            Some(SegQuery::RangeNum { field: resolved, gte, gt, lte, lt })
        }
        "bool" => {
            let obj = v.as_object()?;
            for bk in obj.keys() {
                if !matches!(bk.as_str(), "must" | "filter" | "should" | "must_not") {
                    return None;
                }
            }
            let parse_list = |key: &str| -> Option<Vec<SegQuery>> {
                let Some(val) = obj.get(key) else { return Some(Vec::new()) };
                let arr = match val {
                    Value::Array(a) => a.as_slice(),
                    other => std::slice::from_ref(other),
                };
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    out.push(parse_seg_query(idx, item.as_object()?)?);
                }
                Some(out)
            };
            Some(SegQuery::Bool {
                must: parse_list("must")?,
                filter: parse_list("filter")?,
                should: parse_list("should")?,
                must_not: parse_list("must_not")?,
            })
        }
        _ => None,
    }
}

fn parse_sorts(idx: &Index, sort_val: Option<&Value>) -> Option<Vec<SortSpec>> {
    let Some(sv) = sort_val else { return Some(Vec::new()) };
    let arr = match sv {
        Value::Array(a) => a.as_slice(),
        other => std::slice::from_ref(other),
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        match item {
            Value::String(f) => {
                if f == "_score" {
                    out.push(SortSpec { field: "_score".into(), desc: true, is_int: false });
                } else if f == "_doc" {
                    out.push(SortSpec { field: "_doc".into(), desc: false, is_int: true });
                } else {
                    let resolved = resolve_alias_field(idx, f);
                    let ft = idx.field_types.get(&resolved).map(String::as_str)?;
                    if !is_numeric_type(ft) {
                        return None;
                    }
                    out.push(SortSpec { field: resolved, desc: false, is_int: is_int_type(ft) });
                }
            }
            Value::Object(m) if m.len() == 1 => {
                let (f, spec) = m.iter().next()?;
                let desc = match spec {
                    Value::String(o) => o.eq_ignore_ascii_case("desc"),
                    Value::Object(so) => {
                        for sk in so.keys() {
                            if sk != "order" {
                                return None;
                            }
                        }
                        so.get("order").and_then(Value::as_str).map_or(f == "_score", |o| o.eq_ignore_ascii_case("desc"))
                    }
                    _ => return None,
                };
                if f == "_score" {
                    out.push(SortSpec { field: "_score".into(), desc, is_int: false });
                } else if f == "_doc" {
                    out.push(SortSpec { field: "_doc".into(), desc, is_int: true });
                } else {
                    let resolved = resolve_alias_field(idx, f);
                    let ft = idx.field_types.get(&resolved).map(String::as_str)?;
                    if !is_numeric_type(ft) {
                        return None;
                    }
                    out.push(SortSpec { field: resolved, desc, is_int: is_int_type(ft) });
                }
            }
            _ => return None,
        }
    }
    Some(out)
}

fn parse_aggs(idx: &Index, bodym: &Map<String, Value>) -> Option<Vec<AggSpec>> {
    let raw = bodym.get("aggs").or_else(|| bodym.get("aggregations"));
    let Some(v) = raw else { return Some(Vec::new()) };
    let obj = v.as_object()?;
    let mut out = Vec::with_capacity(obj.len());
    for (name, def_val) in obj {
        let def = def_val.as_object()?;
        if def.len() != 1 {
            return None; // sub-aggregations fall back
        }
        let (kind, body) = def.iter().next()?;
        let bm = body.as_object()?;
        match kind.as_str() {
            "terms" => {
                for k in bm.keys() {
                    if !matches!(k.as_str(), "field" | "size") {
                        return None;
                    }
                }
                let field = resolve_alias_field(idx, bm.get("field")?.as_str()?);
                if idx.field_types.get(&field).map(String::as_str) != Some("keyword") {
                    return None;
                }
                let size = bm.get("size").and_then(to_f64).map(|x| x as usize).unwrap_or(10);
                out.push(AggSpec::Terms { name: name.clone(), field, size });
            }
            "cardinality" => {
                for k in bm.keys() {
                    if !matches!(k.as_str(), "field" | "precision_threshold") {
                        return None;
                    }
                }
                let field = resolve_alias_field(idx, bm.get("field")?.as_str()?);
                if idx.field_types.get(&field).map(String::as_str) != Some("keyword") {
                    return None;
                }
                out.push(AggSpec::Cardinality { name: name.clone(), field });
            }
            "histogram" => {
                for k in bm.keys() {
                    if !matches!(k.as_str(), "field" | "interval" | "min_doc_count") {
                        return None;
                    }
                }
                let field = resolve_alias_field(idx, bm.get("field")?.as_str()?);
                let ft = idx.field_types.get(&field).map(String::as_str)?;
                if !is_numeric_type(ft) {
                    return None;
                }
                let interval = bm.get("interval").and_then(to_f64)?;
                if !(interval > 0.0 && interval.is_finite()) {
                    return None;
                }
                let min_doc_count = bm
                    .get("min_doc_count")
                    .and_then(to_f64)
                    .map(|x| x.max(0.0) as u64)
                    .unwrap_or(0);
                out.push(AggSpec::Histogram { name: name.clone(), field, interval, min_doc_count });
            }
            "avg" | "min" | "max" | "sum" | "stats" | "value_count" => {
                if bm.len() != 1 || !bm.contains_key("field") {
                    return None;
                }
                let field = resolve_alias_field(idx, bm.get("field")?.as_str()?);
                let ft = idx.field_types.get(&field).map(String::as_str)?;
                if !is_numeric_type(ft) {
                    return None;
                }
                let k_static = match kind.as_str() {
                    "avg" => "avg",
                    "min" => "min",
                    "max" => "max",
                    "sum" => "sum",
                    "stats" => "stats",
                    _ => "value_count",
                };
                out.push(AggSpec::Metric { name: name.clone(), kind: k_static, field });
            }
            _ => return None,
        }
    }
    Some(out)
}

/// Evaluates `q` on a single segment, returning sorted `(local_doc_id, score)` pairs.
fn eval_seg_query(
    seg: &Segment,
    q: &SegQuery,
    need_score: bool,
    bm25_stats: &HashMap<(String, String), (f64, f64, f64)>, // (field, term) -> (idf, avgdl, N)
) -> Vec<(u32, f64)> {
    match q {
        SegQuery::MatchAll => {
            let bits = seg.live.snapshot();
            let mut out = Vec::with_capacity(seg.live_count() as usize);
            for d in 0..seg.num_docs() {
                if bit_is_set(&bits, d) {
                    out.push((d, 1.0));
                }
            }
            out
        }
        SegQuery::Term { field, value, is_text } => {
            let fkey = if *is_text { format!("t\u{1}{}", field) } else { format!("k\u{1}{}", field) };
            seg.read_postings(&fkey, value).into_iter().map(|(d, _)| (d, 1.0)).collect()
        }
        SegQuery::Terms { field, values, is_text } => {
            let fkey = if *is_text { format!("t\u{1}{}", field) } else { format!("k\u{1}{}", field) };
            let mut seen: Vec<u32> = Vec::new();
            for v in values {
                for (d, _) in seg.read_postings(&fkey, v) {
                    seen.push(d);
                }
            }
            seen.sort_unstable();
            seen.dedup();
            seen.into_iter().map(|d| (d, 1.0)).collect()
        }
        SegQuery::MatchText { field, tokens, and_op, boost } => {
            if tokens.is_empty() {
                return Vec::new();
            }
            let fkey = format!("t\u{1}{}", field);
            // Count query token occurrences (unique terms with weight)
            let mut uniq: Vec<(&str, usize)> = Vec::new();
            for t in tokens {
                if let Some(e) = uniq.iter_mut().find(|(s, _)| *s == t.as_str()) {
                    e.1 += 1;
                } else {
                    uniq.push((t.as_str(), 1));
                }
            }
            let mut lists: Vec<(&str, usize, Vec<(u32, u32)>)> = Vec::with_capacity(uniq.len());
            for (t, mult) in uniq {
                let p = seg.read_postings(&fkey, t);
                if *and_op && p.is_empty() {
                    return Vec::new();
                }
                if !p.is_empty() {
                    lists.push((t, mult, p));
                }
            }
            if lists.is_empty() {
                return Vec::new();
            }
            const LENS_CHUNK: u32 = 8192;
            let seg_n = seg.num_docs();
            let mut lens_buf: Vec<u8> = Vec::new();
            let mut lens_win: (u32, u32) = (0, 0);
            let mut read_dl = |d: u32| -> f64 {
                if d < lens_win.0 || d >= lens_win.1 {
                    let ws = (d / LENS_CHUNK) * LENS_CHUNK;
                    let we = (ws + LENS_CHUNK).min(seg_n);
                    if seg.read_doc_lens_chunk(&fkey, ws, (we - ws) as usize, &mut lens_buf) {
                        lens_win = (ws, we);
                    } else {
                        lens_buf.clear();
                        lens_win = (ws, we);
                    }
                }
                let off = ((d - lens_win.0) as usize) * 4;
                if off + 4 <= lens_buf.len() {
                    u32::from_le_bytes(lens_buf[off..off + 4].try_into().unwrap()) as f64
                } else {
                    0.0
                }
            };
            if lists.len() == 1 {
                let (term, mult, p) = &lists[0];
                if !need_score {
                    return p.iter().map(|&(d, _)| (d, 1.0)).collect();
                }
                let &(idf, avgdl, _) = bm25_stats.get(&(field.clone(), (*term).to_string())).unwrap_or(&(0.0, 1.0, 1.0));
                return p
                    .iter()
                    .map(|&(d, tf)| {
                        let dl = read_dl(d);
                        let tf_f = tf as f64;
                        let s = idf * (tf_f / (tf_f + 1.2 * (0.25 + 0.75 * dl / avgdl))) * (*mult as f64) * (*boost);
                        (d, s)
                    })
                    .collect();
            }
            // Multi-token AND or OR
            let mut acc: hashbrown::HashMap<u32, (usize, f64)> = hashbrown::HashMap::new();
            let req_terms = lists.len();
            for (term, mult, p) in &lists {
                let &(idf, avgdl, _) = bm25_stats.get(&(field.clone(), (*term).to_string())).unwrap_or(&(0.0, 1.0, 1.0));
                for &(d, tf) in p {
                    let s = if need_score {
                        let dl = read_dl(d);
                        let tf_f = tf as f64;
                        idf * (tf_f / (tf_f + 1.2 * (0.25 + 0.75 * dl / avgdl))) * (*mult as f64) * (*boost)
                    } else {
                        1.0
                    };
                    let e = acc.entry(d).or_insert((0, 0.0));
                    e.0 += 1;
                    e.1 += s;
                }
            }
            let mut out: Vec<(u32, f64)> = acc
                .into_iter()
                .filter(|(_, (cnt, _))| !*and_op || *cnt == req_terms)
                .map(|(d, (_, s))| (d, s))
                .collect();
            out.sort_unstable_by_key(|&(d, _)| d);
            out
        }
        SegQuery::RangeNum { field, gte, gt, lte, lt } => {
            if !seg.header.num_fields.contains_key(field) {
                return Vec::new();
            }
            let bits = seg.live.snapshot();
            let n = seg.num_docs() as usize;
            let mut out = Vec::new();
            let mut raw = Vec::new();
            let mut vals = Vec::new();
            let mut start = 0usize;
            while start < n {
                let cnt = (n - start).min(8192);
                seg.read_num_chunk(field, start as u32, cnt, &mut raw, &mut vals);
                for (j, &v) in vals.iter().enumerate() {
                    let d = (start + j) as u32;
                    if v.is_nan() || !bit_is_set(&bits, d) {
                        continue;
                    }
                    if let Some(lo) = gte { if v < *lo { continue; } }
                    if let Some(lo) = gt { if v <= *lo { continue; } }
                    if let Some(hi) = lte { if v > *hi { continue; } }
                    if let Some(hi) = lt { if v >= *hi { continue; } }
                    out.push((d, 1.0));
                }
                start += cnt;
            }
            out
        }
        SegQuery::Bool { must, filter, should, must_not } => {
            let mut cur: Option<Vec<(u32, f64)>> = None;
            let intersect = |a: Vec<(u32, f64)>, b: Vec<(u32, f64)>, add_score: bool| -> Vec<(u32, f64)> {
                let mut res = Vec::with_capacity(a.len().min(b.len()));
                let (mut i, mut j) = (0, 0);
                while i < a.len() && j < b.len() {
                    match a[i].0.cmp(&b[j].0) {
                        Ordering::Equal => {
                            let s = if add_score { a[i].1 + b[j].1 } else { a[i].1 };
                            res.push((a[i].0, s));
                            i += 1;
                            j += 1;
                        }
                        Ordering::Less => i += 1,
                        Ordering::Greater => j += 1,
                    }
                }
                res
            };
            for m in must {
                let sub = eval_seg_query(seg, m, need_score, bm25_stats);
                cur = Some(match cur {
                    None => sub,
                    Some(prev) => intersect(prev, sub, need_score),
                });
            }
            for f in filter {
                let sub = eval_seg_query(seg, f, false, bm25_stats);
                cur = Some(match cur {
                    None => sub.into_iter().map(|(d, _)| (d, 0.0)).collect(),
                    Some(prev) => intersect(prev, sub, false),
                });
            }
            if !should.is_empty() {
                let mut union: hashbrown::HashMap<u32, f64> = hashbrown::HashMap::new();
                for s in should {
                    for (d, sc) in eval_seg_query(seg, s, need_score, bm25_stats) {
                        *union.entry(d).or_insert(0.0) += sc;
                    }
                }
                let mut uvec: Vec<(u32, f64)> = union.into_iter().collect();
                uvec.sort_unstable_by_key(|&(d, _)| d);
                cur = Some(match cur {
                    None => uvec,
                    Some(prev) => {
                        // Should is optional when must/filter is present: only adds score
                        let map: hashbrown::HashMap<u32, f64> = uvec.into_iter().collect();
                        prev.into_iter()
                            .map(|(d, s)| (d, s + map.get(&d).copied().unwrap_or(0.0)))
                            .collect()
                    }
                });
            }
            let mut base = cur.unwrap_or_else(|| eval_seg_query(seg, &SegQuery::MatchAll, false, bm25_stats));
            if !must_not.is_empty() && !base.is_empty() {
                let mut banned: hashbrown::HashSet<u32> = hashbrown::HashSet::new();
                for mn in must_not {
                    for (d, _) in eval_seg_query(seg, mn, false, bm25_stats) {
                        banned.insert(d);
                    }
                }
                base.retain(|(d, _)| !banned.contains(d));
            }
            base
        }
    }
}

fn collect_bm25_terms(q: &SegQuery, out: &mut Vec<(String, String)>) {
    match q {
        SegQuery::MatchText { field, tokens, .. } => {
            for t in tokens {
                out.push((field.clone(), t.clone()));
            }
        }
        SegQuery::Bool { must, should, .. } => {
            for c in must.iter().chain(should.iter()) {
                collect_bm25_terms(c, out);
            }
        }
        _ => {}
    }
}

#[derive(Clone)]
struct TopHit {
    keys: Vec<f64>,
    seg_idx: usize,
    doc_id: u32,
    score: f64,
}

fn cmp_hit(a: &TopHit, b: &TopHit, sorts: &[SortSpec]) -> Ordering {
    for (i, spec) in sorts.iter().enumerate() {
        let av = a.keys[i];
        let bv = b.keys[i];
        let ord = if spec.desc {
            bv.total_cmp(&av)
        } else {
            av.total_cmp(&bv)
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.seg_idx.cmp(&b.seg_idx).then_with(|| a.doc_id.cmp(&b.doc_id))
}

struct HeapHit {
    hit: TopHit,
    sorts: Arc<Vec<SortSpec>>,
}

impl PartialEq for HeapHit {
    fn eq(&self, other: &Self) -> bool {
        cmp_hit(&self.hit, &other.hit, &self.sorts) == Ordering::Equal
    }
}
impl Eq for HeapHit {}
impl PartialOrd for HeapHit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapHit {
    fn cmp(&self, other: &Self) -> Ordering {
        // Max-heap by worst element so pop() evicts the worst hit!
        cmp_hit(&self.hit, &other.hit, &self.sorts)
    }
}

/// Fast disk-backed single-index search over immutable segments when `idx.docs` is empty
/// (all docs flushed to segments) and the query/sort/aggs are supported natively.
pub fn try_search_segments(
    idx: &Index,
    query: &Map<String, Value>,
    bodym: &Map<String, Value>,
    from: usize,
    size: usize,
    track_total_hits_cap: Option<usize>,
    source_enabled: bool,
) -> Option<Value> {
    if idx.segments.is_empty() || idx.docs.len() != idx.pending.len() || idx.searcher.has_stale_documents() {
        return None;
    }
    // Reject unsupported top-level clauses so the general evaluator handles them.
    for k in bodym.keys() {
        if !matches!(
            k.as_str(),
            "query" | "from" | "size" | "sort" | "aggs" | "aggregations" | "_source" | "track_total_hits" | "track_scores" | "timeout"
        ) {
            return None;
        }
    }
    if let Some(sv) = bodym.get("_source") {
        if !sv.is_boolean() {
            return None;
        }
    }

    let seg_q = parse_seg_query(idx, query)?;
    let mut sorts = parse_sorts(idx, bodym.get("sort"))?;
    let aggs = parse_aggs(idx, bodym)?;

    let vis_segs = idx.segments.visible_segments();
    let mut seg_doc_offsets: Vec<u64> = Vec::with_capacity(vis_segs.len());
    let mut acc_off = 0u64;
    for s in vis_segs {
        seg_doc_offsets.push(acc_off);
        acc_off += s.num_docs() as u64;
    }
    let has_explicit_sort = !sorts.is_empty();
    let track_scores = bodym.get("track_scores").and_then(Value::as_bool).unwrap_or(false);
    if !has_explicit_sort {
        sorts.push(SortSpec { field: "_score".into(), desc: true, is_int: false });
    }
    let need_score = track_scores || sorts.iter().any(|s| s.field == "_score");

    // Fast path: match_all + size == 0 + no aggs -> O(segments) instant count!
    if matches!(seg_q, SegQuery::MatchAll) && size == 0 && aggs.is_empty() {
        let total = idx.segments.visible_live_count();
        let (tot_val, tot_rel) = match track_total_hits_cap {
            Some(cap) if total > cap => (cap, "gte"),
            _ => (total, "eq"),
        };
        return Some(json!({
            "took": 0,
            "timed_out": false,
            "_shards": {"total": idx.num_shards(), "successful": idx.num_shards(), "skipped": 0, "failed": 0},
            "hits": {
                "total": {"value": tot_val, "relation": tot_rel},
                "max_score": Value::Null,
                "hits": []
            }
        }));
    }

    // Precompute corpus-wide BM25 stats across visible segments if needed.
    let mut bm25_stats: HashMap<(String, String), (f64, f64, f64)> = HashMap::new();
    if need_score {
        let mut terms = Vec::new();
        collect_bm25_terms(&seg_q, &mut terms);
        terms.sort();
        terms.dedup();
        for (field, term) in terms {
            let fkey = format!("t\u{1}{}", field);
            let mut n_docs = 0u64;
            let mut sum_dl = 0u64;
            let mut df = 0u64;
            for seg in vis_segs {
                if let Some(meta) = seg.header.inv_fields.get(&fkey) {
                    n_docs += meta.docs_with;
                    sum_dl += meta.sum_len;
                    if let Some((seg_df, _, _)) = seg.lookup_term(&fkey, &term) {
                        df += seg_df as u64;
                    }
                }
            }
            let n_f = (n_docs.max(1)) as f64;
            let avgdl = if n_docs > 0 { (sum_dl as f64) / n_f } else { 1.0 };
            let idf = match_idf(n_docs as usize, df as usize);
            bm25_stats.insert((field, term), (idf, avgdl, n_f));
        }
    }

    let k_limit = from.saturating_add(size);
    let sorts_arc = Arc::new(sorts);
    let mut heap: BinaryHeap<HeapHit> = BinaryHeap::with_capacity(k_limit.min(4096) + 1);
    let mut total_hits = 0usize;
    let mut max_score: Option<f64> = None;

    // Agg accumulators
    let mut term_aggs: Vec<HashMap<String, u64>> = aggs.iter().map(|_| HashMap::new()).collect();
    let mut hist_aggs: Vec<HashMap<i64, u64>> = aggs.iter().map(|_| HashMap::new()).collect();
    let mut metric_aggs: Vec<(u64, f64, f64, f64)> = aggs
        .iter()
        .map(|_| (0u64, 0.0f64, f64::INFINITY, f64::NEG_INFINITY))
        .collect();

    let eval_one_seg = |seg_idx: usize, seg: &Arc<Segment>| {
        let mut local_heap: BinaryHeap<HeapHit> = BinaryHeap::with_capacity(k_limit.min(4096) + 1);
        let mut local_max_score: Option<f64> = None;
        let mut local_terms: Vec<HashMap<String, u64>> = aggs.iter().map(|_| HashMap::new()).collect();
        let mut local_hists: Vec<HashMap<i64, u64>> = aggs.iter().map(|_| HashMap::new()).collect();
        let mut local_metrics: Vec<(u64, f64, f64, f64)> = aggs
            .iter()
            .map(|_| (0u64, 0.0f64, f64::INFINITY, f64::NEG_INFINITY))
            .collect();

        let matches = eval_seg_query(seg, &seg_q, need_score, &bm25_stats);
        let local_total = matches.len();
        if local_total == 0 {
            return (0usize, None, local_heap, local_terms, local_hists, local_metrics);
        }

        if !aggs.is_empty() {
            const CHUNK_DOCS: u32 = 8192;
            let seg_n = seg.num_docs();
            let doc_ids: Vec<u32> = matches.iter().map(|&(d, _)| d).collect();
            for (ai, agg) in aggs.iter().enumerate() {
                match agg {
                    AggSpec::Terms { field, .. } | AggSpec::Cardinality { field, .. } => {
                        seg.agg_kw_terms(field, &doc_ids, &mut local_terms[ai]);
                    }
                    AggSpec::Histogram { field, interval, .. } => {
                        let hm = &mut local_hists[ai];
                        let mut raw_buf = Vec::new();
                        let mut vals = Vec::new();
                        let (mut ws, mut we) = (u32::MAX, 0u32);
                        for &d in &doc_ids {
                            if d < ws || d >= we {
                                ws = (d / CHUNK_DOCS) * CHUNK_DOCS;
                                we = (ws + CHUNK_DOCS).min(seg_n);
                                if !seg.read_num_chunk(field, ws, (we - ws) as usize, &mut raw_buf, &mut vals) {
                                    vals.clear();
                                }
                            }
                            if let Some(&v) = vals.get((d - ws) as usize) {
                                if !v.is_nan() {
                                    let b = (v / *interval).floor() as i64;
                                    *hm.entry(b).or_insert(0) += 1;
                                }
                            }
                        }
                    }
                    AggSpec::Metric { field, .. } => {
                        let acc = &mut local_metrics[ai];
                        let mut raw_buf = Vec::new();
                        let mut vals = Vec::new();
                        let (mut ws, mut we) = (u32::MAX, 0u32);
                        for &d in &doc_ids {
                            if d < ws || d >= we {
                                ws = (d / CHUNK_DOCS) * CHUNK_DOCS;
                                we = (ws + CHUNK_DOCS).min(seg_n);
                                if !seg.read_num_chunk(field, ws, (we - ws) as usize, &mut raw_buf, &mut vals) {
                                    vals.clear();
                                }
                            }
                            if let Some(&v) = vals.get((d - ws) as usize) {
                                if !v.is_nan() {
                                    acc.0 += 1;
                                    acc.1 += v;
                                    if v < acc.2 { acc.2 = v; }
                                    if v > acc.3 { acc.3 = v; }
                                }
                            }
                        }
                    }
                }
            }
        }

        if k_limit > 0 {
            const CHUNK_DOCS: u32 = 8192;
            let num_sorts = sorts_arc.len();
            let mut col_raw: Vec<Vec<u8>> = (0..num_sorts).map(|_| Vec::new()).collect();
            let mut col_vals: Vec<Vec<f64>> = (0..num_sorts).map(|_| Vec::new()).collect();
            let mut col_win: Vec<(u32, u32)> = vec![(u32::MAX, 0); num_sorts];
            let seg_n = seg.num_docs();

            for &(doc_id, score) in &matches {
                if need_score {
                    local_max_score = Some(match local_max_score {
                        Some(m) => m.max(score),
                        None => score,
                    });
                }
                let mut read_key = |si: usize, spec: &SortSpec| -> f64 {
                    if spec.field == "_score" {
                        score
                    } else if spec.field == "_doc" {
                        (seg_doc_offsets[seg_idx] + doc_id as u64) as f64
                    } else {
                        let (ws, we) = col_win[si];
                        if doc_id < ws || doc_id >= we {
                            let new_ws = (doc_id / CHUNK_DOCS) * CHUNK_DOCS;
                            let new_we = (new_ws + CHUNK_DOCS).min(seg_n);
                            if seg.read_num_chunk(&spec.field, new_ws, (new_we - new_ws) as usize, &mut col_raw[si], &mut col_vals[si]) {
                                col_win[si] = (new_ws, new_we);
                            } else {
                                col_vals[si].clear();
                                col_win[si] = (new_ws, new_we);
                            }
                        }
                        let rel = (doc_id - col_win[si].0) as usize;
                        let v = col_vals[si].get(rel).copied().unwrap_or(f64::NAN);
                        if v.is_nan() {
                            if spec.desc { f64::NEG_INFINITY } else { f64::INFINITY }
                        } else {
                            v
                        }
                    }
                };
                let k0 = read_key(0, &sorts_arc[0]);
                if local_heap.len() >= k_limit {
                    if let Some(worst) = local_heap.peek() {
                        let ord0 = if sorts_arc[0].desc {
                            worst.hit.keys[0].total_cmp(&k0)
                        } else {
                            k0.total_cmp(&worst.hit.keys[0])
                        };
                        if ord0 == Ordering::Greater {
                            continue;
                        }
                    }
                }
                let mut keys = Vec::with_capacity(num_sorts);
                keys.push(k0);
                for si in 1..num_sorts {
                    keys.push(read_key(si, &sorts_arc[si]));
                }
                let cand = TopHit { keys, seg_idx, doc_id, score };
                if local_heap.len() < k_limit {
                    local_heap.push(HeapHit { hit: cand, sorts: sorts_arc.clone() });
                } else if let Some(worst) = local_heap.peek() {
                    if cmp_hit(&cand, &worst.hit, &sorts_arc) == Ordering::Less {
                        local_heap.pop();
                        local_heap.push(HeapHit { hit: cand, sorts: sorts_arc.clone() });
                    }
                }
            }
        }
        (local_total, local_max_score, local_heap, local_terms, local_hists, local_metrics)
    };

    let seg_results: Vec<_> = if vis_segs.len() >= 2 {
        use rayon::prelude::*;
        vis_segs
            .par_iter()
            .enumerate()
            .map(|(i, seg)| eval_one_seg(i, seg))
            .collect()
    } else {
        vis_segs
            .iter()
            .enumerate()
            .map(|(i, seg)| eval_one_seg(i, seg))
            .collect()
    };

    for (ltotal, lmax, lheap, lterms, lhists, lmetrics) in seg_results {
        total_hits += ltotal;
        if let Some(lm) = lmax {
            max_score = Some(match max_score {
                Some(m) => m.max(lm),
                None => lm,
            });
        }
        for hh in lheap {
            if heap.len() < k_limit {
                heap.push(hh);
            } else if let Some(worst) = heap.peek() {
                if cmp_hit(&hh.hit, &worst.hit, &sorts_arc) == Ordering::Less {
                    heap.pop();
                    heap.push(hh);
                }
            }
        }
        for (ai, tm) in lterms.into_iter().enumerate() {
            for (k, c) in tm {
                *term_aggs[ai].entry(k).or_insert(0) += c;
            }
        }
        for (ai, hm) in lhists.into_iter().enumerate() {
            for (k, c) in hm {
                *hist_aggs[ai].entry(k).or_insert(0) += c;
            }
        }
        for (ai, m) in lmetrics.into_iter().enumerate() {
            if m.0 > 0 {
                let acc = &mut metric_aggs[ai];
                acc.0 += m.0;
                acc.1 += m.1;
                if m.2 < acc.2 { acc.2 = m.2; }
                if m.3 > acc.3 { acc.3 = m.3; }
            }
        }
    }

    let mut winners: Vec<TopHit> = heap.into_iter().map(|h| h.hit).collect();
    winners.sort_by(|a, b| cmp_hit(a, b, &sorts_arc));
    let page = if from < winners.len() {
        &winners[from..winners.len().min(from + size)]
    } else {
        &[]
    };

    let want_source = source_enabled
        && bodym.get("_source").and_then(Value::as_bool).unwrap_or(true)
        && idx
            .mappings
            .get("_source")
            .and_then(|s| s.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);

    let mut hits_json = Vec::with_capacity(page.len());
    for h in page {
        let seg = &vis_segs[h.seg_idx];
        let id = seg.read_id(h.doc_id).unwrap_or_default();
        let mut obj = Map::new();
        obj.insert("_index".into(), json!(idx.name));
        obj.insert("_id".into(), Value::String(id));
        if has_explicit_sort && !track_scores {
            obj.insert("_score".into(), Value::Null);
        } else {
            obj.insert("_score".into(), json!(h.score));
        }
        if want_source {
            if let Ok(src) = seg.read_source(h.doc_id) {
                obj.insert("_source".into(), src);
            }
        }
        if has_explicit_sort {
            let mut sv = Vec::with_capacity(sorts_arc.len());
            for (i, spec) in sorts_arc.iter().enumerate() {
                let v = h.keys[i];
                if !v.is_finite() {
                    sv.push(Value::Null);
                } else if spec.is_int {
                    sv.push(json!(v as i64));
                } else {
                    sv.push(json!(v));
                }
            }
            obj.insert("sort".into(), Value::Array(sv));
        }
        hits_json.push(Value::Object(obj));
    }

    let (tot_val, tot_rel) = match track_total_hits_cap {
        Some(cap) if total_hits > cap => (cap, "gte"),
        _ => (total_hits, "eq"),
    };
    let max_score_val = if (has_explicit_sort && !track_scores) || total_hits == 0 || size == 0 {
        Value::Null
    } else {
        max_score.map(|m| json!(m)).unwrap_or(Value::Null)
    };

    let mut resp = Map::new();
    resp.insert("took".into(), json!(1));
    resp.insert("timed_out".into(), json!(false));
    resp.insert(
        "_shards".into(),
        json!({"total": idx.num_shards(), "successful": idx.num_shards(), "skipped": 0, "failed": 0}),
    );
    resp.insert(
        "hits".into(),
        json!({
            "total": {"value": tot_val, "relation": tot_rel},
            "max_score": max_score_val,
            "hits": hits_json,
        }),
    );

    if !aggs.is_empty() {
        let mut aggs_out = Map::new();
        for (ai, agg) in aggs.iter().enumerate() {
            match agg {
                AggSpec::Terms { name, size, .. } => {
                    let mut pairs: Vec<(String, u64)> = term_aggs[ai].drain().collect();
                    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    let mut other = 0u64;
                    if pairs.len() > *size {
                        for (_, c) in &pairs[*size..] {
                            other += *c;
                        }
                        pairs.truncate(*size);
                    }
                    let buckets: Vec<Value> = pairs
                        .into_iter()
                        .map(|(k, c)| json!({"key": k, "doc_count": c}))
                        .collect();
                    aggs_out.insert(
                        name.clone(),
                        json!({
                            "doc_count_error_upper_bound": 0,
                            "sum_other_doc_count": other,
                            "buckets": buckets,
                        }),
                    );
                }
                AggSpec::Cardinality { name, .. } => {
                    aggs_out.insert(name.clone(), json!({"value": term_aggs[ai].len()}));
                }
                AggSpec::Histogram { name, interval, min_doc_count, .. } => {
                    let hm = &hist_aggs[ai];
                    let mut buckets = Vec::new();
                    if !hm.is_empty() {
                        let min_b = *hm.keys().min().unwrap();
                        let max_b = *hm.keys().max().unwrap();
                        if *min_doc_count == 0 && max_b - min_b <= 100_000 {
                            for b in min_b..=max_b {
                                let c = hm.get(&b).copied().unwrap_or(0);
                                buckets.push(json!({"key": (b as f64) * *interval, "doc_count": c}));
                            }
                        } else {
                            let mut keys: Vec<i64> = hm
                                .iter()
                                .filter(|&(_, &c)| c >= *min_doc_count)
                                .map(|(&b, _)| b)
                                .collect();
                            keys.sort();
                            for b in keys {
                                buckets.push(json!({"key": (b as f64) * *interval, "doc_count": hm[&b]}));
                            }
                        }
                    }
                    aggs_out.insert(name.clone(), json!({"buckets": buckets}));
                }
                AggSpec::Metric { name, kind, .. } => {
                    let (cnt, sum, min, max) = metric_aggs[ai];
                    let val = match *kind {
                        "value_count" => json!({"value": cnt}),
                        "sum" => json!({"value": sum}),
                        "avg" => json!({"value": if cnt > 0 { json!(sum / cnt as f64) } else { Value::Null }}),
                        "min" => json!({"value": if cnt > 0 { json!(min) } else { Value::Null }}),
                        "max" => json!({"value": if cnt > 0 { json!(max) } else { Value::Null }}),
                        "stats" => json!({
                            "count": cnt,
                            "min": if cnt > 0 { json!(min) } else { Value::Null },
                            "max": if cnt > 0 { json!(max) } else { Value::Null },
                            "avg": if cnt > 0 { json!(sum / cnt as f64) } else { Value::Null },
                            "sum": sum,
                        }),
                        _ => json!({"value": Value::Null}),
                    };
                    aggs_out.insert(name.clone(), val);
                }
            }
        }
        resp.insert("aggregations".into(), Value::Object(aggs_out));
    }

    let _ = mapping_field_def; // keep import clean if extended later
    Some(Value::Object(resp))
}

/// Hydrates visible live documents from `idx.segments` into a cloned temporary [`Index`]
/// so the general search/agg/sort/highlight/k-NN evaluator can answer queries unsupported
/// by [`try_search_segments`] (or mixed memtable+segment states) without silently returning 0 hits.
///
/// Enforces a conservative memory guard against `budget_bytes` (returning `429 circuit_breaking_exception`
/// if hydrating the disk corpus would risk OOMing a tight cgroup cap).
pub fn hydrate_visible_segments(idx: &Index, budget_bytes: u64) -> Result<Index, crate::errors::ApiError> {
    let vis_live = idx.segments.visible_live_count();
    if vis_live == 0 {
        return Ok(idx.clone());
    }
    if budget_bytes > 0 {
        let est_bytes = (vis_live as u64)
            .saturating_mul(1024)
            .saturating_add(idx.segments.disk_bytes().saturating_mul(2));
        let limit = budget_bytes.saturating_mul(3) / 4;
        if est_bytes > limit {
            return Err(crate::errors::ApiError::new(
                "circuit_breaking_exception",
                &format!(
                    "[parent] Data too large for disk-segment fallback query: estimated {} bytes exceeds safe hydration budget {} bytes",
                    est_bytes, limit
                ),
                429,
            ));
        }
    }
    let mut tmp = idx.clone();
    tmp.segments = Default::default();
    tmp.flushing = Vec::new();
    tmp.inverted = Default::default();
    tmp.knn_index = Default::default();

    let mut seen: hashbrown::HashSet<String> = tmp.docs.keys().cloned().collect();
    for seg in idx.segments.visible_segments() {
        let live_bits = seg.live.snapshot();
        for d in 0..seg.num_docs() {
            let w = live_bits.get((d / 64) as usize).copied().unwrap_or(0);
            if (w & (1u64 << (d % 64))) == 0 {
                continue;
            }
            let Ok(id) = seg.read_id(d) else { continue };
            if !seen.insert(id.clone()) {
                continue;
            }
            let Ok(raw) = seg.read_source_bytes(d) else { continue };
            let Ok(Value::Object(mut obj)) = serde_json::from_slice::<Value>(&raw) else { continue };
            let _ = crate::mapping::fields::compute_doc_values(&mut tmp, &id, &mut obj);
            tmp.versions.insert(id.clone(), seg.version(d));
            if let Ok(seq) = seg.read_seq_no(d) {
                tmp.seq_nos.insert(id.clone(), seq);
            }
            if let Some(r) = seg.routing(d) {
                if !r.is_empty() {
                    tmp.routing.insert(id.clone(), r.to_string());
                }
            }
            tmp.order.push(id.clone());
            tmp.docs.insert(id, Value::Object(obj));
        }
    }
    Ok(tmp)
}
