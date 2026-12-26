package httpapi

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net/http"
	"sort"
	"strings"
	"time"

	"slopensearch/internal/apierr"
	"slopensearch/internal/jsonv"
)

type ccrTask struct {
	FollowerIndex      string
	LeaderAlias        string
	LeaderIndex        string
	Status             string // "SYNCING" or "PAUSED"
	Reason             string
	LeaderCheckpoint   int64
	FollowerCheckpoint int64
	DocsSynced         int64
	LastSyncedAt       int64
	KnownIDs           map[string]bool
}

func (s *Server) handleCCR(w http.ResponseWriter, r *http.Request, segs []string) {
	// segs[0] == "_replication"
	if len(segs) < 2 {
		writeError(w, apierr.BadRequest("missing replication action"))
		return
	}
	if len(segs) == 2 && (segs[1] == "follower_stats" || segs[1] == "leader_stats") {
		if r.Method != http.MethodGet {
			methodNotAllowed(w, r, "GET")
			return
		}
		s.ccrStats(w)
		return
	}
	if len(segs) < 3 {
		writeError(w, apierr.BadRequest("expected /_plugins/_replication/{follower}/{action}"))
		return
	}
	follower := segs[1]
	action := segs[2]
	switch action {
	case "_start":
		if r.Method != http.MethodPut {
			methodNotAllowed(w, r, "PUT")
			return
		}
		s.ccrStart(w, r, follower)
	case "_sync":
		if r.Method != http.MethodPost {
			methodNotAllowed(w, r, "POST")
			return
		}
		s.ccrSyncEndpoint(w, follower)
	case "_status":
		if r.Method != http.MethodGet {
			methodNotAllowed(w, r, "GET")
			return
		}
		s.ccrStatus(w, follower)
	case "_pause":
		if r.Method != http.MethodPost {
			methodNotAllowed(w, r, "POST")
			return
		}
		s.ccrPause(w, follower)
	case "_resume":
		if r.Method != http.MethodPost {
			methodNotAllowed(w, r, "POST")
			return
		}
		s.ccrResume(w, follower)
	case "_stop":
		if r.Method != http.MethodPost {
			methodNotAllowed(w, r, "POST")
			return
		}
		s.ccrStop(w, follower)
	default:
		writeError(w, apierr.BadRequest(fmt.Sprintf("unsupported replication action [%s]", action)))
	}
}

func (s *Server) resolveCCRRemote(alias string) (string, *apierr.Error) {
	s.mu.RLock()
	remotes := s.remoteClustersLocked()
	cfg := remotes[alias]
	s.mu.RUnlock()
	if cfg == nil {
		return "", &apierr.Error{
			Type:   "no_such_remote_cluster_exception",
			Status: 404,
			Reason: fmt.Sprintf("no such remote cluster: [%s]", alias),
		}
	}
	if httpAddr, _, ok := s.resolveRemoteHTTP(cfg); ok && httpAddr != "" {
		return httpAddr, nil
	}
	// Fallback: treat seed/proxy_address directly as an HTTP host:port (e.g. single-node remote).
	if cfg.Mode == "proxy" && cfg.ProxyAddress != "" {
		return cfg.ProxyAddress, nil
	}
	if len(cfg.Seeds) > 0 {
		return cfg.Seeds[0], nil
	}
	return "", &apierr.Error{
		Type:   "connect_transport_exception",
		Status: 500,
		Reason: fmt.Sprintf("unable to resolve remote cluster [%s]", alias),
	}
}

func (s *Server) ccrStart(w http.ResponseWriter, r *http.Request, follower string) {
	body, apiErr := readJSON(r)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	leaderAlias, _ := body["leader_alias"].(string)
	leaderIndex, _ := body["leader_index"].(string)
	if strings.TrimSpace(leaderAlias) == "" || strings.TrimSpace(leaderIndex) == "" {
		writeError(w, apierr.BadRequest("leader_alias and leader_index are required"))
		return
	}
	httpAddr, err := s.resolveCCRRemote(leaderAlias)
	if err != nil {
		writeError(w, err)
		return
	}
	// Verify leader index exists and fetch its mappings/settings.
	code, meta, reqErr := ccsHTTPRequest(http.MethodGet, httpAddr, "/"+leaderIndex, "", nil)
	if reqErr != nil {
		writeError(w, &apierr.Error{
			Type:   "connect_transport_exception",
			Status: 500,
			Reason: fmt.Sprintf("failed to connect to remote [%s]: %v", leaderAlias, reqErr),
		})
		return
	}
	if code == 404 {
		writeError(w, &apierr.Error{
			Type:   "index_not_found_exception",
			Status: 404,
			Reason: fmt.Sprintf("no such leader index [%s:%s]", leaderAlias, leaderIndex),
		})
		return
	}
	if code >= 400 {
		writeError(w, &apierr.Error{
			Type:   "replication_exception",
			Status: code,
			Reason: fmt.Sprintf("leader returned HTTP %d for index [%s]", code, leaderIndex),
		})
		return
	}

	// Create follower index locally if it doesn't exist yet, copying mappings.
	s.mu.RLock()
	_, exists := s.Indices[follower]
	s.mu.RUnlock()
	if !exists {
		createBody := map[string]any{}
		if idxMeta, ok := meta[leaderIndex].(map[string]any); ok {
			if m, ok := idxMeta["mappings"].(map[string]any); ok && len(m) > 0 {
				createBody["mappings"] = m
			}
			if rawSet, ok := idxMeta["settings"].(map[string]any); ok {
				if idxSet, ok := rawSet["index"].(map[string]any); ok {
					userSet := map[string]any{}
					if ns, ok := idxSet["number_of_shards"]; ok {
						userSet["number_of_shards"] = ns
					}
					if nr, ok := idxSet["number_of_replicas"]; ok {
						userSet["number_of_replicas"] = nr
					}
					if len(userSet) > 0 {
						createBody["settings"] = userSet
					}
				}
			}
		}
		rawCreate, _ := json.Marshal(createBody)
		cCode, cOut := s.execLocalHTTP(http.MethodPut, "/"+follower, "", rawCreate)
		if cCode >= 400 {
			writeJSON(w, cCode, cOut)
			return
		}
	}

	// Mark follower read-only and register replication task.
	s.mu.Lock()
	if idx := s.Indices[follower]; idx != nil {
		idx.Settings["blocks.write"] = "true"
	}
	if s.ccrTasks == nil {
		s.ccrTasks = map[string]*ccrTask{}
	}
	s.ccrTasks[follower] = &ccrTask{
		FollowerIndex: follower,
		LeaderAlias:   leaderAlias,
		LeaderIndex:   leaderIndex,
		Status:        "SYNCING",
		Reason:        "User initiated",
		KnownIDs:      map[string]bool{},
	}
	s.mu.Unlock()

	if _, _, _, _, syncErr := s.performCCRSync(follower); syncErr != nil {
		writeError(w, syncErr)
		return
	}
	writeJSON(w, 200, map[string]any{"acknowledged": true})
}

func (s *Server) performCCRSync(follower string) (synced int64, deleted int64, leaderCP int64, followerCP int64, apiErr *apierr.Error) {
	s.mu.RLock()
	task := s.ccrTasks[follower]
	if task == nil {
		s.mu.RUnlock()
		return 0, 0, 0, 0, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: fmt.Sprintf("Replication not in progress for index:%s", follower),
		}
	}
	status := task.Status
	leaderAlias := task.LeaderAlias
	leaderIndex := task.LeaderIndex
	prevKnown := make(map[string]bool, len(task.KnownIDs))
	for id := range task.KnownIDs {
		prevKnown[id] = true
	}
	s.mu.RUnlock()

	if status == "PAUSED" {
		return 0, 0, 0, 0, &apierr.Error{
			Type:   "illegal_state_exception",
			Status: 400,
			Reason: fmt.Sprintf("Replication is paused for index [%s]", follower),
		}
	}
	httpAddr, err := s.resolveCCRRemote(leaderAlias)
	if err != nil {
		return 0, 0, 0, 0, err
	}

	// Refresh leader best-effort so recent writes are visible.
	_, _, _ = ccsHTTPRequest(http.MethodPost, httpAddr, "/"+leaderIndex+"/_refresh", "", nil)

	searchReq, _ := json.Marshal(map[string]any{
		"size":                10000,
		"seq_no_primary_term": true,
		"query":               map[string]any{"match_all": map[string]any{}},
	})
	code, resp, reqErr := ccsHTTPRequest(http.MethodPost, httpAddr, "/"+leaderIndex+"/_search", "", searchReq)
	if reqErr != nil {
		return 0, 0, 0, 0, &apierr.Error{
			Type:   "connect_transport_exception",
			Status: 500,
			Reason: fmt.Sprintf("failed to sync from remote [%s]: %v", leaderAlias, reqErr),
		}
	}
	if code >= 400 {
		return 0, 0, 0, 0, &apierr.Error{
			Type:   "replication_exception",
			Status: code,
			Reason: fmt.Sprintf("leader search failed with HTTP %d", code),
		}
	}

	hitsObj, _ := resp["hits"].(map[string]any)
	hitsArr, _ := hitsObj["hits"].([]any)

	var bulkBuf bytes.Buffer
	seenIDs := make(map[string]bool, len(hitsArr))
	var maxSeq int64 = -1
	for _, rawHit := range hitsArr {
		hm, ok := rawHit.(map[string]any)
		if !ok {
			continue
		}
		id, _ := hm["_id"].(string)
		if id == "" {
			continue
		}
		seenIDs[id] = true
		if sn, ok := jsonv.ToFloat(hm["_seq_no"]); ok && int64(sn) > maxSeq {
			maxSeq = int64(sn)
		}
		src, _ := hm["_source"].(map[string]any)
		if src == nil {
			src = map[string]any{}
		}
		metaLine, _ := json.Marshal(map[string]any{"index": map[string]any{"_index": follower, "_id": id}})
		docLine, _ := json.Marshal(src)
		bulkBuf.Write(metaLine)
		bulkBuf.WriteByte('\n')
		bulkBuf.Write(docLine)
		bulkBuf.WriteByte('\n')
		synced++
	}

	// Delete documents that were previously synced but removed on the leader.
	var toDelete []string
	for oldID := range prevKnown {
		if !seenIDs[oldID] {
			toDelete = append(toDelete, oldID)
		}
	}
	sort.Strings(toDelete)
	for _, id := range toDelete {
		metaLine, _ := json.Marshal(map[string]any{"delete": map[string]any{"_index": follower, "_id": id}})
		bulkBuf.Write(metaLine)
		bulkBuf.WriteByte('\n')
		deleted++
	}

	// Temporarily lift blocks.write on follower while applying replicated docs.
	s.mu.Lock()
	if idx := s.Indices[follower]; idx != nil {
		idx.Settings["blocks.write"] = "false"
	}
	s.mu.Unlock()

	if bulkBuf.Len() > 0 {
		s.execLocalHTTP(http.MethodPost, "/_bulk", "refresh=true", bulkBuf.Bytes())
	} else {
		s.execLocalHTTP(http.MethodPost, "/"+follower+"/_refresh", "", nil)
	}

	s.mu.Lock()
	if idx := s.Indices[follower]; idx != nil {
		idx.Settings["blocks.write"] = "true"
	}
	if t := s.ccrTasks[follower]; t != nil {
		if maxSeq >= 0 {
			t.LeaderCheckpoint = maxSeq
			t.FollowerCheckpoint = maxSeq
		}
		t.DocsSynced = synced
		t.LastSyncedAt = time.Now().UnixMilli()
		t.KnownIDs = seenIDs
		leaderCP = t.LeaderCheckpoint
		followerCP = t.FollowerCheckpoint
	}
	s.mu.Unlock()
	return synced, deleted, leaderCP, followerCP, nil
}

func (s *Server) ccrSyncEndpoint(w http.ResponseWriter, follower string) {
	synced, deleted, leaderCP, followerCP, apiErr := s.performCCRSync(follower)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	writeJSON(w, 200, map[string]any{
		"acknowledged":        true,
		"docs_synced":         synced,
		"deleted":             deleted,
		"leader_checkpoint":   leaderCP,
		"follower_checkpoint": followerCP,
	})
}

func (s *Server) ccrStatus(w http.ResponseWriter, follower string) {
	s.mu.RLock()
	task := s.ccrTasks[follower]
	if task == nil {
		s.mu.RUnlock()
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: fmt.Sprintf("Replication not in progress for index:%s", follower),
		})
		return
	}
	out := map[string]any{
		"status":         task.Status,
		"reason":         task.Reason,
		"leader_alias":   task.LeaderAlias,
		"leader_index":   task.LeaderIndex,
		"follower_index": task.FollowerIndex,
		"syncing_details": map[string]any{
			"leader_checkpoint":   task.LeaderCheckpoint,
			"follower_checkpoint": task.FollowerCheckpoint,
			"seq_no":              task.FollowerCheckpoint,
		},
		"docs_synced":    task.DocsSynced,
		"last_synced_at": task.LastSyncedAt,
	}
	s.mu.RUnlock()
	writeJSON(w, 200, out)
}

func (s *Server) ccrPause(w http.ResponseWriter, follower string) {
	s.mu.Lock()
	task := s.ccrTasks[follower]
	if task == nil {
		s.mu.Unlock()
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: fmt.Sprintf("Replication not in progress for index:%s", follower),
		})
		return
	}
	task.Status = "PAUSED"
	task.Reason = "User initiated"
	s.mu.Unlock()
	writeJSON(w, 200, map[string]any{"acknowledged": true})
}

func (s *Server) ccrResume(w http.ResponseWriter, follower string) {
	s.mu.Lock()
	task := s.ccrTasks[follower]
	if task == nil {
		s.mu.Unlock()
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: fmt.Sprintf("Replication not in progress for index:%s", follower),
		})
		return
	}
	task.Status = "SYNCING"
	task.Reason = "User initiated"
	s.mu.Unlock()
	if _, _, _, _, apiErr := s.performCCRSync(follower); apiErr != nil {
		writeError(w, apiErr)
		return
	}
	writeJSON(w, 200, map[string]any{"acknowledged": true})
}

func (s *Server) ccrStop(w http.ResponseWriter, follower string) {
	s.mu.Lock()
	if s.ccrTasks == nil || s.ccrTasks[follower] == nil {
		s.mu.Unlock()
		writeError(w, &apierr.Error{
			Type:   "resource_not_found_exception",
			Status: 404,
			Reason: fmt.Sprintf("Replication not in progress for index:%s", follower),
		})
		return
	}
	delete(s.ccrTasks, follower)
	if idx := s.Indices[follower]; idx != nil {
		idx.Settings["blocks.write"] = "false"
	}
	s.mu.Unlock()
	writeJSON(w, 200, map[string]any{"acknowledged": true})
}

func (s *Server) ccrStats(w http.ResponseWriter) {
	s.mu.RLock()
	active, paused := 0, 0
	var totalDocs int64
	indices := map[string]any{}
	for name, t := range s.ccrTasks {
		if t.Status == "PAUSED" {
			paused++
		} else {
			active++
		}
		totalDocs += t.DocsSynced
		indices[name] = map[string]any{
			"status":              t.Status,
			"leader_alias":        t.LeaderAlias,
			"leader_index":        t.LeaderIndex,
			"docs_synced":         t.DocsSynced,
			"leader_checkpoint":   t.LeaderCheckpoint,
			"follower_checkpoint": t.FollowerCheckpoint,
		}
	}
	s.mu.RUnlock()
	writeJSON(w, 200, map[string]any{
		"num_syncing_indices": active,
		"num_paused_indices":  paused,
		"total_docs_synced":   totalDocs,
		"index_stats":         indices,
	})
}
