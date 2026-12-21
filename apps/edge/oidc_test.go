package edge

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

// oidcRoute is a live tenant route with the Void access gate armed: the
// ordinary path runs the gate (edge_void_access=1), the OIDC documents
// must not.
func oidcRoute() Route {
	return Route{
		Kind:       KindTenant,
		ProjectID:  "proj-1",
		Upstream:   "127.0.0.1:20011",
		VoidAccess: true,
	}
}

func oidcTable(route Route) *Table {
	return &Table{
		Generation: 1,
		Exact:      map[string]Route{"app.example": route},
	}
}

// doOIDC runs one request through the module and reports the terminal
// handler outcome.
func doOIDC(t *testing.T, h *EdgeRoutes, method, host, path string, next caddyhttp.Handler) *httptest.ResponseRecorder {
	t.Helper()
	r := requestWithVars(host)
	r.Method = method
	r.URL.Path = path
	w := httptest.NewRecorder()
	if err := h.ServeHTTP(w, r, next); err != nil {
		t.Fatalf("ServeHTTP: %v", err)
	}
	return w
}

func TestCelloOIDCProxiedAnonymously(t *testing.T) {
	h := testHandler(t, oidcTable(oidcRoute()))
	next, called := nextOK(map[string]string{VarUpstream: "127.0.0.1:20011"})
	w := doOIDC(t, h, http.MethodGet, "app.example", "/_cello/oidc/accounts/abc123/.well-known/openid-configuration", next)
	if w.Code != http.StatusOK {
		t.Fatalf("code = %d, want 200", w.Code)
	}
	if !called.Load() {
		t.Fatal("OIDC document never reached the fleet upstream")
	}
}

func TestCelloOIDCBypassesVoidAccessGate(t *testing.T) {
	h := testHandler(t, oidcTable(oidcRoute()))
	var voidAccess string
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		voidAccess, _ = caddyhttp.GetVar(r.Context(), VarVoidAccess).(string)
		w.WriteHeader(http.StatusOK)
		return nil
	})
	// The ordinary path runs the gate.
	doOIDC(t, h, http.MethodGet, "app.example", "/app", next)
	if voidAccess != "1" {
		t.Fatalf("edge_void_access on /app = %q, want 1", voidAccess)
	}
	// The OIDC document on the same route does not.
	voidAccess = "unset"
	doOIDC(t, h, http.MethodGet, "app.example", "/_cello/oidc/accounts/abc123/.well-known/jwks.json", next)
	if voidAccess != "" {
		t.Fatalf("edge_void_access on OIDC path = %q, want empty", voidAccess)
	}
}

func TestCelloOIDCRejectsNonGetHead(t *testing.T) {
	h := testHandler(t, oidcTable(oidcRoute()))
	next, called := nextOK(nil)
	for _, method := range []string{http.MethodPost, http.MethodPut, http.MethodDelete} {
		w := doOIDC(t, h, method, "app.example", "/_cello/oidc/accounts/abc123/.well-known/openid-configuration", next)
		if w.Code != http.StatusMethodNotAllowed {
			t.Fatalf("%s code = %d, want 405", method, w.Code)
		}
		if got := w.Header().Get("Allow"); got != "GET, HEAD" {
			t.Fatalf("%s Allow = %q, want GET, HEAD", method, got)
		}
	}
	if called.Load() {
		t.Fatal("refused OIDC request reached the fleet upstream")
	}
}

func TestCelloOIDCPrefixIsStrict(t *testing.T) {
	h := testHandler(t, oidcTable(oidcRoute()))
	for _, path := range []string{
		"/_cello/oidc",      // no trailing slash: not the document tree
		"/_cello/other",     // other platform paths stay on the Worker
		"/app/_cello/oidc/", // mid-path segment, not the prefix
		// Exact document shapes only: anything else falls through to the
		// tenant Worker, so it must stay behind the Void access gate.
		"/_cello/oidc/accounts/abc123/.well-known/openid-configuration/extra",
		"/_cello/oidc/accounts/abc123/.well-known/",
		"/_cello/oidc/accounts/abc123/.well-known",
		"/_cello/oidc/accounts//.well-known/jwks.json",
		"/_cello/oidc/accounts/abc123/.well-known/JWKS.JSON",
		"/_cello/oidc/accounts/abc123/federated/.well-known/openid-configuration/extra",
		"/_cello/oidc/accounts/abc123/federated/.well-known/",
		"/_cello/oidc/accounts/abc123/federated/jwks.json",
		"/_cello/oidc/accounts/abc 123/.well-known/jwks.json",
		"/_cello/oidc/accounts/" + strings.Repeat("a", 65) + "/.well-known/jwks.json",
	} {
		var voidAccess string
		next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
			voidAccess, _ = caddyhttp.GetVar(r.Context(), VarVoidAccess).(string)
			w.WriteHeader(http.StatusOK)
			return nil
		})
		w := doOIDC(t, h, http.MethodGet, "app.example", path, next)
		if w.Code != http.StatusOK {
			t.Fatalf("%s code = %d, want 200", path, w.Code)
		}
		if voidAccess != "1" {
			t.Fatalf("%s bypassed the gate (edge_void_access = %q)", path, voidAccess)
		}
	}
}

func TestCelloOIDCDotSegmentsStayGated(t *testing.T) {
	h := testHandler(t, oidcTable(oidcRoute()))
	bypass := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		if v, _ := caddyhttp.GetVar(r.Context(), VarVoidAccess).(string); v == "" {
			w.WriteHeader(http.StatusTeapot)
		} else {
			w.WriteHeader(http.StatusOK)
		}
		return nil
	})
	// Dot-segment and encoded traversals must never match an account, and
	// must stay behind the gate (200 here, never the 418 bypass marker).
	for _, tc := range []struct{ path, raw string }{
		{"/_cello/oidc/accounts/../.well-known/jwks.json", ""},
		{"/_cello/oidc/accounts/./.well-known/jwks.json", ""},
		{"/_cello/oidc/accounts/%2e%2e/.well-known/jwks.json", "/_cello/oidc/accounts/%2e%2e/.well-known/jwks.json"},
		{"/_cello/oidc/accounts/%2e/.well-known/jwks.json", "/_cello/oidc/accounts/%2e/.well-known/jwks.json"},
		{"/_cello/oidc/accounts/abc%2f..%2f/.well-known/jwks.json", "/_cello/oidc/accounts/abc%2f..%2f/.well-known/jwks.json"},
		{"/_cello/oidc/accounts/abc123/.well-known/%6akws.json", "/_cello/oidc/accounts/abc123/.well-known/%6akws.json"},
	} {
		r := requestWithVars("app.example")
		r.Method = http.MethodGet
		r.URL.Path = tc.path
		if tc.raw != "" {
			r.URL.RawPath = tc.raw
		}
		w := httptest.NewRecorder()
		if err := h.ServeHTTP(w, r, bypass); err != nil {
			t.Fatalf("%s ServeHTTP: %v", tc.path, err)
		}
		if w.Code != http.StatusOK {
			t.Fatalf("%s code = %d, want 200 (gated)", tc.path, w.Code)
		}
	}
}

func TestCelloOIDCExactShapesBypass(t *testing.T) {
	h := testHandler(t, oidcTable(oidcRoute()))
	for _, path := range []string{
		"/_cello/oidc/accounts/abc123/.well-known/openid-configuration",
		"/_cello/oidc/accounts/abc123/.well-known/jwks.json",
		"/_cello/oidc/accounts/abc123/.well-known/jwks",
		"/_cello/oidc/accounts/abc123/federated/.well-known/openid-configuration",
		"/_cello/oidc/accounts/a.B_c-d/.well-known/jwks.json",
	} {
		var voidAccess = "unset"
		next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
			voidAccess, _ = caddyhttp.GetVar(r.Context(), VarVoidAccess).(string)
			w.WriteHeader(http.StatusOK)
			return nil
		})
		w := doOIDC(t, h, http.MethodGet, "app.example", path, next)
		if w.Code != http.StatusOK {
			t.Fatalf("%s code = %d, want 200", path, w.Code)
		}
		if voidAccess != "" {
			t.Fatalf("%s ran the gate (edge_void_access = %q)", path, voidAccess)
		}
	}
}

func TestCelloOIDCNeedsFleetUpstream(t *testing.T) {
	// A parked route has no fleet yet (fallback upstream + rewrite): the
	// OIDC path falls through to normal handling instead of bypassing.
	// The parked route arms the gate, so fallthrough publishes
	// edge_void_access=1 while the bypass would leave it empty.
	parked := Route{Kind: KindEnvPark, ProjectID: "proj-1", State: "active", VoidAccess: true, Upstream: "127.0.0.1:8080", Rewrite: "/v1/edge/fallback"}
	h := testHandler(t, oidcTable(parked))
	var voidAccess = "unset"
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		voidAccess, _ = caddyhttp.GetVar(r.Context(), VarVoidAccess).(string)
		w.WriteHeader(http.StatusOK)
		return nil
	})
	doOIDC(t, h, http.MethodGet, "app.example", "/_cello/oidc/accounts/abc123/.well-known/openid-configuration", next)
	if voidAccess != "1" {
		t.Fatalf("parked OIDC path edge_void_access = %q, want 1 (normal handling)", voidAccess)
	}
}

func TestCelloOIDCOnlyOnAppShapes(t *testing.T) {
	// Platform (proxy-shape) routes never take the OIDC bypass: the method
	// gate does not apply and the request flows untouched.
	h := testHandler(t, oidcTable(Route{Kind: KindAPI, Upstream: "127.0.0.1:20001"}))
	next, called := nextOK(map[string]string{VarUpstream: "127.0.0.1:20001"})
	w := doOIDC(t, h, http.MethodPost, "app.example", "/_cello/oidc/accounts/abc123/.well-known/openid-configuration", next)
	if w.Code != http.StatusOK {
		t.Fatalf("code = %d, want 200", w.Code)
	}
	if !called.Load() {
		t.Fatal("platform route OIDC-shaped path never reached the upstream")
	}
}
