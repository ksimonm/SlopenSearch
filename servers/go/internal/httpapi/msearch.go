package httpapi

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strconv"
	"strings"

	"slopensearch/internal/apierr"
	"slopensearch/internal/jsonv"
)

var msearchHeaderKeys = map[string]bool{
	"index": true, "indices": true, "search_type": true, "searchType": true,
	"routing": true, "preference": true, "request_cache": true, "ignore_throttled": true,
	"requestCache": true, "ignoreThrottled": true, "ccs_minimize_roundtrips": true,
	"ccsMinimizeRoundtrips": true, "allow_partial_search_results": true,
	"ignore_unavailable": true, "ignoreUnavailable": true, "allow_no_indices": true,
	"allowNoIndices": true, "expand_wildcards": true, "expandWildcards": true,
}

// msearchURLParams are the URL parameters of _msearch.
var msearchURLParams = map[string]bool{
	"search_type": true, "max_concurrent_searches": true, "typed_keys": true,
	"pre_filter_shard_size": true, "max_concurrent_shard_requests": true,
	"rest_total_hits_as_int": true, "ccs_minimize_roundtrips": true,
	"ignore_unavailable": true, "allow_no_indices": true, "expand_wildcards": true,
	"ignore_throttled": true, "routing": true, "cancel_after_time_interval": true,
	"filter_path": true, "pretty": true, "human": true, "error_trace": true, "format": true,
}

// msearchItemURLParams are the URL parameters of an msearch request each of
// its searches runs with, unless its header gives its own.
var msearchItemURLParams = []string{"rest_total_hits_as_int", "typed_keys", "routing",
	"search_type", "ignore_unavailable", "allow_no_indices", "expand_wildcards"}

// msearchHeader is one header of an msearch request.
type msearchHeader struct {
	// index is the header's target, when it names one
	index    string
	hasIndex bool
	// emptyEntry is whether its index list has an empty entry, which names
	// no index: OpenSearch refuses it before resolving the others
	emptyEntry bool
	// params are the header's options as its search's URL parameters
	params url.Values
}

// parseMsearchHeader reads an msearch header as OpenSearch does: a key or a
// value it does not take fails the whole request. Of the options that change
// nothing here, only the values are checked.
func parseMsearchHeader(header map[string]any) (msearchHeader, *apierr.Error) {
	h := msearchHeader{params: url.Values{}}
	for k := range header {
		if !msearchHeaderKeys[k] {
			return h, &apierr.Error{Type: "illegal_argument_exception", Status: 400,
				Reason: "key [" + k + "] is not supported in the metadata section"}
		}
	}
	// the snake_case name, or the camelCase one OpenSearch also reads
	get := func(key, camel string) any {
		if v, ok := header[key]; ok {
			return v
		}
		return header[camel]
	}
	if iv := get("index", "indices"); iv != nil {
		h.hasIndex = true
		switch t := iv.(type) {
		case []any:
			parts := []string{}
			for _, e := range t {
				// a string, a number or a boolean names an index; other
				// values name none
				switch e.(type) {
				case string, float64, bool:
				default:
					continue
				}
				sv, _ := jsonv.ToString(e)
				if sv == "" {
					h.emptyEntry = true
					continue
				}
				parts = append(parts, sv)
			}
			h.index = strings.Join(parts, ",")
		default:
			h.index, _ = jsonv.ToString(t)
		}
	}
	// a boolean option, by its key or its camelCase one: an empty (or blank)
	// value is the default when emptyDefault; a refused one fails with reason,
	// naming the value in a caused_by, or with no reason alone
	flag := func(key, camel, reason string, emptyDefault, keep bool) *apierr.Error {
		given := key
		if _, ok := header[key]; !ok && camel != "" {
			given = camel
		}
		b, shown, ok := flagValue(header[given], emptyDefault)
		if !ok {
			parse := "Failed to parse value [" + shown + "] as only [true] or [false] are allowed."
			if reason == "" {
				return apierr.BadRequest(parse)
			}
			return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
				Reason:   strings.ReplaceAll(reason, "{key}", given),
				CausedBy: &apierr.Error{Type: "illegal_argument_exception", Reason: parse}}
		}
		if b != nil && keep {
			h.params.Set(key, strconv.FormatBool(*b))
		}
		return nil
	}
	// the options, in the order OpenSearch reads them
	if err := flag("allow_partial_search_results", "", "Could not convert [null] to boolean", false, true); err != nil {
		return h, err
	}
	if err := flag("request_cache", "requestCache", "Could not convert [{key}] to boolean", false, false); err != nil {
		return h, err
	}
	if v := get("search_type", "searchType"); v != nil {
		st := javaString(v)
		if err := checkMsearchSearchType(st); err != nil {
			return h, err
		}
		h.params.Set("search_type", st)
	}
	if err := flag("ccs_minimize_roundtrips", "ccsMinimizeRoundtrips", "", false, false); err != nil {
		return h, err
	}
	if v, ok, err := expandWildcardsValue(get("expand_wildcards", "expandWildcards")); err != nil {
		return h, err
	} else if ok {
		h.params.Set("expand_wildcards", v)
	}
	for _, o := range [][2]string{{"ignore_unavailable", "ignoreUnavailable"}, {"allow_no_indices", "allowNoIndices"},
		{"ignore_throttled", "ignoreThrottled"}} {
		b, shown, ok := flagValue(get(o[0], o[1]), true)
		if !ok {
			return h, errNotBoolean(o[0], shown)
		}
		if b != nil && o[0] != "ignore_throttled" {
			h.params.Set(o[0], strconv.FormatBool(*b))
		}
	}
	for _, key := range []string{"routing", "preference"} {
		if sv, _ := jsonv.ToString(header[key]); sv != "" {
			h.params.Set(key, sv)
		}
	}
	return h, nil
}

// checkMsearchSearchType refuses a search type an msearch request does not
// run.
func checkMsearchSearchType(st string) *apierr.Error {
	if st == "query_then_fetch" || st == "dfs_query_then_fetch" {
		return nil
	}
	return apierr.BadRequest("No search type for [" + st + "]")
}

// msearchItemQuery is the URL query an msearch item's search runs with: the
// request's own parameters that apply to each search, then the header's. An
// empty rest_total_hits_as_int is true.
func msearchItemQuery(r *http.Request, h msearchHeader, keys []string) url.Values {
	q := url.Values{}
	for _, key := range keys {
		if v, ok := r.URL.Query()[key]; ok && len(v) > 0 {
			if key == "rest_total_hits_as_int" && v[0] == "" {
				v = []string{"true"}
			}
			q.Set(key, v[0])
		}
	}
	for key, v := range h.params {
		q[key] = v
	}
	return q
}

// checkMsearchURL checks the URL of an msearch request (an _msearch/template
// one) before its body is read, in OpenSearch's order: its index options, its
// numbers and ccs_minimize_roundtrips. Its search type is checked with each
// item.
func (s *Server) checkMsearchURL(r *http.Request, template bool) *apierr.Error {
	q := r.URL.Query()
	if !template {
		if _, err := s.parseResolveParams(r, specOpts{}); err != nil {
			return err
		}
		if v, ok := q["ignore_throttled"]; ok && len(v) > 0 {
			if _, shown, valid := flagValue(v[0], true); !valid {
				return errNotBoolean("ignore_throttled", shown)
			}
		}
	}
	if n, ok, err := paramAsInt(q, "max_concurrent_searches"); err != nil {
		return err
	} else if ok && n < 1 {
		return apierr.BadRequest("maxConcurrentSearchRequests must be positive")
	}
	if !template {
		for _, key := range []string{"pre_filter_shard_size", "max_concurrent_shard_requests"} {
			if _, _, err := paramAsInt(q, key); err != nil {
				return err
			}
		}
	}
	_, err := paramAsBoolean(q, "ccs_minimize_roundtrips", true)
	return err
}

// checkMsearchShardParams refuses the shard counts of an _msearch URL that
// are below one, which OpenSearch checks once the body is read, when it has
// searches.
func checkMsearchShardParams(q url.Values) *apierr.Error {
	for _, c := range []struct{ key, reason string }{
		{"pre_filter_shard_size", "preFilterShardSize must be >= 1"},
		{"max_concurrent_shard_requests", "maxConcurrentShardRequests must be >= 1"},
	} {
		if n, ok, _ := paramAsInt(q, c.key); ok && n < 1 {
			return apierr.BadRequest(c.reason)
		}
	}
	return nil
}

var errMsearchNewline = &apierr.Error{Type: "illegal_argument_exception", Status: 400,
	Reason: "The msearch request must be terminated by a newline [\n]"}

// msearchBody takes source from the URL only when there is no HTTP body.
// Both URL parameters are consumed together so they pass the later URL check.
func msearchBody(raw []byte, query url.Values) ([]byte, *apierr.Error) {
	if len(raw) != 0 {
		return raw, nil
	}
	if !query.Has("source") {
		return nil, &apierr.Error{Type: "parse_exception", Status: 400,
			Reason: "request body or source parameter is required"}
	}
	if !query.Has("source_content_type") {
		return nil, &apierr.Error{Type: "illegal_state_exception", Status: 500,
			Reason: "source and source_content_type parameters are required"}
	}
	source := query.Get("source")
	contentType := query.Get("source_content_type")
	mediaType, _, hasParameters := strings.Cut(contentType, ";")
	if hasParameters {
		mediaType = strings.TrimRight(mediaType, " \t")
	}
	category, subtype, hasSlash := strings.Cut(mediaType, "/")
	if !hasSlash || category == "" || subtype == "" || strings.Contains(subtype, "/") || strings.TrimSpace(mediaType) != mediaType {
		return nil, apierr.BadRequest("invalid Content-Type header [" + contentType + "]")
	}
	switch strings.ToLower(mediaType) {
	case "application/json", "application/x-ndjson", "application/*",
		"application/vnd.opensearch+json", "application/vnd.opensearch+x-ndjson":
	case "application/yaml", "application/vnd.opensearch+yaml":
		return nil, &apierr.Error{Type: "unsupported_operation_exception", Status: 500,
			Reason: "yaml does not support stream parsing..."}
	case "application/cbor", "application/vnd.opensearch+cbor":
		return nil, &apierr.Error{Type: "x_content_parse_exception", Status: 400,
			Reason: "cbor does not support stream parsing..."}
	case "application/smile", "application/vnd.opensearch+smile":
		// The Smile separator is a raw 0xff byte, which a UTF-8 URL value cannot carry.
		if source != "" {
			return nil, errMsearchNewline
		}
	default:
		return nil, &apierr.Error{Type: "illegal_state_exception", Status: 500,
			Reason: "Unknown value for source_content_type [" + contentType + "]"}
	}
	query.Del("source")
	query.Del("source_content_type")
	return []byte(source), nil
}

func msearchTemplateObjectError(column int, token string) *apierr.Error {
	return &apierr.Error{Type: "x_content_parse_exception", Status: 400,
		Reason: fmt.Sprintf("[1:%d] [search_template] Expected START_OBJECT but was: %s", column, token)}
}

// msearchItem is one header and body of an msearch request.
type msearchItem struct {
	header        msearchHeader
	body          map[string]any
	emptyTemplate bool
}

// parseMsearchItems reads the body of an msearch request (an _msearch/template
// one) as OpenSearch does, a line at a time, a header then a body: a first
// newline is skipped, an empty header is an empty object, an empty body is
// refused, and a header with no body after it is read and dropped. The URL's search type, a header, a
// body or a rest_total_hits_as_int it refuses fails the whole request, and so
// does reaching a last line with no newline.
func parseMsearchItems(q url.Values, raw []byte, template bool) ([]msearchItem, *apierr.Error) {
	lines := strings.Split(strings.TrimPrefix(string(raw), "\n"), "\n")
	// what follows the last newline is a line with no newline, unless empty
	unfinished := lines[len(lines)-1] != ""
	if !unfinished {
		lines = lines[:len(lines)-1]
	}
	line := func(i int, body bool) (any, *apierr.Error) {
		if unfinished && i == len(lines)-1 {
			return nil, errMsearchNewline
		}
		var v any = map[string]any{}
		if strings.TrimSpace(lines[i]) == "" {
			if body {
				if template {
					return nil, msearchTemplateObjectError(0, "null")
				}
				return nil, &apierr.Error{Type: "parsing_exception", Status: 400,
					Reason: "Expected [START_OBJECT] but found [null]", Fields: map[string]any{"line": 1, "col": 0}}
			}
		} else if err := json.Unmarshal([]byte(lines[i]), &v); err != nil {
			return nil, apierr.Parsing("Failed to parse request body")
		}
		return v, nil
	}
	items := []msearchItem{}
	for i := 0; i < len(lines); i += 2 {
		hv, apiErr := line(i, false)
		if apiErr != nil {
			return nil, apiErr
		}
		if st, ok := q["search_type"]; ok && len(st) > 0 {
			if apiErr := checkMsearchSearchType(st[0]); apiErr != nil {
				return nil, apiErr
			}
		}
		// a header that is not an object is an empty one
		header, _ := hv.(map[string]any)
		h, apiErr := parseMsearchHeader(header)
		if apiErr != nil {
			return nil, apiErr
		}
		if i+1 == len(lines) {
			break
		}
		bv, apiErr := line(i+1, true)
		if apiErr != nil {
			return nil, apiErr
		}
		body, _ := bv.(map[string]any)
		if template && body == nil {
			token := "VALUE_NULL"
			switch bv.(type) {
			case []any:
				token = "START_ARRAY"
			case string:
				token = "VALUE_STRING"
			case bool:
				token = "VALUE_BOOLEAN"
			case float64:
				token = "VALUE_NUMBER"
			}
			rawBody := lines[i+1]
			column := len(rawBody) - len(strings.TrimLeft(rawBody, " \r\t")) + 1
			return nil, msearchTemplateObjectError(column, token)
		}
		item := msearchItem{header: h, body: body}
		if template {
			if apiErr := validateTemplateFields(body, lines[i+1]); apiErr != nil {
				return nil, apiErr
			}
			scriptFields := 0
			emptyScript := false
			for _, key := range [...]string{"source", "inline", "template", "id"} {
				if value, exists := body[key]; exists {
					scriptFields++
					text, isString := value.(string)
					emptyScript = isString && text == ""
				}
			}
			if scriptFields == 0 {
				return nil, apierr.BadRequest("Malformed search template")
			}
			item.emptyTemplate = scriptFields == 1 && emptyScript
		}
		if !template {
			if f, ok := body["from"]; ok {
				if n, ok := jsonv.ToFloat(f); ok && n < 0 {
					return nil, &apierr.Error{Type: "illegal_argument_exception", Status: 400,
						Reason: "[from] parameter cannot be negative, found [" + strconv.FormatInt(int64(n), 10) + "]"}
				}
			}
		}
		restInt, apiErr := paramAsBoolean(q, "rest_total_hits_as_int", false)
		if apiErr != nil {
			return nil, apiErr
		}
		if restInt && !template {
			// a number tracks hits up to it; a boolean does not
			if n, ok := body["track_total_hits"].(float64); ok && n != -1 && n != math.MaxInt32 {
				return nil, apierr.BadRequest(fmt.Sprintf("[rest_total_hits_as_int] cannot be used if the tracking of total hits is not accurate, got %d", int64(n)))
			}
		}
		items = append(items, item)
	}
	return items, nil
}

// errNoMsearchRequests is OpenSearch's error for an msearch request with no
// searches, which it gives once the URL is checked.
var errNoMsearchRequests = &apierr.Error{Type: "action_request_validation_exception", Status: 400,
	Reason: "Validation Failed: 1: no requests added;"}

func (s *Server) handleMsearch(w http.ResponseWriter, r *http.Request, pathIndex string) {
	raw, err := io.ReadAll(r.Body)
	if err != nil {
		writeError(w, &apierr.Error{Type: "illegal_argument_exception", Status: 400, Reason: "failed to read request body"})
		return
	}
	if apiErr := s.checkMsearchURL(r, false); apiErr != nil {
		writeError(w, apiErr)
		return
	}
	q := r.URL.Query()
	raw, apiErr := msearchBody(raw, q)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	pairs, apiErr := parseMsearchItems(q, raw, false)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	if len(pairs) > 0 {
		if apiErr := checkMsearchShardParams(q); apiErr != nil {
			writeError(w, apiErr)
			return
		}
	}
	if apiErr := unknownQueryParams(r.URL.Path, q, msearchURLParams); apiErr != nil {
		writeError(w, apiErr)
		return
	}
	if len(pairs) == 0 {
		writeError(w, errNoMsearchRequests)
		return
	}
	responses := []any{}
	for _, pr := range pairs {
		idx := pathIndex
		if pr.header.hasIndex {
			idx = pr.header.index
		}
		q := msearchItemQuery(r, pr.header, msearchItemURLParams)
		bodyBytes, _ := json.Marshal(pr.body)
		target := "/" + url.PathEscape(idx) + "/_search"
		if idx == "" {
			target = "/_search"
		}
		req := httptest.NewRequestWithContext(r.Context(), http.MethodPost, target+"?"+q.Encode(), bytes.NewReader(bodyBytes))
		req.Header.Set("Content-Type", "application/json")
		rec := httptest.NewRecorder()
		if pr.header.emptyEntry {
			// OpenSearch refuses an empty entry before resolving the others
			writeError(rec, errIndexNotFoundNamed(""))
		} else {
			s.handleSearch(rec, req, idx)
		}
		var item map[string]any
		_ = json.Unmarshal(rec.Body.Bytes(), &item)
		if rec.Code == 400 {
			if em, ok := item["error"].(map[string]any); ok {
				if typ, _ := em["type"].(string); typ == "parsing_exception" || typ == "x_content_parse_exception" {
					writeJSON(w, rec.Code, item)
					return
				}
			}
		}
		if item == nil {
			item = map[string]any{}
		}
		item["status"] = rec.Code
		responses = append(responses, item)
	}
	writeJSON(w, 200, map[string]any{"took": 1, "responses": responses})
}
