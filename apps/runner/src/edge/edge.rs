//! Edge fallback page: Caddy's `*.{domain}` catch-all lands here for hosts
//! with no tenant route — unknown slugs, stopped apps, never-deployed apps.
//!
//! States by Host header: no app row → 404 Not found; app stopped → 503
//! Paused; app without a deploy → 404 Not deployed yet. Self-contained HTML
//! (no UI build involved), public route (own lookup, no bearer token).

use std::collections::HashMap;

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse},
};

use crate::config::is_localhost_domain;
use crate::AppState;

/// The retired pod host's label prefix (`pod-<app id>.<base>`).
pub const RETIRED_POD_PREFIX: &str = "pod-";

/// Whether `label` is the **retired pod host** shape, `pod-<uuid>`. Only that
/// exact shape ever served a pod origin, so only it stays unclaimable: an app
/// called `pod-staging` was never a pod host and keeps its name.
pub fn retired_pod_label(label: &str) -> bool {
    let Some(id) = label.strip_prefix(RETIRED_POD_PREFIX) else {
        return false;
    };
    id.len() == 36
        && id.chars().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Normalize a request host the way the Go edge's `table.go::normalizeHost`
/// does before route lookup: strip exactly one `host:port` colon, lowercase,
/// and remove exactly one trailing dot. Returns `None` for authorities that
/// can never name a served DNS host — empty, a leading dot, whitespace, more
/// than one colon, or more than one terminal dot — so a malformed log alias
/// fails closed instead of being collapsed onto a real route. This is the
/// logging/feed helper; [`super::preview_auth`]'s more forgiving auth
/// normalization stays for the preview sign-in flow.
pub(crate) fn normalize_edge_host(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.starts_with('.') || raw.chars().any(char::is_whitespace) {
        return None;
    }
    // Go's splitHostPort strips only a single colon; anything with more than
    // one colon is not a host:port authority and never matches a route.
    if raw.matches(':').count() > 1 {
        return None;
    }
    let host = match raw.split_once(':') {
        Some((host, port)) if !port.contains(']') => host,
        Some(_) => return None,
        None => raw,
    };
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return None;
    }
    Some(host.to_string())
}

/// Tenant slug from a Host header, if it addresses `{slug}.{base}` under any
/// tenant base (configured domain plus LAN/extra DNS names) and is not one
/// of the platform hosts (bare bases, api, git).
pub fn parse_edge_slug(host: &str, bases: &[String]) -> Option<String> {
    let bare = host.split_once(':').map(|(h, _)| h).unwrap_or(host);
    let bare = bare.trim().to_lowercase();
    if bare.is_empty() {
        return None;
    }
    if bases.contains(&bare) {
        return None;
    }
    // First suffix match wins; the configured domain stays primary.
    for base in bases {
        if base.trim().is_empty() {
            continue;
        }
        let Some(slug) = bare.strip_suffix(format!(".{base}").as_str()) else {
            continue;
        };
        if slug.is_empty() || slug.contains('.') {
            return None;
        }
        if slug == "api" || slug == "git" || slug == "id" {
            return None;
        }
        if slug.starts_with(RETIRED_POD_PREFIX) && retired_pod_label(slug) {
            return None;
        }
        return Some(slug.to_string());
    }
    None
}

/// Environment host `<label>.<slug>.<base>` — exactly one **stable** hostname
/// per environment (ROADMAP, Preview environments): a branch's data survives
/// its redeploys, so the address must not change per commit, and on-demand TLS
/// then issues one certificate per environment instead of one per push.
///
/// `None` for everything else. A tenant host has one label below the base,
/// so it cannot be read as `<label>.<slug>`; whether the resulting pair names
/// a real environment is the database's question (`tls_ask` and the gate ask
/// it), so a hand-written host cannot become one on its own.
pub fn parse_env_host(host: &str, bases: &[String]) -> Option<(String, String)> {
    let bare = host
        .split_once(':')
        .map(|(h, _)| h)
        .unwrap_or(host)
        .trim()
        .trim_end_matches('.')
        .to_lowercase();
    if bare.is_empty() {
        return None;
    }
    for base in bases {
        if base.trim().is_empty() {
            continue;
        }
        let Some(rest) = bare.strip_suffix(format!(".{base}").as_str()) else {
            continue;
        };
        let Some((label, slug)) = rest.split_once('.') else {
            continue;
        };
        if label.is_empty() || slug.is_empty() || slug.contains('.') {
            continue;
        }
        return Some((slug.to_string(), label.to_string()));
    }
    None
}

/// Whether an environment host is served by its own fleet. A stopped or
/// never-deployed environment keeps its host — and its certificate — but
/// answers the fallback page, exactly like a tenant site with no live fleet.
pub fn env_live(route: &crate::db::EnvironmentRoute) -> bool {
    route.listen_port.is_some()
        && route.last_deployed_at.is_some()
        && !matches!(route.desired_state, crate::models::DesiredState::Stopped)
}

pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}
/// Home URL for the "back to Noite" link, derived from the incoming Host
/// (keeps dev ports working without configuration). Visitors on a LAN/extra
/// host link back to that host, not localhost — which would resolve to their
/// own machine. No local control UI is served anymore, so the link points at
/// the bare base.
pub(crate) fn home_url(host: &str, base_domain: &str, tenant_bases: &[String]) -> String {
    let port = host
        .split_once(':')
        .map(|(_, p)| p)
        .filter(|p| !p.is_empty())
        .map(|p| format!(":{p}"))
        .unwrap_or_default();
    let bare = host
        .split_once(':')
        .map(|(h, _)| h)
        .unwrap_or(host)
        .trim()
        .to_lowercase();
    // Extra-host visitor (LAN name): the fallback page serves there too.
    if let Some(extra) = tenant_bases
        .iter()
        .find(|b| *b != base_domain && (bare == **b || bare.ends_with(format!(".{b}").as_str())))
    {
        if is_localhost_domain(base_domain) {
            return format!("http://{extra}{port}");
        }
        return format!("https://{extra}");
    }
    let name = base_domain.to_string();
    if is_localhost_domain(base_domain) {
        format!("http://{name}{port}")
    } else {
        format!("https://{name}")
    }
}

pub(crate) fn page(status: StatusCode, title: &str, body: &str, home: &str) -> impl IntoResponse {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
        <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
        <title>{title} · Noite</title>\
        <style>\
        :root {{ color-scheme: dark; }}\
        body {{ margin: 0; min-height: 100vh; display: grid; place-items: center;\
          background: #0b0e14; color: #e6e9f0;\
          font-family: ui-sans-serif, system-ui, sans-serif; }}\
        .card {{ text-align: center; max-width: 26rem; padding: 2.5rem 2rem;\
          border: 1px solid #232838; border-radius: 1rem; background: #11151f; }}\
        .code {{ font-size: 3.5rem; font-weight: 800; margin: 0; color: #7c8aff; }}\
        h1 {{ margin: 0.5rem 0; font-size: 1.5rem; }}\
        p {{ margin: 0.5rem 0 1.5rem; color: #9aa3b2; }}\
        code {{ color: #e6e9f0; }}\
        a {{ color: #7c8aff; }}\
        </style></head><body><main class=\"card\">\
        <p class=\"code\">{code}</p><h1>{title}</h1><p>{body}</p>\
        <p><a href=\"{home}\">Back to Noite</a></p>\
        </main></body></html>",
        title = escape(title),
        code = status.as_u16(),
        body = body,
        home = escape(home),
    );
    (status, Html(html))
}

/// Resolve a request host to its app: a tenant hostname by slug, anything
/// else as a registered custom hostname (`app_domain`). Returns the parsed
/// slug too (None for custom hosts) for the not-found page.
async fn app_for_host(
    state: &AppState,
    host: &str,
) -> (Option<String>, Option<crate::models::App>) {
    let cfg = &state.config;
    let bare = host
        .split_once(':')
        .map(|(h, _)| h)
        .unwrap_or(host)
        .trim()
        .trim_end_matches('.')
        .to_lowercase();
    match parse_edge_slug(host, &cfg.tenant_bases()) {
        Some(slug) => {
            let app = crate::db::get_app_by_slug(&state.pool, &slug)
                .await
                .ok()
                .flatten();
            (Some(slug), app)
        }
        None => (
            None,
            crate::db::get_app_by_domain(&state.pool, &bare)
                .await
                .ok()
                .flatten(),
        ),
    }
}

/// `forward_auth` target for an asleep site (SPEC, Scale to zero).
/// Caddy holds the visitor's request while this runs: wake the fleet, wait
/// for its health gate, answer 200 — Caddy then proxies the held request
/// unchanged, so the visitor never sees that the app was asleep. Public like
/// the other edge routes: waking an app is exactly what a request to its
/// hostname does anyway. Only a failed wake is visible (503 page).
///
/// One hostname family per fleet: a tenant/custom host wakes the app's fleet,
/// an environment host (`<label>.<slug>.<base>`) wakes that environment's.
pub async fn wake(State(state): State<AppState>, headers: HeaderMap) -> axum::response::Response {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let host = header("x-forwarded-host")
        .or_else(|| header("host"))
        .unwrap_or_default();
    let cfg = &state.config;
    let home = home_url(&host, &cfg.base_domain, &cfg.tenant_bases());
    // An environment host wakes *its* fleet (its own bucket, its own ports),
    // not the app's: the environment id, not the app id, keys the wake.
    if let Some(route) =
        super::preview_auth::resolve_environment_route(&state.pool, &cfg.tenant_bases(), &host)
            .await
    {
        let woken = crate::fleet::sleep::wake_environment(
            &state.pool,
            cfg,
            &state.procs,
            &state.logs,
            &route.id,
        )
        .await;
        return match woken {
            Ok(()) => StatusCode::OK.into_response(),
            Err(e) => {
                tracing::warn!(slug = %route.app_slug, label = %route.label, error = %e, "env wake failed");
                record_wake_failed(
                    &state.pool,
                    &route.app_id,
                    &format!("{}.{}", route.app_slug, route.label),
                )
                .await;
                page(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Unavailable",
                    &format!(
                        "The preview <code>{}</code> could not start. Try again in a moment.",
                        escape(&route.label)
                    ),
                    &home,
                )
                .into_response()
            }
        };
    }
    let (_, app) = app_for_host(&state, &host).await;
    let Some(app) = app else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let woken =
        crate::fleet::sleep::wake_app(&state.pool, cfg, &state.procs, &state.logs, &app.id).await;
    match woken {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => {
            tracing::warn!(slug = %app.slug, error = %e, "wake failed");
            record_wake_failed(&state.pool, &app.id, &app.slug).await;
            page(
                StatusCode::SERVICE_UNAVAILABLE,
                "Unavailable",
                &format!(
                    "<code>{}</code> could not start. Try again in a moment.",
                    escape(&app.name)
                ),
                &home,
            )
            .into_response()
        }
    }
}

/// Tenant-visible reason for a failed wake: the app event the UI shows next
/// to the 503 the held request answered. Best-effort — a lost event must
/// not change the response.
pub(crate) async fn record_wake_failed(pool: &sqlx::SqlitePool, app_id: &str, fleet: &str) {
    crate::telemetry::stats::record_wake_failed();
    // The full error stays in the runner log (each caller's tracing::warn);
    // the tenant-visible event carries a fixed reason, never runner internals.
    let detail = format!("a held request could not wake {fleet}; the fleet did not start");
    let _ = crate::db::insert_app_event(
        pool,
        &crate::models::new_id(),
        app_id,
        "fleet",
        "wake failed",
        &detail,
        "⚠️",
        "{}",
        "",
        &crate::models::now_iso(),
    )
    .await;
}

pub async fn edge_fallback(State(state): State<AppState>, headers: HeaderMap) -> impl IntoResponse {
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let cfg = &state.config;
    let bases = cfg.tenant_bases();
    let home = home_url(host, &cfg.base_domain, &bases);
    // An environment host (`<label>.<slug>.<base>`) resolves by environment:
    // the exact site exists for a live one, so this page answers a parked
    // environment, a label no environment owns, and the moment between a
    // change and the next Caddyfile rewrite.
    if let Some(route) =
        super::preview_auth::resolve_environment_route(&state.pool, &bases, host).await
    {
        if route.desired_state == crate::models::DesiredState::Stopped {
            return page(
                StatusCode::SERVICE_UNAVAILABLE,
                "Paused",
                &format!(
                    "Preview <code>{}</code> is paused. Start it from the dashboard to bring it back.",
                    escape(&route.label)
                ),
                &home,
            );
        }
        if !env_live(&route) {
            return page(
                StatusCode::NOT_FOUND,
                "Not deployed yet",
                &format!(
                    "Preview <code>{}</code> exists but has no deploy yet — push to its branch to launch it.",
                    escape(&route.label)
                ),
                &home,
            );
        }
        return page(
            StatusCode::SERVICE_UNAVAILABLE,
            "Starting",
            &format!(
                "Preview <code>{}</code> is starting — retry in a few seconds.",
                escape(&route.label)
            ),
            &home,
        );
    } else if let Some((slug, label)) = parse_env_host(host, &bases) {
        return page(
            StatusCode::NOT_FOUND,
            "Not found",
            &format!(
                "<code>{}</code> has no environment called <code>{}</code>.",
                escape(&slug),
                escape(&label)
            ),
            &home,
        );
    }
    // A tenant hostname resolves by slug; anything else may be a custom
    // hostname registered for one app (`app_domain`).
    let (slug, app) = app_for_host(&state, host).await;
    // A claimed delete is gone as far as this page is concerned, even before
    // its row is dropped: the delete marks the app stopped first, and a
    // stopped row used to answer "Paused" for the whole teardown (the reported
    // "deleted app still shows the paused page"). The app is not paused; it is
    // going away.
    let deleting = app
        .as_ref()
        .is_some_and(|app| crate::service::projects::deleting(&app.id));
    let app = if deleting { None } else { app };
    let Some(app) = app else {
        return match slug {
            Some(slug) => page(
                StatusCode::NOT_FOUND,
                "Not found",
                &format!(
                    "There&rsquo;s no app for this slug (<code>{}</code>).",
                    escape(&slug)
                ),
                &home,
            ),
            None => page(
                StatusCode::NOT_FOUND,
                "Not found",
                &format!("There&rsquo;s nothing at <code>{}</code>.", escape(host)),
                &home,
            ),
        };
    };
    if app.is_stopped() {
        return page(
            StatusCode::SERVICE_UNAVAILABLE,
            "Paused",
            &format!(
                "<code>{}</code> is paused. Start it from the dashboard to bring it back.",
                escape(&app.name)
            ),
            &home,
        );
    }
    if !app.is_deployed() {
        return page(
            StatusCode::NOT_FOUND,
            "Not deployed yet",
            &format!(
                "<code>{}</code> exists but has no deploy yet — push to <code>main</code> to launch it.",
                escape(&app.name)
            ),
            &home,
        );
    }
    page(
        StatusCode::SERVICE_UNAVAILABLE,
        "Starting",
        &format!(
            "<code>{}</code> is starting — retry in a few seconds.",
            escape(&app.name)
        ),
        &home,
    )
}

/// Structural allowlist for the Caddy `on_demand_tls` ask gate: platform
/// hosts (api/git + extra) are always ours; tenant slugs need a DB
/// liveness check (done by the caller). Never the `localhost` family — dev
/// has no public TLS and must not trigger issuance attempts.
pub fn tls_ask_static_ok(host: &str, base_domain: &str, extra_hosts: &[String]) -> bool {
    if is_localhost_domain(base_domain) || base_domain.trim().is_empty() {
        return false;
    }
    let bare = host
        .split_once(':')
        .map(|(h, _)| h)
        .unwrap_or(host)
        .trim()
        .trim_end_matches('.')
        .to_lowercase();
    if bare.is_empty() {
        return false;
    }
    bare == format!("api.{base_domain}")
        || bare == format!("git.{base_domain}")
        || bare == format!("id.{base_domain}")
        || extra_hosts.iter().any(|h| h.trim().to_lowercase() == bare)
}

/// Caddy `on_demand_tls` gate (`GET /v1/edge/tls-ask?domain=`): 200 only
/// for hostnames that are really ours — platform hosts statically, tenant
/// slugs when deployed and running. Public (Caddy calls without
/// credentials), read-only; unknown names get 404 so no cert is minted.
pub async fn tls_ask(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let cfg = &state.config;
    let domain = params.get("domain").map(String::as_str).unwrap_or("");
    if tls_ask_static_ok(domain, &cfg.base_domain, &cfg.control_extra_hosts) {
        return StatusCode::OK;
    }
    // An environment host — legacy two-level or flat single-label — is ours
    // when the environment exists: its own stable host means one certificate
    // per environment, and the fleet need not be up (a newly created
    // environment still gets the host it will serve on). A label no
    // environment owns is refused, so a typo can never drain CA issuance.
    if super::preview_auth::resolve_environment_route(&state.pool, &cfg.tenant_bases(), domain)
        .await
        .is_some()
    {
        return StatusCode::OK;
    }
    // A tenant hostname or a verified custom hostname. Both must belong to
    // an app that is deployed and running, so a certificate is never minted for
    // a name this fleet does not serve. A pending claim mints nothing.
    match parse_edge_slug(domain, &cfg.tenant_bases()) {
        Some(slug) => {
            if !crate::deploy::lifecycle::slug_ok(cfg, &slug) {
                return StatusCode::NOT_FOUND;
            }
            match crate::db::get_app_by_slug(&state.pool, &slug).await {
                Ok(Some(app)) if !app.is_stopped() && app.is_deployed() => StatusCode::OK,
                _ => StatusCode::NOT_FOUND,
            }
        }
        None => {
            let bare = domain
                .split_once(':')
                .map(|(h, _)| h)
                .unwrap_or(domain)
                .trim()
                .trim_end_matches('.')
                .to_lowercase();
            match crate::db::get_app_by_domain(&state.pool, &bare).await {
                Ok(Some(app)) if !app.is_stopped() && app.is_deployed() => StatusCode::OK,
                _ => StatusCode::NOT_FOUND,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bases(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_tenant_hosts() {
        assert_eq!(
            parse_edge_slug("asdf.localhost:9080", &bases(&["localhost"])),
            Some("asdf".to_string())
        );
        assert_eq!(
            parse_edge_slug("my-app.noite.now", &bases(&["noite.now"])),
            Some("my-app".to_string())
        );
    }

    #[test]
    fn parses_lan_extra_bases() {
        let lan = bases(&["localhost", "noite.local"]);
        assert_eq!(
            parse_edge_slug("test.noite.local:9080", &lan),
            Some("test".to_string())
        );
        assert_eq!(parse_edge_slug("noite.local:9080", &lan), None);
        assert_eq!(parse_edge_slug("api.noite.local", &lan), None);
        assert_eq!(parse_edge_slug("a.b.noite.local", &lan), None);
        assert_eq!(
            parse_edge_slug("test.localhost:9080", &lan),
            Some("test".to_string())
        );
        assert_eq!(parse_edge_slug("test.evil.local", &lan), None);
    }

    #[test]
    fn parses_environment_hosts() {
        let bases = bases(&["noite.now", "noite.local"]);
        assert_eq!(
            parse_env_host("feat-x.test.noite.now", &bases),
            Some(("test".to_string(), "feat-x".to_string()))
        );
        assert_eq!(
            parse_env_host("feat-x.test.noite.local:9080", &bases),
            Some(("test".to_string(), "feat-x".to_string()))
        );
        assert_eq!(
            parse_env_host("FEAT-X.Test.Noite.Now.", &bases),
            Some(("test".to_string(), "feat-x".to_string()))
        );
        // A label with a dash suffix (`unique_label`) still parses.
        assert_eq!(
            parse_env_host("feat-x-2.my--app.noite.now", &bases),
            Some(("my--app".to_string(), "feat-x-2".to_string()))
        );
    }

    #[test]
    fn environment_hosts_never_collide_with_tenant_hosts() {
        let bases = bases(&["noite.now", "localhost", "noite.local"]);
        // A tenant host has one label below the base.
        assert_eq!(parse_env_host("test.noite.now", &bases), None);
        assert_eq!(parse_env_host("app.noite.now", &bases), None);
        assert_eq!(parse_env_host("api.noite.now", &bases), None);
        assert_eq!(parse_env_host("git.noite.now", &bases), None);
        assert_eq!(parse_env_host("noite.now", &bases), None);
        // Three labels below the base are not an environment either (the old
        // `app-0.preview.{slug}.{base}` shape): `<label>.<slug>` is exactly
        // two.
        assert_eq!(parse_env_host("app-0.preview.test.noite.now", &bases), None);
        assert_eq!(parse_env_host("pod-1.preview.test.noite.now", &bases), None);
        assert_eq!(parse_env_host("x.preview.test.noite.now", &bases), None);
        // Any two-label pair *may* be an environment host now that the preview
        // hosts are gone; the row is what decides (tls_ask, the gate).
        assert_eq!(
            parse_env_host("preview.test.noite.now", &bases),
            Some(("test".to_string(), "preview".to_string()))
        );
        assert_eq!(
            parse_env_host("app-0.test.noite.now", &bases),
            Some(("test".to_string(), "app-0".to_string()))
        );
        // A custom domain is not on a tenant base at all.
        assert_eq!(parse_env_host("feat-x.test.example.com", &bases), None);
        assert_eq!(parse_env_host("feat-x.test.evil.noite.now", &bases), None);
        // Empty pieces, no slug, too many labels.
        assert_eq!(parse_env_host(".test.noite.now", &bases), None);
        assert_eq!(parse_env_host("feat-x..noite.now", &bases), None);
        assert_eq!(parse_env_host("a.b.c.noite.now", &bases), None);
        assert_eq!(parse_env_host("", &bases), None);
        // The dev base has tenant hosts too (`test.localhost`).
        assert_eq!(
            parse_env_host("feat-x.test.localhost", &bases),
            Some(("test".to_string(), "feat-x".to_string()))
        );
    }

    #[test]
    fn environment_hosts_are_not_tenant_hosts() {
        // No host may resolve to two different fleets: whatever the tenant
        // parser claims, the environment parser must refuse.
        let bases = bases(&["noite.now", "noite.local", "localhost"]);
        for host in [
            "feat-x.test.noite.now",
            "feat-x.test.noite.local",
            "feat-x.test.localhost",
            "test.noite.now",
            "shop.noite.local",
            "shop.localhost",
            // Two labels that are not a platform host: the environment parser
            // claims it (the app `b` would have to exist, which is a DB
            // question), the tenant parser never does.
            "a.b.noite.now",
        ] {
            let env = parse_env_host(host, &bases);
            let tenant = parse_edge_slug(host, &bases);
            assert!(
                env.is_some() ^ tenant.is_some(),
                "{host}: env {env:?} tenant {tenant:?}"
            );
        }
        // A four-label host is neither: the old pod/preview shapes are gone.
        let host = "x.preview.test.noite.now";
        assert_eq!(parse_env_host(host, &bases), None);
        assert_eq!(parse_edge_slug(host, &bases), None);
    }

    #[test]
    fn tls_gate_allows_platform_hosts() {
        let extra = vec!["xyz-123.wild.example".to_string()];
        assert!(tls_ask_static_ok("api.noite.now", "noite.now", &[]));
        assert!(tls_ask_static_ok("git.noite.now", "noite.now", &[]));
        assert!(tls_ask_static_ok(
            "XYZ-123.wild.example",
            "noite.now",
            &extra
        ));
        assert!(!tls_ask_static_ok("evil.com", "noite.now", &extra));
        // A retired control label is a tenant slug now, not a platform host:
        // the TLS gate answers it via the slug/DB path, not statically.
        assert!(!tls_ask_static_ok("app.noite.now", "noite.now", &[]));
        assert!(!tls_ask_static_ok("test.noite.now", "noite.now", &[]));
        assert!(!tls_ask_static_ok("noite.now", "noite.now", &[]));
        assert!(!tls_ask_static_ok("app.noite.now", "localhost", &[]));
        // The dev `*.localhost` base mints nothing either: it is plain http.
        assert!(!tls_ask_static_ok(
            "app.noite.localhost",
            "noite.localhost",
            &[]
        ));
        assert!(!tls_ask_static_ok("anything", "", &[]));
        // A trailing-dot FQDN is the same name (DNS root).
        assert!(tls_ask_static_ok("API.NOITE.NOW.", "noite.now", &[]));
        assert!(!tls_ask_static_ok(".", "noite.now", &[]));
    }

    #[test]
    fn rejects_platform_hosts() {
        let dev = bases(&["localhost"]);
        assert_eq!(parse_edge_slug("localhost:9080", &dev), None);
        // No control host is served: `app` is a plain tenant slug.
        assert_eq!(
            parse_edge_slug("app.localhost", &dev),
            Some("app".to_string())
        );
        let prod = bases(&["noite.now"]);
        assert_eq!(parse_edge_slug("api.noite.now", &prod), None);
        assert_eq!(parse_edge_slug("git.noite.now", &prod), None);
        // A retired control label resolves as a tenant slug: nothing
        // reserves it, so the edge wakes and serves it like any other.
        assert_eq!(
            parse_edge_slug("app.noite.now", &prod),
            Some("app".to_string())
        );
        // The retired pod origin namespace stays unroutable.
        assert_eq!(
            parse_edge_slug("pod-0f4b0f6e-5a8e-4a0e-9c3f-2b1d0c9e8f7a.noite.now", &prod),
            None
        );
        assert_eq!(
            parse_edge_slug("pod-staging.noite.now", &prod),
            Some("pod-staging".to_string())
        );
        assert_eq!(parse_edge_slug("a.b.localhost", &dev), None);
        assert_eq!(parse_edge_slug("", &dev), None);
    }

    #[test]
    fn home_url_shapes() {
        assert_eq!(
            home_url("asdf.localhost:9080", "localhost", &bases(&["localhost"])),
            "http://localhost:9080"
        );
        // The dev stack's `*.localhost` base: plain http, the visitor's port.
        assert_eq!(
            home_url(
                "asdf.noite.localhost:9080",
                "noite.localhost",
                &bases(&["noite.localhost"])
            ),
            "http://noite.localhost:9080"
        );
        // No control host is served: the link points at the bare base.
        assert_eq!(
            home_url("x.noite.now", "noite.now", &bases(&["noite.now"])),
            "https://noite.now"
        );
    }

    #[test]
    fn home_url_links_lan_visitors_home() {
        let lan = bases(&["localhost", "noite.local"]);
        assert_eq!(
            home_url("test.noite.local:9080", "localhost", &lan),
            "http://noite.local:9080"
        );
        assert_eq!(
            home_url("noite.local", "localhost", &lan),
            "http://noite.local"
        );
        // Base visitors are unaffected by the extra host.
        assert_eq!(
            home_url("asdf.localhost:9080", "localhost", &lan),
            "http://localhost:9080"
        );
    }

    #[test]
    fn escapes_html() {
        assert_eq!(escape("<a>&\""), "&lt;a&gt;&amp;&quot;");
    }
}
