package search

import (
	"container/heap"
	"encoding/json"
	"math"
	"path/filepath"
	"runtime/debug"
	"sort"
	"strings"
	"sync"

	"slopensearch/internal/analysis"
	"slopensearch/internal/jsonv"
	"slopensearch/internal/mapping"
	"slopensearch/internal/model"
	"slopensearch/internal/ojson"
)

func segIsNumericType(ft string) bool {
	switch ft {
	case "long", "integer", "short", "byte", "unsigned_long", "float", "double", "half_float", "scaled_float", "date":
		return true
	}
	return false
}

func segIsIntType(ft string) bool {
	switch ft {
	case "long", "integer", "short", "byte", "unsigned_long", "date":
		return true
	}
	return false
}

// DetachedMemtable holds an immutable snapshot of an unrefreshed memtable
// detached from idx under the write lock so segment building & disk I/O run
// completely outside all server locks.
type DetachedMemtable struct {
	IdxName       string
	SegDir        string
	SegID         uint64
	IDs           []string
	Sources       [][]byte
	DocValues     map[string]model.DocFieldValues
	SeqNos        map[string]int64
	Versions      map[string]int64
	Routing       map[string]string
	FieldTypes    map[string]string
	TextFields    []string
	KwFields      []string
	NumFields     []string
	TextAnalyzers []string
	TextResolved  []string
	AnalysisIdx   *analysis.Index
}

func segFieldProp(mappings map[string]any, field string) map[string]any {
	props, _ := mappings["properties"].(map[string]any)
	parts := strings.Split(field, ".")
	var cur map[string]any
	for i, part := range parts {
		if props == nil {
			return nil
		}
		next, ok := props[part].(map[string]any)
		if !ok {
			return nil
		}
		cur = next
		if i < len(parts)-1 {
			if sub, ok := cur["properties"].(map[string]any); ok {
				props = sub
			} else if sub, ok := cur["fields"].(map[string]any); ok {
				props = sub
			} else {
				props = nil
			}
		}
	}
	return cur
}

func segPropBool(prop map[string]any, key string, def bool) bool {
	if prop == nil {
		return def
	}
	switch v := prop[key].(type) {
	case bool:
		return v
	case string:
		if strings.EqualFold(v, "false") {
			return false
		}
		if strings.EqualFold(v, "true") {
			return true
		}
	}
	return def
}

func segSkipField(idx *model.Index, field, ft string) bool {
	prop := segFieldProp(idx.Mappings, field)
	if prop == nil {
		return false
	}
	if !segPropBool(prop, "enabled", true) {
		return true
	}
	indexed := segPropBool(prop, "index", true)
	if ft == "text" {
		return !indexed
	}
	docValues := segPropBool(prop, "doc_values", true)
	return !indexed && !docValues
}

// DetachPendingMemtable atomically detaches idx's memtable when all memtable
// documents are unrefreshed (pending), reserving the next segment ID and
// resetting idx's maps in O(1) under the write lock. Returns nil if synchronous
// FlushMemtable should be used instead.
func DetachPendingMemtable(idx *model.Index, segRoot string) *DetachedMemtable {
	if len(idx.Docs) == 0 || len(idx.Docs) != len(idx.Pending) || idx.HasStale() {
		return nil
	}
	if idx.Segments == nil {
		idx.Segments = &model.SegmentSet{
			Dir:       filepath.Join(segRoot, idx.UUID),
			NextSegID: 1,
		}
	} else if idx.Segments.Dir == "" {
		idx.Segments.Dir = filepath.Join(segRoot, idx.UUID)
		if idx.Segments.NextSegID == 0 {
			idx.Segments.NextSegID = 1
		}
	}
	seen := make(map[string]struct{}, len(idx.Docs))
	ids := make([]string, 0, len(idx.Docs))
	for _, id := range idx.Order {
		if _, live := idx.Docs[id]; live {
			if _, dup := seen[id]; !dup {
				seen[id] = struct{}{}
				ids = append(ids, id)
			}
		}
	}
	for id := range idx.Docs {
		if _, dup := seen[id]; !dup {
			seen[id] = struct{}{}
			ids = append(ids, id)
		}
	}
	if len(ids) == 0 {
		return nil
	}

	sources := make([][]byte, len(ids))
	for i, id := range ids {
		if raw := idx.RawDocs[id]; len(raw) > 0 {
			sources[i] = raw
		} else if compact := idx.CompactDocs[id]; len(compact) > 0 {
			sources[i] = compact
		} else if doc := idx.Docs[id]; doc != nil {
			b, _ := json.Marshal(doc)
			sources[i] = b
		} else {
			sources[i] = []byte("{}")
		}
	}

	var textFields, kwFields, numFields []string
	for field, ft := range idx.FieldTypes {
		if segSkipField(idx, field, ft) {
			continue
		}
		switch {
		case ft == "text":
			textFields = append(textFields, field)
		case ft == "keyword":
			kwFields = append(kwFields, field)
		case segIsNumericType(ft):
			numFields = append(numFields, field)
		}
	}
	sort.Strings(textFields)
	sort.Strings(kwFields)
	sort.Strings(numFields)

	qc := &QueryCtx{Idx: idx}
	textAnalyzers := make([]string, len(textFields))
	textResolved := make([]string, len(textFields))
	for fi, f := range textFields {
		textAnalyzers[fi] = qc.indexAnalyzerName(f)
		textResolved[fi] = mapping.ResolveAliasField(idx, f)
	}

	segID := idx.Segments.NextSegID
	if segID < 1 {
		segID = 1
	}
	idx.Segments.NextSegID = segID + 1

	dm := &DetachedMemtable{
		IdxName:       idx.Name,
		SegDir:        idx.Segments.Dir,
		SegID:         segID,
		IDs:           ids,
		Sources:       sources,
		DocValues:     idx.DocValues,
		SeqNos:        idx.SeqNos,
		Versions:      idx.Versions,
		Routing:       idx.Routing,
		TextFields:    textFields,
		KwFields:      kwFields,
		NumFields:     numFields,
		TextAnalyzers: textAnalyzers,
		TextResolved:  textResolved,
		AnalysisIdx:   mapping.AnalysisIndex(idx),
	}

	// Reset memtable maps immediately so writers can continue while disk I/O runs.
	idx.Docs = map[string]map[string]any{}
	idx.CompactDocs = nil
	idx.RawDocs = map[string][]byte{}
	idx.DocValues = map[string]model.DocFieldValues{}
	idx.Order = nil
	idx.Pending = map[string]map[string]any{}
	idx.Versions = map[string]int64{}
	idx.SeqNos = map[string]int64{}
	idx.PrimaryTerms = map[string]int64{}
	idx.Routing = map[string]string{}
	idx.DocIgnored = nil
	idx.ResetPostings()
	idx.DVGen++
	idx.MemtableBytes = 0
	return dm
}

// Write builds columnar & inverted structures and writes the immutable segment
// to disk. Safe to call completely outside all server/index locks.
func (dm *DetachedMemtable) Write() (*model.DiskSegment, error) {
	n := len(dm.IDs)
	seqNos := make([]int64, n)
	var versions []struct{ Doc uint32; Ver int64 }
	var routing []struct{ Doc uint32; R string }

	nan := math.NaN()
	numColsSlice := make([][]float64, len(dm.NumFields))
	numCols := make(map[string][]float64, len(dm.NumFields))
	for fi, f := range dm.NumFields {
		col := make([]float64, n)
		for i := range col {
			col[i] = nan
		}
		numColsSlice[fi] = col
		numCols[f] = col
	}
	kwColsSlice := make([][][]string, len(dm.KwFields))
	kwCols := make(map[string][][]string, len(dm.KwFields))
	invKw := make([]*model.SegInvInput, len(dm.KwFields))
	invFields := make(map[string]*model.SegInvInput, len(dm.TextFields)+len(dm.KwFields))
	for fi, f := range dm.KwFields {
		col := make([][]string, n)
		kwColsSlice[fi] = col
		kwCols[f] = col
		fin := &model.SegInvInput{
			IsText:   false,
			Postings: make(map[string][]model.TextTermPosting),
		}
		invKw[fi] = fin
		invFields["k\x01"+f] = fin
	}
	invText := make([]*model.SegInvInput, len(dm.TextFields))
	for fi, f := range dm.TextFields {
		fin := &model.SegInvInput{
			IsText:   true,
			Postings: make(map[string][]model.TextTermPosting),
			Lens:     make([]uint32, n),
		}
		invText[fi] = fin
		invFields["t\x01"+f] = fin
	}

	var buf1 [1]any
	for i, id := range dm.IDs {
		docU32 := uint32(i)
		dv := dm.DocValues[id]
		if !dv.IsNil() {
			for fi, f := range dm.NumFields {
				if v, present, isSingle := dv.Single(f); present && isSingle {
					if fv, ok := jsonv.ToFloat(v); ok {
						numColsSlice[fi][i] = fv
					}
				}
			}
			for fi, f := range dm.KwFields {
				if vals, ok := dv.GetInto(f, &buf1); ok && len(vals) > 0 {
					fin := invKw[fi]
					docTerms := make([]string, 0, len(vals))
					for _, v := range vals {
						if s, ok := jsonv.ScalarString(v); ok {
							docTerms = append(docTerms, s)
							list := fin.Postings[s]
							if len(list) == 0 || list[len(list)-1].Ord != int32(docU32) {
								fin.Postings[s] = append(list, model.TextTermPosting{Ord: int32(docU32), TF: 1})
							}
						}
					}
					if len(docTerms) > 0 {
						fin.DocsWith++
					}
					kwColsSlice[fi][i] = docTerms
				}
			}
		}
		seqNos[i] = dm.SeqNos[id]
		if v, ok := dm.Versions[id]; ok && v != 1 {
			versions = append(versions, struct{ Doc uint32; Ver int64 }{docU32, v})
		}
		if r := dm.Routing[id]; r != "" {
			routing = append(routing, struct{ Doc uint32; R string }{docU32, r})
		}
	}

	if len(dm.TextFields) > 0 {
		buildTextField := func(fi int) {
			resolved := dm.TextResolved[fi]
			aname := dm.TextAnalyzers[fi]
			fin := invText[fi]
			var lbuf [1]any
			var tokens []string
			for i, id := range dm.IDs {
				dv := dm.DocValues[id]
				if dv.IsNil() {
					continue
				}
				vals, ok := dv.GetInto(resolved, &lbuf)
				if !ok || len(vals) == 0 {
					continue
				}
				tokens = tokens[:0]
				for _, v := range vals {
					if s, ok := v.(string); ok {
						for _, tk := range analysis.Tokens(dm.AnalysisIdx, aname, s) {
							tokens = append(tokens, tk.Term)
						}
					} else if s, ok := jsonv.ScalarString(v); ok {
						for _, tk := range analysis.Tokens(dm.AnalysisIdx, aname, s) {
							tokens = append(tokens, tk.Term)
						}
					}
				}
				if len(tokens) > 0 {
					docU32 := uint32(i)
					fin.Lens[i] = uint32(len(tokens))
					fin.DocsWith++
					fin.SumLen += uint64(len(tokens))
					for _, t := range tokens {
						list := fin.Postings[t]
						if len(list) > 0 && list[len(list)-1].Ord == int32(docU32) {
							list[len(list)-1].TF++
						} else {
							fin.Postings[t] = append(list, model.TextTermPosting{Ord: int32(docU32), TF: 1})
						}
					}
				}
			}
		}
		if len(dm.TextFields) >= 2 && n >= 128 {
			var wg sync.WaitGroup
			for fi := range dm.TextFields {
				wg.Add(1)
				go func(idxField int) {
					defer wg.Done()
					buildTextField(idxField)
				}(fi)
			}
			wg.Wait()
		} else {
			for fi := range dm.TextFields {
				buildTextField(fi)
			}
		}
	}

	seg, err := model.WriteSegment(dm.SegDir, dm.SegID, 0, &model.SegBuildInput{
		IDs:       dm.IDs,
		Sources:   dm.Sources,
		SeqNos:    seqNos,
		Versions:  versions,
		Routing:   routing,
		NumCols:   numCols,
		KwCols:    kwCols,
		InvFields: invFields,
	})
	if lim := debug.SetMemoryLimit(-1); lim > 0 && lim <= 200<<20 {
		debug.FreeOSMemory()
	}
	return seg, err
}

// FlushMemtable flushes all live memtable documents in idx to an immutable disk
// segment and clears the in-memory maps so Go heap stays bounded.
func FlushMemtable(idx *model.Index, segRoot string) (bool, error) {
	if len(idx.Docs) == 0 || idx.HasStale() {
		return false, nil
	}
	if idx.Segments == nil {
		idx.Segments = &model.SegmentSet{
			Dir:       filepath.Join(segRoot, idx.UUID),
			NextSegID: 1,
		}
	} else if idx.Segments.Dir == "" {
		idx.Segments.Dir = filepath.Join(segRoot, idx.UUID)
		if idx.Segments.NextSegID == 0 {
			idx.Segments.NextSegID = 1
		}
	}
	visible := len(idx.Pending) == 0

	seen := make(map[string]struct{}, len(idx.Docs))
	ids := make([]string, 0, len(idx.Docs))
	for _, id := range idx.Order {
		if _, live := idx.Docs[id]; live {
			if _, dup := seen[id]; !dup {
				seen[id] = struct{}{}
				ids = append(ids, id)
			}
		}
	}
	for id := range idx.Docs {
		if _, dup := seen[id]; !dup {
			seen[id] = struct{}{}
			ids = append(ids, id)
		}
	}
	if len(ids) == 0 {
		return false, nil
	}
	seen = nil

	for _, id := range ids {
		idx.Segments.KillID(id)
	}

	n := len(ids)
	sources := make([][]byte, n)
	seqNos := make([]int64, n)
	var versions []struct{ Doc uint32; Ver int64 }
	var routing []struct{ Doc uint32; R string }

	var textFields, kwFields, numFields []string
	for field, ft := range idx.FieldTypes {
		if segSkipField(idx, field, ft) {
			continue
		}
		switch {
		case ft == "text":
			textFields = append(textFields, field)
		case ft == "keyword":
			kwFields = append(kwFields, field)
		case segIsNumericType(ft):
			numFields = append(numFields, field)
		}
	}
	sort.Strings(textFields)
	sort.Strings(kwFields)
	sort.Strings(numFields)

	nan := math.NaN()
	numColsSlice := make([][]float64, len(numFields))
	numCols := make(map[string][]float64, len(numFields))
	for fi, f := range numFields {
		col := make([]float64, n)
		for i := range col {
			col[i] = nan
		}
		numColsSlice[fi] = col
		numCols[f] = col
	}
	kwColsSlice := make([][][]string, len(kwFields))
	kwCols := make(map[string][][]string, len(kwFields))
	invKw := make([]*model.SegInvInput, len(kwFields))
	invFields := make(map[string]*model.SegInvInput, len(textFields)+len(kwFields))
	for fi, f := range kwFields {
		col := make([][]string, n)
		kwColsSlice[fi] = col
		kwCols[f] = col
		fin := &model.SegInvInput{
			IsText:   false,
			Postings: make(map[string][]model.TextTermPosting),
		}
		invKw[fi] = fin
		invFields["k\x01"+f] = fin
	}
	invText := make([]*model.SegInvInput, len(textFields))
	for fi, f := range textFields {
		fin := &model.SegInvInput{
			IsText:   true,
			Postings: make(map[string][]model.TextTermPosting),
			Lens:     make([]uint32, n),
		}
		invText[fi] = fin
		invFields["t\x01"+f] = fin
	}

	qc := &QueryCtx{Idx: idx}
	aidx := mapping.AnalysisIndex(idx)
	textAnalyzers := make([]string, len(textFields))
	textResolved := make([]string, len(textFields))
	for fi, f := range textFields {
		textAnalyzers[fi] = qc.indexAnalyzerName(f)
		textResolved[fi] = mapping.ResolveAliasField(idx, f)
	}
	var buf1 [1]any
	for i, id := range ids {
		docU32 := uint32(i)
		if raw := idx.RawDocs[id]; len(raw) > 0 {
			sources[i] = raw
		} else if compact := idx.CompactDocs[id]; len(compact) > 0 {
			sources[i] = compact
		} else if doc := idx.Docs[id]; doc != nil {
			b, _ := json.Marshal(doc)
			sources[i] = b
		} else {
			sources[i] = []byte("{}")
		}
		dv := idx.DocValues[id]
		if !dv.IsNil() {
			for fi, f := range numFields {
				if v, present, isSingle := dv.Single(f); present && isSingle {
					if fv, ok := jsonv.ToFloat(v); ok {
						numColsSlice[fi][i] = fv
					}
				}
			}
			for fi, f := range kwFields {
				if vals, ok := dv.GetInto(f, &buf1); ok && len(vals) > 0 {
					fin := invKw[fi]
					docTerms := make([]string, 0, len(vals))
					for _, v := range vals {
						if s, ok := jsonv.ScalarString(v); ok {
							docTerms = append(docTerms, s)
							list := fin.Postings[s]
							if len(list) == 0 || list[len(list)-1].Ord != int32(docU32) {
								fin.Postings[s] = append(list, model.TextTermPosting{Ord: int32(docU32), TF: 1})
							}
						}
					}
					if len(docTerms) > 0 {
						fin.DocsWith++
					}
					kwColsSlice[fi][i] = docTerms
				}
			}
		}
		seqNos[i] = idx.SeqNos[id]
		if v := idx.CurrentVersion(id); v != 1 {
			versions = append(versions, struct{ Doc uint32; Ver int64 }{docU32, v})
		}
		if r := idx.Routing[id]; r != "" {
			routing = append(routing, struct{ Doc uint32; R string }{docU32, r})
		}
	}

	// Build text inverted postings in parallel across text fields!
	if len(textFields) > 0 {
		buildTextField := func(fi int) {
			resolved := textResolved[fi]
			aname := textAnalyzers[fi]
			fin := invText[fi]
			var lbuf [1]any
			var tokens []string
			for i, id := range ids {
				dv := idx.DocValues[id]
				if dv.IsNil() {
					continue
				}
				vals, ok := dv.GetInto(resolved, &lbuf)
				if !ok || len(vals) == 0 {
					continue
				}
				tokens = tokens[:0]
				for _, v := range vals {
					if s, ok := v.(string); ok {
						for _, tk := range analysis.Tokens(aidx, aname, s) {
							tokens = append(tokens, tk.Term)
						}
					} else if s, ok := jsonv.ScalarString(v); ok {
						for _, tk := range analysis.Tokens(aidx, aname, s) {
							tokens = append(tokens, tk.Term)
						}
					}
				}
				if len(tokens) > 0 {
					docU32 := uint32(i)
					fin.Lens[i] = uint32(len(tokens))
					fin.DocsWith++
					fin.SumLen += uint64(len(tokens))
					for _, t := range tokens {
						list := fin.Postings[t]
						if len(list) > 0 && list[len(list)-1].Ord == int32(docU32) {
							list[len(list)-1].TF++
						} else {
							fin.Postings[t] = append(list, model.TextTermPosting{Ord: int32(docU32), TF: 1})
						}
					}
				}
			}
		}
		if len(textFields) >= 2 && n >= 128 {
			var wg sync.WaitGroup
			for fi := range textFields {
				wg.Add(1)
				go func(idxField int) {
					defer wg.Done()
					buildTextField(idxField)
				}(fi)
			}
			wg.Wait()
		} else {
			for fi := range textFields {
				buildTextField(fi)
			}
		}
	}

	segID := idx.Segments.NextSegID
	if segID < 1 {
		segID = 1
	}
	idx.Segments.NextSegID = segID + 1
	seg, err := model.WriteSegment(idx.Segments.Dir, segID, 0, &model.SegBuildInput{
		IDs:       ids,
		Sources:   sources,
		SeqNos:    seqNos,
		Versions:  versions,
		Routing:   routing,
		NumCols:   numCols,
		KwCols:    kwCols,
		InvFields: invFields,
	})
	if err != nil {
		return false, err
	}
	if err := idx.Segments.AddAndMaybeMerge(seg, visible); err != nil {
		return false, err
	}

	// Clear memtable maps so Go GC reclaims all RAM immediately.
	idx.Docs = map[string]map[string]any{}
	idx.CompactDocs = nil
	idx.RawDocs = map[string][]byte{}
	idx.DocValues = map[string]model.DocFieldValues{}
	idx.Order = nil
	idx.Pending = map[string]map[string]any{}
	idx.Versions = map[string]int64{}
	idx.SeqNos = map[string]int64{}
	idx.PrimaryTerms = map[string]int64{}
	idx.Routing = map[string]string{}
	idx.DocIgnored = nil
	idx.ResetPostings()
	idx.DVGen++
	idx.MemtableBytes = 0
	if lim := debug.SetMemoryLimit(-1); lim > 0 && lim <= 200<<20 {
		debug.FreeOSMemory()
	}
	return true, nil
}

// ------------------------------------------------------------------ Segment Search Executor

type segQueryKind int

const (
	sqMatchAll segQueryKind = iota
	sqTerm
	sqTerms
	sqMatchText
	sqRangeNum
	sqBool
)

type segQuery struct {
	kind   segQueryKind
	field  string
	value  string
	values []string
	tokens []string
	isText bool
	andOp  bool
	boost  float64
	gte    *float64
	gt     *float64
	lte    *float64
	lt     *float64
	must   []*segQuery
	filter []*segQuery
	should []*segQuery
	mustNt []*segQuery
}

type segSortSpec struct {
	field string
	desc  bool
	isInt bool
}

type segAggSpec struct {
	name        string
	kind        string // "terms", "cardinality", "histogram", "avg", "min", "max", "sum", "stats", "value_count"
	field       string
	size        int
	interval    float64
	minDocCount uint64
}

func parseSegQuery(idx *model.Index, q map[string]any) (*segQuery, bool) {
	if len(q) == 0 {
		return &segQuery{kind: sqMatchAll}, true
	}
	if ma, ok := q["match_all"]; ok && len(q) == 1 {
		if m, isMap := ma.(map[string]any); isMap {
			if _, hasBoost := m["boost"]; hasBoost {
				return nil, false
			}
		}
		return &segQuery{kind: sqMatchAll}, true
	}
	if len(q) != 1 {
		return nil, false
	}
	for k, v := range q {
		switch k {
		case "term":
			obj, ok := v.(map[string]any)
			if !ok || len(obj) != 1 {
				return nil, false
			}
			for f, raw := range obj {
				resolved := mapping.ResolveAliasField(idx, f)
				ft := idx.FieldTypes[resolved]
				if ft != "keyword" && ft != "text" {
					return nil, false
				}
				val := raw
				if m, isMap := raw.(map[string]any); isMap {
					if _, b := m["boost"]; b {
						return nil, false
					}
					if _, ci := m["case_insensitive"]; ci {
						return nil, false
					}
					val = m["value"]
				}
				s, ok := jsonv.ScalarString(val)
				if !ok {
					return nil, false
				}
				return &segQuery{kind: sqTerm, field: resolved, value: s, isText: ft == "text"}, true
			}
		case "terms":
			obj, ok := v.(map[string]any)
			if !ok || len(obj) != 1 {
				return nil, false
			}
			for f, raw := range obj {
				resolved := mapping.ResolveAliasField(idx, f)
				ft := idx.FieldTypes[resolved]
				if ft != "keyword" && ft != "text" {
					return nil, false
				}
				arr, ok := raw.([]any)
				if !ok {
					return nil, false
				}
				vals := make([]string, 0, len(arr))
				for _, item := range arr {
					s, ok := jsonv.ScalarString(item)
					if !ok {
						return nil, false
					}
					vals = append(vals, s)
				}
				return &segQuery{kind: sqTerms, field: resolved, values: vals, isText: ft == "text"}, true
			}
		case "match":
			obj, ok := v.(map[string]any)
			if !ok || len(obj) != 1 {
				return nil, false
			}
			for f, raw := range obj {
				resolved := mapping.ResolveAliasField(idx, f)
				if idx.FieldTypes[resolved] != "text" {
					return nil, false
				}
				var qstr string
				andOp := false
				boost := 1.0
				switch tv := raw.(type) {
				case string:
					qstr = tv
				case map[string]any:
					for mk := range tv {
						if mk != "query" && mk != "operator" && mk != "boost" {
							return nil, false
						}
					}
					qs, ok := tv["query"].(string)
					if !ok {
						return nil, false
					}
					qstr = qs
					if op, ok := tv["operator"].(string); ok && strings.EqualFold(op, "and") {
						andOp = true
					}
					if b, ok := jsonv.ToFloat(tv["boost"]); ok {
						boost = b
					}
				default:
					return nil, false
				}
				qc := &QueryCtx{Idx: idx}
				aidx := mapping.AnalysisIndex(idx)
				saname := qc.searchAnalyzerName(resolved, nil)
				rawToks := analysis.Tokens(aidx, saname, qstr)
				toks := make([]string, len(rawToks))
				for i, tk := range rawToks {
					toks[i] = tk.Term
				}
				return &segQuery{kind: sqMatchText, field: resolved, tokens: toks, andOp: andOp, boost: boost}, true
			}
		case "range":
			obj, ok := v.(map[string]any)
			if !ok || len(obj) != 1 {
				return nil, false
			}
			for f, raw := range obj {
				resolved := mapping.ResolveAliasField(idx, f)
				ft := idx.FieldTypes[resolved]
				if !segIsNumericType(ft) || ft == "date" {
					return nil, false
				}
				m, ok := raw.(map[string]any)
				if !ok {
					return nil, false
				}
				sq := &segQuery{kind: sqRangeNum, field: resolved}
				if x, ok := jsonv.ToFloat(m["gte"]); ok {
					sq.gte = &x
				}
				if x, ok := jsonv.ToFloat(m["gt"]); ok {
					sq.gt = &x
				}
				if x, ok := jsonv.ToFloat(m["lte"]); ok {
					sq.lte = &x
				}
				if x, ok := jsonv.ToFloat(m["lt"]); ok {
					sq.lt = &x
				}
				return sq, true
			}
		case "bool":
			obj, ok := v.(map[string]any)
			if !ok {
				return nil, false
			}
			for bk := range obj {
				if bk != "must" && bk != "filter" && bk != "should" && bk != "must_not" {
					return nil, false
				}
			}
			parseList := func(key string) ([]*segQuery, bool) {
				raw, exists := obj[key]
				if !exists {
					return nil, true
				}
				var items []any
				if arr, ok := raw.([]any); ok {
					items = arr
				} else {
					items = []any{raw}
				}
				out := make([]*segQuery, 0, len(items))
				for _, it := range items {
					im, ok := it.(map[string]any)
					if !ok {
						return nil, false
					}
					sub, ok := parseSegQuery(idx, im)
					if !ok {
						return nil, false
					}
					out = append(out, sub)
				}
				return out, true
			}
			must, ok1 := parseList("must")
			filter, ok2 := parseList("filter")
			should, ok3 := parseList("should")
			mustNt, ok4 := parseList("must_not")
			if !ok1 || !ok2 || !ok3 || !ok4 {
				return nil, false
			}
			return &segQuery{kind: sqBool, must: must, filter: filter, should: should, mustNt: mustNt}, true
		}
	}
	return nil, false
}

func parseSegSorts(idx *model.Index, raw any) ([]segSortSpec, bool) {
	if raw == nil {
		return nil, true
	}
	var arr []any
	if a, ok := raw.([]any); ok {
		arr = a
	} else {
		arr = []any{raw}
	}
	out := make([]segSortSpec, 0, len(arr))
	for _, item := range arr {
		switch tv := item.(type) {
		case string:
			if tv == "_score" {
				out = append(out, segSortSpec{field: "_score", desc: true})
			} else if tv == "_doc" {
				out = append(out, segSortSpec{field: "_doc", desc: false, isInt: true})
			} else {
				res := mapping.ResolveAliasField(idx, tv)
				ft := idx.FieldTypes[res]
				if !segIsNumericType(ft) {
					return nil, false
				}
				out = append(out, segSortSpec{field: res, desc: false, isInt: segIsIntType(ft)})
			}
		case map[string]any:
			if len(tv) != 1 {
				return nil, false
			}
			for f, spec := range tv {
				desc := f == "_score"
				switch sv := spec.(type) {
				case string:
					desc = strings.EqualFold(sv, "desc")
				case map[string]any:
					for sk := range sv {
						if sk != "order" {
							return nil, false
						}
					}
					if o, ok := sv["order"].(string); ok {
						desc = strings.EqualFold(o, "desc")
					}
				default:
					return nil, false
				}
				if f == "_score" {
					out = append(out, segSortSpec{field: "_score", desc: desc})
				} else if f == "_doc" {
					out = append(out, segSortSpec{field: "_doc", desc: desc, isInt: true})
				} else {
					res := mapping.ResolveAliasField(idx, f)
					ft := idx.FieldTypes[res]
					if !segIsNumericType(ft) {
						return nil, false
					}
					out = append(out, segSortSpec{field: res, desc: desc, isInt: segIsIntType(ft)})
				}
			}
		default:
			return nil, false
		}
	}
	return out, true
}

func parseSegAggs(idx *model.Index, body map[string]any) ([]segAggSpec, bool) {
	raw := body["aggs"]
	if raw == nil {
		raw = body["aggregations"]
	}
	if raw == nil {
		return nil, true
	}
	obj, ok := raw.(map[string]any)
	if !ok {
		return nil, false
	}
	out := make([]segAggSpec, 0, len(obj))
	for name, dv := range obj {
		def, ok := dv.(map[string]any)
		if !ok || len(def) != 1 {
			return nil, false
		}
		for kind, bval := range def {
			bm, ok := bval.(map[string]any)
			if !ok {
				return nil, false
			}
			switch kind {
			case "terms":
				for k := range bm {
					if k != "field" && k != "size" {
						return nil, false
					}
				}
				fs, ok := bm["field"].(string)
				if !ok {
					return nil, false
				}
				field := mapping.ResolveAliasField(idx, fs)
				if idx.FieldTypes[field] != "keyword" {
					return nil, false
				}
				sz := 10
				if sv, ok := jsonv.ToFloat(bm["size"]); ok {
					sz = int(sv)
				}
				out = append(out, segAggSpec{name: name, kind: "terms", field: field, size: sz})
			case "cardinality":
				for k := range bm {
					if k != "field" && k != "precision_threshold" {
						return nil, false
					}
				}
				fs, ok := bm["field"].(string)
				if !ok {
					return nil, false
				}
				field := mapping.ResolveAliasField(idx, fs)
				if idx.FieldTypes[field] != "keyword" {
					return nil, false
				}
				out = append(out, segAggSpec{name: name, kind: "cardinality", field: field})
			case "histogram":
				for k := range bm {
					if k != "field" && k != "interval" && k != "min_doc_count" {
						return nil, false
					}
				}
				fs, ok := bm["field"].(string)
				if !ok {
					return nil, false
				}
				interval, ok := jsonv.ToFloat(bm["interval"])
				if !ok || interval <= 0 || math.IsNaN(interval) || math.IsInf(interval, 0) {
					return nil, false
				}
				field := mapping.ResolveAliasField(idx, fs)
				if !segIsNumericType(idx.FieldTypes[field]) {
					return nil, false
				}
				var mdc uint64
				if v, ok := jsonv.ToFloat(bm["min_doc_count"]); ok && v > 0 {
					mdc = uint64(v)
				}
				out = append(out, segAggSpec{name: name, kind: "histogram", field: field, interval: interval, minDocCount: mdc})
			case "avg", "min", "max", "sum", "stats", "value_count":
				if len(bm) != 1 {
					return nil, false
				}
				fs, ok := bm["field"].(string)
				if !ok {
					return nil, false
				}
				field := mapping.ResolveAliasField(idx, fs)
				if !segIsNumericType(idx.FieldTypes[field]) {
					return nil, false
				}
				out = append(out, segAggSpec{name: name, kind: kind, field: field})
			default:
				return nil, false
			}
		}
	}
	return out, true
}

type segMatch struct {
	doc   uint32
	score float64
}

type bm25Entry struct {
	idf   float64
	avgdl float64
}

func evalSegQuery(seg *model.DiskSegment, q *segQuery, needScore bool, bm25 map[string]bm25Entry) []segMatch {
	switch q.kind {
	case sqMatchAll:
		bits := seg.Live.Snapshot()
		out := make([]segMatch, 0, seg.Live.Count())
		for d := uint32(0); d < seg.Header.NumDocs; d++ {
			if model.SegBitIsSet(bits, d) {
				out = append(out, segMatch{d, 1.0})
			}
		}
		return out
	case sqTerm:
		fkey := "k\x01" + q.field
		if q.isText {
			fkey = "t\x01" + q.field
		}
		ps := seg.ReadPostings(fkey, q.value)
		out := make([]segMatch, len(ps))
		for i, p := range ps {
			out[i] = segMatch{uint32(p.Ord), 1.0}
		}
		return out
	case sqTerms:
		fkey := "k\x01" + q.field
		if q.isText {
			fkey = "t\x01" + q.field
		}
		var docs []uint32
		for _, v := range q.values {
			for _, p := range seg.ReadPostings(fkey, v) {
				docs = append(docs, uint32(p.Ord))
			}
		}
		sort.Slice(docs, func(i, j int) bool { return docs[i] < docs[j] })
		out := make([]segMatch, 0, len(docs))
		for i, d := range docs {
			if i == 0 || d != docs[i-1] {
				out = append(out, segMatch{d, 1.0})
			}
		}
		return out
	case sqMatchText:
		if len(q.tokens) == 0 {
			return nil
		}
		fkey := "t\x01" + q.field
		type tokCount struct {
			term string
			mult float64
		}
		var uniq []tokCount
		for _, t := range q.tokens {
			found := false
			for i := range uniq {
				if uniq[i].term == t {
					uniq[i].mult++
					found = true
					break
				}
			}
			if !found {
				uniq = append(uniq, tokCount{t, 1})
			}
		}
		type pList struct {
			term string
			mult float64
			ps   []model.TextTermPosting
		}
		lists := make([]pList, 0, len(uniq))
		for _, tc := range uniq {
			ps := seg.ReadPostings(fkey, tc.term)
			if q.andOp && len(ps) == 0 {
				return nil
			}
			if len(ps) > 0 {
				lists = append(lists, pList{tc.term, tc.mult, ps})
			}
		}
		if len(lists) == 0 {
			return nil
		}
		if len(lists) == 1 {
			pl := lists[0]
			out := make([]segMatch, len(pl.ps))
			if !needScore {
				for i, p := range pl.ps {
					out[i] = segMatch{uint32(p.Ord), 1.0}
				}
				return out
			}
			st := bm25[q.field+"\x00"+pl.term]
			for i, p := range pl.ps {
				dl := float64(seg.ReadDocLen(fkey, uint32(p.Ord)))
				tf := float64(p.TF)
				s := st.idf * (tf / (tf + 1.2*(0.25+0.75*dl/st.avgdl))) * pl.mult * q.boost
				out[i] = segMatch{uint32(p.Ord), s}
			}
			return out
		}
		type accVal struct {
			cnt   int
			score float64
		}
		acc := make(map[uint32]accVal)
		for _, pl := range lists {
			st := bm25[q.field+"\x00"+pl.term]
			for _, p := range pl.ps {
				d := uint32(p.Ord)
				s := 1.0
				if needScore {
					dl := float64(seg.ReadDocLen(fkey, d))
					tf := float64(p.TF)
					s = st.idf * (tf / (tf + 1.2*(0.25+0.75*dl/st.avgdl))) * pl.mult * q.boost
				}
				cur := acc[d]
				cur.cnt++
				cur.score += s
				acc[d] = cur
			}
		}
		out := make([]segMatch, 0, len(acc))
		for d, a := range acc {
			if !q.andOp || a.cnt == len(lists) {
				out = append(out, segMatch{d, a.score})
			}
		}
		sort.Slice(out, func(i, j int) bool { return out[i].doc < out[j].doc })
		return out
	case sqRangeNum:
		if _, ok := seg.Header.NumFields[q.field]; !ok {
			return nil
		}
		bits := seg.Live.Snapshot()
		n := int(seg.Header.NumDocs)
		var out []segMatch
		var raw []byte
		var vals []float64
		for st := 0; st < n; st += 8192 {
			cnt := n - st
			if cnt > 8192 {
				cnt = 8192
			}
			seg.ReadNumChunk(q.field, uint32(st), cnt, &raw, &vals)
			for j, v := range vals {
				d := uint32(st + j)
				if math.IsNaN(v) || !model.SegBitIsSet(bits, d) {
					continue
				}
				if q.gte != nil && v < *q.gte {
					continue
				}
				if q.gt != nil && v <= *q.gt {
					continue
				}
				if q.lte != nil && v > *q.lte {
					continue
				}
				if q.lt != nil && v >= *q.lt {
					continue
				}
				out = append(out, segMatch{d, 1.0})
			}
		}
		return out
	case sqBool:
		intersect := func(a, b []segMatch, addScore bool) []segMatch {
			res := make([]segMatch, 0, min(len(a), len(b)))
			i, j := 0, 0
			for i < len(a) && j < len(b) {
				if a[i].doc == b[j].doc {
					sc := a[i].score
					if addScore {
						sc += b[j].score
					}
					res = append(res, segMatch{a[i].doc, sc})
					i++
					j++
				} else if a[i].doc < b[j].doc {
					i++
				} else {
					j++
				}
			}
			return res
		}
		var cur []segMatch
		hasCur := false
		for _, m := range q.must {
			sub := evalSegQuery(seg, m, needScore, bm25)
			if !hasCur {
				cur, hasCur = sub, true
			} else {
				cur = intersect(cur, sub, needScore)
			}
		}
		for _, f := range q.filter {
			sub := evalSegQuery(seg, f, false, bm25)
			if !hasCur {
				for i := range sub {
					sub[i].score = 0
				}
				cur, hasCur = sub, true
			} else {
				cur = intersect(cur, sub, false)
			}
		}
		if len(q.should) > 0 {
			u := make(map[uint32]float64)
			for _, s := range q.should {
				for _, m := range evalSegQuery(seg, s, needScore, bm25) {
					u[m.doc] += m.score
				}
			}
			if !hasCur {
				cur = make([]segMatch, 0, len(u))
				for d, sc := range u {
					cur = append(cur, segMatch{d, sc})
				}
				sort.Slice(cur, func(i, j int) bool { return cur[i].doc < cur[j].doc })
				hasCur = true
			} else {
				for i := range cur {
					cur[i].score += u[cur[i].doc]
				}
			}
		}
		if !hasCur {
			cur = evalSegQuery(seg, &segQuery{kind: sqMatchAll}, false, bm25)
		}
		if len(q.mustNt) > 0 && len(cur) > 0 {
			banned := make(map[uint32]struct{})
			for _, mn := range q.mustNt {
				for _, m := range evalSegQuery(seg, mn, false, bm25) {
					banned[m.doc] = struct{}{}
				}
			}
			kept := cur[:0]
			for _, m := range cur {
				if _, bad := banned[m.doc]; !bad {
					kept = append(kept, m)
				}
			}
			cur = kept
		}
		return cur
	}
	return nil
}

type segTopHit struct {
	keys   []float64
	segIdx int
	docID  uint32
	score  float64
}

func cmpSegHit(a, b segTopHit, sorts []segSortSpec) int {
	for i, spec := range sorts {
		av, bv := a.keys[i], b.keys[i]
		if av != bv {
			if spec.desc {
				if av > bv {
					return -1
				}
				return 1
			}
			if av < bv {
				return -1
			}
			return 1
		}
	}
	if a.segIdx != b.segIdx {
		if a.segIdx < b.segIdx {
			return -1
		}
		return 1
	}
	if a.docID < b.docID {
		return -1
	}
	if a.docID > b.docID {
		return 1
	}
	return 0
}

type segHitHeap struct {
	items []segTopHit
	sorts []segSortSpec
}

func (h segHitHeap) Len() int { return len(h.items) }
func (h segHitHeap) Less(i, j int) bool {
	// Max-heap by worst element so Pop evicts the worst hit
	return cmpSegHit(h.items[i], h.items[j], h.sorts) > 0
}
func (h segHitHeap) Swap(i, j int) { h.items[i], h.items[j] = h.items[j], h.items[i] }
func (h *segHitHeap) Push(x any)   { h.items = append(h.items, x.(segTopHit)) }
func (h *segHitHeap) Pop() any {
	old := h.items
	n := len(old)
	x := old[n-1]
	h.items = old[:n-1]
	return x
}

func collectSegBM25Terms(q *segQuery, out map[string][2]string) {
	switch q.kind {
	case sqMatchText:
		for _, t := range q.tokens {
			out[q.field+"\x00"+t] = [2]string{q.field, t}
		}
	case sqBool:
		for _, c := range q.must {
			collectSegBM25Terms(c, out)
		}
		for _, c := range q.should {
			collectSegBM25Terms(c, out)
		}
	}
}

// TrySearchSegments runs a fast disk-backed search over immutable segments when
// all documents of idx live in disk segments.
func TrySearchSegments(idx *model.Index, body map[string]any, from, size, trackTotalCap int, sourceEnabled bool) (map[string]any, bool) {
	if idx.Segments == nil || idx.Segments.IsEmpty() || len(idx.Docs) != len(idx.Pending) || idx.HasStale() {
		return nil, false
	}
	for k := range body {
		switch k {
		case "query", "from", "size", "sort", "aggs", "aggregations", "_source", "track_total_hits", "track_scores", "timeout":
		default:
			return nil, false
		}
	}
	if sv, ok := body["_source"]; ok {
		if _, isBool := sv.(bool); !isBool {
			return nil, false
		}
	}
	var qMap map[string]any
	if qRaw, ok := body["query"]; ok && qRaw != nil {
		qm, ok := qRaw.(map[string]any)
		if !ok {
			return nil, false
		}
		qMap = qm
	}
	segQ, ok := parseSegQuery(idx, qMap)
	if !ok {
		return nil, false
	}
	sorts, ok := parseSegSorts(idx, body["sort"])
	if !ok {
		return nil, false
	}
	aggs, ok := parseSegAggs(idx, body)
	if !ok {
		return nil, false
	}

	visSegs := idx.Segments.VisibleSegments()
	hasExplicitSort := len(sorts) > 0
	trackScores, _ := body["track_scores"].(bool)
	if !hasExplicitSort {
		sorts = []segSortSpec{{field: "_score", desc: true}}
	}
	needScore := trackScores
	for _, s := range sorts {
		if s.field == "_score" {
			needScore = true
		}
	}

	// Instant O(segments) count for match_all + size == 0 + no aggs
	if segQ.kind == sqMatchAll && size == 0 && len(aggs) == 0 {
		total := idx.Segments.VisibleLiveCount()
		totVal, totRel := total, "eq"
		if trackTotalCap >= 0 && total > trackTotalCap {
			totVal, totRel = trackTotalCap, "gte"
		}
		return map[string]any{
			"took":      0,
			"timed_out": false,
			"_shards":   map[string]any{"total": idx.NumShards(), "successful": idx.NumShards(), "skipped": 0, "failed": 0},
			"hits": map[string]any{
				"total":     map[string]any{"value": totVal, "relation": totRel},
				"max_score": nil,
				"hits":      []any{},
			},
		}, true
	}

	bm25 := map[string]bm25Entry{}
	if needScore {
		terms := map[string][2]string{}
		collectSegBM25Terms(segQ, terms)
		for key, ft := range terms {
			fkey := "t\x01" + ft[0]
			var nDocs, sumDL, df uint64
			for _, seg := range visSegs {
				if meta, ok := seg.Header.InvFields[fkey]; ok {
					nDocs += meta.DocsWith
					sumDL += meta.SumLen
					if segDF, _, _, found := seg.LookupTerm(fkey, ft[1]); found {
						df += uint64(segDF)
					}
				}
			}
			nf := float64(nDocs)
			if nf < 1 {
				nf = 1
			}
			avgdl := 1.0
			if nDocs > 0 {
				avgdl = float64(sumDL) / nf
			}
			idf := math.Log(1.0 + (float64(nDocs)-float64(df)+0.5)/(float64(df)+0.5))
			bm25[key] = bm25Entry{idf: idf, avgdl: avgdl}
		}
	}

	kLimit := from + size
	hh := &segHitHeap{sorts: sorts}
	heap.Init(hh)
	totalHits := 0
	hasMaxScore := false
	maxScore := 0.0

	termAggs := make([]map[string]uint64, len(aggs))
	histAggs := make([]map[int64]uint64, len(aggs))
	type metricAcc struct {
		cnt      uint64
		sum, min, max float64
	}
	metricAggs := make([]metricAcc, len(aggs))
	for i := range aggs {
		termAggs[i] = map[string]uint64{}
		histAggs[i] = map[int64]uint64{}
		metricAggs[i] = metricAcc{min: math.Inf(1), max: math.Inf(-1)}
	}

	type segPartial struct {
		totalHits   int
		hasMaxScore bool
		maxScore    float64
		items       []segTopHit
		termAggs    []map[string]uint64
		histAggs    []map[int64]uint64
		metricAggs  []metricAcc
	}
	evalOneSeg := func(segIdx int, seg *model.DiskSegment) segPartial {
		var p segPartial
		matches := evalSegQuery(seg, segQ, needScore, bm25)
		if len(matches) == 0 {
			return p
		}
		p.totalHits = len(matches)

		if len(aggs) > 0 {
			p.termAggs = make([]map[string]uint64, len(aggs))
			p.histAggs = make([]map[int64]uint64, len(aggs))
			p.metricAggs = make([]metricAcc, len(aggs))
			for i := range aggs {
				p.termAggs[i] = map[string]uint64{}
				p.histAggs[i] = map[int64]uint64{}
				p.metricAggs[i] = metricAcc{min: math.Inf(1), max: math.Inf(-1)}
			}
			docIDs := make([]uint32, len(matches))
			for i, m := range matches {
				docIDs[i] = m.doc
			}
			for ai, agg := range aggs {
				if agg.kind == "terms" || agg.kind == "cardinality" {
					seg.AggKwTerms(agg.field, docIDs, p.termAggs[ai])
				} else if agg.kind == "histogram" {
					hm := p.histAggs[ai]
					var rawBuf []byte
					var vals []float64
					const chunkDocs = uint32(8192)
					ws, we := ^uint32(0), uint32(0)
					inv := agg.interval
					for _, d := range docIDs {
						if d < ws || d >= we {
							ws = (d / chunkDocs) * chunkDocs
							we = ws + chunkDocs
							if we > seg.Header.NumDocs {
								we = seg.Header.NumDocs
							}
							if !seg.ReadNumChunk(agg.field, ws, int(we-ws), &rawBuf, &vals) {
								vals = nil
							}
						}
						if int(d-ws) < len(vals) {
							v := vals[d-ws]
							if !math.IsNaN(v) {
								b := int64(math.Floor(v / inv))
								hm[b]++
							}
						}
					}
				} else {
					acc := &p.metricAggs[ai]
					var rawBuf []byte
					var vals []float64
					const chunkDocs = uint32(8192)
					ws, we := ^uint32(0), uint32(0)
					for _, d := range docIDs {
						if d < ws || d >= we {
							ws = (d / chunkDocs) * chunkDocs
							we = ws + chunkDocs
							if we > seg.Header.NumDocs {
								we = seg.Header.NumDocs
							}
							if !seg.ReadNumChunk(agg.field, ws, int(we-ws), &rawBuf, &vals) {
								vals = nil
							}
						}
						if int(d-ws) < len(vals) {
							v := vals[d-ws]
							if !math.IsNaN(v) {
								acc.cnt++
								acc.sum += v
								if v < acc.min {
									acc.min = v
								}
								if v > acc.max {
									acc.max = v
								}
							}
						}
					}
				}
			}
		}

		if kLimit > 0 {
			lhh := &segHitHeap{sorts: sorts}
			heap.Init(lhh)
			const chunkDocs = uint32(8192)
			numSorts := len(sorts)
			colRaw := make([][]byte, numSorts)
			colVals := make([][]float64, numSorts)
			colWS := make([]uint32, numSorts)
			colWE := make([]uint32, numSorts)
			for i := range colWS {
				colWS[i] = ^uint32(0)
			}
			readKey := func(si int, spec segSortSpec, docID uint32, score float64) float64 {
				if spec.field == "_score" {
					return score
				}
				if spec.field == "_doc" {
					return float64(docID)
				}
				if docID < colWS[si] || docID >= colWE[si] {
					ws := (docID / chunkDocs) * chunkDocs
					we := ws + chunkDocs
					if we > seg.Header.NumDocs {
						we = seg.Header.NumDocs
					}
					if !seg.ReadNumChunk(spec.field, ws, int(we-ws), &colRaw[si], &colVals[si]) {
						colVals[si] = nil
					}
					colWS[si], colWE[si] = ws, we
				}
				rel := int(docID - colWS[si])
				if rel < len(colVals[si]) {
					v := colVals[si][rel]
					if !math.IsNaN(v) {
						return v
					}
				}
				if spec.desc {
					return math.Inf(-1)
				}
				return math.Inf(1)
			}

			for _, m := range matches {
				if needScore && (!p.hasMaxScore || m.score > p.maxScore) {
					p.maxScore = m.score
					p.hasMaxScore = true
				}
				k0 := readKey(0, sorts[0], m.doc, m.score)
				if lhh.Len() >= kLimit {
					worst0 := lhh.items[0].keys[0]
					if sorts[0].desc {
						if k0 < worst0 {
							continue
						}
					} else {
						if k0 > worst0 {
							continue
						}
					}
				}
				keys := make([]float64, numSorts)
				keys[0] = k0
				for si := 1; si < numSorts; si++ {
					keys[si] = readKey(si, sorts[si], m.doc, m.score)
				}
				cand := segTopHit{keys: keys, segIdx: segIdx, docID: m.doc, score: m.score}
				if lhh.Len() < kLimit {
					heap.Push(lhh, cand)
				} else if cmpSegHit(cand, lhh.items[0], sorts) < 0 {
					lhh.items[0] = cand
					heap.Fix(lhh, 0)
				}
			}
			p.items = lhh.items
		}
		return p
	}

	partials := make([]segPartial, len(visSegs))
	if len(visSegs) >= 2 {
		var wg sync.WaitGroup
		for i, seg := range visSegs {
			wg.Add(1)
			go func(si int, sg *model.DiskSegment) {
				defer wg.Done()
				partials[si] = evalOneSeg(si, sg)
			}(i, seg)
		}
		wg.Wait()
	} else {
		for i, seg := range visSegs {
			partials[i] = evalOneSeg(i, seg)
		}
	}

	for _, p := range partials {
		totalHits += p.totalHits
		if p.hasMaxScore && (!hasMaxScore || p.maxScore > maxScore) {
			maxScore = p.maxScore
			hasMaxScore = true
		}
		for _, cand := range p.items {
			if hh.Len() < kLimit {
				heap.Push(hh, cand)
			} else if cmpSegHit(cand, hh.items[0], sorts) < 0 {
				hh.items[0] = cand
				heap.Fix(hh, 0)
			}
		}
		for ai := range p.termAggs {
			for k, c := range p.termAggs[ai] {
				termAggs[ai][k] += c
			}
		}
		for ai := range p.histAggs {
			for k, c := range p.histAggs[ai] {
				histAggs[ai][k] += c
			}
		}
		for ai := range p.metricAggs {
			if p.metricAggs[ai].cnt > 0 {
				acc := &metricAggs[ai]
				acc.cnt += p.metricAggs[ai].cnt
				acc.sum += p.metricAggs[ai].sum
				if p.metricAggs[ai].min < acc.min {
					acc.min = p.metricAggs[ai].min
				}
				if p.metricAggs[ai].max > acc.max {
					acc.max = p.metricAggs[ai].max
				}
			}
		}
	}

	winners := hh.items
	sort.Slice(winners, func(i, j int) bool { return cmpSegHit(winners[i], winners[j], sorts) < 0 })
	var page []segTopHit
	if from < len(winners) {
		end := from + size
		if end > len(winners) {
			end = len(winners)
		}
		page = winners[from:end]
	}

	wantSource := sourceEnabled && idx.SourceEnabled()
	if sv, ok := body["_source"].(bool); ok {
		wantSource = wantSource && sv
	}

	hitsOut := make([]any, 0, len(page))
	for _, h := range page {
		seg := visSegs[h.segIdx]
		id, _ := seg.ReadID(h.docID)
		hit := map[string]any{
			"_index": idx.Name,
			"_id":    id,
		}
		if hasExplicitSort && !trackScores {
			hit["_score"] = nil
		} else {
			hit["_score"] = h.score
		}
		if wantSource {
			if raw, err := seg.ReadSourceBytes(h.docID); err == nil && len(raw) > 0 {
				hit["_source"] = ojson.Verbatim(raw)
			}
		}
		if hasExplicitSort {
			sv := make([]any, len(sorts))
			for i, spec := range sorts {
				v := h.keys[i]
				if math.IsInf(v, 0) || math.IsNaN(v) {
					sv[i] = nil
				} else if spec.isInt {
					sv[i] = int64(v)
				} else {
					sv[i] = v
				}
			}
			hit["sort"] = sv
		}
		hitsOut = append(hitsOut, hit)
	}

	totVal, totRel := totalHits, "eq"
	if trackTotalCap >= 0 && totalHits > trackTotalCap {
		totVal, totRel = trackTotalCap, "gte"
	}
	var maxScoreOut any
	if !hasExplicitSort || trackScores {
		if hasMaxScore && totalHits > 0 && size > 0 {
			maxScoreOut = maxScore
		}
	}

	resp := map[string]any{
		"took":      1,
		"timed_out": false,
		"_shards":   map[string]any{"total": idx.NumShards(), "successful": idx.NumShards(), "skipped": 0, "failed": 0},
		"hits": map[string]any{
			"total":     map[string]any{"value": totVal, "relation": totRel},
			"max_score": maxScoreOut,
			"hits":      hitsOut,
		},
	}

	if len(aggs) > 0 {
		aggsOut := map[string]any{}
		for ai, agg := range aggs {
			if agg.kind == "terms" {
				type kv struct {
					k string
					c uint64
				}
				pairs := make([]kv, 0, len(termAggs[ai]))
				for k, c := range termAggs[ai] {
					pairs = append(pairs, kv{k, c})
				}
				sort.Slice(pairs, func(i, j int) bool {
					if pairs[i].c != pairs[j].c {
						return pairs[i].c > pairs[j].c
					}
					return pairs[i].k < pairs[j].k
				})
				var other uint64
				if len(pairs) > agg.size {
					for _, p := range pairs[agg.size:] {
						other += p.c
					}
					pairs = pairs[:agg.size]
				}
				buckets := make([]any, len(pairs))
				for i, p := range pairs {
					buckets[i] = map[string]any{"key": p.k, "doc_count": p.c}
				}
				aggsOut[agg.name] = map[string]any{
					"doc_count_error_upper_bound": 0,
					"sum_other_doc_count":         other,
					"buckets":                     buckets,
				}
			} else if agg.kind == "cardinality" {
				aggsOut[agg.name] = map[string]any{"value": len(termAggs[ai])}
			} else if agg.kind == "histogram" {
				hm := histAggs[ai]
				buckets := []any{}
				if len(hm) > 0 {
					var minB, maxB int64
					first := true
					for b := range hm {
						if first || b < minB {
							minB = b
						}
						if first || b > maxB {
							maxB = b
						}
						first = false
					}
					if agg.minDocCount == 0 && maxB-minB <= 100000 {
						for b := minB; b <= maxB; b++ {
							buckets = append(buckets, map[string]any{
								"key":       float64(b) * agg.interval,
								"doc_count": hm[b],
							})
						}
					} else {
						keys := make([]int64, 0, len(hm))
						for b, c := range hm {
							if c >= agg.minDocCount {
								keys = append(keys, b)
							}
						}
						sort.Slice(keys, func(i, j int) bool { return keys[i] < keys[j] })
						for _, b := range keys {
							buckets = append(buckets, map[string]any{
								"key":       float64(b) * agg.interval,
								"doc_count": hm[b],
							})
						}
					}
				}
				aggsOut[agg.name] = map[string]any{"buckets": buckets}
			} else {
				acc := metricAggs[ai]
				switch agg.kind {
				case "value_count":
					aggsOut[agg.name] = map[string]any{"value": acc.cnt}
				case "sum":
					aggsOut[agg.name] = map[string]any{"value": acc.sum}
				case "avg":
					if acc.cnt > 0 {
						aggsOut[agg.name] = map[string]any{"value": acc.sum / float64(acc.cnt)}
					} else {
						aggsOut[agg.name] = map[string]any{"value": nil}
					}
				case "min":
					if acc.cnt > 0 {
						aggsOut[agg.name] = map[string]any{"value": acc.min}
					} else {
						aggsOut[agg.name] = map[string]any{"value": nil}
					}
				case "max":
					if acc.cnt > 0 {
						aggsOut[agg.name] = map[string]any{"value": acc.max}
					} else {
						aggsOut[agg.name] = map[string]any{"value": nil}
					}
				case "stats":
					var avgV, minV, maxV any
					if acc.cnt > 0 {
						avgV = acc.sum / float64(acc.cnt)
						minV = acc.min
						maxV = acc.max
					}
					aggsOut[agg.name] = map[string]any{
						"count": acc.cnt, "min": minV, "max": maxV, "avg": avgV, "sum": acc.sum,
					}
				}
			}
		}
		resp["aggregations"] = aggsOut
	}
	return resp, true
}
