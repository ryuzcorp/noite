//! The edge route table: Caddy's config is static after boot, so app
//! lifecycle events push this table through Caddy's admin API instead of
//! rewriting the Caddyfile and POSTing /load (every reload drops in-flight
//! requests). The Go module in apps/edge/ (`http.handlers.edge_routes`) holds
//! the table and publishes `{http.vars.edge_route}` /
//! `{http.vars.edge_upstream}`; the static Caddyfile (also written here,
//! once at boot) branches on them with stock directives.
//!
//! This module mirrors apps/edge/table.go field for field; a test pins the wire
//! shape on both sides.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::db::{self, EnvironmentRoute};
use crate::edge::edge;
use crate::edge::preview_auth;
use crate::models::{App, AppDomain, AppLimit};

/// Caddy variable the Go edge sets when a route carries `void_access`; the
/// static Caddyfile branches its Void access `forward_auth` on it.
pub const VOID_ACCESS_VAR: &str = "edge_void_access";

fn is_zero(v: &u32) -> bool {
    *v == 0
}
fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// One host's edge behavior (mirrors `edge.Route` in apps/edge/table.go).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EdgeKind {
    Api,
    Git,
    Tenant,
    Custom,
    Env,
    EnvParked,
    Fallback,
    Deny,
    Report,
}

/// One host's edge behavior (mirrors `edge.Route`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeRoute {
    pub kind: EdgeKind,
    /// Noite project id of the validated route. The external authorization
    /// hook receives this, never a client-supplied id.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub upstream: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewrite: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub client_rpm: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_zone: String,
    /// Upload per-client zone for `PUT /void-upload/*` on an API route
    /// (mirrors `edge.Route.UploadRPM/UploadZone`). Zero/empty leaves the
    /// prefix on the API's own client budget.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub upload_rpm: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub upload_zone: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub app_rpm: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub app_zone: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asleep: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gated: bool,
    /// Project edge state (stack spec §4.5): `active` serves, `sleeping`
    /// wakes, the rest answer branded pages from the edge.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state: String,
    /// `true` marks the route unindexable (mirrors `edge.Route.NoIndex`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub noindex: bool,
    /// Monthly request cap with the runner-reported baseline and window
    /// (`edge.Route.MonthlyCap/MonthUsed/MonthWindow`).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub monthly_cap: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub month_used: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub month_window: String,
    /// Cookie isolation on this shared-domain route (never on custom).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub isolate: bool,
    /// One-time look-token hashes admitting a single request past a
    /// non-active state page (mirrors `edge.LookToken`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub look_tokens: Vec<EdgeLookToken>,
    /// Browser-telemetry tag injection + beacon hand-back switch
    /// (mirrors `edge.Route.BrowserTelemetry`): from the project's
    /// `project_browser_telemetry` row, absent = ON, so the wire carries
    /// it explicitly on serving routes. Parked/api/git/fallback/report/
    /// deny routes never set it (the Go edge refuses those shapes).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub browser_telemetry: bool,
    /// Preview environment id on live env routes (mirrors
    /// `edge.Route.EnvironmentID`): stamped on beacon hand-backs so
    /// previews record into their own scope.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub environment_id: String,
    /// Run the Void access gate (`forward_auth /v1/edge/void-access`) on
    /// this host (mirrors `edge.Route.VoidAccess`). Set for tenant and
    /// custom routes of Void projects (and any protected project): the
    /// runner decides per request, so changing protection needs no
    /// redeploy.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub void_access: bool,
    /// Project protection switch (mirrors `edge.Route.Protected`): the
    /// edge ISR cache bypasses a protected host so cached pages cannot
    /// evade the access gate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub protected: bool,
    /// Serving deployment's Void ISR policy (mirrors `edge.Route.ISR`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isr: Option<EdgeIsrPolicy>,
    /// Public preview marker for environment routes (mirrors
    /// `edge.Route.Public`): private previews send `private` on old-asset
    /// fallbacks so shared caches never retain them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub public: bool,
}

/// One route's Void ISR policy, extracted from the serving deployment's
/// manifest (mirrors `edge.ISRPolicy`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeIsrPolicy {
    pub deployment_id: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ssr: bool,
    #[serde(rename = "type", default, skip_serializing_if = "String::is_empty")]
    pub manifest_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revalidate: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revalidate_paths: Vec<EdgeIsrPatternTtl>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pages: Vec<EdgeIsrPage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_revalidate: Vec<EdgeIsrPatternTtl>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub query_allowlist: Vec<EdgeIsrAllowlist>,
}

/// One ordered page-table entry (mirrors `edge.ISRPage`). `revalidate: None`
/// is inherit-eligible; `Some(0)` is an explicit opt-out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeIsrPage {
    pub pattern: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revalidate: Option<u64>,
}

/// One ordered pattern -> TTL entry (mirrors `edge.ISRPatternTTL`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeIsrPatternTtl {
    pub pattern: String,
    pub ttl: u64,
}

/// One literal-pattern query allowlist entry (mirrors
/// `edge.ISRAllowlistEntry`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeIsrAllowlist {
    pub pattern: String,
    pub params: Vec<String>,
}

/// One one-time admission hash (mirrors `edge.LookToken`): the SHA-256
/// hex of a minted token, expiring at `expires` (unix seconds).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeLookToken {
    pub hash: String,
    pub expires: i64,
}

/// A suffix rule (mirrors `edge.Wildcard`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeWildcard {
    pub suffix: String,
    /// Nested (not flattened): the Go module decodes `{"suffix", "route"}`.
    pub route: EdgeRoute,
}

/// External edge-authorization hook config (mirrors `edge.Authz`). The
/// secret travels only in the runner-owned table file and the loopback
/// admin push, never in tenant env or a log line. The endpoint is a Unix
/// socket in a protected parent, never a TCP address.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeAuthWire {
    pub socket: String,
    pub secret: String,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cookies: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub challenge_path: String,
    /// Optional operator report path (strict subpath under the state
    /// prefix, distinct from the challenge). Empty leaves the table and
    /// routing unchanged.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub report_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_uid: Option<u32>,
}

impl std::fmt::Debug for EdgeAuthWire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeAuthWire")
            .field("socket", &"<redacted>")
            .field("secret", &"<redacted>")
            .field("timeout_ms", &self.timeout_ms)
            .field("cookies", &self.cookies)
            .field("challenge_path", &self.challenge_path)
            .field("report_path", &self.report_path)
            .field("owner_uid", &self.owner_uid)
            .finish()
    }
}

/// The whole pushed route table (mirrors `edge.Table`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeTable {
    pub generation: u64,
    pub exact: HashMap<String, EdgeRoute>,
    pub wildcards: Vec<EdgeWildcard>,
    /// Reserved path prefix the edge answers itself.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state_prefix: String,
    /// Cookie isolation prefix (`__Host-`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cookie_prefix: String,
    /// Runner loopback API upstream (`POST /v1/edge/beacon` hand-back).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_upstream: String,
    /// Runner loopback API upstream shared by the ISR background refresh
    /// (`/v1/edge/wake`, `/v1/edge/void-access`) and the hashed-asset
    /// fallback retry (`GET /v1/edge/asset-fallback`); always boot-configured.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub runner_upstream: String,
    /// Boot-random shared secret for edge-to-runner control calls
    /// (`/v1/edge/asset-fallback`, `/v1/edge/beacon`, `/v1/edge/wake`,
    /// `/v1/edge/void-access`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub edge_internal_secret: String,
    /// External authorization hook; absent leaves native routing unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authz: Option<EdgeAuthWire>,
}

/// Per-client zone rate, collapsed when the edge cannot tell clients apart
/// (mirrors the old `Zone::per_client`: behind a terminating proxy with no
/// trusted proxies every request arrives from the proxy).
fn per_client_rpm(cfg: &Config, rpm: u32) -> u32 {
    if cfg.edge_sees_clients() {
        rpm
    } else {
        0
    }
}

/// An app's effective limits: its own setting when it has one, else the
/// platform default (mirrors the old `app_zones`).
fn app_zones(cfg: &Config, app: &App, limits: &[AppLimit]) -> (u32, u32) {
    let own = limits.iter().find(|l| l.app_id == app.id);
    let pick = |own: Option<i64>, default: u32| {
        own.map_or(default, |v| u32::try_from(v.max(0)).unwrap_or(u32::MAX))
    };
    (
        per_client_rpm(
            cfg,
            pick(own.and_then(|l| l.client_rpm), cfg.edge.client_rpm),
        ),
        pick(own.and_then(|l| l.app_rpm), cfg.edge.app_rpm),
    )
}

/// Resolved inputs shared by every route of one app.
struct AppRoutes<'a> {
    cfg: &'a Config,
    app: &'a App,
    limits: &'a [AppLimit],
    /// `app_id -> edge state` (`project_state`; absent = `active`).
    states: &'a std::collections::HashMap<String, String>,
    /// `app_id -> edge policy` (`project_edge`; absent = defaults).
    policies: &'a std::collections::HashMap<String, crate::models::ProjectEdge>,
    /// `app_id -> live look tokens` (`look_tokens`; absent = none).
    tokens: &'a std::collections::HashMap<String, Vec<EdgeLookToken>>,
    /// `app_id -> browser-telemetry switch` (`project_browser_telemetry`;
    /// absent = ON).
    telemetry: &'a std::collections::HashMap<String, bool>,
    /// Project ids the Void access gate serves (Void projects, plus any
    /// project with protection switched on).
    void_access: bool,
    /// Project ids whose protection switch is on (`project_protection`).
    protected: &'a std::collections::HashSet<String>,
    /// `(app_id, source_ref) -> ISR policy` from the serving deployment's
    /// manifest (`deployment_target` + `void_deployment_meta`).
    isr: &'a HashMap<(String, String), EdgeIsrPolicy>,
}

/// The per-visitor zone name of a platform host. Platform zones live under
/// `platform:` and app zones under `app:<slug>:`, so no slug can name a
/// platform zone and share its per-visitor budget.
fn platform_client_zone(kind: &str) -> String {
    format!("platform:client:{kind}")
}

/// The zone name of an app's own limit: `client` (per visitor) or `all`
/// (across every visitor). Slugs are lowercase DNS labels, so the name can
/// never contain `:`, and the fixed prefix/suffix make it unique per app.
fn app_zone(slug: &str, scope: &str) -> String {
    format!("app:{slug}:{scope}")
}

// The project switch controls collection inside the cloud platform, not
// whether an ordinary installation cedes its application paths to us.
fn telemetry_ingress(cfg: &Config) -> bool {
    cfg.tenancy.is_cloud() && cfg.external_ingress && cfg.edge_auth.is_some()
}

#[allow(clippy::too_many_arguments)]
fn fleet_route(
    ctx: &AppRoutes,
    kind: EdgeKind,
    upstream: String,
    rewrite: Option<String>,
    asleep: bool,
    gated: bool,
    environment_id: &str,
    source_ref: &str,
) -> EdgeRoute {
    let (client_rpm, app_rpm) = app_zones(ctx.cfg, ctx.app, ctx.limits);
    let state = ctx
        .states
        .get(&ctx.app.id)
        .cloned()
        .unwrap_or_else(|| "active".to_string());
    let policy = ctx.policies.get(&ctx.app.id);
    let window = crate::db::current_month_window();
    let (monthly_cap, month_used, month_window) = match policy {
        Some(p) => {
            let cap = p.monthly_cap.map(|v| v.max(0) as u64).unwrap_or(0);
            if cap > 0 {
                let used = if p.month_window == window {
                    p.month_used.max(0) as u64
                } else {
                    0
                };
                (cap, used, window)
            } else {
                (0, 0, String::new())
            }
        }
        None => (0, 0, String::new()),
    };
    // Isolation is a shared-domain property: custom domains are their own
    // sites and never rewrite cookies.
    let isolate = ctx.cfg.cookie_isolation
        && matches!(kind, EdgeKind::Tenant | EdgeKind::Env | EdgeKind::EnvParked);
    // Telemetry rides serving pages only: tenant/custom/env. A parked
    // env answers the runner fallback page, so it never sets the flag
    // (and never an environment id) — the Go edge refuses both there.
    let browser_telemetry = telemetry_ingress(ctx.cfg)
        && matches!(kind, EdgeKind::Tenant | EdgeKind::Custom | EdgeKind::Env)
        && ctx.telemetry.get(&ctx.app.id).copied().unwrap_or(true);
    let environment_id = if kind == EdgeKind::Env {
        environment_id.to_string()
    } else {
        String::new()
    };
    let page_kind = matches!(kind, EdgeKind::Tenant | EdgeKind::Custom | EdgeKind::Env);
    EdgeRoute {
        kind,
        project_id: ctx.app.id.clone(),
        upstream,
        rewrite,
        client_rpm,
        client_zone: if client_rpm > 0 {
            app_zone(&ctx.app.slug, "client")
        } else {
            String::new()
        },
        upload_rpm: 0,
        upload_zone: String::new(),
        app_rpm,
        // Every admitted request is counted in this zone, limits or not:
        // the usage feed reads it. Enforcement reads the budgets, so a zone
        // alone never refuses anything.
        app_zone: app_zone(&ctx.app.slug, "all"),
        asleep: asleep || state == "sleeping",
        gated,
        state,
        noindex: policy.is_some_and(|p| p.index_policy == "noindex"),
        monthly_cap,
        month_used,
        month_window,
        isolate,
        look_tokens: ctx.tokens.get(&ctx.app.id).cloned().unwrap_or_default(),
        browser_telemetry,
        environment_id,
        // Protection covers the project's preview hosts too: Void's
        // platform Access gate fronts production and preview routes alike.
        void_access: ctx.void_access,
        protected: page_kind && ctx.protected.contains(&ctx.app.id),
        isr: if page_kind && !source_ref.is_empty() {
            ctx.isr
                .get(&(ctx.app.id.clone(), source_ref.to_string()))
                .cloned()
        } else {
            None
        },
        public: false,
    }
}

fn client_zoned(cfg: &Config, kind: EdgeKind, upstream: String, zone: &str, rpm: u32) -> EdgeRoute {
    let rpm = per_client_rpm(cfg, rpm);
    EdgeRoute {
        kind,
        project_id: String::new(),
        upstream,
        rewrite: None,
        client_rpm: rpm,
        client_zone: if rpm > 0 { zone.into() } else { String::new() },
        upload_rpm: 0,
        upload_zone: String::new(),
        app_rpm: 0,
        app_zone: String::new(),
        asleep: false,
        gated: false,
        state: String::new(),
        noindex: false,
        monthly_cap: 0,
        month_used: 0,
        month_window: String::new(),
        isolate: false,
        look_tokens: Vec::new(),
        browser_telemetry: false,
        environment_id: String::new(),
        void_access: false,
        protected: false,
        isr: None,
        public: false,
    }
}

fn fallback_route(cfg: &Config) -> EdgeRoute {
    EdgeRoute {
        rewrite: Some("/v1/edge/fallback".into()),
        ..client_zoned(
            cfg,
            EdgeKind::Fallback,
            cfg.caddy_api_upstream.clone(),
            &platform_client_zone("fallback"),
            cfg.edge.client_rpm,
        )
    }
}

/// A non-serving identity for a known host with no fleet route: it carries
/// only the project id the operator report path signs for. It never
/// proxies, wakes, gates or meters; the Go edge resolves every ordinary
/// request on it through the wildcard fallback it had before.
fn report_route(project_id: &str) -> EdgeRoute {
    EdgeRoute {
        kind: EdgeKind::Report,
        project_id: project_id.to_string(),
        upstream: String::new(),
        rewrite: None,
        client_rpm: 0,
        client_zone: String::new(),
        upload_rpm: 0,
        upload_zone: String::new(),
        app_rpm: 0,
        app_zone: String::new(),
        asleep: false,
        gated: false,
        state: String::new(),
        noindex: false,
        monthly_cap: 0,
        month_used: 0,
        month_window: String::new(),
        isolate: false,
        look_tokens: Vec::new(),
        browser_telemetry: false,
        environment_id: String::new(),
        void_access: false,
        protected: false,
        isr: None,
        public: false,
    }
}

/// Backfill a report-only identity only where normal route precedence left
/// the host unclaimed: the platform keeps its own hosts, and any existing
/// exact route (serving tenant, verified custom domain, preview) wins.
fn insert_report_route(
    exact: &mut HashMap<String, EdgeRoute>,
    platform: &HashMap<String, EdgeRoute>,
    host: String,
    route: EdgeRoute,
) {
    if platform.contains_key(&host) || exact.contains_key(&host) {
        return;
    }
    exact.insert(host, route);
}

/// Whether a known host may keep a report identity: an expired project
/// stays unrouted exactly as it is today.
fn report_eligible(states: &std::collections::HashMap<String, String>, app_id: &str) -> bool {
    states.get(app_id).is_none_or(|state| state != "expired")
}

/// Add report-only identities for app rows a deploy hold removed from the
/// push. The held hosts are still known (tenant and verified custom), so
/// their report path stays attributable while ordinary requests keep
/// resolving through the edge fallback. Expired projects stay unrouted,
/// platform hosts and existing routes keep precedence, and an unset report
/// path changes nothing.
pub(crate) fn add_held_report_identities(
    cfg: &Config,
    table: &mut EdgeTable,
    held_apps: &[(String, String)],
    domains: &[AppDomain],
    states: &std::collections::HashMap<String, String>,
) {
    if held_apps.is_empty()
        || !cfg
            .edge_auth
            .as_ref()
            .is_some_and(|a| !a.report_path.is_empty())
    {
        return;
    }
    let platform: HashMap<String, EdgeRoute> = platform_routes(cfg).into_iter().collect();
    for base in cfg.tenant_bases() {
        for (app_id, slug) in held_apps {
            if !report_eligible(states, app_id) {
                continue;
            }
            insert_report_route(
                &mut table.exact,
                &platform,
                format!("{slug}.{base}").to_lowercase(),
                report_route(app_id),
            );
        }
    }
    for domain in domains {
        if !domain.is_verified() {
            continue;
        }
        let Some((app_id, _)) = held_apps.iter().find(|entry| entry.0 == domain.app_id) else {
            continue;
        };
        if !report_eligible(states, app_id) {
            continue;
        }
        insert_report_route(
            &mut table.exact,
            &platform,
            domain.hostname.to_lowercase(),
            report_route(app_id),
        );
    }
}

/// Whether an app serves traffic on its own hosts (mirrors the old
/// tenant-site gate: stopped or never-deployed apps fall through to the
/// wildcard fallback page instead of a dead upstream).
fn serves(app: &App) -> bool {
    app.listen_port.is_some() && !app.is_stopped() && app.is_deployed()
}

fn upstream(cfg: &Config, port: i64) -> String {
    format!("{}:{port}", cfg.caddy_upstream_host)
}

/// Every hostname the platform itself routes, with its route: the API and
/// Git hosts under every tenant base (Farol serves no local control UI, so
/// the bare base and any extra host fall through to the fallback page).
/// The route table inserts this list before any app route, and
/// `lifecycle::slug_ok` refuses a slug whose tenant host lands on one — so
/// the reservation and the table share one set and cannot drift.
pub fn platform_routes(cfg: &Config) -> Vec<(String, EdgeRoute)> {
    let mut out: Vec<(String, EdgeRoute)> = Vec::new();
    for base in cfg.tenant_bases() {
        let upload_rpm = per_client_rpm(cfg, cfg.edge.upload_rpm);
        let mut api = client_zoned(
            cfg,
            EdgeKind::Api,
            cfg.caddy_api_upstream.clone(),
            &platform_client_zone("api"),
            cfg.edge.client_rpm,
        );
        api.upload_rpm = upload_rpm;
        api.upload_zone = if upload_rpm > 0 {
            platform_client_zone("upload")
        } else {
            String::new()
        };
        out.push((format!("api.{base}").to_lowercase(), api));
        out.push((
            format!("git.{base}").to_lowercase(),
            EdgeRoute {
                rewrite: Some("/v1/git{uri}".into()),
                ..client_zoned(
                    cfg,
                    EdgeKind::Git,
                    cfg.caddy_api_upstream.clone(),
                    &platform_client_zone("git"),
                    cfg.edge.git_rpm,
                )
            },
        ));
        // Noite ID (`id.<base>`): the per-instance passkey IdP + OIDC
        // provider. A plain API-shaped proxy to the runner; `slug_ok`
        // derives its reservation from this same table.
        out.push((
            format!("id.{base}").to_lowercase(),
            client_zoned(
                cfg,
                EdgeKind::Api,
                cfg.caddy_api_upstream.clone(),
                &platform_client_zone("id"),
                cfg.edge.client_rpm,
            ),
        ));
    }
    out
}

/// Whether a dropped host should be warned about now: once per host per
/// process. `build_table` runs on every reconcile tick, and a colliding app
/// row keeps existing, so warning unconditionally would log every 5 s.
fn first_drop_warning(host: &str) -> bool {
    static WARNED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    WARNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(host.to_string())
}

/// Insert an app-owned route unless the host is a platform host. A collision
/// means a slug (or a custom claim) spells a platform hostname: the platform
/// keeps the host, the tenant loses that route but keeps its row.
fn insert_app_route(
    exact: &mut HashMap<String, EdgeRoute>,
    platform: &HashMap<String, EdgeRoute>,
    host: String,
    route: EdgeRoute,
    source: &'static str,
) {
    if let Some(owned) = platform.get(&host) {
        if first_drop_warning(&host) {
            tracing::warn!(
                %host,
                source,
                platform = ?owned.kind,
                "app route dropped: the host belongs to the platform"
            );
        }
        return;
    }
    exact.insert(host, route);
}

/// Insert an environment route unless the host is taken: platform hosts
/// first (same drop-and-warn as tenant routes above), then tenant and custom
/// hosts. An environment flat host is a single computed label, so a tenant
/// slug (or a verified custom claim) spelling it keeps serving the tenant —
/// the preview keeps its row but loses that host, logged like the platform
/// collisions.
fn insert_env_route(
    exact: &mut HashMap<String, EdgeRoute>,
    platform: &HashMap<String, EdgeRoute>,
    reserved: &HashMap<String, EdgeRoute>,
    host: String,
    route: EdgeRoute,
    source: &'static str,
) {
    if let Some(owned) = platform.get(&host) {
        if first_drop_warning(&host) {
            tracing::warn!(
                %host,
                source,
                platform = ?owned.kind,
                "app route dropped: the host belongs to the platform"
            );
        }
        return;
    }
    if let Some(owned) = reserved.get(&host) {
        if first_drop_warning(&host) {
            tracing::warn!(
                %host,
                source,
                owner = ?owned.kind,
                "environment route dropped: the host belongs to a tenant or custom domain"
            );
        }
        return;
    }
    exact.insert(host, route);
}

/// Build the route table from the same DB rows `rewrite_caddy` rendered.
/// `states` maps `app_id` to its edge state (`project_state`; absent is
/// `active`); `policies` maps `app_id` to its edge policy (`project_edge`).
/// The table inputs ride as one argument each (all borrowed DB rows and
/// maps); a context struct would only obfuscate the two call sites.
#[allow(clippy::too_many_arguments)]
pub fn build_table_with(
    cfg: &Config,
    apps: &[App],
    domains: &[AppDomain],
    limits: &[AppLimit],
    envs: &[EnvironmentRoute],
    states: &std::collections::HashMap<String, String>,
    policies: &std::collections::HashMap<String, crate::models::ProjectEdge>,
    tokens: &std::collections::HashMap<String, Vec<EdgeLookToken>>,
    telemetry: &std::collections::HashMap<String, bool>,
    void_access: &std::collections::HashSet<String>,
    protected: &std::collections::HashSet<String>,
    isr: &HashMap<(String, String), EdgeIsrPolicy>,
) -> EdgeTable {
    // First-wins: `platform_routes` are inserted before any app route, so a
    // tenant slug or custom claim that spells one is dropped below instead
    // of shadowing the API/Git backend.
    let mut exact: HashMap<String, EdgeRoute> = HashMap::new();
    for (host, route) in platform_routes(cfg) {
        exact.entry(host).or_insert(route);
    }
    // Platform routes win every host collision below: a tenant slug or a
    // custom claim that spells one of these hosts is dropped (warned), never
    // allowed to overwrite the API/Git backend.
    let platform = exact.clone();
    let mut wildcards = Vec::new();
    // Tenants serve under every DNS base; custom domains when verified.
    for base in cfg.tenant_bases() {
        for app in apps {
            let Some(port) = app.listen_port else {
                continue;
            };
            if !serves(app) {
                continue;
            }
            let ctx = AppRoutes {
                cfg,
                app,
                limits,
                states,
                policies,
                tokens,
                telemetry,
                void_access: void_access.contains(&app.id),
                protected,
                isr,
            };
            insert_app_route(
                &mut exact,
                &platform,
                format!("{}.{}", app.slug, base).to_lowercase(),
                fleet_route(
                    &ctx,
                    EdgeKind::Tenant,
                    upstream(cfg, port),
                    None,
                    app.is_asleep(),
                    false,
                    "",
                    "production",
                ),
                "tenant",
            );
        }
    }
    for domain in domains {
        if !domain.is_verified() {
            continue;
        }
        let Some(app) = apps.iter().find(|a| a.id == domain.app_id) else {
            continue;
        };
        let Some(port) = app.listen_port else {
            continue;
        };
        if !serves(app) {
            continue;
        }
        let ctx = AppRoutes {
            cfg,
            app,
            limits,
            states,
            policies,
            tokens,
            telemetry,
            void_access: void_access.contains(&app.id),
            protected,
            isr,
        };
        insert_app_route(
            &mut exact,
            &platform,
            domain.hostname.to_lowercase(),
            fleet_route(
                &ctx,
                EdgeKind::Custom,
                upstream(cfg, port),
                None,
                app.is_asleep(),
                false,
                "",
                "production",
            ),
            "custom domain",
        );
    }
    // Tenant and custom routes win every host collision below: an
    // environment label (or its computed flat host) that spells a serving
    // tenant or a verified custom hostname loses the host but keeps its row.
    let reserved = exact.clone();
    // Environment hosts, under every tenant base.
    for base in cfg.tenant_bases() {
        for env in envs {
            let Some(app) = apps.iter().find(|a| a.id == env.app_id) else {
                continue;
            };
            let host = format!("{}.{}.{base}", env.label, app.slug).to_lowercase();
            // Flat single-label preview hostname (stack spec §5.3), canonical
            // for previews: resolved by exact lookup, so a hyphenated slug
            // can never collide with another target's hash. It is published
            // beside the legacy two-level host for *every* environment — a
            // row that is not live yet still answers the runner's page, so
            // the hostname a preview URL is handed from creation onward is
            // never left to the base wildcard.
            let flat =
                preview_auth::flat_preview_hostname(&app.slug, &env.app_id, &env.git_ref, &base);
            let ctx = AppRoutes {
                cfg,
                app,
                limits,
                states,
                policies,
                tokens,
                telemetry,
                void_access: void_access.contains(&app.id),
                protected,
                isr,
            };
            let mut route = if edge::env_live(env) {
                // A gate that admits an asleep environment wakes it, so a
                // gated site needs no separate wake hop (and an
                // unauthenticated visitor never spawns a fleet).
                // With the external hook configured, cloud previews use
                // that authority instead of Noite's (unavailable over
                // tenant ingress) human passkey gate.
                let gated = !env.public && cfg.edge_auth.is_none();
                let asleep = !gated && env.asleep_since.is_some();
                // A live environment with no fleet port yet keeps its host
                // but answers the runner's page (matches the old parked
                // branch, which proxied the api upstream).
                let (kind, up, rewrite) = match env.listen_port {
                    Some(port) => (EdgeKind::Env, upstream(cfg, port), None),
                    None => (
                        EdgeKind::EnvParked,
                        cfg.caddy_api_upstream.clone(),
                        Some("/v1/edge/fallback".into()),
                    ),
                };
                let source_ref = if kind == EdgeKind::Env {
                    env.git_ref.as_str()
                } else {
                    ""
                };
                fleet_route(&ctx, kind, up, rewrite, asleep, gated, &env.id, source_ref)
            } else {
                fleet_route(
                    &ctx,
                    EdgeKind::EnvParked,
                    cfg.caddy_api_upstream.clone(),
                    Some("/v1/edge/fallback".into()),
                    false,
                    false,
                    &env.id,
                    "",
                )
            };
            route.public = env.public;
            insert_env_route(
                &mut exact,
                &platform,
                &reserved,
                host,
                route.clone(),
                "environment",
            );
            insert_env_route(
                &mut exact,
                &platform,
                &reserved,
                flat,
                route,
                "environment-flat",
            );
        }
        // Every label under an app that owns an environment answers the
        // runner's page (a deleted environment, a typo), like the tenant
        // wildcard. Unknown hosts land on the fallback page.
        for app in apps {
            if envs.iter().any(|env| env.app_id == app.id) {
                wildcards.push(EdgeWildcard {
                    suffix: format!(".{}.{base}", app.slug).to_lowercase(),
                    route: fallback_route(cfg),
                });
            }
        }
        wildcards.push(EdgeWildcard {
            suffix: format!(".{base}").to_lowercase(),
            route: fallback_route(cfg),
        });
    }
    // With the operator report path armed, a host the platform knows but
    // has no fleet route for (pre-first-deploy, stopped, undeployed) keeps
    // an exact identity so its report GET/POST reaches the product
    // authority. It is inserted last: platform hosts and every normal route
    // keep precedence, and every ordinary request on the identity resolves
    // through the same wildcard fallback as before. Disabled leaves the
    // generated table byte-identical.
    if cfg
        .edge_auth
        .as_ref()
        .is_some_and(|a| !a.report_path.is_empty())
    {
        for base in cfg.tenant_bases() {
            for app in apps {
                if !report_eligible(states, &app.id) {
                    continue;
                }
                insert_report_route(
                    &mut exact,
                    &platform,
                    format!("{}.{}", app.slug, base).to_lowercase(),
                    report_route(&app.id),
                );
            }
        }
        for domain in domains {
            if !domain.is_verified() {
                continue;
            }
            let Some(app) = apps.iter().find(|a| a.id == domain.app_id) else {
                continue;
            };
            if !report_eligible(states, &app.id) {
                continue;
            }
            insert_report_route(
                &mut exact,
                &platform,
                domain.hostname.to_lowercase(),
                report_route(&app.id),
            );
        }
    }
    EdgeTable {
        generation: 0,
        exact,
        wildcards,
        state_prefix: cfg.state_path_prefix.clone(),
        cookie_prefix: cfg.cookie_prefix.clone(),
        api_upstream: if telemetry_ingress(cfg) {
            cfg.caddy_api_upstream.clone()
        } else {
            String::new()
        },
        runner_upstream: cfg.caddy_api_upstream.clone(),
        edge_internal_secret: cfg.edge_internal_secret.clone(),
        authz: cfg.edge_auth.as_ref().map(|a| EdgeAuthWire {
            socket: a.socket.clone(),
            secret: a.secret.clone(),
            timeout_ms: a.timeout_ms,
            cookies: a.cookies.clone(),
            challenge_path: a.challenge_path.clone(),
            report_path: a.report_path.clone(),
            owner_uid: a.owner_uid,
        }),
    }
}

/// [`build_table_with`] with no edge states or policies: every project
/// serves with defaults. Tests use this; production passes the DB rows.
#[cfg(test)]
pub fn build_table(
    cfg: &Config,
    apps: &[App],
    domains: &[AppDomain],
    limits: &[AppLimit],
    envs: &[EnvironmentRoute],
) -> EdgeTable {
    build_table_with(
        cfg,
        apps,
        domains,
        limits,
        envs,
        &std::collections::HashMap::new(),
        &std::collections::HashMap::new(),
        &std::collections::HashMap::new(),
        &std::collections::HashMap::new(),
        &std::collections::HashSet::new(),
        &std::collections::HashSet::new(),
        &HashMap::new(),
    )
}

fn push_note(ok: bool, detail: String) {
    crate::edge::caddy::admin_note(ok, detail);
}

/// What the live push to Caddy observed. The table file is already written
/// either way, and a (re)starting Caddy boots from that file.
#[derive(Debug, PartialEq, Eq)]
pub enum Pushed {
    /// The edge serves this table now.
    Accepted,
    /// The admin API did not answer (Caddy booting or restarting): it loads
    /// the file, which already holds this table, when it comes up.
    Unreachable,
    /// The admin API answered and refused the table: the running edge keeps
    /// its previous one until a later push is accepted.
    Rejected(String),
}

/// Shared admin-API client. The reconcile tick probes the edge before every
/// push, so keep-alive matters: a fresh client per tick allocated a pool and
/// a connector for a request that is usually a few bytes over loopback.
static ADMIN_CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder()
        // The admin URL is loopback and the body can carry the hook
        // secret: an environment proxy must never see it.
        .no_proxy()
        .build()
        .expect("admin client")
});

fn admin_url(cfg: &Config) -> String {
    format!("{}/edge/routes", cfg.caddy_admin_url.trim_end_matches('/'))
}

/// The generation the edge currently serves. `None` means the admin API did
/// not answer with a table (Caddy booting or restarting, or the module not
/// registered yet), so the caller must treat the live state as unknown and
/// push. This is the edge's own report, never a flag the runner remembers:
/// a Caddy that lost its table (a fresh process, a wiped state) reports the
/// generation it really serves instead of one the runner once pushed.
async fn served_generation(cfg: &Config) -> Option<u64> {
    #[derive(Deserialize)]
    struct Live {
        generation: u64,
    }
    let resp = ADMIN_CLIENT
        .get(admin_url(cfg))
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Live>().await.ok().map(|live| live.generation)
}

/// The edge reports the generation it serves, not the content it installed,
/// and `install` deliberately applies an equal generation with different
/// routes as a correction (a lifecycle write, an operator's `curl`). So a
/// matching generation does not prove the content matches, and an unchanged
/// table is still POSTed once per interval: 12 pushes an hour instead of the
/// 720 the every-tick push did. Keyed by routes file so tests (and any future
/// second table) do not share the clock.
static LAST_FULL_PUSH: std::sync::LazyLock<std::sync::Mutex<HashMap<String, std::time::Instant>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// The safety re-push interval: the longest a same-generation correction can
/// stay live unnoticed by the reconcile tick.
const FULL_PUSH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5 * 60);

fn full_push_due(cfg: &Config) -> bool {
    let seen = LAST_FULL_PUSH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    seen.get(&cfg.routes_path)
        .is_none_or(|at| at.elapsed() >= FULL_PUSH_INTERVAL)
}

fn record_full_push(cfg: &Config) {
    LAST_FULL_PUSH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(cfg.routes_path.clone(), std::time::Instant::now());
}

/// Push the table to Caddy's admin API (loopback-only). Lifecycle callers
/// and the reconcile tick only warn on a refusal (the next tick re-pushes);
/// a deploy must not report success on one (see
/// `deploy::publish_guarded_route`).
async fn push_live(cfg: &Config, table: &EdgeTable) -> Pushed {
    match ADMIN_CLIENT
        .post(admin_url(cfg))
        .json(table)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            push_note(true, String::new());
            Pushed::Accepted
        }
        Ok(resp) => {
            let code = resp.status();
            let body = resp.text().await.unwrap_or_default();
            let tail = body.chars().take(300).collect::<String>();
            let detail = format!("caddy /edge/routes {code}: {tail}");
            push_note(false, detail.clone());
            tracing::warn!(%code, body = %tail, "edge table push rejected");
            Pushed::Rejected(detail)
        }
        Err(e) => {
            tracing::debug!(error = %e, "edge admin not reachable yet");
            Pushed::Unreachable
        }
    }
}

/// Purge one project's ISR edge entries through Caddy's loopback admin API
/// (`POST /edge/isr/purge`). `all` clears every deployment/host entry for the
/// project; otherwise only the normalized paths. Returns the edge-reported
/// purged entry count.
pub async fn purge_edge_isr(
    cfg: &Config,
    project_id: &str,
    all: bool,
    paths: &[String],
) -> anyhow::Result<usize> {
    #[derive(Deserialize)]
    struct PurgeOut {
        #[serde(default)]
        purged: usize,
    }
    let url = format!(
        "{}/edge/isr/purge",
        cfg.caddy_admin_url.trim_end_matches('/')
    );
    let payload = serde_json::json!({
        "project_id": project_id,
        "all": all,
        "paths": paths,
    });
    let resp = ADMIN_CLIENT
        .post(&url)
        .json(&payload)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let tail: String = body.chars().take(200).collect();
        anyhow::bail!("caddy /edge/isr/purge {status}: {tail}");
    }
    let out: PurgeOut = resp.json().await.unwrap_or(PurgeOut { purged: 0 });
    Ok(out.purged)
}

/// Build the table from the DB, write the file atomically when it changed,
/// and push it live. Every app lifecycle event calls this immediately; the
/// reconcile tick calls it too as the self-healing backstop.
///
/// Only a changed table is POSTed. When the build equals the file the edge
/// already loaded, the runner asks the edge which generation it serves (a
/// tiny loopback GET) and skips the full-table POST when they match. That
/// probe is also what makes a Caddy restart self-healing without a blind
/// periodic re-push: a process that lost the table reports generation 0 (or
/// an unreachable admin API), so the next tick pushes again. A refused or
/// unanswered push leaves the edge on the old generation, so the next tick's
/// probe differs and retries it.
///
/// The probe reports the generation, not the routes, and the edge applies an
/// equal generation with different routes as a correction, so the skip is
/// bounded: one full POST per `FULL_PUSH_INTERVAL` (5 min) still goes out
/// even when the generation matches. That keeps an equal-generation
/// correction landing within minutes at 12 pushes an hour, instead of 720.
/// Serializes concurrent pushes: two lifecycle events at once must not
/// interleave build → write → push, or an older table lands last until the
/// next tick (the module also rejects older generations with a 409, and the
/// generation counter is monotonic across restarts because it is persisted
/// in the table file).
static PUSH_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// A deploy target whose routes stay out of the pushed table while a deploy
/// holds it: production names its app id, an environment its environment
/// id. The set is in-memory and process-local — a restart drops every hold,
/// and the next tick rebuilds the table from the DB rows, so a hold can
/// never strand a route past a restart. Ticks filter through
/// [`push_routes_inner`], so a held target stays unrouted (its hosts answer
/// the edge fallback's 503 Starting) until the deploy releases it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum HeldTarget {
    App(String),
    Env(String),
}

/// The currently held targets. A plain mutex: every critical section is
/// brief and never held across await (the same shape as PUSH_LOCK's guard
/// split — here the data itself is the whole section).
static HELD_TARGETS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<HeldTarget>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Drop held targets from the rows a table builds from: the held target's
/// hosts fall through to the edge fallback (503 Starting for a deployed
/// target) instead of proxying to its fleet. Custom domains resolve through
/// their app row, so excluding the app excludes its domains too.
fn apply_hold(
    apps: &mut Vec<App>,
    envs: &mut Vec<EnvironmentRoute>,
    held: &std::collections::HashSet<HeldTarget>,
) {
    if held.is_empty() {
        return;
    }
    apps.retain(|app| !held.contains(&HeldTarget::App(app.id.clone())));
    envs.retain(|env| !held.contains(&HeldTarget::Env(env.id.clone())));
}

/// Insert one held target. Idempotent: holding twice releases once.
pub(crate) fn hold_target(target: HeldTarget) {
    HELD_TARGETS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(target);
}

/// Release one held target. Idempotent: releasing a target no deploy holds
/// is a no-op.
pub(crate) fn release_target(target: &HeldTarget) {
    HELD_TARGETS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(target);
}

/// A deploy's route hold: inserts on creation, removes on drop unless
/// [`RouteHold::release`] ran first. The drop only removes the set entry —
/// it cannot push — so the deploy's own paths push explicitly after
/// releasing; the drop is the backstop for an unexpected early return (the
/// next tick then rebuilds the table with the route restored).
pub(crate) struct RouteHold {
    target: Option<HeldTarget>,
}

impl RouteHold {
    pub(crate) fn hold(target: HeldTarget) -> Self {
        hold_target(target.clone());
        Self {
            target: Some(target),
        }
    }

    /// Release the hold without pushing: the caller pushes next, so the
    /// restored route reaches the edge in the same step.
    pub(crate) fn release(&mut self) {
        if let Some(target) = self.target.take() {
            release_target(&target);
        }
    }
    /// Keep the memory hold past this guard's drop: disarms the drop without
    /// releasing, so the route stays 503 until a redeploy or a restart. For
    /// a diverted abort whose reactivate failed — releasing would serve the
    /// new, unmigrated generation.
    pub(crate) fn keep(&mut self) {
        let _ = self.target.take();
    }
}

impl Drop for RouteHold {
    fn drop(&mut self) {
        if let Some(target) = self.target.take() {
            release_target(&target);
        }
    }
}

/// Write the table through a same-directory temp file created owner-only
/// from the first byte, then rename atomically. The table carries the hook
/// secret, so there is no world-readable write→chmod window for a co-tenant
/// to race; `harden_routes_file` still tightens a pre-existing file.
async fn write_routes_file_atomic(path: &Path, next: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp).await?;
    // `create` mode only applies when the temp file is new. A leftover
    // 0644 temp from an interrupted write must be tightened on the open
    // descriptor before any secret byte is written, so the write→chmod
    // window disappears even for that case.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .await?;
    }
    {
        use tokio::io::AsyncWriteExt;
        file.write_all(next.as_bytes()).await?;
        file.sync_all().await?;
    }
    drop(file);
    tokio::fs::rename(&tmp, path).await
}

/// Fold a fresh build onto the previous file state: keep the old generation
/// when nothing changed (and skip the write), else bump it.
/// The table can carry the hook secret, so the Caddy module's file is
/// owner-only. Best-effort: the file lives under `/data` in the runner's
/// container, and a filesystem without POSIX modes keeps working.
async fn harden_routes_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) =
            tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await
        {
            tracing::warn!(path = %path.display(), error = %e, "edge routes file permissions not tightened");
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn apply_table(prev: Option<&EdgeTable>, mut fresh: EdgeTable) -> (EdgeTable, bool) {
    match prev {
        Some(prev)
            if prev.exact == fresh.exact
                && prev.wildcards == fresh.wildcards
                && prev.state_prefix == fresh.state_prefix
                && prev.cookie_prefix == fresh.cookie_prefix
                && prev.api_upstream == fresh.api_upstream
                && prev.runner_upstream == fresh.runner_upstream
                && prev.edge_internal_secret == fresh.edge_internal_secret
                && prev.authz == fresh.authz =>
        {
            fresh.generation = prev.generation;
            (fresh, false)
        }
        Some(prev) => {
            fresh.generation = prev.generation + 1;
            (fresh, true)
        }
        None => {
            fresh.generation = 1;
            (fresh, true)
        }
    }
}

/// The manifest subset the edge ISR policy needs, deserialized with ordered
/// maps so `pathRevalidate` and `revalidateQueryAllowlist` keep first-match
/// order exactly as the Void manifest wrote them.
#[derive(Default)]
struct OrderedIsrTtls(Vec<(String, u64)>);

impl<'de> Deserialize<'de> for OrderedIsrTtls {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = OrderedIsrTtls;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object of numbers")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut out = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, u64>()? {
                    out.push((key, value));
                }
                Ok(OrderedIsrTtls(out))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

#[derive(Default)]
struct OrderedIsrAllowlist(Vec<(String, Vec<String>)>);

impl<'de> Deserialize<'de> for OrderedIsrAllowlist {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = OrderedIsrAllowlist;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object of string arrays")
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut out = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, Vec<String>>()? {
                    out.push((key, value));
                }
                Ok(OrderedIsrAllowlist(out))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

enum IsrRevalidate {
    Number(u64),
    Paths(OrderedIsrTtls),
}

impl<'de> Deserialize<'de> for IsrRevalidate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = IsrRevalidate;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a number or an object of numbers")
            }
            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(IsrRevalidate::Number(value))
            }
            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                OrderedIsrTtls::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(IsrRevalidate::Paths)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Deserialize)]
struct IsrManifestPage {
    pattern: String,
    #[serde(default)]
    revalidate: Option<u64>,
}

#[derive(Deserialize, Default)]
struct IsrManifestScan {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    framework: Option<String>,
    #[serde(default)]
    ssr: bool,
    #[serde(default)]
    revalidate: Option<IsrRevalidate>,
    #[serde(default)]
    pages: Option<Vec<IsrManifestPage>>,
    #[serde(rename = "pathRevalidate", default)]
    path_revalidate: Option<OrderedIsrTtls>,
    #[serde(rename = "revalidateQueryAllowlist", default)]
    query_allowlist: Option<OrderedIsrAllowlist>,
}

/// Extract the route ISR policy from one serving deployment's manifest. None
/// when the manifest does not declare SSR ISR (`ssr` true plus a revalidate
/// config or a page table).
fn isr_policy_from_manifest(deployment_id: &str, manifest_json: &str) -> Option<EdgeIsrPolicy> {
    let scan: IsrManifestScan = serde_json::from_str(manifest_json).ok()?;
    if !scan.ssr {
        return None;
    }
    let pages: Vec<EdgeIsrPage> = scan
        .pages
        .unwrap_or_default()
        .into_iter()
        .map(|page| EdgeIsrPage {
            pattern: page.pattern,
            revalidate: page.revalidate,
        })
        .collect();
    let (revalidate, revalidate_paths) = match scan.revalidate {
        Some(IsrRevalidate::Number(n)) => (if n > 0 { Some(n) } else { None }, Vec::new()),
        Some(IsrRevalidate::Paths(OrderedIsrTtls(entries))) => (
            None,
            entries
                .into_iter()
                .map(|(pattern, ttl)| EdgeIsrPatternTtl { pattern, ttl })
                .collect(),
        ),
        None => (None, Vec::new()),
    };
    if revalidate.is_none() && revalidate_paths.is_empty() && pages.is_empty() {
        return None;
    }
    let manifest_type = scan
        .kind
        .or_else(|| scan.framework.map(|_| "framework".to_string()))
        .unwrap_or_else(|| "void".to_string());
    Some(EdgeIsrPolicy {
        deployment_id: deployment_id.to_string(),
        ssr: true,
        manifest_type,
        revalidate,
        revalidate_paths,
        pages,
        path_revalidate: scan
            .path_revalidate
            .unwrap_or_default()
            .0
            .into_iter()
            .map(|(pattern, ttl)| EdgeIsrPatternTtl { pattern, ttl })
            .collect(),
        query_allowlist: scan
            .query_allowlist
            .unwrap_or_default()
            .0
            .into_iter()
            .map(|(pattern, params)| EdgeIsrAllowlist { pattern, params })
            .collect(),
    })
}

/// `(app_id, source_ref) -> ISR policy` for every target with a serving Void
/// deployment. Missing target/meta tables (unit-test pools before the boot
/// schema apply) read as no policies.
async fn serving_isr_policies(
    pool: &sqlx::SqlitePool,
) -> anyhow::Result<HashMap<(String, String), EdgeIsrPolicy>> {
    let tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' \
         AND name IN ('deployment_target', 'void_deployment_meta')",
    )
    .fetch_one(pool)
    .await?;
    if tables < 2 {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT t.app_id, t.source_ref, t.serving_deployment_id, m.manifest_json \
         FROM deployment_target t \
         JOIN void_deployment_meta m ON m.deployment_id = t.serving_deployment_id \
         WHERE t.serving_deployment_id IS NOT NULL AND t.serving_deployment_id != ''",
    )
    .fetch_all(pool)
    .await?;
    let mut out = HashMap::new();
    for (app_id, source_ref, deployment_id, manifest_json) in rows {
        if let Some(policy) = isr_policy_from_manifest(&deployment_id, &manifest_json) {
            out.insert((app_id, source_ref), policy);
        }
    }
    Ok(out)
}

pub async fn push_routes(pool: &sqlx::SqlitePool, cfg: &Config) -> anyhow::Result<Pushed> {
    let _held = PUSH_LOCK.lock().await;
    push_routes_inner(pool, cfg).await
}

/// What one generation-guarded publish did.
#[derive(Debug, PartialEq, Eq)]
pub enum CommittedPublish {
    /// The committed serving state was still current: the legacy mark ran
    /// and the table was pushed (or the edge was unreachable and loads the
    /// written file when it comes up).
    Published(Pushed),
    /// The target moved on before the push: nothing was marked or pushed,
    /// so the newer generation's route cannot be clobbered.
    RefusedStale { expected: i64, current: i64 },
    /// The target holds no committed serving state: nothing to publish.
    Unrouted,
}

/// Publish exactly the committed serving state: re-read
/// [`crate::deployment_target::store::routable_state`] under the push
/// lock, refuse a generation that already moved on, apply the legacy
/// liveness mark (which is what the pushed table is built from), then
/// push. Guard, mark, and push are one critical section, so a back-to-back
/// activation cannot land its route underneath a newer one. A refusal
/// changes no committed state and pushes nothing.
pub async fn publish_committed_target(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    target_id: &str,
    expected_generation: i64,
    mark: MarkLive,
) -> anyhow::Result<CommittedPublish> {
    let _held = PUSH_LOCK.lock().await;
    let state = crate::deployment_target::store::routable_state(pool, target_id).await?;
    let Some(state) = state else {
        return Ok(CommittedPublish::Unrouted);
    };
    if state.current_generation != expected_generation {
        return Ok(CommittedPublish::RefusedStale {
            expected: expected_generation,
            current: state.current_generation,
        });
    }
    db::mark_deploy_live(
        pool,
        &mark.app_id,
        mark.environment_id.as_deref(),
        &mark.sha,
    )
    .await?;
    Ok(CommittedPublish::Published(
        push_routes_inner(pool, cfg).await?,
    ))
}

/// The legacy liveness mark the guarded publish applies between its
/// generation check and its push: the pushed table is built from these
/// rows, so the mark must land in the same critical section. Owned
/// (rather than a callback) so the future carries no borrowed state.
#[derive(Debug, Clone)]
pub struct MarkLive {
    pub app_id: String,
    pub environment_id: Option<String>,
    pub sha: String,
}

async fn push_routes_inner(pool: &sqlx::SqlitePool, cfg: &Config) -> anyhow::Result<Pushed> {
    // Every read propagates: a transient DB error (SQLITE_BUSY) must keep
    // the previous table serving, never push a table with silently
    // dropped domains, limits or environments.
    let mut apps = db::list_apps(pool).await?;
    let domains = db::list_app_domains(pool).await?;
    let limits = db::list_app_limits(pool).await?;
    let mut envs = db::list_environment_routes(pool).await?;
    let states: std::collections::HashMap<String, String> = db::list_project_states(pool)
        .await?
        .into_iter()
        .map(|row| (row.app_id, row.state))
        .collect();
    let policies: std::collections::HashMap<String, crate::models::ProjectEdge> =
        db::list_project_edges(pool)
            .await?
            .into_iter()
            .map(|row| (row.app_id.clone(), row))
            .collect();
    // A deploy holding its target for a static→worker migration keeps the
    // target out of every push — including these reconcile ticks — until it
    // releases the hold. The held target's hosts answer the edge fallback
    // (503 Starting) instead of reaching the new worker before its D1
    // migrations complete.
    let held = HELD_TARGETS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    // A held app row is removed from the table below, so its hosts would
    // lose their report identity too. Keep only (id, slug) while report
    // routing is armed: the hold must not turn a known host into an
    // unknown one, and the helper only adds report-only routes (never an
    // upstream or an ordinary path change). Disabled costs nothing.
    let report_enabled = cfg
        .edge_auth
        .as_ref()
        .is_some_and(|a| !a.report_path.is_empty());
    let held_apps: Vec<(String, String)> = if report_enabled {
        apps.iter()
            .filter(|app| held.contains(&HeldTarget::App(app.id.clone())))
            .map(|app| (app.id.clone(), app.slug.clone()))
            .collect()
    } else {
        Vec::new()
    };
    apply_hold(&mut apps, &mut envs, &held);
    warn_if_blind(cfg, &limits);
    let now_iso = crate::models::now_iso();
    let mut tokens: std::collections::HashMap<String, Vec<EdgeLookToken>> =
        std::collections::HashMap::new();
    // A live migration fence never admits a look token: the hold page is the
    // whole answer, and a token minted before the fence must not become a
    // one-request bypass of it.
    let fenced: std::collections::HashSet<String> =
        db::fence::blocked_ids(pool).await?.into_iter().collect();
    for app in &apps {
        if fenced.contains(&app.id) {
            continue;
        }
        let live = db::list_active_look_tokens(pool, &app.id, &now_iso).await?;
        if !live.is_empty() {
            tokens.insert(
                app.id.clone(),
                live.into_iter()
                    .map(|(hash, expires)| EdgeLookToken { hash, expires })
                    .collect(),
            );
        }
    }
    let telemetry = if telemetry_ingress(cfg) {
        db::list_browser_telemetry(pool)
            .await?
            .into_iter()
            .map(|row| (row.app_id, row.enabled != 0))
            .collect()
    } else {
        HashMap::new()
    };
    let mut void_access: std::collections::HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT app_id FROM void_project")
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();
    let protected: std::collections::HashSet<String> = crate::void::protection::protected_ids(pool)
        .await?
        .into_iter()
        .collect();
    void_access.extend(protected.iter().cloned());
    let isr = serving_isr_policies(pool).await?;
    let mut fresh = build_table_with(
        cfg,
        &apps,
        &domains,
        &limits,
        &envs,
        &states,
        &policies,
        &tokens,
        &telemetry,
        &void_access,
        &protected,
        &isr,
    );
    add_held_report_identities(cfg, &mut fresh, &held_apps, &domains, &states);
    let prev_table = std::fs::read_to_string(&cfg.routes_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<EdgeTable>(&raw).ok());
    // The file carries the generation, so compare content without it.
    let (table, changed) = apply_table(prev_table.as_ref(), fresh);
    if changed {
        let path = Path::new(&cfg.routes_path);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let next = serde_json::to_string_pretty(&table)?;
        write_routes_file_atomic(path, &next).await?;
        tracing::info!(path = %cfg.routes_path, n = table.exact.len(), "edge routes updated");
    } else if !full_push_due(cfg) && served_generation(cfg).await == Some(table.generation) {
        // The file can predate the hook (or an older image) and still hold
        // the secret; tighten it even when this push changed nothing.
        if cfg.edge_auth.is_some() {
            harden_routes_file(Path::new(&cfg.routes_path)).await;
        }
        // Nothing changed and the edge already serves this generation.
        // Skipping the POST is the point: an idle runner must not re-send
        // (and Caddy must not re-parse, re-validate and re-install) the
        // whole table every reconcile tick. Once per `FULL_PUSH_INTERVAL`
        // the skip is refused instead, so an equal-generation correction
        // the probe cannot see still lands.
        push_note(true, String::new());
        return Ok(Pushed::Accepted);
    }
    record_full_push(cfg);
    let pushed = push_live(cfg, &table).await;
    // The edge counted while the push flew: persist this tick's buckets for
    // the usage feed and refresh the monthly baseline. Best-effort — the
    // edge keeps counting and the next tick retries.
    super::edge_counts::pull_edge_counts(pool, cfg).await;
    Ok(pushed)
}

/// Warns once when per-client zones collapse (mirrors the old boot warning
/// in `rewrite_caddy`).
pub fn warn_if_blind(cfg: &Config, limits: &[AppLimit]) {
    use std::sync::atomic::AtomicBool;
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !cfg.edge_sees_clients()
        && (cfg.edge.client_rpm > 0
            || cfg.edge.upload_rpm > 0
            || limits.iter().any(|l| l.client_rpm.is_some_and(|v| v > 0)))
        && !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        tracing::warn!(
            "per-client rate limits disabled: the edge sees one client IP (no trusted_proxies); \
              set trusted_proxies or rely on the per-app shared limits"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{config_for_tests, EdgeAuthConfig};
    use crate::models::{AppStatus, DesiredState, DomainStatus};

    fn test_app(slug: &str) -> App {
        App {
            id: format!("app-{slug}"),
            slug: slug.into(),
            name: slug.into(),
            user_id: "u".into(),
            status: AppStatus::Running,
            subdomain: format!("{slug}.localhost"),
            git_prefix: format!("git/{slug}"),
            fleet_bucket: format!("s3://noite/fleets/{slug}"),
            listen_port: Some(20011),
            internal_port: None,
            last_deploy_sha: Some("abc".into()),
            last_error: None,
            desired_state: DesiredState::Running,
            created_at: "t".into(),
            updated_at: "t".into(),
            asleep_since: None,
            woke_at: None,
            deployed_config: None,
            import_source: None,
            last_sync_sha: None,
            imported: false,
            fleet_hold: None,
            auto_deploy: crate::models::AutoDeploy::Eligible,
        }
    }

    fn test_env(app: &App, label: &str) -> EnvironmentRoute {
        EnvironmentRoute {
            id: format!("env-{}-{label}", app.id),
            app_id: app.id.clone(),
            app_slug: app.slug.clone(),
            label: label.into(),
            git_ref: format!("refs/heads/{label}"),
            listen_port: Some(20021),
            public: false,
            desired_state: DesiredState::Running,
            asleep_since: None,
            last_deployed_at: Some("t".into()),
        }
    }

    fn table(cfg: &Config) -> EdgeTable {
        let app = test_app("myapp");
        build_table(cfg, &[app], &[], &[], &[])
    }

    #[test]
    fn void_access_marks_project_hosts_including_public_previews() {
        let cfg = config_for_tests();
        let app = test_app("myapp");
        let domain = AppDomain {
            app_id: app.id.clone(),
            hostname: "app.example.test".into(),
            status: DomainStatus::Verified,
            token: "t".into(),
            verified_at: Some("t".into()),
            created_at: "t".into(),
        };
        let mut env = test_env(&app, "feat");
        env.public = true;
        let void_access = std::collections::HashSet::from([app.id.clone()]);
        let t = build_table_with(
            &cfg,
            std::slice::from_ref(&app),
            std::slice::from_ref(&domain),
            &[],
            std::slice::from_ref(&env),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &void_access,
            &std::collections::HashSet::new(),
            &HashMap::new(),
        );
        assert!(t.exact["myapp.localhost"].void_access);
        assert!(t.exact["app.example.test"].void_access);
        assert!(
            t.exact["feat.myapp.localhost"].void_access,
            "public preview hosts must carry void_access"
        );
        assert_eq!(t.edge_internal_secret, cfg.edge_internal_secret);
        assert!(
            t.exact["feat.myapp.localhost"].public,
            "public preview hosts must carry the public marker"
        );
        assert!(!t.exact["myapp.localhost"].public);
        assert!(t
            .exact
            .values()
            .filter(|route| route.kind == EdgeKind::Env)
            .all(|route| route.void_access));
        let mut parked = env;
        parked.listen_port = None;
        let parked_table = build_table_with(
            &cfg,
            std::slice::from_ref(&app),
            std::slice::from_ref(&domain),
            &[],
            std::slice::from_ref(&parked),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &void_access,
            &std::collections::HashSet::new(),
            &HashMap::new(),
        );
        assert!(parked_table.exact["feat.myapp.localhost"].void_access);
        let raw = serde_json::to_value(&t).unwrap();
        assert_eq!(
            raw["exact"]["myapp.localhost"]["void_access"],
            serde_json::json!(true)
        );
        let plain = build_table(&cfg, std::slice::from_ref(&app), &[], &[], &[]);
        assert!(!plain.exact["myapp.localhost"].void_access);
        assert!(
            serde_json::to_value(&plain).unwrap()["exact"]["myapp.localhost"]
                .get("void_access")
                .is_none()
        );
    }

    /// Production push loading: a Void project (or a protected project) gets
    /// `void_access` on its hosts; an ordinary Noite app stays untouched.
    #[tokio::test]
    async fn push_routes_marks_void_and_protected_projects() {
        let (pool, mut cfg, dir) = push_env().await;
        let (url, _admin) = admin_server().await;
        cfg.caddy_admin_url = url;
        let void_app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "void",
                slug: "voidapp",
                user_id: "local",
                subdomain: "voidapp.localhost",
                listen: 30110,
                internal: 30111,
            },
        )
        .await
        .expect("void app");
        let plain_app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "plain",
                slug: "plainapp",
                user_id: "local",
                subdomain: "plainapp.localhost",
                listen: 30112,
                internal: 30113,
            },
        )
        .await
        .expect("plain app");
        let guarded_app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "guarded",
                slug: "guardedapp",
                user_id: "local",
                subdomain: "guardedapp.localhost",
                listen: 30114,
                internal: 30115,
            },
        )
        .await
        .expect("guarded app");
        for app in [&void_app, &plain_app, &guarded_app] {
            sqlx::query(
                "UPDATE app SET status = 'running', last_deploy_sha = 'abc1234' WHERE id = ?",
            )
            .bind(&app.id)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("INSERT INTO void_project (app_id, created_at) VALUES (?, ?)")
            .bind(&void_app.id)
            .bind(crate::models::now_iso())
            .execute(&pool)
            .await
            .unwrap();
        crate::void::protection::set(
            &pool,
            &guarded_app.id,
            &crate::void::protection::ProjectProtection {
                protected: true,
                allowed_groups: vec![],
            },
        )
        .await
        .unwrap();
        assert_eq!(push_routes(&pool, &cfg).await.unwrap(), Pushed::Accepted);
        let table: EdgeTable =
            serde_json::from_str(&std::fs::read_to_string(&cfg.routes_path).unwrap()).unwrap();
        assert!(table.exact["voidapp.localhost"].void_access);
        assert!(table.exact["guardedapp.localhost"].void_access);
        assert!(!table.exact["plainapp.localhost"].void_access);
        let _ = std::fs::remove_dir_all(dir);
        drop(plain_app);
    }

    #[test]
    fn manifest_isr_policy_preserves_order_and_opt_outs() {
        let manifest = r#"{
            "version": 10,
            "type": "void",
            "ssr": true,
            "revalidate": 30,
            "pages": [
                {"pattern": "/blog/:slug", "revalidate": 120},
                {"pattern": "/feed.xml"}
            ],
            "pathRevalidate": {"/feed.xml": 45, "/blog/private": 0},
            "revalidateQueryAllowlist": {"/search": ["q"]}
        }"#;
        let policy = isr_policy_from_manifest("dep_1", manifest).expect("policy");
        assert_eq!(policy.deployment_id, "dep_1");
        assert!(policy.ssr);
        assert_eq!(policy.manifest_type, "void");
        assert_eq!(policy.revalidate, Some(30));
        assert_eq!(policy.pages.len(), 2);
        assert_eq!(policy.pages[0].revalidate, Some(120));
        assert_eq!(policy.pages[1].revalidate, None);
        assert_eq!(
            policy.path_revalidate,
            vec![
                EdgeIsrPatternTtl {
                    pattern: "/feed.xml".into(),
                    ttl: 45,
                },
                EdgeIsrPatternTtl {
                    pattern: "/blog/private".into(),
                    ttl: 0,
                },
            ],
            "pathRevalidate order is preserved"
        );
        assert_eq!(
            policy.query_allowlist,
            vec![EdgeIsrAllowlist {
                pattern: "/search".into(),
                params: vec!["q".into()],
            }]
        );

        // Object-form revalidate becomes ordered revalidate_paths.
        let object_form = r#"{"ssr":true,"revalidate":{"/docs/*":120,"*":30},"type":"framework"}"#;
        let policy = isr_policy_from_manifest("dep_2", object_form).expect("policy");
        assert_eq!(policy.revalidate, None);
        assert_eq!(
            policy.revalidate_paths,
            vec![
                EdgeIsrPatternTtl {
                    pattern: "/docs/*".into(),
                    ttl: 120,
                },
                EdgeIsrPatternTtl {
                    pattern: "*".into(),
                    ttl: 30,
                },
            ]
        );
        assert_eq!(policy.manifest_type, "framework");

        // Non-SSR or ISR-less manifests carry no policy.
        assert!(isr_policy_from_manifest(
            "dep",
            &serde_json::json!({"revalidate": 60}).to_string()
        )
        .is_none());
        assert!(
            isr_policy_from_manifest("dep", &serde_json::json!({"ssr": true}).to_string())
                .is_none()
        );
    }

    #[tokio::test]
    async fn push_routes_carries_serving_isr_policy_and_protection() {
        let (pool, mut cfg, dir) = push_env().await;
        crate::db::ensure_boot_schema(&pool)
            .await
            .expect("boot schema");
        let (url, _admin) = admin_server().await;
        cfg.caddy_admin_url = url;
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "isr",
                slug: "israpp",
                user_id: "local",
                subdomain: "israpp.localhost",
                listen: 30116,
                internal: 30117,
            },
        )
        .await
        .expect("isr app");
        sqlx::query("UPDATE app SET status = 'running', last_deploy_sha = 'abc1234' WHERE id = ?")
            .bind(&app.id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO void_project (app_id, created_at) VALUES (?, ?)")
            .bind(&app.id)
            .bind(crate::models::now_iso())
            .execute(&pool)
            .await
            .unwrap();
        let now = crate::models::now_iso();
        sqlx::query(
            "INSERT INTO deployment_target \
             (id, app_id, kind, source_ref, serving_deployment_id, created_at, updated_at) \
             VALUES ('tgt_isr', ?, 'production', 'production', 'dep_1', ?, ?)",
        )
        .bind(&app.id)
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .expect("target");
        let manifest = serde_json::json!({
            "version": 10,
            "type": "void",
            "ssr": true,
            "revalidate": 30,
            "pages": [{"pattern": "/blog/:slug", "revalidate": 120}],
            "pathRevalidate": {"/blog/private": 0},
            "revalidateQueryAllowlist": {"/search": ["q"]},
        });
        sqlx::query(
            "INSERT INTO void_deployment_meta \
             (deployment_id, client_sha, synthetic_sha, manifest_json, artifact_digest, asset_manifest_json, created_at) \
             VALUES ('dep_1', NULL, 's', ?, 'd', '{}', ?)",
        )
        .bind(manifest.to_string())
        .bind(&now)
        .execute(&pool)
        .await
        .expect("deployment meta");
        assert_eq!(push_routes(&pool, &cfg).await.unwrap(), Pushed::Accepted);
        let table: EdgeTable =
            serde_json::from_str(&std::fs::read_to_string(&cfg.routes_path).unwrap()).unwrap();
        assert_eq!(table.runner_upstream, cfg.caddy_api_upstream);
        let route = &table.exact["israpp.localhost"];
        assert!(!route.protected);
        let policy = route.isr.as_ref().expect("route ISR policy");
        assert_eq!(policy.deployment_id, "dep_1");
        assert_eq!(policy.revalidate, Some(30));
        assert_eq!(policy.pages.len(), 1);
        assert_eq!(policy.path_revalidate.len(), 1);

        crate::void::protection::set(
            &pool,
            &app.id,
            &crate::void::protection::ProjectProtection {
                protected: true,
                allowed_groups: vec![],
            },
        )
        .await
        .unwrap();
        assert_eq!(push_routes(&pool, &cfg).await.unwrap(), Pushed::Accepted);
        let table: EdgeTable =
            serde_json::from_str(&std::fs::read_to_string(&cfg.routes_path).unwrap()).unwrap();
        assert!(table.exact["israpp.localhost"].protected);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tenant_and_platform_hosts_resolve() {
        let cfg = config_for_tests();
        let app = test_app("myapp");
        let t = build_table(&cfg, std::slice::from_ref(&app), &[], &[], &[]);
        let tenant = t.exact.get("myapp.localhost").expect("tenant route");
        assert_eq!(tenant.kind, EdgeKind::Tenant);
        assert_eq!(tenant.upstream, "127.0.0.1:20011");
        assert_eq!(tenant.client_zone, "app:myapp:client");
        assert_eq!(tenant.client_rpm, cfg.edge.client_rpm);
        assert!(!tenant.asleep && !tenant.gated);

        // Farol serves no local control UI: the bare base has no exact
        // route and falls through to the wildcard fallback, like any
        // unknown host.
        assert!(!t.exact.contains_key("localhost"), "no control route");

        let api = t.exact.get("api.localhost").expect("api route");
        assert_eq!(api.kind, EdgeKind::Api);

        let git = t.exact.get("git.localhost").expect("git route");
        assert_eq!(git.kind, EdgeKind::Git);
        assert_eq!(git.rewrite.as_deref(), Some("/v1/git{uri}"));

        let id = t.exact.get("id.localhost").expect("id route");
        assert_eq!(id.kind, EdgeKind::Api);
        assert_eq!(id.client_zone, "platform:client:id");

        let fallback = t
            .wildcards
            .iter()
            .find(|w| w.suffix == ".localhost")
            .expect("base fallback");
        assert_eq!(fallback.route.kind, EdgeKind::Fallback);
        assert_eq!(fallback.route.rewrite.as_deref(), Some("/v1/edge/fallback"));

        let unknown = t
            .wildcards
            .iter()
            .filter(|w| "zzz.localhost".ends_with(w.suffix.as_str()))
            .max_by_key(|w| w.suffix.len())
            .expect("unknown host matches");
        assert_eq!(unknown.route.kind, EdgeKind::Fallback);
    }

    /// Zone names are namespaced by owner, so a tenant never shares a
    /// platform host's per-visitor budget.
    #[test]
    fn platform_hosts_and_tenants_keep_separate_zones() {
        let cfg = config_for_tests();
        let apps: Vec<App> = ["preview", "fallback", "console"]
            .iter()
            .map(|slug| test_app(slug))
            .collect();
        let t = build_table(&cfg, &apps, &[], &[], &[]);
        let mut platform = std::collections::HashSet::new();
        let wildcard_routes = t.wildcards.iter().map(|w| &w.route);
        for route in t.exact.values().chain(wildcard_routes) {
            let platform_route = matches!(
                route.kind,
                EdgeKind::Api | EdgeKind::Git | EdgeKind::Fallback
            );
            if platform_route && !route.client_zone.is_empty() {
                platform.insert(route.client_zone.clone());
            }
        }
        for kind in ["api", "git", "fallback"] {
            assert!(
                platform.contains(&format!("platform:client:{kind}")),
                "platform zone {kind} missing from {platform:?}"
            );
        }
        let mut app_zones = std::collections::HashSet::new();
        for app in &apps {
            let host = format!("{}.localhost", app.slug);
            let route = t.exact.get(&host).expect("tenant route");
            assert!(
                !platform.contains(&route.client_zone),
                "{} shares the platform zone {:?}",
                app.slug,
                route.client_zone
            );
            assert_eq!(route.client_zone, format!("app:{}:client", app.slug));
            assert!(app_zones.insert(route.client_zone.clone()));
        }
    }

    /// A tenant slug that spells a retired control label takes the host:
    /// Farol serves no local control UI, so the platform reserves no
    /// control route (slug validation derives from the same table).
    #[test]
    fn tenant_slug_wins_a_retired_control_label() {
        let cfg = config_for_tests();
        let app = test_app("console");
        let t = build_table(&cfg, std::slice::from_ref(&app), &[], &[], &[]);
        let route = t.exact.get("console.localhost").expect("tenant route");
        assert_eq!(route.kind, EdgeKind::Tenant);
    }

    /// The API route stays the API route under every tenant base.
    #[test]
    fn api_subdomain_stays_the_api_route() {
        let cfg = config_for_tests();
        let t = build_table(&cfg, &[], &[], &[], &[]);
        assert_eq!(t.exact["api.localhost"].kind, EdgeKind::Api);
    }

    /// The reconcile tick rebuilds the table every few seconds; a colliding
    /// app must not log on every pass.
    #[test]
    fn a_dropped_host_warns_once() {
        let host = "warn-once.localhost";
        assert!(first_drop_warning(host), "first drop warns");
        assert!(!first_drop_warning(host), "later passes stay quiet");
    }

    /// A dotted/uppercase extra host canonicalizes to the host the edge
    /// actually matches; it adds an API/Git tenant base but reserves no
    /// control host, so a tenant takes the bare form.
    #[test]
    fn dotted_extra_hosts_add_a_base_but_no_control_host() {
        let mut cfg = config_for_tests();
        cfg.control_extra_hosts = vec!["Console.Localhost.".into()];
        let app = test_app("console");
        let t = build_table(&cfg, std::slice::from_ref(&app), &[], &[], &[]);
        let route = t.exact.get("console.localhost").expect("tenant route");
        assert_eq!(route.kind, EdgeKind::Tenant);
        assert!(!t.exact.contains_key("console.localhost."));
        assert_eq!(
            t.exact.get("api.console.localhost").map(|r| &r.kind),
            Some(&EdgeKind::Api),
            "extras still add an API tenant base"
        );
    }

    /// A verified custom claim on a retired control hostname is served: the
    /// platform reserves API/Git hosts only.
    #[test]
    fn custom_domain_wins_a_retired_control_hostname() {
        let cfg = config_for_tests();
        let app = test_app("shop");
        let domain = AppDomain {
            app_id: app.id.clone(),
            hostname: "console.localhost".into(),
            status: DomainStatus::Verified,
            token: "t".into(),
            verified_at: Some("t".into()),
            created_at: "t".into(),
        };
        let t = build_table(&cfg, &[app], &[domain], &[], &[]);
        let route = t.exact.get("console.localhost").expect("custom route");
        assert_eq!(route.kind, EdgeKind::Custom);
    }

    /// The platform routes cover every tenant base, so slug validation and
    /// the table agree when `CONTROL_EXTRA_HOSTS` adds a DNS base.
    #[test]
    fn platform_routes_cover_every_tenant_base() {
        let mut cfg = config_for_tests();
        cfg.control_extra_hosts = vec!["noite.local".into()];
        let hosts: Vec<String> = platform_routes(&cfg).into_iter().map(|(h, _)| h).collect();
        for host in [
            "api.localhost",
            "git.localhost",
            "api.noite.local",
            "git.noite.local",
            "id.localhost",
            "id.noite.local",
        ] {
            assert!(hosts.contains(&host.to_string()), "missing {host}");
        }
    }

    #[test]
    fn stopped_and_never_deployed_apps_get_no_route() {
        let cfg = config_for_tests();
        let mut stopped = test_app("parked");
        stopped.desired_state = DesiredState::Stopped;
        let mut fresh = test_app("fresh");
        fresh.status = AppStatus::Provisioned;
        fresh.last_deploy_sha = None;
        let t = build_table(&cfg, &[stopped, fresh], &[], &[], &[]);
        assert!(!t.exact.contains_key("parked.localhost"));
        assert!(!t.exact.contains_key("fresh.localhost"));
    }

    /// With the operator report path armed, a known host with no fleet
    /// route keeps a non-serving identity so its report GET/POST reaches
    /// the product authority. It never shadows a real route, a platform
    /// host or an unverified claim, and an unset path leaves the table
    /// exactly as it was.
    #[test]
    fn report_identity_backfills_unclaimed_known_hosts_only() {
        let mut cfg = config_for_tests();
        cfg.edge_auth = Some(EdgeAuthConfig {
            socket: "/run/noite-auth/edge.sock".into(),
            secret: "hook-secret".into(),
            timeout_ms: 2000,
            cookies: Vec::new(),
            challenge_path: "/.noite/auth".into(),
            report_path: "/.noite/report".into(),
            owner_uid: None,
        });
        let serving = test_app("myapp");
        let mut stopped = test_app("parked");
        stopped.desired_state = DesiredState::Stopped;
        let mut fresh = test_app("fresh");
        fresh.status = AppStatus::Provisioned;
        fresh.last_deploy_sha = None;
        // A slug that spells a platform host must never take it.
        let api = test_app("api");
        let verified = AppDomain {
            app_id: stopped.id.clone(),
            hostname: "Example.COM".into(),
            status: DomainStatus::Verified,
            token: "t".into(),
            verified_at: Some("t".into()),
            created_at: "t".into(),
        };
        let pending = AppDomain {
            hostname: "pending.example.com".into(),
            status: DomainStatus::Pending,
            ..verified.clone()
        };
        let t = build_table(
            &cfg,
            &[serving, stopped, fresh, api],
            &[verified, pending],
            &[],
            &[],
        );

        // A serving tenant keeps its real route.
        assert_eq!(t.exact["myapp.localhost"].kind, EdgeKind::Tenant);

        let parked = t.exact.get("parked.localhost").expect("report identity");
        assert_eq!(parked.kind, EdgeKind::Report);
        assert_eq!(parked.project_id, "app-parked");
        assert!(parked.upstream.is_empty());
        assert!(!parked.asleep && !parked.gated && parked.state.is_empty());
        assert!(parked.client_zone.is_empty() && parked.app_zone.is_empty());
        assert!(parked.rewrite.is_none() && !parked.noindex && !parked.isolate);

        let fresh_route = t.exact.get("fresh.localhost").expect("report identity");
        assert_eq!(fresh_route.kind, EdgeKind::Report);

        let custom = t
            .exact
            .get("example.com")
            .expect("verified custom report identity");
        assert_eq!(custom.kind, EdgeKind::Report);
        assert_eq!(custom.project_id, "app-parked");
        assert!(!t.exact.contains_key("pending.example.com"));

        // The platform keeps its host even when an app slug spells it.
        assert_eq!(t.exact["api.localhost"].kind, EdgeKind::Api);
        assert_eq!(
            t.authz.as_ref().expect("authz config").report_path,
            "/.noite/report"
        );

        // Empty report path: no backfill, no wire field.
        cfg.edge_auth.as_mut().expect("authz").report_path = String::new();
        let mut parked = test_app("parked");
        parked.desired_state = DesiredState::Stopped;
        let off = build_table(&cfg, &[parked], &[], &[], &[]);
        assert!(!off.exact.contains_key("parked.localhost"));
        assert_eq!(off.authz.expect("authz config").report_path, "");
    }

    #[test]
    fn report_identity_wire_shape_matches_the_go_module() {
        let mut cfg = config_for_tests();
        cfg.edge_auth = Some(EdgeAuthConfig {
            socket: "/run/noite-auth/edge.sock".into(),
            secret: "hook-secret".into(),
            timeout_ms: 2000,
            cookies: Vec::new(),
            challenge_path: "/.noite/auth".into(),
            report_path: "/.noite/report".into(),
            owner_uid: None,
        });
        let mut stopped = test_app("parked");
        stopped.desired_state = DesiredState::Stopped;
        let t = build_table(&cfg, &[stopped], &[], &[], &[]);
        let raw = serde_json::to_value(&t).expect("table serializes");
        assert_eq!(raw["exact"]["parked.localhost"]["kind"], "report");
        assert_eq!(raw["exact"]["parked.localhost"]["project_id"], "app-parked");
        assert!(
            raw["exact"]["parked.localhost"].get("upstream").is_none(),
            "a report identity never carries an upstream: {raw}"
        );
        assert_eq!(raw["authz"]["report_path"], "/.noite/report");

        cfg.edge_auth.as_mut().expect("authz").report_path = String::new();
        let mut parked = test_app("parked");
        parked.desired_state = DesiredState::Stopped;
        let off = serde_json::to_value(build_table(&cfg, &[parked], &[], &[], &[]))
            .expect("table serializes");
        assert!(
            off["authz"].get("report_path").is_none(),
            "a disabled report path must not reach the wire: {off}"
        );
    }

    #[test]
    fn expired_apps_get_no_report_identity() {
        let mut cfg = config_for_tests();
        cfg.edge_auth = Some(EdgeAuthConfig {
            socket: "/run/noite-auth/edge.sock".into(),
            secret: "hook-secret".into(),
            timeout_ms: 2000,
            cookies: Vec::new(),
            challenge_path: "/.noite/auth".into(),
            report_path: "/.noite/report".into(),
            owner_uid: None,
        });
        let mut expired = test_app("expired");
        expired.desired_state = DesiredState::Stopped;
        let verified = AppDomain {
            app_id: expired.id.clone(),
            hostname: "expired.example".into(),
            status: DomainStatus::Verified,
            token: "t".into(),
            verified_at: Some("t".into()),
            created_at: "t".into(),
        };
        let states = std::collections::HashMap::from([(expired.id.clone(), "expired".to_string())]);
        let t = build_table_with(
            &cfg,
            &[expired],
            &[verified],
            &[],
            &[],
            &states,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
            &HashMap::new(),
        );
        assert!(!t.exact.contains_key("expired.localhost"));
        assert!(!t.exact.contains_key("expired.example"));
    }

    /// A deploy hold drops the app row (and its serving routes) from the
    /// push, but the hosts stay known: with the report path armed their
    /// tenant and verified custom identities survive for the report path
    /// alone. Expired projects and unverified claims stay unrouted, an
    /// existing platform route keeps its host, and a disabled report path
    /// adds nothing.
    #[test]
    fn held_apps_keep_only_their_report_identities() {
        let mut cfg = config_for_tests();
        cfg.edge_auth = Some(EdgeAuthConfig {
            socket: "/run/noite-auth/edge.sock".into(),
            secret: "hook-secret".into(),
            timeout_ms: 2000,
            cookies: Vec::new(),
            challenge_path: "/.noite/auth".into(),
            report_path: "/.noite/report".into(),
            owner_uid: None,
        });
        let mut held = test_app("held");
        held.desired_state = DesiredState::Stopped;
        let verified = AppDomain {
            app_id: held.id.clone(),
            hostname: "held.example".into(),
            status: DomainStatus::Verified,
            token: "t".into(),
            verified_at: Some("t".into()),
            created_at: "t".into(),
        };
        let pending = AppDomain {
            hostname: "pending.example".into(),
            status: DomainStatus::Pending,
            ..verified.clone()
        };
        // The hold already removed the app row: no tenant/custom route.
        let mut t = build_table(&cfg, &[], &[verified.clone(), pending.clone()], &[], &[]);
        assert!(!t.exact.contains_key("held.localhost"));
        assert!(!t.exact.contains_key("held.example"));
        add_held_report_identities(
            &cfg,
            &mut t,
            &[
                (held.id.clone(), held.slug.clone()),
                // A held slug spelling a platform host never takes it.
                ("app-api".into(), "api".into()),
            ],
            &[verified.clone(), pending.clone()],
            &std::collections::HashMap::new(),
        );
        let tenant = t.exact.get("held.localhost").expect("held tenant identity");
        assert_eq!(tenant.kind, EdgeKind::Report);
        assert_eq!(tenant.project_id, held.id);
        assert!(tenant.upstream.is_empty() && !tenant.asleep);
        let custom = t.exact.get("held.example").expect("held custom identity");
        assert_eq!(custom.kind, EdgeKind::Report);
        assert_eq!(custom.project_id, held.id);
        assert!(!t.exact.contains_key("pending.example"));
        assert_eq!(t.exact["api.localhost"].kind, EdgeKind::Api);

        // Expired projects stay unrouted, exactly as today.
        let states = std::collections::HashMap::from([(held.id.clone(), "expired".to_string())]);
        let mut t = build_table(&cfg, &[], std::slice::from_ref(&verified), &[], &[]);
        add_held_report_identities(
            &cfg,
            &mut t,
            &[(held.id.clone(), held.slug.clone())],
            std::slice::from_ref(&verified),
            &states,
        );
        assert!(!t.exact.contains_key("held.localhost"));
        assert!(!t.exact.contains_key("held.example"));

        // Disabled report path: a held row adds nothing.
        cfg.edge_auth.as_mut().expect("authz").report_path = String::new();
        let mut t = build_table(&cfg, &[], std::slice::from_ref(&verified), &[], &[]);
        add_held_report_identities(
            &cfg,
            &mut t,
            &[(held.id.clone(), held.slug.clone())],
            std::slice::from_ref(&verified),
            &std::collections::HashMap::new(),
        );
        assert!(!t.exact.contains_key("held.localhost"));
        assert!(!t.exact.contains_key("held.example"));
    }

    #[test]
    fn custom_domains_need_verification_and_a_live_app() {
        let cfg = config_for_tests();
        let app = test_app("myapp");
        let verified = AppDomain {
            app_id: app.id.clone(),
            hostname: "Example.COM".into(),
            status: DomainStatus::Verified,
            token: "t".into(),
            verified_at: Some("t".into()),
            created_at: "t".into(),
        };
        let pending = AppDomain {
            hostname: "pending.example.com".into(),
            status: DomainStatus::Pending,
            ..verified.clone()
        };
        let t = build_table(&cfg, &[app], &[verified, pending], &[], &[]);
        // Hostnames normalize to lowercase without a trailing dot.
        let custom = t.exact.get("example.com").expect("verified custom route");
        assert_eq!(custom.kind, EdgeKind::Custom);
        assert!(!t.exact.contains_key("pending.example.com"));
    }

    #[test]
    fn environments_map_flags_and_ports() {
        let cfg = config_for_tests();
        let app = test_app("myapp");
        let mut live = test_env(&app, "main");
        live.public = true;
        let mut gated = test_env(&app, "auth");
        gated.public = false;
        let mut asleep = test_env(&app, "night");
        asleep.public = true;
        asleep.asleep_since = Some("t".into());
        let mut parked = test_env(&app, "old");
        parked.listen_port = None;
        let t = build_table(&cfg, &[app], &[], &[], &[live, gated, asleep, parked]);
        let open = t.exact.get("main.myapp.localhost").expect("live env");
        assert_eq!(open.kind, EdgeKind::Env);
        assert!(!open.gated && !open.asleep);
        assert_eq!(open.upstream, "127.0.0.1:20021");

        let members = t.exact.get("auth.myapp.localhost").expect("gated env");
        assert_eq!(members.kind, EdgeKind::Env);
        assert!(members.gated && !members.asleep);

        let sleepy = t.exact.get("night.myapp.localhost").expect("asleep env");
        assert!(sleepy.asleep && !sleepy.gated);

        let gone = t.exact.get("old.myapp.localhost").expect("parked env");
        assert_eq!(gone.kind, EdgeKind::EnvParked);
        assert_eq!(gone.upstream, cfg.caddy_api_upstream);
        assert_eq!(gone.rewrite.as_deref(), Some("/v1/edge/fallback"));

        // Every label under an app that owns an environment answers the page.
        let wild = t
            .wildcards
            .iter()
            .find(|w| w.suffix == ".myapp.localhost")
            .expect("env wildcard");
        assert_eq!(wild.route.kind, EdgeKind::Fallback);
    }

    /// The flat canonical preview host (`<slug-prefix>-p-<hash8>.<base>`,
    /// stack spec §5.3) is published beside the legacy two-level host for every
    /// environment, and both carry the same route: a live row forwards to its
    /// own fleet port under its own project id, a non-live row answers the
    /// runner's page. A hostname computed for a ref no environment owns is
    /// never in the table, so it fails closed to the base wildcard.
    #[test]
    fn flat_preview_hosts_route_beside_legacy_ones() {
        let cfg = config_for_tests();
        let base = cfg.tenant_bases().first().cloned().expect("tenant base");
        let app = test_app("myapp");
        let live = test_env(&app, "feat-x");
        let mut parked = test_env(&app, "old");
        parked.listen_port = None;
        let t = build_table(
            &cfg,
            std::slice::from_ref(&app),
            &[],
            &[],
            &[live.clone(), parked.clone()],
        );

        let flat = preview_auth::flat_preview_hostname(&app.slug, &app.id, &live.git_ref, &base);
        assert!(flat.starts_with("myapp-p-"), "flat host shape: {flat}");
        assert_eq!(
            flat.matches('.').count(),
            1,
            "one DNS label under the base: {flat}"
        );
        let legacy = t
            .exact
            .get("feat-x.myapp.localhost")
            .expect("legacy live route");
        let flat_route = t.exact.get(&flat).expect("flat live route");
        assert_eq!(flat_route, legacy, "both hosts carry the same route");
        assert_eq!(flat_route.kind, EdgeKind::Env);
        assert_eq!(
            flat_route.upstream, "127.0.0.1:20021",
            "the flat host forwards to its own fleet port"
        );
        assert_eq!(
            flat_route.project_id, app.id,
            "the route carries its own project id"
        );
        assert!(
            flat_route.gated,
            "the members-only gate travels with both hosts"
        );

        // Not live yet: both names still route (to the runner's page), never
        // to a fleet port.
        let flat_old =
            preview_auth::flat_preview_hostname(&app.slug, &app.id, &parked.git_ref, &base);
        let parked_flat = t.exact.get(&flat_old).expect("flat parked route");
        let parked_legacy = t
            .exact
            .get("old.myapp.localhost")
            .expect("legacy parked route");
        assert_eq!(parked_flat, parked_legacy);
        assert_eq!(parked_flat.kind, EdgeKind::EnvParked);
        assert_eq!(parked_flat.upstream, cfg.caddy_api_upstream);

        // Unknown hash: no exact route, so the request falls to the base
        // wildcard (the runner's not-found page), never a preview.
        let unknown =
            preview_auth::flat_preview_hostname(&app.slug, &app.id, "refs/heads/nope", &base);
        assert!(
            !t.exact.contains_key(&unknown),
            "unknown flat host is unrouted: {unknown}"
        );
        assert!(t.wildcards.iter().any(|w| w.suffix == ".localhost"));
    }

    /// A flat preview host forwards only to its own project's fleet: two apps
    /// with the same branch label never share a host, an upstream or a
    /// project id, so a request cannot cross projects through the edge table.
    #[test]
    fn flat_preview_hosts_stay_on_their_project() {
        let cfg = config_for_tests();
        let base = cfg.tenant_bases().first().cloned().expect("tenant base");
        let alpha = test_app("alpha");
        let beta = test_app("beta");
        let mut alpha_env = test_env(&alpha, "feat");
        alpha_env.listen_port = Some(20021);
        let mut beta_env = test_env(&beta, "feat");
        beta_env.listen_port = Some(20031);
        let t = build_table(
            &cfg,
            &[alpha.clone(), beta.clone()],
            &[],
            &[],
            &[alpha_env.clone(), beta_env.clone()],
        );
        let alpha_host =
            preview_auth::flat_preview_hostname(&alpha.slug, &alpha.id, &alpha_env.git_ref, &base);
        let beta_host =
            preview_auth::flat_preview_hostname(&beta.slug, &beta.id, &beta_env.git_ref, &base);
        assert_ne!(alpha_host, beta_host);
        let alpha_route = &t.exact[&alpha_host];
        let beta_route = &t.exact[&beta_host];
        assert_eq!(alpha_route.project_id, alpha.id);
        assert_eq!(alpha_route.upstream, "127.0.0.1:20021");
        assert_eq!(beta_route.project_id, beta.id);
        assert_eq!(beta_route.upstream, "127.0.0.1:20031");
    }

    /// With the external hook configured, every app route carries its
    /// project id and cloud previews stop using Noite's passkey gate: the
    /// hook is their authority. Native installs (no hook) are unchanged.
    #[test]
    fn edge_auth_arms_app_routes_and_replaces_the_preview_gate() {
        let mut cfg = config_for_tests();
        cfg.edge_auth = Some(EdgeAuthConfig {
            socket: "/run/noite-auth/edge.sock".into(),
            secret: "hook-secret".into(),
            timeout_ms: 2000,
            cookies: vec!["__Host-outer-access".into()],
            challenge_path: "/.noite/auth".into(),
            report_path: String::new(),
            owner_uid: None,
        });
        let app = test_app("myapp");
        let mut private = test_env(&app, "auth");
        private.public = false;
        let mut public = test_env(&app, "main");
        public.public = true;
        let t = build_table(
            &cfg,
            std::slice::from_ref(&app),
            &[],
            &[],
            &[private, public],
        );

        let tenant = &t.exact["myapp.localhost"];
        assert_eq!(tenant.project_id, app.id);
        assert!(!tenant.gated);

        let private = t
            .exact
            .get("auth.myapp.localhost")
            .expect("private preview");
        assert_eq!(private.kind, EdgeKind::Env);
        assert_eq!(private.project_id, app.id);
        assert!(
            !private.gated,
            "the external hook replaces Noite's passkey gate"
        );

        let public = t.exact.get("main.myapp.localhost").expect("public preview");
        assert_eq!(public.project_id, app.id);
        assert!(!public.gated);

        let authz = t.authz.as_ref().expect("authz config on the table");
        assert_eq!(authz.socket, "/run/noite-auth/edge.sock");
        assert_eq!(authz.secret, "hook-secret");
        assert_eq!(authz.challenge_path, "/.noite/auth");
        assert_eq!(authz.cookies, vec!["__Host-outer-access".to_string()]);

        // No hook configured: the preview gate stays exactly as before.
        let native = build_table(
            &config_for_tests(),
            &[app],
            &[],
            &[],
            &[{
                let mut env = test_env(&test_app("myapp"), "auth");
                env.public = false;
                env
            }],
        );
        assert!(native.authz.is_none());
        assert!(native.exact["auth.myapp.localhost"].gated);
    }

    /// A tenant slug spelling another preview's flat host never takes it
    /// over: tenant and custom routes win every collision with environment
    /// hosts, logged like the platform collisions.
    #[test]
    fn tenant_and_custom_routes_win_over_environment_flat_hosts() {
        let cfg = config_for_tests();
        let victim = test_app("victim");
        let env = test_env(&victim, "feat");
        let base = &cfg.tenant_bases()[0];
        let flat = super::preview_auth::flat_preview_hostname(
            &victim.slug,
            &victim.id,
            &env.git_ref,
            base,
        );
        // An attacker app whose slug is the flat label: without the
        // reservation its tenant host would overwrite the preview's route.
        let hijack_slug = flat
            .strip_suffix(&format!(".{base}"))
            .expect("flat host under the base");
        let hijack = test_app(hijack_slug);
        let t = build_table(
            &cfg,
            &[victim.clone(), hijack],
            &[],
            &[],
            std::slice::from_ref(&env),
        );
        let route = t.exact.get(&flat).expect("host stays routed");
        assert_eq!(
            route.kind,
            EdgeKind::Tenant,
            "the tenant keeps a host the preview flat-hash lands on"
        );
        // A verified custom claim on the same host wins the same way.
        let mut custom = test_app("other");
        custom.id = "app-other".into();
        let domain = AppDomain {
            app_id: custom.id.clone(),
            hostname: flat.clone(),
            status: DomainStatus::Verified,
            token: "tok".into(),
            verified_at: Some("t".into()),
            created_at: "t".into(),
        };
        let t = build_table(&cfg, &[victim, custom], &[domain], &[], &[env]);
        let route = t.exact.get(&flat).expect("host stays routed");
        assert_eq!(
            route.kind,
            EdgeKind::Custom,
            "a verified custom claim keeps a host the preview flat-hash lands on"
        );
    }
    /// The retired pod host leaves no route behind: an app's only hosts are
    /// its tenant/custom names and its environments'.
    #[test]
    fn no_pod_host_route_is_generated() {
        let cfg = config_for_tests();
        let app = test_app("myapp");
        let pod_host = format!("pod-{}.localhost", app.id).to_lowercase();
        let t = build_table(&cfg, &[app], &[], &[], &[]);
        assert!(!t.exact.contains_key(&pod_host), "pod host is gone");
        assert!(
            t.wildcards.iter().all(|w| !w.suffix.contains(".preview.")),
            "no preview wildcard is left"
        );
    }

    /// An app without a cap or a rate is still counted.
    #[test]
    fn serving_app_routes_always_carry_a_metering_zone() {
        let cfg = config_for_tests();
        let app = test_app("myapp");
        let t = build_table(&cfg, std::slice::from_ref(&app), &[], &[], &[]);
        let tenant = &t.exact["myapp.localhost"];
        assert_eq!(tenant.app_rpm, 0);
        assert_eq!(tenant.monthly_cap, 0);
        assert_eq!(
            tenant.app_zone, "app:myapp:all",
            "an uncapped, unthrottled app must still be metered"
        );
    }

    #[test]
    fn app_limits_override_and_blind_proxies_collapse() {
        let mut cfg = config_for_tests();
        let app = test_app("myapp");
        let limits = vec![AppLimit {
            app_id: app.id.clone(),
            client_rpm: Some(60),
            app_rpm: Some(6),
            memory_mb: None,
            cpu_max_percent: None,
            pids_max: None,
            sleep_after_s: None,
        }];
        let t = build_table(&cfg, std::slice::from_ref(&app), &[], &limits, &[]);
        let tenant = &t.exact["myapp.localhost"];
        // 60/min stays 60/min on the table; the window math lives in the module.
        assert_eq!(tenant.client_rpm, 60);
        assert_eq!(tenant.app_rpm, 6);

        cfg.auto_https = false;
        cfg.base_domain = "example.com".into();
        let t = build_table(&cfg, std::slice::from_ref(&app), &[], &limits, &[]);
        let tenant = &t.exact["myapp.example.com"];
        assert_eq!(tenant.client_rpm, 0);
        assert_eq!(tenant.client_zone, "");
        assert_eq!(tenant.app_rpm, 6);
        assert_eq!(tenant.app_zone, "app:myapp:all");

        // External ingress keys per real client again: the loopback edge
        // trusts the co-located product's forwarded headers on its only
        // listener, so the per-client zone stays armed.
        cfg.external_ingress = true;
        let t = build_table(&cfg, std::slice::from_ref(&app), &[], &limits, &[]);
        let tenant = &t.exact["myapp.example.com"];
        assert_eq!(tenant.client_rpm, 60);
        assert_eq!(tenant.client_zone, "app:myapp:client");
    }

    /// Arming or disarming the hook is table content: it must bump the
    /// generation and push, not wait for a route change.
    #[test]
    fn hook_config_change_bumps_the_generation() {
        let cfg = config_for_tests();
        let app = test_app("myapp");
        let plain = build_table(&cfg, std::slice::from_ref(&app), &[], &[], &[]);
        let (prev, _) = apply_table(None, plain);
        let (again, same) = apply_table(
            Some(&prev),
            build_table(&cfg, std::slice::from_ref(&app), &[], &[], &[]),
        );
        assert!(!same, "identical tables do not push");
        assert_eq!(again.generation, prev.generation);

        let mut armed = config_for_tests();
        armed.edge_auth = Some(EdgeAuthConfig {
            socket: "/run/noite-auth/edge.sock".into(),
            secret: "hook-secret".into(),
            timeout_ms: 2000,
            cookies: Vec::new(),
            challenge_path: "/.noite/auth".into(),
            report_path: String::new(),
            owner_uid: None,
        });
        let (next, changed) = apply_table(
            Some(&prev),
            build_table(&armed, std::slice::from_ref(&app), &[], &[], &[]),
        );
        assert!(changed, "arming the hook must push");
        assert_eq!(next.generation, prev.generation + 1);
    }

    #[test]
    fn wire_shape_matches_the_go_module() {
        // Kinds serialize exactly as apps/edge/table.go expects (kebab-case).
        let cfg = config_for_tests();
        let t = table(&cfg);
        let raw = serde_json::to_value(&t).expect("table serializes");
        assert_eq!(raw["exact"]["myapp.localhost"]["kind"], "tenant");
        assert_eq!(raw["exact"]["myapp.localhost"]["project_id"], "app-myapp");
        assert_eq!(raw["generation"], 0);
        assert!(raw["exact"]["myapp.localhost"]
            .get("browser_telemetry")
            .is_none());
        assert!(raw["exact"]["api.localhost"]
            .get("browser_telemetry")
            .is_none());
        assert_eq!(raw["exact"]["api.localhost"]["upload_rpm"], 12000);
        assert_eq!(
            raw["exact"]["api.localhost"]["upload_zone"],
            "platform:client:upload"
        );
        assert!(raw["exact"]["id.localhost"].get("upload_rpm").is_none());
        assert!(raw["exact"]["myapp.localhost"].get("upload_zone").is_none());
        assert!(raw.get("api_upstream").is_none());
        // Wildcards serialize nested ({suffix, route}), never flattened:
        // the Go module decodes that exact shape (a flat route would fail
        // validation with an empty kind).
        let wild = &raw["wildcards"][0];
        assert!(wild.get("route").is_some(), "{raw}");
        assert!(wild.get("kind").is_none(), "{raw}");
        // Longest-suffix wins on the Go side too; order here is stable.
        let suffixes: Vec<&str> = t.wildcards.iter().map(|w| w.suffix.as_str()).collect();
        assert!(suffixes.contains(&".localhost"));
    }

    #[test]
    fn api_upload_zone_uses_its_own_budget_and_zero_omits_it() {
        let cfg = config_for_tests();
        let t = table(&cfg);
        let api = &t.exact["api.localhost"];
        assert_eq!(api.client_zone, "platform:client:api");
        assert_eq!(api.upload_rpm, 12000);
        assert_eq!(api.upload_zone, "platform:client:upload");
        assert_ne!(api.upload_zone, api.client_zone);
        assert_eq!(t.exact["id.localhost"].upload_rpm, 0);
        assert!(t.exact["id.localhost"].upload_zone.is_empty());

        let mut off = config_for_tests();
        off.edge.upload_rpm = 0;
        let t = table(&off);
        let api = &t.exact["api.localhost"];
        assert_eq!(api.upload_rpm, 0);
        assert!(api.upload_zone.is_empty());
        assert_eq!(api.client_zone, "platform:client:api");
    }

    fn telemetry_config() -> Config {
        let mut cfg = config_for_tests();
        cfg.tenancy = crate::config::Tenancy::Cloud;
        cfg.external_ingress = true;
        cfg.edge_auth = Some(EdgeAuthConfig {
            socket: "/run/noite-auth/edge.sock".into(),
            secret: "hook-secret".into(),
            timeout_ms: 2000,
            cookies: Vec::new(),
            challenge_path: "/.noite/auth".into(),
            report_path: String::new(),
            owner_uid: None,
        });
        cfg
    }

    #[test]
    fn browser_telemetry_requires_cloud_external_authority() {
        let cfg = telemetry_config();
        let active = table(&cfg);
        assert!(active.exact["myapp.localhost"].browser_telemetry);
        assert_eq!(active.api_upstream, cfg.caddy_api_upstream);

        let mut native = telemetry_config();
        native.tenancy = crate::config::Tenancy::Multi;
        let mut internal = telemetry_config();
        internal.external_ingress = false;
        let mut unhooked = telemetry_config();
        unhooked.edge_auth = None;
        for cfg in [native, internal, unhooked] {
            let inactive = table(&cfg);
            assert!(!inactive.exact["myapp.localhost"].browser_telemetry);
            assert!(inactive.api_upstream.is_empty());
        }
    }

    #[test]
    fn browser_telemetry_opt_out_and_environment_id_wire() {
        // An explicit opt-out row omits the flag (the Go edge reads the
        // absent field as off), while a live env route still carries its
        // environment id for beacon attribution beside the tenant route.
        // A parked env (no fleet port) carries neither.
        let cfg = telemetry_config();
        let app = test_app("myapp");
        let mut env = test_env(&app, "feat");
        let telemetry = std::collections::HashMap::from([(app.id.clone(), false)]);
        let t = build_table_with(
            &cfg,
            std::slice::from_ref(&app),
            &[],
            &[],
            std::slice::from_ref(&env),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &telemetry,
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
            &HashMap::new(),
        );
        let tenant = &t.exact["myapp.localhost"];
        assert!(!tenant.browser_telemetry);
        assert!(tenant.environment_id.is_empty());
        let raw = serde_json::to_value(&t).expect("table serializes");
        assert!(raw["exact"]["myapp.localhost"]
            .get("browser_telemetry")
            .is_none());
        let live = &t.exact["feat.myapp.localhost"];
        assert_eq!(live.kind, EdgeKind::Env);
        assert_eq!(live.environment_id, env.id);
        assert!(!live.browser_telemetry, "opted out");
        env.listen_port = None;
        let t = build_table_with(
            &cfg,
            std::slice::from_ref(&app),
            &[],
            &[],
            std::slice::from_ref(&env),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
            &HashMap::new(),
        );
        let parked = &t.exact["feat.myapp.localhost"];
        assert_eq!(parked.kind, EdgeKind::EnvParked);
        assert!(!parked.browser_telemetry && parked.environment_id.is_empty());
    }

    #[test]
    fn generation_is_monotonic_across_reloads() {
        // F6: the counter persists in the file, so a runner restart keeps
        // ordering pushes (and the module's 409 rejects anything older).
        let cfg = config_for_tests();
        let app = test_app("myapp");
        let dir = std::env::temp_dir().join(format!("noite-edge-gen-{}", app.id));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("routes.json");
        let write = |t: &EdgeTable| {
            std::fs::write(&path, serde_json::to_string_pretty(t).expect("json")).expect("write");
        };
        let load = || {
            serde_json::from_str::<EdgeTable>(&std::fs::read_to_string(&path).expect("read"))
                .expect("parse")
        };

        // Fresh file: generation starts at 1.
        let (t1, changed) = apply_table(
            None,
            build_table(&cfg, std::slice::from_ref(&app), &[], &[], &[]),
        );
        assert!(changed);
        write(&t1);
        assert_eq!(load().generation, 1);

        // Same content after a "restart" (reload from file): same generation.
        let (t2, changed) = apply_table(
            Some(&load()),
            build_table(&cfg, std::slice::from_ref(&app), &[], &[], &[]),
        );
        assert!(!changed);
        assert_eq!(t2.generation, 1);

        // Changed content: generation advances.
        let mut gone = app.clone();
        gone.listen_port = Some(20099);
        let (t3, changed) = apply_table(Some(&load()), build_table(&cfg, &[gone], &[], &[], &[]));
        assert!(changed);
        write(&t3);
        assert_eq!(load().generation, 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn asleep_apps_set_the_wake_flag() {
        let cfg = config_for_tests();
        let mut app = test_app("myapp");
        app.asleep_since = Some("t".into());
        let t = build_table(&cfg, &[app], &[], &[], &[]);
        assert!(t.exact["myapp.localhost"].asleep);
    }

    /// A pool and config whose route file lives in its own temp dir, so the
    /// push tests never share the default path (or each other's).
    async fn push_env() -> (sqlx::SqlitePool, Config, std::path::PathBuf) {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        let mut cfg = config_for_tests();
        let dir = std::env::temp_dir().join(format!("noite-edge-push-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        cfg.routes_path = dir.join("routes.json").to_string_lossy().into_owned();
        (pool, cfg, dir)
    }

    /// A stand-in for the edge's loopback admin API: `GET` reports the live
    /// generation, `POST` installs (or refuses) the posted table and counts
    /// itself. Its state survives calls, like Caddy's process-wide table.
    #[derive(Default)]
    struct Admin {
        live: std::sync::Mutex<u64>,
        posts: std::sync::atomic::AtomicUsize,
        refuse: std::sync::atomic::AtomicBool,
    }

    impl Admin {
        fn live(&self) -> u64 {
            *self
                .live
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
        fn set_live(&self, generation: u64) {
            *self
                .live
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = generation;
        }
        fn posts(&self) -> usize {
            self.posts.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    async fn admin_handler(
        axum::extract::State(admin): axum::extract::State<std::sync::Arc<Admin>>,
        method: axum::http::Method,
        body: axum::body::Bytes,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        if method == axum::http::Method::GET {
            return axum::Json(serde_json::json!({
                "generation": admin.live(),
                "routes": 0,
            }))
            .into_response();
        }
        admin
            .posts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if admin.refuse.load(std::sync::atomic::Ordering::SeqCst) {
            return (axum::http::StatusCode::CONFLICT, "stale generation").into_response();
        }
        let table: EdgeTable = serde_json::from_slice(&body).expect("posted route table");
        admin.set_live(table.generation);
        axum::Json(serde_json::json!({ "generation": table.generation })).into_response()
    }

    async fn admin_server() -> (String, std::sync::Arc<Admin>) {
        let admin = std::sync::Arc::new(Admin::default());
        let app = axum::Router::new()
            .route(
                "/edge/routes",
                axum::routing::get(admin_handler).post(admin_handler),
            )
            .with_state(std::sync::Arc::clone(&admin));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind admin");
        let addr = listener.local_addr().expect("admin addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), admin)
    }

    /// The reconcile tick calls `push_routes` every 5 s. Once the edge
    /// serves the current generation, an unchanged table must not be
    /// re-POSTed (the measured cost was ~720 full-table installs an hour).
    #[tokio::test]
    async fn an_unchanged_table_is_not_pushed_again() {
        let (pool, mut cfg, dir) = push_env().await;
        let (url, admin) = admin_server().await;
        cfg.caddy_admin_url = url;

        assert_eq!(push_routes(&pool, &cfg).await.unwrap(), Pushed::Accepted);
        assert_eq!(admin.posts(), 1, "the first build is pushed");
        assert_eq!(push_routes(&pool, &cfg).await.unwrap(), Pushed::Accepted);
        assert_eq!(
            admin.posts(),
            1,
            "an unchanged table must not be pushed again"
        );
        assert_eq!(served_generation(&cfg).await, Some(1));
        std::fs::remove_dir_all(dir).ok();
    }

    /// A table that changed is pushed at once, without waiting for the
    /// generation probe to notice anything. Only a deployed app adds a route
    /// (the pod host that used to make a fresh app visible is gone).
    #[tokio::test]
    async fn a_changed_table_is_pushed_immediately() {
        let (pool, mut cfg, dir) = push_env().await;
        let (url, admin) = admin_server().await;
        cfg.caddy_admin_url = url;

        push_routes(&pool, &cfg).await.unwrap();
        assert_eq!(admin.posts(), 1);
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "blog",
                slug: "blog",
                user_id: "local",
                subdomain: "blog.localhost",
                listen: 30100,
                internal: 30101,
            },
        )
        .await
        .expect("seed app");
        sqlx::query("UPDATE app SET status = 'running', last_deploy_sha = 'abc1234' WHERE id = ?")
            .bind(&app.id)
            .execute(&pool)
            .await
            .expect("deployed app");

        assert_eq!(push_routes(&pool, &cfg).await.unwrap(), Pushed::Accepted);
        assert_eq!(admin.posts(), 2, "a changed table is pushed at once");
        assert_eq!(served_generation(&cfg).await, Some(2));
        std::fs::remove_dir_all(dir).ok();
    }

    /// A refused push leaves the edge on the previous generation, so the
    /// next tick must try the same table again instead of believing it live.
    #[tokio::test]
    async fn a_refused_push_is_retried_on_the_next_tick() {
        let (pool, mut cfg, dir) = push_env().await;
        let (url, admin) = admin_server().await;
        cfg.caddy_admin_url = url;

        admin
            .refuse
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            push_routes(&pool, &cfg).await.unwrap(),
            Pushed::Rejected(_)
        ));
        assert_eq!(admin.posts(), 1);
        assert_eq!(admin.live(), 0, "the edge kept no table");

        admin
            .refuse
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(push_routes(&pool, &cfg).await.unwrap(), Pushed::Accepted);
        assert_eq!(admin.posts(), 2, "the same table is retried");
        assert_eq!(admin.live(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    /// An admin API that does not answer (Caddy booting or restarting) is
    /// `Unreachable`; the next tick must push again rather than skip.
    #[tokio::test]
    async fn an_unanswered_push_is_retried_on_the_next_tick() {
        let (pool, mut cfg, dir) = push_env().await;
        // A booting Caddy holds its port but answers nothing. The endpoint
        // must keep holding it: a released ephemeral port is handed to the
        // next `bind("127.0.0.1:0")`, so a parallel test's admin server could
        // be born on it, accept this push, and count a table nobody received
        // (the interleaving that flaked this test and its neighbour).
        cfg.caddy_admin_url = crate::testutil::spawn_unresponsive_endpoint().await;
        let dead: std::net::SocketAddr = cfg
            .caddy_admin_url
            .trim_start_matches("http://")
            .parse()
            .expect("loopback admin addr");
        assert!(
            tokio::net::TcpListener::bind(dead).await.is_err(),
            "no other server may be handed the unanswered admin's port"
        );

        assert_eq!(push_routes(&pool, &cfg).await.unwrap(), Pushed::Unreachable);

        let (url, admin) = admin_server().await;
        cfg.caddy_admin_url = url;
        assert_eq!(push_routes(&pool, &cfg).await.unwrap(), Pushed::Accepted);
        assert_eq!(admin.posts(), 1, "the table is pushed to the live edge");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A Caddy that restarted lost its in-memory table while the runner's
    /// file did not change: the reported generation differs, so the runner
    /// must push again instead of assuming the table is still live.
    #[tokio::test]
    async fn a_restarted_edge_gets_the_table_again() {
        let (pool, mut cfg, dir) = push_env().await;
        let (url, admin) = admin_server().await;
        cfg.caddy_admin_url = url;

        push_routes(&pool, &cfg).await.unwrap();
        assert_eq!(admin.posts(), 1);
        assert_eq!(admin.live(), 1);

        // A fresh Caddy process: empty shared state until a push or its own
        // Provision load. The runner's file has not changed.
        admin.set_live(0);
        assert_eq!(push_routes(&pool, &cfg).await.unwrap(), Pushed::Accepted);
        assert_eq!(admin.posts(), 2, "a lost table is pushed again");
        assert_eq!(admin.live(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    /// The probe reports the generation, not the routes, so a same-generation
    /// correction the GET cannot see must still land: one full push per
    /// `FULL_PUSH_INTERVAL`, even while every other tick skips.
    #[tokio::test]
    async fn a_same_generation_correction_lands_within_the_safety_interval() {
        let (pool, mut cfg, dir) = push_env().await;
        let (url, admin) = admin_server().await;
        cfg.caddy_admin_url = url;

        push_routes(&pool, &cfg).await.unwrap();
        assert_eq!(admin.posts(), 1);
        push_routes(&pool, &cfg).await.unwrap();
        assert_eq!(admin.posts(), 1, "the fresh full push allows a skip");

        // Age the last full push past the interval, as if five minutes of
        // ticks had skipped: the next tick must push the same table again.
        {
            let mut seen = LAST_FULL_PUSH
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let at = seen.get_mut(&cfg.routes_path).expect("recorded push");
            *at = std::time::Instant::now() - FULL_PUSH_INTERVAL;
        }
        assert_eq!(push_routes(&pool, &cfg).await.unwrap(), Pushed::Accepted);
        assert_eq!(admin.posts(), 2, "the safety push must go out");
        push_routes(&pool, &cfg).await.unwrap();
        assert_eq!(admin.posts(), 2, "the safety push restarts the interval");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Seed one app row plus its production target, for the committed
    /// publish tests (the legacy mark the guard runs reads this row).
    async fn committed_env(pool: &sqlx::SqlitePool) -> String {
        crate::db::ensure_boot_schema(pool)
            .await
            .expect("boot schema");
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('app-1', 'shop', 'seed', 'shop.localhost', 'git/shop/', 's3://noite/fleets/shop', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .execute(pool)
        .await
        .expect("seed app row");
        crate::deployment_target::ensure_production_target(pool, "app-1")
            .await
            .expect("production target")
            .id
    }

    /// A stale generation is refused before any mark or push: a loser that
    /// still runs cannot clobber the newer generation's route, and the
    /// committed state it left behind stays untouched.
    #[tokio::test]
    async fn a_stale_generation_is_refused_before_any_mark_or_push() {
        use crate::deployment_target::{
            advance_desired, get_target, transition, try_activate, TargetDeployStatus, TargetIntent,
        };
        let (pool, mut cfg, dir) = push_env().await;
        let target_id = committed_env(&pool).await;
        let (url, admin) = admin_server().await;
        cfg.caddy_admin_url = url;

        let old = match advance_desired(&pool, &target_id, "aaa", TargetIntent::Deploy)
            .await
            .expect("advance aaa")
        {
            crate::deployment_target::AdvanceOutcome::Advanced {
                generation,
                deployment_id,
            } => (generation, deployment_id),
            other => panic!("first advance must allocate, got {other:?}"),
        };
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
            TargetDeployStatus::Activating,
        ] {
            transition(&pool, &target_id, &old.1, old.0, next, None)
                .await
                .expect("step");
        }
        assert!(try_activate(&pool, &target_id, &old.1, old.0, None)
            .await
            .expect("activate")
            .is_applied());
        // A newer generation wins before the loser publishes.
        let new = match advance_desired(&pool, &target_id, "bbb", TargetIntent::Deploy)
            .await
            .expect("advance bbb")
        {
            crate::deployment_target::AdvanceOutcome::Advanced {
                generation,
                deployment_id,
            } => (generation, deployment_id),
            other => panic!("newer SHA must allocate, got {other:?}"),
        };
        assert_eq!(
            publish_committed_target(
                &pool,
                &cfg,
                &target_id,
                old.0,
                MarkLive {
                    app_id: "app-1".to_string(),
                    environment_id: None,
                    sha: "aaa".to_string(),
                },
            )
            .await
            .expect("publish"),
            CommittedPublish::RefusedStale {
                expected: old.0,
                current: new.0,
            }
        );
        assert_eq!(admin.posts(), 0, "a refused generation pushes nothing");
        let target = get_target(&pool, &target_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(target.serving_sha.as_deref(), Some("aaa"));
        assert_eq!(target.current_generation, new.0);
        let _ = new;
        std::fs::remove_dir_all(dir).ok();
    }

    /// The current generation marks the legacy row and pushes exactly once:
    /// the edge serves what the committed state names.
    #[tokio::test]
    async fn the_current_generation_marks_and_pushes() {
        use crate::deployment_target::{
            advance_desired, transition, try_activate, TargetDeployStatus, TargetIntent,
        };
        let (pool, mut cfg, dir) = push_env().await;
        let target_id = committed_env(&pool).await;
        // The pushed table builds from the legacy app row: a deployed app
        // with a fleet port is routable.
        sqlx::query(
            "UPDATE app SET status = 'running', listen_port = 20011, \
             last_deploy_sha = 'aaa' WHERE id = 'app-1'",
        )
        .execute(&pool)
        .await
        .expect("routable app row");
        let (url, admin) = admin_server().await;
        cfg.caddy_admin_url = url;

        let (generation, deployment_id) =
            match advance_desired(&pool, &target_id, "aaa", TargetIntent::Deploy)
                .await
                .expect("advance")
            {
                crate::deployment_target::AdvanceOutcome::Advanced {
                    generation,
                    deployment_id,
                } => (generation, deployment_id),
                other => panic!("advance must allocate, got {other:?}"),
            };
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
            TargetDeployStatus::Activating,
        ] {
            transition(&pool, &target_id, &deployment_id, generation, next, None)
                .await
                .expect("step");
        }
        assert!(
            try_activate(&pool, &target_id, &deployment_id, generation, None)
                .await
                .expect("activate")
                .is_applied()
        );
        assert_eq!(
            publish_committed_target(
                &pool,
                &cfg,
                &target_id,
                generation,
                MarkLive {
                    app_id: "app-1".to_string(),
                    environment_id: None,
                    sha: "aaa".to_string(),
                },
            )
            .await
            .expect("publish"),
            CommittedPublish::Published(Pushed::Accepted)
        );
        assert_eq!(admin.posts(), 1);
        let (sha,): (Option<String>,) =
            sqlx::query_as("SELECT last_deploy_sha FROM app WHERE id = 'app-1'")
                .fetch_one(&pool)
                .await
                .expect("read mark");
        assert_eq!(
            sha.as_deref(),
            Some("aaa"),
            "the legacy mark ran in the guard"
        );
        std::fs::remove_dir_all(dir).ok();
    }
    #[test]
    fn hold_drops_only_the_held_target() {
        let held_app = test_app("held");
        let other_app = test_app("other");
        let held_env = test_env(&other_app, "preview");
        let mut apps = vec![held_app.clone(), other_app.clone()];
        let mut envs = vec![held_env.clone()];
        let mut held = std::collections::HashSet::new();
        // Nothing held: rows pass through untouched.
        apply_hold(&mut apps, &mut envs, &held);
        assert_eq!(apps.len(), 2);
        assert_eq!(envs.len(), 1);
        // Holding production drops its app row (and with it the app's
        // custom domains, which resolve through the row) but spares the
        // other app and the environment.
        held.insert(HeldTarget::App(held_app.id.clone()));
        apply_hold(&mut apps, &mut envs, &held);
        assert_eq!(
            apps.iter().map(|app| &app.id).collect::<Vec<_>>(),
            [&other_app.id]
        );
        assert_eq!(envs.len(), 1);
        // Holding the environment drops its row but keeps the app routed.
        held.insert(HeldTarget::Env(held_env.id.clone()));
        apply_hold(&mut apps, &mut envs, &held);
        assert_eq!(
            apps.iter().map(|app| &app.id).collect::<Vec<_>>(),
            [&other_app.id]
        );

        assert!(envs.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn route_table_temp_file_is_owner_only_even_when_preexisting() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "noite-routes-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("routes.json");
        let tmp = dir.join("routes.json.tmp");
        // An interrupted previous write can leave a world-readable temp. It
        // must be tightened before the new secret is written, not after.
        tokio::fs::write(&tmp, "previous").await.unwrap();
        tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))
            .await
            .unwrap();
        write_routes_file_atomic(&path, "{\"secret\":\"value\"}")
            .await
            .unwrap();
        let mode = tokio::fs::metadata(&path)
            .await
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "routes file is owner-only");
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            "{\"secret\":\"value\"}"
        );
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }

    #[test]
    fn route_hold_releases_on_drop() {
        let target = HeldTarget::App("app-hold-drop".to_string());
        {
            let mut guard = RouteHold::hold(target.clone());
            assert!(HELD_TARGETS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&target));
            guard.release();
            assert!(!HELD_TARGETS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&target));
        }
        // Released before drop: dropping stays released.
        assert!(!HELD_TARGETS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&target));
        {
            let _guard = RouteHold::hold(target.clone());
            assert!(HELD_TARGETS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&target));
        }
        // The backstop: an unreleased guard's drop removes the hold, so an
        // unexpected early return cannot strand a route past the next tick.
        assert!(!HELD_TARGETS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&target));
    }
}
