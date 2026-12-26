package httpapi

import (
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"net/http"

	"slopensearch/internal/apierr"
)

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
		if s.secRoles == nil {
			s.secRoles = map[string]map[string]any{
				"all_access": {
					"reserved":            true,
					"hidden":              false,
					"cluster_permissions": []string{"*"},
					"index_permissions": []any{
						map[string]any{"index_patterns": []string{"*"}, "allowed_actions": []string{"*"}},
					},
					"tenant_permissions": []any{
						map[string]any{"tenant_patterns": []string{"*"}, "allowed_actions": []string{"kibana_all_write"}},
					},
					"static": true,
				},
			}
		}
		return s.secRoles
	case "rolesmapping":
		if s.secRoleMappings == nil {
			s.secRoleMappings = map[string]map[string]any{
				"all_access": {
					"reserved":      false,
					"hidden":        false,
					"backend_roles": []string{"admin"},
					"hosts":         []string{},
					"users":         []string{"admin"},
				},
			}
		}
		return s.secRoleMappings
	default:
		if s.secUsers == nil {
			s.secUsers = map[string]map[string]any{}
		}
		return s.secUsers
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
			out[k] = deepCopyMap(v)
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
			cp = deepCopyMap(rec)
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
		body, apiErr := readJSON(r)
		if apiErr != nil {
			writeError(w, apiErr)
			return
		}
		rec := deepCopyMap(body)
		if kind == "internalusers" {
			if pw, ok := rec["password"].(string); ok && pw != "" {
				var salt [16]byte
				_, _ = rand.Read(salt[:])
				sum := sha256.Sum256(append(salt[:], []byte(pw)...))
				rec["hash"] = "$slop$" + hex.EncodeToString(salt[:]) + "$" + hex.EncodeToString(sum[:])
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
		s.mu.Lock()
		m := s.securityMapLocked(kind)
		_, existed := m[id]
		if existed {
			delete(m, id)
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
