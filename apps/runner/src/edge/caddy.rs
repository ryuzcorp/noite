//! Static edge config + per-request string sources for it.
//!
//! Caddy's config is static after boot: [`write_static_caddyfile`] renders
//! two catch-all sites (per scheme) once, and app lifecycle events push the
//! route table in `host/edge_table.rs` through Caddy's admin API instead of
//! reloading. The Go module (`apps/edge/`) publishes `{http.vars.edge_route}` /
//! `{http.vars.edge_upstream}`; this file's directives branch on them.

use std::path::Path;

use super::tunnel::{parse_edge_bind, PublicApiMode};
use crate::config::{is_localhost_domain, Config};
use crate::edge::env_gate;

/// W3C trace header for fleet requests, from the request UUID with the
/// dashes dropped (32 hex = a W3C trace id; the last 16 double as the span
/// id). Not Caddy's `tracing` directive: that one always runs an OTLP
/// exporter, and an always-off sampler would mark the trace unsampled, which
/// Cello's parent-based sampler honours by recording nothing.
/// `request_header` replaces any client-sent `traceparent`, so a client
/// cannot pick the id an error is filed under.
pub(crate) const TRACE_MAP: &[&str] = &[
    "map {http.request.uuid} {noite_trace} {noite_span} {",
    "\t~^([0-9a-f]{8})-([0-9a-f]{4})-([0-9a-f]{4})-([0-9a-f]{4})-([0-9a-f]{12})$ \"${1}${2}${3}${4}${5}\" \"${4}${5}\"",
    "}",
];
pub(crate) const TRACE_HEADER: &str = "traceparent \"00-{noite_trace}-{noite_span}-01\"";
pub(crate) const TRACE_LOG_APPEND: &str = "log_append traceID {noite_trace}";

/// Which reverse_proxy — if any — answered this request, as the upstream it
/// chose. Caddy fills `{http.reverse_proxy.upstream.hostport}` only once a
/// reverse_proxy handler picked an upstream, so every line carries the last
/// proxy that ran: the fleet's for a served request, the runner API's for a
/// refused `forward_auth` hop, nothing for a redirect/429/404 the edge
/// answered itself.
///
/// `header_up`/`request_header` markers are NOT usable for this: the access
/// log records the request headers as received, before any handler mutates
/// them (measured on 2.11.9), so a header the proxy adds never appears.
pub(crate) const UPSTREAM_LOG_APPEND: &str =
    "log_append noite_upstream {http.reverse_proxy.upstream.hostport}";

/// The fleet upstream the route table picked for this request. Compared with
/// [`UPSTREAM_LOG_APPEND`] it tells a fleet-served line from an edge answer:
/// only a served request has both equal (a gate refusal leaves the API
/// upstream, an edge 429 leaves none), and the parser also refuses the
/// runner's own API upstream — the `fallback`/`env-parked` route proxies
/// there with the table publishing that same address. The fleet's own 4xx
/// counts — the tenant answered it.
pub(crate) const EDGE_UPSTREAM_LOG_APPEND: &str =
    "log_append noite_edge_upstream {http.vars.edge_upstream}";

/// Set on every line `handle_errors` produced (the starting page and Caddy's
/// default 502). The failed upstream still shows up as the reverse_proxy
/// placeholder, so without this marker a fleet that is down would look
/// served and a broken app would never idle.
pub(crate) const EDGE_ERROR_LOG_APPEND: &str = "log_append noite_edge_error 1";

/// Answer when a fleet stays unready past `lb_try_duration` (503) or refuses
/// the connection while it restarts (502): a page that retries by itself,
/// and `Retry-After` for API clients, instead of Caddy's empty error.
/// Cello's own 503s (load shedding) are responses, not errors, and pass
/// through unchanged (this lives in `handle_errors`, never `handle_response`).
///
/// No status codes on the `handle_errors` block itself: `parseHandleErrors`
/// overwrites every inner route's matchers with the status expression when
/// codes are given, so a gated `handle` inside would silently match
/// everything. The status gate lives in the combined matcher instead.
pub(crate) const STARTING_HEADERS: &[&str] = &[
    "header Retry-After 5",
    "header Cache-Control no-store",
    "header Content-Type \"text/html; charset=utf-8\"",
];
pub(crate) const STARTING_RESPOND: &str = "respond `<!doctype html><meta http-equiv=\"refresh\" content=\"5\"><title>Starting</title><p>This app is starting. The page reloads by itself.</p>` 503";

/// Proxy options for a tenant fleet. Cello answers its public
/// `/.well-known/cello/health` 503 until its ready gate opens, and a request
/// routed before that reaches cells it cannot place yet. The module holds
/// such requests (same 20 s / 250 ms numbers); `lb_try_*` still retries a
/// transient dial failure. POSTs are safe: a held request is never sent.
pub(crate) const LB_TRY: &[&str] = &["lb_try_duration 20s", "lb_try_interval 250ms"];

/// Bounds for every proxied upstream. `dial_timeout` bounds a stalled
/// connect; the pool stays ON deliberately (measured: a new connection per
/// request costs ~590 ms where the pool costs ~11 ms). `flush_interval -1`
/// keeps event streams unbuffered.
pub(crate) const PROXY_TRANSPORT: &[&str] = &[
    "transport http {",
    "\tdial_timeout 5s",
    "\tresponse_header_timeout 30s",
    "}",
    "flush_interval -1",
];

/// The visitor address as the runner sees it. Caddy sets this on every
/// proxied request from its own `{client_ip}` — which already applied
/// `trusted_proxies`, `client_ip_headers` and `_strict` — and `header_up`
/// overwrites anything the client sent, so a Caddy-proxied value cannot
/// be forged. A direct-to-runner hit carries whatever the client sent,
/// so the runner trusts the header only from a loopback peer (Caddy
/// itself) and keys by the peer address otherwise; it never parses
/// `X-Forwarded-For` or `CF-Connecting-IP` itself.
pub(crate) const CLIENT_IP_HEADER_UP: &str = "header_up X-Noite-Client-Ip {client_ip}";

/// `Server: noite` on every response the edge sends, like Cloudflare's
/// `server: cloudflare`: it replaces Caddy's own `Server: Caddy` and any
/// `Server` header the upstream sent.
///
/// The `>` (deferred) form is load-bearing, not style: Caddy 2.11.9 sets
/// `Server: Caddy` when the request enters, then `reverse_proxy` deletes
/// that value and copies the upstream's headers over whatever a plain
/// `header` wrote before it — only an op applied at write time survives
/// the fleet hop. A deferred op is dropped when an error unwinds the
/// handler chain, so `handle_errors` carries its own copy (the starting
/// page and Caddy's default 502s); the :80 redirect site carries one too
/// (Caddy sorts `header` before `redir`, so it wraps the redirect write).
pub(crate) const SERVER_HEADER: &str = "header >Server noite";

/// `forward_auth` hop into the runner, for a named matcher. Caddy holds the
/// original request (body included) while the hop runs and proxies it
/// unchanged when the hop answers 200; any other status is copied back to
/// the visitor. The header timeout sits above the runner's own wake budget,
/// so Caddy never gives up first.
fn forward_auth_for(matcher: &str, uri: &str, cfg: &Config) -> Vec<String> {
    let mut lines = vec![
        format!("forward_auth {matcher} {} {{", cfg.caddy_api_upstream),
        format!("\turi {uri}"),
    ];
    lines.extend(forward_auth_tail(cfg));
    lines
}

/// The Void access hop: the runner decides public/protected per request and
/// answers 200 with the verified `Void-Access-*` headers to copy onto the
/// Worker request, or a complete redirect / 401 JSON / 403 page. Caddy's
/// forward_auth deletes every copied header on the original request first,
/// so a client copy can never survive into the Worker.
fn forward_auth_void_access(cfg: &Config) -> Vec<String> {
    let mut lines = vec![
        format!("forward_auth @void_access {} {{", cfg.caddy_api_upstream),
        "\turi /v1/edge/void-access".into(),
        "\theader_up X-Noite-Project {http.vars.edge_project}".into(),
        CLIENT_IP_HEADER_UP.to_string(),
        "\tcopy_headers Void-Access-Project Void-Access-Email Void-Access-Name Void-Access-Sub Void-Access-Audience".into(),
    ];
    lines.extend(forward_auth_tail(cfg));
    lines
}

fn forward_auth_tail(cfg: &Config) -> Vec<String> {
    vec![
        "\ttransport http {".into(),
        format!(
            "\t\tresponse_header_timeout {}s",
            cfg.wake_timeout_s.max(1) + 15
        ),
        "\t}".into(),
        "}".into(),
    ]
}

/// Removes the gate's own cookies from the request before it reaches the app.
/// Caddy can only address the whole `Cookie` field, so this is a chain of
/// `map`s over that header covering the three shapes each cookie can take —
/// first, middle, last — with the input itself as the `default`, which leaves
/// every other cookie (and an app with no cookies at all) exactly as it was.
/// Both the `__Host-` cookie (TLS hosts) and the legacy `__noite_preview`
/// (plain-http dev base, or a sibling's tossed domain cookie) are stripped, in
/// two passes so a request carrying both loses both. Runs *after*
/// `forward_auth` (the gate reads the cookie) and *before* the fleet.
pub(crate) const COOKIE_STRIP_MAP: &[&str] = &[
    "map {http.request.header.Cookie} {noite_preview_host_cookie} {",
    "\t~^__Host-noite_preview=[^;]*;?\\s*(.*)$ ${1}",
    "\t~^(.*)__Host-noite_preview=[^;]*;\\s*(.*)$ ${1}${2}",
    "\t~^(.*);\\s*__Host-noite_preview=[^;]*$ ${1}",
    "\tdefault {http.request.header.Cookie}",
    "}",
    "map {noite_preview_host_cookie} {noite_preview_cookie} {",
    "\t~^__noite_preview=[^;]*;?\\s*(.*)$ ${1}",
    "\t~^(.*)__noite_preview=[^;]*;\\s*(.*)$ ${1}${2}",
    "\t~^(.*);\\s*__noite_preview=[^;]*$ ${1}",
    "\tdefault {noite_preview_host_cookie}",
    "}",
    "map {noite_preview_cookie} {noite_access_cookie} {",
    "\t~^__Host-noite_access=[^;]*;?\\s*(.*)$ ${1}",
    "\t~^(.*)__Host-noite_access=[^;]*;\\s*(.*)$ ${1}${2}",
    "\t~^(.*);\\s*__Host-noite_access=[^;]*$ ${1}",
    "\tdefault {noite_preview_cookie}",
    "}",
    "map {noite_access_cookie} {noite_clean_cookie} {",
    "\t~^__Host-noite_access_state=[^;]*;?\\s*(.*)$ ${1}",
    "\t~^(.*)__Host-noite_access_state=[^;]*;\\s*(.*)$ ${1}${2}",
    "\t~^(.*);\\s*__Host-noite_access_state=[^;]*$ ${1}",
    "\tdefault {noite_access_cookie}",
    "}",
];
pub(crate) const COOKIE_STRIP_HEADER: &str =
    "request_header @is_gated Cookie {noite_preview_cookie}";
pub(crate) const VOID_COOKIE_STRIP_HEADER: &str =
    "request_header @void_access Cookie {noite_clean_cookie}";

/// Per-response headers for environment sites: the Code mode page is
/// cross-origin-isolated, so it can only frame a document that opted in.
/// The COEP is `credentialless` and only on frame loads.
pub(crate) const ENV_CORP: &[&str] = &[
    "header @env_corp {",
    "\tdefer",
    "\tCross-Origin-Resource-Policy same-site",
    "}",
];
pub(crate) const ENV_COEP: &[&str] = &[
    "header @env_framed {",
    "\tdefer",
    "\tCross-Origin-Embedder-Policy credentialless",
    "}",
];

/// Frame headers for a production tenant site, frame loads only: the Code
/// mode Preview panel frames production for the default branch, and its
/// cross-origin-isolated page refuses a frame without both headers.
/// Production keeps its own `Cross-Origin-Resource-Policy` everywhere else.
pub(crate) const PRODUCTION_FRAME: &[&str] = &[
    "header @tenant_framed {",
    "\tdefer",
    "\tCross-Origin-Resource-Policy same-site",
    "\tCross-Origin-Embedder-Policy credentialless",
    "}",
];

/// The Preview panel's frame reaches the app as a top-level page load; a
/// same-site frame is rewritten to `document` on the way upstream.
pub(crate) const PREVIEW_DEST: &str = "request_header @preview_rewrite Sec-Fetch-Dest document";

static CADDY_ADMIN_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
static CADDY_ADMIN_ERR: std::sync::OnceLock<std::sync::Mutex<String>> = std::sync::OnceLock::new();

/// Last edge admin-write result, for /ready.
pub fn admin_status() -> (bool, String) {
    let ok = CADDY_ADMIN_OK.load(std::sync::atomic::Ordering::Relaxed);
    let detail = CADDY_ADMIN_ERR
        .get()
        .map(|m| m.lock().map(|s| s.clone()).unwrap_or_default())
        .unwrap_or_default();
    (ok, detail)
}

pub(crate) fn admin_note(ok: bool, detail: String) {
    CADDY_ADMIN_OK.store(ok, std::sync::atomic::Ordering::Relaxed);
    if let Some(m) = CADDY_ADMIN_ERR.get() {
        if let Ok(mut g) = m.lock() {
            *g = detail;
        }
    } else {
        let _ = CADDY_ADMIN_ERR.set(std::sync::Mutex::new(detail));
    }
}

/// Matchers branching the static config on the module's vars. Each combines
/// a request shape (path/header, from today's constants) with the route kind.
fn matchers() -> Vec<String> {
    vec![
        "@deny {".into(),
        "\texpression {http.vars.edge_route} == 'deny'".into(),
        "}".into(),
        "@auth {".into(),
        // Exact env-auth hand-back only: the Void access callback/logout
        // (`/__noite/auth/callback`, `/__noite/auth/logout`) share the prefix
        // and must reach `@void_access` on a protected members-only preview.
        format!("\tpath {}", env_gate::AUTH_PATH),
        "\texpression {http.vars.edge_gate} == '1'".into(),
        "}".into(),
        "@preview_auth {".into(),
        format!("\tpath {}*", super::preview_auth::PREVIEW_HAND_BACK_PATH),
        "\texpression {http.vars.edge_gate} == '1'".into(),
        "}".into(),
        "@is_gated {".into(),
        "\texpression {http.vars.edge_gate} == '1'".into(),
        "}".into(),
        "@is_asleep {".into(),
        "\texpression {http.vars.edge_wake} == '1'".into(),
        "}".into(),
        "@fleetish {".into(),
        "\texpression {http.vars.edge_route} == 'tenant' || {http.vars.edge_route} == 'custom' || {http.vars.edge_route} == 'env'".into(),
        "}".into(),
        "@tenant_framed {".into(),
        "\theader Sec-Fetch-Dest iframe".into(),
        "\texpression {http.vars.edge_route} == 'tenant'".into(),
        "}".into(),
        "@env_framed {".into(),
        "\theader Sec-Fetch-Dest iframe".into(),
        "\texpression {http.vars.edge_route} == 'env'".into(),
        "}".into(),
        "@env_corp {".into(),
        "\texpression {http.vars.edge_route} == 'env'".into(),
        "}".into(),
        "@preview_rewrite {".into(),
        "\theader Sec-Fetch-Dest iframe".into(),
        "\theader Sec-Fetch-Site same-site".into(),
        "\texpression {http.vars.edge_route} == 'tenant' || {http.vars.edge_route} == 'env'".into(),
        "}".into(),
        "@gitrewrite {".into(),
        "\texpression {http.vars.edge_route} == 'git'".into(),
        "}".into(),
        "@void_access {".into(),
        format!("\texpression {{http.vars.{}}} == '1'", crate::edge::edge_table::VOID_ACCESS_VAR),
        "}".into(),
        "@fallbackrewrite {".into(),
        "\texpression {http.vars.edge_route} == 'fallback' || {http.vars.edge_route} == 'env-parked'".into(),
        "}".into(),
        "@fleetish_err {".into(),
        // One `expression` only: a second `expression` line in a named
        // matcher silently drops (only the first survives adapt).
        "\texpression ({http.error.status_code} == 502 || {http.error.status_code} == 503) && ({http.vars.edge_route} == 'tenant' || {http.vars.edge_route} == 'custom' || {http.vars.edge_route} == 'env')".into(),
        "}".into(),
    ]
}

fn proxy_block(upstream: &str, extra: &[&str]) -> Vec<String> {
    let mut out = vec![format!("reverse_proxy {upstream} {{")];
    out.push(format!("\t{CLIENT_IP_HEADER_UP}"));
    for line in extra {
        out.push(format!("\t{line}"));
    }
    for line in PROXY_TRANSPORT {
        out.push(format!("\t{line}"));
    }
    out.push("}".into());
    out
}

/// The one reverse-proxy branch every site shares, with the module's vars
/// already set. Order matters (this runs inside `route`): 404s, then the
/// runner-owned hand-back paths (legacy auth, session preview-auth), then
/// the wake/gate hops, then the request mutations, then the proxy. `handle`
/// blocks are mutually exclusive, so at most one answers.
fn route_block(cfg: &Config, tunnel_api_guard: bool) -> Vec<String> {
    let mut out = vec![
        "route {".into(),
        format!("\t{SERVER_HEADER}"),
        "\tedge_routes {".into(),
        format!("\t\ttable {}", cfg.routes_path),
        "\t}".into(),
        "\thandle @deny {".into(),
        "\t\trespond 404".into(),
        "\t}".into(),
    ];
    // Tailscale-only tunnel: the `api`/`git`/`id` routes never serve through
    // the public tunnel (the runner API, MCP, Git and Noite ID stay on
    // Tailscale or direct). `grants` mode renders the same table as direct mode.
    if tunnel_api_guard {
        out.push("\thandle @tunnel_noapi {".into());
        out.push("\t\trespond 404".into());
        out.push("\t}".into());
    }
    out.extend([
        "\thandle @auth {".into(),
        "\t\trewrite * /v1/edge/env-auth".into(),
    ]);
    for line in proxy_block(&cfg.caddy_api_upstream, &[]) {
        out.push(format!("\t{line}"));
    }
    out.push("\t}".into());
    // The session-bound preview hand-back: the browser follows its one-time
    // code here; the runner exchanges it for the host-only cookie. Never
    // reaches the app, like the legacy `@auth` hand-back above.
    out.extend([
        "\thandle @preview_auth {".into(),
        format!(
            "\t\trewrite * {}",
            super::preview_auth::PREVIEW_EXCHANGE_PATH
        ),
    ]);
    for line in proxy_block(&cfg.caddy_api_upstream, &[]) {
        out.push(format!("\t{line}"));
    }
    out.push("\t}".into());
    for line in forward_auth_void_access(cfg) {
        out.push(format!("\t{line}"));
    }
    for line in forward_auth_for("@is_gated", "/v1/edge/env-gate", cfg) {
        out.push(format!("\t{line}"));
    }
    for line in forward_auth_for("@is_asleep", "/v1/edge/wake", cfg) {
        out.push(format!("\t{line}"));
    }
    for line in COOKIE_STRIP_MAP {
        out.push(format!("\t{line}"));
    }
    out.push(format!("\t{COOKIE_STRIP_HEADER}"));
    out.push(format!("\t{VOID_COOKIE_STRIP_HEADER}"));
    out.push(format!("\trequest_header @fleetish {TRACE_HEADER}"));
    for line in PRODUCTION_FRAME {
        out.push(format!("\t{line}"));
    }
    for line in ENV_CORP {
        out.push(format!("\t{line}"));
    }
    for line in ENV_COEP {
        out.push(format!("\t{line}"));
    }
    out.push(format!("\t{PREVIEW_DEST}"));
    out.push("\trewrite @gitrewrite /v1/git{uri}".into());
    out.push("\trewrite @fallbackrewrite /v1/edge/fallback".into());
    // The readiness hold runs here: after the wake/gate hops (so an
    // anonymous request to a gated env with a down fleet gets the gate's
    // answer immediately) and immediately before the proxy. Asleep routes
    // skip it (the wake hop already waited); limits already ran in
    // `edge_routes`, preserving limits → gate/wake → readiness order.
    out.push("\tedge_hold".into());
    out.push("\thandle @fleetish {".into());
    for line in proxy_block("{http.vars.edge_upstream}", LB_TRY) {
        out.push(format!("\t\t{line}"));
    }
    out.push("\t}".into());
    out.push("\thandle {".into());
    for line in proxy_block("{http.vars.edge_upstream}", &[]) {
        out.push(format!("\t{line}"));
    }
    out.push("\t}".into());
    out.push("}".into());
    out
}

/// `handle_errors`, not `handle_response`: this catches only Caddy-generated
/// errors (refused dial, no available upstream), while Cello's own 503
/// responses (load shedding) pass through unchanged. Fleet/env routes get
/// the starting page; every other route keeps Caddy's default 502.
fn errors_block() -> Vec<String> {
    let mut out = vec![
        "handle_errors {".into(),
        format!("\t{SERVER_HEADER}"),
        format!("\t{EDGE_ERROR_LOG_APPEND}"),
        "\thandle @fleetish_err {".into(),
    ];
    for line in STARTING_HEADERS {
        out.push(format!("\t\t{line}"));
    }
    out.push(format!("\t\t{STARTING_RESPOND}"));
    out.push("\t}".into());
    out.push("}".into());
    out
}

/// The edge access log: JSON lines with one-time secrets redacted
/// (Caddy `query` and header `delete` filters, matching the pinned
/// caddy v2.11.9 filter syntax): the `invite` token on registration
/// links (`/login?invite=…`), the `code` on preview hand-backs
/// (`/__noite/preview-auth?code=…`) and the one-time `noite_look`
/// token on look links. Look tokens travel both as `?noite_look=…`
/// and as the preferred `X-Noite-Look` header, and the access log
/// records the request headers as received (before any handler
/// strips them), so both carriers are deleted. All are single-use,
/// but none must ever sit in a log file. Path and everything else
/// log as before, so the access ingest keeps working on the same
/// shape.
fn access_log_block(cfg: &Config) -> Vec<String> {
    vec![
        "\tlog {".into(),
        format!("\t\toutput file {}", cfg.caddy_access_log),
        "\t\tformat filter {".into(),
        "\t\t\twrap json".into(),
        "\t\t\tfields {".into(),
        "\t\t\t\trequest>uri query {".into(),
        "\t\t\t\t\tdelete invite".into(),
        "\t\t\t\t\tdelete code".into(),
        "\t\t\t\t\tdelete noite_look".into(),
        "\t\t\t\t}".into(),
        "\t\t\t\trequest>headers>X-Noite-Look delete".into(),
        "\t\t\t}".into(),
        "\t\t}".into(),
        "\t}".into(),
    ]
}

/// One serving site: access log (with the trace id), compression, the trace
/// map, then the shared branch. `bind` pins the listener interface: Caddy
/// matches the host part of a site address against the request Host, so only
/// `bind` (never the address text) chooses the interface — a loopback-only
/// site needs a wildcard address plus an explicit bind.
fn serving_site(
    addr: &str,
    tls: bool,
    bind: Option<&str>,
    cfg: &Config,
    tunnel_api_guard: bool,
) -> Vec<String> {
    let mut out = vec![format!("{addr} {{")];
    if let Some(bind) = bind {
        out.push(format!("\tbind {bind}"));
    }
    if tls {
        out.push("\ttls {".into());
        out.push("\t\ton_demand".into());
        out.push("\t}".into());
    }
    out.extend(access_log_block(cfg));
    out.push(format!("\t{TRACE_LOG_APPEND}"));
    out.push(format!("\t{UPSTREAM_LOG_APPEND}"));
    out.push(format!("\t{EDGE_UPSTREAM_LOG_APPEND}"));
    out.push("\tencode zstd gzip".into());
    for line in TRACE_MAP {
        out.push(format!("\t{line}"));
    }
    out.extend(matchers().iter().map(|l| format!("\t{l}")));
    if tunnel_api_guard {
        out.push("@tunnel_noapi {".into());
        out.push(
            "\texpression {http.vars.edge_route} == 'api' || {http.vars.edge_route} == 'git'"
                .into(),
        );
        out.push("}".into());
    }
    for line in route_block(cfg, tunnel_api_guard) {
        out.push(format!("\t{line}"));
    }
    for line in errors_block() {
        out.push(format!("\t{line}"));
    }
    out.push("}".into());
    out
}

/// Request bounds every server enforces. One definition, emitted into the
/// global block and repeated in full in any listener-scoped `servers`
/// block: a scoped block replaces the global one for its server instead of
/// merging with it, so a scoped server without these lines would lose them.
fn server_timeouts() -> Vec<String> {
    vec![
        "\t\ttimeouts {".into(),
        "\t\t\tread_header 10s".into(),
        "\t\t\tidle 2m".into(),
        "\t\t}".into(),
    ]
}

/// The static Caddyfile: everything here derives from platform config (env
/// vars), never from app rows. App events must never rewrite it.
fn static_caddyfile(cfg: &Config) -> String {
    let local = is_localhost_domain(&cfg.base_domain);
    let edge_tls = !local && !cfg.auto_https;
    let mut lines = vec![
        "# noite edge (static; app routes arrive via the edge_routes table, never a reload)".into(),
        "{".into(),
    ];
    // `auto_https` accepts only disable-style values — "on" is Caddy's
    // default and NOT a valid token, so the directive is emitted only when
    // HTTPS must be off.
    if !cfg.auto_https {
        lines.push("\tauto_https off".into());
    }
    lines.push("\tadmin 127.0.0.1:2019".into());
    // Server-wide request bounds (`server_timeouts`): `read_header` drops a
    // client that trickles its headers (slowloris) instead of holding the
    // connection open; only `read_header` and `idle` are set, so Caddy
    // 2.11's progress-based `read_body_idle`/`write_idle` (1m) still apply:
    // a stalled body or response is cut, a quiet event stream between writes
    // is not. Behind a proxy, `trusted_proxies` makes `{client_ip}` (the
    // rate-limit key) the visitor, not the proxy.
    lines.push("\tservers {".into());
    lines.extend(server_timeouts());
    // The visitor address behind a proxy: `trusted_proxies` makes
    // `{client_ip}` (the rate-limit key) the visitor, not the proxy. Only
    // the operator's own ranges go here, so the public :80/:443 listeners
    // believe no hop the operator did not list — a local process must not
    // be able to set forwarding headers on a public listener.
    let proxies = &cfg.edge.trusted_proxies;
    if !proxies.ranges.is_empty() {
        lines.push(format!(
            "\t\ttrusted_proxies static {}",
            proxies.ranges.join(" ")
        ));
        if proxies.cloudflare {
            lines.push("\t\tclient_ip_headers CF-Connecting-IP X-Forwarded-For".into());
        }
        lines.push("\t\ttrusted_proxies_strict".into());
    }
    lines.push("\t}".into());
    // A tunnel install carries one proxy the operator never lists:
    // `cloudflared` reaches the loopback edge from 127/8 or ::1, forwarding
    // Cloudflare's `CF-Connecting-IP`. An external-ingress install (stack
    // spec §4.1) carries one too: the co-located product forwards visitors
    // from 127/8 or ::1 with `X-Forwarded-For` (and passes through
    // `CF-Connecting-IP`). Trust that hop — and read the header — only on
    // the loopback listener, whose address matches the adapted `listen`
    // exactly (`bind` pins the interface; the global block never applies
    // here). The block repeats the server timeouts: a scoped `servers`
    // block replaces the global one for its server instead of merging with
    // it. Without the loopback trust, every visitor would share the
    // forwarder's address in `{client_ip}` (and in `X-Noite-Client-Ip`),
    // collapsing every per-client limit onto one key; scoped to the
    // loopback bind, a local process still cannot spoof a visitor address
    // on the public sites — and external mode renders no public listener
    // at all, so no non-loopback peer can present a header anywhere.
    // `private_ranges` stays the operator's explicit choice there and is
    // never injected.
    if cfg.tunnel_ingress || cfg.external_ingress {
        lines.push(format!("\tservers {} {{", cfg.tunnel_edge_bind));
        lines.extend(server_timeouts());
        lines.push("\t\ttrusted_proxies static 127.0.0.0/8 ::1/128".into());
        lines.push("\t\tclient_ip_headers CF-Connecting-IP X-Forwarded-For".into());
        lines.push("\t\ttrusted_proxies_strict".into());
        lines.push("\t}".into());
    }
    lines.push("\ton_demand_tls {".into());
    lines.push(format!(
        "\t\task http://{}/v1/edge/tls-ask",
        cfg.caddy_api_upstream
    ));
    lines.push("\t}".into());
    lines.push("}".into());
    lines.push(String::new());
    // External ingress (stack spec §4.1) serves the loopback edge only: no
    // public site is rendered, so platform API hosts are never routed
    // publicly. The co-located product reaches tenants through the loopback
    // listener below.
    if !cfg.external_ingress {
        if local {
            // Plain HTTP only; no :443 listener at all.
            lines.extend(serving_site(":80", false, None, cfg, false));
        } else if edge_tls {
            // Behind a terminating proxy: plaintext :80 plus TLS on :443.
            lines.extend(serving_site(":80", false, None, cfg, false));
            lines.push(String::new());
            lines.extend(serving_site(":443", true, None, cfg, false));
        } else {
            // Direct TLS: :80 redirects (ACME challenges are answered by
            // Caddy itself before the handler chain), :443 serves.
            // Caddy's own automatic redirect is a 308; match it. The
            // redirect drops an explicit port only when it is the default.
            let target = if cfg.https_port == 443 {
                "https://{host}{uri}".to_string()
            } else {
                format!("https://{{host}}:{}{{uri}}", cfg.https_port)
            };
            lines.push(":80 {".into());
            lines.extend(access_log_block(cfg));
            lines.push(format!("\t{TRACE_LOG_APPEND}"));
            for line in TRACE_MAP {
                lines.push(format!("\t{line}"));
            }
            lines.push(format!("\t{SERVER_HEADER}"));
            lines.push(format!("\tredir {target} 308"));
            lines.push("}".into());
            lines.push(String::new());
            lines.extend(serving_site(":443", true, None, cfg, false));
        }
    }
    // Loopback-only edge for the Cloudflare Tunnel (and any loopback-bound
    // sidecar such as `tailscale serve`): plain HTTP — the tunnel or tailnet
    // terminates visitor TLS. The site address is a wildcard port because
    // Caddy matches the address host against the request Host (`cloudflared`
    // forwards the public hostname in credentials-file mode, or the
    // dashboard-configured hostname in token mode); `bind` pins the
    // interface, which the address text alone never does. The forward target
    // is the ingress file / remote config (see `crate::edge::tunnel`), and no
    // inbound port is required. With `tailscale-only` (the default) the
    // `api`/`git`/`id` routes answer 404 here, so the runner API, MCP, Git
    // and Noite ID stay off the public tunnel; `grants` serves the same
    // table as the public sites, so a cloud platform exposes its public hosts through
    // either a managed tunnel or external ingress.
    let edge = parse_edge_bind(Some(&cfg.tunnel_edge_bind))
        .expect("Config::tunnel_edge_bind is validated at boot");
    // The guard is a property of the publicly reachable loopback edge
    // (`tunnel` or `external` ingress), not of one ingress mode: with both
    // off the listener is not publicly reachable and keeps the full table.
    // `tailscale-only` (the default) still 404s the `api`/`git`/`id` routes;
    // `grants` lifts the guard for both ingress modes, leaving every route's
    // own grant enforcement in place.
    let tunnel_api_guard = (cfg.external_ingress || cfg.tunnel_ingress)
        && matches!(cfg.tunnel_public_api, PublicApiMode::TailscaleOnly);
    lines.push(String::new());
    lines.extend(serving_site(
        &format!("http://:{}", edge.port),
        false,
        Some(&edge.host),
        cfg,
        tunnel_api_guard,
    ));
    lines.join("\n")
}

/// Write the static Caddyfile at boot. Returns whether it changed (a change
/// means the platform config changed; Caddy boots from the file, so no
/// `/load` is ever needed — app events never touch this file at all).
pub async fn write_static_caddyfile(cfg: &Config) -> anyhow::Result<bool> {
    let next = static_caddyfile(cfg);
    if tokio::fs::read_to_string(&cfg.caddyfile_path)
        .await
        .is_ok_and(|prev| prev == next)
    {
        return Ok(false);
    }
    let path = Path::new(&cfg.caddyfile_path);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(path, &next).await?;
    tracing::info!(path = %cfg.caddyfile_path, "edge static config written");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::super::tunnel::TUNNEL_EDGE_BIND;
    use super::*;
    use crate::config::{config_for_tests, TrustedProxies};

    fn prod_config() -> Config {
        let mut cfg = config_for_tests();
        cfg.base_domain = "example.com".into();
        cfg.auto_https = true;
        cfg
    }
    #[test]
    fn local_plain_http_has_no_tls_site() {
        let cfg = config_for_tests();
        let out = static_caddyfile(&cfg);
        assert!(out.contains(":80 {"), "{out}");
        assert!(!out.contains(":443 {"), "{out}");
        assert!(!out.contains("redir https://"), "{out}");
        assert!(!out.contains("\ttls {"), "{out}");
        // Zero-inbound path: the loopback tunnel edge renders in every
        // scheme mode, and is never a public listener. The site address is
        // a wildcard port (Caddy matches the address host against the
        // request Host, so a literal address would only route that Host);
        // `bind` is what pins the interface.
        let (ip, port) = TUNNEL_EDGE_BIND.rsplit_once(':').expect("ip:port");
        assert!(out.contains(&format!("http://:{port} {{")), "{out}");
        assert!(out.contains(&format!("\tbind {ip}")), "{out}");
    }

    #[test]
    fn direct_tls_redirects_port_80_with_308() {
        let cfg = prod_config();
        let out = static_caddyfile(&cfg);
        assert!(out.contains(":443 {"), "{out}");
        assert!(out.contains("\ttls {\n\t\ton_demand"), "{out}");
        // Non-default test HTTPS port is carried, like a browser would show.
        assert!(out.contains("redir https://{host}:9443{uri} 308"), "{out}");
        assert!(!out.contains("auto_https off"), "{out}");
    }

    #[test]
    fn behind_a_proxy_both_schemes_serve() {
        let mut cfg = prod_config();
        cfg.auto_https = false;
        let out = static_caddyfile(&cfg);
        assert!(out.contains("auto_https off"), "{out}");
        assert!(!out.contains("redir https://"), "{out}");
        assert!(out.contains(":443 {"), "{out}");
    }

    #[test]
    fn no_reloads_no_connection_close_no_per_host_sites() {
        let cfg = prod_config();
        let out = static_caddyfile(&cfg);
        assert!(!out.contains("rate_limit"), "{out}");
        assert!(!out.contains("Connection"), "{out}");
        assert!(!out.contains("myapp"), "{out}");
        assert!(out.contains("edge_routes {"), "{out}");
        assert!(out.contains("table /tmp/noite-test-routes.json"), "{out}");
        assert!(out.contains("admin 127.0.0.1:2019"), "{out}");
        // Placeholder upstreams only; the module sets the real one per request.
        assert!(
            out.contains("reverse_proxy {http.vars.edge_upstream}"),
            "{out}"
        );
    }

    #[test]
    fn access_log_redacts_the_invite_token() {
        let cfg = prod_config();
        let out = static_caddyfile(&cfg);
        assert!(out.contains("request>uri query {"), "{out}");
        assert!(out.contains("delete invite"), "{out}");
        // The preview hand-back carries its one-time code in the query
        // (`/__noite/preview-auth?code=…`): it must never sit in the log
        // either, while the path still logs for ingest.
        assert!(out.contains("delete code"), "{out}");
        // The one-time look token travels as `?noite_look=…` on look links:
        // it must never sit in the log either.
        assert!(out.contains("delete noite_look"), "{out}");
        // The preferred look carrier is the `X-Noite-Look` header, and the
        // access log records the original request headers as received
        // (before the edge strips the token), so that header is deleted
        // from the log too — consumed or not.
        assert!(out.contains("request>headers>X-Noite-Look delete"), "{out}");
        // The filter wraps JSON: the ingest keeps parsing the same lines.
    }

    #[test]
    fn starting_page_only_catches_caddy_errors_on_fleet_routes() {
        let cfg = prod_config();
        let out = static_caddyfile(&cfg);
        assert!(!out.contains("handle_response"), "{out}");
        assert!(out.contains("handle_errors {"), "{out}");
        // No status codes on the block: they would overwrite the inner
        // matchers (Caddy overwrites, so the gate would match everything).
        assert!(!out.contains("handle_errors 502"), "{out}");
        assert!(out.contains("handle @fleetish_err {"), "{out}");
        // Status and kind gate combined in one matcher.
        assert!(out.contains("({http.error.status_code} == 502 || {http.error.status_code} == 503) && ({http.vars.edge_route}"), "{out}");
        assert!(out.contains("handle @fleetish {"), "{out}");
        assert!(out.contains("This app is starting"), "{out}");
        assert!(out.contains("header Retry-After 5"), "{out}");
    }

    #[test]
    fn readiness_hold_runs_after_hops_before_proxy() {
        // F3: limits (edge_routes) → gate/wake (forward_auth) → readiness
        // (edge_hold) → proxy. An anonymous gated request with a down fleet
        // meets the gate first, never a 20 s hold.
        let cfg = prod_config();
        let out = static_caddyfile(&cfg);
        let edge_routes = out.find("edge_routes {").expect("edge_routes");
        let gate = out.find("forward_auth @is_gated").expect("gate hop");
        let wake = out.find("forward_auth @is_asleep").expect("wake hop");
        let hold = out.find("\n\t\tedge_hold\n").expect("edge_hold");
        let proxy = out.find("handle @fleetish {").expect("fleet proxy");
        assert!(edge_routes < gate, "{out}");
        assert!(gate < hold && wake < hold, "{out}");
        assert!(hold < proxy, "{out}");
    }

    #[test]
    fn void_access_hop_runs_before_gate_wake_and_proxy() {
        let out = static_caddyfile(&prod_config());
        assert!(out.contains("@void_access {"), "{out}");
        assert!(
            out.contains("expression {http.vars.edge_void_access} == '1'"),
            "{out}"
        );
        assert!(out.contains("forward_auth @void_access"), "{out}");
        assert!(out.contains("uri /v1/edge/void-access"), "{out}");
        assert!(
            out.contains("header_up X-Noite-Project {http.vars.edge_project}"),
            "{out}"
        );
        assert!(out.contains(CLIENT_IP_HEADER_UP), "{out}");
        assert!(
            out.contains(
                "copy_headers Void-Access-Project Void-Access-Email Void-Access-Name Void-Access-Sub Void-Access-Audience"
            ),
            "{out}"
        );
        let edge_routes = out.find("edge_routes {").expect("edge_routes");
        let void_access = out
            .find("forward_auth @void_access")
            .expect("void access hop");
        let gate = out.find("forward_auth @is_gated").expect("gate hop");
        let wake = out.find("forward_auth @is_asleep").expect("wake hop");
        let hold = out.find("\tedge_hold").expect("hold");
        assert!(edge_routes < void_access, "{out}");
        assert!(void_access < gate, "{out}");
        assert!(gate < wake, "{out}");
        assert!(wake < hold, "{out}");
    }

    #[test]
    fn void_access_callback_and_logout_are_not_routed_to_env_auth() {
        let out = static_caddyfile(&prod_config());
        assert!(
            out.contains(
                "\t@auth {\n\t\tpath /__noite/auth\n\t\texpression {http.vars.edge_gate} == '1'\n\t}"
            ),
            "{out}"
        );
        assert!(
            !out.contains("path /__noite/auth*"),
            "env-auth must match only the exact hand-back path: {out}"
        );
        let auth = out.find("handle @auth {").expect("auth handle");
        let void_access = out
            .find("forward_auth @void_access")
            .expect("void access hop");
        assert!(auth < void_access, "{out}");
        // `/__noite/auth/callback` and `/__noite/auth/logout` do not match
        // the exact `@auth` path, so they reach the Void access handler on a
        // protected members-only preview.
    }

    #[test]
    fn deny_runs_before_the_auth_path() {
        let cfg = prod_config();
        let out = static_caddyfile(&cfg);
        // The deny branch stays first in the route block: denied route
        // kinds 404 before the auth path or any proxy branch runs.
        assert!(out.contains("handle @deny {"), "{out}");
        assert!(!out.contains("@retired_pod_assets"), "{out}");
        assert!(!out.contains("@controish"), "{out}");
        let deny = out.find("handle @deny").expect("deny");
        let auth = out.find("handle @auth {").expect("auth");
        assert!(deny < auth, "{out}");
    }

    #[test]
    fn fleet_proxy_retries_but_plain_proxy_does_not_hold() {
        let cfg = prod_config();
        let out = static_caddyfile(&cfg);
        let fleet = out
            .split("handle @fleetish {")
            .nth(1)
            .expect("fleet handle")
            .split("handle {")
            .next()
            .unwrap_or("");
        assert!(fleet.contains("lb_try_duration 20s"), "{fleet}");
        assert!(fleet.contains("lb_try_interval 250ms"), "{fleet}");
        // The plain branch carries the same timeouts and pooling, no hold.
        assert!(out.contains("dial_timeout 5s"), "{out}");
        assert!(out.contains("flush_interval -1"), "{out}");
    }

    #[test]
    fn access_log_records_who_answered() {
        // The counters and the idle clock read only lines a fleet's own
        // reverse_proxy answered. The log carries the proxy's upstream and the
        // route's fleet upstream (equal only when the fleet answered), and
        // `handle_errors` marks the pages the edge produced itself.
        let cfg = prod_config();
        let out = static_caddyfile(&cfg);
        assert!(
            out.contains("log_append noite_upstream {http.reverse_proxy.upstream.hostport}"),
            "{out}"
        );
        assert!(
            out.contains("log_append noite_edge_upstream {http.vars.edge_upstream}"),
            "{out}"
        );
        assert!(out.contains("log_append noite_edge_error 1"), "{out}");
        let errors = out.split("handle_errors {").nth(1).expect("errors block");
        assert!(
            errors.starts_with("\n\t\theader >Server noite\n\t\tlog_append noite_edge_error 1"),
            "{errors}"
        );
        // The :80 redirect site answers with a 308 and never proxies: its
        // lines must not carry a served upstream at all.
        let redirect = out
            .split(":80 {")
            .nth(1)
            .and_then(|rest| rest.split(":443 {").next())
            .expect("redirect site");
        assert!(!redirect.contains("noite_upstream"), "{redirect}");
        assert!(!redirect.contains("noite_edge_upstream"), "{redirect}");
    }

    /// Apply the generated Caddy `map` blocks to a `Cookie` header the way
    /// Caddy does: first matching regex rule per map, with `default` falling
    /// through to the map input.
    fn strip_preview_cookie(raw: &str) -> String {
        let mut vars: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
        let lines = COOKIE_STRIP_MAP;
        for (position, line) in lines.iter().enumerate() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("map ") {
                let mut parts = rest.trim_end_matches('{').split_whitespace();
                let input = parts.next().expect("input var");
                let output = parts.next().expect("output var");
                let input = if input == "{http.request.header.Cookie}" {
                    raw.to_string()
                } else {
                    vars.get(input.trim_matches(['{', '}']))
                        .cloned()
                        .unwrap_or_default()
                };
                let mut result = input.clone();
                for rule in lines.iter().skip(position + 1) {
                    let trimmed = rule.trim();
                    if trimmed == "}" {
                        break;
                    }
                    if let Some(replacement) = trimmed.strip_prefix("default ") {
                        result = replacement
                            .replace("{http.request.header.Cookie}", raw)
                            .replace(
                                "{noite_preview_host_cookie}",
                                vars.get("noite_preview_host_cookie")
                                    .map(String::as_str)
                                    .unwrap_or_default(),
                            )
                            .replace(
                                "{noite_preview_cookie}",
                                vars.get("noite_preview_cookie")
                                    .map(String::as_str)
                                    .unwrap_or_default(),
                            );
                        continue;
                    }
                    let rule = trimmed.strip_prefix('~').expect("rule starts with ~");
                    let (pattern, template) = rule.split_once(' ').expect("pattern template");
                    let template = template.replace("${1}", "$1").replace("${2}", "$2");
                    let re = regex::Regex::new(pattern).expect("valid regex");
                    if re.is_match(&input) {
                        result = re.replace_all(&input, template.as_str()).into_owned();
                        break;
                    }
                }
                vars.insert(output.trim_matches(['{', '}']), result);
            }
        }
        vars.get("noite_preview_cookie")
            .cloned()
            .expect("preview cookie map output")
    }

    #[test]
    fn cookie_strip_map_strips_both_cookie_names() {
        // The TLS cookie must be stripped, alone or beside other cookies.
        assert_eq!(strip_preview_cookie("__Host-noite_preview=secret"), "");
        assert_eq!(
            strip_preview_cookie("__Host-noite_preview=secret; other=1"),
            "other=1"
        );
        assert_eq!(
            strip_preview_cookie("other=1; __Host-noite_preview=secret"),
            "other=1"
        );
        assert_eq!(
            strip_preview_cookie("a=1; __Host-noite_preview=secret; b=2"),
            "a=1; b=2"
        );
        // The legacy name stays stripped as before.
        assert_eq!(
            strip_preview_cookie("__noite_preview=secret; other=1"),
            "other=1"
        );
        // A request carrying both loses both.
        assert_eq!(
            strip_preview_cookie("__Host-noite_preview=good; __noite_preview=evil; x=1"),
            "x=1"
        );
        // Unrelated cookies are untouched.
        assert_eq!(
            strip_preview_cookie("other=1; second=2"),
            "other=1; second=2"
        );
    }

    #[test]
    fn trace_frame_cookie_and_rewrites_keep_their_legacy_strings() {
        let cfg = prod_config();
        let out = static_caddyfile(&cfg);
        assert!(
            out.contains("traceparent \"00-{noite_trace}-{noite_span}-01\""),
            "{out}"
        );
        assert!(out.contains("log_append traceID {noite_trace}"), "{out}");
        assert!(
            out.contains("Cross-Origin-Resource-Policy same-site"),
            "{out}"
        );
        assert!(
            out.contains("Cross-Origin-Embedder-Policy credentialless"),
            "{out}"
        );
        assert!(
            out.contains("request_header @preview_rewrite Sec-Fetch-Dest document"),
            "{out}"
        );
        assert!(out.contains("__noite_preview=[^;]*"), "{out}");
        assert!(out.contains("__Host-noite_preview=[^;]*"), "{out}");
        assert!(out.contains("__Host-noite_access=[^;]*"), "{out}");
        assert!(out.contains("__Host-noite_access_state=[^;]*"), "{out}");
        assert!(
            out.contains("request_header @void_access Cookie {noite_clean_cookie}"),
            "{out}"
        );
        assert!(out.contains("rewrite @gitrewrite /v1/git{uri}"), "{out}");
        assert!(
            out.contains("rewrite @fallbackrewrite /v1/edge/fallback"),
            "{out}"
        );
        assert!(out.contains("forward_auth @is_gated"), "{out}");
        assert!(out.contains("uri /v1/edge/env-gate"), "{out}");
        assert!(out.contains("forward_auth @is_asleep"), "{out}");
        assert!(out.contains("uri /v1/edge/wake"), "{out}");
        assert!(out.contains("handle @auth {"), "{out}");
        assert!(out.contains("rewrite * /v1/edge/env-auth"), "{out}");
        assert!(out.contains("handle @preview_auth {"), "{out}");
        assert!(out.contains("rewrite * /v1/edge/preview-auth"), "{out}");
        assert!(out.contains("path /__noite/preview-auth*"), "{out}");
        // Wake/gate hop timeout sits above the runner's wake budget.
        assert!(out.contains("response_header_timeout 135s"), "{out}");
    }

    #[test]
    fn visitor_header_only_behind_a_trusted_proxy() {
        let cfg = prod_config();
        let out = static_caddyfile(&cfg);
        assert!(!out.contains("header_up X-Forwarded-For"), "{out}");
        let mut cfg = prod_config();
        cfg.edge.trusted_proxies = TrustedProxies {
            cloudflare: true,
            ranges: vec!["private_ranges".into()],
        };
        let out = static_caddyfile(&cfg);
        assert!(
            out.contains("trusted_proxies static private_ranges"),
            "{out}"
        );
        assert!(
            out.contains("client_ip_headers CF-Connecting-IP X-Forwarded-For"),
            "{out}"
        );
        // Farol serves no local control UI, so no branch rewrites the
        // visitor header anymore: every upstream keeps Caddy's default.
        assert!(!out.contains("header_up X-Forwarded-For"), "{out}");
    }

    #[test]
    fn tunnel_ingress_trusts_the_local_hop_only_on_the_tunnel_listener() {
        // A tunnel install carries one proxy the operator never lists:
        // cloudflared on loopback, forwarding CF-Connecting-IP. With no
        // NOITE_TRUSTED_PROXIES the render still trusts the hop on the
        // tunnel listener, or every visitor would share the tunnel's
        // address in {client_ip} — but the public listeners believe no
        // hop at all, so a local process cannot spoof a visitor there.
        let mut cfg = prod_config();
        cfg.tunnel_ingress = true;
        let out = static_caddyfile(&cfg);
        let scoped = format!("\tservers {TUNNEL_EDGE_BIND} {{");
        let at = out.find(&scoped).expect("tunnel servers block:\n{out}");
        let mut rest = out[at..].lines();
        assert_eq!(rest.next(), Some(scoped.as_str()));
        let mut block = String::new();
        for line in rest {
            if line == "\t}" {
                break;
            }
            block.push_str(line);
            block.push('\n');
        }
        assert!(
            block.contains("trusted_proxies static 127.0.0.0/8 ::1/128"),
            "{out}"
        );
        assert!(
            block.contains("client_ip_headers CF-Connecting-IP X-Forwarded-For"),
            "{out}"
        );
        assert!(block.contains("trusted_proxies_strict"), "{out}");
        // A scoped block replaces the global one instead of merging with
        // it, so the server timeouts are repeated here.
        assert!(block.contains("read_header 10s"), "{out}");
        assert!(block.contains("idle 2m"), "{out}");
        // One static list, scoped to the tunnel bind — the unnamed
        // (public) servers block carries no proxy trust at all.
        assert_eq!(out.matches("trusted_proxies static").count(), 1, "{out}");
        assert!(!out[..at].contains("trusted_proxies"), "{out}");
        assert!(!out[..at].contains("client_ip_headers"), "{out}");
    }

    #[test]
    fn tunnel_ingress_keeps_operator_ranges_on_the_public_listeners() {
        // Operator ranges stay on the public :80/:443 listeners untouched —
        // private_ranges already covers loopback there, so nothing is
        // injected — while the tunnel listener carries its own loopback
        // trust for the cloudflared hop.
        let mut cfg = prod_config();
        cfg.tunnel_ingress = true;
        cfg.edge.trusted_proxies = TrustedProxies {
            cloudflare: true,
            ranges: crate::config::CLOUDFLARE_RANGES
                .iter()
                .map(|r| (*r).to_string())
                .chain(["private_ranges".into()])
                .collect(),
        };
        let out = static_caddyfile(&cfg);
        let scoped = format!("\tservers {TUNNEL_EDGE_BIND} {{");
        let at = out.find(&scoped).expect("tunnel servers block:\n{out}");
        let (public, tunnel) = out.split_at(at);
        assert!(public.contains("private_ranges"), "{out}");
        assert!(!public.contains("127.0.0.0/8"), "{out}");
        assert!(
            public.contains("client_ip_headers CF-Connecting-IP X-Forwarded-For"),
            "{out}"
        );
        assert!(
            tunnel.contains("trusted_proxies static 127.0.0.0/8 ::1/128"),
            "{out}"
        );
        // Two static lists: one per listener scope, not one per source.
        assert_eq!(out.matches("trusted_proxies static").count(), 2, "{out}");
    }

    #[test]
    fn tunnel_site_hides_api_and_git_unless_grants() {
        // `tailscale-only` (the default) 404s the `api`/`git` edge routes
        // on the tunnel listener only: the public sites keep serving them
        // (still behind their own grants), and `grants` mode renders the
        // same table as direct mode so a prod that sets it keeps working.
        let mut cfg = prod_config();
        cfg.tunnel_ingress = true;
        let out = static_caddyfile(&cfg);
        let tunnel_at = out.find("http://:").expect("tunnel site:\n{out}");
        let (public, tunnel) = out.split_at(tunnel_at);
        for fragment in [
            "@tunnel_noapi {",
            "{http.vars.edge_route} == 'api' || {http.vars.edge_route} == 'git'",
            "\thandle @tunnel_noapi {",
        ] {
            assert!(tunnel.contains(fragment), "{fragment} missing:\n{out}");
            assert!(
                !public.contains(fragment),
                "{fragment} leaked to public:\n{out}"
            );
        }
        // The guard answers 404 immediately after the @deny branch.
        let deny_at = tunnel.find("\thandle @deny {").expect("deny:\n{out}");
        let guard_at = tunnel
            .find("\thandle @tunnel_noapi {")
            .expect("guard:\n{out}");
        assert!(guard_at > deny_at, "guard must follow deny:\n{out}");

        cfg.tunnel_public_api = PublicApiMode::GrantsViaTunnel;
        let out = static_caddyfile(&cfg);
        assert!(
            !out.contains("@tunnel_noapi"),
            "grants mode must not guard:\n{out}"
        );
    }

    #[test]
    fn tunnel_site_without_ingress_serves_the_full_table() {
        // The guard is a property of the public tunnel: with the tunnel
        // off the loopback listener is not publicly reachable, so the
        // loopback sidecar path keeps the full table.
        let cfg = prod_config();
        let out = static_caddyfile(&cfg);
        assert!(!out.contains("@tunnel_noapi"), "{out}");
    }

    #[test]
    fn runner_upstream_carries_unforgeable_client_ip() {
        // Every reverse_proxy overwrites the client-IP header from Caddy's
        // own {client_ip}: a client-sent value never survives to the
        // runner, which keys its login limiter off this header and — in
        // cloud tenancy — its operator-only gate. Data-driven over proxy
        // blocks, not one hardcoded string: a future listener or branch
        // proxying without the overwrite fails here. All four platform
        // shapes: local plain HTTP, direct TLS, behind a terminating
        // proxy, and tunnel ingress (the loopback edge visitors arrive on
        // in cloud prod). The `{http.reverse_proxy...}` log appends carry
        // no trailing space, so only real proxy blocks count.
        let mut behind_proxy = prod_config();
        behind_proxy.auto_https = false;
        let mut tunnel = prod_config();
        tunnel.tunnel_ingress = true;
        for cfg in [config_for_tests(), prod_config(), behind_proxy, tunnel] {
            let out = static_caddyfile(&cfg);
            let proxies = out.matches("reverse_proxy ").count()
                + out.matches("forward_auth @void_access ").count();
            let overwrites = out
                .matches("header_up X-Noite-Client-Ip {client_ip}")
                .count();
            assert!(proxies > 0, "no reverse_proxy rendered\n{out}");
            assert_eq!(
                proxies, overwrites,
                "a reverse_proxy block without the client-IP overwrite\n{out}"
            );
            assert!(!out.contains("header_up X-Forwarded-For"), "{out}");
        }
    }

    #[test]
    fn every_site_answers_with_server_noite() {
        // Data-driven over the generated blocks, not one hardcoded string:
        // a future site block without the header fails here. All three
        // platform shapes are covered: local plain HTTP, direct TLS with
        // the :80 redirect, and behind a terminating proxy.
        let mut behind_proxy = prod_config();
        behind_proxy.auto_https = false;
        for cfg in [config_for_tests(), prod_config(), behind_proxy] {
            let out = static_caddyfile(&cfg);
            let sites: Vec<&str> = out
                .split("\n\n")
                .filter(|block| block.starts_with(":80 {") || block.starts_with(":443 {"))
                .collect();
            assert!(!sites.is_empty(), "no site blocks generated\n{out}");
            for site in &sites {
                assert!(
                    site.contains("\theader >Server noite"),
                    "site block without the deferred Server header:\n{site}\n{out}"
                );
            }
            // The deferred form is load-bearing: reverse_proxy deletes a
            // pre-proxy Server value and copies the upstream's, so a plain
            // `header Server` would not survive the fleet hop.
            assert!(
                !out.contains("\theader Server "),
                "non-deferred Server header would lose to the upstream\n{out}"
            );
        }
        // The direct-TLS :80 block is a redirect, not a serving site, and
        // it carries the header too. Caddy's own automatic-HTTPS redirect
        // never fires — every mode defines an explicit :80 site, and Caddy
        // appends its catch-all redirect after existing routes, where our
        // earlier catch-all already matched — so nothing answers without it.
        let out = static_caddyfile(&prod_config());
        let redirect = out
            .split(":80 {")
            .nth(1)
            .and_then(|rest| rest.split(":443 {").next())
            .expect("redirect site");
        assert!(redirect.contains("redir https://"), "{redirect}");
        assert!(redirect.contains("\theader >Server noite"), "{redirect}");
    }

    #[test]
    fn external_ingress_publishes_nothing_beyond_loopback() {
        // Stack spec §4.1: external mode serves the loopback bind only —
        // no public site is rendered, so the platform API hosts stay off
        // the public internet while the co-located product reaches the
        // edge on loopback. Fail-before shape: a regressed render that
        // adds a public listener fails here.
        let mut cfg = prod_config();
        cfg.external_ingress = true;
        let out = static_caddyfile(&cfg);
        assert!(!out.contains(":80 {"), "no public :80 site:\n{out}");
        assert!(!out.contains(":443"), "no public :443 listener:\n{out}");
        // The loopback edge still renders, pinned to loopback via bind
        // (the wildcard-port address alone never pins the interface).
        let (ip, port) = TUNNEL_EDGE_BIND.rsplit_once(':').expect("ip:port");
        assert!(out.contains(&format!("http://:{port} {{")), "{out}");
        assert!(out.contains(&format!("\tbind {ip}")), "{out}");
    }
    #[test]
    fn external_ingress_trusts_only_the_loopback_forwarder() {
        // G-ip: in external mode the loopback edge trusts `X-Forwarded-For`
        // / `CF-Connecting-IP` from the co-located product (the only peer
        // that can reach the loopback bind) for client keying, and trusts
        // nothing else anywhere. A spoofed header from a non-loopback peer
        // is impossible: no public listener renders, and the unnamed
        // (global) servers block carries no proxy trust.
        let mut cfg = prod_config();
        cfg.external_ingress = true;
        let out = static_caddyfile(&cfg);
        let scoped = format!("\tservers {} {{", TUNNEL_EDGE_BIND);
        let at = out.find(&scoped).expect("loopback servers block:\n{out}");
        let (global, scoped_block) = out.split_at(at);
        assert!(
            !global.contains("trusted_proxies"),
            "no proxy trust outside the loopback bind:\n{out}"
        );
        assert!(
            !global.contains("client_ip_headers"),
            "no forwarded-header reading outside the loopback bind:\n{out}"
        );
        let mut block = String::new();
        for line in scoped_block.lines().skip(1) {
            if line == "\t}" {
                break;
            }
            block.push_str(line);
            block.push('\n');
        }
        assert!(
            block.contains("trusted_proxies static 127.0.0.0/8 ::1/128"),
            "loopback hop trusted:\n{out}"
        );
        assert!(
            block.contains("client_ip_headers CF-Connecting-IP X-Forwarded-For"),
            "forwarded visitor headers read:\n{out}"
        );
        assert!(block.contains("trusted_proxies_strict"), "{out}");
        // Exactly one trust list: the loopback bind. A regressed render
        // that trusts the forwarder globally (or on a public listener)
        // would let any local process spoof a visitor address.
        assert_eq!(out.matches("trusted_proxies static").count(), 1, "{out}");
    }

    #[test]
    fn external_ingress_guard_follows_public_api_mode() {
        // `tailscale-only` denies the control hosts on the loopback edge;
        // `grants` serves the platform API/Git hosts through it too (each
        // route keeps its own grant enforcement). External mode still
        // renders no public listener.
        let mut cfg = prod_config();
        cfg.external_ingress = true;
        cfg.tunnel_public_api = PublicApiMode::TailscaleOnly;
        let out = static_caddyfile(&cfg);
        for fragment in [
            "@tunnel_noapi {",
            "{http.vars.edge_route} == 'api' || {http.vars.edge_route} == 'git'",
            "\thandle @tunnel_noapi {",
            "\t\trespond 404",
        ] {
            assert!(out.contains(fragment), "{fragment} missing:\n{out}");
        }
        assert!(!out.contains(":80 {"), "{out}");
        assert!(!out.contains(":443"), "{out}");

        cfg.tunnel_public_api = PublicApiMode::GrantsViaTunnel;
        let out = static_caddyfile(&cfg);
        assert!(
            !out.contains("@tunnel_noapi"),
            "grants must not guard:\n{out}"
        );
        assert!(!out.contains(":80 {"), "{out}");
        assert!(!out.contains(":443"), "{out}");

        // Standalone (direct/off) and managed tunnel grants behavior keep
        // their existing no-guard shape.
        for cfg in [prod_config(), {
            let mut managed = prod_config();
            managed.tunnel_ingress = true;
            managed.tunnel_public_api = PublicApiMode::GrantsViaTunnel;
            managed
        }] {
            assert!(
                !static_caddyfile(&cfg).contains("@tunnel_noapi"),
                "guard rendered outside public ingress:\n{cfg:?}"
            );
        }
    }

    /// The `caddy` binary that can adapt the rendered Caddyfile:
    /// `NOITE_CADDY_BIN` first, then `caddy` on PATH. The binary must be
    /// the image-built one (`docker/Dockerfile` caddy-build stage): stock
    /// releases lack the `edge_routes` module and fail the adapt.
    fn caddy_bin() -> Option<String> {
        if let Ok(bin) = std::env::var("NOITE_CADDY_BIN") {
            if !bin.is_empty() {
                return Some(bin);
            }
        }
        std::process::Command::new("caddy")
            .arg("version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
            .then(|| "caddy".to_string())
    }

    /// Resolve the adapt binary or decide the test's fate: CI provisions the
    /// image-built caddy (see the `rust` job), so a missing binary there is
    /// a red gate, not a skip. Local runs without one still skip with a
    /// message instead of failing.
    fn adapt_gate() -> Option<String> {
        if let Some(bin) = caddy_bin() {
            return Some(bin);
        }
        if std::env::var("CI").is_ok() {
            panic!(
                "caddy adapt check needs the image-built caddy: CI provisions it via the \
                 Dockerfile caddy-build stage (NOITE_CADDY_BIN); refusing to skip the gate"
            );
        }
        eprintln!(
            "SKIP caddy adapt check: no caddy binary (set NOITE_CADDY_BIN to the image-built caddy)"
        );
        None
    }

    /// Collect every `host` matcher value under a server's routes,
    /// recursing through handles and subroutes.
    fn host_matchers(route: &serde_json::Value, into: &mut Vec<String>) {
        match route {
            serde_json::Value::Object(map) => {
                if let Some(serde_json::Value::Array(hosts)) = map.get("host") {
                    into.extend(hosts.iter().filter_map(|h| h.as_str().map(str::to_string)));
                }
                for value in map.values() {
                    host_matchers(value, into);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    host_matchers(item, into);
                }
            }
            _ => {}
        }
    }

    /// Every route object (an object with a `handle` list) below `value`,
    /// depth-first in config order. Handler objects carry `handler`, not
    /// `handle`, so they are not collected.
    fn collect_route_objects<'a>(
        value: &'a serde_json::Value,
        out: &mut Vec<&'a serde_json::Value>,
    ) {
        match value {
            serde_json::Value::Object(map) => {
                if map.contains_key("handle") {
                    out.push(value);
                }
                for child in map.values() {
                    collect_route_objects(child, out);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    collect_route_objects(item, out);
                }
            }
            _ => {}
        }
    }

    fn json_has_handler(value: &serde_json::Value, name: &str) -> bool {
        match value {
            serde_json::Value::Object(map) => {
                map.get("handler").and_then(|v| v.as_str()) == Some(name)
                    || map.values().any(|child| json_has_handler(child, name))
            }
            serde_json::Value::Array(items) => {
                items.iter().any(|item| json_has_handler(item, name))
            }
            _ => false,
        }
    }

    fn collect_expressions<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
        match value {
            serde_json::Value::Object(map) => {
                if let Some(expr) = map.get("expression").and_then(|v| v.as_str()) {
                    out.push(expr);
                }
                for child in map.values() {
                    collect_expressions(child, out);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    collect_expressions(item, out);
                }
            }
            _ => {}
        }
    }

    /// Adapt `cfg`'s render through the image-built caddy. `tag` keeps the
    /// scratch dir unique across parallel tests in one process.
    fn adapt_caddyfile(cfg: &Config, tag: &str) -> serde_json::Value {
        let bin = adapt_gate().expect("adapt gate decided skip-or-fail above");
        let dir = std::env::temp_dir().join(format!(
            "noite-caddy-adapt-{tag}-{}-{}",
            std::process::id(),
            format!("{:?}", std::thread::current().id()).replace(['(', ')', ' '], "")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Caddyfile");
        std::fs::write(&file, static_caddyfile(cfg)).unwrap();
        let adapted = std::process::Command::new(&bin)
            .args(["adapt", "--adapter", "caddyfile", "--config"])
            .arg(&file)
            .output()
            .expect("run caddy adapt");
        std::fs::remove_dir_all(&dir).ok();
        assert!(
            adapted.status.success(),
            "caddy adapt failed: {}",
            String::from_utf8_lossy(&adapted.stderr)
        );
        serde_json::from_slice(&adapted.stdout).expect("adapt emits JSON")
    }

    /// Pin what Caddy builds from the render for the tunnel server at
    /// `bind`: the scoped `servers` block must land on that server (address
    /// match, not merge), the listener must be loopback-only, and any Host
    /// must route.
    fn assert_tunnel_server(json: &serde_json::Value, bind: &str) {
        let port = bind.rsplit_once(':').expect("bind is ip:port").1;
        let servers = json
            .pointer("/apps/http/servers")
            .and_then(|servers| servers.as_object())
            .expect("adapted servers");
        let tunnel: Vec<(&String, &serde_json::Value)> = servers
            .iter()
            .filter(|(_, server)| server["listen"] == serde_json::json!([bind]))
            .collect();
        assert_eq!(tunnel.len(), 1, "one loopback tunnel server:\n{json:#}");
        let (_, tunnel) = tunnel[0];
        assert_eq!(
            tunnel["trusted_proxies"]["ranges"],
            serde_json::json!(["127.0.0.0/8", "::1/128"]),
            "{tunnel:#}"
        );
        assert_eq!(
            tunnel["client_ip_headers"],
            serde_json::json!(["CF-Connecting-IP", "X-Forwarded-For"]),
            "{tunnel:#}"
        );
        assert!(
            tunnel["trusted_proxies_strict"]
                .as_u64()
                .is_some_and(|v| v != 0),
            "{tunnel:#}"
        );
        // The scoped block replaces the global one, so it repeats the
        // timeouts; anything less would leave the tunnel listener boundless.
        assert_eq!(
            tunnel["read_header_timeout"],
            serde_json::json!(10_000_000_000u64),
            "{tunnel:#}"
        );
        assert_eq!(
            tunnel["idle_timeout"],
            serde_json::json!(120_000_000_000u64),
            "{tunnel:#}"
        );
        // Every Host routes: no Host matcher may pin the tunnel routes to
        // an address (the pre-bind render only routed `127.0.0.1`).
        let mut hosts = Vec::new();
        host_matchers(&tunnel["routes"], &mut hosts);
        assert!(hosts.is_empty(), "tunnel routes match hosts: {hosts:?}");
        // The public listeners keep no proxy trust, and nothing listens
        // on the tunnel port outside loopback.
        let loopback = format!("127.0.0.1:{port}");
        for (name, server) in servers {
            let listen = server["listen"].to_string();
            assert!(
                !listen.contains(&format!(":{port}")) || listen.contains(&loopback),
                "server {name} on a non-loopback tunnel port: {listen}"
            );
            if server["listen"] == serde_json::json!([":80"])
                || server["listen"] == serde_json::json!([":443"])
            {
                for key in [
                    "trusted_proxies",
                    "client_ip_headers",
                    "trusted_proxies_strict",
                ] {
                    assert_eq!(
                        server[key],
                        serde_json::Value::Null,
                        "server {name} leaks {key}"
                    );
                }
            }
        }
    }

    #[test]
    fn tunnel_listener_adapts_to_loopback_with_scoped_trust() {
        // String tests above pin the rendered Caddyfile; this one pins
        // what Caddy actually builds from it at the default bind.
        if adapt_gate().is_none() {
            return;
        }
        let mut cfg = prod_config();
        cfg.tunnel_ingress = true;
        let json = adapt_caddyfile(&cfg, "default");
        assert_tunnel_server(&json, &cfg.tunnel_edge_bind);
    }

    #[test]
    fn tunnel_site_follows_the_configured_bind() {
        // The one edge address: a custom `NOITE_TUNNEL_EDGE_UPSTREAM` moves
        // the Caddy site, its `bind` and the scoped `servers` block, so the
        // cloudflared target (same value) cannot miss the listener.
        let mut cfg = prod_config();
        cfg.tunnel_ingress = true;
        cfg.tunnel_edge_bind = "127.0.0.1:18091".into();
        let out = static_caddyfile(&cfg);
        assert!(out.contains("\tservers 127.0.0.1:18091 {"), "{out}");
        assert!(out.contains("http://:18091 {"), "{out}");
        assert!(out.contains("\tbind 127.0.0.1"), "{out}");
        assert!(
            !out.contains("127.0.0.1:8091"),
            "stale default bind:\n{out}"
        );
    }

    #[test]
    fn tunnel_listener_adapts_on_a_non_default_port() {
        // The adapt half of the bind move: the scoped trust and the
        // loopback-only listener land on the custom port too.
        if adapt_gate().is_none() {
            return;
        }
        let mut cfg = prod_config();
        cfg.tunnel_ingress = true;
        cfg.tunnel_edge_bind = "127.0.0.1:18091".into();
        let json = adapt_caddyfile(&cfg, "custom-port");
        assert_tunnel_server(&json, "127.0.0.1:18091");
    }

    #[test]
    fn external_ingress_guard_follows_dispatch_and_matches_only_control_routes() {
        // The generated routing outcome, not just the Caddyfile text: on the
        // loopback server the `edge_routes` dispatch runs first, then (in
        // `tailscale-only`) a static-404 guard whose expression names only
        // the `api`/`git` routes, then the fleet proxy. `grants` serves the
        // control routes through the same dispatch with no guard. No Host
        // matcher pins the server, so app wildcards and confirmed custom
        // hosts still dispatch through the table.
        if adapt_gate().is_none() {
            return;
        }
        for (mode, expect_guard) in [
            (PublicApiMode::TailscaleOnly, true),
            (PublicApiMode::GrantsViaTunnel, false),
        ] {
            let mut cfg = prod_config();
            cfg.external_ingress = true;
            cfg.tunnel_public_api = mode;
            let json = adapt_caddyfile(&cfg, &format!("external-{mode:?}"));
            assert_tunnel_server(&json, &cfg.tunnel_edge_bind);
            let server = json
                .pointer("/apps/http/servers")
                .and_then(|servers| servers.as_object())
                .and_then(|servers| {
                    servers.values().find(|server| {
                        server["listen"] == serde_json::json!([cfg.tunnel_edge_bind])
                    })
                })
                .unwrap_or_else(|| panic!("{mode:?}: no loopback server:\n{json:#}"));
            let mut routes = Vec::new();
            collect_route_objects(&server["routes"], &mut routes);
            // Direct handlers, not recursive: the outer subroute wrapper
            // contains every sibling and would otherwise match both.
            let dispatch = routes
                .iter()
                .position(|route| {
                    route["handle"].as_array().is_some_and(|handles| {
                        handles
                            .iter()
                            .any(|handle| handle["handler"] == "edge_routes")
                    })
                })
                .unwrap_or_else(|| panic!("{mode:?}: no edge_routes dispatch:\n{json:#}"));
            let guard = routes.iter().position(|route| {
                route["match"].as_array().is_some_and(|matchers| {
                    matchers.iter().any(|matcher| {
                        matcher["expression"]
                            .as_str()
                            .is_some_and(|expr| expr.contains("'api'"))
                    })
                })
            });
            if !expect_guard {
                assert!(
                    guard.is_none(),
                    "{mode:?}: grants mode must not render an api/git guard:\n{json:#}"
                );
                assert!(
                    routes
                        .iter()
                        .any(|route| json_has_handler(route, "reverse_proxy")),
                    "{mode:?}: fleet proxy must remain reachable:\n{json:#}"
                );
                continue;
            }
            let guard =
                guard.unwrap_or_else(|| panic!("{mode:?}: no api/git guard route:\n{json:#}"));
            assert!(
                guard > dispatch,
                "{mode:?}: guard must run after edge_routes sets the route:\n{json:#}"
            );
            let mut expressions = Vec::new();
            collect_expressions(routes[guard], &mut expressions);
            assert_eq!(
                expressions,
                ["{http.vars.edge_route} == 'api' || {http.vars.edge_route} == 'git'"],
                "{mode:?}: the guard must match only the control routes:\n{json:#}"
            );
            // A refusal the edge answers itself, never a proxy: the control
            // hosts cannot be reached through the tunnel even when the
            // external ingress maps one of them.
            assert!(
                json_has_handler(routes[guard], "static_response"),
                "{mode:?}: guard is not a static response:\n{json:#}"
            );
            assert!(
                !json_has_handler(routes[guard], "reverse_proxy"),
                "{mode:?}: guard proxies the control hosts:\n{json:#}"
            );
            // Tenant and custom hosts still dispatch: no Host matcher pins
            // the loopback server (every Host reaches edge_routes), and the
            // fleet proxy remains behind the guard.
            let mut hosts = Vec::new();
            host_matchers(&server["routes"], &mut hosts);
            assert!(
                hosts.is_empty(),
                "{mode:?}: a host matcher would pin dispatch: {hosts:?}"
            );
            assert!(
                routes
                    .iter()
                    .skip(guard)
                    .any(|route| json_has_handler(route, "reverse_proxy")),
                "{mode:?}: fleet proxy must remain reachable after the guard:\n{json:#}"
            );
        }
    }
}
