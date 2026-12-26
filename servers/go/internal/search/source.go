package search

import (
	"strings"

	"slopensearch/internal/jsonv"
)

func SplitSourceList(raw string) []string {
	out := []string{}
	for _, part := range strings.Split(raw, ",") {
		part = strings.TrimSpace(part)
		if part != "" {
			out = append(out, part)
		}
	}
	return out
}

func StringList(v any) []string {
	out := []string{}
	switch t := v.(type) {
	case string:
		out = append(out, t)
	case []any:
		for _, e := range t {
			if s, ok := jsonv.ToString(e); ok {
				out = append(out, s)
			}
		}
	}
	return out
}

func ParseSourceFilter(body map[string]any) (includes, excludes []string, omit bool, ok bool) {
	raw, exists := body["_source"]
	if !exists {
		return nil, nil, false, false
	}
	switch t := raw.(type) {
	case bool:
		return nil, nil, !t, true
	case string:
		if t == "false" {
			return nil, nil, true, true
		}
		if t == "true" || t == "" {
			return nil, nil, false, true
		}
		return SplitSourceList(t), nil, false, true
	case []any:
		return StringList(t), nil, false, true
	case map[string]any:
		inc := StringList(t["includes"])
		if len(inc) == 0 {
			inc = StringList(t["include"])
		}
		exc := StringList(t["excludes"])
		if len(exc) == 0 {
			exc = StringList(t["exclude"])
		}
		return inc, exc, false, true
	}
	return nil, nil, false, false
}

// sourceFilter filters a document's source as OpenSearch's
// XContentMapValues.filter does. A pattern names a path and everything under
// it, and its * matches any text, dots included. Walking the source once, a
// key no include can reach is left out, and one an exclude names is too. An
// included key whose value no exclude can reach is kept whole; otherwise its
// value is filtered, everything in it included. In an array, an object or an
// array that filters down to nothing is dropped; under a key, it is kept when
// the key is included, and dropped otherwise.
type sourceFilter struct {
	includes, excludes []string
	// cur and next are the pattern positions a match can be at
	cur, next []bool
}

// FilterSource returns doc's source with only the includes (every field when
// there are none) less the excludes. doc is left alone.
func FilterSource(doc map[string]any, includes, excludes []string) map[string]any {
	if len(includes) == 0 && len(excludes) == 0 {
		return doc
	}
	f := &sourceFilter{includes: subtreePatterns(includes), excludes: subtreePatterns(excludes)}
	return f.filterMap(doc, "", len(includes) == 0)
}

// subtreePatterns makes each pattern also name everything under what it
// names.
func subtreePatterns(patterns []string) []string {
	out := make([]string, 0, 2*len(patterns))
	for _, p := range patterns {
		out = append(out, p, p+".*")
	}
	return out
}

// run reads text with pattern: whether text is all of a path it matches, and
// whether it is the start of one.
func (f *sourceFilter) run(pattern, text string) (match, prefix bool) {
	if len(pattern) < 64 {
		return runBits(pattern, text)
	}
	n := len(pattern) + 1
	if cap(f.cur) < n {
		f.cur, f.next = make([]bool, n), make([]bool, n)
	}
	cur, next := f.cur[:n], f.next[:n]
	clear(cur)
	cur[0] = true
	closeStars := func(states []bool) {
		for i := 0; i < len(pattern); i++ {
			if states[i] && pattern[i] == '*' {
				states[i+1] = true
			}
		}
	}
	closeStars(cur)
	for k := 0; k < len(text); k++ {
		clear(next)
		alive := false
		for i := 0; i < len(pattern); i++ {
			if !cur[i] {
				continue
			}
			if pattern[i] == '*' {
				next[i], alive = true, true
			} else if pattern[i] == text[k] {
				next[i+1], alive = true, true
			}
		}
		if !alive {
			return false, false
		}
		closeStars(next)
		cur, next = next, cur
	}
	return cur[len(pattern)], true
}

// runBits is run with the positions a match can be at as the bits of a
// uint64.
func runBits(pattern, text string) (match, prefix bool) {
	var stars uint64
	for i := 0; i < len(pattern); i++ {
		if pattern[i] == '*' {
			stars |= 1 << i
		}
	}
	// a `*` at a position also lets the match move past it
	closeStars := func(s uint64) uint64 {
		for {
			next := s | (s&stars)<<1
			if next == s {
				return s
			}
			s = next
		}
	}
	cur := closeStars(1)
	for k := 0; k < len(text); k++ {
		next := cur & stars
		for i := 0; i < len(pattern); i++ {
			if pattern[i] == text[k] && cur&(1<<i) != 0 {
				next |= 1 << (i + 1)
			}
		}
		if next == 0 {
			return false, false
		}
		cur = closeStars(next)
	}
	return cur&(1<<len(pattern)) != 0, true
}

// matches is whether a pattern names path, and reaches is whether one can
// name a path that starts with it.
func (f *sourceFilter) matches(patterns []string, path string) bool {
	for _, p := range patterns {
		if m, _ := f.run(p, path); m {
			return true
		}
	}
	return false
}

// check is matches and reaches, reading path once per pattern.
func (f *sourceFilter) check(patterns []string, path string) (match, reach bool) {
	for _, p := range patterns {
		m, ok := f.run(p, path)
		if m {
			return true, true
		}
		reach = reach || ok
	}
	return false, reach
}

func (f *sourceFilter) reaches(patterns []string, path string) bool {
	for _, p := range patterns {
		if _, ok := f.run(p, path); ok {
			return true
		}
	}
	return false
}

// filterMap filters an object at path; all is whether everything in it is
// included.
func (f *sourceFilter) filterMap(m map[string]any, path string, all bool) map[string]any {
	out := map[string]any{}
	for key, v := range m {
		p := key
		if path != "" {
			p = path + "." + key
		}
		included := all
		if !all {
			var reached bool
			if included, reached = f.check(f.includes, p); !reached {
				continue
			}
		}
		if f.matches(f.excludes, p) {
			continue
		}
		inner := all
		if included {
			if len(f.excludes) == 0 || !f.reaches(f.excludes, p+".") {
				out[key] = jsonv.DeepCopy(v)
				continue
			}
			inner = true
		}
		switch t := v.(type) {
		case map[string]any:
			if !inner && !f.reaches(f.includes, p+".") {
				continue
			}
			if fm := f.filterMap(t, p, inner); included || len(fm) > 0 {
				out[key] = fm
			}
		case []any:
			if fl := f.filterList(t, p, inner); included || len(fl) > 0 {
				out[key] = fl
			}
		default:
			if included {
				out[key] = v
			}
		}
	}
	return out
}

// filterList filters an array at path, dropping what filters down to nothing.
// A value in it is kept only when everything is (all): an included key is
// filtered with all.
func (f *sourceFilter) filterList(l []any, path string, all bool) []any {
	out := []any{}
	reached := all || f.reaches(f.includes, path+".")
	for _, v := range l {
		switch t := v.(type) {
		case map[string]any:
			if !reached {
				continue
			}
			if fm := f.filterMap(t, path, all); len(fm) > 0 {
				out = append(out, fm)
			}
		case []any:
			if fl := f.filterList(t, path, all); len(fl) > 0 {
				out = append(out, fl)
			}
		default:
			if all {
				out = append(out, v)
			}
		}
	}
	return out
}
