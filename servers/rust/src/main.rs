//! SlopenSearch (Rust): configuration and wiring. The layers, from the
//! outside in: `http` (REST adapter) -> `search`, `aggs`, `suggest`,
//! `ingest`, `storage` -> `mapping`, `model` -> leaf libraries. See the
//! Layout section of README.md.

mod aggs;
mod analysis;
mod calendar;
mod cluster;
mod config;
mod dates;
mod errors;
mod geohash;
mod http;
mod ingest;
mod javafmt;
mod jregex;
mod jsonv;
mod lucene;
mod mapping;
mod model;
mod murmur3;
mod mustache;
mod painless;
mod profiler;
mod resp;
mod scripting;
mod search;
mod settings;
mod snowball;
mod storage;
mod suggest;
mod uchar;

use std::sync::{Arc, RwLock};

fn main() {
    if let Err(err) = config::apply_from_args_and_file() {
        eprintln!("slopensearch (rust): {err}");
        std::process::exit(1);
    }
    // Requests run on the blocking pool (http::handle); its threads get a large
    // stack once instead of a fresh big-stack thread per scripted request.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(painless::api::DEEP_STACK_SIZE)
        .build()
        .expect("tokio runtime");
    runtime.block_on(run());
}

fn parse_host_port() -> (String, String) {
    let mut host = std::env::var("HOST").unwrap_or_default();
    let mut port = std::env::var("PORT").unwrap_or_default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(v) = a.strip_prefix("--host=") {
            host = v.to_string();
        } else if a == "--host" && i + 1 < args.len() {
            i += 1;
            host = args[i].clone();
        } else if let Some(v) = a.strip_prefix("--port=") {
            port = v.to_string();
        } else if a == "--port" && i + 1 < args.len() {
            i += 1;
            port = args[i].clone();
        }
        i += 1;
    }
    if host.is_empty() {
        host = "127.0.0.1".to_string();
    }
    if port.is_empty() {
        port = "9200".to_string();
    }
    (host, port)
}

async fn run() {
    if let Err(err) = http::memory_breaker::configure() {
        eprintln!("slopensearch (rust): {err}");
        std::process::exit(1);
    }
    let tls = match http::tls::load_from_env() {
        Ok(tls) => tls,
        Err(err) => {
            eprintln!("slopensearch (rust): {err}");
            std::process::exit(1);
        }
    };
    let security = match http::security::Security::load_from_env(tls.is_some()) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("slopensearch (rust): {err}");
            std::process::exit(1);
        }
    };
    let (host, port) = parse_host_port();
    let addr = format!("{}:{}", host, port);
    let cluster_cfg = cluster::Config::from_env(&addr);
    if security.is_some() && !cluster_cfg.transport_addr.is_empty() && cluster_cfg.transport_token.is_empty() {
        eprintln!("slopensearch (rust): SLOP_TRANSPORT_TOKEN is required when transport.port is enabled with authentication");
        std::process::exit(1);
    }
    let opened = storage::open();
    http::security::sync_dynamic_rbac(&opened);
    let store: http::Shared = Arc::new(RwLock::new(opened));
    let cluster_mgr = cluster::init(cluster_cfg);
    if let Err(err) = cluster_mgr.start(store.clone()).await {
        eprintln!("slopensearch (rust): {err}");
        std::process::exit(1);
    }
    // Index every recovered document in the background (several indices and
    // fields at once) under a shared lock: the server answers meanwhile, a
    // search that needs an index still being built waits for it.
    {
        let store = store.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let guard = store.read().unwrap_or_else(|e| e.into_inner());
            let _ = tx.send(());
            search::index::index_all(&guard);
        });
        let _ = rx.recv();
    }
    let listener = match http::listen(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("slopensearch (rust): cannot listen on {}: {}", addr, e);
            std::process::exit(1);
        }
    };
    println!("slopensearch (rust) listening on {}", addr);
    if let Err(e) = http::serve(listener, store, tls, security).await {
        eprintln!("slopensearch (rust): {}", e);
        let _ = storage::flush();
        std::process::exit(1);
    }
    if storage::flush().is_err() {
        std::process::exit(1);
    }
}
