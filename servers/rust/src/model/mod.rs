use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::settings::{find_setting, setting_int, settings_value_string};

pub(crate) mod contexts;
pub(crate) mod inverted;
pub(crate) mod knn_index;
pub(crate) mod routing;
pub(crate) mod segments;
pub(crate) mod shared;
pub(crate) mod tracked;
pub(crate) mod visibility;

pub(crate) use contexts::{PitState, ScrollState};
pub(crate) use tracked::{SeqNos, Tracked};

pub const VERSION_CREATED: &str = "137317927";
pub const CLUSTER_NAME: &str = "opensearch";
pub const CLUSTER_UUID: &str = "slopensearch-cluster-uuid";
pub const NODE_ID: &str = "slopensearch-node-id01";
pub const NODE_NAME: &str = "slopensearch-node";
pub const NODE_VERSION: &str = "3.10.1";
pub const LUCENE_VERSION: &str = "10.6.0";

#[derive(Clone)]
pub struct Index {
    pub name: String,
    pub uuid: String,
    pub creation_date: i64,
    pub mappings: Tracked<Value>,
    pub settings: Tracked<Map<String, Value>>,
    pub docs: inverted::Docs,
    pub order: shared::Shared<Vec<String>>,
    pub field_types: Tracked<HashMap<String, String>>,
    pub closed: bool,
    pub aliases: Tracked<Map<String, Value>>,
    pub mapping_version: i64,
    /// IDs of writes that have yet to become searchable.
    pub pending: shared::Shared<HashSet<String>>,
    pub routing: shared::Shared<HashMap<String, String>>,
    pub seg_gen: i64,
    pub deletes: i64,
    pub data_stream: String,
    pub verified: bool,
    pub index_total: i64,
    pub delete_total: i64,
    pub force_merged: bool,
    pub doc_values: inverted::DocValues,
    pub doc_ignored: shared::Shared<HashMap<String, Vec<String>>>,
    pub versions: shared::Shared<HashMap<String, i64>>,
    pub seq_nos: SeqNos,
    /// Original bytes when serializing `docs` would not reproduce them.
    pub raw_sources: shared::Shared<HashMap<String, Arc<[u8]>>>,
    /// Last refreshed versions of updated documents, request cache.
    pub searcher: visibility::SearcherState,
    /// Inverted index over `doc_values` (derived, never persisted).
    pub inverted: inverted::SharedInverted,
    /// Compact float32 + HNSW vector index over `knn_vector` fields (derived, never persisted).
    pub knn_index: knn_index::SharedKnnIndex,
    /// Immutable disk-backed segments (flushed from the memtable under memory budget).
    pub segments: segments::SegmentSet,
    /// In-flight detached memtables currently being written to disk segments off-lock.
    /// Kept readable for realtime GET/existence checks and WAL/snapshot safety until committed.
    pub flushing: Vec<Arc<FlushingBatch>>,
    /// Approximate raw source bytes currently buffered in the memtable.
    pub memtable_bytes: usize,
}

/// Read-only view of a detached memtable while its disk segment is being written off-lock.
pub struct FlushingBatch {
    pub seg_id: u64,
    pub ids: Vec<String>,
    pub id_index: HashMap<String, usize>,
    pub sources: Vec<Vec<u8>>,
    pub versions: HashMap<String, i64>,
    pub seq_nos: HashMap<String, i64>,
    pub routing: HashMap<String, String>,
    pub killed: std::sync::RwLock<HashSet<String>>,
}

impl FlushingBatch {
    pub fn find_live(&self, id: &str) -> Option<usize> {
        let &pos = self.id_index.get(id)?;
        let killed = self.killed.read().unwrap_or_else(|e| e.into_inner());
        if killed.contains(id) { None } else { Some(pos) }
    }

    pub fn kill(&self, id: &str) -> bool {
        if !self.id_index.contains_key(id) {
            return false;
        }
        let mut killed = self.killed.write().unwrap_or_else(|e| e.into_inner());
        killed.insert(id.to_string())
    }

    pub fn live_count(&self) -> usize {
        let killed = self.killed.read().unwrap_or_else(|e| e.into_inner());
        self.ids.len().saturating_sub(killed.len())
    }

    pub fn killed_ids(&self) -> Vec<String> {
        self.killed
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

/// Result of reading a live document across memtable, in-flight flushing batches, and disk segments.
pub struct LiveDocRead {
    pub doc: Value,
    pub raw: Option<Vec<u8>>,
    pub version: i64,
    pub seq_no: i64,
    pub routing: Option<String>,
    pub ignored: Option<Vec<String>>,
}

impl Index {
    pub fn clear_raw_source(&mut self, id: &str) {
        if self.raw_sources.contains_key(id) {
            self.raw_sources.remove(id);
        }
    }

    pub fn retain_raw_source(&mut self, id: &str, raw: &[u8]) {
        let Some(doc) = self.docs.get(id) else { return };
        if serde_json::to_vec(doc).is_ok_and(|encoded| encoded == raw) {
            self.clear_raw_source(id);
        } else {
            self.raw_sources.insert(id.to_owned(), Arc::from(raw));
        }
    }

    /// Whether `other` is a copy of this index with no change since (the
    /// copy-on-write tables are still shared, the generations equal): a
    /// search of either gives the same answer.
    pub fn same_content(&self, other: &Index) -> bool {
        self.uuid == other.uuid
            && self.closed == other.closed
            && self.docs.same(&other.docs)
            && self.doc_values.same(&other.doc_values)
            && self.order.same(&other.order)
            && self.pending.same(&other.pending)
            && self.routing.same(&other.routing)
            && self.doc_ignored.same(&other.doc_ignored)
            && self.versions.same(&other.versions)
            && self.raw_sources.same(&other.raw_sources)
            && self.seq_nos.same(&other.seq_nos)
            && self.mappings.generation() == other.mappings.generation()
            && self.settings.generation() == other.settings.generation()
            && self.field_types.generation() == other.field_types.generation()
            && self.aliases.generation() == other.aliases.generation()
    }

    /// Minimal index used where OpenSearch only needs the mapping machinery
    /// (for example validating an alias filter query).
    pub fn skeleton(name: &str) -> Self {
        Index {
            name: name.to_string(),
            uuid: String::new(),
            creation_date: 0,
            mappings: Value::Object(Map::new()).into(),
            settings: Map::new().into(),
            docs: Default::default(),
            order: Vec::new().into(),
            field_types: HashMap::new().into(),
            closed: false,
            aliases: Map::new().into(),
            mapping_version: 0,
            pending: Default::default(),
            routing: HashMap::new().into(),
            seg_gen: 0,
            deletes: 0,
            data_stream: String::new(),
            verified: false,
            index_total: 0,
            delete_total: 0,
            force_merged: false,
            doc_values: Default::default(),
            doc_ignored: HashMap::new().into(),
            versions: HashMap::new().into(),
            seq_nos: SeqNos::default(),
            raw_sources: HashMap::new().into(),
            searcher: Default::default(),
            inverted: Default::default(),
            knn_index: Default::default(),
            segments: Default::default(),
            flushing: Vec::new(),
            memtable_bytes: 0,
        }
    }

    pub fn has_live_doc(&self, id: &str) -> bool {
        self.docs.contains_key(id)
            || self.flushing.iter().rev().any(|b| b.find_live(id).is_some())
            || self.segments.find_live(id).is_some()
    }

    pub fn live_doc_count(&self) -> usize {
        let flushing_live: usize = self.flushing.iter().map(|b| b.live_count()).sum();
        self.docs.len() + flushing_live + self.segments.live_count()
    }

    pub fn visible_doc_count(&self) -> usize {
        let mem_vis = self.docs.len().saturating_sub(self.pending.len());
        mem_vis + self.segments.visible_live_count()
    }

    /// Returns the document's current version across memtable, in-flight flushes, and segments (0 if never seen).
    pub fn current_version(&self, id: &str) -> i64 {
        if let Some(&v) = self.versions.get(id) {
            return v;
        }
        if self.docs.contains_key(id) {
            return 1;
        }
        for b in self.flushing.iter().rev() {
            if b.find_live(id).is_some() {
                return b.versions.get(id).copied().unwrap_or(1);
            }
        }
        if let Some((seg, d)) = self.segments.find_live(id) {
            return seg.version(d);
        }
        0
    }

    /// Returns the document's current seq_no across memtable, in-flight flushes, and segments.
    pub fn current_seq_no(&self, id: &str) -> Option<i64> {
        if let Some(&s) = self.seq_nos.get(id) {
            return Some(s);
        }
        for b in self.flushing.iter().rev() {
            if b.find_live(id).is_some() {
                return b.seq_nos.get(id).copied();
            }
        }
        if let Some((seg, d)) = self.segments.find_live(id) {
            return seg.read_seq_no(d).ok();
        }
        None
    }

    /// Returns the document's stored routing across memtable, in-flight flushes, and segments.
    pub fn current_routing(&self, id: &str) -> Option<String> {
        if let Some(r) = self.routing.get(id) {
            if !r.is_empty() {
                return Some(r.clone());
            }
        }
        for b in self.flushing.iter().rev() {
            if b.find_live(id).is_some() {
                if let Some(r) = b.routing.get(id) {
                    if !r.is_empty() {
                        return Some(r.clone());
                    }
                }
                return None;
            }
        }
        if let Some((seg, d)) = self.segments.find_live(id) {
            return seg.routing(d).filter(|r| !r.is_empty()).map(str::to_string);
        }
        None
    }

    /// Reads a live document (with raw source if available, version, seq_no, routing, ignored fields)
    /// across memtable, in-flight flushes (realtime only), and disk segments.
    pub fn read_live_doc(&self, id: &str, realtime: bool) -> Option<LiveDocRead> {
        if let Some(doc) = self.docs.get(id) {
            if !realtime && self.pending.contains(id) {
                return None;
            }
            return Some(LiveDocRead {
                doc: doc.clone(),
                raw: self.raw_sources.get(id).map(|b| b.to_vec()),
                version: self.versions.get(id).copied().unwrap_or(1),
                seq_no: self.seq_nos.get(id).copied().unwrap_or(0),
                routing: self.routing.get(id).filter(|r| !r.is_empty()).cloned(),
                ignored: self.doc_ignored.get(id).cloned(),
            });
        }
        if realtime {
            for b in self.flushing.iter().rev() {
                if let Some(pos) = b.find_live(id) {
                    let raw = b.sources[pos].clone();
                    let doc: Value = serde_json::from_slice(&raw).ok()?;
                    return Some(LiveDocRead {
                        doc,
                        raw: Some(raw),
                        version: b.versions.get(id).copied().unwrap_or(1),
                        seq_no: b.seq_nos.get(id).copied().unwrap_or(0),
                        routing: b.routing.get(id).filter(|r| !r.is_empty()).cloned(),
                        ignored: None,
                    });
                }
            }
        }
        let seg_hit = if realtime {
            self.segments.find_live(id)
        } else {
            self.segments.find_live_visible(id)
        };
        if let Some((seg, d)) = seg_hit {
            let raw = seg.read_source_bytes(d).ok()?;
            let doc: Value = serde_json::from_slice(&raw).ok()?;
            return Some(LiveDocRead {
                doc,
                raw: Some(raw),
                version: seg.version(d),
                seq_no: seg.read_seq_no(d).unwrap_or(0),
                routing: seg.routing(d).filter(|r| !r.is_empty()).map(str::to_string),
                ignored: None,
            });
        }
        None
    }

    /// Marks `id` dead in any in-flight flushing batch and any disk segment.
    pub fn kill_disk_doc(&self, id: &str) -> bool {
        let mut killed = false;
        for b in &self.flushing {
            if b.kill(id) {
                killed = true;
            }
        }
        if self.segments.kill_id(id) {
            killed = true;
        }
        killed
    }

    /// Batched version of [`kill_disk_doc`] persisting each modified segment's `live.bits` once.
    #[allow(dead_code)]
    pub fn kill_disk_docs<S: AsRef<str>>(&self, ids: &[S]) -> usize {
        let mut killed = 0usize;
        for b in &self.flushing {
            for id in ids {
                if b.kill(id.as_ref()) {
                    killed += 1;
                }
            }
        }
        killed + self.segments.kill_ids(ids)
    }

    pub fn is_hidden(&self) -> bool {
        match find_setting(&self.settings, "hidden") {
            Some(v) => settings_value_string(v) == "true",
            None => false,
        }
    }

    pub fn block_on(&self, name: &str) -> bool {
        match find_setting(&self.settings, &format!("blocks.{}", name)) {
            Some(v) => settings_value_string(v) == "true",
            None => false,
        }
    }

    #[allow(dead_code)]
    pub fn refresh_disabled(&self) -> bool {
        match find_setting(&self.settings, "refresh_interval") {
            Some(v) => settings_value_string(v) == "-1",
            None => false,
        }
    }

    pub fn num_shards(&self) -> i64 {
        setting_int(&self.settings, "number_of_shards").unwrap_or(1)
    }

    pub fn num_replicas(&self) -> i64 {
        setting_int(&self.settings, "number_of_replicas").unwrap_or(1)
    }

    pub fn store_bytes(&self) -> i64 {
        let seg_bytes = self.segments.disk_bytes() as i64;
        let mem_docs = self.docs.len();
        if seg_bytes > 0 {
            return seg_bytes + (mem_docs as i64) * 64;
        }
        let n = self.live_doc_count();
        if n == 0 {
            return 0;
        }
        n as i64 * 64 + 64
    }

    pub fn ensure_field_types(&mut self) {
        let mut fresh = HashMap::new();
        if let Some(mappings) = self.mappings.as_object() {
            build_field_types(mappings, "", &mut fresh);
        }
        *self.field_types = fresh;
    }
}

#[derive(Clone)]
pub struct DataStreamInfo {
    pub name: String,
    pub backing_indices: Vec<String>,
    pub generation: i64,
    pub timestamp_field: String,
    pub template: String,
}

pub struct Store {
    pub indices: HashMap<String, Index>,
    pub counter: i64,
    pub state_version: i64,
    pub cluster_persistent: Tracked<Map<String, Value>>,
    pub cluster_transient: Map<String, Value>,
    pub legacy_templates: Tracked<HashMap<String, Map<String, Value>>>,
    pub composable_templates: Tracked<HashMap<String, Map<String, Value>>>,
    pub component_templates: Tracked<HashMap<String, Map<String, Value>>>,
    pub data_streams: Tracked<HashMap<String, DataStreamInfo>>,
    pub pipelines: Tracked<HashMap<String, Map<String, Value>>>,
    pub search_pipelines: Tracked<HashMap<String, Map<String, Value>>>,
    pub scripts: Tracked<HashMap<String, Map<String, Value>>>,
    pub snapshot_repos: Tracked<HashMap<String, Value>>,
    pub ism_policies: Tracked<HashMap<String, Value>>,
    pub ism_managed: Tracked<HashMap<String, Map<String, Value>>>,
    pub ccr_tasks: HashMap<String, crate::http::ccr::CcrTask>,
    pub sec_roles: Tracked<HashMap<String, Value>>,
    pub sec_role_mappings: Tracked<HashMap<String, Value>>,
    pub sec_users: Tracked<HashMap<String, Value>>,
    pub alert_monitors: Tracked<HashMap<String, crate::http::alerting::AlertMonitorRecord>>,
    pub alert_history: Tracked<HashMap<String, crate::http::alerting::AlertRecord>>,
    pub scrolls: HashMap<String, ScrollState>,
    pub scroll_counter: u64,
    pub pits: HashMap<String, PitState>,
    pub pit_counter: u64,
    pub alloc_overrides: HashMap<String, HashMap<usize, crate::cluster::allocation::AllocationOverride>>,
    pub added_replicas: HashSet<String>,
    pub last_alloc: HashMap<String, crate::cluster::allocation::IndexAllocation>,
    pub shard_primary_terms: HashMap<String, HashMap<usize, i64>>,
    pub doc_primary_terms: HashMap<String, HashMap<String, i64>>,
    pub weighted_init: bool,
    pub weighted_version: i64,
    pub weighted_attr: String,
    pub weighted_weights: HashMap<String, f64>,
    pub decom_attr: String,
    pub decom_value: String,
    pub decom_status: String,
    pub decom_req_id: String,
}

impl Store {
    pub fn new() -> Self {
        Store {
            indices: HashMap::new(),
            counter: 0,
            state_version: 1,
            cluster_persistent: Map::new().into(),
            cluster_transient: Map::new(),
            legacy_templates: HashMap::new().into(),
            composable_templates: HashMap::new().into(),
            component_templates: HashMap::new().into(),
            data_streams: HashMap::new().into(),
            pipelines: HashMap::new().into(),
            search_pipelines: HashMap::new().into(),
            scripts: HashMap::new().into(),
            snapshot_repos: HashMap::new().into(),
            ism_policies: HashMap::new().into(),
            ism_managed: HashMap::new().into(),
            ccr_tasks: HashMap::new(),
            sec_roles: HashMap::new().into(),
            sec_role_mappings: HashMap::new().into(),
            sec_users: HashMap::new().into(),
            alert_monitors: HashMap::new().into(),
            alert_history: HashMap::new().into(),
            scrolls: HashMap::new(),
            scroll_counter: 0,
            pits: HashMap::new(),
            pit_counter: 0,
            alloc_overrides: HashMap::new(),
            added_replicas: HashSet::new(),
            last_alloc: HashMap::new(),
            shard_primary_terms: HashMap::new(),
            doc_primary_terms: HashMap::new(),
            weighted_init: false,
            weighted_version: -1,
            weighted_attr: String::new(),
            weighted_weights: HashMap::new(),
            decom_attr: String::new(),
            decom_value: String::new(),
            decom_status: String::new(),
            decom_req_id: String::new(),
        }
    }

    pub fn doc_primary_term(&self, index: &str, id: &str) -> i64 {
        self.doc_primary_terms
            .get(index)
            .and_then(|m| m.get(id))
            .copied()
            .filter(|&t| t > 0)
            .unwrap_or(1)
    }

    pub fn set_doc_primary_term(&mut self, index: &str, id: &str, term: i64) {
        if term == 1 {
            if let Some(m) = self.doc_primary_terms.get_mut(index) {
                m.remove(id);
            }
            return;
        }
        self.doc_primary_terms
            .entry(index.to_string())
            .or_default()
            .insert(id.to_string(), term);
    }

    pub fn shard_primary_term(&self, index: &str, shard: usize) -> i64 {
        self.shard_primary_terms
            .get(index)
            .and_then(|m| m.get(&shard))
            .copied()
            .filter(|&t| t > 0)
            .unwrap_or(1)
    }

    pub fn bump_shard_primary_term(&mut self, index: &str, shard: usize) -> i64 {
        let next = self.shard_primary_term(index, shard) + 1;
        self.shard_primary_terms
            .entry(index.to_string())
            .or_default()
            .insert(shard, next);
        next
    }

    pub fn next_id(&mut self) -> String {
        self.counter += 1;
        format!("{:020x}", self.counter)
    }

    pub fn bump_state(&mut self) {
        self.state_version += 1;
    }

    /// Removes an index from the store and deletes any on-disk segment files for it.
    pub fn remove_index(&mut self, name: &str) -> Option<Index> {
        let mut removed = self.indices.remove(name)?;
        removed.segments.delete_from_disk();
        removed.flushing.clear();
        Some(removed)
    }

    /// Creates a lightweight search-only Store view replacing selected indices (used for
    /// hydrating disk-backed segments when a query falls back to the general evaluator).
    pub fn clone_for_search(&self, replacements: HashMap<String, Index>) -> Store {
        let mut indices = self.indices.clone();
        for (name, idx) in replacements {
            indices.insert(name, idx);
        }
        Store {
            indices,
            counter: self.counter,
            state_version: self.state_version,
            cluster_persistent: self.cluster_persistent.clone(),
            cluster_transient: self.cluster_transient.clone(),
            legacy_templates: self.legacy_templates.clone(),
            composable_templates: self.composable_templates.clone(),
            component_templates: self.component_templates.clone(),
            data_streams: self.data_streams.clone(),
            pipelines: self.pipelines.clone(),
            search_pipelines: self.search_pipelines.clone(),
            scripts: self.scripts.clone(),
            snapshot_repos: self.snapshot_repos.clone(),
            ism_policies: self.ism_policies.clone(),
            ism_managed: self.ism_managed.clone(),
            ccr_tasks: HashMap::new(),
            sec_roles: self.sec_roles.clone(),
            sec_role_mappings: self.sec_role_mappings.clone(),
            sec_users: self.sec_users.clone(),
            alert_monitors: self.alert_monitors.clone(),
            alert_history: self.alert_history.clone(),
            scrolls: HashMap::new(),
            scroll_counter: 0,
            pits: HashMap::new(),
            pit_counter: 0,
            alloc_overrides: self.alloc_overrides.clone(),
            added_replicas: self.added_replicas.clone(),
            last_alloc: self.last_alloc.clone(),
            shard_primary_terms: self.shard_primary_terms.clone(),
            doc_primary_terms: self.doc_primary_terms.clone(),
            weighted_init: self.weighted_init,
            weighted_version: self.weighted_version,
            weighted_attr: self.weighted_attr.clone(),
            weighted_weights: self.weighted_weights.clone(),
            decom_attr: self.decom_attr.clone(),
            decom_value: self.decom_value.clone(),
            decom_status: self.decom_status.clone(),
            decom_req_id: self.decom_req_id.clone(),
        }
    }
}

pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

static UUID_STATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0x9E3779B97F4A7C15);

/// Starts the uuid sequence elsewhere (a restarted node must not hand out the uuids
/// of indices it created before).
pub fn reseed_uuid(seed: u64) {
    UUID_STATE.store(seed | 1, std::sync::atomic::Ordering::Relaxed);
}

pub fn random_uuid() -> String {
    use std::sync::atomic::Ordering;
    let mut bytes = [0u8; 16];
    let mut x = UUID_STATE.fetch_add(0x9E3779B97F4A7C15, Ordering::Relaxed);
    for chunk in bytes.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        for (i, b) in chunk.iter_mut().enumerate() {
            *b = (x >> (i * 8)) as u8;
        }
    }
    let hex: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn build_field_types(mappings: &Map<String, Value>, prefix: &str, out: &mut HashMap<String, String>) {
    let props = match mappings.get("properties").and_then(|p| p.as_object()) {
        Some(p) => p,
        None => return,
    };
    for (name, raw) in props {
        let def = match raw.as_object() {
            Some(d) => d,
            None => continue,
        };
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{}.{}", prefix, name)
        };
        if let Some(t) = def.get("type").and_then(|v| v.as_str()) {
            out.insert(path.clone(), t.to_string());
        }
        if let Some(fields) = def.get("fields").and_then(|f| f.as_object()) {
            for (fname, fraw) in fields {
                if let Some(ft) = fraw.get("type").and_then(|v| v.as_str()) {
                    out.insert(format!("{}.{}", path, fname), ft.to_string());
                }
            }
        }
        build_field_types(def, &path, out);
    }
}
