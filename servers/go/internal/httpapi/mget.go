package httpapi

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"strings"

	"slopensearch/internal/apierr"
	"slopensearch/internal/jsonv"
	"slopensearch/internal/search"
)

var mgetParams = map[string]bool{
	"realtime": true, "preference": true, "refresh": true, "routing": true,
	"_source": true, "_source_includes": true, "_source_excludes": true,
	"stored_fields": true, "error_trace": true, "human": true, "pretty": true,
	"filter_path": true, "source": true, "source_content_type": true,
}

func validateMgetSourceFilters(includes, excludes []string) *apierr.Error {
	if len(includes) == 0 || len(excludes) == 0 {
		return nil
	}
	requested := make(map[string]struct{}, len(includes))
	for _, field := range includes {
		requested[field] = struct{}{}
	}
	for _, field := range excludes {
		if _, exists := requested[field]; exists {
			return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
				Reason: fmt.Sprintf("The same entry [%s] cannot be both included and excluded in _source.", field)}
		}
	}
	return nil
}

func (s *Server) handleMget(w http.ResponseWriter, r *http.Request, pathIndex string) {
	defer s.lockGetView(r)()
	if r.Method != http.MethodGet && r.Method != http.MethodPost {
		methodNotAllowed(w, r, "POST", "GET")
		return
	}
	if err := unknownParams(r, mgetParams); err != nil {
		writeError(w, err)
		return
	}
	params := r.URL.Query()
	realtime, berr := paramAsBoolean(params, "realtime", true)
	if berr != nil {
		writeError(w, berr)
		return
	}
	if _, berr := paramAsBoolean(params, "refresh", false); berr != nil {
		writeError(w, berr)
		return
	}
	urlInc, urlExc := sourcePatternsFromQuery(params)
	if err := validateMgetSourceFilters(urlInc, urlExc); err != nil {
		writeError(w, err)
		return
	}
	body, berr := readMgetBody(r)
	if berr != nil {
		writeError(w, berr)
		return
	}
	for k, v := range body {
		if _, isArr := v.([]any); !isArr {
			writeError(w, &apierr.Error{Type: "parsing_exception", Status: 400,
				Reason: "unexpected token [" + mgetTokenName(v) + "], expected [FIELD_NAME] or [START_ARRAY]"})
			return
		}
		if k != "docs" && k != "ids" {
			writeError(w, &apierr.Error{Type: "parsing_exception", Status: 400,
				Reason: "unknown key [" + k + "] for a START_ARRAY, expected [docs] or [ids]"})
			return
		}
	}
	var entries []map[string]any
	if raw, ok := body["docs"]; ok {
		arr, _ := raw.([]any)
		for _, e := range arr {
			m, ok := e.(map[string]any)
			if !ok {
				writeError(w, &apierr.Error{Type: "illegal_argument_exception", Status: 400,
					Reason: "docs array element should include an object"})
				return
			}
			for field := range m {
				switch field {
				case "_index", "_id", "routing", "stored_fields", "_source", "version", "version_type":
				case "fields":
					writeError(w, &apierr.Error{Type: "parsing_exception", Status: 400,
						Reason: "Unsupported field [fields] used, expected [stored_fields] instead"})
					return
				default:
					writeError(w, &apierr.Error{Type: "parse_exception", Status: 400,
						Reason: "failed to parse multi get request. unknown field [" + field + "]"})
					return
				}
			}
			if spec, ok := m["_source"].(map[string]any); ok {
				includes, excludes, _ := sourceSpecFromValue(spec)
				if err := validateMgetSourceFilters(includes, excludes); err != nil {
					writeError(w, err)
					return
				}
			}
			entries = append(entries, m)
		}
	} else if raw, ok := body["ids"]; ok {
		arr, _ := raw.([]any)
		for _, e := range arr {
			id, ok := jsonv.ScalarString(e)
			if !ok {
				writeError(w, &apierr.Error{Type: "illegal_argument_exception", Status: 400,
					Reason: "ids array element should only contain ids"})
				return
			}
			entries = append(entries, map[string]any{"_id": id})
		}
	}
	if len(entries) == 0 {
		writeError(w, &apierr.Error{Type: "action_request_validation_exception", Status: 400,
			Reason: "Validation Failed: 1: no documents to get;"})
		return
	}
	var validationErrs []string
	for i, m := range entries {
		if pathIndex == "" && m["_index"] == nil {
			validationErrs = append(validationErrs, fmt.Sprintf("index is missing for doc %d", i))
		}
		if m["_id"] == nil {
			validationErrs = append(validationErrs, fmt.Sprintf("id is missing for doc %d", i))
		}
	}
	if len(validationErrs) > 0 {
		var sb strings.Builder
		sb.WriteString("Validation Failed: ")
		for idxErr, msg := range validationErrs {
			fmt.Fprintf(&sb, "%d: %s;", idxErr+1, msg)
		}
		writeError(w, &apierr.Error{Type: "action_request_validation_exception", Status: 400,
			Reason: sb.String()})
		return
	}
	urlOmit := params.Get("_source") == "false"
	urlStored := params.Get("stored_fields")
	urlSourceExplicit := params.Has("_source") || params.Has("_source_includes") || params.Has("_source_excludes")
	urlRouting, urlRoutingPresent := params.Get("routing"), params.Has("routing")
	docs := make([]any, 0, len(entries))
	for _, e := range entries {
		idxName, _ := e["_index"].(string)
		if idxName == "" {
			idxName = pathIndex
		}
		id, _ := jsonv.ScalarString(e["_id"])
		doc := map[string]any{"_index": idxName, "_id": id}
		idx, rerr := s.resolveReadTarget(idxName)
		if rerr != nil {
			doc["error"] = errorObject(rerr)
			docs = append(docs, doc)
			continue
		}
		doc["_index"] = idx.Name
		routing, hasRouting := e["routing"].(string)
		if !hasRouting {
			routing, hasRouting = urlRouting, urlRoutingPresent
		}
		if !hasRouting {
			if idx.RoutingRequired() {
				doc["error"] = errorObject(routingMissing(idx, id))
				docs = append(docs, doc)
				continue
			}
			routing = id
		}
		src, found := idx.DocSource(id)
		if !found || (idx.NumShards() > 1 && idx.ShardForExplicitRouting(id, routing) != idx.DocShard(id)) {
			doc["found"] = false
			docs = append(docs, doc)
			continue
		}
		if !realtime {
			if _, pending := idx.Pending[id]; pending {
				doc["found"] = false
				docs = append(docs, doc)
				continue
			}
		}
		doc["_version"] = idx.CurrentVersion(id)
		doc["_seq_no"] = idx.SeqNos[id]
		term := idx.PrimaryTerms[id]
		if term == 0 {
			term = 1
		}
		doc["_primary_term"] = term
		doc["found"] = true
		inc, exc, omit := urlInc, urlExc, urlOmit
		perSource, perSourceExplicit := e["_source"]
		if perSourceExplicit {
			inc, exc, omit = sourceSpecFromValue(perSource)
		}
		storedRaw := urlStored
		if v, ok := e["stored_fields"]; ok {
			switch t := v.(type) {
			case []any:
				var parts []string
				for _, x := range t {
					if s, ok := x.(string); ok {
						parts = append(parts, s)
					}
				}
				storedRaw = strings.Join(parts, ",")
			case string:
				storedRaw = t
			}
		}
		if idx.SourceEnabled() && !omit && (storedRaw == "" || perSourceExplicit || urlSourceExplicit) {
			doc["_source"] = search.FilterSource(src, inc, exc)
		}
		if fields := storedFieldsFor(idx, src, storedSpec(storedRaw, idx)); fields != nil {
			doc["fields"] = fields
		}
		if rr, ok := idx.Routing[id]; ok && rr != "" {
			doc["_routing"] = rr
		}
		docs = append(docs, doc)
	}
	writeJSON(w, 200, map[string]any{"docs": docs})
}

func readMgetBody(r *http.Request) (map[string]any, *apierr.Error) {
	raw, err := io.ReadAll(r.Body)
	if err != nil {
		return nil, apierr.BadRequest("failed to read body")
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 {
		src := strings.TrimSpace(r.URL.Query().Get("source"))
		if src == "" {
			return nil, &apierr.Error{Type: "parse_exception", Status: 400,
				Reason: "request body or source parameter is required"}
		}
		trimmed = []byte(src)
	}
	dec := json.NewDecoder(bytes.NewReader(trimmed))
	dec.UseNumber()
	var val any
	if err := dec.Decode(&val); err != nil {
		return nil, &apierr.Error{Type: "parse_exception", Status: 400,
			Reason: "Failed to parse request body"}
	}
	m, ok := val.(map[string]any)
	if !ok {
		return nil, &apierr.Error{Type: "parsing_exception", Status: 400,
			Reason: "unexpected token [" + mgetTokenName(val) + "], expected [START_OBJECT]"}
	}
	return m, nil
}

func mgetTokenName(v any) string {
	switch v.(type) {
	case nil:
		return "VALUE_NULL"
	case bool:
		return "VALUE_BOOLEAN"
	case string:
		return "VALUE_STRING"
	case []any:
		return "START_ARRAY"
	case map[string]any:
		return "START_OBJECT"
	default:
		return "VALUE_NUMBER"
	}
}

func errorObject(e *apierr.Error) map[string]any {
	rc := e
	if e.RootCause != nil {
		rc = e.RootCause
	}
	out := map[string]any{"type": e.Type, "reason": e.Reason,
		"root_cause": []any{map[string]any{"type": rc.Type, "reason": rc.Reason}}}
	if e.Fields != nil {
		for k, v := range e.Fields {
			out[k] = v
		}
	}
	if e.CausedBy != nil {
		out["caused_by"] = errorObject(e.CausedBy)
	}
	return out
}
