package main

import (
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"testing"
	"time"
)

func makeTestJWT(t *testing.T, claims map[string]any, secret string) string {
	t.Helper()
	hRaw, _ := json.Marshal(map[string]any{"alg": "HS256", "typ": "JWT"})
	pRaw, _ := json.Marshal(claims)
	h := base64.RawURLEncoding.EncodeToString(hRaw)
	p := base64.RawURLEncoding.EncodeToString(pRaw)
	mac := hmac.New(sha256.New, []byte(secret))
	mac.Write([]byte(h + "." + p))
	s := base64.RawURLEncoding.EncodeToString(mac.Sum(nil))
	return h + "." + p + "." + s
}

func TestVerifyJWT(t *testing.T) {
	cfg := &securityConfig{
		jwt: &jwtConfig{
			secret:       []byte("test-secret"),
			issuer:       "https://idp.test",
			audience:     "slop",
			subjectClaim: "sub",
			rolesClaim:   "roles",
		},
	}
	now := time.Now().Unix()

	valid := makeTestJWT(t, map[string]any{
		"sub":   "alice",
		"roles": []string{"all_access"},
		"iss":   "https://idp.test",
		"aud":   "slop",
		"exp":   now + 60,
	}, "test-secret")
	sub, user, ok := cfg.verifyJWT(valid)
	if !ok || sub != "alice" || len(user.Roles) != 1 || user.Roles[0] != "all_access" {
		t.Fatalf("expected valid JWT for alice, got ok=%v sub=%q roles=%v", ok, sub, user.Roles)
	}

	expired := makeTestJWT(t, map[string]any{
		"sub": "alice", "iss": "https://idp.test", "aud": "slop", "exp": now - 5,
	}, "test-secret")
	if _, _, ok := cfg.verifyJWT(expired); ok {
		t.Fatal("expected expired JWT to fail")
	}

	badSig := makeTestJWT(t, map[string]any{
		"sub": "alice", "iss": "https://idp.test", "aud": "slop", "exp": now + 60,
	}, "wrong-secret")
	if _, _, ok := cfg.verifyJWT(badSig); ok {
		t.Fatal("expected wrong-signature JWT to fail")
	}

	badIss := makeTestJWT(t, map[string]any{
		"sub": "alice", "iss": "https://evil.test", "aud": "slop", "exp": now + 60,
	}, "test-secret")
	if _, _, ok := cfg.verifyJWT(badIss); ok {
		t.Fatal("expected wrong-issuer JWT to fail")
	}
}
