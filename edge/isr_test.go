package edge

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

func isrTestRequest(method, target string, headers map[string]string) *http.Request {
	r := httptest.NewRequest(method, target, nil)
	for name, value := range headers {
		r.Header.Set(name, value)
	}
	ctx := context.WithValue(r.Context(), caddyhttp.VarsCtxKey, map[string]any{})
	return r.WithContext(ctx)
}

func isrTable(t *testing.T, modify func(*Route)) *Table {
	t.Helper()
	route := Route{
		Kind:      KindTenant,
		ProjectID: "proj_1",
		Upstream:  "127.0.0.1:1",
		ISR: &ISRPolicy{
			DeploymentID: "dep_1",
			SSR:          true,
			ManifestType: "void",
			Revalidate:   new(uint64(60)),
		},
	}
	if modify != nil {
		modify(&route)
	}
	return &Table{Exact: map[string]Route{"app.test": route}}
}

type isrOrigin struct {
	calls  atomic.Int32
	mu     sync.Mutex
	status int
	header http.Header
	body   func(*http.Request) string
}

func (o *isrOrigin) handler() caddyhttp.Handler {
	return caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		o.calls.Add(1)
		o.mu.Lock()
		status := o.status
		if status == 0 {
			status = http.StatusOK
		}
		header := cloneHeaders(o.header)
		bodyFn := o.body
		o.mu.Unlock()
		for name, values := range header {
			for _, value := range values {
				w.Header().Add(name, value)
			}
		}
		w.WriteHeader(status)
		if bodyFn != nil {
			_, _ = w.Write([]byte(bodyFn(r)))
		}
		return nil
	})
}

func (o *isrOrigin) set(status int, header http.Header, body string) {
	o.mu.Lock()
	defer o.mu.Unlock()
	o.status = status
	o.header = header
	text := body
	o.body = func(*http.Request) string { return text }
}

func serveISRRequest(t *testing.T, h *EdgeRoutes, req *http.Request, next caddyhttp.Handler) *httptest.ResponseRecorder {
	t.Helper()
	rec := httptest.NewRecorder()
	if err := h.ServeHTTP(rec, req, next); err != nil {
		t.Fatalf("ServeHTTP: %v", err)
	}
	return rec
}

func htmlBody(text string) func(*http.Request) string {
	return func(*http.Request) string { return "<html><body>" + text + "</body></html>" }
}

// --- Unit semantics ---

func TestISRPageAndPathTTLResolution(t *testing.T) {
	p := &ISRPolicy{
		DeploymentID: "d",
		SSR:          true,
		Pages: []ISRPage{
			{Pattern: "/docs/setup/install"},
			{Pattern: "/blog/:slug", Revalidate: new(uint64(120))},
			{Pattern: "/docs/:path{.+}", Revalidate: new(uint64(3600))},
			{Pattern: "/secret", Revalidate: new(uint64(0))},
			{Pattern: "/feed.xml"},
		},
		PathRevalidate: []ISRPatternTTL{
			{Pattern: "/docs/setup/install", TTL: 60},
			{Pattern: "/secret", TTL: 3600},
			{Pattern: "/feed.xml", TTL: 30},
		},
	}
	cases := []struct {
		path string
		want int
	}{
		{"/docs/setup/install", 60}, // inherit-eligible page resolves pathRevalidate
		{"/blog/hello", 120},
		{"/blog/a/b", 0},
		{"/docs/a/b", 3600},
		{"/secret", 0}, // explicit baked 0 beats pathRevalidate
		{"/feed.xml", 30},
		{"/unmatched", 0},
	}
	for _, tc := range cases {
		if got := p.resolvePageTTL(tc.path); got != tc.want {
			t.Errorf("resolvePageTTL(%q) = %d, want %d", tc.path, got, tc.want)
		}
	}

	flat := &ISRPolicy{
		DeploymentID: "d",
		SSR:          true,
		RevalidatePaths: []ISRPatternTTL{
			{Pattern: "/docs/*", TTL: 120},
			{Pattern: "/blog/:slug", TTL: 90},
			{Pattern: "/user/*", TTL: 0},
			{Pattern: "*", TTL: 30},
		},
	}
	if got := flat.resolvePathTTL("/docs/intro"); got != 120 {
		t.Errorf("ordered first match = %d, want 120", got)
	}
	if got := flat.resolvePathTTL("/blog/hello"); got != 90 {
		t.Errorf(":slug single segment = %d, want 90", got)
	}
	if got := flat.resolvePathTTL("/blog/a/b"); got != 30 {
		t.Errorf(":slug must not cross / = %d, want 30", got)
	}
	if got := flat.resolvePathTTL("/user/profile"); got != 0 {
		t.Errorf("specific zero = %d, want 0", got)
	}
	numbered := &ISRPolicy{DeploymentID: "d", SSR: true, Revalidate: new(uint64(45))}
	if got := numbered.resolvePageTTL("/anything"); got != 45 {
		t.Errorf("global number = %d, want 45", got)
	}
}

func TestISRDottedPathEligibilityAndPatterns(t *testing.T) {
	if !matchSegmentPattern("/blog/:slug", "/blog/hello") || matchSegmentPattern("/blog/:slug", "/blog/a/b") {
		t.Fatal("single-segment param must not cross /")
	}
	if !matchSegmentPattern("/docs/:path{.+}", "/docs/a/b") {
		t.Fatal("named catch-all must cross /")
	}
	if !matchSegmentPattern("/~[username]", "/~alice") {
		t.Fatal("bracketed param must match a segment with fixed text")
	}
	if !matchLiteralPattern("/products/*", "/products/shoe/red") || !matchLiteralPattern("*", "/anything") {
		t.Fatal("literal star must cross /")
	}
	if !isBroadCatchAll("/:path{.+}") || !isBroadCatchAll("/docs/*") ||
		isBroadCatchAll("/blog/:slug") || isBroadCatchAll("/feed.xml") {
		t.Fatal("broad catch-all classification")
	}

	pages := &ISRPolicy{
		DeploymentID: "d",
		SSR:          true,
		Pages: []ISRPage{
			{Pattern: "/blog/:slug", Revalidate: new(uint64(60))},
			{Pattern: "/feed.xml", Revalidate: new(uint64(60))},
			{Pattern: "/:path{.+}", Revalidate: new(uint64(3600))},
			{Pattern: "/docs/*", Revalidate: new(uint64(3600))},
		},
	}
	cases := []struct {
		path string
		want bool
	}{
		{"/blog/release.v2", true},
		{"/feed.xml", true},
		{"/robots.txt", false},
		{"/docs/x.js", false},
		{"/about", false},
	}
	for _, tc := range cases {
		if got := pages.isDottedPathEligible(tc.path); got != tc.want {
			t.Errorf("isDottedPathEligible(%q) = %v, want %v", tc.path, got, tc.want)
		}
	}
	if pages.matchesLiteralPage("/blog/hello") || !pages.matchesLiteralPage("/feed.xml") {
		t.Fatal("matchesLiteralPage only vouches for exact literal pages")
	}
}

func TestISRKeyAndVariantHelpers(t *testing.T) {
	if got := isrCacheKey("proj_1", "dep_1", "app.test", "/", ""); got != "proj_1/isr/v3/dep_1/app.test/__index__" {
		t.Errorf("root key = %q", got)
	}
	if got := isrCacheKey("proj_1", "dep_1", "app.test", "/about/", ""); got != "proj_1/isr/v3/dep_1/app.test/about" {
		t.Errorf("trailing slash key = %q", got)
	}
	a := isrCacheKey("proj_1", "dep_1", "a.test", "/x", "https://a.test/x?q=1")
	b := isrCacheKey("proj_1", "dep_1", "a.test", "/x", "https://a.test/x?q=2")
	if a == b || !strings.Contains(a, "#rw=") {
		t.Fatalf("variant keys must differ: %q vs %q", a, b)
	}
	token := a[strings.Index(a, "#rw=")+4:]
	if len(token) != 16 {
		t.Errorf("variant token = %q, want 16 hex", token)
	}

	allowlist := []ISRAllowlistEntry{
		{Pattern: "/search", Params: []string{"q"}},
		{Pattern: "/products/*", Params: []string{"variant"}},
	}
	if hasUnlistedQueryParams("q=a&utm=x", "/search", allowlist) != true {
		t.Error("utm must be unlisted")
	}
	if hasUnlistedQueryParams("q=a&q=b", "/search", allowlist) {
		t.Error("allowlisted params must not be unlisted")
	}
	if hasUnlistedQueryParams("variant=red", "/products/shoe", allowlist) != false {
		t.Error("wildcard allowlist pattern must resolve")
	}
	got := buildVariantOriginalURL("https", "h.test", "/search", "q=void&cb=1&q=two", allowlist)
	if got != "https://h.test/search?q=void&q=two" {
		t.Errorf("buildVariantOriginalURL = %q", got)
	}
	if got := buildVariantOriginalURL("https", "h.test", "/page", "q=a", nil); got != "https://h.test/page" {
		t.Errorf("no allowlist must drop query: %q", got)
	}
}

func TestISRResponseAdmissionHelpers(t *testing.T) {
	if hasSharedCacheOptOut(map[string][]string{"Cache-Control": {"public, no-store"}}) != true {
		t.Error("no-store must opt out")
	}
	if hasSharedCacheOptOut(map[string][]string{"Cache-Control": {"public, max-age=60"}}) {
		t.Error("public max-age is allowed")
	}
	if !hasSharedCacheOptOut(map[string][]string{"Set-Cookie": {"a=b"}}) {
		t.Error("Set-Cookie must opt out")
	}
	if !hasSharedCacheOptOut(map[string][]string{"Vary": {"Accept-Encoding"}}) {
		t.Error("other Vary must opt out")
	}
	if hasSharedCacheOptOut(map[string][]string{"Vary": {"X-VoidPages, X-VoidPages-Version"}}) {
		t.Error("pages Vary is allowed")
	}
	if !hasSharedCacheOptOut(map[string][]string{"Vary": {"Accept", "Purpose"}}) {
		t.Error("Purpose only allowed on Pages answers")
	}
	if hasSharedCacheOptOut(map[string][]string{"X-VoidPages": {"true"}, "Vary": {"Purpose"}}) {
		t.Error("Pages answer may vary on Purpose")
	}
	if !usesCspNonce(map[string][]string{"Content-Security-Policy": {"script-src 'nonce-abc'"}}) {
		t.Error("nonce must be detected")
	}
	if usesCspNonce(map[string][]string{"Content-Security-Policy": {"script-src 'self'"}}) {
		t.Error("no nonce present")
	}
	if isSharedCacheable(206, map[string][]string{"Content-Type": {"text/html"}}) {
		t.Error("only 200 is cacheable")
	}
	if got := resolveRevalidateTtl("120", 60); got != 120 {
		t.Errorf("x-revalidate 120 = %d", got)
	}
	if got := resolveRevalidateTtl("0", 60); got != 0 {
		t.Errorf("x-revalidate 0 = %d", got)
	}
	if got := resolveRevalidateTtl("-5", 60); got != 60 {
		t.Errorf("negative x-revalidate = %d, want fallback", got)
	}
	if got := resolveRevalidateTtl("abc", 60); got != 60 {
		t.Errorf("invalid x-revalidate = %d, want fallback", got)
	}
	raw := `<html><script id="__VOID_PAGE_DATA__" type="application/json">{"v":1}</script></html>`
	if got := extractPageDataFromHtml(raw); got != `{"v":1}` {
		t.Errorf("extractPageDataFromHtml = %q", got)
	}
	if got := normalizePageDataForJsonCache(`{"deferred":true}`); got != "" {
		t.Error("deferred page data must be rejected")
	}
	if got := normalizePageDataForJsonCache(`{"documentProps":true}`); got != "" {
		t.Error("documentProps page data must be rejected")
	}
}

// --- Handler integration ---

func TestISRMissThenHitAndOnlyPolicyMarkedEntries(t *testing.T) {
	table := isrTable(t, nil)
	h := testHandler(t, table)
	origin := &isrOrigin{}
	origin.set(200, http.Header{"Content-Type": {"text/html"}}, `<html>v1</html>`)
	next := origin.handler()

	first := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	if first.Header().Get(isrCacheHeader) != "MISS" {
		t.Fatalf("first x-isr-cache = %q", first.Header().Get(isrCacheHeader))
	}
	if first.Header().Get("Cache-Control") != clientRevalidateCacheControl {
		t.Fatalf("client cache-control = %q", first.Header().Get("Cache-Control"))
	}
	if first.Header().Get(sharedCachePolicyHeader) != "" {
		t.Fatal("policy marker must not leak to the client")
	}
	if origin.calls.Load() != 1 {
		t.Fatalf("origin calls = %d, want 1", origin.calls.Load())
	}

	second := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	if second.Header().Get(isrCacheHeader) != "HIT" || second.Body.String() != `<html>v1</html>` {
		t.Fatalf("second hit = %q body=%q", second.Header().Get(isrCacheHeader), second.Body.String())
	}
	if origin.calls.Load() != 1 {
		t.Fatalf("hit must not call origin, calls = %d", origin.calls.Load())
	}

	// A response that opts out is not cached.
	origin.set(200, http.Header{"Content-Type": {"text/html"}, "Cache-Control": {"private"}}, `<html>secret</html>`)
	for i := range 2 {
		res := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/private", nil), next)
		if res.Body.String() != `<html>secret</html>` || res.Header().Get(isrCacheHeader) != "" {
			t.Fatalf("private response %d = %q cache=%q", i, res.Body.String(), res.Header().Get(isrCacheHeader))
		}
	}
	if origin.calls.Load() != 3 {
		t.Fatalf("private response must not be cached, calls = %d", origin.calls.Load())
	}

	// An entry without the current policy marker is never served.
	cache := isrStoreFromShared()
	key := isrEntryKey("proj_1", "dep_1", "app.test", "/page", "", "html")
	entry := cache.get(key)
	if entry == nil {
		t.Fatal("expected cached page entry")
	}
	entry.headers.Del(sharedCachePolicyHeader)
	origin.set(200, http.Header{"Content-Type": {"text/html"}}, `<html>v2</html>`)
	res := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	if res.Header().Get(isrCacheHeader) != "MISS" || res.Body.String() != `<html>v2</html>` {
		t.Fatalf("unmarked entry must miss, got cache=%q body=%q", res.Header().Get(isrCacheHeader), res.Body.String())
	}

	// CSP nonce responses are never stored and unmarked/nonce entries are dropped.
	origin.set(200, http.Header{"Content-Type": {"text/html"}, "Content-Security-Policy": {"script-src 'nonce-xyz'"}}, `<html>live</html>`)
	for range 2 {
		res = serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/nonce", nil), next)
		if res.Body.String() != `<html>live</html>` {
			t.Fatalf("nonce response body = %q", res.Body.String())
		}
	}
	if cache.get(isrEntryKey("proj_1", "dep_1", "app.test", "/nonce", "", "html")) != nil {
		t.Fatal("nonce response must not be stored")
	}
}

func TestISRFlushingOriginStillCaches(t *testing.T) {
	// Caddy's reverse_proxy runs with flush_interval -1, which calls Flush on
	// every response. A flush must not bypass ISR buffering for finite pages.
	table := isrTable(t, nil)
	h := testHandler(t, table)
	var calls atomic.Int32
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		calls.Add(1)
		w.Header().Set("Content-Type", "text/html; charset=utf-8")
		w.WriteHeader(http.StatusOK)
		_ = http.NewResponseController(w).Flush()
		_, _ = w.Write([]byte(`<html>flushed</html>`))
		_ = http.NewResponseController(w).Flush()
		return nil
	})
	first := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/flushed", nil), next)
	if first.Header().Get(isrCacheHeader) != "MISS" || first.Body.String() != `<html>flushed</html>` {
		t.Fatalf("first = %q body=%q", first.Header().Get(isrCacheHeader), first.Body.String())
	}
	second := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/flushed", nil), next)
	if second.Header().Get(isrCacheHeader) != "HIT" || second.Body.String() != `<html>flushed</html>` {
		t.Fatalf("second = %q body=%q", second.Header().Get(isrCacheHeader), second.Body.String())
	}
	if calls.Load() != 1 {
		t.Fatalf("origin calls = %d, want 1", calls.Load())
	}
}

func TestISRBypassRules(t *testing.T) {
	table := isrTable(t, nil)
	h := testHandler(t, table)
	origin := &isrOrigin{}
	origin.set(200, http.Header{"Content-Type": {"text/html"}}, `<html>page</html>`)
	next := origin.handler()

	// Warm the cache.
	serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", map[string]string{"Accept": "text/html"}), next)
	if origin.calls.Load() != 1 {
		t.Fatalf("warm calls = %d", origin.calls.Load())
	}

	bypassHeaders := []map[string]string{
		{"Cookie": "a=b"},
		{"Authorization": "Bearer x"},
		{"Cf-Access-Jwt-Assertion": "token"},
		{"Void-Access-Email": "a@b.c"},
		{"Range": "bytes=0-1"},
		{"Accept": "text/event-stream"},
		{"Accept": "text/markdown"},
	}
	for _, headers := range bypassHeaders {
		before := origin.calls.Load()
		res := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", headers), next)
		if origin.calls.Load() != before+1 {
			t.Errorf("headers %v must bypass cache", headers)
		}
		if res.Header().Get(isrCacheHeader) == "HIT" {
			t.Errorf("headers %v served a HIT", headers)
		}
	}

	// POST and /api paths bypass.
	before := origin.calls.Load()
	serveISRRequest(t, h, isrTestRequest("POST", "http://app.test/page", nil), next)
	serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/api/data", nil), next)
	if origin.calls.Load() != before+2 {
		t.Fatal("POST and /api must bypass ISR")
	}

	// Framework apps only cache document navigation requests.
	frameworkTable := isrTable(t, func(r *Route) {
		r.ISR.ManifestType = "framework"
		r.ISR.Pages = []ISRPage{{Pattern: "/:path{.+}", Revalidate: new(uint64(60))}}
		r.ISR.Revalidate = nil
	})
	resetShared(t, frameworkTable, nil)
	fh := &EdgeRoutes{}
	forge := &isrOrigin{}
	forge.set(200, http.Header{"Content-Type": {"text/html"}}, `<html>doc</html>`)
	fnext := forge.handler()
	doc := serveISRRequest(t, fh, isrTestRequest("GET", "http://app.test/doc", map[string]string{
		"Accept": "text/html", "Sec-Fetch-Mode": "navigate", "Sec-Fetch-Dest": "document",
	}), fnext)
	if doc.Header().Get(isrCacheHeader) != "MISS" {
		t.Fatalf("framework document miss = %q", doc.Header().Get(isrCacheHeader))
	}
	for _, headers := range []map[string]string{
		{"Accept": "application/json"},
		{"Accept": "text/html", "Sec-Fetch-Mode": "cors"},
		{"Accept": "text/html", "Sec-Fetch-Dest": "empty"},
		{"Accept": "text/html", "RSC": "1"},
		{"Accept": "text/html", "X-Nextjs-Data": "1"},
	} {
		before := forge.calls.Load()
		serveISRRequest(t, fh, isrTestRequest("GET", "http://app.test/doc", headers), fnext)
		if forge.calls.Load() != before+1 {
			t.Errorf("framework headers %v must bypass ISR", headers)
		}
	}
	// Wrong Pages protocol version renders live.
	before = forge.calls.Load()
	serveISRRequest(t, fh, isrTestRequest("GET", "http://app.test/doc", map[string]string{
		"X-VoidPages": "true", "X-VoidPages-Version": "1",
	}), fnext)
	if forge.calls.Load() != before+1 {
		t.Fatal("legacy Pages version must bypass ISR")
	}
}

func TestISRProtectedAndGatedRoutesBypass(t *testing.T) {
	for _, tc := range []struct {
		name   string
		modify func(*Route)
	}{
		{"protected", func(r *Route) { r.Protected = true }},
		{"gated", func(r *Route) { r.Gated = true; r.Kind = KindEnv }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			table := isrTable(t, tc.modify)
			h := testHandler(t, table)
			origin := &isrOrigin{}
			origin.set(200, http.Header{"Content-Type": {"text/html"}}, `<html>gate</html>`)
			next := origin.handler()
			for i := range 2 {
				res := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
				if res.Header().Get(isrCacheHeader) != "" {
					t.Fatalf("request %d carried x-isr-cache", i)
				}
			}
			if origin.calls.Load() != 2 {
				t.Fatalf("route must bypass ISR, calls = %d", origin.calls.Load())
			}
		})
	}
}

func TestISRUnlistedQueryColdRenderNotStored(t *testing.T) {
	table := isrTable(t, func(r *Route) {
		r.ISR.QueryAllowlist = []ISRAllowlistEntry{{Pattern: "/search", Params: []string{"q"}}}
		r.ISR.Revalidate = nil
		r.ISR.RevalidatePaths = []ISRPatternTTL{{Pattern: "*", TTL: 60}}
	})
	h := testHandler(t, table)
	origin := &isrOrigin{}
	origin.body = func(r *http.Request) string {
		return "<html>" + r.URL.Query().Get("msg") + "</html>"
	}
	next := origin.handler()

	poisoned := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/search?msg=evil", nil), next)
	if poisoned.Body.String() != "<html>evil</html>" || poisoned.Header().Get(isrCacheHeader) != "" {
		t.Fatalf("unlisted cold render = %q cache=%q", poisoned.Body.String(), poisoned.Header().Get(isrCacheHeader))
	}
	cache := isrStoreFromShared()
	if cache.len() != 0 {
		t.Fatalf("unlisted cold render must not be stored, len=%d", cache.len())
	}

	clean := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/search", nil), next)
	if clean.Header().Get(isrCacheHeader) != "MISS" || clean.Body.String() != "<html></html>" {
		t.Fatalf("clean render = %q body=%q", clean.Header().Get(isrCacheHeader), clean.Body.String())
	}
	// Once warm, an unlisted query gets the shared entry (Void dispatch behavior).
	later := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/search?msg=evil", nil), next)
	if later.Header().Get(isrCacheHeader) != "HIT" || later.Body.String() != "<html></html>" {
		t.Fatalf("warm unlisted = %q body=%q", later.Header().Get(isrCacheHeader), later.Body.String())
	}
	if origin.calls.Load() != 2 {
		t.Fatalf("origin calls = %d, want 2", origin.calls.Load())
	}
}

func TestISROptOutAndNonceEvictOnRefresh(t *testing.T) {
	for _, tc := range []struct {
		name   string
		header http.Header
	}{
		{"x-revalidate-0", http.Header{"Content-Type": {"text/html"}, "x-revalidate": {"0"}}},
		{"private", http.Header{"Content-Type": {"text/html"}, "Cache-Control": {"private"}}},
		{"no-store", http.Header{"Content-Type": {"text/html"}, "Cache-Control": {"no-store"}}},
		{"set-cookie", http.Header{"Content-Type": {"text/html"}, "Set-Cookie": {"a=b"}}},
		{"vary", http.Header{"Content-Type": {"text/html"}, "Vary": {"Accept-Encoding"}}},
		{"nonce", http.Header{"Content-Type": {"text/html"}, "Content-Security-Policy": {"script-src 'nonce-abc'"}}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			table := isrTable(t, nil)
			h := testHandler(t, table)
			cache := isrStoreFromShared()
			now := time.Unix(1_700_000_000, 0)
			cache.now = func() time.Time { return now }
			origin := &isrOrigin{}
			origin.set(200, http.Header{"Content-Type": {"text/html"}}, `<html>old</html>`)
			next := origin.handler()
			serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
			entry := cache.get(isrEntryKey("proj_1", "dep_1", "app.test", "/page", "", "html"))
			if entry == nil {
				t.Fatal("expected warm entry")
			}
			// Expire it, then make the refresh answer an authoritative opt-out
			// (served directly by the upstream refresh client).
			entry.createdAt = now.Add(-2 * time.Minute)
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				for name, values := range tc.header {
					for _, value := range values {
						w.Header().Add(name, value)
					}
				}
				w.WriteHeader(http.StatusOK)
				_, _ = w.Write([]byte("<html>new</html>"))
			}))
			defer upstream.Close()
			tbl := isrTable(t, func(r *Route) { r.Upstream = strings.TrimPrefix(upstream.URL, "http://") })
			shared.mu.Lock()
			if prev := shared.st.tab; prev != nil {
				tbl.Generation = prev.Generation + 1
			}
			shared.st.tab = tbl
			shared.publishLocked()
			shared.mu.Unlock()
			done := make(chan string, 1)
			cache.mu.Lock()
			cache.refreshDone = func(key string) {
				select {
				case done <- key:
				default:
				}
			}
			cache.mu.Unlock()

			stale := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
			if stale.Header().Get(isrCacheHeader) != "STALE" || stale.Body.String() != `<html>old</html>` {
				t.Fatalf("stale = %q body=%q", stale.Header().Get(isrCacheHeader), stale.Body.String())
			}
			select {
			case <-done:
			case <-time.After(3 * time.Second):
				t.Fatal("refresh did not finish")
			}
			// Authoritative opt-out evicts the stale entry: the next request misses.
			origin.set(200, http.Header{"Content-Type": {"text/html"}}, `<html>fresh</html>`)
			after := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
			if after.Header().Get(isrCacheHeader) != "MISS" {
				t.Fatalf("opt-out refresh must evict, got cache=%q", after.Header().Get(isrCacheHeader))
			}
		})
	}
}

func TestISRVariantKeys(t *testing.T) {
	table := isrTable(t, func(r *Route) {
		r.ISR.QueryAllowlist = []ISRAllowlistEntry{{Pattern: "/search", Params: []string{"q"}}}
	})
	h := testHandler(t, table)
	origin := &isrOrigin{}
	origin.body = func(r *http.Request) string {
		return "<html>" + r.URL.Query().Get("q") + "</html>"
	}
	next := origin.handler()

	a := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/search?q=a", nil), next)
	b := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/search?q=b", nil), next)
	if a.Body.String() != "<html>a</html>" || b.Body.String() != "<html>b</html>" {
		t.Fatalf("variants = %q / %q", a.Body.String(), b.Body.String())
	}
	if a.Header().Get(isrCacheHeader) != "MISS" || b.Header().Get(isrCacheHeader) != "MISS" {
		t.Fatal("distinct q values must be distinct slots")
	}
	if origin.calls.Load() != 2 {
		t.Fatalf("origin calls = %d, want 2", origin.calls.Load())
	}
	again := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/search?q=a&cb=1", nil), next)
	if again.Header().Get(isrCacheHeader) != "HIT" || again.Body.String() != "<html>a</html>" {
		t.Fatalf("allowlisted q with dropped cb must hit q=a slot: %q %q", again.Header().Get(isrCacheHeader), again.Body.String())
	}
	bare := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/search", nil), next)
	if bare.Header().Get(isrCacheHeader) != "MISS" || bare.Body.String() != "<html></html>" {
		t.Fatalf("bare key = %q body=%q", bare.Header().Get(isrCacheHeader), bare.Body.String())
	}
	if origin.calls.Load() != 3 {
		t.Fatalf("origin calls = %d, want 3", origin.calls.Load())
	}
	// Without an allowlist every query collapses into the bare slot.
	plainTable := isrTable(t, nil)
	resetShared(t, plainTable, nil)
	ph := &EdgeRoutes{}
	porigin := &isrOrigin{}
	porigin.body = func(r *http.Request) string { return "<html>none</html>" }
	pnext := porigin.handler()
	serveISRRequest(t, ph, isrTestRequest("GET", "http://app.test/search", nil), pnext)
	hit := serveISRRequest(t, ph, isrTestRequest("GET", "http://app.test/search?cb=1", nil), pnext)
	if hit.Header().Get(isrCacheHeader) != "HIT" || porigin.calls.Load() != 1 {
		t.Fatalf("no allowlist must collapse queries, cache=%q calls=%d", hit.Header().Get(isrCacheHeader), porigin.calls.Load())
	}
}

func TestISRPagesJSONAndStaleBuildRule(t *testing.T) {
	table := isrTable(t, nil)
	h := testHandler(t, table)
	origin := &isrOrigin{}
	origin.set(200, http.Header{
		"Content-Type":      {"text/html"},
		"X-VoidPages-Build": {"build-1"},
		"x-void-page-data":  {`{"v":1}`},
	}, `<html>page<script id="__VOID_PAGE_DATA__" type="application/json">{"v":1}</script></html>`)
	next := origin.handler()

	first := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	if first.Header().Get(isrCacheHeader) != "MISS" {
		t.Fatalf("html miss = %q", first.Header().Get(isrCacheHeader))
	}

	pagesReq := func(build string) *http.Request {
		headers := map[string]string{
			"X-VoidPages":         "true",
			"X-VoidPages-Version": "2",
		}
		if build != "" {
			headers["X-VoidPages-Build"] = build
		}
		return isrTestRequest("GET", "http://app.test/page", headers)
	}
	hit := serveISRRequest(t, h, pagesReq("build-1"), next)
	if hit.Header().Get(isrCacheHeader) != "HIT" || hit.Body.String() != `{"v":1}` {
		t.Fatalf("pages hit = %q body=%q", hit.Header().Get(isrCacheHeader), hit.Body.String())
	}
	if hit.Header().Get("Content-Type") != "application/json" || hit.Header().Get("X-VoidPages") != "true" ||
		hit.Header().Get("X-VoidPages-Version") != "2" || hit.Header().Get("X-VoidPages-Build") != "build-1" {
		t.Fatalf("pages headers = %v", hit.Header())
	}
	if hit.Header().Get(sharedCachePolicyHeader) != "" {
		t.Fatal("pages policy marker must not leak")
	}
	if origin.calls.Load() != 1 {
		t.Fatal("pages hit must not call origin")
	}

	// A request naming no build accepts any cached payload.
	if noBuild := serveISRRequest(t, h, pagesReq(""), next); noBuild.Header().Get(isrCacheHeader) != "HIT" {
		t.Fatalf("no-build pages hit = %q", noBuild.Header().Get(isrCacheHeader))
	}

	// A different build falls through to the app's reload answer and keeps the
	// cached payload for clients of its own build.
	origin.set(200, http.Header{
		"Content-Type":      {"text/plain"},
		"X-VoidPages-Build": {"build-2"},
	}, "reload")
	reload := serveISRRequest(t, h, pagesReq("build-2"), next)
	if reload.Body.String() != "reload" || reload.Header().Get(pagesHeader) != "" {
		t.Fatalf("stale build reload = %q headers=%v", reload.Body.String(), reload.Header())
	}
	if origin.calls.Load() != 2 {
		t.Fatalf("stale build should call origin once, calls=%d", origin.calls.Load())
	}
	still := serveISRRequest(t, h, pagesReq("build-1"), next)
	if still.Header().Get(isrCacheHeader) != "HIT" || still.Body.String() != `{"v":1}` {
		t.Fatalf("entry must survive stale-build reload: %q %q", still.Header().Get(isrCacheHeader), still.Body.String())
	}
	if origin.calls.Load() != 2 {
		t.Fatal("surviving entry must still hit without origin")
	}

	// With the JSON entry missing, pages data is served from fresh cached HTML
	// (not stored again).
	cache := isrStoreFromShared()
	jsonKey := isrEntryKey("proj_1", "dep_1", "app.test", "/page", "", "json")
	cache.delete(jsonKey)
	fromHTML := serveISRRequest(t, h, pagesReq("build-1"), next)
	if fromHTML.Header().Get(isrCacheHeader) != "HIT" || fromHTML.Body.String() != `{"v":1}` {
		t.Fatalf("pages from cached html = %q body=%q", fromHTML.Header().Get(isrCacheHeader), fromHTML.Body.String())
	}
	if cache.get(jsonKey) != nil {
		t.Fatal("fallback from cached HTML must not store a JSON entry")
	}

	// Once the cached HTML is stale it no longer answers Pages requests.
	htmlKey := isrEntryKey("proj_1", "dep_1", "app.test", "/page", "", "html")
	entry := cache.get(htmlKey)
	entry.createdAt = entry.createdAt.Add(-2 * time.Minute)
	origin.set(200, http.Header{
		"Content-Type":        {"application/json"},
		"X-VoidPages":         {"true"},
		"X-VoidPages-Version": {"2"},
		"X-VoidPages-Build":   {"build-1"},
	}, `{"v":9}`)
	live := serveISRRequest(t, h, pagesReq("build-1"), next)
	if live.Body.String() != `{"v":9}` || origin.calls.Load() != 3 {
		t.Fatalf("stale html pages miss = %q calls=%d", live.Body.String(), origin.calls.Load())
	}
}

func TestISRPagesEmbeddedScriptAndDeferredRejection(t *testing.T) {
	table := isrTable(t, nil)
	h := testHandler(t, table)
	origin := &isrOrigin{}
	origin.set(200, http.Header{
		"Content-Type":      {"text/html"},
		"X-VoidPages-Build": {"b1"},
	}, `<html><script id="__VOID_PAGE_DATA__" type="application/json">{"v":2}</script></html>`)
	next := origin.handler()
	serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	pages := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", map[string]string{
		"X-VoidPages": "true", "X-VoidPages-Version": "2", "X-VoidPages-Build": "b1",
	}), next)
	if pages.Body.String() != `{"v":2}` || pages.Header().Get(isrCacheHeader) != "HIT" {
		t.Fatalf("embedded page data = %q (%q)", pages.Body.String(), pages.Header().Get(isrCacheHeader))
	}

	// Deferred document-only page data must not populate the JSON variant.
	origin.set(200, http.Header{
		"Content-Type":     {"text/html"},
		"x-void-page-data": {`{"deferred":true}`},
	}, `<html>deferred</html>`)
	serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/deferred", nil), next)
	res := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/deferred", map[string]string{
		"X-VoidPages": "true", "X-VoidPages-Version": "2",
	}), next)
	if res.Header().Get(isrCacheHeader) == "HIT" && res.Body.String() == `{"deferred":true}` {
		t.Fatal("deferred page data must not answer a Pages request")
	}
}

func TestISRStaleWhileRevalidateRefreshesOnceAndWakes(t *testing.T) {
	upstreamStarted := make(chan struct{}, 4)
	releaseUpstream := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		select {
		case upstreamStarted <- struct{}{}:
		default:
		}
		<-releaseUpstream
		w.Header().Set("Content-Type", "text/html")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("<html>v2</html>"))
	}))
	defer upstream.Close()

	var wakeCalls atomic.Int32
	var wakeHost, wakeSecret atomic.Value
	wake := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/v1/edge/wake" {
			t.Errorf("wake path = %q", r.URL.Path)
		}
		wakeCalls.Add(1)
		wakeHost.Store(r.Host)
		wakeSecret.Store(r.Header.Get(edgeSecretHeader))
		w.WriteHeader(http.StatusOK)
	}))
	defer wake.Close()

	table := &Table{
		RunnerUpstream:     strings.TrimPrefix(wake.URL, "http://"),
		EdgeInternalSecret: "edge-secret-test",
		Exact: map[string]Route{
			"app.test": {
				Kind:      KindTenant,
				ProjectID: "proj_1",
				Upstream:  strings.TrimPrefix(upstream.URL, "http://"),
				Asleep:    true,
				ISR: &ISRPolicy{
					DeploymentID: "dep_1",
					SSR:          true,
					ManifestType: "void",
					Revalidate:   new(uint64(60)),
				},
			},
		},
	}
	h := testHandler(t, table)
	cache := isrStoreFromShared()
	now := time.Unix(1_700_000_000, 0)
	cache.now = func() time.Time { return now }

	origin := &isrOrigin{}
	origin.set(200, http.Header{"Content-Type": {"text/html"}}, `<html>v1</html>`)
	next := origin.handler()
	first := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	if first.Header().Get(isrCacheHeader) != "MISS" {
		t.Fatalf("warm miss = %q", first.Header().Get(isrCacheHeader))
	}
	// Fresh hit while asleep must not wake anyone.
	if wakeCalls.Load() != 0 {
		t.Fatalf("fresh hit woke the app %d times", wakeCalls.Load())
	}

	done := make(chan string, 4)
	cache.mu.Lock()
	cache.refreshDone = func(key string) {
		done <- key
	}
	cache.mu.Unlock()
	now = now.Add(2 * time.Minute) // past the 60 s TTL

	stale := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	if stale.Header().Get(isrCacheHeader) != "STALE" || stale.Body.String() != `<html>v1</html>` {
		t.Fatalf("stale response = %q body=%q", stale.Header().Get(isrCacheHeader), stale.Body.String())
	}
	select {
	case <-upstreamStarted:
	case <-time.After(3 * time.Second):
		t.Fatal("background refresh did not reach the upstream")
	}
	// A second stale request while the refresh is in flight must not start a
	// second refresh.
	second := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	if second.Header().Get(isrCacheHeader) != "STALE" {
		t.Fatalf("second stale = %q", second.Header().Get(isrCacheHeader))
	}
	if wakeCalls.Load() != 1 {
		t.Fatalf("wake calls = %d, want 1", wakeCalls.Load())
	}
	if got := wakeHost.Load(); got != "app.test" {
		t.Fatalf("wake host = %v, want app.test", got)
	}
	if got := wakeSecret.Load(); got != "edge-secret-test" {
		t.Fatalf("wake edge secret = %v, want edge-secret-test", got)
	}
	close(releaseUpstream)
	select {
	case <-done:
	case <-time.After(3 * time.Second):
		t.Fatal("refresh did not finish")
	}
	if origin.calls.Load() != 1 {
		t.Fatalf("next handler calls = %d, want 1 (stale must not call next)", origin.calls.Load())
	}

	fresh := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	if fresh.Header().Get(isrCacheHeader) != "HIT" || fresh.Body.String() != "<html>v2</html>" {
		t.Fatalf("refreshed hit = %q body=%q", fresh.Header().Get(isrCacheHeader), fresh.Body.String())
	}
	if wakeCalls.Load() != 1 {
		t.Fatalf("refreshed hit must not wake, wake calls = %d", wakeCalls.Load())
	}
}

func TestISRDeploymentScopingStartsCold(t *testing.T) {
	table := isrTable(t, nil)
	h := testHandler(t, table)
	origin := &isrOrigin{}
	origin.set(200, http.Header{"Content-Type": {"text/html"}}, `<html>dep1</html>`)
	next := origin.handler()
	serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	hit := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	if hit.Header().Get(isrCacheHeader) != "HIT" {
		t.Fatalf("dep1 hit = %q", hit.Header().Get(isrCacheHeader))
	}

	nextTable := &Table{
		Generation: 2,
		Exact: map[string]Route{
			"app.test": {
				Kind:      KindTenant,
				ProjectID: "proj_1",
				Upstream:  "127.0.0.1:1",
				ISR: &ISRPolicy{
					DeploymentID: "dep_2",
					SSR:          true,
					ManifestType: "void",
					Revalidate:   new(uint64(60)),
				},
			},
		},
	}
	if _, err := shared.install(nextTable); err != nil {
		t.Fatalf("install dep2 table: %v", err)
	}
	origin.set(200, http.Header{"Content-Type": {"text/html"}}, `<html>dep2</html>`)
	cold := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	if cold.Header().Get(isrCacheHeader) != "MISS" || cold.Body.String() != `<html>dep2</html>` {
		t.Fatalf("new deployment must start cold: %q body=%q", cold.Header().Get(isrCacheHeader), cold.Body.String())
	}
	if origin.calls.Load() != 2 {
		t.Fatalf("origin calls = %d, want 2", origin.calls.Load())
	}
}

func TestISRLRUBounds(t *testing.T) {
	cache := newISRCache(isrStoreLimits{maxEntries: 2, maxBytes: 1024, maxEntry: 512})
	put := func(key string, body string) {
		cache.put(&isrEntry{
			key: key, projectID: "p", deploymentID: "d", host: "h",
			normalizedPath: strings.TrimPrefix(key, "/"), kind: "html",
			status: 200, headers: http.Header{"Content-Type": {"text/html"}},
			body: []byte(body), createdAt: time.Unix(1, 0), ttl: 60, fingerprint: "f",
		})
	}
	put("/a", "a")
	put("/b", "b")
	// Touch /a so /b is the LRU tail.
	if cache.get("/a") == nil {
		t.Fatal("missing /a")
	}
	put("/c", "c")
	if cache.len() != 2 {
		t.Fatalf("entries = %d, want 2", cache.len())
	}
	if cache.get("/b") != nil {
		t.Fatal("least recently used entry must be evicted")
	}
	if cache.get("/a") == nil || cache.get("/c") == nil {
		t.Fatal("recent entries must survive")
	}
	// Byte bound: evict until the new entry fits.
	put("/big", strings.Repeat("x", 400))
	if cache.byteCount() > 1024 {
		t.Fatalf("cache bytes = %d over bound", cache.byteCount())
	}
	// Oversized entries are refused without disturbing the store.
	before := cache.len()
	put("/huge", strings.Repeat("x", 600))
	if cache.len() != before {
		t.Fatalf("oversized entry changed len: %d -> %d", before, cache.len())
	}

	// Handler-level: an oversized response is not cached and still served.
	table := isrTable(t, nil)
	h := testHandler(t, table)
	shared.mu.Lock()
	shared.isr = newISRCache(isrStoreLimits{maxEntries: 4, maxBytes: 2048, maxEntry: 128})
	shared.mu.Unlock()
	origin := &isrOrigin{}
	origin.set(200, http.Header{"Content-Type": {"text/html"}}, strings.Repeat("z", 400))
	next := origin.handler()
	for range 2 {
		res := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
		if res.Body.Len() != 400 {
			t.Fatalf("oversized response body len = %d", res.Body.Len())
		}
	}
	if origin.calls.Load() != 2 {
		t.Fatalf("oversized response must not be cached, calls=%d", origin.calls.Load())
	}
}

func TestISRPurge(t *testing.T) {
	table := &Table{
		Exact: map[string]Route{
			"a.test": {
				Kind:      KindTenant,
				ProjectID: "proj_a",
				Upstream:  "127.0.0.1:1",
				ISR: &ISRPolicy{
					DeploymentID: "dep_a", SSR: true, ManifestType: "void", Revalidate: new(uint64(60)),
				},
			},
			"b.test": {
				Kind:      KindTenant,
				ProjectID: "proj_b",
				Upstream:  "127.0.0.1:1",
				ISR: &ISRPolicy{
					DeploymentID: "dep_b", SSR: true, ManifestType: "void", Revalidate: new(uint64(60)),
				},
			},
		},
	}
	h := testHandler(t, table)
	origin := &isrOrigin{}
	origin.set(200, http.Header{"Content-Type": {"text/html"}}, `<html>x</html>`)
	next := origin.handler()
	serveISRRequest(t, h, isrTestRequest("GET", "http://a.test/about", nil), next)
	serveISRRequest(t, h, isrTestRequest("GET", "http://a.test/contact", nil), next)
	serveISRRequest(t, h, isrTestRequest("GET", "http://b.test/about", nil), next)
	if origin.calls.Load() != 3 {
		t.Fatalf("warm calls = %d", origin.calls.Load())
	}

	doPurge := func(body string) (int, map[string]any) {
		req := httptest.NewRequest("POST", "/edge/isr/purge", strings.NewReader(body))
		rec := httptest.NewRecorder()
		if err := handleISRPurge(rec, req); err != nil {
			t.Fatalf("purge: %v", err)
		}
		var out map[string]any
		_ = json.Unmarshal(rec.Body.Bytes(), &out)
		return rec.Code, out
	}
	code, out := doPurge(`{"project_id":"proj_a","paths":["/about/"]}`)
	if code != 200 || out["purged"] != float64(1) {
		t.Fatalf("path purge = %d %v", code, out)
	}
	// /about for proj_a now misses; /contact and proj_b's /about stay cached.
	aAbout := serveISRRequest(t, h, isrTestRequest("GET", "http://a.test/about", nil), next)
	if aAbout.Header().Get(isrCacheHeader) != "MISS" {
		t.Fatalf("purged path = %q", aAbout.Header().Get(isrCacheHeader))
	}
	aContact := serveISRRequest(t, h, isrTestRequest("GET", "http://a.test/contact", nil), next)
	if aContact.Header().Get(isrCacheHeader) != "HIT" {
		t.Fatalf("unpurged path = %q", aContact.Header().Get(isrCacheHeader))
	}
	bAbout := serveISRRequest(t, h, isrTestRequest("GET", "http://b.test/about", nil), next)
	if bAbout.Header().Get(isrCacheHeader) != "HIT" {
		t.Fatalf("other project = %q", bAbout.Header().Get(isrCacheHeader))
	}

	code, out = doPurge(`{"project_id":"proj_a","all":true}`)
	if code != 200 || out["purged"] != float64(2) {
		t.Fatalf("all purge = %d %v", code, out)
	}
	again := serveISRRequest(t, h, isrTestRequest("GET", "http://a.test/contact", nil), next)
	if again.Header().Get(isrCacheHeader) != "MISS" {
		t.Fatalf("all purge left entry: %q", again.Header().Get(isrCacheHeader))
	}

	// Invalid method/body are refused on the admin route.
	bad := httptest.NewRecorder()
	if err := handleISRPurge(bad, httptest.NewRequest("GET", "/edge/isr/purge", nil)); err == nil {
		t.Fatal("GET purge must be refused")
	}
	bad = httptest.NewRecorder()
	if err := handleISRPurge(bad, httptest.NewRequest("POST", "/edge/isr/purge", strings.NewReader("{}"))); err == nil {
		t.Fatal("missing project_id must be refused")
	}
}

func TestISRDeferredPagesPayloadNotServed(t *testing.T) {
	// Guard that the deferred rejection also works through the JSON helper.
	if got := pageDataFromResponse(http.Header{"x-void-page-data": {`{"deferred":true}`}}, nil); got != "" {
		t.Fatalf("deferred header payload = %q", got)
	}
	if got := pageDataFromResponse(http.Header{}, []byte(`<script id="__VOID_PAGE_DATA__">{"deferred":{"a":1}}</script>`)); got != "" {
		t.Fatalf("deferred embedded payload = %q", got)
	}
	if got := pageDataFromResponse(http.Header{}, []byte(`<script id='__VOID_PAGE_DATA__'>{"ok":true}</script>`)); got != `{"ok":true}` {
		t.Fatalf("valid embedded payload = %q", got)
	}
}
