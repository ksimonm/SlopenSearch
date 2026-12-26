//! Hybrid search (`hybrid` query) and `phase_results_processors`
//! (`normalization-processor` and `score-ranker-processor` / RRF).

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::errors::ApiError;
use crate::jsonv::to_f64;

const MAX_HYBRID_SUBQUERIES: usize = 5;
const MIN_MAX_SCORE_FLOOR: f64 = 0.001;
const DEFAULT_RRF_RANK_CONST: f64 = 60.0;

pub struct HybridSpec {
    pub queries: Vec<Value>,
    pub filter: Option<Value>,
    pub depth: usize,
    pub boost: f64,
}

pub struct HybridSubHit {
    pub index: String,
    pub id: String,
    pub score: f64,
    pub ordinal: usize,
}

/// Validates `phase_results_processors` in a search pipeline definition.
pub fn validate_phase_results_processors(body: &Map<String, Value>) -> Result<(), ApiError> {
    let Some(raw_list) = body.get("phase_results_processors") else {
        return Ok(());
    };
    if raw_list.is_null() {
        return Ok(());
    }
    let Some(arr) = raw_list.as_array() else {
        return Err(ApiError::bad("phase_results_processors must be an array"));
    };
    for p in arr {
        let Some(m) = p.as_object() else {
            return Err(ApiError::bad("processor must be an object"));
        };
        for (typ, cfg) in m {
            let cm = cfg.as_object();
            match typ.as_str() {
                "normalization-processor" => validate_normalization_processor(cm)?,
                "score-ranker-processor" => validate_score_ranker_processor(cm)?,
                _ => {
                    return Err(ApiError::bad(&format!("Invalid processor type {}", typ)));
                }
            }
        }
    }
    Ok(())
}

fn validate_normalization_processor(cfg: Option<&Map<String, Value>>) -> Result<(), ApiError> {
    let Some(cfg) = cfg else {
        return Ok(());
    };
    if let Some(norm) = cfg.get("normalization").and_then(Value::as_object) {
        if let Some(tech) = norm.get("technique").and_then(Value::as_str) {
            if !tech.is_empty() && !matches!(tech, "min_max" | "l2" | "z_score") {
                return Err(ApiError::bad(&format!(
                    "unrecognized normalization technique [{}]",
                    tech
                )));
            }
        }
    }
    if let Some(comb) = cfg.get("combination").and_then(Value::as_object) {
        if let Some(tech) = comb.get("technique").and_then(Value::as_str) {
            if !tech.is_empty()
                && !matches!(tech, "arithmetic_mean" | "geometric_mean" | "harmonic_mean")
            {
                return Err(ApiError::bad(&format!(
                    "unrecognized combination technique [{}]",
                    tech
                )));
            }
        }
        if let Some(params) = comb.get("parameters").and_then(Value::as_object) {
            if let Some(raw_w) = params.get("weights") {
                if !raw_w.is_null() {
                    let Some(ws) = raw_w.as_array() else {
                        return Err(ApiError::bad("weights must be a non-empty array of numbers"));
                    };
                    if ws.is_empty() {
                        return Err(ApiError::bad("weights must be a non-empty array of numbers"));
                    }
                    let mut sum = 0.0;
                    for w in ws {
                        let Some(f) = to_f64(w) else {
                            return Err(ApiError::bad("all weights must be non-negative numbers"));
                        };
                        if f.is_nan() || f.is_infinite() || f < 0.0 {
                            return Err(ApiError::bad("all weights must be non-negative numbers"));
                        }
                        sum += f;
                    }
                    if (sum - 1.0).abs() > 1e-4 {
                        return Err(ApiError::bad("sum of weights must be equal to 1.0"));
                    }
                }
            }
        }
    }
    Ok(())
}

fn validate_score_ranker_processor(cfg: Option<&Map<String, Value>>) -> Result<(), ApiError> {
    let Some(comb) = cfg.and_then(|c| c.get("combination")).and_then(Value::as_object) else {
        return Ok(());
    };
    if let Some(tech) = comb.get("technique").and_then(Value::as_str) {
        if !tech.is_empty() && tech != "rrf" {
            return Err(ApiError::bad(&format!(
                "unrecognized score ranker combination technique [{}]",
                tech
            )));
        }
    }
    let check_rank_const = |v: Option<&Value>| -> Result<(), ApiError> {
        let Some(v) = v else {
            return Ok(());
        };
        if v.is_null() {
            return Ok(());
        }
        let Some(f) = to_f64(v) else {
            return Err(ApiError::bad("rank_constant must be a positive integer"));
        };
        if f < 1.0 || f != f.trunc() {
            return Err(ApiError::bad("rank_constant must be a positive integer"));
        }
        Ok(())
    };
    check_rank_const(comb.get("rank_constant"))?;
    if let Some(params) = comb.get("parameters").and_then(Value::as_object) {
        check_rank_const(params.get("rank_constant"))?;
        if let Some(raw_w) = params.get("weights") {
            if !raw_w.is_null() {
                let Some(ws) = raw_w.as_array() else {
                    return Err(ApiError::bad("weights must be a non-empty array of numbers"));
                };
                if ws.is_empty() {
                    return Err(ApiError::bad("weights must be a non-empty array of numbers"));
                }
                for w in ws {
                    let Some(f) = to_f64(w) else {
                        return Err(ApiError::bad("all weights must be non-negative numbers"));
                    };
                    if f.is_nan() || f.is_infinite() || f < 0.0 {
                        return Err(ApiError::bad("all weights must be non-negative numbers"));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Detects and validates a top-level `hybrid` query.
pub fn parse_hybrid_query(
    query: &Map<String, Value>,
    default_depth: usize,
) -> Result<Option<HybridSpec>, ApiError> {
    if query.len() != 1 {
        return Ok(None);
    }
    let Some(raw) = query.get("hybrid") else {
        return Ok(None);
    };
    let Some(hm) = raw.as_object() else {
        return Err(ApiError::new(
            "parsing_exception",
            "[hybrid] query malformed, expected object",
            400,
        ));
    };
    let Some(raw_queries) = hm.get("queries").and_then(Value::as_array) else {
        return Err(ApiError::new(
            "parsing_exception",
            "[hybrid] query must contain at least one sub-query in [queries]",
            400,
        ));
    };
    if raw_queries.is_empty() {
        return Err(ApiError::new(
            "parsing_exception",
            "[hybrid] query must contain at least one sub-query in [queries]",
            400,
        ));
    }
    if raw_queries.len() > MAX_HYBRID_SUBQUERIES {
        return Err(ApiError::new(
            "parsing_exception",
            &format!(
                "[hybrid] query cannot contain more than {} sub-queries, found {}",
                MAX_HYBRID_SUBQUERIES,
                raw_queries.len()
            ),
            400,
        ));
    }
    let mut queries = Vec::with_capacity(raw_queries.len());
    for rq in raw_queries {
        let Some(qm) = rq.as_object() else {
            return Err(ApiError::new(
                "parsing_exception",
                "[hybrid] sub-query must be a non-empty object",
                400,
            ));
        };
        if qm.is_empty() {
            return Err(ApiError::new(
                "parsing_exception",
                "[hybrid] sub-query must be a non-empty object",
                400,
            ));
        }
        if qm.contains_key("hybrid") {
            return Err(ApiError::new(
                "parsing_exception",
                "[hybrid] query cannot be nested inside another hybrid query",
                400,
            ));
        }
        queries.push(rq.clone());
    }
    let mut depth = default_depth.max(10);
    if let Some(raw_depth) = hm.get("pagination_depth") {
        if !raw_depth.is_null() {
            let Some(f) = to_f64(raw_depth) else {
                return Err(ApiError::new(
                    "parsing_exception",
                    "[pagination_depth] must be a positive integer",
                    400,
                ));
            };
            if f < 1.0 || f != f.trunc() {
                return Err(ApiError::new(
                    "parsing_exception",
                    "[pagination_depth] must be a positive integer",
                    400,
                ));
            }
            depth = f as usize;
        }
    }
    let boost = hm.get("boost").and_then(to_f64).unwrap_or(1.0);
    let filter = match hm.get("filter") {
        None | Some(Value::Null) => None,
        Some(v) if v.is_object() => Some(v.clone()),
        Some(_) => {
            return Err(ApiError::new(
                "parsing_exception",
                "[hybrid] filter must be a query object",
                400,
            ))
        }
    };
    Ok(Some(HybridSpec {
        queries,
        filter,
        depth,
        boost,
    }))
}

/// Applies a hybrid-level pre-filter to a sub-query.
pub fn inject_hybrid_filter(subq: &Value, filter: Option<&Value>) -> Value {
    let Some(filter) = filter else {
        return subq.clone();
    };
    if let Some(qm) = subq.as_object() {
        if qm.len() == 1 {
            if let Some(knn_obj) = qm.get("knn").and_then(Value::as_object) {
                let mut out_knn = Map::new();
                for (field, clause_raw) in knn_obj {
                    if let Some(clause) = clause_raw.as_object() {
                        let mut cp = clause.clone();
                        if let Some(existing) = cp.get("filter").filter(|v| !v.is_null()).cloned() {
                            cp.insert(
                                "filter".to_string(),
                                json!({"bool": {"filter": [existing, filter.clone()]}}),
                            );
                        } else {
                            cp.insert("filter".to_string(), filter.clone());
                        }
                        out_knn.insert(field.clone(), Value::Object(cp));
                    } else {
                        out_knn.insert(field.clone(), clause_raw.clone());
                    }
                }
                return json!({"knn": out_knn});
            }
        }
    }
    json!({"bool": {"must": [subq.clone()], "filter": [filter.clone()]}})
}

/// Builds a synthetic query for highlighting non-kNN sub-queries.
pub fn hybrid_highlight_query(spec: &HybridSpec) -> Value {
    let should: Vec<Value> = spec
        .queries
        .iter()
        .filter(|q| {
            !q.as_object()
                .is_some_and(|m| m.len() == 1 && m.contains_key("knn"))
        })
        .cloned()
        .collect();
    if should.is_empty() {
        json!({"match_all": {}})
    } else {
        json!({"bool": {"should": should}})
    }
}

/// Applies `phase_results_processors` (`normalization-processor` or
/// `score-ranker-processor`) across per-subquery hit lists and returns fused hits.
pub fn fuse_hybrid_results(
    sub_results: &[Vec<HybridSubHit>],
    phase_processors: &[Value],
    boost: f64,
) -> Result<Vec<HybridSubHit>, ApiError> {
    let num_sub = sub_results.len();
    let mut docs_by_key: HashMap<(String, String), (usize, String, String)> = HashMap::new();
    for hits in sub_results {
        for h in hits {
            docs_by_key
                .entry((h.index.clone(), h.id.clone()))
                .or_insert_with(|| (h.ordinal, h.index.clone(), h.id.clone()));
        }
    }
    if docs_by_key.is_empty() {
        return Ok(Vec::new());
    }

    let mut proc_type: Option<&str> = None;
    let mut proc_cfg: Option<&Map<String, Value>> = None;
    for raw in phase_processors {
        if let Some(pm) = raw.as_object() {
            for (typ, cfg) in pm {
                proc_type = Some(typ.as_str());
                proc_cfg = cfg.as_object();
            }
        }
    }

    let mut fused: HashMap<(String, String), f64> = HashMap::with_capacity(docs_by_key.len());
    match proc_type {
        Some("normalization-processor") => {
            let norm_tech = proc_cfg
                .and_then(|c| c.get("normalization"))
                .and_then(Value::as_object)
                .and_then(|n| n.get("technique"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("min_max");
            let comb = proc_cfg
                .and_then(|c| c.get("combination"))
                .and_then(Value::as_object);
            let comb_tech = comb
                .and_then(|c| c.get("technique"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("arithmetic_mean");
            let mut weights: Vec<f64> = Vec::new();
            if let Some(raw_w) = comb
                .and_then(|c| c.get("parameters"))
                .and_then(Value::as_object)
                .and_then(|p| p.get("weights"))
                .and_then(Value::as_array)
            {
                if !raw_w.is_empty() {
                    if raw_w.len() != num_sub {
                        return Err(ApiError::bad(&format!(
                            "number of weights [{}] must match number of sub-queries [{}]",
                            raw_w.len(),
                            num_sub
                        )));
                    }
                    weights = raw_w.iter().map(|w| to_f64(w).unwrap_or(0.0)).collect();
                }
            }
            if weights.is_empty() {
                weights = vec![1.0 / (num_sub as f64); num_sub];
            }

            let mut norm_maps: Vec<HashMap<(String, String), f64>> = Vec::with_capacity(num_sub);
            for hits in sub_results {
                let mut nm = HashMap::with_capacity(hits.len());
                if !hits.is_empty() {
                    match norm_tech {
                        "min_max" => {
                            let mut min_s = hits[0].score;
                            let mut max_s = hits[0].score;
                            for h in &hits[1..] {
                                if h.score < min_s {
                                    min_s = h.score;
                                }
                                if h.score > max_s {
                                    max_s = h.score;
                                }
                            }
                            for h in hits {
                                let ns = if max_s == min_s {
                                    if max_s > 0.0 { 1.0 } else { 0.0 }
                                } else {
                                    let v = (h.score - min_s) / (max_s - min_s);
                                    if v == 0.0 { MIN_MAX_SCORE_FLOOR } else { v }
                                };
                                nm.insert((h.index.clone(), h.id.clone()), ns);
                            }
                        }
                        "l2" => {
                            let sum_sq: f64 = hits.iter().map(|h| h.score * h.score).sum();
                            let l2 = sum_sq.sqrt();
                            for h in hits {
                                let ns = if l2 > 0.0 { h.score / l2 } else { 0.0 };
                                nm.insert((h.index.clone(), h.id.clone()), ns);
                            }
                        }
                        "z_score" => {
                            let mean: f64 =
                                hits.iter().map(|h| h.score).sum::<f64>() / (hits.len() as f64);
                            let var_sum: f64 = hits
                                .iter()
                                .map(|h| {
                                    let d = h.score - mean;
                                    d * d
                                })
                                .sum();
                            let std = (var_sum / (hits.len() as f64)).sqrt();
                            for h in hits {
                                let ns = if std > 0.0 {
                                    (h.score - mean) / std
                                } else {
                                    1.0
                                };
                                nm.insert((h.index.clone(), h.id.clone()), ns);
                            }
                        }
                        _ => {}
                    }
                }
                norm_maps.push(nm);
            }

            for k in docs_by_key.keys() {
                let score = match comb_tech {
                    "arithmetic_mean" => {
                        let mut total = 0.0;
                        for qi in 0..num_sub {
                            if let Some(&s) = norm_maps[qi].get(k) {
                                total += weights[qi] * s;
                            }
                        }
                        total
                    }
                    "harmonic_mean" => {
                        let mut w_sum = 0.0;
                        let mut inv_sum = 0.0;
                        for qi in 0..num_sub {
                            if let Some(&s) = norm_maps[qi].get(k) {
                                if s > 0.0 && weights[qi] > 0.0 {
                                    w_sum += weights[qi];
                                    inv_sum += weights[qi] / s;
                                }
                            }
                        }
                        if inv_sum > 0.0 { w_sum / inv_sum } else { 0.0 }
                    }
                    "geometric_mean" => {
                        let mut w_sum = 0.0;
                        let mut log_sum = 0.0;
                        for qi in 0..num_sub {
                            if let Some(&s) = norm_maps[qi].get(k) {
                                if s > 0.0 && weights[qi] > 0.0 {
                                    w_sum += weights[qi];
                                    log_sum += weights[qi] * s.ln();
                                }
                            }
                        }
                        if w_sum > 0.0 {
                            (log_sum / w_sum).exp()
                        } else {
                            0.0
                        }
                    }
                    _ => 0.0,
                };
                fused.insert(k.clone(), score);
            }
        }
        Some("score-ranker-processor") => {
            let comb = proc_cfg
                .and_then(|c| c.get("combination"))
                .and_then(Value::as_object);
            let rank_const = comb
                .and_then(|c| {
                    c.get("rank_constant").or_else(|| {
                        c.get("parameters")
                            .and_then(Value::as_object)
                            .and_then(|p| p.get("rank_constant"))
                    })
                })
                .and_then(to_f64)
                .filter(|&f| f >= 1.0)
                .unwrap_or(DEFAULT_RRF_RANK_CONST);
            let mut weights: Vec<f64> = Vec::new();
            if let Some(raw_w) = comb
                .and_then(|c| c.get("parameters"))
                .and_then(Value::as_object)
                .and_then(|p| p.get("weights"))
                .and_then(Value::as_array)
            {
                if !raw_w.is_empty() {
                    if raw_w.len() != num_sub {
                        return Err(ApiError::bad(&format!(
                            "number of weights [{}] must match number of sub-queries [{}]",
                            raw_w.len(),
                            num_sub
                        )));
                    }
                    weights = raw_w.iter().map(|w| to_f64(w).unwrap_or(0.0)).collect();
                }
            }
            if weights.is_empty() {
                weights = vec![1.0; num_sub];
            }
            for (qi, hits) in sub_results.iter().enumerate() {
                let w = weights[qi];
                for (rank0, h) in hits.iter().enumerate() {
                    let entry = fused
                        .entry((h.index.clone(), h.id.clone()))
                        .or_insert(0.0);
                    *entry += w / (rank_const + (rank0 as f64) + 1.0);
                }
            }
        }
        _ => {
            for hits in sub_results {
                for h in hits {
                    let key = (h.index.clone(), h.id.clone());
                    fused
                        .entry(key)
                        .and_modify(|cur| {
                            if h.score > *cur {
                                *cur = h.score;
                            }
                        })
                        .or_insert(h.score);
                }
            }
        }
    }

    let mut out: Vec<HybridSubHit> = docs_by_key
        .into_iter()
        .map(|(k, (ordinal, index, id))| HybridSubHit {
            index,
            id,
            score: fused.get(&k).copied().unwrap_or(0.0) * boost,
            ordinal,
        })
        .collect();
    out.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.index.cmp(&b.index))
            .then_with(|| a.ordinal.cmp(&b.ordinal))
    });
    Ok(out)
}
