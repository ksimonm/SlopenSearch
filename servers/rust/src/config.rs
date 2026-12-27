//! Optional `opensearch.yml` / `slopensearch.yml` loader (`--config`,
//! `OPENSEARCH_PATH_CONF`, or CWD auto-detect) and `-Ekey=value` CLI overrides.

use std::collections::BTreeMap;
use std::path::PathBuf;

use yaml_rust2::{Yaml, YamlLoader};

fn yaml_scalar_to_string(v: &Yaml) -> Option<String> {
    match v {
        Yaml::String(s) => Some(s.clone()),
        Yaml::Integer(i) => Some(i.to_string()),
        Yaml::Real(r) => Some(r.clone()),
        Yaml::Boolean(b) => Some(b.to_string()),
        Yaml::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(yaml_scalar_to_string)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            Some(parts.join(","))
        }
        _ => None,
    }
}

fn flatten_yaml(node: &Yaml, prefix: &str, out: &mut BTreeMap<String, String>) {
    match node {
        Yaml::Hash(map) => {
            for (k, v) in map {
                let Some(ks) = yaml_scalar_to_string(k) else {
                    continue;
                };
                let full = if prefix.is_empty() {
                    ks
                } else {
                    format!("{prefix}.{ks}")
                };
                if matches!(v, Yaml::Hash(_)) {
                    flatten_yaml(v, &full, out);
                } else if let Some(val) = yaml_scalar_to_string(v) {
                    out.insert(full, val);
                }
            }
        }
        _ => {}
    }
}

pub fn parse_opensearch_yaml(src: &str) -> Result<BTreeMap<String, String>, String> {
    let docs = YamlLoader::load_from_str(src).map_err(|e| format!("invalid YAML config: {e}"))?;
    let mut out = BTreeMap::new();
    if let Some(doc) = docs.first() {
        flatten_yaml(doc, "", &mut out);
    }
    Ok(out)
}

fn resolve_config_file(args: &[String]) -> Option<(PathBuf, bool)> {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(v) = a.strip_prefix("--config=") {
            return Some((PathBuf::from(v.trim()), true));
        }
        if a == "--config" && i + 1 < args.len() {
            return Some((PathBuf::from(args[i + 1].trim()), true));
        }
        i += 1;
    }
    if let Ok(conf_dir) = std::env::var("OPENSEARCH_PATH_CONF") {
        let conf_dir = conf_dir.trim();
        if !conf_dir.is_empty() {
            let cand = PathBuf::from(conf_dir).join("opensearch.yml");
            if cand.exists() {
                return Some((cand, false));
            }
        }
    }
    for name in ["opensearch.yml", "slopensearch.yml"] {
        let cand = PathBuf::from(name);
        if cand.exists() {
            return Some((cand, false));
        }
    }
    None
}

fn map_opensearch_setting(
    key: &str,
    val: &str,
    attrs: &mut BTreeMap<String, String>,
) -> Option<(&'static str, String)> {
    match key {
        "network.host" => Some(("HOST", val.to_string())),
        "http.port" => Some(("PORT", val.to_string())),
        "path.data" => Some(("SLOP_DATA_DIR", val.to_string())),
        "path.repo" => Some(("SLOP_PATH_REPO", val.to_string())),
        "cluster.name" => Some(("SLOP_CLUSTER_NAME", val.to_string())),
        "node.name" => Some(("SLOP_NODE_NAME", val.to_string())),
        "node.roles" => Some(("SLOP_NODE_ROLES", val.to_string())),
        "transport.host" => Some(("SLOP_TRANSPORT_HOST", val.to_string())),
        "transport.publish_host" => Some(("SLOP_TRANSPORT_PUBLISH_HOST", val.to_string())),
        "transport.port" => Some(("SLOP_TRANSPORT_PORT", val.to_string())),
        "slop.transport_token" => Some(("SLOP_TRANSPORT_TOKEN", val.to_string())),
        "discovery.seed_hosts" => Some(("SLOP_SEED_HOSTS", val.to_string())),
        "cluster.initial_cluster_manager_nodes" => {
            Some(("SLOP_INITIAL_CLUSTER_MANAGER_NODES", val.to_string()))
        }
        "http.cors.allow-origin" => Some(("SLOP_CORS_ALLOW_ORIGIN", val.to_string())),
        "slop.in_memory" => Some(("SLOP_IN_MEMORY", val.to_string())),
        "slop.memory_limit" => Some(("SLOP_MEMORY_LIMIT", val.to_string())),
        other => {
            if let Some(attr) = other.strip_prefix("node.attr.") {
                if !attr.is_empty() {
                    attrs.insert(attr.to_string(), val.to_string());
                }
            }
            None
        }
    }
}

fn format_attrs(attrs: &BTreeMap<String, String>) -> String {
    attrs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Applies optional `opensearch.yml` (lower priority than explicit env vars)
/// and `-Ekey=value` CLI flags (highest priority). Must run in `main()` before
/// spawning worker threads.
pub fn apply_from_args_and_file() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some((path, explicit)) = resolve_config_file(&args) {
        match std::fs::read_to_string(&path) {
            Ok(raw) => {
                let settings = parse_opensearch_yaml(&raw)?;
                let mut attrs = BTreeMap::new();
                for (k, v) in &settings {
                    if let Some((env_k, env_v)) = map_opensearch_setting(k, v, &mut attrs) {
                        let already_set = std::env::var(env_k)
                            .ok()
                            .is_some_and(|s| !s.trim().is_empty());
                        if !already_set && !env_v.is_empty() {
                            std::env::set_var(env_k, env_v);
                        }
                    }
                }
                if !attrs.is_empty()
                    && std::env::var("SLOP_NODE_ATTRS")
                        .ok()
                        .map_or(true, |s| s.trim().is_empty())
                {
                    std::env::set_var("SLOP_NODE_ATTRS", format_attrs(&attrs));
                }
            }
            Err(e) => {
                if explicit {
                    return Err(format!("cannot read config file '{}': {e}", path.display()));
                }
            }
        }
    }

    let mut e_attrs = BTreeMap::new();
    if let Ok(existing) = std::env::var("SLOP_NODE_ATTRS") {
        for pair in existing.split(',') {
            if let Some((k, v)) = pair.split_once('=') {
                let k = k.trim();
                if !k.is_empty() {
                    e_attrs.insert(k.to_string(), v.trim().to_string());
                }
            }
        }
    }
    let mut has_e_attrs = false;
    for a in &args {
        let Some(kv) = a.strip_prefix("-E") else {
            continue;
        };
        let Some((k, v)) = kv.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        if k.is_empty() {
            continue;
        }
        if k.starts_with("node.attr.") {
            has_e_attrs = true;
        }
        if let Some((env_k, env_v)) = map_opensearch_setting(k, v, &mut e_attrs) {
            std::env::set_var(env_k, env_v);
        }
    }
    if has_e_attrs && !e_attrs.is_empty() {
        std::env::set_var("SLOP_NODE_ATTRS", format_attrs(&e_attrs));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flat_and_nested_opensearch_yaml() {
        let yml = r#"
cluster.name: prod-search
node.name: node-1
network:
  host: 0.0.0.0
http:
  port: 9205
path.data: /var/lib/slop
discovery.seed_hosts:
  - 10.0.0.1:9300
  - 10.0.0.2:9300
node.roles: [cluster_manager, data]
node.attr.zone: eu-west-1
"#;
        let m = parse_opensearch_yaml(yml).unwrap();
        assert_eq!(m.get("cluster.name").map(String::as_str), Some("prod-search"));
        assert_eq!(m.get("network.host").map(String::as_str), Some("0.0.0.0"));
        assert_eq!(m.get("http.port").map(String::as_str), Some("9205"));
        assert_eq!(m.get("path.data").map(String::as_str), Some("/var/lib/slop"));
        assert_eq!(
            m.get("discovery.seed_hosts").map(String::as_str),
            Some("10.0.0.1:9300,10.0.0.2:9300")
        );
        assert_eq!(
            m.get("node.roles").map(String::as_str),
            Some("cluster_manager,data")
        );
        assert_eq!(m.get("node.attr.zone").map(String::as_str), Some("eu-west-1"));
    }
}
