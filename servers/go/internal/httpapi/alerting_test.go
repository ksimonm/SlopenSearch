package httpapi

import "testing"

func TestEvalAlertCondition(t *testing.T) {
	cases := []struct {
		src   string
		hits  float64
		want  bool
	}{
		{"ctx.results[0].hits.total.value > 0", 1, true},
		{"ctx.results[0].hits.total.value > 0", 0, false},
		{"ctx.results[0].hits.total.value >= 3", 3, true},
		{"ctx.results[0].hits.total.value >= 3", 2, false},
		{"ctx.results[0].hits.total.value < 5;", 4, true},
		{"ctx.results[0].hits.total.value <= 5", 5, true},
		{"ctx.results[0].hits.total.value == 2", 2, true},
		{"ctx.results[0].hits.total.value != 2", 2, false},
		{"true", 0, true},
		{"false", 10, false},
	}
	for _, tc := range cases {
		if got := evalAlertCondition(tc.src, tc.hits); got != tc.want {
			t.Errorf("evalAlertCondition(%q, %v) = %v, want %v", tc.src, tc.hits, got, tc.want)
		}
	}
}
