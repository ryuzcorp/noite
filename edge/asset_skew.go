// Hashed-asset fallback across deployments (Void design doc 0096).
//
// After a cutover a page loaded before it requests old content-addressed
// chunks the new deployment does not carry. On an app route, a GET/HEAD for
// an extension-bearing, non-HTML asset path whose fleet upstream answered
// with a 404 or the not-found HTML shell is retried once against the
// runner's loopback endpoint. The runner serves the exact old path from an
// eligible recent deployment of the same target when the old manifest proves
// its hash and marks it immutable; otherwise it answers 204 and the routed
// response is written unchanged. HTML documents and navigation requests never
// fall back.
package edge

import (
	"bytes"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"

	"github.com/caddyserver/caddy/v2"
)

const (
	// assetFallbackTimeout bounds the runner lookup headers and waiting for a
	// concurrency slot; the body itself streams with the size cap below.
	assetFallbackTimeout = 2 * time.Second
	// assetFallbackMaxBuffer bounds the routed HTML shell body held while
	// the fallback lookup runs. A larger body streams through unchanged.
	assetFallbackMaxBuffer = 1 << 20
	// assetFallbackMaxBytes bounds the fallback asset body (matches the
	// runner's MAX_FALLBACK_BYTES; larger entries are refused before reading).
	assetFallbackMaxBytes = 4 * 1024 * 1024
	// assetFallbackConcurrency bounds concurrent fallback lookups this edge
	// process performs; excess requests keep the routed answer immediately.
	assetFallbackConcurrency = 32
	// assetFallbackHeader names the previous deployment that answered.
	assetFallbackHeader = "X-Noite-Asset-Fallback"
	assetFallbackPath   = "/v1/edge/asset-fallback"
	assetProjectHeader  = "X-Noite-Asset-Project"
	assetEnvHeader      = "X-Noite-Asset-Env"
	assetRouteHeader    = "X-Noite-Asset-Route"
	// edgeSecretHeader carries the boot-random edge-to-runner secret.
	edgeSecretHeader = "X-Noite-Edge-Secret"
)

// assetFallbackSlots bounds concurrent fallback lookups without an unbounded
// goroutine pileup.
var assetFallbackSlots = make(chan struct{}, assetFallbackConcurrency)

// assetFallbackClient talks to the runner over loopback only: no proxy
// environment, no redirect following, no automatic decompression. The
// response-header timeout bounds the lookup while the body streams once a 200
// arrives.
var assetFallbackClient = &http.Client{
	Transport: &http.Transport{
		Proxy:                 nil,
		DisableCompression:    true,
		ResponseHeaderTimeout: assetFallbackTimeout,
	},
	CheckRedirect: func(*http.Request, []*http.Request) error {
		return http.ErrUseLastResponse
	},
}

// assetSkewCandidate reports whether a request may attempt a fallback:
// fleet or live-env route with a project id, GET or HEAD, non-navigation
// request, and an extension-bearing path that is not an HTML document.
// Parked preview hosts are never candidates.
func assetSkewCandidate(r *http.Request, route Route, runnerUpstream string) bool {
	if runnerUpstream == "" || route.ProjectID == "" {
		return false
	}
	shape := route.mode().shape
	if shape != ShapeFleet && shape != ShapeEnv {
		return false
	}
	if shape == ShapeEnv && route.EnvironmentID == "" {
		return false
	}
	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		return false
	}
	if isNavigationRequest(r) || !isHashedAssetPath(r.URL.Path) {
		return false
	}
	return true
}

// isNavigationRequest refuses HTML/navigation requests: a document load must
// always come from the routed deployment, never an old asset.
func isNavigationRequest(r *http.Request) bool {
	mode := strings.ToLower(strings.TrimSpace(r.Header.Get("Sec-Fetch-Mode")))
	if mode == "navigate" {
		return true
	}
	switch strings.ToLower(strings.TrimSpace(r.Header.Get("Sec-Fetch-Dest"))) {
	case "document", "iframe", "frame":
		return true
	}
	return strings.Contains(strings.ToLower(r.Header.Get("Accept")), "text/html")
}

// isHashedAssetPath accepts the immutable-looking asset paths: a filename
// with an extension that is not an HTML document. The runner additionally
// requires the active deployment's hashedAssetsPrefix and its old manifest's
// immutableFiles provenance (Void's dispatch rule).
func isHashedAssetPath(path string) bool {
	if !strings.HasPrefix(path, "/") {
		return false
	}
	name := path
	if i := strings.LastIndexByte(name, '/'); i >= 0 {
		name = name[i+1:]
	}
	dot := strings.LastIndexByte(name, '.')
	if dot < 0 || dot == len(name)-1 {
		return false
	}
	switch strings.ToLower(name[dot:]) {
	case ".html", ".htm":
		return false
	}
	return true
}

// wrapAssetSkew returns w unchanged for non-candidates, or a writer that
// retries a fleet 404/HTML-shell answer against the runner and otherwise
// keeps the routed response verbatim.
func wrapAssetSkew(w http.ResponseWriter, r *http.Request, route Route, runnerUpstream, edgeSecret string) http.ResponseWriter {
	if !assetSkewCandidate(r, route, runnerUpstream) {
		return w
	}
	return &assetSkewWriter{
		w:        w,
		req:      r,
		route:    route,
		upstream: runnerUpstream,
		secret:   edgeSecret,
		header:   make(http.Header),
	}
}

type assetSkewWriter struct {
	w        http.ResponseWriter
	req      *http.Request
	route    Route
	upstream string
	secret   string

	header      http.Header
	status      int
	wroteHeader bool
	buffering   bool
	flushed     bool
	buf         bytes.Buffer
	finished    bool
}

func (a *assetSkewWriter) Header() http.Header { return a.header }

func (a *assetSkewWriter) Unwrap() http.ResponseWriter { return a.w }

func (a *assetSkewWriter) Flush() {
	if a.buffering && !a.flushed {
		// Hold the candidate miss (404 or HTML shell) until finish can try the
		// fallback. Caddy's reverse_proxy flushes streamed responses; flushing
		// here would commit the miss before the lookup runs. An oversized body
		// flushes from Write once it passes the buffer bound.
		return
	}
	if f, ok := a.w.(http.Flusher); ok {
		f.Flush()
	}
}

func (a *assetSkewWriter) WriteHeader(status int) {
	if a.wroteHeader {
		return
	}
	a.wroteHeader = true
	a.status = status
	if status == http.StatusNotFound || (status == http.StatusOK && isHTMLResponseHeader(a.header)) {
		a.buffering = true
		return
	}
	a.flushOriginal()
}

func (a *assetSkewWriter) Write(p []byte) (int, error) {
	if !a.wroteHeader {
		a.WriteHeader(http.StatusOK)
	}
	if a.buffering && !a.flushed {
		if a.buf.Len()+len(p) <= assetFallbackMaxBuffer {
			return a.buf.Write(p)
		}
		// The body is too large to be a not-found shell: stream the routed
		// answer unchanged.
		a.flushOriginal()
		n, err := a.w.Write(p)
		return n, err
	}
	return a.w.Write(p)
}

func isHTMLResponseHeader(h http.Header) bool {
	ct := h.Get("Content-Type")
	if i := strings.IndexByte(ct, ';'); i >= 0 {
		ct = ct[:i]
	}
	return strings.TrimSpace(strings.ToLower(ct)) == "text/html"
}

// flushOriginal commits the routed response headers and status to the
// underlying writer. Buffered bytes (if any) are written before any later
// streaming Write.
func (a *assetSkewWriter) flushOriginal() {
	if a.flushed {
		return
	}
	a.flushed = true
	for name, values := range a.header {
		for _, value := range values {
			a.w.Header().Add(name, value)
		}
	}
	a.w.WriteHeader(a.status)
	if a.buf.Len() > 0 {
		_, _ = a.w.Write(a.buf.Bytes())
		a.buf.Reset()
	}
}

// fleetMiss reports whether this request's response actually came from the
// route's fleet upstream. A gate/hook hop (forward_auth) can answer 404 without
// ever reaching the fleet; those responses must never trigger a fallback.
func (a *assetSkewWriter) fleetMiss() bool {
	repl, ok := a.req.Context().Value(caddy.ReplacerCtxKey).(*caddy.Replacer)
	if !ok || repl == nil {
		return false
	}
	upstream, _ := repl.GetString("http.reverse_proxy.upstream.hostport")
	return upstream != "" && upstream == a.route.Upstream
}

// finish is called once the downstream handler returned. While the routed
// answer is buffered it tries the runner fallback; on any failure or 204 it
// writes the original response unchanged.
func (a *assetSkewWriter) finish() {
	if a.finished {
		return
	}
	a.finished = true
	if !a.buffering || a.flushed || !a.wroteHeader {
		return
	}
	if a.fleetMiss() && a.writeFallback() {
		return
	}
	a.flushOriginal()
}

// writeFallback asks the runner for the old asset and streams a 200 answer
// using the runner's Content-Length. Everything else (204, error, timeout,
// oversized/missing length) reports false so the routed answer stands.
func (a *assetSkewWriter) writeFallback() bool {
	select {
	case assetFallbackSlots <- struct{}{}:
		defer func() { <-assetFallbackSlots }()
	case <-a.req.Context().Done():
		return false
	case <-time.After(assetFallbackTimeout):
		return false
	}
	resp, ok := a.fetchFallbackResponse()
	if !ok {
		return false
	}
	defer resp.Body.Close()
	deploymentID := resp.Header.Get(assetFallbackHeader)
	if deploymentID == "" {
		return false
	}
	length := resp.ContentLength
	if length < 0 {
		raw := resp.Header.Get("Content-Length")
		parsed, err := strconv.ParseInt(raw, 10, 64)
		if err != nil {
			return false
		}
		length = parsed
	}
	if length < 0 || length > assetFallbackMaxBytes {
		return false
	}
	dst := a.w.Header()
	for name, values := range resp.Header {
		if !copyableFallbackHeader(name) {
			continue
		}
		for _, value := range values {
			dst.Add(name, value)
		}
	}
	dst.Set(assetFallbackHeader, deploymentID)
	dst.Set("Content-Length", strconv.FormatInt(length, 10))
	dst.Set("X-Content-Type-Options", "nosniff")
	if privateFallbackCache(a.route) {
		cc := dst.Get("Cache-Control")
		if cc == "" {
			dst.Set("Cache-Control", "private, max-age=31536000, immutable")
		} else if rewritten, ok := privateCacheControl(cc); ok {
			dst.Set("Cache-Control", rewritten)
		}
	}
	a.w.WriteHeader(http.StatusOK)
	if a.req.Method != http.MethodHead {
		_, _ = io.Copy(a.w, resp.Body)
	}
	return true
}

func privateFallbackCache(route Route) bool {
	return route.Gated || (route.Kind == KindEnv && !route.Public)
}

// privateCacheControl turns a cache-control value's `public` directive into
// `private`, keeping every other directive. Non-public policies (for example
// `no-store` from an old header rule) are left untouched.
func privateCacheControl(value string) (string, bool) {
	parts := strings.Split(value, ",")
	changed := false
	for i, part := range parts {
		trimmed := strings.TrimSpace(part)
		if strings.EqualFold(trimmed, "public") {
			parts[i] = strings.Replace(part, trimmed, "private", 1)
			changed = true
		}
	}
	return strings.Join(parts, ","), changed
}

func copyableFallbackHeader(name string) bool {
	switch strings.ToLower(name) {
	case "connection", "keep-alive", "proxy-authenticate", "proxy-authorization",
		"te", "trailer", "transfer-encoding", "upgrade", "content-length",
		"x-content-type-options", strings.ToLower(assetFallbackHeader),
		strings.ToLower(edgeSecretHeader), strings.ToLower(assetProjectHeader),
		strings.ToLower(assetEnvHeader), strings.ToLower(assetRouteHeader):
		return false
	}
	return true
}

func (a *assetSkewWriter) fetchFallbackResponse() (*http.Response, bool) {
	query := url.Values{}
	query.Set("path", a.req.URL.EscapedPath())
	method := http.MethodGet
	if a.req.Method == http.MethodHead {
		method = http.MethodHead
		query.Set("head", "1")
	}
	target := "http://" + a.upstream + assetFallbackPath + "?" + query.Encode()
	req, err := http.NewRequestWithContext(a.req.Context(), method, target, nil)
	if err != nil {
		return nil, false
	}
	req.Header.Set(assetProjectHeader, a.route.ProjectID)
	req.Header.Set(assetRouteHeader, a.route.Kind)
	if a.route.Kind == KindEnv && a.route.EnvironmentID != "" {
		req.Header.Set(assetEnvHeader, a.route.EnvironmentID)
	}
	req.Header.Set(edgeSecretHeader, a.secret)
	resp, err := assetFallbackClient.Do(req)
	if err != nil {
		return nil, false
	}
	if resp.StatusCode != http.StatusOK {
		_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
		_ = resp.Body.Close()
		return nil, false
	}
	return resp, true
}
