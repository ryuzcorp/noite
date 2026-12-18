package edge

import (
	"context"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

func previewRequest(method, host, target string, cookies ...string) *http.Request {
	r := httptest.NewRequest(method, "http://"+host+target, nil)
	ctx := context.WithValue(r.Context(), caddyhttp.VarsCtxKey, map[string]any{
		caddyhttp.ClientIPVarKey: "203.0.113.9",
	})
	r = r.WithContext(ctx)
	for _, cookie := range cookies {
		r.Header.Add("Cookie", cookie)
	}
	return r
}

func TestIsPreviewHandback(t *testing.T) {
	gated := Route{Kind: KindEnv, Gated: true}.mode()
	plain := Route{Kind: KindEnv}.mode()
	cases := []struct {
		path string
		mode Mode
		want bool
	}{
		{"/__noite/auth", gated, true},
		{"/__noite/preview-auth", gated, true},
		{"/__noite/preview-auth/callback", gated, true},
		{"/__noite/auth/extra", gated, false},
		{"/__noite/preview", gated, false},
		{"/", gated, false},
		{"/__noite/auth", plain, false},
		{"/__noite/preview-auth", plain, false},
	}
	for _, tc := range cases {
		if got := isPreviewHandback(tc.path, tc.mode); got != tc.want {
			t.Errorf("isPreviewHandback(%q) = %v, want %v", tc.path, got, tc.want)
		}
	}
}

// A runner-owned preview-auth hand-back bypasses isolation and every response
// wrapper: the runner reads the preview cookies unchanged and its own
// __Host-noite_preview Set-Cookie reaches the browser byte-identically, while
// all route vars still publish for the static config.
func TestPreviewHandbackBypassesIsolationAndPublishesVars(t *testing.T) {
	awake := Route{
		Kind: KindEnv, ProjectID: "proj-1", Upstream: "127.0.0.1:20011",
		Gated: true, Isolate: true, VoidAccess: true,
	}
	sleeping := Route{
		Kind: KindEnv, ProjectID: "proj-2", Upstream: "127.0.0.1:20012",
		Gated: true, Isolate: true, Asleep: true,
	}
	testHandler(t, &Table{
		Generation: 1,
		Exact: map[string]Route{
			"preview.example":  awake,
			"sleeping.example": sleeping,
		},
		StatePrefix:  "/.noite",
		CookiePrefix: "__Host-n.",
	})

	const initial = "__Host-noite_preview=p; __noite_preview=legacy; tossed=victim; __Host-noite_session=s; __Host-n.sid=1"
	awakeVars := map[string]string{
		VarRoute:      KindEnv,
		VarUpstream:   "127.0.0.1:20011",
		VarProject:    "proj-1",
		VarGate:       "1",
		VarHold:       "1",
		VarVoidAccess: "1",
		VarWake:       "",
	}
	sleepingVars := map[string]string{
		VarRoute:      KindEnv,
		VarUpstream:   "127.0.0.1:20012",
		VarProject:    "proj-2",
		VarGate:       "1",
		VarWake:       "1",
		VarHold:       "",
		VarVoidAccess: "",
	}
	cases := []struct {
		host string
		path string
		vars map[string]string
	}{
		{"preview.example", "/__noite/auth", awakeVars},
		{"preview.example", "/__noite/preview-auth/callback", awakeVars},
		{"sleeping.example", "/__noite/preview-auth", sleepingVars},
	}
	for _, tc := range cases {
		var gotCookie string
		gotVars := map[string]string{}
		next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
			gotCookie = r.Header.Get("Cookie")
			for _, name := range []string{VarRoute, VarUpstream, VarProject, VarGate, VarWake, VarHold, VarVoidAccess} {
				v, _ := caddyhttp.GetVar(r.Context(), name).(string)
				gotVars[name] = v
			}
			w.Header().Add("Set-Cookie", "__Host-noite_preview=runner; Path=/; Secure; HttpOnly")
			w.Header().Add("Set-Cookie", "__noite_preview=runner-legacy; Path=/")
			w.Header().Set("Content-Type", "text/html")
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte("<html><body>runner</body></html>"))
			return nil
		})
		w := httptest.NewRecorder()
		if err := (&EdgeRoutes{}).ServeHTTP(w, previewRequest(http.MethodGet, tc.host, tc.path, initial), next); err != nil {
			t.Fatalf("%s%s: %v", tc.host, tc.path, err)
		}
		if gotCookie != initial {
			t.Fatalf("%s%s: next saw cookie %q, want untouched %q", tc.host, tc.path, gotCookie, initial)
		}
		for name, want := range tc.vars {
			if got := gotVars[name]; got != want {
				t.Errorf("%s%s: var %s = %q, want %q", tc.host, tc.path, name, got, want)
			}
		}
		cookies := w.Header().Values("Set-Cookie")
		if len(cookies) != 2 || cookies[0] != "__Host-noite_preview=runner; Path=/; Secure; HttpOnly" || cookies[1] != "__noite_preview=runner-legacy; Path=/" {
			t.Fatalf("%s%s: runner Set-Cookie rewritten: %v", tc.host, tc.path, cookies)
		}
		if body := w.Body.String(); body != "<html><body>runner</body></html>" {
			t.Fatalf("%s%s: runner body transformed: %q", tc.host, tc.path, body)
		}
	}
}

// The hand-back fast path still passes through the state page and budgets.
func TestPreviewHandbackKeepsStateAndLimits(t *testing.T) {
	held := Route{
		Kind: KindEnv, ProjectID: "proj-1", Upstream: "127.0.0.1:20011",
		Gated: true, Isolate: true, State: StateHeld,
	}
	limited := Route{
		Kind: KindEnv, ProjectID: "proj-2", Upstream: "127.0.0.1:20012",
		Gated: true, Isolate: true, ClientRPM: 6, ClientZone: "c_preview",
	}
	handler := testHandler(t, &Table{
		Generation: 1,
		Exact: map[string]Route{
			"held.example":    held,
			"limited.example": limited,
		},
		StatePrefix:  "/.noite",
		CookiePrefix: "__Host-n.",
	})

	called := false
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		called = true
		w.WriteHeader(http.StatusOK)
		return nil
	})
	w := httptest.NewRecorder()
	if err := handler.ServeHTTP(w, previewRequest(http.MethodGet, "held.example", "/__noite/auth"), next); err != nil {
		t.Fatalf("held hand-back: %v", err)
	}
	if called || w.Code != http.StatusServiceUnavailable {
		t.Fatalf("held hand-back: next=%v status=%d, want state page", called, w.Code)
	}

	// rpm 6 rounds to one request per 10 s window.
	for i, want := range []int{http.StatusOK, http.StatusTooManyRequests} {
		w := httptest.NewRecorder()
		if err := handler.ServeHTTP(w, previewRequest(http.MethodGet, "limited.example", "/__noite/preview-auth"), next); err != nil {
			t.Fatalf("limited hand-back %d: %v", i, err)
		}
		if w.Code != want {
			t.Fatalf("limited hand-back %d: status %d, want %d", i, w.Code, want)
		}
	}
}

// On a gated isolated route the preview gate cookies survive the request
// transformation so forward_auth @is_gated can read them, while tossed,
// session and reserved auth cookies are still stripped; the response still
// drops any platform/preview Set-Cookie from the app.
func TestGatedIsolatedRequestKeepsPreviewCookiesForForwardAuth(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
	route := Route{
		Kind: KindEnv, ProjectID: "proj-1", Upstream: "127.0.0.1:20011",
		Gated: true, Isolate: true,
	}
	handler := testHandler(t, &Table{
		Generation:   1,
		Exact:        map[string]Route{"preview.example": route},
		StatePrefix:  "/.noite",
		CookiePrefix: "__Host-n.",
		Authz:        authzFor(h, "/.noite/auth"),
	})
	var seen string
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		seen = r.Header.Get("Cookie")
		w.Header().Add("Set-Cookie", "__Host-noite_preview=forged; Path=/")
		w.Header().Add("Set-Cookie", "__Host-noite_session=forged; Path=/")
		w.Header().Add("Set-Cookie", "__noite_preview=forged; Path=/")
		w.Header().Add("Set-Cookie", "good=1; Path=/")
		w.Header().Set("Content-Type", "text/html")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("<html><head></head><body>app</body></html>"))
		return nil
	})
	r := authzRequest(http.MethodGet, "preview.example", "/")
	r.Header.Set("Cookie", "__Host-noite_preview=p; __noite_preview=legacy; tossed=victim; __Host-n.sid=1; __Host-noite_session=s; __Host-outer-access=attested")
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	const want = "__Host-noite_preview=p; __noite_preview=legacy; sid=1"
	if seen != want {
		t.Fatalf("next saw cookie %q, want %q", seen, want)
	}
	if c := h.capture(t); c.body.Cookies["__Host-outer-access"] != "attested" {
		t.Fatalf("hook reserved cookies = %v", c.body.Cookies)
	}
	cookies := rec.Header().Values("Set-Cookie")
	if len(cookies) != 1 || cookies[0] != "__Host-n.good=1; Path=/; Secure" {
		t.Fatalf("response cookies = %v", cookies)
	}
}

// Non-gated isolated routes keep dropping the preview-gate cookies from
// incoming requests.
func TestNonGatedIsolatedRequestStripsPreviewCookies(t *testing.T) {
	route := tenantRoute()
	route.Isolate = true
	testHandler(t, stateTable(route))
	var seen string
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		seen = r.Header.Get("Cookie")
		w.WriteHeader(http.StatusOK)
		return nil
	})
	r := previewRequest(http.MethodGet, "app.noite.localhost", "/",
		"__Host-noite_preview=p; __noite_preview=legacy; tossed=victim; __Host-noite_session=s; __Host-n.sid=1")
	rec := httptest.NewRecorder()
	if err := (&EdgeRoutes{}).ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if seen != "sid=1" {
		t.Fatalf("next saw cookie %q, want only host-locked app cookie", seen)
	}
}

// A tenant app response can never set the platform session or either
// preview-gate cookie, even on an isolated route.
func TestTenantResponseCannotSetPlatformCookies(t *testing.T) {
	route := tenantRoute()
	route.Isolate = true
	testHandler(t, stateTable(route))
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		w.Header().Add("Set-Cookie", "__Host-noite_session=s; Path=/")
		w.Header().Add("Set-Cookie", "__Host-noite_preview=p; Path=/")
		w.Header().Add("Set-Cookie", "__noite_preview=l; Path=/; Domain=noite.localhost")
		w.Header().Add("Set-Cookie", "sid=ok; Path=/")
		w.Header().Set("Content-Type", "text/html")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("<html><head></head><body>ok</body></html>"))
		return nil
	})
	rec := httptest.NewRecorder()
	if err := (&EdgeRoutes{}).ServeHTTP(rec, previewRequest(http.MethodGet, "app.noite.localhost", "/"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	cookies := rec.Header().Values("Set-Cookie")
	if len(cookies) != 1 || cookies[0] != "__Host-n.sid=ok; Path=/; Secure" {
		t.Fatalf("response cookies = %v, want only host-locked app cookie", cookies)
	}
}
