package httpapi

import (
	"bytes"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"os"
	"sort"
	"strconv"
	"strings"
	"time"

	"slopensearch/internal/apierr"
	"slopensearch/internal/jsonv"
)

func randomHexID() string {
	var b [10]byte
	_, _ = rand.Read(b[:])
	return hex.EncodeToString(b[:])
}

func isBlockedWebhookIP(ip net.IP, denyPrivate bool) bool {
	if ip == nil {
		return true
	}
	if ip4 := ip.To4(); ip4 != nil {
		// Always block cloud metadata & link-local (169.254.0.0/16) and unspecified 0.0.0.0/8.
		if ip4[0] == 169 && ip4[1] == 254 {
			return true
		}
		if ip4[0] == 0 {
			return true
		}
		if denyPrivate && (ip4.IsPrivate() || ip4.IsLoopback() || ip4.IsLinkLocalUnicast() || ip4.IsLinkLocalMulticast()) {
			return true
		}
		return false
	}
	// Always block IPv6 link-local (fe80::/10), unspecified (::), and AWS IMDSv2 (fd00:ec2::254).
	if ip.IsLinkLocalUnicast() || ip.IsLinkLocalMulticast() || ip.IsUnspecified() {
		return true
	}
	if ip.Equal(net.ParseIP("fd00:ec2::254")) {
		return true
	}
	if denyPrivate && (ip.IsPrivate() || ip.IsLoopback()) {
		return true
	}
	return false
}

func validateWebhookURL(rawURL string) error {
	if strings.ContainsAny(rawURL, "\r\n\x00") {
		return fmt.Errorf("webhook URL contains invalid control characters")
	}
	u, err := url.Parse(rawURL)
	if err != nil {
		return fmt.Errorf("invalid webhook URL: %w", err)
	}
	scheme := strings.ToLower(u.Scheme)
	if scheme != "http" && scheme != "https" {
		return fmt.Errorf("unsupported webhook URL scheme [%s]", u.Scheme)
	}
	host := u.Hostname()
	if host == "" {
		return fmt.Errorf("webhook URL missing host")
	}
	denyPrivate := strings.EqualFold(strings.TrimSpace(os.Getenv("SLOP_WEBHOOK_DENY_PRIVATE")), "true")
	if ip := net.ParseIP(host); ip != nil {
		if isBlockedWebhookIP(ip, denyPrivate) {
			return fmt.Errorf("webhook target IP [%s] is blocked by SSRF policy", ip.String())
		}
		return nil
	}
	ips, err := net.LookupIP(host)
	if err != nil {
		return fmt.Errorf("failed to resolve webhook host [%s]: %w", host, err)
	}
	for _, ip := range ips {
		if isBlockedWebhookIP(ip, denyPrivate) {
			return fmt.Errorf("webhook target IP [%s] is blocked by SSRF policy", ip.String())
		}
	}
	return nil
}

func sendWebhookSafe(rawURL string, payload []byte) error {
	if err := validateWebhookURL(rawURL); err != nil {
		return err
	}
	client := &http.Client{Timeout: 3 * time.Second}
	resp, err := client.Post(rawURL, "application/json", bytes.NewReader(payload))
	if err != nil {
		return err
	}
	_ = resp.Body.Close()
	if resp.StatusCode >= 400 {
		return fmt.Errorf("webhook returned HTTP %d", resp.StatusCode)
	}
	return nil
}

func recInt64(m map[string]any, key string) int64 {
	if v, ok := jsonv.ToFloat(m[key]); ok {
		return int64(v)
	}
	return 0
}

func (s *Server) handleAlerting(w http.ResponseWriter, r *http.Request, segs []string) {
	// segs[0] == "_alerting"
	if len(segs) < 2 || segs[1] != "monitors" {
		writeError(w, apierr.BadRequest("unsupported alerting endpoint"))
		return
	}
	if len(segs) == 2 {
		if r.Method != http.MethodPost {
			methodNotAllowed(w, r, "POST")
			return
		}
		s.alertCreateMonitor(w, r)
		return
	}
	if segs[2] == "_search" {
		if r.Method != http.MethodGet && r.Method != http.MethodPost {
			methodNotAllowed(w, r, "GET", "POST")
			return
		}
		s.alertSearchMonitors(w)
		return
	}
	if segs[2] == "alerts" {
		if r.Method != http.MethodGet {
			methodNotAllowed(w, r, "GET")
			return
		}
		s.alertListAlerts(w, r)
		return
	}
	id := segs[2]
	if len(segs) == 3 {
		switch r.Method {
		case http.MethodGet:
			s.alertGetMonitor(w, id)
		case http.MethodPut:
			s.alertUpdateMonitor(w, r, id)
		case http.MethodDelete:
			s.alertDeleteMonitor(w, id)
		default:
			methodNotAllowed(w, r, "GET", "PUT", "DELETE")
		}
		return
	}
	if len(segs) == 4 && segs[3] == "_execute" {
		if r.Method != http.MethodPost {
			methodNotAllowed(w, r, "POST")
			return
		}
		s.alertExecuteMonitor(w, r, id)
		return
	}
	if len(segs) == 5 && segs[3] == "_acknowledge" && segs[4] == "alerts" {
		if r.Method != http.MethodPost {
			methodNotAllowed(w, r, "POST")
			return
		}
		s.alertAcknowledge(w, r, id)
		return
	}
	writeError(w, apierr.BadRequest("unsupported alerting endpoint"))
}

func (s *Server) alertCreateMonitor(w http.ResponseWriter, r *http.Request) {
	body, apiErr := readJSON(r)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	name, _ := body["name"].(string)
	if strings.TrimSpace(name) == "" {
		writeError(w, apierr.BadRequest("monitor name is required"))
		return
	}
	mon := deepCopyMap(body)
	if _, ok := mon["type"]; !ok {
		mon["type"] = "monitor"
	}
	if _, ok := mon["monitor_type"]; !ok {
		mon["monitor_type"] = "query_level_monitor"
	}
	if _, ok := mon["enabled"]; !ok {
		mon["enabled"] = true
	}
	mon["last_update_time"] = time.Now().UnixMilli()
	id := randomHexID()

	s.mu.Lock()
	if s.AlertMonitors == nil {
		s.AlertMonitors = map[string]map[string]any{}
	}
	s.AlertMonitors[id] = map[string]any{
		"_id":      id,
		"_version": int64(1),
		"monitor":  mon,
	}
	s.StateVersion++
	s.mu.Unlock()

	writeJSON(w, 201, map[string]any{
		"_id":           id,
		"_version":      int64(1),
		"_seq_no":       int64(0),
		"_primary_term": int64(1),
		"monitor":       mon,
	})
}

func (s *Server) alertGetMonitor(w http.ResponseWriter, id string) {
	s.mu.RLock()
	rec := s.AlertMonitors[id]
	var out map[string]any
	if rec != nil {
		ver := recInt64(rec, "_version")
		mon, _ := rec["monitor"].(map[string]any)
		out = map[string]any{
			"_id":           id,
			"_version":      ver,
			"_seq_no":       ver - 1,
			"_primary_term": int64(1),
			"monitor":       deepCopyMap(mon),
		}
	}
	s.mu.RUnlock()
	if out == nil {
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: fmt.Sprintf("Monitor %s is not found", id),
		})
		return
	}
	writeJSON(w, 200, out)
}

func (s *Server) alertUpdateMonitor(w http.ResponseWriter, r *http.Request, id string) {
	body, apiErr := readJSON(r)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	mon := deepCopyMap(body)
	mon["last_update_time"] = time.Now().UnixMilli()
	s.mu.Lock()
	rec := s.AlertMonitors[id]
	if rec == nil {
		s.mu.Unlock()
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: fmt.Sprintf("Monitor %s is not found", id),
		})
		return
	}
	ver := recInt64(rec, "_version") + 1
	rec["_version"] = ver
	rec["monitor"] = mon
	s.StateVersion++
	s.mu.Unlock()

	writeJSON(w, 200, map[string]any{
		"_id":           id,
		"_version":      ver,
		"_seq_no":       ver - 1,
		"_primary_term": int64(1),
		"monitor":       mon,
	})
}

func (s *Server) alertDeleteMonitor(w http.ResponseWriter, id string) {
	s.mu.Lock()
	rec := s.AlertMonitors[id]
	if rec == nil {
		s.mu.Unlock()
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: fmt.Sprintf("Monitor %s is not found", id),
		})
		return
	}
	ver := recInt64(rec, "_version") + 1
	delete(s.AlertMonitors, id)
	s.StateVersion++
	s.mu.Unlock()

	writeJSON(w, 200, map[string]any{
		"_id":           id,
		"_version":      ver,
		"_seq_no":       ver - 1,
		"_primary_term": int64(1),
		"result":        "deleted",
	})
}

func (s *Server) alertSearchMonitors(w http.ResponseWriter) {
	s.mu.RLock()
	ids := make([]string, 0, len(s.AlertMonitors))
	for id := range s.AlertMonitors {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	hits := make([]any, 0, len(ids))
	for _, id := range ids {
		rec := s.AlertMonitors[id]
		ver := recInt64(rec, "_version")
		mon, _ := rec["monitor"].(map[string]any)
		hits = append(hits, map[string]any{
			"_index":        ".opendistro-alerting-config",
			"_id":           id,
			"_version":      ver,
			"_seq_no":       ver - 1,
			"_primary_term": int64(1),
			"_source":       deepCopyMap(mon),
		})
	}
	s.mu.RUnlock()
	writeJSON(w, 200, map[string]any{
		"took":      1,
		"timed_out": false,
		"hits": map[string]any{
			"total": map[string]any{"value": len(hits), "relation": "eq"},
			"hits":  hits,
		},
	})
}

func evalAlertCondition(source string, totalHits float64) bool {
	s := strings.TrimSpace(source)
	if s == "" || s == "true" {
		return true
	}
	if s == "false" {
		return false
	}
	ops := []string{">=", "<=", "==", "!=", ">", "<"}
	for _, op := range ops {
		if idx := strings.Index(s, op); idx >= 0 {
			rhsStr := strings.TrimSpace(s[idx+len(op):])
			rhsStr = strings.TrimSuffix(rhsStr, ";")
			rhs, err := strconv.ParseFloat(strings.TrimSpace(rhsStr), 64)
			if err != nil {
				continue
			}
			switch op {
			case ">":
				return totalHits > rhs
			case ">=":
				return totalHits >= rhs
			case "<":
				return totalHits < rhs
			case "<=":
				return totalHits <= rhs
			case "==":
				return totalHits == rhs
			case "!=":
				return totalHits != rhs
			}
		}
	}
	return totalHits > 0
}

func (s *Server) alertExecuteMonitor(w http.ResponseWriter, r *http.Request, id string) {
	dryrun := strings.EqualFold(r.URL.Query().Get("dryrun"), "true")
	s.mu.RLock()
	rec := s.AlertMonitors[id]
	var mon map[string]any
	if rec != nil {
		if m, ok := rec["monitor"].(map[string]any); ok {
			mon = deepCopyMap(m)
		}
	}
	s.mu.RUnlock()
	if mon == nil {
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: fmt.Sprintf("Monitor %s is not found", id),
		})
		return
	}

	now := time.Now().UnixMilli()
	monName, _ := mon["name"].(string)

	inputResults := []any{}
	var firstTotal float64
	if inputs, ok := mon["inputs"].([]any); ok {
		for i, rawIn := range inputs {
			inMap, _ := rawIn.(map[string]any)
			searchSpec, _ := inMap["search"].(map[string]any)
			if searchSpec == nil {
				continue
			}
			var indices []string
			if rawIdx, ok := searchSpec["indices"].([]any); ok {
				for _, x := range rawIdx {
					if sx, ok := x.(string); ok && sx != "" {
						indices = append(indices, sx)
					}
				}
			}
			path := "/_search"
			if len(indices) > 0 {
				path = "/" + strings.Join(indices, ",") + "/_search"
			}
			qBody := map[string]any{}
			if q, ok := searchSpec["query"].(map[string]any); ok {
				qBody = q
			}
			rawQ, _ := json.Marshal(qBody)
			_, out := s.execLocalHTTP(http.MethodPost, path, "", rawQ)
			if out == nil {
				out = map[string]any{}
			}
			inputResults = append(inputResults, out)
			if i == 0 {
				if hits, ok := out["hits"].(map[string]any); ok {
					if tot, ok := hits["total"].(map[string]any); ok {
						if v, ok := jsonv.ToFloat(tot["value"]); ok {
							firstTotal = v
						}
					}
				}
			}
		}
	}

	triggerResults := map[string]any{}
	if triggers, ok := mon["triggers"].([]any); ok {
		for ti, rawTr := range triggers {
			tr, _ := rawTr.(map[string]any)
			if tr == nil {
				continue
			}
			trID, _ := tr["id"].(string)
			if trID == "" {
				trID = fmt.Sprintf("trigger-%d", ti)
			}
			trName, _ := tr["name"].(string)
			severity, _ := tr["severity"].(string)
			if severity == "" {
				severity = "1"
			}
			condSrc := ""
			if cond, ok := tr["condition"].(map[string]any); ok {
				if scr, ok := cond["script"].(map[string]any); ok {
					condSrc, _ = scr["source"].(string)
				}
			}
			triggered := evalAlertCondition(condSrc, firstTotal)
			actionResults := map[string]any{}
			if triggered && !dryrun {
				alertID := randomHexID()
				s.mu.Lock()
				if s.AlertHistory == nil {
					s.AlertHistory = map[string]map[string]any{}
				}
				s.AlertHistory[alertID] = map[string]any{
					"id":                     alertID,
					"monitor_id":             id,
					"monitor_name":           monName,
					"trigger_id":             trID,
					"trigger_name":           trName,
					"state":                  "ACTIVE",
					"severity":               severity,
					"start_time":             now,
					"last_notification_time": now,
					"acknowledged_time":      nil,
				}
				s.StateVersion++
				s.mu.Unlock()

				if actions, ok := tr["actions"].([]any); ok {
					for ai, rawAct := range actions {
						act, _ := rawAct.(map[string]any)
						if act == nil {
							continue
						}
						actID, _ := act["id"].(string)
						if actID == "" {
							actID = fmt.Sprintf("action-%d", ai)
						}
						actName, _ := act["name"].(string)
						var actErr any
						if wh, ok := act["webhook"].(map[string]any); ok {
							if whURL, ok := wh["url"].(string); ok && whURL != "" {
								payload, _ := json.Marshal(map[string]any{
									"alert_id":     alertID,
									"monitor_id":   id,
									"monitor_name": monName,
									"trigger_name": trName,
									"severity":     severity,
									"total_hits":   firstTotal,
								})
								if err := sendWebhookSafe(whURL, payload); err != nil {
									actErr = err.Error()
								}
							}
						}
						actionResults[actID] = map[string]any{
							"id":        actID,
							"name":      actName,
							"output":    map[string]any{"subject": trName, "message": fmt.Sprintf("Monitor %s triggered", monName)},
							"throttled": false,
							"error":     actErr,
						}
					}
				}
			}
			triggerResults[trID] = map[string]any{
				"name":           trName,
				"triggered":      triggered,
				"error":          nil,
				"action_results": actionResults,
			}
		}
	}

	writeJSON(w, 200, map[string]any{
		"monitor_name":    monName,
		"period_start":    now,
		"period_end":      now,
		"error":           nil,
		"input_results":   map[string]any{"results": inputResults, "error": nil},
		"trigger_results": triggerResults,
	})
}

func (s *Server) alertListAlerts(w http.ResponseWriter, r *http.Request) {
	filterMon := r.URL.Query().Get("monitor_id")
	filterState := strings.ToUpper(r.URL.Query().Get("state"))
	s.mu.RLock()
	ids := make([]string, 0, len(s.AlertHistory))
	for id := range s.AlertHistory {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	alerts := make([]any, 0, len(ids))
	for _, id := range ids {
		a := s.AlertHistory[id]
		if filterMon != "" && a["monitor_id"] != filterMon {
			continue
		}
		if filterState != "" && a["state"] != filterState {
			continue
		}
		alerts = append(alerts, deepCopyMap(a))
	}
	s.mu.RUnlock()
	writeJSON(w, 200, map[string]any{
		"alerts":       alerts,
		"totalAlerts":  len(alerts),
		"total_alerts": len(alerts),
	})
}

func (s *Server) alertAcknowledge(w http.ResponseWriter, r *http.Request, monitorID string) {
	body, apiErr := readJSON(r)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	rawAlerts, _ := body["alerts"].([]any)
	now := time.Now().UnixMilli()
	acked := []any{}
	failed := []any{}
	s.mu.Lock()
	for _, rawID := range rawAlerts {
		aid, _ := rawID.(string)
		a := s.AlertHistory[aid]
		if a == nil || a["monitor_id"] != monitorID {
			failed = append(failed, map[string]any{"id": aid, "reason": "alert not found"})
			continue
		}
		a["state"] = "ACKNOWLEDGED"
		a["acknowledged_time"] = now
		s.StateVersion++
		acked = append(acked, map[string]any{
			"id":                aid,
			"monitor_id":        monitorID,
			"state":             "ACKNOWLEDGED",
			"acknowledged_time": now,
		})
	}
	s.mu.Unlock()
	writeJSON(w, 200, map[string]any{
		"acknowledged": acked,
		"failed":       failed,
	})
}
