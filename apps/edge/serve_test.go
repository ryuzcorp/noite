// Edge-state primitives (stack spec §4.5): state pages, the reserved
// prefix, indexing policy, monthly caps with exact per-minute counts, and
// cookie isolation — including the hostile sibling-toss case.
package edge

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func serveRequest(host, path string, headers map[string]string) (*httptest.ResponseRecorder, bool) {
	r := httptest.NewRequest(http.MethodGet, "http://"+host+path, nil)
	ctx := r.Context()
	ctx = context.WithValue(ctx, caddyhttp.VarsCtxKey, map[string]any{})
	r = r.WithContext(ctx)
	for k, v := range headers {
		r.Header.Set(k, v)
	}
	w := httptest.NewRecorder()
	called := false
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		called = true
		w.Header().Set("Content-Type", "text/html")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("<html><head><title>t</title></head><body>app</body></html>"))
		return nil
	})
	h := &EdgeRoutes{}
	if err := h.ServeHTTP(w, r, next); err != nil {
		panic(err)
	}
	_ = called
	return w, called
}

func serveWithNext(host, path string, headers map[string]string, next caddyhttp.Handler) (*httptest.ResponseRecorder, bool) {
	r := httptest.NewRequest(http.MethodGet, "http://"+host+path, nil)
	ctx := r.Context()
	ctx = context.WithValue(ctx, caddyhttp.VarsCtxKey, map[string]any{})
	r = r.WithContext(ctx)
	for k, v := range headers {
		r.Header.Set(k, v)
	}
	w := httptest.NewRecorder()
	called := false
	wrapped := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		called = true
		return next.ServeHTTP(w, r)
	})
	h := &EdgeRoutes{}
	if err := h.ServeHTTP(w, r, wrapped); err != nil {
		panic(err)
	}
	return w, called
}

func stateTable(route Route) *Table {
	return &Table{
		Generation:   1,
		StatePrefix:  "/.noite",
		CookiePrefix: "__Host-n.",
		Exact:        map[string]Route{"app.noite.localhost": route},
	}
}

func tenantRoute() Route {
	return Route{Kind: KindTenant, Upstream: "127.0.0.1:20011", AppZone: "app:app:all"}
}

// A non-active route never reaches the fleet: every path gets the
// instance-branded page with the state status.
func TestStatePagesServedAtEdge(t *testing.T) {
	cases := []struct {
		state  string
		status int
	}{
		{StateHeld, http.StatusServiceUnavailable},
		{StateSuspended, 451},
		{StateExpired, http.StatusGone},
	}
	for _, tc := range cases {
		route := tenantRoute()
		route.State = tc.state
		testHandler(t, stateTable(route))
		w, called := serveRequest("app.noite.localhost", "/anything", nil)
		if called {
			t.Fatalf("%s: fleet reached on a %s route", tc.state, tc.state)
		}
		if w.Code != tc.status {
			t.Fatalf("%s: status %d, want %d", tc.state, w.Code, tc.status)
		}
		if ct := w.Header().Get("Content-Type"); !strings.Contains(ct, "text/html") {
			t.Fatalf("%s: content type %q, want html", tc.state, ct)
		}
	}
	// Active serves through to the fleet.
	route := tenantRoute()
	route.State = "active"
	testHandler(t, stateTable(route))
	w, called := serveRequest("app.noite.localhost", "/", nil)
	if !called || w.Code != http.StatusOK {
		t.Fatalf("active: fleet not reached (called=%v, status=%d)", called, w.Code)
	}
}

// The reserved prefix is the edge's own: an app cannot serve it, and on a
// non-active route it carries the state page.
func TestReservedPrefixNeverReachesApp(t *testing.T) {
	route := tenantRoute()
	testHandler(t, stateTable(route))
	if w, called := serveRequest("app.noite.localhost", "/.noite/health", nil); called || w.Code != http.StatusNotFound {
		t.Fatalf("active prefix: called=%v status=%d, want 404 without fleet", called, w.Code)
	}
	if w, called := serveRequest("app.noite.localhost", "/.noite", nil); called || w.Code != http.StatusNotFound {
		t.Fatalf("active bare prefix: called=%v status=%d, want 404 without fleet", called, w.Code)
	}
	// A lookalike path still reaches the app.
	if w, called := serveRequest("app.noite.localhost", "/.noite-evil", nil); !called || w.Code != http.StatusOK {
		t.Fatalf("lookalike: called=%v status=%d, want fleet", called, w.Code)
	}
	route.State = StateHeld
	testHandler(t, stateTable(route))
	if w, called := serveRequest("app.noite.localhost", "/.noite/status", nil); called || w.Code != http.StatusServiceUnavailable {
		t.Fatalf("held prefix: called=%v status=%d, want held page", called, w.Code)
	}
}

// Noindex marks every response and denies the crawl outright, overriding
// whatever the app would serve at /robots.txt.
func TestNoindexHeadersAndRobots(t *testing.T) {
	route := tenantRoute()
	route.NoIndex = true
	testHandler(t, stateTable(route))
	w, called := serveRequest("app.noite.localhost", "/", nil)
	if !called {
		t.Fatal("noindex: fleet not reached")
	}
	if got := w.Header().Get("X-Robots-Tag"); got != noindexValue {
		t.Fatalf("X-Robots-Tag %q, want %q", got, noindexValue)
	}
	w, called = serveRequest("app.noite.localhost", "/robots.txt", nil)
	if called {
		t.Fatal("robots.txt reached the fleet on a noindex route")
	}
	if body := w.Body.String(); body != robotsDeny {
		t.Fatalf("robots.txt %q, want deny", body)
	}
	// Indexed routes pass robots.txt through untouched.
	route.NoIndex = false
	testHandler(t, stateTable(route))
	if _, called := serveRequest("app.noite.localhost", "/robots.txt", nil); !called {
		t.Fatal("index: robots.txt did not reach the fleet")
	}
}

// The monthly cap refuses past the budget with a bounded lag (the push),
// and only admitted requests count.
func TestMonthlyCapEnforced(t *testing.T) {
	window := time.Now().Format("2006-01")
	route := tenantRoute()
	route.MonthlyCap = 2
	route.MonthUsed = 0
	route.MonthWindow = window
	testHandler(t, stateTable(route))
	for i := 0; i < 2; i++ {
		if w, _ := serveRequest("app.noite.localhost", "/", nil); w.Code != http.StatusOK {
			t.Fatalf("request %d: status %d, want 200", i, w.Code)
		}
	}
	w, called := serveRequest("app.noite.localhost", "/", nil)
	if called || w.Code != http.StatusTooManyRequests {
		t.Fatalf("over cap: called=%v status=%d, want 429 without fleet", called, w.Code)
	}
	if got := shared.ctr.MonthTotal("app:app:all", window); got != 2 {
		t.Fatalf("month total %d, want exactly 2", got)
	}
	// The runner-reported baseline counts against the same budget.
	route.MonthUsed = 2
	testHandler(t, stateTable(route))
	if w, called := serveRequest("app.noite.localhost", "/", nil); called || w.Code != http.StatusTooManyRequests {
		t.Fatalf("baseline over cap: called=%v status=%d, want 429", called, w.Code)
	}
}

// Counts are exact per minute: three requests in one minute read back as
// three, keyed by the minute floor.
func TestPerMinuteCountsExact(t *testing.T) {
	route := tenantRoute()
	testHandler(t, stateTable(route))
	for i := 0; i < 3; i++ {
		if w, _ := serveRequest("app.noite.localhost", "/", nil); w.Code != http.StatusOK {
			t.Fatalf("request %d refused: %d", i, w.Code)
		}
	}
	minute := time.Now().Truncate(time.Minute).Unix()
	got := shared.ctr.MinuteCounts("app:app:all")[minute]
	if got != 3 {
		t.Fatalf("minute count %d, want exactly 3", got)
	}
}

// The hostile sibling toss (ported from Outer hostile test 8): what app A
// sets is host-locked on the way out, and a bare tossed cookie never
// reaches app B's server.
func TestCookieTossNeverReachesSibling(t *testing.T) {
	const prefix = "__Host-n."
	// What hostile app A sets: a cross-host cookie the old way.
	h := http.Header{}
	h.Set("Set-Cookie", "sid=victim; Domain=noite.localhost; Path=/")
	rewriteSetCookieHeaders(h, prefix, nil)
	stored := h.Get("Set-Cookie")
	if !strings.HasPrefix(stored, prefix+"sid=victim") {
		t.Fatalf("not host-locked: %q", stored)
	}
	if strings.Contains(strings.ToLower(stored), "domain") {
		t.Fatalf("Domain survived: %q", stored)
	}
	// What the browser would send to B if the toss worked: the bare name
	// carries no host-locked prefix and dies at the filter.
	if got := isolateRequestCookies("sid=victim", prefix); got != "" {
		t.Fatalf("toss reached the app: %q", got)
	}
	// B's own host-locked cookie maps back under the name it set.
	if got := isolateRequestCookies(prefix+"sid=abc", prefix); got != "sid=abc" {
		t.Fatalf("own cookie did not map back: %q", got)
	}
	// A platform name smuggled in the same header stays stripped.
	if got := isolateRequestCookies(prefix+"sid=abc; __Host-noite_session=s", prefix); got != "sid=abc" {
		t.Fatalf("platform cookie reached the app: %q", got)
	}
}

// Full edge round trip with isolation: the fleet sees only its own cookie,
// and the response comes back host-locked with the shim injected.
func TestCookieIsolationRoundTrip(t *testing.T) {
	route := tenantRoute()
	route.Isolate = true
	testHandler(t, stateTable(route))
	var sawCookie string
	r := httptest.NewRequest(http.MethodGet, "http://app.noite.localhost/", nil)
	ctx := r.Context()
	ctx = context.WithValue(ctx, caddyhttp.VarsCtxKey, map[string]any{})
	r = r.WithContext(ctx)
	r.Header.Set("Cookie", "sid=victim; __Host-n.sid=abc; __Host-noite_session=s")
	w := httptest.NewRecorder()
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		sawCookie = r.Header.Get("Cookie")
		w.Header().Set("Content-Type", "text/html")
		w.Header().Add("Set-Cookie", "sid=xyz; Domain=noite.localhost; Path=/app")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("<html><head><title>t</title></head><body>app</body></html>"))
		return nil
	})
	if err := (&EdgeRoutes{}).ServeHTTP(w, r, next); err != nil {
		t.Fatal(err)
	}
	if sawCookie != "sid=abc" {
		t.Fatalf("fleet saw %q, want only its own cookie", sawCookie)
	}
	set := w.Header().Get("Set-Cookie")
	if !strings.HasPrefix(set, "__Host-n.sid=xyz") {
		t.Fatalf("response not host-locked: %q", set)
	}
	if body := w.Body.String(); !strings.Contains(body, "storedOf") || !strings.Contains(body, "__Host-n.") {
		t.Fatalf("shim not injected: %.120q", body)
	}
	// Custom-domain routes never isolate: the runner leaves Isolate off
	// and cookies pass through byte-identical.
	route.Isolate = false
	customTable := stateTable(route)
	customTable.Exact["custom.example"] = route
	testHandler(t, customTable)
	r2 := httptest.NewRequest(http.MethodGet, "http://custom.example/", nil)
	ctx2 := r2.Context()
	ctx2 = context.WithValue(ctx2, caddyhttp.VarsCtxKey, map[string]any{})
	r2 = r2.WithContext(ctx2)
	r2.Header.Set("Cookie", "sid=victim")
	w2 := httptest.NewRecorder()
	var saw2 string
	next2 := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		saw2 = r.Header.Get("Cookie")
		w.WriteHeader(http.StatusOK)
		return nil
	})
	if err := (&EdgeRoutes{}).ServeHTTP(w2, r2, next2); err != nil {
		t.Fatal(err)
	}
	if saw2 != "sid=victim" {
		t.Fatalf("custom route rewritten: %q", saw2)
	}
}

// The shim substitutes the instance prefix and names no foreign cookie.
func TestCookieShimSubstitution(t *testing.T) {
	js := cookieShimJS("__Host-n.")
	if strings.Contains(js, "__Host-o.") || strings.Contains(js, "__Host-outer") {
		t.Fatal("shim still names Outer cookies")
	}
	if !strings.Contains(js, `P="__Host-n."`) || !strings.Contains(js, platformCookie) {
		t.Fatalf("shim missing prefix/platform: %.80q", js)
	}
}

// Wire validation refuses what no behavior can express.
func TestStateWireValidation(t *testing.T) {
	good := tenantRoute()
	good.State = StateHeld
	if err := good.validate(); err != nil {
		t.Fatalf("held refused: %v", err)
	}
	bad := tenantRoute()
	bad.State = "quarantined"
	if err := bad.validate(); err == nil {
		t.Fatal("unknown state accepted")
	}
	deny := Route{Kind: KindDeny, State: StateHeld}
	if err := deny.validate(); err == nil {
		t.Fatal("deny with state accepted")
	}
	cap := tenantRoute()
	cap.MonthlyCap = 100
	cap.AppZone = ""
	if err := cap.validate(); err == nil {
		t.Fatal("monthly cap without zone accepted")
	}
}

// A baseline-raising push continues the budget instead of double-counting
// it (stack spec §4.5): the runner persists what the edge counted and
// re-pushes it as the baseline, and the edge enforces the baseline plus
// only what it counts after the push — never baseline plus the full
// in-memory total.
func TestMonthlyBaselinePushDoesNotDoubleCount(t *testing.T) {
	window := time.Now().Format("2006-01")
	route := tenantRoute()
	route.MonthlyCap = 10
	route.MonthUsed = 0
	route.MonthWindow = window
	tab := stateTable(route)
	tab.Generation = 1
	testHandler(t, tab)
	for i := 0; i < 3; i++ {
		if w, _ := serveRequest("app.noite.localhost", "/", nil); w.Code != http.StatusOK {
			t.Fatalf("request %d: status %d, want 200", i, w.Code)
		}
	}
	// The runner pulled the served total (3), persisted it, and pushed it
	// back as the baseline. The budget continues at 3, not 6.
	route.MonthUsed = 3
	tab2 := stateTable(route)
	tab2.Generation = 2
	if _, err := shared.install(tab2); err != nil {
		t.Fatalf("re-push with baseline: %v", err)
	}
	if got := shared.ctr.MonthTotal("app:app:all", window); got != 3 {
		t.Fatalf("effective total after baseline push %d, want 3", got)
	}
	for i := 0; i < 7; i++ {
		if w, _ := serveRequest("app.noite.localhost", "/", nil); w.Code != http.StatusOK {
			t.Fatalf("continued request %d: status %d, want 200", i, w.Code)
		}
	}
	w, called := serveRequest("app.noite.localhost", "/", nil)
	if called || w.Code != http.StatusTooManyRequests {
		t.Fatalf("over cap: called=%v status=%d, want 429 without fleet", called, w.Code)
	}
	if got := shared.ctr.MonthTotal("app:app:all", window); got != 10 {
		t.Fatalf("month total %d, want exactly 10", got)
	}
}

// A one-time look token admits its single request past a non-active state
// page (stack spec §4.5): the first presentation proxies, a replay gets
// the page again. Unknown and expired tokens never admit.
func TestLookTokenAdmitsOneRequestPastHeld(t *testing.T) {
	raw := "look-token-raw-for-held-test"
	sum := sha256.Sum256([]byte(raw))
	route := tenantRoute()
	route.State = StateHeld
	route.LookTokens = []LookToken{{
		Hash:    hex.EncodeToString(sum[:]),
		Expires: time.Now().Add(time.Minute).Unix(),
	}}
	testHandler(t, stateTable(route))
	admitted := func(query string) (int, bool) {
		w, called := serveRequest("app.noite.localhost", "/"+query, nil)
		return w.Code, called
	}
	if code, called := admitted(""); called || code != http.StatusServiceUnavailable {
		t.Fatalf("no token: called=%v status=%d, want held page 503", called, code)
	}
	if code, called := admitted("?noite_look=wrong"); called || code != http.StatusServiceUnavailable {
		t.Fatalf("wrong token: called=%v status=%d, want held page 503", called, code)
	}
	if code, called := admitted("?noite_look=" + raw); !called || code != http.StatusOK {
		t.Fatalf("first presentation: called=%v status=%d, want fleet 200", called, code)
	}
	if code, called := admitted("?noite_look=" + raw); called || code != http.StatusServiceUnavailable {
		t.Fatalf("replay: called=%v status=%d, want held page 503", called, code)
	}
}

// An expired look token never admits, even on first presentation.
func TestLookTokenExpiredNeverAdmits(t *testing.T) {
	raw := "look-token-raw-expired-test"
	sum := sha256.Sum256([]byte(raw))
	route := tenantRoute()
	route.State = StateSuspended
	route.LookTokens = []LookToken{{
		Hash:    hex.EncodeToString(sum[:]),
		Expires: time.Now().Add(-time.Minute).Unix(),
	}}
	testHandler(t, stateTable(route))
	w, called := serveRequest("app.noite.localhost", "/?noite_look="+raw, nil)
	if called || w.Code != 451 {
		t.Fatalf("expired token: called=%v status=%d, want suspended page 451", called, w.Code)
	}
}

// Look-token wire validation: hashes must be sha256 hex with an expiry,
// and deny routes carry none.
func TestLookTokenWireValidation(t *testing.T) {
	good := tenantRoute()
	good.LookTokens = []LookToken{{
		Hash:    strings.Repeat("ab", 32),
		Expires: time.Now().Add(time.Minute).Unix(),
	}}
	if err := good.validate(); err != nil {
		t.Fatalf("valid look token refused: %v", err)
	}
	for i, bad := range []LookToken{
		{Hash: "short", Expires: time.Now().Add(time.Minute).Unix()},
		{Hash: strings.Repeat("zz", 32), Expires: time.Now().Add(time.Minute).Unix()},
		{Hash: strings.Repeat("ab", 32)},
	} {
		r := tenantRoute()
		r.LookTokens = []LookToken{bad}
		if err := r.validate(); err == nil {
			t.Fatalf("bad look token %d accepted", i)
		}
	}
	deny := Route{Kind: KindDeny, LookTokens: good.LookTokens}
	if err := deny.validate(); err == nil {
		t.Fatal("deny with look tokens accepted")
	}
}

// A compressed HTML page streams through untouched: injecting the shim
// into gzip/br bytes corrupts them. Only the headers are rewritten.
func TestCompressedHTMLStreamsUntouched(t *testing.T) {
	raw := []byte("<html><head><title>t</title></head><body>compressed app</body></html>")
	for _, enc := range []string{"gzip", "br"} {
		route := tenantRoute()
		route.Isolate = true
		testHandler(t, stateTable(route))
		next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
			w.Header().Set("Content-Type", "text/html")
			w.Header().Set("Content-Encoding", enc)
			w.Header().Add("Set-Cookie", "foo=bar; Domain=app.noite.localhost")
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(raw)
			return nil
		})
		w, called := serveWithNext("app.noite.localhost", "/", nil, next)
		if !called {
			t.Fatalf("%s: fleet not reached", enc)
		}
		if got := w.Body.Bytes(); !bytes.Equal(got, raw) {
			t.Fatalf("%s: body changed (%d bytes, want %d identical)", enc, len(got), len(raw))
		}
		if strings.Contains(w.Body.String(), "<script>") {
			t.Fatalf("%s: shim injected into compressed body", enc)
		}
		if got := w.Header().Get("Set-Cookie"); !strings.HasPrefix(got, "__Host-n.foo=bar") {
			t.Fatalf("%s: Set-Cookie %q, want host-locked rewrite", enc, got)
		}
	}
}

// Noindex wins over whatever the app sends: the edge enforces its own
// X-Robots-Tag after the upstream headers land, on isolated and
// non-isolated (custom-domain) routes alike.
func TestNoindexWinsOverAppHeader(t *testing.T) {
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		w.Header().Set("Content-Type", "text/html")
		w.Header().Set("X-Robots-Tag", "index, follow")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("<html><head></head><body>app</body></html>"))
		return nil
	})
	tenant := tenantRoute()
	tenant.NoIndex = true
	tenant.Isolate = true
	custom := Route{Kind: KindCustom, Upstream: "127.0.0.1:20011", NoIndex: true}
	for _, tc := range []struct {
		name  string
		host  string
		route Route
	}{
		{"isolated", "app.noite.localhost", tenant},
		{"custom", "example.com", custom},
	} {
		tab := &Table{
			Generation:   1,
			StatePrefix:  "/.noite",
			CookiePrefix: "__Host-n.",
			Exact:        map[string]Route{tc.host: tc.route},
		}
		testHandler(t, tab)
		w, called := serveWithNext(tc.host, "/", nil, next)
		if !called {
			t.Fatalf("%s: fleet not reached", tc.name)
		}
		if got := w.Header().Get("X-Robots-Tag"); got != noindexValue {
			t.Fatalf("%s: X-Robots-Tag %q, want %q", tc.name, got, noindexValue)
		}
	}
}

// The robots.txt override holds for custom domains too: the edge answers
// before the fleet, whatever the route kind.
func TestNoindexRobotsCustomDomain(t *testing.T) {
	custom := Route{Kind: KindCustom, Upstream: "127.0.0.1:20011", NoIndex: true}
	tab := &Table{
		Generation:   1,
		StatePrefix:  "/.noite",
		CookiePrefix: "__Host-n.",
		Exact:        map[string]Route{"example.com": custom},
	}
	testHandler(t, tab)
	w, called := serveRequest("example.com", "/robots.txt", nil)
	if called {
		t.Fatal("robots.txt reached the fleet on a noindex custom route")
	}
	if body := w.Body.String(); body != robotsDeny {
		t.Fatalf("robots.txt %q, want deny", body)
	}
}

// State pages are never indexed, on either branch that serves them.
func TestStatePagesSendNoindex(t *testing.T) {
	route := tenantRoute()
	route.State = StateHeld
	testHandler(t, stateTable(route))
	for _, path := range []string{"/anything", "/.noite/status"} {
		w, called := serveRequest("app.noite.localhost", path, nil)
		if called {
			t.Fatalf("%s: fleet reached on a held route", path)
		}
		if got := w.Header().Get("X-Robots-Tag"); got != noindexValue {
			t.Fatalf("%s: X-Robots-Tag %q, want %q", path, got, noindexValue)
		}
	}
}

// The shim's hash joins the enforced CSP so the injection never trips
// the page's own policy; responses without a CSP gain none.
func TestShimInjectionAppendsCSPHash(t *testing.T) {
	sum := sha256.Sum256([]byte(cookieShimJS("__Host-n.")))
	want := "'sha256-" + base64.StdEncoding.EncodeToString(sum[:]) + "'"
	html := func(w http.ResponseWriter, r *http.Request) error {
		w.Header().Set("Content-Type", "text/html")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("<html><head></head><body>app</body></html>"))
		return nil
	}
	route := tenantRoute()
	route.Isolate = true
	testHandler(t, stateTable(route))
	withCSP := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		w.Header().Set("Content-Security-Policy", "script-src 'self'")
		return html(w, r)
	})
	w, _ := serveWithNext("app.noite.localhost", "/", nil, withCSP)
	if !strings.Contains(w.Body.String(), "<script>") {
		t.Fatal("shim missing from isolated HTML page")
	}
	if got := w.Header().Get("Content-Security-Policy"); !strings.Contains(got, want) {
		t.Fatalf("CSP %q, want it to contain %s", got, want)
	}
	plain := caddyhttp.HandlerFunc(html)
	w, _ = serveWithNext("app.noite.localhost", "/", nil, plain)
	if got := w.Header().Get("Content-Security-Policy"); got != "" {
		t.Fatalf("CSP %q added without an upstream policy", got)
	}
}

// The look token also travels as X-Noite-Look (preferred): it admits the
// one request, never reaches the app, and the admitted response carries
// Referrer-Policy: no-referrer. A replay gets the page again.
func TestLookTokenHeaderAdmitsStripsAndNoReferrer(t *testing.T) {
	raw := "look-token-raw-header-test"
	sum := sha256.Sum256([]byte(raw))
	route := tenantRoute()
	route.State = StateHeld
	route.LookTokens = []LookToken{{
		Hash:    hex.EncodeToString(sum[:]),
		Expires: time.Now().Add(time.Minute).Unix(),
	}}
	testHandler(t, stateTable(route))
	var seenQuery, seenHeader string
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		seenQuery = r.URL.Query().Get("noite_look")
		seenHeader = r.Header.Get("X-Noite-Look")
		w.WriteHeader(http.StatusOK)
		return nil
	})
	headers := map[string]string{"X-Noite-Look": raw}
	w, called := serveWithNext("app.noite.localhost", "/page", headers, next)
	if !called || w.Code != http.StatusOK {
		t.Fatalf("header presentation: called=%v status=%d, want fleet 200", called, w.Code)
	}
	if seenQuery != "" || seenHeader != "" {
		t.Fatalf("look credential reached the app (query=%q header=%q)", seenQuery, seenHeader)
	}
	if got := w.Header().Get("Referrer-Policy"); got != "no-referrer" {
		t.Fatalf("Referrer-Policy %q, want no-referrer", got)
	}
	w, called = serveWithNext("app.noite.localhost", "/page", headers, next)
	if called || w.Code != http.StatusServiceUnavailable {
		t.Fatalf("replay: called=%v status=%d, want held page 503", called, w.Code)
	}
}

// The query credential is stripped the same way: the app sees its own
// params but never the token, and the admitted response still carries
// Referrer-Policy: no-referrer.
func TestLookTokenQueryStrippedBeforeProxy(t *testing.T) {
	raw := "look-token-raw-query-strip-test"
	sum := sha256.Sum256([]byte(raw))
	route := tenantRoute()
	route.State = StateHeld
	route.LookTokens = []LookToken{{
		Hash:    hex.EncodeToString(sum[:]),
		Expires: time.Now().Add(time.Minute).Unix(),
	}}
	testHandler(t, stateTable(route))
	var seenQuery, seenKept string
	next := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		seenQuery = r.URL.Query().Get("noite_look")
		seenKept = r.URL.Query().Get("x")
		w.WriteHeader(http.StatusOK)
		return nil
	})
	w, called := serveWithNext("app.noite.localhost", "/page?x=1&noite_look="+raw, nil, next)
	if !called || w.Code != http.StatusOK {
		t.Fatalf("query presentation: called=%v status=%d, want fleet 200", called, w.Code)
	}
	if seenQuery != "" {
		t.Fatalf("look query reached the app (%q)", seenQuery)
	}
	if seenKept != "1" {
		t.Fatalf("app param lost in the strip (x=%q)", seenKept)
	}
	if got := w.Header().Get("Referrer-Policy"); got != "no-referrer" {
		t.Fatalf("Referrer-Policy %q, want no-referrer", got)
	}
}
