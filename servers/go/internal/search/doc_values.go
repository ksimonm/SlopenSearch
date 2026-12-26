package search

import (
	"bytes"
	"cmp"
	"net/netip"
	"slices"
	"strings"

	"slopensearch/internal/jsonv"
	"slopensearch/internal/mapping"
	"slopensearch/internal/model"
)

// AggDocValue reads a field in an aggregation's copy of a document: the
// indexed values set under the field's full name, which reach through arrays
// of objects, else the source's.
func AggDocValue(doc map[string]any, path string) (any, bool) {
	if strings.Contains(path, ".") {
		if v, ok := doc[path]; ok {
			return v, true
		}
	}
	return mapping.FieldValue(doc, path)
}

// RootHoldsField is whether a root document holds field's values: not when
// it is inside a nested object, unless include_in_root/include_in_parent exposes it.
func RootHoldsField(idx *model.Index, field string) bool {
	if !fieldUnderNested(idx, field) {
		return true
	}
	return nestedIncludedInRoot(idx, field)
}

// NestedIncludedInScope reports whether field is visible inside a nested
// aggregation/query at scopePath (empty string means root).
func NestedIncludedInScope(idx *model.Index, field, scopePath string) bool {
	if idx == nil || !strings.Contains(field, ".") {
		return true
	}
	props, _ := idx.Mappings["properties"].(map[string]any)
	cur := props
	parts := strings.Split(field, ".")
	prefix := ""
	belowScope := scopePath == ""
	for i := 0; i < len(parts)-1; i++ {
		def, ok := cur[parts[i]].(map[string]any)
		if !ok {
			return true
		}
		if prefix == "" {
			prefix = parts[i]
		} else {
			prefix += "." + parts[i]
		}
		if belowScope {
			if t, _ := def["type"].(string); t == "nested" {
				inParent, _ := def["include_in_parent"].(bool)
				inRoot, _ := def["include_in_root"].(bool)
				if scopePath == "" {
					if !inRoot && !(i == 0 && inParent) {
						return false
					}
				} else if !inParent {
					return false
				}
			}
		} else if prefix == scopePath {
			belowScope = true
		}
		sub, _ := def["properties"].(map[string]any)
		if sub == nil {
			return true
		}
		cur = sub
	}
	return true
}

func nestedIncludedInRoot(idx *model.Index, field string) bool {
	return NestedIncludedInScope(idx, field, "")
}

// sortedSetTypes are the field types whose doc values OpenSearch keeps as a
// sorted set: a document's values sorted, each once.
var sortedSetTypes = map[string]bool{"keyword": true, "wildcard": true, "ip": true, "constant_keyword": true}

// SortedSetType is whether a field of type ftype holds each of a document's
// values once.
func SortedSetType(ftype string) bool {
	return sortedSetTypes[ftype]
}

// sortedNumericTypes are the field types whose doc values OpenSearch keeps
// sorted, with each value as often as the document holds it.
var sortedNumericTypes = map[string]bool{
	"long": true, "integer": true, "short": true, "byte": true, "unsigned_long": true, "token_count": true,
	"double": true, "float": true, "half_float": true, "scaled_float": true,
	"date": true, "date_nanos": true, "boolean": true,
}

// DocValueOrder returns a document's indexed values of a field of type ftype
// as OpenSearch's doc values hold them: sorted, and for a keyword, wildcard or
// ip field each once (an ip by its 16-byte form). Values of other types, and
// values already in order, come back as they are; vals is left alone.
func DocValueOrder(ftype string, vals []any) []any {
	if docValuesInOrder(ftype, vals) {
		return vals
	}
	return SortDocValues(ftype, slices.Clone(vals))
}

// SortDocValues is DocValueOrder sorting vals itself: the result shares its
// array.
func SortDocValues(ftype string, vals []any) []any {
	if docValuesInOrder(ftype, vals) {
		return vals
	}
	set := sortedSetTypes[ftype]
	if ftype == "ip" {
		// each address read once
		type keyed struct {
			v   any
			key [16]byte
		}
		ks := make([]keyed, len(vals))
		for i, v := range vals {
			ks[i] = keyed{v: v, key: ipKey(v)}
		}
		slices.SortStableFunc(ks, func(a, b keyed) int { return bytes.Compare(a.key[:], b.key[:]) })
		ks = slices.CompactFunc(ks, func(a, b keyed) bool { return a.key == b.key })
		vals = vals[:len(ks)]
		for i, k := range ks {
			vals[i] = k.v
		}
		return vals
	}
	slices.SortStableFunc(vals, compareDocValues)
	if set {
		vals = slices.CompactFunc(vals, func(a, b any) bool { return compareDocValues(a, b) == 0 })
	}
	return vals
}

// docValuesInOrder is whether vals are already as a field of type ftype's doc
// values hold them, or are of a type kept as it is.
func docValuesInOrder(ftype string, vals []any) bool {
	if len(vals) < 2 {
		return true
	}
	set := sortedSetTypes[ftype]
	if !set && !sortedNumericTypes[ftype] {
		return true
	}
	if ftype == "ip" {
		prev := ipKey(vals[0])
		for _, v := range vals[1:] {
			k := ipKey(v)
			if bytes.Compare(prev[:], k[:]) >= 0 {
				return false
			}
			prev = k
		}
		return true
	}
	for i := 1; i < len(vals); i++ {
		if c := compareDocValues(vals[i-1], vals[i]); c > 0 || (c == 0 && set) {
			return false
		}
	}
	return true
}

// compareDocValues orders two values of one field: strings by their bytes,
// false before true, and numbers by value (two int64s exactly).
func compareDocValues(a, b any) int {
	switch x := a.(type) {
	case string:
		y, _ := b.(string)
		return strings.Compare(x, y)
	case bool:
		y, _ := b.(bool)
		switch {
		case x == y:
			return 0
		case !x:
			return -1
		}
		return 1
	case int64:
		if y, ok := b.(int64); ok {
			return cmp.Compare(x, y)
		}
	case uint64:
		if y, ok := b.(uint64); ok {
			return cmp.Compare(x, y)
		}
	}
	fa, _ := jsonv.ToFloat(a)
	fb, _ := jsonv.ToFloat(b)
	switch {
	case fa < fb:
		return -1
	case fa > fb:
		return 1
	}
	return 0
}

// ipKey is an address as OpenSearch stores it, its 16-byte form, so every
// IPv4 address sorts after ::1; anything else is all zeros.
func ipKey(v any) [16]byte {
	s, _ := v.(string)
	a, err := netip.ParseAddr(s)
	if err != nil {
		return [16]byte{}
	}
	return a.As16()
}
