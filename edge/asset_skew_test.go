package edge

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/caddyserver/caddy/v2"
	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

type skewCapture struct {
	calls  atomic.Int32
	path   atomic.Value
	query  atomic.Value
	proj   atomic.Value
	env    atomic.Value
	route  atomic.Value
	secret atomic.Value
	method atomic.Value
}

func startFallbackRunner(t *testing.T, status int, headers map[string]string, body string) (*httptest.Server, *skewCapture) {
	t.Helper()
	cap := &skewCapture{}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		cap.calls.Add(1)
		cap.path.Store(r.URL.Path)
		cap.query.Store(r.URL.RawQuery)
		cap.proj.Store(r.Header.Get(assetProjectHeader))
		cap.env.Store(r.Header.Get(assetEnvHeader))
		cap.route.Store(r.Header.Get(assetRouteHeader))
		cap.secret.Store(r.Header.Get(edgeSecretHeader))
		cap.method.Store(r.Method)
		for k, v := range headers {
			w.Header().Set(k, v)
		}
		w.WriteHeader(status)
		_, _ = w.Write([]byte(body))
	}))
	t.Cleanup(srv.Close)
	return srv, cap
}

func skewRoute() Route {
	r := tenantRoute()
	r.ProjectID = "proj-1"
	return r
}

func skewTable(route Route, upstream string) *Table {
	tab := telemetryTable(route)
	tab.RunnerUpstream = upstream
	return tab
}

func upstreamHost(t *testing.T, srv *httptest.Server) string {
	t.Helper()
	return strings.TrimPrefix(srv.URL, "http://")
}

// assetRequest attaches a Caddy replacer carrying the upstream hostport the
// real reverse_proxy publishes; the fallback only retries fleet responses.
func assetRequestWithUpstream(host, upstream string) *http.Request {
	req := requestWithVars(host)
	repl := caddy.NewReplacer()
	repl.Set("http.reverse_proxy.upstream.hostport", upstream)
	ctx := context.WithValue(req.Context(), caddy.ReplacerCtxKey, repl)
	return req.WithContext(ctx)
}

func assetRequest(host string, route Route) *http.Request {
	return assetRequestWithUpstream(host, route.Upstream)
}

func TestAssetFallbackServesOldChunkAndHeader(t *testing.T) {
	srv, cap := startFallbackRunner(t, http.StatusOK, map[string]string{
		"Content-Type":      "text/javascript; charset=utf-8",
		assetFallbackHeader: "dep-old",
		"Cache-Control":     "public, max-age=31536000, immutable",
		"X-Rule-Header":     "carried",
		"Content-Length":    "9",
	}, "old asset")
	route := skewRoute()
	h := testHandler(t, skewTable(route, upstreamHost(t, srv)))
	next, called := htmlNext(http.StatusNotFound, nil, "not found", nil)
	rec := httptest.NewRecorder()
	req := assetRequest("myapp.example", route)
	req.Method = http.MethodGet
	req.URL.Scheme = "http"
	req.URL.Host = "myapp.example"
	req.URL.Path = "/assets/main-old111.js"
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if !called.Load() {
		t.Fatal("routed deployment was not consulted")
	}
	if rec.Code != http.StatusOK || rec.Body.String() != "old asset" {
		t.Fatalf("fallback response = %d %q", rec.Code, rec.Body.String())
	}
	if got := rec.Header().Get(assetFallbackHeader); got != "dep-old" {
		t.Fatalf("fallback header = %q", got)
	}
	if got := rec.Header().Get("Cache-Control"); got != "public, max-age=31536000, immutable" {
		t.Fatalf("cache-control = %q", got)
	}
	if got := rec.Header().Get("X-Content-Type-Options"); got != "nosniff" {
		t.Fatalf("nosniff = %q", got)
	}
	if got := rec.Header().Get("X-Rule-Header"); got != "carried" {
		t.Fatalf("rule header = %q", got)
	}
	if got := rec.Header().Get("Content-Type"); !strings.Contains(got, "javascript") {
		t.Fatalf("content-type = %q", got)
	}
	if cap.calls.Load() != 1 {
		t.Fatalf("runner calls = %d, want 1", cap.calls.Load())
	}
	if got, _ := cap.path.Load().(string); got != assetFallbackPath {
		t.Fatalf("runner path = %q", got)
	}
	if got, _ := cap.proj.Load().(string); got != "proj-1" {
		t.Fatalf("runner project = %q", got)
	}
	if got, _ := cap.route.Load().(string); got != KindTenant {
		t.Fatalf("runner route kind = %q", got)
	}
	if got, _ := cap.secret.Load().(string); got != testEdgeInternalSecret {
		t.Fatalf("runner secret = %q", got)
	}
	if got, _ := cap.query.Load().(string); !strings.Contains(got, "path=%2Fassets%2Fmain-old111.js") {
		t.Fatalf("runner query = %q", got)
	}
}

func TestAssetFallbackSurvivesReverseProxyFlush(t *testing.T) {
	srv, _ := startFallbackRunner(t, http.StatusOK, map[string]string{
		"Content-Type":      "application/javascript",
		"Content-Length":    "8",
		assetFallbackHeader: "dep-old",
	}, "chunk();")
	route := skewRoute()
	h := testHandler(t, skewTable(route, upstreamHost(t, srv)))
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusNotFound)
		if f, ok := w.(http.Flusher); ok {
			f.Flush()
		}
		_, _ = w.Write([]byte("Not found"))
		if f, ok := w.(http.Flusher); ok {
			f.Flush()
		}
		return nil
	})
	rec := httptest.NewRecorder()
	req := assetRequest("myapp.example", route)
	req.Method = http.MethodGet
	req.URL.Path = "/assets/main-old111.js"
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusOK || rec.Body.String() != "chunk();" {
		t.Fatalf("flushed miss lost fallback: %d %q", rec.Code, rec.Body.String())
	}
	if rec.Header().Get(assetFallbackHeader) != "dep-old" {
		t.Fatalf("missing fallback header: %v", rec.Header())
	}
}

func TestAssetFallbackReplacesSPAShellForAssetPath(t *testing.T) {
	srv, _ := startFallbackRunner(t, http.StatusOK, map[string]string{
		"Content-Type":      "application/javascript",
		"Content-Length":    "8",
		assetFallbackHeader: "dep-old",
	}, "chunk();")
	route := skewRoute()
	h := testHandler(t, skewTable(route, upstreamHost(t, srv)))
	next, _ := htmlNext(http.StatusOK, map[string]string{"Content-Type": "text/html; charset=utf-8"}, "<!doctype html>shell", nil)
	rec := httptest.NewRecorder()
	req := assetRequest("myapp.example", route)
	req.Method = http.MethodGet
	req.URL.Path = "/assets/chunk-abc123.js"
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusOK || rec.Body.String() != "chunk();" {
		t.Fatalf("shell not replaced: %d %q", rec.Code, rec.Body.String())
	}
	if rec.Header().Get(assetFallbackHeader) != "dep-old" {
		t.Fatalf("missing fallback header: %v", rec.Header())
	}
}

func TestAssetFallbackHeadUsesRunnerContentLength(t *testing.T) {
	srv, _ := startFallbackRunner(t, http.StatusOK, map[string]string{
		"Content-Type":      "application/javascript",
		"Content-Length":    "1234",
		assetFallbackHeader: "dep-old",
	}, "")
	route := skewRoute()
	h := testHandler(t, skewTable(route, upstreamHost(t, srv)))
	next, _ := htmlNext(http.StatusNotFound, nil, "", nil)
	rec := httptest.NewRecorder()
	req := assetRequest("myapp.example", route)
	req.Method = http.MethodHead
	req.URL.Path = "/assets/main-old111.js"
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusOK || rec.Body.Len() != 0 {
		t.Fatalf("HEAD fallback = %d body=%d", rec.Code, rec.Body.Len())
	}
	if rec.Header().Get("Content-Length") != "1234" || rec.Header().Get(assetFallbackHeader) != "dep-old" {
		t.Fatalf("HEAD headers = %v", rec.Header())
	}
}

func TestAssetFallbackNeverForHTMLOrNavigation(t *testing.T) {
	srv, cap := startFallbackRunner(t, http.StatusOK, map[string]string{
		"Content-Type":      "application/javascript",
		"Content-Length":    "3",
		assetFallbackHeader: "dep-old",
	}, "old")
	route := skewRoute()
	cases := []struct {
		name    string
		method  string
		path    string
		headers map[string]string
		status  int
		respCT  string
	}{
		{"html document path", http.MethodGet, "/assets/frame-abc.html", nil, http.StatusOK, "text/html"},
		{"htm document path", http.MethodGet, "/assets/frame-abc.htm", nil, http.StatusNotFound, ""},
		{"navigate mode", http.MethodGet, "/assets/main-old.js", map[string]string{"Sec-Fetch-Mode": "navigate"}, http.StatusOK, "text/html"},
		{"document destination", http.MethodGet, "/assets/main-old.js", map[string]string{"Sec-Fetch-Dest": "document"}, http.StatusOK, "text/html"},
		{"html accept", http.MethodGet, "/assets/main-old.js", map[string]string{"Accept": "text/html,application/xhtml+xml"}, http.StatusOK, "text/html"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			cap.calls.Store(0)
			h := testHandler(t, skewTable(route, upstreamHost(t, srv)))
			headers := map[string]string{}
			if tc.respCT != "" {
				headers["Content-Type"] = tc.respCT
			}
			next, _ := htmlNext(tc.status, headers, "routed-body", nil)
			rec := httptest.NewRecorder()
			req := assetRequest("myapp.example", route)
			req.Method = tc.method
			req.URL.Path = tc.path
			for k, v := range tc.headers {
				req.Header.Set(k, v)
			}
			if err := h.ServeHTTP(rec, req, next); err != nil {
				t.Fatalf("serve: %v", err)
			}
			if cap.calls.Load() != 0 {
				t.Fatalf("fallback runner called %d times", cap.calls.Load())
			}
			if rec.Code != tc.status || rec.Body.String() != "routed-body" {
				t.Fatalf("routed response changed: %d %q", rec.Code, rec.Body.String())
			}
		})
	}
}

func TestAssetFallbackKeepsRoutedAnswerWhenUnavailable(t *testing.T) {
	for _, tc := range []struct {
		name   string
		status int
		body   string
	}{
		{"no fallback 204", http.StatusNoContent, ""},
		{"runner error", http.StatusInternalServerError, "boom"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			srv, _ := startFallbackRunner(t, tc.status, nil, tc.body)
			route := skewRoute()
			h := testHandler(t, skewTable(route, upstreamHost(t, srv)))
			next, _ := htmlNext(http.StatusNotFound, map[string]string{
				"Content-Type": "text/plain",
				"X-Original":   "kept",
			}, "not found here", nil)
			rec := httptest.NewRecorder()
			req := assetRequest("myapp.example", route)
			req.Method = http.MethodGet
			req.URL.Path = "/assets/missing-000.js"
			if err := h.ServeHTTP(rec, req, next); err != nil {
				t.Fatalf("serve: %v", err)
			}
			if rec.Code != http.StatusNotFound || rec.Body.String() != "not found here" {
				t.Fatalf("routed answer lost: %d %q", rec.Code, rec.Body.String())
			}
			if rec.Header().Get("X-Original") != "kept" {
				t.Fatalf("routed headers lost: %v", rec.Header())
			}
			if rec.Header().Get(assetFallbackHeader) != "" {
				t.Fatalf("unexpected fallback header: %v", rec.Header())
			}
		})
	}
}

func TestAssetFallbackRefusesOversizedRunnerAnswer(t *testing.T) {
	srv, _ := startFallbackRunner(t, http.StatusOK, map[string]string{
		"Content-Type":      "application/javascript",
		"Content-Length":    strconv.Itoa(assetFallbackMaxBytes + 1),
		assetFallbackHeader: "dep-old",
	}, "")
	route := skewRoute()
	h := testHandler(t, skewTable(route, upstreamHost(t, srv)))
	next, _ := htmlNext(http.StatusNotFound, map[string]string{"X-Original": "kept"}, "not found", nil)
	rec := httptest.NewRecorder()
	req := assetRequest("myapp.example", route)
	req.Method = http.MethodGet
	req.URL.Path = "/assets/huge-abc123.js"
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusNotFound || rec.Body.String() != "not found" || rec.Header().Get("X-Original") != "kept" {
		t.Fatalf("oversized fallback replaced routed answer: %d %q %v", rec.Code, rec.Body.String(), rec.Header())
	}
}

func TestAssetFallbackSkipsNonMissResponsesAndNonAppRoutes(t *testing.T) {
	srv, cap := startFallbackRunner(t, http.StatusOK, map[string]string{
		"Content-Type":      "application/javascript",
		"Content-Length":    "3",
		assetFallbackHeader: "dep-old",
	}, "old")
	// A successful asset streams through untouched without a runner call.
	route := skewRoute()
	h := testHandler(t, skewTable(route, upstreamHost(t, srv)))
	next, _ := htmlNext(http.StatusOK, map[string]string{"Content-Type": "application/javascript"}, "fresh()", nil)
	rec := httptest.NewRecorder()
	req := assetRequest("myapp.example", route)
	req.Method = http.MethodGet
	req.URL.Path = "/assets/new-222.js"
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusOK || rec.Body.String() != "fresh()" || cap.calls.Load() != 0 {
		t.Fatalf("success path touched: %d %q calls=%d", rec.Code, rec.Body.String(), cap.calls.Load())
	}
	// API routes have no project asset fallback.
	apiRoute := Route{Kind: KindAPI, Upstream: "127.0.0.1:1", ProjectID: "proj-1"}
	h = testHandler(t, skewTable(apiRoute, upstreamHost(t, srv)))
	next, _ = htmlNext(http.StatusNotFound, nil, "nope", nil)
	rec = httptest.NewRecorder()
	req = requestWithVars("api.example")
	req.Method = http.MethodGet
	req.URL.Path = "/assets/old-111.js"
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusNotFound || cap.calls.Load() != 0 {
		t.Fatalf("api route fell back: %d calls=%d", rec.Code, cap.calls.Load())
	}
	// Parked environment hosts are never fallback candidates: they must not
	// resolve production's previous deployments.
	cap.calls.Store(0)
	parked := Route{
		Kind:      KindEnvPark,
		ProjectID: "proj-1",
		Upstream:  "127.0.0.1:1",
		Rewrite:   "/v1/edge/fallback",
	}
	h = testHandler(t, skewTable(parked, upstreamHost(t, srv)))
	next, called := htmlNext(http.StatusNotFound, nil, "parked", nil)
	rec = httptest.NewRecorder()
	req = assetRequest("myapp.example", parked)
	req.Method = http.MethodGet
	req.URL.Path = "/assets/prod-old.js"
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("serve parked: %v", err)
	}
	if !called.Load() || rec.Code != http.StatusNotFound || rec.Body.String() != "parked" || cap.calls.Load() != 0 {
		t.Fatalf("parked route fell back: called=%v status=%d body=%q calls=%d", called.Load(), rec.Code, rec.Body.String(), cap.calls.Load())
	}
}

func TestAssetFallbackSendsRouteKindAndEnvironment(t *testing.T) {
	srv, cap := startFallbackRunner(t, http.StatusOK, map[string]string{
		"Content-Type":      "application/javascript",
		"Content-Length":    "8",
		assetFallbackHeader: "dep-old",
	}, "chunk();")
	envRoute := Route{
		Kind:          KindEnv,
		ProjectID:     "proj-1",
		Upstream:      "127.0.0.1:20011",
		EnvironmentID: "env-42",
		Public:        true,
	}
	h := testHandler(t, skewTable(envRoute, upstreamHost(t, srv)))
	next, _ := htmlNext(http.StatusNotFound, nil, "not found", nil)
	rec := httptest.NewRecorder()
	req := assetRequest("myapp.example", envRoute)
	req.Method = http.MethodGet
	req.URL.Path = "/assets/env-old.js"
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("serve: %v", err)
	}
	if rec.Code != http.StatusOK || rec.Body.String() != "chunk();" {
		t.Fatalf("env fallback = %d %q", rec.Code, rec.Body.String())
	}
	if got, _ := cap.route.Load().(string); got != KindEnv {
		t.Fatalf("runner route kind = %q, want env", got)
	}
	if got, _ := cap.env.Load().(string); got != "env-42" {
		t.Fatalf("runner env = %q, want env-42", got)
	}
	if got, _ := cap.secret.Load().(string); got != testEdgeInternalSecret {
		t.Fatalf("runner secret = %q", got)
	}

	custom := skewRoute()
	custom.Kind = KindCustom
	h = testHandler(t, skewTable(custom, upstreamHost(t, srv)))
	next, _ = htmlNext(http.StatusNotFound, nil, "not found", nil)
	rec = httptest.NewRecorder()
	req = assetRequest("myapp.example", custom)
	req.Method = http.MethodGet
	req.URL.Path = "/assets/custom-old.js"
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("serve custom: %v", err)
	}
	if rec.Code != http.StatusOK {
		t.Fatalf("custom fallback = %d", rec.Code)
	}
	if got, _ := cap.route.Load().(string); got != KindCustom {
		t.Fatalf("runner route kind = %q, want custom", got)
	}
	if got, _ := cap.env.Load().(string); got != "" {
		t.Fatalf("custom route sent env = %q", got)
	}
}

func TestAssetFallbackPrivateOnGatedOrNonPublicEnv(t *testing.T) {
	srv, _ := startFallbackRunner(t, http.StatusOK, map[string]string{
		"Content-Type":      "application/javascript",
		"Content-Length":    "8",
		"Cache-Control":     "public, max-age=31536000, immutable",
		"X-Rule-Header":     "carried",
		assetFallbackHeader: "dep-old",
	}, "chunk();")
	cases := []struct {
		name     string
		route    Route
		wantCC   string
		wantRule bool
	}{
		{
			name: "gated env",
			route: Route{
				Kind: KindEnv, ProjectID: "proj-1", Upstream: "127.0.0.1:20011",
				EnvironmentID: "env-1", Gated: true, Public: false,
			},
			wantCC:   "private, max-age=31536000, immutable",
			wantRule: true,
		},
		{
			name: "non-public env under authz hook",
			route: Route{
				Kind: KindEnv, ProjectID: "proj-1", Upstream: "127.0.0.1:20011",
				EnvironmentID: "env-1", Gated: false, Public: false,
			},
			wantCC:   "private, max-age=31536000, immutable",
			wantRule: true,
		},
		{
			name: "public env",
			route: Route{
				Kind: KindEnv, ProjectID: "proj-1", Upstream: "127.0.0.1:20011",
				EnvironmentID: "env-1", Gated: false, Public: true,
			},
			wantCC:   "public, max-age=31536000, immutable",
			wantRule: true,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			h := testHandler(t, skewTable(tc.route, upstreamHost(t, srv)))
			next, _ := htmlNext(http.StatusNotFound, nil, "not found", nil)
			rec := httptest.NewRecorder()
			req := assetRequest("myapp.example", tc.route)
			req.Method = http.MethodGet
			req.URL.Path = "/assets/env-old.js"
			if err := h.ServeHTTP(rec, req, next); err != nil {
				t.Fatalf("serve: %v", err)
			}
			if rec.Code != http.StatusOK || rec.Body.String() != "chunk();" {
				t.Fatalf("fallback = %d %q", rec.Code, rec.Body.String())
			}
			if got := rec.Header().Get("Cache-Control"); got != tc.wantCC {
				t.Fatalf("cache-control = %q, want %q", got, tc.wantCC)
			}
			if got := rec.Header().Get("X-Content-Type-Options"); got != "nosniff" {
				t.Fatalf("nosniff = %q", got)
			}
			if tc.wantRule && rec.Header().Get("X-Rule-Header") != "carried" {
				t.Fatalf("rule header lost: %v", rec.Header())
			}
		})
	}
}

func TestAssetFallbackRetriesOnlyFleetUpstreamMisses(t *testing.T) {
	srv, cap := startFallbackRunner(t, http.StatusOK, map[string]string{
		"Content-Type":      "application/javascript",
		"Content-Length":    "8",
		assetFallbackHeader: "dep-old",
	}, "chunk();")
	route := skewRoute()
	h := testHandler(t, skewTable(route, upstreamHost(t, srv)))

	// A 404 from a gate hop carries the gate's upstream hostport, not the
	// route's fleet upstream, so the fallback never bypasses the gate.
	next, _ := htmlNext(http.StatusNotFound, map[string]string{"X-Gate": "denied"}, "gate miss", nil)
	rec := httptest.NewRecorder()
	req := assetRequestWithUpstream("myapp.example", "127.0.0.1:8080")
	req.Method = http.MethodGet
	req.URL.Path = "/assets/main-old.js"
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("serve gate hop: %v", err)
	}
	if rec.Code != http.StatusNotFound || rec.Body.String() != "gate miss" || rec.Header().Get("X-Gate") != "denied" {
		t.Fatalf("gate hop response replaced: %d %q %v", rec.Code, rec.Body.String(), rec.Header())
	}
	if cap.calls.Load() != 0 {
		t.Fatalf("gate hop triggered fallback: calls=%d", cap.calls.Load())
	}

	// No upstream marker at all fails closed (never retry).
	next, _ = htmlNext(http.StatusNotFound, nil, "no marker", nil)
	rec = httptest.NewRecorder()
	req = requestWithVars("myapp.example")
	req.Method = http.MethodGet
	req.URL.Path = "/assets/main-old.js"
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("serve no marker: %v", err)
	}
	if rec.Code != http.StatusNotFound || rec.Body.String() != "no marker" || cap.calls.Load() != 0 {
		t.Fatalf("unmarked miss fell back: %d %q calls=%d", rec.Code, rec.Body.String(), cap.calls.Load())
	}
}

func TestPlatformProxyBlocksEdgeControlPathsAndStripsForgedHeaders(t *testing.T) {
	table := &Table{
		Generation:         1,
		EdgeInternalSecret: testEdgeInternalSecret,
		Exact: map[string]Route{
			"api.example":   {Kind: KindAPI, Upstream: "127.0.0.1:8080"},
			"myapp.example": {Kind: KindTenant, ProjectID: "proj-1", Upstream: "127.0.0.1:20011"},
		},
	}
	h := testHandler(t, table)
	var seen atomic.Pointer[http.Header]
	var called atomic.Int32
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		called.Add(1)
		headers := r.Header.Clone()
		seen.Store(&headers)
		w.WriteHeader(http.StatusOK)
		return nil
	})
	forged := map[string]string{
		accessProjectInputHeader: "forged-project",
		assetProjectHeader:       "victim",
		assetEnvHeader:           "victim-env",
		assetRouteHeader:         "env",
		beaconProjectHeader:      "victim",
		beaconEnvHeader:          "victim-env",
		edgeSecretHeader:         "forged-secret",
	}

	// Platform proxy hosts answer 404 for every /v1/edge/* control path and
	// never reach the upstream.
	for _, path := range []string{"/v1/edge/asset-fallback", "/v1/edge/beacon", "/v1/edge/env-gate"} {
		called.Store(0)
		seen.Store(nil)
		rec := httptest.NewRecorder()
		req := requestWithVars("api.example")
		req.Method = http.MethodGet
		req.URL.Path = path
		for k, v := range forged {
			req.Header.Set(k, v)
		}
		if err := h.ServeHTTP(rec, req, next); err != nil {
			t.Fatalf("serve %s: %v", path, err)
		}
		if rec.Code != http.StatusNotFound || called.Load() != 0 || seen.Load() != nil {
			t.Fatalf("%s reached upstream: status=%d called=%d", path, rec.Code, called.Load())
		}
	}

	// Ordinary platform proxy requests still work, with every forged trusted
	// header removed before the upstream sees the request.
	called.Store(0)
	rec := httptest.NewRecorder()
	req := requestWithVars("api.example")
	req.Method = http.MethodGet
	req.URL.Path = "/v1/projects"
	for k, v := range forged {
		req.Header.Set(k, v)
	}
	req.Header.Set("X-Keep", "yes")
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("serve api path: %v", err)
	}
	if rec.Code != http.StatusOK || called.Load() != 1 || seen.Load() == nil {
		t.Fatalf("api route did not reach upstream: status=%d called=%d", rec.Code, called.Load())
	}
	got := *seen.Load()
	for name := range forged {
		if v := got.Get(name); v != "" {
			t.Fatalf("forged header %s reached upstream: %q", name, v)
		}
	}
	if got.Get("X-Keep") != "yes" {
		t.Fatalf("ordinary header lost: %v", got)
	}
}

func TestAssetFallbackRunnerUpstreamValidation(t *testing.T) {
	bad := &Table{RunnerUpstream: "10.0.0.1:8080", Exact: map[string]Route{}}
	if err := bad.Validate(); err == nil {
		t.Fatal("non-loopback runner_upstream accepted")
	}
	ok := &Table{RunnerUpstream: "127.0.0.1:8080", Exact: map[string]Route{}}
	if err := ok.Validate(); err != nil {
		t.Fatalf("loopback runner_upstream refused: %v", err)
	}
	badSecret := &Table{EdgeInternalSecret: "a\nb", Exact: map[string]Route{}}
	if err := badSecret.Validate(); err == nil {
		t.Fatal("newline in edge_internal_secret accepted")
	}
}

// The writer must not swallow an upstream error handler's write or emit a
// fallback for a non-404 response with an HTML content type on an asset
// path when the request is not eligible.
func TestAssetFallbackEligiblePathShape(t *testing.T) {
	for _, tc := range []struct {
		path string
		want bool
	}{
		{"/assets/main-abc.js", true},
		{"/assets/logo-abc.png", true},
		{"/assets/thing", false},
		{"/assets/frame.html", false},
		{"/assets/frame.HTM", false},
		{"/", false},
	} {
		if got := isHashedAssetPath(tc.path); got != tc.want {
			t.Errorf("isHashedAssetPath(%q) = %v, want %v", tc.path, got, tc.want)
		}
	}
}
