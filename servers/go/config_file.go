package main

import (
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"

	"github.com/goccy/go-yaml"
)

func flattenYAMLValue(prefix string, v any, out map[string]string) {
	switch tv := v.(type) {
	case map[string]any:
		for k, val := range tv {
			next := k
			if prefix != "" {
				next = prefix + "." + k
			}
			flattenYAMLValue(next, val, out)
		}
	case map[any]any:
		for k, val := range tv {
			ks := fmt.Sprint(k)
			next := ks
			if prefix != "" {
				next = prefix + "." + ks
			}
			flattenYAMLValue(next, val, out)
		}
	case []any:
		if prefix == "" {
			return
		}
		items := make([]string, 0, len(tv))
		for _, item := range tv {
			if item == nil {
				continue
			}
			items = append(items, yamlScalarString(item))
		}
		out[prefix] = strings.Join(items, ",")
	case nil:
		// ignore null
	default:
		if prefix != "" {
			out[prefix] = yamlScalarString(tv)
		}
	}
}

func yamlScalarString(v any) string {
	switch tv := v.(type) {
	case string:
		return tv
	case bool:
		return strconv.FormatBool(tv)
	case int:
		return strconv.Itoa(tv)
	case int64:
		return strconv.FormatInt(tv, 10)
	case uint64:
		return strconv.FormatUint(tv, 10)
	case float64:
		return strconv.FormatFloat(tv, 'f', -1, 64)
	default:
		return fmt.Sprint(tv)
	}
}

// parseFlatYAML parses OpenSearch's opensearch.yml using goccy/go-yaml and
// flattens nested maps into dotted keys and lists into comma-separated strings.
func parseFlatYAML(src string) map[string]string {
	out := map[string]string{}
	var root any
	if err := yaml.Unmarshal([]byte(src), &root); err != nil {
		return out
	}
	flattenYAMLValue("", root, out)
	return out
}

func resolveConfigFile(args []string) (path string, explicit bool) {
	for i := 0; i < len(args); i++ {
		a := args[i]
		if strings.HasPrefix(a, "--config=") {
			return strings.TrimSpace(strings.TrimPrefix(a, "--config=")), true
		}
		if a == "--config" && i+1 < len(args) {
			return strings.TrimSpace(args[i+1]), true
		}
	}
	if confDir := strings.TrimSpace(os.Getenv("OPENSEARCH_PATH_CONF")); confDir != "" {
		cand := filepath.Join(confDir, "opensearch.yml")
		if _, err := os.Stat(cand); err == nil {
			return cand, false
		}
	}
	for _, cand := range []string{"opensearch.yml", "slopensearch.yml"} {
		if _, err := os.Stat(cand); err == nil {
			return cand, false
		}
	}
	return "", false
}

func mapOpenSearchSetting(key, val string, attrs map[string]string) (envKey, envVal string, ok bool) {
	switch key {
	case "network.host":
		return "HOST", val, true
	case "http.port":
		return "PORT", val, true
	case "path.data":
		return "SLOP_DATA_DIR", val, true
	case "path.repo":
		return "SLOP_PATH_REPO", val, true
	case "cluster.name":
		return "SLOP_CLUSTER_NAME", val, true
	case "node.name":
		return "SLOP_NODE_NAME", val, true
	case "node.roles":
		return "SLOP_NODE_ROLES", val, true
	case "transport.host":
		return "SLOP_TRANSPORT_HOST", val, true
	case "transport.publish_host":
		return "SLOP_TRANSPORT_PUBLISH_HOST", val, true
	case "transport.port":
		return "SLOP_TRANSPORT_PORT", val, true
	case "slop.transport_token":
		return "SLOP_TRANSPORT_TOKEN", val, true
	case "discovery.seed_hosts":
		return "SLOP_SEED_HOSTS", val, true
	case "cluster.initial_cluster_manager_nodes":
		return "SLOP_INITIAL_CLUSTER_MANAGER_NODES", val, true
	case "http.cors.allow-origin":
		return "SLOP_CORS_ALLOW_ORIGIN", val, true
	case "slop.in_memory":
		return "SLOP_IN_MEMORY", val, true
	case "slop.memory_limit":
		return "SLOP_MEMORY_LIMIT", val, true
	default:
		if strings.HasPrefix(key, "node.attr.") {
			attrName := strings.TrimPrefix(key, "node.attr.")
			if attrName != "" {
				attrs[attrName] = val
			}
		}
		return "", "", false
	}
}

func formatNodeAttrs(attrs map[string]string) string {
	keys := make([]string, 0, len(attrs))
	for k := range attrs {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	parts := make([]string, 0, len(keys))
	for _, k := range keys {
		parts = append(parts, k+"="+attrs[k])
	}
	return strings.Join(parts, ",")
}

// applyConfigFileAndEFlags loads optional opensearch.yml (with lower priority
// than explicit env vars) and then applies -Ekey=value CLI overrides (highest priority).
func applyConfigFileAndEFlags(args []string) error {
	if path, explicit := resolveConfigFile(args); path != "" {
		raw, err := os.ReadFile(path)
		if err != nil {
			if explicit {
				return fmt.Errorf("cannot read config file %q: %w", path, err)
			}
		} else {
			settings := parseFlatYAML(string(raw))
			attrs := map[string]string{}
			for k, v := range settings {
				if envK, envV, ok := mapOpenSearchSetting(k, v, attrs); ok {
					if os.Getenv(envK) == "" && envV != "" {
						_ = os.Setenv(envK, envV)
					}
				}
			}
			if len(attrs) > 0 && os.Getenv("SLOP_NODE_ATTRS") == "" {
				_ = os.Setenv("SLOP_NODE_ATTRS", formatNodeAttrs(attrs))
			}
		}
	}

	// Apply -Ekey=value overrides unconditionally (highest precedence).
	eAttrs := map[string]string{}
	if existing := strings.TrimSpace(os.Getenv("SLOP_NODE_ATTRS")); existing != "" {
		for _, pair := range strings.Split(existing, ",") {
			if k, v, ok := strings.Cut(pair, "="); ok && strings.TrimSpace(k) != "" {
				eAttrs[strings.TrimSpace(k)] = strings.TrimSpace(v)
			}
		}
	}
	hasEAttrs := false
	for _, a := range args {
		if !strings.HasPrefix(a, "-E") {
			continue
		}
		kv := strings.TrimPrefix(a, "-E")
		k, v, ok := strings.Cut(kv, "=")
		if !ok || strings.TrimSpace(k) == "" {
			continue
		}
		k = strings.TrimSpace(k)
		v = strings.TrimSpace(v)
		if strings.HasPrefix(k, "node.attr.") {
			hasEAttrs = true
		}
		if envK, envV, mapped := mapOpenSearchSetting(k, v, eAttrs); mapped {
			_ = os.Setenv(envK, envV)
		}
	}
	if hasEAttrs && len(eAttrs) > 0 {
		_ = os.Setenv("SLOP_NODE_ATTRS", formatNodeAttrs(eAttrs))
	}
	return nil
}
