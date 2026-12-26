package httpapi

import (
	"bytes"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http"
	"sort"
	"strconv"
	"strings"
	"time"

	"slopensearch/internal/apierr"
	"slopensearch/internal/jsonv"
)

type alertMonitorRecord struct {
	ID      string
	Version int64
	Monitor map[string]any
}

type alertRecord struct {
	ID                   string
	MonitorID            string
	MonitorName          string
	TriggerID            string
	TriggerName          string
	State                string // "ACTIVE", "ACKNOWLEDGED", "COMPLETED"
	Severity             string
	StartTime            int64
	LastNotificationTime int64
	AcknowledgedTime     *int64
}

func randomHexID() string {
	var b [10]byte
	_, _ = rand.Read(b[:])
	return hex.EncodeToString(b[:])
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
	if s.alertMonitors == nil {
		s.alertMonitors = map[string]*alertMonitorRecord{}
	}
	s.alertMonitors[id] = &alertMonitorRecord{ID: id, Version: 1, Monitor: mon}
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
	rec := s.alertMonitors[id]
	var out map[string]any
	if rec != nil {
		out = map[string]any{
			"_id":           rec.ID,
			"_version":      rec.Version,
			"_seq_no":       rec.Version - 1,
			"_primary_term": int64(1),
			"monitor":       deepCopyMap(rec.Monitor),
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
	rec := s.alertMonitors[id]
	if rec == nil {
		s.mu.Unlock()
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: fmt.Sprintf("Monitor %s is not found", id),
		})
		return
	}
	rec.Version++
	rec.Monitor = mon
	ver := rec.Version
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
	rec := s.alertMonitors[id]
	if rec == nil {
		s.mu.Unlock()
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: fmt.Sprintf("Monitor %s is not found", id),
		})
		return
	}
	ver := rec.Version + 1
	delete(s.alertMonitors, id)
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
	ids := make([]string, 0, len(s.alertMonitors))
	for id := range s.alertMonitors {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	hits := make([]any, 0, len(ids))
	for _, id := range ids {
		rec := s.alertMonitors[id]
		hits = append(hits, map[string]any{
			"_index":        ".opendistro-alerting-config",
			"_id":           rec.ID,
			"_version":      rec.Version,
			"_seq_no":       rec.Version - 1,
			"_primary_term": int64(1),
			"_source":       deepCopyMap(rec.Monitor),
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
	// Support common OpenSearch Alerting condition forms:
	// "ctx.results[0].hits.total.value > 0" (and >=, <, <=, ==, !=).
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
	rec := s.alertMonitors[id]
	var mon map[string]any
	if rec != nil {
		mon = deepCopyMap(rec.Monitor)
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

	// Run monitor search input(s) against local indices.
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
				if s.alertHistory == nil {
					s.alertHistory = map[string]*alertRecord{}
				}
				s.alertHistory[alertID] = &alertRecord{
					ID:                   alertID,
					MonitorID:            id,
					MonitorName:          monName,
					TriggerID:            trID,
					TriggerName:          trName,
					State:                "ACTIVE",
					Severity:             severity,
					StartTime:            now,
					LastNotificationTime: now,
				}
				s.mu.Unlock()

				// Fire optional webhook action(s) best-effort.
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
								client := &http.Client{Timeout: 3 * time.Second}
								resp, err := client.Post(whURL, "application/json", bytes.NewReader(payload))
								if err == nil && resp != nil {
									_ = resp.Body.Close()
								}
							}
						}
						actionResults[actID] = map[string]any{
							"id":        actID,
							"name":      actName,
							"output":    map[string]any{"subject": trName, "message": fmt.Sprintf("Monitor %s triggered", monName)},
							"throttled": false,
							"error":     nil,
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
	ids := make([]string, 0, len(s.alertHistory))
	for id := range s.alertHistory {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	alerts := make([]any, 0, len(ids))
	for _, id := range ids {
		a := s.alertHistory[id]
		if filterMon != "" && a.MonitorID != filterMon {
			continue
		}
		if filterState != "" && a.State != filterState {
			continue
		}
		alerts = append(alerts, map[string]any{
			"id":                     a.ID,
			"monitor_id":             a.MonitorID,
			"monitor_name":           a.MonitorName,
			"trigger_id":             a.TriggerID,
			"trigger_name":           a.TriggerName,
			"state":                  a.State,
			"severity":               a.Severity,
			"start_time":             a.StartTime,
			"last_notification_time": a.LastNotificationTime,
			"acknowledged_time":      a.AcknowledgedTime,
		})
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
		a := s.alertHistory[aid]
		if a == nil || a.MonitorID != monitorID {
			failed = append(failed, map[string]any{"id": aid, "reason": "alert not found"})
			continue
		}
		a.State = "ACKNOWLEDGED"
		t := now
		a.AcknowledgedTime = &t
		acked = append(acked, map[string]any{
			"id":                a.ID,
			"monitor_id":        a.MonitorID,
			"state":             a.State,
			"acknowledged_time": now,
		})
	}
	s.mu.Unlock()
	writeJSON(w, 200, map[string]any{
		"acknowledged": acked,
		"failed":       failed,
	})
}
