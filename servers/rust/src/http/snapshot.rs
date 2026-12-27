//! `/_snapshot` REST API: `fs` snapshot repositories, hot backup & restore.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use axum::response::Response;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::errors::{err_response, json_response, ApiError};
use crate::http::method_not_allowed;
use crate::http::shared::{resolve_spec2, ResolveOpts2};
use crate::http::Req;
use crate::model::{now_millis, random_uuid, Index, Store, NODE_ID, NODE_NAME, NODE_VERSION};

const SNAPSHOT_FILE_PREFIX: &str = "snap-";

fn parse_json_obj(req: &Req) -> Result<Map<String, Value>, ApiError> {
    let trimmed = req
        .body
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|i| &req.body[i..])
        .unwrap_or(&[]);
    if trimmed.is_empty() {
        return Ok(Map::new());
    }
    serde_json::from_slice::<Map<String, Value>>(trimmed)
        .map_err(|e| ApiError::new("json_parse_exception", &format!("Failed to parse request body: {}", e), 400))
}

fn match_pattern(pat: &str, text: &str) -> bool {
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

#[derive(Serialize, Deserialize)]
struct SnapshotIndexData {
    name: String,
    settings: Map<String, Value>,
    mappings: Value,
    aliases: Map<String, Value>,
    order: Vec<String>,
    docs: HashMap<String, Value>,
    versions: HashMap<String, i64>,
    seq_nos: HashMap<String, i64>,
}

#[derive(Serialize, Deserialize, Default)]
struct SnapshotGlobalData {
    #[serde(default)]
    ingest_pipelines: HashMap<String, Map<String, Value>>,
    #[serde(default)]
    search_pipelines: HashMap<String, Map<String, Value>>,
    #[serde(default)]
    scripts: HashMap<String, Map<String, Value>>,
    #[serde(default)]
    composable_templates: HashMap<String, Map<String, Value>>,
    #[serde(default)]
    component_templates: HashMap<String, Map<String, Value>>,
}

#[derive(Serialize, Deserialize)]
struct SnapshotFile {
    snapshot: Value,
    index_data: HashMap<String, SnapshotIndexData>,
    #[serde(default)]
    global_state: Option<SnapshotGlobalData>,
}

enum RepoBackend {
    S3(crate::http::s3_client::S3RepoConfig),
    Fs { loc: PathBuf, compress: bool },
}

fn resolve_repo_backend(store: &Store, repo: &str) -> Result<RepoBackend, ApiError> {
    if let Some(s3) = repo_s3_config(store, repo)? {
        return Ok(RepoBackend::S3(s3));
    }
    let (loc, compress) = repo_location(store, repo)?;
    Ok(RepoBackend::Fs { loc, compress })
}

/// Runs I/O-heavy `/_snapshot` endpoints (verify, create, get, delete, restore)
/// with S3 network calls and gzip/disk I/O outside the global `store` lock.
pub fn try_handle_shared(shared: &crate::http::Shared, req: &Req) -> Option<Response> {
    let path = req.path.trim_matches('/');
    let segs: Vec<String> = path.split('/').map(crate::http::path_decode).collect();
    if segs.first().map(String::as_str) != Some("_snapshot") {
        return None;
    }
    let sub = &segs[1..];
    match sub {
        [repo, snap] if snap == "_verify" && req.method == "POST" => {
            let backend = {
                let guard = shared.read().unwrap_or_else(|e| e.into_inner());
                match resolve_repo_backend(&guard, repo) {
                    Ok(b) => b,
                    Err(e) => return Some(err_response(e)),
                }
            };
            Some(verify_snapshot_backend(repo, &backend))
        }
        [repo, snap] if snap != "_verify" && snap != "_status" => match req.method.as_str() {
            "GET" => {
                let backend = {
                    let guard = shared.read().unwrap_or_else(|e| e.into_inner());
                    match resolve_repo_backend(&guard, repo) {
                        Ok(b) => b,
                        Err(e) => return Some(err_response(e)),
                    }
                };
                Some(get_snapshots_backend(repo, snap, &backend))
            }
            "DELETE" => {
                let backend = {
                    let guard = shared.read().unwrap_or_else(|e| e.into_inner());
                    match resolve_repo_backend(&guard, repo) {
                        Ok(b) => b,
                        Err(e) => return Some(err_response(e)),
                    }
                };
                Some(delete_snapshot_backend(repo, snap, &backend))
            }
            "PUT" | "POST" => Some(create_snapshot_shared(shared, req, repo, snap)),
            _ => None,
        },
        [repo, snap, action] if action == "_restore" && req.method == "POST" => {
            Some(restore_snapshot_shared(shared, req, repo, snap))
        }
        _ => None,
    }
}

fn verify_snapshot_backend(repo: &str, backend: &RepoBackend) -> Response {
    match backend {
        RepoBackend::S3(s3) => {
            let probe = format!("{}.slop-verify-{}", s3.base_path, now_millis());
            if let Err(e) = s3.put_object(&probe, b"ok") {
                return err_response(ApiError::new(
                    "repository_verification_exception",
                    &format!("[{}] S3 repository is not writable: {}", repo, e),
                    500,
                ));
            }
            let _ = s3.delete_object(&probe);
            json_response(200, json!({"nodes": { NODE_ID: {"name": NODE_NAME} }}))
        }
        RepoBackend::Fs { loc, .. } => {
            let probe = loc.join(format!(".slop-verify-{}", now_millis()));
            if let Err(e) = fs::write(&probe, b"ok") {
                return err_response(ApiError::new(
                    "repository_verification_exception",
                    &format!(
                        "[{}] location [{}] is not writable: {}",
                        repo,
                        loc.display(),
                        e
                    ),
                    500,
                ));
            }
            let _ = fs::remove_file(&probe);
            json_response(200, json!({"nodes": { NODE_ID: {"name": NODE_NAME} }}))
        }
    }
}

fn create_snapshot_shared(
    shared: &crate::http::Shared,
    req: &Req,
    repo: &str,
    snap: &str,
) -> Response {
    if !valid_snapshot_name(snap) {
        return err_response(ApiError::new(
            "invalid_snapshot_name_exception",
            &format!("[{}:{}] Invalid snapshot name [{}]", repo, snap, snap),
            400,
        ));
    }
    let backend = {
        let guard = shared.read().unwrap_or_else(|e| e.into_inner());
        match resolve_repo_backend(&guard, repo) {
            Ok(b) => b,
            Err(e) => return err_response(e),
        }
    };
    let exists = match &backend {
        RepoBackend::S3(s3) => [".json.gz", ".json"].iter().any(|ext| {
            let key = format!("{}{}{}{}", s3.base_path, SNAPSHOT_FILE_PREFIX, snap, ext);
            matches!(s3.get_object(&key), Ok(Some(_)))
        }),
        RepoBackend::Fs { loc, .. } => find_snapshot_file(loc, snap).is_some(),
    };
    if exists {
        return err_response(ApiError::new(
            "invalid_snapshot_name_exception",
            &format!("[{}:{}] snapshot with the same name already exists", repo, snap),
            400,
        ));
    }
    let (sf, info) = {
        let guard = shared.read().unwrap_or_else(|e| e.into_inner());
        match build_snapshot_file(&guard, req, snap) {
            Ok(pair) => pair,
            Err(resp) => return resp,
        }
    };
    write_snapshot_backend(repo, snap, &backend, &sf, &info, req)
}

fn write_snapshot_backend(
    repo: &str,
    snap: &str,
    backend: &RepoBackend,
    sf: &SnapshotFile,
    info: &Value,
    req: &Req,
) -> Response {
    match backend {
        RepoBackend::S3(s3) => {
            let ext = if s3.compress { ".json.gz" } else { ".json" };
            let key = format!("{}{}{}{}", s3.base_path, SNAPSHOT_FILE_PREFIX, snap, ext);
            let data = match encode_snapshot_bytes(sf, s3.compress) {
                Ok(d) => d,
                Err(e) => return err_response(ApiError::new("snapshot_exception", &e, 500)),
            };
            if let Err(e) = s3.put_object(&key, &data) {
                return err_response(ApiError::new(
                    "snapshot_exception",
                    &format!("[{}:{}] failed to upload snapshot to S3: {}", repo, snap, e),
                    500,
                ));
            }
        }
        RepoBackend::Fs { loc, compress } => {
            let dst = snapshot_file_path(loc, snap, *compress);
            if let Err(e) = write_snapshot_file_atomic(&dst, sf, *compress) {
                return err_response(ApiError::new(
                    "snapshot_exception",
                    &format!("[{}:{}] failed to write snapshot: {}", repo, snap, e),
                    500,
                ));
            }
        }
    }
    if req.bool_param("wait_for_completion") {
        json_response(200, json!({"snapshot": info}))
    } else {
        json_response(200, json!({"accepted": true}))
    }
}

fn get_snapshots_backend(repo: &str, spec: &str, backend: &RepoBackend) -> Response {
    match backend {
        RepoBackend::S3(s3) => {
            if spec == "_all" || spec == "*" {
                let prefix = format!("{}{}", s3.base_path, SNAPSHOT_FILE_PREFIX);
                let keys = match s3.list_keys(&prefix) {
                    Ok(k) => k,
                    Err(e) => return err_response(ApiError::new("repository_exception", &e, 500)),
                };
                let mut out: Vec<Value> = Vec::new();
                for k in keys {
                    if !k.ends_with(".json.gz") && !k.ends_with(".json") {
                        continue;
                    }
                    if let Ok(Some(raw)) = s3.get_object(&k) {
                        if let Ok(sf) = decode_snapshot_bytes(&raw, k.ends_with(".gz")) {
                            out.push(sf.snapshot);
                        }
                    }
                }
                out.sort_by(|a, b| {
                    let sa = a.get("snapshot").and_then(Value::as_str).unwrap_or("");
                    let sb = b.get("snapshot").and_then(Value::as_str).unwrap_or("");
                    sa.cmp(sb)
                });
                return json_response(200, json!({"snapshots": out}));
            }
            let mut out = Vec::new();
            for raw in spec.split(',') {
                let name = raw.trim();
                if name.is_empty() {
                    continue;
                }
                let mut found_sf: Option<SnapshotFile> = None;
                for ext in [".json.gz", ".json"] {
                    let key = format!("{}{}{}{}", s3.base_path, SNAPSHOT_FILE_PREFIX, name, ext);
                    match s3.get_object(&key) {
                        Ok(Some(raw)) => match decode_snapshot_bytes(&raw, ext.ends_with(".gz")) {
                            Ok(sf) => {
                                found_sf = Some(sf);
                                break;
                            }
                            Err(e) => {
                                return err_response(ApiError::new("snapshot_exception", &e, 500));
                            }
                        },
                        Ok(None) => {}
                        Err(e) => return err_response(ApiError::new("snapshot_exception", &e, 500)),
                    }
                }
                match found_sf {
                    Some(sf) => out.push(sf.snapshot),
                    None => {
                        return err_response(ApiError::new(
                            "snapshot_missing_exception",
                            &format!("[{}:{}] is missing", repo, name),
                            404,
                        ));
                    }
                }
            }
            json_response(200, json!({"snapshots": out}))
        }
        RepoBackend::Fs { loc, .. } => {
            if spec == "_all" || spec == "*" {
                let mut out: Vec<Value> = Vec::new();
                if let Ok(entries) = fs::read_dir(loc) {
                    for e in entries.flatten() {
                        let p = e.path();
                        let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        if !fname.starts_with(SNAPSHOT_FILE_PREFIX)
                            || (!fname.ends_with(".json.gz") && !fname.ends_with(".json"))
                        {
                            continue;
                        }
                        if let Ok(sf) = read_snapshot_file(&p) {
                            out.push(sf.snapshot);
                        }
                    }
                }
                out.sort_by(|a, b| {
                    let sa = a.get("snapshot").and_then(Value::as_str).unwrap_or("");
                    let sb = b.get("snapshot").and_then(Value::as_str).unwrap_or("");
                    sa.cmp(sb)
                });
                return json_response(200, json!({"snapshots": out}));
            }
            let mut out = Vec::new();
            for raw in spec.split(',') {
                let name = raw.trim();
                if name.is_empty() {
                    continue;
                }
                let Some(p) = find_snapshot_file(loc, name) else {
                    return err_response(ApiError::new(
                        "snapshot_missing_exception",
                        &format!("[{}:{}] is missing", repo, name),
                        404,
                    ));
                };
                match read_snapshot_file(&p) {
                    Ok(sf) => out.push(sf.snapshot),
                    Err(e) => return err_response(ApiError::new("snapshot_exception", &e, 500)),
                }
            }
            json_response(200, json!({"snapshots": out}))
        }
    }
}

fn delete_snapshot_backend(repo: &str, snap: &str, backend: &RepoBackend) -> Response {
    match backend {
        RepoBackend::S3(s3) => {
            let mut deleted = false;
            for ext in [".json.gz", ".json"] {
                let key = format!("{}{}{}{}", s3.base_path, SNAPSHOT_FILE_PREFIX, snap, ext);
                if matches!(s3.get_object(&key), Ok(Some(_))) {
                    if let Err(e) = s3.delete_object(&key) {
                        return err_response(ApiError::new("snapshot_exception", &e, 500));
                    }
                    deleted = true;
                    break;
                }
            }
            if !deleted {
                return err_response(ApiError::new(
                    "snapshot_missing_exception",
                    &format!("[{}:{}] is missing", repo, snap),
                    404,
                ));
            }
            json_response(200, json!({"acknowledged": true}))
        }
        RepoBackend::Fs { loc, .. } => {
            let Some(p) = find_snapshot_file(loc, snap) else {
                return err_response(ApiError::new(
                    "snapshot_missing_exception",
                    &format!("[{}:{}] is missing", repo, snap),
                    404,
                ));
            };
            if let Err(e) = fs::remove_file(&p) {
                return err_response(ApiError::new("snapshot_exception", &e.to_string(), 500));
            }
            json_response(200, json!({"acknowledged": true}))
        }
    }
}

fn load_snapshot_backend(repo: &str, snap: &str, backend: &RepoBackend) -> Result<SnapshotFile, Response> {
    match backend {
        RepoBackend::S3(s3) => {
            for ext in [".json.gz", ".json"] {
                let key = format!("{}{}{}{}", s3.base_path, SNAPSHOT_FILE_PREFIX, snap, ext);
                match s3.get_object(&key) {
                    Ok(Some(raw)) => {
                        return decode_snapshot_bytes(&raw, ext.ends_with(".gz"))
                            .map_err(|e| err_response(ApiError::new("snapshot_exception", &e, 500)));
                    }
                    Ok(None) => {}
                    Err(e) => return Err(err_response(ApiError::new("snapshot_exception", &e, 500))),
                }
            }
            Err(err_response(ApiError::new(
                "snapshot_missing_exception",
                &format!("[{}:{}] is missing", repo, snap),
                404,
            )))
        }
        RepoBackend::Fs { loc, .. } => {
            let Some(p) = find_snapshot_file(loc, snap) else {
                return Err(err_response(ApiError::new(
                    "snapshot_missing_exception",
                    &format!("[{}:{}] is missing", repo, snap),
                    404,
                )));
            };
            read_snapshot_file(&p)
                .map_err(|e| err_response(ApiError::new("snapshot_exception", &e, 500)))
        }
    }
}

fn restore_snapshot_shared(
    shared: &crate::http::Shared,
    req: &Req,
    repo: &str,
    snap: &str,
) -> Response {
    let backend = {
        let guard = shared.read().unwrap_or_else(|e| e.into_inner());
        match resolve_repo_backend(&guard, repo) {
            Ok(b) => b,
            Err(e) => return err_response(e),
        }
    };
    let sf = match load_snapshot_backend(repo, snap, &backend) {
        Ok(sf) => sf,
        Err(resp) => return resp,
    };
    let (resp, sync_tok) = {
        let mut guard = shared.write().unwrap_or_else(|e| e.into_inner());
        let persist = crate::storage::enabled();
        if persist && crate::storage::failed() {
            return err_response(ApiError::new(
                "io_exception",
                "Storage journal is unavailable",
                503,
            ));
        }
        let resp = apply_snapshot_restore(&mut guard, req, repo, snap, sf);
        let tok = if persist && resp.status().as_u16() < 400 {
            match crate::storage::record_request(&mut guard) {
                Ok(t) => t,
                Err(_) => {
                    return err_response(ApiError::new(
                        "io_exception",
                        "Storage journal is unavailable",
                        503,
                    ));
                }
            }
        } else {
            None
        };
        (resp, tok)
    };
    if let Some(tok) = sync_tok {
        if crate::storage::sync_to(tok).is_err() {
            return err_response(ApiError::new(
                "io_exception",
                "Storage journal is unavailable",
                503,
            ));
        }
    }
    resp
}

pub fn handle_snapshot(store: &mut Store, req: &Req, segs: &[String]) -> Response {
    match segs.len() {
        0 => {
            if req.method != "GET" {
                return method_not_allowed(req, &["GET"]);
            }
            get_snapshot_repos(store, "_all")
        }
        1 => {
            let repo = &segs[0];
            match req.method.as_str() {
                "GET" => get_snapshot_repos(store, repo),
                "PUT" | "POST" => put_snapshot_repo(store, req, repo),
                "DELETE" => delete_snapshot_repo(store, repo),
                _ => method_not_allowed(req, &["GET", "PUT", "POST", "DELETE"]),
            }
        }
        2 => {
            let (repo, snap) = (&segs[0], &segs[1]);
            if snap == "_verify" {
                if req.method != "POST" {
                    return method_not_allowed(req, &["POST"]);
                }
                return verify_snapshot_repo(store, repo);
            }
            if snap == "_status" {
                if req.method != "GET" {
                    return method_not_allowed(req, &["GET"]);
                }
                return get_snapshot_status(store, repo);
            }
            match req.method.as_str() {
                "GET" => get_snapshots(store, repo, snap),
                "PUT" | "POST" => create_snapshot(store, req, repo, snap),
                "DELETE" => delete_snapshot(store, repo, snap),
                _ => method_not_allowed(req, &["GET", "PUT", "POST", "DELETE"]),
            }
        }
        3 => {
            let (repo, snap, action) = (&segs[0], &segs[1], &segs[2]);
            if action == "_restore" {
                if req.method != "POST" {
                    return method_not_allowed(req, &["POST"]);
                }
                return restore_snapshot(store, req, repo, snap);
            }
            if action == "_status" && req.method == "GET" {
                return get_snapshot_status(store, repo);
            }
            err_response(ApiError::bad(&format!(
                "unsupported snapshot action [{}]",
                action
            )))
        }
        _ => err_response(ApiError::bad("invalid snapshot path")),
    }
}

fn check_path_repo_allowed(loc: &str) -> Result<(), String> {
    let raw = match std::env::var("SLOP_PATH_REPO") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => return Ok(()),
    };
    check_path_repo_allowed_with(loc, &raw)
}

fn check_path_repo_allowed_with(loc: &str, raw: &str) -> Result<(), String> {
    let candidate = std::path::Path::new(loc);
    // Reject obvious parent traversal when path.repo is enforced.
    if candidate.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err(format!("location [{loc}] must not contain parent traversal [..]"));
    }
    let abs_cand = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(candidate)
    };
    for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let base = std::path::Path::new(entry);
        let abs_base = std::fs::canonicalize(base).unwrap_or_else(|_| {
            if base.is_absolute() {
                base.to_path_buf()
            } else {
                std::env::current_dir().unwrap_or_default().join(base)
            }
        });
        let norm_cand = std::fs::canonicalize(&abs_cand).unwrap_or_else(|_| abs_cand.clone());
        if norm_cand.starts_with(&abs_base) {
            return Ok(());
        }
    }
    Err(format!(
        "location [{loc}] doesn't match any of the locations specified by path.repo"
    ))
}

fn sanitize_repo_value(v: &Value) -> Value {
    let mut cp = v.clone();
    if let Some(settings) = cp.get_mut("settings").and_then(Value::as_object_mut) {
        if settings.contains_key("secret_key") {
            settings.remove("secret_key");
        }
    }
    cp
}

fn put_snapshot_repo(store: &mut Store, req: &Req, repo: &str) -> Response {
    let body = match parse_json_obj(req) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    let typ = body.get("type").and_then(Value::as_str).unwrap_or("");
    let settings = body
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match typ {
        "fs" => {
            let loc = settings
                .get("location")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if loc.is_empty() {
                return err_response(ApiError::new(
                    "repository_exception",
                    &format!("[{}] location setting is required for [fs] repository", repo),
                    400,
                ));
            }
            if let Err(reason) = check_path_repo_allowed(&loc) {
                return err_response(ApiError::new(
                    "repository_exception",
                    &format!("[{}] {}", repo, reason),
                    400,
                ));
            }
            if let Err(e) = fs::create_dir_all(&loc) {
                return err_response(ApiError::new(
                    "repository_verification_exception",
                    &format!(
                        "[{}] failed to create repository location [{}]: {}",
                        repo, loc, e
                    ),
                    500,
                ));
            }
            let mut stored_settings = settings;
            stored_settings.insert("location".to_string(), Value::String(loc));
            store.snapshot_repos.insert(
                repo.to_string(),
                json!({"type": "fs", "settings": Value::Object(stored_settings)}),
            );
            json_response(200, json!({"acknowledged": true}))
        }
        "s3" => {
            if let Err(e) = crate::http::s3_client::parse_s3_config(&settings) {
                return err_response(ApiError::new(
                    "repository_exception",
                    &format!("[{}] {}", repo, e),
                    400,
                ));
            }
            store.snapshot_repos.insert(
                repo.to_string(),
                json!({"type": "s3", "settings": Value::Object(settings)}),
            );
            json_response(200, json!({"acknowledged": true}))
        }
        _ => err_response(ApiError::new(
            "repository_exception",
            &format!("[{}] unknown repository type [{}] (supported: [fs, s3])", repo, typ),
            400,
        )),
    }
}

fn get_snapshot_repos(store: &Store, spec: &str) -> Response {
    if spec.is_empty() || spec == "_all" || spec == "*" {
        let mut out = Map::new();
        for (k, v) in &store.snapshot_repos {
            out.insert(k.clone(), sanitize_repo_value(v));
        }
        return json_response(200, Value::Object(out));
    }
    let mut out = Map::new();
    for raw in spec.split(',') {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        if name.contains('*') || name.contains('?') {
            for (k, v) in &store.snapshot_repos {
                if match_pattern(name, k) {
                    out.insert(k.clone(), sanitize_repo_value(v));
                }
            }
            continue;
        }
        match store.snapshot_repos.get(name) {
            Some(v) => {
                out.insert(name.to_string(), sanitize_repo_value(v));
            }
            None => {
                return err_response(ApiError::new(
                    "repository_missing_exception",
                    &format!("[{}] missing", name),
                    404,
                ));
            }
        }
    }
    json_response(200, Value::Object(out))
}

fn repo_s3_config(
    store: &Store,
    repo: &str,
) -> Result<Option<crate::http::s3_client::S3RepoConfig>, ApiError> {
    let Some(cfg) = store.snapshot_repos.get(repo) else {
        return Err(ApiError::new(
            "repository_missing_exception",
            &format!("[{}] missing", repo),
            404,
        ));
    };
    if cfg.get("type").and_then(Value::as_str) != Some("s3") {
        return Ok(None);
    }
    let settings = cfg
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    crate::http::s3_client::parse_s3_config(&settings)
        .map(Some)
        .map_err(|e| ApiError::new("repository_exception", &e, 400))
}

fn encode_snapshot_bytes(sf: &SnapshotFile, compress: bool) -> Result<Vec<u8>, String> {
    let raw = serde_json::to_vec(sf).map_err(|e| e.to_string())?;
    if !compress {
        return Ok(raw);
    }
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&raw).map_err(|e| e.to_string())?;
    enc.finish().map_err(|e| e.to_string())
}

fn decode_snapshot_bytes(raw: &[u8], gz: bool) -> Result<SnapshotFile, String> {
    if gz {
        let mut dec = GzDecoder::new(raw);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).map_err(|e| e.to_string())?;
        serde_json::from_slice(&out).map_err(|e| e.to_string())
    } else {
        serde_json::from_slice(raw).map_err(|e| e.to_string())
    }
}

fn repo_location(store: &Store, repo: &str) -> Result<(PathBuf, bool), ApiError> {
    let Some(cfg) = store.snapshot_repos.get(repo) else {
        return Err(ApiError::new(
            "repository_missing_exception",
            &format!("[{}] missing", repo),
            404,
        ));
    };
    let settings = cfg.get("settings").and_then(Value::as_object);
    let loc = settings
        .and_then(|s| s.get("location"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let compress = match settings.and_then(|s| s.get("compress")) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s != "false",
        _ => true,
    };
    Ok((PathBuf::from(loc), compress))
}

fn verify_snapshot_repo(store: &Store, repo: &str) -> Response {
    let backend = match resolve_repo_backend(store, repo) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    verify_snapshot_backend(repo, &backend)
}

fn delete_snapshot_repo(store: &mut Store, repo: &str) -> Response {
    if store.snapshot_repos.remove(repo).is_none() {
        return err_response(ApiError::new(
            "repository_missing_exception",
            &format!("[{}] missing", repo),
            404,
        ));
    }
    json_response(200, json!({"acknowledged": true}))
}

fn snapshot_file_path(loc: &Path, snap: &str, compress: bool) -> PathBuf {
    let ext = if compress { ".json.gz" } else { ".json" };
    loc.join(format!("{}{}{}", SNAPSHOT_FILE_PREFIX, snap, ext))
}

fn find_snapshot_file(loc: &Path, snap: &str) -> Option<PathBuf> {
    for ext in [".json.gz", ".json"] {
        let p = loc.join(format!("{}{}{}", SNAPSHOT_FILE_PREFIX, snap, ext));
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn read_snapshot_file(path: &Path) -> Result<SnapshotFile, String> {
    let raw = fs::read(path).map_err(|e| e.to_string())?;
    let bytes = if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".gz"))
    {
        let mut dec = GzDecoder::new(&raw[..]);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).map_err(|e| e.to_string())?;
        out
    } else {
        raw
    };
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

fn write_snapshot_file_atomic(
    path: &Path,
    sf: &SnapshotFile,
    compress: bool,
) -> Result<(), String> {
    let raw = serde_json::to_vec(sf).map_err(|e| e.to_string())?;
    let out = if compress {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw).map_err(|e| e.to_string())?;
        enc.finish().map_err(|e| e.to_string())?
    } else {
        raw
    };
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, &out).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

fn valid_snapshot_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('_')
        && !name
            .chars()
            .any(|c| matches!(c, '/' | '\\' | '*' | '?' | '"' | '<' | '>' | '|' | ' ' | ',' | '#' | ':'))
}

fn build_snapshot_file(store: &Store, req: &Req, snap: &str) -> Result<(SnapshotFile, Value), Response> {
    let body = match parse_json_obj(req) {
        Ok(b) => b,
        Err(e) => return Err(err_response(e)),
    };
    let indices_spec = match body.get("indices") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
        Some(Value::Array(arr)) => {
            let parts: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
            if parts.is_empty() {
                "*".to_string()
            } else {
                parts.join(",")
            }
        }
        _ => "*".to_string(),
    };
    let include_global = body
        .get("include_global_state")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let ignore_unavail = body
        .get("ignore_unavailable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let metadata = body.get("metadata").cloned();

    let start_ms = now_millis();
    let opts = ResolveOpts2 {
        expand: Some(HashMap::from([
            ("open".to_string(), true),
            ("closed".to_string(), true),
        ])),
        ignore_unavailable: ignore_unavail,
        allow_no_indices: Some(true),
        reject_alias: false,
        closed_error: false,
        empty_expression_errors: false,
    };
    let selected = match resolve_spec2(store, &indices_spec, &opts) {
        Ok(v) => v,
        Err(e) => return Err(err_response(e)),
    };

    let mut index_names = Vec::with_capacity(selected.len());
    let mut index_data = HashMap::with_capacity(selected.len());
    let mut total_shards = 0i64;
    for name in &selected {
        let Some(idx) = store.indices.get(name) else {
            continue;
        };
        index_names.push(idx.name.clone());
        total_shards += idx.num_shards();
        let mut docs: HashMap<String, Value> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        if !idx.segments.is_empty() {
            for seg in &idx.segments.segments {
                for d in 0..seg.num_docs() {
                    if !seg.live.is_live(d) {
                        continue;
                    }
                    let Ok(id) = seg.read_id(d) else { continue };
                    if id.is_empty() || seen.contains(&id) {
                        continue;
                    }
                    if let Ok(src) = seg.read_source(d) {
                        docs.insert(id.clone(), src);
                        order.push(id.clone());
                        seen.insert(id);
                    }
                }
            }
        }
        for id in &idx.order {
            if let Some(doc) = idx.docs.get(id) {
                docs.insert(id.clone(), doc.clone());
                if seen.insert(id.clone()) {
                    order.push(id.clone());
                }
            }
        }
        let versions: HashMap<String, i64> = idx
            .versions
            .iter()
            .filter(|(k, _)| seen.contains(*k))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let seq_nos: HashMap<String, i64> = idx
            .seq_nos
            .iter()
            .filter(|(k, _)| seen.contains(*k))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        index_data.insert(
            idx.name.clone(),
            SnapshotIndexData {
                name: idx.name.clone(),
                settings: (*idx.settings).clone(),
                mappings: (*idx.mappings).clone(),
                aliases: (*idx.aliases).clone(),
                order,
                docs,
                versions,
                seq_nos,
            },
        );
    }
    index_names.sort();

    let global_state = if include_global {
        Some(SnapshotGlobalData {
            ingest_pipelines: (*store.pipelines).clone(),
            search_pipelines: (*store.search_pipelines).clone(),
            scripts: (*store.scripts).clone(),
            composable_templates: (*store.composable_templates).clone(),
            component_templates: (*store.component_templates).clone(),
        })
    } else {
        None
    };

    let end_ms = now_millis();
    let mut info = json!({
        "snapshot": snap,
        "uuid": random_uuid(),
        "version_id": 137317927,
        "version": NODE_VERSION,
        "indices": index_names,
        "data_streams": [],
        "include_global_state": include_global,
        "state": "SUCCESS",
        "start_time": crate::http::cluster::format_utc_millis(start_ms),
        "start_time_in_millis": start_ms,
        "end_time": crate::http::cluster::format_utc_millis(end_ms),
        "end_time_in_millis": end_ms,
        "duration_in_millis": (end_ms - start_ms).max(0),
        "failures": [],
        "shards": {
            "total": total_shards,
            "failed": 0,
            "successful": total_shards,
        }
    });
    if let Some(meta) = metadata {
        if let Some(m) = info.as_object_mut() {
            m.insert("metadata".to_string(), meta);
        }
    }

    let sf = SnapshotFile {
        snapshot: info.clone(),
        index_data,
        global_state,
    };
    Ok((sf, info))
}

fn create_snapshot(store: &Store, req: &Req, repo: &str, snap: &str) -> Response {
    if !valid_snapshot_name(snap) {
        return err_response(ApiError::new(
            "invalid_snapshot_name_exception",
            &format!("[{}:{}] Invalid snapshot name [{}]", repo, snap, snap),
            400,
        ));
    }
    let backend = match resolve_repo_backend(store, repo) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    let exists = match &backend {
        RepoBackend::S3(s3) => [".json.gz", ".json"].iter().any(|ext| {
            let key = format!("{}{}{}{}", s3.base_path, SNAPSHOT_FILE_PREFIX, snap, ext);
            matches!(s3.get_object(&key), Ok(Some(_)))
        }),
        RepoBackend::Fs { loc, .. } => find_snapshot_file(loc, snap).is_some(),
    };
    if exists {
        return err_response(ApiError::new(
            "invalid_snapshot_name_exception",
            &format!("[{}:{}] snapshot with the same name already exists", repo, snap),
            400,
        ));
    }
    let (sf, info) = match build_snapshot_file(store, req, snap) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };
    write_snapshot_backend(repo, snap, &backend, &sf, &info, req)
}

fn get_snapshots(store: &Store, repo: &str, spec: &str) -> Response {
    let backend = match resolve_repo_backend(store, repo) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    get_snapshots_backend(repo, spec, &backend)
}

fn get_snapshot_status(store: &Store, repo: &str) -> Response {
    if let Err(e) = repo_location(store, repo) {
        return err_response(e);
    }
    json_response(200, json!({"snapshots": []}))
}

fn delete_snapshot(store: &Store, repo: &str, snap: &str) -> Response {
    let backend = match resolve_repo_backend(store, repo) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    delete_snapshot_backend(repo, snap, &backend)
}

fn restore_snapshot(store: &mut Store, req: &Req, repo: &str, snap: &str) -> Response {
    let backend = match resolve_repo_backend(store, repo) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    let sf = match load_snapshot_backend(repo, snap, &backend) {
        Ok(sf) => sf,
        Err(resp) => return resp,
    };
    apply_snapshot_restore(store, req, repo, snap, sf)
}

fn apply_snapshot_restore(
    store: &mut Store,
    req: &Req,
    repo: &str,
    snap: &str,
    sf: SnapshotFile,
) -> Response {
    let body = match parse_json_obj(req) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    let mut patterns: Vec<String> = Vec::new();
    match body.get("indices") {
        Some(Value::String(s)) => {
            for part in s.split(',') {
                let p = part.trim();
                if !p.is_empty() {
                    patterns.push(p.to_string());
                }
            }
        }
        Some(Value::Array(arr)) => {
            for x in arr {
                if let Some(s) = x.as_str() {
                    let p = s.trim();
                    if !p.is_empty() {
                        patterns.push(p.to_string());
                    }
                }
            }
        }
        _ => {}
    }
    let rename_pattern = body
        .get("rename_pattern")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rename_replacement = body
        .get("rename_replacement")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rename_re = if !rename_pattern.is_empty() {
        match Regex::new(rename_pattern) {
            Ok(re) => Some(re),
            Err(e) => {
                return err_response(ApiError::bad(&format!("invalid rename_pattern: {}", e)));
            }
        }
    } else {
        None
    };
    let include_aliases = body
        .get("include_aliases")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let include_global = body
        .get("include_global_state")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut to_restore: Vec<&SnapshotIndexData> = sf
        .index_data
        .values()
        .filter(|d| {
            patterns.is_empty() || patterns.iter().any(|pat| match_pattern(pat, &d.name))
        })
        .collect();
    to_restore.sort_by(|a, b| a.name.cmp(&b.name));

    let mut target_names: Vec<String> = Vec::with_capacity(to_restore.len());
    for data in &to_restore {
        let target = match &rename_re {
            Some(re) => re.replace_all(&data.name, rename_replacement).into_owned(),
            None => data.name.clone(),
        };
        if let Some(existing) = store.indices.get(&target) {
            if !existing.closed {
                return err_response(ApiError::new(
                    "snapshot_restore_exception",
                    &format!(
                        "[{}:{}] cannot restore index [{}] because an open index with same name already exists in the cluster",
                        repo, snap, target
                    ),
                    400,
                ));
            }
        }
        target_names.push(target);
    }

    let mut total_shards = 0i64;
    for (data, target) in to_restore.iter().zip(target_names.iter()) {
        let mut idx = Index::skeleton(target);
        *idx.settings = data.settings.clone();
        *idx.mappings = data.mappings.clone();
        if include_aliases {
            *idx.aliases = data.aliases.clone();
        }
        for id in &data.order {
            let Some(doc_val) = data.docs.get(id) else {
                continue;
            };
            let mut doc_map = doc_val.as_object().cloned().unwrap_or_default();
            if let Err(e) = crate::mapping::fields::compute_doc_values(&mut idx, id, &mut doc_map) {
                return err_response(e);
            }
            idx.docs.insert(id.clone(), Value::Object(doc_map));
            idx.order.push(id.clone());
            let v = data.versions.get(id).copied().unwrap_or(1);
            let sn = data.seq_nos.get(id).copied().unwrap_or(idx.index_total);
            idx.versions.insert(id.clone(), v);
            idx.seq_nos.insert(id.clone(), sn);
            idx.index_total += 1;
        }
        total_shards += idx.num_shards();
        store.indices.insert(target.clone(), idx);
    }

    if include_global {
        if let Some(gs) = sf.global_state {
            for (k, v) in gs.ingest_pipelines {
                store.pipelines.insert(k, v);
            }
            for (k, v) in gs.search_pipelines {
                store.search_pipelines.insert(k, v);
            }
            for (k, v) in gs.scripts {
                store.scripts.insert(k, v);
            }
            for (k, v) in gs.composable_templates {
                store.composable_templates.insert(k, v);
            }
            for (k, v) in gs.component_templates {
                store.component_templates.insert(k, v);
            }
        }
    }
    store.state_version += 1;

    if req.bool_param("wait_for_completion") {
        json_response(
            200,
            json!({
                "snapshot": {
                    "snapshot": snap,
                    "indices": target_names,
                    "shards": {
                        "total": total_shards,
                        "failed": 0,
                        "successful": total_shards,
                    }
                }
            }),
        )
    } else {
        json_response(200, json!({"accepted": true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_repo_redacts_s3_secret_key() {
        let v = json!({
            "type": "s3",
            "settings": {
                "bucket": "backups",
                "access_key": "AKIA123",
                "secret_key": "SUPERSECRET"
            }
        });
        let sanitized = sanitize_repo_value(&v);
        assert!(sanitized["settings"].get("secret_key").is_none());
        assert_eq!(sanitized["settings"]["bucket"], "backups");
        assert_eq!(sanitized["settings"]["access_key"], "AKIA123");
    }

    #[test]
    fn check_path_repo_allowed_blocks_traversal_and_outside_paths() {
        assert!(check_path_repo_allowed_with("/backups/daily", "/backups,/mnt/snap").is_ok());
        assert!(check_path_repo_allowed_with("/backups/../etc/passwd", "/backups").is_err());
        assert!(check_path_repo_allowed_with("/etc/passwd", "/backups,/mnt/snap").is_err());
    }

    #[test]
    fn snapshot_name_validation_rejects_unsafe_chars() {
        assert!(valid_snapshot_name("snap-2026_01"));
        assert!(!valid_snapshot_name(""));
        assert!(!valid_snapshot_name("_internal"));
        assert!(!valid_snapshot_name("../escape"));
        assert!(!valid_snapshot_name("bad*name"));
    }
}
