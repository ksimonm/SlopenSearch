package jsonv

import (
	"bytes"
	"encoding/binary"
	"encoding/json"
	"unicode/utf8"
)

// fastUnmarshalMap parses a standard JSON object into map[string]any in a
// single pass using SIMD-accelerated bytes.IndexByte for strings. If it
// encounters any backslash escape, control byte, invalid UTF-8, or unusual
// syntax, it returns (nil, false) so the caller falls back to encoding/json
// with 100% identical error and edge-case semantics.
func fastUnmarshalMap(b []byte) (map[string]any, bool) {
	p := fastParser{b: b}
	p.skipWS()
	if p.pos >= len(p.b) || p.b[p.pos] != '{' {
		return nil, false
	}
	m, ok := p.parseObject()
	if !ok {
		return nil, false
	}
	p.skipWS()
	if p.pos != len(p.b) {
		return nil, false
	}
	return m, true
}

type fastParser struct {
	b     []byte
	pos   int
	depth int
}

func (p *fastParser) skipWS() {
	b := p.b
	i := p.pos
	for i < len(b) {
		c := b[i]
		if c == ' ' || c == '\t' || c == '\n' || c == '\r' {
			i++
			continue
		}
		break
	}
	p.pos = i
}

// isCleanPlainString verifies s contains no backslash, no ASCII control char
// (< 0x20), and valid UTF-8. Fast SWAR path for ASCII printable text.
func isCleanPlainString(s []byte) bool {
	if bytes.IndexByte(s, '\\') >= 0 {
		return false
	}
	i := 0
	n := len(s)
	// Fast 8-byte SWAR check for printable ASCII [0x20, 0x7F].
	for i+8 <= n {
		w := binary.LittleEndian.Uint64(s[i:])
		// High bit set (non-ASCII) -> bail to scalar/UTF-8 check.
		if (w & 0x8080808080808080) != 0 {
			return isCleanUTF8NoCtrl(s[i:])
		}
		// Any byte < 0x20: subtract 0x20 from each byte; borrow sets high bit
		// (since we already know all bytes have high bit == 0).
		if ((w - 0x2020202020202020) & 0x8080808080808080) != 0 {
			return false
		}
		i += 8
	}
	for ; i < n; i++ {
		c := s[i]
		if c < 0x20 {
			return false
		}
		if c >= 0x80 {
			return isCleanUTF8NoCtrl(s[i:])
		}
	}
	return true
}

func isCleanUTF8NoCtrl(s []byte) bool {
	if !utf8.Valid(s) {
		return false
	}
	for _, c := range s {
		if c < 0x20 {
			return false
		}
	}
	return true
}

func (p *fastParser) parseString() (string, bool) {
	if p.pos >= len(p.b) || p.b[p.pos] != '"' {
		return "", false
	}
	start := p.pos + 1
	rel := bytes.IndexByte(p.b[start:], '"')
	if rel < 0 {
		return "", false
	}
	raw := p.b[start : start+rel]
	if !isCleanPlainString(raw) {
		return "", false
	}
	p.pos = start + rel + 1
	return string(raw), true
}

func (p *fastParser) parseObject() (map[string]any, bool) {
	p.depth++
	if p.depth > 64 {
		return nil, false
	}
	defer func() { p.depth-- }()

	p.pos++ // skip '{'
	p.skipWS()
	m := make(map[string]any, 8)
	if p.pos < len(p.b) && p.b[p.pos] == '}' {
		p.pos++
		return m, true
	}
	for {
		p.skipWS()
		k, ok := p.parseString()
		if !ok {
			return nil, false
		}
		p.skipWS()
		if p.pos >= len(p.b) || p.b[p.pos] != ':' {
			return nil, false
		}
		p.pos++
		p.skipWS()
		v, ok := p.parseValue()
		if !ok {
			return nil, false
		}
		m[k] = v
		p.skipWS()
		if p.pos >= len(p.b) {
			return nil, false
		}
		c := p.b[p.pos]
		if c == ',' {
			p.pos++
			continue
		}
		if c == '}' {
			p.pos++
			return m, true
		}
		return nil, false
	}
}

func (p *fastParser) parseArray() ([]any, bool) {
	p.depth++
	if p.depth > 64 {
		return nil, false
	}
	defer func() { p.depth-- }()

	p.pos++ // skip '['
	p.skipWS()
	if p.pos < len(p.b) && p.b[p.pos] == ']' {
		p.pos++
		return []any{}, true
	}
	arr := make([]any, 0, 4)
	for {
		p.skipWS()
		v, ok := p.parseValue()
		if !ok {
			return nil, false
		}
		arr = append(arr, v)
		p.skipWS()
		if p.pos >= len(p.b) {
			return nil, false
		}
		c := p.b[p.pos]
		if c == ',' {
			p.pos++
			continue
		}
		if c == ']' {
			p.pos++
			return arr, true
		}
		return nil, false
	}
}

func (p *fastParser) parseValue() (any, bool) {
	if p.pos >= len(p.b) {
		return nil, false
	}
	switch p.b[p.pos] {
	case '"':
		return p.parseString()
	case '{':
		return p.parseObject()
	case '[':
		return p.parseArray()
	case 't':
		if p.pos+4 <= len(p.b) && string(p.b[p.pos:p.pos+4]) == "true" {
			p.pos += 4
			return true, true
		}
		return nil, false
	case 'f':
		if p.pos+5 <= len(p.b) && string(p.b[p.pos:p.pos+5]) == "false" {
			p.pos += 5
			return false, true
		}
		return nil, false
	case 'n':
		if p.pos+4 <= len(p.b) && string(p.b[p.pos:p.pos+4]) == "null" {
			p.pos += 4
			return nil, true
		}
		return nil, false
	case '-', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9':
		return p.parseNumber()
	default:
		return nil, false
	}
}

func (p *fastParser) parseNumber() (json.Number, bool) {
	start := p.pos
	b := p.b
	i := start
	if i < len(b) && b[i] == '-' {
		i++
	}
	if i >= len(b) {
		return "", false
	}
	if b[i] == '0' {
		i++
		if i < len(b) && b[i] >= '0' && b[i] <= '9' {
			return "", false // leading zero invalid
		}
	} else if b[i] >= '1' && b[i] <= '9' {
		for i < len(b) && b[i] >= '0' && b[i] <= '9' {
			i++
		}
	} else {
		return "", false
	}
	if i < len(b) && b[i] == '.' {
		i++
		if i >= len(b) || b[i] < '0' || b[i] > '9' {
			return "", false
		}
		for i < len(b) && b[i] >= '0' && b[i] <= '9' {
			i++
		}
	}
	if i < len(b) && (b[i] == 'e' || b[i] == 'E') {
		i++
		if i < len(b) && (b[i] == '+' || b[i] == '-') {
			i++
		}
		if i >= len(b) || b[i] < '0' || b[i] > '9' {
			return "", false
		}
		for i < len(b) && b[i] >= '0' && b[i] <= '9' {
			i++
		}
	}
	p.pos = i
	return json.Number(string(b[start:i])), true
}
