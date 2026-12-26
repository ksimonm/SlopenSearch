use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Arc;

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::{engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD}, Engine};
use ring::{hmac, pbkdf2};
use serde::Deserialize;
use serde_json::{json, Value};

use super::net_io::Peer;
use crate::errors::{err_response, json_response, ApiError};

const ROUNDS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Role {
    #[serde(default)]
    cluster_monitor: bool,
    #[serde(default)]
    read_documents: Vec<String>,
    #[serde(default)]
    search_indices: Vec<String>,
    #[serde(default)]
    write_documents: Vec<String>,
    #[serde(default)]
    bulk_indices: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserFile {
    salt: String,
    hash: String,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default)]
    backend_roles: Vec<String>,
    #[serde(default)]
    attributes: HashMap<String, String>,
    #[serde(default)]
    tenants: HashMap<String, bool>,
}

struct User {
    salt: [u8; 16],
    key: [u8; 32],
    roles: Vec<String>,
    backend_roles: Vec<String>,
    attributes: HashMap<String, String>,
    tenants: HashMap<String, bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    users: HashMap<String, UserFile>,
    #[serde(default)]
    roles: HashMap<String, Role>,
}

struct JwtConfig {
    secret: Vec<u8>,
    issuer: String,
    audience: String,
    subject_claim: String,
    roles_claim: String,
}

fn load_jwt_from_env() -> Option<JwtConfig> {
    let sec = std::env::var("SLOP_JWT_SECRET").ok().filter(|s| !s.is_empty())?;
    let sub = std::env::var("SLOP_JWT_SUBJECT_CLAIM")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "sub".to_string());
    let roles = std::env::var("SLOP_JWT_ROLES_CLAIM")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "roles".to_string());
    Some(JwtConfig {
        secret: sec.into_bytes(),
        issuer: std::env::var("SLOP_JWT_ISSUER").unwrap_or_default().trim().to_string(),
        audience: std::env::var("SLOP_JWT_AUDIENCE").unwrap_or_default().trim().to_string(),
        subject_claim: sub,
        roles_claim: roles,
    })
}

pub(crate) struct Security {
    users: HashMap<String, User>,
    roles: HashMap<String, Role>,
    jwt: Option<JwtConfig>,
    verification_slots: tokio::sync::Semaphore,
}

pub(super) const SEARCH: &str = "indices:data/read/search";
const MSEARCH: &str = "indices:data/read/msearch";
const SEARCH_TEMPLATE: &str = "indices:data/read/search/template";
const MSEARCH_TEMPLATE: &str = "indices:data/read/msearch/template";
const RENDER_TEMPLATE: &str = "indices:data/read/search/template/render";
pub(super) const PIT_CREATE: &str = "indices:data/read/point_in_time/create";
pub(super) const PIT_DELETE: &str = "indices:data/read/point_in_time/delete";
pub(super) const SCROLL: &str = "indices:data/read/scroll";
pub(super) const SCROLL_CLEAR: &str = "indices:data/read/scroll/clear";
const GET: &str = "indices:data/read/get";
pub(super) const INDEX: &str = "indices:data/write/index";
pub(super) const UPDATE: &str = "indices:data/write/update";
pub(super) const DELETE: &str = "indices:data/write/delete";
const DELETE_BY_QUERY: &str = "indices:data/write/delete/byquery";
const UPDATE_BY_QUERY: &str = "indices:data/write/update/byquery";
const BULK: &str = "indices:data/write/bulk";

pub(super) fn bulk_action(op: &str) -> &str {
    match op {
        "delete" => DELETE,
        "update" => UPDATE,
        _ => INDEX,
    }
}

pub(crate) struct IndexAccess {
    config: Arc<Security>,
    roles: Vec<String>,
    description: String,
}

impl IndexAccess {
    pub(super) fn allowed(&self, action: &str, index: &str) -> bool {
        self.config.allowed_roles(&self.roles, action, index)
    }

    pub(super) fn denied(&self, action: &str) -> ApiError {
        ApiError::new("security_exception", &format!("no permissions for [{action}] and {}", self.description), 403)
    }

    pub(super) fn check_indices(&self, names: &[String]) -> Result<(), ApiError> {
        self.check_index_names(names, SEARCH)
    }

    pub(super) fn check_index_names(&self, names: &[String], action: &str) -> Result<(), ApiError> {
        if names.iter().any(|name| !self.allowed(action, name)) {
            return Err(self.denied(action));
        }
        Ok(())
    }

    pub(super) fn write_target(&self, store: &crate::model::Store, name: &str, action: &str, bulk: bool) -> Result<String, ApiError> {
        let target = super::shared::existing_write_target(store, name);
        let resolved = target.as_ref().ok().and_then(Option::as_deref).unwrap_or(name);
        if bulk && !self.allowed(BULK, resolved) {
            return Err(self.denied(BULK));
        }
        if !self.allowed(action, resolved) {
            return Err(self.denied(action));
        }
        if let Some(target) = target? {
            return Ok(target);
        }
        if action == DELETE {
            return Err(super::shared::err_index_not_found_named(name));
        }
        Err(self.denied("indices:admin/create"))
    }

    fn lookup_allowed(&self, store: Option<&crate::model::Store>, action: &str, name: &str) -> bool {
        if let Some(store) = store {
            if store.indices.contains_key(name) {
                return self.allowed(action, name);
            }
            let mut found = false;
            for idx in store.indices.values() {
                if idx.aliases.contains_key(name) {
                    found = true;
                    if !self.allowed(action, &idx.name) {
                        return false;
                    }
                }
            }
            if found {
                return true;
            }
        }
        self.allowed(action, name)
    }

    pub(crate) fn check_lookups_in(&self, store: &crate::model::Store, value: &Value) -> Result<(), ApiError> {
        self.check_lookups_opt(Some(store), value)
    }

    pub(crate) fn check_lookups(&self, value: &Value) -> Result<(), ApiError> {
        self.check_lookups_opt(None, value)
    }

    fn check_lookups_opt(&self, store: Option<&crate::model::Store>, value: &Value) -> Result<(), ApiError> {
        match value {
            Value::Object(object) => {
                if let Some(raw) = object
                    .get("wrapper")
                    .and_then(Value::as_object)
                    .and_then(|w| w.get("query"))
                    .and_then(Value::as_str)
                {
                    let decoded = STANDARD
                        .decode(raw)
                        .unwrap_or_else(|_| raw.as_bytes().to_vec());
                    if let Ok(inner) = serde_json::from_slice::<Value>(&decoded) {
                        if inner.is_object() {
                            self.check_lookups_opt(store, &inner)?;
                        }
                    }
                }
                if let Some(index) = object
                    .get("percolate")
                    .and_then(Value::as_object)
                    .and_then(|p| p.get("index"))
                    .and_then(Value::as_str)
                    .filter(|index| !index.is_empty())
                {
                    if !self.lookup_allowed(store, GET, index) {
                        return Err(self.denied(GET));
                    }
                }
                let lookups = object.get("terms").and_then(Value::as_object)
                    .into_iter().flat_map(|terms| terms.values())
                    .chain(object.get("indexed_shape"));
                for lookup in lookups {
                    if let Some(index) = lookup.get("index").and_then(Value::as_str).filter(|index| !index.is_empty()) {
                        if !self.lookup_allowed(store, GET, index) {
                            return Err(self.denied(GET));
                        }
                    }
                }
                if let Some(mlt) = object.get("more_like_this") {
                    for kind in ["like", "unlike"] {
                        if let Some(documents) = mlt.get(kind) {
                            self.check_document_refs(store, documents, GET)?;
                        }
                    }
                }
                if let Some(documents) = object.get("pinned").and_then(|pinned| pinned.get("docs")) {
                    self.check_document_refs(store, documents, SEARCH)?;
                }
                for child in object.values() {
                    self.check_lookups_opt(store, child)?;
                }
            }
            Value::Array(values) => {
                for child in values {
                    self.check_lookups_opt(store, child)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn check_document_refs(&self, store: Option<&crate::model::Store>, value: &Value, action: &str) -> Result<(), ApiError> {
        if let Some(refs) = value.as_array() {
            for document in refs {
                self.check_document_refs(store, document, action)?;
            }
        }
        if let Some(index) = value.get("_index").and_then(Value::as_str).filter(|index| !index.is_empty()) {
            if !self.lookup_allowed(store, action, index) {
                return Err(self.denied(action));
            }
        }
        Ok(())
    }
}

impl Security {
    pub(crate) fn load_from_env(tls_enabled: bool) -> Result<Option<Arc<Self>>, String> {
        let jwt = load_jwt_from_env();
        let Some(path) = std::env::var_os("SLOP_AUTH_FILE").filter(|v| !v.is_empty()) else {
            return Ok(jwt.map(|j| {
                Arc::new(Self {
                    users: HashMap::new(),
                    roles: HashMap::new(),
                    jwt: Some(j),
                    verification_slots: tokio::sync::Semaphore::new(16),
                })
            }));
        };
        if !tls_enabled {
            return Err("SLOP_AUTH_FILE requires HTTPS".into());
        }
        let data =
            std::fs::read(path).map_err(|err| format!("could not read SLOP_AUTH_FILE: {err}"))?;
        let config: ConfigFile = serde_json::from_slice(&data)
            .map_err(|err| format!("invalid SLOP_AUTH_FILE: {err}"))?;
        if config.users.is_empty() {
            return Err("SLOP_AUTH_FILE must define at least one user".into());
        }
        if config.roles.contains_key("all_access") {
            return Err("all_access is a built-in role".into());
        }
        let mut users = HashMap::new();
        for (name, user) in config.users {
            if name.is_empty() || name.contains(':') {
                return Err("invalid Basic Auth username".into());
            }
            for role in &user.roles {
                if role != "all_access" && !config.roles.contains_key(role) {
                    return Err(format!("unknown role [{role}] for user [{name}]"));
                }
            }
            let invalid_hash = || format!("invalid password hash for user [{name}]");
            let salt = read_hex(&user.salt).ok_or_else(invalid_hash)?;
            let key = read_hex(&user.hash).ok_or_else(invalid_hash)?;
            users.insert(
                name,
                User {
                    salt,
                    key,
                    roles: user.roles,
                    backend_roles: user.backend_roles,
                    attributes: user.attributes,
                    tenants: user.tenants,
                },
            );
        }
        Ok(Some(Arc::new(Self {
            users,
            roles: config.roles,
            jwt,
            verification_slots: tokio::sync::Semaphore::new(16),
        })))
    }

    fn verify_jwt(&self, token: &str) -> Option<(String, Vec<String>, Vec<String>, HashMap<String, String>, HashMap<String, bool>)> {
        let jwt = self.jwt.as_ref()?;
        let mut parts = token.split('.');
        let h_b64 = parts.next()?;
        let p_b64 = parts.next()?;
        let s_b64 = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        let header_bytes = URL_SAFE_NO_PAD.decode(h_b64).ok()?;
        let header: Value = serde_json::from_slice(&header_bytes).ok()?;
        if header.get("alg").and_then(Value::as_str) != Some("HS256") {
            return None;
        }
        let sig = URL_SAFE_NO_PAD.decode(s_b64).ok()?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, &jwt.secret);
        let signing_input = format!("{h_b64}.{p_b64}");
        hmac::verify(&key, signing_input.as_bytes(), &sig).ok()?;
        let payload_bytes = URL_SAFE_NO_PAD.decode(p_b64).ok()?;
        let claims: Value = serde_json::from_slice(&payload_bytes).ok()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs_f64();
        if let Some(exp) = claims.get("exp").and_then(Value::as_f64) {
            if now >= exp {
                return None;
            }
        }
        if let Some(nbf) = claims.get("nbf").and_then(Value::as_f64) {
            if now < nbf {
                return None;
            }
        }
        if !jwt.issuer.is_empty()
            && claims.get("iss").and_then(Value::as_str) != Some(jwt.issuer.as_str())
        {
            return None;
        }
        if !jwt.audience.is_empty() {
            let aud_ok = match claims.get("aud") {
                Some(Value::String(s)) => s == &jwt.audience,
                Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(jwt.audience.as_str())),
                _ => false,
            };
            if !aud_ok {
                return None;
            }
        }
        let sub = claims
            .get(&jwt.subject_claim)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?
            .to_string();
        let mut roles = Vec::new();
        match claims.get(&jwt.roles_claim) {
            Some(Value::Array(arr)) => {
                for v in arr {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        roles.push(s.to_string());
                    }
                }
            }
            Some(Value::String(s)) => {
                for p in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                    roles.push(p.to_string());
                }
            }
            _ => {}
        }
        let mut attrs = HashMap::new();
        attrs.insert("auth_type".to_string(), "jwt".to_string());
        Some((sub, roles.clone(), roles, attrs, HashMap::new()))
    }

    pub(super) async fn authorize(
        self: &Arc<Self>,
        request: &mut axum::extract::Request,
        peer: Peer,
    ) -> Option<Response> {
        let mut headers = request.headers().get_all(header::AUTHORIZATION).iter();
        let Some(first_hdr) = headers.next() else {
            return Some(unauthorized());
        };
        if headers.next().is_some() {
            return Some(unauthorized());
        }
        let (name, user_roles, backend_roles, attributes, tenants) = if let Some(bearer) = first_hdr
            .to_str()
            .ok()
            .filter(|v| v.len() > 7 && v[..7].eq_ignore_ascii_case("Bearer "))
            .map(|v| v[7..].trim())
        {
            match self.verify_jwt(bearer) {
                Some(v) => v,
                None => return Some(unauthorized()),
            }
        } else {
            let Some((name, password)) = credentials(first_hdr) else {
                return Some(unauthorized());
            };
            let cfg = self.clone();
            let Ok(verified) = tokio::task::spawn_blocking(move || {
                // Keep password verification off the async workers and cap simultaneous work.
                let _permit = cfg.verification_slots.try_acquire().map_err(|_| ())?;
                let user = cfg.users.get(&name);
                let salt = user.map_or([0; 16], |user| user.salt);
                let key = user.map_or([0; 32], |user| user.key);
                let valid =
                    pbkdf2::verify(pbkdf2::PBKDF2_HMAC_SHA256, ROUNDS, &salt, &password, &key).is_ok();
                Ok::<_, ()>((valid && user.is_some()).then_some(name))
            })
            .await
            else {
                return Some(StatusCode::INTERNAL_SERVER_ERROR.into_response());
            };
            let name = match verified {
                Ok(Some(name)) => name,
                Ok(None) => return Some(unauthorized()),
                Err(()) => return Some(StatusCode::TOO_MANY_REQUESTS.into_response()),
            };
            let u = &self.users[&name];
            (
                name,
                u.roles.clone(),
                u.backend_roles.clone(),
                u.attributes.clone(),
                u.tenants.clone(),
            )
        };
        let requested_tenant = request
            .headers()
            .get("securitytenant")
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let tenant_label = requested_tenant.as_deref().unwrap_or("null");
        let description = format!(
            "User [name={name}, backend_roles=[{}], requestedTenant={tenant_label}]",
            backend_roles.join(", ")
        );
        let path = request.uri().path();
        let method = request.method().as_str();
        if path == "/_plugins/_security/authinfo" && matches!(method, "GET" | "POST") {
            let mut attr_names: Vec<&str> = attributes.keys().map(String::as_str).collect();
            attr_names.sort_unstable();
            return Some(json_response(
                200,
                json!({
                    "user": description, "user_name": name, "user_requested_tenant": requested_tenant,
                    "remote_address": peer.address.to_string(), "backend_roles": backend_roles, "roles": user_roles,
                    "custom_attribute_names": attr_names, "tenants": tenants, "principal": null,
                    "peer_certificates": peer.certificates.to_string(), "sso_logout_url": null
                }),
            ));
        }
        let (action, index) = security_action(method, path);
        if !self.allowed_roles(&user_roles, action, index) {
            let action = if action.is_empty() {
                format!("{method} {path}")
            } else {
                action.to_string()
            };
            return Some(err_response(ApiError::new(
                "security_exception",
                &format!("no permissions for [{action}] and {description}"),
                403,
            )));
        }
        let scoped = index.is_empty() && action.starts_with("indices:data/") && !user_roles.iter().any(|role| role == "all_access");
        request.headers_mut().remove(header::AUTHORIZATION);
        if scoped {
            request.extensions_mut().insert(Arc::new(IndexAccess {
                config: self.clone(), roles: user_roles, description,
            }));
        }
        None
    }

    fn allowed_roles(&self, roles: &[String], action: &str, index: &str) -> bool {
        match action {
            DELETE_BY_QUERY => {
                return self.allowed_roles(roles, SEARCH, index) && self.allowed_roles(roles, DELETE, index);
            }
            UPDATE_BY_QUERY => {
                return self.allowed_roles(roles, SEARCH, index) && self.allowed_roles(roles, UPDATE, index);
            }
            _ => {}
        }
        roles.iter().any(|role| {
            if role == "all_access" {
                return true;
            }
            let Some(role) = self.roles.get(role) else {
                return false;
            };
            if role.cluster_monitor && action.starts_with("cluster:monitor/") {
                return true;
            }
            let patterns = match action {
                GET => &role.read_documents,
                SEARCH | MSEARCH | SEARCH_TEMPLATE | MSEARCH_TEMPLATE | RENDER_TEMPLATE
                | PIT_CREATE | PIT_DELETE | SCROLL | SCROLL_CLEAR => &role.search_indices,
                INDEX | UPDATE | DELETE => &role.write_documents,
                BULK => &role.bulk_indices,
                _ => return false,
            };
            if index.is_empty() {
                return !patterns.is_empty();
            }
            patterns.iter().any(|p| crate::resp::glob_match(p, index))
        })
    }
}

fn read_hex<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let mut output = [0; N];
    if hex.len() != N * 2 {
        return None;
    }
    let digit = |byte: u8| (byte as char).to_digit(16).map(|v| v as u8);
    for (slot, pair) in output.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        *slot = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(output)
}

fn credentials(header: &HeaderValue) -> Option<(String, Vec<u8>)> {
    let (scheme, encoded) = header.to_str().ok()?.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = STANDARD.decode(encoded).ok()?;
    let colon = decoded.iter().position(|&b| b == b':')?;
    Some((
        std::str::from_utf8(&decoded[..colon]).ok()?.to_string(),
        decoded[colon + 1..].to_vec(),
    ))
}

fn unauthorized() -> Response {
    let mut response = (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"OpenSearch Security\""),
    );
    response
}

fn security_action<'a>(method: &str, path: &'a str) -> (&'static str, &'a str) {
    let parts: Vec<String> = path.trim_matches('/').split('/').map(super::path_decode).collect();
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    let indexed = |i: &str| !i.is_empty() && !i.starts_with('_');
    match parts.as_slice() {
        ["_search"] if matches!(method, "GET" | "POST") => return (SEARCH, ""),
        ["_msearch"] if matches!(method, "GET" | "POST") => return (MSEARCH, ""),
        [i, "_search"] if (indexed(i) || *i == "_all") && matches!(method, "GET" | "POST") => return (SEARCH, ""),
        [i, "_msearch"] if (indexed(i) || *i == "_all") && matches!(method, "GET" | "POST") => return (MSEARCH, ""),
        ["_search", "template"] if matches!(method, "GET" | "POST") => return (SEARCH_TEMPLATE, ""),
        [i, "_search", "template"] if (indexed(i) || *i == "_all") && matches!(method, "GET" | "POST") => return (SEARCH_TEMPLATE, ""),
        ["_msearch", "template"] if matches!(method, "GET" | "POST") => return (MSEARCH_TEMPLATE, ""),
        [i, "_msearch", "template"] if (indexed(i) || *i == "_all") && matches!(method, "GET" | "POST") => return (MSEARCH_TEMPLATE, ""),
        ["_render", "template"] | ["_render", "template", _] if matches!(method, "GET" | "POST") => return (RENDER_TEMPLATE, ""),
        [i, "_search", "point_in_time"] if (indexed(i) || *i == "_all") && method == "POST" => return (PIT_CREATE, ""),
        ["_search", "point_in_time"] if method == "DELETE" => return (PIT_DELETE, ""),
        ["_search", "scroll"] | ["_search", "scroll", _] if matches!(method, "GET" | "POST") => return (SCROLL, ""),
        ["_search", "scroll"] | ["_search", "scroll", _] if method == "DELETE" => return (SCROLL_CLEAR, ""),
        ["_bulk"] if matches!(method, "POST" | "PUT") => return (BULK, ""),
        [i, "_bulk"] if indexed(i) && matches!(method, "POST" | "PUT") => return (BULK, ""),
        [i, "_doc"] if indexed(i) && method == "POST" => return (INDEX, ""),
        [i, "_doc" | "_create", _] if indexed(i) && matches!(method, "POST" | "PUT") => return (INDEX, ""),
        [i, "_update", _] if indexed(i) && method == "POST" => return (UPDATE, ""),
        [i, "_doc", _] if indexed(i) && method == "DELETE" => return (DELETE, ""),
        [i, "_delete_by_query"] if indexed(i) && method == "POST" => return (DELETE_BY_QUERY, ""),
        [i, "_update_by_query"] if indexed(i) && method == "POST" => return (UPDATE_BY_QUERY, ""),
        _ => {}
    }
    if !matches!(method, "GET" | "HEAD") {
        return ("", "");
    }
    let action = match path {
        "/" => "cluster:monitor/main",
        "/_cluster/health" => "cluster:monitor/health",
        "/_cluster/stats" => "cluster:monitor/stats",
        "/_nodes" | "/_nodes/stats" => "cluster:monitor/nodes/info",
        _ => "",
    };
    if !action.is_empty() {
        return (action, "");
    }
    let mut parts = path.trim_start_matches('/').split('/');
    let index = parts.next().unwrap_or_default();
    if index.is_empty()
        || index.starts_with(['_', '+', '-'])
        || index.contains(['*', '?', ',', ':', '%'])
        || matches!(index, "." | "..")
    {
        return ("", "");
    }
    if matches!(parts.next(), Some("_doc" | "_source"))
        && parts.next().is_some_and(|id| !id.is_empty())
        && parts.next().is_none()
    {
        return ("indices:data/read/get", index);
    }
    ("", "")
}
