//! Prometheus `/_metrics` exposition endpoint.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::http::method_not_allowed;
use crate::http::Req;
use crate::model::{Store, NODE_NAME, NODE_VERSION};

static START_TIME: OnceLock<Instant> = OnceLock::new();
static HTTP_REQUESTS_TOTAL: AtomicU64 = AtomicU64::new(0);
static SEARCH_REQUESTS_TOTAL: AtomicU64 = AtomicU64::new(0);
static INDEX_REQUESTS_TOTAL: AtomicU64 = AtomicU64::new(0);

pub fn record_request(method: &str, path: &str) {
    let _ = START_TIME.get_or_init(Instant::now);
    HTTP_REQUESTS_TOTAL.fetch_add(1, Ordering::Relaxed);
    if path.contains("_search") || path.contains("_msearch") {
        SEARCH_REQUESTS_TOTAL.fetch_add(1, Ordering::Relaxed);
    } else if matches!(method, "POST" | "PUT")
        && (path.contains("_doc")
            || path.contains("_bulk")
            || path.contains("_create")
            || path.contains("_update"))
    {
        INDEX_REQUESTS_TOTAL.fetch_add(1, Ordering::Relaxed);
    }
}

fn prom_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

pub fn handle_metrics(store: &Store, req: &Req) -> Response {
    if req.method != "GET" && req.method != "HEAD" {
        return method_not_allowed(req, &["GET", "HEAD"]);
    }
    let mut names: Vec<&String> = store.indices.keys().collect();
    names.sort();

    let mut per_index: Vec<(&str, usize, usize, u64)> = Vec::with_capacity(names.len());
    let mut total_docs: usize = 0;
    let mut cluster_status = "green";
    for n in names {
        let idx = &store.indices[n];
        let segs = idx.segments.segments.len();
        let docs = idx.segments.live_count() + idx.docs.len();
        let seg_bytes: u64 = idx
            .segments
            .segments
            .iter()
            .map(|s| (s.num_docs() as u64) * 128)
            .sum();
        if idx.num_replicas() > 0 && cluster_status == "green" {
            cluster_status = "yellow";
        }
        total_docs += docs;
        per_index.push((n.as_str(), docs, segs, seg_bytes));
    }

    let (limit_bytes, used_bytes, tripped) =
        crate::http::memory_breaker::stats().unwrap_or((0, 0, 0));
    let uptime = START_TIME
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs_f64();

    let mut b = String::with_capacity(2048);
    b.push_str("# HELP slopensearch_up Whether the SlopenSearch server is up.\n");
    b.push_str("# TYPE slopensearch_up gauge\n");
    b.push_str("slopensearch_up 1\n");

    b.push_str("# HELP slopensearch_info Build and engine metadata.\n");
    b.push_str("# TYPE slopensearch_info gauge\n");
    let _ = writeln!(
        b,
        "slopensearch_info{{version=\"{}\",engine=\"rust\",node=\"{}\"}} 1",
        prom_escape(NODE_VERSION),
        prom_escape(NODE_NAME)
    );

    b.push_str("# HELP slopensearch_uptime_seconds Server uptime in seconds.\n");
    b.push_str("# TYPE slopensearch_uptime_seconds gauge\n");
    let _ = writeln!(b, "slopensearch_uptime_seconds {:.3}", uptime);

    b.push_str("# HELP slopensearch_cluster_status Cluster health status (1 for active status).\n");
    b.push_str("# TYPE slopensearch_cluster_status gauge\n");
    for st in ["green", "yellow", "red"] {
        let val = if st == cluster_status { 1 } else { 0 };
        let _ = writeln!(b, "slopensearch_cluster_status{{status=\"{}\"}} {}", st, val);
    }

    b.push_str("# HELP slopensearch_indices_total Total number of indices.\n");
    b.push_str("# TYPE slopensearch_indices_total gauge\n");
    let _ = writeln!(b, "slopensearch_indices_total {}", per_index.len());

    b.push_str("# HELP slopensearch_docs_total Total number of live documents across all indices.\n");
    b.push_str("# TYPE slopensearch_docs_total gauge\n");
    let _ = writeln!(b, "slopensearch_docs_total {}", total_docs);

    if !per_index.is_empty() {
        b.push_str("# HELP slopensearch_index_docs Number of live documents per index.\n");
        b.push_str("# TYPE slopensearch_index_docs gauge\n");
        for (name, docs, _, _) in &per_index {
            let _ = writeln!(
                b,
                "slopensearch_index_docs{{index=\"{}\"}} {}",
                prom_escape(name),
                docs
            );
        }
        b.push_str("# HELP slopensearch_index_segments Number of disk segments per index.\n");
        b.push_str("# TYPE slopensearch_index_segments gauge\n");
        for (name, _, segs, _) in &per_index {
            let _ = writeln!(
                b,
                "slopensearch_index_segments{{index=\"{}\"}} {}",
                prom_escape(name),
                segs
            );
        }
        b.push_str("# HELP slopensearch_index_store_bytes On-disk segment store size in bytes per index.\n");
        b.push_str("# TYPE slopensearch_index_store_bytes gauge\n");
        for (name, _, _, bytes) in &per_index {
            let _ = writeln!(
                b,
                "slopensearch_index_store_bytes{{index=\"{}\"}} {}",
                prom_escape(name),
                bytes
            );
        }
    }

    b.push_str("# HELP slopensearch_memory_used_bytes Estimated process memory usage in bytes.\n");
    b.push_str("# TYPE slopensearch_memory_used_bytes gauge\n");
    let _ = writeln!(b, "slopensearch_memory_used_bytes {}", used_bytes);

    b.push_str("# HELP slopensearch_memory_limit_bytes Parent circuit breaker memory limit in bytes.\n");
    b.push_str("# TYPE slopensearch_memory_limit_bytes gauge\n");
    let _ = writeln!(b, "slopensearch_memory_limit_bytes {}", limit_bytes);

    b.push_str("# HELP slopensearch_memory_breaker_tripped_total Total number of parent circuit breaker trips.\n");
    b.push_str("# TYPE slopensearch_memory_breaker_tripped_total counter\n");
    let _ = writeln!(b, "slopensearch_memory_breaker_tripped_total {}", tripped);

    b.push_str("# HELP slopensearch_http_requests_total Total HTTP requests handled.\n");
    b.push_str("# TYPE slopensearch_http_requests_total counter\n");
    let _ = writeln!(
        b,
        "slopensearch_http_requests_total {}",
        HTTP_REQUESTS_TOTAL.load(Ordering::Relaxed)
    );

    b.push_str("# HELP slopensearch_search_requests_total Total search requests handled.\n");
    b.push_str("# TYPE slopensearch_search_requests_total counter\n");
    let _ = writeln!(
        b,
        "slopensearch_search_requests_total {}",
        SEARCH_REQUESTS_TOTAL.load(Ordering::Relaxed)
    );

    b.push_str("# HELP slopensearch_index_requests_total Total document write/bulk requests handled.\n");
    b.push_str("# TYPE slopensearch_index_requests_total counter\n");
    let _ = writeln!(
        b,
        "slopensearch_index_requests_total {}",
        INDEX_REQUESTS_TOTAL.load(Ordering::Relaxed)
    );

    b.push_str("# HELP slopensearch_snapshot_repositories_total Number of registered snapshot repositories.\n");
    b.push_str("# TYPE slopensearch_snapshot_repositories_total gauge\n");
    let _ = writeln!(
        b,
        "slopensearch_snapshot_repositories_total {}",
        store.snapshot_repos.len()
    );

    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        b,
    )
        .into_response()
}
