package edge

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

type skewCapture struct {
	calls  atomic.Int32
	path   atomic.Value
	query  atomic.Value
	proj   atomic.Value
	env    atomic.Value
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

func TestAssetFallbackServesOldChunkAndHeader(t *testing.T) {
	srv, cap := startFallbackRunner(t, http.StatusOK, map[string]string{
		"Content-Type":      "text/javascript; charset=utf-8",
		assetFallbackHeader: "dep-old",
		"Cache-Control":     "public, max-age=31536000, immutable",
		"Content-Length":    "9",
	}, "old asset")
	h := testHandler(t, skewTable(skewRoute(), upstreamHost(t, srv)))
	next, called := htmlNext(http.StatusNotFound, nil, "not found", nil)
	rec := httptest.NewRecorder()
	req := requestWithVars("myapp.example")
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
	if got, _ := cap.query.Load().(string); !strings.Contains(got, "path=%2Fassets%2Fmain-old111.js") {
		t.Fatalf("runner query = %q", got)
	}
}

func TestAssetFallbackSurvivesReverseProxyFlush(t *testing.T) {
	srv, _ := startFallbackRunner(t, http.StatusOK, map[string]string{
		"Content-Type":      "application/javascript",
		assetFallbackHeader: "dep-old",
	}, "chunk();")
	h := testHandler(t, skewTable(skewRoute(), upstreamHost(t, srv)))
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
	req := requestWithVars("myapp.example")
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
		assetFallbackHeader: "dep-old",
	}, "chunk();")
	h := testHandler(t, skewTable(skewRoute(), upstreamHost(t, srv)))
	next, _ := htmlNext(http.StatusOK, map[string]string{"Content-Type": "text/html; charset=utf-8"}, "<!doctype html>shell", nil)
	rec := httptest.NewRecorder()
	req := requestWithVars("myapp.example")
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
	h := testHandler(t, skewTable(skewRoute(), upstreamHost(t, srv)))
	next, _ := htmlNext(http.StatusNotFound, nil, "", nil)
	rec := httptest.NewRecorder()
	req := requestWithVars("myapp.example")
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
		assetFallbackHeader: "dep-old",
	}, "old")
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
			h := testHandler(t, skewTable(skewRoute(), upstreamHost(t, srv)))
			headers := map[string]string{}
			if tc.respCT != "" {
				headers["Content-Type"] = tc.respCT
			}
			next, _ := htmlNext(tc.status, headers, "routed-body", nil)
			rec := httptest.NewRecorder()
			req := requestWithVars("myapp.example")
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
			h := testHandler(t, skewTable(skewRoute(), upstreamHost(t, srv)))
			next, _ := htmlNext(http.StatusNotFound, map[string]string{
				"Content-Type": "text/plain",
				"X-Original":   "kept",
			}, "not found here", nil)
			rec := httptest.NewRecorder()
			req := requestWithVars("myapp.example")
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

func TestAssetFallbackSkipsNonMissResponsesAndNonAppRoutes(t *testing.T) {
	srv, cap := startFallbackRunner(t, http.StatusOK, map[string]string{
		"Content-Type":      "application/javascript",
		assetFallbackHeader: "dep-old",
	}, "old")
	// A successful asset streams through untouched without a runner call.
	h := testHandler(t, skewTable(skewRoute(), upstreamHost(t, srv)))
	next, _ := htmlNext(http.StatusOK, map[string]string{"Content-Type": "application/javascript"}, "fresh()", nil)
	rec := httptest.NewRecorder()
	req := requestWithVars("myapp.example")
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
