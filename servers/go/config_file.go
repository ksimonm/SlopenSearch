package main

import (
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

// parseFlatYAML parses a subset of YAML sufficient for OpenSearch's opensearch.yml:
// flat dotted keys, nested indented maps, inline [a, b] arrays, "- item" lists,
// single/double-quoted values, and "#" comments.
func parseFlatYAML(src string) map[string]string {
	out := map[string]string{}
	type frame struct {
		indent int
		key    string
	}
	var stack []frame
	var listKey string
	var listVals []string

	flushList := func() {
		if listKey != "" {
			out[listKey] = strings.Join(listVals, ",")
			listKey = ""
			listVals = nil
		}
	}

	stripComment := func(s string) string {
		inSingle, inDouble := false, false
		for i := 0; i < len(s); i++ {
			switch s[i] {
			case '\'':
				if !inDouble {
					inSingle = !inSingle
				}
			case '"':
				if !inSingle {
					inDouble = !inDouble
				}
			case '#':
				if !inSingle && !inDouble && (i == 0 || s[i-1] == ' ' || s[i-1] == '\t') {
					return strings.TrimSpace(s[:i])
				}
			}
		}
		return strings.TrimSpace(s)
	}

	unquote := func(s string) string {
		s = strings.TrimSpace(s)
		if len(s) >= 2 && ((s[0] == '"' && s[len(s)-1] == '"') || (s[0] == '\'' && s[len(s)-1] == '\'')) {
			return s[1 : len(s)-1]
		}
		return s
	}

	for _, rawLine := range strings.Split(src, "\n") {
		rawLine = strings.TrimRight(rawLine, "\r")
		trimmed := strings.TrimSpace(rawLine)
		if trimmed == "" || strings.HasPrefix(trimmed, "#") || trimmed == "---" || trimmed == "..." {
			continue
		}
		indent := 0
		for indent < len(rawLine) && (rawLine[indent] == ' ' || rawLine[indent] == '\t') {
			indent++
		}
		line := stripComment(rawLine[indent:])
		if line == "" {
			continue
		}
		if strings.HasPrefix(line, "- ") {
			if listKey != "" {
				listVals = append(listVals, unquote(strings.TrimSpace(line[2:])))
			}
			continue
		}
		flushList()
		colon := strings.IndexByte(line, ':')
		if colon <= 0 {
			continue
		}
		k := unquote(strings.TrimSpace(line[:colon]))
		v := strings.TrimSpace(line[colon+1:])

		for len(stack) > 0 && stack[len(stack)-1].indent >= indent {
			stack = stack[:len(stack)-1]
		}
		fullKey := k
		if len(stack) > 0 {
			parts := make([]string, 0, len(stack)+1)
			for _, f := range stack {
				parts = append(parts, f.key)
			}
			parts = append(parts, k)
			fullKey = strings.Join(parts, ".")
		}

		if v == "" {
			stack = append(stack, frame{indent: indent, key: k})
			listKey = fullKey
			listVals = nil
			continue
		}
		if strings.HasPrefix(v, "[") && strings.HasSuffix(v, "]") {
			inner := strings.TrimSpace(v[1 : len(v)-1])
			var items []string
			if inner != "" {
				for _, part := range strings.Split(inner, ",") {
					if p := unquote(part); p != "" {
						items = append(items, p)
					}
				}
			}
			out[fullKey] = strings.Join(items, ",")
		} else {
			out[fullKey] = unquote(v)
		}
	}
	flushList()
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
	case "cluster.name":
		return "SLOP_CLUSTER_NAME", val, true
	case "node.name":
		return "SLOP_NODE_NAME", val, true
	case "node.roles":
		return "SLOP_NODE_ROLES", val, true
	case "transport.port":
		return "SLOP_TRANSPORT_PORT", val, true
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
