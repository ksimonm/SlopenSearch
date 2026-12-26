package search

import (
	"fmt"
	"sort"
	"strings"

	"slopensearch/internal/apierr"
	"slopensearch/internal/jsonv"
	"slopensearch/internal/mapping"
	"slopensearch/internal/model"
)

var knownClauses = map[string]bool{
	"match_all": true, "match_none": true, "match": true, "term": true, "terms": true,
	"ids": true, "range": true, "exists": true, "prefix": true, "wildcard": true,
	"regexp": true, "fuzzy": true, "match_phrase": true, "match_phrase_prefix": true,
	"match_bool_prefix": true, "multi_match": true, "bool": true, "constant_score": true,
	"dis_max": true, "boosting": true, "nested": true, "has_child": true, "has_parent": true,
	"parent_id":    true,
	"geo_distance": true, "geo_bounding_box": true, "geo_polygon": true, "geo_shape": true, "script": true,
	"script_score": true, "function_score": true, "query_string": true,
	"simple_query_string": true, "combined_fields": true, "more_like_this": true,
	"rank_feature": true, "distance_feature": true, "wrapper": true, "percolate": true,
	"terms_set": true, "span_term": true, "span_near": true, "span_or": true,
	"span_first": true, "span_not": true, "span_containing": true, "span_within": true,
	"span_multi": true, "field_masking_span": true, "intervals": true,
	"random_score": true, "knn": true, "hybrid": true,
}

// ValidateQuery checks a query against the mappings of idx before any
// document is evaluated (the shard-level parse errors).
func ValidateQuery(idx *model.Index, query map[string]any) *apierr.Error {
	for clause, raw := range query {
		if !knownClauses[clause] {
			return &apierr.Error{Type: "parsing_exception", Status: 400,
				Reason: "unknown query [" + clause + "]", Clause: clause}
		}
		switch clause {
		case "term":
			if err := knnTermCheck(idx, raw); err != nil {
				return err
			}
			if err := validateTermQuery(idx, raw); err != nil {
				return err
			}
		case "knn":
			if err := validateKnnQuery(idx, raw); err != nil {
				return err
			}
		case "terms":
			if err := validateTermsQuery(raw); err != nil {
				return err
			}
		case "range":
			if err := validateRangeQuery(idx, raw); err != nil {
				return err
			}
		case "prefix", "wildcard", "regexp":
			if m, ok := raw.(map[string]any); ok {
				if _, _, has := singleEntry(m); !has {
					return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
						Reason:   "field name is null or empty",
						ForceTop: true}
				}
			}
		case "fuzzy":
			if m, ok := raw.(map[string]any); ok {
				if _, _, has := singleEntry(m); !has {
					return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
						Reason:   "field name cannot be null or empty",
						ForceTop: true}
				}
			}
		case "bool":
			if bm, ok := raw.(map[string]any); ok {
				for _, key := range []string{"must", "should", "filter", "must_not"} {
					for _, q := range AsQueryList(bm[key]) {
						if err := validateNestedQuery(idx, q); err != nil {
							return err
						}
					}
				}
			}
		case "constant_score":
			if bm, ok := raw.(map[string]any); ok {
				if err := validateNestedQuery(idx, bm["filter"]); err != nil {
					return err
				}
			}
		case "ids":
			if bm, ok := raw.(map[string]any); ok {
				if v, has := bm["values"]; has && v != nil {
					switch v.(type) {
					case []any, string:
					default:
						tok := "VALUE_NUMBER"
						switch v.(type) {
						case map[string]any:
							tok = "START_OBJECT"
						case bool:
							tok = "VALUE_BOOLEAN"
						}
						return &apierr.Error{Type: "parsing_exception", Status: 400,
							Reason: "[ids] values doesn't support values of type: " + tok,
							Clause: "values", NoCausedBy: true}
					}
				}
			}
		case "dis_max":
			if bm, ok := raw.(map[string]any); ok {
				if tb, has := bm["tie_breaker"]; has && tb != nil {
					if _, ok := jsonv.ToFloat(tb); !ok {
						return &apierr.Error{Type: "number_format_exception", Status: 400,
							Reason:   fmt.Sprintf("For input string: %q", mapping.PreviewValue(tb)),
							ForceTop: true}
					}
				}
				queries := AsQueryList(bm["queries"])
				if len(queries) == 0 {
					return &apierr.Error{Type: "parsing_exception", Status: 400, Clause: "queries",
						NoCausedBy: true,
						Reason:     "[_na] query malformed, must start with start_object"}
				}
				for _, q := range queries {
					if err := validateNestedQuery(idx, q); err != nil {
						return err
					}
				}
			}
		case "match_all":
			if bm, ok := raw.(map[string]any); ok {
				for k := range bm {
					if k != "boost" && k != "_name" {
						return &apierr.Error{Type: "parsing_exception", Status: 400,
							Reason: "[match_all] unknown field [" + k + "]",
							Clause: k, NoCausedBy: true}
					}
				}
			}
		case "match_none":
			if bm, ok := raw.(map[string]any); ok {
				for k := range bm {
					if k != "boost" && k != "_name" {
						return &apierr.Error{Type: "parsing_exception", Status: 400,
							Reason: "[match_none] query does not support [" + k + "]",
							Clause: k, NoCausedBy: true}
					}
				}
			}
		case "exists":
			if bm, ok := raw.(map[string]any); ok {
				for k := range bm {
					if k != "field" && k != "boost" && k != "_name" {
						return &apierr.Error{Type: "parsing_exception", Status: 400,
							Reason: "[exists] query does not support [" + k + "]",
							Clause: k, NoCausedBy: true}
					}
				}
				if f, ok := bm["field"].(string); !ok || f == "" {
					return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
						Reason:   "field name is null or empty",
						ForceTop: true}
				}
			}
		case "geo_distance":
			if bm, ok := raw.(map[string]any); ok {
				if dtRaw, has := bm["distance_type"]; has && dtRaw != nil {
					dt, _ := dtRaw.(string)
					switch strings.ToLower(dt) {
					case "arc", "plane":
					default:
						return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
							Reason:   "No geo distance for [" + mapping.PreviewValue(dtRaw) + "]",
							ForceTop: true}
					}
				}
			}
		case "boosting":
			if bm, ok := raw.(map[string]any); ok {
				if _, has := bm["positive"]; !has {
					return &apierr.Error{Type: "parsing_exception", Status: 400, Clause: "boosting",
						NoCausedBy: true,
						Reason:     "[boosting] query requires 'positive' query to be set'"}
				}
				if _, has := bm["negative"]; !has {
					return &apierr.Error{Type: "parsing_exception", Status: 400, Clause: "boosting",
						NoCausedBy: true,
						Reason:     "[boosting] query requires 'negative' query to be set'"}
				}
				nb, has := bm["negative_boost"]
				nbVal, nbOK := jsonv.ToFloat(nb)
				if !has || (nbOK && nbVal < 0) {
					return &apierr.Error{Type: "parsing_exception", Status: 400, Clause: "boosting",
						NoCausedBy: true,
						Reason:     "[boosting] query requires 'negative_boost' to be set to be a positive value'"}
				}
				for _, key := range []string{"positive", "negative"} {
					if err := validateNestedQuery(idx, bm[key]); err != nil {
						return err
					}
				}
			}
		case "more_like_this":
			if bm, ok := raw.(map[string]any); ok {
				if _, has := bm["like"]; !has {
					return &apierr.Error{Type: "parsing_exception", Status: 400,
						Reason: "more_like_this requires 'like' to be specified",
						Clause: "more_like_this", ClauseEnd: true, NoCausedBy: true}
				}
				if mq, has := bm["max_query_terms"]; has && mq != nil {
					if f, ok := jsonv.ToFloat(mq); ok && int(f) <= 0 {
						return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
							Reason: "requires 'maxQueryTerms' to be greater than 0", ForceTop: true}
					}
				}
			}
		case "combined_fields":
			if bm, ok := raw.(map[string]any); ok {
				if v, has := bm["query"]; !has || v == nil {
					return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
						Reason: "Required [query]", ForceTop: true}
				}
			}
		case "query_string":
			if bm, ok := raw.(map[string]any); ok {
				if _, has := bm["query"]; !has {
					return &apierr.Error{Type: "parsing_exception", Status: 400,
						Reason: "[query_string] must be provided with a [query]",
						Clause: "query_string", NoCausedBy: true}
				}
			}
		case "simple_query_string":
			if bm, ok := raw.(map[string]any); ok {
				if _, has := bm["query"]; !has {
					return &apierr.Error{Type: "parsing_exception", Status: 400,
						Reason: "[simple_query_string] query text missing",
						Clause: "simple_query_string", NoCausedBy: true}
				}
			}
		case "multi_match":
			if bm, ok := raw.(map[string]any); ok {
				if v, has := bm["query"]; !has || v == nil {
					return &apierr.Error{Type: "parsing_exception", Status: 400,
						Reason: "No text specified for multi_match query",
						Clause: "multi_match", NoCausedBy: true}
				}
			}
		case "function_score":
			if err := validateFunctionScore(idx, raw); err != nil {
				return err
			}
			if bm, ok := raw.(map[string]any); ok {
				if err := validateNestedQuery(idx, bm["query"]); err != nil {
					return err
				}
			}
		case "percolate":
			if bm, ok := raw.(map[string]any); ok {
				field := percolateFieldName(bm)
				def, mapped := mapping.FieldDef(idx, field)
				ftype := ""
				if mapped {
					ftype, _ = def["type"].(string)
				}
				if ftype != "percolator" {
					if ftype == "" {
						ftype = "object"
					}
					return matchShardError(
						fmt.Sprintf("expected field [%s] to be of type [percolator], but is of type [%s]", field, ftype))
				}
			}
		case "nested":
			if bm, ok := raw.(map[string]any); ok {
				if p, _ := bm["path"].(string); p == "" {
					return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
						Reason: "[nested] requires 'path' field", ForceTop: true}
				}
				if bm["query"] == nil {
					return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
						Reason: "[nested] requires 'query' field", ForceTop: true}
				}
				if smRaw, has := bm["score_mode"]; has && smRaw != nil {
					sm, _ := smRaw.(string)
					switch strings.ToLower(sm) {
					case "avg", "sum", "min", "max", "none":
					default:
						return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
							Reason: "No score mode for child query [" + mapping.PreviewValue(smRaw) + "] found", ForceTop: true}
					}
				}
				if err := validateNestedQuery(idx, bm["query"]); err != nil {
					return err
				}
			}
		case "script":
			if bm, ok := raw.(map[string]any); ok {
				if bm["script"] == nil {
					return &apierr.Error{Type: "parsing_exception", Status: 400,
						Reason: "script must be provided with a [script] filter",
						Clause: "script", NoCausedBy: true}
				}
			}
		case "script_score":
			if bm, ok := raw.(map[string]any); ok {
				if bm["query"] == nil {
					return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
						Reason: "Required [query]", ForceTop: true}
				}
				if bm["script"] == nil {
					return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
						Reason: "Required [script]", ForceTop: true}
				}
				if err := validateNestedQuery(idx, bm["query"]); err != nil {
					return err
				}
			}
		case "distance_feature", "rank_feature":
			if bm, ok := raw.(map[string]any); ok {
				if f, _ := bm["field"].(string); f == "" {
					return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
						Reason: "Required [field]", ForceTop: true}
				}
			}
		case "has_child", "has_parent", "wrapper":
			if bm, ok := raw.(map[string]any); ok {
				if err := validateNestedQuery(idx, bm["query"]); err != nil {
					return err
				}
			}
		case "span_term":
			if m, ok := raw.(map[string]any); ok {
				if _, _, has := singleEntry(m); !has {
					return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
						Reason: "field name is null or empty", ForceTop: true}
				}
			}
		case "span_or":
			if bm, ok := raw.(map[string]any); ok {
				clauses := AsQueryList(bm["clauses"])
				if len(clauses) == 0 {
					return &apierr.Error{Type: "parsing_exception", Status: 400,
						Reason: "span_or must include [clauses]", Clause: "span_or", NoCausedBy: true}
				}
				for _, q := range clauses {
					if err := validateNestedQuery(idx, q); err != nil {
						return err
					}
				}
			}
		case "span_near":
			if bm, ok := raw.(map[string]any); ok {
				for _, q := range AsQueryList(bm["clauses"]) {
					if err := validateNestedQuery(idx, q); err != nil {
						return err
					}
				}
			}
		case "span_not", "span_containing", "span_within":
			if bm, ok := raw.(map[string]any); ok {
				for _, key := range []string{"include", "exclude", "little", "big"} {
					if err := validateNestedQuery(idx, bm[key]); err != nil {
						return err
					}
				}
			}
		case "span_multi", "field_masking_span":
			if bm, ok := raw.(map[string]any); ok {
				if err := validateNestedQuery(idx, bm["match"]); err != nil {
					return err
				}
				if err := validateNestedQuery(idx, bm["query"]); err != nil {
					return err
				}
			}
		}
	}
	return nil
}

func validateNestedQuery(idx *model.Index, raw any) *apierr.Error {
	if qm, ok := raw.(map[string]any); ok {
		return ValidateQuery(idx, qm)
	}
	return nil
}

func validateFunctionScore(idx *model.Index, raw any) *apierr.Error {
	bm, ok := raw.(map[string]any)
	if !ok {
		return nil
	}
	if sm, ok := bm["score_mode"].(string); ok {
		switch sm {
		case "multiply", "sum", "avg", "max", "min", "first":
		default:
			return &apierr.Error{Type: "illegal_argument_exception", Status: 400, ForceTop: true,
				Reason: "No enum constant org.opensearch.common.lucene.search.function.FunctionScoreQuery.ScoreMode." +
					strings.ToUpper(sm)}
		}
	}
	if bmMode, ok := bm["boost_mode"].(string); ok {
		switch bmMode {
		case "multiply", "replace", "sum", "avg", "max", "min":
		default:
			return &apierr.Error{Type: "illegal_argument_exception", Status: 400, ForceTop: true,
				Reason: "No enum constant org.opensearch.common.lucene.search.function.CombineFunction." +
					strings.ToUpper(bmMode)}
		}
	}
	functions := AsQueryList(bm["functions"])
	if len(functions) == 0 {
		if f, ok := bm["function"].(map[string]any); ok {
			functions = []any{f}
		} else if hasScoreFunctionKey(bm) {
			functions = []any{bm}
		}
	}
	for _, fnRaw := range functions {
		fn, ok := fnRaw.(map[string]any)
		if !ok {
			continue
		}
		if w, ok := fn["weight"]; ok {
			if f, ok := jsonv.ToFloat(w); ok && f < 0 {
				return &apierr.Error{Type: "illegal_argument_exception", Status: 400, ForceTop: true,
					Reason: "[weight] cannot be negative for a filtering function"}
			}
		}
		if fvf, ok := fn["field_value_factor"].(map[string]any); ok {
			field, _ := fvf["field"].(string)
			if _, mapped := mapping.FieldDef(idx, field); !mapped {
				if _, hasMissing := fvf["missing"]; !hasMissing {
					return functionScoreFailure("fvf_unmapped",
						"Unable to find a field mapper for field ["+field+"]. No 'missing' value defined.")
				}
			}
		}
		if filter, ok := fn["filter"]; ok {
			if err := validateNestedQuery(idx, filter); err != nil {
				return err
			}
		}
	}
	return nil
}

func validateTermsQuery(raw any) *apierr.Error {
	m, ok := raw.(map[string]any)
	if !ok {
		return nil
	}
	if _, ok := m["case_insensitive"]; ok {
		return &apierr.Error{Type: "parsing_exception", Status: 400,
			Reason: "[terms] query does not support [case_insensitive]",
			Clause: "case_insensitive", NoCausedBy: true}
	}
	field := ""
	var val any
	for k, v := range m {
		if k == "boost" || k == "_name" {
			continue
		}
		field, val = k, v
		break
	}
	if field == "" {
		return nil
	}
	if _, isArr := val.([]any); !isArr {
		if _, isObj := val.(map[string]any); !isObj {
			return &apierr.Error{Type: "parsing_exception", Status: 400,
				Reason: "[terms] query does not support [" + field + "]",
				Clause: field, NoCausedBy: true}
		}
	}
	return nil
}

func validateTermQuery(idx *model.Index, raw any) *apierr.Error {
	m, ok := raw.(map[string]any)
	if !ok {
		return nil
	}
	var fields []string
	for k := range m {
		if k == "boost" || k == "_name" {
			continue
		}
		fields = append(fields, k)
	}
	sort.Strings(fields)
	if len(fields) > 1 {
		return &apierr.Error{Type: "parsing_exception", Status: 400,
			Reason:     fmt.Sprintf("[term] query doesn't support multiple fields, found [%s] and [%s]", fields[0], fields[1]),
			Clause:     fields[1],
			NoCausedBy: true}
	}
	if len(fields) == 0 {
		return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
			Reason:   "field name is null or empty",
			ForceTop: true}
	}
	field := fields[0]
	val := m[field]
	if val == nil {
		return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
			Reason:   "field name is null or empty",
			ForceTop: true}
	}
	if vm, ok := val.(map[string]any); ok {
		for k := range vm {
			switch k {
			case "value", "boost", "case_insensitive", "_name", "rewrite":
			default:
				return &apierr.Error{Type: "parsing_exception", Status: 400,
					Reason: "[term] query does not support [" + k + "]",
					Clause: k, NoCausedBy: true}
			}
		}
		if v, has := vm["value"]; !has || v == nil {
			return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
				Reason:   "value cannot be null",
				ForceTop: true}
		}
		if ci, has := vm["case_insensitive"]; has {
			if _, isBool := ci.(bool); !isBool {
				return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
					Reason:   "Failed to parse value [" + mapping.PreviewValue(ci) + "] as only [true] or [false] are allowed.",
					ForceTop: true}
			}
		}
	}
	def, ok := mapping.FieldDef(idx, field)
	if !ok {
		return nil
	}
	ftype, _ := def["type"].(string)
	if ftype == "" {
		return nil
	}
	if vm, ok := val.(map[string]any); ok {
		v, has := vm["value"]
		if !has {
			return nil
		}
		val = v
	}
	if val == nil {
		return nil
	}
	if ftype == "boolean" {
		if _, isBool := val.(bool); !isBool {
			s, isStr := jsonv.ScalarString(val)
			if !isStr || (s != "true" && s != "false") {
				reason := fmt.Sprintf("Failed to parse value [%s] as only [true] or [false] are allowed.", mapping.PreviewValue(val))
				return &apierr.Error{Type: "mapper_parsing_exception", Status: 400,
					Reason:   reason,
					CausedBy: &apierr.Error{Type: "illegal_argument_exception", Status: 400, Reason: reason}}
			}
		}
	}
	_, err := parseTermValue(ftype, def, val)
	if err != nil && (ftype == "date" || ftype == "date_nanos") {
		return termDateParseError(err)
	}
	return err
}

func validateRangeQuery(idx *model.Index, raw any) *apierr.Error {
	m, ok := raw.(map[string]any)
	if !ok {
		return nil
	}
	field, condRaw, ok := singleEntry(m)
	if !ok {
		return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
			Reason:   "field name is null or empty",
			ForceTop: true}
	}
	cond, condOK := condRaw.(map[string]any)
	if condOK {
		if relRaw, hasRel := cond["relation"]; hasRel && relRaw != nil {
			rel, _ := relRaw.(string)
			switch strings.ToUpper(rel) {
			case "INTERSECTS", "CONTAINS", "WITHIN":
			default:
				return &apierr.Error{Type: "illegal_argument_exception", Status: 400,
					Reason:   mapping.PreviewValue(relRaw) + " is not a valid relation",
					ForceTop: true}
			}
		}
	}
	def, ok := mapping.FieldDef(idx, field)
	if !ok {
		return nil
	}
	ftype, _ := def["type"].(string)
	if !condOK || ftype == "" {
		return nil
	}
	tz, _ := cond["time_zone"].(string)
	format, _ := cond["format"].(string)
	lower, upper := rangeQueryBounds(cond)
	bounds := []struct {
		spec    rangeBound
		roundUp bool
	}{
		{lower, !lower.Incl},
		{upper, upper.Incl},
	}
	for _, b := range bounds {
		if !b.spec.Present {
			continue
		}
		bound := b.spec.Value
		var err *apierr.Error
		switch ftype {
		case "date", "date_nanos", "date_range":
			_, err = parseRangeDateBound(def, bound, tz, format, b.roundUp)
			if err != nil && err.RootCause != nil {
				err = err.RootCause
			}
		case "ip", "ip_range":
			ctx := &mapping.ParseContext{IndexCoerce: true}
			_, err = ctx.ParseIPValue(field, bound)
		case "integer", "long", "short", "byte", "unsigned_long":
			ctx := &mapping.ParseContext{IndexCoerce: true}
			if isFractionalNumber(bound) {
				_, err = ctx.ParseFloatValue(field, ftype, def, bound)
			} else {
				_, err = ctx.ParseIntValue(field, ftype, def, bound)
			}
		case "float", "double", "half_float", "scaled_float":
			ctx := &mapping.ParseContext{IndexCoerce: true}
			_, err = ctx.ParseFloatValue(field, ftype, def, bound)
		case "integer_range", "long_range":
			ctx := &mapping.ParseContext{IndexCoerce: true}
			if isFractionalNumber(bound) {
				_, err = ctx.ParseFloatValue(field, strings.TrimSuffix(ftype, "_range"), def, bound)
			} else {
				_, err = ctx.ParseIntValue(field, strings.TrimSuffix(ftype, "_range"), def, bound)
			}
		case "float_range", "double_range":
			ctx := &mapping.ParseContext{IndexCoerce: true}
			_, err = ctx.ParseFloatValue(field, strings.TrimSuffix(ftype, "_range"), def, bound)
		}
		if err != nil {
			return err
		}
	}
	return nil
}
