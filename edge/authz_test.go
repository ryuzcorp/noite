package edge

import (
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

// authzHook is one test hook: it captures the signed request and answers
// with the test's chosen status/headers/body.
type authzHook struct {
	server  *httptest.Server
	secret  string
	calls   atomic.Int32
	last    atomic.Pointer[hookCapture]
	respond func(w http.ResponseWriter)
}

type hookCapture struct {
	header http.Header
	raw    []byte
	body   authzPayload
}

func newAuthzHook(t *testing.T, secret string, respond func(http.ResponseWriter)) *authzHook {
	t.Helper()
	h := &authzHook{secret: secret}
	h.server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		h.calls.Add(1)
		raw, err := io.ReadAll(r.Body)
		if err != nil {
			t.Errorf("hook read body: %v", err)
		}
		var payload authzPayload
		if err := json.Unmarshal(raw, &payload); err != nil {
			t.Errorf("hook payload: %v", err)
		}
		h.last.Store(&hookCapture{header: r.Header.Clone(), raw: raw, body: payload})
		respond(w)
	}))
	t.Cleanup(h.server.Close)
	return h
}

func (h *authzHook) capture(t *testing.T) hookCapture {
	t.Helper()
	got := h.last.Load()
	if got == nil {
		t.Fatal("hook was not called")
	}
	return *got
}

// authzFor builds the table hook config against a test server path.
func authzFor(h *authzHook, challenge string) *Authz {
	return &Authz{
		URL:           h.server.URL + "/edge-auth",
		Secret:        h.secret,
		TimeoutMS:     500,
		Cookies:       []string{"__Host-outer-access"},
		ChallengePath: challenge,
	}
}

// authzTable installs a table with one authz-armed app route.
func authzTable(t *testing.T, h *authzHook, kind, projectID string, mutate func(*Route)) *EdgeRoutes {
	t.Helper()
	route := Route{
		Kind:      kind,
		ProjectID: projectID,
		Upstream:  "127.0.0.1:20011",
	}
	if mutate != nil {
		mutate(&route)
	}
	table := &Table{
		Generation:   1,
		Exact:        map[string]Route{"myapp.example": route},
		StatePrefix:  "/.noite",
		CookiePrefix: "__Host-n.",
		Authz:        authzFor(h, "/.noite/auth"),
	}
	return testHandler(t, table)
}

// authzRequest builds a request with Caddy's client-IP var set.
func authzRequest(method, host, target string) *http.Request {
	r := httptest.NewRequest(method, "http://"+host+target, nil)
	ctx := context.WithValue(r.Context(), caddyhttp.VarsCtxKey, map[string]any{
		caddyhttp.ClientIPVarKey: "203.0.113.9",
	})
	return r.WithContext(ctx)
}

func servingNext(body string) (caddyhttp.Handler, *atomic.Bool) {
	called := &atomic.Bool{}
	return caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		called.Store(true)
		w.Header().Set("Set-Cookie", "__Host-outer-access=app-forged; Path=/")
		_, _ = w.Write([]byte(body))
		return nil
	}), called
}

// TestAuthzAllowMintsIdentityAndKeepsReservedCookiesOutOfTheApp pins the
// wire identity: project from the route, no client header or app cookie,
// only reserved auth cookies, signed with the operator secret.
func TestAuthzAllowMintsIdentityAndKeepsReservedCookiesOutOfTheApp(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter) {
		w.WriteHeader(http.StatusNoContent)
	})
	handler := authzTable(t, h, KindTenant, "proj-1", nil)
	next, called := servingNext("app")
	var seenCookie string
	next = wrappedNext(t, next, func(r *http.Request) { seenCookie = r.Header.Get("Cookie") })

	r := authzRequest(http.MethodGet, "myapp.example", "/hello?x=1&y=2")
	r.Header.Set("Cookie", "app=1; __Host-outer-access=attested; __Host-other=2")
	r.Header.Set("Authorization", "Bearer platform-token")
	r.Header.Set("X-Noite-Project-Id", "spoofed")
	r.Header.Set("X-Forwarded-For", "198.51.100.7")
	r.Header.Set("X-Noite-Look", "not-a-look-token")
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if !called.Load() {
		t.Fatal("allowed request did not reach the app")
	}
	if rec.Code != http.StatusOK || rec.Body.String() != "app" {
		t.Fatalf("response = %d %q", rec.Code, rec.Body.String())
	}
	if got := rec.Header().Get("Cache-Control"); got != "private, no-store" {
		t.Fatalf("cache-control = %q", got)
	}
	for _, cookie := range rec.Header().Values("Set-Cookie") {
		if strings.Contains(cookie, "__Host-outer-access") {
			t.Fatalf("app forged a reserved cookie: %q", cookie)
		}
	}
	if strings.Contains(seenCookie, "__Host-outer-access") {
		t.Fatalf("reserved cookie reached the app: %q", seenCookie)
	}
	if !strings.Contains(seenCookie, "app=1") {
		t.Fatalf("app cookie was dropped: %q", seenCookie)
	}
	c := h.capture(t)
	if c.header.Get("Authorization") != "" || c.header.Get("X-Forwarded-For") != "" ||
		c.header.Get("Cookie") != "" || c.header.Get("X-Noite-Project-Id") != "" {
		t.Fatalf("hook saw client headers: %v", c.header)
	}
	if c.header.Get("X-Noite-Edge-Auth") != "1" {
		t.Fatalf("missing version header: %v", c.header)
	}
	if !strings.HasPrefix(c.header.Get("X-Noite-Edge-Auth-Signature"), "sha256=") {
		t.Fatalf("missing signature: %v", c.header)
	}
	wantSig := "sha256=" + signAuthz("hook-secret", c.header.Get("X-Noite-Edge-Auth-Timestamp"), c.raw)
	if got := c.header.Get("X-Noite-Edge-Auth-Signature"); got != wantSig {
		t.Fatalf("signature = %q, want %q", got, wantSig)
	}
	if c.body.Version != 1 || c.body.ProjectID != "proj-1" || c.body.Host != "myapp.example" ||
		c.body.Surface != "live" || c.body.Method != "GET" || c.body.Path != "/hello" ||
		c.body.Query != "x=1&y=2" || c.body.ClientIP != "203.0.113.9" {
		t.Fatalf("identity = %+v", c.body)
	}
	if len(c.body.Cookies) != 1 || c.body.Cookies["__Host-outer-access"] != "attested" {
		t.Fatalf("hook cookies = %v", c.body.Cookies)
	}
	if c.body.Form != "" {
		t.Fatalf("ordinary app check carried form %q", c.body.Form)
	}
	if strings.Contains(string(c.raw), "platform-token") || strings.Contains(string(c.raw), "noite_look") {
		t.Fatalf("hook body leaked a credential: %s", c.raw)
	}
	if len(c.body.RequestID) != 32 {
		t.Fatalf("request id = %q", c.body.RequestID)
	}
}

// wrappedNext runs a before-hook on the request then the next handler.
func wrappedNext(t *testing.T, next caddyhttp.Handler, before func(*http.Request)) caddyhttp.Handler {
	t.Helper()
	return caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		before(r)
		return next.ServeHTTP(w, r)
	})
}

// TestAuthzDenyAllowlistsHeaders pins the refusal path: only a rooted
// relative Location, reserved cookies, and a text content type survive.
func TestAuthzDenyAllowlistsHeaders(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter) {
		w.Header().Set("Location", "//evil.example")
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		w.Header().Set("X-Secret", "leak")
		w.Header().Add("Set-Cookie", "__Host-outer-access=ok; Domain=evil.example; Path=/x; HttpOnly")
		w.Header().Add("Set-Cookie", "foreign=1; Path=/")
		w.WriteHeader(http.StatusForbidden)
		_, _ = w.Write([]byte("<p>denied</p>"))
	})
	handler := authzTable(t, h, KindTenant, "proj-1", nil)
	next, called := servingNext("app")
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if called.Load() {
		t.Fatal("denied request reached the app")
	}
	if rec.Code != http.StatusForbidden || rec.Body.String() != "<p>denied</p>" {
		t.Fatalf("response = %d %q", rec.Code, rec.Body.String())
	}
	if rec.Header().Get("Location") != "" || rec.Header().Get("X-Secret") != "" {
		t.Fatalf("unsafe headers forwarded: %v", rec.Header())
	}
	if got := rec.Header().Get("Content-Type"); got != "text/html; charset=utf-8" {
		t.Fatalf("content-type = %q", got)
	}
	cookies := rec.Header().Values("Set-Cookie")
	if len(cookies) != 1 || !strings.HasPrefix(cookies[0], "__Host-outer-access=ok; Path=/; Secure") {
		t.Fatalf("cookies = %v", cookies)
	}
	if strings.Contains(cookies[0], "Domain=") || strings.Contains(cookies[0], "Path=/x") {
		t.Fatalf("cookie not host-locked: %q", cookies[0])
	}
	if rec.Header().Get("Cache-Control") != "no-store" {
		t.Fatalf("denial cache-control = %q", rec.Header().Get("Cache-Control"))
	}

	// A rooted relative Location is passed through.
	h2 := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter) {
		w.Header().Set("Location", "/continue?x=1")
		w.WriteHeader(http.StatusFound)
	})
	rec = httptest.NewRecorder()
	if err := authzTable(t, h2, KindTenant, "proj-1", nil).
		ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusFound || rec.Header().Get("Location") != "/continue?x=1" {
		t.Fatalf("redirect = %d %q", rec.Code, rec.Header().Get("Location"))
	}
}

// TestAuthzLocationRejectsUnsafeShapes pins every rejected Location shape.
func TestAuthzLocationRejectsUnsafeShapes(t *testing.T) {
	for _, loc := range []string{
		"", "//evil.example", "https://evil.example", "/ok/../x", "/%2fevil", "/%2Fevil",
		"/%5cevil", "/%00", "/a\\b", "/a\nb",
	} {
		if safeAuthzLocation(loc) {
			t.Errorf("safeAuthzLocation(%q) = true", loc)
		}
	}
	for _, loc := range []string{"/", "/auth/login", "/path?x=1", "/#frag"} {
		if !safeAuthzLocation(loc) {
			t.Errorf("safeAuthzLocation(%q) = false", loc)
		}
	}
}

// TestAuthzFailsClosed pins transport failures, timeouts, invalid
// decisions and oversized answers: no forwarding, no wake, no leak.
func TestAuthzFailsClosed(t *testing.T) {
	cases := map[string]func(http.ResponseWriter){
		"invalid status": func(w http.ResponseWriter) { w.WriteHeader(http.StatusOK) },
		"server error":   func(w http.ResponseWriter) { w.WriteHeader(http.StatusInternalServerError) },
		"oversized body": func(w http.ResponseWriter) {
			w.WriteHeader(http.StatusForbidden)
			_, _ = w.Write([]byte(strings.Repeat("x", maxAuthzResponse+1)))
		},
	}
	for name, respond := range cases {
		t.Run(name, func(t *testing.T) {
			h := newAuthzHook(t, "hook-secret", respond)
			handler := authzTable(t, h, KindTenant, "proj-1", nil)
			next, called := servingNext("app")
			rec := httptest.NewRecorder()
			if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
				t.Fatalf("serve: %v", err)
			}
			if called.Load() {
				t.Fatal("failed-open: request reached the app")
			}
			if rec.Code != http.StatusServiceUnavailable || rec.Body.String() != "authorization unavailable\n" {
				t.Fatalf("response = %d %q", rec.Code, rec.Body.String())
			}
			if rec.Header().Get("Cache-Control") != "no-store" {
				t.Fatalf("cache-control = %q", rec.Header().Get("Cache-Control"))
			}
		})
	}
	t.Run("timeout", func(t *testing.T) {
		h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter) {
			time.Sleep(250 * time.Millisecond)
			w.WriteHeader(http.StatusNoContent)
		})
		handler := authzTable(t, h, KindTenant, "proj-1", func(r *Route) {})
		// Replace the timeout with the minimum so the test stays fast.
		handler = testHandler(t, &Table{
			Generation:  1,
			Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011"}},
			StatePrefix: "/.noite",
			Authz: &Authz{
				URL: h.server.URL + "/edge-auth", Secret: "hook-secret", TimeoutMS: 100,
				Cookies: []string{"__Host-outer-access"},
			},
		})
		next, called := servingNext("app")
		rec := httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		if called.Load() || rec.Code != http.StatusServiceUnavailable {
			t.Fatalf("timeout response = %d, next=%v", rec.Code, called.Load())
		}
	})
	t.Run("unreachable", func(t *testing.T) {
		h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter) { w.WriteHeader(http.StatusNoContent) })
		handler := authzTable(t, h, KindTenant, "proj-1", nil)
		h.server.Close()
		next, called := servingNext("app")
		rec := httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		if called.Load() || rec.Code != http.StatusServiceUnavailable {
			t.Fatalf("unreachable response = %d, next=%v", rec.Code, called.Load())
		}
	})
}

// TestAuthzBeforeWakeAndCoversCustomAndPreview pins ordering and route
// coverage: deny never publishes wake/hold/upstream vars, and custom plus
// preview routes carry their own project id and surface.
func TestAuthzBeforeWakeAndCoversCustomAndPreview(t *testing.T) {
	for _, tc := range []struct {
		kind, surface string
		route         Route
	}{
		{"custom", "live", Route{Kind: KindCustom, ProjectID: "proj-custom", Upstream: "127.0.0.1:20011"}},
		{"preview", "preview", Route{Kind: KindEnv, ProjectID: "proj-preview", Upstream: "127.0.0.1:20011", Asleep: true}},
	} {
		t.Run(tc.kind, func(t *testing.T) {
			h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter) { w.WriteHeader(http.StatusForbidden) })
			handler := testHandler(t, &Table{
				Generation:  1,
				Exact:       map[string]Route{"app.example": tc.route},
				StatePrefix: "/.noite",
				Authz:       authzFor(h, ""),
			})
			next, called := servingNext("app")
			rec := httptest.NewRecorder()
			r := authzRequest(http.MethodGet, "app.example", "/")
			if err := handler.ServeHTTP(rec, r, next); err != nil {
				t.Fatalf("serve: %v", err)
			}
			if called.Load() || rec.Code != http.StatusForbidden {
				t.Fatalf("deny response = %d next=%v", rec.Code, called.Load())
			}
			if v, _ := caddyhttp.GetVar(r.Context(), VarWake).(string); v != "" {
				t.Fatalf("deny published wake: %q", v)
			}
			if v, _ := caddyhttp.GetVar(r.Context(), VarHold).(string); v != "" {
				t.Fatalf("deny published hold: %q", v)
			}
			c := h.capture(t)
			if c.body.ProjectID != tc.route.ProjectID || c.body.Surface != tc.surface {
				t.Fatalf("identity = %+v", c.body)
			}
		})
	}
}

// TestAuthzChallengeIsExactBoundedAndBudgeted pins the challenge contract:
// exact canonical path, GET/HEAD/POST only, bounded body in `form`,
// budgets spent before dispatch, never forwarded to the app.
func TestAuthzChallengeIsExactBoundedAndBudgeted(t *testing.T) {
	var capturedForm atomic.Value
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter) {
		w.Header().Set("Location", "/continue")
		w.Header().Add("Set-Cookie", "__Host-outer-access=granted; Path=/")
		w.WriteHeader(http.StatusSeeOther)
	})
	handler := authzTable(t, h, KindTenant, "proj-1", nil)

	body := "email=a%40b.example&code=123"
	r := authzRequest(http.MethodPost, "myapp.example", "/.noite/auth?noite_look=secret")
	r.Header.Set("X-Noite-Look", "secret")
	r.Body = io.NopCloser(strings.NewReader(body))
	next, called := servingNext("app")
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if called.Load() {
		t.Fatal("challenge reached the app")
	}
	if rec.Code != http.StatusSeeOther || rec.Header().Get("Location") != "/continue" {
		t.Fatalf("challenge response = %d %q", rec.Code, rec.Header().Get("Location"))
	}
	if rec.Header().Get("Cache-Control") != "no-store" {
		t.Fatalf("challenge cache-control = %q", rec.Header().Get("Cache-Control"))
	}
	c := h.capture(t)
	raw, err := base64.StdEncoding.DecodeString(c.body.Form)
	if err != nil || string(raw) != body {
		t.Fatalf("form = %q (%v)", c.body.Form, err)
	}
	if c.body.Method != http.MethodPost || c.body.Path != "/.noite/auth" || c.body.Query != "" {
		t.Fatalf("challenge identity = %+v", c.body)
	}
	if strings.Contains(string(c.raw), "secret") {
		t.Fatalf("challenge hook saw the look credential: %s", c.raw)
	}
	capturedForm.Store(c.body.Form)

	// GET carries no form; PUT is refused without a hook call.
	before := h.calls.Load()
	rec = httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/.noite/auth"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if h.calls.Load() != before+1 || h.capture(t).body.Form != "" {
		t.Fatal("GET challenge must call the hook with no form")
	}
	rec = httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, authzRequest(http.MethodPut, "myapp.example", "/.noite/auth"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusMethodNotAllowed || h.calls.Load() != before+1 {
		t.Fatalf("PUT challenge = %d calls=%d", rec.Code, h.calls.Load())
	}
	// A subpath is not the challenge, and a traversal-shaped path never is.
	for _, path := range []string{"/.noite/auth/extra", "/.noite/auth%2fextra"} {
		rec = httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodPost, "myapp.example", path), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		if h.calls.Load() != before+1 || rec.Code != http.StatusNotFound {
			t.Fatalf("%s reached the hook or app: code=%d calls=%d", path, rec.Code, h.calls.Load())
		}
	}

	// Oversized form is refused before dispatch.
	big := strings.Repeat("x", maxAuthzForm+1)
	r = authzRequest(http.MethodPost, "myapp.example", "/.noite/auth")
	r.Body = io.NopCloser(strings.NewReader(big))
	rec = httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusRequestEntityTooLarge || h.calls.Load() != before+1 {
		t.Fatalf("oversized form = %d calls=%d", rec.Code, h.calls.Load())
	}

	// Challenge dispatch spends the rate budget before the hook.
	h2 := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter) { w.WriteHeader(http.StatusNoContent) })
	limited := testHandler(t, &Table{
		Generation: 1,
		Exact: map[string]Route{"myapp.example": {
			Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011",
			ClientRPM: 1, ClientZone: "z", AppRPM: 0,
		}},
		StatePrefix: "/.noite",
		Authz:       authzFor(h2, "/.noite/auth"),
	})
	rec = httptest.NewRecorder()
	if err := limited.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/.noite/auth"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusNoContent || h2.calls.Load() != 1 {
		t.Fatalf("first challenge = %d calls=%d", rec.Code, h2.calls.Load())
	}
	rec = httptest.NewRecorder()
	if err := limited.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/.noite/auth"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusTooManyRequests || h2.calls.Load() != 1 {
		t.Fatalf("second challenge = %d calls=%d", rec.Code, h2.calls.Load())
	}
}

// TestAuthzStateAndLookOrdering pins: a state page answers before the
// hook, and a look token (operator-granted) bypasses it but still gets a
// private/no-store response and never hands the credential to the hook.
func TestAuthzStateAndLookOrdering(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter) { w.WriteHeader(http.StatusNoContent) })
	route := Route{
		Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011",
		State:      StateHeld,
		LookTokens: []LookToken{{Hash: hashLookToken("look1"), Expires: time.Now().Unix() + 60}},
	}
	handler := testHandler(t, &Table{
		Generation: 1, Exact: map[string]Route{"myapp.example": route},
		StatePrefix: "/.noite", Authz: authzFor(h, "/.noite/auth"),
	})
	next, called := servingNext("app")

	// No token: state page, no hook.
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if h.calls.Load() != 0 || called.Load() || rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("held page = %d hook=%d next=%v", rec.Code, h.calls.Load(), called.Load())
	}

	// Look token: admitted, hook bypassed, no credential in the hook.
	r := authzRequest(http.MethodGet, "myapp.example", "/show?noite_look=look1&a=1")
	r.Header.Set("X-Noite-Look", "look1")
	rec = httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if !called.Load() || h.calls.Load() != 0 {
		t.Fatalf("look admit next=%v hook=%d", called.Load(), h.calls.Load())
	}
	if rec.Header().Get("Cache-Control") != "private, no-store" {
		t.Fatalf("look response cache-control = %q", rec.Header().Get("Cache-Control"))
	}
	if rec.Header().Get("Referrer-Policy") != "no-referrer" {
		t.Fatalf("look response referrer-policy = %q", rec.Header().Get("Referrer-Policy"))
	}

	// A normal (active) request still hands no look credential to the hook.
	active := testHandler(t, &Table{
		Generation: 1,
		Exact: map[string]Route{"myapp.example": {
			Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011",
		}},
		StatePrefix: "/.noite", Authz: authzFor(h, ""),
	})
	r = authzRequest(http.MethodGet, "myapp.example", "/?noite_look=secret&a=1")
	r.Header.Set("X-Noite-Look", "secret")
	rec = httptest.NewRecorder()
	if err := active.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	c := h.capture(t)
	if strings.Contains(c.body.Query, "noite_look") || strings.Contains(string(c.raw), "secret") {
		t.Fatalf("hook saw the look credential: %s", c.raw)
	}
	if c.body.Query != "a=1" {
		t.Fatalf("hook query = %q", c.body.Query)
	}
}

// TestAuthzReservedCookiesOnCustomDomains pins bidirectional reservation
// where isolation does not run.
func TestAuthzReservedCookiesOnCustomDomains(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter) { w.WriteHeader(http.StatusNoContent) })
	handler := testHandler(t, &Table{
		Generation: 1,
		Exact: map[string]Route{"myapp.example": {
			Kind: KindCustom, ProjectID: "proj-1", Upstream: "127.0.0.1:20011",
		}},
		StatePrefix: "/.noite", Authz: authzFor(h, ""),
	})
	var seen string
	next, _ := servingNext("app")
	next = wrappedNext(t, next, func(r *http.Request) { seen = r.Header.Get("Cookie") })
	r := authzRequest(http.MethodGet, "myapp.example", "/")
	r.Header.Set("Cookie", "app=1; __Host-outer-access=s; other=2")
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if strings.Contains(seen, "__Host-outer-access") || !strings.Contains(seen, "other=2") {
		t.Fatalf("app cookies = %q", seen)
	}
	if rec.Header().Get("Cache-Control") != "private, no-store" {
		t.Fatalf("authorized cache-control = %q", rec.Header().Get("Cache-Control"))
	}
}

// TestAuthzWireValidation refuses every unsafe hook config and every
// authz-armed app route without a trusted project id.
func TestAuthzWireValidation(t *testing.T) {
	base := func() *Table {
		return &Table{
			Generation:  1,
			Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "p", Upstream: "127.0.0.1:20011"}},
			StatePrefix: "/.noite",
			Authz:       &Authz{URL: "http://127.0.0.1:9080/edge-auth", Secret: "s"},
		}
	}
	if err := base().Validate(); err != nil {
		t.Fatalf("valid table refused: %v", err)
	}
	for name, mutate := range map[string]func(*Table){
		"remote host":      func(tb *Table) { tb.Authz.URL = "http://example.com/edge-auth" },
		"https":            func(tb *Table) { tb.Authz.URL = "https://127.0.0.1:9080/edge-auth" },
		"missing port":     func(tb *Table) { tb.Authz.URL = "http://127.0.0.1/edge-auth" },
		"userinfo":         func(tb *Table) { tb.Authz.URL = "http://u:p@127.0.0.1:9080/edge-auth" },
		"query":            func(tb *Table) { tb.Authz.URL = "http://127.0.0.1:9080/edge-auth?x=1" },
		"empty secret":     func(tb *Table) { tb.Authz.Secret = "" },
		"short timeout":    func(tb *Table) { tb.Authz.TimeoutMS = 10 },
		"long timeout":     func(tb *Table) { tb.Authz.TimeoutMS = 20_000 },
		"bad cookie":       func(tb *Table) { tb.Authz.Cookies = []string{"session"} },
		"duplicate cookie": func(tb *Table) { tb.Authz.Cookies = []string{"__Host-a", "__Host-a"} },
		"challenge outside prefix": func(tb *Table) {
			tb.Authz.ChallengePath = "/auth"
		},
		"challenge traversal": func(tb *Table) { tb.Authz.ChallengePath = "/.noite/../auth" },
		"challenge encoded":   func(tb *Table) { tb.Authz.ChallengePath = "/.noite/%2f/auth" },
		"missing project": func(tb *Table) {
			delete(tb.Exact, "myapp.example")
			tb.Exact["myapp.example"] = Route{Kind: KindTenant, Upstream: "127.0.0.1:20011"}
		},
	} {
		t.Run(name, func(t *testing.T) {
			tb := base()
			mutate(tb)
			if err := tb.Validate(); err == nil {
				t.Fatal("invalid authz table accepted")
			}
		})
	}
}

// TestAuthzTableConfigChangeAppliesAtEqualGeneration pins that arming or
// disarming the hook pushes through the same-generation path.
func TestAuthzTableConfigChangeAppliesAtEqualGeneration(t *testing.T) {
	resetShared(t, nil, nil)
	base := &Table{
		Generation:  1,
		Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "p", Upstream: "127.0.0.1:20011"}},
		StatePrefix: "/.noite",
	}
	if out, err := shared.install(base); err != nil || out != InstallApplied {
		t.Fatalf("install = %v %v", out, err)
	}
	armed := &Table{
		Generation:  1,
		Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "p", Upstream: "127.0.0.1:20011"}},
		StatePrefix: "/.noite",
		Authz:       &Authz{URL: "http://127.0.0.1:9080/edge-auth", Secret: "s"},
	}
	if out, err := shared.install(armed); err != nil || out != InstallApplied {
		t.Fatalf("armed install = %v %v", out, err)
	}
	if !liveTable().authzEnabled() {
		t.Fatal("armed config did not apply")
	}
}

// TestAuthzSignatureGolden pins the signature construction exactly.
func TestAuthzSignatureGolden(t *testing.T) {
	body := []byte(`{"version":1}`)
	got := signAuthz("secret", "1700000000", body)
	mac := hmac.New(sha256.New, []byte("secret"))
	mac.Write([]byte("1700000000."))
	mac.Write(body)
	want := hex.EncodeToString(mac.Sum(nil))
	if got != want {
		t.Fatalf("signature = %q, want %q", got, want)
	}
}

// TestAuthzMintsAFreshRequestIDAndRecentTimestamp pins the dedupe/skew
// fields Outer checks.
func TestAuthzMintsAFreshRequestIDAndRecentTimestamp(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter) { w.WriteHeader(http.StatusNoContent) })
	handler := authzTable(t, h, KindTenant, "proj-1", nil)
	next, _ := servingNext("app")
	for i := range 2 {
		rec := httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
			t.Fatalf("serve %d: %v", i, err)
		}
	}
	first := h.capture(t)
	ts := first.header.Get("X-Noite-Edge-Auth-Timestamp")
	when, err := strconv.ParseInt(ts, 10, 64)
	if err != nil {
		t.Fatalf("timestamp %q: %v", ts, err)
	}
	if d := time.Since(time.Unix(when, 0)); d < -5*time.Second || d > 65*time.Second {
		t.Fatalf("timestamp %q is %v old", ts, d)
	}
	second := h.capture(t)
	// The second call overwrote the capture; mint one more and compare ids.
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	third := h.capture(t)
	if second.body.RequestID == third.body.RequestID {
		t.Fatalf("request ids repeated: %q", second.body.RequestID)
	}
}
