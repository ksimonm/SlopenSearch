//! `/_plugins/_alerting/monitors` Alerting monitors, execution, and alerts API.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use axum::http::HeaderMap;
use axum::response::Response;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::errors::{err_response, json_response, ApiError};
use crate::http::{dispatch, method_not_allowed, Req};
use crate::model::{now_millis, Store};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AlertMonitorRecord {
    pub id: String,
    pub version: i64,
    pub monitor: Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AlertRecord {
    pub id: String,
    pub monitor_id: String,
    pub monitor_name: String,
    pub trigger_id: String,
    pub trigger_name: String,
    pub state: String, // "ACTIVE", "ACKNOWLEDGED", "COMPLETED"
    pub severity: String,
    pub start_time: i64,
    pub last_notification_time: i64,
    pub acknowledged_time: Option<i64>,
}

fn random_hex_id() -> String {
    let rng = SystemRandom::new();
    let mut buf = [0u8; 10];
    let _ = rng.fill(&mut buf);
    let mut s = String::with_capacity(20);
    for b in buf {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

pub fn handle(store: &mut Store, req: &Req, segs: &[String]) -> Response {
    // segs[0] == "_alerting"
    if segs.len() < 2 || segs[1] != "monitors" {
        return err_response(ApiError::bad("unsupported alerting endpoint"));
    }
    if segs.len() == 2 {
        if req.method != "POST" {
            return method_not_allowed(req, &["POST"]);
        }
        return create_monitor(store, req);
    }
    if segs[2] == "_search" {
        if req.method != "GET" && req.method != "POST" {
            return method_not_allowed(req, &["GET", "POST"]);
        }
        return search_monitors(store);
    }
    if segs[2] == "alerts" {
        if req.method != "GET" {
            return method_not_allowed(req, &["GET"]);
        }
        return list_alerts(store, req);
    }
    let id = &segs[2];
    if segs.len() == 3 {
        return match req.method.as_str() {
            "GET" => get_monitor(store, id),
            "PUT" => update_monitor(store, req, id),
            "DELETE" => delete_monitor(store, id),
            _ => method_not_allowed(req, &["GET", "PUT", "DELETE"]),
        };
    }
    if segs.len() == 4 && segs[3] == "_execute" {
        if req.method != "POST" {
            return method_not_allowed(req, &["POST"]);
        }
        return execute_monitor(store, req, id);
    }
    if segs.len() == 5 && segs[3] == "_acknowledge" && segs[4] == "alerts" {
        if req.method != "POST" {
            return method_not_allowed(req, &["POST"]);
        }
        return acknowledge_alerts(store, req, id);
    }
    err_response(ApiError::bad("unsupported alerting endpoint"))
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

fn create_monitor(store: &mut Store, req: &Req) -> Response {
    let mut mon = match parse_body(req) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    let name = mon.get("name").and_then(Value::as_str).unwrap_or("").trim();
    if name.is_empty() {
        return err_response(ApiError::bad("monitor name is required"));
    }
    mon.entry("type").or_insert_with(|| json!("monitor"));
    mon.entry("monitor_type")
        .or_insert_with(|| json!("query_level_monitor"));
    mon.entry("enabled").or_insert_with(|| json!(true));
    mon.insert("last_update_time".into(), json!(now_millis()));
    let id = random_hex_id();
    let rec = AlertMonitorRecord {
        id: id.clone(),
        version: 1,
        monitor: mon.clone(),
    };
    store.alert_monitors.insert(id.clone(), rec);
    json_response(
        201,
        json!({
            "_id": id,
            "_version": 1,
            "_seq_no": 0,
            "_primary_term": 1,
            "monitor": Value::Object(mon),
        }),
    )
}

fn get_monitor(store: &Store, id: &str) -> Response {
    let Some(rec) = store.alert_monitors.get(id) else {
        return err_response(ApiError::new(
            "resource_not_found_exception",
            &format!("Monitor {} is not found", id),
            404,
        ));
    };
    json_response(
        200,
        json!({
            "_id": rec.id,
            "_version": rec.version,
            "_seq_no": rec.version - 1,
            "_primary_term": 1,
            "monitor": Value::Object(rec.monitor.clone()),
        }),
    )
}

fn update_monitor(store: &mut Store, req: &Req, id: &str) -> Response {
    let mut mon = match parse_body(req) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    mon.insert("last_update_time".into(), json!(now_millis()));
    let Some(rec) = store.alert_monitors.get_mut(id) else {
        return err_response(ApiError::new(
            "resource_not_found_exception",
            &format!("Monitor {} is not found", id),
            404,
        ));
    };
    rec.version += 1;
    rec.monitor = mon.clone();
    let ver = rec.version;
    json_response(
        200,
        json!({
            "_id": id,
            "_version": ver,
            "_seq_no": ver - 1,
            "_primary_term": 1,
            "monitor": Value::Object(mon),
        }),
    )
}

fn delete_monitor(store: &mut Store, id: &str) -> Response {
    let Some(rec) = store.alert_monitors.remove(id) else {
        return err_response(ApiError::new(
            "resource_not_found_exception",
            &format!("Monitor {} is not found", id),
            404,
        ));
    };
    let ver = rec.version + 1;
    json_response(
        200,
        json!({
            "_id": id,
            "_version": ver,
            "_seq_no": ver - 1,
            "_primary_term": 1,
            "result": "deleted",
        }),
    )
}

fn search_monitors(store: &Store) -> Response {
    let mut ids: Vec<&String> = store.alert_monitors.keys().collect();
    ids.sort();
    let hits: Vec<Value> = ids
        .into_iter()
        .map(|id| {
            let rec = &store.alert_monitors[id];
            json!({
                "_index": ".opendistro-alerting-config",
                "_id": rec.id,
                "_version": rec.version,
                "_seq_no": rec.version - 1,
                "_primary_term": 1,
                "_source": Value::Object(rec.monitor.clone()),
            })
        })
        .collect();
    json_response(
        200,
        json!({
            "took": 1,
            "timed_out": false,
            "hits": {
                "total": {"value": hits.len(), "relation": "eq"},
                "hits": hits,
            },
        }),
    )
}

fn eval_condition(source: &str, total_hits: f64) -> bool {
    let s = source.trim();
    if s.is_empty() || s == "true" {
        return true;
    }
    if s == "false" {
        return false;
    }
    for op in [">=", "<=", "==", "!=", ">", "<"] {
        if let Some(idx) = s.find(op) {
            let rhs_str = s[idx + op.len()..].trim().trim_end_matches(';').trim();
            if let Ok(rhs) = rhs_str.parse::<f64>() {
                return match op {
                    ">" => total_hits > rhs,
                    ">=" => total_hits >= rhs,
                    "<" => total_hits < rhs,
                    "<=" => total_hits <= rhs,
                    "==" => (total_hits - rhs).abs() < f64::EPSILON,
                    "!=" => (total_hits - rhs).abs() >= f64::EPSILON,
                    _ => false,
                };
            }
        }
    }
    total_hits > 0.0
}

fn extract_response_json(resp: Response) -> Value {
    let body = resp.into_body();
    let bytes = tokio::runtime::Handle::current()
        .block_on(axum::body::to_bytes(body, 16 * 1024 * 1024))
        .unwrap_or_default();
    serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}))
}

struct PendingWebhook {
    tr_id: String,
    act_id: String,
    url: String,
    payload: Vec<u8>,
}

/// Runs `POST /_plugins/_alerting/monitors/{id}/_execute` without holding the
/// global store write lock while performing outbound webhook HTTP/TLS I/O.
pub fn try_handle_shared(shared: &crate::http::Shared, req: &Req) -> Option<Response> {
    if req.method != "POST" {
        return None;
    }
    let path = req.path.trim_matches('/');
    let segs: Vec<String> = path.split('/').map(crate::http::path_decode).collect();
    let [p0, p1, p2, id, p4] = segs.as_slice() else {
        return None;
    };
    if p0 != "_plugins" || p1 != "_alerting" || p2 != "monitors" || p4 != "_execute" {
        return None;
    }
    let (resp_body, pending_hooks, sync_tok) = {
        let mut guard = shared.write().unwrap_or_else(|e| e.into_inner());
        let persist = crate::storage::enabled();
        if persist && crate::storage::failed() {
            return Some(err_response(ApiError::new(
                "io_exception",
                "Storage journal is unavailable",
                503,
            )));
        }
        crate::model::visibility::scheduled_refresh(&mut guard);
        let (resp_or_val, hooks) = match execute_monitor_prepare(&mut guard, req, id) {
            Ok(pair) => pair,
            Err(resp) => return Some(resp),
        };
        let tok = if persist {
            match crate::storage::record_request(&mut guard) {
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
        (resp_or_val, hooks, tok)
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
    let mut body = resp_body;
    for hook in pending_hooks {
        if let Err(e) = send_webhook(&hook.url, &hook.payload) {
            if let Some(err_slot) = body
                .get_mut("trigger_results")
                .and_then(|v| v.get_mut(&hook.tr_id))
                .and_then(|v| v.get_mut("action_results"))
                .and_then(|v| v.get_mut(&hook.act_id))
                .and_then(Value::as_object_mut)
            {
                err_slot.insert("error".to_string(), json!(e));
            }
        }
    }
    Some(json_response(200, body))
}

fn execute_monitor_prepare(
    store: &mut Store,
    req: &Req,
    id: &str,
) -> Result<(Value, Vec<PendingWebhook>), Response> {
    let dryrun = req
        .param("dryrun")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let Some(rec) = store.alert_monitors.get(id).cloned() else {
        return Err(err_response(ApiError::new(
            "resource_not_found_exception",
            &format!("Monitor {} is not found", id),
            404,
        )));
    };
    let mon = rec.monitor;
    let now = now_millis();
    let mon_name = mon
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut input_results = Vec::new();
    let mut first_total: f64 = 0.0;
    if let Some(inputs) = mon.get("inputs").and_then(Value::as_array) {
        for (i, raw_in) in inputs.iter().enumerate() {
            let Some(search_spec) = raw_in.get("search").and_then(Value::as_object) else {
                continue;
            };
            let indices: Vec<String> = search_spec
                .get("indices")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let path = if indices.is_empty() {
                "/_search".to_string()
            } else {
                format!("/{}/_search", indices.join(","))
            };
            let q_val = search_spec.get("query").cloned().unwrap_or_else(|| json!({}));
            let q_bytes = serde_json::to_vec(&q_val).unwrap_or_default();
            let sreq = Req {
                method: "POST".to_string(),
                path,
                query: vec![],
                body: q_bytes,
                headers: HeaderMap::new(),
                cancel: Arc::new(AtomicBool::new(false)),
                index_access: None,
            };
            let out = extract_response_json(dispatch(store, &sreq));
            if i == 0 {
                if let Some(v) = out
                    .get("hits")
                    .and_then(|h| h.get("total"))
                    .and_then(|t| t.get("value"))
                    .and_then(Value::as_f64)
                {
                    first_total = v;
                }
            }
            input_results.push(out);
        }
    }

    let mut trigger_results = Map::new();
    let mut pending_hooks = Vec::new();
    if let Some(triggers) = mon.get("triggers").and_then(Value::as_array) {
        for (ti, raw_tr) in triggers.iter().enumerate() {
            let Some(tr) = raw_tr.as_object() else {
                continue;
            };
            let tr_id = tr
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("trigger-{ti}"));
            let tr_name = tr
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let severity = tr
                .get("severity")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("1")
                .to_string();
            let cond_src = tr
                .get("condition")
                .and_then(|c| c.get("script"))
                .and_then(|s| s.get("source"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let triggered = eval_condition(cond_src, first_total);
            let mut action_results = Map::new();
            if triggered && !dryrun {
                let alert_id = random_hex_id();
                store.alert_history.insert(
                    alert_id.clone(),
                    AlertRecord {
                        id: alert_id.clone(),
                        monitor_id: id.to_string(),
                        monitor_name: mon_name.clone(),
                        trigger_id: tr_id.clone(),
                        trigger_name: tr_name.clone(),
                        state: "ACTIVE".to_string(),
                        severity: severity.clone(),
                        start_time: now,
                        last_notification_time: now,
                        acknowledged_time: None,
                    },
                );
                if let Some(actions) = tr.get("actions").and_then(Value::as_array) {
                    for (ai, raw_act) in actions.iter().enumerate() {
                        let Some(act) = raw_act.as_object() else {
                            continue;
                        };
                        let act_id = act
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("action-{ai}"));
                        let act_name = act.get("name").and_then(Value::as_str).unwrap_or("");
                        if let Some(wh_url) = act
                            .get("webhook")
                            .and_then(|w| w.get("url"))
                            .and_then(Value::as_str)
                        {
                            let payload = serde_json::to_vec(&json!({
                                "alert_id": alert_id,
                                "monitor_id": id,
                                "monitor_name": mon_name,
                                "trigger_name": tr_name,
                                "severity": severity,
                                "total_hits": first_total,
                            }))
                            .unwrap_or_default();
                            pending_hooks.push(PendingWebhook {
                                tr_id: tr_id.clone(),
                                act_id: act_id.clone(),
                                url: wh_url.to_string(),
                                payload,
                            });
                        }
                        action_results.insert(
                            act_id.clone(),
                            json!({
                                "id": act_id,
                                "name": act_name,
                                "output": {"subject": tr_name, "message": format!("Monitor {} triggered", mon_name)},
                                "throttled": false,
                                "error": Value::Null,
                            }),
                        );
                    }
                }
            }
            trigger_results.insert(
                tr_id,
                json!({
                    "name": tr_name,
                    "triggered": triggered,
                    "error": null,
                    "action_results": action_results,
                }),
            );
        }
    }

    let body = json!({
        "monitor_name": mon_name,
        "period_start": now,
        "period_end": now,
        "error": null,
        "input_results": {"results": input_results, "error": null},
        "trigger_results": trigger_results,
    });
    Ok((body, pending_hooks))
}

fn execute_monitor(store: &mut Store, req: &Req, id: &str) -> Response {
    let (mut body, hooks) = match execute_monitor_prepare(store, req, id) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };
    for hook in hooks {
        if let Err(e) = send_webhook(&hook.url, &hook.payload) {
            if let Some(err_slot) = body
                .get_mut("trigger_results")
                .and_then(|v| v.get_mut(&hook.tr_id))
                .and_then(|v| v.get_mut("action_results"))
                .and_then(|v| v.get_mut(&hook.act_id))
                .and_then(Value::as_object_mut)
            {
                err_slot.insert("error".to_string(), json!(e));
            }
        }
    }
    json_response(200, body)
}

fn list_alerts(store: &Store, req: &Req) -> Response {
    let filter_mon = req.param("monitor_id").unwrap_or("");
    let filter_state = req.param("state").unwrap_or("").to_ascii_uppercase();
    let mut ids: Vec<&String> = store.alert_history.keys().collect();
    ids.sort();
    let mut alerts = Vec::new();
    for id in ids {
        let a = &store.alert_history[id];
        if !filter_mon.is_empty() && a.monitor_id != filter_mon {
            continue;
        }
        if !filter_state.is_empty() && a.state != filter_state {
            continue;
        }
        alerts.push(json!({
            "id": a.id,
            "monitor_id": a.monitor_id,
            "monitor_name": a.monitor_name,
            "trigger_id": a.trigger_id,
            "trigger_name": a.trigger_name,
            "state": a.state,
            "severity": a.severity,
            "start_time": a.start_time,
            "last_notification_time": a.last_notification_time,
            "acknowledged_time": a.acknowledged_time,
        }));
    }
    let total = alerts.len();
    json_response(
        200,
        json!({
            "alerts": alerts,
            "totalAlerts": total,
            "total_alerts": total,
        }),
    )
}

fn acknowledge_alerts(store: &mut Store, req: &Req, monitor_id: &str) -> Response {
    let body = match parse_body(req) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    let now = now_millis();
    let mut acked = Vec::new();
    let mut failed = Vec::new();
    if let Some(arr) = body.get("alerts").and_then(Value::as_array) {
        for raw in arr {
            let aid = raw.as_str().unwrap_or("");
            match store.alert_history.get_mut(aid) {
                Some(a) if a.monitor_id == monitor_id => {
                    a.state = "ACKNOWLEDGED".to_string();
                    a.acknowledged_time = Some(now);
                    acked.push(json!({
                        "id": a.id,
                        "monitor_id": a.monitor_id,
                        "state": a.state,
                        "acknowledged_time": now,
                    }));
                }
                _ => {
                    failed.push(json!({"id": aid, "reason": "alert not found"}));
                }
            }
        }
    }
    json_response(
        200,
        json!({
            "acknowledged": acked,
            "failed": failed,
        }),
    )
}

fn is_blocked_webhook_ip(ip: std::net::IpAddr, deny_private: bool) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let oct = v4.octets();
            // Always block cloud metadata & link-local (169.254.0.0/16) and unspecified (0.0.0.0/8).
            if (oct[0] == 169 && oct[1] == 254) || oct[0] == 0 {
                return true;
            }
            if deny_private
                && (v4.is_loopback()
                    || v4.is_private()
                    || (oct[0] == 100 && (oct[1] & 0xc0) == 64))
            {
                return true;
            }
            false
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_webhook_ip(std::net::IpAddr::V4(v4), deny_private);
            }
            let seg = v6.segments();
            // Always block unspecified (::), link-local (fe80::/10), and AWS IMDSv2 IPv6 (fd00:ec2::254).
            if v6.is_unspecified()
                || (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] == 0xfd00 && seg[1] == 0x0ec2)
            {
                return true;
            }
            if deny_private && (v6.is_loopback() || (seg[0] & 0xfe00) == 0xfc00) {
                return true;
            }
            false
        }
    }
}

fn send_webhook(wh_url: &str, payload: &[u8]) -> Result<(), String> {
    if wh_url.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("webhook url contains invalid control characters".into());
    }
    let (use_tls, rest) = if let Some(r) = wh_url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = wh_url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("webhook url must use http:// or https:// scheme".into());
    };
    let (authority, path) = rest
        .find('/')
        .map(|idx| (&rest[..idx], &rest[idx..]))
        .unwrap_or((rest, "/"));
    if authority.is_empty() || authority.contains('@') {
        return Err("invalid webhook authority".into());
    }
    let default_port = if use_tls { 443 } else { 80 };
    let (host_name, host_port) = if let Some((h, p)) = authority.rsplit_once(':') {
        if !h.contains(':') || h.starts_with('[') {
            let _port: u16 = p.parse().map_err(|_| "invalid webhook port".to_string())?;
            (h.trim_matches(['[', ']']).to_string(), authority.to_string())
        } else {
            (
                authority.trim_matches(['[', ']']).to_string(),
                format!("{authority}:{default_port}"),
            )
        }
    } else {
        (authority.to_string(), format!("{authority}:{default_port}"))
    };
    let deny_private = std::env::var("SLOP_WEBHOOK_DENY_PRIVATE")
        .map(|v| v.trim().eq_ignore_ascii_case("true") || v.trim() == "1")
        .unwrap_or(false);

    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    let addrs: Vec<std::net::SocketAddr> = host_port
        .to_socket_addrs()
        .map_err(|e| format!("failed to resolve webhook host {host_port}: {e}"))?
        .collect();
    let sa = addrs
        .into_iter()
        .find(|a| !is_blocked_webhook_ip(a.ip(), deny_private))
        .ok_or_else(|| format!("webhook target [{host_name}] blocked by SSRF policy"))?;

    let stream = TcpStream::connect_timeout(&sa, std::time::Duration::from_secs(3))
        .map_err(|e| format!("webhook connect failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(3)));
    let req_head = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        payload.len()
    );
    let mut resp = Vec::new();
    if use_tls {
        let tls_cfg = crate::http::tls::client_config()?;
        let server_name = tokio_rustls::rustls::pki_types::ServerName::try_from(host_name.clone())
            .map_err(|_| format!("invalid webhook TLS server name: {host_name}"))?;
        let conn = tokio_rustls::rustls::ClientConnection::new(tls_cfg, server_name)
            .map_err(|e| format!("webhook TLS error: {e}"))?;
        let mut tls_stream = tokio_rustls::rustls::StreamOwned::new(conn, stream);
        tls_stream.write_all(req_head.as_bytes()).map_err(|e| e.to_string())?;
        tls_stream.write_all(payload).map_err(|e| e.to_string())?;
        tls_stream.flush().map_err(|e| e.to_string())?;
        let _ = tls_stream.read_to_end(&mut resp);
    } else {
        let mut plain = stream;
        plain.write_all(req_head.as_bytes()).map_err(|e| e.to_string())?;
        plain.write_all(payload).map_err(|e| e.to_string())?;
        plain.flush().map_err(|e| e.to_string())?;
        let _ = plain.read_to_end(&mut resp);
    }
    let status = resp
        .split(|&b| b == b'\n')
        .next()
        .and_then(|line| std::str::from_utf8(line).ok())
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if status == 0 || status >= 400 {
        return Err(format!("webhook returned HTTP {status}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_condition_operators() {
        assert!(eval_condition("ctx.results[0].hits.total.value > 0", 1.0));
        assert!(!eval_condition("ctx.results[0].hits.total.value > 0", 0.0));
        assert!(eval_condition("ctx.results[0].hits.total.value >= 3", 3.0));
        assert!(!eval_condition("ctx.results[0].hits.total.value >= 3", 2.0));
        assert!(eval_condition("ctx.results[0].hits.total.value < 5;", 4.0));
        assert!(eval_condition("ctx.results[0].hits.total.value <= 5", 5.0));
        assert!(eval_condition("ctx.results[0].hits.total.value == 2", 2.0));
        assert!(!eval_condition("ctx.results[0].hits.total.value != 2", 2.0));
        assert!(eval_condition("true", 0.0));
        assert!(!eval_condition("false", 10.0));
    }

    #[test]
    fn webhook_blocks_crlf_and_cloud_metadata_ssrf() {
        assert!(send_webhook("http://169.254.169.254/latest/meta-data/", b"{}").is_err());
        assert!(send_webhook("http://127.0.0.1:9999/hook\r\nX-Evil: 1", b"{}").is_err());
        assert!(send_webhook("file:///etc/passwd", b"{}").is_err());
        assert!(is_blocked_webhook_ip("169.254.169.254".parse().unwrap(), false));
        assert!(is_blocked_webhook_ip("10.0.0.1".parse().unwrap(), true));
        assert!(!is_blocked_webhook_ip("127.0.0.1".parse().unwrap(), false));
        assert!(is_blocked_webhook_ip("127.0.0.1".parse().unwrap(), true));
    }
}
