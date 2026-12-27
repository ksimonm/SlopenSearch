use serde_json::{json, Map, Number, Value};
use std::borrow::Cow;

use crate::errors::{err_response, json_response, ApiError};
use crate::http::method_not_allowed;
use crate::http::shared::{
    err_index_not_found_named, err_not_boolean, flag_value, param_as_boolean, parse_resolve_params, resolve_indices,
    resolve_spec2, settings_to_nested, sorted_index_names, ResolveOpts2,
};
use crate::jsonv::to_f64;
use crate::model::{CLUSTER_NAME, Index, LUCENE_VERSION, NODE_ID, NODE_NAME, NODE_VERSION, Store, VERSION_CREATED, now_millis};
use crate::settings::settings_value_string;
use crate::http::Req;
use axum::response::Response;
use crate::calendar::civil_from_days;

pub(crate) const NODE_HOST: &str = "127.0.0.1";
const NODE_EPHEMERAL: &str = "slopensearch-ephemeral-id";
const NODE_TRANSPORT: &str = "127.0.0.1:9300";
const STATE_UUID: &str = "slopensearch-state-uuid";

pub(crate) fn node_roles() -> Value {
    json!(["cluster_manager", "data", "ingest", "remote_cluster_client"])
}

pub(crate) fn node_attributes() -> Value {
    json!({"shard_indexing_pressure_enabled": "true"})
}

/// Mirrors Go's `time.UnixMilli(ms).UTC().Format("2006-01-02T15:04:05.000Z")`.
pub(crate) fn format_utc_millis(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, mo, d) = civil_from_days(days);
    let hh = rem / 3600;
    let mi = (rem % 3600) / 60;
    let ss = rem % 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        y, mo, d, hh, mi, ss, millis
    )
}

pub fn root_version() -> Value {
    json!({
        "distribution": "opensearch",
        "number": NODE_VERSION,
        "build_type": "tar",
        "build_hash": "0000000000000000000000000000000000000000",
        "build_date": "2026-01-01T00:00:00.000000000Z",
        "build_snapshot": false,
        "lucene_version": LUCENE_VERSION,
        "minimum_wire_compatibility_version": "2.19.0",
        "minimum_index_compatibility_version": "2.0.0",
    })
}

pub fn handle_root(_store: &mut Store, req: &Req) -> Response {
    match req.method.as_str() {
        "GET" | "HEAD" => {}
        "DELETE" => {
            return err_response(ApiError::new(
                "action_request_validation_exception",
                "Validation Failed: 1: index / indices is missing;",
                400,
            ))
        }
        "OPTIONS" => {
            let mut resp = Response::builder()
                .status(200)
                .body(axum::body::Body::empty())
                .unwrap();
            resp.headers_mut()
                .insert("allow", "DELETE,HEAD,GET".parse().unwrap());
            return resp;
        }
        _m => return method_not_allowed(req, &["DELETE", "HEAD", "GET"]),
    }
    let snap = crate::cluster::snapshot();
    let body = json!({
        "name": snap.local.name,
        "cluster_name": snap.cluster_name,
        "cluster_uuid": snap.cluster_uuid,
        "version": root_version(),
        "tagline": "The OpenSearch Project: https://opensearch.org/",
    });
    let pretty = match req.param("pretty") {
        None => true,
        Some(v) => v != "false",
    };
    let rendered = crate::resp::render_ordered_json(
        &[
            ("name", body.get("name").unwrap()),
            ("cluster_name", body.get("cluster_name").unwrap()),
            ("cluster_uuid", body.get("cluster_uuid").unwrap()),
            ("version", body.get("version").unwrap()),
            ("tagline", body.get("tagline").unwrap()),
        ],
        pretty,
    );
    Response::builder()
        .status(200)
        .header("content-type", "application/json; charset=UTF-8")
        .header("x-lite-ordered", "1")
        .body(axum::body::Body::from(rendered))
        .unwrap()
}

// ------------------------------------------------------------------- health

const HEALTH_KNOWN_PARAMS: &[&str] = &[
    "level",
    "wait_for_status",
    "wait_for_active_shards",
    "wait_for_nodes",
    "wait_for_events",
    "wait_for_no_relocating_shards",
    "wait_for_no_initializing_shards",
    "timeout",
    "cluster_manager_timeout",
    "master_timeout",
    "local",
    "human",
    "expand_wildcards",
    "ignore_unavailable",
    "allow_no_indices",
    "ignore_throttled",
    "filter_path",
    "pretty",
    "format",
    "error_trace",
    "ensure_node_weighed_in",
];

fn validate_known_params(req: &Req, known: &[&str], req_path: &str) -> Option<ApiError> {
    let mut seen: Vec<&str> = vec![];
    for (name, _) in &req.query {
        if seen.contains(&name.as_str()) {
            continue;
        }
        seen.push(name.as_str());
        if !known.contains(&name.as_str()) {
            return Some(ApiError::new(
                "illegal_argument_exception",
                &format!(
                    "request [{}] contains unrecognized parameter: [{}]",
                    req_path, name
                ),
                400,
            ));
        }
    }
    None
}

struct ShardHealth {
    status: String,
    primary_active: bool,
    active_shards: i64,
    relocating: i64,
    initializing: i64,
    unassigned: i64,
}

pub(crate) struct IndexHealth {
    pub(crate) status: String,
    pub(crate) num_shards: i64,
    pub(crate) num_replicas: i64,
    pub(crate) active_primary: i64,
    pub(crate) active: i64,
    pub(crate) unassigned: i64,
    shards: Vec<ShardHealth>,
}

pub(crate) fn compute_index_health_alloc(store: &Store, idx: &Index) -> IndexHealth {
    let alloc = crate::http::allocation_api::index_allocation(store, idx);
    let mut h = IndexHealth {
        status: "green".to_string(),
        num_shards: alloc.num_shards as i64,
        num_replicas: alloc.num_replicas as i64,
        active_primary: 0,
        active: 0,
        unassigned: 0,
        shards: vec![],
    };
    if idx.closed {
        return h;
    }
    for copies in &alloc.shards {
        let mut sh = ShardHealth {
            status: "green".to_string(),
            primary_active: false,
            active_shards: 0,
            relocating: 0,
            initializing: 0,
            unassigned: 0,
        };
        for c in copies {
            if c.state == "STARTED" {
                sh.active_shards += 1;
                h.active += 1;
                if c.primary {
                    sh.primary_active = true;
                    h.active_primary += 1;
                }
            } else {
                sh.unassigned += 1;
                h.unassigned += 1;
            }
        }
        if !sh.primary_active {
            sh.status = "red".to_string();
        } else if sh.unassigned > 0 {
            sh.status = "yellow".to_string();
        }
        h.status = worst_status(&h.status, &sh.status);
        h.shards.push(sh);
    }
    h
}

#[allow(dead_code)]
pub(crate) fn compute_index_health(idx: &Index) -> IndexHealth {
    let data_nodes = (crate::cluster::snapshot().data_node_count() as i64).max(1);
    let mut h = IndexHealth {
        status: "green".to_string(),
        num_shards: idx.num_shards(),
        num_replicas: idx.num_replicas(),
        active_primary: 0,
        active: 0,
        unassigned: 0,
        shards: vec![],
    };
    if idx.closed {
        return h;
    }
    let assigned_replicas = h.num_replicas.min(data_nodes - 1);
    let unassigned_per_shard = h.num_replicas - assigned_replicas;
    h.active_primary = h.num_shards;
    h.active = h.num_shards * (1 + assigned_replicas);
    h.unassigned = h.num_shards * unassigned_per_shard;
    if h.unassigned > 0 {
        h.status = "yellow".to_string();
    }
    for _ in 0..h.num_shards {
        let mut sh = ShardHealth {
            status: "green".to_string(),
            primary_active: true,
            active_shards: 1 + assigned_replicas,
            relocating: 0,
            initializing: 0,
            unassigned: 0,
        };
        if unassigned_per_shard > 0 {
            sh.status = "yellow".to_string();
            sh.unassigned = unassigned_per_shard;
        }
        h.shards.push(sh);
    }
    h
}

pub(crate) fn doc_write_shards(idx: &Index) -> Value {
    let snap = crate::cluster::snapshot();
    if !snap.multi_node {
        return json!({"total": 1 + idx.num_replicas(), "successful": 1, "failed": 0});
    }
    let dn = (snap.data_node_count() as i64).max(1);
    let total = 1 + idx.num_replicas();
    let succ = total.min(dn);
    json!({"total": total, "successful": succ, "failed": 0})
}

pub(crate) fn refresh_shard_counts(idx: &Index) -> (i64, i64) {
    let snap = crate::cluster::snapshot();
    if !snap.multi_node {
        return (idx.num_shards(), idx.num_shards());
    }
    let dn = (snap.data_node_count() as i64).max(1);
    let copies = 1 + idx.num_replicas();
    let assigned = copies.min(dn);
    (idx.num_shards() * copies, idx.num_shards() * assigned)
}

pub(crate) fn worst_status(a: &str, b: &str) -> String {
    let rank = |s: &str| match s {
        "green" => 0,
        "yellow" => 1,
        "red" => 2,
        _ => 0,
    };
    if rank(b) > rank(a) {
        b.to_string()
    } else {
        a.to_string()
    }
}

#[derive(Default)]
struct HealthNodeCondition {
    operator: &'static str,
    count: i32,
}

impl HealthNodeCondition {
    fn parse(expr: &str) -> Result<Self, ApiError> {
        if expr.is_empty() {
            return Ok(Self::default());
        }
        let mut operator = "=";
        let mut number = expr;
        for prefix in [">=", "<=", ">", "<", "ge(", "le(", "gt(", "lt("] {
            let Some(rest) = expr.strip_prefix(prefix) else { continue };
            operator = prefix;
            number = rest;
            if prefix.ends_with('(') {
                let Some((last_pos, last)) = number.char_indices().next_back() else {
                    return Err(ApiError::new(
                        "string_index_out_of_bounds_exception",
                        "Range [3, 2) out of bounds for length 3",
                        500,
                    ));
                };
                // OpenSearch removes the last UTF-16 code unit even for an incomplete expression.
                if last.len_utf16() == 1 {
                    number = &number[..last_pos];
                }
            }
            break;
        }
        // Integer.parseInt accepts decimal digits represented by one UTF-16 code unit.
        let normalized = if number.is_ascii() {
            Cow::Borrowed(number)
        } else {
            Cow::Owned(number.chars().map(|ch| {
                if ch.is_ascii() || ch.len_utf16() != 1 || !crate::uchar::is_digit(ch) {
                    return ch;
                }
                let mut start = u32::from(ch);
                while char::from_u32(start - 1).is_some_and(crate::uchar::is_digit) {
                    start -= 1;
                }
                char::from(b'0' + ((u32::from(ch) - start) % 10) as u8)
            }).collect::<String>())
        };
        let count = normalized.parse::<i32>().map_err(|_| {
            ApiError::new("number_format_exception", &format!("For input string: \"{number}\""), 400)
        })?;
        Ok(Self { operator, count })
    }

    fn satisfied(&self, nodes: usize) -> bool {
        let nodes = nodes as i64;
        let count = i64::from(self.count);
        match self.operator {
            ">=" | "ge(" => nodes >= count,
            "<=" | "le(" => nodes <= count,
            ">" | "gt(" => nodes > count,
            "<" | "lt(" => nodes < count,
            "=" => nodes == count,
            _ => true,
        }
    }
}

fn one_decimal(v: f64) -> Value {
    format!("{:.1}", v)
        .parse::<Number>()
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

pub fn handle_health_shared(store: &crate::http::Shared, req: &Req, index_spec: &str) -> Response {
    handle_health_impl(None, Some(store), req, index_spec)
}

pub fn handle_health(store: &mut Store, req: &Req, index_spec: &str) -> Response {
    handle_health_impl(Some(store), None, req, index_spec)
}

fn handle_health_impl(
    direct_store: Option<&Store>,
    shared_store: Option<&crate::http::Shared>,
    req: &Req,
    index_spec: &str,
) -> Response {
    if req.method != "GET" && req.method != "HEAD" {
        return method_not_allowed(req, &["GET"]);
    }
    let defaults = ResolveOpts2 {
        expand: Some(["open", "closed", "hidden"].into_iter().map(|state| (state.to_string(), true)).collect()),
        ..Default::default()
    };
    let mut options = match parse_resolve_params(req, defaults) {
        Ok(options) => options,
        Err(e) => return err_response(e),
    };
    if let Some(value) = req.param("ignore_throttled") {
        if let Err(shown) = flag_value(&Value::String(value.to_string()), true) {
            return err_response(err_not_boolean("ignore_throttled", &shown));
        }
    }
    let is_local = match param_as_boolean(req, "local", false) {
        Ok(local) => local,
        Err(e) => return err_response(e),
    };
    let ensure_node_weighed_in = match param_as_boolean(req, "ensure_node_weighed_in", false) {
        Ok(ensure) => ensure,
        Err(e) => return err_response(e),
    };
    for key in ["cluster_manager_timeout", "master_timeout"] {
        let Some(value) = req.param(key) else { continue };
        if key == "master_timeout" && req.has_param("cluster_manager_timeout") {
            return err_response(ApiError::new(
                "parse_exception",
                "Please only use one of the request parameters [master_timeout, cluster_manager_timeout].",
                400,
            ));
        }
        if let Err(reason) = crate::painless::decay::time_value_millis(value, key) {
            return err_response(ApiError::bad(&reason));
        }
    }
    let mut wait_duration = std::time::Duration::from_secs(5);
    if let Some(timeout) = req.param("timeout") {
        match crate::painless::decay::time_value_millis(timeout, "timeout") {
            Ok(millis) if millis >= 0 => {
                wait_duration = wait_duration.min(std::time::Duration::from_millis(millis as u64));
            }
            Ok(_) => {}
            Err(reason) => return err_response(ApiError::bad(&reason)),
        }
    }
    if let Some(v) = req.param("wait_for_status") {
        let up = v.to_uppercase();
        if up != "GREEN" && up != "YELLOW" && up != "RED" {
            return err_response(ApiError::new(
                "illegal_argument_exception",
                &format!(
                    "No enum constant org.opensearch.cluster.health.ClusterHealthStatus.{}",
                    up
                ),
                400,
            ));
        }
    }
    for flag in ["wait_for_no_relocating_shards", "wait_for_no_initializing_shards"] {
        if let Err(e) = param_as_boolean(req, flag, false) {
            return err_response(e);
        }
    }
    if let Some(v) = req.param("wait_for_active_shards") {
        if v != "all" {
            match v.parse::<i32>() {
                Ok(n) if n < 0 => {
                    return err_response(ApiError::new(
                        "illegal_argument_exception",
                        "shard count cannot be a negative value",
                        400,
                    ));
                }
                Ok(_) => {}
                Err(_) => {
                    return err_response(
                        ApiError::new(
                            "illegal_argument_exception",
                            &format!("cannot parse ActiveShardCount[{}]", v),
                            400,
                        )
                        .caused_by(ApiError::new(
                            "number_format_exception",
                            &format!("For input string: \"{}\"", v),
                            400,
                        )),
                    );
                }
            }
        }
    }
    if let Some(v) = req.param("wait_for_events") {
        let valid = matches!(
            v.to_lowercase().as_str(),
            "immediate" | "urgent" | "high" | "normal" | "low" | "languid"
        );
        if !valid {
            return err_response(ApiError::new(
                "illegal_argument_exception",
                &format!("No enum constant org.opensearch.common.Priority.{}", v.to_uppercase()),
                400,
            ));
        }
    }
    if let Some(e) = validate_known_params(req, HEALTH_KNOWN_PARAMS, "/_cluster/health") {
        return err_response(e);
    }
    if ensure_node_weighed_in {
        if !is_local {
            return err_response(ApiError::new(
                "action_request_validation_exception",
                "Validation Failed: 1: not a local request to ensure local node commissioned or weighed in;",
                400,
            ));
        }
        let weighed_away = if let Some(s) = direct_store {
            crate::http::weighted_api::is_local_node_weighed_away(s)
        } else if let Some(sh) = shared_store {
            let guard = sh.read().unwrap_or_else(|e| e.into_inner());
            crate::http::weighted_api::is_local_node_weighed_away(&guard)
        } else {
            false
        };
        if weighed_away {
            return err_response(ApiError::new(
                "node_weighed_away_exception",
                "local node is weighed away",
                421,
            ));
        }
    }

    let node_condition = match HealthNodeCondition::parse(req.param("wait_for_nodes").unwrap_or_default()) {
        Ok(condition) => condition,
        Err(e) => return err_response(e),
    };
    let level = req.param("level").unwrap_or("").to_string();
    let include_indices = level == "indices" || level == "shards";
    // Wait for cluster discovery/nodes BEFORE acquiring any Store lock so
    // node-join callbacks and concurrent writers are never stalled.
    let mut snap = crate::cluster::snapshot();
    if snap.multi_node {
        if (!is_local && snap.manager_id.is_empty()) || !node_condition.satisfied(snap.nodes.len()) {
            let deadline = std::time::Instant::now() + wait_duration;
            while std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(100));
                snap = crate::cluster::snapshot();
                if (is_local || !snap.manager_id.is_empty())
                    && node_condition.satisfied(snap.nodes.len())
                {
                    break;
                }
            }
        }
        if !is_local && snap.manager_id.is_empty() {
            return json_response(
                503,
                json!({
                    "error": {
                        "root_cause": [{"type": "cluster_manager_not_discovered_exception", "reason": Value::Null}],
                        "type": "cluster_manager_not_discovered_exception",
                        "reason": Value::Null,
                    },
                    "status": 503,
                }),
            );
        }
    }

    let read_guard = shared_store.map(|sh| sh.read().unwrap_or_else(|e| e.into_inner()));
    let store: &Store = match (direct_store, read_guard.as_deref()) {
        (Some(s), _) => s,
        (None, Some(s)) => s,
        (None, None) => unreachable!(),
    };
    // Health waits for named indices to exist. Unmatched wildcards contribute no indices.
    options.ignore_unavailable = false;
    options.allow_no_indices = None;
    let (names, missing) = match resolve_spec2(store, index_spec, &options) {
        Ok(names) => (names, false),
        Err(_) => (Vec::new(), true),
    };

    let mut status = "green".to_string();
    let mut total_prim: i64 = 0;
    let mut total_active: i64 = 0;
    let mut total_unassigned: i64 = 0;
    if missing {
        status = "red".to_string();
    }
    let mut per_index: Vec<(String, IndexHealth)> = vec![];
    for idx in names.iter().filter_map(|name| store.indices.get(name)) {
        let h = compute_index_health_alloc(store, idx);
        status = worst_status(&status, &h.status);
        total_prim += h.active_primary;
        total_active += h.active;
        total_unassigned += h.unassigned;
        per_index.push((idx.name.clone(), h));
    }

    let mut timed_out = missing;
    if !missing {
        if let Some(v) = req.param("wait_for_status") {
            if !v.is_empty() {
                let rank = |s: &str| match s {
                    "green" => 0,
                    "yellow" => 1,
                    "red" => 2,
                    _ => 0,
                };
                if rank(&status) > rank(&v.to_lowercase()) {
                    timed_out = true;
                }
            }
        }
        if let Some(v) = req.param("wait_for_active_shards") {
            if !v.is_empty() {
                if v == "all" {
                    if total_unassigned > 0 {
                        timed_out = true;
                    }
                } else if let Ok(n) = v.parse::<i64>() {
                    if n > total_active {
                        timed_out = true;
                    }
                }
            }
        }
    }
    if snap.multi_node && is_local && snap.manager_id.is_empty() {
        status = "red".to_string();
    }
    timed_out = timed_out || !node_condition.satisfied(snap.nodes.len());

    let total = total_active + total_unassigned;
    let pct = if total > 0 {
        total_active as f64 / total as f64 * 100.0
    } else {
        100.0
    };
    let discovered = !snap.manager_id.is_empty();

    let mut body = Map::new();
    body.insert("cluster_name".into(), json!(snap.cluster_name));
    body.insert("status".into(), json!(status));
    body.insert("timed_out".into(), json!(timed_out));
    body.insert("number_of_nodes".into(), json!(snap.nodes.len()));
    body.insert("number_of_data_nodes".into(), json!(snap.data_node_count()));
    body.insert("discovered_master".into(), json!(discovered));
    body.insert("discovered_cluster_manager".into(), json!(discovered));
    body.insert("active_primary_shards".into(), json!(total_prim));
    body.insert("active_shards".into(), json!(total_active));
    body.insert("relocating_shards".into(), json!(0));
    body.insert("initializing_shards".into(), json!(0));
    body.insert("unassigned_shards".into(), json!(total_unassigned));
    body.insert("delayed_unassigned_shards".into(), json!(0));
    body.insert("number_of_pending_tasks".into(), json!(0));
    body.insert("number_of_in_flight_fetch".into(), json!(0));
    body.insert("task_max_waiting_in_queue_millis".into(), json!(0));
    body.insert("active_shards_percent_as_number".into(), one_decimal(pct));
    if req.bool_param("human") {
        body.insert("task_max_waiting_in_queue".into(), json!("0s"));
    }
    if include_indices {
        let mut out = Map::new();
        for (name, h) in &per_index {
            let mut entry = Map::new();
            entry.insert("status".into(), json!(h.status));
            entry.insert("number_of_shards".into(), json!(h.num_shards));
            entry.insert("number_of_replicas".into(), json!(h.num_replicas));
            entry.insert("active_primary_shards".into(), json!(h.active_primary));
            entry.insert("active_shards".into(), json!(h.active));
            entry.insert("relocating_shards".into(), json!(0));
            entry.insert("initializing_shards".into(), json!(0));
            entry.insert("unassigned_shards".into(), json!(h.unassigned));
            if level == "shards" {
                let mut shards = Map::new();
                for (i, sh) in h.shards.iter().enumerate() {
                    shards.insert(
                        i.to_string(),
                        json!({
                            "status": sh.status,
                            "primary_active": sh.primary_active,
                            "active_shards": sh.active_shards,
                            "relocating_shards": sh.relocating,
                            "initializing_shards": sh.initializing,
                            "unassigned_shards": sh.unassigned,
                        }),
                    );
                }
                entry.insert("shards".into(), Value::Object(shards));
            }
            out.insert(name.clone(), Value::Object(entry));
        }
        body.insert("indices".into(), Value::Object(out));
    }
    let code = if timed_out { 408 } else { 200 };
    json_response(code, Value::Object(body))
}

// -------------------------------------------------------------------- state

fn state_nodes() -> Value {
    let snap = crate::cluster::snapshot();
    let mut out = Map::new();
    for n in &snap.nodes {
        let mut attrs = node_attributes();
        if let Some(obj) = attrs.as_object_mut() {
            for (k, v) in &n.attrs {
                obj.insert(k.clone(), json!(v));
            }
        }
        let taddr = if n.transport_addr.is_empty() {
            NODE_TRANSPORT.to_string()
        } else {
            n.transport_addr.clone()
        };
        out.insert(
            n.id.clone(),
            json!({
                "name": n.name,
                "ephemeral_id": NODE_EPHEMERAL,
                "transport_address": taddr,
                "attributes": attrs,
                "roles": n.roles,
                "version": NODE_VERSION,
            }),
        );
    }
    Value::Object(out)
}

pub fn handle_cluster_state(
    store: &mut Store,
    req: &Req,
    metrics: &str,
    index_spec: &str,
) -> Response {
    if req.method != "GET" && req.method != "HEAD" {
        return method_not_allowed(req, &["GET"]);
    }
    if let Err(e) = param_as_boolean(req, "local", false) {
        return err_response(e);
    }
    for key in ["cluster_manager_timeout", "master_timeout"] {
        let Some(value) = req.param(key) else { continue };
        if key == "master_timeout" && req.has_param("cluster_manager_timeout") {
            return err_response(ApiError::new(
                "parse_exception",
                "Please only use one of the request parameters [master_timeout, cluster_manager_timeout].",
                400,
            ));
        }
        if let Err(reason) = crate::painless::decay::time_value_millis(value, key) {
            return err_response(ApiError::bad(&reason));
        }
    }
    if let Some(raw) = req.param("wait_for_metadata_version") {
        match raw.parse::<i64>() {
            Ok(v) if v < 1 => {
                return err_response(ApiError::bad(&format!(
                    "provided waitForMetadataVersion should be >= 1, but instead is [{}]",
                    v
                )));
            }
            Ok(_) => {}
            Err(_) => {
                return err_response(ApiError::bad(&format!(
                    "Failed to parse long parameter [wait_for_metadata_version] with value [{}]",
                    raw
                )));
            }
        }
    }
    let mut requested: Vec<String> = vec![];
    let metrics = if metrics.is_empty() { "_all" } else { metrics };
    if metrics == "_all" {
        for m in [
            "version",
            "master_node",
            "cluster_manager_node",
            "nodes",
            "metadata",
            "routing_table",
            "routing_nodes",
            "blocks",
        ] {
            requested.push(m.to_string());
        }
    } else {
        for m in metrics.split(',') {
            requested.push(m.to_string());
        }
    }
    let want = |m: &str| requested.iter().any(|r| r == m);
    if want("metadata") {
        if let Err(e) = param_as_boolean(req, "flat_settings", false) {
            return err_response(e);
        }
    }

    let mut resp_headers: Vec<(&str, String)> = vec![];
    if want("master_node") {
        resp_headers.push((
            "warning",
            "299 OpenSearch-3.10.1-00000000 \"[cluster_manager_node] is deprecated\"".to_string(),
        ));
    }

    let snap = crate::cluster::snapshot();
    let mut body = Map::new();
    body.insert("cluster_name".into(), json!(snap.cluster_name));
    body.insert("cluster_uuid".into(), json!(snap.cluster_uuid));
    if want("version") {
        body.insert("version".into(), json!(store.state_version));
        body.insert("state_uuid".into(), json!(STATE_UUID));
    }
    if want("master_node") {
        body.insert("master_node".into(), json!(snap.manager_id));
    }
    if want("cluster_manager_node") {
        body.insert("cluster_manager_node".into(), json!(snap.manager_id));
    }
    if want("nodes") {
        body.insert("nodes".into(), state_nodes());
    }
    let indices: Vec<&Index> = if !index_spec.is_empty() {
        resolve_indices(store, index_spec, false, true, true).unwrap_or_default()
    } else {
        resolve_indices(store, "*", false, true, false).unwrap_or_default()
    };
    if want("metadata") {
        body.insert("metadata".into(), build_state_metadata(store, &indices));
    }
    if want("routing_table") {
        body.insert("routing_table".into(), build_routing_table(store, &indices));
    }
    if want("routing_nodes") {
        body.insert("routing_nodes".into(), build_routing_nodes(store, &indices));
    }
    if want("blocks") {
        body.insert("blocks".into(), build_blocks(&indices));
    }
    let mut resp = json_response(200, Value::Object(body));
    for (k, v) in resp_headers {
        resp.headers_mut().insert(
            axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            v.parse().unwrap(),
        );
    }
    resp
}

fn build_state_metadata(store: &Store, indices: &[&Index]) -> Value {
    let mut idx_map = Map::new();
    for idx in indices {
        let state = if idx.closed { "close" } else { "open" };
        let mut aliases = Map::new();
        for (name, def) in &idx.aliases {
            aliases.insert(name.clone(), def.clone());
        }
        let mut prim_terms = Map::new();
        for sh in 0..idx.num_shards().max(0) as usize {
            prim_terms.insert(
                sh.to_string(),
                json!(store.shard_primary_term(&idx.name, sh)),
            );
        }
        idx_map.insert(
            idx.name.clone(),
            json!({
                "version": 1,
                "mapping_version": idx.mapping_version,
                "settings_version": 1,
                "aliases_version": 1,
                "routing_num_shards": 1,
                "state": state,
                "settings": index_settings_for_metadata(idx),
                "mappings": mappings_for_metadata(idx),
                "aliases": Value::Object(aliases),
                "primary_terms": Value::Object(prim_terms),
            }),
        );
    }
    let snap = crate::cluster::snapshot();
    let mut meta = Map::new();
    meta.insert("cluster_uuid".into(), json!(snap.cluster_uuid));
    meta.insert(
        "cluster_coordination".into(),
        json!({
            "term": snap.term,
            "last_committed_config": snap.last_committed_config,
            "last_accepted_config": snap.last_accepted_config,
            "voting_config_exclusions": snap.voting_config_exclusions,
        }),
    );
    meta.insert("templates".into(), json!({}));
    meta.insert("indices".into(), Value::Object(idx_map));
    if store.weighted_init && !store.weighted_weights.is_empty() && !store.weighted_attr.is_empty()
    {
        let mut wmap = Map::new();
        for (k, &v) in &store.weighted_weights {
            wmap.insert(k.clone(), json!(v));
        }
        meta.insert(
            "weighted_shard_routing".into(),
            json!({
                "awareness": { store.weighted_attr.clone(): Value::Object(wmap) },
                "_version": store.weighted_version,
            }),
        );
    }
    if !store.decom_attr.is_empty() && !store.decom_value.is_empty() && !store.decom_status.is_empty() {
        meta.insert(
            "decommissionedAttribute".into(),
            json!({
                "awareness": { store.decom_attr.clone(): store.decom_value.clone() },
                "status": store.decom_status.to_lowercase(),
                "requestID": store.decom_req_id.clone(),
            }),
        );
    }
    Value::Object(meta)
}

fn index_settings_for_metadata(idx: &Index) -> Value {
    let mut inner = Map::new();
    inner.insert(
        "number_of_shards".into(),
        json!(idx.num_shards().to_string()),
    );
    inner.insert(
        "number_of_replicas".into(),
        json!(idx.num_replicas().to_string()),
    );
    inner.insert("provided_name".into(), json!(idx.name));
    inner.insert(
        "creation_date".into(),
        json!(idx.creation_date.to_string()),
    );
    inner.insert("uuid".into(), json!(idx.uuid));
    inner.insert("version".into(), json!({"created": VERSION_CREATED}));
    for (k, v) in &idx.settings {
        if let Value::Object(m) = v {
            if k != "index" {
                for (k2, v2) in m {
                    inner.insert(k2.clone(), json!(settings_value_string(v2)));
                }
                continue;
            }
        }
        let key = k.strip_prefix("index.").unwrap_or(k);
        if key != "index" {
            inner.insert(key.to_string(), json!(settings_value_string(v)));
        }
    }
    json!({"index": Value::Object(inner)})
}

fn mappings_for_metadata(idx: &Index) -> Value {
    let props = idx
        .mappings
        .get("properties")
        .and_then(|p| p.as_object())
        .cloned()
        .unwrap_or_default();
    json!({"_doc": {"properties": Value::Object(props)}})
}

fn build_routing_table(store: &Store, indices: &[&Index]) -> Value {
    let mut idx_map = Map::new();
    for idx in indices {
        let mut shards = Map::new();
        if !idx.closed {
            let alloc = crate::http::allocation_api::index_allocation(store, idx);
            for (i, sh_copies) in alloc.shards.iter().enumerate() {
                let mut copies: Vec<Value> = vec![];
                for c in sh_copies {
                    if c.state == "STARTED" {
                        copies.push(json!({
                            "index": idx.name,
                            "shard": i,
                            "primary": c.primary,
                            "state": "STARTED",
                            "node": c.node_id,
                            "allocation_id": {"id": c.node_id},
                            "recovery_source": {"type": "PEER"},
                            "unassigned_info": Value::Null,
                        }));
                    } else {
                        let reason = if c.unassigned_reason.is_empty() {
                            "INDEX_CREATED"
                        } else {
                            c.unassigned_reason.as_str()
                        };
                        copies.push(json!({
                            "index": idx.name,
                            "shard": i,
                            "primary": c.primary,
                            "state": "UNASSIGNED",
                            "node": Value::Null,
                            "allocation_id": {"id": ""},
                            "recovery_source": {"type": "PEER"},
                            "unassigned_info": {
                                "reason": reason,
                                "at": format_utc_millis(idx.creation_date),
                                "last_allocation_status": "no_valid_shard_copy",
                            },
                        }));
                    }
                }
                shards.insert(i.to_string(), Value::Array(copies));
            }
        }
        idx_map.insert(idx.name.clone(), json!({"shards": Value::Object(shards)}));
    }
    json!({"indices": Value::Object(idx_map)})
}

fn build_routing_nodes(store: &Store, indices: &[&Index]) -> Value {
    let snap = crate::cluster::snapshot();
    let mut by_node: Map<String, Value> = Map::new();
    for n in &snap.nodes {
        by_node.insert(n.id.clone(), Value::Array(vec![]));
    }
    let mut unassigned: Vec<Value> = vec![];
    for idx in indices {
        if idx.closed {
            continue;
        }
        let alloc = crate::http::allocation_api::index_allocation(store, idx);
        for (i, sh_copies) in alloc.shards.iter().enumerate() {
            for c in sh_copies {
                if c.state == "STARTED" {
                    let entry = by_node
                        .entry(c.node_id.clone())
                        .or_insert_with(|| Value::Array(vec![]));
                    if let Value::Array(arr) = entry {
                        arr.push(json!({
                            "index": idx.name, "shard": i, "primary": c.primary, "state": "STARTED", "node": c.node_id,
                        }));
                    }
                } else {
                    unassigned.push(json!({
                        "index": idx.name, "shard": i, "primary": c.primary, "state": "UNASSIGNED", "node": Value::Null,
                    }));
                }
            }
        }
    }
    json!({
        "nodes": Value::Object(by_node),
        "unassigned": unassigned,
    })
}

fn build_blocks(indices: &[&Index]) -> Value {
    let mut blocks = Map::new();
    for idx in indices {
        if idx.closed {
            blocks.insert(
                idx.name.clone(),
                json!({
                    "4": {
                        "description": "index closed",
                        "retryable": false,
                        "levels": ["read", "write"],
                    }
                }),
            );
        }
    }
    json!({"indices": Value::Object(blocks)})
}

// -------------------------------------------------------------------- stats

const CLUSTER_STATS_KNOWN_PARAMS: &[&str] = &[
    "timeout",
    "human",
    "pretty",
    "filter_path",
    "format",
    "error_trace",
];

pub fn handle_cluster_stats(store: &mut Store, req: &Req, _node_spec: &str) -> Response {
    if req.method != "GET" && req.method != "HEAD" {
        return method_not_allowed(req, &["GET"]);
    }
    if let Some(v) = req.param("timeout") {
        if let Err(reason) = crate::painless::decay::time_value_millis(v, "ClusterStatsRequest.timeout") {
            return err_response(ApiError::bad(&reason));
        }
    }
    if let Some(e) = validate_known_params(req, CLUSTER_STATS_KNOWN_PARAMS, &req.path) {
        return err_response(e);
    }
    let names: Vec<String> = resolve_indices(store, "*", false, true, false)
        .map(|v| v.iter().map(|i| i.name.clone()).collect())
        .unwrap_or_default();
    let snap = crate::cluster::snapshot();
    let mut open: i64 = 0;
    let mut field_types: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    let mut doc_count: i64 = 0;
    let mut store_bytes: i64 = 0;
    let mut segment_count: i64 = 0;
    let mut total_primaries: i64 = 0;
    let mut total_shards: i64 = 0;
    let mut status = "green";
    for name in &names {
        let idx = match store.indices.get_mut(name) {
            Some(i) => i,
            None => continue,
        };
        if idx.closed {
            continue;
        }
        open += 1;
        doc_count += idx.live_doc_count() as i64;
        store_bytes += idx.store_bytes();
        segment_count += idx.segments.segments.len() as i64 + i64::from(!idx.docs.is_empty());
        idx.ensure_field_types();
        for ft in idx.field_types.values() {
            *field_types.entry(ft.clone()).or_insert(0) += 1;
        }
    }
    for name in &names {
        let Some(idx) = store.indices.get(name) else {
            continue;
        };
        if idx.closed {
            continue;
        }
        let alloc = crate::http::allocation_api::index_allocation(store, idx);
        for copies in &alloc.shards {
            for c in copies {
                if c.primary {
                    total_primaries += 1;
                    if c.state != "STARTED" {
                        status = "red";
                    }
                } else if c.state != "STARTED" && status != "red" {
                    status = "yellow";
                }
                if c.state == "STARTED" {
                    total_shards += 1;
                }
            }
        }
    }
    if !snap.has_quorum {
        status = "red";
    }
    let mut ft_list: Vec<Value> = vec![];
    for (name, count) in &field_types {
        ft_list.push(json!({"name": name, "count": count, "index_count": 1}));
    }
    ft_list.sort_by(|a, b| {
        a.get("name")
            .and_then(|v| v.as_str())
            .cmp(&b.get("name").and_then(|v| v.as_str()))
    });

    let node_total = snap.nodes.len().max(1);
    let data_nodes = snap.nodes.iter().filter(|n| n.has_role("data")).count();
    let mgr_nodes = snap.nodes.iter().filter(|n| n.has_role("cluster_manager")).count();
    let ingest_nodes = snap.nodes.iter().filter(|n| n.has_role("ingest")).count();
    let replication = if total_primaries > 0 {
        ((total_shards - total_primaries).max(0)) as f64 / total_primaries as f64
    } else {
        0.0
    };
    let body = json!({
        "_nodes": {"total": node_total, "successful": node_total, "failed": 0},
        "cluster_name": snap.cluster_name,
        "cluster_uuid": snap.cluster_uuid,
        "timestamp": now_millis(),
        "status": status,
        "indices": {
            "count": open,
            "shards": {
                "total": total_shards,
                "primaries": total_primaries,
                "replication": replication,
                "index": {"shards": {"min": open, "max": open, "avg": open}},
            },
            "docs": {"count": doc_count, "deleted": 0},
            "store": {"size_in_bytes": store_bytes, "reserved_in_bytes": 0},
            "fielddata": {"memory_size_in_bytes": 0, "evictions": 0},
            "query_cache": {
                "memory_size_in_bytes": 0, "total_count": 0, "hit_count": 0,
                "miss_count": 0, "cache_size": 0, "cache_count": 0, "evictions": 0,
            },
            "completion": {"size_in_bytes": 0},
            "segments": {
                "count": segment_count, "memory_in_bytes": 0, "terms_memory_in_bytes": 0,
                "stored_fields_memory_in_bytes": 0, "term_vectors_memory_in_bytes": 0,
                "norms_memory_in_bytes": 0, "points_memory_in_bytes": 0,
                "doc_values_memory_in_bytes": 0, "index_writer_memory_in_bytes": 0,
                "version_map_memory_in_bytes": 0, "fixed_bit_set_memory_in_bytes": 0,
            },
            "mappings": {"field_types": ft_list},
            "analysis": {
                "char_filter_types": [], "tokenizer_types": [], "filter_types": [],
                "analyzer_types": [], "built_in_char_filters": [], "built_in_tokenizers": [],
                "built_in_filters": [], "built_in_analyzers": [],
            },
        },
        "nodes": {
            "count": {
                "total": node_total,
                "data": data_nodes,
                "cluster_manager": mgr_nodes,
                "ingest": ingest_nodes,
            },
            "versions": [NODE_VERSION],
            "os": {
                "available_processors": 8, "allocated_processors": 8,
                "names": [], "pretty_names": [],
                "mem": {"total_in_bytes": 1},
            },
            "process": {
                "cpu": {"percent": 0},
                "open_file_descriptors": {"min": 0, "max": 0, "avg": 0},
            },
            "jvm": {
                "max_uptime_in_millis": 1, "versions": [],
                "mem": {"heap_used_in_bytes": 1, "heap_max_in_bytes": 1},
                "threads": 1,
            },
            "fs": {"total_in_bytes": 1, "free_in_bytes": 1, "available_in_bytes": 1},
            "plugins": [],
        },
    });
    json_response(200, body)
}

// ---------------------------------------------------------- cluster settings

const CLUSTER_SETTING_PREFIXES: &[&str] = &[
    "cluster.",
    "indices.",
    "index.",
    "search.",
    "discovery.",
    "node.",
    "action.",
    "gateway.",
    "http.",
    "transport.",
    "thread_pool.",
    "path.",
    "bootstrap.",
    "script.",
    "snapshot.",
    "repositories.",
    "ingest.",
    "plugins.",
];

const CLUSTER_SETTING_EXACT: &[&str] = &[
    "cluster.name",
    "discovery.type",
    "node.name",
    "node.roles",
    "search.max_open_scroll_context",
    "indices.query.bool.max_clause_count",
    "search.max_keep_alive",
    "indices.recovery.max_bytes_per_sec",
    "cluster.max_shards_per_node",
    "cluster.routing.allocation.enable",
];

const KNOWN_CLUSTER_SUB_PREFIXES: &[&str] = &[
    "cluster.routing.",
    "cluster.blocks.",
    "cluster.indices.",
    "cluster.remote.",
    "cluster.metadata.",
    "cluster.decommission.",
    "cluster.persistent.",
    "cluster.search.",
    "cluster.fault_detection.",
    "cluster.election.",
    "cluster.follower_lag.",
    "cluster.no_cluster_manager_block",
    "cluster.no_master_block",
    "cluster.auto_shrink_voting_configuration",
];

fn is_known_cluster_setting(key: &str) -> bool {
    if CLUSTER_SETTING_EXACT.contains(&key) {
        return true;
    }
    if key.starts_with("index.") {
        return false;
    }
    if key.starts_with("cluster.") {
        return KNOWN_CLUSTER_SUB_PREFIXES
            .iter()
            .any(|p| key.starts_with(p));
    }
    CLUSTER_SETTING_PREFIXES.iter().any(|p| key.starts_with(p))
}

fn cluster_defaults_for() -> Map<String, Value> {
    let mut d = Map::new();
    d.insert("cluster.name".into(), json!(CLUSTER_NAME));
    d.insert("discovery.type".into(), json!("single-node"));
    d.insert("search.max_open_scroll_context".into(), json!("500"));
    d.insert(
        "indices.query.bool.max_clause_count".into(),
        json!("1024"),
    );
    d.insert("search.max_keep_alive".into(), json!("24h"));
    d.insert(
        "node.roles".into(),
        json!(["ingest", "remote_cluster_client", "data", "cluster_manager"]),
    );
    d.insert("cluster.max_shards_per_node".into(), json!("1000"));
    d.insert("node.name".into(), json!(NODE_NAME));
    d.insert("script.painless.regex.enabled".into(), json!("limited"));
    d.insert(
        "script.painless.regex.limit-factor".into(),
        json!(crate::painless::regex::LIMIT_FACTOR.to_string()),
    );
    d.insert("script.max_size_in_bytes".into(), json!("65535"));
    d
}

fn flatten_map(prefix: &str, v: &Value, out: &mut Map<String, Value>) {
    if let Value::Object(m) = v {
        for (k, val) in m {
            flatten_map(&format!("{}{}.", prefix, k), val, out);
        }
        return;
    }
    let key = prefix.strip_suffix('.').unwrap_or(prefix);
    out.insert(key.to_string(), v.clone());
}

pub fn handle_cluster_settings(store: &mut Store, req: &Req) -> Response {
    match req.method.as_str() {
        "GET" | "HEAD" => {
            let flat = match param_as_boolean(req, "flat_settings", false) {
                Ok(v) => v,
                Err(e) => return err_response(e),
            };
            let include_defaults = match param_as_boolean(req, "include_defaults", false) {
                Ok(v) => v,
                Err(e) => return err_response(e),
            };
            if let Err(e) = param_as_boolean(req, "local", false) {
                return err_response(e);
            }
            for key in ["cluster_manager_timeout", "master_timeout"] {
                let Some(value) = req.param(key) else { continue };
                if key == "master_timeout" && req.has_param("cluster_manager_timeout") {
                    return err_response(ApiError::new(
                        "parse_exception",
                        "Please only use one of the request parameters [master_timeout, cluster_manager_timeout].",
                        400,
                    ));
                }
                if let Err(reason) = crate::painless::decay::time_value_millis(value, key) {
                    return err_response(ApiError::bad(&reason));
                }
            }
            let mut body = Map::new();
            if flat {
                body.insert(
                    "persistent".into(),
                    Value::Object((*store.cluster_persistent).clone()),
                );
                body.insert(
                    "transient".into(),
                    Value::Object(store.cluster_transient.clone()),
                );
            } else {
                body.insert(
                    "persistent".into(),
                    settings_to_nested(&store.cluster_persistent),
                );
                body.insert(
                    "transient".into(),
                    settings_to_nested(&store.cluster_transient),
                );
            }
            if include_defaults {
                let mut defs = cluster_defaults_for();
                for k in store.cluster_persistent.keys() {
                    defs.remove(k);
                }
                for k in store.cluster_transient.keys() {
                    defs.remove(k);
                }
                if flat {
                    body.insert("defaults".into(), Value::Object(defs));
                } else {
                    body.insert("defaults".into(), settings_to_nested(&defs));
                }
            }
            json_response(200, Value::Object(body))
        }
        "PUT" => {
            for key in ["cluster_manager_timeout", "master_timeout"] {
                let Some(value) = req.param(key) else { continue };
                if key == "master_timeout" && req.has_param("cluster_manager_timeout") {
                    return err_response(ApiError::new(
                        "parse_exception",
                        "Please only use one of the request parameters [master_timeout, cluster_manager_timeout].",
                        400,
                    ));
                }
                if let Err(reason) = crate::painless::decay::time_value_millis(value, key) {
                    return err_response(ApiError::bad(&reason));
                }
            }
            handle_cluster_settings_put(store, req)
        }
        _ => method_not_allowed(req, &["PUT", "GET"]),
    }
}

fn handle_cluster_settings_put(store: &mut Store, req: &Req) -> Response {
    let ctype = req
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if req.body.is_empty() {
        return err_response(ApiError::new(
            "parse_exception",
            "request body is required",
            400,
        ));
    }
    let base = ctype.split(';').next().unwrap_or("").trim().to_string();
    let body: Option<Map<String, Value>> = match base.as_str() {
        "application/json" | "application/x-ndjson" => match serde_json::from_slice::<Value>(&req.body)
        {
            Ok(Value::Object(m)) => Some(m),
            Ok(_) => {
                return err_response(ApiError::new(
                    "json_parse_exception",
                    "cannot deserialize value of type map",
                    400,
                ))
            }
            Err(e) => {
                return err_response(ApiError::new(
                    "json_parse_exception",
                    &e.to_string(),
                    400,
                ))
            }
        },
        // a YAML body the HTTP layer could not transcode to JSON
        "application/yaml" | "application/x-yaml" | "text/yaml" => {
            let reason = crate::http::xcontent::yaml_to_json(&req.body).err().unwrap_or_default();
            return err_response(ApiError::new("json_parse_exception", &reason, 400));
        }
        _ => None,
    };

    let persistent_raw = body.as_ref().and_then(|b| b.get("persistent")).cloned();
    let transient_raw = body.as_ref().and_then(|b| b.get("transient")).cloned();
    let non_empty = |v: &Option<Value>| matches!(v, Some(Value::Object(m)) if !m.is_empty());
    if !non_empty(&persistent_raw) && !non_empty(&transient_raw) {
        return err_response(ApiError::new(
            "action_request_validation_exception",
            "Validation Failed: 1: no settings to update;",
            400,
        ));
    }
    let old_enable = crate::http::allocation_api::cluster_allocation_enable(store);
    let pre_alloc: Vec<(String, crate::cluster::allocation::IndexAllocation)> =
        if old_enable == "all" {
            store
                .indices
                .values()
                .filter(|idx| !idx.closed)
                .map(|idx| {
                    (
                        idx.name.clone(),
                        crate::http::allocation_api::index_allocation(store, idx),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
    if let Err(e) = apply_cluster_settings(store, "persistent", &persistent_raw) {
        return err_response(e);
    }
    if let Err(e) = apply_cluster_settings(store, "transient", &transient_raw) {
        return err_response(e);
    }
    let new_enable = crate::http::allocation_api::cluster_allocation_enable(store);
    if old_enable == "all" && new_enable != "all" {
        for (name, alloc) in pre_alloc {
            let entry = store.alloc_overrides.entry(name).or_default();
            for (sh, copies) in alloc.shards.iter().enumerate() {
                let ov = entry.entry(sh).or_default();
                let mut reps = Vec::new();
                for c in copies {
                    if c.state == "STARTED" && !c.node_id.is_empty() {
                        if c.primary && ov.primary_node.is_empty() {
                            ov.primary_node = c.node_id.clone();
                        } else if !c.primary {
                            reps.push(c.node_id.clone());
                        }
                    }
                }
                if !reps.is_empty() && ov.replica_nodes.is_empty() {
                    ov.replica_nodes = reps;
                }
            }
        }
    }
    if new_enable == "all" {
        for m in store.alloc_overrides.values_mut() {
            for ov in m.values_mut() {
                ov.cancelled_replicas = 0;
                ov.cancel_reason.clear();
            }
        }
    }
    store.bump_state();

    let flat = req.bool_param("flat_settings");
    let mut resp = Map::new();
    resp.insert("acknowledged".into(), json!(true));
    if flat {
        resp.insert(
            "persistent".into(),
            Value::Object((*store.cluster_persistent).clone()),
        );
        resp.insert(
            "transient".into(),
            Value::Object(store.cluster_transient.clone()),
        );
    } else {
        resp.insert(
            "persistent".into(),
            settings_to_nested(&store.cluster_persistent),
        );
        resp.insert(
            "transient".into(),
            settings_to_nested(&store.cluster_transient),
        );
    }
    json_response(200, Value::Object(resp))
}

fn apply_cluster_settings(
    store: &mut Store,
    scope: &str,
    raw: &Option<Value>,
) -> Result<(), ApiError> {
    let raw_map = match raw {
        Some(Value::Object(m)) => m,
        _ => return Ok(()),
    };
    let mut candidates = Map::new();
    flatten_map("", &Value::Object(raw_map.clone()), &mut candidates);
    crate::http::ccs_api::validate_remote_cluster_settings(store, &candidates)?;
    let mut ops: Vec<(String, Option<Value>)> = vec![];
    for (key, val) in &candidates {
        if val.is_null() {
            ops.push((key.clone(), None));
            continue;
        }
        if !is_known_cluster_setting(key) {
            return Err(ApiError::new(
                "settings_exception",
                &format!("{} setting [{}], not recognized", scope, key),
                400,
            ));
        }
        if key.starts_with("cluster.remote.") && key.ends_with(".seeds") {
            let seeds = crate::http::ccs_api::parse_string_slice_setting(val);
            ops.push((
                key.clone(),
                Some(Value::Array(seeds.into_iter().map(Value::String).collect())),
            ));
            continue;
        }
        let str_val = settings_value_string(val);
        if key == "cluster.max_shards_per_node" {
            if str_val.parse::<i64>().is_err() {
                return Err(ApiError::bad(&format!(
                    "Failed to parse value [{}] for setting [cluster.max_shards_per_node]",
                    str_val
                )));
            }
        } else if key == "cluster.routing.allocation.enable" {
            let valid = matches!(
                str_val.as_str(),
                "all" | "primaries" | "new_primaries" | "none"
            );
            if !valid {
                return Err(ApiError::bad(&format!(
                    "Illegal allocation.enable value [{}]",
                    str_val.to_uppercase()
                )));
            }
        }
        ops.push((key.clone(), Some(Value::String(str_val))));
    }
    let target = if scope == "persistent" {
        &mut store.cluster_persistent
    } else {
        &mut store.cluster_transient
    };
    for (key, val) in ops {
        match val {
            None => {
                if key.contains('*') || key.contains('?') {
                    let matching: Vec<String> = target
                        .keys()
                        .filter(|k| crate::resp::glob_match(&key, k))
                        .cloned()
                        .collect();
                    for mk in matching {
                        target.remove(&mk);
                    }
                } else {
                    target.remove(&key);
                }
            }
            Some(v) => {
                target.insert(key, v);
            }
        }
    }
    Ok(())
}

// -------------------------------------------------------- allocation explain

pub fn handle_allocation_explain(store: &mut Store, req: &Req) -> Response {
    if req.method != "GET" && req.method != "POST" {
        return method_not_allowed(req, &["GET", "POST"]);
    }
    let mut body: Map<String, Value> = Map::new();
    if !req.body.is_empty() {
        match serde_json::from_slice::<Value>(&req.body) {
            Ok(Value::Object(m)) => body = m,
            Ok(_) => {
                return err_response(ApiError::new(
                    "x_content_parse_exception",
                    "cannot deserialize value of type map",
                    400,
                ))
            }
            Err(e) => {
                return err_response(ApiError::new(
                    "x_content_parse_exception",
                    &e.to_string(),
                    400,
                ))
            }
        }
    }
    for k in body.keys() {
        if !matches!(
            k.as_str(),
            "index" | "shard" | "primary" | "current_node" | "include_yes_decisions"
                | "include_disk_info"
        ) {
            return err_response(ApiError::new(
                "x_content_parse_exception",
                &format!("[1:2] [cluster/allocation/explain] unknown field [{}]", k),
                400,
            ));
        }
    }

    let mut index_name = body
        .get("index")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut shard_num: i64 = -1;
    let mut primary = false;
    let mut has_shard = false;
    if let Some(v) = body.get("shard") {
        if let Some(f) = to_f64(v) {
            shard_num = f as i64;
        }
        has_shard = true;
    }
    if let Some(v) = body.get("primary") {
        primary = v.as_bool().unwrap_or(false);
    }
    if index_name.is_empty() {
        for name in sorted_index_names(store) {
            let idx = &store.indices[&name];
            if idx.closed {
                continue;
            }
            let alloc = crate::http::allocation_api::index_allocation(store, idx);
            let mut found = false;
            for (s_idx, copies) in alloc.shards.iter().enumerate() {
                for c in copies {
                    if c.state == "UNASSIGNED" {
                        index_name = idx.name.clone();
                        shard_num = s_idx as i64;
                        primary = c.primary;
                        has_shard = true;
                        found = true;
                        break;
                    }
                }
                if found {
                    break;
                }
            }
            if found {
                break;
            }
        }
        if index_name.is_empty() {
            return err_response(ApiError::new(
                "illegal_argument_exception",
                "unable to find any unassigned shards to explain",
                400,
            ));
        }
    }
    if !store.indices.contains_key(&index_name) {
        return err_response(err_index_not_found_named(&index_name));
    }
    if !has_shard || shard_num < 0 {
        return err_response(ApiError::new(
            "action_request_validation_exception",
            "Validation Failed: 1: shard must be specified;2: primary must be specified;",
            400,
        ));
    }
    let idx = &store.indices[&index_name];
    if shard_num >= idx.num_shards() {
        let mut e = ApiError::new(
            "shard_not_found_exception",
            &format!("no shard with id [{}]", shard_num),
            404,
        );
        e.extra = Some(Value::String(shard_num.to_string()));
        return err_response(e);
    }
    let snap = crate::cluster::snapshot();
    if snap.multi_node {
        let alloc = crate::http::allocation_api::index_allocation(store, idx);
        let cfg = crate::http::allocation_api::index_allocation_settings(store, idx);
        return json_response(
            200,
            crate::cluster::allocation::explain_unassigned(
                &snap,
                &alloc,
                shard_num as usize,
                primary,
                &cfg,
            ),
        );
    }
    if primary {
        return json_response(
            200,
            json!({
                "index": idx.name,
                "shard": shard_num,
                "primary": true,
                "current_state": "started",
                "current_node": {
                    "id": NODE_ID,
                    "name": NODE_NAME,
                    "ephemeral_id": NODE_EPHEMERAL,
                    "transport_address": NODE_TRANSPORT,
                    "attributes": node_attributes(),
                },
                "can_remain_on_current_node": "yes",
                "can_rebalance_cluster": "yes",
                "can_rebalance_to_other_node": "no",
                "rebalance_explanation": "no attempt to rebalance",
                "can_allocate": "no",
                "allocate_explanation": "the shard is already allocated",
            }),
        );
    }
    json_response(
        200,
        json!({
            "index": idx.name,
            "shard": shard_num,
            "primary": false,
            "current_state": "unassigned",
            "unassigned_info": {
                "reason": "INDEX_CREATED",
                "at": format_utc_millis(idx.creation_date),
                "last_allocation_status": "no_valid_shard_copy",
            },
            "can_allocate": "no",
            "allocate_explanation": "cannot allocate because a previous copy of the primary shard existed but can no longer be found on the nodes in the cluster",
            "node_allocation_decisions": [{
                "node_id": NODE_ID,
                "node_name": NODE_NAME,
                "transport_address": NODE_TRANSPORT,
                "node_attributes": node_attributes(),
                "node_decision": "no",
                "weight_ranking": 1,
                "deciders": [{
                    "decider": "same_shard",
                    "decision": "NO",
                    "explanation": format!(
                        "a copy of this shard is already allocated to this node [[{}][{}], node[{}], [P], s[STARTED]]",
                        idx.name, shard_num, NODE_ID
                    ),
                }],
            }],
        }),
    )
}

// --------------------------------------------------------------------- misc

pub(crate) fn cluster_setting_str(store: &Store, key: &str) -> String {
    for src in [&store.cluster_transient, &*store.cluster_persistent] {
        if let Some(v) = src.get(key) {
            if !v.is_null() {
                let s = settings_value_string(v);
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }
    String::new()
}

pub(crate) fn cluster_max_buckets(store: &Store) -> usize {
    let v = cluster_setting_str(store, "search.max_buckets");
    v.parse::<usize>().unwrap_or(0)
}

pub(crate) fn count_agg_buckets(v: &Value) -> usize {
    match v {
        Value::Object(m) => {
            let mut n = 0usize;
            for (k, val) in m {
                if k == "buckets" {
                    match val {
                        Value::Array(arr) => {
                            n += arr.len();
                            for item in arr {
                                n += count_agg_buckets(item);
                            }
                        }
                        Value::Object(bm) => {
                            n += bm.len();
                            for item in bm.values() {
                                n += count_agg_buckets(item);
                            }
                        }
                        _ => {}
                    }
                } else {
                    n += count_agg_buckets(val);
                }
            }
            n
        }
        Value::Array(arr) => arr.iter().map(count_agg_buckets).sum(),
        _ => 0,
    }
}

pub(crate) fn auto_create_allowed(store: &Store, _name: &str) -> bool {
    let v = cluster_setting_str(store, "action.auto_create_index");
    let v = v.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("true") {
        return true;
    }
    if v.eq_ignore_ascii_case("false") {
        return false;
    }
    true
}

pub fn handle_voting_config_exclusions(_store: &mut Store, req: &Req) -> Response {
    match req.method.as_str() {
        "POST" => {
            let node_name = req.param("node_name").unwrap_or("").trim();
            let node_names = req.param("node_names").unwrap_or("").trim();
            let node_ids = req.param("node_ids").unwrap_or("").trim();
            let set_count = (!node_name.is_empty() as usize)
                + (!node_names.is_empty() as usize)
                + (!node_ids.is_empty() as usize);
            if set_count != 1 {
                return err_response(ApiError::new(
                    "illegal_argument_exception",
                    "Please set node identifiers correctly. One and only one of [node_name], [node_names] and [node_ids] has to be set",
                    400,
                ));
            }
            let mut names = Vec::new();
            let mut ids = Vec::new();
            if !node_name.is_empty() {
                names.push(node_name.to_string());
            } else if !node_names.is_empty() {
                for p in node_names.split(',') {
                    let p = p.trim();
                    if !p.is_empty() {
                        names.push(p.to_string());
                    }
                }
            } else if !node_ids.is_empty() {
                for p in node_ids.split(',') {
                    let p = p.trim();
                    if !p.is_empty() {
                        ids.push(p.to_string());
                    }
                }
            }
            if let Some(cm) = crate::cluster::global() {
                cm.add_voting_exclusions(&names, &ids);
            }
            axum::response::Response::builder()
                .status(200)
                .body(axum::body::Body::empty())
                .unwrap()
        }
        "DELETE" => {
            const KNOWN: &[&str] = &[
                "wait_for_removal",
                "master_timeout",
                "cluster_manager_timeout",
                "pretty",
                "human",
                "error_trace",
                "filter_path",
            ];
            for (k, _) in &req.query {
                if !KNOWN.contains(&k.as_str()) {
                    return err_response(ApiError::new(
                        "illegal_argument_exception",
                        &format!(
                            "request [/_cluster/voting_config_exclusions] contains unrecognized parameter: [{}]",
                            k
                        ),
                        400,
                    ));
                }
            }
            let wait_for_removal = !req
                .param("wait_for_removal")
                .map(|v| v.trim().eq_ignore_ascii_case("false"))
                .unwrap_or(false);
            if let Some(cm) = crate::cluster::global() {
                if !cm.clear_voting_exclusions(wait_for_removal) {
                    return err_response(ApiError::new(
                        "timeout_exception",
                        "timed out waiting for removal of nodes; if nodes should not be removed, set waitForRemoval to false.",
                        504,
                    ));
                }
            }
            axum::response::Response::builder()
                .status(200)
                .body(axum::body::Body::empty())
                .unwrap()
        }
        _ => method_not_allowed(req, &["POST", "DELETE"]),
    }
}

pub fn handle_pending_tasks(_store: &mut Store, req: &Req) -> Response {
    if req.method != "GET" && req.method != "HEAD" {
        return method_not_allowed(req, &["GET"]);
    }
    if let Err(e) = crate::http::shared::param_as_boolean(req, "local", false) {
        return err_response(e);
    }
    for k in ["master_timeout", "cluster_manager_timeout"] {
        if let Some(raw) = req.param(k) {
            if !raw.is_empty() {
                if let Err(msg) = crate::painless::decay::time_value_millis(raw, k) {
                    return err_response(ApiError::bad(&msg));
                }
            }
        }
    }
    json_response(200, json!({"tasks": []}))
}

pub fn handle_remote_info(store: &mut Store, req: &Req) -> Response {
    crate::http::ccs_api::handle_remote_info_ccs(store, req)
}

#[allow(dead_code)]
pub fn snapshot_state(_store: &mut Store) -> Value {
    Value::Object(Map::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, RwLock};

    #[test]
    fn handle_health_shared_reads_without_write_lock() {
        let store: crate::http::Shared = Arc::new(RwLock::new(Store::new()));
        // Hold a concurrent read lock to prove handle_health_shared never takes write().
        let _reader = store.read().unwrap();
        let req = Req {
            method: "GET".into(),
            path: "/_cluster/health".into(),
            query: vec![],
            headers: Default::default(),
            body: vec![],
            cancel: Default::default(),
            index_access: None,
        };
        let resp = handle_health_shared(&store, &req, "");
        assert_eq!(resp.status().as_u16(), 200);
    }

    #[test]
    fn cluster_stats_reports_live_docs_and_cluster_identity() {
        let mut store = Store::new();
        let mut idx = Index::skeleton("stats-idx");
        idx.docs.insert("1".into(), json!({"a": 1}));
        idx.order.push("1".into());
        store.indices.insert("stats-idx".into(), idx);
        let req = Req {
            method: "GET".into(),
            path: "/_cluster/stats".into(),
            query: vec![],
            headers: Default::default(),
            body: vec![],
            cancel: Default::default(),
            index_access: None,
        };
        let resp = handle_cluster_stats(&mut store, &req, "");
        assert_eq!(resp.status().as_u16(), 200);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let bytes = rt
            .block_on(axum::body::to_bytes(resp.into_body(), 1 << 20))
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["indices"]["docs"]["count"], 1);
        assert_eq!(v["nodes"]["count"]["total"], 1);
        assert_eq!(v["status"], "yellow");

        store.indices.get_mut("stats-idx").unwrap().settings.insert("number_of_replicas".into(), json!("0"));
        let resp2 = handle_cluster_stats(&mut store, &req, "");
        let bytes2 = rt
            .block_on(axum::body::to_bytes(resp2.into_body(), 1 << 20))
            .unwrap();
        let v2: Value = serde_json::from_slice(&bytes2).unwrap();
        assert_eq!(v2["status"], "green");
    }
}
