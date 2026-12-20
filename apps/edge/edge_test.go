package edge

import (
	"context"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/caddyserver/caddy/v2"
	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
	"go.uber.org/zap"
)

// resetShared installs a fresh process-wide state for one test (the
// package's tests run sequentially, and every test starts here, so no two
// share a prober or a table). refs starts at 1: the test owns one instance.
func resetShared(t *testing.T, table *Table, prober *Prober) {
	t.Helper()
	if prober == nil {
		prober = NewProber(time.Second, 2*time.Second, func(string) bool { return true })
	}
	shared.mu.Lock()
	if prev := shared.st.prober; prev != nil {
		prev.Stop()
	}
	shared.refs = 1
	shared.st = edgeState{phase: PhaseBooting}
	shared.ctr = NewCounter(nil)
	shared.isr = newISRCache(defaultISRLimits())
	shared.holdRecheck = 5 * time.Millisecond
	shared.holdCap = 50 * time.Millisecond
	shared.log = zap.NewNop()
	shared.newProber = func() *Prober { return prober }
	shared.publishLocked()
	shared.mu.Unlock()
	if table != nil {
		if _, err := shared.install(table); err != nil {
			t.Fatalf("resetting the shared table: %v", err)
		}
	}
}

// liveTable is the table a request would serve from right now.
func liveTable() *Table {
	return shared.snapshot().tab
}

// liveProber is the prober the loaded edge owns, or nil.
func liveProber() *Prober {
	shared.mu.Lock()
	defer shared.mu.Unlock()
	return shared.st.prober
}

// tracks reports whether the loaded edge probes upstream.
func tracks(upstream string) bool {
	p := liveProber()
	if p == nil {
		return false
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	_, ok := p.up[upstream]
	return ok
}

// testHandler resets the shared state around table and returns a handler.
func testHandler(t *testing.T, table *Table) *EdgeRoutes {
	t.Helper()
	resetShared(t, table, nil)
	return &EdgeRoutes{}
}

// nextOK is a terminal handler that asserts the vars the static config reads.
func nextOK(vars map[string]string) (caddyhttp.Handler, *atomic.Bool) {
	called := &atomic.Bool{}
	return caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
		called.Store(true)
		for k, want := range vars {
			got, _ := caddyhttp.GetVar(r.Context(), k).(string)
			if got != want {
				w.WriteHeader(http.StatusTeapot)
				return nil
			}
		}
		w.WriteHeader(http.StatusOK)
		return nil
	}), called
}

// requestWithVars builds a request with an empty Caddy vars map.
func requestWithVars(host string) *http.Request {
	r := httptest.NewRequest(http.MethodGet, "http://"+host+"/", nil)
	ctx := r.Context()
	ctx = context.WithValue(ctx, caddyhttp.VarsCtxKey, map[string]any{})
	return r.WithContext(ctx)
}

// TestLookup pins host normalization, exact-before-wildcard and one-label suffixes.
func TestLookup(t *testing.T) {
	table := &Table{Exact: map[string]Route{
		"myapp.noite.localhost": {Kind: KindTenant, Upstream: "127.0.0.1:20011"},
	}, Wildcards: []Wildcard{
		{Suffix: ".myapp.noite.localhost", Route: Route{Kind: KindFallback, Upstream: "127.0.0.1:8080"}},
		{Suffix: ".preview.myapp.noite.localhost", Route: Route{Kind: KindDeny}},
		{Suffix: ".noite.localhost", Route: Route{Kind: KindFallback, Upstream: "127.0.0.1:8080"}},
	}}
	cases := []struct {
		host string
		kind string
		ok   bool
	}{
		{"myapp.noite.localhost", KindTenant, true},
		// Port, case, and trailing dot normalize to the exact route.
		{"MyApp.Noite.Localhost.:8443", KindTenant, true},
		// Env host falls to the per-app wildcard, not the base wildcard.
		{"main.myapp.noite.localhost", KindFallback, true},
		// Deeper preview labels match the deny suffix before the app one.
		{"x.preview.myapp.noite.localhost", KindDeny, true},
		{"unknown.noite.localhost", KindFallback, true},
		// One trailing dot normalizes away exactly once; two do not.
		{"unknown.noite.localhost.", KindFallback, true},
		{"unknown.noite.localhost..", "", false},
		{"other.example.com", "", false},
		// Suffixes match exactly one label: multi-label hosts fall through.
		{"a.b.noite.localhost", "", false},
		{"a.b.myapp.noite.localhost", "", false},
	}
	for _, tc := range cases {
		r, ok := table.Lookup(tc.host)
		if ok != tc.ok || (ok && r.Kind != tc.kind) {
			t.Errorf("Lookup(%q) = (%q, %v), want (%q, %v)", tc.host, r.Kind, ok, tc.kind, tc.ok)
		}
	}
}

// TestValidate refuses malformed tables and accepts a complete one.
func TestValidate(t *testing.T) {
	reportAuthz := func() *Authz {
		return &Authz{
			Socket:        "/run/noite-auth/edge.sock",
			Secret:        "s",
			ChallengePath: "/.noite/auth",
			ReportPath:    "/.noite/report",
		}
	}
	bad := []*Table{
		{Exact: map[string]Route{"": {Kind: KindTenant, Upstream: "127.0.0.1:1"}}},
		{Exact: map[string]Route{"a": {Kind: "nope"}}},
		{Exact: map[string]Route{"a": {Kind: KindTenant}}},
		{Exact: map[string]Route{"a": {Kind: KindDeny, Upstream: "127.0.0.1:1"}}},
		{Exact: map[string]Route{"a": {Kind: KindTenant, Upstream: "127.0.0.1:1", ClientRPM: 1}}},
		{Exact: map[string]Route{"a": {Kind: KindTenant, Upstream: "127.0.0.1:1", UploadRPM: 60, UploadZone: "u"}}},
		{Exact: map[string]Route{"a": {Kind: KindGit, Upstream: "127.0.0.1:1", UploadRPM: 60, UploadZone: "u"}}},
		{Exact: map[string]Route{"a": {Kind: KindAPI, Upstream: "127.0.0.1:1", UploadRPM: 60}}},
		{Exact: map[string]Route{"B.test": {Kind: KindTenant, Upstream: "127.0.0.1:1"}}},
		{Exact: map[string]Route{"a": {Kind: KindTenant, Upstream: "10.0.0.1:1"}}},
		{Exact: map[string]Route{"a": {Kind: KindTenant, Upstream: "127.0.0.1:0"}}},
		{Exact: map[string]Route{"a": {Kind: KindTenant, Upstream: "127.0.0.1:99999"}}},
		{Exact: map[string]Route{"a": {Kind: KindTenant, Upstream: "127.0.0.1"}}},
		{Wildcards: []Wildcard{{Suffix: "nodot", Route: Route{Kind: KindDeny}}}},
		{Wildcards: []Wildcard{{Suffix: ".B.test", Route: Route{Kind: KindDeny}}}},
		// A report identity needs an armed report path, a project id and no
		// serving/gating/budget/index fields; it is never a wildcard.
		{Exact: map[string]Route{"a": {Kind: KindReport, ProjectID: "p"}}},
		{
			Exact:       map[string]Route{"a": {Kind: KindReport, ProjectID: "p", Upstream: "127.0.0.1:1"}},
			StatePrefix: "/.noite",
			Authz:       reportAuthz(),
		},
		{
			Exact:       map[string]Route{"a": {Kind: KindReport, ProjectID: "p", State: StateHeld}},
			StatePrefix: "/.noite",
			Authz:       reportAuthz(),
		},
		{
			Exact:       map[string]Route{"a": {Kind: KindReport}},
			StatePrefix: "/.noite",
			Authz:       reportAuthz(),
		},
		{
			Wildcards:   []Wildcard{{Suffix: ".b", Route: Route{Kind: KindReport, ProjectID: "p"}}},
			StatePrefix: "/.noite",
			Authz:       reportAuthz(),
		},
	}
	for i, tbl := range bad {
		if err := tbl.Validate(); err == nil {
			t.Errorf("table %d validates, want error", i)
		}
	}
	good := &Table{Exact: map[string]Route{
		"a":   {Kind: KindTenant, Upstream: "127.0.0.1:1", ClientRPM: 60, ClientZone: "c", AppRPM: 6, AppZone: "a"},
		"api": {Kind: KindAPI, Upstream: "127.0.0.1:1", ClientRPM: 1800, ClientZone: "c", UploadRPM: 12000, UploadZone: "u"},
	}, Wildcards: []Wildcard{{Suffix: ".b", Route: Route{Kind: KindDeny}}}}
	if err := good.Validate(); err != nil {
		t.Errorf("good table rejected: %v", err)
	}
	reportGood := &Table{
		Exact:       map[string]Route{"fresh.test": {Kind: KindReport, ProjectID: "p"}},
		StatePrefix: "/.noite",
		Authz:       reportAuthz(),
	}
	if err := reportGood.Validate(); err != nil {
		t.Errorf("report identity rejected: %v", err)
	}
}

// TestClientKey pins IPv4 keys, IPv6 /64 collapse and the unparsable skip.
func TestClientKey(t *testing.T) {
	v4a, v4b := ClientKey("10.1.2.3"), ClientKey("10.1.2.4")
	if v4a == "" || v4a != ClientKey("10.1.2.3") {
		t.Errorf("ipv4 not stable: %q", v4a)
	}
	if v4a == v4b {
		t.Errorf("distinct ipv4 collapse: %q", v4a)
	}
	// One /64: same key. Different /64: different keys.
	p1 := ClientKey("2001:db8:1:2::1")
	p2 := ClientKey("2001:db8:1:2:ffff::9")
	p3 := ClientKey("2001:db8:1:3::1")
	if p1 == "" || p1 != p2 {
		t.Errorf("same /64 must share: %q vs %q", p1, p2)
	}
	if p1 == p3 {
		t.Errorf("different /64 must differ: %q", p1)
	}
	if ClientKey("garbage") != "" {
		t.Errorf("unparsable address must skip limiting")
	}
}

// stampCount is how many stamps a key holds, for tests that check what a
// refusal recorded (or an eviction kept).
func stampCount(l *Limiter, zone, key string) int {
	l.mu.Lock()
	defer l.mu.Unlock()
	z := l.zones[zone]
	if z == nil || z.keys[key] == nil {
		return 0
	}
	return len(z.keys[key].stamps)
}

// zoneKeys is how many keys a zone holds, for the eviction tests.
func zoneKeys(l *Limiter, zone string) int {
	l.mu.Lock()
	defer l.mu.Unlock()
	if z := l.zones[zone]; z != nil {
		return len(z.keys)
	}
	return 0
}

// TestRateLimitMatchesConfiguredRate drives a clock at 10 ms steps through a
// minute and checks each configured rate admits at most that many requests:
// a per-minute limit is a ceiling, and the old ceil(rpm/6) budget admitted
// six a minute for rpm 1 and 12 for rpm 7.
func TestRateLimitMatchesConfiguredRate(t *testing.T) {
	for _, rpm := range []uint32{1, 2, 5, 6, 7, 12, 60, 100, 120, 1800} {
		var clock atomic.Int64
		l := NewLimiter(func() time.Time { return time.Unix(0, clock.Load()) })
		admitted := 0
		for step := time.Duration(0); step < time.Minute; step += 10 * time.Millisecond {
			clock.Store(int64(step))
			if ok, _ := l.Allow("z", rpm, "k"); ok {
				admitted++
			}
		}
		if admitted > int(rpm) {
			t.Errorf("rpm %d admitted %d requests in a minute, over the configured rate", rpm, admitted)
		}
		// The budget is a whole number of events, so it may round down by up
		// to one event per window (5 a minute); never more.
		if admitted < int(rpm)-5 {
			t.Errorf("rpm %d admitted only %d requests in a minute", rpm, admitted)
		}
	}
}

// TestRetryAfterIsTheRemainingWindow pins Retry-After to the real time until
// the budget frees, rounded up to whole seconds and never below one.
func TestRetryAfterIsTheRemainingWindow(t *testing.T) {
	var clock atomic.Int64
	l := NewLimiter(func() time.Time { return time.Unix(0, clock.Load()) })
	// rpm 60: ten events per 10 s window, all at t=0.
	for range 10 {
		if ok, _ := l.Allow("z", 60, "k"); !ok {
			t.Fatalf("denied inside budget")
		}
	}
	cases := []struct {
		at   time.Duration
		wait time.Duration
	}{
		{0, 10 * time.Second},                      // the whole window
		{4400 * time.Millisecond, 6 * time.Second}, // 5.6 s left, rounded up
		{9900 * time.Millisecond, 1 * time.Second}, // 100 ms left, floor of 1
	}
	for _, tc := range cases {
		clock.Store(int64(tc.at))
		ok, wait := l.Allow("z", 60, "k")
		if ok {
			t.Fatalf("at %v: allowed over budget", tc.at)
		}
		if wait != tc.wait {
			t.Errorf("at %v: Retry-After %v, want %v", tc.at, wait, tc.wait)
		}
	}
	// Retrying exactly at the reported time is admitted, so a client that
	// honours the header does not loop on 429s.
	clock.Store(int64(10 * time.Second))
	if ok, _ := l.Allow("z", 60, "k"); !ok {
		t.Fatalf("denied after the reported wait")
	}
}

// TestRetryAfterCountsEveryStampALoweredRateMustExpire pins the other half
// of Retry-After: when the configured rate drops, more than the oldest stamp
// has to leave the window, so the wait is the time until that one expires.
func TestRetryAfterCountsEveryStampALoweredRateMustExpire(t *testing.T) {
	var clock atomic.Int64
	l := NewLimiter(func() time.Time { return time.Unix(0, clock.Load()) })
	// Ten stamps, one a second, at the 60/min budget.
	for i := range 10 {
		clock.Store(int64(time.Duration(i) * time.Second))
		if ok, _ := l.Allow("z", 60, "k"); !ok {
			t.Fatalf("denied inside budget")
		}
	}
	clock.Store(int64(9500 * time.Millisecond))
	ok, wait := l.Allow("z", 12, "k") // budget 2: nine stamps must expire
	if ok {
		t.Fatalf("allowed over the lowered budget")
	}
	if wait != 9*time.Second {
		t.Errorf("Retry-After %v, want 9 s until the ninth stamp leaves", wait)
	}
}

// TestAllowRequestSkipsAbsentZones pins the zero value: an absent zone
// records nothing, so a route with only one limit cannot create a phantom
// zone or a stamp.
func TestAllowRequestSkipsAbsentZones(t *testing.T) {
	var clock atomic.Int64
	l := NewLimiter(func() time.Time { return time.Unix(0, clock.Load()) })
	if d := l.AllowRequest(RateLimit{}, RateLimit{Zone: "app", RPM: 60, Key: "all"}); !d.Allowed {
		t.Fatalf("app-only request refused: %v", d.RetryAfter)
	}
	if got := l.Zones(); len(got) != 1 || got[0] != "app" {
		t.Fatalf("zones = %v, want only the app zone", got)
	}
	if got := stampCount(l, "app", "all"); got != 1 {
		t.Fatalf("app zone kept %d stamps, want 1", got)
	}
}

// TestAllowRequestSpendsNoBudgetOnRefusal checks the two-zone decision: when the
// app zone refuses, the client zone must not keep its stamp, and Retry-After
// reports the app zone's remaining window.
func TestAllowRequestSpendsNoBudgetOnRefusal(t *testing.T) {
	var clock atomic.Int64
	l := NewLimiter(func() time.Time { return time.Unix(0, clock.Load()) })
	client := RateLimit{Zone: "client", RPM: 60, Key: "10.0.0.1"} // 10 per 10 s
	app := RateLimit{Zone: "app", RPM: 6, Key: "all"}             // 1 per 10 s
	if d := l.AllowRequest(client, app); !d.Allowed {
		t.Fatalf("first request refused: %v", d.RetryAfter)
	}
	d := l.AllowRequest(client, app)
	if d.Allowed {
		t.Fatalf("second request admitted past the app budget")
	}
	if got := stampCount(l, "client", "10.0.0.1"); got != 1 {
		t.Errorf("client zone kept %d stamps for a refused request, want 1", got)
	}
	if d.RetryAfter != 10*time.Second {
		t.Errorf("Retry-After %v, want the app zone's 10 s", d.RetryAfter)
	}
	clock.Store(int64(10 * time.Second))
	if d := l.AllowRequest(client, app); !d.Allowed {
		t.Fatalf("refused after the window: %v", d.RetryAfter)
	}
	// The t=0 stamps left the window with it; each zone holds just the new one.
	if got := stampCount(l, "client", "10.0.0.1"); got != 1 {
		t.Errorf("client zone kept %d stamps after the window, want 1", got)
	}
	if got := stampCount(l, "app", "all"); got != 1 {
		t.Errorf("app zone kept %d stamps after the window, want 1", got)
	}
}

// TestFullZoneKeepsThrottledKey floods a zone to its key cap and checks that
// nothing evicts the throttled key: cycling keys must not clear a throttle.
// With every key still inside its window, the request that would add one is
// admitted uncounted instead of resetting a budget.
func TestFullZoneKeepsThrottledKey(t *testing.T) {
	var clock atomic.Int64
	l := NewLimiter(func() time.Time { return time.Unix(0, clock.Load()) })
	// rpm 60: ten stamps fill the window, so this key is throttled.
	for range 10 {
		if ok, _ := l.Allow("z", 60, "throttled"); !ok {
			t.Fatalf("denied inside budget")
		}
	}
	if ok, _ := l.Allow("z", 60, "throttled"); ok {
		t.Fatalf("throttled key admitted")
	}
	// One request from every other key, a second later: the throttled key is
	// now the least recently seen, which plain LRU eviction would pick.
	clock.Store(int64(time.Second))
	for i := range maxKeys - 1 {
		if ok, _ := l.Allow("z", 60, "flood"+strconv.Itoa(i)); !ok {
			t.Fatalf("flood key %d refused", i)
		}
	}
	if got := zoneKeys(l, "z"); got != maxKeys {
		t.Fatalf("zone holds %d keys, want the %d cap", got, maxKeys)
	}
	// A new key has no room: it is admitted, but not counted.
	if d := l.AllowRequest(RateLimit{Zone: "z", RPM: 60, Key: "later"}, RateLimit{}); !d.Allowed || d.RetryAfter != 0 {
		t.Fatalf("new key at cap: allowed=%v retry=%v", d.Allowed, d.RetryAfter)
	}
	if got := stampCount(l, "z", "later"); got != 0 {
		t.Fatalf("unrecorded key kept %d stamps", got)
	}
	if got := zoneKeys(l, "z"); got != maxKeys {
		t.Fatalf("zone holds %d keys after an unrecorded request, want %d", got, maxKeys)
	}
	// The throttled key kept its stamps, so the flood did not clear it.
	if ok, retry := l.Allow("z", 60, "throttled"); ok || retry <= 0 {
		t.Fatalf("key flood cleared the throttle: allowed=%v retry=%v", ok, retry)
	}
}

// TestMakeRoomRefusesWhileEveryKeyIsLive pins the eviction choice: a key with
// any live stamp holds a budget in force, even below its cap, so nothing is
// evicted and the zone reports no room.
func TestMakeRoomRefusesWhileEveryKeyIsLive(t *testing.T) {
	var clock atomic.Int64
	l := NewLimiter(func() time.Time { return time.Unix(0, clock.Load()) })
	if ok, _ := l.Allow("z", 60, "partial"); !ok {
		t.Fatalf("denied inside budget")
	}
	for range 10 {
		if ok, _ := l.Allow("z", 60, "throttled"); !ok {
			t.Fatalf("denied inside budget")
		}
	}
	l.mu.Lock()
	room := l.makeRoomLocked(l.zones["z"], l.nanos(), RateWindow)
	l.mu.Unlock()
	if room {
		t.Fatalf("evicted a key with a live budget")
	}
	if got := zoneKeys(l, "z"); got != 2 {
		t.Fatalf("zone holds %d keys, want 2", got)
	}
}

// TestMakeRoomKeepsAKeyThrottledUnderTheCurrentRate covers a rate lowered
// after the key last ran: its stored window is short, but the current one
// still charges its stamps, so eviction must not drop it.
func TestMakeRoomKeepsAKeyThrottledUnderTheCurrentRate(t *testing.T) {
	var clock atomic.Int64
	l := NewLimiter(func() time.Time { return time.Unix(0, clock.Load()) })
	for range 10 {
		if ok, _ := l.Allow("z", 60, "k"); !ok {
			t.Fatalf("denied inside budget")
		}
	}
	clock.Store(int64(15 * time.Second))
	l.mu.Lock()
	room := l.makeRoomLocked(l.zones["z"], l.nanos(), time.Minute)
	l.mu.Unlock()
	if room {
		t.Fatalf("evicted a key the current rate still throttles")
	}
	if ok, retry := l.Allow("z", 1, "k"); ok || retry <= 0 {
		t.Fatalf("lowered rate not enforced: allowed=%v retry=%v", ok, retry)
	}
}

// TestConcurrentStampsStayAscending keeps the invariant the window searches
// rely on under contention: a stamp log is appended under the same lock the
// clock is read in, so it stays ordered.
func TestConcurrentStampsStayAscending(t *testing.T) {
	l := NewLimiter(time.Now)
	var wg sync.WaitGroup
	for range 8 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for range 200 {
				if ok, _ := l.Allow("z", 1<<30, "k"); !ok {
					t.Errorf("denied inside a huge budget")
					return
				}
			}
		}()
	}
	wg.Wait()
	l.mu.Lock()
	defer l.mu.Unlock()
	stamps := l.zones["z"].keys["k"].stamps
	if len(stamps) != 1600 {
		t.Fatalf("key holds %d stamps, want 1600", len(stamps))
	}
	for i := 1; i < len(stamps); i++ {
		if stamps[i] < stamps[i-1] {
			t.Fatalf("stamp %d at index %d is before its predecessor", stamps[i], i)
		}
	}
}

// TestFullZoneAdmitsUnrecordedUntilAWindowPasses covers the capacity path: a
// zone whose every key is inside its window admits new keys uncounted rather
// than evicting a live budget, and records them again once the flood's
// windows pass.
func TestFullZoneAdmitsUnrecordedUntilAWindowPasses(t *testing.T) {
	var clock atomic.Int64
	l := NewLimiter(func() time.Time { return time.Unix(0, clock.Load()) })
	// rpm 6: one stamp fills the window, so every key below is throttled.
	for i := range maxKeys {
		if ok, _ := l.Allow("z", 6, "flood"+strconv.Itoa(i)); !ok {
			t.Fatalf("flood key %d refused", i)
		}
	}
	if d := l.AllowRequest(RateLimit{Zone: "z", RPM: 6, Key: "new"}, RateLimit{}); !d.Allowed {
		t.Fatalf("new key refused by a full zone: %v", d.RetryAfter)
	}
	if got := stampCount(l, "z", "new"); got != 0 {
		t.Fatalf("unrecorded key kept %d stamps", got)
	}
	// The flood stops; one window later its keys are outside their window and
	// eviction makes room again.
	clock.Store(int64(RateWindow))
	if ok, _ := l.Allow("z", 6, "new"); !ok {
		t.Fatalf("zone did not recover after the flood's window")
	}
	if got := stampCount(l, "z", "new"); got != 1 {
		t.Fatalf("recovered key kept %d stamps, want 1", got)
	}
	if got := zoneKeys(l, "z"); got >= maxKeys {
		t.Fatalf("eviction freed no room: zone holds %d keys", got)
	}
}

// TestSweepKeepsLiveThrottle checks Sweep never drops a key still inside its
// window, whatever idle threshold the table push passes.
func TestSweepKeepsLiveThrottle(t *testing.T) {
	var clock atomic.Int64
	l := NewLimiter(func() time.Time { return time.Unix(0, clock.Load()) })
	for range 10 {
		if ok, _ := l.Allow("z", 60, "k"); !ok {
			t.Fatalf("denied inside budget")
		}
	}
	keep := map[string]bool{"z": true}
	clock.Store(int64(5 * time.Second))
	l.Sweep(keep, time.Second)
	if got := stampCount(l, "z", "k"); got != 10 {
		t.Fatalf("sweep dropped a live key: %d stamps left, want 10", got)
	}
	// Once the widest window has passed, the same key is idle and may go.
	clock.Store(int64(time.Minute + time.Second))
	l.Sweep(keep, time.Second)
	if got := stampCount(l, "z", "k"); got != 0 {
		t.Fatalf("sweep kept an idle key: %d stamps left", got)
	}
}

// TestAPIUploadBudgetIsSeparateFromAPI checks the deploy-sized upload zone
// admits a deploy's burst on the API host while the API's own per-client
// budget still limits another path from the same client.
func TestAPIUploadBudgetIsSeparateFromAPI(t *testing.T) {
	const clientIP = "10.9.9.9"
	up := "127.0.0.1:1"
	h := testHandler(t, &Table{Generation: 1, Exact: map[string]Route{
		"api.test": {
			Kind:       KindAPI,
			Upstream:   up,
			ClientRPM:  1800,
			ClientZone: "platform:client:api",
			UploadRPM:  12000,
			UploadZone: "platform:client:upload",
		},
	}})
	// Freeze the limiter clock: every request is inside one 10 s window.
	shared.mu.Lock()
	shared.st.lim = NewLimiter(func() time.Time { return time.Unix(0, 0) })
	shared.publishLocked()
	shared.mu.Unlock()
	next, _ := nextOK(map[string]string{VarRoute: KindAPI, VarUpstream: up})
	req := func(method, path string) *http.Request {
		r := httptest.NewRequest(method, "http://api.test"+path, nil)
		ctx := context.WithValue(r.Context(), caddyhttp.VarsCtxKey,
			map[string]any{caddyhttp.ClientIPVarKey: clientIP})
		return r.WithContext(ctx)
	}
	serve := func(method, path string) *httptest.ResponseRecorder {
		w := httptest.NewRecorder()
		if err := h.ServeHTTP(w, req(method, path), next); err != nil {
			t.Fatalf("%s %s: %v", method, path, err)
		}
		return w
	}
	for i := range 1000 {
		if w := serve(http.MethodPut, "/void-upload/asset/x"); w.Code != http.StatusOK {
			t.Fatalf("upload %d: status %d, want 200", i+1, w.Code)
		}
	}
	// 1800/min rounds to 300 per 10 s window on the API's own path.
	for i := range 300 {
		if w := serve(http.MethodGet, "/api/v1/instance"); w.Code != http.StatusOK {
			t.Fatalf("API request %d: status %d, want 200", i+1, w.Code)
		}
	}
	w := serve(http.MethodGet, "/api/v1/instance")
	if w.Code != http.StatusTooManyRequests || w.Header().Get("Retry-After") == "" {
		t.Fatalf("API request 301: status %d Retry-After %q, want 429", w.Code, w.Header().Get("Retry-After"))
	}
	if w := serve(http.MethodPut, "/void-upload/asset/x"); w.Code != http.StatusOK {
		t.Fatalf("upload after API refusal: status %d, want 200", w.Code)
	}
}

// TestServeRateLimited answers 429 with Retry-After from the client zone.
func TestServeRateLimited(t *testing.T) {
	table := &Table{Exact: map[string]Route{
		"a.test": {Kind: KindTenant, Upstream: "127.0.0.1:1", ClientRPM: 6, ClientZone: "c_a"},
	}}
	e := testHandler(t, table)
	next, called := nextOK(map[string]string{VarRoute: KindTenant, VarUpstream: "127.0.0.1:1"})
	r := requestWithVars("a.test")
	r = r.WithContext(context.WithValue(r.Context(), caddyhttp.VarsCtxKey,
		map[string]any{caddyhttp.ClientIPVarKey: "10.9.9.9"}))
	// rpm 6 -> budget 1: first passes, second is 429.
	w := httptest.NewRecorder()
	if err := e.ServeHTTP(w, r, next); err != nil {
		t.Fatal(err)
	}
	if !called.Load() {
		t.Fatalf("first request not proxied")
	}
	w = httptest.NewRecorder()
	if err := e.ServeHTTP(w, r, next); err != nil {
		t.Fatal(err)
	}
	if w.Code != http.StatusTooManyRequests || w.Header().Get("Retry-After") == "" {
		t.Fatalf("want 429 with Retry-After, got %d", w.Code)
	}
}

// TestAtomicSwapUnderRace checks every request sees one coherent table.
func TestAtomicSwapUnderRace(t *testing.T) {
	e := testHandler(t, &Table{Generation: 1, Exact: map[string]Route{
		"a.test": {Kind: KindTenant, Upstream: "127.0.0.1:1"},
	}})
	var wg sync.WaitGroup
	stop := make(chan struct{})
	wg.Add(1)
	go func() {
		defer wg.Done()
		// Generations rise so every install applies; the content
		// alternates between two internally consistent tables.
		for gen := uint64(2); gen < 202; gen++ {
			select {
			case <-stop:
				return
			default:
			}
			next := &Table{Generation: gen, Exact: map[string]Route{
				"a.test": {Kind: KindTenant, Upstream: "127.0.0.1:1"},
			}}
			if gen%2 == 0 {
				next = &Table{Generation: gen, Exact: map[string]Route{
					"a.test": {Kind: KindCustom, Upstream: "127.0.0.1:2"},
				}}
			}
			if _, err := shared.install(next); err != nil {
				t.Errorf("install generation %d: %v", gen, err)
				return
			}
		}
	}()
	// Every request must see one coherent table: route and upstream agree,
	// and the vars the static config branches on are always set together.
	for range 200 {
		seen := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
			route, _ := caddyhttp.GetVar(r.Context(), VarRoute).(string)
			up, _ := caddyhttp.GetVar(r.Context(), VarUpstream).(string)
			if (route == KindTenant && up != "127.0.0.1:1") || (route == KindCustom && up != "127.0.0.1:2") {
				t.Errorf("mixed table: route=%q upstream=%q", route, up)
				return nil
			}
			if route == "" || up == "" {
				t.Errorf("vars missing: route=%q upstream=%q", route, up)
			}
			return nil
		})
		w := httptest.NewRecorder()
		if err := e.ServeHTTP(w, requestWithVars("a.test"), seen); err != nil {
			t.Fatal(err)
		}
	}
	close(stop)
	wg.Wait()
}

// TestHoldAndRelease holds while the upstream is down and proxies once it is up.
func TestHoldAndRelease(t *testing.T) {
	healthy := &atomic.Bool{} // starts down
	resetShared(t, &Table{Exact: map[string]Route{
		"a.test": {Kind: KindTenant, Upstream: "127.0.0.1:9"},
	}}, NewProber(5*time.Millisecond, 10*time.Millisecond, func(string) bool { return healthy.Load() }))
	shared.holdCap = 10 * time.Second
	hold := EdgeHold{}
	next, called := nextOK(map[string]string{VarRoute: KindTenant})
	// EdgeRoutes sets the vars; the hold reads them.
	routes := &EdgeRoutes{}
	r := requestWithVars("a.test")
	w := httptest.NewRecorder()
	noop, _ := nextOK(nil)
	if err := routes.ServeHTTP(w, r, noop); err != nil {
		t.Fatal(err)
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		w := httptest.NewRecorder()
		_ = hold.ServeHTTP(w, r, next)
	}()
	// While down, the request must not reach the upstream.
	select {
	case <-done:
		t.Fatalf("request proxied while upstream down")
	case <-time.After(50 * time.Millisecond):
	}
	healthy.Store(true)
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatalf("held request never released after healthy")
	}
	if !called.Load() {
		t.Fatalf("released request did not reach next")
	}
}

// TestHoldSkipsAsleep leaves asleep routes to the wake hop and never probes them.
func TestHoldSkipsAsleep(t *testing.T) {
	// F2: a down prober plus Asleep must reach next immediately — the wake
	// hop, not the hold, waits for the fleet.
	down := NewProber(time.Hour, time.Second, func(string) bool { return false })
	resetShared(t, &Table{Exact: map[string]Route{
		"a.test": {Kind: KindTenant, Upstream: "127.0.0.1:9", Asleep: true},
	}}, down)
	routes := &EdgeRoutes{}
	hold := EdgeHold{}
	next, called := nextOK(map[string]string{VarRoute: KindTenant})
	r := requestWithVars("a.test")
	w := httptest.NewRecorder()
	if err := routes.ServeHTTP(w, r, next); err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() { done <- hold.ServeHTTP(httptest.NewRecorder(), r, next) }()
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("asleep hold returned error: %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatalf("asleep route held despite down prober")
	}
	if !called.Load() {
		t.Fatalf("asleep request did not reach next")
	}
	// Asleep upstreams are never probed.
	if tracks("127.0.0.1:9") {
		t.Fatalf("asleep upstream must not be tracked")
	}
}

// TestHoldTimeoutReturns503WithoutProxying answers 503 at the cap, never a proxy.
func TestHoldTimeoutReturns503WithoutProxying(t *testing.T) {
	resetShared(t, &Table{Exact: map[string]Route{
		"a.test": {Kind: KindTenant, Upstream: "127.0.0.1:9"},
	}}, NewProber(time.Hour, time.Second, func(string) bool { return false }))
	shared.holdCap = 40 * time.Millisecond
	routes := &EdgeRoutes{}
	hold := EdgeHold{}
	next, called := nextOK(map[string]string{VarRoute: KindTenant})
	r := requestWithVars("a.test")
	w := httptest.NewRecorder()
	noop, _ := nextOK(nil)
	if err := routes.ServeHTTP(w, r, noop); err != nil {
		t.Fatal(err)
	}
	w = httptest.NewRecorder()
	err := hold.ServeHTTP(w, r, next)
	if called.Load() {
		t.Fatalf("timed-out hold must not proxy")
	}
	herr, ok := err.(caddyhttp.HandlerError)
	if !ok || herr.StatusCode != http.StatusServiceUnavailable {
		t.Fatalf("want 503 HandlerError, got %#v", err)
	}
}

// TestTwoInstancesShareOneTable pushes once and swaps the table for every instance.
func TestTwoInstancesShareOneTable(t *testing.T) {
	// F1: every instance reads the same process-wide table; one push
	// swaps it for all of them.
	testHandler(t, &Table{Exact: map[string]Route{
		"a.test": {Kind: KindTenant, Upstream: "127.0.0.1:1"},
	}})
	first, second := &EdgeRoutes{}, &EdgeRoutes{}
	raw := `{"generation": 2, "exact": {"b.test": {"kind": "custom", "upstream": "127.0.0.1:2"}}}`
	r := httptest.NewRequest(http.MethodPost, "/edge/routes", strings.NewReader(raw))
	if err := handleAdmin(httptest.NewRecorder(), r); err != nil {
		t.Fatalf("push rejected: %v", err)
	}
	for i, e := range []*EdgeRoutes{first, second} {
		seen := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
			up, _ := caddyhttp.GetVar(r.Context(), VarUpstream).(string)
			if up != "127.0.0.1:2" {
				t.Errorf("instance %d routes stale upstream %q", i, up)
			}
			return nil
		})
		w := httptest.NewRecorder()
		if err := e.ServeHTTP(w, requestWithVars("b.test"), seen); err != nil {
			t.Fatal(err)
		}
		if _, ok := liveTable().Lookup("a.test"); ok {
			t.Fatalf("stale host survived the swap")
		}
	}
}

// TestWaitOutcomes distinguishes the cap from an untracked upstream.
func TestWaitOutcomes(t *testing.T) {
	// Down past the cap is TimedOut; an untracked upstream is Abandoned
	// (fail open), never reported as healthy.
	p := NewProber(time.Hour, time.Second, func(string) bool { return false })
	p.Track(map[string]bool{"127.0.0.1:9": true})
	defer p.Stop()
	start := time.Now()
	if got := p.Wait("127.0.0.1:9", 5*time.Millisecond, 40*time.Millisecond); got != WaitTimedOut {
		t.Fatalf("dead upstream: Wait = %s, want timed out", got)
	}
	if time.Since(start) > 5*time.Second {
		t.Fatalf("hold cap ignored")
	}
	if got := p.Wait("untracked:1", 5*time.Millisecond, time.Millisecond); got != WaitAbandoned {
		t.Fatalf("untracked upstream: Wait = %s, want abandoned", got)
	}
}

// TestWaitAbandonsDroppedUpstream ends the hold alone when the table drops the upstream.
func TestWaitAbandonsDroppedUpstream(t *testing.T) {
	// A hold must end the moment the table stops tracking the upstream:
	// the route changed under the request, so waiting out the cap only
	// delays the new route's answer.
	down := make(chan struct{})
	p := NewProber(time.Hour, time.Second, func(string) bool {
		<-down
		return false
	})
	defer p.Stop()
	p.Track(map[string]bool{"127.0.0.1:9": true})
	done := make(chan WaitOutcome, 1)
	go func() { done <- p.Wait("127.0.0.1:9", 5*time.Millisecond, 10*time.Second) }()
	p.Track(map[string]bool{})
	select {
	case got := <-done:
		if got != WaitAbandoned {
			t.Fatalf("Wait = %s, want abandoned", got)
		}
	case <-time.After(2 * time.Second):
		t.Fatalf("Wait never noticed the upstream was dropped")
	}
	close(down)
	if got := p.Health("127.0.0.1:9"); got != HealthUntracked {
		t.Fatalf("dropped upstream health = %s, want untracked", got)
	}
}

// TestWildcardWireShape accepts the nested runner shape and rejects the flat one.
func TestWildcardWireShape(t *testing.T) {
	// The runner serializes wildcards nested as {"suffix", "route"}; a flat
	// shape would decode with a zero Route and fail validation.
	testHandler(t, &Table{})
	raw := `{"generation": 3, "exact": {}, "wildcards": [{"suffix": ".example.com", "route": {"kind": "fallback", "upstream": "127.0.0.1:8080", "rewrite": "/v1/edge/fallback"}}]}}`
	r := httptest.NewRequest(http.MethodPost, "/edge/routes", strings.NewReader(raw))
	w := httptest.NewRecorder()
	if err := handleAdmin(w, r); err != nil {
		t.Fatalf("nested wildcard rejected: %v", err)
	}
	rt, ok := liveTable().Lookup("anything.example.com")
	if !ok || rt.Kind != KindFallback || rt.Rewrite != "/v1/edge/fallback" {
		t.Fatalf("wildcard not applied: %+v %v", rt, ok)
	}
	flat := `{"generation": 4, "exact": {}, "wildcards": [{"suffix": ".example.com", "kind": "fallback", "upstream": "127.0.0.1:8080"}]}}`
	r = httptest.NewRequest(http.MethodPost, "/edge/routes", strings.NewReader(flat))
	w = httptest.NewRecorder()
	if _, ok := handleAdmin(w, r).(caddy.APIError); !ok {
		t.Fatalf("flat wildcard must be rejected")
	}
}

// TestConcurrentPostsNewestWins keeps the newest generation under overlap.
func TestConcurrentPostsNewestWins(t *testing.T) {
	// Two overlapping POSTs, older and newer generation: whatever order
	// they run in, the newer generation wins and the older gets a 409.
	testHandler(t, &Table{Generation: 100, Exact: map[string]Route{
		"a.test": {Kind: KindTenant, Upstream: "127.0.0.1:1"},
	}})
	post := func(gen uint64) {
		raw := `{"generation": ` + itoa(gen) + `, "exact": {"h.test": {"kind": "custom", "upstream": "127.0.0.1:2"}}}`
		r := httptest.NewRequest(http.MethodPost, "/edge/routes", strings.NewReader(raw))
		_ = handleAdmin(httptest.NewRecorder(), r)
	}
	// Rounds of two overlapping POSTs from a start barrier. Whatever order
	// a round runs in, the newer generation wins; without the lock the
	// older routinely swaps last.
	for round := uint64(0); round < 30; round++ {
		base := uint64(200 + round*2)
		start := make(chan struct{})
		var wg sync.WaitGroup
		for _, gen := range []uint64{base + 1, base + 2} {
			wg.Add(1)
			go func(g uint64) {
				defer wg.Done()
				<-start
				post(g)
			}(gen)
		}
		close(start)
		wg.Wait()
		final := liveTable()
		if final == nil || final.Generation != base+2 {
			got := uint64(0)
			if final != nil {
				got = final.Generation
			}
			t.Fatalf("round %d: want newest generation %d, got %d", round, base+2, got)
		}
	}
}

// TestRejectsOlderGeneration answers 409 for a stale generation and keeps the live table.
func TestRejectsOlderGeneration(t *testing.T) {
	// F6: generations are monotonic; an older table landing last must not
	// un-publish newer routes.
	testHandler(t, &Table{Generation: 9, Exact: map[string]Route{
		"a.test": {Kind: KindTenant, Upstream: "127.0.0.1:1"},
	}})
	old := `{"generation": 8, "exact": {"b.test": {"kind": "custom", "upstream": "127.0.0.1:2"}}}`
	r := httptest.NewRequest(http.MethodPost, "/edge/routes", strings.NewReader(old))
	w := httptest.NewRecorder()
	err := handleAdmin(w, r)
	apiErr, ok := err.(caddy.APIError)
	if !ok || apiErr.HTTPStatus != http.StatusConflict {
		t.Fatalf("want 409 APIError, got %#v", err)
	}
	if _, ok := liveTable().Lookup("b.test"); ok {
		t.Fatalf("older generation clobbered the table")
	}
	same := `{"generation": 9, "exact": {"c.test": {"kind": "custom", "upstream": "127.0.0.1:3"}}}`
	r = httptest.NewRequest(http.MethodPost, "/edge/routes", strings.NewReader(same))
	if err := handleAdmin(httptest.NewRecorder(), r); err != nil {
		t.Fatalf("same generation must be accepted (idempotent re-push): %v", err)
	}
}

// TestConcurrentPushesKeepNewest serializes overlapping pushes around the check.
func TestConcurrentPushesKeepNewest(t *testing.T) {
	// Overlapping pushes must serialize around the generation check and
	// the swap: the final table is always the newest generation, never a
	// stale one landing last. Rounds of 16 concurrent pushes from a start
	// barrier force the interleave; without the lock a lower generation
	// routinely swaps last.
	testHandler(t, &Table{Generation: 100, Exact: map[string]Route{
		"a.test": {Kind: KindTenant, Upstream: "127.0.0.1:1"},
	}})
	for round := 0; round < 10; round++ {
		base := uint64(200 + round*16)
		start := make(chan struct{})
		var wg sync.WaitGroup
		for g := base + 16; g > base; g-- {
			wg.Add(1)
			go func(gen uint64) {
				defer wg.Done()
				<-start
				raw := `{"generation": ` + itoa(gen) + `, "exact": {"h` + itoa(gen) + `.test": {"kind": "custom", "upstream": "127.0.0.1:2"}}}`
				r := httptest.NewRequest(http.MethodPost, "/edge/routes", strings.NewReader(raw))
				_ = handleAdmin(httptest.NewRecorder(), r)
			}(g)
		}
		close(start)
		wg.Wait()
		final := liveTable()
		if final == nil || final.Generation != base+16 {
			got := uint64(0)
			if final != nil {
				got = final.Generation
			}
			t.Fatalf("round %d: want newest generation %d, got %d", round, base+16, got)
		}
	}
}

// itoa formats a generation without importing strconv.
func itoa(n uint64) string {
	if n == 0 {
		return "0"
	}
	var b [20]byte
	i := len(b)
	for n > 0 {
		i--
		b[i] = byte('0' + n%10)
		n /= 10
	}
	return string(b[i:])
}

// TestAdminReportsLiveGeneration covers the probe the runner reads before
// skipping an unchanged re-push: GET answers the generation this process
// actually serves, 0 while it has no table, so a restarted Caddy can never
// look current to the runner.
func TestAdminReportsLiveGeneration(t *testing.T) {
	testHandler(t, nil)
	w := httptest.NewRecorder()
	r := httptest.NewRequest(http.MethodGet, "/edge/routes", nil)
	if err := handleAdmin(w, r); err != nil {
		t.Fatalf("probe with no table: %v", err)
	}
	if body := w.Body.String(); !strings.Contains(body, `"generation":0`) {
		t.Fatalf("empty edge must report generation 0, got %s", body)
	}

	testHandler(t, &Table{
		Generation: 13,
		Exact: map[string]Route{
			"a.test": {Kind: KindTenant, Upstream: "127.0.0.1:1"},
		},
		Wildcards: []Wildcard{{
			Suffix: ".test",
			Route:  Route{Kind: KindFallback, Upstream: "127.0.0.1:2"},
		}},
	})
	w = httptest.NewRecorder()
	r = httptest.NewRequest(http.MethodGet, "/edge/routes", nil)
	if err := handleAdmin(w, r); err != nil {
		t.Fatalf("probe with a table: %v", err)
	}
	body := w.Body.String()
	if !strings.Contains(body, `"generation":13`) || !strings.Contains(body, `"routes":2`) {
		t.Fatalf("live edge must report generation 13 and 2 routes, got %s", body)
	}
}

// TestAdminValidation maps a bad table to 400, keeps the old one and 405s other verbs.
func TestAdminValidation(t *testing.T) {
	testHandler(t, &Table{Generation: 7, Exact: map[string]Route{
		"a.test": {Kind: KindTenant, Upstream: "127.0.0.1:1"},
	}})
	bad := `{"generation": 8, "exact": {"b.test": {"kind": "nope"}}}`
	r := httptest.NewRequest(http.MethodPost, "/edge/routes", strings.NewReader(bad))
	w := httptest.NewRecorder()
	// handleAdmin returns caddy.APIError; the admin framework turns it
	// into the status code, so assert on the value here.
	err := handleAdmin(w, r)
	apiErr, ok := err.(caddy.APIError)
	if !ok || apiErr.HTTPStatus != http.StatusBadRequest {
		t.Fatalf("want 400 APIError, got %#v", err)
	}
	// Old table intact.
	if r2, ok := liveTable().Lookup("a.test"); !ok || r2.Kind != KindTenant {
		t.Fatalf("bad push clobbered the table")
	}
	good := `{"generation": 8, "exact": {"b.test": {"kind": "custom", "upstream": "127.0.0.1:2"}}}`
	r = httptest.NewRequest(http.MethodPost, "/edge/routes", strings.NewReader(good))
	w = httptest.NewRecorder()
	if err := handleAdmin(w, r); err != nil {
		t.Fatalf("good push rejected: %v", err)
	}
	if r2, ok := liveTable().Lookup("b.test"); !ok || r2.Upstream != "127.0.0.1:2" {
		t.Fatalf("good push not applied")
	}
	if _, ok := liveTable().Lookup("a.test"); ok {
		t.Fatalf("stale host survived the swap")
	}
	r = httptest.NewRequest(http.MethodDelete, "/edge/routes", nil)
	w = httptest.NewRecorder()
	err = handleAdmin(w, r)
	apiErr, ok = err.(caddy.APIError)
	if !ok || apiErr.HTTPStatus != http.StatusMethodNotAllowed {
		t.Fatalf("want 405 APIError, got %#v", err)
	}
}

// TestAsleepAndGatedVars publishes the wake/gate vars and the 404 vs 503 split.
func TestAsleepAndGatedVars(t *testing.T) {
	table := &Table{Exact: map[string]Route{
		"sleepy.test": {Kind: KindTenant, Upstream: "127.0.0.1:1", Asleep: true},
		"gated.test":  {Kind: KindEnv, Upstream: "127.0.0.1:2", Gated: true},
	}}
	e := testHandler(t, table)
	for _, tc := range []struct{ host, v, want string }{
		{"sleepy.test", VarWake, "1"},
		{"gated.test", VarGate, "1"},
	} {
		seen := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
			got, _ := caddyhttp.GetVar(r.Context(), tc.v).(string)
			if got != tc.want {
				t.Errorf("%s: var %s = %q, want %q", tc.host, tc.v, got, tc.want)
			}
			return nil
		})
		w := httptest.NewRecorder()
		if err := e.ServeHTTP(w, requestWithVars(tc.host), seen); err != nil {
			t.Fatal(err)
		}
	}
	next, _ := nextOK(nil)
	w := httptest.NewRecorder()
	if err := e.ServeHTTP(w, requestWithVars("missing.test"), next); err != nil {
		t.Fatal(err)
	}
	// Loaded table, unknown host: 404 (the 503 is only for the boot gap).
	if w.Code != http.StatusNotFound {
		t.Fatalf("unknown host: want 404, got %d", w.Code)
	}
	// No table at all: 503 edge starting.
	resetShared(t, nil, nil)
	w = httptest.NewRecorder()
	if err := e.ServeHTTP(w, requestWithVars("missing.test"), next); err != nil {
		t.Fatal(err)
	}
	if w.Code != http.StatusServiceUnavailable {
		t.Fatalf("unloaded edge: want 503, got %d", w.Code)
	}
}

// TestLastCleanupDrainsSharedState drops the table, limiter and prober at the last cleanup.
func TestLastCleanupDrainsSharedState(t *testing.T) {
	table := &Table{Generation: 1, Exact: map[string]Route{
		"a.test": {Kind: KindTenant, Upstream: "127.0.0.1:1"},
	}}
	e := testHandler(t, table)
	next, called := nextOK(nil)
	if err := e.ServeHTTP(httptest.NewRecorder(), requestWithVars("a.test"), next); err != nil {
		t.Fatal(err)
	}
	if !called.Load() {
		t.Fatalf("loaded edge did not proxy")
	}

	if err := e.Cleanup(); err != nil {
		t.Fatal(err)
	}
	snap := shared.snapshot()
	if snap.phase != PhaseDraining || snap.tab != nil || snap.lim != nil {
		t.Fatalf("after the last Cleanup: phase %s tab %v lim %v, want draining with nothing",
			snap.phase, snap.tab, snap.lim)
	}
	shared.mu.Lock()
	prober := shared.st.prober
	shared.mu.Unlock()
	if prober != nil {
		t.Fatalf("after the last Cleanup the prober still runs")
	}

	// A request racing the cleanup must not be served from the dropped
	// table (the old code kept it behind a nil limiter, so the same 503
	// served a table it had already released).
	called.Store(false)
	w := httptest.NewRecorder()
	if err := e.ServeHTTP(w, requestWithVars("a.test"), next); err != nil {
		t.Fatal(err)
	}
	if called.Load() {
		t.Fatalf("request served from the drained table")
	}
	if w.Code != http.StatusServiceUnavailable {
		t.Fatalf("draining edge answered %d, want 503", w.Code)
	}

	// Re-provisioning without a table file starts a fresh boot: the old
	// table must not come back now that a limiter exists again.
	shared.retain(zap.NewNop())
	called.Store(false)
	w = httptest.NewRecorder()
	if err := e.ServeHTTP(w, requestWithVars("a.test"), next); err != nil {
		t.Fatal(err)
	}
	if called.Load() {
		t.Fatalf("stale table served after re-provisioning")
	}
	if w.Code != http.StatusServiceUnavailable || !strings.Contains(w.Body.String(), "edge starting") {
		t.Fatalf("booting edge answered %d %q, want 503 edge starting", w.Code, w.Body.String())
	}
	shared.release()
}

// TestProvisionOrdersByGeneration keeps a newer pushed table over an older file.
func TestProvisionOrdersByGeneration(t *testing.T) {
	// A config reload re-reads the table file. The file is only as fresh as
	// the runner's last write, which can be older than a table it has
	// pushed since; the load must keep the newer routes.
	dir := t.TempDir()
	path := filepath.Join(dir, "routes.json")
	writeTableFile(t, path, `{"generation": 5, "exact": {"file.test": {"kind": "tenant", "upstream": "127.0.0.1:5"}}}`)

	testHandler(t, nil)
	push := `{"generation": 9, "exact": {"pushed.test": {"kind": "tenant", "upstream": "127.0.0.1:9"}}}`
	r := httptest.NewRequest(http.MethodPost, "/edge/routes", strings.NewReader(push))
	if err := handleAdmin(httptest.NewRecorder(), r); err != nil {
		t.Fatalf("push rejected: %v", err)
	}

	routes := &EdgeRoutes{TablePath: path}
	if err := routes.Provision(caddy.Context{}); err != nil {
		t.Fatalf("Provision: %v", err)
	}
	if _, ok := liveTable().Lookup("pushed.test"); !ok {
		t.Fatalf("the older table file clobbered the pushed table")
	}
	if _, ok := liveTable().Lookup("file.test"); ok {
		t.Fatalf("older file routes went live")
	}
	if gen := liveTable().Generation; gen != 9 {
		t.Fatalf("generation = %d, want 9", gen)
	}

	// A genuinely newer file still loads.
	writeTableFile(t, path, `{"generation": 10, "exact": {"file.test": {"kind": "tenant", "upstream": "127.0.0.1:5"}}}`)
	if err := routes.Provision(caddy.Context{}); err != nil {
		t.Fatalf("Provision: %v", err)
	}
	if _, ok := liveTable().Lookup("file.test"); !ok {
		t.Fatalf("newer table file not applied")
	}
}

// TestEqualGenerationContentApplies applies a correction and no-ops an identical re-push.
func TestEqualGenerationContentApplies(t *testing.T) {
	// The runner only re-pushes identical bytes under a generation, so an
	// equal generation with different routes is a correction that must
	// land instead of being dropped as a no-op.
	testHandler(t, &Table{Generation: 4, Exact: map[string]Route{
		"old.test": {Kind: KindTenant, Upstream: "127.0.0.1:1"},
	}})
	corrected := `{"generation": 4, "exact": {"new.test": {"kind": "tenant", "upstream": "127.0.0.1:2"}}}`
	r := httptest.NewRequest(http.MethodPost, "/edge/routes", strings.NewReader(corrected))
	if err := handleAdmin(httptest.NewRecorder(), r); err != nil {
		t.Fatalf("equal-generation correction rejected: %v", err)
	}
	if _, ok := liveTable().Lookup("new.test"); !ok {
		t.Fatalf("equal-generation correction was dropped")
	}
	// The identical re-push (the runner's backstop tick) is a no-op: the
	// installed table must stay the same value.
	before := liveTable()
	r = httptest.NewRequest(http.MethodPost, "/edge/routes", strings.NewReader(corrected))
	if err := handleAdmin(httptest.NewRecorder(), r); err != nil {
		t.Fatalf("identical re-push rejected: %v", err)
	}
	if liveTable() != before {
		t.Fatalf("identical re-push replaced the table")
	}
}

// writeTableFile writes a route table file for the Provision tests.
func writeTableFile(t *testing.T, path, body string) {
	t.Helper()
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatalf("writing %s: %v", path, err)
	}
}

// TestValidateRefusesImpossibleModes refuses hop, rewrite and limit combinations.
func TestValidateRefusesImpossibleModes(t *testing.T) {
	up := "127.0.0.1:1"
	bad := []Route{
		// The pod preview host is retired: its wire kind is no longer in the
		// closed set, so a table carrying it is refused (the old one keeps
		// serving).
		{Kind: "preview", Upstream: up},
		// Wake and gate are fleet/environment hops; on anything else the
		// static config would ignore them.
		{Kind: KindAPI, Upstream: up, Asleep: true},
		{Kind: KindTenant, Upstream: up, Gated: true},
		{Kind: KindFallback, Upstream: up, Gated: true},
		// Only git and the runner's fallback page have a rewrite.
		{Kind: KindTenant, Upstream: up, Rewrite: "/v1/edge/fallback"},
		{Kind: KindAPI, Upstream: up, Rewrite: "/x"},
		// Deny answers before every hop and limit.
		{Kind: KindDeny, Asleep: true},
		{Kind: KindDeny, ClientRPM: 1, ClientZone: "c"},
		// Upload budgets belong to the API route's /void-upload/ prefix only.
		{Kind: KindTenant, Upstream: up, UploadRPM: 60, UploadZone: "u"},
		{Kind: KindAPI, Upstream: up, UploadRPM: 60},
	}
	for i, r := range bad {
		if err := r.validate(); err == nil {
			t.Errorf("route %d (%+v) validates, want an error", i, r)
		}
	}
	good := []Route{
		{Kind: KindTenant, Upstream: up, Asleep: true},
		{Kind: KindEnv, Upstream: up, Asleep: true},
		{Kind: KindEnv, Upstream: up, Gated: true},
		// The runner parks an awake or gated environment that has no fleet
		// port yet: both hops are real on env-parked.
		{Kind: KindEnvPark, Upstream: up, Rewrite: "/v1/edge/fallback", Asleep: true},
		{Kind: KindEnvPark, Upstream: up, Rewrite: "/v1/edge/fallback", Gated: true},
		{Kind: KindGit, Upstream: up, Rewrite: "/v1/git{uri}"},
		{Kind: KindAPI, Upstream: up, UploadRPM: 12000, UploadZone: "u"},
	}
	for i, r := range good {
		if err := r.validate(); err != nil {
			t.Errorf("route %d (%+v) rejected: %v", i, r, err)
		}
	}
}

// TestModeTransitionTable pins deny/hold/wake/gate for every kind.
func TestModeTransitionTable(t *testing.T) {
	up := "127.0.0.1:1"
	cases := []struct {
		route                  Route
		deny, hold, wake, gate bool
	}{
		{Route{Kind: KindDeny}, true, false, false, false},
		{Route{Kind: KindAPI, Upstream: up}, false, false, false, false},
		{Route{Kind: KindGit, Upstream: up}, false, false, false, false},
		{Route{Kind: KindTenant, Upstream: up}, false, true, false, false},
		{Route{Kind: KindCustom, Upstream: up}, false, true, false, false},
		{Route{Kind: KindTenant, Upstream: up, Asleep: true}, false, false, true, false},
		{Route{Kind: KindEnv, Upstream: up}, false, true, false, false},
		{Route{Kind: KindEnv, Upstream: up, Asleep: true}, false, false, true, false},
		{Route{Kind: KindEnv, Upstream: up, Gated: true}, false, true, false, true},
		{Route{Kind: KindEnvPark, Upstream: up}, false, false, false, false},
		{Route{Kind: KindFallback, Upstream: up}, false, false, false, false},
	}
	for _, tc := range cases {
		m := tc.route.mode()
		if m.Deny() != tc.deny || m.Hold() != tc.hold || m.Wake() != tc.wake || m.Gate() != tc.gate {
			t.Errorf("%s asleep=%v gated=%v: deny=%v hold=%v wake=%v gate=%v, want %v %v %v %v",
				tc.route.Kind, tc.route.Asleep, tc.route.Gated,
				m.Deny(), m.Hold(), m.Wake(), m.Gate(),
				tc.deny, tc.hold, tc.wake, tc.gate)
		}
		if m.Kind() != tc.route.Kind {
			t.Errorf("mode kind = %q, want %q", m.Kind(), tc.route.Kind)
		}
	}
}

// TestHoldDecisionPublishedOnce publishes the hold decision and EdgeHold obeys it.
func TestHoldDecisionPublishedOnce(t *testing.T) {
	// EdgeHold branches on VarHold, which EdgeRoutes sets from the derived
	// mode: a parked or asleep host must pass even with a down prober.
	down := NewProber(time.Hour, time.Second, func(string) bool { return false })
	resetShared(t, &Table{Exact: map[string]Route{
		"awake.test":  {Kind: KindTenant, Upstream: "127.0.0.1:9"},
		"sleepy.test": {Kind: KindTenant, Upstream: "127.0.0.1:9", Asleep: true},
		"parked.test": {Kind: KindEnvPark, Upstream: "127.0.0.1:8", Rewrite: "/v1/edge/fallback"},
	}}, down)
	routes := &EdgeRoutes{}
	for _, tc := range []struct{ host, hold string }{
		{"awake.test", "1"},
		{"sleepy.test", ""},
		{"parked.test", ""},
	} {
		seen := caddyhttp.HandlerFunc(func(w http.ResponseWriter, r *http.Request) error {
			got, _ := caddyhttp.GetVar(r.Context(), VarHold).(string)
			if got != tc.hold {
				t.Errorf("%s: VarHold = %q, want %q", tc.host, got, tc.hold)
			}
			return nil
		})
		if err := routes.ServeHTTP(httptest.NewRecorder(), requestWithVars(tc.host), seen); err != nil {
			t.Fatal(err)
		}
	}
}
