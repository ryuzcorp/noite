// The noite edge module: a host route table for Caddy.
//
// Caddy's config is static after boot. The runner pushes this table on
// every app lifecycle event, and the reconcile tick as a backstop pushes
// only when the table changed or this process no longer reports the
// runner's generation (a restart lost it). All state (table, limiters, readiness
// probers) is process-wide and shared by every handler instance: the
// static config has one EdgeRoutes per site, and a push swaps the table
// once for all of them.
package edge

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"regexp"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/caddyserver/caddy/v2"
	"github.com/caddyserver/caddy/v2/caddyconfig/caddyfile"
	"github.com/caddyserver/caddy/v2/caddyconfig/httpcaddyfile"
	"github.com/caddyserver/caddy/v2/modules/caddyhttp"
	"go.uber.org/zap"
)

// init registers the module and its Caddyfile directives.
func init() {
	caddy.RegisterModule(new(EdgeRoutes))
	caddy.RegisterModule(new(EdgeHold))
	caddy.RegisterModule(new(EdgeAdmin))
	httpcaddyfile.RegisterHandlerDirective("edge_routes", parseCaddyfile)
	httpcaddyfile.RegisterHandlerDirective("edge_hold", parseHoldCaddyfile)
}

// Vars the module publishes for the static config.
const (
	// VarRoute is the route kind (tenant, custom, env, ...).
	VarRoute = "edge_route"
	// VarUpstream is the "127.0.0.1:port" upstream for reverse_proxy.
	VarUpstream = "edge_upstream"
	// VarProject is the route's validated project id, passed to the Void
	// access check so the edge and runner resolve the project once.
	VarProject = "edge_project"
	// VarWake is "1" when the static config must forward_auth /v1/edge/wake.
	VarWake = "edge_wake"
	// VarGate is "1" when the static config must forward_auth /v1/edge/env-gate.
	VarGate = "edge_gate"
	// VarHold is "1" when EdgeRoutes decided the request must wait for its
	// fleet upstream's readiness probe. EdgeHold reads it; the static
	// config never does, so the hold decision is made once.
	VarHold = "edge_hold"
	// VarVoidAccess is "1" when the route runs the Void access gate
	// (forward_auth /v1/edge/void-access); the static config branches on it.
	VarVoidAccess = "edge_void_access"
)

// Hold timing mirrors the old TENANT_PROXY: 20 s cap, 250 ms backstop.
const (
	HoldCap      = 20 * time.Second
	HoldRecheck  = 250 * time.Millisecond
	ProbeEvery   = 1 * time.Second
	ProbeTimeout = 2 * time.Second
)

// Phase is the shared edge's lifecycle, shared by every EdgeRoutes and
// EdgeHold instance.
//
//	stateDiagram-v2
//	    [*] --> Booting: first instance Provisioned
//	    Booting --> Loaded: a table is installed (file or push)
//	    Loaded --> Loaded: a newer table is installed / re-pushed
//	    Booting --> Draining: last instance Cleanup, no table yet
//	    Loaded --> Draining: last instance Cleanup
//	    Draining --> Booting: an instance is Provisioned again
//	    Draining --> Loaded: a push arrives before the process exits
//	    Draining --> [*]: the process stops
//
// The phase owns the resources it needs, so they can never disagree with
// it: Loaded has a table, a limiter and a prober; Booting and Draining have
// none. Requests answer from the phase: Booting is 503 "edge starting"
// (running, nothing pushed yet), Loaded routes and rate-limits, Draining is
// the same 503 with no table left to route with. A push that revives a
// draining edge creates its limiter and prober again; the process is
// exiting, so nothing serves them.
type Phase uint8

const (
	// PhaseBooting is provisioned but has no table yet.
	PhaseBooting Phase = iota
	// PhaseLoaded has a table, a limiter and a prober.
	PhaseLoaded
	// PhaseDraining has no instances left: the prober is stopped and the
	// table and limiter are dropped.
	PhaseDraining
)

// String names the phase for logs and test failures.
func (p Phase) String() string {
	switch p {
	case PhaseBooting:
		return "booting"
	case PhaseLoaded:
		return "loaded"
	case PhaseDraining:
		return "draining"
	}
	return "unknown"
}

// edgeState is what the current phase owns. The zero value is Booting with
// nothing, so the invariants hold by construction.
type edgeState struct {
	phase  Phase
	tab    *Table
	lim    *Limiter
	prober *Prober
}

// edgeSnapshot is the immutable view a request serves from. It is built by
// publishLocked while mu is held and never mutated afterwards.
type edgeSnapshot struct {
	phase Phase
	tab   *Table
	lim   *Limiter
}

// bootSnapshot answers requests before anything is published.
var bootSnapshot = &edgeSnapshot{phase: PhaseBooting}

// sharedState is the process-wide edge state, shared by every EdgeRoutes
// and EdgeHold instance (the static config provisions one per site).
type sharedState struct {
	mu sync.Mutex
	// refs counts provisioned instances; the last Cleanup drains the
	// shared state so a full Caddy stop leaks no goroutines.
	refs int
	st   edgeState
	// cur is the view requests serve from: the phase and the table, limiter
	// it owns, published together. Requests only Load it, so the hot path
	// takes no lock and still cannot observe a phase disagreeing with its
	// resources.
	cur         atomic.Pointer[edgeSnapshot]
	log         *zap.Logger
	holdRecheck time.Duration
	holdCap     time.Duration
	// newProber builds the prober a Loaded edge owns. Tests replace it with
	// one whose check they control.
	newProber func() *Prober
	// ctr counts admitted requests per app zone for the monthly cap and
	// the usage feed. It outlives table swaps (counts accumulate across
	// pushes) and is pruned, never reset, on reconcile.
	ctr *Counter
	// consumed marks one-time look-token hashes the edge already admitted
	// (hash -> expiry unix). First presentation wins; the marks ride to
	// the runner through /edge/counts so the next push drops them.
	consumed map[string]int64
	// isr is the process-wide Void ISR edge cache (bounded LRU, deployment
	// scoped, purgeable through /edge/isr/purge).
	isr *isrCache
}

var shared = newSharedState()

// newSharedState returns a booting shared state with the production probe timings.
func newSharedState() *sharedState {
	s := &sharedState{
		holdRecheck: HoldRecheck,
		holdCap:     HoldCap,
		newProber:   func() *Prober { return NewProber(ProbeEvery, ProbeTimeout, nil) },
		ctr:         NewCounter(nil),
		isr:         newISRCache(defaultISRLimits()),
	}
	s.cur.Store(&edgeSnapshot{phase: PhaseBooting})
	return s
}

// publishLocked makes the current edgeState the view requests see. Callers
// hold mu and call it after mutating s.st.
func (s *sharedState) publishLocked() {
	s.cur.Store(&edgeSnapshot{phase: s.st.phase, tab: s.st.tab, lim: s.st.lim})
}

// snapshot is the published view. A nil pointer means nothing was published
// yet, which is the boot phase.
func (s *sharedState) snapshot() *edgeSnapshot {
	if snap := s.cur.Load(); snap != nil {
		return snap
	}
	return bootSnapshot
}

// transitionLocked is the only writer of the phase. It also creates or drops
// the resources that phase has, in the same step, so a stale table can never
// survive behind a nil limiter. Callers hold mu and publish afterwards, once
// the whole operation is done.
func (s *sharedState) transitionLocked(next Phase) {
	prev := s.st.phase
	if prev == next {
		return
	}
	switch next {
	case PhaseBooting:
		s.st = edgeState{phase: PhaseBooting}
	case PhaseLoaded:
		if s.st.lim == nil {
			s.st.lim = NewLimiter(nil)
		}
		if s.st.prober == nil {
			s.st.prober = s.newProber()
		}
		s.st.phase = PhaseLoaded
	case PhaseDraining:
		if s.st.prober != nil {
			s.st.prober.Stop()
		}
		s.st = edgeState{phase: PhaseDraining}
	}
	if s.log != nil {
		s.log.Info("edge: phase transition",
			zap.String("from", prev.String()),
			zap.String("to", next.String()))
	}
}

// retain is the Provision transition: join the shared state, reviving it
// from Draining when this is the first instance after a full cleanup.
func (s *sharedState) retain(log *zap.Logger) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if log != nil {
		s.log = log
	}
	s.refs++
	if s.st.phase == PhaseDraining {
		s.transitionLocked(PhaseBooting)
		s.publishLocked()
	}
}

// release is the Cleanup transition: the last instance leaving drains the
// shared state, so no request can be served from a table whose limiter and
// prober are gone.
func (s *sharedState) release() {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.refs > 0 {
		s.refs--
	}
	if s.refs == 0 && s.st.phase != PhaseDraining {
		s.transitionLocked(PhaseDraining)
		s.publishLocked()
	}
}

// table returns the installed table, or nil before the first install.
func (s *sharedState) table() *Table {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.st.tab
}

// logger returns the current logger, or nil before the first Provision.
func (s *sharedState) logger() *zap.Logger {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.log
}

// Install is what installing a table did.
//
//	stateDiagram-v2
//	    [*] --> Applied: no table installed yet
//	    [*] --> Stale: generation older than the live table
//	    [*] --> Identical: same generation and byte-equal content
//	    [*] --> Applied: same generation, different content
//	    [*] --> Invalid: Validate refused it
//
// Both writers — the table file read in Provision and an admin push — go
// through install, so a config reload can no longer re-install a file older
// than a table the runner has pushed since.
type Install uint8

const (
	// InstallApplied means the table now serves.
	InstallApplied Install = iota
	// InstallStale means an older generation arrived too late.
	InstallStale
	// InstallIdentical means the re-push changed nothing.
	InstallIdentical
	// InstallInvalid means Validate refused the table.
	InstallInvalid
)

// String names the outcome for logs and test failures.
func (i Install) String() string {
	switch i {
	case InstallApplied:
		return "applied"
	case InstallStale:
		return "stale"
	case InstallIdentical:
		return "identical"
	case InstallInvalid:
		return "invalid"
	}
	return "unknown"
}

// install validates and installs t, converging the phase, prober and limiter
// in one locked step: overlapping pushes, or a push racing the Provision
// load, cannot interleave them. A refused table leaves the live one serving
// and returns the reason.
func (s *sharedState) install(t *Table) (Install, error) {
	if t.Exact == nil {
		t.Exact = make(map[string]Route)
	}
	if err := t.Validate(); err != nil {
		return InstallInvalid, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if cur := s.st.tab; cur != nil {
		if t.Generation < cur.Generation {
			return InstallStale, fmt.Errorf("edge: generation %d older than current %d", t.Generation, cur.Generation)
		}
		if t.Generation == cur.Generation && sameRoutes(cur, t) {
			return InstallIdentical, nil
		}
	}
	s.st.tab = t
	s.transitionLocked(PhaseLoaded)
	s.reconcileLocked(t)
	s.publishLocked()
	return InstallApplied, nil
}

// routesEqual compares two routes. The token list is a slice, so the
// struct is no longer comparable: tokens compare element-wise and the
// rest compares by value.
func routesEqual(a, b Route) bool {
	if !slices.Equal(a.LookTokens, b.LookTokens) {
		return false
	}
	return a.Kind == b.Kind &&
		a.ProjectID == b.ProjectID &&
		a.Upstream == b.Upstream &&
		a.Rewrite == b.Rewrite &&
		a.ClientRPM == b.ClientRPM &&
		a.ClientZone == b.ClientZone &&
		a.UploadRPM == b.UploadRPM &&
		a.UploadZone == b.UploadZone &&
		a.AppRPM == b.AppRPM &&
		a.AppZone == b.AppZone &&
		a.Asleep == b.Asleep &&
		a.Gated == b.Gated &&
		a.State == b.State &&
		a.NoIndex == b.NoIndex &&
		a.MonthlyCap == b.MonthlyCap &&
		a.MonthUsed == b.MonthUsed &&
		a.MonthWindow == b.MonthWindow &&
		a.Isolate == b.Isolate &&
		a.BrowserTelemetry == b.BrowserTelemetry &&
		a.EnvironmentID == b.EnvironmentID &&
		a.Protected == b.Protected &&
		a.Public == b.Public &&
		isrPolicyEqual(a.ISR, b.ISR)
}

// sameRoutes compares two tables' routes. Map iteration order and the JSON
// key order the runner's HashMap serializes with are irrelevant, so equal
// content compares equal however it was decoded.
func sameRoutes(a, b *Table) bool {
	if a.StatePrefix != b.StatePrefix || a.CookiePrefix != b.CookiePrefix || a.ApiUpstream != b.ApiUpstream || a.RunnerUpstream != b.RunnerUpstream || a.EdgeInternalSecret != b.EdgeInternalSecret || !authzEqual(a.Authz, b.Authz) {
		return false
	}
	if len(a.Exact) != len(b.Exact) || len(a.Wildcards) != len(b.Wildcards) {
		return false
	}
	for host, ra := range a.Exact {
		rb, ok := b.Exact[host]
		if !ok || !routesEqual(ra, rb) {
			return false
		}
	}
	for i, wa := range a.Wildcards {
		wb := b.Wildcards[i]
		if wa.Suffix != wb.Suffix || !routesEqual(wa.Route, wb.Route) {
			return false
		}
	}
	return true
}

// authzEqual compares the wire hook config; the compiled runtime is
// derived from it and never part of the table's content identity.
func authzEqual(a, b *Authz) bool {
	if a == nil || b == nil {
		return a == nil && b == nil
	}
	return a.Socket == b.Socket &&
		a.Secret == b.Secret &&
		a.TimeoutMS == b.TimeoutMS &&
		a.ChallengePath == b.ChallengePath &&
		a.ReportPath == b.ReportPath &&
		a.OwnerUID == b.OwnerUID &&
		slices.Equal(a.Cookies, b.Cookies)
}

// reconcileLocked tracks exactly the upstreams a hold can wait on and drops
// the limiter zones the table no longer references. Asleep routes are never
// probed: the wake hop waits for the fleet's health gate itself, so probing
// them would only burn checks on a deliberately parked fleet. It also
// records each route's monthly baseline offset and drops spent look-token
// marks the table no longer carries. Callers hold mu.
func (s *sharedState) reconcileLocked(t *Table) {
	keep := make(map[string]bool)
	fleet := make(map[string]bool)
	collect := func(r Route) {
		m := r.mode()
		if r.ClientZone != "" {
			keep[r.ClientZone] = true
		}
		if r.UploadZone != "" {
			keep[r.UploadZone] = true
		}
		if r.AppZone != "" {
			keep[r.AppZone] = true
		}
		if m.Hold() && r.Upstream != "" {
			fleet[r.Upstream] = true
		}
		// The table carries the runner-persisted baseline: from here the
		// enforced total is that baseline plus only what this edge counts
		// afterwards, so a baseline-raising push continues the budget
		// instead of double-counting it (see Counter.SetBaseline).
		if s.ctr != nil && r.MonthlyCap > 0 && r.AppZone != "" && r.MonthWindow != "" {
			s.ctr.SetBaseline(r.AppZone, r.MonthWindow, r.MonthUsed)
		}
	}
	for _, r := range t.Exact {
		collect(r)
	}
	for _, w := range t.Wildcards {
		collect(w.Route)
	}
	s.st.prober.Track(fleet)
	s.st.lim.Sweep(keep, time.Hour)
	if s.ctr != nil {
		s.ctr.Prune(keep, 2*time.Hour)
	}
	s.pruneConsumedLocked(t, time.Now().Unix())
}

// EdgeRoutes holds the pushed route table and serves it per request.
//
// Per request it does the minimum only Go can do: host lookup, http.vars,
// and per-app rate limiting. The readiness hold lives in EdgeHold, placed
// after the wake/gate hops, so an anonymous request to a gated env with a
// down fleet gets the gate's answer immediately instead of waiting out
// the hold.
type EdgeRoutes struct {
	// TablePath is the JSON file the runner writes atomically and the
	// module loads in Provision (restart persistence without a manual step).
	TablePath string `json:"table,omitempty"`
}

// CaddyModule returns the Caddy module information.
func (*EdgeRoutes) CaddyModule() caddy.ModuleInfo {
	return caddy.ModuleInfo{
		ID:  "http.handlers.edge_routes",
		New: func() caddy.Module { return new(EdgeRoutes) },
	}
}

// Provision joins the shared state and loads the table file (written by
// the runner before Caddy starts; a missing file leaves the edge booting —
// 503 — until the first push). The file is installed through the same
// generation ordering as a push, so a config reload never re-installs a
// table older than the one already live.
func (e *EdgeRoutes) Provision(ctx caddy.Context) error {
	if e.TablePath == "" {
		return fmt.Errorf("edge_routes: table path is required")
	}
	log := ctx.Logger()
	shared.retain(log)
	t, err := loadTable(e.TablePath)
	if err != nil {
		log.Warn("edge_routes: no table yet", zap.Error(err))
		return nil
	}
	outcome, err := shared.install(t)
	switch outcome {
	case InstallApplied:
		log.Info("edge_routes: table loaded",
			zap.Uint64("generation", t.Generation),
			zap.Int("exact", len(t.Exact)),
			zap.Int("wildcards", len(t.Wildcards)))
	case InstallInvalid:
		log.Warn("edge_routes: ignoring invalid table file", zap.Error(err))
	case InstallStale, InstallIdentical:
		log.Debug("edge_routes: table file is not newer than the live table",
			zap.Uint64("generation", t.Generation),
			zap.String("outcome", outcome.String()))
	}
	return nil
}

// Cleanup releases the shared state.
func (e *EdgeRoutes) Cleanup() error {
	shared.release()
	return nil
}

// Validate ensures the module was configured.
func (e *EdgeRoutes) Validate() error {
	if e.TablePath == "" {
		return fmt.Errorf("edge_routes: table path is required")
	}
	return nil
}

// UnmarshalCaddyfile sets up the handler from Caddyfile tokens (see
// parseInto in caddyfile.go).
func (e *EdgeRoutes) UnmarshalCaddyfile(d *caddyfile.Dispenser) error {
	return parseInto(e, d)
}

// loadTable decodes the table file. install owns normalization and
// validation, so the file and a push are judged by the same code.
func loadTable(path string) (*Table, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var t Table
	if err := json.Unmarshal(raw, &t); err != nil {
		return nil, err
	}
	return &t, nil
}

func headerDeleteFold(h http.Header, name string) {
	for key := range h {
		if strings.EqualFold(key, name) {
			delete(h, key)
		}
	}
}

// isPreviewHandback reports whether path is a runner-owned preview-auth
// hand-back on a gated route. The static config's @auth and @preview_auth
// routes own these paths on gated environments.
func isPreviewHandback(path string, m Mode) bool {
	return m.Gate() && (path == "/__noite/auth" || strings.HasPrefix(path, "/__noite/preview-auth"))
}

// oidcPrefix is the platform-owned workload-identity path Cello serves on
// every project fleet's public listener: the account issuer, federated
// issuer, discovery and JWKS documents. The match is a strict prefix on
// the escaped path (Cello matches its exact four documents beneath it),
// so a Worker can never be shadowed — and a Worker can never claim it
// either, since Cello answers first on its own paths.
const oidcPrefix = "/_cello/oidc/"

// oidcAcctSegment is Cello's account id grammar (mirrors
// `validate_account_id` on the fleet): 1–64 ASCII letters, digits,
// underscores, dots or hyphens. `.` and `..` match the grammar but are
// never accounts, so they stay gated below.
var oidcAcctSegment = regexp.MustCompile(`^[A-Za-z0-9._-]{1,64}$`)

// isCelloOIDCPath reports whether path is one of the four Cello
// workload-identity documents (see `is_public_path` on the fleet):
//
//	/_cello/oidc/accounts/<acct>/.well-known/{openid-configuration|jwks.json|jwks}
//	/_cello/oidc/accounts/<acct>/federated/.well-known/openid-configuration
//
// Exact shapes only: every other subpath falls through to the tenant
// Worker (which is what Cello serves there), so it must stay behind the
// Void access gate. No normalization, no case folding; the caller passes
// the escaped path, so encoded separators and dot-segments never decode
// into a match.
func isCelloOIDCPath(path string) bool {
	rest, ok := strings.CutPrefix(path, oidcPrefix)
	if !ok {
		return false
	}
	segs := strings.Split(rest, "/")
	if len(segs) < 3 || segs[0] != "accounts" {
		return false
	}
	acct := segs[1]
	if acct == "" || acct == "." || acct == ".." || !oidcAcctSegment.MatchString(acct) {
		return false
	}
	switch tail := segs[2:]; {
	case len(tail) == 2 && tail[0] == ".well-known" &&
		(tail[1] == "openid-configuration" || tail[1] == "jwks.json" || tail[1] == "jwks"):
		return true
	case len(tail) == 3 && tail[0] == "federated" &&
		tail[1] == ".well-known" && tail[2] == "openid-configuration":
		return true
	}
	return false
}

// publishRouteVarsExceptVoidAccess publishes the route vars for a fleet
// request that must not run the Void access gate (Cello OIDC documents):
// identical to publishRouteVars except edge_void_access stays unset, so
// the static config's void-access forward_auth hop never fires on it.
// Wake, gate and hold vars still publish — this changes authorization,
// never readiness.
func publishRouteVarsExceptVoidAccess(r *http.Request, route Route, mode Mode) {
	caddyhttp.SetVar(r.Context(), VarRoute, mode.Kind())
	caddyhttp.SetVar(r.Context(), VarUpstream, route.Upstream)
	caddyhttp.SetVar(r.Context(), VarProject, route.ProjectID)
	if mode.Wake() {
		caddyhttp.SetVar(r.Context(), VarWake, "1")
	}
	if mode.Gate() {
		caddyhttp.SetVar(r.Context(), VarGate, "1")
	}
	if mode.Hold() {
		caddyhttp.SetVar(r.Context(), VarHold, "1")
	}
}

// publishRouteVars sets the http.vars the static config branches on for one
// resolved route. The ordinary app path and the preview-auth hand-back path
// must publish the same values.
func publishRouteVars(r *http.Request, route Route, mode Mode) {
	caddyhttp.SetVar(r.Context(), VarRoute, mode.Kind())
	caddyhttp.SetVar(r.Context(), VarUpstream, route.Upstream)
	caddyhttp.SetVar(r.Context(), VarProject, route.ProjectID)
	if mode.Wake() {
		caddyhttp.SetVar(r.Context(), VarWake, "1")
	}
	if mode.Gate() {
		caddyhttp.SetVar(r.Context(), VarGate, "1")
	}
	if mode.Hold() {
		caddyhttp.SetVar(r.Context(), VarHold, "1")
	}
	if route.VoidAccess {
		caddyhttp.SetVar(r.Context(), VarVoidAccess, "1")
	}
}

// ServeHTTP implements caddyhttp.MiddlewareHandler.
func (e *EdgeRoutes) ServeHTTP(w http.ResponseWriter, r *http.Request, next caddyhttp.Handler) error {
	// Every trusted edge->runner or edge-internal header is platform-owned.
	// Delete client copies before route dispatch on every shape - api, id,
	// git and fallback, not only app routes: the plain platform proxies
	// pass request headers straight to the runner, where control endpoints
	// would otherwise treat forged identity or secret headers as trusted.
	for _, name := range []string{
		accessProjectInputHeader,
		assetProjectHeader,
		assetEnvHeader,
		assetRouteHeader,
		beaconProjectHeader,
		beaconEnvHeader,
		edgeSecretHeader,
	} {
		r.Header.Del(name)
	}
	snap := shared.snapshot()
	if snap.phase != PhaseLoaded {
		// Booting (nothing pushed yet) and Draining (the last instance
		// cleaned up) both have no table to route with. The answer stays
		// the boot gap's 503; the phase tells the two apart in the log.
		http.Error(w, "edge starting", http.StatusServiceUnavailable)
		return nil
	}
	route, ok := snap.tab.Lookup(r.Host)
	if !ok {
		// No route with a loaded table: 404, as Caddy did for unmatched
		// hosts. The 503 above is only for the phases that have no table.
		http.Error(w, "not found", http.StatusNotFound)
		return nil
	}
	mode := route.mode()
	authz := snap.tab.auth
	reportPath := ""
	if authz != nil {
		reportPath = authz.reportPath
	}
	// A report-only identity claims exactly one thing: the operator report
	// path. Every other request resolves as if the identity were absent —
	// through the wildcard fallback it had before — never through a fake
	// upstream, a wake or a shadowed route.
	if mode.ReportOnly() && !(reportPath != "" && authz.isReport(r.URL.EscapedPath())) {
		fallback, found := snap.tab.LookupWildcard(r.Host)
		if !found {
			http.Error(w, "not found", http.StatusNotFound)
			return nil
		}
		route = fallback
		mode = route.mode()
	}
	if mode.Deny() {
		http.Error(w, "not found", http.StatusNotFound)
		return nil
	}
	// Platform host proxies never expose the runner's internal edge control
	// endpoints. Caddy's forward_auth calls the runner directly, so the
	// public api./id. hosts have no legitimate use for /v1/edge/*.
	if mode.shape == ShapeProxy &&
		(strings.HasPrefix(r.URL.Path, "/v1/edge/") || strings.HasPrefix(r.URL.EscapedPath(), "/v1/edge/")) {
		http.Error(w, "not found", http.StatusNotFound)
		return nil
	}
	prefix := snap.tab.StatePrefix
	if prefix == "" {
		prefix = "/.noite"
	}
	// Merge duplicate Cookie headers before any reader sees them: Go's
	// Header.Get returns only the first value, which would let a second
	// `Cookie:` line smuggle a reserved auth cookie past the strip.
	mergeCookieHeaders(r)
	// Void platform identity headers belong to the dispatch alone: strip
	// client copies and neutralize Cloudflare Access artifacts on every
	// app request, public or protected.
	isrCredentialBypass := shouldBypassIsrHeaders(r.Header)
	if mode.appShape() {
		// The worker trusts the edge's forwarded host. X-Forwarded-For stays:
		// Caddy's trusted-proxy client-IP handling uses it; Host/Forwarded are
		// origin inputs the client must never choose.
		headerDeleteFold(r.Header, "X-Forwarded-Host")
		headerDeleteFold(r.Header, "Forwarded")
		stripVoidAccessHeaders(r)
	}
	// The report path is carried to the product authority before any state
	// page, wake, budget or fleet forwarding. An expired project stays
	// blocked exactly as it is today. Only tenant and verified custom hosts
	// (or the non-serving identity that backfills one) can report.
	reportRequest := reportPath != "" && mode.Reports() && route.ProjectID != "" &&
		authz.isReport(r.URL.EscapedPath())
	// The look credential is stripped before any hook call on an app
	// route (report included): consumption happens only on the ordinary
	// app path below, never on the report or challenge dispatches.
	if mode.appShape() && reportRequest {
		stripLookCredential(r)
	}
	if reportRequest && route.State == StateExpired {
		writeStatePage(w, route.State)
		return nil
	}
	// The report path never reaches the fleet, wakes anything or spends an
	// app budget, and it consumes no look token: the authority answers it
	// directly with a signed report status, no cookie and no redirect.
	if reportRequest {
		serveReport(w, r, route, authz)
		return nil
	}
	// Look admission, widened past the state page: a valid one-time
	// token (consumed by admitLookToken, first presentation wins) also
	// admits an active or sleeping app request, where it signs the
	// hook payload's look flag and arms the recorder below. Only
	// appShape routes in an admissible state consume — active,
	// sleeping or held — and never on the hook-owned challenge path
	// or under the reserved prefix (those dispatches spend no token).
	// Suspended and expired never admit and never consume. A non-active
	// project that is not admitted still answers its state page here,
	// before limits, hook or wake; "sleeping" is not a page — it wakes
	// on request below.
	challengePath := authz != nil && mode.appShape() && authz.isChallenge(r.URL.EscapedPath())
	lookAdmitted := false
	if mode.appShape() && !challengePath && !reserved(prefix, r.URL.Path) && lookAdmissibleState(route.State) {
		lookAdmitted = shared.admitLookToken(route, r, time.Now().Unix())
	}
	// The credential never reaches the hook or the fleet on an app
	// route, admitted or not: this strip covers the challenge dispatch
	// below (which re-strips after its budget check) and the ordinary
	// hook authorize call further down.
	if mode.appShape() {
		stripLookCredential(r)
	}
	if nonActive(route.State) && !lookAdmitted {
		writeStatePage(w, route.State)
		return nil
	}
	// The hook-owned challenge is one canonical path under the reserved
	// prefix: exact match only, GET/HEAD/POST only, budgeted before any
	// dispatch. It never reaches the fleet and never wakes anything.
	if challengePath {
		switch r.Method {
		case http.MethodGet, http.MethodHead, http.MethodPost:
		default:
			w.Header().Set("Allow", "GET, HEAD, POST")
			w.Header().Set("Cache-Control", "no-store")
			http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
			return nil
		}
		if !shared.admitLimits(w, r, route, snap) {
			return nil
		}
		stripLookCredential(r)
		var form []byte
		if r.Method == http.MethodPost {
			body, err := io.ReadAll(io.LimitReader(r.Body, maxAuthzForm+1))
			if err != nil {
				failAuthzClosed(w)
				return nil
			}
			if len(body) > maxAuthzForm {
				w.Header().Set("Cache-Control", "no-store")
				http.Error(w, "request too large", http.StatusRequestEntityTooLarge)
				return nil
			}
			form = body
		}
		if route.ProjectID == "" {
			failAuthzClosed(w)
			return nil
		}
		out, err := authz.authorize(r.Context(), r, route, form, authzClaims{})
		if err != nil {
			failAuthzClosed(w)
			return nil
		}
		if out.allow {
			w.Header().Set("Cache-Control", "no-store")
			w.Header().Set("Vary", "Cookie")
			w.WriteHeader(http.StatusNoContent)
			return nil
		}
		writeAuthzOutcome(w, out)
		return nil
	}
	// Browser telemetry script and beacon, answered by the edge itself
	// on appShape routes: after the non-active state page above (a held,
	// suspended or expired project records nothing), before the reserved
	// prefix, limits, hook dispatch for ordinary pages, wake and the
	// fleet. The script is suppressed on a look-admitted render (the
	// recorder owns that page); the beacon carries its own dispatch.
	// A cloud hand-back upstream reserves both paths even after an
	// opt-out. An inconsistent enabled route without one must still
	// fail closed in serveBeacon rather than leaking a beacon to a fleet.
	telemetryPaths := mode.appShape() && (snap.tab.ApiUpstream != "" || route.BrowserTelemetry)
	if telemetryPaths && r.URL.EscapedPath() == cJSPath && !lookAdmitted {
		serveCJS(w, r)
		return nil
	}
	if telemetryPaths && r.Method == http.MethodPost && r.URL.EscapedPath() == beaconPath {
		serveBeacon(w, r, route, authz, lookAdmitted, snap.tab.ApiUpstream, snap.tab.EdgeInternalSecret)
		return nil
	}
	// The reserved prefix is the edge's own: it answers there on every
	// route and an app never serves it.
	if reserved(prefix, r.URL.Path) {
		http.Error(w, "not found", http.StatusNotFound)
		return nil
	}
	// A look credential never reaches the app: both the header and the
	// query param are stripped before proxying (and before the hook, which
	// must never receive it). An admitted response tells the browser to
	// send no referrer.
	stripLookCredential(r)
	if lookAdmitted {
		w.Header().Set("Referrer-Policy", "no-referrer")
	}
	// Noindex overrides the app's own robots.txt, not just its headers.
	if route.NoIndex && r.URL.Path == "/robots.txt" {
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(robotsDeny))
		return nil
	}
	// Both zones are decided in one step: a refusal in the app zone must not
	// spend the client's budget, and Retry-After reports whichever zone is
	// still over budget the longest. The monthly cap refuses past the
	// budget; a 429 spends nothing.
	if !shared.admitLimits(w, r, route, snap) {
		return nil
	}
	// Preview-auth hand-backs on gated routes are answered by the static
	// config's @auth / @preview_auth routes after this module. Placing the
	// bypass here keeps every edge check above intact (phase, host lookup,
	// deny/report/state/challenge/reserved-prefix, look stripping and the
	// rate budgets) while handing the request to the runner untouched: no
	// hook authorize, no cookie isolation, no response writer chain, no ISR
	// and no telemetry/recorder shaping. The runner both reads the preview
	// gate cookies and sets its own __Host-noite_preview cookie, which the
	// isolation writer would strip as a platform cookie.
	if isPreviewHandback(r.URL.Path, mode) {
		publishRouteVars(r, route, mode)
		return next.ServeHTTP(w, r)
	}
	// Cello workload-identity documents (`/_cello/oidc/*`) on a live fleet
	// route are answered by the fleet's public listener beside the Worker
	// (Cello only serves its four issuer/discovery/JWKS paths there and
	// 404s everything else back to the Worker dispatch, so no app path is
	// shadowed). Relying parties fetch these documents anonymously, so
	// they bypass the module hook and the Void access gate exactly like
	// the preview hand-back above — but unlike it, they still need the
	// wake/gate vars (a sleeping fleet wakes; a gated preview keeps its
	// gate). Non-GET/HEAD refuses at the edge (Cello 405s it too);
	// parked routes (no fleet yet, fallback upstream) and platform routes
	// fall through to normal handling.
	if (mode.shape == ShapeFleet || mode.shape == ShapeEnv) && isCelloOIDCPath(r.URL.EscapedPath()) {
		if r.Method != http.MethodGet && r.Method != http.MethodHead {
			w.Header().Set("Allow", "GET, HEAD")
			w.Header().Set("Cache-Control", "no-store")
			http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
			return nil
		}
		publishRouteVarsExceptVoidAccess(r, route, mode)
		return next.ServeHTTP(w, r)
	}
	// The external hook authorizes every app request (tenant, custom,
	// preview) before any wake or fleet forwarding. The signed payload
	// carries look:true only for this request's consumed token (never
	// on the challenge dispatch above); the hook still decides — the
	// look flag bypasses its PIN gate only, nothing else. A hook answer
	// other than allow is served with bounded, allowlisted headers;
	// failures fail closed.
	hookActive := authz != nil && mode.appShape()
	if hookActive {
		if route.ProjectID == "" {
			failAuthzClosed(w)
			return nil
		}
		// A look token bypasses the state page only; the external authority
		// still decides every app request (a project:read tenant could mint
		// tokens, so bypassing the hook here would be a tenant authz bypass).
		// The consumed-token flag rides along signed, for the hook's PIN
		// gate only.
		out, err := authz.authorize(r.Context(), r, route, nil, authzClaims{look: lookAdmitted})
		if err != nil {
			failAuthzClosed(w)
			return nil
		}
		if !out.allow {
			writeAuthzOutcome(w, out)
			return nil
		}
		// The app never sees a reserved auth cookie, and the hook saw only
		// those names (never the app's own jar).
		if merged := r.Header.Get("Cookie"); merged != "" {
			if stripped := stripCookieNames(merged, authz.reservedSet()); stripped != "" {
				r.Header.Set("Cookie", stripped)
			} else {
				r.Header.Del("Cookie")
			}
		}
	}
	// Cookie isolation maps the request to the app's own host-locked
	// cookies before the fleet ever sees it.
	cookiePrefix := snap.tab.CookiePrefix
	if cookiePrefix == "" {
		cookiePrefix = "__Host-n."
	}
	if route.Isolate {
		if merged := r.Header.Get("Cookie"); merged != "" {
			// A gated isolated route must keep the preview-gate cookies on
			// the request so the static config's forward_auth @is_gated can
			// read them; the config strips them before the tenant fleet. A
			// non-gated isolated route keeps dropping them.
			keepPreview := mode.Gate()
			if iso := isolateRequestCookiesWithReserved(merged, cookiePrefix, authz.reservedSet(), keepPreview); iso != "" {
				r.Header.Set("Cookie", iso)
			} else {
				r.Header.Del("Cookie")
			}
		}
	}
	// An admitted look GET asks the fleet for an identity body so the
	// recorder can be injected below, and never lets a conditional
	// request short-circuit to a cached page without it: the client's
	// encoding preference is replaced by identity and its validators
	// are dropped (Outer's look request shaping). Upgrades skip the
	// recorder entirely and keep their headers untouched.
	recorder := lookAdmitted && r.Method == http.MethodGet && !isUpgradeRequest(r)
	if recorder {
		r.Header.Set("Accept-Encoding", "identity")
		r.Header.Del("If-None-Match")
		r.Header.Del("If-Modified-Since")
	}
	// Browser telemetry (post hook-allow by construction: this point is
	// past the hook) shapes the request like the recorder — identity
	// body, no conditionals — because the tag changes the body under
	// any client-held validator and an encoded body cannot be tagged
	// (Outer's telemetry request shaping). Eligibility itself excludes
	// look-admitted renders, upgrades and non-HTML navigations.
	telemetry := telemetryEligible(route, r, lookAdmitted)
	if telemetry {
		r.Header.Set("Accept-Encoding", "identity")
		r.Header.Del("If-None-Match")
		r.Header.Del("If-Modified-Since")
	}
	// Noindex is enforced after the upstream headers land, in the
	// response writer, so the app can never override it — on isolated
	// and non-isolated (custom-domain) routes alike. Hook-authorized app
	// responses are forced private/no-store so no shared cache can serve
	// one visitor's gated content to another.
	publishRouteVars(r, route, mode)
	chain := newEdgeResponseChain(w, r, route, cookiePrefix, authz, hookActive, recorder, telemetry)
	if isr := prepareISR(r, route, snap.tab, hookActive, lookAdmitted, recorder, isrCredentialBypass); isr != nil {
		if handled, err := handleISR(chain, next, r, isr); handled {
			return err
		}
	}
	err := serveAssetSkewed(chain.head, next, r, route, snap.tab)
	chain.finish()
	return err
}

// writeStatePage answers one project state page. It carries no app content,
// cookies or store access and always stays private/no-store.
func writeStatePage(w http.ResponseWriter, state string) {
	status, body := statePage(state)
	if state == StateHeld {
		w.Header().Set("Retry-After", "30")
	}
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	w.Header().Set("Cache-Control", "private, no-store")
	w.Header().Set("X-Robots-Tag", noindexValue)
	w.WriteHeader(status)
	_, _ = w.Write([]byte(body))
}

// serveReport carries one operator report GET/POST to the authority. It
// refuses a malformed method or oversized body locally, never proxies,
// never wakes, never spends an app budget and never accepts a cookie or
// redirect from the answer.
func serveReport(w http.ResponseWriter, r *http.Request, route Route, authz *authzRuntime) {
	switch r.Method {
	case http.MethodGet, http.MethodPost:
	default:
		w.Header().Set("Allow", "GET, POST")
		w.Header().Set("Cache-Control", "no-store")
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	stripLookCredential(r)
	var form []byte
	if r.Method == http.MethodPost {
		body, err := io.ReadAll(io.LimitReader(r.Body, maxReportForm+1))
		if err != nil {
			failAuthzClosed(w)
			return
		}
		if len(body) > maxReportForm {
			w.Header().Set("Cache-Control", "no-store")
			http.Error(w, "request too large", http.StatusRequestEntityTooLarge)
			return
		}
		form = body
	}
	out, err := authz.report(r.Context(), r, route, form)
	if err != nil {
		failAuthzClosed(w)
		return
	}
	writeReportOutcome(w, out)
}

// voidUploadPrefix is the Void CLI's deploy-upload path on the API host.
// PUT requests under it spend the route's upload client budget instead of
// its ordinary API client budget.
const voidUploadPrefix = "/void-upload/"

// clientLimitFor picks the per-client budget a request spends: the upload
// zone for a PUT deploy asset upload on an API route that carries one, else
// the route's ordinary client zone. Every other API path, method and route
// keeps ClientRPM/ClientZone unchanged.
func clientLimitFor(route Route, r *http.Request) RateLimit {
	if route.Kind == KindAPI && route.UploadRPM > 0 && r.Method == http.MethodPut && strings.HasPrefix(r.URL.Path, voidUploadPrefix) {
		return RateLimit{Zone: route.UploadZone, RPM: route.UploadRPM}
	}
	return RateLimit{Zone: route.ClientZone, RPM: route.ClientRPM}
}

// admitLimits applies the per-client and per-app minute budgets and the
// monthly cap, spending nothing on refusal. It is shared by the ordinary
// app path and the hook-owned challenge dispatch, so a challenge cannot
// skip the edge's budgets.
func (s *sharedState) admitLimits(w http.ResponseWriter, r *http.Request, route Route, snap *edgeSnapshot) bool {
	var client, app RateLimit
	client = clientLimitFor(route, r)
	if client.RPM > 0 {
		clientIP, _ := caddyhttp.GetVar(r.Context(), caddyhttp.ClientIPVarKey).(string)
		client.Key = ClientKey(clientIP)
	}
	if route.AppRPM > 0 {
		app = RateLimit{Zone: route.AppZone, RPM: route.AppRPM, Key: "all"}
	}
	if d := snap.lim.AllowRequest(client, app); !d.Allowed {
		w.Header().Set("Retry-After", fmt.Sprintf("%d", int(d.RetryAfter/time.Second)))
		http.Error(w, "rate limited", http.StatusTooManyRequests)
		return false
	}
	if !monthlyAllowed(route, s.ctr) {
		w.Header().Set("Retry-After", "60")
		http.Error(w, "rate limited", http.StatusTooManyRequests)
		return false
	}
	s.ctr.Record(route.AppZone)
	return true
}

// mergeCookieHeaders joins every Cookie request header into the single
// header the rest of the edge (and Go) reads, preserving order. HTTP allows
// repeated Cookie fields; collapsing them is the only way to strip a name
// from all of them.
func mergeCookieHeaders(r *http.Request) {
	values := r.Header.Values("Cookie")
	if len(values) <= 1 {
		return
	}
	r.Header.Set("Cookie", strings.Join(values, "; "))
}

// EdgeHold is the fleet readiness hold. It runs after the wake/gate hops
// (so those answer first) and immediately before reverse_proxy. Asleep
// routes are never held: the wake hop already waited for the fleet.
type EdgeHold struct{}

// CaddyModule returns the Caddy module information.
func (*EdgeHold) CaddyModule() caddy.ModuleInfo {
	return caddy.ModuleInfo{
		ID:  "http.handlers.edge_hold",
		New: func() caddy.Module { return new(EdgeHold) },
	}
}

// Provision joins the shared state.
func (EdgeHold) Provision(ctx caddy.Context) error {
	shared.retain(ctx.Logger())
	return nil
}

// Cleanup releases the shared state.
func (EdgeHold) Cleanup() error {
	shared.release()
	return nil
}

// UnmarshalCaddyfile accepts a bare `edge_hold` directive.
func (EdgeHold) UnmarshalCaddyfile(d *caddyfile.Dispenser) error {
	d.Next()
	if d.NextArg() {
		return d.ArgErr()
	}
	return nil
}

// ServeHTTP implements caddyhttp.MiddlewareHandler.
//
//	stateDiagram-v2
//	    [*] --> Skipped: VarHold != 1 (not a held route, or EdgeRoutes did not run)
//	    [*] --> Passing: health is Up or Untracked (fail open)
//	    Skipped --> [*]: proxy
//	    Passing --> [*]: proxy
//	    [*] --> Holding: health is Down
//	    Holding --> Ready: Wait reports Ready
//	    Holding --> Abandoned: Wait reports Abandoned (route changed)
//	    Holding --> TimedOut: Wait reports TimedOut
//	    Ready --> [*]: proxy
//	    Abandoned --> [*]: proxy
//	    TimedOut --> [*]: 503, handle_errors renders the starting page
func (EdgeHold) ServeHTTP(w http.ResponseWriter, r *http.Request, next caddyhttp.Handler) error {
	// The hold decision is made once, in EdgeRoutes, and published as
	// VarHold: EdgeHold never re-derives it from the kind or the wake var.
	if hold, _ := caddyhttp.GetVar(r.Context(), VarHold).(string); hold != "1" {
		return next.ServeHTTP(w, r)
	}
	upstream, _ := caddyhttp.GetVar(r.Context(), VarUpstream).(string)
	shared.mu.Lock()
	prober, recheck, cap := shared.st.prober, shared.holdRecheck, shared.holdCap
	shared.mu.Unlock()
	if prober == nil || prober.Health(upstream) != HealthDown {
		return next.ServeHTTP(w, r)
	}
	// Held before any byte is sent (POSTs are never sent early). On
	// recovery the request proxies; on timeout return a 503 error so
	// the static handle_errors renders the starting page — proxying
	// anyway would stack the hold cap on top of lb_try_duration.
	if prober.Wait(upstream, recheck, cap) == WaitTimedOut {
		return caddyhttp.Error(http.StatusServiceUnavailable, fmt.Errorf("edge: upstream %s not ready", upstream))
	}
	return next.ServeHTTP(w, r)
}

// EdgeAdmin exposes the privileged table-push endpoint on the
// loopback-only admin API. Caddy only discovers admin routes on modules in
// the admin.api.* namespace, so this is a separate module ID operating on
// the shared state. A tenant that could reach it could hijack other apps'
// hosts; reachability is closed by the nft egress policy (hostile suite
// covers it).
type EdgeAdmin struct{}

// CaddyModule returns the Caddy module information.
func (*EdgeAdmin) CaddyModule() caddy.ModuleInfo {
	return caddy.ModuleInfo{
		ID:  "admin.api.edge_routes",
		New: func() caddy.Module { return new(EdgeAdmin) },
	}
}

// Routes registers the table-push endpoint.
func (*EdgeAdmin) Routes() []caddy.AdminRoute {
	return []caddy.AdminRoute{
		{
			Pattern: "/edge/routes",
			Handler: caddy.AdminHandlerFunc(handleAdmin),
		},
		{
			Pattern: "/edge/counts",
			Handler: caddy.AdminHandlerFunc(handleCounts),
		},
		{
			Pattern: "/edge/isr/purge",
			Handler: caddy.AdminHandlerFunc(handleISRPurge),
		},
	}
}

// countsPayload is what GET /edge/counts serves: exact per-minute buckets
// per app zone plus the served month totals the runner persists for the
// usage feed and the monthly-cap baseline. The month totals are effective
// (the install-time baseline plus this edge's counts since), so persisting
// and re-pushing them continues the budget instead of double-counting it.
// Minutes are unix floors; months are `YYYY-MM` windows as the table
// carries them. Consumed lists one-time look-token hashes the edge already
// admitted, so the runner marks them used.
type countsPayload struct {
	Minutes  map[string]map[int64]uint64  `json:"minutes"`
	Months   map[string]map[string]uint64 `json:"months"`
	Consumed []string                     `json:"consumed,omitempty"`
}

// handleCounts serves the runner's pull of the edge's counters. Loopback
// admin only, like the routes endpoint.
func handleCounts(w http.ResponseWriter, r *http.Request) error {
	if r.Method != http.MethodGet {
		return caddy.APIError{
			HTTPStatus: http.StatusMethodNotAllowed,
			Err:        fmt.Errorf("edge: method %s not allowed", r.Method),
		}
	}
	out := countsPayload{
		Minutes: map[string]map[int64]uint64{},
		Months:  map[string]map[string]uint64{},
	}
	shared.mu.Lock()
	ctr := shared.ctr
	shared.mu.Unlock()
	if ctr != nil {
		out.Minutes, out.Months = ctr.Snapshot()
	}
	out.Consumed = shared.consumedSnapshot()
	return writeJSON(w, out)
}

// handleAdmin serves GET/POST on the shared state.
func handleAdmin(w http.ResponseWriter, r *http.Request) error {
	switch r.Method {
	case http.MethodGet:
		t := shared.table()
		var gen uint64
		var n int
		if t != nil {
			gen = t.Generation
			n = len(t.Exact) + len(t.Wildcards)
		}
		return writeJSON(w, map[string]any{"generation": gen, "routes": n})
	case http.MethodPost:
		var t Table
		if err := json.NewDecoder(r.Body).Decode(&t); err != nil {
			return caddy.APIError{
				HTTPStatus: http.StatusBadRequest,
				Err:        fmt.Errorf("edge: bad route table: %w", err),
			}
		}
		// The generation ordering, the store, prober.Track and lim.Sweep
		// are one locked step in install, so overlapping pushes (or a push
		// racing the Provision load) cannot interleave them.
		log := shared.logger()
		outcome, err := shared.install(&t)
		switch outcome {
		case InstallInvalid:
			return caddy.APIError{HTTPStatus: http.StatusBadRequest, Err: err}
		case InstallStale:
			return caddy.APIError{HTTPStatus: http.StatusConflict, Err: err}
		case InstallIdentical:
			// Identical re-pushes (a lifecycle event racing the tick, or a
			// runner that does not yet know this generation landed) stay quiet;
			// only a new generation logs at info, so the lane can assert
			// pushes happened and operators can see real changes.
			if log != nil {
				log.Debug("edge_routes: table re-push (unchanged)",
					zap.Uint64("generation", t.Generation))
			}
		case InstallApplied:
			if log != nil {
				log.Info("edge_routes: table pushed",
					zap.Uint64("generation", t.Generation),
					zap.Int("exact", len(t.Exact)),
					zap.Int("wildcards", len(t.Wildcards)))
			}
		}
		return writeJSON(w, map[string]any{
			"generation": t.Generation,
			"routes":     len(t.Exact) + len(t.Wildcards),
		})
	default:
		return caddy.APIError{
			HTTPStatus: http.StatusMethodNotAllowed,
			Err:        fmt.Errorf("edge: method %s not allowed", r.Method),
		}
	}
}

// writeJSON answers one admin request.
func writeJSON(w http.ResponseWriter, v any) error {
	w.Header().Set("Content-Type", "application/json")
	return json.NewEncoder(w).Encode(v)
}

var (
	_ caddy.Provisioner           = (*EdgeRoutes)(nil)
	_ caddy.CleanerUpper          = (*EdgeRoutes)(nil)
	_ caddy.Validator             = (*EdgeRoutes)(nil)
	_ caddy.Provisioner           = (*EdgeHold)(nil)
	_ caddy.CleanerUpper          = (*EdgeHold)(nil)
	_ caddyhttp.MiddlewareHandler = (*EdgeRoutes)(nil)
	_ caddyhttp.MiddlewareHandler = (*EdgeHold)(nil)
	_ caddy.AdminRouter           = (*EdgeAdmin)(nil)
)
