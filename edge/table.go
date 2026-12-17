// Route table schema and lookup for the noite edge module.
//
// The runner is the sole writer: it builds this table from its DB rows,
// writes it atomically to the file the module loads, and pushes the same
// bytes to the module's admin endpoint. Requests see either the old or the
// new table, never a mix.
package edge

import (
	"fmt"
	"strings"
)

// Route kinds. Every kind except "deny" proxies to Upstream; per-request
// behavior differences (wake/gate hops, trace, frame headers, rewrites,
// the starting page) are stock Caddy directives in the static config,
// branched on the kind the module publishes as {http.vars.edge_route}.
const (
	KindAPI      = "api"
	KindGit      = "git"
	KindTenant   = "tenant"
	KindCustom   = "custom"
	KindEnv      = "env"
	KindEnvPark  = "env-parked"
	KindFallback = "fallback"
	KindDeny     = "deny"
	// KindReport is a non-serving identity for a host the runner knows
	// (tenant or verified custom) but has no fleet route for. It claims
	// only the operator report path; every other request resolves through
	// the wildcard fallback exactly as if the host had no exact route.
	KindReport = "report"
)

// Shape is the closed set of routing behaviors a wire kind has.
//
// The static Caddyfile still branches on the kind string, which the module
// publishes as {http.vars.edge_route}; Shape is what the Go handlers branch
// on instead of re-inferring behavior from that string.
type Shape uint8

const (
	// ShapeDeny answers 404 to every request before any hop or limit.
	ShapeDeny Shape = iota
	// ShapeProxy is the API and git smart-HTTP: a plain
	// local reverse proxy with no readiness hold.
	ShapeProxy
	// ShapeFleet is a tenant app or custom domain: a fleet upstream that
	// may be restarting while the route exists.
	ShapeFleet
	// ShapeEnv is a live environment: a fleet upstream that can also be
	// gated (forward_auth /v1/edge/env-gate) and woken.
	ShapeEnv
	// ShapeParked is a live environment with no fleet port yet: the
	// runner's fallback page serves its host.
	ShapeParked
	// ShapeFallback is the per-app and per-base wildcard fallback page.
	ShapeFallback
	// ShapeReport is a non-serving identity that carries only a project id
	// for the operator report path. It never proxies, wakes or gates.
	ShapeReport
)

// shapeOf maps a wire kind to its shape; ok is false for a kind this build
// does not know (a newer runner, or a hand-written table).
func shapeOf(kind string) (Shape, bool) {
	switch kind {
	case KindAPI, KindGit:
		return ShapeProxy, true
	case KindTenant, KindCustom:
		return ShapeFleet, true
	case KindEnv:
		return ShapeEnv, true
	case KindEnvPark:
		return ShapeParked, true
	case KindFallback:
		return ShapeFallback, true
	case KindDeny:
		return ShapeDeny, true
	case KindReport:
		return ShapeReport, true
	}
	return ShapeDeny, false
}

// Mode is a route's behavior, derived once from its wire fields by
// Route.mode. It is the single answer to "does this route deny, hold, wake
// or gate?", so no handler re-infers behavior from the kind string.
//
//	stateDiagram-v2
//	    [*] --> Deny: kind=deny
//	    [*] --> Proxy: kind=api|git
//	    [*] --> Fleet: kind=tenant|custom
//	    [*] --> Env: kind=env
//	    [*] --> Parked: kind=env-parked
//	    [*] --> Fallback: kind=fallback
//
// Only a Fleet or an awake Env holds; Asleep wakes; Gated gates. Validate
// refuses every wire combination those rules cannot express.
type Mode struct {
	shape  Shape
	kind   string
	asleep bool
	gated  bool
}

// mode derives the route's behavior. An unknown kind never reaches here: a
// table is validated before it is installed. It maps to Deny anyway, so the
// impossible case fails closed instead of proxying.
func (r Route) mode() Mode {
	m := Mode{kind: r.Kind, asleep: r.Asleep, gated: r.Gated}
	if shape, ok := shapeOf(r.Kind); ok {
		m.shape = shape
	}
	return m
}

// Kind is the wire kind the static config branches on.
func (m Mode) Kind() string { return m.kind }

// Deny reports whether the route answers 404 before any hop or limit.
func (m Mode) Deny() bool { return m.shape == ShapeDeny }

// Hold reports whether the request must wait for its upstream's readiness
// probe. Only an awake fleet or environment is held: the wake hop and the
// env gate wait for the fleet themselves, and the other shapes have no
// fleet to wait for.
func (m Mode) Hold() bool {
	return (m.shape == ShapeFleet || m.shape == ShapeEnv) && !m.asleep
}

// Wake reports whether the static config must run the wake hop.
func (m Mode) Wake() bool { return m.asleep }

// ReportOnly reports whether this route exists only to carry a project
// identity for the operator report path. Ordinary requests resolve through
// the wildcard fallback instead.
func (m Mode) ReportOnly() bool { return m.shape == ShapeReport }

// Reports reports whether the operator report path can reach the product
// authority on this route: tenant and verified custom hosts (including the
// non-serving report identity). Previews and platform routes never report.
func (m Mode) Reports() bool { return m.shape == ShapeFleet || m.shape == ShapeReport }

// Gate reports whether the static config must run the env gate.
func (m Mode) Gate() bool { return m.gated }

// Route is one host's edge behavior, fully resolved by the runner.
type Route struct {
	Kind string `json:"kind"`
	// ProjectID is the validated route's Noite project id. The external
	// authorization hook receives this, never a client-supplied id.
	ProjectID string `json:"project_id,omitempty"`
	// Upstream is "127.0.0.1:port". Empty for KindDeny.
	Upstream string `json:"upstream,omitempty"`
	// Rewrite is a URI rewrite applied by the static config before
	// proxying ("/v1/edge/fallback", "/v1/git{uri}").
	Rewrite string `json:"rewrite,omitempty"`
	// Per-client zone (0 = off). Budget: limitFor in limit.go (rounds the
	// rate down per 10 s window, widening it below 6/min), IPv6 /64 collapse.
	ClientRPM  uint32 `json:"client_rpm,omitempty"`
	ClientZone string `json:"client_zone,omitempty"`
	// Upload per-client zone (0 = off): on an API route, PUT requests
	// under /void-upload/ spend this budget instead of ClientRPM so a
	// deploy's asset burst never exhausts the API's own budget. Built with
	// the same window rounding and IPv6 /64 collapse as ClientRPM. Only
	// KindAPI may set it.
	UploadRPM  uint32 `json:"upload_rpm,omitempty"`
	UploadZone string `json:"upload_zone,omitempty"`
	// Shared per-app zone (0 = off).
	AppRPM  uint32 `json:"app_rpm,omitempty"`
	AppZone string `json:"app_zone,omitempty"`
	// Asleep/Gated publish {http.vars.edge_wake}/{http.vars.edge_gate}
	// for the static forward_auth hops.
	Asleep bool `json:"asleep,omitempty"`
	Gated  bool `json:"gated,omitempty"`
	// State is the project's edge state (stack spec §4.5): "" or "active"
	// serves normally, "sleeping" wakes on request (the runner also sets
	// Asleep), and "held"/"suspended"/"expired" answer instance-branded
	// pages from the edge, never reaching the fleet.
	State string `json:"state,omitempty"`
	// NoIndex marks the route unindexable: X-Robots-Tag on every response
	NoIndex bool `json:"noindex,omitempty"`
	// MonthlyCap bounds admitted requests per MonthWindow (0 = off).
	// MonthUsed is the runner-reported baseline the edge's own counts add
	// to; enforcement lags the limits write by at most one table push.
	MonthlyCap  uint64 `json:"monthly_cap,omitempty"`
	MonthUsed   uint64 `json:"month_used,omitempty"`
	MonthWindow string `json:"month_window,omitempty"`
	// Isolate enables cookie isolation on this shared-domain route. The
	// runner never sets it on custom-domain routes.
	Isolate bool `json:"isolate,omitempty"`
	// LookTokens are one-time access tokens (stack spec §4.5) the edge
	// consumes on appShape routes in active, sleeping or held state
	// (never suspended/expired): the bearer presents the raw token as
	// the `X-Noite-Look` header (preferred) or as `?noite_look=`, the
	// edge hashes it and admits the one request whose hash matches an
	// unexpired, unconsumed entry — past the held page, or on an
	// active/sleeping app where admission signs the hook payload and
	// arms the recorder. The table carries hashes, never raw tokens.
	LookTokens []LookToken `json:"look_tokens,omitempty"`
	// BrowserTelemetry arms the browser-error telemetry tag injection and
	// the /_outer/b beacon hand-back on this route. The runner sets it
	// from the project's browser-telemetry switch (absent row = ON), so a
	// route from an older runner without the field reads as opted out.
	// Only fleet (tenant/custom) and live env shapes may carry it.
	BrowserTelemetry bool `json:"browser_telemetry,omitempty"`
	// EnvironmentID is the preview environment this env route serves,
	// stamped onto the beacon hand-back so previews record into their own
	// scope. Env shape only; absent on older tables.
	EnvironmentID string `json:"environment_id,omitempty"`
	// VoidAccess runs the Void access gate (forward_auth
	// /v1/edge/void-access) before the Worker on this host. Tenant, custom
	// and preview (env) routes of Void or protected projects carry it; the
	// runner decides per request whether protection is on, so toggling
	// needs no redeploy.
	VoidAccess bool `json:"void_access,omitempty"`
	// Protected mirrors the project's live protection switch (pushed on
	// change). The edge ISR cache never reads or fills entries on a
	// protected route, so a cached page can never bypass the access gate.
	Protected bool `json:"protected,omitempty"`
	// ISR is the serving deployment's Void ISR policy (nil when the
	// deployment declares none). Keys are scoped by its deployment id.
	ISR *ISRPolicy `json:"isr,omitempty"`
	// Public marks a public preview environment route: private preview
	// routes send private cache headers on hashed-asset fallbacks. Only
	// env shapes may set it; absent (an older table) is private.
	Public bool `json:"public,omitempty"`
}

// LookToken is one one-time admission hash: the SHA-256 hex of the raw
// token the runner minted, expiring at Expires (unix seconds).
type LookToken struct {
	Hash    string `json:"hash"`
	Expires int64  `json:"expires"`
}

// Wildcard matches every host under Suffix (which includes the leading
// dot, e.g. ".myapp.noite.localhost"). Longest suffix wins.
type Wildcard struct {
	Suffix string `json:"suffix"`
	Route  Route  `json:"route"`
}

// Table is the whole pushed route table.
type Table struct {
	Generation uint64           `json:"generation"`
	Exact      map[string]Route `json:"exact"`
	Wildcards  []Wildcard       `json:"wildcards"`
	// StatePrefix is the reserved path prefix the edge answers itself
	// (never reaching an app). CookiePrefix mints isolation cookies.
	StatePrefix  string `json:"state_prefix,omitempty"`
	CookiePrefix string `json:"cookie_prefix,omitempty"`
	// Authz arms the external loopback authorization hook; absent leaves
	// native routing unchanged.
	Authz *Authz `json:"authz,omitempty"`
	// ApiUpstream is the runner's loopback API upstream the beacon
	// hand-back targets (POST /v1/edge/beacon). Boot-constant like every
	// route upstream; absent leaves beacon hand-back unavailable.
	ApiUpstream string `json:"api_upstream,omitempty"`
	// RunnerUpstream is the runner's loopback API base (127.0.0.1:<port>)
	// used by the ISR background refresh (/v1/edge/wake, /v1/edge/void-access)
	// and the hashed-asset fallback retry (GET /v1/edge/asset-fallback).
	// Boot-constant; absent leaves those runner calls unavailable.
	RunnerUpstream string `json:"runner_upstream,omitempty"`
	// EdgeInternalSecret is the boot-random shared secret the edge sends
	// on internal runner control calls (/v1/edge/asset-fallback,
	// /v1/edge/beacon, /v1/edge/wake, /v1/edge/void-access). Boot-constant;
	// absent leaves internal calls with an empty secret, which the runner
	// refuses.
	EdgeInternalSecret string `json:"edge_internal_secret,omitempty"`
	// auth is the compiled hook, built by Validate so requests never parse
	// config or construct a client.
	auth *authzRuntime
}

// validUpstream admits only loopback upstreams: the runner's upstreams
// are compile-time constants (api/git/fleets on 127.0.0.1).
func validUpstream(upstream string) bool {
	host, port, err := splitHostPort(upstream)
	if err != nil || host != "127.0.0.1" || port == "" {
		return false
	}
	for _, c := range port {
		if c < '0' || c > '9' {
			return false
		}
	}
	n := 0
	for _, c := range port {
		n = n*10 + int(c-'0')
		if n > 65535 {
			return false
		}
	}
	return n > 0
}

// rewritesKind reports the kinds the static config rewrites: git's smart
// HTTP path and the runner's fallback page.
func rewritesKind(kind string) bool {
	switch kind {
	case KindGit, KindEnvPark, KindFallback:
		return true
	}
	return false
}

// Validate rejects a malformed table so the old one keeps serving.
func (t *Table) Validate() error {
	if err := t.compileAuthz(); err != nil {
		return err
	}
	if t.ApiUpstream != "" && !validUpstream(t.ApiUpstream) {
		return fmt.Errorf("edge: api_upstream %q must be 127.0.0.1:<port>", t.ApiUpstream)
	}
	if t.RunnerUpstream != "" && !validUpstream(t.RunnerUpstream) {
		return fmt.Errorf("edge: runner_upstream %q must be 127.0.0.1:<port>", t.RunnerUpstream)
	}
	if strings.ContainsAny(t.EdgeInternalSecret, "\r\n") {
		return fmt.Errorf("edge: edge_internal_secret must not contain newlines")
	}
	for host, r := range t.Exact {
		if strings.TrimSpace(host) == "" {
			return fmt.Errorf("edge: exact route with empty host")
		}
		if host != strings.ToLower(host) {
			return fmt.Errorf("edge: host %q must be lowercase", host)
		}
		if err := r.validate(); err != nil {
			return fmt.Errorf("edge: host %q: %w", host, err)
		}
		if r.mode().ReportOnly() && (t.auth == nil || t.auth.reportPath == "") {
			return fmt.Errorf("edge: host %q: report route needs an armed report path", host)
		}
		if t.auth != nil && r.mode().appShape() && r.ProjectID == "" {
			return fmt.Errorf("edge: host %q: app route needs a project_id while authz is armed", host)
		}
	}
	for i, w := range t.Wildcards {
		if !strings.HasPrefix(w.Suffix, ".") || len(w.Suffix) < 2 {
			return fmt.Errorf("edge: wildcard %d has bad suffix %q", i, w.Suffix)
		}
		if w.Suffix != strings.ToLower(w.Suffix) {
			return fmt.Errorf("edge: wildcard %q must be lowercase", w.Suffix)
		}
		if err := w.Route.validate(); err != nil {
			return fmt.Errorf("edge: wildcard %q: %w", w.Suffix, err)
		}
		if w.Route.mode().ReportOnly() {
			return fmt.Errorf("edge: wildcard %q: report route must be exact", w.Suffix)
		}
		if t.auth != nil && w.Route.mode().appShape() && w.Route.ProjectID == "" {
			return fmt.Errorf("edge: wildcard %q: app route needs a project_id while authz is armed", w.Suffix)
		}
	}
	return nil
}

// validate is the one place a wire Route is refused. Every check answers
// the same question Route.mode does later: which behavior can this
// combination express? A field no shape can act on is a runner bug, and
// silently ignoring it would leave the route doing something other than
// what its table says.
func (r Route) validate() error {
	shape, ok := shapeOf(r.Kind)
	if !ok {
		return fmt.Errorf("unknown kind %q", r.Kind)
	}
	if shape == ShapeDeny {
		if r.Upstream != "" || r.Rewrite != "" {
			return fmt.Errorf("deny route must not set upstream or rewrite")
		}
		if r.Asleep || r.Gated {
			return fmt.Errorf("deny route must not sleep or gate")
		}
		if r.ClientRPM > 0 || r.AppRPM > 0 || r.UploadRPM > 0 || r.UploadZone != "" {
			return fmt.Errorf("deny route must not set rate limits")
		}
		if len(r.LookTokens) > 0 {
			return fmt.Errorf("deny route must not set look tokens")
		}
		if r.State != "" || r.NoIndex || r.MonthlyCap > 0 || r.MonthUsed > 0 || r.MonthWindow != "" || r.Isolate || r.ProjectID != "" || r.BrowserTelemetry || r.EnvironmentID != "" || r.VoidAccess || r.Protected || r.ISR != nil || r.Public {
			return fmt.Errorf("deny route must not set state, indexing, caps, isolation, telemetry, void access, protection, isr, public or a project id")
		}
		return nil
	}
	if shape == ShapeReport {
		// A report-only identity carries exactly one thing: the project id
		// the report path signs for. Anything that could serve, wake, gate,
		// rewrite, budget or index belongs on a real route.
		if r.Upstream != "" || r.Rewrite != "" {
			return fmt.Errorf("report route must not set upstream or rewrite")
		}
		if r.Asleep || r.Gated {
			return fmt.Errorf("report route must not sleep or gate")
		}
		if r.ClientRPM > 0 || r.ClientZone != "" || r.AppRPM > 0 || r.AppZone != "" || r.UploadRPM > 0 || r.UploadZone != "" {
			return fmt.Errorf("report route must not set rate limits")
		}
		if r.State != "" || r.NoIndex || r.MonthlyCap > 0 || r.MonthUsed > 0 || r.MonthWindow != "" || r.Isolate || r.BrowserTelemetry || r.EnvironmentID != "" || r.VoidAccess || r.Protected || r.ISR != nil || r.Public {
			return fmt.Errorf("report route must not set state, indexing, caps, isolation, telemetry, void access, protection, isr or public")
		}
		if len(r.LookTokens) > 0 {
			return fmt.Errorf("report route must not set look tokens")
		}
		if r.ProjectID == "" {
			return fmt.Errorf("report route needs a project id")
		}
		return nil
	}
	if !validUpstream(r.Upstream) {
		return fmt.Errorf("upstream %q must be 127.0.0.1:<port>", r.Upstream)
	}
	if r.ClientRPM > maxRPM || r.AppRPM > maxRPM || r.UploadRPM > maxRPM {
		return fmt.Errorf("rpm out of range")
	}
	if r.ClientRPM > 0 && r.ClientZone == "" {
		return fmt.Errorf("client_rpm without client_zone")
	}
	if r.AppRPM > 0 && r.AppZone == "" {
		return fmt.Errorf("app_rpm without app_zone")
	}
	if (r.UploadRPM > 0 || r.UploadZone != "") && r.Kind != KindAPI {
		return fmt.Errorf("kind %q must not set upload limits", r.Kind)
	}
	if r.UploadRPM > 0 && r.UploadZone == "" {
		return fmt.Errorf("upload_rpm without upload_zone")
	}
	if r.Asleep && !(shape == ShapeFleet || shape == ShapeEnv || shape == ShapeParked) {
		return fmt.Errorf("kind %q must not be asleep", r.Kind)
	}
	if r.Gated && !(shape == ShapeEnv || shape == ShapeParked) {
		return fmt.Errorf("kind %q must not be gated", r.Kind)
	}
	// Browser telemetry belongs to a serving app page: fleet and live env
	// routes only. Parked envs answer the runner fallback page and have
	// nothing to tag or attribute, so they refuse it like the proxy and
	// fallback shapes.
	if r.BrowserTelemetry && !(shape == ShapeFleet || shape == ShapeEnv) {
		return fmt.Errorf("kind %q must not set browser_telemetry", r.Kind)
	}
	if r.EnvironmentID != "" && shape != ShapeEnv {
		return fmt.Errorf("kind %q must not set environment_id", r.Kind)
	}
	if r.VoidAccess && !(shape == ShapeFleet || shape == ShapeEnv || shape == ShapeParked) {
		return fmt.Errorf("kind %q must not set void_access", r.Kind)
	}
	if r.Public && !(shape == ShapeEnv || shape == ShapeParked) {
		return fmt.Errorf("kind %q must not set public", r.Kind)
	}
	if r.VoidAccess && r.ProjectID == "" {
		return fmt.Errorf("void_access needs a project_id")
	}
	if r.Protected && !(shape == ShapeFleet || shape == ShapeEnv) {
		return fmt.Errorf("kind %q must not set protected", r.Kind)
	}
	if r.ISR != nil {
		if !(shape == ShapeFleet || shape == ShapeEnv) {
			return fmt.Errorf("kind %q must not set isr", r.Kind)
		}
		if r.ProjectID == "" {
			return fmt.Errorf("isr needs a project_id")
		}
		if err := r.ISR.validate("route"); err != nil {
			return err
		}
	}
	if strings.ContainsAny(r.EnvironmentID, " \t\r\n") {
		return fmt.Errorf("environment_id must not contain whitespace")
	}
	if r.Rewrite != "" && !rewritesKind(r.Kind) {
		return fmt.Errorf("kind %q must not set rewrite", r.Kind)
	}
	if r.State != "" && !validState(r.State) {
		return fmt.Errorf("unknown state %q", r.State)
	}
	if r.MonthlyCap > 0 && (r.AppZone == "" || r.MonthWindow == "") {
		return fmt.Errorf("monthly_cap needs app_zone and month_window")
	}
	if len(r.LookTokens) > maxLookTokens {
		return fmt.Errorf("too many look_tokens (%d > %d)", len(r.LookTokens), maxLookTokens)
	}
	for i, tok := range r.LookTokens {
		if len(tok.Hash) != shaHexLen || !isHex(tok.Hash) {
			return fmt.Errorf("look_tokens[%d] hash must be sha256 hex", i)
		}
		if tok.Expires <= 0 {
			return fmt.Errorf("look_tokens[%d] needs an expiry", i)
		}
	}
	return nil
}

// normalizeHost strips any port, lowercases, and trims a trailing dot,
// mirroring how the runner builds table keys.
func normalizeHost(host string) string {
	if h, _, err := splitHostPort(host); err == nil {
		host = h
	}
	host = strings.ToLower(host)
	return strings.TrimSuffix(host, ".")
}

// splitHostPort splits host:port, rejecting a bare host the way the table keys assume.
func splitHostPort(hostport string) (string, string, error) {
	// Avoid net.SplitHostPort: it rejects bare hosts without a port,
	// which is the common case here.
	if i := strings.LastIndex(hostport, ":"); i >= 0 && !strings.Contains(hostport[i:], "]") {
		if strings.Count(hostport, ":") == 1 {
			return hostport[:i], hostport[i+1:], nil
		}
	}
	return hostport, "", fmt.Errorf("no port")
}

// Lookup returns the route for host: exact first, then longest suffix.
// Suffixes match exactly one label (like Caddy's `*.base`): the remainder
// must be a single non-empty label, so `a.b.base` never matches `.base`.
// Environment suffixes need no multi-label match: labels never
// contain dots (the runner's labeler folds everything else to `-`).
func (t *Table) Lookup(host string) (Route, bool) {
	if t == nil {
		return Route{}, false
	}
	host = normalizeHost(host)
	if r, ok := t.Exact[host]; ok {
		return r, true
	}
	return t.lookupWildcard(host)
}

// LookupWildcard resolves host through the wildcard rules only, ignoring
// exact routes. A report-only identity uses it to hand every ordinary
// request back the routing it had before the identity was added.
func (t *Table) LookupWildcard(host string) (Route, bool) {
	if t == nil {
		return Route{}, false
	}
	return t.lookupWildcard(normalizeHost(host))
}

// lookupWildcard matches an already-normalized host against the wildcard
// rules, so the public entries normalize exactly once.
func (t *Table) lookupWildcard(host string) (Route, bool) {
	var best Route
	bestLen := -1
	for _, w := range t.Wildcards {
		if len(w.Suffix) <= bestLen || !strings.HasSuffix(host, w.Suffix) {
			continue
		}
		rest := host[:len(host)-len(w.Suffix)]
		if rest == "" || strings.Contains(rest, ".") {
			continue
		}
		bestLen = len(w.Suffix)
		best = w.Route
	}
	if bestLen < 0 {
		return Route{}, false
	}
	return best, true
}
