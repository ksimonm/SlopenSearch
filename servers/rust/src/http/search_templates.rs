use crate::errors::{err_response, json_response, text_response, ApiError};
use crate::model::Store;
use crate::http::Req;
use crate::mustache::{render_source, MustacheError};
use axum::response::Response;
use serde::de::IgnoredAny;
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::fmt::Write;

const TEMPLATE_METHODS: &[&str] = &["POST", "GET"];

fn mustache_script_error(src: &str, e: &MustacheError) -> ApiError {
    crate::scripting::mustache_error(src, e, &[])
}

fn script_not_found(id: &str) -> ApiError {
    ApiError::new(
        "resource_not_found_exception",
        &format!("unable to find script [{}] in cluster state", id),
        404,
    )
}

fn stored_template_source(store: &Store, id: &str) -> Result<Value, ApiError> {
    let stored = store.scripts.get(id).ok_or_else(|| script_not_found(id))?;
    let script = stored.get("script").cloned().unwrap_or(Value::Null);
    let lang = script
        .get("lang")
        .and_then(|v| v.as_str())
        .unwrap_or("mustache");
    if lang != "mustache" {
        let e = ApiError::new("script_exception", "compile error", 400).caused_by(
            ApiError::new(
                "class_cast_exception",
                "Cannot cast from [int] to [java.lang.String].",
                400,
            ),
        );
        return Err(e);
    }
    Ok(script.get("source").cloned().unwrap_or(Value::Null))
}

fn last_template_script(body: &Map<String, Value>) -> Option<(&str, &Value)> {
    body.iter()
        .rev()
        .map(|(key, value)| (key.as_str(), value))
        .find(|(key, _)| matches!(*key, "source" | "inline" | "template" | "id"))
}

const SEARCH_TEMPLATE_FIELDS: &[&str] = &["source", "inline", "template", "id", "params", "explain", "profile"];

// Find the key in the original object without mistaking a nested key or value
// for the outer field. The body was already parsed before we need its location.
fn template_field_offsets(raw: &str, field: &str) -> Option<(usize, usize)> {
    let mut rest = raw.trim_start().strip_prefix('{')?;
    loop {
        rest = rest.trim_start();
        let mut key = serde_json::Deserializer::from_str(rest).into_iter::<String>();
        let name = key.next()?.ok()?;
        let value = rest[key.byte_offset()..].trim_start().strip_prefix(':')?.trim_start();
        if name == field {
            return Some((raw.len() - rest.len(), raw.len() - value.len()));
        }
        let mut value_parser = serde_json::Deserializer::from_str(value).into_iter::<IgnoredAny>();
        value_parser.next()?.ok()?;
        rest = value[value_parser.byte_offset()..].trim_start().strip_prefix(',')?;
    }
}

fn template_json_token(value: &Value) -> &'static str {
    match value {
        Value::Object(_) => "START_OBJECT",
        Value::Array(_) => "START_ARRAY",
        Value::String(_) => "VALUE_STRING",
        Value::Bool(_) => "VALUE_BOOLEAN",
        Value::Number(_) => "VALUE_NUMBER",
        Value::Null => "VALUE_NULL",
    }
}

fn unsupported_template_token(key: &str, value: &Value) -> Option<&'static str> {
    let supported = match key {
        "source" | "inline" | "template" => value.is_object() || value.is_string(),
        "id" => value.is_string(),
        "params" => value.is_object(),
        "explain" | "profile" => value.is_boolean() || value.is_string(),
        _ => true,
    };
    (!supported).then(|| template_json_token(value))
}

fn template_field_error(body: &Map<String, Value>, raw: &str) -> Option<ApiError> {
    for (key, value) in body {
        if !SEARCH_TEMPLATE_FIELDS.contains(&key.as_str()) {
            let mut message = format!("unknown field [{key}]");
            if let Some(suggestion) = crate::errors::unknown_name_suggestion(key, SEARCH_TEMPLATE_FIELDS) {
                message.push(' ');
                message.push_str(&suggestion);
            }
            let offset = template_field_offsets(raw, key).map(|(key_offset, _)| key_offset);
            return Some(template_field_parse_error(raw, offset, &message));
        }
        if let Some(token) = unsupported_template_token(key, value) {
            let offset = template_field_offsets(raw, key).map(|(_, value_offset)| value_offset);
            let message = format!("{key} doesn't support values of type: {token}");
            return Some(template_field_parse_error(raw, offset, &message));
        }
        if matches!(key.as_str(), "explain" | "profile") {
            if let Some(text) = value.as_str() {
                if let Err(cause) = crate::errors::strict_bool(text) {
                    let offset = template_field_offsets(raw, key).map(|(_, value_offset)| value_offset);
                    let message = format!("failed to parse field [{key}]");
                    return Some(template_field_parse_error(raw, offset, &message).caused_by(cause));
                }
            }
        }
    }
    None
}

fn template_field_parse_error(raw: &str, offset: Option<usize>, message: &str) -> ApiError {
    let (line, column) = match offset {
        Some(offset) => {
            let prefix = &raw[..offset];
            let line = prefix.matches('\n').count() + prefix.matches('\r').count() - prefix.matches("\r\n").count() + 1;
            let column = prefix.rfind(['\r', '\n']).map_or(offset + 1, |last| offset - last);
            (line, column)
        }
        None => (1, 0),
    };
    ApiError::new("x_content_parse_exception", &format!("[{line}:{column}] [search_template] {message}"), 400)
}

fn template_object_expected(token: &str) -> String {
    format!("Expected START_OBJECT but was: {token}")
}

fn read_template_request(req: &Req) -> Result<Map<String, Value>, ApiError> {
    let raw = if req.body.is_empty() {
        Cow::Borrowed(query_body_source(req)?.0)
    } else {
        String::from_utf8_lossy(&req.body)
    };
    let body_start = raw.trim_start_matches([' ', '\t', '\r', '\n']);
    if body_start.is_empty() {
        return Err(template_field_parse_error(&raw, None, &template_object_expected("null")));
    }
    if !body_start.starts_with('{') {
        let value: Value = serde_json::from_str(body_start).map_err(|err| {
            ApiError::new("json_parse_exception", &format!("Failed to parse request body: {err}"), 400)
        })?;
        let offset = raw.len() - body_start.len();
        return Err(template_field_parse_error(
            &raw, Some(offset), &template_object_expected(template_json_token(&value)),
        ));
    }
    let body = req.json_body()?;
    if let Some(e) = template_field_error(&body, &raw) {
        return Err(e);
    }
    Ok(body)
}

pub fn handle_render(store: &mut Store, req: &Req, path_id: Option<&str>) -> Response {
    if !TEMPLATE_METHODS.contains(&req.method.as_str()) {
        return crate::http::method_not_allowed(req, TEMPLATE_METHODS);
    }
    let body = match read_template_request(req) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));
    let source = match template_source(store, Some(&body), path_id) {
        Ok(source) => source,
        Err(e) => return err_response(e),
    };
    let src_text = match &source {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    match render_source(&source, &params) {
        Ok(rendered) => text_response(
            200,
            "application/json; charset=UTF-8",
            format!("{{\"template_output\":{}}}", rendered),
        ),
        Err(e) => err_response(mustache_script_error(&src_text, &e)),
    }
}

fn template_source(
    store: &Store,
    body: Option<&Map<String, Value>>,
    path_id: Option<&str>,
) -> Result<Value, ApiError> {
    let empty_template = "Validation Failed: 1: template is missing;";
    if let Some(id) = path_id {
        return if id.is_empty() {
            Err(ApiError::validation(empty_template))
        } else {
            stored_template_source(store, id)
        };
    }
    let Some((field, script)) = body.and_then(last_template_script) else {
        return Err(ApiError::validation(
            "Validation Failed: 1: template is missing;2: template's script type is missing;",
        ));
    };
    if script.as_str() == Some("") {
        return Err(ApiError::validation(empty_template));
    }
    if let ("id", Some(id)) = (field, script.as_str()) {
        return stored_template_source(store, id);
    }
    Ok(script.clone())
}

fn apply_search_option_fixes(body: &mut Value, template: Option<&Map<String, Value>>) -> Result<(), ApiError> {
    let Some(m) = body.as_object_mut() else {
        return Ok(());
    };
    for key in ["size", "from"] {
        if let Some(v) = m.get(key).cloned() {
            if let Some(s) = v.as_str() {
                if s.is_empty() {
                    continue;
                }
                match s.parse::<i64>() {
                    Ok(n) => {
                        m.insert(key.to_string(), json!(n));
                    }
                    Err(_) => {
                        return Err(ApiError::new(
                            "number_format_exception",
                            &format!("For input string: \"{}\"", s),
                            400,
                        ))
                    }
                }
            }
        }
    }
    for key in ["explain", "profile"] {
        let value = template.and_then(|fields| fields.get(key));
        let enabled = value.is_some_and(|v| v.as_bool() == Some(true) || v.as_str() == Some("true"));
        m.insert(key.to_string(), json!(enabled));
    }
    Ok(())
}

fn finish_search_result(mut v: Value, req: &Req) -> Value {
    if req.param("rest_total_hits_as_int") == Some("true") {
        if let Some(total) = v
            .get_mut("hits")
            .and_then(|h| h.get_mut("total"))
            .and_then(|t| t.get_mut("value"))
            .cloned()
        {
            if let Some(hits) = v.get_mut("hits").and_then(|h| h.as_object_mut()) {
                hits.insert("total".to_string(), total);
            }
        }
    }
    v
}

fn search_resolve_opts(req: &Req) -> Result<crate::http::shared::ResolveOpts2, ApiError> {
    crate::http::shared::parse_resolve_params(
        req,
        crate::http::shared::ResolveOpts2 {
            closed_error: true,
            ..Default::default()
        },
    )
}

fn resolve_for_search(
    store: &Store,
    req: &Req,
    name: &str,
) -> Result<Vec<String>, ApiError> {
    crate::http::shared::resolve_spec2(store, name, &search_resolve_opts(req)?)
}

/// The keys an msearch header takes, camelCase forms included.
const MSEARCH_HEADER_KEYS: &[&str] = &[
    "index", "indices", "search_type", "searchType", "routing", "preference", "request_cache",
    "requestCache", "ignore_throttled", "ignoreThrottled", "ccs_minimize_roundtrips", "ccsMinimizeRoundtrips",
    "allow_partial_search_results",
    "ignore_unavailable", "ignoreUnavailable", "allow_no_indices", "allowNoIndices",
    "expand_wildcards", "expandWildcards",
];

/// The URL parameters of _msearch, and of _msearch/template.
const MSEARCH_URL_PARAMS: &[&str] = &[
    "search_type", "max_concurrent_searches", "typed_keys", "pre_filter_shard_size",
    "max_concurrent_shard_requests", "rest_total_hits_as_int", "ccs_minimize_roundtrips",
    "ignore_unavailable", "allow_no_indices", "expand_wildcards", "ignore_throttled", "routing",
    "cancel_after_time_interval", "filter_path", "pretty", "human", "error_trace", "format",
];
const MSEARCH_TEMPLATE_URL_PARAMS: &[&str] = &[
    "search_type", "max_concurrent_searches", "typed_keys", "rest_total_hits_as_int",
    "ccs_minimize_roundtrips", "routing", "filter_path", "pretty", "human", "error_trace", "format",
];

/// The URL parameters of an msearch request (of an _msearch/template one)
/// each of its searches runs with, unless its header gives its own.
const MSEARCH_ITEM_PARAMS: &[&str] = &[
    "rest_total_hits_as_int", "typed_keys", "routing", "search_type",
    "ignore_unavailable", "allow_no_indices", "expand_wildcards",
];
const MSEARCH_TEMPLATE_ITEM_PARAMS: &[&str] = &["rest_total_hits_as_int", "typed_keys", "routing", "search_type"];

/// One header of an msearch request.
struct MsearchHeader {
    /// The index expressions it targets, when it names any (else the path's).
    index: Vec<String>,
    /// Whether its index list has an empty entry, which names no index:
    /// OpenSearch refuses it before resolving the others.
    empty_entry: bool,
    /// Its options as its search's URL parameters.
    params: Vec<(String, String)>,
}

/// Reads an msearch header as OpenSearch does: a key or a value it does not
/// take fails the whole request. Of the options that change nothing here,
/// only the values are checked.
fn parse_msearch_header(header: &Value) -> Result<MsearchHeader, ApiError> {
    use crate::http::shared::{err_not_boolean, expand_wildcards_value, flag_value};
    let empty = serde_json::Map::new();
    let o = header.as_object().unwrap_or(&empty);
    for k in o.keys() {
        if !MSEARCH_HEADER_KEYS.contains(&k.as_str()) {
            return Err(ApiError::bad(&format!("key [{}] is not supported in the metadata section", k)));
        }
    }
    // the snake_case name, or the camelCase one OpenSearch also reads
    let get = |key: &str, camel: &str| o.get(key).or_else(|| o.get(camel)).unwrap_or(&Value::Null);
    // a number or a boolean names the index it prints as
    let name = |v: &Value| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(_) | Value::Bool(_) => Some(v.to_string()),
        _ => None,
    };
    let mut empty_entry = false;
    let index = match get("index", "indices") {
        // an empty list names every index, not the path's
        Value::Array(a) if a.is_empty() => vec!["_all".to_string()],
        Value::Array(a) => {
            let names: Vec<String> = a.iter().filter_map(name).collect();
            empty_entry = names.iter().any(|n| n.is_empty());
            names
        }
        v => name(v).into_iter().collect(),
    };
    let mut params: Vec<(String, String)> = Vec::new();
    // a boolean option, by its key or its camelCase one: an empty (or blank)
    // value is the default when `empty_default`; a refused one fails with
    // `reason`, naming the value in a caused_by, or with no reason alone
    let flag = |key: &str, camel: &str, reason: &str, empty_default: bool| -> Result<Option<bool>, ApiError> {
        let given = if o.contains_key(key) || camel.is_empty() { key } else { camel };
        match flag_value(o.get(given).unwrap_or(&Value::Null), empty_default) {
            Ok(b) => Ok(b),
            Err(shown) => {
                let parse = format!("Failed to parse value [{}] as only [true] or [false] are allowed.", shown);
                return Err(if reason.is_empty() {
                    ApiError::bad(&parse)
                } else {
                    ApiError::bad(&reason.replace("{key}", given)).caused_by(ApiError::bad(&parse))
                })
            }
        }
    };
    // the options, in the order OpenSearch reads them
    if let Some(b) = flag("allow_partial_search_results", "", "Could not convert [null] to boolean", false)? {
        params.push(("allow_partial_search_results".to_string(), b.to_string()));
    }
    flag("request_cache", "requestCache", "Could not convert [{key}] to boolean", false)?;
    match get("search_type", "searchType") {
        Value::Null => {}
        v => {
            let st = v.as_str().map(String::from).unwrap_or_else(|| v.to_string());
            check_msearch_search_type(&st)?;
            params.push(("search_type".to_string(), st));
        }
    }
    flag("ccs_minimize_roundtrips", "ccsMinimizeRoundtrips", "", false)?;
    if let Some(v) = expand_wildcards_value(get("expand_wildcards", "expandWildcards"))? {
        params.push(("expand_wildcards".to_string(), v));
    }
    for (key, camel) in [
        ("ignore_unavailable", "ignoreUnavailable"),
        ("allow_no_indices", "allowNoIndices"),
        ("ignore_throttled", "ignoreThrottled"),
    ] {
        match flag_value(get(key, camel), true) {
            Ok(Some(b)) if key != "ignore_throttled" => params.push((key.to_string(), b.to_string())),
            Ok(_) => {}
            Err(shown) => return Err(err_not_boolean(key, &shown)),
        }
    }
    for key in ["routing", "preference"] {
        let v = match o.get(key) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => continue,
            Some(other) => other.to_string(),
        };
        if !v.is_empty() {
            params.push((key.to_string(), v));
        }
    }
    Ok(MsearchHeader { index, empty_entry, params })
}

/// Refuses a search type an msearch request does not run.
fn check_msearch_search_type(st: &str) -> Result<(), ApiError> {
    if st == "query_then_fetch" || st == "dfs_query_then_fetch" {
        return Ok(());
    }
    Err(ApiError::bad(&format!("No search type for [{}]", st)))
}

/// Checks the URL of an msearch request (an _msearch/template one) before
/// its body is read, in OpenSearch's order: its index options, its numbers
/// and ccs_minimize_roundtrips. Its search type is checked with each item.
fn check_msearch_url(req: &Req, template: bool) -> Result<(), ApiError> {
    use crate::http::shared::{err_not_boolean, flag_value, param_as_boolean, param_as_int};
    if !template {
        search_resolve_opts(req)?;
        if let Some(v) = req.param("ignore_throttled") {
            if let Err(shown) = flag_value(&Value::String(v.to_string()), true) {
                return Err(err_not_boolean("ignore_throttled", &shown));
            }
        }
    }
    if param_as_int(req, "max_concurrent_searches")?.is_some_and(|n| n < 1) {
        return Err(ApiError::bad("maxConcurrentSearchRequests must be positive"));
    }
    if !template {
        param_as_int(req, "pre_filter_shard_size")?;
        param_as_int(req, "max_concurrent_shard_requests")?;
    }
    param_as_boolean(req, "ccs_minimize_roundtrips", true)?;
    Ok(())
}

/// Refuses the shard counts of an _msearch URL that are below one, which
/// OpenSearch checks once the body is read, when it has searches.
fn check_msearch_shard_params(req: &Req) -> Result<(), ApiError> {
    for (key, reason) in [
        ("pre_filter_shard_size", "preFilterShardSize must be >= 1"),
        ("max_concurrent_shard_requests", "maxConcurrentShardRequests must be >= 1"),
    ] {
        if crate::http::shared::param_as_int(req, key).ok().flatten().is_some_and(|n| n < 1) {
            return Err(ApiError::bad(reason));
        }
    }
    Ok(())
}

/// One header and body of an msearch request.
struct MsearchItem {
    header: MsearchHeader,
    body: Value,
    empty_template: bool,
}

fn json_parse_error(e: serde_json::Error) -> ApiError {
    ApiError::new("json_parse_exception", &format!("{}", e), 400)
}

fn err_msearch_newline() -> ApiError {
    ApiError::bad("The msearch request must be terminated by a newline [\n]")
}

fn query_body_source(req: &Req) -> Result<(&str, &str), ApiError> {
    let source = req.param("source").ok_or_else(|| {
        ApiError::new("parse_exception", "request body or source parameter is required", 400)
    })?;
    let content_type = req.param("source_content_type").ok_or_else(|| {
        ApiError::new("illegal_state_exception", "source and source_content_type parameters are required", 500)
    })?;
    Ok((source, content_type))
}

fn msearch_url_source(req: &Req) -> Result<&str, ApiError> {
    let (source, content_type) = query_body_source(req)?;
    let media_type = content_type
        .split_once(';')
        .map_or(content_type, |(media_type, _)| media_type.trim_end_matches([' ', '\t']));
    let valid_media_type = media_type.split_once('/').is_some_and(|(category, subtype)| {
        !category.is_empty() && !subtype.is_empty() && !subtype.contains('/')
    });
    if !valid_media_type || media_type.trim() != media_type {
        return Err(ApiError::bad(&format!("invalid Content-Type header [{content_type}]")));
    }
    match media_type.to_ascii_lowercase().as_str() {
        "application/json" | "application/x-ndjson" | "application/*"
        | "application/vnd.opensearch+json" | "application/vnd.opensearch+x-ndjson" => Ok(source),
        "application/yaml" | "application/vnd.opensearch+yaml" => Err(ApiError::new(
            "unsupported_operation_exception", "yaml does not support stream parsing...", 500,
        )),
        "application/cbor" | "application/vnd.opensearch+cbor" => Err(ApiError::new(
            "x_content_parse_exception", "cbor does not support stream parsing...", 400,
        )),
        // A UTF-8 URL value cannot carry Smile's raw 0xff separator.
        "application/smile" | "application/vnd.opensearch+smile" => {
            if source.is_empty() {
                Ok(source)
            } else {
                Err(err_msearch_newline())
            }
        }
        _ => Err(ApiError::new(
            "illegal_state_exception",
            &format!("Unknown value for source_content_type [{content_type}]"),
            500,
        )),
    }
}

/// Reads the body of an msearch request (an _msearch/template one) as
/// OpenSearch does, a line at a time, a header then a body: a first newline is
/// skipped, an empty header is an empty object, an empty body is refused, and
/// a header with no body after it is read and dropped. The URL's search type, a header, a body or a
/// rest_total_hits_as_int it refuses fails the whole request, and so does
/// reaching a last line with no newline.
fn parse_msearch_items(req: &Req, raw: &str, template: bool) -> Result<Vec<MsearchItem>, ApiError> {
    let mut lines: Vec<&str> = raw.strip_prefix('\n').unwrap_or(raw).split('\n').collect();
    // what follows the last newline is a line with no newline, unless empty
    let unfinished = lines.last().is_some_and(|l| !l.is_empty());
    if !unfinished {
        lines.pop();
    }
    let line = |i: usize, body: bool| -> Result<Value, ApiError> {
        if unfinished && i == lines.len() - 1 {
            return Err(err_msearch_newline());
        }
        let l = lines[i].trim_end_matches('\r');
        if l.trim().is_empty() {
            if body {
                if template {
                    return Err(template_field_parse_error(l, None, &template_object_expected("null")));
                }
                let mut e = ApiError::new("parsing_exception", "Expected [START_OBJECT] but found [null]", 400);
                e.fields.insert("line".into(), json!(1));
                e.fields.insert("col".into(), json!(0));
                return Err(e);
            }
            return Ok(json!({}));
        }
        serde_json::from_str(l).map_err(json_parse_error)
    };
    let mut items = Vec::new();
    for i in (0..lines.len()).step_by(2) {
        let header = line(i, false)?;
        if let Some(st) = req.param("search_type") {
            check_msearch_search_type(st)?;
        }
        // a header that is not an object is an empty one
        let header = parse_msearch_header(&header)?;
        if i + 1 == lines.len() {
            break;
        }
        let body = line(i + 1, true)?;
        let mut empty_template = false;
        if template {
            let Some(template_body) = body.as_object() else {
                let raw_body = lines[i + 1];
                let offset = raw_body.len() - raw_body.trim_start_matches([' ', '\r', '\t']).len();
                return Err(template_field_parse_error(
                    raw_body, Some(offset), &template_object_expected(template_json_token(&body)),
                ));
            };
            if let Some(e) = template_field_error(template_body, lines[i + 1]) {
                return Err(e);
            }
            let Some((_, script)) = last_template_script(template_body) else {
                return Err(ApiError::bad("Malformed search template"));
            };
            empty_template = script.as_str() == Some("");
        }
        if !template {
            if let Some(e) = body_has_negative_param(&body) {
                return Err(e);
            }
        }
        let rest_int = crate::http::shared::param_as_boolean(req, "rest_total_hits_as_int", false)?;
        if rest_int && !template {
            // a number tracks hits up to it; a boolean does not
            if let Some(n) = body.get("track_total_hits").and_then(|t| t.as_f64()) {
                if n != -1.0 && n != i32::MAX as f64 {
                    return Err(ApiError::bad(&format!(
                        "[rest_total_hits_as_int] cannot be used if the tracking of total hits is not accurate, got {}",
                        n as i64
                    )));
                }
            }
        }
        items.push(MsearchItem { header, body, empty_template });
    }
    Ok(items)
}

/// The request an msearch item's search runs as: the request's own
/// parameters that apply to each search, then its header's. An empty
/// rest_total_hits_as_int is true.
fn msearch_item_req(req: &Req, h: &MsearchHeader, target: &str, keys: &[&str]) -> Req {
    let mut query: Vec<(String, String)> = req
        .query
        .iter()
        .filter(|(k, _)| keys.contains(&k.as_str()))
        .map(|(k, v)| match (k.as_str(), v.as_str()) {
            ("rest_total_hits_as_int", "") => (k.clone(), "true".to_string()),
            _ => (k.clone(), v.clone()),
        })
        .collect();
    for (k, v) in &h.params {
        query.retain(|(qk, _)| qk != k);
        query.push((k.clone(), v.clone()));
    }
    Req {
        method: "POST".to_string(),
        path: format!("/{target}/_search"),
        query,
        headers: req.headers.clone(),
        body: vec![],
        cancel: req.cancel.clone(),
        index_access: req.index_access.clone(),
    }
}

pub fn handle_search_template(store: &mut Store, req: &Req, name: &str) -> Response {
    if !TEMPLATE_METHODS.contains(&req.method.as_str()) {
        return crate::http::method_not_allowed(req, TEMPLATE_METHODS);
    }
    let body = match read_template_request(req) {
        Ok(b) => b,
        Err(e) => return err_response(e),
    };
    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));
    let source = match template_source(store, Some(&body), None) {
        Ok(s) => s,
        Err(e) => return err_response(e),
    };
    let src_text = match &source {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    let rendered = match render_source(&source, &params) {
        Ok(r) => r,
        Err(e) => return err_response(mustache_script_error(&src_text, &e)),
    };
    let mut rendered_body: Value = match serde_json::from_str(&rendered) {
        Ok(v) => v,
        Err(e) => {
            return err_response(ApiError::new(
                "json_parse_exception",
                &format!("{}", e),
                400,
            ))
        }
    };
    if let Err(e) = apply_search_option_fixes(&mut rendered_body, Some(&body)) {
        return err_response(e);
    }
    let names = match resolve_for_search(store, req, name) {
        Ok(n) => n,
        Err(e) => {
            if let Some(access) = &req.index_access {
                if !name.is_empty() && !access.allowed(super::security::SEARCH, name) {
                    return err_response(access.denied(super::security::SEARCH));
                }
            }
            return err_response(e);
        }
    };
    let view = crate::model::visibility::enter(store, &names);
    let result = crate::http::search::run_search(store, name, &names, &rendered_body, req);
    crate::model::visibility::leave(store, view);
    match result {
        Ok(v) => {
            let mut v = finish_search_result(v, req);
            super::search::apply_search_explain_and_profile(&mut v, req, store, &names, &rendered_body);
            if let Some(o) = v.as_object_mut() {
                o.insert("status".to_string(), json!(200));
            }
            json_response(200, v)
        }
        Err(e) => err_response(e),
    }
}

fn error_item(e: &ApiError) -> Value {
    let inner = e
        .to_value()
        .get("error")
        .cloned()
        .unwrap_or_else(|| json!({"type": e.typ, "reason": e.reason}));
    json!({"status": e.status, "error": inner})
}

fn body_has_negative_param(body: &Value) -> Option<ApiError> {
    for key in ["from", "size"] {
        if let Some(n) = body.get(key).and_then(|v| v.as_i64()) {
            if n < 0 {
                return Some(ApiError::new(
                    "illegal_argument_exception",
                    &format!("[{}] parameter cannot be negative, found [{}]", key, n),
                    400,
                ));
            }
        }
    }
    None
}

/// The indices an msearch item searches: its header's index list as one
/// expression, else the path's.
fn resolve_header_names(store: &Store, req: &Req, h: &MsearchHeader, path: &str) -> Result<Vec<String>, ApiError> {
    let opts = &search_resolve_opts(req)?;
    if h.empty_entry {
        return Err(crate::http::shared::err_index_not_found_named(""));
    }
    let spec = if !h.index.is_empty() {
        h.index.join(",")
    } else if path.is_empty() {
        "_all".to_string()
    } else {
        path.to_string()
    };
    let names = crate::http::shared::resolve_spec2(store, &spec, opts).map_err(|e| {
        match &req.index_access {
            Some(access) if !opts.ignore_unavailable && !access.allowed(super::security::SEARCH, &spec) => {
                access.denied(super::security::SEARCH)
            }
            _ => e,
        }
    })?;
    Ok(names)
}

pub fn handle_msearch(store: &mut Store, req: &Req, path: &str, template: bool) -> Response {
    if req.method != "POST" && req.method != "GET" {
        let allowed = if template { TEMPLATE_METHODS } else { &["GET", "POST"] };
        return crate::http::method_not_allowed(req, allowed);
    }
    if let Err(e) = check_msearch_url(req, template) {
        return err_response(e);
    }
    let source_in_url = req.body.is_empty();
    let raw = if source_in_url {
        match msearch_url_source(req) {
            Ok(source) => Cow::Borrowed(source),
            Err(e) => return err_response(e),
        }
    } else {
        String::from_utf8_lossy(&req.body)
    };
    let items = match parse_msearch_items(req, &raw, template) {
        Ok(items) => items,
        Err(e) => return err_response(e),
    };
    if !template && !items.is_empty() {
        if let Err(e) = check_msearch_shard_params(req) {
            return err_response(e);
        }
    }
    let url_params = if template { MSEARCH_TEMPLATE_URL_PARAMS } else { MSEARCH_URL_PARAMS };
    let remaining_query;
    let query = if source_in_url {
        remaining_query = req
            .query
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "source" | "source_content_type"))
            .cloned()
            .collect::<Vec<_>>();
        remaining_query.as_slice()
    } else {
        &req.query
    };
    if let Some(e) = crate::errors::unknown_params(&req.path, query, url_params) {
        return err_response(e);
    }
    if items.is_empty() {
        return err_response(ApiError::validation("Validation Failed: 1: no requests added;"));
    }
    if template {
        let empty_templates = items.iter().filter(|item| item.empty_template).count();
        if empty_templates > 0 {
            let mut reason = String::from("Validation Failed: ");
            for n in 1..=empty_templates {
                let _ = write!(reason, "{n}: template is missing;");
            }
            return err_response(ApiError::validation(&reason));
        }
    }
    let mut responses: Vec<Value> = Vec::new();
    for MsearchItem { header: h, mut body, .. } in items {
        if template {
            let params = body.get("params").cloned().unwrap_or_else(|| json!({}));
            let source = match template_source(store, body.as_object(), None) {
                Ok(s) => s,
                Err(e) => {
                    responses.push(error_item(&e));
                    continue;
                }
            };
            let rendered = match render_source(&source, &params) {
                Ok(r) => r,
                Err(e) => {
                    let src_text = match &source {
                        Value::String(s) => s.clone(),
                        other => serde_json::to_string(other).unwrap_or_default(),
                    };
                    responses.push(error_item(&mustache_script_error(&src_text, &e)));
                    continue;
                }
            };
            let mut rendered_body = match serde_json::from_str(&rendered) {
                Ok(v) => v,
                Err(e) => {
                    responses.push(error_item(&ApiError::new(
                        "json_parse_exception",
                        &format!("{}", e),
                        400,
                    )));
                    continue;
                }
            };
            if let Err(e) = apply_search_option_fixes(&mut rendered_body, body.as_object()) {
                return err_response(e);
            }
            body = rendered_body;
            if let Some(e) = body_has_negative_param(&body) {
                return err_response(e);
            }
        }
        let header_index = if h.index.is_empty() { path.to_string() } else { h.index.join(",") };
        let keys = if template { MSEARCH_TEMPLATE_ITEM_PARAMS } else { MSEARCH_ITEM_PARAMS };
        let item_req = msearch_item_req(req, &h, &header_index, keys);
        if crate::http::ccs_api::has_ccs_target(store, &header_index) {
            if let Some((status, mut v)) =
                crate::http::ccs_api::execute_ccs_search(store, &item_req, &header_index, Some(&body))
            {
                if let Some(o) = v.as_object_mut() {
                    o.entry("status".to_string()).or_insert_with(|| json!(status));
                }
                responses.push(v);
                continue;
            }
        }
        let names = match resolve_header_names(store, &item_req, &h, path) {
            Ok(n) => n,
            Err(e) => {
                responses.push(error_item(&e));
                continue;
            }
        };
        let spec = if header_index.is_empty() { "_all".to_string() } else { header_index.clone() };
        let view = crate::model::visibility::enter(store, &names);
        let result = crate::http::search::run_search(store, &spec, &names, &body, &item_req);
        crate::model::visibility::leave(store, view);
        match result {
            Ok(v) => {
                let mut v = finish_search_result(v, &item_req);
                if template {
                    super::search::apply_search_explain_and_profile(&mut v, &item_req, store, &names, &body);
                }
                if let Some(o) = v.as_object_mut() {
                    o.insert("status".to_string(), json!(200));
                }
                responses.push(v);
            }
            Err(e) => {
                if e.typ == "parsing_exception" {
                    return err_response(e);
                }
                responses.push(error_item(&e));
            }
        }
    }
    json_response(200, json!({"took": 1, "responses": responses}))
}
