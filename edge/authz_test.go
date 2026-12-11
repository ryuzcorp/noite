package edge

import (
	"bufio"
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

// authzHook is one test hook on a Unix socket: it captures the signed
// request and answers with the test's chosen status/headers/body.
type authzHook struct {
	server  *http.Server
	socket  string
	dir     string
	secret  string
	calls   atomic.Int32
	last    atomic.Pointer[hookCapture]
	respond func(w http.ResponseWriter, r *http.Request, payload authzPayload)
}

type hookCapture struct {
	header http.Header
	raw    []byte
	body   authzPayload
}

func authzTempDir(t *testing.T) string {
	t.Helper()
	dir := t.TempDir()
	if err := os.Chmod(dir, 0o700); err != nil {
		t.Fatalf("chmod temp dir: %v", err)
	}
	return dir
}

func newAuthzHook(t *testing.T, secret string, respond func(http.ResponseWriter, *http.Request, authzPayload)) *authzHook {
	t.Helper()
	dir := authzTempDir(t)
	socket := filepath.Join(dir, "auth.sock")
	listener, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatalf("listen unix: %v", err)
	}
	h := &authzHook{socket: socket, dir: dir, secret: secret, respond: respond}
	h.server = &http.Server{Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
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
		respond(w, r, payload)
	})}
	go func() { _ = h.server.Serve(listener) }()
	t.Cleanup(func() {
		_ = h.server.Close()
		_ = listener.Close()
	})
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

// signResponse is the hook side of the response HMAC.
func signResponse(t *testing.T, secret, requestID string, status int, header http.Header, body []byte) string {
	t.Helper()
	mac := hmac.New(sha256.New, []byte(secret))
	mac.Write(authzResponseMaterial(requestID, status, header, body))
	return "sha256=" + hex.EncodeToString(mac.Sum(nil))
}

// reply writes a signed hook answer.
func reply(t *testing.T, w http.ResponseWriter, secret, requestID string, status int, headers map[string][]string, body string) {
	t.Helper()
	for name, values := range headers {
		for _, value := range values {
			w.Header().Add(name, value)
		}
	}
	raw := []byte(body)
	w.Header().Set(authzResponseSignature, signResponse(t, secret, requestID, status, w.Header(), raw))
	w.WriteHeader(status)
	_, _ = w.Write(raw)
}

// authzFor builds the table hook config against a test Unix socket.
func authzFor(h *authzHook, challenge string) *Authz {
	return &Authz{
		Socket:        h.socket,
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

// wrappedNext runs a before-hook on the request then the next handler.
func wrappedNext(t *testing.T, next caddyhttp.Handler, before func(*http.Request)) caddyhttp.Handler {
	t.Helper()
	return caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		before(r)
		return next.ServeHTTP(w, r)
	})
}

// TestAuthzAllowMintsIdentityAndKeepsReservedCookiesOutOfTheApp pins the
// wire identity: project from the route, decoded path, no client header or
// app cookie, only reserved auth cookies, signed with the operator secret.
func TestAuthzAllowMintsIdentityAndKeepsReservedCookiesOutOfTheApp(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
	handler := authzTable(t, h, KindTenant, "proj-1", nil)
	next, called := servingNext("app")
	var seenCookie string
	next = wrappedNext(t, next, func(r *http.Request) { seenCookie = r.Header.Get("Cookie") })

	r := authzRequest(http.MethodGet, "myapp.example", "/%61dmin?x=1&y=2")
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
	if c.header.Get("X-Noite-Edge-Auth") != "2" {
		t.Fatalf("missing version header: %v", c.header)
	}
	wantSig := "sha256=" + signAuthz("hook-secret", c.header.Get("X-Noite-Edge-Auth-Timestamp"), c.raw)
	if got := c.header.Get("X-Noite-Edge-Auth-Signature"); got != wantSig {
		t.Fatalf("request signature = %q, want %q", got, wantSig)
	}
	if c.body.Version != 2 || c.body.ProjectID != "proj-1" || c.body.Host != "myapp.example" ||
		c.body.Surface != "live" || c.body.Method != "GET" || c.body.Path != "/admin" ||
		c.body.EscapedPath != "/%61dmin" || c.body.Query != "x=1&y=2" || c.body.ClientIP != "203.0.113.9" {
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

// TestAuthzDenyAllowlistsHeaders pins the refusal path: only a rooted
// relative Location, reserved cookies (host-locked and HttpOnly) and a text
// content type survive; valued cookie attributes are kept.
func TestAuthzDenyAllowlistsHeaders(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusForbidden, map[string][]string{
			"Location":     {"//evil.example"},
			"Content-Type": {"text/html; charset=utf-8"},
			"X-Secret":     {"leak"},
			"Set-Cookie":   {"__Host-outer-access=ok; Domain=evil.example; Path=/x; SameSite=None; Max-Age=600", "foreign=1; Path=/"},
		}, "<p>denied</p>")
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
	for _, part := range []string{"Domain=", "Path=/x"} {
		if strings.Contains(cookies[0], part) {
			t.Fatalf("cookie not host-locked: %q", cookies[0])
		}
	}
	for _, part := range []string{"SameSite=None", "Max-Age=600", "HttpOnly"} {
		if !strings.Contains(cookies[0], part) {
			t.Fatalf("cookie dropped %q: %q", part, cookies[0])
		}
	}
	if rec.Header().Get("Cache-Control") != "no-store" {
		t.Fatalf("denial cache-control = %q", rec.Header().Get("Cache-Control"))
	}

	// A rooted relative Location is passed through.
	h2 := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusFound, map[string][]string{
			"Location": {"/continue?x=1"},
		}, "")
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
		"/%5cevil", "/%00", "/%2e%2e/x", "/%0d%0a", "/a\\b", "/a\nb",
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

// TestAuthzFailsClosed pins transport failures, unsigned/spoofed answers,
// invalid statuses, timeouts, missing or non-socket endpoints, and
// oversized bodies: no forwarding, no wake, no leak.
func TestAuthzFailsClosed(t *testing.T) {
	cases := map[string]func(*testing.T, http.ResponseWriter, authzPayload){
		"invalid status": func(t *testing.T, w http.ResponseWriter, p authzPayload) {
			reply(t, w, "hook-secret", p.RequestID, http.StatusOK, nil, "")
		},
		"server error": func(t *testing.T, w http.ResponseWriter, p authzPayload) {
			reply(t, w, "hook-secret", p.RequestID, http.StatusInternalServerError, nil, "")
		},
		"oversized body": func(t *testing.T, w http.ResponseWriter, p authzPayload) {
			reply(t, w, "hook-secret", p.RequestID, http.StatusForbidden, nil, strings.Repeat("x", maxAuthzResponse+1))
		},
		"missing signature": func(t *testing.T, w http.ResponseWriter, p authzPayload) {
			w.WriteHeader(http.StatusNoContent)
		},
		"wrong signature": func(t *testing.T, w http.ResponseWriter, p authzPayload) {
			reply(t, w, "not-the-secret", p.RequestID, http.StatusNoContent, nil, "")
		},
	}
	for name, respond := range cases {
		t.Run(name, func(t *testing.T) {
			h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, r *http.Request, p authzPayload) {
				respond(t, w, p)
			})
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
		h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
			time.Sleep(250 * time.Millisecond)
			reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
		})
		handler := authzTable(t, h, KindTenant, "proj-1", nil)
		handler = testHandler(t, &Table{
			Generation:  1,
			Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011"}},
			StatePrefix: "/.noite",
			Authz: &Authz{
				Socket: h.socket, Secret: "hook-secret", TimeoutMS: 100,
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
	t.Run("missing socket", func(t *testing.T) {
		handler := testHandler(t, &Table{
			Generation:  1,
			Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011"}},
			StatePrefix: "/.noite",
			Authz:       &Authz{Socket: filepath.Join(authzTempDir(t), "absent.sock"), Secret: "s"},
		})
		next, called := servingNext("app")
		rec := httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		if called.Load() || rec.Code != http.StatusServiceUnavailable {
			t.Fatalf("missing socket response = %d, next=%v", rec.Code, called.Load())
		}
	})
	t.Run("regular file is not a socket", func(t *testing.T) {
		dir := authzTempDir(t)
		path := filepath.Join(dir, "not-a-socket")
		if err := os.WriteFile(path, []byte("x"), 0o600); err != nil {
			t.Fatal(err)
		}
		handler := testHandler(t, &Table{
			Generation:  1,
			Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011"}},
			StatePrefix: "/.noite",
			Authz:       &Authz{Socket: path, Secret: "s"},
		})
		next, called := servingNext("app")
		rec := httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		if called.Load() || rec.Code != http.StatusServiceUnavailable {
			t.Fatalf("regular file response = %d, next=%v", rec.Code, called.Load())
		}
	})
	t.Run("a tcp listener cannot substitute", func(t *testing.T) {
		var tcpCalls atomic.Int32
		tcp, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			t.Fatal(err)
		}
		defer tcp.Close()
		go func() {
			for {
				conn, err := tcp.Accept()
				if err != nil {
					return
				}
				tcpCalls.Add(1)
				_ = conn.Close()
			}
		}()
		dir := authzTempDir(t)
		path := filepath.Join(dir, "regular")
		if err := os.WriteFile(path, nil, 0o600); err != nil {
			t.Fatal(err)
		}
		handler := testHandler(t, &Table{
			Generation:  1,
			Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011"}},
			StatePrefix: "/.noite",
			Authz:       &Authz{Socket: path, Secret: "s"},
		})
		next, called := servingNext("app")
		rec := httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		if called.Load() || rec.Code != http.StatusServiceUnavailable || tcpCalls.Load() != 0 {
			t.Fatalf("tcp fallback: code=%d next=%v tcp=%d", rec.Code, called.Load(), tcpCalls.Load())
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
			h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
				reply(t, w, "hook-secret", p.RequestID, http.StatusForbidden, nil, "denied")
			})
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
// exact canonical path (encoded aliases are not it), GET/HEAD/POST only,
// bounded body in `form`, budgets spent before dispatch, never forwarded
// to the app, never woken.
func TestAuthzChallengeIsExactBoundedAndBudgeted(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusSeeOther, map[string][]string{
			"Location": {"/continue"},
			"Set-Cookie": {
				"__Host-outer-access=granted; Path=/",
			},
		}, "")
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

	// HEAD is allowed and carries no form.
	before := h.calls.Load()
	rec = httptest.NewRecorder()
	r = authzRequest(http.MethodHead, "myapp.example", "/.noite/auth")
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusSeeOther || h.calls.Load() != before+1 {
		t.Fatalf("HEAD challenge = %d calls=%d", rec.Code, h.calls.Load())
	}
	if v, _ := caddyhttp.GetVar(r.Context(), VarWake).(string); v != "" {
		t.Fatalf("challenge published wake: %q", v)
	}

	// GET carries no form; PUT is refused without a hook call.
	before = h.calls.Load()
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
	// Subpaths, encoded aliases and case variants are reserved, not the
	// challenge.
	for _, path := range []string{"/.noite/auth/extra", "/.noite/%61uth", "/.noite/AUTH", "/.noite/aut", "/.noite/auth/"} {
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
	h2 := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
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
// hook; a look token bypasses the state page but NOT the external
// authority (a project:read tenant could mint one); the credential never
// reaches the hook; admitted responses stay private/no-store.
func TestAuthzStateAndLookOrdering(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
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
	if got := rec.Header().Get("Cache-Control"); got != "private, no-store" {
		t.Fatalf("held page cache-control = %q", got)
	}

	// Look token: state page bypassed, hook still consulted, no credential.
	r := authzRequest(http.MethodGet, "myapp.example", "/show?noite_look=look1&a=1")
	r.Header.Set("X-Noite-Look", "look1")
	rec = httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if !called.Load() || h.calls.Load() != 1 {
		t.Fatalf("look admit next=%v hook=%d", called.Load(), h.calls.Load())
	}
	if rec.Header().Get("Cache-Control") != "private, no-store" {
		t.Fatalf("look response cache-control = %q", rec.Header().Get("Cache-Control"))
	}
	if rec.Header().Get("Referrer-Policy") != "no-referrer" {
		t.Fatalf("look response referrer-policy = %q", rec.Header().Get("Referrer-Policy"))
	}
	c := h.capture(t)
	if strings.Contains(c.body.Query, "noite_look") || strings.Contains(string(c.raw), "look1") {
		t.Fatalf("hook saw the look credential: %s", c.raw)
	}
	if c.body.Query != "a=1" {
		t.Fatalf("hook query = %q", c.body.Query)
	}

	// A hook denial still wins over a look token.
	deny := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusForbidden, nil, "no")
	})
	route2 := route
	route2.LookTokens = []LookToken{{Hash: hashLookToken("look2"), Expires: time.Now().Unix() + 60}}
	hold := testHandler(t, &Table{
		Generation: 1, Exact: map[string]Route{"myapp.example": route2},
		StatePrefix: "/.noite", Authz: authzFor(deny, "/.noite/auth"),
	})
	next, called = servingNext("app")
	rec = httptest.NewRecorder()
	r = authzRequest(http.MethodGet, "myapp.example", "/show?noite_look=look2")
	r.Header.Set("X-Noite-Look", "look2")
	if err := hold.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if called.Load() || rec.Code != http.StatusForbidden {
		t.Fatalf("look+deny = %d next=%v", rec.Code, called.Load())
	}
}

// TestAuthzReservedCookiesOnCustomDomains pins bidirectional reservation
// where isolation does not run, plus duplicate Cookie headers.
func TestAuthzReservedCookiesOnCustomDomains(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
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
	r.Header.Add("Cookie", "app=1; __Host-outer-access=first")
	r.Header.Add("Cookie", "other=2; __Host-outer-access=second")
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if strings.Contains(seen, "__Host-outer-access") || !strings.Contains(seen, "other=2") || !strings.Contains(seen, "app=1") {
		t.Fatalf("app cookies = %q", seen)
	}
	if rec.Header().Get("Cache-Control") != "private, no-store" {
		t.Fatalf("authorized cache-control = %q", rec.Header().Get("Cache-Control"))
	}
	for _, cookie := range rec.Header().Values("Set-Cookie") {
		if strings.Contains(cookie, "__Host-outer-access") {
			t.Fatalf("app set a reserved cookie: %q", cookie)
		}
	}
	c := h.capture(t)
	if c.body.Cookies["__Host-outer-access"] != "first" {
		t.Fatalf("hook reserved cookies = %v", c.body.Cookies)
	}
}

// TestAuthzIsolateStripsReservedCookiesBothWays exercises the hosted
// shared-domain branch (Isolate=true) the runner uses by default.
func TestAuthzIsolateStripsReservedCookiesBothWays(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
	handler := testHandler(t, &Table{
		Generation: 1,
		Exact: map[string]Route{"myapp.example": {
			Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011", Isolate: true,
		}},
		StatePrefix: "/.noite", CookiePrefix: "__Host-n.", Authz: authzFor(h, ""),
	})
	var seen string
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		seen = r.Header.Get("Cookie")
		w.Header().Set("Set-Cookie", "__Host-outer-access=forged; Path=/")
		w.Header().Add("Set-Cookie", "foo=2; Path=/")
		_, _ = w.Write([]byte("app"))
		return nil
	})
	r := authzRequest(http.MethodGet, "myapp.example", "/")
	r.Header.Set("Cookie", "__Host-n.sid=1; __Host-outer-access=attested; app=1")
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if seen != "sid=1" {
		t.Fatalf("app cookie = %q", seen)
	}
	cookies := rec.Header().Values("Set-Cookie")
	if len(cookies) != 1 || !strings.HasPrefix(cookies[0], "__Host-n.foo=2") {
		t.Fatalf("response cookies = %v", cookies)
	}
	if got := rec.Header().Get("Cache-Control"); got != "private, no-store" {
		t.Fatalf("cache-control = %q", got)
	}
	if c := h.capture(t); len(c.body.Cookies) != 1 || c.body.Cookies["__Host-outer-access"] != "attested" {
		t.Fatalf("hook cookies = %v", c.body.Cookies)
	}
}

// TestAuthzOwnerPolicy pins the parent-owner trust rule.
func TestAuthzOwnerPolicy(t *testing.T) {
	for _, tc := range []struct {
		owner, euid, configured uint32
		want                    bool
	}{
		{0, 1000, 0, true},
		{1000, 1000, 0, true},
		{10020, 0, 0, false},
		{10020, 0, 10020, true},
		{1001, 1000, 1001, true},
		{1002, 1000, 1001, false},
	} {
		if got := trustedOwner(tc.owner, tc.euid, tc.configured); got != tc.want {
			t.Errorf("trustedOwner(%d,%d,%d)=%v want %v", tc.owner, tc.euid, tc.configured, got, tc.want)
		}
	}
}

// TestAuthzParentsAndSymlinksFailClosed pins 0755 parents, a symlinked
// socket, and every response wrapper's Unwrap.
func TestAuthzParentsAndSymlinksFailClosed(t *testing.T) {
	t.Run("0755 parent", func(t *testing.T) {
		h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
			reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
		})
		if err := os.Chmod(h.dir, 0o755); err != nil {
			t.Fatal(err)
		}
		handler := authzTable(t, h, KindTenant, "proj-1", nil)
		next, called := servingNext("app")
		rec := httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		if called.Load() || h.calls.Load() != 0 || rec.Code != http.StatusServiceUnavailable {
			t.Fatalf("0755 parent: code=%d next=%v hook=%d", rec.Code, called.Load(), h.calls.Load())
		}
	})
	t.Run("symlinked socket", func(t *testing.T) {
		h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
			reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
		})
		dir := authzTempDir(t)
		link := filepath.Join(dir, "link.sock")
		if err := os.Symlink(h.socket, link); err != nil {
			t.Fatal(err)
		}
		handler := testHandler(t, &Table{
			Generation:  1,
			Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "p", Upstream: "127.0.0.1:20011"}},
			StatePrefix: "/.noite",
			Authz:       &Authz{Socket: link, Secret: "s"},
		})
		next, called := servingNext("app")
		rec := httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		if called.Load() || h.calls.Load() != 0 || rec.Code != http.StatusServiceUnavailable {
			t.Fatalf("symlink: code=%d next=%v hook=%d", rec.Code, called.Load(), h.calls.Load())
		}
	})
	t.Run("wrappers expose Hijack", func(t *testing.T) {
		base := &fakeHijacker{ResponseWriter: httptest.NewRecorder()}
		for name, wrapped := range map[string]http.ResponseWriter{
			"authz":   &authzWriter{ResponseWriter: base},
			"cookie":  &cookieWriter{ResponseWriter: base},
			"noindex": &noindexWriter{ResponseWriter: base},
		} {
			if _, _, err := http.NewResponseController(wrapped).Hijack(); err != nil {
				t.Fatalf("%s: hijack: %v", name, err)
			}
		}
	})
}

type fakeHijacker struct {
	http.ResponseWriter
}

func (f *fakeHijacker) Hijack() (net.Conn, *bufio.ReadWriter, error) {
	return nil, nil, nil
}

// TestAuthzWireValidation refuses every unsafe hook config and every
// authz-armed app route without a trusted project id.
func TestAuthzWireValidation(t *testing.T) {
	base := func() *Table {
		return &Table{
			Generation:  1,
			Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "p", Upstream: "127.0.0.1:20011"}},
			StatePrefix: "/.noite",
			Authz:       &Authz{Socket: filepath.Join(authzTempDir(t), "auth.sock"), Secret: "s"},
		}
	}
	if err := base().Validate(); err != nil {
		t.Fatalf("valid table refused: %v", err)
	}
	for name, mutate := range map[string]func(*Table){
		"relative socket":  func(tb *Table) { tb.Authz.Socket = "run/auth.sock" },
		"dot socket":       func(tb *Table) { tb.Authz.Socket = "/run/./auth.sock" },
		"parent socket":    func(tb *Table) { tb.Authz.Socket = "/run/../auth.sock" },
		"tcp endpoint":     func(tb *Table) { tb.Authz.Socket = "127.0.0.1:9080" },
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
		"challenge space":     func(tb *Table) { tb.Authz.ChallengePath = "/.noite/a b" },
		"report outside prefix": func(tb *Table) {
			tb.Authz.ReportPath = "/report"
		},
		"report at prefix root": func(tb *Table) { tb.Authz.ReportPath = "/.noite" },
		"report traversal":      func(tb *Table) { tb.Authz.ReportPath = "/.noite/../report" },
		"report encoded":        func(tb *Table) { tb.Authz.ReportPath = "/.noite/%72eport" },
		"report equals challenge": func(tb *Table) {
			tb.Authz.ChallengePath = "/.noite/auth"
			tb.Authz.ReportPath = "/.noite/auth"
		},
		"missing project": func(tb *Table) {
			tb.Exact["myapp.example"] = Route{Kind: KindTenant, Upstream: "127.0.0.1:20011"}
		},
		"missing wildcard project": func(tb *Table) {
			tb.Wildcards = []Wildcard{{Suffix: ".myapp.example", Route: Route{Kind: KindEnv, Upstream: "127.0.0.1:20011"}}}
		},
	} {
		t.Run(name, func(t *testing.T) {
			tb := base()
			mutate(tb)
			if err := tb.Validate(); err == nil {
				t.Fatal("invalid authz table accepted")
			}
			if out, err := shared.install(tb); err == nil || out != InstallInvalid {
				t.Fatalf("install = %v %v", out, err)
			}
		})
	}
	t.Run("report path arms validation", func(t *testing.T) {
		tb := base()
		tb.Authz.ReportPath = "/.noite/report"
		tb.Exact["fresh.example"] = Route{Kind: KindReport, ProjectID: "p"}
		if err := tb.Validate(); err != nil {
			t.Fatalf("valid report config refused: %v", err)
		}
	})
	t.Run("insecure parent arms the table but fails every request closed", func(t *testing.T) {
		dir := authzTempDir(t)
		if err := os.Chmod(dir, 0o777); err != nil {
			t.Fatal(err)
		}
		tb := &Table{
			Generation:  1,
			Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "p", Upstream: "127.0.0.1:20011"}},
			StatePrefix: "/.noite",
			Authz:       &Authz{Socket: filepath.Join(dir, "auth.sock"), Secret: "s"},
		}
		// Never fall back to an unhooked old table: the table arms and the
		// request path refuses to dial an insecure parent.
		if out, err := shared.install(tb); err != nil || out != InstallApplied {
			t.Fatalf("install = %v %v", out, err)
		}
		next, called := servingNext("app")
		rec := httptest.NewRecorder()
		if err := (&EdgeRoutes{}).ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		if called.Load() || rec.Code != http.StatusServiceUnavailable {
			t.Fatalf("insecure parent response = %d next=%v", rec.Code, called.Load())
		}
	})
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
		Authz:       &Authz{Socket: filepath.Join(authzTempDir(t), "auth.sock"), Secret: "s"},
	}
	if out, err := shared.install(armed); err != nil || out != InstallApplied {
		t.Fatalf("armed install = %v %v", out, err)
	}
	if !liveTable().authzEnabled() {
		t.Fatal("armed config did not apply")
	}
}

// TestAuthzSignatureGolden pins both signatures exactly.
func TestAuthzSignatureGolden(t *testing.T) {
	body := []byte(`{"version":2}`)
	got := signAuthz("secret", "1700000000", body)
	mac := hmac.New(sha256.New, []byte("secret"))
	mac.Write([]byte("1700000000."))
	mac.Write(body)
	if want := hex.EncodeToString(mac.Sum(nil)); got != want {
		t.Fatalf("request signature = %q, want %q", got, want)
	}

	header := http.Header{}
	header.Set("Location", "/continue")
	header.Add("Set-Cookie", "__Host-a=1; Path=/")
	header.Add("Set-Cookie", "__Host-b=2; Path=/")
	status, answer := http.StatusForbidden, []byte("denied")
	header.Set(authzResponseSignature, signResponse(t, "secret", "rid", status, header, answer))
	if !verifyAuthzResponse("secret", "rid", status, header, answer) {
		t.Fatal("valid response signature rejected")
	}
	if verifyAuthzResponse("other", "rid", status, header, answer) {
		t.Fatal("wrong response secret accepted")
	}
	if verifyAuthzResponse("secret", "rid", status+1, header, answer) {
		t.Fatal("tampered status accepted")
	}
	if verifyAuthzResponse("secret", "rid", status, header, []byte("other")) {
		t.Fatal("tampered body accepted")
	}
	header.Add("Set-Cookie", "tampered=1")
	if verifyAuthzResponse("secret", "rid", status, header, answer) {
		t.Fatal("tampered headers accepted")
	}
}

// TestAuthzOversizedIdentityFailsClosed pins the request cap: a path or
// query past the authority's 32 KiB body limit never reaches the hook, so it
// cannot turn into an unsigned 413 and a generic 503 at the edge.
func TestAuthzOversizedIdentityFailsClosed(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
	handler := authzTable(t, h, KindTenant, "proj-1", nil)
	next, called := servingNext("app")
	rec := httptest.NewRecorder()
	r := authzRequest(http.MethodGet, "myapp.example", "/?"+strings.Repeat("x", maxAuthzRequest))
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if called.Load() || h.calls.Load() != 0 || rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("oversized identity code=%d hook=%d next=%v", rec.Code, h.calls.Load(), called.Load())
	}
}

// TestAuthzWithoutAttestedClientIPFailsClosed pins that an unset client IP
// is never silently signed as empty.
func TestAuthzWithoutAttestedClientIPFailsClosed(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
	handler := authzTable(t, h, KindTenant, "proj-1", nil)
	next, called := servingNext("app")
	rec := httptest.NewRecorder()
	r := httptest.NewRequest(http.MethodGet, "http://myapp.example/", nil)
	r = r.WithContext(context.WithValue(r.Context(), caddyhttp.VarsCtxKey, map[string]any{}))
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if called.Load() || h.calls.Load() != 0 || rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("no-ip response = %d next=%v hook=%d", rec.Code, called.Load(), h.calls.Load())
	}
}

// TestAuthzMintsAFreshRequestID pins the dedupe key Outer checks.
func TestAuthzMintsAFreshRequestID(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
	handler := authzTable(t, h, KindTenant, "proj-1", nil)
	next, _ := servingNext("app")
	ids := make([]string, 0, 3)
	for range 3 {
		rec := httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		ids = append(ids, h.capture(t).body.RequestID)
	}
	if ids[0] == ids[1] || ids[1] == ids[2] || ids[0] == ids[2] {
		t.Fatalf("request ids repeated: %v", ids)
	}
	ts := h.capture(t).header.Get("X-Noite-Edge-Auth-Timestamp")
	when, err := strconv.ParseInt(ts, 10, 64)
	if err != nil {
		t.Fatalf("timestamp %q: %v", ts, err)
	}
	if d := time.Since(time.Unix(when, 0)); d < -5*time.Second || d > 65*time.Second {
		t.Fatalf("timestamp %q is %v old", ts, d)
	}
}

// authzWithReport arms the hook with both operator paths.
func authzWithReport(h *authzHook, challenge, report string) *Authz {
	a := authzFor(h, challenge)
	a.ReportPath = report
	return a
}

// TestAuthzReportIsExactBoundedAndSigned pins the report contract: the
// configured path is exact (encoded aliases and subpaths are not it), GET
// carries no form and POST a bounded standard-base64 form, the request is
// signed with the v2 identity, and only a signed 200/400/404/413/429 comes
// back — with no cookie, redirect or arbitrary header.
func TestAuthzReportIsExactBoundedAndSigned(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusOK, map[string][]string{
			"Content-Type": {"text/html; charset=utf-8"},
			"Location":     {"/evil"},
			"Set-Cookie":   {"__Host-outer-access=forged; Path=/"},
			"X-Report":     {"dropped"},
		}, "<form>report</form>")
	})
	handler := testHandler(t, &Table{
		Generation:   1,
		Exact:        map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011"}},
		StatePrefix:  "/.noite",
		CookiePrefix: "__Host-n.",
		Authz:        authzWithReport(h, "/.noite/auth", "/.noite/report"),
	})
	next, called := servingNext("app")

	// GET: the signed identity carries the method, project, host, decoded
	// path, escaped path and query; the look credential never reaches the
	// hook or app.
	r := authzRequest(http.MethodGet, "myapp.example", "/.noite/report?a=1&b=2")
	r.Header.Set("X-Noite-Look", "look-secret")
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if called.Load() {
		t.Fatal("report reached the app")
	}
	if rec.Code != http.StatusOK || rec.Body.String() != "<form>report</form>" {
		t.Fatalf("report response = %d %q", rec.Code, rec.Body.String())
	}
	if got := rec.Header().Get("Content-Type"); got != "text/html; charset=utf-8" {
		t.Fatalf("report content-type = %q", got)
	}
	if rec.Header().Get("Location") != "" {
		t.Fatal("report followable redirect was forwarded")
	}
	if cookies := rec.Header().Values("Set-Cookie"); len(cookies) != 0 {
		t.Fatalf("report forwarded cookies: %v", cookies)
	}
	if rec.Header().Get("X-Report") != "" {
		t.Fatal("report forwarded an arbitrary header")
	}
	if rec.Header().Get("Cache-Control") != "no-store" {
		t.Fatalf("report cache-control = %q", rec.Header().Get("Cache-Control"))
	}
	c := h.capture(t)
	if c.body.Version != 2 || c.body.Method != http.MethodGet || c.body.ProjectID != "proj-1" ||
		c.body.Host != "myapp.example" || c.body.Path != "/.noite/report" ||
		c.body.EscapedPath != "/.noite/report" || c.body.Query != "a=1&b=2" ||
		c.body.ClientIP != "203.0.113.9" {
		t.Fatalf("report identity = %+v", c.body)
	}
	if c.body.Form != "" {
		t.Fatalf("GET report carried a form: %q", c.body.Form)
	}
	if strings.Contains(string(c.raw), "look-secret") {
		t.Fatalf("report hook saw the look credential: %s", c.raw)
	}
	if v, _ := caddyhttp.GetVar(r.Context(), VarWake).(string); v != "" {
		t.Fatalf("report published wake: %q", v)
	}
	if v, _ := caddyhttp.GetVar(r.Context(), VarUpstream).(string); v != "" {
		t.Fatalf("report published an upstream: %q", v)
	}

	// POST: the form body is forwarded standard base64, not a challenge
	// form and not a raw passthrough.
	before := h.calls.Load()
	body := "email=a%40b.example&reason=spam"
	r = authzRequest(http.MethodPost, "myapp.example", "/.noite/report")
	r.Body = io.NopCloser(strings.NewReader(body))
	rec = httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusOK || h.calls.Load() != before+1 {
		t.Fatalf("POST report = %d calls=%d", rec.Code, h.calls.Load())
	}
	c = h.capture(t)
	raw, err := base64.StdEncoding.DecodeString(c.body.Form)
	if err != nil || string(raw) != body {
		t.Fatalf("report form = %q (%v)", c.body.Form, err)
	}

	// GET with a body never turns it into a form.
	r = authzRequest(http.MethodGet, "myapp.example", "/.noite/report")
	r.Body = io.NopCloser(strings.NewReader("ignored"))
	rec = httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if h.capture(t).body.Form != "" {
		t.Fatal("GET report forwarded its body as a form")
	}

	// Oversized POST is refused locally, before the hook.
	before = h.calls.Load()
	big := strings.Repeat("x", maxReportForm+1)
	r = authzRequest(http.MethodPost, "myapp.example", "/.noite/report")
	r.Body = io.NopCloser(strings.NewReader(big))
	rec = httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusRequestEntityTooLarge || h.calls.Load() != before {
		t.Fatalf("oversized report = %d calls=%d", rec.Code, h.calls.Load())
	}

	// Only GET and POST exist; subpaths and encoded aliases stay reserved.
	before = h.calls.Load()
	for _, tc := range []struct {
		method, path string
		want         int
	}{
		{http.MethodPut, "/.noite/report", http.StatusMethodNotAllowed},
		{http.MethodHead, "/.noite/report", http.StatusMethodNotAllowed},
		{http.MethodGet, "/.noite/report/extra", http.StatusNotFound},
		{http.MethodGet, "/.noite/report/", http.StatusNotFound},
		{http.MethodGet, "/.noite/%72eport", http.StatusNotFound},
		{http.MethodGet, "/.noite/REPORT", http.StatusNotFound},
		{http.MethodGet, "/.noite/repor", http.StatusNotFound},
	} {
		rec = httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(tc.method, "myapp.example", tc.path), next); err != nil {
			t.Fatalf("serve %s: %v", tc.path, err)
		}
		if rec.Code != tc.want || h.calls.Load() != before {
			t.Fatalf("%s %s = %d calls=%d", tc.method, tc.path, rec.Code, h.calls.Load())
		}
	}
}

// TestAuthzReportStatusesAreNarrow pins the accepted report answers: only
// signed 200/400/404/413/429; an allow, a redirect, a cookie answer or any
// other status fails closed.
func TestAuthzReportStatusesAreNarrow(t *testing.T) {
	for _, tc := range []struct {
		status int
		ok     bool
	}{
		{http.StatusOK, true},
		{http.StatusBadRequest, true},
		{http.StatusNotFound, true},
		{http.StatusRequestEntityTooLarge, true},
		{http.StatusTooManyRequests, true},
		{http.StatusNoContent, false},
		{http.StatusFound, false},
		{http.StatusSeeOther, false},
		{http.StatusCreated, false},
		{http.StatusInternalServerError, false},
	} {
		t.Run(strconv.Itoa(tc.status), func(t *testing.T) {
			h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
				reply(t, w, "hook-secret", p.RequestID, tc.status, nil, "answer")
			})
			handler := testHandler(t, &Table{
				Generation:  1,
				Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011"}},
				StatePrefix: "/.noite",
				Authz:       authzWithReport(h, "/.noite/auth", "/.noite/report"),
			})
			next, called := servingNext("app")
			rec := httptest.NewRecorder()
			if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/.noite/report"), next); err != nil {
				t.Fatalf("serve: %v", err)
			}
			if called.Load() {
				t.Fatal("report reached the app")
			}
			if tc.ok {
				if rec.Code != tc.status || rec.Body.String() != "answer" {
					t.Fatalf("report = %d %q", rec.Code, rec.Body.String())
				}
			} else if rec.Code != http.StatusServiceUnavailable {
				t.Fatalf("invalid report status %d served as %d", tc.status, rec.Code)
			}
		})
	}
	t.Run("unsigned answer fails closed", func(t *testing.T) {
		h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, _ authzPayload) {
			w.Header().Set("Content-Type", "text/html")
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte("forged"))
		})
		handler := testHandler(t, &Table{
			Generation:  1,
			Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011"}},
			StatePrefix: "/.noite",
			Authz:       authzWithReport(h, "/.noite/auth", "/.noite/report"),
		})
		next, called := servingNext("app")
		rec := httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/.noite/report"), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		if called.Load() || rec.Code != http.StatusServiceUnavailable {
			t.Fatalf("unsigned report = %d next=%v", rec.Code, called.Load())
		}
	})
}

// TestAuthzReportOutranksStateButNotExpiry pins ordering: a known held,
// suspended or sleeping host reaches the product report handler before the
// state page or wake, while expired stays blocked exactly as today.
func TestAuthzReportOutranksStateButNotExpiry(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusOK, map[string][]string{
			"Content-Type": {"text/plain"},
		}, "report")
	})
	for _, state := range []string{"", "active", "sleeping", StateHeld, StateSuspended} {
		t.Run("state="+state, func(t *testing.T) {
			handler := testHandler(t, &Table{
				Generation: 1,
				Exact: map[string]Route{"myapp.example": {
					Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011", State: state,
					Asleep: state == "sleeping",
					Gated:  false,
				}},
				StatePrefix: "/.noite",
				Authz:       authzWithReport(h, "/.noite/auth", "/.noite/report"),
			})
			next, called := servingNext("app")
			r := authzRequest(http.MethodGet, "myapp.example", "/.noite/report")
			rec := httptest.NewRecorder()
			if err := handler.ServeHTTP(rec, r, next); err != nil {
				t.Fatalf("serve: %v", err)
			}
			if called.Load() || rec.Code != http.StatusOK || rec.Body.String() != "report" {
				t.Fatalf("state %q report = %d %q next=%v", state, rec.Code, rec.Body.String(), called.Load())
			}
			if v, _ := caddyhttp.GetVar(r.Context(), VarWake).(string); v != "" {
				t.Fatalf("state %q report published wake: %q", state, v)
			}
		})
	}
	t.Run("expired", func(t *testing.T) {
		h.calls.Store(0)
		handler := testHandler(t, &Table{
			Generation: 1,
			Exact: map[string]Route{"myapp.example": {
				Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011", State: StateExpired,
				// Even a valid look token cannot open the report path on an
				// expired project.
				LookTokens: []LookToken{{Hash: hashLookToken("look"), Expires: time.Now().Unix() + 60}},
			}},
			StatePrefix: "/.noite",
			Authz:       authzWithReport(h, "/.noite/auth", "/.noite/report"),
		})
		next, called := servingNext("app")
		r := authzRequest(http.MethodGet, "myapp.example", "/.noite/report")
		r.Header.Set("X-Noite-Look", "look")
		rec := httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, r, next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		if called.Load() || h.calls.Load() != 0 {
			t.Fatalf("expired report reached next=%v hook=%d", called.Load(), h.calls.Load())
		}
		if rec.Code != http.StatusGone {
			t.Fatalf("expired report = %d", rec.Code)
		}
	})
}

// TestAuthzReportIdentityPreservesOrdinaryRouting pins the non-serving
// identity: an exact KindReport route carries only the report path and
// every ordinary request still resolves through the wildcard fallback it
// had before (no fake upstream, no wake, no budget spend, no shadow).
func TestAuthzReportIdentityPreservesOrdinaryRouting(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusOK, nil, "report")
	})
	table := &Table{
		Generation: 1,
		Exact:      map[string]Route{"fresh.example": {Kind: KindReport, ProjectID: "proj-fresh"}},
		Wildcards: []Wildcard{{
			Suffix: ".example",
			Route:  Route{Kind: KindFallback, Upstream: "127.0.0.1:8080"},
		}},
		StatePrefix: "/.noite",
		Authz:       authzWithReport(h, "/.noite/auth", "/.noite/report"),
	}
	handler := testHandler(t, table)

	// Ordinary request: the wildcard fallback serves it exactly as it did
	// before the identity existed, and the hook is not consulted.
	next, called := servingNext("fallback")
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "fresh.example", "/"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if !called.Load() || rec.Code != http.StatusOK || rec.Body.String() != "fallback" {
		t.Fatalf("ordinary = %d %q next=%v", rec.Code, rec.Body.String(), called.Load())
	}
	if h.calls.Load() != 0 {
		t.Fatal("ordinary fallback request reached the hook")
	}

	// Report: the identity carries its project id to the authority even
	// though no fleet exists.
	next, called = servingNext("app")
	rec = httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "fresh.example", "/.noite/report"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if called.Load() || rec.Code != http.StatusOK || rec.Body.String() != "report" {
		t.Fatalf("report = %d %q next=%v", rec.Code, rec.Body.String(), called.Load())
	}
	if got := h.capture(t).body.ProjectID; got != "proj-fresh" {
		t.Fatalf("report project = %q", got)
	}

	// An unknown host (no exact identity) never reports.
	next, called = servingNext("app")
	rec = httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "unknown.example", "/.noite/report"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if called.Load() || h.calls.Load() != 1 || rec.Code != http.StatusNotFound {
		t.Fatalf("unknown report = %d calls=%d next=%v", rec.Code, h.calls.Load(), called.Load())
	}
}

// TestAuthzReportIsNotMetered pins that report requests spend no app or
// client budget: a host already over its rate limit still reports, and the
// report itself consumes nothing.
func TestAuthzReportIsNotMetered(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		if p.Path == "/.noite/report" {
			reply(t, w, "hook-secret", p.RequestID, http.StatusOK, nil, "report")
			return
		}
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
	handler := testHandler(t, &Table{
		Generation: 1,
		Exact: map[string]Route{"myapp.example": {
			Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011",
			ClientRPM: 1, ClientZone: "z",
		}},
		StatePrefix: "/.noite",
		Authz:       authzWithReport(h, "/.noite/auth", "/.noite/report"),
	})
	next, _ := servingNext("app")
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusOK {
		t.Fatalf("first request = %d", rec.Code)
	}
	rec = httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusTooManyRequests {
		t.Fatalf("second request = %d, want 429", rec.Code)
	}
	for range 3 {
		rec = httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/.noite/report"), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		if rec.Code != http.StatusOK {
			t.Fatalf("report while over budget = %d", rec.Code)
		}
	}
}

// TestAuthzReportUnknownAndExpiredNoFleetStayReserved pins the two hosts
// that must not get an identity: an unknown host and an expired app row
// removed from the report backfill. Both keep the reserved-prefix 404 and
// never reach the product handler.
func TestAuthzReportUnknownAndExpiredNoFleetStayReserved(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusOK, nil, "report")
	})
	handler := testHandler(t, &Table{
		Generation: 1,
		Exact:      map[string]Route{},
		Wildcards: []Wildcard{{
			Suffix: ".example",
			Route:  Route{Kind: KindFallback, Upstream: "127.0.0.1:8080"},
		}},
		StatePrefix: "/.noite",
		Authz:       authzWithReport(h, "/.noite/auth", "/.noite/report"),
	})
	for _, host := range []string{"expired.example", "unknown.example"} {
		next, called := servingNext("app")
		rec := httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, host, "/.noite/report"), next); err != nil {
			t.Fatalf("serve %s: %v", host, err)
		}
		if called.Load() || h.calls.Load() != 0 || rec.Code != http.StatusNotFound {
			t.Fatalf("%s report = %d calls=%d next=%v", host, rec.Code, h.calls.Load(), called.Load())
		}
	}
}

// TestAuthzHeldReportIdentityKeepsFallbackForOrdinaryRequests models the
// table while a deploy hold removed an app row: the retained report
// identity carries the held tenant and verified custom hosts for the report
// path only. Ordinary requests still resolve through the wildcard fallback
// (no fleet), and expired or unknown hosts stay reserved.
func TestAuthzHeldReportIdentityKeepsFallbackForOrdinaryRequests(t *testing.T) {
	h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusOK, nil, "report")
	})
	handler := testHandler(t, &Table{
		Generation: 1,
		Exact: map[string]Route{
			"held.example": {Kind: KindReport, ProjectID: "proj-held"},
			"custom.test":  {Kind: KindReport, ProjectID: "proj-held"},
		},
		Wildcards: []Wildcard{{
			Suffix: ".example",
			Route:  Route{Kind: KindFallback, Upstream: "127.0.0.1:8080"},
		}},
		StatePrefix: "/.noite",
		Authz:       authzWithReport(h, "/.noite/auth", "/.noite/report"),
	})
	// Ordinary traffic on the held tenant host keeps the pre-identity
	// fallback route and never reaches the product handler.
	next, _ := nextOK(map[string]string{
		VarRoute:    KindFallback,
		VarUpstream: "127.0.0.1:8080",
	})
	rec := httptest.NewRecorder()
	if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "held.example", "/app"), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusOK || h.calls.Load() != 0 {
		t.Fatalf("ordinary held request = %d calls=%d", rec.Code, h.calls.Load())
	}
	// The report path still reaches the authority on the held tenant and
	// verified custom hosts.
	for _, host := range []string{"held.example", "custom.test"} {
		next, called := servingNext("app")
		rec = httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, host, "/.noite/report"), next); err != nil {
			t.Fatalf("serve %s: %v", host, err)
		}
		if called.Load() || rec.Code != http.StatusOK || rec.Body.String() != "report" {
			t.Fatalf("%s report = %d %q next=%v", host, rec.Code, rec.Body.String(), called.Load())
		}
		if got := h.capture(t).body.ProjectID; got != "proj-held" {
			t.Fatalf("%s project = %q", host, got)
		}
	}
	before := h.calls.Load()
	// Expired (identity skipped) and unknown hosts never report.
	for _, host := range []string{"expired.example", "unknown.example"} {
		next, called := servingNext("app")
		rec = httptest.NewRecorder()
		if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, host, "/.noite/report"), next); err != nil {
			t.Fatalf("serve %s: %v", host, err)
		}
		if called.Load() || rec.Code != http.StatusNotFound || h.calls.Load() != before {
			t.Fatalf("%s report = %d calls=%d next=%v", host, rec.Code, h.calls.Load(), called.Load())
		}
	}
}

// TestReportRetryAfterIsStrictAndBounded pins the one header a report 429
// may carry: one strict positive decimal within the report window, no
// duplicates or malformed shapes.
func TestReportRetryAfterIsStrictAndBounded(t *testing.T) {
	for _, tc := range []struct {
		name   string
		values []string
		want   string
	}{
		{"valid", []string{"120"}, "120"},
		{"leading zeros canonicalized", []string{"0007"}, "7"},
		{"window max", []string{"3600"}, "3600"},
		{"zero", []string{"0"}, ""},
		{"over window", []string{"3601"}, ""},
		{"overflow", []string{"99999999999999999999"}, ""},
		{"decimal", []string{"1.5"}, ""},
		{"negative", []string{"-5"}, ""},
		{"plus", []string{"+5"}, ""},
		{"leading space", []string{" 5"}, ""},
		{"trailing space", []string{"5 "}, ""},
		{"empty", []string{""}, ""},
		{"duplicate", []string{"5", "5"}, ""},
		{"comma combined", []string{"5, 5"}, ""},
		{"http date", []string{"Wed, 21 Oct 2015 07:28:00 GMT"}, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			header := http.Header{}
			for _, value := range tc.values {
				header.Add("Retry-After", value)
			}
			if got := reportRetryAfter(header); got != tc.want {
				t.Fatalf("reportRetryAfter = %q, want %q", got, tc.want)
			}
		})
	}
}

// TestAuthzReport429KeepsOnlyBoundedRetryAfter pins report-header parity:
// a verified 429 keeps one bounded Retry-After and a text content type,
// while cookies, redirects, arbitrary headers and a hook-supplied cache or
// robots policy are dropped; every response is fixed no-store and
// noindex.
func TestAuthzReport429KeepsOnlyBoundedRetryAfter(t *testing.T) {
	for _, tc := range []struct {
		name       string
		status     int
		retryAfter []string
		wantDelay  string
	}{
		{"valid 429", http.StatusTooManyRequests, []string{"120"}, "120"},
		{"duplicate 429", http.StatusTooManyRequests, []string{"120", "60"}, ""},
		{"malformed 429", http.StatusTooManyRequests, []string{"soon"}, ""},
		{"over window 429", http.StatusTooManyRequests, []string{"3601"}, ""},
		{"200 never keeps it", http.StatusOK, []string{"120"}, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
				headers := map[string][]string{
					"Content-Type":  {"text/html"},
					"Location":      {"/evil"},
					"Set-Cookie":    {"__Host-outer-access=forged; Path=/"},
					"Cache-Control": {"public, max-age=600"},
					"X-Robots-Tag":  {"index, follow"},
					"X-Other":       {"dropped"},
				}
				if len(tc.retryAfter) > 0 {
					headers["Retry-After"] = tc.retryAfter
				}
				reply(t, w, "hook-secret", p.RequestID, tc.status, headers, "answer")
			})
			handler := testHandler(t, &Table{
				Generation:  1,
				Exact:       map[string]Route{"myapp.example": {Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011"}},
				StatePrefix: "/.noite",
				Authz:       authzWithReport(h, "/.noite/auth", "/.noite/report"),
			})
			next, called := servingNext("app")
			rec := httptest.NewRecorder()
			if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/.noite/report"), next); err != nil {
				t.Fatalf("serve: %v", err)
			}
			if called.Load() || rec.Code != tc.status {
				t.Fatalf("report = %d next=%v", rec.Code, called.Load())
			}
			delays := rec.Header().Values("Retry-After")
			if tc.wantDelay == "" {
				if len(delays) != 0 {
					t.Fatalf("retry-after = %v, want none", delays)
				}
			} else if len(delays) != 1 || delays[0] != tc.wantDelay {
				t.Fatalf("retry-after = %v, want %q", delays, tc.wantDelay)
			}
			if got := rec.Header().Get("Cache-Control"); got != "no-store" {
				t.Fatalf("cache-control = %q", got)
			}
			if got := rec.Header().Get("X-Robots-Tag"); got != noindexValue {
				t.Fatalf("x-robots-tag = %q", got)
			}
			if rec.Header().Get("Location") != "" || len(rec.Header().Values("Set-Cookie")) != 0 ||
				rec.Header().Get("X-Other") != "" {
				t.Fatalf("report forwarded a dropped header: %v", rec.Header())
			}
			if got := rec.Header().Get("Content-Type"); got != "text/html" {
				t.Fatalf("content-type = %q", got)
			}
		})
	}
}

// TestAuthzReportCoversTenantAndCustomNotPreviews pins the host surface the
// report path serves: verified custom domains report beside tenant hosts,
// while preview routes keep the reserved-prefix 404 (only tenant and
// verified custom hosts reach the product handler).
func TestAuthzReportCoversTenantAndCustomNotPreviews(t *testing.T) {
	for _, tc := range []struct {
		name string
		kind string
		want int
	}{
		{"custom", KindCustom, http.StatusOK},
		{"tenant", KindTenant, http.StatusOK},
		{"preview", KindEnv, http.StatusNotFound},
		{"parked-preview", KindEnvPark, http.StatusNotFound},
	} {
		t.Run(tc.name, func(t *testing.T) {
			h := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
				reply(t, w, "hook-secret", p.RequestID, http.StatusOK, nil, "report")
			})
			handler := testHandler(t, &Table{
				Generation: 1,
				Exact: map[string]Route{"myapp.example": {
					Kind: tc.kind, ProjectID: "proj-1", Upstream: "127.0.0.1:20011",
				}},
				StatePrefix: "/.noite",
				Authz:       authzWithReport(h, "/.noite/auth", "/.noite/report"),
			})
			next, called := servingNext("app")
			rec := httptest.NewRecorder()
			if err := handler.ServeHTTP(rec, authzRequest(http.MethodGet, "myapp.example", "/.noite/report"), next); err != nil {
				t.Fatalf("serve: %v", err)
			}
			if called.Load() {
				t.Fatal("report reached the app")
			}
			if rec.Code != tc.want {
				t.Fatalf("report = %d, want %d", rec.Code, tc.want)
			}
			if tc.want == http.StatusNotFound && h.calls.Load() != 0 {
				t.Fatal("a preview route reached the product report handler")
			}
		})
	}
}
