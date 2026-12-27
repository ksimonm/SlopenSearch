//! `/_plugins/_security` RBAC REST API and OpenSearch Dashboards handshake endpoints.

use std::collections::HashMap;
use std::num::NonZeroU32;

use axum::response::Response;
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Map, Value};

const API_PBKDF2_ROUNDS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();

pub(crate) fn hash_password(pw: &str) -> String {
    let rng = SystemRandom::new();
    let mut salt = [0u8; 16];
    let _ = rng.fill(&mut salt);
    let mut key = [0u8; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        API_PBKDF2_ROUNDS,
        &salt,
        pw.as_bytes(),
        &mut key,
    );
    format!(
        "$slop$pbkdf2${}${}${}",
        API_PBKDF2_ROUNDS.get(),
        hex_encode(&salt),
        hex_encode(&key)
    )
}

fn sanitize_record(kind: &str, rec: &Value) -> Value {
    if kind != "internalusers" {
        return rec.clone();
    }
    let mut cp = rec.clone();
    if let Some(m) = cp.as_object_mut() {
        if m.contains_key("hash") {
            m.insert("hash".into(), Value::String("$slop$<redacted>".into()));
        }
    }
    cp
}

use crate::errors::{err_response, json_response, ApiError};
use crate::http::{method_not_allowed, Req};
use crate::model::Store;

pub fn handle(store: &mut Store, req: &Req, segs: &[String]) -> Response {
    // segs[0] == "_security"
    let Some(sub) = segs.get(1).map(String::as_str) else {
        return err_response(ApiError::bad("missing security endpoint"));
    };
    match sub {
        "health" => {
            if req.method != "GET" {
                return method_not_allowed(req, &["GET"]);
            }
            json_response(
                200,
                json!({
                    "message": null,
                    "mode": "strict",
                    "status": "UP",
                }),
            )
        }
        "tenantinfo" => {
            if req.method != "GET" {
                return method_not_allowed(req, &["GET"]);
            }
            json_response(200, json!({}))
        }
        "authinfo" => {
            if req.method != "GET" && req.method != "POST" {
                return method_not_allowed(req, &["GET", "POST"]);
            }
            // Fallback when auth middleware is disabled (e.g. OpenSearch Dashboards handshake).
            json_response(
                200,
                json!({
                    "user": "User [name=admin, backend_roles=[admin], requestedTenant=null]",
                    "user_name": "admin",
                    "user_requested_tenant": null,
                    "remote_address": "127.0.0.1",
                    "backend_roles": ["admin"],
                    "roles": ["all_access"],
                    "custom_attribute_names": [],
                    "tenants": {"admin_tenant": true, "global_tenant": true},
                    "principal": null,
                    "peer_certificates": "0",
                    "sso_logout_url": null,
                }),
            )
        }
        "api" => {
            if segs.len() < 3 {
                return err_response(ApiError::bad("missing security api resource"));
            }
            handle_api(store, req, &segs[2..])
        }
        other => err_response(ApiError::bad(&format!(
            "unsupported security endpoint [{}]",
            other
        ))),
    }
}

fn handle_api(store: &mut Store, req: &Req, segs: &[String]) -> Response {
    match segs[0].as_str() {
        "account" => {
            if req.method != "GET" {
                return method_not_allowed(req, &["GET"]);
            }
            json_response(
                200,
                json!({
                    "user_name": "admin",
                    "is_reserved": false,
                    "is_hidden": false,
                    "is_internal_user": true,
                    "user_requested_tenant": null,
                    "backend_roles": ["admin"],
                    "custom_attribute_names": [],
                    "tenants": {"admin_tenant": true, "global_tenant": true},
                    "roles": ["all_access"],
                    "opendistro_security_roles": ["all_access"],
                }),
            )
        }
        "roles" => security_crud(store, req, segs, "roles"),
        "rolesmapping" => security_crud(store, req, segs, "rolesmapping"),
        "internalusers" => security_crud(store, req, segs, "internalusers"),
        other => err_response(ApiError::bad(&format!(
            "unsupported security api resource [{}]",
            other
        ))),
    }
}

fn ensure_defaults(store: &mut Store) {
    if !store.sec_roles.contains_key("all_access") {
        store.sec_roles.insert(
            "all_access".to_string(),
            json!({
                "reserved": true,
                "hidden": false,
                "cluster_permissions": ["*"],
                "index_permissions": [{"index_patterns": ["*"], "allowed_actions": ["*"]}],
                "tenant_permissions": [{"tenant_patterns": ["*"], "allowed_actions": ["kibana_all_write"]}],
                "static": true,
            }),
        );
    }
    if !store.sec_role_mappings.contains_key("all_access") {
        store.sec_role_mappings.insert(
            "all_access".to_string(),
            json!({
                "reserved": false,
                "hidden": false,
                "backend_roles": ["admin"],
                "hosts": [],
                "users": ["admin"],
            }),
        );
    }
}

fn target_map<'a>(store: &'a mut Store, kind: &str) -> &'a mut HashMap<String, Value> {
    match kind {
        "roles" => &mut store.sec_roles,
        "rolesmapping" => &mut store.sec_role_mappings,
        _ => &mut store.sec_users,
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

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

fn security_crud(store: &mut Store, req: &Req, segs: &[String], kind: &str) -> Response {
    ensure_defaults(store);
    if segs.len() == 1 {
        if req.method != "GET" {
            return method_not_allowed(req, &["GET"]);
        }
        let m = target_map(store, kind);
        let mut out = Map::new();
        for (k, v) in m.iter() {
            out.insert(k.clone(), sanitize_record(kind, v));
        }
        return json_response(200, Value::Object(out));
    }
    let id = &segs[1];
    match req.method.as_str() {
        "GET" => {
            let m = target_map(store, kind);
            let Some(rec) = m.get(id) else {
                return err_response(ApiError::new(
                    "resource_not_found_exception",
                    &format!("'{}' not found.", id),
                    404,
                ));
            };
            let mut out = Map::new();
            out.insert(id.clone(), sanitize_record(kind, rec));
            json_response(200, Value::Object(out))
        }
        "PUT" => {
            if kind == "roles" && id == "all_access" {
                return err_response(ApiError::new(
                    "security_exception",
                    "Resource 'all_access' is reserved.",
                    403,
                ));
            }
            let mut body = match parse_body(req) {
                Ok(b) => b,
                Err(e) => return err_response(e),
            };
            if kind == "internalusers" {
                if let Some(pw) = body.remove("password").and_then(|v| v.as_str().map(str::to_string)) {
                    if !pw.is_empty() {
                        body.insert("hash".into(), Value::String(hash_password(&pw)));
                    }
                }
                body.entry("backend_roles").or_insert_with(|| json!([]));
                body.entry("opendistro_security_roles").or_insert_with(|| json!([]));
                body.entry("attributes").or_insert_with(|| json!({}));
            }
            body.insert("reserved".into(), json!(false));
            body.insert("hidden".into(), json!(false));
            let m = target_map(store, kind);
            let existed = m.insert(id.clone(), Value::Object(body)).is_some();
            crate::http::security::sync_dynamic_rbac(store);
            let (code, status, verb) = if existed {
                (200, "OK", "updated")
            } else {
                (201, "CREATED", "created")
            };
            json_response(
                code,
                json!({
                    "status": status,
                    "message": format!("'{}' {}.", id, verb),
                }),
            )
        }
        "DELETE" => {
            if kind == "roles" && id == "all_access" {
                return err_response(ApiError::new(
                    "security_exception",
                    "Resource 'all_access' is reserved.",
                    403,
                ));
            }
            let m = target_map(store, kind);
            if m.remove(id).is_none() {
                return err_response(ApiError::new(
                    "resource_not_found_exception",
                    &format!("'{}' not found.", id),
                    404,
                ));
            }
            crate::http::security::sync_dynamic_rbac(store);
            json_response(
                200,
                json!({
                    "status": "OK",
                    "message": format!("'{}' deleted.", id),
                }),
            )
        }
        _ => method_not_allowed(req, &["GET", "PUT", "DELETE"]),
    }
}
