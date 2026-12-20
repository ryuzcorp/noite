package edge

import (
	"context"
	"net/http"
	"net/http/httptest"
	"regexp"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/caddyserver/caddy/v2"
	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
)

func waitRefresh(t *testing.T, done <-chan string) {
	t.Helper()
	select {
	case <-done:
	case <-time.After(3 * time.Second):
		t.Fatal("refresh did not finish")
	}
}

func installRefreshDone(cache *isrCache, ch chan string) {
	cache.mu.Lock()
	cache.refreshDone = func(key string) {
		select {
		case ch <- key:
		default:
		}
	}
	cache.mu.Unlock()
}

// H1: refresh never copies client forwarding/trace headers; it sets its own
// X-Forwarded-Host/Proto and a fresh traceparent from an allowlist.
func TestISRRefreshHeadersSanitized(t *testing.T) {
	var mu sync.Mutex
	var got []http.Header
	var hosts []string
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		got = append(got, r.Header.Clone())
		hosts = append(hosts, r.Host)
		mu.Unlock()
		w.Header().Set("Content-Type", "text/html")
		_, _ = w.Write([]byte("<html>render</html>"))
	}))
	defer upstream.Close()

	table := isrTable(t, func(r *Route) {
		r.Upstream = strings.TrimPrefix(upstream.URL, "http://")
	})
	h := testHandler(t, table)
	cache := isrStoreFromShared()
	var nowUnix atomic.Int64
	nowUnix.Store(1_700_000_000)
	cache.now = func() time.Time { return time.Unix(nowUnix.Load(), 0) }
	done := make(chan string, 4)
	installRefreshDone(cache, done)

	warm := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", map[string]string{
		"Accept": "text/html", "Accept-Language": "fr", "User-Agent": "warm-agent",
	}), caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		w.Header().Set("Content-Type", "text/html")
		_, _ = w.Write([]byte("<html>warm</html>"))
		return nil
	}))
	if warm.Header().Get(isrCacheHeader) != "MISS" {
		t.Fatalf("warm = %q", warm.Header().Get(isrCacheHeader))
	}
	if len(got) != 0 {
		t.Fatal("warm miss must not call upstream")
	}
	nowUnix.Add(120) // past the 60 s TTL

	clientTrace := "00-11111111111111111111111111111111-2222222222222222-01"
	stale := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", map[string]string{
		"Accept":            "text/html",
		"Accept-Language":   "de",
		"User-Agent":        "refresh-agent",
		"X-Forwarded-Host":  "evil.example",
		"X-Forwarded-Proto": "https",
		"X-Forwarded-For":   "6.6.6.6",
		"X-Noite-Client-Ip": "6.6.6.6",
		"Forwarded":         "for=6.6.6.6;host=evil.example;proto=https",
		"traceparent":       clientTrace,
		"X-Noite-Project":   "evil-project",
	}), caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		t.Error("stale hit must not call next")
		return nil
	}))
	if stale.Header().Get(isrCacheHeader) != "STALE" {
		t.Fatalf("stale = %q", stale.Header().Get(isrCacheHeader))
	}
	waitRefresh(t, done)

	mu.Lock()
	defer mu.Unlock()
	if len(got) != 1 {
		t.Fatalf("refresh upstream calls = %d, want 1", len(got))
	}
	refresh := got[0]
	if host := hosts[0]; host != "app.test" {
		t.Fatalf("refresh Host = %q, want app.test", host)
	}
	if v := refresh.Get("X-Forwarded-Host"); v != "app.test" {
		t.Fatalf("refresh X-Forwarded-Host = %q, want app.test", v)
	}
	if v := refresh.Get("X-Forwarded-Proto"); v != "http" {
		t.Fatalf("refresh X-Forwarded-Proto = %q, want original http", v)
	}
	tp := refresh.Get("traceparent")
	if tp == clientTrace || !regexp.MustCompile(`^00-[0-9a-f]{32}-[0-9a-f]{16}-01$`).MatchString(tp) {
		t.Fatalf("refresh traceparent = %q (client %q)", tp, clientTrace)
	}
	for _, name := range []string{"Forwarded", "X-Forwarded-For", "X-Noite-Client-Ip", "X-Noite-Project"} {
		if v := refresh.Get(name); v != "" {
			t.Errorf("refresh leaked %s = %q", name, v)
		}
	}
	if refresh.Get("Accept") != "text/html" || refresh.Get("Accept-Language") != "de" || refresh.Get("User-Agent") != "refresh-agent" {
		t.Errorf("refresh allowlisted headers = %q %q %q", refresh.Get("Accept"), refresh.Get("Accept-Language"), refresh.Get("User-Agent"))
	}
}

// M1: Hosts with a port/case/trailing dot bypass the shared key; app requests
// strip client X-Forwarded-Host/Forwarded before next but keep X-Forwarded-For.
func TestISRHostExactAndForwardedStripping(t *testing.T) {
	table := isrTable(t, nil)
	h := testHandler(t, table)
	origin := &isrOrigin{}
	origin.set(200, http.Header{"Content-Type": {"text/html"}}, "<html>v1</html>")
	next := origin.handler()

	serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	hit := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	if hit.Header().Get(isrCacheHeader) != "HIT" {
		t.Fatalf("baseline hit = %q", hit.Header().Get(isrCacheHeader))
	}
	for _, host := range []string{"app.test:1234", "APP.test", "app.test."} {
		before := origin.calls.Load()
		req := isrTestRequest("GET", "http://app.test/page", nil)
		req.Host = host
		res := serveISRRequest(t, h, req, next)
		if origin.calls.Load() != before+1 {
			t.Errorf("Host %q must bypass cache", host)
		}
		if res.Header().Get(isrCacheHeader) != "" {
			t.Errorf("Host %q carried x-isr-cache=%q", host, res.Header().Get(isrCacheHeader))
		}
	}
	if after := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next); after.Header().Get(isrCacheHeader) != "HIT" {
		t.Fatalf("downstream key broken: %q", after.Header().Get(isrCacheHeader))
	}

	var seen http.Header
	nextSeen := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		seen = r.Header.Clone()
		w.WriteHeader(http.StatusNoContent)
		return nil
	})
	req := isrTestRequest("POST", "http://app.test/page", nil)
	req.Header.Set("X-Forwarded-Host", "evil.example")
	req.Header.Set("Forwarded", "for=6.6.6.6")
	req.Header.Set("X-Forwarded-For", "1.2.3.4")
	req.Header["x-forwarded-host"] = []string{"lowercase.evil"}
	_ = serveISRRequest(t, h, req, nextSeen)
	for _, name := range []string{"X-Forwarded-Host", "x-forwarded-host", "Forwarded"} {
		for key := range seen {
			if strings.EqualFold(key, name) {
				t.Errorf("client %s reached next: %v", name, seen)
			}
		}
	}
	if got := seen.Get("X-Forwarded-For"); got != "1.2.3.4" {
		t.Fatalf("X-Forwarded-For must stay for trusted-proxy client IP, got %q", got)
	}
}

// M2: refresh re-reads the route and refuses protected/gated routes; Void
// access routes refresh through the gate and abort on identity/refusal.
func TestISRRefreshRouteGuardAndVoidAccessGate(t *testing.T) {
	var upstreamCalls atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		n := upstreamCalls.Add(1)
		w.Header().Set("Content-Type", "text/html")
		_, _ = w.Write([]byte("<html>refresh-" + strings.Repeat("x", int(n)) + "</html>"))
	}))
	defer upstream.Close()

	for _, tc := range []struct {
		name   string
		modify func(*Route)
	}{
		{"protected", func(r *Route) { r.Protected = true }},
		{"gated", func(r *Route) { r.Kind = KindEnv; r.Gated = true }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			table := isrTable(t, func(r *Route) { r.Upstream = strings.TrimPrefix(upstream.URL, "http://") })
			h := testHandler(t, table)
			cache := isrStoreFromShared()
			var nowUnix atomic.Int64
			nowUnix.Store(1_700_000_000)
			cache.now = func() time.Time { return time.Unix(nowUnix.Load(), 0) }
			done := make(chan string, 4)
			installRefreshDone(cache, done)
			before := upstreamCalls.Load()
			origin := &isrOrigin{}
			origin.set(200, http.Header{"Content-Type": {"text/html"}}, "<html>old</html>")
			serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), origin.handler())
			key := isrEntryKey("proj_1", "dep_1", "app.test", "/page", "", "html")
			entry := cache.get(key)
			if entry == nil {
				t.Fatal("expected warm entry")
			}
			oldRoute := table.Exact["app.test"]

			nextTable := isrTable(t, func(r *Route) {
				r.Upstream = strings.TrimPrefix(upstream.URL, "http://")
				tc.modify(r)
			})
			nextTable.Generation = 2
			if _, err := shared.install(nextTable); err != nil {
				t.Fatalf("install guarded table: %v", err)
			}
			// A stale request against the guarded route bypasses ISR entirely.
			nowUnix.Add(120)
			bypass := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), origin.handler())
			if bypass.Header().Get(isrCacheHeader) == "STALE" || bypass.Header().Get(isrCacheHeader) == "HIT" {
				t.Fatalf("guarded route served cache: %q", bypass.Header().Get(isrCacheHeader))
			}
			// An already-scheduled refresh re-reads the current route and aborts.
			refresh := &isrRequest{
				route: oldRoute, table: table, policy: oldRoute.ISR, host: "app.test",
				pathname: "/page", normalizedPath: "page", projectID: "proj_1",
				deploymentID: "dep_1", htmlKey: key, ttl: 60,
				fingerprint: routeFingerprint(oldRoute, table.CookiePrefix),
			}
			job := refresh.snapshotRefreshJob(cache, entry)
			if !cache.beginRefresh(key) {
				t.Fatal("beginRefresh")
			}
			go runISRRefresh(cache, job)
			waitRefresh(t, done)
			if got := upstreamCalls.Load(); got != before {
				t.Fatalf("refresh reached upstream on %s route: %d -> %d", tc.name, before, got)
			}
			if cache.get(key) == nil {
				t.Fatal("aborted refresh must leave the stale entry in place")
			}
		})
	}

	t.Run("void-access-gate", func(t *testing.T) {
		var gateCalls atomic.Int32
		var gateHost, gateProject, gateSecret atomic.Value
		var deny atomic.Bool
		deny.Store(true)
		gate := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path != "/v1/edge/void-access" {
				t.Errorf("gate path = %q", r.URL.Path)
			}
			gateCalls.Add(1)
			gateHost.Store(r.Host)
			gateProject.Store(r.Header.Get("X-Noite-Project"))
			gateSecret.Store(r.Header.Get(edgeSecretHeader))
			if deny.Load() {
				w.Header().Set("Void-Access-Project", "proj_1")
			}
			w.WriteHeader(http.StatusOK)
		}))
		defer gate.Close()

		table := &Table{
			RunnerUpstream:     strings.TrimPrefix(gate.URL, "http://"),
			EdgeInternalSecret: "edge-secret-test",
			Exact: map[string]Route{
				"app.test": {
					Kind:       KindTenant,
					ProjectID:  "proj_1",
					Upstream:   strings.TrimPrefix(upstream.URL, "http://"),
					VoidAccess: true,
					ISR: &ISRPolicy{
						DeploymentID: "dep_1", SSR: true, ManifestType: "void", Revalidate: new(uint64(60)),
					},
				},
			},
		}
		h := testHandler(t, table)
		cache := isrStoreFromShared()
		var nowUnix atomic.Int64
		nowUnix.Store(1_700_000_000)
		cache.now = func() time.Time { return time.Unix(nowUnix.Load(), 0) }
		done := make(chan string, 4)
		installRefreshDone(cache, done)
		origin := &isrOrigin{}
		origin.set(200, http.Header{"Content-Type": {"text/html"}}, "<html>old</html>")
		next := origin.handler()
		serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
		before := upstreamCalls.Load()
		nowUnix.Add(120)

		stale := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
		if stale.Header().Get(isrCacheHeader) != "STALE" {
			t.Fatalf("stale = %q", stale.Header().Get(isrCacheHeader))
		}
		waitRefresh(t, done)
		if gateCalls.Load() != 1 || gateHost.Load() != "app.test" || gateProject.Load() != "proj_1" {
			t.Fatalf("gate call = %d host=%v project=%v", gateCalls.Load(), gateHost.Load(), gateProject.Load())
		}
		if gateSecret.Load() != "edge-secret-test" {
			t.Fatalf("gate edge secret = %v, want edge-secret-test", gateSecret.Load())
		}
		if upstreamCalls.Load() != before {
			t.Fatal("denied gate must abort refresh before upstream")
		}

		deny.Store(false)
		stale2 := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
		if stale2.Header().Get(isrCacheHeader) != "STALE" {
			t.Fatalf("second stale = %q", stale2.Header().Get(isrCacheHeader))
		}
		waitRefresh(t, done)
		if upstreamCalls.Load() != before+1 {
			t.Fatalf("allowed gate must refresh upstream, calls=%d want %d", upstreamCalls.Load(), before+1)
		}
	})
}

// M2: responses carrying identity on either side are never stored.
func TestISRRefusesIdentityResponses(t *testing.T) {
	t.Run("response-header", func(t *testing.T) {
		table := isrTable(t, nil)
		h := testHandler(t, table)
		origin := &isrOrigin{}
		origin.set(200, http.Header{
			"Content-Type": {"text/html"}, "Void-Access-Project": {"proj_1"},
		}, "<html>identity</html>")
		next := origin.handler()
		serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
		serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
		if origin.calls.Load() != 2 {
			t.Fatalf("identity response cached, calls=%d", origin.calls.Load())
		}
	})
	t.Run("request-set-by-next", func(t *testing.T) {
		table := isrTable(t, nil)
		h := testHandler(t, table)
		var calls atomic.Int32
		next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
			calls.Add(1)
			r.Header.Set("Void-Access-Project", "proj_1")
			w.Header().Set("Content-Type", "text/html")
			_, _ = w.Write([]byte("<html>identity</html>"))
			return nil
		})
		serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
		serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
		if calls.Load() != 2 {
			t.Fatalf("identity request cached, calls=%d", calls.Load())
		}
	})
}

// M3: fair-share per-project quotas and a per-path variant cap.
func TestISRProjectQuotasAndVariantCap(t *testing.T) {
	if got := defaultISRLimits().maxEntry; got != 1<<20 {
		t.Fatalf("default maxEntry = %d, want 1 MiB", got)
	}
	put := func(c *isrCache, project, key, variant, body string) {
		c.put(&isrEntry{
			key: key, projectID: project, deploymentID: "dep_" + project, host: "h",
			normalizedPath: "/p", variantURL: variant, kind: "html",
			status: 200, headers: http.Header{"Content-Type": {"text/html"}},
			body: []byte(body), createdAt: time.Unix(1, 0), ttl: 60, fingerprint: "f",
		})
	}
	cache := newISRCache(isrStoreLimits{
		maxEntries: 10, maxBytes: 1 << 20, maxEntry: 1024,
		maxProjectEntries: 2, maxProjectBytes: 1 << 20, maxVariantsPerPath: 2,
	})
	put(cache, "p1", "p1/a", "", "a")
	put(cache, "p1", "p1/b", "", "b")
	put(cache, "p2", "p2/x", "", "x")
	put(cache, "p1", "p1/c", "", "c")
	if cache.get("p1/a") != nil {
		t.Fatal("project entry quota must evict p1's oldest entry")
	}
	if cache.get("p1/b") == nil || cache.get("p1/c") == nil || cache.get("p2/x") == nil {
		t.Fatal("project quota evicted wrong project or newest entries")
	}

	// Variant cap: a random query cannot grow variants past the cap, while
	// existing variants still update and a new project/path starts fresh.
	vc := newISRCache(isrStoreLimits{
		maxEntries: 20, maxBytes: 1 << 20, maxEntry: 1024,
		maxProjectEntries: 20, maxProjectBytes: 1 << 20, maxVariantsPerPath: 2,
	})
	put(vc, "p1", "v1", "http://h/p?q=1", "1")
	put(vc, "p1", "v2", "http://h/p?q=2", "2")
	put(vc, "p1", "v3", "http://h/p?q=3", "3")
	if vc.get("v3") != nil {
		t.Fatal("variant cap must refuse the third variant")
	}
	put(vc, "p1", "v1", "http://h/p?q=1", "1b")
	if vc.get("v1") == nil {
		t.Fatal("existing variant must remain updatable at the cap")
	}
	put(vc, "p2", "v4", "http://h/p?q=4", "4")
	if vc.get("v4") == nil {
		t.Fatal("variant cap must be per project/path")
	}

	// Byte quota: one project cannot consume beyond its byte share and evict
	// another project's entries.
	bc := newISRCache(isrStoreLimits{
		maxEntries: 20, maxBytes: 1 << 20, maxEntry: 1024,
		maxProjectEntries: 20, maxProjectBytes: 500, maxVariantsPerPath: 20,
	})
	put(bc, "p1", "b1", "", strings.Repeat("a", 300))
	put(bc, "p1", "b2", "", strings.Repeat("b", 300))
	put(bc, "p2", "b3", "", strings.Repeat("c", 100))
	if bc.get("b1") != nil {
		t.Fatal("project byte quota must evict p1's oldest entry")
	}
	if bc.get("b2") == nil || bc.get("b3") == nil {
		t.Fatal("project byte quota must preserve p2")
	}
}

// M4: capture budget exhaustion passes through, early uncacheable headers
// pass through without buffering, and Flush is honored in passthrough.
func TestISRCaptureBudgetAndEarlyPassthrough(t *testing.T) {
	oldLimit := isrCaptureBudgetLimit
	defer func() {
		isrCaptureBudgetLimit = oldLimit
		isrCaptureBudgetUsed.Store(0)
	}()
	isrCaptureBudgetLimit = 32
	isrCaptureBudgetUsed.Store(0)

	table := isrTable(t, nil)
	h := testHandler(t, table)
	var calls atomic.Int32
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		calls.Add(1)
		w.Header().Set("Content-Type", "text/html")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(strings.Repeat("a", 20)))
		_ = http.NewResponseController(w).Flush()
		_, _ = w.Write([]byte(strings.Repeat("b", 20)))
		return nil
	})
	for i := range 2 {
		res := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
		if res.Body.Len() != 40 {
			t.Fatalf("request %d body len = %d, want 40", i, res.Body.Len())
		}
		if !res.Flushed {
			t.Fatalf("request %d: pending Flush was not honored on passthrough", i)
		}
	}
	if calls.Load() != 2 {
		t.Fatalf("budget-exhausted capture must pass through, calls=%d", calls.Load())
	}
	if used := isrCaptureBudgetUsed.Load(); used != 0 {
		t.Fatalf("capture budget leaked: used=%d", used)
	}
	isrCaptureBudgetLimit = oldLimit

	for _, tc := range []struct {
		name   string
		header http.Header
	}{
		{"set-cookie", http.Header{"Content-Type": {"text/html"}, "Set-Cookie": {"a=b"}}},
		{"no-store", http.Header{"Content-Type": {"text/html"}, "Cache-Control": {"no-store"}}},
		{"policy-marker-mismatch", http.Header{"Content-Type": {"text/html"}, sharedCachePolicyHeader: {"3"}}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			table := isrTable(t, nil)
			h := testHandler(t, table)
			var calls atomic.Int32
			next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
				calls.Add(1)
				for name, values := range tc.header {
					for _, value := range values {
						w.Header().Add(name, value)
					}
				}
				w.WriteHeader(http.StatusOK)
				_, _ = w.Write([]byte("<html>private</html>"))
				_ = http.NewResponseController(w).Flush()
				return nil
			})
			rec := &flushCountingRecorder{header: make(http.Header)}
			if err := h.ServeHTTP(rec, isrTestRequest("GET", "http://app.test/page", nil), next); err != nil {
				t.Fatalf("ServeHTTP: %v", err)
			}
			if rec.body.String() != "<html>private</html>" {
				t.Fatalf("body = %q", rec.body.String())
			}
			if rec.flushes != 1 {
				t.Fatalf("passthrough flushes = %d, want 1", rec.flushes)
			}
			serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
			if calls.Load() != 2 {
				t.Fatalf("uncacheable response was cached, calls=%d", calls.Load())
			}
		})
	}
}

type flushCountingRecorder struct {
	header  http.Header
	status  int
	body    strings.Builder
	flushes int
}

func (r *flushCountingRecorder) Header() http.Header { return r.header }
func (r *flushCountingRecorder) WriteHeader(status int) {
	if r.status == 0 {
		r.status = status
	}
}
func (r *flushCountingRecorder) Write(p []byte) (int, error) {
	if r.status == 0 {
		r.status = http.StatusOK
	}
	return r.body.Write(p)
}
func (r *flushCountingRecorder) Flush() { r.flushes++ }

// L1: purge epoch is per project and checked on miss-path storage too.
func TestISRPerProjectEpoch(t *testing.T) {
	cache := newISRCache(defaultISRLimits())
	beforeA := cache.epochNow("p1")
	beforeB := cache.epochNow("p2")
	cache.purge("p1", true, nil)
	if cache.epochNow("p1") == beforeA {
		t.Fatal("purge must bump the project epoch")
	}
	if cache.epochNow("p2") != beforeB {
		t.Fatal("one project's purge must not bump another's epoch")
	}

	// A purge during a miss render must prevent storing the pre-purge render.
	table := isrTable(t, nil)
	h := testHandler(t, table)
	var calls atomic.Int32
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		calls.Add(1)
		isrStoreFromShared().purge("proj_1", true, nil)
		w.Header().Set("Content-Type", "text/html")
		_, _ = w.Write([]byte("<html>race</html>"))
		return nil
	})
	first := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/race", nil), next)
	if first.Body.String() != "<html>race</html>" {
		t.Fatalf("race body = %q", first.Body.String())
	}
	second := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/race", nil), next)
	if calls.Load() != 2 || second.Header().Get(isrCacheHeader) == "HIT" {
		t.Fatalf("pre-purge render was stored: calls=%d cache=%q", calls.Load(), second.Header().Get(isrCacheHeader))
	}
}

func TestISRRefreshEpochPerProject(t *testing.T) {
	for _, tc := range []struct {
		name         string
		purgeProject string
		wantHit      bool
	}{
		{"same-project-purge-cancels-refresh", "proj_1", false},
		{"other-project-purge-keeps-refresh", "proj_2", true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			started := make(chan struct{}, 1)
			release := make(chan struct{})
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				select {
				case started <- struct{}{}:
				default:
				}
				<-release
				w.Header().Set("Content-Type", "text/html")
				_, _ = w.Write([]byte("<html>v2</html>"))
			}))
			defer upstream.Close()
			table := isrTable(t, func(r *Route) {
				r.Upstream = strings.TrimPrefix(upstream.URL, "http://")
			})
			h := testHandler(t, table)
			cache := isrStoreFromShared()
			var nowUnix atomic.Int64
			nowUnix.Store(1_700_000_000)
			cache.now = func() time.Time { return time.Unix(nowUnix.Load(), 0) }
			done := make(chan string, 4)
			installRefreshDone(cache, done)
			origin := &isrOrigin{}
			origin.set(200, http.Header{"Content-Type": {"text/html"}}, "<html>v1</html>")
			next := origin.handler()
			serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
			nowUnix.Add(120)
			stale := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
			if stale.Header().Get(isrCacheHeader) != "STALE" {
				t.Fatalf("stale = %q", stale.Header().Get(isrCacheHeader))
			}
			select {
			case <-started:
			case <-time.After(3 * time.Second):
				t.Fatal("refresh did not reach upstream")
			}
			cache.purge(tc.purgeProject, true, nil)
			close(release)
			waitRefresh(t, done)
			after := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
			gotHit := after.Header().Get(isrCacheHeader) == "HIT"
			if gotHit != tc.wantHit {
				t.Fatalf("post-purge cache=%q hit=%v want hit=%v", after.Header().Get(isrCacheHeader), gotHit, tc.wantHit)
			}
			if tc.wantHit && after.Body.String() != "<html>v2</html>" {
				t.Fatalf("refreshed body = %q", after.Body.String())
			}
		})
	}
}

// ISR and hashed-asset fallback share the edge response chain:
// hits never run the fallback, and fallback responses are never stored.
func TestISRAssetFallbackOrdering(t *testing.T) {
	var fallbackCalls atomic.Int32
	fallback := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		fallbackCalls.Add(1)
		if r.URL.Path != assetFallbackPath {
			t.Errorf("fallback path = %q", r.URL.Path)
		}
		w.Header().Set("Content-Type", "text/javascript; charset=utf-8")
		w.Header().Set(assetFallbackHeader, "dep-old")
		w.Header().Set("Content-Length", "9")
		_, _ = w.Write([]byte("old asset"))
	}))
	defer fallback.Close()

	makeTable := func() *Table {
		tab := isrTable(t, func(r *Route) {
			r.ISR.Pages = []ISRPage{{Pattern: "/assets/app.js", Revalidate: new(uint64(60))}}
			r.ISR.Revalidate = nil
		})
		tab.RunnerUpstream = strings.TrimPrefix(fallback.URL, "http://")
		tab.EdgeInternalSecret = "edge-secret-test"
		return tab
	}

	t.Run("hit-never-triggers-fallback", func(t *testing.T) {
		table := makeTable()
		h := testHandler(t, table)
		route := table.Exact["app.test"]
		cache := isrStoreFromShared()
		now := time.Unix(1_700_000_000, 0)
		key := isrEntryKey("proj_1", "dep_1", "app.test", "/assets/app.js", "", "html")
		headers := make(http.Header)
		headers.Set("Content-Type", "text/html")
		headers.Set(sharedCachePolicyHeader, sharedCachePolicyVersion)
		cache.put(&isrEntry{
			key: key, projectID: "proj_1", deploymentID: "dep_1", host: "app.test",
			normalizedPath: "assets/app.js", kind: "html", status: http.StatusOK,
			headers: headers,
			body:    []byte("<html>cached page</html>"), createdAt: now, ttl: 60,
			fingerprint: routeFingerprint(route, table.CookiePrefix),
		})
		cache.now = func() time.Time { return now }
		req := isrTestRequest("GET", "http://app.test/assets/app.js", nil)
		repl := caddy.NewReplacer()
		repl.Set("http.reverse_proxy.upstream.hostport", route.Upstream)
		req = req.WithContext(context.WithValue(req.Context(), caddy.ReplacerCtxKey, repl))
		res := serveISRRequest(t, h, req, caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
			t.Error("ISR hit called next")
			return nil
		}))
		if res.Header().Get(isrCacheHeader) != "HIT" || res.Body.String() != "<html>cached page</html>" {
			t.Fatalf("hit = %q body=%q", res.Header().Get(isrCacheHeader), res.Body.String())
		}
		if fallbackCalls.Load() != 0 {
			t.Fatalf("ISR hit triggered asset fallback %d times", fallbackCalls.Load())
		}
	})

	t.Run("fallback-response-never-stored", func(t *testing.T) {
		table := makeTable()
		h := testHandler(t, table)
		route := table.Exact["app.test"]
		next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
			w.WriteHeader(http.StatusNotFound)
			_, _ = w.Write([]byte("not found"))
			return nil
		})
		doRequest := func() *httptest.ResponseRecorder {
			req := isrTestRequest("GET", "http://app.test/assets/app.js", nil)
			repl := caddy.NewReplacer()
			repl.Set("http.reverse_proxy.upstream.hostport", route.Upstream)
			req = req.WithContext(context.WithValue(req.Context(), caddy.ReplacerCtxKey, repl))
			return serveISRRequest(t, h, req, next)
		}
		first := doRequest()
		if first.Code != http.StatusOK || first.Body.String() != "old asset" ||
			first.Header().Get(assetFallbackHeader) != "dep-old" {
			t.Fatalf("first fallback = %d %q header=%q", first.Code, first.Body.String(), first.Header().Get(assetFallbackHeader))
		}
		second := doRequest()
		if second.Code != http.StatusOK || second.Body.String() != "old asset" {
			t.Fatalf("second fallback = %d %q", second.Code, second.Body.String())
		}
		if fallbackCalls.Load() != 2 {
			t.Fatalf("fallback calls = %d, want 2 (fallback response must not be cached)", fallbackCalls.Load())
		}
		key := isrEntryKey("proj_1", "dep_1", "app.test", "/assets/app.js", "", "html")
		if isrStoreFromShared().get(key) != nil {
			t.Fatal("asset fallback response was stored by ISR")
		}
	})
}

// L2: key on EscapedPath; Go normalize vector agrees with Rust (incl. `//`).
func TestISREscapedPathKeysAndNormalizeVector(t *testing.T) {
	for input, want := range map[string]string{
		"/": "__index__", "/about": "about", "/about/": "about", "about/": "about", "//": "",
	} {
		if got := normalizeIsrPath(input); got != want {
			t.Errorf("normalizeIsrPath(%q) = %q, want %q", input, got, want)
		}
	}
	table := isrTable(t, nil)
	h := testHandler(t, table)
	origin := &isrOrigin{}
	origin.body = func(r *http.Request) string { return "<html>" + r.URL.EscapedPath() + "</html>" }
	next := origin.handler()
	encoded := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/a%2Fb", nil), next)
	plain := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/a/b", nil), next)
	if encoded.Header().Get(isrCacheHeader) != "MISS" || plain.Header().Get(isrCacheHeader) != "MISS" {
		t.Fatalf("encoded/plain must occupy distinct keys: %q / %q", encoded.Header().Get(isrCacheHeader), plain.Header().Get(isrCacheHeader))
	}
	if encoded.Body.String() != "<html>/a%2Fb</html>" || plain.Body.String() != "<html>/a/b</html>" {
		t.Fatalf("bodies = %q / %q", encoded.Body.String(), plain.Body.String())
	}
	again := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/a%2Fb", nil), next)
	if again.Header().Get(isrCacheHeader) != "HIT" || again.Body.String() != "<html>/a%2Fb</html>" {
		t.Fatalf("encoded hit = %q %q", again.Header().Get(isrCacheHeader), again.Body.String())
	}
	if got := isrStoreFromShared().purge("proj_1", false, []string{"/a%2Fb"}); got != 1 {
		t.Fatalf("purge encoded path = %d, want 1", got)
	}
	if after := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/a%2Fb", nil), next); after.Header().Get(isrCacheHeader) != "MISS" {
		t.Fatalf("encoded path purge left hit: %q", after.Header().Get(isrCacheHeader))
	}
	if still := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/a/b", nil), next); still.Header().Get(isrCacheHeader) != "HIT" {
		t.Fatalf("plain path must survive encoded purge: %q", still.Header().Get(isrCacheHeader))
	}
}

// L3: the full variant URL is stored and compared on read.
func TestISRVariantURLComparedOnRead(t *testing.T) {
	table := isrTable(t, func(r *Route) {
		r.ISR.QueryAllowlist = []ISRAllowlistEntry{{Pattern: "/search", Params: []string{"q"}}}
	})
	h := testHandler(t, table)
	origin := &isrOrigin{}
	origin.body = func(r *http.Request) string { return "<html>" + r.URL.Query().Get("q") + "</html>" }
	next := origin.handler()
	first := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/search?q=a", nil), next)
	if first.Header().Get(isrCacheHeader) != "MISS" {
		t.Fatalf("warm = %q", first.Header().Get(isrCacheHeader))
	}
	entry := isrStoreFromShared().get(isrEntryKey("proj_1", "dep_1", "app.test", "/search", "http://app.test/search?q=a", "html"))
	if entry == nil || entry.variantURL != "http://app.test/search?q=a" {
		t.Fatalf("stored variantURL = %v", entry)
	}
	entry.variantURL = "http://app.test/search?q=other"
	res := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/search?q=a", nil), next)
	if res.Header().Get(isrCacheHeader) != "MISS" || res.Body.String() != "<html>a</html>" {
		t.Fatalf("variant URL mismatch must not serve entry: %q %q", res.Header().Get(isrCacheHeader), res.Body.String())
	}
}

// Correctness: 404/410 eviction on refresh waits for Void's 24h stale grace
// measured from stale onset; get's doc and header-presence bypass are pinned.
func TestISRRefreshStaleGraceAndHeaderPresence(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusNotFound)
	}))
	defer upstream.Close()
	table := isrTable(t, func(r *Route) { r.Upstream = strings.TrimPrefix(upstream.URL, "http://") })
	h := testHandler(t, table)
	cache := isrStoreFromShared()
	var nowUnix atomic.Int64
	nowUnix.Store(1_700_000_000)
	cache.now = func() time.Time { return time.Unix(nowUnix.Load(), 0) }
	done := make(chan string, 4)
	installRefreshDone(cache, done)
	origin := &isrOrigin{}
	origin.set(200, http.Header{"Content-Type": {"text/html"}}, "<html>v1</html>")
	next := origin.handler()
	serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	key := isrEntryKey("proj_1", "dep_1", "app.test", "/page", "", "html")
	entry := cache.get(key)
	if entry == nil {
		t.Fatal("missing warm entry")
	}
	nowUnix.Store(entry.createdAt.Unix() + 120) // 60 s stale, inside grace
	stale := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	if stale.Header().Get(isrCacheHeader) != "STALE" {
		t.Fatalf("stale = %q", stale.Header().Get(isrCacheHeader))
	}
	waitRefresh(t, done)
	if cache.get(key) == nil {
		t.Fatal("404 within stale grace must keep the entry")
	}
	nowUnix.Store(entry.createdAt.Unix() + 60 + 86_400 + 1)
	stale2 := serveISRRequest(t, h, isrTestRequest("GET", "http://app.test/page", nil), next)
	if stale2.Header().Get(isrCacheHeader) != "STALE" {
		t.Fatalf("second stale = %q", stale2.Header().Get(isrCacheHeader))
	}
	waitRefresh(t, done)
	if cache.get(key) != nil {
		t.Fatal("404 past stale grace must evict the entry")
	}

	// An empty first Authorization value still counts as present.
	table2 := isrTable(t, nil)
	h2 := testHandler(t, table2)
	origin2 := &isrOrigin{}
	origin2.set(200, http.Header{"Content-Type": {"text/html"}}, "<html>auth</html>")
	next2 := origin2.handler()
	req := isrTestRequest("GET", "http://app.test/page", nil)
	req.Header["Authorization"] = []string{"", "Bearer secret"}
	serveISRRequest(t, h2, req, next2)
	if origin2.calls.Load() != 1 {
		t.Fatal("empty-then-real Authorization must bypass ISR")
	}
}
