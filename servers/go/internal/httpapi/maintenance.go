package httpapi

import (
	"net/http"
	"strconv"
	"strings"

	"slopensearch/internal/apierr"
	"slopensearch/internal/model"
	"slopensearch/internal/search"
)

// ----------------------------------------------------------- refresh/flush

func (s *Server) maintenanceOp(w http.ResponseWriter, r *http.Request, spec, op string) {
	if (op == "forcemerge" || op == "cache") && r.Method != http.MethodPost {
		methodNotAllowed(w, r, "POST")
		return
	}
	q := r.URL.Query()
	switch op {
	case "flush":
		for _, flag := range [...]string{"force", "wait_if_ongoing"} {
			if _, apiErr := paramAsBoolean(q, flag, false); apiErr != nil {
				writeError(w, apiErr)
				return
			}
		}
	case "forcemerge":
		for _, flag := range [...]string{"only_expunge_deletes", "flush"} {
			if _, apiErr := paramAsBoolean(q, flag, false); apiErr != nil {
				writeError(w, apiErr)
				return
			}
		}
		if q.Has("max_num_segments") {
			raw := q.Get("max_num_segments")
			if _, err := strconv.ParseInt(raw, 10, 32); err != nil {
				writeError(w, apierr.BadRequest("Failed to parse int parameter [max_num_segments] with value ["+raw+"]"))
				return
			}
		}
	case "cache":
		for _, flag := range [...]string{"fielddata", "query", "request"} {
			if _, apiErr := paramAsBoolean(q, flag, false); apiErr != nil {
				writeError(w, apiErr)
				return
			}
		}
	}
	flushed := false
	totalShards, succShards := 0, 0
	ok := func() bool {
		s.mu.Lock()
		defer s.mu.Unlock()
		o, optErr := s.parseResolveParams(r, specOpts{})
		if optErr != nil {
			writeError(w, optErr)
			return false
		}
		indices, apiErr2 := s.resolveSpec(spec, o)
		if apiErr2 != nil {
			writeError(w, apiErr2)
			return false
		}
		segRoot := ""
		if s.persist != nil {
			segRoot = s.persist.SegmentsRoot()
		}
		for _, idx := range indices {
			if idx.Closed {
				writeError(w, errIndexClosed(idx))
				return false
			}
			t, su := s.refreshShardCounts(idx)
			totalShards += t
			succShards += su
			switch op {
			case "refresh":
				idx.Refresh()
				if segRoot != "" && !idx.Segments.IsEmpty() && len(idx.Docs) > 0 {
					if did, _ := search.FlushMemtable(idx, segRoot); did {
						flushed = true
					}
				}
			case "flush":
				if segRoot != "" && len(idx.Docs) > 0 && len(idx.Pending) == 0 {
					if did, _ := search.FlushMemtable(idx, segRoot); did {
						flushed = true
					}
				}
			case "forcemerge":
				idx.ForceMerged = true
			}
		}
		if op == "forcemerge" {
			// flush everything on forcemerge
			for _, idx := range indices {
				idx.Refresh()
			}
		}
		s.bumpState()
		return true
	}()
	if !ok {
		return
	}
	if flushed && s.persist != nil {
		_ = s.persist.CompactAfterSegmentFlush()
	}
	writeJSON(w, 200, map[string]any{
		"_shards": map[string]any{"total": totalShards, "successful": succShards, "failed": 0},
	})
}

// ------------------------------------------------------------------ stats

var statsMetricNames = []string{
	"docs", "store", "indexing", "get", "search", "merges", "refresh", "flush",
	"warmer", "query_cache", "fielddata", "completion", "segments", "translog",
	"request_cache", "recovery",
}

func emptyMetric(name string) map[string]any {
	switch name {
	case "docs":
		return map[string]any{"count": 0, "deleted": 0}
	case "store":
		return map[string]any{"size_in_bytes": 0, "reserved_in_bytes": 0}
	case "indexing":
		return map[string]any{"index_total": 0, "index_time_in_millis": 0, "index_current": 0,
			"index_failed": 0, "delete_total": 0, "delete_time_in_millis": 0, "delete_current": 0,
			"noop_update_total": 0, "is_throttled": false, "throttle_time_in_millis": 0,
			"max_last_index_request_timestamp": 0}
	case "get":
		return map[string]any{"total": 0, "getTime": "0s", "time_in_millis": 0, "exists_total": 0, "exists_time_in_millis": 0,
			"missing_total": 0, "missing_time_in_millis": 0, "current": 0}
	case "search":
		return map[string]any{"open_contexts": 0, "query_total": 0, "query_time_in_millis": 0, "query_current": 0,
			"query_failed": 0, "concurrent_query_total": 0, "concurrent_query_time_in_millis": 0,
			"concurrent_query_current": 0, "concurrent_avg_slice_count": 0.0,
			"startree_query_total": 0, "startree_query_time_in_millis": 0, "startree_query_current": 0,
			"startree_query_failed": 0,
			"fetch_total":           0, "fetch_time_in_millis": 0, "fetch_current": 0,
			"scroll_total": 0, "scroll_time_in_millis": 0, "scroll_current": 0,
			"point_in_time_total": 0, "point_in_time_time_in_millis": 0, "point_in_time_current": 0,
			"suggest_total": 0, "suggest_time_in_millis": 0, "suggest_current": 0,
			"search_idle_reactivate_count_total": 0}
	case "merges":
		return map[string]any{"current": 0, "current_docs": 0, "current_size_in_bytes": 0,
			"total": 0, "total_time_in_millis": 0, "total_docs": 0, "total_size_in_bytes": 0,
			"total_stopped_time_in_millis": 0, "total_throttled_time_in_millis": 0, "total_auto_throttle_in_bytes": 41943040,
			"unreferenced_file_cleanups_performed": 0,
			"warmer": map[string]any{"total_invocations_count": 0, "total_time_millis": 0, "total_failure_count": 0,
				"total_bytes_sent": 0, "total_bytes_received": 0, "total_send_time_millis": 0,
				"total_receive_time_millis": 0, "ongoing_count": 0}}
	case "refresh":
		return map[string]any{"total": 0, "total_time_in_millis": 0, "external_total": 0,
			"external_total_time_in_millis": 0, "listeners": 0}
	case "flush":
		return map[string]any{"total": 0, "periodic": 0, "total_time_in_millis": 0}
	case "warmer":
		return map[string]any{"current": 0, "total": 0, "total_time_in_millis": 0}
	case "query_cache":
		return map[string]any{"memory_size_in_bytes": 0, "total_count": 0, "hit_count": 0,
			"miss_count": 0, "cache_size": 0, "cache_count": 0, "evictions": 0}
	case "fielddata":
		return map[string]any{"memory_size_in_bytes": 0, "evictions": 0}
	case "completion":
		return map[string]any{"size_in_bytes": 0}
	case "segments":
		return map[string]any{"count": 0, "memory_in_bytes": 0, "terms_memory_in_bytes": 0,
			"stored_fields_memory_in_bytes": 0, "term_vectors_memory_in_bytes": 0,
			"norms_memory_in_bytes": 0, "points_memory_in_bytes": 0, "doc_values_memory_in_bytes": 0,
			"index_writer_memory_in_bytes": 0, "version_map_memory_in_bytes": 0,
			"fixed_bit_set_memory_in_bytes": 0, "max_unsafe_auto_id_timestamp": -1,
			"remote_store": map[string]any{
				"upload": map[string]any{
					"total_upload_size":              map[string]any{"started_bytes": 0, "succeeded_bytes": 0, "failed_bytes": 0},
					"refresh_size_lag":               map[string]any{"total_bytes": 0, "max_bytes": 0},
					"max_refresh_time_lag_in_millis": 0, "total_time_spent_in_millis": 0,
					"pressure": map[string]any{"total_rejections": 0}},
				"download": map[string]any{
					"total_download_size":        map[string]any{"started_bytes": 0, "succeeded_bytes": 0, "failed_bytes": 0},
					"total_time_spent_in_millis": 0}},
			"segment_replication": map[string]any{"max_bytes_behind": 0, "total_bytes_behind": 0, "max_replication_lag": 0},
			"file_sizes":          map[string]any{}}
	case "translog":
		return map[string]any{"operations": 0, "size_in_bytes": 0, "uncommitted_operations": 0,
			"uncommitted_size_in_bytes": 0, "earliest_last_modified_age": 0,
			"remote_store": map[string]any{"upload": map[string]any{
				"total_uploads":     map[string]any{"started": 0, "failed": 0, "succeeded": 0},
				"total_upload_size": map[string]any{"started_bytes": 0, "failed_bytes": 0, "succeeded_bytes": 0}}}}
	case "request_cache":
		return map[string]any{"memory_size_in_bytes": 0, "evictions": 0, "hit_count": 0,
			"miss_count": 0}
	case "recovery":
		return map[string]any{"current_as_source": 0, "current_as_target": 0, "throttle_time_in_millis": 0}
	}
	return map[string]any{}
}

func (s *Server) indexMetrics(idx *model.Index, requested map[string]bool) map[string]any {
	all := requested == nil
	out := map[string]any{}
	for _, name := range statsMetricNames {
		if !all && !requested[name] {
			continue
		}
		m := emptyMetric(name)
		switch name {
		case "docs":
			m["count"] = len(idx.Docs)
			m["deleted"] = idx.DeleteTotal
		case "store":
			m["size_in_bytes"] = storeBytes(idx)
		case "indexing":
			m["index_total"] = idx.IndexTotal
			m["delete_total"] = idx.DeleteTotal
		case "segments":
			m["count"] = 1
			m["memory_in_bytes"] = 0
		}
		out[name] = m
	}
	return out
}

func (s *Server) handleStatsAPI(w http.ResponseWriter, r *http.Request, spec, metrics string) {
	q := r.URL.Query()
	for _, k := range []string{"include_segment_file_sizes", "include_unloaded_segments", "forbid_closed_indices"} {
		if _, err := paramAsBoolean(q, k, false); err != nil {
			writeError(w, err)
			return
		}
	}
	defer s.lockAllIndicesRead()()
	var requested map[string]bool
	if metrics != "" && strings.TrimSpace(metrics) != "_all" {
		requested = map[string]bool{}
		for _, m := range strings.Split(metrics, ",") {
			if strings.TrimSpace(m) == "_all" {
				writeError(w, &apierr.Error{Type: "illegal_argument_exception", Status: 400,
					Reason: "request [" + r.URL.Path + "] contains _all and individual metrics [" + metrics + "]"})
				return
			}
		}
		for _, m := range strings.Split(metrics, ",") {
			m = strings.TrimSpace(m)
			if m == "" {
				continue
			}
			if m == "merges" {
				writeError(w, &apierr.Error{Type: "illegal_argument_exception", Status: 400,
					Reason: "request [" + r.URL.Path + "] contains unrecognized metric: [merges] -> did you mean [merge]?"})
				return
			}
			targetKey := m
			if m == "merge" {
				targetKey = "merges"
			}
			known := false
			for _, k := range statsMetricNames {
				if k == targetKey {
					known = true
					break
				}
			}
			if !known {
				writeError(w, &apierr.Error{Type: "illegal_argument_exception", Status: 400,
					Reason: "request [" + r.URL.Path + "] contains unrecognized metric: [" + m + "]"})
				return
			}
			requested[targetKey] = true
		}
	}
	level := r.URL.Query().Get("level")
	if level == "" {
		level = "indices"
	}
	switch level {
	case "cluster", "indices", "shards":
	default:
		writeError(w, &apierr.Error{Type: "illegal_argument_exception", Status: 400,
			Reason: "level parameter must be one of [cluster] or [indices] or [shards] but was [" + level + "]"})
		return
	}
	o, optErr := s.parseResolveParams(r, specOpts{})
	if optErr != nil {
		writeError(w, optErr)
		return
	}
	indices, apiErr2 := s.resolveSpec(spec, o)
	if apiErr2 != nil {
		writeError(w, apiErr2)
		return
	}
	shards := 0
	indicesOut := map[string]any{}
	allPrim := map[string]any{}
	allTotal := map[string]any{}
	for _, idx := range indices {
		if idx.Closed {
			writeError(w, errIndexClosed(idx))
			return
		}
		shards += idx.NumShards()
		prim := s.indexMetrics(idx, requested)
		total := s.indexMetrics(idx, requested)
		entry := map[string]any{
			"uuid":      idx.UUID,
			"primaries": prim,
			"total":     total,
		}
		if level == "shards" {
			snap := s.clusterSnapshot()
			if snap.MultiNode {
				alloc := s.indexAllocation(idx)
				perShard := docsPerShard(idx)
				shardsMap := map[string]any{}
				maxSeq := idx.NextSeq - 1
				if maxSeq < 0 {
					maxSeq = -1
				}
				for shIdx, copies := range alloc.Shards {
					var arr []any
					for _, c := range copies {
						if c.State != "STARTED" {
							continue
						}
						shard := map[string]any{
							"routing": map[string]any{
								"state":           c.State,
								"primary":         c.Primary,
								"node":            c.NodeID,
								"relocating_node": nil,
							},
						}
						for k, v := range prim {
							shard[k] = v
						}
						shard["docs"] = map[string]any{"count": perShard[shIdx], "deleted": 0}
						shard["seq_no"] = map[string]any{
							"max_seq_no":        maxSeq,
							"local_checkpoint":  maxSeq,
							"global_checkpoint": maxSeq,
						}
						arr = append(arr, shard)
					}
					shardsMap[strconv.Itoa(shIdx)] = arr
				}
				entry["shards"] = shardsMap
			} else {
				shard := map[string]any{
					"routing": map[string]any{"state": "STARTED", "primary": true, "node": model.NodeID, "relocating_node": nil},
				}
				for k, v := range prim {
					shard[k] = v
				}
				shardArr := []any{shard}
				entry["shards"] = map[string]any{"0": shardArr}
			}
		}
		indicesOut[idx.Name] = entry
		mergeMetrics(allPrim, prim)
		mergeMetrics(allTotal, total)
	}
	resp := map[string]any{
		"_shards": map[string]any{"total": shards, "successful": shards, "failed": 0},
		"_all":    map[string]any{"primaries": allPrim, "total": allTotal},
	}
	if level != "cluster" {
		resp["indices"] = indicesOut
	}
	writeJSON(w, 200, resp)
}

func mergeMetrics(dst, src map[string]any) {
	for k, v := range src {
		sv, ok := v.(map[string]any)
		if !ok {
			continue
		}
		dv, ok := dst[k].(map[string]any)
		if !ok {
			dv = map[string]any{}
			dst[k] = dv
		}
		for mk, mv := range sv {
			switch a := mv.(type) {
			case int:
				if b, ok := dv[mk].(int); ok {
					dv[mk] = a + b
				} else {
					dv[mk] = a
				}
			case int64:
				if b, ok := dv[mk].(int64); ok {
					dv[mk] = a + b
				} else {
					dv[mk] = a
				}
			default:
				if _, exists := dv[mk]; !exists {
					dv[mk] = mv
				}
			}
		}
	}
}

// --------------------------------------------------------------- segments

func (s *Server) handleSegmentsAPI(w http.ResponseWriter, r *http.Request, spec string) {
	if _, err := paramAsBoolean(r.URL.Query(), "verbose", false); err != nil {
		writeError(w, err)
		return
	}
	defer s.lockAllIndicesRead()()
	o, optErr := s.parseResolveParams(r, specOpts{})
	if optErr != nil {
		writeError(w, optErr)
		return
	}
	indices, apiErr2 := s.resolveSpec(spec, o)
	if apiErr2 != nil {
		writeError(w, apiErr2)
		return
	}
	shards := 0
	out := map[string]any{}
	for _, idx := range indices {
		if idx.Closed {
			writeError(w, errIndexClosed(idx))
			return
		}
		shards += idx.NumShards()
		shardMap := map[string]any{}
		for i := 0; i < idx.NumShards(); i++ {
			numDocs := 0
			deleted := 0
			if i == 0 {
				numDocs = len(idx.Docs)
			}
			segs := map[string]any{
				"_0": map[string]any{
					"generation":    0,
					"num_docs":      numDocs,
					"deleted_docs":  deleted,
					"size_in_bytes": storeBytes(idx) / int64(idx.NumShards()+1),
					"committed":     true,
					"search":        true,
					"compound":      false,
					"version":       "8.11.1",
				},
			}
			entry := map[string]any{
				"routing":                map[string]any{"state": "STARTED", "primary": true, "node": model.NodeID},
				"num_committed_segments": 1,
				"num_search_segments":    1,
				"segments":               segs,
			}
			shardMap[strconv.Itoa(i)] = []any{entry}
		}
		out[idx.Name] = map[string]any{"shards": shardMap}
	}
	writeJSON(w, 200, map[string]any{
		"_shards": map[string]any{"total": shards, "successful": shards, "failed": 0},
		"indices": out,
	})
}

// --------------------------------------------------------------- recovery

func (s *Server) handleRecoveryAPI(w http.ResponseWriter, r *http.Request, spec string) {
	q := r.URL.Query()
	activeOnly, err := paramAsBoolean(q, "active_only", false)
	if err != nil {
		writeError(w, err)
		return
	}
	if _, err := paramAsBoolean(q, "detailed", false); err != nil {
		writeError(w, err)
		return
	}
	defer s.lockAllIndicesRead()()
	if activeOnly {
		writeJSON(w, 200, map[string]any{})
		return
	}
	o, optErr := s.parseResolveParams(r, specOpts{})
	if optErr != nil {
		writeError(w, optErr)
		return
	}
	indices, apiErr2 := s.resolveSpec(spec, o)
	if apiErr2 != nil {
		writeError(w, apiErr2)
		return
	}
	out := map[string]any{}
	for _, idx := range indices {
		shardList := []any{}
		for i := 0; i < idx.NumShards(); i++ {
			shardList = append(shardList, map[string]any{
				"id": i, "type": "EMPTY_STORE", "stage": "DONE", "primary": true,
				"start_time_in_millis": idx.CreationDate,
				"stop_time_in_millis":  idx.CreationDate,
				"total_time_in_millis": 0,
				"source":               map[string]any{},
				"target":               map[string]any{"id": model.NodeID, "host": "127.0.0.1", "transport_address": "127.0.0.1:9300", "ip": "127.0.0.1", "name": model.NodeName},
				"index":                map[string]any{"size": map[string]any{"total_in_bytes": storeBytes(idx)}, "files": map[string]any{"total": 1, "reused": 0, "recovered": 0}, "total_time_in_millis": 0},
				"translog":             map[string]any{"recovered": 0, "total": 0, "percent": "100.0%", "total_on_start": 0, "total_time_in_millis": 0},
				"verify_index":         map[string]any{"check_index_time_in_millis": 0, "total_time_in_millis": 0},
			})
		}
		out[idx.Name] = map[string]any{"shards": shardList}
	}
	writeJSON(w, 200, out)
}

// ----------------------------------------------------------- shard_stores

func (s *Server) handleShardStoresAPI(w http.ResponseWriter, r *http.Request, spec string) {
	defer s.lockAllIndicesRead()()
	rawStatus := r.URL.Query().Get("status")
	wantGreen, wantYellow, wantRed := false, true, true
	if rawStatus != "" {
		wantGreen, wantYellow, wantRed = false, false, false
		for _, part := range strings.Split(rawStatus, ",") {
			p := strings.TrimSpace(part)
			switch strings.ToLower(p) {
			case "green":
				wantGreen = true
			case "yellow":
				wantYellow = true
			case "red":
				wantRed = true
			case "all":
				wantGreen, wantYellow, wantRed = true, true, true
			default:
				writeError(w, &apierr.Error{
					Type:   "illegal_argument_exception",
					Status: 400,
					Reason: "unknown cluster health status [" + p + "]",
				})
				return
			}
		}
	}
	o, optErr := s.parseResolveParams(r, specOpts{})
	if optErr != nil {
		writeError(w, optErr)
		return
	}
	indices, apiErr2 := s.resolveSpec(spec, o)
	if apiErr2 != nil {
		writeError(w, apiErr2)
		return
	}
	out := map[string]any{}
	for _, idx := range indices {
		if idx.Closed {
			continue
		}
		status := "green"
		if idx.NumReplicas() > 0 {
			status = "yellow"
		}
		if (status == "green" && !wantGreen) || (status == "yellow" && !wantYellow) || (status == "red" && !wantRed) {
			continue
		}
		shards := map[string]any{}
		for i := 0; i < idx.NumShards(); i++ {
			storeEntry := map[string]any{
				model.NodeID: map[string]any{
					"name":              model.NodeName,
					"ephemeral_id":      model.NodeID + "-eph",
					"transport_address": "127.0.0.1:9300",
					"attributes":        map[string]any{},
				},
				"allocation_id": idx.UUID + "-" + strconv.Itoa(i),
				"allocation":    "primary",
			}
			shards[strconv.Itoa(i)] = map[string]any{
				"stores": []any{storeEntry},
			}
		}
		out[idx.Name] = map[string]any{"shards": shards}
	}
	writeJSON(w, 200, map[string]any{"indices": out})
}
