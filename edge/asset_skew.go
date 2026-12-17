// Hashed-asset fallback across deployments (Void design doc 0096).
//
// After a cutover a page loaded before it requests old content-addressed
// chunks the new deployment does not carry. On an app route, a GET/HEAD for
// an extension-bearing, non-HTML asset path whose routed answer is a 404 or
// the not-found HTML shell is retried once against the runner's loopback
// endpoint. The runner serves the exact old path from an eligible recent
// deployment of the same target when the old manifest proves its hash and
// marks it immutable; otherwise it answers 204 and the routed response is
// written unchanged. HTML documents and navigation requests never fall back.
package edge

import (
	"bytes"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"
)

const (
	// assetFallbackTimeout bounds the runner lookup; a timeout never
	// worsens the routed response.
	assetFallbackTimeout = time.Second
	// assetFallbackMaxBuffer bounds the routed HTML shell body held while
	// the fallback lookup runs. A larger body streams through unchanged.
	assetFallbackMaxBuffer = 1 << 20
	// assetFallbackMaxBytes bounds the fallback asset body before it is
	// committed to the client (the runner cas cap is 64 MiB).
	assetFallbackMaxBytes = 64*1024*1024 + 1
	// assetFallbackHeader names the previous deployment that answered.
	assetFallbackHeader = "X-Noite-Asset-Fallback"
	assetFallbackPath   = "/v1/edge/asset-fallback"
	assetProjectHeader  = "X-Noite-Asset-Project"
	assetEnvHeader      = "X-Noite-Asset-Env"
)

// assetFallbackClient talks to the runner over loopback only: no proxy
// environment, no redirect following, no automatic decompression.
var assetFallbackClient = &http.Client{
	Transport: &http.Transport{Proxy: nil, DisableCompression: true},
	Timeout:   assetFallbackTimeout,
	CheckRedirect: func(*http.Request, []*http.Request) error {
		return http.ErrUseLastResponse
	},
}

// assetSkewCandidate reports whether a request may attempt a fallback:
// app-shaped route with a project id, GET or HEAD, non-navigation request,
// and an extension-bearing path that is not an HTML document.
func assetSkewCandidate(r *http.Request, route Route, runnerUpstream string) bool {
	if runnerUpstream == "" || route.ProjectID == "" || !route.mode().appShape() {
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
// retries a 404/HTML-shell answer against the runner and otherwise keeps
// the routed response verbatim.
func wrapAssetSkew(w http.ResponseWriter, r *http.Request, route Route, runnerUpstream string) http.ResponseWriter {
	if !assetSkewCandidate(r, route, runnerUpstream) {
		return w
	}
	return &assetSkewWriter{
		w:        w,
		req:      r,
		route:    route,
		upstream: runnerUpstream,
		header:   make(http.Header),
	}
}

type assetSkewWriter struct {
	w        http.ResponseWriter
	req      *http.Request
	route    Route
	upstream string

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
	if body, header, ok := a.fetchFallback(); ok {
		if header.contentType != "" {
			a.w.Header().Set("Content-Type", header.contentType)
		}
		a.w.Header().Set("Cache-Control", "public, max-age=31536000, immutable")
		a.w.Header().Set(assetFallbackHeader, header.deploymentID)
		a.w.Header().Set("Content-Length", strconv.Itoa(header.length))
		a.w.WriteHeader(http.StatusOK)
		if a.req.Method != http.MethodHead {
			_, _ = a.w.Write(body)
		}
		return
	}
	a.flushOriginal()
}

type assetFallbackResponse struct {
	contentType  string
	deploymentID string
	length       int
}

// fetchFallback asks the runner for the old asset. Returns the bytes and
// response metadata only for a complete 200 answer; everything else (204,
// error, timeout, oversized body) reports no fallback so the routed answer
// stands.
func (a *assetSkewWriter) fetchFallback() (body []byte, header assetFallbackResponse, ok bool) {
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
		return nil, header, false
	}
	req.Header.Set(assetProjectHeader, a.route.ProjectID)
	if a.route.EnvironmentID != "" {
		req.Header.Set(assetEnvHeader, a.route.EnvironmentID)
	}
	resp, err := assetFallbackClient.Do(req)
	if err != nil {
		return nil, header, false
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
		return nil, header, false
	}
	body, err = io.ReadAll(io.LimitReader(resp.Body, assetFallbackMaxBytes))
	if err != nil || len(body) >= assetFallbackMaxBytes {
		return nil, header, false
	}
	header.deploymentID = resp.Header.Get(assetFallbackHeader)
	if header.deploymentID == "" {
		return nil, header, false
	}
	header.contentType = resp.Header.Get("Content-Type")
	header.length = len(body)
	if raw := resp.Header.Get("Content-Length"); raw != "" {
		if parsed, err := strconv.Atoi(raw); err == nil && parsed >= 0 {
			header.length = parsed
		}
	}
	return body, header, true
}
