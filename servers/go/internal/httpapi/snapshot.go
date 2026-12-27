package httpapi

import (
	"bytes"
	"compress/gzip"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"time"

	"slopensearch/internal/apierr"
	"slopensearch/internal/mapping"
	"slopensearch/internal/model"
	"slopensearch/internal/wildcard"
)

const snapshotFilePrefix = "snap-"

type snapshotIndexData struct {
	Name     string                    `json:"name"`
	Settings map[string]any            `json:"settings"`
	Mappings map[string]any            `json:"mappings"`
	Aliases  map[string]map[string]any `json:"aliases"`
	Order    []string                  `json:"order"`
	Docs     map[string]map[string]any `json:"docs"`
	Versions map[string]int64          `json:"versions"`
	SeqNos   map[string]int64          `json:"seq_nos"`
}

type snapshotGlobalData struct {
	IngestPipelines     map[string]map[string]any `json:"ingest_pipelines,omitempty"`
	SearchPipelines     map[string]map[string]any `json:"search_pipelines,omitempty"`
	Scripts             map[string]map[string]any `json:"scripts,omitempty"`
	ComposableTemplates map[string]map[string]any `json:"composable_templates,omitempty"`
	ComponentTemplates  map[string]map[string]any `json:"component_templates,omitempty"`
}

type snapshotFile struct {
	Info        map[string]any               `json:"snapshot"`
	IndexData   map[string]snapshotIndexData `json:"index_data"`
	GlobalState *snapshotGlobalData          `json:"global_state,omitempty"`
}

func (s *Server) handleSnapshot(w http.ResponseWriter, r *http.Request, segs []string) {
	// Routes:
	// GET    /_snapshot
	// GET    /_snapshot/_all
	// GET    /_snapshot/{repo}
	// PUT    /_snapshot/{repo}
	// POST   /_snapshot/{repo}
	// DELETE /_snapshot/{repo}
	// POST   /_snapshot/{repo}/_verify
	// GET    /_snapshot/{repo}/_all
	// GET    /_snapshot/{repo}/_status
	// GET    /_snapshot/{repo}/{snap}
	// PUT    /_snapshot/{repo}/{snap}
	// POST   /_snapshot/{repo}/{snap}
	// DELETE /_snapshot/{repo}/{snap}
	// POST   /_snapshot/{repo}/{snap}/_restore
	switch len(segs) {
	case 0:
		if r.Method != http.MethodGet {
			methodNotAllowed(w, r, "GET")
			return
		}
		s.getSnapshotRepos(w, "_all")
	case 1:
		repo := segs[0]
		switch r.Method {
		case http.MethodGet:
			s.getSnapshotRepos(w, repo)
		case http.MethodPut, http.MethodPost:
			s.putSnapshotRepo(w, r, repo)
		case http.MethodDelete:
			s.deleteSnapshotRepo(w, repo)
		default:
			methodNotAllowed(w, r, "GET", "PUT", "POST", "DELETE")
		}
	case 2:
		repo, snap := segs[0], segs[1]
		if snap == "_verify" {
			if r.Method != http.MethodPost {
				methodNotAllowed(w, r, "POST")
				return
			}
			s.verifySnapshotRepo(w, repo)
			return
		}
		if snap == "_status" {
			if r.Method != http.MethodGet {
				methodNotAllowed(w, r, "GET")
				return
			}
			s.getSnapshotStatus(w, repo)
			return
		}
		switch r.Method {
		case http.MethodGet:
			s.getSnapshots(w, repo, snap)
		case http.MethodPut, http.MethodPost:
			s.createSnapshot(w, r, repo, snap)
		case http.MethodDelete:
			s.deleteSnapshot(w, repo, snap)
		default:
			methodNotAllowed(w, r, "GET", "PUT", "POST", "DELETE")
		}
	case 3:
		repo, snap, action := segs[0], segs[1], segs[2]
		if action == "_restore" {
			if r.Method != http.MethodPost {
				methodNotAllowed(w, r, "POST")
				return
			}
			s.restoreSnapshot(w, r, repo, snap)
			return
		}
		if action == "_status" && r.Method == http.MethodGet {
			s.getSnapshotStatus(w, repo)
			return
		}
		writeError(w, apierr.BadRequest("unsupported snapshot action ["+action+"]"))
	default:
		writeError(w, apierr.BadRequest("invalid snapshot path"))
	}
}

func (s *Server) putSnapshotRepo(w http.ResponseWriter, r *http.Request, repo string) {
	body, apiErr := readJSON(r)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	typ, _ := body["type"].(string)
	settingsMap, _ := body["settings"].(map[string]any)
	switch typ {
	case "fs":
		loc, _ := settingsMap["location"].(string)
		loc = strings.TrimSpace(loc)
		if loc == "" {
			writeError(w, &apierr.Error{
				Type:   "repository_exception",
				Status: 400,
				Reason: fmt.Sprintf("[%s] location setting is required for [fs] repository", repo),
			})
			return
		}
		if err := checkPathRepoAllowed(loc); err != nil {
			writeError(w, &apierr.Error{
				Type:   "repository_exception",
				Status: 400,
				Reason: fmt.Sprintf("[%s] %v", repo, err),
			})
			return
		}
		if err := os.MkdirAll(loc, 0o755); err != nil {
			writeError(w, &apierr.Error{
				Type:   "repository_verification_exception",
				Status: 500,
				Reason: fmt.Sprintf("[%s] failed to create repository location [%s]: %v", repo, loc, err),
			})
			return
		}
		storedSettings := map[string]any{"location": loc}
		for k, v := range settingsMap {
			storedSettings[k] = v
		}
		s.mu.Lock()
		s.SnapshotRepos[repo] = map[string]any{
			"type":     "fs",
			"settings": storedSettings,
		}
		s.StateVersion++
		s.mu.Unlock()
		writeJSON(w, 200, map[string]any{"acknowledged": true})
	case "s3":
		if _, err := parseS3RepoConfig(settingsMap); err != nil {
			writeError(w, &apierr.Error{
				Type:   "repository_exception",
				Status: 400,
				Reason: fmt.Sprintf("[%s] %v", repo, err),
			})
			return
		}
		storedSettings := deepCopyMap(settingsMap)
		s.mu.Lock()
		s.SnapshotRepos[repo] = map[string]any{
			"type":     "s3",
			"settings": storedSettings,
		}
		s.StateVersion++
		s.mu.Unlock()
		writeJSON(w, 200, map[string]any{"acknowledged": true})
	default:
		writeError(w, &apierr.Error{
			Type:   "repository_exception",
			Status: 400,
			Reason: fmt.Sprintf("[%s] unknown repository type [%s] (supported: [fs, s3])", repo, typ),
		})
	}
}

func checkPathRepoAllowed(loc string) error {
	raw := strings.TrimSpace(os.Getenv("SLOP_PATH_REPO"))
	if raw == "" {
		return nil
	}
	return checkPathRepoAllowedWith(loc, raw)
}

func checkPathRepoAllowedWith(loc, raw string) error {
	for _, seg := range strings.Split(filepath.ToSlash(loc), "/") {
		if seg == ".." {
			return fmt.Errorf("location [%s] must not contain parent traversal [..]", loc)
		}
	}
	absCand, err := filepath.Abs(loc)
	if err != nil {
		return err
	}
	if realCand, err := filepath.EvalSymlinks(absCand); err == nil {
		absCand = realCand
	}
	for _, entry := range strings.Split(raw, ",") {
		entry = strings.TrimSpace(entry)
		if entry == "" {
			continue
		}
		absBase, err := filepath.Abs(entry)
		if err != nil {
			continue
		}
		if realBase, err := filepath.EvalSymlinks(absBase); err == nil {
			absBase = realBase
		}
		rel, err := filepath.Rel(absBase, absCand)
		if err == nil && rel != ".." && !strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
			return nil
		}
	}
	return fmt.Errorf("location [%s] doesn't match any of the locations specified by path.repo", loc)
}

func sanitizeSnapshotRepo(v map[string]any) map[string]any {
	cp := deepCopyMap(v)
	if settings, ok := cp["settings"].(map[string]any); ok {
		delete(settings, "secret_key")
	}
	return cp
}

func (s *Server) getSnapshotRepos(w http.ResponseWriter, spec string) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if spec == "" || spec == "_all" || spec == "*" {
		out := map[string]any{}
		for k, v := range s.SnapshotRepos {
			out[k] = sanitizeSnapshotRepo(v)
		}
		writeJSON(w, 200, out)
		return
	}
	out := map[string]any{}
	for _, name := range strings.Split(spec, ",") {
		name = strings.TrimSpace(name)
		if name == "" {
			continue
		}
		if strings.ContainsAny(name, "*?") {
			for k, v := range s.SnapshotRepos {
				if wildcard.Match(name, k) {
					out[k] = sanitizeSnapshotRepo(v)
				}
			}
			continue
		}
		v, ok := s.SnapshotRepos[name]
		if !ok {
			writeError(w, &apierr.Error{
				Type:   "repository_missing_exception",
				Status: 404,
				Reason: fmt.Sprintf("[%s] missing", name),
			})
			return
		}
		out[name] = sanitizeSnapshotRepo(v)
	}
	writeJSON(w, 200, out)
}

func (s *Server) verifySnapshotRepo(w http.ResponseWriter, repo string) {
	if s3cfg, ok, err := s.repoS3Config(repo); err != nil {
		writeError(w, err)
		return
	} else if ok {
		probeKey := s3cfg.basePath + fmt.Sprintf(".slop-verify-%d", time.Now().UnixNano())
		if werr := s3cfg.putObject(probeKey, []byte("ok")); werr != nil {
			writeError(w, &apierr.Error{
				Type:   "repository_verification_exception",
				Status: 500,
				Reason: fmt.Sprintf("[%s] S3 repository is not writable: %v", repo, werr),
			})
			return
		}
		_ = s3cfg.deleteObject(probeKey)
		writeJSON(w, 200, map[string]any{
			"nodes": map[string]any{
				model.NodeID: map[string]any{"name": model.NodeName},
			},
		})
		return
	}
	loc, _, err := s.repoLocation(repo)
	if err != nil {
		writeError(w, err)
		return
	}
	probe := filepath.Join(loc, fmt.Sprintf(".slop-verify-%d", time.Now().UnixNano()))
	if werr := os.WriteFile(probe, []byte("ok"), 0o644); werr != nil {
		writeError(w, &apierr.Error{
			Type:   "repository_verification_exception",
			Status: 500,
			Reason: fmt.Sprintf("[%s] location [%s] is not writable: %v", repo, loc, werr),
		})
		return
	}
	_ = os.Remove(probe)
	writeJSON(w, 200, map[string]any{
		"nodes": map[string]any{
			model.NodeID: map[string]any{"name": model.NodeName},
		},
	})
}

func (s *Server) deleteSnapshotRepo(w http.ResponseWriter, repo string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if _, ok := s.SnapshotRepos[repo]; !ok {
		writeError(w, &apierr.Error{
			Type:   "repository_missing_exception",
			Status: 404,
			Reason: fmt.Sprintf("[%s] missing", repo),
		})
		return
	}
	delete(s.SnapshotRepos, repo)
	s.StateVersion++
	writeJSON(w, 200, map[string]any{"acknowledged": true})
}

func (s *Server) repoS3Config(repo string) (*s3RepoConfig, bool, *apierr.Error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	cfg, ok := s.SnapshotRepos[repo]
	if !ok {
		return nil, false, &apierr.Error{
			Type:   "repository_missing_exception",
			Status: 404,
			Reason: fmt.Sprintf("[%s] missing", repo),
		}
	}
	if typ, _ := cfg["type"].(string); typ != "s3" {
		return nil, false, nil
	}
	sm, _ := cfg["settings"].(map[string]any)
	s3c, err := parseS3RepoConfig(sm)
	if err != nil {
		return nil, false, &apierr.Error{Type: "repository_exception", Status: 400, Reason: err.Error()}
	}
	return s3c, true, nil
}

func encodeSnapshotBytes(sf *snapshotFile, compress bool) ([]byte, error) {
	raw, err := json.Marshal(sf)
	if err != nil {
		return nil, err
	}
	if !compress {
		return raw, nil
	}
	var buf bytes.Buffer
	zw := gzip.NewWriter(&buf)
	if _, err := zw.Write(raw); err != nil {
		return nil, err
	}
	if err := zw.Close(); err != nil {
		return nil, err
	}
	return buf.Bytes(), nil
}

func decodeSnapshotBytes(raw []byte, gz bool) (*snapshotFile, error) {
	if gz {
		zr, err := gzip.NewReader(bytes.NewReader(raw))
		if err != nil {
			return nil, err
		}
		defer zr.Close()
		raw, err = io.ReadAll(zr)
		if err != nil {
			return nil, err
		}
	}
	var sf snapshotFile
	if err := json.Unmarshal(raw, &sf); err != nil {
		return nil, err
	}
	return &sf, nil
}

func (s *Server) repoLocation(repo string) (string, bool, *apierr.Error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	cfg, ok := s.SnapshotRepos[repo]
	if !ok {
		return "", false, &apierr.Error{
			Type:   "repository_missing_exception",
			Status: 404,
			Reason: fmt.Sprintf("[%s] missing", repo),
		}
	}
	sm, _ := cfg["settings"].(map[string]any)
	loc, _ := sm["location"].(string)
	compress := true
	if c, ok := sm["compress"]; ok {
		switch cv := c.(type) {
		case bool:
			compress = cv
		case string:
			compress = cv != "false"
		}
	}
	return loc, compress, nil
}

func snapshotFilePath(loc, snap string, compress bool) string {
	ext := ".json.gz"
	if !compress {
		ext = ".json"
	}
	return filepath.Join(loc, snapshotFilePrefix+snap+ext)
}

func findSnapshotFile(loc, snap string) (string, bool) {
	for _, ext := range []string{".json.gz", ".json"} {
		p := filepath.Join(loc, snapshotFilePrefix+snap+ext)
		if _, err := os.Stat(p); err == nil {
			return p, true
		}
	}
	return "", false
}

func readSnapshotFile(path string) (*snapshotFile, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	if strings.HasSuffix(path, ".gz") {
		zr, err := gzip.NewReader(bytes.NewReader(raw))
		if err != nil {
			return nil, err
		}
		defer zr.Close()
		raw, err = io.ReadAll(zr)
		if err != nil {
			return nil, err
		}
	}
	var sf snapshotFile
	if err := json.Unmarshal(raw, &sf); err != nil {
		return nil, err
	}
	return &sf, nil
}

func writeSnapshotFileAtomic(path string, sf *snapshotFile, compress bool) error {
	raw, err := json.Marshal(sf)
	if err != nil {
		return err
	}
	var out []byte
	if compress {
		var buf bytes.Buffer
		zw := gzip.NewWriter(&buf)
		if _, err := zw.Write(raw); err != nil {
			return err
		}
		if err := zw.Close(); err != nil {
			return err
		}
		out = buf.Bytes()
	} else {
		out = raw
	}
	tmp := path + ".tmp"
	if err := os.WriteFile(tmp, out, 0o644); err != nil {
		return err
	}
	return os.Rename(tmp, path)
}

func validSnapshotName(name string) bool {
	if name == "" || strings.ContainsAny(name, "/\\*?\"<>| ,#:") || strings.HasPrefix(name, "_") {
		return false
	}
	return true
}

func (s *Server) createSnapshot(w http.ResponseWriter, r *http.Request, repo, snap string) {
	if !validSnapshotName(snap) {
		writeError(w, &apierr.Error{
			Type:   "invalid_snapshot_name_exception",
			Status: 400,
			Reason: fmt.Sprintf("[%s:%s] Invalid snapshot name [%s]", repo, snap, snap),
		})
		return
	}
	s3cfg, isS3, s3Err := s.repoS3Config(repo)
	if s3Err != nil {
		writeError(w, s3Err)
		return
	}
	var loc string
	var compress bool
	if isS3 {
		compress = s3cfg.compress
		for _, ext := range []string{".json.gz", ".json"} {
			if _, found, err := s3cfg.getObject(s3cfg.basePath + snapshotFilePrefix + snap + ext); err == nil && found {
				writeError(w, &apierr.Error{
					Type:   "invalid_snapshot_name_exception",
					Status: 400,
					Reason: fmt.Sprintf("[%s:%s] snapshot with the same name already exists", repo, snap),
				})
				return
			}
		}
	} else {
		var repoErr *apierr.Error
		loc, compress, repoErr = s.repoLocation(repo)
		if repoErr != nil {
			writeError(w, repoErr)
			return
		}
		if _, exists := findSnapshotFile(loc, snap); exists {
			writeError(w, &apierr.Error{
				Type:   "invalid_snapshot_name_exception",
				Status: 400,
				Reason: fmt.Sprintf("[%s:%s] snapshot with the same name already exists", repo, snap),
			})
			return
		}
	}
	body, apiErr := readJSON(r)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	indicesSpec := "*"
	if raw, ok := body["indices"]; ok && raw != nil {
		switch t := raw.(type) {
		case string:
			if strings.TrimSpace(t) != "" {
				indicesSpec = t
			}
		case []any:
			parts := make([]string, 0, len(t))
			for _, x := range t {
				if xs, ok := x.(string); ok {
					parts = append(parts, xs)
				}
			}
			if len(parts) > 0 {
				indicesSpec = strings.Join(parts, ",")
			}
		}
	}
	includeGlobal := true
	if ig, ok := body["include_global_state"].(bool); ok {
		includeGlobal = ig
	}
	ignoreUnavail, _ := body["ignore_unavailable"].(bool)
	metadata, _ := body["metadata"].(map[string]any)

	startTime := time.Now().UTC()
	s.mu.RLock()
	allowNo := true
	selected, selErr := s.resolveSpec(indicesSpec, specOpts{
		expand:            map[string]bool{"open": true, "closed": true},
		ignoreUnavailable: ignoreUnavail,
		allowNoIndices:    &allowNo,
	})
	if selErr != nil {
		s.mu.RUnlock()
		writeError(w, selErr)
		return
	}
	indexNames := make([]string, 0, len(selected))
	indexData := make(map[string]snapshotIndexData, len(selected))
	totalShards := 0
	for _, idx := range selected {
		indexNames = append(indexNames, idx.Name)
		totalShards += idx.NumShards()
		docs := make(map[string]map[string]any, len(idx.Docs))
		order := make([]string, 0, len(idx.Order))
		seen := make(map[string]bool, len(idx.Docs))
		// Capture disk-backed segment docs first, then in-memory docs (newer).
		if idx.Segments != nil && !idx.Segments.IsEmpty() {
			for _, seg := range idx.Segments.Segments {
				for d := uint32(0); d < seg.Header.NumDocs; d++ {
					if !seg.Live.IsLive(d) {
						continue
					}
					id, err := seg.ReadID(d)
					if err != nil || id == "" || seen[id] {
						continue
					}
					if rawSrc, err := seg.ReadSourceBytes(d); err == nil && len(rawSrc) > 0 {
						var dm map[string]any
						if json.Unmarshal(rawSrc, &dm) == nil {
							docs[id] = dm
							order = append(order, id)
							seen[id] = true
						}
					}
				}
			}
		}
		for _, id := range idx.Order {
			if doc, live := idx.Docs[id]; live {
				docs[id] = deepCopyMap(doc)
				if !seen[id] {
					order = append(order, id)
					seen[id] = true
				}
			}
		}
		versions := make(map[string]int64, len(idx.Versions))
		for k, v := range idx.Versions {
			if seen[k] {
				versions[k] = v
			}
		}
		seqNos := make(map[string]int64, len(idx.SeqNos))
		for k, v := range idx.SeqNos {
			if seen[k] {
				seqNos[k] = v
			}
		}
		aliases := make(map[string]map[string]any, len(idx.Aliases))
		for ak, av := range idx.Aliases {
			aliases[ak] = deepCopyMap(av)
		}
		indexData[idx.Name] = snapshotIndexData{
			Name:     idx.Name,
			Settings: deepCopyMap(idx.Settings),
			Mappings: deepCopyMap(idx.Mappings),
			Aliases:  aliases,
			Order:    order,
			Docs:     docs,
			Versions: versions,
			SeqNos:   seqNos,
		}
	}
	var globalData *snapshotGlobalData
	if includeGlobal {
		s.ingestMu.RLock()
		ing := make(map[string]map[string]any, len(s.IngestPipelines))
		for k, v := range s.IngestPipelines {
			ing[k] = deepCopyMap(v)
		}
		s.ingestMu.RUnlock()
		s.scriptsMu.RLock()
		scr := make(map[string]map[string]any, len(s.Scripts))
		for k, v := range s.Scripts {
			scr[k] = deepCopyMap(v)
		}
		s.scriptsMu.RUnlock()
		sp := make(map[string]map[string]any, len(s.SearchPipelines))
		for k, v := range s.SearchPipelines {
			sp[k] = deepCopyMap(v)
		}
		ct := make(map[string]map[string]any, len(s.ComposableTemplates))
		for k, v := range s.ComposableTemplates {
			ct[k] = deepCopyMap(v)
		}
		comp := make(map[string]map[string]any, len(s.ComponentTemplates))
		for k, v := range s.ComponentTemplates {
			comp[k] = deepCopyMap(v)
		}
		globalData = &snapshotGlobalData{
			IngestPipelines:     ing,
			SearchPipelines:     sp,
			Scripts:             scr,
			ComposableTemplates: ct,
			ComponentTemplates:  comp,
		}
	}
	s.mu.RUnlock()

	sort.Strings(indexNames)
	endTime := time.Now().UTC()
	info := map[string]any{
		"snapshot":             snap,
		"uuid":                 randomUUID(),
		"version_id":           137317927,
		"version":              model.NodeVersion,
		"indices":              indexNames,
		"data_streams":         []any{},
		"include_global_state": includeGlobal,
		"state":                "SUCCESS",
		"start_time":           startTime.Format(time.RFC3339Nano),
		"start_time_in_millis": startTime.UnixMilli(),
		"end_time":             endTime.Format(time.RFC3339Nano),
		"end_time_in_millis":   endTime.UnixMilli(),
		"duration_in_millis":   endTime.Sub(startTime).Milliseconds(),
		"failures":             []any{},
		"shards": map[string]any{
			"total":      totalShards,
			"failed":     0,
			"successful": totalShards,
		},
	}
	if metadata != nil {
		info["metadata"] = metadata
	}
	sf := &snapshotFile{
		Info:        info,
		IndexData:   indexData,
		GlobalState: globalData,
	}
	if isS3 {
		ext := ".json.gz"
		if !compress {
			ext = ".json"
		}
		data, err := encodeSnapshotBytes(sf, compress)
		if err != nil {
			writeError(w, &apierr.Error{Type: "snapshot_exception", Status: 500, Reason: err.Error()})
			return
		}
		if err := s3cfg.putObject(s3cfg.basePath+snapshotFilePrefix+snap+ext, data); err != nil {
			writeError(w, &apierr.Error{
				Type:   "snapshot_exception",
				Status: 500,
				Reason: fmt.Sprintf("[%s:%s] failed to upload snapshot to S3: %v", repo, snap, err),
			})
			return
		}
	} else {
		dst := snapshotFilePath(loc, snap, compress)
		if err := writeSnapshotFileAtomic(dst, sf, compress); err != nil {
			writeError(w, &apierr.Error{
				Type:   "snapshot_exception",
				Status: 500,
				Reason: fmt.Sprintf("[%s:%s] failed to write snapshot: %v", repo, snap, err),
			})
			return
		}
	}
	if queryBool(r, "wait_for_completion") {
		writeJSON(w, 200, map[string]any{"snapshot": info})
		return
	}
	writeJSON(w, 200, map[string]any{"accepted": true})
}

func (s *Server) listAllRepoSnapshots(loc string) ([]map[string]any, error) {
	entries, err := os.ReadDir(loc)
	if err != nil {
		return nil, err
	}
	var out []map[string]any
	for _, e := range entries {
		name := e.Name()
		if e.IsDir() || !strings.HasPrefix(name, snapshotFilePrefix) {
			continue
		}
		if !strings.HasSuffix(name, ".json.gz") && !strings.HasSuffix(name, ".json") {
			continue
		}
		sf, err := readSnapshotFile(filepath.Join(loc, name))
		if err != nil {
			continue
		}
		out = append(out, sf.Info)
	}
	sort.Slice(out, func(i, j int) bool {
		a, _ := out[i]["snapshot"].(string)
		b, _ := out[j]["snapshot"].(string)
		return a < b
	})
	return out, nil
}

func (s *Server) getSnapshots(w http.ResponseWriter, repo, spec string) {
	if s3cfg, isS3, s3Err := s.repoS3Config(repo); s3Err != nil {
		writeError(w, s3Err)
		return
	} else if isS3 {
		if spec == "_all" || spec == "*" {
			keys, err := s3cfg.listKeys(s3cfg.basePath + snapshotFilePrefix)
			if err != nil {
				writeError(w, &apierr.Error{Type: "repository_exception", Status: 500, Reason: err.Error()})
				return
			}
			out := make([]map[string]any, 0, len(keys))
			for _, k := range keys {
				if !strings.HasSuffix(k, ".json.gz") && !strings.HasSuffix(k, ".json") {
					continue
				}
				raw, found, err := s3cfg.getObject(k)
				if err != nil || !found {
					continue
				}
				if sf, err := decodeSnapshotBytes(raw, strings.HasSuffix(k, ".gz")); err == nil {
					out = append(out, sf.Info)
				}
			}
			sort.Slice(out, func(i, j int) bool {
				a, _ := out[i]["snapshot"].(string)
				b, _ := out[j]["snapshot"].(string)
				return a < b
			})
			writeJSON(w, 200, map[string]any{"snapshots": out})
			return
		}
		var out []map[string]any
		for _, name := range strings.Split(spec, ",") {
			name = strings.TrimSpace(name)
			if name == "" {
				continue
			}
			var sf *snapshotFile
			for _, ext := range []string{".json.gz", ".json"} {
				raw, found, err := s3cfg.getObject(s3cfg.basePath + snapshotFilePrefix + name + ext)
				if err != nil {
					writeError(w, &apierr.Error{Type: "snapshot_exception", Status: 500, Reason: err.Error()})
					return
				}
				if found {
					sf, err = decodeSnapshotBytes(raw, strings.HasSuffix(ext, ".gz"))
					if err != nil {
						writeError(w, &apierr.Error{Type: "snapshot_exception", Status: 500, Reason: err.Error()})
						return
					}
					break
				}
			}
			if sf == nil {
				writeError(w, &apierr.Error{
					Type:   "snapshot_missing_exception",
					Status: 404,
					Reason: fmt.Sprintf("[%s:%s] is missing", repo, name),
				})
				return
			}
			out = append(out, sf.Info)
		}
		writeJSON(w, 200, map[string]any{"snapshots": out})
		return
	}
	loc, _, repoErr := s.repoLocation(repo)
	if repoErr != nil {
		writeError(w, repoErr)
		return
	}
	if spec == "_all" || spec == "*" {
		all, err := s.listAllRepoSnapshots(loc)
		if err != nil {
			writeError(w, &apierr.Error{Type: "repository_exception", Status: 500, Reason: err.Error()})
			return
		}
		if all == nil {
			all = []map[string]any{}
		}
		writeJSON(w, 200, map[string]any{"snapshots": all})
		return
	}
	var out []map[string]any
	for _, name := range strings.Split(spec, ",") {
		name = strings.TrimSpace(name)
		if name == "" {
			continue
		}
		p, ok := findSnapshotFile(loc, name)
		if !ok {
			writeError(w, &apierr.Error{
				Type:   "snapshot_missing_exception",
				Status: 404,
				Reason: fmt.Sprintf("[%s:%s] is missing", repo, name),
			})
			return
		}
		sf, err := readSnapshotFile(p)
		if err != nil {
			writeError(w, &apierr.Error{Type: "snapshot_exception", Status: 500, Reason: err.Error()})
			return
		}
		out = append(out, sf.Info)
	}
	writeJSON(w, 200, map[string]any{"snapshots": out})
}

func (s *Server) getSnapshotStatus(w http.ResponseWriter, repo string) {
	if _, _, repoErr := s.repoLocation(repo); repoErr != nil {
		writeError(w, repoErr)
		return
	}
	// Snapshots complete synchronously, so there are no in-progress snapshots.
	writeJSON(w, 200, map[string]any{"snapshots": []any{}})
}

func (s *Server) deleteSnapshot(w http.ResponseWriter, repo, snap string) {
	if s3cfg, isS3, s3Err := s.repoS3Config(repo); s3Err != nil {
		writeError(w, s3Err)
		return
	} else if isS3 {
		deleted := false
		for _, ext := range []string{".json.gz", ".json"} {
			key := s3cfg.basePath + snapshotFilePrefix + snap + ext
			if _, found, err := s3cfg.getObject(key); err == nil && found {
				if derr := s3cfg.deleteObject(key); derr != nil {
					writeError(w, &apierr.Error{Type: "snapshot_exception", Status: 500, Reason: derr.Error()})
					return
				}
				deleted = true
				break
			}
		}
		if !deleted {
			writeError(w, &apierr.Error{
				Type:   "snapshot_missing_exception",
				Status: 404,
				Reason: fmt.Sprintf("[%s:%s] is missing", repo, snap),
			})
			return
		}
		writeJSON(w, 200, map[string]any{"acknowledged": true})
		return
	}
	loc, _, repoErr := s.repoLocation(repo)
	if repoErr != nil {
		writeError(w, repoErr)
		return
	}
	p, ok := findSnapshotFile(loc, snap)
	if !ok {
		writeError(w, &apierr.Error{
			Type:   "snapshot_missing_exception",
			Status: 404,
			Reason: fmt.Sprintf("[%s:%s] is missing", repo, snap),
		})
		return
	}
	if err := os.Remove(p); err != nil {
		writeError(w, &apierr.Error{Type: "snapshot_exception", Status: 500, Reason: err.Error()})
		return
	}
	writeJSON(w, 200, map[string]any{"acknowledged": true})
}

func (s *Server) restoreSnapshot(w http.ResponseWriter, r *http.Request, repo, snap string) {
	var sf *snapshotFile
	if s3cfg, isS3, s3Err := s.repoS3Config(repo); s3Err != nil {
		writeError(w, s3Err)
		return
	} else if isS3 {
		for _, ext := range []string{".json.gz", ".json"} {
			raw, found, err := s3cfg.getObject(s3cfg.basePath + snapshotFilePrefix + snap + ext)
			if err != nil {
				writeError(w, &apierr.Error{Type: "snapshot_exception", Status: 500, Reason: err.Error()})
				return
			}
			if found {
				sf, err = decodeSnapshotBytes(raw, strings.HasSuffix(ext, ".gz"))
				if err != nil {
					writeError(w, &apierr.Error{Type: "snapshot_exception", Status: 500, Reason: err.Error()})
					return
				}
				break
			}
		}
		if sf == nil {
			writeError(w, &apierr.Error{
				Type:   "snapshot_missing_exception",
				Status: 404,
				Reason: fmt.Sprintf("[%s:%s] is missing", repo, snap),
			})
			return
		}
	} else {
		loc, _, repoErr := s.repoLocation(repo)
		if repoErr != nil {
			writeError(w, repoErr)
			return
		}
		p, ok := findSnapshotFile(loc, snap)
		if !ok {
			writeError(w, &apierr.Error{
				Type:   "snapshot_missing_exception",
				Status: 404,
				Reason: fmt.Sprintf("[%s:%s] is missing", repo, snap),
			})
			return
		}
		var err error
		sf, err = readSnapshotFile(p)
		if err != nil {
			writeError(w, &apierr.Error{Type: "snapshot_exception", Status: 500, Reason: err.Error()})
			return
		}
	}
	body, apiErr := readJSON(r)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	var patterns []string
	if raw, ok := body["indices"]; ok && raw != nil {
		switch t := raw.(type) {
		case string:
			for _, part := range strings.Split(t, ",") {
				if part = strings.TrimSpace(part); part != "" {
					patterns = append(patterns, part)
				}
			}
		case []any:
			for _, x := range t {
				if xs, ok := x.(string); ok && strings.TrimSpace(xs) != "" {
					patterns = append(patterns, strings.TrimSpace(xs))
				}
			}
		}
	}
	renamePattern, _ := body["rename_pattern"].(string)
	renameReplacement, _ := body["rename_replacement"].(string)
	var renameRE *regexp.Regexp
	if renamePattern != "" {
		var rerr error
		renameRE, rerr = regexp.Compile(renamePattern)
		if rerr != nil {
			writeError(w, apierr.BadRequest("invalid rename_pattern: "+rerr.Error()))
			return
		}
	}
	includeAliases := true
	if ia, ok := body["include_aliases"].(bool); ok {
		includeAliases = ia
	}
	includeGlobal, _ := body["include_global_state"].(bool)

	// Select indices from snapshot.
	var toRestore []snapshotIndexData
	for origName, data := range sf.IndexData {
		if len(patterns) > 0 {
			matched := false
			for _, pat := range patterns {
				if wildcard.Match(pat, origName) {
					matched = true
					break
				}
			}
			if !matched {
				continue
			}
		}
		toRestore = append(toRestore, data)
	}
	sort.Slice(toRestore, func(i, j int) bool { return toRestore[i].Name < toRestore[j].Name })

	s.mu.Lock()
	defer s.mu.Unlock()

	// Check for open index collisions before mutating state.
	targetNames := make([]string, len(toRestore))
	for i, data := range toRestore {
		target := data.Name
		if renameRE != nil {
			target = renameRE.ReplaceAllString(target, renameReplacement)
		}
		targetNames[i] = target
		if existing, exists := s.Indices[target]; exists && !existing.Closed {
			writeError(w, &apierr.Error{
				Type:   "snapshot_restore_exception",
				Status: 400,
				Reason: fmt.Sprintf("[%s:%s] cannot restore index [%s] because an open index with same name already exists in the cluster", repo, snap, target),
			})
			return
		}
	}

	totalShards := 0
	for i, data := range toRestore {
		target := targetNames[i]
		idx := model.NewIndex(target)
		idx.Settings = deepCopyMap(data.Settings)
		idx.Mappings = deepCopyMap(data.Mappings)
		if includeAliases {
			for ak, av := range data.Aliases {
				idx.Aliases[ak] = deepCopyMap(av)
			}
		}
		for _, id := range data.Order {
			doc, ok := data.Docs[id]
			if !ok {
				continue
			}
			docCopy := deepCopyMap(doc)
			if derr := mapping.ComputeDocValues(idx, id, docCopy); derr != nil {
				writeError(w, derr)
				return
			}
			idx.Docs[id] = docCopy
			idx.Order = append(idx.Order, id)
			if v, ok := data.Versions[id]; ok {
				idx.Versions[id] = v
			} else {
				idx.Versions[id] = 1
			}
			if sn, ok := data.SeqNos[id]; ok {
				idx.SeqNos[id] = sn
			} else {
				idx.SeqNos[id] = idx.IndexTotal
			}
			idx.IndexTotal++
		}
		s.Indices[target] = idx
		totalShards += idx.NumShards()
	}

	if includeGlobal && sf.GlobalState != nil {
		s.ingestMu.Lock()
		for k, v := range sf.GlobalState.IngestPipelines {
			s.IngestPipelines[k] = deepCopyMap(v)
		}
		s.ingestMu.Unlock()
		s.scriptsMu.Lock()
		for k, v := range sf.GlobalState.Scripts {
			s.Scripts[k] = deepCopyMap(v)
		}
		s.scriptsMu.Unlock()
		for k, v := range sf.GlobalState.SearchPipelines {
			s.SearchPipelines[k] = deepCopyMap(v)
		}
		for k, v := range sf.GlobalState.ComposableTemplates {
			s.ComposableTemplates[k] = deepCopyMap(v)
		}
		for k, v := range sf.GlobalState.ComponentTemplates {
			s.ComponentTemplates[k] = deepCopyMap(v)
		}
	}
	s.StateVersion++

	if queryBool(r, "wait_for_completion") {
		writeJSON(w, 200, map[string]any{
			"snapshot": map[string]any{
				"snapshot": snap,
				"indices":  targetNames,
				"shards": map[string]any{
					"total":      totalShards,
					"failed":     0,
					"successful": totalShards,
				},
			},
		})
		return
	}
	writeJSON(w, 200, map[string]any{"accepted": true})
}
