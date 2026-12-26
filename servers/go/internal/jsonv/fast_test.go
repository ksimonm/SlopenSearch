package jsonv

import (
	"encoding/json"
	"reflect"
	"strings"
	"testing"
)

func TestFastUnmarshalMapBasic(t *testing.T) {
	input := `{"str":"hello world","utf8":"Привіт світ 🌍","int":42,"neg":-7,"float":3.14,"exp":1.5e-3,"boolT":true,"boolF":false,"nil":null,"emptyObj":{},"emptyArr":[],"arr":[1,"two",true,null,{"nested":"ok"}],"obj":{"a":1,"b":[2,3]}}`

	got, ok := fastUnmarshalMap([]byte(input))
	if !ok {
		t.Fatalf("expected fastUnmarshalMap fast path to succeed")
	}

	var want map[string]any
	dec := json.NewDecoder(strings.NewReader(input))
	dec.UseNumber()
	if err := dec.Decode(&want); err != nil {
		t.Fatalf("stdlib decode failed: %v", err)
	}

	if !reflect.DeepEqual(got, want) {
		t.Fatalf("mismatch:\ngot:  %#v\nwant: %#v", got, want)
	}
}

func TestFastUnmarshalMapLargePayload(t *testing.T) {
	big := strings.Repeat("abcdefgh0123456789 ", 20000)
	input := `{"service":"checkout","payload":"` + big + `","latency":12.5}`

	got, ok := fastUnmarshalMap([]byte(input))
	if !ok {
		t.Fatalf("expected fastUnmarshalMap to handle large clean ASCII string")
	}
	if got["payload"] != big {
		t.Fatalf("payload mismatch")
	}
	if got["latency"] != json.Number("12.5") {
		t.Fatalf("latency mismatch: %#v", got["latency"])
	}
}

func TestFastUnmarshalMapFallback(t *testing.T) {
	cases := []struct {
		name      string
		input     string
		wantErr   bool
		wantFast  bool
	}{
		{"backslash_escape", `{"a":"hello\nworld"}`, false, false},
		{"unicode_escape", `{"a":"\u041f\u0440\u0438\u0432\u0456\u0442"}`, false, false},
		{"escaped_quote", `{"a":"say \"hi\""}`, false, false},
		{"control_char", "{\"a\":\"bad\x01char\"}", true, false},
		{"control_char_in_swar_word", "{\"a\":\"0123456\x1f89abcdef\"}", true, false},
		{"control_char_first_byte", "{\"a\":\"\x001234567\"}", true, false},
		{"leading_zero_number", `{"n":01}`, true, false},
		{"trailing_comma", `{"a":1,}`, true, false},
		{"trailing_garbage", `{"a":1} extra`, false, false},
		{"invalid_utf8", "{\"a\":\"\xff\xfe\"}", false, false},
		{"not_an_object", `[1,2,3]`, true, false},
		{"empty_input", ``, true, false},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			_, fastOK := fastUnmarshalMap([]byte(tc.input))
			if fastOK != tc.wantFast {
				t.Fatalf("fastUnmarshalMap ok=%v, want %v", fastOK, tc.wantFast)
			}

			var got map[string]any
			err := Unmarshal([]byte(tc.input), &got)
			if tc.wantErr {
				if err == nil {
					t.Fatalf("expected error from Unmarshal, got nil (val=%#v)", got)
				}
				return
			}
			if err != nil {
				t.Fatalf("unexpected error from Unmarshal: %v", err)
			}

			var want map[string]any
			dec := json.NewDecoder(strings.NewReader(tc.input))
			dec.UseNumber()
			if err := dec.Decode(&want); err != nil {
				t.Fatalf("stdlib decode failed: %v", err)
			}
			if !reflect.DeepEqual(got, want) {
				t.Fatalf("fallback mismatch:\ngot:  %#v\nwant: %#v", got, want)
			}
		})
	}
}
