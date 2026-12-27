//! `/_plugins/_replication` Cross-Cluster Replication (CCR) endpoints.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::{json, Map, Value};

use crate::errors::{err_response, json_response, ApiError};
use crate::http::ccs_api::remote_clusters;
use crate::http::{dispatch, method_not_allowed, Req};
use crate::model::{now_millis, Store};

#[derive(Clone, Debug)]
pub struct CcrTask {
    pub follower_index: String,
    pub leader_alias: String,
    pub leader_index: String,
    pub status: String, // "SYNCING" or "PAUSED"
    pub reason: String,
    pub leader_checkpoint: i64,
    pub follower_checkpoint: i64,
    pub docs_synced: i64,
    pub last_synced_at: i64,
    pub known_ids: HashSet<String>,
}

pub fn handle(store: &mut Store, req: &Req, segs: &[String]) -> Response {
    // segs[0] == "_replication"
    if segs.len() < 2 {
        return err_response(ApiError::bad("missing replication action"));
    }
    if segs.len() == 2 && (segs[1] == "follower_stats" || segs[1] == "leader_stats") {
        if req.method != "GET" {
            return method_not_allowed(req, &["GET"]);
        }
        return ccr_stats(store);
    }
    if segs.len() < 3 {
        return err_response(ApiError::bad(
            "expected /_plugins/_replication/{follower}/{action}",
        ));
    }
    let follower = &segs[1];
    let action = segs[2].as_str();
    match action {
        "_start" => {
            if req.method != "PUT" {
                return method_not_allowed(req, &["PUT"]);
            }
            ccr_start(store, req, follower)
        }
        "_sync" => {
            if req.method != "POST" {
                return method_not_allowed(req, &["POST"]);
            }
            ccr_sync_endpoint(store, follower)
        }
        "_status" => {
            if req.method != "GET" {
                return method_not_allowed(req, &["GET"]);
            }
            ccr_status(store, follower)
        }
        "_pause" => {
            if req.method != "POST" {
                return method_not_allowed(req, &["POST"]);
            }
            ccr_pause(store, follower)
        }
        "_resume" => {
            if req.method != "POST" {
                return method_not_allowed(req, &["POST"]);
            }
            ccr_resume(store, follower)
        }
        "_stop" => {
            if req.method != "POST" {
                return method_not_allowed(req, &["POST"]);
            }
            ccr_stop(store, follower)
        }
        other => err_response(ApiError::bad(&format!(
            "unsupported replication action [{}]",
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
    serde_json::from_slice(trimmed).map_err(|e| {
        ApiError::new(
            "json_parse_exception",
            &format!("Failed to parse body: {}", e),
            400,
        )
    })
}

fn resolve_ccr_remote_from_map(
    remotes: &std::collections::BTreeMap<String, crate::http::ccs_api::RemoteClusterConfig>,
    alias: &str,
) -> Result<String, ApiError> {
    let Some(cfg) = remotes.get(alias) else {
        return Err(ApiError::new(
            "no_such_remote_cluster_exception",
            &format!("no such remote cluster: [{}]", alias),
            404,
        ));
    };
    if cfg.mode == "proxy" {
        if let Some((addr, _)) = crate::cluster::probe_remote(&cfg.proxy_address) {
            return Ok(addr);
        }
        if !cfg.proxy_address.is_empty() {
            return Ok(cfg.proxy_address.clone());
        }
    } else {
        for seed in &cfg.seeds {
            if let Some((addr, _)) = crate::cluster::probe_remote(seed) {
                return Ok(addr);
            }
        }
        if let Some(first) = cfg.seeds.first() {
            return Ok(first.clone());
        }
    }
    Err(ApiError::new(
        "connect_transport_exception",
        &format!("unable to resolve remote cluster [{}]", alias),
        500,
    ))
}

fn resolve_ccr_remote(store: &Store, alias: &str) -> Result<String, ApiError> {
    let remotes = remote_clusters(store);
    resolve_ccr_remote_from_map(&remotes, alias)
}

fn fetch_leader_hits_unlocked(
    remotes: &std::collections::BTreeMap<String, crate::http::ccs_api::RemoteClusterConfig>,
    leader_alias: &str,
    leader_index: &str,
) -> Result<Vec<Value>, ApiError> {
    let http_addr = resolve_ccr_remote_from_map(remotes, leader_alias)?;
    let _ = crate::cluster::remote_http_request(
        &http_addr,
        "POST",
        &format!("/{}/_refresh", leader_index),
        &[],
    );
    let search_body = serde_json::to_vec(&json!({
        "size": 10000,
        "seq_no_primary_term": true,
        "query": {"match_all": {}}
    }))
    .unwrap_or_default();
    let Some((code, raw_resp)) = crate::cluster::remote_http_request(
        &http_addr,
        "POST",
        &format!("/{}/_search", leader_index),
        &search_body,
    ) else {
        return Err(ApiError::new(
            "connect_transport_exception",
            &format!("failed to sync from remote [{}]", leader_alias),
            500,
        ));
    };
    if code >= 400 {
        return Err(ApiError::new(
            "replication_exception",
            &format!("leader search failed with HTTP {}", code),
            code,
        ));
    }
    let resp: Value = serde_json::from_slice(&raw_resp).unwrap_or(Value::Null);
    Ok(resp
        .get("hits")
        .and_then(|h| h.get("hits"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

fn apply_ccr_hits_locked(
    store: &mut Store,
    follower: &str,
    hits: &[Value],
) -> Result<(i64, i64, i64, i64), ApiError> {
    let Some(task) = store.ccr_tasks.get(follower).cloned() else {
        return Err(ApiError::new(
            "resource_not_found_exception",
            &format!("Replication not in progress for index:{}", follower),
            404,
        ));
    };
    if task.status == "PAUSED" {
        return Err(ApiError::new(
            "illegal_state_exception",
            &format!("Replication is paused for index [{}]", follower),
            400,
        ));
    }
    let mut bulk_buf = Vec::new();
    let mut seen_ids = HashSet::with_capacity(hits.len());
    let mut max_seq: i64 = -1;
    let mut synced: i64 = 0;

    for hit in hits {
        let Some(id) = hit.get("_id").and_then(Value::as_str) else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        seen_ids.insert(id.to_string());
        if let Some(sn) = hit.get("_seq_no").and_then(Value::as_i64) {
            if sn > max_seq {
                max_seq = sn;
            }
        }
        let src = hit.get("_source").cloned().unwrap_or_else(|| json!({}));
        let meta_line = json!({"index": {"_index": follower, "_id": id}}).to_string();
        let doc_line = src.to_string();
        bulk_buf.extend_from_slice(meta_line.as_bytes());
        bulk_buf.push(b'\n');
        bulk_buf.extend_from_slice(doc_line.as_bytes());
        bulk_buf.push(b'\n');
        synced += 1;
    }

    let mut to_delete: Vec<String> = task
        .known_ids
        .iter()
        .filter(|id| !seen_ids.contains(*id))
        .cloned()
        .collect();
    to_delete.sort();
    let mut deleted: i64 = 0;
    for id in to_delete {
        let meta_line = json!({"delete": {"_index": follower, "_id": id}}).to_string();
        bulk_buf.extend_from_slice(meta_line.as_bytes());
        bulk_buf.push(b'\n');
        deleted += 1;
    }

    if let Some(idx) = store.indices.get_mut(follower) {
        idx.settings.insert("blocks.write".into(), json!("false"));
    }
    if !bulk_buf.is_empty() {
        let breq = internal_req(
            "POST",
            "/_bulk",
            vec![("refresh".into(), "true".into())],
            bulk_buf,
        );
        let _ = dispatch(store, &breq);
    } else {
        let rreq = internal_req("POST", &format!("/{}/_refresh", follower), vec![], vec![]);
        let _ = dispatch(store, &rreq);
    }
    if let Some(idx) = store.indices.get_mut(follower) {
        idx.settings.insert("blocks.write".into(), json!("true"));
    }

    let (mut leader_cp, mut follower_cp) = (0i64, 0i64);
    if let Some(t) = store.ccr_tasks.get_mut(follower) {
        if max_seq >= 0 {
            t.leader_checkpoint = max_seq;
            t.follower_checkpoint = max_seq;
        }
        t.docs_synced = synced;
        t.last_synced_at = now_millis();
        t.known_ids = seen_ids;
        leader_cp = t.leader_checkpoint;
        follower_cp = t.follower_checkpoint;
    }
    Ok((synced, deleted, leader_cp, follower_cp))
}

/// Runs CCR `_start` and `_sync` executing remote leader probes and searches
/// completely outside the global `store` write lock.
pub fn try_handle_shared(shared: &crate::http::Shared, req: &Req) -> Option<Response> {
    let path = req.path.trim_matches('/');
    let segs: Vec<String> = path.split('/').map(crate::http::path_decode).collect();
    let [p0, p1, follower, action] = segs.as_slice() else {
        return None;
    };
    if p0 != "_plugins" || p1 != "_replication" {
        return None;
    }
    match (req.method.as_str(), action.as_str()) {
        ("PUT", "_start") => {
            let body = match parse_body(req) {
                Ok(b) => b,
                Err(e) => return Some(err_response(e)),
            };
            let leader_alias = body
                .get("leader_alias")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let leader_index = body
                .get("leader_index")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if leader_alias.is_empty() || leader_index.is_empty() {
                return Some(err_response(ApiError::bad(
                    "leader_alias and leader_index are required",
                )));
            }
            let remotes = {
                let guard = shared.read().unwrap_or_else(|e| e.into_inner());
                remote_clusters(&guard)
            };
            let http_addr = match resolve_ccr_remote_from_map(&remotes, &leader_alias) {
                Ok(a) => a,
                Err(e) => return Some(err_response(e)),
            };
            let Some((code, raw_meta)) = crate::cluster::remote_http_request(
                &http_addr,
                "GET",
                &format!("/{}", leader_index),
                &[],
            ) else {
                return Some(err_response(ApiError::new(
                    "connect_transport_exception",
                    &format!("failed to connect to remote [{}]", leader_alias),
                    500,
                )));
            };
            if code == 404 {
                return Some(err_response(ApiError::new(
                    "index_not_found_exception",
                    &format!("no such leader index [{}:{}]", leader_alias, leader_index),
                    404,
                )));
            }
            if code >= 400 {
                return Some(err_response(ApiError::new(
                    "replication_exception",
                    &format!("leader returned HTTP {} for index [{}]", code, leader_index),
                    code,
                )));
            }
            let meta: Value = serde_json::from_slice(&raw_meta).unwrap_or(Value::Null);
            let hits = match fetch_leader_hits_unlocked(&remotes, &leader_alias, &leader_index) {
                Ok(h) => h,
                Err(e) => return Some(err_response(e)),
            };
            let (resp, sync_tok) = {
                let mut store = shared.write().unwrap_or_else(|e| e.into_inner());
                let persist = crate::storage::enabled();
                if persist && crate::storage::failed() {
                    return Some(err_response(ApiError::new(
                        "io_exception",
                        "Storage journal is unavailable",
                        503,
                    )));
                }
                if !store.indices.contains_key(follower) {
                    let mut create_body = Map::new();
                    if let Some(idx_meta) = meta.get(&leader_index).and_then(Value::as_object) {
                        if let Some(m) = idx_meta.get("mappings").and_then(Value::as_object) {
                            if !m.is_empty() {
                                create_body.insert("mappings".into(), Value::Object(m.clone()));
                            }
                        }
                        if let Some(idx_set) = idx_meta
                            .get("settings")
                            .and_then(|s| s.get("index"))
                            .and_then(Value::as_object)
                        {
                            let mut user_set = Map::new();
                            if let Some(ns) = idx_set.get("number_of_shards") {
                                user_set.insert("number_of_shards".into(), ns.clone());
                            }
                            if let Some(nr) = idx_set.get("number_of_replicas") {
                                user_set.insert("number_of_replicas".into(), nr.clone());
                            }
                            if !user_set.is_empty() {
                                create_body.insert("settings".into(), Value::Object(user_set));
                            }
                        }
                    }
                    let raw_create =
                        serde_json::to_vec(&Value::Object(create_body)).unwrap_or_default();
                    let creq = internal_req("PUT", &format!("/{}", follower), vec![], raw_create);
                    let cresp = dispatch(&mut store, &creq);
                    if cresp.status().as_u16() >= 400 {
                        return Some(cresp);
                    }
                }
                if let Some(idx) = store.indices.get_mut(follower) {
                    idx.settings.insert("blocks.write".into(), json!("true"));
                }
                store.ccr_tasks.insert(
                    follower.to_string(),
                    CcrTask {
                        follower_index: follower.to_string(),
                        leader_alias,
                        leader_index,
                        status: "SYNCING".to_string(),
                        reason: "User initiated".to_string(),
                        leader_checkpoint: 0,
                        follower_checkpoint: 0,
                        docs_synced: 0,
                        last_synced_at: 0,
                        known_ids: HashSet::new(),
                    },
                );
                if let Err(e) = apply_ccr_hits_locked(&mut store, follower, &hits) {
                    return Some(err_response(e));
                }
                let tok = if persist {
                    match crate::storage::record_request(&mut store) {
                        Ok(t) => t,
                        Err(_) => {
                            return Some(err_response(ApiError::new(
                                "io_exception",
                                "Storage journal is unavailable",
                                503,
                            )));
                        }
                    }
                } else {
                    None
                };
                (json_response(200, json!({"acknowledged": true})), tok)
            };
            if let Some(tok) = sync_tok {
                if crate::storage::sync_to(tok).is_err() {
                    return Some(err_response(ApiError::new(
                        "io_exception",
                        "Storage journal is unavailable",
                        503,
                    )));
                }
            }
            Some(resp)
        }
        ("POST", "_sync") => {
            let (task, remotes) = {
                let guard = shared.read().unwrap_or_else(|e| e.into_inner());
                let Some(task) = guard.ccr_tasks.get(follower).cloned() else {
                    return Some(err_response(ApiError::new(
                        "resource_not_found_exception",
                        &format!("Replication not in progress for index:{}", follower),
                        404,
                    )));
                };
                if task.status == "PAUSED" {
                    return Some(err_response(ApiError::new(
                        "illegal_state_exception",
                        &format!("Replication is paused for index [{}]", follower),
                        400,
                    )));
                }
                (task, remote_clusters(&guard))
            };
            let hits = match fetch_leader_hits_unlocked(
                &remotes,
                &task.leader_alias,
                &task.leader_index,
            ) {
                Ok(h) => h,
                Err(e) => return Some(err_response(e)),
            };
            let (resp, sync_tok) = {
                let mut store = shared.write().unwrap_or_else(|e| e.into_inner());
                let persist = crate::storage::enabled();
                if persist && crate::storage::failed() {
                    return Some(err_response(ApiError::new(
                        "io_exception",
                        "Storage journal is unavailable",
                        503,
                    )));
                }
                let res = match apply_ccr_hits_locked(&mut store, follower, &hits) {
                    Ok((synced, deleted, leader_cp, follower_cp)) => json_response(
                        200,
                        json!({
                            "acknowledged": true,
                            "docs_synced": synced,
                            "deleted": deleted,
                            "leader_checkpoint": leader_cp,
                            "follower_checkpoint": follower_cp,
                        }),
                    ),
                    Err(e) => return Some(err_response(e)),
                };
                let tok = if persist {
                    match crate::storage::record_request(&mut store) {
                        Ok(t) => t,
                        Err(_) => {
                            return Some(err_response(ApiError::new(
                                "io_exception",
                                "Storage journal is unavailable",
                                503,
                            )));
                        }
                    }
                } else {
                    None
                };
                (res, tok)
            };
            if let Some(tok) = sync_tok {
                if crate::storage::sync_to(tok).is_err() {
                    return Some(err_response(ApiError::new(
                        "io_exception",
                        "Storage journal is unavailable",
                        503,
                    )));
                }
            }
            Some(resp)
        }
        _ => None,
    }
}

fn internal_req(method: &str, path: &str, query: Vec<(String, String)>, body: Vec<u8>) -> Req {
    Req {
        method: method.to_string(),
        path: path.to_string(),
        query,
        body,
        headers: HeaderMap::new(),
        cancel: Arc::new(AtomicBool::new(false)),
        index_access: None,
    }
}

fn ccr_start(store: &mut Store, req: &Req, follower: &str) -> Response {
    let body = match parse_body(req) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    let leader_alias = body
        .get("leader_alias")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let leader_index = body
        .get("leader_index")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if leader_alias.is_empty() || leader_index.is_empty() {
        return err_response(ApiError::bad("leader_alias and leader_index are required"));
    }
    let http_addr = match resolve_ccr_remote(store, &leader_alias) {
        Ok(a) => a,
        Err(e) => return err_response(e),
    };

    let Some((code, raw_meta)) =
        crate::cluster::remote_http_request(&http_addr, "GET", &format!("/{}", leader_index), &[])
    else {
        return err_response(ApiError::new(
            "connect_transport_exception",
            &format!("failed to connect to remote [{}]", leader_alias),
            500,
        ));
    };
    if code == 404 {
        return err_response(ApiError::new(
            "index_not_found_exception",
            &format!("no such leader index [{}:{}]", leader_alias, leader_index),
            404,
        ));
    }
    if code >= 400 {
        return err_response(ApiError::new(
            "replication_exception",
            &format!("leader returned HTTP {} for index [{}]", code, leader_index),
            code,
        ));
    }
    let meta: Value = serde_json::from_slice(&raw_meta).unwrap_or(Value::Null);

    if !store.indices.contains_key(follower) {
        let mut create_body = Map::new();
        if let Some(idx_meta) = meta.get(&leader_index).and_then(Value::as_object) {
            if let Some(m) = idx_meta.get("mappings").and_then(Value::as_object) {
                if !m.is_empty() {
                    create_body.insert("mappings".into(), Value::Object(m.clone()));
                }
            }
            if let Some(idx_set) = idx_meta
                .get("settings")
                .and_then(|s| s.get("index"))
                .and_then(Value::as_object)
            {
                let mut user_set = Map::new();
                if let Some(ns) = idx_set.get("number_of_shards") {
                    user_set.insert("number_of_shards".into(), ns.clone());
                }
                if let Some(nr) = idx_set.get("number_of_replicas") {
                    user_set.insert("number_of_replicas".into(), nr.clone());
                }
                if !user_set.is_empty() {
                    create_body.insert("settings".into(), Value::Object(user_set));
                }
            }
        }
        let raw_create = serde_json::to_vec(&Value::Object(create_body)).unwrap_or_default();
        let creq = internal_req("PUT", &format!("/{}", follower), vec![], raw_create);
        let cresp = dispatch(store, &creq);
        if cresp.status().as_u16() >= 400 {
            return cresp;
        }
    }

    if let Some(idx) = store.indices.get_mut(follower) {
        idx.settings.insert("blocks.write".into(), json!("true"));
    }
    store.ccr_tasks.insert(
        follower.to_string(),
        CcrTask {
            follower_index: follower.to_string(),
            leader_alias,
            leader_index,
            status: "SYNCING".to_string(),
            reason: "User initiated".to_string(),
            leader_checkpoint: 0,
            follower_checkpoint: 0,
            docs_synced: 0,
            last_synced_at: 0,
            known_ids: HashSet::new(),
        },
    );

    if let Err(e) = perform_ccr_sync(store, follower) {
        return err_response(e);
    }
    json_response(200, json!({"acknowledged": true}))
}

fn perform_ccr_sync(store: &mut Store, follower: &str) -> Result<(i64, i64, i64, i64), ApiError> {
    let Some(task) = store.ccr_tasks.get(follower).cloned() else {
        return Err(ApiError::new(
            "resource_not_found_exception",
            &format!("Replication not in progress for index:{}", follower),
            404,
        ));
    };
    if task.status == "PAUSED" {
        return Err(ApiError::new(
            "illegal_state_exception",
            &format!("Replication is paused for index [{}]", follower),
            400,
        ));
    }
    let http_addr = resolve_ccr_remote(store, &task.leader_alias)?;

    // Refresh leader best-effort so recent writes are visible.
    let _ = crate::cluster::remote_http_request(
        &http_addr,
        "POST",
        &format!("/{}/_refresh", task.leader_index),
        &[],
    );

    let search_body = serde_json::to_vec(&json!({
        "size": 10000,
        "seq_no_primary_term": true,
        "query": {"match_all": {}}
    }))
    .unwrap_or_default();
    let Some((code, raw_resp)) = crate::cluster::remote_http_request(
        &http_addr,
        "POST",
        &format!("/{}/_search", task.leader_index),
        &search_body,
    ) else {
        return Err(ApiError::new(
            "connect_transport_exception",
            &format!("failed to sync from remote [{}]", task.leader_alias),
            500,
        ));
    };
    if code >= 400 {
        return Err(ApiError::new(
            "replication_exception",
            &format!("leader search failed with HTTP {}", code),
            code,
        ));
    }
    let resp: Value = serde_json::from_slice(&raw_resp).unwrap_or(Value::Null);
    let hits = resp
        .get("hits")
        .and_then(|h| h.get("hits"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut bulk_buf = Vec::new();
    let mut seen_ids = HashSet::with_capacity(hits.len());
    let mut max_seq: i64 = -1;
    let mut synced: i64 = 0;

    for hit in &hits {
        let Some(id) = hit.get("_id").and_then(Value::as_str) else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        seen_ids.insert(id.to_string());
        if let Some(sn) = hit.get("_seq_no").and_then(Value::as_i64) {
            if sn > max_seq {
                max_seq = sn;
            }
        }
        let src = hit.get("_source").cloned().unwrap_or_else(|| json!({}));
        let meta_line = json!({"index": {"_index": follower, "_id": id}}).to_string();
        let doc_line = src.to_string();
        bulk_buf.extend_from_slice(meta_line.as_bytes());
        bulk_buf.push(b'\n');
        bulk_buf.extend_from_slice(doc_line.as_bytes());
        bulk_buf.push(b'\n');
        synced += 1;
    }

    let mut to_delete: Vec<String> = task
        .known_ids
        .iter()
        .filter(|id| !seen_ids.contains(*id))
        .cloned()
        .collect();
    to_delete.sort();
    let mut deleted: i64 = 0;
    for id in to_delete {
        let meta_line = json!({"delete": {"_index": follower, "_id": id}}).to_string();
        bulk_buf.extend_from_slice(meta_line.as_bytes());
        bulk_buf.push(b'\n');
        deleted += 1;
    }

    if let Some(idx) = store.indices.get_mut(follower) {
        idx.settings.insert("blocks.write".into(), json!("false"));
    }
    if !bulk_buf.is_empty() {
        let breq = internal_req(
            "POST",
            "/_bulk",
            vec![("refresh".into(), "true".into())],
            bulk_buf,
        );
        let _ = dispatch(store, &breq);
    } else {
        let rreq = internal_req("POST", &format!("/{}/_refresh", follower), vec![], vec![]);
        let _ = dispatch(store, &rreq);
    }
    if let Some(idx) = store.indices.get_mut(follower) {
        idx.settings.insert("blocks.write".into(), json!("true"));
    }

    let (mut leader_cp, mut follower_cp) = (0i64, 0i64);
    if let Some(t) = store.ccr_tasks.get_mut(follower) {
        if max_seq >= 0 {
            t.leader_checkpoint = max_seq;
            t.follower_checkpoint = max_seq;
        }
        t.docs_synced = synced;
        t.last_synced_at = now_millis();
        t.known_ids = seen_ids;
        leader_cp = t.leader_checkpoint;
        follower_cp = t.follower_checkpoint;
    }
    Ok((synced, deleted, leader_cp, follower_cp))
}

fn ccr_sync_endpoint(store: &mut Store, follower: &str) -> Response {
    match perform_ccr_sync(store, follower) {
        Ok((synced, deleted, leader_cp, follower_cp)) => json_response(
            200,
            json!({
                "acknowledged": true,
                "docs_synced": synced,
                "deleted": deleted,
                "leader_checkpoint": leader_cp,
                "follower_checkpoint": follower_cp,
            }),
        ),
        Err(e) => err_response(e),
    }
}

fn ccr_status(store: &Store, follower: &str) -> Response {
    let Some(t) = store.ccr_tasks.get(follower) else {
        return err_response(ApiError::new(
            "resource_not_found_exception",
            &format!("Replication not in progress for index:{}", follower),
            404,
        ));
    };
    json_response(
        200,
        json!({
            "status": t.status,
            "reason": t.reason,
            "leader_alias": t.leader_alias,
            "leader_index": t.leader_index,
            "follower_index": t.follower_index,
            "syncing_details": {
                "leader_checkpoint": t.leader_checkpoint,
                "follower_checkpoint": t.follower_checkpoint,
                "seq_no": t.follower_checkpoint,
            },
            "docs_synced": t.docs_synced,
            "last_synced_at": t.last_synced_at,
        }),
    )
}

fn ccr_pause(store: &mut Store, follower: &str) -> Response {
    let Some(t) = store.ccr_tasks.get_mut(follower) else {
        return err_response(ApiError::new(
            "resource_not_found_exception",
            &format!("Replication not in progress for index:{}", follower),
            404,
        ));
    };
    t.status = "PAUSED".to_string();
    t.reason = "User initiated".to_string();
    json_response(200, json!({"acknowledged": true}))
}

fn ccr_resume(store: &mut Store, follower: &str) -> Response {
    let Some(t) = store.ccr_tasks.get_mut(follower) else {
        return err_response(ApiError::new(
            "resource_not_found_exception",
            &format!("Replication not in progress for index:{}", follower),
            404,
        ));
    };
    t.status = "SYNCING".to_string();
    t.reason = "User initiated".to_string();
    if let Err(e) = perform_ccr_sync(store, follower) {
        return err_response(e);
    }
    json_response(200, json!({"acknowledged": true}))
}

fn ccr_stop(store: &mut Store, follower: &str) -> Response {
    if store.ccr_tasks.remove(follower).is_none() {
        return err_response(ApiError::new(
            "resource_not_found_exception",
            &format!("Replication not in progress for index:{}", follower),
            404,
        ));
    }
    if let Some(idx) = store.indices.get_mut(follower) {
        idx.settings.insert("blocks.write".into(), json!("false"));
    }
    json_response(200, json!({"acknowledged": true}))
}

fn ccr_stats(store: &Store) -> Response {
    let mut active = 0usize;
    let mut paused = 0usize;
    let mut total_docs = 0i64;
    let mut indices: HashMap<String, Value> = HashMap::new();
    for (name, t) in &store.ccr_tasks {
        if t.status == "PAUSED" {
            paused += 1;
        } else {
            active += 1;
        }
        total_docs += t.docs_synced;
        indices.insert(
            name.clone(),
            json!({
                "status": t.status,
                "leader_alias": t.leader_alias,
                "leader_index": t.leader_index,
                "docs_synced": t.docs_synced,
                "leader_checkpoint": t.leader_checkpoint,
                "follower_checkpoint": t.follower_checkpoint,
            }),
        );
    }
    json_response(
        200,
        json!({
            "num_syncing_indices": active,
            "num_paused_indices": paused,
            "total_docs_synced": total_docs,
            "index_stats": indices,
        }),
    )
}
