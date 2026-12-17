// Request-path integration for the Void ISR edge cache: cache lookup/serve,
// response capture on miss, stale-while-revalidate background refresh, and
// the loopback purge route used by the runner's revalidate endpoint.
package edge

import (
	"bytes"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"sync/atomic"
	"time"

	"github.com/caddyserver/caddy/v2"
	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

const clientRevalidateCacheControl = "public, max-age=0, must-revalidate"

// Process-wide capture byte budget: in-flight ISR response captures share this
// bound; once exhausted (or an entry would exceed the per-entry cap) the
// response passes through instead of being buffered. Tests override these.
var (
	isrCaptureBudgetLimit int64 = 32 << 20
	isrCaptureBudgetUsed  atomic.Int64
)

func reserveISRCapture(n int64) bool {
	if n <= 0 {
		return true
	}
	for {
		used := isrCaptureBudgetUsed.Load()
		if used+n > isrCaptureBudgetLimit {
			return false
		}
		if isrCaptureBudgetUsed.CompareAndSwap(used, used+n) {
			return true
		}
	}
}

func releaseISRCapture(n int64) {
	if n > 0 {
		isrCaptureBudgetUsed.Add(-n)
	}
}

type isrRequest struct {
	route          Route
	table          *Table
	policy         *ISRPolicy
	host           string
	scheme         string
	pathname       string
	normalizedPath string
	projectID      string
	deploymentID   string
	variantURL     string
	htmlKey        string
	jsonKey        string
	fingerprint    string
	ttl            int
	isPages        bool
	unlisted       bool
	// refresh request parts, captured before any goroutine starts.
	refreshPath  string
	refreshQuery string
	reqHeaders   http.Header
}

// prepareISR returns nil when the request must bypass the ISR ladder.
func prepareISR(r *http.Request, route Route, table *Table, hookActive, lookAdmitted, recorder, credentialBypass bool) *isrRequest {
	policy := route.ISR
	if policy == nil || !policy.SSR || !policy.hasRevalidateConfig() {
		return nil
	}
	if hookActive || route.Protected || route.Gated || lookAdmitted || recorder {
		return nil
	}
	if r.Method != http.MethodGet || isUpgradeRequest(r) {
		return nil
	}
	// The cache key and the worker's rendered origin use the exact Host. A
	// port, mixed case or trailing dot would diverge from the normalized key.
	if r.Host == "" || r.Host != normalizeHost(r.Host) {
		return nil
	}
	headers := r.Header
	if hasHeaderFold(headers, "Range") || credentialBypass || shouldBypassIsrHeaders(headers) {
		return nil
	}
	pathname := r.URL.EscapedPath()
	if pathname == "" {
		pathname = "/"
	}
	if pathname == "/__void" || strings.HasPrefix(pathname, "/__void/") {
		return nil
	}
	isPages := hasHeaderFold(headers, pagesHeader)
	if isPages && headerValue(headers, pagesVersionHeader) != pagesProtocolVersion {
		return nil
	}
	if policy.ManifestType == "framework" && !isFrameworkDocumentRequest(r.Method, pathname, headers) {
		return nil
	}
	if !policy.isIsrEligiblePath(pathname) {
		return nil
	}
	ttl := policy.resolvePageTTL(pathname)
	if ttl <= 0 {
		return nil
	}
	host := normalizeHost(r.Host)
	deploymentID := policy.DeploymentID
	if deploymentID == "" {
		deploymentID = "legacy"
	}
	projectID := route.ProjectID
	fingerprint := routeFingerprint(route, table.CookiePrefix)
	allowlist := policy.QueryAllowlist
	unlisted := hasUnlistedQueryParams(r.URL.RawQuery, pathname, allowlist)
	scheme := "http"
	if r.TLS != nil {
		scheme = "https"
	}
	variantFull := buildVariantOriginalURL(scheme, host, pathname, r.URL.RawQuery, allowlist)
	variantURL := ""
	if parsed, err := url.Parse(variantFull); err == nil && parsed.RawQuery != "" {
		variantURL = variantFull
	}
	hashVariant := variantURL
	htmlKey := isrEntryKey(projectID, deploymentID, host, pathname, hashVariant, "html")
	jsonKey := isrEntryKey(projectID, deploymentID, host, pathname, hashVariant, "json")

	refreshPath := pathname
	refreshQuery := r.URL.RawQuery
	if unlisted {
		if variantURL != "" {
			if parsed, err := url.Parse(variantURL); err == nil {
				refreshQuery = parsed.RawQuery
			} else {
				refreshQuery = ""
			}
		} else {
			refreshQuery = ""
		}
	}
	// Background refreshes replay an allowlist of harmless negotiation headers
	// only. Client forwarding, trace, credential and identity headers must
	// never reach the worker from a refresh (a visitor could otherwise poison
	// every visitor's cached page).
	reqHeaders := make(http.Header)
	for _, name := range []string{"Accept", "Accept-Language", "User-Agent"} {
		for _, value := range headerValues(r.Header, name) {
			reqHeaders.Add(name, value)
		}
	}
	return &isrRequest{
		route:          route,
		table:          table,
		policy:         policy,
		host:           host,
		scheme:         scheme,
		pathname:       pathname,
		normalizedPath: normalizeIsrPath(pathname),
		projectID:      projectID,
		deploymentID:   deploymentID,
		variantURL:     variantURL,
		htmlKey:        htmlKey,
		jsonKey:        jsonKey,
		fingerprint:    fingerprint,
		ttl:            ttl,
		isPages:        isPages,
		unlisted:       unlisted,
		refreshPath:    refreshPath,
		refreshQuery:   refreshQuery,
		reqHeaders:     reqHeaders,
	}
}

func isrStoreFromShared() *isrCache {
	shared.mu.Lock()
	cache := shared.isr
	shared.mu.Unlock()
	if cache == nil {
		cache = newISRCache(defaultISRLimits())
	}
	return cache
}

// entryAdmissible checks the policy marker, CSP-nonce exclusion and route
// fingerprint. A false deleteIt marks an entry that must be dropped.
func entryAdmissible(entry *isrEntry, wantKind, wantPolicy, wantVariantURL, fingerprint string) (ok bool, deleteIt bool) {
	if entry == nil || entry.kind != wantKind {
		return false, false
	}
	if entry.variantURL != wantVariantURL {
		// A key-hash collision (or an entry written under a different variant)
		// must never be served to this variant.
		return false, false
	}
	if entry.fingerprint != fingerprint {
		return false, true
	}
	if entry.headerValue(sharedCachePolicyHeader) != wantPolicy {
		return false, true
	}
	if usesCspNonce(entry.headers) {
		return false, true
	}
	return true, false
}

func cloneHeaders(src http.Header) http.Header {
	out := make(http.Header, len(src))
	for name, values := range src {
		copied := make([]string, len(values))
		copy(copied, values)
		out[name] = copied
	}
	return out
}

// deserializeHeaders removes ISR-managed and private headers from a response
// before storing it (core.ts serializeHeaders).
func serializeHeaders(raw http.Header, policyMarker string) http.Header {
	out := make(http.Header)
	for name, values := range raw {
		switch strings.ToLower(name) {
		case "cache-control", "x-isr-cache", "x-void-page-data", "set-cookie", sharedCachePolicyHeader:
			continue
		}
		for _, value := range values {
			out.Add(name, value)
		}
	}
	out.Set(sharedCachePolicyHeader, policyMarker)
	return out
}

func jsonResponseHeaders(ttl int, state, build, policyMarker string) http.Header {
	h := make(http.Header)
	h.Set("Content-Type", "application/json")
	h.Set(pagesHeader, "true")
	h.Set(pagesVersionHeader, pagesProtocolVersion)
	if build != "" {
		h.Set(pagesBuildHeader, build)
	}
	h.Set("Vary", "X-VoidPages, X-VoidPages-Version")
	h.Set("Cache-Control", fmt.Sprintf("public, s-maxage=%d, max-age=0, must-revalidate", ttl))
	h.Set(isrCacheHeader, state)
	h.Set(sharedCachePolicyHeader, policyMarker)
	return h
}

func pageDataFromResponse(headers http.Header, body []byte) string {
	if raw := headers.Get(pagesPageDataHeader); raw != "" {
		if normalized := normalizePageDataForJsonCache(raw); normalized != "" {
			return normalized
		}
		return ""
	}
	return extractPageDataFromBytes(body)
}

func (isr *isrRequest) makeHTMLEntry(status int, headers http.Header, body []byte, ttl int, now time.Time) *isrEntry {
	stored := serializeHeaders(headers, sharedCachePolicyVersion)
	return &isrEntry{
		key:            isr.htmlKey,
		projectID:      isr.projectID,
		deploymentID:   isr.deploymentID,
		host:           isr.host,
		normalizedPath: isr.normalizedPath,
		variantURL:     isr.variantURL,
		kind:           "html",
		status:         status,
		headers:        stored,
		body:           body,
		createdAt:      now,
		ttl:            ttl,
		fingerprint:    isr.fingerprint,
	}
}

func (isr *isrRequest) makeJSONEntry(pageData string, ttl int, build string, now time.Time) *isrEntry {
	return &isrEntry{
		key:            isr.jsonKey,
		projectID:      isr.projectID,
		deploymentID:   isr.deploymentID,
		host:           isr.host,
		normalizedPath: isr.normalizedPath,
		variantURL:     isr.variantURL,
		kind:           "json",
		status:         http.StatusOK,
		headers:        jsonResponseHeaders(ttl, "HIT", build, pagesJSONPolicyVersion),
		body:           []byte(pageData),
		createdAt:      now,
		ttl:            ttl,
		fingerprint:    isr.fingerprint,
	}
}

func (isr *isrRequest) storeHTMLAndJSON(cache *isrCache, status int, headers http.Header, body []byte, ttl int, now time.Time) {
	cache.put(isr.makeHTMLEntry(status, headers, body, ttl, now))
	pageData := pageDataFromResponse(headers, body)
	build := headers.Get(pagesBuildHeader)
	if pageData != "" {
		cache.put(isr.makeJSONEntry(pageData, ttl, build, now))
	} else {
		cache.delete(isr.jsonKey)
	}
}

func (isr *isrRequest) evictSharedEntry(cache *isrCache) {
	cache.delete(isr.htmlKey)
	cache.delete(isr.jsonKey)
}

func (isr *isrRequest) isStorable(status int, headers http.Header, ttl int) bool {
	if ttl <= 0 || !isSharedCacheable(status, headers) || isEventStreamHeaders(headers) || isAPIPath(isr.pathname) ||
		hasHeaderPresent(headers, assetFallbackHeader) {
		return false
	}
	if isr.policy.ManifestType == "framework" && !isHtmlHeaders(headers) {
		return false
	}
	return true
}

func (isr *isrRequest) isAuthoritativeOptOut(status int, headers http.Header, ttl int) bool {
	if status != http.StatusOK || isAPIPath(isr.pathname) {
		return false
	}
	if ttl == 0 || hasSharedCacheOptOut(headers) || usesCspNonce(headers) {
		return true
	}
	return isr.policy.ManifestType == "framework" && !isHtmlHeaders(headers)
}

func writeRawResponse(w http.ResponseWriter, status int, headers http.Header, body []byte) {
	if status == 0 {
		status = http.StatusOK
	}
	dst := w.Header()
	for name, values := range headers {
		dst.Del(name)
		for _, value := range values {
			dst.Add(name, value)
		}
	}
	w.WriteHeader(status)
	if len(body) > 0 {
		_, _ = w.Write(body)
	}
}

func writeCachedResponse(chain *edgeResponseChain, status int, headers http.Header, body []byte, state string) {
	out := cloneHeaders(headers)
	out.Del(sharedCachePolicyHeader)
	out.Set(isrCacheHeader, state)
	out.Set("Cache-Control", clientRevalidateCacheControl)
	// The response is written through the route's response writers so cookie
	// isolation shims, telemetry tags and noindex headers apply as on a live
	// render. Content-Length is recalculated by those writers when they change
	// the body; drop it when any body transform is possible.
	out.Del("Content-Length")
	writeRawResponse(chain.head, status, out, body)
	chain.finish()
}

// captureResponseWriter buffers an origin response so ISR can decide headers
// and cache admission before forwarding it into the route's response writers.
// Streaming, event-stream and oversized responses switch to pass-through.
type captureResponseWriter struct {
	downstream  http.ResponseWriter
	header      http.Header
	status      int
	body        bytes.Buffer
	maxBytes    int64
	reserved    int64
	wroteHeader bool
	passthrough bool
	// uncacheable marks a response whose headers already prove it cannot be
	// stored (Set-Cookie, no-store/private/no-cache, nonce, stale policy).
	uncacheable bool
	// flushPending remembers a Flush seen while buffering so the transition
	// to passthrough honors it once.
	flushPending bool
}

func newCaptureResponseWriter(downstream http.ResponseWriter, maxBytes int64) *captureResponseWriter {
	if maxBytes <= 0 {
		maxBytes = defaultISRMaxEntry
	}
	return &captureResponseWriter{
		downstream: downstream,
		header:     make(http.Header),
		maxBytes:   maxBytes,
	}
}

func (c *captureResponseWriter) Header() http.Header {
	return c.header
}

func (c *captureResponseWriter) releaseCapture() {
	releaseISRCapture(c.reserved)
	c.reserved = 0
}

func (c *captureResponseWriter) startPassthrough() {
	if c.passthrough {
		return
	}
	if c.status == 0 {
		c.status = http.StatusOK
	}
	c.passthrough = true
	dst := c.downstream.Header()
	for name, values := range c.header {
		dst.Del(name)
		for _, value := range values {
			dst.Add(name, value)
		}
	}
	c.downstream.WriteHeader(c.status)
	if c.body.Len() > 0 {
		_, _ = c.downstream.Write(c.body.Bytes())
		c.body.Reset()
	}
	c.releaseCapture()
	if c.flushPending {
		c.flushPending = false
		if f, ok := c.downstream.(http.Flusher); ok {
			f.Flush()
		}
	}
}

// headersProveUncacheable reports headers that make storage impossible before
// the body is read. Origin responses carry no edge policy marker (the edge
// stamps it on storage, like Void dispatch); a present wrong marker is a
// stale/foreign representation and is passed through.
func headersProveUncacheable(h http.Header) bool {
	if hasSharedCacheOptOut(h) || usesCspNonce(h) || isEventStreamHeaders(h) ||
		hasHeaderPresent(h, voidAccessProjectHeader) || hasHeaderPresent(h, assetFallbackHeader) {
		return true
	}
	if hasHeaderPresent(h, sharedCachePolicyHeader) && h.Get(sharedCachePolicyHeader) != sharedCachePolicyVersion {
		return true
	}
	return false
}

func (c *captureResponseWriter) WriteHeader(status int) {
	if c.wroteHeader {
		return
	}
	c.wroteHeader = true
	c.status = status
	if status == http.StatusSwitchingProtocols || isEventStreamHeaders(c.header) || bodylessStatus(status) {
		c.startPassthrough()
		return
	}
	if status != http.StatusOK {
		// Only 200 responses are stored; stream every other status.
		c.startPassthrough()
		return
	}
	if headersProveUncacheable(c.header) {
		c.uncacheable = true
		c.startPassthrough()
		return
	}
	if raw := c.header.Get("Content-Length"); raw != "" {
		if n, err := strconv.ParseInt(strings.TrimSpace(raw), 10, 64); err == nil && n > c.maxBytes {
			c.startPassthrough()
			return
		}
	}
}

func (c *captureResponseWriter) Write(p []byte) (int, error) {
	if !c.wroteHeader {
		c.WriteHeader(http.StatusOK)
	}
	if c.passthrough {
		return c.downstream.Write(p)
	}
	if int64(c.body.Len())+int64(len(p)) > c.maxBytes || !reserveISRCapture(int64(len(p))) {
		c.startPassthrough()
		return c.downstream.Write(p)
	}
	c.reserved += int64(len(p))
	return c.body.Write(p)
}

func (c *captureResponseWriter) Flush() {
	// Noite's Caddy reverse_proxy sets flush_interval -1, so Caddy flushes
	// every proxied response including ordinary finite pages. A flush is not
	// a streaming signal: keep buffering so admission can still decide on the
	// whole body. Once passthrough is active, honor the flush downstream; a
	// flush seen while buffering is honored once when passthrough begins.
	if c.passthrough {
		if f, ok := c.downstream.(http.Flusher); ok {
			f.Flush()
		}
		return
	}
	c.flushPending = true
}

func (c *captureResponseWriter) Unwrap() http.ResponseWriter { return c.downstream }

// take transfers ownership of the buffered headers and body without copying.
// The caller must not use the capture writer afterwards (releaseCapture only
// adjusts the budget counter).
func (c *captureResponseWriter) take() (int, http.Header, []byte) {
	status := c.status
	if !c.wroteHeader {
		status = 0
	}
	headers := c.header
	body := c.body.Bytes()
	c.body = bytes.Buffer{}
	return status, headers, body
}

type isrRefreshJob struct {
	isr        isrRequest
	runnerUp   string
	upstream   string
	asleep     bool
	defaultTTL int
	staleSince time.Time
	maxEntry   int64
	epoch      uint64
	edgeSecret string
}

// isrBlocksStore refuses to cache a representation that carries Void access
// identity on the request (set by the forward_auth hop after admission) or on
// the response.
func isrBlocksStore(r *http.Request, headers http.Header) bool {
	if headers != nil && hasHeaderPresent(headers, voidAccessProjectHeader) {
		return true
	}
	if r != nil && hasHeaderPresent(r.Header, voidAccessProjectHeader) {
		return true
	}
	return false
}

// handleISR runs the cache ladder. It returns true when it produced the
// response (through chain) and the handler must not call next again.
func handleISR(chain *edgeResponseChain, next caddyhttp.Handler, r *http.Request, isr *isrRequest) (bool, error) {
	cache := isrStoreFromShared()
	now := cache.nowTime()

	if isr.isPages {
		// Pages protocol: JSON edge cache, then page data from fresh cached
		// HTML, then a live render that is never stored.
		if entry := cache.get(isr.jsonKey); entry != nil {
			ok, deleteIt := entryAdmissible(entry, "json", pagesJSONPolicyVersion, isr.variantURL, isr.fingerprint)
			if !ok {
				if deleteIt {
					cache.delete(isr.jsonKey)
				}
				entry = nil
			} else if entry.stale(now) {
				// The JSON form is not served stale: an expired entry re-renders live.
				cache.delete(isr.jsonKey)
				entry = nil
			}
			if entry != nil {
				requestBuild := r.Header.Get(pagesBuildHeader)
				if pagesPayloadFitsBuild(entry.headers.Get(pagesBuildHeader), requestBuild, hasHeaderFold(r.Header, pagesBuildHeader)) {
					writeCachedResponse(chain, entry.status, entry.headers, entry.body, "HIT")
					return true, nil
				}
				// A payload from another build is not trusted for this client;
				// fall through without evicting the entry (other tabs use it).
			}
		}
		if entry := cache.get(isr.htmlKey); entry != nil {
			ok, deleteIt := entryAdmissible(entry, "html", sharedCachePolicyVersion, isr.variantURL, isr.fingerprint)
			if !ok {
				if deleteIt {
					cache.delete(isr.htmlKey)
				}
			} else if !entry.stale(now) {
				build := entry.headers.Get(pagesBuildHeader)
				requestBuild := r.Header.Get(pagesBuildHeader)
				// Only regex/copy the cached HTML when this build can use it.
				if pagesPayloadFitsBuild(build, requestBuild, hasHeaderFold(r.Header, pagesBuildHeader)) {
					pageData := extractPageDataFromBytes(entry.body)
					if pageData != "" {
						headers := jsonResponseHeaders(0, "HIT", build, pagesJSONPolicyVersion)
						writeCachedResponse(chain, http.StatusOK, headers, []byte(pageData), "HIT")
						return true, nil
					}
				}
			}
		}
		// Miss: render live. Capture to inspect the reload answer and evict on
		// an authoritative opt-out, but never store a Pages response.
		cap := newCaptureResponseWriter(chain.head, isrMaxEntry())
		defer cap.releaseCapture()
		err := serveAssetSkewed(cap, next, r, isr.route, isr.table)
		if cap.passthrough {
			if cap.uncacheable && !isStaleBuildReload(r.Header, cap.status, cap.header) {
				ttl := resolveRevalidateTtl(cap.header.Get(isrRevalidateHeader), isr.ttl)
				if isr.isAuthoritativeOptOut(cap.status, cap.header, ttl) || (cap.status == http.StatusOK && usesCspNonce(cap.header)) || isrBlocksStore(r, cap.header) {
					isr.evictSharedEntry(cache)
				}
			}
			chain.finish()
			return true, err
		}
		status, headers, body := cap.take()
		if err != nil && status == 0 {
			chain.finish()
			return true, err
		}
		if !isStaleBuildReload(r.Header, status, headers) {
			ttl := resolveRevalidateTtl(headers.Get(isrRevalidateHeader), isr.ttl)
			if isr.isAuthoritativeOptOut(status, headers, ttl) || (status == http.StatusOK && usesCspNonce(headers)) || isrBlocksStore(r, headers) {
				isr.evictSharedEntry(cache)
			}
		}
		writeRawResponse(chain.head, status, headers, body)
		chain.finish()
		return true, err
	}

	// HTML path: L1/combined store -> live render.
	if entry := cache.get(isr.htmlKey); entry != nil {
		ok, deleteIt := entryAdmissible(entry, "html", sharedCachePolicyVersion, isr.variantURL, isr.fingerprint)
		if !ok {
			if deleteIt {
				cache.delete(isr.htmlKey)
			}
			entry = nil
		}
		if entry != nil {
			stale := entry.stale(now)
			if stale {
				if cache.beginRefresh(isr.htmlKey) {
					job := isr.snapshotRefreshJob(cache, entry)
					go runISRRefresh(cache, job)
				}
			}
			state := "HIT"
			if stale {
				state = "STALE"
			}
			writeCachedResponse(chain, entry.status, entry.headers, entry.body, state)
			return true, nil
		}
	}

	// Miss: render live through the normal chain (wake, gate, hold, proxy)
	// and capture the origin response before deciding admission.
	missEpoch := cache.epochNow(isr.projectID)
	r.Header.Set("Accept-Encoding", "identity")
	r.Header.Del("If-None-Match")
	r.Header.Del("If-Modified-Since")
	cap := newCaptureResponseWriter(chain.head, isrMaxEntry())
	defer cap.releaseCapture()
	err := serveAssetSkewed(cap, next, r, isr.route, isr.table)
	if cap.passthrough {
		if cap.uncacheable {
			ttl := resolveRevalidateTtl(cap.header.Get(isrRevalidateHeader), isr.ttl)
			if isr.isAuthoritativeOptOut(cap.status, cap.header, ttl) || isrBlocksStore(r, cap.header) {
				isr.evictSharedEntry(cache)
			}
		}
		chain.finish()
		return true, err
	}
	status, headers, body := cap.take()
	if err != nil && status == 0 {
		chain.finish()
		return true, err
	}
	ttl := resolveRevalidateTtl(headers.Get(isrRevalidateHeader), isr.ttl)
	blocked := isrBlocksStore(r, headers)
	if !isr.unlisted && cache.epochNow(isr.projectID) == missEpoch && !blocked && isr.isStorable(status, headers, ttl) {
		isr.storeHTMLAndJSON(cache, status, headers, body, ttl, cache.nowTime())
		clientHeaders := serializeHeaders(headers, sharedCachePolicyVersion)
		clientHeaders.Del(sharedCachePolicyHeader)
		clientHeaders.Set(isrCacheHeader, "MISS")
		clientHeaders.Set("Cache-Control", clientRevalidateCacheControl)
		writeRawResponse(chain.head, status, clientHeaders, body)
		chain.finish()
		return true, err
	}
	if blocked || isr.isAuthoritativeOptOut(status, headers, ttl) {
		isr.evictSharedEntry(cache)
	}
	writeRawResponse(chain.head, status, headers, body)
	chain.finish()
	return true, err
}

func isrMaxEntry() int64 {
	cache := isrStoreFromShared()
	return cache.limits.maxEntry
}

func (isr *isrRequest) snapshotRefreshJob(cache *isrCache, entry *isrEntry) *isrRefreshJob {
	return &isrRefreshJob{
		isr:        *isr,
		runnerUp:   isr.table.RunnerUpstream,
		upstream:   isr.route.Upstream,
		asleep:     isr.route.Asleep,
		defaultTTL: isr.ttl,
		staleSince: entry.createdAt.Add(time.Duration(entry.ttl) * time.Second),
		maxEntry:   cache.limits.maxEntry,
		epoch:      cache.epochNow(isr.projectID),
		edgeSecret: isr.table.EdgeInternalSecret,
	}
}

func (isr *isrRequest) refreshTarget() string {
	path := isr.refreshPath
	if path == "" {
		path = "/"
	}
	if isr.refreshQuery != "" {
		return path + "?" + isr.refreshQuery
	}
	return path
}

var isrHTTPClient = &http.Client{Timeout: 30 * time.Second}
var isrWakeClient = &http.Client{Timeout: 130 * time.Second}

func isrWake(runnerUp, host, edgeSecret string) bool {
	if runnerUp == "" {
		return false
	}
	wakeReq, err := http.NewRequest(http.MethodGet, "http://"+runnerUp+"/v1/edge/wake", nil)
	if err != nil {
		return false
	}
	wakeReq.Host = host
	wakeReq.Header.Set(edgeSecretHeader, edgeSecret)
	wakeResp, err := isrWakeClient.Do(wakeReq)
	if err != nil {
		return false
	}
	_, _ = io.Copy(io.Discard, io.LimitReader(wakeResp.Body, 4096))
	_ = wakeResp.Body.Close()
	return wakeResp.StatusCode >= 200 && wakeResp.StatusCode <= 299
}

// isrGateAllowed runs the Void access gate for a background refresh. Only a
// 200 without an identity header means the project is still public; a
// protected project (redirect/login), identity response or failure aborts the
// refresh so it cannot anonymously render and cache protected content.
func isrGateAllowed(runnerUp, host, projectID, edgeSecret string) bool {
	if runnerUp == "" || projectID == "" {
		return false
	}
	req, err := http.NewRequest(http.MethodGet, "http://"+runnerUp+"/v1/edge/void-access", nil)
	if err != nil {
		return false
	}
	req.Host = host
	req.Header.Set(accessProjectInputHeader, projectID)
	req.Header.Set(edgeSecretHeader, edgeSecret)
	resp, err := isrWakeClient.Do(req)
	if err != nil {
		return false
	}
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
	_ = resp.Body.Close()
	return resp.StatusCode == http.StatusOK && !hasHeaderPresent(resp.Header, voidAccessProjectHeader)
}

func newTraceparent() string {
	var b [24]byte
	if _, err := rand.Read(b[:]); err == nil {
		return "00-" + hex.EncodeToString(b[:16]) + "-" + hex.EncodeToString(b[16:]) + "-01"
	}
	now := uint64(time.Now().UnixNano())
	return fmt.Sprintf("00-%032x-%016x-01", now, now)
}

func isrFetchRefresh(job *isrRefreshJob) (*http.Response, error) {
	target := "http://" + job.upstream + job.isr.refreshTarget()
	req, err := http.NewRequest(http.MethodGet, target, nil)
	if err != nil {
		return nil, err
	}
	req.Host = job.isr.host
	for name, values := range job.isr.reqHeaders {
		for _, value := range values {
			req.Header.Add(name, value)
		}
	}
	// Never trust client forwarding/trace headers on the direct-to-fleet
	// refresh path; Cello builds request.url from X-Forwarded-Host/Proto.
	for _, name := range []string{
		"Forwarded", "X-Forwarded-For", "X-Forwarded-Host", "X-Forwarded-Proto",
		"X-Noite-Client-Ip", "traceparent",
	} {
		req.Header.Del(name)
	}
	req.Header.Set("X-Forwarded-Host", job.isr.host)
	proto := job.isr.scheme
	if proto == "" {
		proto = "http"
	}
	req.Header.Set("X-Forwarded-Proto", proto)
	req.Header.Set("traceparent", newTraceparent())
	req.Header.Set("Accept-Encoding", "identity")
	return isrHTTPClient.Do(req)
}

// currentISRRefreshRoute resolves the route a refresh must obey from the
// current snapshot. A missing route, protected/gated route, moved project or
// changed deployment aborts the refresh.
func currentISRRefreshRoute(job *isrRefreshJob) (Route, *Table, bool) {
	snap := shared.snapshot()
	if snap.phase != PhaseLoaded || snap.tab == nil {
		return Route{}, nil, false
	}
	route, ok := snap.tab.Lookup(job.isr.host)
	if !ok || route.Protected || route.Gated || route.ISR == nil {
		return Route{}, nil, false
	}
	if route.ProjectID != job.isr.projectID {
		return Route{}, nil, false
	}
	if route.ISR.DeploymentID != "" && job.isr.deploymentID != "legacy" && route.ISR.DeploymentID != job.isr.deploymentID {
		return Route{}, nil, false
	}
	return route, snap.tab, true
}

func runISRRefresh(cache *isrCache, job *isrRefreshJob) {
	defer cache.endRefresh(job.isr.htmlKey)
	// Re-read the current route: protection/gating can change while a stale
	// entry is live, and the refresh must never bypass a newly protected route
	// or render for a torn-down deployment.
	route, tab, ok := currentISRRefreshRoute(job)
	if !ok {
		return
	}
	ttl := route.ISR.resolvePageTTL(job.isr.pathname)
	if ttl <= 0 {
		return
	}
	job.isr.route = route
	job.isr.policy = route.ISR
	job.runnerUp = tab.RunnerUpstream
	job.edgeSecret = tab.EdgeInternalSecret
	job.upstream = route.Upstream
	job.asleep = route.Asleep
	job.defaultTTL = ttl
	if route.VoidAccess && !isrGateAllowed(job.runnerUp, job.isr.host, job.isr.projectID, job.edgeSecret) {
		return
	}
	if job.asleep && !isrWake(job.runnerUp, job.isr.host, job.edgeSecret) {
		return
	}
	resp, err := isrFetchRefresh(job)
	if err != nil && !job.asleep {
		// The route table may still say awake while the fleet just parked;
		// wake through the runner and retry once.
		if !isrWake(job.runnerUp, job.isr.host, job.edgeSecret) {
			return
		}
		resp, err = isrFetchRefresh(job)
	}
	if err != nil {
		return
	}
	limit := job.maxEntry
	if limit <= 0 {
		limit = defaultISRMaxEntry
	}
	body, readErr := io.ReadAll(io.LimitReader(resp.Body, limit+1))
	_ = resp.Body.Close()
	if readErr != nil || int64(len(body)) > limit {
		return
	}
	handleISRRefreshResponse(cache, job, resp.StatusCode, resp.Header, body)
}

func handleISRRefreshResponse(cache *isrCache, job *isrRefreshJob, status int, headers http.Header, body []byte) {
	if isEventStreamHeaders(headers) || cache.epochNow(job.isr.projectID) != job.epoch {
		return
	}
	// Re-check the route again after the fetch: protection/gating/deploy can
	// change while the refresh request is in flight.
	if _, _, ok := currentISRRefreshRoute(job); !ok {
		return
	}
	if isrBlocksStore(nil, headers) {
		job.isr.evictSharedEntry(cache)
		return
	}
	if job.asleep {
		// The wake hop just started the fleet; the table push clearing
		// `asleep` may not have landed yet, so refresh with the updated route.
		job.isr.route.Asleep = false
	}
	ttl := resolveRevalidateTtl(headers.Get(isrRevalidateHeader), job.defaultTTL)
	if job.isr.isStorable(status, headers, ttl) {
		job.isr.storeHTMLAndJSON(cache, status, headers, body, ttl, cache.nowTime())
		return
	}
	if job.isr.isAuthoritativeOptOut(status, headers, ttl) || (status == http.StatusOK && usesCspNonce(headers)) {
		job.isr.evictSharedEntry(cache)
		return
	}
	if (status == http.StatusNotFound || status == http.StatusGone) &&
		cache.nowTime().Sub(job.staleSince) > time.Duration(isrStaleEvictGraceSeconds)*time.Second {
		job.isr.evictSharedEntry(cache)
	}
}

// --- Edge admin purge route ---

type isrPurgeBody struct {
	ProjectID string   `json:"project_id"`
	All       bool     `json:"all"`
	Paths     []string `json:"paths"`
}

// handleISRPurge serves POST /edge/isr/purge on Caddy's loopback admin API.
func handleISRPurge(w http.ResponseWriter, r *http.Request) error {
	if r.Method != http.MethodPost {
		return caddy.APIError{
			HTTPStatus: http.StatusMethodNotAllowed,
			Err:        fmt.Errorf("edge: method %s not allowed", r.Method),
		}
	}
	var body isrPurgeBody
	if err := json.NewDecoder(io.LimitReader(r.Body, 1<<20)).Decode(&body); err != nil {
		return caddy.APIError{
			HTTPStatus: http.StatusBadRequest,
			Err:        fmt.Errorf("edge: bad ISR purge request: %w", err),
		}
	}
	if body.ProjectID == "" {
		return caddy.APIError{
			HTTPStatus: http.StatusBadRequest,
			Err:        fmt.Errorf("edge: project_id is required"),
		}
	}
	purged := isrStoreFromShared().purge(body.ProjectID, body.All, body.Paths)
	return writeJSON(w, map[string]any{"purged": purged})
}
