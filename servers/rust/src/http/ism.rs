//! `/_plugins/_ism` Index State Management (ISM) endpoints.

use std::collections::{HashMap, HashSet};

use axum::response::Response;
use serde_json::{json, Map, Value};

use crate::errors::{err_response, json_response, ApiError};
use crate::http::method_not_allowed;
use crate::http::shared::{resolve_spec2, ResolveOpts2};
use crate::http::Req;
use crate::jsonv::to_f64;
use crate::model::{now_millis, Index, Store};

pub fn handle(store: &mut Store, req: &Req, segs: &[String]) -> Response {
    let Some(action) = segs.get(1).map(String::as_str) else {
        return err_response(ApiError::bad("missing ISM action"));
    };
    match action {
        "policies" => {
            if segs.len() == 2 {
                if req.method != "GET" {
                    return method_not_allowed(req, &["GET"]);
                }
                return list_policies(store);
            }
            let id = &segs[2];
            match req.method.as_str() {
                "GET" => get_policy(store, id),
                "PUT" => put_policy(store, req, id),
                "DELETE" => delete_policy(store, id),
                _ => method_not_allowed(req, &["GET", "PUT", "DELETE"]),
            }
        }
        "add" => {
            if req.method != "POST" {
                return method_not_allowed(req, &["POST"]);
            }
            let target = segs.get(2).map(String::as_str).unwrap_or("");
            add_policy(store, req, target)
        }
        "remove" => {
            if req.method != "POST" {
                return method_not_allowed(req, &["POST"]);
            }
            let target = segs.get(2).map(String::as_str).unwrap_or("");
            remove_policy(store, target)
        }
        "change_policy" => {
            if req.method != "POST" {
                return method_not_allowed(req, &["POST"]);
            }
            let target = segs.get(2).map(String::as_str).unwrap_or("");
            change_policy(store, req, target)
        }
        "explain" => {
            if req.method != "GET" {
                return method_not_allowed(req, &["GET"]);
            }
            let target = segs.get(2).map(String::as_str).unwrap_or("*");
            explain(store, target)
        }
        "execute" => {
            if req.method != "POST" {
                return method_not_allowed(req, &["POST"]);
            }
            execute(store)
        }
        other => err_response(ApiError::bad(&format!(
            "unsupported ISM endpoint [{}]",
            other
        ))),
    }
}

fn parse_body(req: &Req) -> Result<Map<String, Value>, ApiError> {
    let trimmed = req
        .body
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|i| &req.body[i..])
        .unwrap_or(&[]);
    if trimmed.is_empty() {
        return Ok(Map::new());
    }
    serde_json::from_slice(trimmed)
        .map_err(|e| ApiError::new("json_parse_exception", &format!("Failed to parse body: {}", e), 400))
}

fn validate_policy(body: &Map<String, Value>) -> Result<Map<String, Value>, ApiError> {
    let Some(pol) = body.get("policy").and_then(Value::as_object) else {
        return Err(ApiError::bad("policy object is required"));
    };
    let def_state = pol
        .get("default_state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if def_state.is_empty() {
        return Err(ApiError::bad("policy.default_state is required"));
    }
    let Some(states) = pol.get("states").and_then(Value::as_array) else {
        return Err(ApiError::bad("policy.states must be a non-empty array"));
    };
    if states.is_empty() {
        return Err(ApiError::bad("policy.states must be a non-empty array"));
    }
    let mut seen = HashSet::new();
    for rs in states {
        let Some(st) = rs.as_object() else {
            return Err(ApiError::bad("each ISM state must be an object"));
        };
        let name = st.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if name.is_empty() {
            return Err(ApiError::bad("each ISM state must have a name"));
        }
        if !seen.insert(name.to_string()) {
            return Err(ApiError::bad(&format!(
                "duplicate ISM state name [{}]",
                name
            )));
        }
    }
    if !seen.contains(def_state) {
        return Err(ApiError::bad(&format!(
            "default_state [{}] not found in states",
            def_state
        )));
    }
    Ok(pol.clone())
}

fn put_policy(store: &mut Store, req: &Req, id: &str) -> Response {
    let body = match parse_body(req) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    let mut pol = match validate_policy(&body) {
        Ok(p) => p,
        Err(e) => return err_response(e),
    };
    let (exists, version, seq_no) = match store.ism_policies.get(id) {
        Some(ex) => {
            let v = ex.get("_version").and_then(Value::as_i64).unwrap_or(1) + 1;
            let s = ex.get("_seq_no").and_then(Value::as_i64).unwrap_or(0) + 1;
            (true, v, s)
        }
        None => (false, 1, 0),
    };
    pol.insert("policy_id".to_string(), Value::String(id.to_string()));
    pol.insert("last_updated_time".to_string(), json!(now_millis()));
    let rec = json!({
        "_id": id,
        "_version": version,
        "_seq_no": seq_no,
        "_primary_term": 1,
        "policy": Value::Object(pol),
    });
    store.ism_policies.insert(id.to_string(), rec.clone());
    store.state_version += 1;
    json_response(if exists { 200 } else { 201 }, rec)
}

fn get_policy(store: &Store, id: &str) -> Response {
    match store.ism_policies.get(id) {
        Some(rec) => json_response(200, rec.clone()),
        None => err_response(ApiError::new(
            "resource_not_found_exception",
            &format!("Policy [{}] not found", id),
            404,
        )),
    }
}

fn list_policies(store: &Store) -> Response {
    let mut keys: Vec<&String> = store.ism_policies.keys().collect();
    keys.sort();
    let out: Vec<Value> = keys.into_iter().map(|k| store.ism_policies[k].clone()).collect();
    let total = out.len();
    json_response(200, json!({"policies": out, "total_policies": total}))
}

fn delete_policy(store: &mut Store, id: &str) -> Response {
    if store.ism_policies.remove(id).is_none() {
        return err_response(ApiError::new(
            "resource_not_found_exception",
            &format!("Policy [{}] not found", id),
            404,
        ));
    }
    store.state_version += 1;
    json_response(200, json!({"_id": id, "result": "deleted"}))
}

fn wildcard_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn auto_attach(store: &mut Store, idx_name: &str) {
    if store.ism_managed.contains_key(idx_name) {
        return;
    }
    let mut best: Option<(i64, String, String)> = None;
    for (pid, rec) in &store.ism_policies {
        let Some(pol) = rec.get("policy").and_then(Value::as_object) else {
            continue;
        };
        let Some(tmpls) = pol.get("ism_template").and_then(Value::as_array) else {
            continue;
        };
        let def_state = pol
            .get("default_state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        for rt in tmpls {
            let Some(tm) = rt.as_object() else { continue };
            let pri = tm.get("priority").and_then(Value::as_i64).unwrap_or(0);
            if let Some(pats) = tm.get("index_patterns").and_then(Value::as_array) {
                for rp in pats {
                    if let Some(pat) = rp.as_str() {
                        if wildcard_match(pat, idx_name)
                            && best.as_ref().is_none_or(|(bp, _, _)| pri > *bp)
                        {
                            best = Some((pri, pid.clone(), def_state.clone()));
                        }
                    }
                }
            }
        }
    }
    if let Some((_, pid, state)) = best {
        let mut m = Map::new();
        m.insert("policy_id".into(), Value::String(pid));
        m.insert("state".into(), Value::String(state));
        m.insert("enabled".into(), Value::Bool(true));
        m.insert("start_time".into(), json!(now_millis()));
        store.ism_managed.insert(idx_name.to_string(), m);
    }
}

fn resolve_ism_indices(store: &Store, target: &str) -> Result<Vec<String>, ApiError> {
    let opts = ResolveOpts2 {
        expand: Some(HashMap::from([
            ("open".to_string(), true),
            ("closed".to_string(), true),
        ])),
        ignore_unavailable: false,
        allow_no_indices: Some(true),
        reject_alias: false,
        closed_error: false,
        empty_expression_errors: false,
    };
    resolve_spec2(store, target, &opts)
}

fn add_policy(store: &mut Store, req: &Req, target: &str) -> Response {
    let body = match parse_body(req) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    let policy_id = body
        .get("policy_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if policy_id.is_empty() {
        return err_response(ApiError::bad("policy_id is required"));
    }
    let Some(rec) = store.ism_policies.get(&policy_id) else {
        return err_response(ApiError::new(
            "resource_not_found_exception",
            &format!("Policy [{}] not found", policy_id),
            404,
        ));
    };
    let def_state = rec
        .get("policy")
        .and_then(|p| p.get("default_state"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let names = match resolve_ism_indices(store, target) {
        Ok(n) => n,
        Err(e) => return err_response(e),
    };
    let mut updated = 0usize;
    let mut failed = Vec::new();
    for name in names {
        if store.ism_managed.contains_key(&name) {
            let uuid = store
                .indices
                .get(&name)
                .map(|i| i.uuid.clone())
                .unwrap_or_default();
            failed.push(json!({
                "index_name": name,
                "index_uuid": uuid,
                "reason": "This index already has a policy, use the update policy API to update index policies"
            }));
            continue;
        }
        let mut m = Map::new();
        m.insert("policy_id".into(), Value::String(policy_id.clone()));
        m.insert("state".into(), Value::String(def_state.clone()));
        m.insert("enabled".into(), Value::Bool(true));
        m.insert("start_time".into(), json!(now_millis()));
        store.ism_managed.insert(name, m);
        updated += 1;
    }
    json_response(
        200,
        json!({
            "updated_indices": updated,
            "failures": !failed.is_empty(),
            "failed_indices": failed,
        }),
    )
}

fn remove_policy(store: &mut Store, target: &str) -> Response {
    let names = match resolve_ism_indices(store, target) {
        Ok(n) => n,
        Err(e) => return err_response(e),
    };
    let mut updated = 0usize;
    for name in names {
        if store.ism_managed.remove(&name).is_some() {
            updated += 1;
        }
    }
    json_response(
        200,
        json!({
            "updated_indices": updated,
            "failures": false,
            "failed_indices": [],
        }),
    )
}

fn change_policy(store: &mut Store, req: &Req, target: &str) -> Response {
    let body = match parse_body(req) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    let policy_id = body
        .get("policy_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if policy_id.is_empty() {
        return err_response(ApiError::bad("policy_id is required"));
    }
    let Some(rec) = store.ism_policies.get(&policy_id) else {
        return err_response(ApiError::new(
            "resource_not_found_exception",
            &format!("Policy [{}] not found", policy_id),
            404,
        ));
    };
    let state_name = body
        .get("state")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            rec.get("policy")
                .and_then(|p| p.get("default_state"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        });
    let names = match resolve_ism_indices(store, target) {
        Ok(n) => n,
        Err(e) => return err_response(e),
    };
    let mut updated = 0usize;
    for name in names {
        let mut m = Map::new();
        m.insert("policy_id".into(), Value::String(policy_id.clone()));
        m.insert("state".into(), Value::String(state_name.clone()));
        m.insert("enabled".into(), Value::Bool(true));
        m.insert("start_time".into(), json!(now_millis()));
        store.ism_managed.insert(name, m);
        updated += 1;
    }
    json_response(
        200,
        json!({
            "updated_indices": updated,
            "failures": false,
            "failed_indices": [],
        }),
    )
}

fn explain(store: &mut Store, target: &str) -> Response {
    let names = match resolve_ism_indices(store, target) {
        Ok(n) => n,
        Err(e) => return err_response(e),
    };
    let mut out = Map::new();
    let mut managed_count = 0usize;
    for name in names {
        auto_attach(store, &name);
        let uuid = store
            .indices
            .get(&name)
            .map(|i| i.uuid.clone())
            .unwrap_or_default();
        if let Some(m) = store.ism_managed.get(&name) {
            managed_count += 1;
            let pid = m.get("policy_id").and_then(Value::as_str).unwrap_or("");
            let st = m.get("state").and_then(Value::as_str).unwrap_or("");
            let start = m.get("start_time").cloned().unwrap_or(json!(0));
            out.insert(
                name.clone(),
                json!({
                    "index.plugins.index_state_management.policy_id": pid,
                    "index": name,
                    "index_uuid": uuid,
                    "policy_id": pid,
                    "state": {"name": st, "start_time": start},
                    "enabled": true,
                }),
            );
        } else {
            out.insert(
                name.clone(),
                json!({
                    "index.plugins.index_state_management.policy_id": Value::Null,
                    "index": name,
                    "index_uuid": uuid,
                    "policy_id": Value::Null,
                    "enabled": false,
                }),
            );
        }
    }
    out.insert("total_managed_indices".into(), json!(managed_count));
    json_response(200, Value::Object(out))
}

fn parse_duration_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let (num_s, mult) = if let Some(n) = s.strip_suffix("ms") {
        (n, 1i64)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1_000)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60_000)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3_600_000)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 86_400_000)
    } else {
        return None;
    };
    num_s.trim().parse::<f64>().ok().map(|f| (f * mult as f64) as i64)
}

fn conditions_met(cond: Option<&Map<String, Value>>, idx: &Index) -> bool {
    let Some(cond) = cond else {
        return true;
    };
    if cond.is_empty() {
        return true;
    }
    if let Some(min_docs) = cond.get("min_doc_count").and_then(to_f64) {
        let cur = (idx.docs.len() + idx.segments.live_count()) as f64;
        if cur < min_docs {
            return false;
        }
    }
    if let Some(age_str) = cond.get("min_index_age").and_then(Value::as_str) {
        if let Some(min_ms) = parse_duration_ms(age_str) {
            let created = idx
                .settings
                .get("creation_date")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(now_millis());
            if now_millis() - created < min_ms {
                return false;
            }
        }
    }
    true
}

fn execute(store: &mut Store) -> Response {
    let all_idx: Vec<String> = store.indices.keys().cloned().collect();
    for n in all_idx {
        auto_attach(store, &n);
    }
    let mut managed_names: Vec<String> = store.ism_managed.keys().cloned().collect();
    managed_names.sort();

    let mut executed = 0usize;
    let mut actions_run: Vec<String> = Vec::new();
    for name in managed_names {
        if !store.indices.contains_key(&name) {
            store.ism_managed.remove(&name);
            continue;
        }
        let Some(m) = store.ism_managed.get(&name).cloned() else {
            continue;
        };
        let pid = m.get("policy_id").and_then(Value::as_str).unwrap_or("");
        let cur_state_name = m.get("state").and_then(Value::as_str).unwrap_or("");
        let Some(cur_state) = store
            .ism_policies
            .get(pid)
            .and_then(|r| r.get("policy"))
            .and_then(|p| p.get("states"))
            .and_then(Value::as_array)
            .and_then(|states| {
                states.iter().find(|s| {
                    s.get("name").and_then(Value::as_str) == Some(cur_state_name)
                })
            })
            .cloned()
        else {
            continue;
        };

        executed += 1;
        let mut deleted = false;
        if let Some(acts) = cur_state.get("actions").and_then(Value::as_array) {
            for ra in acts {
                let Some(am) = ra.as_object() else { continue };
                for (act_name, raw_cfg) in am {
                    match act_name.as_str() {
                        "read_only" => {
                            if let Some(idx) = store.indices.get_mut(&name) {
                                idx.settings.insert("blocks.write".into(), json!("true"));
                            }
                            actions_run.push(format!("{}:read_only", name));
                        }
                        "read_write" => {
                            if let Some(idx) = store.indices.get_mut(&name) {
                                idx.settings.insert("blocks.write".into(), json!("false"));
                            }
                            actions_run.push(format!("{}:read_write", name));
                        }
                        "close" => {
                            if let Some(idx) = store.indices.get_mut(&name) {
                                idx.closed = true;
                            }
                            actions_run.push(format!("{}:close", name));
                        }
                        "open" => {
                            if let Some(idx) = store.indices.get_mut(&name) {
                                idx.closed = false;
                            }
                            actions_run.push(format!("{}:open", name));
                        }
                        "delete" => {
                            store.indices.remove(&name);
                            store.ism_managed.remove(&name);
                            deleted = true;
                            actions_run.push(format!("{}:delete", name));
                        }
                        "rollover" => {
                            if let Some(idx) = store.indices.get(&name) {
                                if conditions_met(raw_cfg.as_object(), idx) {
                                    actions_run.push(format!("{}:rollover", name));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if deleted {
                    break;
                }
            }
        }
        if deleted {
            continue;
        }
        if let Some(trans) = cur_state.get("transitions").and_then(Value::as_array) {
            for rt in trans {
                let Some(tm) = rt.as_object() else { continue };
                let next_state = tm
                    .get("state_name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let cond = tm.get("conditions").and_then(Value::as_object);
                if !next_state.is_empty()
                    && store
                        .indices
                        .get(&name)
                        .is_some_and(|idx| conditions_met(cond, idx))
                {
                    if let Some(ent) = store.ism_managed.get_mut(&name) {
                        ent.insert("state".into(), Value::String(next_state.to_string()));
                        ent.insert("start_time".into(), json!(now_millis()));
                    }
                    actions_run.push(format!("{}:transition->{}", name, next_state));
                    break;
                }
            }
        }
    }
    json_response(
        200,
        json!({
            "executed_indices": executed,
            "actions": actions_run,
        }),
    )
}
