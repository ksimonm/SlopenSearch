package httpapi

import (
	"fmt"
	"math"
	"sort"

	"slopensearch/internal/apierr"
	"slopensearch/internal/jsonv"
	"slopensearch/internal/model"
)

const (
	maxHybridSubqueries = 5
	minMaxScoreFloor    = 0.001
	defaultRRFRankConst = 60
)

type hybridSpec struct {
	queries []map[string]any
	filter  map[string]any
	depth   int
	boost   float64
}

type hybridDocKey struct {
	index string
	id    string
}

type hybridSubHit struct {
	idx     *model.Index
	id      string
	doc     map[string]any
	score   float64
	ordinal int
}

// validatePhaseResultsProcessors validates phase_results_processors in a search pipeline.
func validatePhaseResultsProcessors(body map[string]any) *apierr.Error {
	rawList, exists := body["phase_results_processors"]
	if !exists || rawList == nil {
		return nil
	}
	list, ok := rawList.([]any)
	if !ok {
		return apierr.BadRequest("phase_results_processors must be an array")
	}
	for _, raw := range list {
		proc, ok := raw.(map[string]any)
		if !ok {
			return apierr.BadRequest("processor must be an object")
		}
		for typ, cfg := range proc {
			cm, _ := cfg.(map[string]any)
			switch typ {
			case "normalization-processor":
				if err := validateNormalizationProcessor(cm); err != nil {
					return err
				}
			case "score-ranker-processor":
				if err := validateScoreRankerProcessor(cm); err != nil {
					return err
				}
			default:
				return &apierr.Error{
					Type:   "illegal_argument_exception",
					Status: 400,
					Reason: "Invalid processor type " + typ,
				}
			}
		}
	}
	return nil
}

func validateNormalizationProcessor(cfg map[string]any) *apierr.Error {
	if norm, ok := cfg["normalization"].(map[string]any); ok {
		if tech, ok := norm["technique"].(string); ok && tech != "" {
			switch tech {
			case "min_max", "l2", "z_score":
			default:
				return apierr.BadRequest("unrecognized normalization technique [" + tech + "]")
			}
		}
	}
	if comb, ok := cfg["combination"].(map[string]any); ok {
		if tech, ok := comb["technique"].(string); ok && tech != "" {
			switch tech {
			case "arithmetic_mean", "geometric_mean", "harmonic_mean":
			default:
				return apierr.BadRequest("unrecognized combination technique [" + tech + "]")
			}
		}
		if params, ok := comb["parameters"].(map[string]any); ok {
			if rawW, ok := params["weights"]; ok && rawW != nil {
				ws, ok := rawW.([]any)
				if !ok || len(ws) == 0 {
					return apierr.BadRequest("weights must be a non-empty array of numbers")
				}
				sum := 0.0
				for _, w := range ws {
					f, ok := jsonv.ToFloat(w)
					if !ok || math.IsNaN(f) || math.IsInf(f, 0) || f < 0 {
						return apierr.BadRequest("all weights must be non-negative numbers")
					}
					sum += f
				}
				if math.Abs(sum-1.0) > 1e-4 {
					return apierr.BadRequest("sum of weights must be equal to 1.0")
				}
			}
		}
	}
	return nil
}

func validateScoreRankerProcessor(cfg map[string]any) *apierr.Error {
	comb, _ := cfg["combination"].(map[string]any)
	if comb == nil {
		return nil
	}
	if tech, ok := comb["technique"].(string); ok && tech != "" && tech != "rrf" {
		return apierr.BadRequest("unrecognized score ranker combination technique [" + tech + "]")
	}
	checkRankConst := func(v any) *apierr.Error {
		if v == nil {
			return nil
		}
		f, ok := jsonv.ToFloat(v)
		if !ok || f < 1 || f != math.Trunc(f) {
			return apierr.BadRequest("rank_constant must be a positive integer")
		}
		return nil
	}
	if err := checkRankConst(comb["rank_constant"]); err != nil {
		return err
	}
	if params, ok := comb["parameters"].(map[string]any); ok {
		if err := checkRankConst(params["rank_constant"]); err != nil {
			return err
		}
		if rawW, ok := params["weights"]; ok && rawW != nil {
			ws, ok := rawW.([]any)
			if !ok || len(ws) == 0 {
				return apierr.BadRequest("weights must be a non-empty array of numbers")
			}
			for _, w := range ws {
				f, ok := jsonv.ToFloat(w)
				if !ok || math.IsNaN(f) || math.IsInf(f, 0) || f < 0 {
					return apierr.BadRequest("all weights must be non-negative numbers")
				}
			}
		}
	}
	return nil
}

// parseHybridQuery detects and validates a top-level `hybrid` query.
func parseHybridQuery(query map[string]any, defaultDepth int) (*hybridSpec, bool, *apierr.Error) {
	if len(query) != 1 {
		return nil, false, nil
	}
	raw, ok := query["hybrid"]
	if !ok {
		return nil, false, nil
	}
	hm, ok := raw.(map[string]any)
	if !ok {
		return nil, true, &apierr.Error{
			Type:   "parsing_exception",
			Status: 400,
			Reason: "[hybrid] query malformed, expected object",
		}
	}
	rawQueries, ok := hm["queries"].([]any)
	if !ok || len(rawQueries) == 0 {
		return nil, true, &apierr.Error{
			Type:   "parsing_exception",
			Status: 400,
			Reason: "[hybrid] query must contain at least one sub-query in [queries]",
		}
	}
	if len(rawQueries) > maxHybridSubqueries {
		return nil, true, &apierr.Error{
			Type:   "parsing_exception",
			Status: 400,
			Reason: fmt.Sprintf("[hybrid] query cannot contain more than %d sub-queries, found %d", maxHybridSubqueries, len(rawQueries)),
		}
	}
	queries := make([]map[string]any, 0, len(rawQueries))
	for _, rq := range rawQueries {
		qm, ok := rq.(map[string]any)
		if !ok || len(qm) == 0 {
			return nil, true, &apierr.Error{
				Type:   "parsing_exception",
				Status: 400,
				Reason: "[hybrid] sub-query must be a non-empty object",
			}
		}
		if _, nested := qm["hybrid"]; nested {
			return nil, true, &apierr.Error{
				Type:   "parsing_exception",
				Status: 400,
				Reason: "[hybrid] query cannot be nested inside another hybrid query",
			}
		}
		queries = append(queries, qm)
	}
	depth := defaultDepth
	if depth < 10 {
		depth = 10
	}
	if rawDepth, exists := hm["pagination_depth"]; exists && rawDepth != nil {
		f, ok := jsonv.ToFloat(rawDepth)
		if !ok || f < 1 || f != math.Trunc(f) {
			return nil, true, &apierr.Error{
				Type:   "parsing_exception",
				Status: 400,
				Reason: "[pagination_depth] must be a positive integer",
			}
		}
		depth = int(f)
	}
	boost := 1.0
	if rawBoost, exists := hm["boost"]; exists && rawBoost != nil {
		if f, ok := jsonv.ToFloat(rawBoost); ok {
			boost = f
		}
	}
	var filter map[string]any
	if rawFilter, exists := hm["filter"]; exists && rawFilter != nil {
		fm, ok := rawFilter.(map[string]any)
		if !ok {
			return nil, true, &apierr.Error{
				Type:   "parsing_exception",
				Status: 400,
				Reason: "[hybrid] filter must be a query object",
			}
		}
		filter = fm
	}
	return &hybridSpec{
		queries: queries,
		filter:  filter,
		depth:   depth,
		boost:   boost,
	}, true, nil
}

// injectHybridFilter applies a hybrid-level pre-filter to a sub-query.
func injectHybridFilter(subq, filter map[string]any) map[string]any {
	if len(filter) == 0 {
		return subq
	}
	if knnRaw, ok := subq["knn"].(map[string]any); ok && len(subq) == 1 {
		outKnn := make(map[string]any, len(knnRaw))
		for field, clauseRaw := range knnRaw {
			if clause, ok := clauseRaw.(map[string]any); ok {
				cp := make(map[string]any, len(clause)+1)
				for k, v := range clause {
					cp[k] = v
				}
				if existing, has := cp["filter"]; has && existing != nil {
					cp["filter"] = map[string]any{"bool": map[string]any{"filter": []any{existing, filter}}}
				} else {
					cp["filter"] = filter
				}
				outKnn[field] = cp
			} else {
				outKnn[field] = clauseRaw
			}
		}
		return map[string]any{"knn": outKnn}
	}
	return map[string]any{
		"bool": map[string]any{
			"must":   []any{subq},
			"filter": []any{filter},
		},
	}
}

// hybridHighlightQuery builds a synthetic query for highlighting non-kNN sub-queries.
func hybridHighlightQuery(spec *hybridSpec) map[string]any {
	should := make([]any, 0, len(spec.queries))
	for _, q := range spec.queries {
		if _, isKnn := q["knn"]; isKnn && len(q) == 1 {
			continue
		}
		should = append(should, q)
	}
	if len(should) == 0 {
		return map[string]any{"match_all": map[string]any{}}
	}
	return map[string]any{"bool": map[string]any{"should": should}}
}

// fuseHybridResults applies phase_results_processors (normalization-processor or
// score-ranker-processor) across per-subquery hit lists and returns fused hits.
func fuseHybridResults(subResults [][]hybridSubHit, pipe map[string]any, boost float64) ([]hybridSubHit, *apierr.Error) {
	numSub := len(subResults)
	// Deduplicate doc metadata across sub-queries.
	docsByKey := make(map[hybridDocKey]hybridSubHit)
	for _, hits := range subResults {
		for _, h := range hits {
			k := hybridDocKey{index: h.idx.Name, id: h.id}
			if _, exists := docsByKey[k]; !exists {
				docsByKey[k] = h
			}
		}
	}
	if len(docsByKey) == 0 {
		return nil, nil
	}

	var procType string
	var procCfg map[string]any
	if pipe != nil {
		if list, ok := pipe["phase_results_processors"].([]any); ok {
			for _, raw := range list {
				if pm, ok := raw.(map[string]any); ok {
					for typ, cfg := range pm {
						procType = typ
						procCfg, _ = cfg.(map[string]any)
					}
				}
			}
		}
	}

	fused := make(map[hybridDocKey]float64, len(docsByKey))
	switch procType {
	case "normalization-processor":
		normTech := "min_max"
		if norm, ok := procCfg["normalization"].(map[string]any); ok {
			if t, ok := norm["technique"].(string); ok && t != "" {
				normTech = t
			}
		}
		combTech := "arithmetic_mean"
		var weights []float64
		if comb, ok := procCfg["combination"].(map[string]any); ok {
			if t, ok := comb["technique"].(string); ok && t != "" {
				combTech = t
			}
			if params, ok := comb["parameters"].(map[string]any); ok {
				if rawW, ok := params["weights"].([]any); ok && len(rawW) > 0 {
					if len(rawW) != numSub {
						return nil, apierr.BadRequest(fmt.Sprintf(
							"number of weights [%d] must match number of sub-queries [%d]", len(rawW), numSub))
					}
					weights = make([]float64, len(rawW))
					for i, w := range rawW {
						weights[i], _ = jsonv.ToFloat(w)
					}
				}
			}
		}
		if len(weights) == 0 {
			weights = make([]float64, numSub)
			for i := range weights {
				weights[i] = 1.0 / float64(numSub)
			}
		}
		// Normalize each sub-query's scores independently.
		normMaps := make([]map[hybridDocKey]float64, numSub)
		for qi, hits := range subResults {
			nm := make(map[hybridDocKey]float64, len(hits))
			if len(hits) > 0 {
				switch normTech {
				case "min_max":
					minS, maxS := hits[0].score, hits[0].score
					for _, h := range hits[1:] {
						if h.score < minS {
							minS = h.score
						}
						if h.score > maxS {
							maxS = h.score
						}
					}
					for _, h := range hits {
						var ns float64
						if maxS == minS {
							if maxS > 0 {
								ns = 1.0
							} else {
								ns = 0.0
							}
						} else {
							ns = (h.score - minS) / (maxS - minS)
							if ns == 0.0 {
								ns = minMaxScoreFloor
							}
						}
						nm[hybridDocKey{index: h.idx.Name, id: h.id}] = ns
					}
				case "l2":
					sumSq := 0.0
					for _, h := range hits {
						sumSq += h.score * h.score
					}
					l2 := math.Sqrt(sumSq)
					for _, h := range hits {
						ns := 0.0
						if l2 > 0 {
							ns = h.score / l2
						}
						nm[hybridDocKey{index: h.idx.Name, id: h.id}] = ns
					}
				case "z_score":
					sum := 0.0
					for _, h := range hits {
						sum += h.score
					}
					mean := sum / float64(len(hits))
					varSum := 0.0
					for _, h := range hits {
						d := h.score - mean
						varSum += d * d
					}
					std := math.Sqrt(varSum / float64(len(hits)))
					for _, h := range hits {
						ns := 1.0
						if std > 0 {
							ns = (h.score - mean) / std
						}
						nm[hybridDocKey{index: h.idx.Name, id: h.id}] = ns
					}
				}
			}
			normMaps[qi] = nm
		}
		// Combine normalized scores across sub-queries.
		for k := range docsByKey {
			switch combTech {
			case "arithmetic_mean":
				total := 0.0
				for qi := 0; qi < numSub; qi++ {
					if s, ok := normMaps[qi][k]; ok {
						total += weights[qi] * s
					}
				}
				fused[k] = total
			case "harmonic_mean":
				wSum, invSum := 0.0, 0.0
				for qi := 0; qi < numSub; qi++ {
					if s, ok := normMaps[qi][k]; ok && s > 0 && weights[qi] > 0 {
						wSum += weights[qi]
						invSum += weights[qi] / s
					}
				}
				if invSum > 0 {
					fused[k] = wSum / invSum
				}
			case "geometric_mean":
				wSum, logSum := 0.0, 0.0
				for qi := 0; qi < numSub; qi++ {
					if s, ok := normMaps[qi][k]; ok && s > 0 && weights[qi] > 0 {
						wSum += weights[qi]
						logSum += weights[qi] * math.Log(s)
					}
				}
				if wSum > 0 {
					fused[k] = math.Exp(logSum / wSum)
				}
			}
		}

	case "score-ranker-processor":
		rankConst := float64(defaultRRFRankConst)
		var weights []float64
		if comb, ok := procCfg["combination"].(map[string]any); ok {
			if f, ok := jsonv.ToFloat(comb["rank_constant"]); ok && f >= 1 {
				rankConst = f
			}
			if params, ok := comb["parameters"].(map[string]any); ok {
				if f, ok := jsonv.ToFloat(params["rank_constant"]); ok && f >= 1 {
					rankConst = f
				}
				if rawW, ok := params["weights"].([]any); ok && len(rawW) > 0 {
					if len(rawW) != numSub {
						return nil, apierr.BadRequest(fmt.Sprintf(
							"number of weights [%d] must match number of sub-queries [%d]", len(rawW), numSub))
					}
					weights = make([]float64, len(rawW))
					for i, w := range rawW {
						weights[i], _ = jsonv.ToFloat(w)
					}
				}
			}
		}
		if len(weights) == 0 {
			weights = make([]float64, numSub)
			for i := range weights {
				weights[i] = 1.0
			}
		}
		for qi, hits := range subResults {
			w := weights[qi]
			for rank0, h := range hits {
				k := hybridDocKey{index: h.idx.Name, id: h.id}
				fused[k] += w / (rankConst + float64(rank0+1))
			}
		}

	default:
		// No phase_results_processor: take max raw score across sub-queries.
		for _, hits := range subResults {
			for _, h := range hits {
				k := hybridDocKey{index: h.idx.Name, id: h.id}
				if cur, ok := fused[k]; !ok || h.score > cur {
					fused[k] = h.score
				}
			}
		}
	}

	out := make([]hybridSubHit, 0, len(docsByKey))
	for k, h := range docsByKey {
		h.score = fused[k] * boost
		out = append(out, h)
	}
	sort.SliceStable(out, func(i, j int) bool {
		if out[i].score != out[j].score {
			return out[i].score > out[j].score
		}
		if out[i].idx.Name != out[j].idx.Name {
			return out[i].idx.Name < out[j].idx.Name
		}
		return out[i].ordinal < out[j].ordinal
	})
	return out, nil
}
