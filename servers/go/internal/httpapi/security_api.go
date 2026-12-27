package httpapi

import (
	"crypto/pbkdf2"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"net/http"
	"strconv"
	"strings"
	"sync"

	"slopensearch/internal/apierr"
	"slopensearch/internal/wildcard"
)

const apiPBKDF2Rounds = 600_000

// DynamicUser is an internal user synced from /_plugins/_security/api/internalusers.
type DynamicUser struct {
	Salt         []byte
	Key          []byte
	Rounds       int
	Roles        []string
	BackendRoles []string
	Attributes   map[string]string
}

type dynamicRole struct {
	allAccess      bool
	clusterMonitor bool
	indexPerms     []struct {
		patterns []string
		actions  []string
	}
}

var dynamicRBAC struct {
	mu    sync.RWMutex
	users map[string]DynamicUser
	roles map[string]dynamicRole
}

func hashAPIPassword(pw string) string {
	var salt [16]byte
	_, _ = rand.Read(salt[:])
	key, _ := pbkdf2.Key(sha256.New, pw, salt[:], apiPBKDF2Rounds, 32)
	return fmt.Sprintf("$slop$pbkdf2$%d$%s$%s", apiPBKDF2Rounds, hex.EncodeToString(salt[:]), hex.EncodeToString(key))
}

func parseSlopPBKDF2Hash(h string) (int, []byte, []byte, bool) {
	if !strings.HasPrefix(h, "$slop$pbkdf2$") {
		return 0, nil, nil, false
	}
	parts := strings.Split(strings.TrimPrefix(h, "$slop$pbkdf2$"), "$")
	if len(parts) != 3 {
		return 0, nil, nil, false
	}
	rounds, err := strconv.Atoi(parts[0])
	if err != nil || rounds <= 0 {
		return 0, nil, nil, false
	}
	salt, err1 := hex.DecodeString(parts[1])
	key, err2 := hex.DecodeString(parts[2])
	if err1 != nil || err2 != nil || len(salt) != 16 || len(key) != 32 {
		return 0, nil, nil, false
	}
	return rounds, salt, key, true
}

func sanitizeSecurityRecord(kind string, rec map[string]any) map[string]any {
	cp := deepCopyMap(rec)
	if kind == "internalusers" {
		if _, ok := cp["hash"]; ok {
			cp["hash"] = "$slop$<redacted>"
		}
	}
	return cp
}

func (s *Server) syncDynamicRBACLocked() {
	users := make(map[string]DynamicUser, len(s.SecUsers))
	for name, rec := range s.SecUsers {
		h, _ := rec["hash"].(string)
		rounds, salt, key, ok := parseSlopPBKDF2Hash(h)
		if !ok {
			continue
		}
		var roles, backendRoles []string
		if arr, ok := rec["opendistro_security_roles"].([]any); ok {
			for _, item := range arr {
				if sv, ok := item.(string); ok && sv != "" {
					roles = append(roles, sv)
				}
			}
		}
		if arr, ok := rec["backend_roles"].([]any); ok {
			for _, item := range arr {
				if sv, ok := item.(string); ok && sv != "" {
					backendRoles = append(backendRoles, sv)
				}
			}
		}
		// Apply role mappings.
		for roleName, mrec := range s.SecRoleMappings {
			matched := false
			if ulist, ok := mrec["users"].([]any); ok {
				for _, u := range ulist {
					if sv, ok := u.(string); ok && wildcard.Match(sv, name) {
						matched = true
						break
					}
				}
			}
			if !matched {
				if blist, ok := mrec["backend_roles"].([]any); ok {
					for _, br := range blist {
						bs, _ := br.(string)
						for _, ubr := range backendRoles {
							if bs != "" && wildcard.Match(bs, ubr) {
								matched = true
								break
							}
						}
						if matched {
							break
						}
					}
				}
			}
			if matched {
				roles = append(roles, roleName)
			}
		}
		attrs := map[string]string{}
		if am, ok := rec["attributes"].(map[string]any); ok {
			for k, v := range am {
				if sv, ok := v.(string); ok {
					attrs[k] = sv
				}
			}
		}
		users[name] = DynamicUser{
			Salt:         salt,
			Key:          key,
			Rounds:       rounds,
			Roles:        roles,
			BackendRoles: backendRoles,
			Attributes:   attrs,
		}
	}
	roles := make(map[string]dynamicRole, len(s.SecRoles))
	for rname, rrec := range s.SecRoles {
		var dr dynamicRole
		if cps, ok := rrec["cluster_permissions"].([]any); ok {
			for _, cp := range cps {
				sv, _ := cp.(string)
				if sv == "*" {
					dr.allAccess = true
				}
				if sv == "cluster_composite_ops_ro" || strings.HasPrefix(sv, "cluster:monitor/") {
					dr.clusterMonitor = true
				}
			}
		}
		if ips, ok := rrec["index_permissions"].([]any); ok {
			for _, ip := range ips {
				ipm, _ := ip.(map[string]any)
				if ipm == nil {
					continue
				}
				var pats, acts []string
				if pl, ok := ipm["index_patterns"].([]any); ok {
					for _, p := range pl {
						if sv, ok := p.(string); ok && sv != "" {
							pats = append(pats, sv)
						}
					}
				}
				if al, ok := ipm["allowed_actions"].([]any); ok {
					for _, a := range al {
						if sv, ok := a.(string); ok && sv != "" {
							acts = append(acts, sv)
						}
					}
				}
				if len(pats) > 0 && len(acts) > 0 {
					dr.indexPerms = append(dr.indexPerms, struct {
						patterns []string
						actions  []string
					}{patterns: pats, actions: acts})
				}
			}
		}
		roles[rname] = dr
	}
	dynamicRBAC.mu.Lock()
	dynamicRBAC.users = users
	dynamicRBAC.roles = roles
	dynamicRBAC.mu.Unlock()
}

// LookupDynamicUser returns a dynamically configured internal user if present.
func LookupDynamicUser(name string) (DynamicUser, bool) {
	dynamicRBAC.mu.RLock()
	defer dynamicRBAC.mu.RUnlock()
	u, ok := dynamicRBAC.users[name]
	return u, ok
}

// DynamicRoleAllowed checks whether a dynamically configured role grants action on index.
func DynamicRoleAllowed(roleName, action, index string) bool {
	dynamicRBAC.mu.RLock()
	dr, ok := dynamicRBAC.roles[roleName]
	dynamicRBAC.mu.RUnlock()
	if !ok {
		return false
	}
	if dr.allAccess {
		return true
	}
	if dr.clusterMonitor && strings.HasPrefix(action, "cluster:monitor/") {
		return true
	}
	for _, perm := range dr.indexPerms {
		actMatch := false
		for _, a := range perm.actions {
			if a == "*" || a == action ||
				(a == "read" && strings.HasPrefix(action, "indices:data/read/")) ||
				(a == "write" && strings.HasPrefix(action, "indices:data/write/")) ||
				(a == "crud" && strings.HasPrefix(action, "indices:data/")) ||
				wildcard.Match(a, action) {
				actMatch = true
				break
			}
		}
		if !actMatch {
			continue
		}
		if index == "" {
			return true
		}
		for _, p := range perm.patterns {
			if wildcard.Match(p, index) {
				return true
			}
		}
	}
	return false
}

func (s *Server) handleSecurityPlugin(w http.ResponseWriter, r *http.Request, segs []string) {
	// segs[0] == "_security"
	if len(segs) < 2 {
		writeError(w, apierr.BadRequest("missing security endpoint"))
		return
	}
	switch segs[1] {
	case "health":
		if r.Method != http.MethodGet {
			methodNotAllowed(w, r, "GET")
			return
		}
		writeJSON(w, 200, map[string]any{
			"message": nil,
			"mode":    "strict",
			"status":  "UP",
		})
	case "tenantinfo":
		if r.Method != http.MethodGet {
			methodNotAllowed(w, r, "GET")
			return
		}
		writeJSON(w, 200, map[string]any{})
	case "authinfo":
		if r.Method != http.MethodGet && r.Method != http.MethodPost {
			methodNotAllowed(w, r, "GET", "POST")
			return
		}
		// Fallback when auth middleware is disabled (e.g. OpenSearch Dashboards handshake).
		writeJSON(w, 200, map[string]any{
			"user":                   "User [name=admin, backend_roles=[admin], requestedTenant=null]",
			"user_name":              "admin",
			"user_requested_tenant":  nil,
			"remote_address":         r.RemoteAddr,
			"backend_roles":          []string{"admin"},
			"roles":                  []string{"all_access"},
			"custom_attribute_names": []string{},
			"tenants":                map[string]bool{"admin_tenant": true, "global_tenant": true},
			"principal":              nil,
			"peer_certificates":      "0",
			"sso_logout_url":         nil,
		})
	case "api":
		if len(segs) < 3 {
			writeError(w, apierr.BadRequest("missing security api resource"))
			return
		}
		s.handleSecurityAPI(w, r, segs[2:])
	default:
		writeError(w, apierr.BadRequest(fmt.Sprintf("unsupported security endpoint [%s]", segs[1])))
	}
}

func (s *Server) handleSecurityAPI(w http.ResponseWriter, r *http.Request, segs []string) {
	resource := segs[0]
	switch resource {
	case "account":
		if r.Method != http.MethodGet {
			methodNotAllowed(w, r, "GET")
			return
		}
		writeJSON(w, 200, map[string]any{
			"user_name":               "admin",
			"is_reserved":             false,
			"is_hidden":               false,
			"is_internal_user":        true,
			"user_requested_tenant":   nil,
			"backend_roles":           []string{"admin"},
			"custom_attribute_names":  []string{},
			"tenants":                 map[string]bool{"admin_tenant": true, "global_tenant": true},
			"roles":                   []string{"all_access"},
			"opendistro_security_roles": []string{"all_access"},
		})
	case "roles":
		s.securityCRUD(w, r, segs, "roles")
	case "rolesmapping":
		s.securityCRUD(w, r, segs, "rolesmapping")
	case "internalusers":
		s.securityCRUD(w, r, segs, "internalusers")
	default:
		writeError(w, apierr.BadRequest(fmt.Sprintf("unsupported security api resource [%s]", resource)))
	}
}

func (s *Server) securityMapLocked(kind string) map[string]map[string]any {
	switch kind {
	case "roles":
		if s.SecRoles == nil {
			s.SecRoles = map[string]map[string]any{}
		}
		if _, ok := s.SecRoles["all_access"]; !ok {
			s.SecRoles["all_access"] = map[string]any{
				"reserved":            true,
				"hidden":              false,
				"cluster_permissions": []any{"*"},
				"index_permissions": []any{
					map[string]any{"index_patterns": []any{"*"}, "allowed_actions": []any{"*"}},
				},
				"tenant_permissions": []any{
					map[string]any{"tenant_patterns": []any{"*"}, "allowed_actions": []any{"kibana_all_write"}},
				},
				"static": true,
			}
		}
		return s.SecRoles
	case "rolesmapping":
		if s.SecRoleMappings == nil {
			s.SecRoleMappings = map[string]map[string]any{}
		}
		if _, ok := s.SecRoleMappings["all_access"]; !ok {
			s.SecRoleMappings["all_access"] = map[string]any{
				"reserved":      false,
				"hidden":        false,
				"backend_roles": []any{"admin"},
				"hosts":         []any{},
				"users":         []any{"admin"},
			}
		}
		return s.SecRoleMappings
	default:
		if s.SecUsers == nil {
			s.SecUsers = map[string]map[string]any{}
		}
		return s.SecUsers
	}
}

func (s *Server) securityCRUD(w http.ResponseWriter, r *http.Request, segs []string, kind string) {
	if len(segs) == 1 {
		if r.Method != http.MethodGet {
			methodNotAllowed(w, r, "GET")
			return
		}
		s.mu.Lock()
		m := s.securityMapLocked(kind)
		out := make(map[string]any, len(m))
		for k, v := range m {
			out[k] = sanitizeSecurityRecord(kind, v)
		}
		s.mu.Unlock()
		writeJSON(w, 200, out)
		return
	}
	id := segs[1]
	switch r.Method {
	case http.MethodGet:
		s.mu.Lock()
		m := s.securityMapLocked(kind)
		rec, ok := m[id]
		var cp map[string]any
		if ok {
			cp = sanitizeSecurityRecord(kind, rec)
		}
		s.mu.Unlock()
		if !ok {
			writeError(w, &apierr.Error{
				Type:   "resource_not_found_exception",
				Status: 404,
				Reason: fmt.Sprintf("'%s' not found.", id),
			})
			return
		}
		writeJSON(w, 200, map[string]any{id: cp})
	case http.MethodPut:
		if kind == "roles" && id == "all_access" {
			writeError(w, &apierr.Error{
				Type:   "security_exception",
				Status: 403,
				Reason: "Resource 'all_access' is reserved.",
			})
			return
		}
		body, apiErr := readJSON(r)
		if apiErr != nil {
			writeError(w, apiErr)
			return
		}
		rec := deepCopyMap(body)
		if kind == "internalusers" {
			if pw, ok := rec["password"].(string); ok && pw != "" {
				rec["hash"] = hashAPIPassword(pw)
				delete(rec, "password")
			}
			if _, ok := rec["backend_roles"]; !ok {
				rec["backend_roles"] = []any{}
			}
			if _, ok := rec["opendistro_security_roles"]; !ok {
				rec["opendistro_security_roles"] = []any{}
			}
			if _, ok := rec["attributes"]; !ok {
				rec["attributes"] = map[string]any{}
			}
		}
		rec["reserved"] = false
		rec["hidden"] = false
		s.mu.Lock()
		m := s.securityMapLocked(kind)
		_, existed := m[id]
		m[id] = rec
		s.syncDynamicRBACLocked()
		s.StateVersion++
		s.mu.Unlock()
		status := "CREATED"
		code := 201
		if existed {
			status = "OK"
			code = 200
		}
		writeJSON(w, code, map[string]any{
			"status":  status,
			"message": fmt.Sprintf("'%s' %s.", id, map[bool]string{true: "updated", false: "created"}[existed]),
		})
	case http.MethodDelete:
		if kind == "roles" && id == "all_access" {
			writeError(w, &apierr.Error{
				Type:   "security_exception",
				Status: 403,
				Reason: "Resource 'all_access' is reserved.",
			})
			return
		}
		s.mu.Lock()
		m := s.securityMapLocked(kind)
		_, existed := m[id]
		if existed {
			delete(m, id)
			s.syncDynamicRBACLocked()
			s.StateVersion++
		}
		s.mu.Unlock()
		if !existed {
			writeError(w, &apierr.Error{
				Type:   "resource_not_found_exception",
				Status: 404,
				Reason: fmt.Sprintf("'%s' not found.", id),
			})
			return
		}
		writeJSON(w, 200, map[string]any{
			"status":  "OK",
			"message": fmt.Sprintf("'%s' deleted.", id),
		})
	default:
		methodNotAllowed(w, r, "GET", "PUT", "DELETE")
	}
}
