package httpapi

import (
	"fmt"
	"net/http"
	"sort"
	"strconv"
	"strings"
	"time"

	"slopensearch/internal/apierr"
	"slopensearch/internal/jsonv"
	"slopensearch/internal/model"
	"slopensearch/internal/search"
	"slopensearch/internal/wildcard"
)

func (s *Server) handleIsm(w http.ResponseWriter, r *http.Request, segs []string) {
	// segs[0] == "_ism"
	if len(segs) < 2 {
		writeError(w, apierr.BadRequest("missing ISM action"))
		return
	}
	action := segs[1]
	switch action {
	case "policies":
		if len(segs) == 2 {
			if r.Method != http.MethodGet {
				methodNotAllowed(w, r, "GET")
				return
			}
			s.listIsmPolicies(w)
			return
		}
		id := segs[2]
		switch r.Method {
		case http.MethodGet:
			s.getIsmPolicy(w, id)
		case http.MethodPut:
			s.putIsmPolicy(w, r, id)
		case http.MethodDelete:
			s.deleteIsmPolicy(w, id)
		default:
			methodNotAllowed(w, r, "GET", "PUT", "DELETE")
		}
	case "add":
		if r.Method != http.MethodPost {
			methodNotAllowed(w, r, "POST")
			return
		}
		target := ""
		if len(segs) >= 3 {
			target = segs[2]
		}
		s.ismAddPolicy(w, r, target)
	case "remove":
		if r.Method != http.MethodPost {
			methodNotAllowed(w, r, "POST")
			return
		}
		target := ""
		if len(segs) >= 3 {
			target = segs[2]
		}
		s.ismRemovePolicy(w, target)
	case "change_policy":
		if r.Method != http.MethodPost {
			methodNotAllowed(w, r, "POST")
			return
		}
		target := ""
		if len(segs) >= 3 {
			target = segs[2]
		}
		s.ismChangePolicy(w, r, target)
	case "explain":
		if r.Method != http.MethodGet {
			methodNotAllowed(w, r, "GET")
			return
		}
		target := "*"
		if len(segs) >= 3 {
			target = segs[2]
		}
		s.ismExplain(w, target)
	case "execute":
		if r.Method != http.MethodPost {
			methodNotAllowed(w, r, "POST")
			return
		}
		s.ismExecute(w)
	default:
		writeError(w, apierr.BadRequest("unsupported ISM endpoint ["+action+"]"))
	}
}

func validateIsmPolicy(body map[string]any) (map[string]any, *apierr.Error) {
	pol, ok := body["policy"].(map[string]any)
	if !ok || pol == nil {
		return nil, apierr.BadRequest("policy object is required")
	}
	defState, _ := pol["default_state"].(string)
	if strings.TrimSpace(defState) == "" {
		return nil, apierr.BadRequest("policy.default_state is required")
	}
	rawStates, ok := pol["states"].([]any)
	if !ok || len(rawStates) == 0 {
		return nil, apierr.BadRequest("policy.states must be a non-empty array")
	}
	seen := map[string]bool{}
	for _, rs := range rawStates {
		st, ok := rs.(map[string]any)
		if !ok {
			return nil, apierr.BadRequest("each ISM state must be an object")
		}
		name, _ := st["name"].(string)
		if strings.TrimSpace(name) == "" {
			return nil, apierr.BadRequest("each ISM state must have a name")
		}
		if seen[name] {
			return nil, apierr.BadRequest("duplicate ISM state name [" + name + "]")
		}
		seen[name] = true
	}
	if !seen[defState] {
		return nil, apierr.BadRequest("default_state [" + defState + "] not found in states")
	}
	return pol, nil
}

func (s *Server) putIsmPolicy(w http.ResponseWriter, r *http.Request, id string) {
	body, apiErr := readJSON(r)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	pol, verr := validateIsmPolicy(body)
	if verr != nil {
		writeError(w, verr)
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	existing, exists := s.IsmPolicies[id]
	version := int64(1)
	seqNo := int64(0)
	if exists {
		if v, ok := existing["_version"].(int64); ok {
			version = v + 1
		}
		if sn, ok := existing["_seq_no"].(int64); ok {
			seqNo = sn + 1
		}
	}
	storedPol := deepCopyMap(pol)
	storedPol["policy_id"] = id
	storedPol["last_updated_time"] = time.Now().UnixMilli()
	rec := map[string]any{
		"_id":           id,
		"_version":      version,
		"_seq_no":       seqNo,
		"_primary_term": int64(1),
		"policy":        storedPol,
	}
	s.IsmPolicies[id] = rec
	s.StateVersion++
	status := 201
	if exists {
		status = 200
	}
	writeJSON(w, status, rec)
}

func (s *Server) getIsmPolicy(w http.ResponseWriter, id string) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	rec, ok := s.IsmPolicies[id]
	if !ok {
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: "Policy [" + id + "] not found",
		})
		return
	}
	writeJSON(w, 200, rec)
}

func (s *Server) listIsmPolicies(w http.ResponseWriter) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	keys := make([]string, 0, len(s.IsmPolicies))
	for k := range s.IsmPolicies {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	out := make([]any, 0, len(keys))
	for _, k := range keys {
		out = append(out, s.IsmPolicies[k])
	}
	writeJSON(w, 200, map[string]any{
		"policies":       out,
		"total_policies": len(out),
	})
}

func (s *Server) deleteIsmPolicy(w http.ResponseWriter, id string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if _, ok := s.IsmPolicies[id]; !ok {
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: "Policy [" + id + "] not found",
		})
		return
	}
	delete(s.IsmPolicies, id)
	s.StateVersion++
	writeJSON(w, 200, map[string]any{"_id": id, "result": "deleted"})
}

func (s *Server) ismAutoAttachLocked(idx *model.Index) {
	if _, already := s.IsmManaged[idx.Name]; already {
		return
	}
	bestID := ""
	bestPri := -1
	bestState := ""
	for pid, rec := range s.IsmPolicies {
		pol, _ := rec["policy"].(map[string]any)
		tmpls, _ := pol["ism_template"].([]any)
		for _, rt := range tmpls {
			tm, _ := rt.(map[string]any)
			pri := jsonv.Int(tm, "priority", 0)
			pats, _ := tm["index_patterns"].([]any)
			for _, rp := range pats {
				pat, _ := rp.(string)
				if wildcard.Match(pat, idx.Name) && pri > bestPri {
					bestPri = pri
					bestID = pid
					bestState, _ = pol["default_state"].(string)
				}
			}
		}
	}
	if bestID != "" {
		s.IsmManaged[idx.Name] = map[string]any{
			"policy_id":    bestID,
			"state":        bestState,
			"enabled":      true,
			"start_time":   time.Now().UnixMilli(),
			"action_index": 0,
		}
	}
}

func (s *Server) ismAddPolicy(w http.ResponseWriter, r *http.Request, target string) {
	body, apiErr := readJSON(r)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	policyID, _ := body["policy_id"].(string)
	if strings.TrimSpace(policyID) == "" {
		writeError(w, apierr.BadRequest("policy_id is required"))
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	rec, ok := s.IsmPolicies[policyID]
	if !ok {
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: "Policy [" + policyID + "] not found",
		})
		return
	}
	pol, _ := rec["policy"].(map[string]any)
	defState, _ := pol["default_state"].(string)
	allowNo := true
	indices, err := s.resolveSpec(target, specOpts{
		expand:         map[string]bool{"open": true, "closed": true},
		allowNoIndices: &allowNo,
	})
	if err != nil {
		writeError(w, err)
		return
	}
	updated := 0
	var failed []any
	for _, idx := range indices {
		if _, exists := s.IsmManaged[idx.Name]; exists {
			failed = append(failed, map[string]any{
				"index_name": idx.Name,
				"index_uuid": idx.UUID,
				"reason":     "This index already has a policy, use the update policy API to update index policies",
			})
			continue
		}
		s.IsmManaged[idx.Name] = map[string]any{
			"policy_id":    policyID,
			"state":        defState,
			"enabled":      true,
			"start_time":   time.Now().UnixMilli(),
			"action_index": 0,
		}
		updated++
	}
	if failed == nil {
		failed = []any{}
	}
	writeJSON(w, 200, map[string]any{
		"updated_indices": updated,
		"failures":        len(failed) > 0,
		"failed_indices":  failed,
	})
}

func (s *Server) ismRemovePolicy(w http.ResponseWriter, target string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	allowNo := true
	indices, err := s.resolveSpec(target, specOpts{
		expand:         map[string]bool{"open": true, "closed": true},
		allowNoIndices: &allowNo,
	})
	if err != nil {
		writeError(w, err)
		return
	}
	updated := 0
	for _, idx := range indices {
		if _, exists := s.IsmManaged[idx.Name]; exists {
			delete(s.IsmManaged, idx.Name)
			updated++
		}
	}
	writeJSON(w, 200, map[string]any{
		"updated_indices": updated,
		"failures":        false,
		"failed_indices":  []any{},
	})
}

func (s *Server) ismChangePolicy(w http.ResponseWriter, r *http.Request, target string) {
	body, apiErr := readJSON(r)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	policyID, _ := body["policy_id"].(string)
	if strings.TrimSpace(policyID) == "" {
		writeError(w, apierr.BadRequest("policy_id is required"))
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	rec, ok := s.IsmPolicies[policyID]
	if !ok {
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: "Policy [" + policyID + "] not found",
		})
		return
	}
	pol, _ := rec["policy"].(map[string]any)
	stateName, _ := body["state"].(string)
	if stateName == "" {
		stateName, _ = pol["default_state"].(string)
	}
	allowNo := true
	indices, err := s.resolveSpec(target, specOpts{
		expand:         map[string]bool{"open": true, "closed": true},
		allowNoIndices: &allowNo,
	})
	if err != nil {
		writeError(w, err)
		return
	}
	updated := 0
	for _, idx := range indices {
		s.IsmManaged[idx.Name] = map[string]any{
			"policy_id":    policyID,
			"state":        stateName,
			"enabled":      true,
			"start_time":   time.Now().UnixMilli(),
			"action_index": 0,
		}
		updated++
	}
	writeJSON(w, 200, map[string]any{
		"updated_indices": updated,
		"failures":        false,
		"failed_indices":  []any{},
	})
}

func (s *Server) ismExplain(w http.ResponseWriter, target string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	allowNo := true
	indices, err := s.resolveSpec(target, specOpts{
		expand:         map[string]bool{"open": true, "closed": true},
		allowNoIndices: &allowNo,
	})
	if err != nil {
		writeError(w, err)
		return
	}
	out := map[string]any{
		"total_managed_indices": 0,
	}
	managedCount := 0
	for _, idx := range indices {
		s.ismAutoAttachLocked(idx)
		m, managed := s.IsmManaged[idx.Name]
		if !managed {
			out[idx.Name] = map[string]any{
				"index.plugins.index_state_management.policy_id": nil,
				"index":      idx.Name,
				"index_uuid": idx.UUID,
				"policy_id":  nil,
				"enabled":    false,
			}
			continue
		}
		managedCount++
		pid, _ := m["policy_id"].(string)
		st, _ := m["state"].(string)
		out[idx.Name] = map[string]any{
			"index.plugins.index_state_management.policy_id": pid,
			"index":      idx.Name,
			"index_uuid": idx.UUID,
			"policy_id":  pid,
			"state":      map[string]any{"name": st, "start_time": m["start_time"]},
			"enabled":    true,
		}
	}
	out["total_managed_indices"] = managedCount
	writeJSON(w, 200, out)
}

func ismIndexDocCount(idx *model.Index) int64 {
	n := int64(len(idx.Docs))
	if idx.Segments != nil {
		n += int64(idx.Segments.LiveCount())
	}
	return n
}

func ismIndexAgeMillis(idx *model.Index) int64 {
	if raw, ok := idx.Settings["creation_date"]; ok {
		if s, ok := raw.(string); ok {
			if ms, err := strconv.ParseInt(s, 10, 64); err == nil {
				return time.Now().UnixMilli() - ms
			}
		}
	}
	return 0
}

func ismConditionsMet(cond map[string]any, idx *model.Index) bool {
	if len(cond) == 0 {
		return true
	}
	if rawDocs, ok := cond["min_doc_count"]; ok && rawDocs != nil {
		if minDocs, ok := jsonv.ToFloat(rawDocs); ok {
			if float64(ismIndexDocCount(idx)) < minDocs {
				return false
			}
		}
	}
	if rawAge, ok := cond["min_index_age"].(string); ok && rawAge != "" {
		if ms, msg := search.ParseTimeValueMillis(rawAge, "min_index_age"); msg == "" {
			if ismIndexAgeMillis(idx) < ms {
				return false
			}
		}
	}
	return true
}

// ismExecute runs one ISM evaluation step over all managed indices (and auto-attaches templates).
func (s *Server) ismExecute(w http.ResponseWriter) {
	s.mu.Lock()
	defer s.mu.Unlock()

	for _, idx := range s.Indices {
		s.ismAutoAttachLocked(idx)
	}
	names := make([]string, 0, len(s.IsmManaged))
	for n := range s.IsmManaged {
		names = append(names, n)
	}
	sort.Strings(names)

	executed := 0
	var actionsRun []string
	for _, name := range names {
		idx, ok := s.Indices[name]
		if !ok {
			delete(s.IsmManaged, name)
			continue
		}
		m := s.IsmManaged[name]
		pid, _ := m["policy_id"].(string)
		rec, ok := s.IsmPolicies[pid]
		if !ok {
			continue
		}
		pol, _ := rec["policy"].(map[string]any)
		curStateName, _ := m["state"].(string)
		var curState map[string]any
		if states, ok := pol["states"].([]any); ok {
			for _, rs := range states {
				st, _ := rs.(map[string]any)
				if n, _ := st["name"].(string); n == curStateName {
					curState = st
					break
				}
			}
		}
		if curState == nil {
			continue
		}
		executed++
		deleted := false
		if acts, ok := curState["actions"].([]any); ok {
			for _, ra := range acts {
				am, _ := ra.(map[string]any)
				for actName, rawCfg := range am {
					cfg, _ := rawCfg.(map[string]any)
					switch actName {
					case "read_only":
						idx.Settings["blocks.write"] = "true"
						actionsRun = append(actionsRun, fmt.Sprintf("%s:read_only", name))
					case "read_write":
						idx.Settings["blocks.write"] = "false"
						actionsRun = append(actionsRun, fmt.Sprintf("%s:read_write", name))
					case "close":
						idx.Closed = true
						actionsRun = append(actionsRun, fmt.Sprintf("%s:close", name))
					case "open":
						idx.Closed = false
						actionsRun = append(actionsRun, fmt.Sprintf("%s:open", name))
					case "delete":
						s.removeIndexLocked(name)
						delete(s.IsmManaged, name)
						deleted = true
						actionsRun = append(actionsRun, fmt.Sprintf("%s:delete", name))
					case "rollover":
						if ismConditionsMet(cfg, idx) {
							actionsRun = append(actionsRun, fmt.Sprintf("%s:rollover", name))
						}
					}
				}
				if deleted {
					break
				}
			}
		}
		if deleted {
			continue
		}
		if trans, ok := curState["transitions"].([]any); ok {
			for _, rt := range trans {
				tm, _ := rt.(map[string]any)
				nextState, _ := tm["state_name"].(string)
				cond, _ := tm["conditions"].(map[string]any)
				if nextState != "" && ismConditionsMet(cond, idx) {
					m["state"] = nextState
					m["start_time"] = time.Now().UnixMilli()
					actionsRun = append(actionsRun, fmt.Sprintf("%s:transition->%s", name, nextState))
					break
				}
			}
		}
	}
	if actionsRun == nil {
		actionsRun = []string{}
	}
	writeJSON(w, 200, map[string]any{
		"executed_indices": executed,
		"actions":          actionsRun,
	})
}
