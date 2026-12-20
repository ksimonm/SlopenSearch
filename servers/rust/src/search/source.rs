//! `_source` filtering and stored fields.

use super::fetch::*;
use crate::mapping::mapping_field_def;
use crate::model::Index;
use serde_json::{json, Map, Value};

pub(crate) fn mapping_source_spec(idx: &Index) -> Option<Value> {
    let src = idx.mappings.get("_source")?.as_object()?;
    let inc = src
        .get("includes")
        .or_else(|| src.get("include"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let exc = src
        .get("excludes")
        .or_else(|| src.get("exclude"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    Some(json!({"includes": inc, "excludes": exc}))
}

pub(crate) fn source_enabled_search(idx: &Index) -> bool {
    idx.mappings
        .get("_source")
        .and_then(|s| s.get("enabled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

pub(crate) fn stored_paths(idx: &Index, patterns: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(
        props: &Map<String, Value>,
        prefix: &str,
        patterns: &[String],
        out: &mut Vec<String>,
    ) {
        for (name, raw) in props {
            let Some(def) = raw.as_object() else { continue };
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{}.{}", prefix, name)
            };
            let matched = patterns.iter().any(|p| {
                p == "*"
                    || crate::resp::glob_match(p, &path)
                    || (p == &path)
            });
            if def.get("store").and_then(|v| v.as_bool()) == Some(true) && matched {
                out.push(path.clone());
            }
            if let Some(sub) = def.get("properties").and_then(|p| p.as_object()) {
                walk(sub, &path, patterns, out);
            }
        }
    }
    if let Some(props) = idx.mappings.get("properties").and_then(|p| p.as_object()) {
        walk(props, "", patterns, &mut out);
    }
    out
}

pub(crate) fn format_stored_value(ftype: &str, v: &Value) -> Value {
    format_doc_value(ftype, v, "")
}

pub(crate) fn format_stored(idx: &Index, field: &str, v: &Value) -> Value {
    let def = mapping_field_def(idx, field);
    let ftype = def
        .as_ref()
        .and_then(|d| d.get("type"))
        .and_then(|t| t.as_str())
        .unwrap_or("");
    if matches!(ftype, "date" | "date_nanos") {
        if let Some(s) = v.as_str() {
            if let Some(d) = def.as_ref() {
                if let Some(ms) = crate::mapping::fields::parse_date_any(d, s) {
                    return format_doc_value("date", &json!(ms), "");
                }
            }
        }
    }
    v.clone()
}

pub(crate) fn source_filter_patterns(spec: &Value) -> (Vec<String>, Vec<String>) {
    let mut includes: Vec<String> = Vec::new();
    let mut excludes: Vec<String> = Vec::new();
    match spec {
        Value::String(s) => {
            for p in s.split(',') {
                if !p.is_empty() {
                    includes.push(p.to_string());
                }
            }
        }
        Value::Array(a) => {
            for e in a {
                if let Some(s) = e.as_str() {
                    includes.push(s.to_string());
                }
            }
        }
        Value::Object(m) => {
            for key in ["includes", "include"] {
                if let Some(a) = m.get(key).and_then(|v| v.as_array()) {
                    for e in a {
                        if let Some(s) = e.as_str() {
                            includes.push(s.to_string());
                        }
                    }
                } else if let Some(s) = m.get(key).and_then(|v| v.as_str()) {
                    includes.push(s.to_string());
                }
            }
            for key in ["excludes", "exclude"] {
                if let Some(a) = m.get(key).and_then(|v| v.as_array()) {
                    for e in a {
                        if let Some(s) = e.as_str() {
                            excludes.push(s.to_string());
                        }
                    }
                } else if let Some(s) = m.get(key).and_then(|v| v.as_str()) {
                    excludes.push(s.to_string());
                }
            }
        }
        _ => {}
    }
    (includes, excludes)
}

/// `doc` with only the `spec`'s includes (every field when there are none)
/// less its excludes, as OpenSearch's XContentMapValues.filter: a pattern
/// names a path and everything under it, `*` matches any text (dots too), an
/// object or array that filters down to nothing is dropped from an array,
/// and kept under a key only when that key is itself included.
pub(crate) fn filter_source(doc: &Value, spec: &Value) -> Value {
    let (includes, excludes) = source_filter_patterns(spec);
    if excludes.is_empty() && (includes.is_empty() || includes.iter().any(|p| p == "*")) {
        return doc.clone();
    }
    let subtree = |ps: Vec<String>| ps.into_iter().flat_map(|p| [format!("{p}.*"), p]).collect();
    let f = SourceFilter { includes: subtree(includes.clone()), excludes: subtree(excludes) };
    match doc {
        Value::Object(m) => Value::Object(f.filter_map(m, "", includes.is_empty())),
        other => other.clone(),
    }
}

struct SourceFilter {
    includes: Vec<String>,
    excludes: Vec<String>,
}

/// Reads `text` with `pattern`, where only `*` is special: whether the
/// pattern matches all of it, and whether it matches a text that starts with it.
fn run_pattern(pattern: &[u8], text: &[u8]) -> (bool, bool) {
    if pattern.len() < 128 {
        return run_pattern_bits(pattern, text);
    }
    let n = pattern.len() + 1;
    let close_stars = |states: &mut [bool]| {
        for i in 0..pattern.len() {
            if states[i] && pattern[i] == b'*' {
                states[i + 1] = true;
            }
        }
    };
    let mut cur = vec![false; n];
    let mut next = vec![false; n];
    cur[0] = true;
    close_stars(&mut cur);
    for &c in text {
        next.fill(false);
        let mut alive = false;
        for i in 0..pattern.len() {
            if !cur[i] {
                continue;
            }
            if pattern[i] == b'*' {
                next[i] = true;
                alive = true;
            } else if pattern[i] == c {
                next[i + 1] = true;
                alive = true;
            }
        }
        if !alive {
            return (false, false);
        }
        close_stars(&mut next);
        std::mem::swap(&mut cur, &mut next);
    }
    (cur[pattern.len()], true)
}

/// [`run_pattern`] with the positions a match can be at as bits of a u128.
fn run_pattern_bits(pattern: &[u8], text: &[u8]) -> (bool, bool) {
    let mut stars = 0u128;
    for (i, &c) in pattern.iter().enumerate() {
        if c == b'*' {
            stars |= 1 << i;
        }
    }
    // a `*` at a position also lets the match move past it
    let close = |mut s: u128| {
        loop {
            let next = s | ((s & stars) << 1);
            if next == s {
                return s;
            }
            s = next;
        }
    };
    let mut cur = close(1);
    for &c in text {
        let mut next = cur & stars;
        for (i, &p) in pattern.iter().enumerate() {
            if p == c && cur & (1 << i) != 0 {
                next |= 1 << (i + 1);
            }
        }
        if next == 0 {
            return (false, false);
        }
        cur = close(next);
    }
    (cur & (1 << pattern.len()) != 0, true)
}

impl SourceFilter {
    /// Whether a pattern names `path`.
    fn matches(patterns: &[String], path: &str) -> bool {
        patterns.iter().any(|p| run_pattern(p.as_bytes(), path.as_bytes()).0)
    }

    /// Whether a pattern can name a path that starts with `path`.
    fn reaches(patterns: &[String], path: &str) -> bool {
        patterns.iter().any(|p| run_pattern(p.as_bytes(), path.as_bytes()).1)
    }

    /// Filters an object at `path`; `all` is whether everything in it is included.
    fn filter_map(&self, m: &Map<String, Value>, path: &str, all: bool) -> Map<String, Value> {
        let mut out = Map::new();
        for (key, v) in m {
            let p = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
            if !all && !Self::reaches(&self.includes, &p) {
                continue;
            }
            if Self::matches(&self.excludes, &p) {
                continue;
            }
            let included = all || Self::matches(&self.includes, &p);
            let mut inner = all;
            let under = || format!("{p}.");
            if included {
                if self.excludes.is_empty() || !Self::reaches(&self.excludes, &under()) {
                    out.insert(key.clone(), v.clone());
                    continue;
                }
                inner = true;
            }
            match v {
                Value::Object(child) => {
                    if !inner && !Self::reaches(&self.includes, &under()) {
                        continue;
                    }
                    let fm = self.filter_map(child, &p, inner);
                    if included || !fm.is_empty() {
                        out.insert(key.clone(), Value::Object(fm));
                    }
                }
                Value::Array(items) => {
                    let fl = self.filter_list(items, &p, inner);
                    if included || !fl.is_empty() {
                        out.insert(key.clone(), Value::Array(fl));
                    }
                }
                _ => {
                    if included {
                        out.insert(key.clone(), v.clone());
                    }
                }
            }
        }
        out
    }

    /// Filters an array at `path`, dropping what filters down to nothing. A
    /// value in it is kept only when everything is (`all`): an included key
    /// is filtered with `all`.
    fn filter_list(&self, items: &[Value], path: &str, all: bool) -> Vec<Value> {
        let mut out = Vec::new();
        let reached = all || Self::reaches(&self.includes, &format!("{path}."));
        for v in items {
            match v {
                Value::Object(m) => {
                    if !reached {
                        continue;
                    }
                    let fm = self.filter_map(m, path, all);
                    if !fm.is_empty() {
                        out.push(Value::Object(fm));
                    }
                }
                Value::Array(inner) => {
                    let fl = self.filter_list(inner, path, all);
                    if !fl.is_empty() {
                        out.push(Value::Array(fl));
                    }
                }
                _ => {
                    if all {
                        out.push(v.clone());
                    }
                }
            }
        }
        out
    }
}
