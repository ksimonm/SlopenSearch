package httpapi

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"slices"
	"strconv"
	"strings"

	"slopensearch/internal/apierr"
	"slopensearch/internal/jsonv"
	"slopensearch/internal/mustache"
	"slopensearch/internal/ojson"
	"slopensearch/internal/painless"
	"slopensearch/internal/search"
)

var errEmptyTemplate = &apierr.Error{Type: "action_request_validation_exception", Status: 400,
	Reason: "Validation Failed: 1: template is missing;"}

// resolveTemplate finds the template text of a render / search template
// request: an inline source under "source", "inline", or "template", or a stored
// script id.
func (s *Server) resolveTemplate(body map[string]any) (text string, rendered bool, err *apierr.Error) {
	source, hasSource := body["source"]
	if !hasSource {
		source, hasSource = body["inline"]
	}
	if !hasSource {
		source, hasSource = body["template"]
	}
	if hasSource {
		text, ok := mustache.TemplateText(source)
		if !ok {
			return "", false, apierr.Parsing("template source must be a string or object")
		}
		if text == "" {
			return "", false, errEmptyTemplate
		}
		return text, false, nil
	}
	id, hasID := body["id"].(string)
	if !hasID {
		return "", false, &apierr.Error{Type: "action_request_validation_exception", Status: 400,
			Reason: "Validation Failed: 1: template is missing;2: template's script type is missing;"}
	}
	if id == "" {
		return "", false, errEmptyTemplate
	}
	sc, serr := search.StoredScript(id)
	if serr != nil {
		return "", false, serr
	}
	src, _ := sc["source"].(string)
	if lang, _ := sc["lang"].(string); lang != "" && lang != "mustache" {
		if lang == "painless" {
			script, se := search.CompileScript(src, "template", id)
			if se != nil {
				return "", false, &apierr.Error{Type: "script_exception", Status: 400, Reason: "compile error",
					Shard: &search.ShardFailure{Raw: se.ErrorBody(), Status: 400}}
			}
			v, se := script.Exec(painless.Bindings{Vars: map[string]any{"params": search.ScriptParams(templateParams(body))}}, id)
			if se != nil {
				return "", false, &apierr.Error{Type: "script_exception", Status: 400, Reason: "runtime error",
					Shard: &search.ShardFailure{Raw: se.ErrorBody(), Status: 400}}
			}
			return painless.ToString(v), true, nil
		}
		return "", false, apierr.BadRequest(lang + " engine does not know how to handle context [template]")
	}
	return src, false, nil
}

func templateParams(body map[string]any) map[string]any {
	params, _ := body["params"].(map[string]any)
	if params == nil {
		params = map[string]any{}
	}
	return params
}

// renderTemplateText renders the template of a request to text.
func (s *Server) renderTemplateText(body map[string]any) (string, *apierr.Error) {
	text, rendered, err := s.resolveTemplate(body)
	if err != nil || rendered {
		return text, err
	}
	out, merr := mustache.Render(text, templateParams(body))
	if merr != nil {
		return "", search.MustacheError(text, merr)
	}
	return out, nil
}

var searchTemplateKeys = map[string]bool{"source": true, "inline": true, "template": true, "id": true, "params": true,
	"explain": true, "profile": true}

var templateScriptFields = [...]string{"source", "inline", "template", "id"}

func retainTemplateScript(body map[string]any, selected string) {
	for _, key := range templateScriptFields {
		if key != selected {
			delete(body, key)
		}
	}
}

func parseTemplateFields(body map[string]any, raw string) *apierr.Error {
	scripts := 0
	needsOrder := false
	for key, value := range body {
		if !searchTemplateKeys[key] || unsupportedTemplateToken(key, value) != "" || invalidTemplateBoolean(key, value) {
			needsOrder = true
			break
		}
		if slices.Contains(templateScriptFields[:], key) {
			scripts++
		}
	}
	if needsOrder || scripts > 1 {
		selected, apiErr := orderedTemplateScript(body, raw)
		if apiErr != nil {
			return apiErr
		}
		if selected != "" {
			retainTemplateScript(body, selected)
		}
	}
	return nil
}

func invalidTemplateBoolean(key string, value any) bool {
	if key != "explain" && key != "profile" {
		return false
	}
	text, ok := value.(string)
	return ok && text != "" && text != "true" && text != "false"
}

func templateJSONToken(value any) string {
	switch value.(type) {
	case map[string]any:
		return "START_OBJECT"
	case []any:
		return "START_ARRAY"
	case string:
		return "VALUE_STRING"
	case bool:
		return "VALUE_BOOLEAN"
	case float64, json.Number:
		return "VALUE_NUMBER"
	default:
		return "VALUE_NULL"
	}
}

func unsupportedTemplateToken(key string, value any) string {
	token := templateJSONToken(value)
	var supported bool
	switch key {
	case "source", "inline", "template":
		supported = token == "START_OBJECT" || token == "VALUE_STRING"
	case "id":
		supported = token == "VALUE_STRING"
	case "params":
		supported = token == "START_OBJECT"
	case "explain", "profile":
		supported = token == "VALUE_BOOLEAN" || token == "VALUE_STRING"
	}
	if supported {
		return ""
	}
	return token
}

func templateFieldError(raw string, offset int, message string) *apierr.Error {
	prefix := raw[:offset]
	line := strings.Count(prefix, "\n") + strings.Count(prefix, "\r") - strings.Count(prefix, "\r\n") + 1
	column := offset - strings.LastIndexAny(prefix, "\r\n")
	return templateParseError(line, column, message)
}

func templateParseError(line, column int, message string) *apierr.Error {
	return &apierr.Error{Type: "x_content_parse_exception", Status: 400,
		Reason: fmt.Sprintf("[%d:%d] [search_template] %s", line, column, message)}
}

func templateObjectExpected(token string) string {
	return "Expected START_OBJECT but was: " + token
}

// Read the original order to locate the first invalid field or choose the last script.
func orderedTemplateScript(body map[string]any, raw string) (string, *apierr.Error) {
	decoder := json.NewDecoder(strings.NewReader(raw))
	if _, err := decoder.Token(); err != nil {
		return "", nil
	}
	selected := ""
	for decoder.More() {
		beforeKey := int(decoder.InputOffset())
		token, err := decoder.Token()
		if err != nil {
			return "", nil
		}
		key, ok := token.(string)
		if !ok {
			return "", nil
		}
		if !searchTemplateKeys[key] {
			offset := len(raw) - len(strings.TrimLeft(raw[beforeKey:], ", \t\r\n"))
			reason := fmt.Sprintf("unknown field [%s]", key)
			if suggestion := unknownNameSuggestion(key, searchTemplateKeys); suggestion != "" {
				reason += " " + suggestion
			}
			return "", templateFieldError(raw, offset, reason)
		}
		if invalidToken := unsupportedTemplateToken(key, body[key]); invalidToken != "" {
			offset := len(raw) - len(strings.TrimLeft(raw[decoder.InputOffset():], ": \t\r\n"))
			return "", templateFieldError(raw, offset, key+" doesn't support values of type: "+invalidToken)
		}
		if value := body[key]; invalidTemplateBoolean(key, value) {
			offset := len(raw) - len(strings.TrimLeft(raw[decoder.InputOffset():], ": \t\r\n"))
			apiErr := templateFieldError(raw, offset, "failed to parse field ["+key+"]")
			apiErr.CausedBy = apierr.BadRequest(fmt.Sprintf("Failed to parse value [%s] as only [true] or [false] are allowed.", value))
			return "", apiErr
		}
		if slices.Contains(templateScriptFields[:], key) {
			selected = key
		}
		var value json.RawMessage
		if err := decoder.Decode(&value); err != nil {
			return "", nil
		}
	}
	return selected, nil
}

// renderTemplateBody renders a search template into a search request body.
func (s *Server) renderTemplateBody(body map[string]any) (map[string]any, *apierr.Error) {
	text, err := s.renderTemplateText(body)
	if err != nil {
		return nil, err
	}
	var out map[string]any
	if uerr := jsonv.Unmarshal([]byte(text), &out); uerr != nil || out == nil {
		reason := "Unexpected character: expected a value"
		if uerr != nil {
			reason = uerr.Error()
		}
		return nil, &apierr.Error{Type: "json_parse_exception", Status: 400, Reason: reason,
			CausedBy: &apierr.Error{Type: "stream_read_exception", Reason: reason}}
	}
	for _, k := range []string{"size", "from", "terminate_after"} {
		if str, ok := out[k].(string); ok {
			n, perr := strconv.Atoi(strings.TrimSpace(str))
			if perr != nil {
				return nil, &apierr.Error{Type: "number_format_exception", Status: 400, Reason: `For input string: "` + str + `"`}
			}
			out[k] = json.Number(strconv.Itoa(n))
		}
	}
	for _, key := range [...]string{"explain", "profile"} {
		value := body[key]
		out[key] = value == true || value == "true"
	}
	return out, nil
}

func (s *Server) executeSearchRaw(r *http.Request, name string, searchBody map[string]any) (int, []byte) {
	bodyBytes, _ := json.Marshal(searchBody)
	target := "/" + name + "/_search"
	if name == "" {
		target = "/_search"
	}
	req := httptest.NewRequest(http.MethodPost, target+"?"+r.URL.RawQuery, bytes.NewReader(bodyBytes)).WithContext(r.Context())
	req.Header.Set("Content-Type", "application/json")
	rec := httptest.NewRecorder()
	s.handleSearch(rec, req, name)
	return rec.Code, rec.Body.Bytes()
}

func (s *Server) executeTemplateSearch(r *http.Request, name string, tplBody map[string]any) (int, []byte, *apierr.Error) {
	searchBody, apiErr := s.renderTemplateBody(tplBody)
	if apiErr != nil {
		return 0, nil, apiErr
	}
	code, out := s.executeSearchRaw(r, name, searchBody)
	return code, out, nil
}

func acceptTemplateMethod(w http.ResponseWriter, r *http.Request) bool {
	switch r.Method {
	case http.MethodPost, http.MethodGet:
		return true
	case http.MethodOptions:
		w.Header().Set("Allow", "POST,GET")
		w.WriteHeader(http.StatusOK)
	default:
		methodNotAllowed(w, r, http.MethodPost, http.MethodGet)
	}
	return false
}

func readTemplateRequest(r *http.Request) (map[string]any, *apierr.Error) {
	raw, err := ioReadAll(r)
	if err != nil {
		return nil, apierr.BadRequest("failed to read body")
	}
	if len(raw) == 0 {
		source, _, apiErr := queryBodySource(r.URL.Query())
		if apiErr != nil {
			return nil, apiErr
		}
		raw = []byte(source)
	}
	bodyStart := bytes.TrimLeft(raw, " \t\r\n")
	if len(bodyStart) == 0 {
		return nil, templateParseError(1, 0, templateObjectExpected("null"))
	}
	if bodyStart[0] != '{' {
		var value any
		if err := jsonv.Unmarshal(bodyStart, &value); err != nil {
			return nil, &apierr.Error{Type: "json_parse_exception", Status: 400, Reason: "Failed to parse request body: " + err.Error()}
		}
		return nil, templateFieldError(string(raw), len(raw)-len(bodyStart), templateObjectExpected(templateJSONToken(value)))
	}
	body, apiErr := decodeJSONObject(bytes.TrimSpace(raw))
	if apiErr != nil {
		return nil, apiErr
	}
	if apiErr := parseTemplateFields(body, string(raw)); apiErr != nil {
		return nil, apiErr
	}
	return body, nil
}

func (s *Server) handleSearchTemplate(w http.ResponseWriter, r *http.Request, name string) {
	if !acceptTemplateMethod(w, r) {
		return
	}
	body, apiErr := readTemplateRequest(r)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	code, out, apiErr := s.executeTemplateSearch(r, name, body)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	if code == 200 {
		if t := bytes.TrimSpace(out); len(t) > 0 && t[len(t)-1] == '}' {
			out = append(append(append([]byte{}, t[:len(t)-1]...), []byte(`,"status":200`)...), '}')
		}
	}
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(code)
	_, _ = w.Write(out)
}

func (s *Server) handleRenderTemplate(w http.ResponseWriter, r *http.Request, id string) {
	if !acceptTemplateMethod(w, r) {
		return
	}
	body, apiErr := readTemplateRequest(r)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	if id != "" {
		retainTemplateScript(body, "id")
		body["id"] = id
	}
	out, apiErr := s.renderTemplateText(body)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	// the rendered template is written verbatim, valid JSON or not
	writeJSON(w, 200, ojson.Verbatim(`{"template_output":`+out+`}`))
}

// msearchTemplateURLParams are the URL parameters of _msearch/template.
var msearchTemplateURLParams = map[string]bool{
	"search_type": true, "max_concurrent_searches": true, "typed_keys": true,
	"rest_total_hits_as_int": true, "ccs_minimize_roundtrips": true, "routing": true,
	"filter_path": true, "pretty": true, "human": true, "error_trace": true, "format": true,
}

// msearchTemplateItemURLParams are the URL parameters of an _msearch/template
// request each of its searches runs with, unless its header gives its own.
var msearchTemplateItemURLParams = []string{"rest_total_hits_as_int", "typed_keys", "routing", "search_type"}

func (s *Server) handleMsearchTemplate(w http.ResponseWriter, r *http.Request, pathIndex string) {
	if !acceptTemplateMethod(w, r) {
		return
	}
	raw, err := ioReadAll(r)
	if err != nil {
		writeError(w, &apierr.Error{Type: "illegal_argument_exception", Status: 400, Reason: "failed to read request body"})
		return
	}
	if apiErr := s.checkMsearchURL(r, true); apiErr != nil {
		writeError(w, apiErr)
		return
	}
	query := r.URL.Query()
	raw, apiErr := msearchBody(raw, query)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	pairs, apiErr := parseMsearchItems(query, raw, true)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	if apiErr := unknownQueryParams(r.URL.Path, query, msearchTemplateURLParams); apiErr != nil {
		writeError(w, apiErr)
		return
	}
	if len(pairs) == 0 {
		writeError(w, errNoMsearchRequests)
		return
	}
	emptyTemplates := 0
	for _, pair := range pairs {
		if pair.emptyTemplate {
			emptyTemplates++
		}
	}
	if emptyTemplates > 0 {
		var reason strings.Builder
		reason.WriteString("Validation Failed: ")
		for n := 1; n <= emptyTemplates; n++ {
			fmt.Fprintf(&reason, "%d: template is missing;", n)
		}
		writeError(w, &apierr.Error{Type: "action_request_validation_exception", Status: 400, Reason: reason.String()})
		return
	}
	responses := []any{}
	for _, pr := range pairs {
		idx := pathIndex
		if pr.header.hasIndex {
			idx = pr.header.index
		}
		itemReq := r.Clone(r.Context())
		itemReq.URL.RawQuery = msearchItemQuery(r, pr.header, msearchTemplateItemURLParams).Encode()
		var code int
		var out []byte
		if pr.header.emptyEntry {
			apiErr = errIndexNotFoundNamed("")
		} else {
			code, out, apiErr = s.executeTemplateSearch(itemReq, idx, pr.body)
		}
		var item map[string]any
		if apiErr != nil {
			item = errorJSON(apiErr)
			code = apiErr.Status
		} else {
			_ = json.Unmarshal(out, &item)
			if item == nil {
				item = map[string]any{}
			}
		}
		item["status"] = code
		responses = append(responses, item)
	}
	writeJSON(w, 200, map[string]any{"took": 1, "responses": responses})
}

func ioReadAll(r *http.Request) ([]byte, error) {
	var b bytes.Buffer
	_, err := b.ReadFrom(r.Body)
	return b.Bytes(), err
}

func errorJSON(e *apierr.Error) map[string]any {
	status := e.Status
	if status == 0 {
		status = 400
	}
	body := map[string]any{"error": map[string]any{"type": e.Type, "reason": e.Reason}, "status": status}
	if e.CausedBy != nil {
		body["error"].(map[string]any)["caused_by"] = map[string]any{"type": e.CausedBy.Type, "reason": e.CausedBy.Reason}
	}
	if e.Fields != nil {
		body["error"].(map[string]any)["lang"] = e.Fields["lang"]
	}
	return body
}
