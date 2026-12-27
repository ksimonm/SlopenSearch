//! `/_plugins/_sql` and `/_plugins/_ppl` query endpoints.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Map, Value};

use crate::errors::{err_response, json_response, ApiError};
use crate::http::method_not_allowed;
use crate::http::shared::{resolve_spec2, ResolveOpts2};
use crate::http::Req;
use crate::jsonv::to_f64;
use crate::model::{Index, Store};

struct SchemaCol {
    name: String,
    typ: String,
}

struct SqlTable {
    schema: Vec<SchemaCol>,
    rows: Vec<Vec<Value>>,
}

pub fn handle(store: &Store, req: &Req, segs: &[String]) -> Response {
    if req.method != "POST" {
        return method_not_allowed(req, &["POST"]);
    }
    let is_ppl = segs.first().map(String::as_str) == Some("_ppl");
    let is_explain = segs.get(1).map(String::as_str) == Some("_explain");

    let trimmed = req
        .body
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|i| &req.body[i..])
        .unwrap_or(&[]);
    let body: Map<String, Value> = if trimmed.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice(trimmed) {
            Ok(m) => m,
            Err(e) => {
                return err_response(ApiError::new(
                    "json_parse_exception",
                    &format!("Failed to parse request body: {}", e),
                    400,
                ));
            }
        }
    };
    let q_str = body
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if q_str.is_empty() {
        return err_response(ApiError::bad("query parameter is required"));
    }
    if is_explain {
        let lang = if is_ppl { "ppl" } else { "sql" };
        return json_response(
            200,
            json!({
                "calcite": {
                    "logical": format!("LogicalProject({}: {})\n", lang, q_str),
                    "physical": format!("EnumerableIndexScan({}: {})\n", lang, q_str)
                }
            }),
        );
    }

    let tbl = match if is_ppl {
        exec_ppl(store, q_str)
    } else {
        exec_sql(store, q_str)
    } {
        Ok(t) => t,
        Err(e) => return err_response(e),
    };

    let format = req
        .param("format")
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if format == "csv" {
        let mut out = String::new();
        let hdr: Vec<String> = tbl.schema.iter().map(|c| csv_escape(&c.name)).collect();
        out.push_str(&hdr.join(","));
        out.push('\n');
        for row in &tbl.rows {
            let cells: Vec<String> = row.iter().map(|v| csv_escape(&val_to_plain(v))).collect();
            out.push_str(&cells.join(","));
            out.push('\n');
        }
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/csv; charset=UTF-8")],
            out,
        )
            .into_response();
    }

    let schema_json: Vec<Value> = tbl
        .schema
        .iter()
        .map(|c| json!({"name": c.name, "type": c.typ}))
        .collect();
    let total = tbl.rows.len();
    json_response(
        200,
        json!({
            "schema": schema_json,
            "datarows": tbl.rows,
            "total": total,
            "size": total,
            "status": 200
        }),
    )
}

fn csv_escape(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn val_to_plain(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn load_sql_docs<'a>(
    store: &'a Store,
    index_expr: &str,
) -> Result<(Vec<&'a Index>, Vec<Map<String, Value>>), ApiError> {
    let expr = index_expr
        .trim()
        .trim_matches(|c| matches!(c, '`' | '"' | '\''));
    if expr.is_empty() {
        return Err(ApiError::bad("index name is required"));
    }
    let opts = ResolveOpts2 {
        expand: Some(HashMap::from([("open".to_string(), true)])),
        ignore_unavailable: false,
        allow_no_indices: Some(false),
        reject_alias: false,
        closed_error: false,
        empty_expression_errors: false,
    };
    let names = resolve_spec2(store, expr, &opts)?;
    let mut indices = Vec::with_capacity(names.len());
    let mut docs = Vec::new();
    for n in &names {
        let Some(idx) = store.indices.get(n) else {
            continue;
        };
        indices.push(idx);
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
                    if let Ok(Value::Object(mut dm)) = seg.read_source(d) {
                        dm.insert("_id".to_string(), Value::String(id.clone()));
                        dm.insert("_index".to_string(), Value::String(idx.name.clone()));
                        docs.push(dm);
                        seen.insert(id);
                    }
                }
            }
        }
        for id in &idx.order {
            if idx.pending.contains(id) {
                continue;
            }
            if !seen.contains(id) {
                if let Some(Value::Object(doc)) = idx.docs.get(id) {
                    let mut cp = doc.clone();
                    cp.insert("_id".to_string(), Value::String(id.clone()));
                    cp.insert("_index".to_string(), Value::String(idx.name.clone()));
                    docs.push(cp);
                    seen.insert(id.clone());
                }
            }
        }
    }
    Ok((indices, docs))
}

fn sql_field_get<'a>(doc: &'a Map<String, Value>, path: &str) -> Value {
    if let Some(v) = doc.get(path) {
        return v.clone();
    }
    let mut cur: Option<&Value> = None;
    for (i, part) in path.split('.').enumerate() {
        if i == 0 {
            cur = doc.get(part);
        } else {
            cur = cur.and_then(Value::as_object).and_then(|m| m.get(part));
        }
    }
    cur.cloned().unwrap_or(Value::Null)
}

fn infer_sql_type(indices: &[&Index], field: &str, sample: Option<&Value>) -> String {
    for idx in indices {
        if let Some(t) = idx
            .mappings
            .get("properties")
            .and_then(Value::as_object)
            .and_then(|p| p.get(field))
            .and_then(Value::as_object)
            .and_then(|d| d.get("type"))
            .and_then(Value::as_str)
        {
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    match sample {
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => "long".to_string(),
        Some(Value::Number(_)) => "double".to_string(),
        Some(Value::Bool(_)) => "boolean".to_string(),
        _ => "text".to_string(),
    }
}

// --- Expression tokenizer & evaluator ---

#[derive(Clone, PartialEq, Eq)]
enum TokKind {
    Eof,
    Ident,
    Str,
    Num,
    Op,
    LParen,
    RParen,
    Comma,
}

#[derive(Clone)]
struct ExprTok {
    kind: TokKind,
    val: String,
}

fn tokenize_expr(s: &str) -> Vec<ExprTok> {
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    let mut out = Vec::new();
    while i < n {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'(' {
            out.push(ExprTok { kind: TokKind::LParen, val: "(".into() });
            i += 1;
            continue;
        }
        if c == b')' {
            out.push(ExprTok { kind: TokKind::RParen, val: ")".into() });
            i += 1;
            continue;
        }
        if c == b',' {
            out.push(ExprTok { kind: TokKind::Comma, val: ",".into() });
            i += 1;
            continue;
        }
        if c == b'\'' || c == b'"' {
            let q = c;
            i += 1;
            let mut sb = String::new();
            let mut seg_start = i;
            while i < n && bytes[i] != q {
                if bytes[i] == b'\\' && i + 1 < n {
                    sb.push_str(&s[seg_start..i]);
                    i += 1;
                    seg_start = i;
                    // Advance past the escaped UTF-8 character safely.
                    let ch_len = s[i..].chars().next().map(|ch| ch.len_utf8()).unwrap_or(1);
                    i += ch_len;
                    continue;
                }
                i += 1;
            }
            sb.push_str(&s[seg_start..i]);
            if i < n {
                i += 1;
            }
            out.push(ExprTok { kind: TokKind::Str, val: sb });
            continue;
        }
        if c == b'`' {
            i += 1;
            let start = i;
            while i < n && bytes[i] != b'`' {
                i += 1;
            }
            out.push(ExprTok { kind: TokKind::Ident, val: s[start..i].to_string() });
            if i < n {
                i += 1;
            }
            continue;
        }
        if matches!(c, b'=' | b'!' | b'<' | b'>') {
            if i + 1 < n && (bytes[i + 1] == b'=' || (c == b'<' && bytes[i + 1] == b'>')) {
                out.push(ExprTok { kind: TokKind::Op, val: s[i..i + 2].to_string() });
                i += 2;
            } else {
                out.push(ExprTok { kind: TokKind::Op, val: s[i..i + 1].to_string() });
                i += 1;
            }
            continue;
        }
        if c.is_ascii_digit() || (c == b'-' && i + 1 < n && bytes[i + 1].is_ascii_digit()) {
            let start = i;
            i += 1;
            while i < n && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            out.push(ExprTok { kind: TokKind::Num, val: s[start..i].to_string() });
            continue;
        }
        let start = i;
        while i < n
            && !matches!(
                bytes[i],
                b' ' | b'\t' | b'\r' | b'\n' | b'(' | b')' | b',' | b'=' | b'!' | b'<' | b'>' | b';'
            )
        {
            i += 1;
        }
        out.push(ExprTok { kind: TokKind::Ident, val: s[start..i].to_string() });
    }
    out.push(ExprTok { kind: TokKind::Eof, val: String::new() });
    out
}

struct ExprParser {
    toks: Vec<ExprTok>,
    pos: usize,
}

impl ExprParser {
    fn peek(&self) -> &ExprTok {
        self.toks.get(self.pos).unwrap_or_else(|| self.toks.last().unwrap())
    }
    fn next(&mut self) -> ExprTok {
        let t = self.peek().clone();
        if self.pos < self.toks.len() {
            self.pos += 1;
        }
        t
    }
    fn match_kw(&mut self, kw: &str) -> bool {
        let t = self.peek();
        if t.kind == TokKind::Ident && t.val.eq_ignore_ascii_case(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn parse_or(&mut self, doc: &Map<String, Value>) -> Result<bool, ApiError> {
        let mut left = self.parse_and(doc)?;
        while self.match_kw("OR") {
            let right = self.parse_and(doc)?;
            left = left || right;
        }
        Ok(left)
    }
    fn parse_and(&mut self, doc: &Map<String, Value>) -> Result<bool, ApiError> {
        let mut left = self.parse_not(doc)?;
        while self.match_kw("AND") {
            let right = self.parse_not(doc)?;
            left = left && right;
        }
        Ok(left)
    }
    fn parse_not(&mut self, doc: &Map<String, Value>) -> Result<bool, ApiError> {
        if self.match_kw("NOT") {
            return Ok(!self.parse_not(doc)?);
        }
        self.parse_atom(doc)
    }
    fn parse_atom(&mut self, doc: &Map<String, Value>) -> Result<bool, ApiError> {
        if self.peek().kind == TokKind::LParen {
            self.next();
            let v = self.parse_or(doc)?;
            if self.peek().kind == TokKind::RParen {
                self.next();
            }
            return Ok(v);
        }
        let lhs_tok = self.next();
        if lhs_tok.kind == TokKind::Eof {
            return Err(ApiError::bad("unexpected end of WHERE expression"));
        }
        let lhs_val = resolve_expr_val(&lhs_tok, doc);

        if self.match_kw("IS") {
            let neg = self.match_kw("NOT");
            if !self.match_kw("NULL") {
                return Err(ApiError::bad("expected NULL after IS"));
            }
            let mut res = lhs_val.is_null();
            if neg {
                res = !res;
            }
            return Ok(res);
        }

        let neg = self.match_kw("NOT");
        if self.match_kw("IN") {
            if self.peek().kind != TokKind::LParen {
                return Err(ApiError::bad("expected '(' after IN"));
            }
            self.next();
            let mut matched = false;
            while self.peek().kind != TokKind::RParen && self.peek().kind != TokKind::Eof {
                let vt = self.next();
                if sql_compare(&lhs_val, &resolve_lit(&vt)) == Ordering::Equal {
                    matched = true;
                }
                if self.peek().kind == TokKind::Comma {
                    self.next();
                }
            }
            if self.peek().kind == TokKind::RParen {
                self.next();
            }
            return Ok(if neg { !matched } else { matched });
        }
        if self.match_kw("LIKE") {
            let pat = self.next();
            let matched = !lhs_val.is_null() && sql_like_match(&val_to_plain(&lhs_val), &pat.val);
            return Ok(if neg { !matched } else { matched });
        }

        let op = self.next();
        if op.kind != TokKind::Op {
            return Err(ApiError::bad(&format!(
                "expected comparison operator near {}",
                op.val
            )));
        }
        let rhs_tok = self.next();
        let rhs_val = resolve_lit(&rhs_tok);
        if lhs_val.is_null() || rhs_val.is_null() {
            return match op.val.as_str() {
                "!=" | "<>" => Ok(lhs_val != rhs_val),
                "=" | "==" => Ok(lhs_val == rhs_val),
                _ => Ok(false),
            };
        }
        let cmp = sql_compare(&lhs_val, &rhs_val);
        match op.val.as_str() {
            "=" | "==" => Ok(cmp == Ordering::Equal),
            "!=" | "<>" => Ok(cmp != Ordering::Equal),
            "<" => Ok(cmp == Ordering::Less),
            "<=" => Ok(cmp != Ordering::Greater),
            ">" => Ok(cmp == Ordering::Greater),
            ">=" => Ok(cmp != Ordering::Less),
            other => Err(ApiError::bad(&format!("unsupported operator {}", other))),
        }
    }
}

fn eval_where_expr(expr: &str, doc: &Map<String, Value>) -> Result<bool, ApiError> {
    if expr.trim().is_empty() {
        return Ok(true);
    }
    let mut p = ExprParser {
        toks: tokenize_expr(expr),
        pos: 0,
    };
    p.parse_or(doc)
}

fn resolve_expr_val(t: &ExprTok, doc: &Map<String, Value>) -> Value {
    match t.kind {
        TokKind::Ident => {
            if t.val.eq_ignore_ascii_case("true") {
                Value::Bool(true)
            } else if t.val.eq_ignore_ascii_case("false") {
                Value::Bool(false)
            } else if t.val.eq_ignore_ascii_case("null") {
                Value::Null
            } else {
                sql_field_get(doc, &t.val)
            }
        }
        _ => resolve_lit(t),
    }
}

fn resolve_lit(t: &ExprTok) -> Value {
    match t.kind {
        TokKind::Str => Value::String(t.val.clone()),
        TokKind::Num => t
            .val
            .parse::<f64>()
            .map(|f| json!(f))
            .unwrap_or_else(|_| Value::String(t.val.clone())),
        TokKind::Ident => {
            if t.val.eq_ignore_ascii_case("true") {
                Value::Bool(true)
            } else if t.val.eq_ignore_ascii_case("false") {
                Value::Bool(false)
            } else if t.val.eq_ignore_ascii_case("null") {
                Value::Null
            } else {
                Value::String(t.val.clone())
            }
        }
        _ => Value::String(t.val.clone()),
    }
}

fn sql_compare(a: &Value, b: &Value) -> Ordering {
    if a.is_null() && b.is_null() {
        return Ordering::Equal;
    }
    if a.is_null() {
        return Ordering::Less;
    }
    if b.is_null() {
        return Ordering::Greater;
    }
    if let (Some(af), Some(bf)) = (to_f64(a), to_f64(b)) {
        return af.partial_cmp(&bf).unwrap_or(Ordering::Equal);
    }
    val_to_plain(a).cmp(&val_to_plain(b))
}

fn sql_like_match(s: &str, pat: &str) -> bool {
    let sr: Vec<char> = s.to_lowercase().chars().collect();
    let pr: Vec<char> = pat.to_lowercase().chars().collect();
    let (mut si, mut pi) = (0usize, 0usize);
    let (mut star_p, mut star_s) = (None::<usize>, 0usize);
    while si < sr.len() {
        if pi < pr.len() && (pr[pi] == '_' || pr[pi] == sr[si]) {
            pi += 1;
            si += 1;
        } else if pi < pr.len() && pr[pi] == '%' {
            star_p = Some(pi);
            star_s = si;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_s += 1;
            si = star_s;
        } else {
            return false;
        }
    }
    while pi < pr.len() && pr[pi] == '%' {
        pi += 1;
    }
    pi == pr.len()
}

// --- Aggregate helpers ---

struct AggItem {
    func: String,
    field: String,
    alias: String,
}

fn parse_select_or_agg_item(raw: &str) -> AggItem {
    let raw = raw.trim();
    let upper = raw.to_ascii_uppercase();
    let mut expr = raw;
    let mut alias = String::new();
    if let Some(idx) = find_top_level_keyword(raw, "AS") {
        expr = raw[..idx].trim();
        alias = raw[idx + 2..]
            .trim()
            .trim_matches(|c| matches!(c, '`' | '"' | '\''))
            .to_string();
    }
    let _ = upper;
    if let Some(lp) = expr.find('(') {
        if lp > 0 && expr.ends_with(')') {
            let func = expr[..lp].trim().to_ascii_lowercase();
            let arg = expr[lp + 1..expr.len() - 1]
                .trim()
                .trim_matches(|c| matches!(c, '`' | '"' | '\''))
                .to_string();
            if alias.is_empty() {
                alias = expr.to_string();
            }
            return AggItem { func, field: arg, alias };
        }
    }
    let field = expr
        .trim_matches(|c| matches!(c, '`' | '"' | '\''))
        .to_string();
    if alias.is_empty() {
        alias = field.clone();
    }
    AggItem { func: String::new(), field, alias }
}

fn split_top_level_commas(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_quote = 0u8;
    let mut start = 0usize;
    let bytes = s.as_bytes();
    for i in 0..bytes.len() {
        let c = bytes[i];
        if in_quote != 0 {
            if c == in_quote {
                in_quote = 0;
            }
            continue;
        }
        if c == b'\'' || c == b'"' {
            in_quote = c;
        } else if c == b'(' {
            depth += 1;
        } else if c == b')' {
            depth -= 1;
        } else if c == b',' && depth == 0 {
            out.push(s[start..i].trim().to_string());
            start = i + 1;
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

fn eval_agg_group(
    items: &[AggItem],
    group_docs: &[&Map<String, Value>],
    group_keys: Option<&HashMap<String, Value>>,
) -> Vec<Value> {
    let mut row = Vec::with_capacity(items.len());
    for it in items {
        let val = match it.func.as_str() {
            "" => {
                if let Some(v) = group_keys.and_then(|gk| gk.get(&it.field)) {
                    v.clone()
                } else if let Some(first) = group_docs.first() {
                    sql_field_get(first, &it.field)
                } else {
                    Value::Null
                }
            }
            "count" => {
                if it.field.is_empty() || it.field == "*" {
                    json!(group_docs.len() as i64)
                } else {
                    let cnt = group_docs
                        .iter()
                        .filter(|d| !sql_field_get(d, &it.field).is_null())
                        .count();
                    json!(cnt as i64)
                }
            }
            "sum" => {
                let sum: f64 = group_docs
                    .iter()
                    .filter_map(|d| to_f64(&sql_field_get(d, &it.field)))
                    .sum();
                json!(sum)
            }
            "avg" => {
                let mut sum = 0.0;
                let mut cnt = 0usize;
                for d in group_docs {
                    if let Some(f) = to_f64(&sql_field_get(d, &it.field)) {
                        sum += f;
                        cnt += 1;
                    }
                }
                if cnt > 0 { json!(sum / (cnt as f64)) } else { Value::Null }
            }
            "min" => {
                let mut min_v = f64::INFINITY;
                let mut found = false;
                for d in group_docs {
                    if let Some(f) = to_f64(&sql_field_get(d, &it.field)) {
                        if f < min_v {
                            min_v = f;
                            found = true;
                        }
                    }
                }
                if found { json!(min_v) } else { Value::Null }
            }
            "max" => {
                let mut max_v = f64::NEG_INFINITY;
                let mut found = false;
                for d in group_docs {
                    if let Some(f) = to_f64(&sql_field_get(d, &it.field)) {
                        if f > max_v {
                            max_v = f;
                            found = true;
                        }
                    }
                }
                if found { json!(max_v) } else { Value::Null }
            }
            _ => Value::Null,
        };
        row.push(val);
    }
    row
}

fn find_top_level_keyword(s: &str, kw: &str) -> Option<usize> {
    let upper = s.to_ascii_uppercase();
    let kw_u = kw.to_ascii_uppercase();
    let upper_bytes = upper.as_bytes();
    let kw_bytes = kw_u.as_bytes();
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut in_quote = 0u8;
    let mut i = 0;
    while i + kw_bytes.len() <= bytes.len() {
        let c = bytes[i];
        if in_quote != 0 {
            if c == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if c == in_quote {
                in_quote = 0;
            }
            i += 1;
            continue;
        }
        if c == b'\'' || c == b'"' {
            in_quote = c;
            i += 1;
            continue;
        }
        if c == b'(' {
            depth += 1;
            i += 1;
            continue;
        }
        if c == b')' {
            depth -= 1;
            i += 1;
            continue;
        }
        if depth == 0 && &upper_bytes[i..i + kw_bytes.len()] == kw_bytes && s.is_char_boundary(i) {
            let left_ok = i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\r' | b'\n' | b')');
            let right_ok = i + kw_bytes.len() == bytes.len()
                || matches!(bytes[i + kw_bytes.len()], b' ' | b'\t' | b'\r' | b'\n' | b'(');
            if left_ok && right_ok {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

// --- SQL Executor ---

fn exec_sql(store: &Store, q: &str) -> Result<SqlTable, ApiError> {
    let q = q.trim().trim_end_matches(';').trim();
    let upper = q.to_ascii_uppercase();

    if upper.starts_with("SHOW TABLES") {
        let pat = if let Some(idx) = find_top_level_keyword(q, "LIKE") {
            q[idx + 4..].trim().trim_matches(|c| matches!(c, '\'' | '"'))
        } else {
            "%"
        };
        let mut names: Vec<String> = store
            .indices
            .keys()
            .filter(|n| sql_like_match(n, pat))
            .cloned()
            .collect();
        names.sort();
        let rows = names
            .into_iter()
            .map(|n| {
                vec![
                    Value::String(crate::model::CLUSTER_NAME.into()),
                    Value::Null,
                    Value::String(n),
                    Value::String("BASE TABLE".into()),
                    Value::Null,
                ]
            })
            .collect();
        return Ok(SqlTable {
            schema: vec![
                SchemaCol { name: "TABLE_CAT".into(), typ: "keyword".into() },
                SchemaCol { name: "TABLE_SCHEM".into(), typ: "keyword".into() },
                SchemaCol { name: "TABLE_NAME".into(), typ: "keyword".into() },
                SchemaCol { name: "TABLE_TYPE".into(), typ: "keyword".into() },
                SchemaCol { name: "REMARKS".into(), typ: "keyword".into() },
            ],
            rows,
        });
    }

    if upper.starts_with("DESCRIBE ") {
        let mut rest = q["DESCRIBE ".len()..].trim();
        if rest.to_ascii_uppercase().starts_with("TABLES") {
            rest = rest["TABLES".len()..].trim();
            if rest.to_ascii_uppercase().starts_with("LIKE") {
                rest = rest["LIKE".len()..].trim();
            }
        }
        let idx_name = rest.trim_matches(|c| matches!(c, '`' | '\'' | '"'));
        let Some(idx) = store.indices.get(idx_name) else {
            return Err(ApiError::not_found(idx_name));
        };
        let mut keys: Vec<String> = idx
            .mappings
            .get("properties")
            .and_then(Value::as_object)
            .map(|p| p.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        let mut rows = Vec::with_capacity(keys.len());
        for k in keys {
            let ft = idx
                .mappings
                .get("properties")
                .and_then(Value::as_object)
                .and_then(|p| p.get(&k))
                .and_then(Value::as_object)
                .and_then(|d| d.get("type"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("object");
            rows.push(vec![Value::String(k), Value::String(ft.to_string())]);
        }
        return Ok(SqlTable {
            schema: vec![
                SchemaCol { name: "COLUMN_NAME".into(), typ: "keyword".into() },
                SchemaCol { name: "TYPE_NAME".into(), typ: "keyword".into() },
            ],
            rows,
        });
    }

    if !upper.starts_with("SELECT ") {
        return Err(ApiError::bad(
            "unsupported SQL statement (supported: SELECT, SHOW TABLES, DESCRIBE)",
        ));
    }
    let Some(from_idx) = find_top_level_keyword(q, "FROM") else {
        return Err(ApiError::bad("SQL SELECT requires FROM clause"));
    };
    let select_part = q["SELECT ".len()..from_idx].trim();
    let mut rest = q[from_idx + "FROM".len()..].trim();

    let mut limit = 200usize;
    if let Some(li) = find_top_level_keyword(rest, "LIMIT") {
        let lstr = rest[li + "LIMIT".len()..].trim();
        limit = lstr
            .parse::<usize>()
            .map_err(|_| ApiError::bad(&format!("invalid LIMIT value: {}", lstr)))?;
        rest = rest[..li].trim();
    }
    let mut order_by_part = "";
    if let Some(oi) = find_top_level_keyword(rest, "ORDER BY") {
        order_by_part = rest[oi + "ORDER BY".len()..].trim();
        rest = rest[..oi].trim();
    }
    let mut group_by_part = "";
    if let Some(gi) = find_top_level_keyword(rest, "GROUP BY") {
        group_by_part = rest[gi + "GROUP BY".len()..].trim();
        rest = rest[..gi].trim();
    }
    let mut where_part = "";
    if let Some(wi) = find_top_level_keyword(rest, "WHERE") {
        where_part = rest[wi + "WHERE".len()..].trim();
        rest = rest[..wi].trim();
    }
    let table_name = rest.trim();

    let (indices, docs) = load_sql_docs(store, table_name)?;
    let mut filtered: Vec<&Map<String, Value>> = Vec::with_capacity(docs.len());
    for d in &docs {
        if eval_where_expr(where_part, d)? {
            filtered.push(d);
        }
    }

    let raw_items = split_top_level_commas(select_part);
    let mut items = Vec::new();
    let mut has_agg = false;
    if raw_items.len() == 1 && raw_items[0] == "*" {
        let mut col_set: HashSet<String> = HashSet::new();
        for d in &filtered {
            for k in d.keys() {
                if k != "_id" && k != "_index" {
                    col_set.insert(k.clone());
                }
            }
        }
        let mut cols: Vec<String> = col_set.into_iter().collect();
        cols.sort();
        for c in cols {
            items.push(AggItem { func: String::new(), field: c.clone(), alias: c });
        }
    } else {
        for r in &raw_items {
            let it = parse_select_or_agg_item(r);
            if !it.func.is_empty() {
                has_agg = true;
            }
            items.push(it);
        }
    }

    let group_fields: Vec<String> = if group_by_part.is_empty() {
        Vec::new()
    } else {
        split_top_level_commas(group_by_part)
            .into_iter()
            .map(|g| g.trim_matches(|c| matches!(c, '`' | '"' | '\'')).to_string())
            .collect()
    };

    let mut rows: Vec<Vec<Value>> = Vec::new();
    if has_agg || !group_fields.is_empty() {
        if group_fields.is_empty() {
            rows.push(eval_agg_group(&items, &filtered, None));
        } else {
            let mut groups: HashMap<String, (HashMap<String, Value>, Vec<&Map<String, Value>>)> =
                HashMap::new();
            for d in &filtered {
                let mut kv = HashMap::with_capacity(group_fields.len());
                let mut kb = String::new();
                for (i, gf) in group_fields.iter().enumerate() {
                    let v = sql_field_get(d, gf);
                    if i > 0 {
                        kb.push('\0');
                    }
                    kb.push_str(&val_to_plain(&v));
                    kv.insert(gf.clone(), v);
                }
                groups
                    .entry(kb)
                    .or_insert_with(|| (kv, Vec::new()))
                    .1
                    .push(*d);
            }
            let mut keys: Vec<String> = groups.keys().cloned().collect();
            keys.sort();
            for ks in keys {
                let (kv, gdocs) = &groups[&ks];
                rows.push(eval_agg_group(&items, gdocs, Some(kv)));
            }
        }
    } else {
        for d in &filtered {
            let row = items.iter().map(|it| sql_field_get(d, &it.field)).collect();
            rows.push(row);
        }
    }

    if !order_by_part.is_empty() {
        let mut keys: Vec<(usize, bool)> = Vec::new();
        for part in split_top_level_commas(order_by_part) {
            let fields: Vec<&str> = part.split_whitespace().collect();
            if fields.is_empty() {
                continue;
            }
            let col_name = fields[0].trim_matches(|c| matches!(c, '`' | '"' | '\''));
            let desc = fields.get(1).is_some_and(|s| s.eq_ignore_ascii_case("DESC"));
            if let Some(ci) = items
                .iter()
                .position(|it| it.alias == col_name || it.field == col_name)
            {
                keys.push((ci, desc));
            }
        }
        if !keys.is_empty() {
            rows.sort_by(|a, b| {
                for &(ci, desc) in &keys {
                    let cmp = sql_compare(&a[ci], &b[ci]);
                    if cmp != Ordering::Equal {
                        return if desc { cmp.reverse() } else { cmp };
                    }
                }
                Ordering::Equal
            });
        }
    }

    if rows.len() > limit {
        rows.truncate(limit);
    }

    let schema: Vec<SchemaCol> = items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let sample = rows.first().and_then(|r| r.get(i));
            let typ = match it.func.as_str() {
                "count" => "long".to_string(),
                "sum" | "avg" | "min" | "max" => "double".to_string(),
                _ => infer_sql_type(&indices, &it.field, sample),
            };
            SchemaCol { name: it.alias.clone(), typ }
        })
        .collect();

    Ok(SqlTable { schema, rows })
}

// --- PPL Executor ---

fn split_ppl_pipes(q: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_quote = 0u8;
    let mut start = 0usize;
    let bytes = q.as_bytes();
    for i in 0..bytes.len() {
        let c = bytes[i];
        if in_quote != 0 {
            if c == in_quote {
                in_quote = 0;
            }
            continue;
        }
        if c == b'\'' || c == b'"' {
            in_quote = c;
        } else if c == b'|' {
            out.push(q[start..i].trim().to_string());
            start = i + 1;
        }
    }
    let tail = q[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

fn exec_ppl(store: &Store, q: &str) -> Result<SqlTable, ApiError> {
    let stages = split_ppl_pipes(q);
    if stages.is_empty() {
        return Err(ApiError::bad("empty PPL query"));
    }
    let mut first = stages[0].trim();
    if first.len() >= 7 && first[..7].eq_ignore_ascii_case("search ") {
        first = first[7..].trim();
    }
    if first.len() < 7 || !first[..7].eq_ignore_ascii_case("source=") {
        return Err(ApiError::bad("PPL query must start with source=<index>"));
    }
    let index_expr = first[7..].trim();
    let (indices, mut docs) = load_sql_docs(store, index_expr)?;

    let mut projected_cols: Vec<String> = Vec::new();
    let mut explicit_schema: Vec<SchemaCol> = Vec::new();

    for raw_stage in &stages[1..] {
        let stage = raw_stage.trim();
        if stage.is_empty() {
            continue;
        }
        let (cmd, arg) = match stage.find(|c: char| c.is_ascii_whitespace()) {
            Some(sp) => (stage[..sp].to_ascii_lowercase(), stage[sp + 1..].trim()),
            None => (stage.to_ascii_lowercase(), ""),
        };
        match cmd.as_str() {
            "where" => {
                let mut next = Vec::with_capacity(docs.len());
                for d in docs {
                    if eval_where_expr(arg, &d)? {
                        next.push(d);
                    }
                }
                docs = next;
            }
            "fields" => {
                let (exclude, rest) = if let Some(r) = arg.strip_prefix('-') {
                    (true, r.trim())
                } else if let Some(r) = arg.strip_prefix('+') {
                    (false, r.trim())
                } else {
                    (false, arg)
                };
                let cols: Vec<String> = split_top_level_commas(rest)
                    .into_iter()
                    .map(|c| c.trim_matches(|ch| matches!(ch, '`' | '"' | '\'')).to_string())
                    .collect();
                if exclude {
                    for d in &mut docs {
                        for c in &cols {
                            d.remove(c);
                        }
                    }
                } else {
                    projected_cols = cols;
                }
            }
            "stats" => {
                let (agg_part, group_fields) = if let Some(bi) = find_top_level_keyword(arg, "by") {
                    let gfs: Vec<String> = split_top_level_commas(&arg[bi + 2..])
                        .into_iter()
                        .map(|g| g.trim_matches(|c| matches!(c, '`' | '"' | '\'')).to_string())
                        .collect();
                    (arg[..bi].trim(), gfs)
                } else {
                    (arg, Vec::new())
                };
                let mut items: Vec<AggItem> = split_top_level_commas(agg_part)
                    .iter()
                    .map(|ra| parse_select_or_agg_item(ra))
                    .collect();
                for gf in &group_fields {
                    items.push(AggItem { func: String::new(), field: gf.clone(), alias: gf.clone() });
                }
                let mut next_docs: Vec<Map<String, Value>> = Vec::new();
                if group_fields.is_empty() {
                    let refs: Vec<&Map<String, Value>> = docs.iter().collect();
                    let vals = eval_agg_group(&items, &refs, None);
                    let mut m = Map::new();
                    for (it, v) in items.iter().zip(vals.into_iter()) {
                        m.insert(it.alias.clone(), v);
                    }
                    next_docs.push(m);
                } else {
                    let mut groups: HashMap<String, (HashMap<String, Value>, Vec<usize>)> =
                        HashMap::new();
                    for (di, d) in docs.iter().enumerate() {
                        let mut kv = HashMap::with_capacity(group_fields.len());
                        let mut kb = String::new();
                        for (i, gf) in group_fields.iter().enumerate() {
                            let v = sql_field_get(d, gf);
                            if i > 0 {
                                kb.push('\0');
                            }
                            kb.push_str(&val_to_plain(&v));
                            kv.insert(gf.clone(), v);
                        }
                        groups
                            .entry(kb)
                            .or_insert_with(|| (kv, Vec::new()))
                            .1
                            .push(di);
                    }
                    let mut keys: Vec<String> = groups.keys().cloned().collect();
                    keys.sort();
                    for ks in keys {
                        let (kv, idxs) = &groups[&ks];
                        let refs: Vec<&Map<String, Value>> = idxs.iter().map(|&i| &docs[i]).collect();
                        let vals = eval_agg_group(&items, &refs, Some(kv));
                        let mut m = Map::new();
                        for (it, v) in items.iter().zip(vals.into_iter()) {
                            m.insert(it.alias.clone(), v);
                        }
                        next_docs.push(m);
                    }
                }
                docs = next_docs;
                projected_cols = items.iter().map(|it| it.alias.clone()).collect();
                explicit_schema = items
                    .iter()
                    .map(|it| {
                        let typ = match it.func.as_str() {
                            "count" => "long".to_string(),
                            "" => infer_sql_type(&indices, &it.field, None),
                            _ => "double".to_string(),
                        };
                        SchemaCol { name: it.alias.clone(), typ }
                    })
                    .collect();
            }
            "sort" => {
                let mut keys: Vec<(String, bool)> = Vec::new();
                for part in split_top_level_commas(arg) {
                    let p = part.trim();
                    if p.is_empty() {
                        continue;
                    }
                    let (desc, f) = if let Some(r) = p.strip_prefix('-') {
                        (true, r.trim())
                    } else if let Some(r) = p.strip_prefix('+') {
                        (false, r.trim())
                    } else {
                        (false, p)
                    };
                    keys.push((
                        f.trim_matches(|c| matches!(c, '`' | '"' | '\'')).to_string(),
                        desc,
                    ));
                }
                docs.sort_by(|a, b| {
                    for (f, desc) in &keys {
                        let cmp = sql_compare(&sql_field_get(a, f), &sql_field_get(b, f));
                        if cmp != Ordering::Equal {
                            return if *desc { cmp.reverse() } else { cmp };
                        }
                    }
                    Ordering::Equal
                });
            }
            "head" => {
                let n = if arg.is_empty() {
                    10usize
                } else {
                    arg.split_whitespace()
                        .next()
                        .unwrap_or("10")
                        .parse::<usize>()
                        .map_err(|_| ApiError::bad(&format!("invalid head count: {}", arg)))?
                };
                if docs.len() > n {
                    docs.truncate(n);
                }
            }
            "rename" => {
                if let Some(ai) = find_top_level_keyword(arg, "as") {
                    let old_n = arg[..ai]
                        .trim()
                        .trim_matches(|c| matches!(c, '`' | '"' | '\''));
                    let new_n = arg[ai + 2..]
                        .trim()
                        .trim_matches(|c| matches!(c, '`' | '"' | '\''));
                    for d in &mut docs {
                        if let Some(v) = d.remove(old_n) {
                            d.insert(new_n.to_string(), v);
                        }
                    }
                    for c in &mut projected_cols {
                        if c == old_n {
                            *c = new_n.to_string();
                        }
                    }
                    for c in &mut explicit_schema {
                        if c.name == old_n {
                            c.name = new_n.to_string();
                        }
                    }
                }
            }
            "dedup" => {
                let fields: Vec<String> = split_top_level_commas(arg)
                    .into_iter()
                    .map(|f| f.trim_matches(|c| matches!(c, '`' | '"' | '\'')).to_string())
                    .collect();
                let mut seen: HashSet<String> = HashSet::new();
                let mut next = Vec::with_capacity(docs.len());
                for d in docs {
                    let mut kb = String::new();
                    for (i, f) in fields.iter().enumerate() {
                        if i > 0 {
                            kb.push('\0');
                        }
                        kb.push_str(&val_to_plain(&sql_field_get(&d, f)));
                    }
                    if seen.insert(kb) {
                        next.push(d);
                    }
                }
                docs = next;
            }
            other => {
                return Err(ApiError::bad(&format!(
                    "unsupported PPL command [{}]",
                    other
                )));
            }
        }
    }

    if projected_cols.is_empty() {
        let mut col_set: HashSet<String> = HashSet::new();
        for d in &docs {
            for k in d.keys() {
                if k != "_id" && k != "_index" {
                    col_set.insert(k.clone());
                }
            }
        }
        projected_cols = col_set.into_iter().collect();
        projected_cols.sort();
    }

    let rows: Vec<Vec<Value>> = docs
        .iter()
        .map(|d| projected_cols.iter().map(|c| sql_field_get(d, c)).collect())
        .collect();

    let schema = if explicit_schema.len() == projected_cols.len() {
        explicit_schema
    } else {
        projected_cols
            .iter()
            .enumerate()
            .map(|(i, col)| {
                let sample = rows.first().and_then(|r| r.get(i));
                SchemaCol {
                    name: col.clone(),
                    typ: infer_sql_type(&indices, col, sample),
                }
            })
            .collect()
    };

    Ok(SqlTable { schema, rows })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Index, Store};

    #[test]
    fn sql_and_ppl_handle_multibyte_utf8_without_panic() {
        let mut store = Store::new();
        let mut idx = Index::skeleton("cities");
        idx.docs.insert(
            "1".into(),
            json!({"city": "Київ", "note": "Привіт 🚀", "pop": 3000000}),
        );
        idx.order.push("1".into());
        idx.docs.insert(
            "2".into(),
            json!({"city": "Львів", "note": "Кава", "pop": 720000}),
        );
        idx.order.push("2".into());
        store.indices.insert("cities".into(), idx);

        let q1 = "SELECT Київ FROM cities WHERE city = 'Київ'";
        assert_eq!(find_top_level_keyword(q1, "WHERE"), q1.find("WHERE"));
        let q2 = "SELECT city FROM cities WHERE city = '🚀 FROM Київ'";
        assert_eq!(find_top_level_keyword(q2, "FROM"), q2.find("FROM"));

        let tbl = exec_sql(&store, "SELECT city, pop FROM cities WHERE city = 'Київ' ORDER BY pop DESC").unwrap();
        assert_eq!(tbl.rows.len(), 1);
        assert_eq!(tbl.rows[0][0], Value::String("Київ".into()));

        let ppl = exec_ppl(&store, "source=cities | where note = 'Привіт 🚀' | fields city").unwrap();
        assert_eq!(ppl.rows.len(), 1);
        assert_eq!(ppl.rows[0][0], Value::String("Київ".into()));
    }
}
