// Browser telemetry (stack spec §4.5): the c.js bytes pin, route-table
// validation, script serve, the injection matrix (Outer parity incl.
// CSP), and the beacon dispatch (opt-out drop, hook gate, runner
// hand-back with overwritten identity).
package edge

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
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

// TestTelemetryScriptPinned pins the embedded script bytes to Outer's
// crates/outer/src/http/c_js.js: if Outer's script changes, this copy
// and its hash must change with it.
func TestTelemetryScriptPinned(t *testing.T) {
	sum := sha256.Sum256(cJSScript)
	if got := hex.EncodeToString(sum[:]); got != "170a1a0301b0364aab9d050fd6bb0534bed773fb446a669e716a778e07062d5b" {
		t.Fatalf("cJSScript sha256 = %s, want the Outer-pinned digest (script bytes drifted)", got)
	}
	if cJSHash != "170a1a0301b0" {
		t.Fatalf("cJSHash = %q, want 170a1a0301b0", cJSHash)
	}
	if got := string(cJSTag); got != `<script src="/_outer/c.js?v=170a1a0301b0" defer></script>` {
		t.Fatalf("cJSTag = %q", got)
	}
}

func TestTelemetryRouteValidation(t *testing.T) {
	base := func(kind string) Route {
		return Route{Kind: kind, Upstream: "127.0.0.1:20011"}
	}
	cases := []struct {
		name    string
		route   Route
		wantErr string // substring; "" means valid
	}{
		{"tenant flag", func() Route { r := base(KindTenant); r.BrowserTelemetry = true; return r }(), ""},
		{"custom flag", func() Route { r := base(KindCustom); r.BrowserTelemetry = true; return r }(), ""},
		{"env flag and id", func() Route { r := base(KindEnv); r.BrowserTelemetry = true; r.EnvironmentID = "env-1"; return r }(), ""},
		{"env flag without id (older table)", func() Route { r := base(KindEnv); r.BrowserTelemetry = true; return r }(), ""},
		{"tenant env id", func() Route { r := base(KindTenant); r.EnvironmentID = "env-1"; return r }(), "environment_id"},
		{"api flag", func() Route { r := base(KindAPI); r.BrowserTelemetry = true; return r }(), "browser_telemetry"},
		{"git flag", func() Route { r := base(KindGit); r.Rewrite = "/v1/git{uri}"; r.BrowserTelemetry = true; return r }(), "browser_telemetry"},
		{"fallback flag", func() Route {
			r := base(KindFallback)
			r.Rewrite = "/v1/edge/fallback"
			r.BrowserTelemetry = true
			return r
		}(), "browser_telemetry"},
		{"parked flag", func() Route {
			r := base(KindEnvPark)
			r.Rewrite = "/v1/edge/fallback"
			r.BrowserTelemetry = true
			return r
		}(), "browser_telemetry"},
		{"parked env id", func() Route {
			r := base(KindEnvPark)
			r.Rewrite = "/v1/edge/fallback"
			r.EnvironmentID = "env-1"
			return r
		}(), "environment_id"},
		{"api env id", func() Route { r := base(KindAPI); r.EnvironmentID = "env-1"; return r }(), "environment_id"},
		{"deny flag", Route{Kind: KindDeny, BrowserTelemetry: true}, "telemetry"},
		{"deny env id", Route{Kind: KindDeny, EnvironmentID: "env-1"}, "telemetry"},
		{"report flag", Route{Kind: KindReport, ProjectID: "proj-1", BrowserTelemetry: true}, "telemetry"},
		{"report env id", Route{Kind: KindReport, ProjectID: "proj-1", EnvironmentID: "env-1"}, "telemetry"},
		{"env id whitespace", func() Route { r := base(KindEnv); r.EnvironmentID = "env 1"; return r }(), "environment_id"},
	}
	for _, tc := range cases {
		err := tc.route.validate()
		if tc.wantErr == "" {
			if err != nil {
				t.Fatalf("%s: validate = %v, want ok", tc.name, err)
			}
			continue
		}
		if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
			t.Fatalf("%s: validate = %v, want error containing %q", tc.name, err, tc.wantErr)
		}
	}
	// The table-level hand-back upstream is loopback-only when present.
	bad := &Table{ApiUpstream: "10.0.0.1:8080", Exact: map[string]Route{}}
	if err := bad.Validate(); err == nil {
		t.Fatal("non-loopback api_upstream accepted")
	}
	okTab := &Table{ApiUpstream: "127.0.0.1:8080", Exact: map[string]Route{}}
	if err := okTab.Validate(); err != nil {
		t.Fatalf("loopback api_upstream refused: %v", err)
	}
}

const testEdgeInternalSecret = "edge-secret-test"

func telemetryTable(route Route) *Table {
	return &Table{
		Generation:         1,
		Exact:              map[string]Route{"myapp.example": route},
		StatePrefix:        "/.noite",
		CookiePrefix:       "__Host-n.",
		ApiUpstream:        "127.0.0.1:8080",
		EdgeInternalSecret: testEdgeInternalSecret,
	}
}

func telemetryReq(method, host, path, body string, headers map[string]string) *http.Request {
	var rd io.Reader
	if body != "" {
		rd = strings.NewReader(body)
	}
	r := httptest.NewRequest(method, "http://"+host+path, rd)
	ctx := context.WithValue(r.Context(), caddyhttp.VarsCtxKey, map[string]any{
		caddyhttp.ClientIPVarKey: "203.0.113.9",
	})
	r = r.WithContext(ctx)
	for k, v := range headers {
		r.Header.Set(k, v)
	}
	return r
}

func flagTenantRoute() Route {
	r := tenantRoute()
	r.ProjectID = "proj-1"
	r.BrowserTelemetry = true
	return r
}

func htmlNext(status int, headers map[string]string, body string, seen *http.Request) (caddyhttp.Handler, *atomic.Bool) {
	called := &atomic.Bool{}
	return caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		called.Store(true)
		if seen != nil {
			*seen = *r
		}
		for k, v := range headers {
			w.Header().Set(k, v)
		}
		w.WriteHeader(status)
		_, _ = w.Write([]byte(body))
		return nil
	}), called
}

const telemetryPage = "<html><head><title>t</title></head><body>app</body></html>"

func htmlHeaders() map[string]string {
	return map[string]string{
		"Content-Type":   "text/html; charset=utf-8",
		"ETag":           `"v1"`,
		"Last-Modified":  "Mon, 07 Dec 2026 00:00:00 GMT",
		"Cache-Control":  "public, max-age=60",
		"Content-Length": strconv.Itoa(len(telemetryPage)),
	}
}

func TestTelemetryStandalonePreservesAppRoutes(t *testing.T) {
	tab := telemetryTable(tenantRoute())
	tab.ApiUpstream = ""
	h := testHandler(t, tab)
	for _, tc := range []struct{ method, path string }{
		{http.MethodGet, "/"},
		{http.MethodGet, cJSPath},
		{http.MethodPost, beaconPath},
	} {
		next, called := htmlNext(http.StatusOK, htmlHeaders(), telemetryPage, nil)
		rec := httptest.NewRecorder()
		req := telemetryReq(tc.method, "myapp.example", tc.path, "", map[string]string{"Accept": "text/html"})
		if err := h.ServeHTTP(rec, req, next); err != nil {
			t.Fatal(err)
		}
		if !called.Load() || rec.Code != http.StatusOK || rec.Body.String() != telemetryPage {
			t.Errorf("%s %s: expected unchanged tenant content, got %d %q", tc.method, tc.path, rec.Code, rec.Body.String())
		}
	}
}

func TestServeCScript(t *testing.T) {
	serve := func(route Route, method string) (*httptest.ResponseRecorder, bool) {
		h := testHandler(t, telemetryTable(route))
		next, called := htmlNext(http.StatusOK, htmlHeaders(), telemetryPage, nil)
		rec := httptest.NewRecorder()
		if err := h.ServeHTTP(rec, telemetryReq(method, "myapp.example", cJSPath, "", nil), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		return rec, called.Load()
	}
	// Flag on or off, the bytes serve on an appShape route (stale tagged
	// pages after an opt-out still fetch; their beacons drop instead).
	for _, flag := range []bool{true, false} {
		route := tenantRoute()
		route.BrowserTelemetry = flag
		rec, called := serve(route, http.MethodGet)
		if called {
			t.Fatalf("flag=%v: script reached the fleet", flag)
		}
		if rec.Code != http.StatusOK || rec.Body.String() != string(cJSScript) {
			t.Fatalf("flag=%v: status=%d body-len=%d", flag, rec.Code, rec.Body.Len())
		}
		if got := rec.Header().Get("Content-Type"); got != "application/javascript; charset=utf-8" {
			t.Fatalf("flag=%v: content-type %q", flag, got)
		}
		if got := rec.Header().Get("Cache-Control"); got != "public, max-age=31536000, immutable" {
			t.Fatalf("flag=%v: cache-control %q", flag, got)
		}
	}
	for _, method := range []string{http.MethodPost, http.MethodPut, http.MethodHead, http.MethodDelete} {
		rec, called := serve(flagTenantRoute(), method)
		if called || rec.Code != http.StatusMethodNotAllowed {
			t.Fatalf("%s: status=%d called=%v, want 405 without fleet", method, rec.Code, called)
		}
		if got := rec.Header().Get("Allow"); got != http.MethodGet {
			t.Fatalf("%s: Allow %q", method, got)
		}
	}
	// Non-appShape routes keep ordinary behavior: the path is the app's.
	api := Route{Kind: KindAPI, Upstream: "127.0.0.1:8080"}
	rec, called := serve(api, http.MethodGet)
	if !called || rec.Body.String() != telemetryPage {
		t.Fatalf("api route: called=%v body=%q, want ordinary fleet answer", called, rec.Body.String())
	}
}

func TestTelemetryInjectionMatrix(t *testing.T) {
	run := func(route Route, method string, reqHeaders map[string]string, status int, respHeaders map[string]string, chunks ...string) (*httptest.ResponseRecorder, bool, http.Request) {
		h := testHandler(t, telemetryTable(route))
		var seen http.Request
		called := &atomic.Bool{}
		next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
			called.Store(true)
			seen = *r
			for k, v := range respHeaders {
				w.Header().Set(k, v)
			}
			w.WriteHeader(status)
			for _, c := range chunks {
				_, _ = w.Write([]byte(c))
			}
			return nil
		})
		rec := httptest.NewRecorder()
		if err := h.ServeHTTP(rec, telemetryReq(method, "myapp.example", "/", "", reqHeaders), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		return rec, called.Load(), seen
	}
	nav := map[string]string{"Accept": "text/html"}

	// Eligible navigation: tag as first head child, validators gone,
	// conditional/encoding request shaping applied, cache kept.
	route := flagTenantRoute()
	rec, _, seen := run(route, http.MethodGet, map[string]string{
		"Accept":          "text/html",
		"If-None-Match":   `"v1"`,
		"Accept-Encoding": "gzip",
	}, http.StatusOK, htmlHeaders(), telemetryPage)
	want := strings.Replace(telemetryPage, "<head>", "<head>"+string(cJSTag), 1)
	if rec.Body.String() != want {
		t.Fatalf("injected = %q\nwant     %q", rec.Body.String(), want)
	}
	if rec.Header().Get("ETag") != "" || rec.Header().Get("Last-Modified") != "" {
		t.Fatalf("validators survived: %v", rec.Header())
	}
	if got := rec.Header().Get("Content-Length"); got != strconv.Itoa(len(want)) {
		t.Fatalf("content-length %q, want %d", got, len(want))
	}
	if got := rec.Header().Get("Cache-Control"); got != "public, max-age=60" {
		t.Fatalf("cache-control changed: %q", got)
	}
	if seen.Header.Get("If-None-Match") != "" || seen.Header.Get("Accept-Encoding") != "identity" {
		t.Fatalf("request shaping missing: INM=%q AE=%q", seen.Header.Get("If-None-Match"), seen.Header.Get("Accept-Encoding"))
	}

	// Opted out, wildcard accept, q=0 and non-GET all pass byte-equal.
	off := tenantRoute()
	for name, tc := range map[string]struct {
		route   Route
		method  string
		headers map[string]string
	}{
		"opted out": {off, http.MethodGet, nav},
		"wildcard":  {route, http.MethodGet, map[string]string{"Accept": "*/*"}},
		"missing":   {route, http.MethodGet, nil},
		"q zero":    {route, http.MethodGet, map[string]string{"Accept": "text/html;q=0"}},
		"post":      {route, http.MethodPost, nav},
	} {
		rec, _, _ := run(tc.route, tc.method, tc.headers, http.StatusOK, htmlHeaders(), telemetryPage)
		if rec.Body.String() != telemetryPage || rec.Header().Get("ETag") != `"v1"` {
			t.Fatalf("%s: body/validators changed: %q etag=%q", name, rec.Body.String(), rec.Header().Get("ETag"))
		}
	}

	// Non-HTML, encoded and bodyless responses pass through untouched.
	plain := htmlHeaders()
	plain["Content-Type"] = "text/plain"
	rec, _, _ = run(route, http.MethodGet, nav, http.StatusOK, plain, telemetryPage)
	if rec.Body.String() != telemetryPage || rec.Header().Get("ETag") != `"v1"` {
		t.Fatalf("non-html changed: %q", rec.Body.String())
	}
	enc := htmlHeaders()
	enc["Content-Encoding"] = "gzip"
	rec, _, _ = run(route, http.MethodGet, nav, http.StatusOK, enc, telemetryPage)
	if rec.Body.String() != telemetryPage || rec.Header().Get("ETag") != `"v1"` || rec.Header().Get("Content-Encoding") != "gzip" {
		t.Fatalf("encoded changed: %q", rec.Body.String())
	}
	rec, _, _ = run(route, http.MethodGet, nav, http.StatusNotModified, htmlHeaders(), telemetryPage)
	if rec.Code != http.StatusNotModified || rec.Header().Get("ETag") != `"v1"` {
		t.Fatalf("304 changed: %d etag=%q", rec.Code, rec.Header().Get("ETag"))
	}

	// Headless whole page: tag prepended.
	rec, _, _ = run(route, http.MethodGet, nav, http.StatusOK, htmlHeaders(), "<body>hi</body>")
	if got := rec.Body.String(); got != string(cJSTag)+"<body>hi</body>" {
		t.Fatalf("headless = %q", got)
	}

	// Streaming: head beyond the scan cap passes through byte-equal with
	// validators intact; head in the first chunk injects then streams.
	big := strings.Repeat("x", maxTelemetryScan+100)
	rec, _, _ = run(route, http.MethodGet, nav, http.StatusOK, htmlHeaders(), big, "tail")
	if rec.Body.String() != big+"tail" || rec.Header().Get("ETag") != `"v1"` {
		t.Fatalf("oversize headless stream changed (len %d)", rec.Body.Len())
	}
	h := testHandler(t, telemetryTable(route))
	rec = httptest.NewRecorder()
	var atFlush string
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		w.Header().Set("Content-Type", "text/html")
		_, _ = w.Write([]byte("<html><head>"))
		if f, ok := w.(http.Flusher); ok {
			f.Flush()
		}
		atFlush = rec.Body.String()
		_, _ = w.Write([]byte("<title>t</title></head><body>later</body></html>"))
		return nil
	})
	if err := h.ServeHTTP(rec, telemetryReq(http.MethodGet, "myapp.example", "/", "", nav), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if !strings.Contains(atFlush, string(cJSTag)) {
		t.Fatalf("flush did not commit the injected prefix: %q", atFlush)
	}
	if !strings.HasSuffix(rec.Body.String(), "<title>t</title></head><body>later</body></html>") {
		t.Fatalf("streamed tail changed: %q", rec.Body.String())
	}

	// Upgrade requests are never eligible and keep their headers.
	rec, _, seen = run(route, http.MethodGet, map[string]string{
		"Accept": "text/html", "Upgrade": "websocket", "Connection": "Upgrade", "Accept-Encoding": "gzip",
	}, http.StatusOK, htmlHeaders(), telemetryPage)
	if rec.Body.String() != telemetryPage || seen.Header.Get("Accept-Encoding") != "gzip" {
		t.Fatalf("upgrade shaped/tagged: body=%q ae=%q", rec.Body.String(), seen.Header.Get("Accept-Encoding"))
	}
}

func TestTelemetryLookSuppression(t *testing.T) {
	route := flagTenantRoute()
	route.LookTokens = []LookToken{{Hash: hashLookToken("tok"), Expires: time.Now().Unix() + 60}}
	h := testHandler(t, telemetryTable(route))
	nav := map[string]string{"Accept": "text/html", "X-Noite-Look": "tok"}

	// The admitted render carries the recorder, never the telemetry tag.
	next, called := htmlNext(http.StatusOK, htmlHeaders(), telemetryPage, nil)
	rec := httptest.NewRecorder()
	if err := h.ServeHTTP(rec, telemetryReq(http.MethodGet, "myapp.example", "/", "", nav), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if !called.Load() || !strings.Contains(rec.Body.String(), "__outer_look") {
		t.Fatalf("recorder missing: called=%v body=%.80q", called.Load(), rec.Body.String())
	}
	if strings.Contains(rec.Body.String(), "/_outer/c.js?v=") {
		t.Fatalf("telemetry tag on look render: %q", rec.Body.String())
	}

	// A look-admitted script fetch is suppressed: the request falls
	// through to the ordinary (recorder) path instead of the bytes.
	route.LookTokens = []LookToken{{Hash: hashLookToken("tok-script"), Expires: time.Now().Unix() + 60}}
	nav["X-Noite-Look"] = "tok-script"
	h = testHandler(t, telemetryTable(route))
	next, called = htmlNext(http.StatusOK, htmlHeaders(), telemetryPage, nil)
	rec = httptest.NewRecorder()
	if err := h.ServeHTTP(rec, telemetryReq(http.MethodGet, "myapp.example", cJSPath, "", nav), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if !called.Load() || rec.Body.String() == string(cJSScript) {
		t.Fatalf("script served under look admission: called=%v status=%d", called.Load(), rec.Code)
	}
}

func TestAllowSelfInPolicy(t *testing.T) {
	cases := []struct{ in, want string }{
		{"script-src 'unsafe-inline'", "script-src 'unsafe-inline' 'self'"},
		{"script-src 'self'", "script-src 'self'"},
		{"script-src https://cdn.example", "script-src https://cdn.example"},
		{"script-src 'sha256-abc'", "script-src 'sha256-abc'"},
		{"default-src 'none'", "default-src 'none'; script-src 'self'"},
		{"default-src 'self'", "default-src 'self'"},
		{"img-src 'self'", "img-src 'self'; script-src 'self'"},
		{"script-src-elem 'unsafe-inline'; script-src 'none'", "script-src-elem 'unsafe-inline' 'self'; script-src 'none'"},
		{"Script-Src 'unsafe-inline'", "Script-Src 'unsafe-inline' 'self'"},
	}
	for _, tc := range cases {
		if got := allowSelfInPolicy(tc.in); got != tc.want {
			t.Fatalf("allowSelfInPolicy(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}
}

func TestCSPAllowsTelemetryTag(t *testing.T) {
	cases := []struct {
		name   string
		header http.Header
		want   bool
	}{
		{"none", http.Header{}, true},
		{"strict-dynamic in script-src", cspHeaders("script-src 'strict-dynamic'"), false},
		{"strict-dynamic in default-src", cspHeaders("default-src 'strict-dynamic'"), false},
		{"elem winner without it", cspHeaders("script-src-elem 'self'; script-src 'strict-dynamic'"), true},
		{"non-utf8", http.Header{"Content-Security-Policy": {"script-src '\xff'"}}, false},
		{"report-only strict-dynamic", http.Header{"Content-Security-Policy-Report-Only": {"script-src 'strict-dynamic'"}}, true},
	}
	for _, tc := range cases {
		if got := cspAllowsTelemetryTag(tc.header); got != tc.want {
			t.Fatalf("%s: allows = %v, want %v", tc.name, got, tc.want)
		}
	}
}

func TestTelemetryCSPIntegration(t *testing.T) {
	run := func(respHeaders map[string]string) *httptest.ResponseRecorder {
		h := testHandler(t, telemetryTable(flagTenantRoute()))
		next, _ := htmlNext(http.StatusOK, respHeaders, telemetryPage, nil)
		rec := httptest.NewRecorder()
		if err := h.ServeHTTP(rec, telemetryReq(http.MethodGet, "myapp.example", "/", "", map[string]string{"Accept": "text/html"}), next); err != nil {
			t.Fatalf("serve: %v", err)
		}
		return rec
	}
	// strict-dynamic: tag stays out, page and policy byte-identical.
	hdr := htmlHeaders()
	hdr["Content-Security-Policy"] = "script-src 'self' 'strict-dynamic'"
	rec := run(hdr)
	if strings.Contains(rec.Body.String(), "c.js?v=") || rec.Body.String() != telemetryPage {
		t.Fatalf("strict-dynamic tagged: %q", rec.Body.String())
	}
	if got := rec.Header().Get("Content-Security-Policy"); got != hdr["Content-Security-Policy"] {
		t.Fatalf("strict-dynamic policy changed: %q", got)
	}
	// Non-UTF-8 policy: tag stays out, header bytes untouched.
	hdr = htmlHeaders()
	hdr["Content-Security-Policy"] = "script-src '\xff'"
	rec = run(hdr)
	if strings.Contains(rec.Body.String(), "c.js?v=") {
		t.Fatalf("non-utf8 policy tagged: %q", rec.Body.String())
	}
	if got := rec.Header().Get("Content-Security-Policy"); got != hdr["Content-Security-Policy"] {
		t.Fatalf("non-utf8 policy changed: %q", got)
	}
	// default-src winner: a minted script-src, default-src untouched.
	hdr = htmlHeaders()
	hdr["Content-Security-Policy"] = "default-src 'none'"
	rec = run(hdr)
	if !strings.Contains(rec.Body.String(), "c.js?v=") {
		t.Fatalf("default-src page untagged: %q", rec.Body.String())
	}
	if got := rec.Header().Get("Content-Security-Policy"); got != "default-src 'none'; script-src 'self'" {
		t.Fatalf("minted policy = %q", got)
	}
}

func TestTelemetryIsolateCSPCoordination(t *testing.T) {
	// On an isolate route the shim hash and the telemetry 'self' must
	// both land, shim first in the head: the telemetry writer wraps
	// outside the cookie writer so its transform precedes the hash
	// append (a hash token alone would read as already covering).
	route := flagTenantRoute()
	route.Isolate = true
	h := testHandler(t, telemetryTable(route))
	hdr := htmlHeaders()
	hdr["Content-Security-Policy"] = "script-src 'unsafe-inline'"
	next, _ := htmlNext(http.StatusOK, hdr, telemetryPage, nil)
	rec := httptest.NewRecorder()
	if err := h.ServeHTTP(rec, telemetryReq(http.MethodGet, "myapp.example", "/", "", map[string]string{"Accept": "text/html"}), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	body := rec.Body.String()
	shimAt := strings.Index(body, "__Host-n.")
	tagAt := strings.Index(body, "/_outer/c.js?v=")
	if shimAt < 0 || tagAt < 0 || shimAt > tagAt {
		t.Fatalf("shim/tag order wrong: shim=%d tag=%d body=%.200q", shimAt, tagAt, body)
	}
	policy := rec.Header().Get("Content-Security-Policy")
	if !strings.Contains(policy, "'self'") || !strings.Contains(policy, "'sha256-") {
		t.Fatalf("policy missing self or shim hash: %q", policy)
	}
}

type beaconCapture struct {
	method string
	path   string
	header http.Header
	host   string
	body   string
}

func startBeaconBackend(t *testing.T, status int, headers map[string]string, body string) (*httptest.Server, *atomic.Int32, *atomic.Pointer[beaconCapture]) {
	t.Helper()
	calls := &atomic.Int32{}
	last := &atomic.Pointer[beaconCapture]{}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		b, _ := io.ReadAll(r.Body)
		last.Store(&beaconCapture{method: r.Method, path: r.URL.Path, header: r.Header.Clone(), host: r.Host, body: string(b)})
		for k, v := range headers {
			w.Header().Set(k, v)
		}
		w.WriteHeader(status)
		_, _ = w.Write([]byte(body))
	}))
	t.Cleanup(srv.Close)
	return srv, calls, last
}

func beaconTable(route Route, apiUpstream string, authz *Authz) *Table {
	tab := telemetryTable(route)
	tab.ApiUpstream = apiUpstream
	tab.Authz = authz
	return tab
}

func upstreamOf(srv *httptest.Server) string {
	return strings.TrimPrefix(srv.URL, "http://")
}

func TestBeaconOptOutDropAndHandback(t *testing.T) {
	srv, calls, last := startBeaconBackend(t, http.StatusNoContent, nil, "")
	// Opted out: 204, no backend spend (hook spend is covered below).
	off := tenantRoute()
	off.ProjectID = "proj-1"
	h := testHandler(t, beaconTable(off, upstreamOf(srv), nil))
	next, called := htmlNext(http.StatusOK, nil, "app", nil)
	rec := httptest.NewRecorder()
	r := telemetryReq(http.MethodPost, "myapp.example", beaconPath, `{"type":"error"}`, nil)
	if err := h.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusNoContent || called.Load() || calls.Load() != 0 {
		t.Fatalf("opt-out: status=%d called=%v backend=%d", rec.Code, called.Load(), calls.Load())
	}

	// Flag on, no hook armed: hand-back overwrites every trusted header,
	// preserves the visitor's host/origin/fetch/UA/cookie surface.
	route := flagTenantRoute()
	h = testHandler(t, beaconTable(route, upstreamOf(srv), nil))
	next, called = htmlNext(http.StatusOK, nil, "app", nil)
	rec = httptest.NewRecorder()
	r = telemetryReq(http.MethodPost, "myapp.example", beaconPath, `{"type":"error","message":"boom"}`, map[string]string{
		"Origin":                 "https://myapp.example",
		"Sec-Fetch-Site":         "same-origin",
		"User-Agent":             "TestAgent/1.0",
		"Cookie":                 "session=abc",
		"X-Noite-Beacon-Project": "evil-project",
		"X-Noite-Beacon-Env":     "evil-env",
		"X-Noite-Edge-Secret":    "evil-secret",
		"X-Noite-Asset-Project":  "evil-asset",
		"X-Noite-Client-Ip":      "198.51.100.7",
	})
	if err := h.ServeHTTP(rec, r, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusNoContent || called.Load() || calls.Load() != 1 {
		t.Fatalf("handback: status=%d called=%v backend=%d", rec.Code, called.Load(), calls.Load())
	}
	got := last.Load()
	if got == nil || got.method != http.MethodPost || got.path != "/v1/edge/beacon" {
		t.Fatalf("backend saw %+v", got)
	}
	if v := got.header.Get("X-Noite-Beacon-Project"); v != "proj-1" {
		t.Fatalf("project header = %q, want route proj-1", v)
	}
	if v := got.header.Get("X-Noite-Beacon-Env"); v != "" {
		t.Fatalf("env header = %q, want absent on tenant route", v)
	}
	if v := got.header.Get("X-Noite-Client-Ip"); v != "203.0.113.9" {
		t.Fatalf("client ip = %q, want attested 203.0.113.9", v)
	}
	if v := got.header.Get(edgeSecretHeader); v != testEdgeInternalSecret {
		t.Fatalf("edge secret = %q, want table secret", v)
	}
	if v := got.header.Get(assetProjectHeader); v != "" {
		t.Fatalf("forged asset header reached runner: %q", v)
	}
	if got.host != "myapp.example" || got.header.Get("Origin") != "https://myapp.example" ||
		got.header.Get("Sec-Fetch-Site") != "same-origin" || got.header.Get("User-Agent") != "TestAgent/1.0" ||
		got.header.Get("Cookie") != "session=abc" {
		t.Fatalf("visitor surface not preserved: host=%q headers=%v", got.host, got.header)
	}
	if !strings.Contains(got.body, "boom") {
		t.Fatalf("body not forwarded: %q", got.body)
	}
}

func TestBeaconEnvAndBackendAnswerMirror(t *testing.T) {
	srv, calls, last := startBeaconBackend(t, http.StatusTooManyRequests, map[string]string{"Retry-After": "60"}, "slow down")
	route := Route{Kind: KindEnv, ProjectID: "proj-1", Upstream: "127.0.0.1:20011", BrowserTelemetry: true, EnvironmentID: "env-42"}
	h := testHandler(t, beaconTable(route, upstreamOf(srv), nil))
	next, called := htmlNext(http.StatusOK, nil, "app", nil)
	rec := httptest.NewRecorder()
	if err := h.ServeHTTP(rec, telemetryReq(http.MethodPost, "myapp.example", beaconPath, `{}`, nil), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if called.Load() || calls.Load() != 1 {
		t.Fatalf("env beacon reached fleet/backend wrongly: %v/%d", called.Load(), calls.Load())
	}
	if v := last.Load().header.Get("X-Noite-Beacon-Env"); v != "env-42" {
		t.Fatalf("env header = %q, want env-42", v)
	}
	if rec.Code != http.StatusTooManyRequests || rec.Header().Get("Retry-After") != "60" || rec.Body.String() != "slow down" {
		t.Fatalf("backend answer not mirrored: %d %q %q", rec.Code, rec.Header().Get("Retry-After"), rec.Body.String())
	}
}

func TestBeaconHookGate(t *testing.T) {
	srv, calls, _ := startBeaconBackend(t, http.StatusNoContent, nil, "")
	route := flagTenantRoute()

	// Opt-out drops before any hook spend.
	hook := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusNoContent, nil, "")
	})
	off := tenantRoute()
	off.ProjectID = "proj-1"
	tab := beaconTable(off, upstreamOf(srv), authzFor(hook, "/.noite/auth"))
	h := testHandler(t, tab)
	next, _ := htmlNext(http.StatusOK, nil, "app", nil)
	rec := httptest.NewRecorder()
	if err := h.ServeHTTP(rec, telemetryReq(http.MethodPost, "myapp.example", beaconPath, `{}`, nil), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusNoContent || hook.calls.Load() != 0 || calls.Load() != 0 {
		t.Fatalf("opt-out under hook: status=%d hook=%d backend=%d", rec.Code, hook.calls.Load(), calls.Load())
	}

	// Only the hand-back lane attests that no fleet can see this POST.
	h = testHandler(t, beaconTable(route, upstreamOf(srv), authzFor(hook, "/.noite/auth")))
	rec = httptest.NewRecorder()
	if err := h.ServeHTTP(rec, telemetryReq(http.MethodPost, "myapp.example", beaconPath, `{}`, map[string]string{"Cookie": "__Host-outer-access=attested"}), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusNoContent || calls.Load() != 1 {
		t.Fatalf("hook allow: status=%d backend=%d", rec.Code, calls.Load())
	}
	c := hook.capture(t)
	if !c.body.Beacon || c.body.Method != http.MethodPost || c.body.Path != beaconPath || c.body.ProjectID != "proj-1" {
		t.Fatalf("hook payload = %+v, want POST %s proj-1", c.body, beaconPath)
	}

	// An authority can also protect a standalone app owning this exact
	// path. Even a client-supplied claim must not mark that request.
	ordinary := beaconTable(off, "", authzFor(hook, "/.noite/auth"))
	rec = httptest.NewRecorder()
	req := telemetryReq(http.MethodPost, "myapp.example", beaconPath+"?beacon=true", `{"beacon":true}`, map[string]string{"X-Noite-Beacon": "true"})
	if err := testHandler(t, ordinary).ServeHTTP(rec, req, next); err != nil {
		t.Fatal(err)
	}
	if hook.calls.Load() != 2 || hook.capture(t).body.Beacon || rec.Body.String() != "app" {
		t.Fatal("ordinary app request acquired a beacon claim or failed to reach the fleet")
	}

	// Hook deny mirrors the ordinary hook answer; nothing forwarded.
	denyHook := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusForbidden, map[string][]string{"Content-Type": {"text/plain; charset=utf-8"}}, "locked")
	})
	h = testHandler(t, beaconTable(route, upstreamOf(srv), authzFor(denyHook, "/.noite/auth")))
	rec = httptest.NewRecorder()
	before := calls.Load()
	if err := h.ServeHTTP(rec, telemetryReq(http.MethodPost, "myapp.example", beaconPath, `{}`, nil), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusForbidden || !strings.Contains(rec.Body.String(), "locked") || calls.Load() != before {
		t.Fatalf("hook deny: status=%d body=%q backend=%d", rec.Code, rec.Body.String(), calls.Load())
	}

	// Hook failure (non-decision status) fails closed with 503.
	failHook := newAuthzHook(t, "hook-secret", func(w http.ResponseWriter, _ *http.Request, p authzPayload) {
		reply(t, w, "hook-secret", p.RequestID, http.StatusInternalServerError, nil, "boom")
	})
	h = testHandler(t, beaconTable(route, upstreamOf(srv), authzFor(failHook, "/.noite/auth")))
	rec = httptest.NewRecorder()
	if err := h.ServeHTTP(rec, telemetryReq(http.MethodPost, "myapp.example", beaconPath, `{}`, nil), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusServiceUnavailable || calls.Load() != before {
		t.Fatalf("hook fail: status=%d backend=%d, want 503 closed", rec.Code, calls.Load())
	}
}

func TestBeaconDispatchBoundaries(t *testing.T) {
	srv, calls, _ := startBeaconBackend(t, http.StatusNoContent, nil, "")
	route := flagTenantRoute()
	next, called := htmlNext(http.StatusOK, htmlHeaders(), telemetryPage, nil)
	newHandler := func(r Route) *EdgeRoutes {
		return testHandler(t, beaconTable(r, upstreamOf(srv), nil))
	}

	// Oversize refuses at the edge before any backend spend.
	rec := httptest.NewRecorder()
	big := strings.Repeat("x", maxBeaconBytes+1)
	if err := newHandler(route).ServeHTTP(rec, telemetryReq(http.MethodPost, "myapp.example", beaconPath, big, nil), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusRequestEntityTooLarge || calls.Load() != 0 {
		t.Fatalf("oversize: status=%d backend=%d", rec.Code, calls.Load())
	}

	// Non-active route: the state page answers, nothing is recorded.
	held := route
	held.State = StateHeld
	rec = httptest.NewRecorder()
	if err := newHandler(held).ServeHTTP(rec, telemetryReq(http.MethodPost, "myapp.example", beaconPath, `{}`, nil), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusServiceUnavailable || calls.Load() != 0 {
		t.Fatalf("held beacon: status=%d backend=%d, want the held page", rec.Code, calls.Load())
	}
	if !strings.Contains(rec.Body.String(), "On hold") {
		t.Fatalf("held beacon body = %q, want state page", rec.Body.String())
	}

	// Missing hand-back upstream fails closed without the fleet.
	rec = httptest.NewRecorder()
	tab := beaconTable(route, "", nil)
	if err := testHandler(t, tab).ServeHTTP(rec, telemetryReq(http.MethodPost, "myapp.example", beaconPath, `{}`, nil), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("no upstream: status=%d, want 503", rec.Code)
	}

	// GET on the beacon path and POST on a non-appShape route keep
	// ordinary behavior (the fleet answers).
	rec = httptest.NewRecorder()
	called.Store(false)
	if err := newHandler(route).ServeHTTP(rec, telemetryReq(http.MethodGet, "myapp.example", beaconPath, "", nil), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if !called.Load() || calls.Load() != 0 {
		t.Fatalf("GET beacon: called=%v backend=%d, want ordinary", called.Load(), calls.Load())
	}
	api := Route{Kind: KindAPI, Upstream: "127.0.0.1:8080"}
	rec = httptest.NewRecorder()
	called.Store(false)
	if err := testHandler(t, telemetryTable(api)).ServeHTTP(rec, telemetryReq(http.MethodPost, "myapp.example", beaconPath, `{}`, nil), next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if !called.Load() {
		t.Fatal("api-route beacon did not keep ordinary behavior")
	}
}
