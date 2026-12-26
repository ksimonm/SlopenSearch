package httpapi

import (
	"encoding/csv"
	"encoding/json"
	"fmt"
	"math"
	"net/http"
	"sort"
	"strconv"
	"strings"

	"slopensearch/internal/apierr"
	"slopensearch/internal/jsonv"
	"slopensearch/internal/model"
)

type sqlSchemaCol struct {
	Name string `json:"name"`
	Type string `json:"type"`
}

type sqlTable struct {
	Schema []sqlSchemaCol
	Rows   [][]any
}

func (s *Server) handleSqlPpl(w http.ResponseWriter, r *http.Request, segs []string) {
	// segs[0] is "_sql" or "_ppl"; optional segs[1] is "_explain"
	if r.Method != http.MethodPost {
		methodNotAllowed(w, r, "POST")
		return
	}
	isPPL := segs[0] == "_ppl"
	isExplain := len(segs) >= 2 && segs[1] == "_explain"

	body, apiErr := readJSON(r)
	if apiErr != nil {
		writeError(w, apiErr)
		return
	}
	qStr, _ := body["query"].(string)
	qStr = strings.TrimSpace(qStr)
	if qStr == "" {
		writeError(w, apierr.BadRequest("query parameter is required"))
		return
	}
	if isExplain {
		lang := "sql"
		if isPPL {
			lang = "ppl"
		}
		writeJSON(w, 200, map[string]any{
			"calcite": map[string]any{
				"logical":  fmt.Sprintf("LogicalProject(%s: %s)\n", lang, qStr),
				"physical": fmt.Sprintf("EnumerableIndexScan(%s: %s)\n", lang, qStr),
			},
		})
		return
	}

	s.mu.RLock()
	var tbl *sqlTable
	var err *apierr.Error
	if isPPL {
		tbl, err = s.execPPL(qStr)
	} else {
		tbl, err = s.execSQL(qStr)
	}
	s.mu.RUnlock()
	if err != nil {
		writeError(w, err)
		return
	}

	format := strings.ToLower(strings.TrimSpace(r.URL.Query().Get("format")))
	if format == "csv" {
		var buf strings.Builder
		cw := csv.NewWriter(&buf)
		hdr := make([]string, len(tbl.Schema))
		for i, c := range tbl.Schema {
			hdr[i] = c.Name
		}
		_ = cw.Write(hdr)
		for _, row := range tbl.Rows {
			rec := make([]string, len(row))
			for i, v := range row {
				if v != nil {
					rec[i] = fmt.Sprint(v)
				}
			}
			_ = cw.Write(rec)
		}
		cw.Flush()
		w.Header().Set("Content-Type", "text/csv; charset=UTF-8")
		w.WriteHeader(200)
		_, _ = w.Write([]byte(buf.String()))
		return
	}

	schemaOut := make([]map[string]any, len(tbl.Schema))
	for i, c := range tbl.Schema {
		schemaOut[i] = map[string]any{"name": c.Name, "type": c.Type}
	}
	rowsOut := tbl.Rows
	if rowsOut == nil {
		rowsOut = [][]any{}
	}
	writeJSON(w, 200, map[string]any{
		"schema":   schemaOut,
		"datarows": rowsOut,
		"total":    len(rowsOut),
		"size":     len(rowsOut),
		"status":   200,
	})
}

// --- Shared document loader & dotted-field accessor ---

func (s *Server) loadSqlDocs(indexExpr string) ([]*model.Index, []map[string]any, *apierr.Error) {
	indexExpr = strings.Trim(strings.TrimSpace(indexExpr), "`\"'")
	if indexExpr == "" {
		return nil, nil, apierr.BadRequest("index name is required")
	}
	allowNo := false
	indices, err := s.resolveSpec(indexExpr, specOpts{
		expand:         defaultExpand(),
		allowNoIndices: &allowNo,
	})
	if err != nil {
		return nil, nil, err
	}
	var docs []map[string]any
	for _, idx := range indices {
		seen := make(map[string]bool, len(idx.Docs))
		if idx.Segments != nil && !idx.Segments.IsEmpty() {
			for _, seg := range idx.Segments.Segments {
				for d := uint32(0); d < seg.Header.NumDocs; d++ {
					if !seg.Live.IsLive(d) {
						continue
					}
					id, rerr := seg.ReadID(d)
					if rerr != nil || id == "" || seen[id] {
						continue
					}
					if raw, rerr := seg.ReadSourceBytes(d); rerr == nil && len(raw) > 0 {
						var dm map[string]any
						if json.Unmarshal(raw, &dm) == nil {
							dm["_id"] = id
							dm["_index"] = idx.Name
							docs = append(docs, dm)
							seen[id] = true
						}
					}
				}
			}
		}
		for _, id := range idx.Order {
			if _, pend := idx.Pending[id]; pend {
				continue
			}
			if doc, live := idx.Docs[id]; live && !seen[id] {
				cp := make(map[string]any, len(doc)+2)
				for k, v := range doc {
					cp[k] = v
				}
				cp["_id"] = id
				cp["_index"] = idx.Name
				docs = append(docs, cp)
				seen[id] = true
			}
		}
	}
	return indices, docs, nil
}

func sqlFieldGet(doc map[string]any, path string) any {
	if v, ok := doc[path]; ok {
		return v
	}
	parts := strings.Split(path, ".")
	var cur any = doc
	for _, p := range parts {
		m, ok := cur.(map[string]any)
		if !ok {
			return nil
		}
		cur, ok = m[p]
		if !ok {
			return nil
		}
	}
	return cur
}

func inferSqlType(indices []*model.Index, field string, sample any) string {
	for _, idx := range indices {
		if props, ok := idx.Mappings["properties"].(map[string]any); ok {
			if def, ok := props[field].(map[string]any); ok {
				if t, ok := def["type"].(string); ok && t != "" {
					return t
				}
			}
		}
	}
	switch sample.(type) {
	case int, int64:
		return "long"
	case float64:
		return "double"
	case bool:
		return "boolean"
	default:
		return "text"
	}
}

// --- Expression tokenizer & evaluator (shared by SQL WHERE & PPL where) ---

type exprTokKind int

const (
	etEOF exprTokKind = iota
	etIdent
	etString
	etNumber
	etOp
	etLParen
	etRParen
	etComma
)

type exprTok struct {
	kind exprTokKind
	val  string
}

func tokenizeExpr(s string) []exprTok {
	var out []exprTok
	i := 0
	n := len(s)
	for i < n {
		c := s[i]
		if c == ' ' || c == '\t' || c == '\r' || c == '\n' {
			i++
			continue
		}
		if c == '(' {
			out = append(out, exprTok{etLParen, "("})
			i++
			continue
		}
		if c == ')' {
			out = append(out, exprTok{etRParen, ")"})
			i++
			continue
		}
		if c == ',' {
			out = append(out, exprTok{etComma, ","})
			i++
			continue
		}
		if c == '\'' || c == '"' {
			q := c
			i++
			var sb strings.Builder
			for i < n && s[i] != q {
				if s[i] == '\\' && i+1 < n {
					i++
				}
				sb.WriteByte(s[i])
				i++
			}
			if i < n {
				i++
			}
			out = append(out, exprTok{etString, sb.String()})
			continue
		}
		if c == '`' {
			i++
			start := i
			for i < n && s[i] != '`' {
				i++
			}
			out = append(out, exprTok{etIdent, s[start:i]})
			if i < n {
				i++
			}
			continue
		}
		if c == '=' || c == '!' || c == '<' || c == '>' {
			if i+1 < n && (s[i+1] == '=' || (c == '<' && s[i+1] == '>')) {
				out = append(out, exprTok{etOp, s[i : i+2]})
				i += 2
			} else {
				out = append(out, exprTok{etOp, s[i : i+1]})
				i++
			}
			continue
		}
		if (c >= '0' && c <= '9') || (c == '-' && i+1 < n && s[i+1] >= '0' && s[i+1] <= '9') {
			start := i
			i++
			for i < n && ((s[i] >= '0' && s[i] <= '9') || s[i] == '.') {
				i++
			}
			out = append(out, exprTok{etNumber, s[start:i]})
			continue
		}
		start := i
		for i < n && !strings.ContainsRune(" \t\r\n(),=!<>;", rune(s[i])) {
			i++
		}
		out = append(out, exprTok{etIdent, s[start:i]})
	}
	out = append(out, exprTok{etEOF, ""})
	return out
}

type exprParser struct {
	toks []exprTok
	pos  int
}

func (p *exprParser) peek() exprTok {
	if p.pos < len(p.toks) {
		return p.toks[p.pos]
	}
	return exprTok{etEOF, ""}
}

func (p *exprParser) next() exprTok {
	t := p.peek()
	if p.pos < len(p.toks) {
		p.pos++
	}
	return t
}

func (p *exprParser) matchKW(kw string) bool {
	t := p.peek()
	if t.kind == etIdent && strings.EqualFold(t.val, kw) {
		p.pos++
		return true
	}
	return false
}

func evalWhereExpr(expr string, doc map[string]any) (bool, *apierr.Error) {
	if strings.TrimSpace(expr) == "" {
		return true, nil
	}
	p := &exprParser{toks: tokenizeExpr(expr)}
	return p.parseOr(doc)
}

func (p *exprParser) parseOr(doc map[string]any) (bool, *apierr.Error) {
	left, err := p.parseAnd(doc)
	if err != nil {
		return false, err
	}
	for p.matchKW("OR") {
		right, err := p.parseAnd(doc)
		if err != nil {
			return false, err
		}
		left = left || right
	}
	return left, nil
}

func (p *exprParser) parseAnd(doc map[string]any) (bool, *apierr.Error) {
	left, err := p.parseNot(doc)
	if err != nil {
		return false, err
	}
	for p.matchKW("AND") {
		right, err := p.parseNot(doc)
		if err != nil {
			return false, err
		}
		left = left && right
	}
	return left, nil
}

func (p *exprParser) parseNot(doc map[string]any) (bool, *apierr.Error) {
	if p.matchKW("NOT") {
		v, err := p.parseNot(doc)
		return !v, err
	}
	return p.parseAtom(doc)
}

func (p *exprParser) parseAtom(doc map[string]any) (bool, *apierr.Error) {
	if p.peek().kind == etLParen {
		p.next()
		v, err := p.parseOr(doc)
		if err != nil {
			return false, err
		}
		if p.peek().kind == etRParen {
			p.next()
		}
		return v, nil
	}
	lhsTok := p.next()
	if lhsTok.kind == etEOF {
		return false, apierr.BadRequest("unexpected end of WHERE expression")
	}
	lhsVal := resolveExprValue(lhsTok, doc)

	// IS [NOT] NULL
	if p.matchKW("IS") {
		neg := p.matchKW("NOT")
		if !p.matchKW("NULL") {
			return false, apierr.BadRequest("expected NULL after IS")
		}
		res := lhsVal == nil
		if neg {
			res = !res
		}
		return res, nil
	}

	// [NOT] IN (...) / [NOT] LIKE '...'
	neg := p.matchKW("NOT")
	if p.matchKW("IN") {
		if p.peek().kind != etLParen {
			return false, apierr.BadRequest("expected '(' after IN")
		}
		p.next()
		matched := false
		for p.peek().kind != etRParen && p.peek().kind != etEOF {
			vt := p.next()
			if sqlCompare(lhsVal, resolveLiteral(vt)) == 0 {
				matched = true
			}
			if p.peek().kind == etComma {
				p.next()
			}
		}
		if p.peek().kind == etRParen {
			p.next()
		}
		if neg {
			matched = !matched
		}
		return matched, nil
	}
	if p.matchKW("LIKE") {
		patTok := p.next()
		matched := sqlLikeMatch(fmt.Sprint(lhsVal), patTok.val)
		if lhsVal == nil {
			matched = false
		}
		if neg {
			matched = !matched
		}
		return matched, nil
	}

	opTok := p.next()
	if opTok.kind != etOp {
		return false, apierr.BadRequest("expected comparison operator near " + opTok.val)
	}
	rhsTok := p.next()
	rhsVal := resolveLiteral(rhsTok)
	if lhsVal == nil || rhsVal == nil {
		if opTok.val == "!=" || opTok.val == "<>" {
			return lhsVal != rhsVal, nil
		}
		if opTok.val == "=" || opTok.val == "==" {
			return lhsVal == rhsVal, nil
		}
		return false, nil
	}
	cmp := sqlCompare(lhsVal, rhsVal)
	switch opTok.val {
	case "=", "==":
		return cmp == 0, nil
	case "!=", "<>":
		return cmp != 0, nil
	case "<":
		return cmp < 0, nil
	case "<=":
		return cmp <= 0, nil
	case ">":
		return cmp > 0, nil
	case ">=":
		return cmp >= 0, nil
	default:
		return false, apierr.BadRequest("unsupported operator " + opTok.val)
	}
}

func resolveExprValue(t exprTok, doc map[string]any) any {
	switch t.kind {
	case etIdent:
		if strings.EqualFold(t.val, "true") {
			return true
		}
		if strings.EqualFold(t.val, "false") {
			return false
		}
		if strings.EqualFold(t.val, "null") {
			return nil
		}
		return sqlFieldGet(doc, t.val)
	default:
		return resolveLiteral(t)
	}
}

func resolveLiteral(t exprTok) any {
	switch t.kind {
	case etString:
		return t.val
	case etNumber:
		if f, err := strconv.ParseFloat(t.val, 64); err == nil {
			return f
		}
		return t.val
	case etIdent:
		if strings.EqualFold(t.val, "true") {
			return true
		}
		if strings.EqualFold(t.val, "false") {
			return false
		}
		if strings.EqualFold(t.val, "null") {
			return nil
		}
		return t.val
	default:
		return t.val
	}
}

func sqlCompare(a, b any) int {
	if a == nil && b == nil {
		return 0
	}
	if a == nil {
		return -1
	}
	if b == nil {
		return 1
	}
	af, aok := jsonv.ToFloat(a)
	bf, bok := jsonv.ToFloat(b)
	if aok && bok {
		if af < bf {
			return -1
		}
		if af > bf {
			return 1
		}
		return 0
	}
	as, bs := fmt.Sprint(a), fmt.Sprint(b)
	if as < bs {
		return -1
	}
	if as > bs {
		return 1
	}
	return 0
}

func sqlLikeMatch(s, pat string) bool {
	sr := []rune(strings.ToLower(s))
	pr := []rune(strings.ToLower(pat))
	si, pi := 0, 0
	starP, starS := -1, 0
	for si < len(sr) {
		if pi < len(pr) && (pr[pi] == '_' || pr[pi] == sr[si]) {
			pi++
			si++
		} else if pi < len(pr) && pr[pi] == '%' {
			starP = pi
			starS = si
			pi++
		} else if starP >= 0 {
			pi = starP + 1
			starS++
			si = starS
		} else {
			return false
		}
	}
	for pi < len(pr) && pr[pi] == '%' {
		pi++
	}
	return pi == len(pr)
}

// --- Aggregate specification (shared by SQL SELECT/GROUP BY & PPL stats) ---

type sqlAggItem struct {
	fn    string // "", "count", "sum", "avg", "min", "max"
	field string // "*" or field name
	alias string
}

func parseSelectOrAggItem(raw string) sqlAggItem {
	raw = strings.TrimSpace(raw)
	alias := ""
	expr := raw
	// Split optional "AS alias" (case-insensitive) outside parentheses.
	upper := strings.ToUpper(raw)
	depth := 0
	for i := 0; i+4 <= len(raw); i++ {
		switch raw[i] {
		case '(':
			depth++
		case ')':
			depth--
		}
		if depth == 0 && (upper[i:i+4] == " AS " || (i > 0 && raw[i-1] == ')' && upper[i:i+3] == "AS ")) {
			idx := strings.LastIndex(upper, " AS ")
			if idx > 0 {
				expr = strings.TrimSpace(raw[:idx])
				alias = strings.Trim(strings.TrimSpace(raw[idx+4:]), "`\"'")
				break
			}
		}
	}
	if lp := strings.IndexByte(expr, '('); lp > 0 && strings.HasSuffix(expr, ")") {
		fn := strings.ToLower(strings.TrimSpace(expr[:lp]))
		arg := strings.Trim(strings.TrimSpace(expr[lp+1:len(expr)-1]), "`\"'")
		if alias == "" {
			alias = expr
		}
		return sqlAggItem{fn: fn, field: arg, alias: alias}
	}
	field := strings.Trim(expr, "`\"'")
	if alias == "" {
		alias = field
	}
	return sqlAggItem{field: field, alias: alias}
}

func splitTopLevelCommas(s string) []string {
	var out []string
	depth := 0
	inQuote := byte(0)
	start := 0
	for i := 0; i < len(s); i++ {
		c := s[i]
		if inQuote != 0 {
			if c == inQuote {
				inQuote = 0
			}
			continue
		}
		if c == '\'' || c == '"' {
			inQuote = c
		} else if c == '(' {
			depth++
		} else if c == ')' {
			depth--
		} else if c == ',' && depth == 0 {
			out = append(out, strings.TrimSpace(s[start:i]))
			start = i + 1
		}
	}
	if tail := strings.TrimSpace(s[start:]); tail != "" {
		out = append(out, tail)
	}
	return out
}

func evalAggGroup(items []sqlAggItem, groupDocs []map[string]any, groupKeyVals map[string]any) []any {
	row := make([]any, len(items))
	for i, it := range items {
		switch it.fn {
		case "":
			if v, ok := groupKeyVals[it.field]; ok {
				row[i] = v
			} else if len(groupDocs) > 0 {
				row[i] = sqlFieldGet(groupDocs[0], it.field)
			}
		case "count":
			if it.field == "" || it.field == "*" {
				row[i] = int64(len(groupDocs))
			} else {
				var cnt int64
				for _, d := range groupDocs {
					if sqlFieldGet(d, it.field) != nil {
						cnt++
					}
				}
				row[i] = cnt
			}
		case "sum":
			sum := 0.0
			for _, d := range groupDocs {
				if f, ok := jsonv.ToFloat(sqlFieldGet(d, it.field)); ok {
					sum += f
				}
			}
			row[i] = sum
		case "avg":
			sum, cnt := 0.0, 0
			for _, d := range groupDocs {
				if f, ok := jsonv.ToFloat(sqlFieldGet(d, it.field)); ok {
					sum += f
					cnt++
				}
			}
			if cnt > 0 {
				row[i] = sum / float64(cnt)
			}
		case "min":
			minV := math.Inf(1)
			found := false
			for _, d := range groupDocs {
				if f, ok := jsonv.ToFloat(sqlFieldGet(d, it.field)); ok {
					if f < minV {
						minV = f
						found = true
					}
				}
			}
			if found {
				row[i] = minV
			}
		case "max":
			maxV := math.Inf(-1)
			found := false
			for _, d := range groupDocs {
				if f, ok := jsonv.ToFloat(sqlFieldGet(d, it.field)); ok {
					if f > maxV {
						maxV = f
						found = true
					}
				}
			}
			if found {
				row[i] = maxV
			}
		}
	}
	return row
}

// --- SQL Executor ---

func findTopLevelKeyword(s, kw string) int {
	upper := strings.ToUpper(s)
	kwU := strings.ToUpper(kw)
	depth := 0
	inQuote := byte(0)
	for i := 0; i+len(kwU) <= len(s); i++ {
		c := s[i]
		if inQuote != 0 {
			if c == inQuote {
				inQuote = 0
			}
			continue
		}
		if c == '\'' || c == '"' {
			inQuote = c
			continue
		}
		if c == '(' {
			depth++
			continue
		}
		if c == ')' {
			depth--
			continue
		}
		if depth == 0 && upper[i:i+len(kwU)] == kwU {
			leftOK := i == 0 || strings.ContainsRune(" \t\r\n)", rune(s[i-1]))
			rightOK := i+len(kwU) == len(s) || strings.ContainsRune(" \t\r\n(", rune(s[i+len(kwU)]))
			if leftOK && rightOK {
				return i
			}
		}
	}
	return -1
}

func (s *Server) execSQL(q string) (*sqlTable, *apierr.Error) {
	q = strings.TrimRight(strings.TrimSpace(q), ";")
	upper := strings.ToUpper(q)

	if strings.HasPrefix(upper, "SHOW TABLES") {
		pat := "%"
		if idx := findTopLevelKeyword(q, "LIKE"); idx >= 0 {
			pat = strings.Trim(strings.TrimSpace(q[idx+4:]), "'\"")
		}
		names := make([]string, 0, len(s.Indices))
		for n := range s.Indices {
			if sqlLikeMatch(n, pat) {
				names = append(names, n)
			}
		}
		sort.Strings(names)
		rows := make([][]any, len(names))
		for i, n := range names {
			rows[i] = []any{model.ClusterName, nil, n, "BASE TABLE", nil}
		}
		return &sqlTable{
			Schema: []sqlSchemaCol{
				{Name: "TABLE_CAT", Type: "keyword"},
				{Name: "TABLE_SCHEM", Type: "keyword"},
				{Name: "TABLE_NAME", Type: "keyword"},
				{Name: "TABLE_TYPE", Type: "keyword"},
				{Name: "REMARKS", Type: "keyword"},
			},
			Rows: rows,
		}, nil
	}

	if strings.HasPrefix(upper, "DESCRIBE ") {
		rest := strings.TrimSpace(q[len("DESCRIBE "):])
		if strings.HasPrefix(strings.ToUpper(rest), "TABLES") {
			rest = strings.TrimSpace(rest[len("TABLES"):])
			if strings.HasPrefix(strings.ToUpper(rest), "LIKE") {
				rest = strings.TrimSpace(rest[len("LIKE"):])
			}
		}
		idxName := strings.Trim(rest, "`'\"")
		idx, ok := s.Indices[idxName]
		if !ok {
			return nil, apierr.IndexNotFound(idxName)
		}
		props, _ := idx.Mappings["properties"].(map[string]any)
		keys := make([]string, 0, len(props))
		for k := range props {
			keys = append(keys, k)
		}
		sort.Strings(keys)
		rows := make([][]any, 0, len(keys))
		for _, k := range keys {
			def, _ := props[k].(map[string]any)
			ft, _ := def["type"].(string)
			if ft == "" {
				ft = "object"
			}
			rows = append(rows, []any{k, ft})
		}
		return &sqlTable{
			Schema: []sqlSchemaCol{{Name: "COLUMN_NAME", Type: "keyword"}, {Name: "TYPE_NAME", Type: "keyword"}},
			Rows:   rows,
		}, nil
	}

	if !strings.HasPrefix(upper, "SELECT ") {
		return nil, apierr.BadRequest("unsupported SQL statement (supported: SELECT, SHOW TABLES, DESCRIBE)")
	}
	fromIdx := findTopLevelKeyword(q, "FROM")
	if fromIdx < 0 {
		return nil, apierr.BadRequest("SQL SELECT requires FROM clause")
	}
	selectPart := strings.TrimSpace(q[len("SELECT "):fromIdx])
	rest := strings.TrimSpace(q[fromIdx+len("FROM"):])

	// Extract optional LIMIT, ORDER BY, GROUP BY, WHERE in reverse order.
	limit := 200
	if li := findTopLevelKeyword(rest, "LIMIT"); li >= 0 {
		lstr := strings.TrimSpace(rest[li+len("LIMIT"):])
		n, err := strconv.Atoi(lstr)
		if err != nil || n < 0 {
			return nil, apierr.BadRequest("invalid LIMIT value: " + lstr)
		}
		limit = n
		rest = strings.TrimSpace(rest[:li])
	}
	orderByPart := ""
	if oi := findTopLevelKeyword(rest, "ORDER BY"); oi >= 0 {
		orderByPart = strings.TrimSpace(rest[oi+len("ORDER BY"):])
		rest = strings.TrimSpace(rest[:oi])
	}
	groupByPart := ""
	if gi := findTopLevelKeyword(rest, "GROUP BY"); gi >= 0 {
		groupByPart = strings.TrimSpace(rest[gi+len("GROUP BY"):])
		rest = strings.TrimSpace(rest[:gi])
	}
	wherePart := ""
	if wi := findTopLevelKeyword(rest, "WHERE"); wi >= 0 {
		wherePart = strings.TrimSpace(rest[wi+len("WHERE"):])
		rest = strings.TrimSpace(rest[:wi])
	}
	tableName := strings.TrimSpace(rest)

	indices, docs, err := s.loadSqlDocs(tableName)
	if err != nil {
		return nil, err
	}
	filtered := make([]map[string]any, 0, len(docs))
	for _, d := range docs {
		ok, werr := evalWhereExpr(wherePart, d)
		if werr != nil {
			return nil, werr
		}
		if ok {
			filtered = append(filtered, d)
		}
	}

	rawItems := splitTopLevelCommas(selectPart)
	items := make([]sqlAggItem, 0, len(rawItems))
	hasAgg := false
	selectStar := len(rawItems) == 1 && rawItems[0] == "*"
	if selectStar {
		colSet := map[string]bool{}
		for _, d := range filtered {
			for k := range d {
				if k != "_id" && k != "_index" {
					colSet[k] = true
				}
			}
		}
		cols := make([]string, 0, len(colSet))
		for k := range colSet {
			cols = append(cols, k)
		}
		sort.Strings(cols)
		for _, c := range cols {
			items = append(items, sqlAggItem{field: c, alias: c})
		}
	} else {
		for _, r := range rawItems {
			it := parseSelectOrAggItem(r)
			if it.fn != "" {
				hasAgg = true
			}
			items = append(items, it)
		}
	}

	var groupFields []string
	if groupByPart != "" {
		for _, g := range splitTopLevelCommas(groupByPart) {
			groupFields = append(groupFields, strings.Trim(g, "`\"'"))
		}
	}

	var rows [][]any
	if hasAgg || len(groupFields) > 0 {
		if len(groupFields) == 0 {
			rows = append(rows, evalAggGroup(items, filtered, nil))
		} else {
			type grp struct {
				keyVals map[string]any
				docs    []map[string]any
			}
			groups := map[string]*grp{}
			var orderKeys []string
			for _, d := range filtered {
				kv := make(map[string]any, len(groupFields))
				var kb strings.Builder
				for i, gf := range groupFields {
					v := sqlFieldGet(d, gf)
					kv[gf] = v
					if i > 0 {
						kb.WriteByte('\x00')
					}
					kb.WriteString(fmt.Sprint(v))
				}
				ks := kb.String()
				g, ok := groups[ks]
				if !ok {
					g = &grp{keyVals: kv}
					groups[ks] = g
					orderKeys = append(orderKeys, ks)
				}
				g.docs = append(g.docs, d)
			}
			sort.Strings(orderKeys)
			for _, ks := range orderKeys {
				g := groups[ks]
				rows = append(rows, evalAggGroup(items, g.docs, g.keyVals))
			}
		}
	} else {
		rows = make([][]any, 0, len(filtered))
		for _, d := range filtered {
			row := make([]any, len(items))
			for i, it := range items {
				row[i] = sqlFieldGet(d, it.field)
			}
			rows = append(rows, row)
		}
	}

	// ORDER BY
	if orderByPart != "" {
		type sortKey struct {
			colIdx int
			desc   bool
		}
		var keys []sortKey
		for _, part := range splitTopLevelCommas(orderByPart) {
			fields := strings.Fields(part)
			if len(fields) == 0 {
				continue
			}
			colName := strings.Trim(fields[0], "`\"'")
			desc := len(fields) > 1 && strings.EqualFold(fields[1], "DESC")
			ci := -1
			for i, it := range items {
				if it.alias == colName || it.field == colName {
					ci = i
					break
				}
			}
			if ci >= 0 {
				keys = append(keys, sortKey{colIdx: ci, desc: desc})
			}
		}
		if len(keys) > 0 {
			sort.SliceStable(rows, func(i, j int) bool {
				for _, k := range keys {
					cmp := sqlCompare(rows[i][k.colIdx], rows[j][k.colIdx])
					if cmp != 0 {
						if k.desc {
							return cmp > 0
						}
						return cmp < 0
					}
				}
				return false
			})
		}
	}

	if limit >= 0 && len(rows) > limit {
		rows = rows[:limit]
	}

	schema := make([]sqlSchemaCol, len(items))
	for i, it := range items {
		var sample any
		if len(rows) > 0 {
			sample = rows[0][i]
		}
		typ := inferSqlType(indices, it.field, sample)
		if it.fn == "count" {
			typ = "long"
		} else if it.fn == "sum" || it.fn == "avg" || it.fn == "min" || it.fn == "max" {
			typ = "double"
		}
		schema[i] = sqlSchemaCol{Name: it.alias, Type: typ}
	}
	return &sqlTable{Schema: schema, Rows: rows}, nil
}

// --- PPL Executor ---

func splitPPLPipes(q string) []string {
	var out []string
	inQuote := byte(0)
	start := 0
	for i := 0; i < len(q); i++ {
		c := q[i]
		if inQuote != 0 {
			if c == inQuote {
				inQuote = 0
			}
			continue
		}
		if c == '\'' || c == '"' {
			inQuote = c
		} else if c == '|' {
			out = append(out, strings.TrimSpace(q[start:i]))
			start = i + 1
		}
	}
	if tail := strings.TrimSpace(q[start:]); tail != "" {
		out = append(out, tail)
	}
	return out
}

func (s *Server) execPPL(q string) (*sqlTable, *apierr.Error) {
	stages := splitPPLPipes(q)
	if len(stages) == 0 {
		return nil, apierr.BadRequest("empty PPL query")
	}
	first := strings.TrimSpace(stages[0])
	if strings.HasPrefix(strings.ToLower(first), "search ") {
		first = strings.TrimSpace(first[len("search "):])
	}
	if !strings.HasPrefix(strings.ToLower(first), "source=") {
		return nil, apierr.BadRequest("PPL query must start with source=<index>")
	}
	indexExpr := strings.TrimSpace(first[len("source="):])
	indices, docs, err := s.loadSqlDocs(indexExpr)
	if err != nil {
		return nil, err
	}

	var projectedCols []string
	var explicitSchema []sqlSchemaCol

	for _, rawStage := range stages[1:] {
		stage := strings.TrimSpace(rawStage)
		if stage == "" {
			continue
		}
		sp := strings.IndexAny(stage, " \t")
		cmd := strings.ToLower(stage)
		arg := ""
		if sp > 0 {
			cmd = strings.ToLower(stage[:sp])
			arg = strings.TrimSpace(stage[sp+1:])
		}
		switch cmd {
		case "where":
			next := make([]map[string]any, 0, len(docs))
			for _, d := range docs {
				ok, werr := evalWhereExpr(arg, d)
				if werr != nil {
					return nil, werr
				}
				if ok {
					next = append(next, d)
				}
			}
			docs = next
		case "fields":
			exclude := false
			if strings.HasPrefix(arg, "-") {
				exclude = true
				arg = strings.TrimSpace(arg[1:])
			} else if strings.HasPrefix(arg, "+") {
				arg = strings.TrimSpace(arg[1:])
			}
			cols := splitTopLevelCommas(arg)
			if exclude {
				exSet := map[string]bool{}
				for _, c := range cols {
					exSet[strings.Trim(c, "`\"'")] = true
				}
				for _, d := range docs {
					for k := range exSet {
						delete(d, k)
					}
				}
			} else {
				projectedCols = make([]string, 0, len(cols))
				for _, c := range cols {
					projectedCols = append(projectedCols, strings.Trim(c, "`\"'"))
				}
			}
		case "stats":
			aggPart := arg
			var groupFields []string
			if bi := findTopLevelKeyword(arg, "by"); bi >= 0 {
				aggPart = strings.TrimSpace(arg[:bi])
				for _, g := range splitTopLevelCommas(arg[bi+2:]) {
					groupFields = append(groupFields, strings.Trim(g, "`\"'"))
				}
			}
			rawAggs := splitTopLevelCommas(aggPart)
			items := make([]sqlAggItem, 0, len(rawAggs)+len(groupFields))
			for _, ra := range rawAggs {
				items = append(items, parseSelectOrAggItem(ra))
			}
			for _, gf := range groupFields {
				items = append(items, sqlAggItem{field: gf, alias: gf})
			}
			var nextDocs []map[string]any
			if len(groupFields) == 0 {
				vals := evalAggGroup(items, docs, nil)
				m := make(map[string]any, len(items))
				for i, it := range items {
					m[it.alias] = vals[i]
				}
				nextDocs = append(nextDocs, m)
			} else {
				type grp struct {
					kv   map[string]any
					docs []map[string]any
				}
				groups := map[string]*grp{}
				var orderKeys []string
				for _, d := range docs {
					kv := make(map[string]any, len(groupFields))
					var kb strings.Builder
					for i, gf := range groupFields {
						v := sqlFieldGet(d, gf)
						kv[gf] = v
						if i > 0 {
							kb.WriteByte('\x00')
						}
						kb.WriteString(fmt.Sprint(v))
					}
					ks := kb.String()
					g, ok := groups[ks]
					if !ok {
						g = &grp{kv: kv}
						groups[ks] = g
						orderKeys = append(orderKeys, ks)
					}
					g.docs = append(g.docs, d)
				}
				sort.Strings(orderKeys)
				for _, ks := range orderKeys {
					g := groups[ks]
					vals := evalAggGroup(items, g.docs, g.kv)
					m := make(map[string]any, len(items))
					for i, it := range items {
						m[it.alias] = vals[i]
					}
					nextDocs = append(nextDocs, m)
				}
			}
			docs = nextDocs
			projectedCols = make([]string, len(items))
			explicitSchema = make([]sqlSchemaCol, len(items))
			for i, it := range items {
				projectedCols[i] = it.alias
				typ := inferSqlType(indices, it.field, nil)
				if it.fn == "count" {
					typ = "long"
				} else if it.fn != "" {
					typ = "double"
				}
				explicitSchema[i] = sqlSchemaCol{Name: it.alias, Type: typ}
			}
		case "sort":
			type sk struct {
				field string
				desc  bool
			}
			var keys []sk
			for _, part := range splitTopLevelCommas(arg) {
				p := strings.TrimSpace(part)
				if p == "" {
					continue
				}
				desc := false
				if strings.HasPrefix(p, "-") {
					desc = true
					p = strings.TrimSpace(p[1:])
				} else if strings.HasPrefix(p, "+") {
					p = strings.TrimSpace(p[1:])
				}
				keys = append(keys, sk{field: strings.Trim(p, "`\"'"), desc: desc})
			}
			sort.SliceStable(docs, func(i, j int) bool {
				for _, k := range keys {
					cmp := sqlCompare(sqlFieldGet(docs[i], k.field), sqlFieldGet(docs[j], k.field))
					if cmp != 0 {
						if k.desc {
							return cmp > 0
						}
						return cmp < 0
					}
				}
				return false
			})
		case "head":
			n := 10
			if arg != "" {
				parsed, perr := strconv.Atoi(strings.Fields(arg)[0])
				if perr != nil || parsed < 0 {
					return nil, apierr.BadRequest("invalid head count: " + arg)
				}
				n = parsed
			}
			if len(docs) > n {
				docs = docs[:n]
			}
		case "rename":
			if ai := findTopLevelKeyword(arg, "as"); ai > 0 {
				oldName := strings.Trim(strings.TrimSpace(arg[:ai]), "`\"'")
				newName := strings.Trim(strings.TrimSpace(arg[ai+2:]), "`\"'")
				for _, d := range docs {
					if v, ok := d[oldName]; ok {
						d[newName] = v
						delete(d, oldName)
					}
				}
				for i, c := range projectedCols {
					if c == oldName {
						projectedCols[i] = newName
					}
				}
				for i, c := range explicitSchema {
					if c.Name == oldName {
						explicitSchema[i].Name = newName
					}
				}
			}
		case "dedup":
			fields := splitTopLevelCommas(arg)
			seen := map[string]bool{}
			next := make([]map[string]any, 0, len(docs))
			for _, d := range docs {
				var kb strings.Builder
				for i, f := range fields {
					if i > 0 {
						kb.WriteByte('\x00')
					}
					kb.WriteString(fmt.Sprint(sqlFieldGet(d, strings.Trim(f, "`\"'"))))
				}
				k := kb.String()
				if !seen[k] {
					seen[k] = true
					next = append(next, d)
				}
			}
			docs = next
		default:
			return nil, apierr.BadRequest("unsupported PPL command [" + cmd + "]")
		}
	}

	if len(projectedCols) == 0 {
		colSet := map[string]bool{}
		for _, d := range docs {
			for k := range d {
				if k != "_id" && k != "_index" {
					colSet[k] = true
				}
			}
		}
		for k := range colSet {
			projectedCols = append(projectedCols, k)
		}
		sort.Strings(projectedCols)
	}

	rows := make([][]any, 0, len(docs))
	for _, d := range docs {
		row := make([]any, len(projectedCols))
		for i, col := range projectedCols {
			row[i] = sqlFieldGet(d, col)
		}
		rows = append(rows, row)
	}

	var schema []sqlSchemaCol
	if len(explicitSchema) == len(projectedCols) {
		schema = explicitSchema
	} else {
		schema = make([]sqlSchemaCol, len(projectedCols))
		for i, col := range projectedCols {
			var sample any
			if len(rows) > 0 {
				sample = rows[0][i]
			}
			schema[i] = sqlSchemaCol{Name: col, Type: inferSqlType(indices, col, sample)}
		}
	}
	return &sqlTable{Schema: schema, Rows: rows}, nil
}
