//! Flat preview hostnames + runner-owned preview auth (SPEC-V2 §5.3).
//!
//! Cloudflare Universal SSL covers `*.<base>` (one DNS label), never
//! `*.*.<base>`, so every v2 preview serves on a single flat label:
//!
//! ```text
//! <slug-prefix>-p-<hash8>.<base>
//! ```
//!
//! * `slug-prefix`: the project slug truncated to ≤ 48 chars (trailing `-`
//!   stripped; `preview` when nothing survives).
//! * `hash8`: 8 lowercase hex chars of SHA-256 over
//!   `project_id + "\n" + source_ref`.
//!
//! Routing resolves by **exact hostname lookup** ([`find_flat_preview`]) —
//! never by splitting on hyphens, which a slug may itself contain. The edge
//! table carries the flat host beside the legacy two-level host; the gate
//! accepts either, but the flat host is canonical for new previews.
//!
//! Unauthenticated hits to a private preview bounce to the runner's own
//! [`PREVIEW_AUTH_PATH`] on `api.<base>`, which authorizes the visitor's
//! passkey session (never a bearer: sessions carry standing, bearers carry
//! capabilities, and this endpoint mints standing-bound codes) against its
//! live `project:preview` entitlement and — when held — mints a one-time
//! code bound to (host, environment, target, principal). The browser
//! follows the code to the preview host's [`PREVIEW_HAND_BACK_PATH`],
//! which Caddy rewrites to [`PREVIEW_EXCHANGE_PATH`]: the exchange consumes
//! the code exactly once, re-checks the principal and its entitlement, and
//! sets the host-only `__noite_preview` cookie. Without a session the
//! visitor gets the passkey sign-in page first (with a same-origin `next`
//! hop back here). Bearer `Authorization` access for programmatic clients
//! never touches this flow: the gate admits live `project:preview` grants
//! directly.

use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

use crate::api::farol_auth::{self, AuthLimits};
use crate::authority::{self, Access, Scope};
use crate::config::is_localhost_domain;
use crate::models::{new_id, now_iso};
use crate::{db, AppState};

use super::edge::page;
use super::env_gate;

/// Runner-owned auth bounce for private previews (SPEC-V2 §5.3): reached at
/// [`crate::config::Config::public_api_origin`] + [`PREVIEW_AUTH_PATH`]
/// (`https://api.<base>` under every tenant base), public (it authenticates
/// with the visitor's passkey session cookie, never a runner bearer; a
/// browser following the gate redirect carries no bearer).
pub const PREVIEW_AUTH_PATH: &str = "/api/v1/preview-auth";
/// Temporary `/v2` alias for the browser flow during the v2 → v1 cutover.
pub const LEGACY_PREVIEW_AUTH_PATH: &str = "/v2/preview-auth";

/// Server-side code exchange, reached only through Caddy's rewrite of the
/// preview host's [`PREVIEW_HAND_BACK_PATH`]. Public like the other edge
/// hand-offs: the one-time code in the query is the credential, and the
/// handler consumes it before admitting anyone.
pub const PREVIEW_EXCHANGE_PATH: &str = "/v1/edge/preview-auth";

/// The hand-back path on every gated preview host (Caddy `handle`).
pub const PREVIEW_HAND_BACK_PATH: &str = "/__noite/preview-auth";

/// One-time code TTL: one browser redirect, so seconds.
pub const PREVIEW_CODE_TTL_S: i64 = 60;

/// Longest slug prefix in a flat hostname: 48 + `-p-` (3) + hash (8) = 59,
/// inside the 63-char DNS label limit.
pub const MAX_SLUG_PREFIX: usize = 48;

/// 8-char lowercase digest of `(project_id, source_ref)`.
pub fn preview_hash8(project_id: &str, source_ref: &str) -> String {
    let mut h = Sha256::new();
    h.update(project_id.as_bytes());
    h.update(b"\n");
    h.update(source_ref.as_bytes());
    h.finalize()[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn slug_prefix(slug: &str) -> String {
    let mut out = String::with_capacity(MAX_SLUG_PREFIX);
    for c in slug.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= MAX_SLUG_PREFIX {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "preview".to_string()
    } else {
        out
    }
}

/// The canonical flat hostname for one preview target under one base.
pub fn flat_preview_hostname(slug: &str, project_id: &str, source_ref: &str, base: &str) -> String {
    format!(
        "{}-p-{}.{base}",
        slug_prefix(slug),
        preview_hash8(project_id, source_ref)
    )
    .to_lowercase()
}

/// One environment's identity as flat-host ownership needs it. Both the
/// telemetry tick (full `Environment` rows) and the requests feed
/// (`EnvironmentRoute` rows) project into this shape, so both build the
/// ownership map from the same fields.
#[derive(Clone, Copy)]
pub struct FlatHostEnv<'a> {
    pub slug: &'a str,
    pub app_id: &'a str,
    pub environment_id: &'a str,
    pub git_ref: &'a str,
}

/// Canonical flat hosts rendered by exactly one environment across the whole
/// routed inventory, mapped to that `(app id, environment id)`. `envs` must
/// be every environment row the edge may publish (parked ones included), not
/// just live fleets: a parked rival can still render a hostname.
///
/// A hostname two rows render is ambiguous — a same-ref teardown duplicate,
/// or two projects that render the same label. The edge table publishes one
/// arbitrary winner, so neither project may claim the name's traffic: that
/// would disclose the other's request metadata to both feeds. Ambiguous
/// hostnames are omitted (their traffic stays unattributed, fail closed)
/// rather than attributed to a guessed owner.
///
/// Built once per tick / once per requests read (never per log line).
/// Tenant, legacy environment and verified custom precedence stays with the
/// caller's lookups; a generated flat hostname can never spell a platform
/// host (`api`/`git`) because it always carries the `-p-<hash8>` seam.
pub fn unique_flat_hosts(
    envs: &[FlatHostEnv<'_>],
    bases: &[String],
) -> HashMap<String, (String, String)> {
    unique_flat_owners(envs.iter().flat_map(|env| {
        bases.iter().map(move |base| {
            (
                flat_preview_hostname(env.slug, env.app_id, env.git_ref, base),
                env.app_id.to_string(),
                env.environment_id.to_string(),
            )
        })
    }))
}

/// The ownership collapse behind [`unique_flat_hosts`], over already-rendered
/// `(host, app id, environment id)` rows: exactly one row owns a host, two or
/// more make it ambiguous. Split out so tests can inject duplicate rendered
/// keys directly instead of constructing two inputs that really collide.
fn unique_flat_owners(
    rows: impl Iterator<Item = (String, String, String)>,
) -> HashMap<String, (String, String)> {
    let mut owners: HashMap<String, Option<(String, String)>> = HashMap::new();
    for (host, app_id, environment_id) in rows {
        owners
            .entry(host)
            .and_modify(|owner| *owner = None)
            .or_insert_with(|| Some((app_id, environment_id)));
    }
    owners
        .into_iter()
        .filter_map(|(host, owner)| owner.map(|owner| (host, owner)))
        .collect()
}

/// Exact-hostname lookup of a preview environment by its flat host: `host`
/// must equal the computed flat hostname byte for byte (after the same
/// normalization the edge applies). Returns the route and the base it
/// matched under. Never splits on hyphens: a slug may contain them.
pub fn find_flat_preview<'a>(
    envs: &'a [db::EnvironmentRoute],
    host: &str,
    bases: &[String],
) -> Option<(&'a db::EnvironmentRoute, String)> {
    let bare = host
        .split_once(':')
        .map(|(h, _)| h)
        .unwrap_or(host)
        .trim()
        .trim_end_matches('.')
        .to_lowercase();
    if bare.is_empty() || bare.contains("://") {
        return None;
    }
    for base in bases {
        let base = base.trim().trim_matches('.').to_lowercase();
        if base.is_empty() {
            continue;
        }
        let Some(label) = bare.strip_suffix(base.as_str()) else {
            continue;
        };
        let Some(label) = label.strip_suffix('.') else {
            continue;
        };
        if label.is_empty() || label.contains('.') {
            continue;
        }
        for env in envs {
            if bare == flat_preview_hostname(&env.app_slug, &env.app_id, &env.git_ref, &base) {
                return Some((env, base));
            }
        }
    }
    None
}
/// Whether a computed flat preview hostname is already taken by a tenant
/// slug host or a verified custom domain. Tenants win every host collision
/// on the edge, so a preview whose flat host is taken would bounce its grant
/// token at a tenant-owned host: the preview create is refused instead, and
/// the resolvers below skip such hosts (matching the edge).
pub async fn flat_host_shadowed(
    pool: &sqlx::SqlitePool,
    bases: &[String],
    host: &str,
) -> sqlx::Result<bool> {
    let bare = host
        .split_once(':')
        .map(|(h, _)| h)
        .unwrap_or(host)
        .trim()
        .trim_end_matches('.')
        .to_lowercase();
    if bare.is_empty() {
        return Ok(false);
    }
    if crate::db::verified_domain_owner(pool, &bare)
        .await?
        .is_some()
    {
        return Ok(true);
    }
    for base in bases {
        let base = base.trim().trim_matches('.').to_lowercase();
        if base.is_empty() {
            continue;
        }
        let Some(label) = bare.strip_suffix(base.as_str()) else {
            continue;
        };
        let Some(label) = label.strip_suffix('.') else {
            continue;
        };
        if label.is_empty() || label.contains('.') {
            continue;
        }
        if crate::db::get_app_by_slug(pool, label).await?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}
/// Resolve a request host to its environment route: the legacy two-level
/// host (`<label>.<slug>.<base>`) first, then the flat single-label hostname
/// by exact lookup. `None` when no environment owns the host — whether the
/// shape is unknown, the label simply names nothing, or the flat host lost
/// to a tenant slug host or a verified custom domain (the edge serves the
/// tenant there, so the resolver must not hand it to the preview).
pub async fn resolve_environment_route(
    pool: &sqlx::SqlitePool,
    bases: &[String],
    host: &str,
) -> Option<db::EnvironmentRoute> {
    if let Some((slug, label)) = super::edge::parse_env_host(host, bases) {
        if let Ok(Some(route)) = db::environment_route(pool, &slug, &label).await {
            // A legacy host spelling a verified custom domain belongs to
            // that domain's app on the edge (same fail-closed skip).
            if flat_host_shadowed(pool, bases, host).await.unwrap_or(true) {
                return None;
            }
            return Some(route);
        }
    }
    if let Ok(envs) = db::list_environment_routes(pool).await {
        if let Some((route, _)) = find_flat_preview(&envs, host, bases) {
            // A shadowed flat host belongs to a tenant or custom domain: a
            // database error skips the route (fail closed, like the edge).
            if flat_host_shadowed(pool, bases, host).await.unwrap_or(true) {
                return None;
            }
            return Some(route.clone());
        }
    }
    None
}

/// Normalize a request host the way the edge does before matching: strip any
/// port, trim dots, lowercase. Attribution uses the same normalized hostname
/// for tenant, legacy environment, verified custom and flat resolution — a
/// dotted tenant or custom host must not miss its higher-precedence route and
/// be credited to a preview. The gate and the exchange compare normalized
/// hosts too, so a code minted for `host` never validates on `other-host`
/// (or on `host` with a smuggled port/path).
pub(crate) fn normalize_preview_host(host: &str) -> String {
    host.split_once(':')
        .map(|(h, _)| h)
        .unwrap_or(host)
        .trim()
        .trim_matches('.')
        .to_lowercase()
}

/// The live preview target backing an environment row, if the unified
/// target exists: `deployment_target[app_id, source_ref = env.git_ref]`.
/// `None` for legacy environments with no target row — then only a
/// project-level entitlement admits. `Err` is a database failure, never a
/// verdict: callers fail closed.
pub(crate) async fn preview_target_id(
    pool: &sqlx::SqlitePool,
    env: &db::EnvironmentRoute,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM deployment_target WHERE app_id = ? AND source_ref = ? LIMIT 1",
    )
    .bind(&env.app_id)
    .bind(&env.git_ref)
    .fetch_optional(pool)
    .await
}

/// Whether a principal may open a private preview of this environment
/// right now: the principal exists and is not disabled, and a live
/// entitlement carries `project:preview` on the project — or on this
/// target when the unified target exists (a project grant covers its
/// targets; a target grant never widens). Entitlements only (standing):
/// bearer grants never authorize the browser flow. `Err` is a database
/// failure, never a verdict: callers fail closed.
pub(crate) async fn principal_may_preview(
    pool: &sqlx::SqlitePool,
    principal_id: &str,
    project_id: &str,
    target_id: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let info = authority::principal_info(pool, principal_id).await?;
    let Some(info) = info else {
        return Ok(false);
    };
    if info.disabled {
        return Ok(false);
    }
    let held = authority::grants::entitlements_for_principal(pool, principal_id).await?;
    Ok(held.iter().any(|e| {
        Access {
            grant_id: e.id.clone(),
            principal_id: principal_id.to_string(),
            scopes: e.scopes.clone(),
            resource: e.resource.clone(),
            expires_at: None,
        }
        .allows(Scope::ProjectPreview, Some(project_id), target_id)
    }))
}

fn mint_preview_code() -> String {
    let bytes: [u8; 32] = rand::random();
    let mut out = String::with_capacity(67);
    out.push_str("pc_");
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn mint_preview_session_token() -> String {
    let bytes: [u8; 32] = rand::random();
    let mut out = String::with_capacity(67);
    out.push_str("ps_");
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn preview_scheme(state: &AppState) -> &'static str {
    if is_localhost_domain(&state.config.base_domain) {
        "http"
    } else {
        "https"
    }
}

/// A 302 whose `Location` may carry attacker-shaped query material: the
/// value is already percent-encoded by the caller, and an unrepresentable
/// value is a bug, never something to forward. `no-store` throughout:
/// these redirects carry or follow single-use secrets.
fn bounce(location: &str) -> Response {
    let mut resp = StatusCode::FOUND.into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    match header::HeaderValue::from_str(location) {
        Ok(value) => {
            resp.headers_mut().insert(header::LOCATION, value);
        }
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    }
    resp
}

/// No live session: send the visitor to the passkey sign-in page with a
/// same-origin `next` hop back to this exact authorize URL. The login
/// page only follows `next` when it is a rooted same-host path, and the
/// server builds it from a validated host + sanitized return — the raw
/// query is never reflected.
fn signin_bounce(host: &str, ret: &str) -> Response {
    let next = format!(
        "{PREVIEW_AUTH_PATH}?host={}&return={}",
        percent_encode(host),
        percent_encode(&env_gate::safe_return_path(Some(ret))),
    );
    bounce(&format!("/auth/signin?next={}", percent_encode(&next)))
}

fn auth_unavailable() -> Response {
    farol_auth::deny(
        StatusCode::SERVICE_UNAVAILABLE,
        "authority_unavailable",
        "Runner authority unavailable",
        None,
    )
}

#[derive(serde::Deserialize)]
struct PreviewAuthQuery {
    host: String,
    #[serde(default, rename = "return")]
    ret: String,
}

/// `GET /api/v1/preview-auth?host=&return=`: the gate's challenge target.
/// Authorizes the visitor's passkey session — never a bearer — against its
/// live `project:preview` entitlement on this preview's project (or
/// target), then mints a one-time code bound to (host, environment,
/// target, principal) and bounces the browser to the preview host's
/// hand-back path. No session → the sign-in page (with a `next` hop back
/// here); unknown host → 404; no entitlement → 403. A public preview needs
/// no code and bounces straight back to the requested path.
async fn preview_auth(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PreviewAuthQuery>,
) -> Response {
    let host = normalize_preview_host(&q.host);
    if host.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let token = match farol_auth::session_token_from(&headers) {
        Some(token) => token,
        None => return signin_bounce(&host, &q.ret),
    };
    let session = match authority::load_session(&state.pool, &token).await {
        Ok(session) => session,
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "preview-auth session lookup failed"
            );
            return auth_unavailable();
        }
    };
    let Some(info) = session else {
        return signin_bounce(&host, &q.ret);
    };
    let bases = state.config.tenant_bases();
    let Some(route) = resolve_environment_route(&state.pool, &bases, &host).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let back = env_gate::safe_return_path(Some(&q.ret));
    if route.public {
        // Public previews render no gate; a signed-in visitor asking for a
        // code gets a straight bounce instead of a needless secret.
        return bounce(&format!("{}://{host}{back}", preview_scheme(&state)));
    }
    let target = match preview_target_id(&state.pool, &route).await {
        Ok(target) => target,
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "preview-auth target lookup failed"
            );
            return auth_unavailable();
        }
    };
    let allowed = match principal_may_preview(
        &state.pool,
        &info.principal_id,
        &route.app_id,
        target.as_deref(),
    )
    .await
    {
        Ok(allowed) => allowed,
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "preview-auth entitlement lookup failed"
            );
            return auth_unavailable();
        }
    };
    if !allowed {
        let _ = authority::write_audit(
            &state.pool,
            &authority::AuditEntry {
                actor_id: info.principal_id.clone(),
                grant_id: String::new(),
                action: "preview_auth.issue".to_string(),
                project_id: Some(route.app_id.clone()),
                target_id: target.clone(),
                sha: None,
                scopes: vec![Scope::ProjectPreview],
                outcome: "refused_no_entitlement".to_string(),
            },
        )
        .await;
        return page(
            StatusCode::FORBIDDEN,
            "Private preview",
            "<p>This preview is private and your passkey identity holds no \
             <code>project:preview</code> access on it. Ask an operator for \
             access, then reopen the preview.</p>",
            &state.config.public_api_origin(),
        )
        .into_response();
    }
    let code = mint_preview_code();
    let now = now_iso();
    let expires = (chrono::Utc::now() + chrono::Duration::seconds(PREVIEW_CODE_TTL_S)).to_rfc3339();
    if let Err(e) = sqlx::query(
        "INSERT INTO preview_auth_code (id, code_digest, host, env_id, target_id, \
         principal_id, return_path, created_at, expires_at, consumed_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL)",
    )
    .bind(new_id())
    .bind(authority::bearer_digest(&code))
    .bind(&host)
    .bind(&route.id)
    .bind(&target)
    .bind(&info.principal_id)
    .bind(&back)
    .bind(&now)
    .bind(&expires)
    .execute(&state.pool)
    .await
    {
        tracing::error!(error = format!("{e:#}"), "preview-auth code mint failed");
        return auth_unavailable();
    }
    let _ = authority::write_audit(
        &state.pool,
        &authority::AuditEntry {
            actor_id: info.principal_id.clone(),
            grant_id: String::new(),
            action: "preview_auth.issue".to_string(),
            project_id: Some(route.app_id.clone()),
            target_id: target.clone(),
            sha: None,
            scopes: vec![Scope::ProjectPreview],
            outcome: "ok".to_string(),
        },
    )
    .await;
    bounce(&format!(
        "{}://{host}{}?code={}",
        preview_scheme(&state),
        PREVIEW_HAND_BACK_PATH,
        percent_encode(&code),
    ))
}

#[derive(serde::Deserialize)]
struct PreviewExchangeQuery {
    code: String,
}

#[allow(clippy::type_complexity)]
type StoredCode = (
    String,         // id
    String,         // host
    String,         // env_id
    Option<String>, // target_id
    String,         // principal_id
    String,         // return_path
    String,         // expires_at (NOT NULL)
    Option<String>, // consumed_at
);

/// `GET /v1/edge/preview-auth?code=`: the preview host's hand-back,
/// reached only through Caddy's rewrite. Resolves the held host to its
/// environment first (unknown → 404), then claims the code atomically:
/// the single winning `UPDATE ... WHERE consumed_at IS NULL` exchanges,
/// every loser reads "already used". The winner re-checks the principal
/// (not disabled), its live entitlement, AND that the target still equals
/// the one bound at mint — a post-issue revocation or retarget burns the
/// code and admits nobody — then mints the host-only cookie session and
/// redirects to the return path stored at mint (the query carries no
/// return; nothing attacker-supplied is reflected). A code for another
/// host is a 404, never a bounce.
async fn preview_exchange(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PreviewExchangeQuery>,
) -> Response {
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .map(normalize_preview_host)
        .unwrap_or_default();
    let bases = state.config.tenant_bases();
    let Some(route) = resolve_environment_route(&state.pool, &bases, &host).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let home = state.config.public_api_origin();
    let code = q.code.trim();
    if code.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let digest = authority::bearer_digest(code);
    let row: Option<StoredCode> = sqlx::query_as(
        "SELECT id, host, env_id, target_id, principal_id, return_path, expires_at, consumed_at \
         FROM preview_auth_code WHERE code_digest = ?",
    )
    .bind(&digest)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    let Some((
        id,
        code_host,
        env_id,
        stored_target,
        principal_id,
        return_path,
        expires_at,
        consumed,
    )) = row
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if code_host != host || env_id != route.id {
        // A code for another host (or another environment on this host,
        // which the resolver above already pins) never exchanges here.
        return StatusCode::NOT_FOUND.into_response();
    }
    if consumed.is_some() {
        let _ = authority::write_audit(
            &state.pool,
            &authority::AuditEntry {
                actor_id: principal_id.clone(),
                grant_id: String::new(),
                action: "preview_auth.exchange".to_string(),
                project_id: Some(route.app_id.clone()),
                target_id: None,
                sha: None,
                scopes: vec![Scope::ProjectPreview],
                outcome: "refused_consumed".to_string(),
            },
        )
        .await;
        return page(
            StatusCode::BAD_REQUEST,
            "Preview link used",
            "<p>This preview sign-in link was already used. Reopen the preview \
             to sign in again.</p>",
            &home,
        )
        .into_response();
    }
    if expires_at <= now_iso() {
        let _ = authority::write_audit(
            &state.pool,
            &authority::AuditEntry {
                actor_id: principal_id.clone(),
                grant_id: String::new(),
                action: "preview_auth.exchange".to_string(),
                project_id: Some(route.app_id.clone()),
                target_id: None,
                sha: None,
                scopes: vec![Scope::ProjectPreview],
                outcome: "refused_expired".to_string(),
            },
        )
        .await;
        return page(
            StatusCode::BAD_REQUEST,
            "Preview link expired",
            "<p>This preview sign-in link expired. Reopen the preview to sign \
             in again.</p>",
            &home,
        )
        .into_response();
    }
    // Atomic single-use: exactly one exchange wins the claim; concurrent
    // losers (and replays) read "already used".
    let won: Option<String> = sqlx::query_scalar(
        "UPDATE preview_auth_code SET consumed_at = ? WHERE id = ? AND consumed_at IS NULL \
         RETURNING id",
    )
    .bind(now_iso())
    .bind(&id)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    if won.is_none() {
        return page(
            StatusCode::BAD_REQUEST,
            "Preview link used",
            "<p>This preview sign-in link was already used. Reopen the preview \
             to sign in again.</p>",
            &home,
        )
        .into_response();
    }
    // Post-claim liveness: a principal disabled — or an entitlement revoked —
    // after the mint burns the code and admits nobody (fail closed; the
    // visitor re-issues once access is restored).
    let live = match preview_target_id(&state.pool, &route).await {
        Ok(target) => target,
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "preview exchange target lookup failed"
            );
            return page(
                StatusCode::SERVICE_UNAVAILABLE,
                "Preview unavailable",
                "<p>The preview authority is unavailable. Try again in a moment.</p>",
                &home,
            )
            .into_response();
        }
    };
    // The code binds the target seen at mint: a retarget (deleted and
    // recreated target row) between mint and exchange fails closed — the
    // visitor re-issues against the current target.
    if stored_target != live {
        return StatusCode::NOT_FOUND.into_response();
    }
    let allowed =
        match principal_may_preview(&state.pool, &principal_id, &route.app_id, live.as_deref())
            .await
        {
            Ok(allowed) => allowed,
            Err(e) => {
                tracing::error!(
                    error = format!("{e:#}"),
                    "preview exchange entitlement lookup failed"
                );
                return page(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Preview unavailable",
                    "<p>The preview authority is unavailable. Try again in a moment.</p>",
                    &home,
                )
                .into_response();
            }
        };
    if !allowed {
        let _ = authority::write_audit(
            &state.pool,
            &authority::AuditEntry {
                actor_id: principal_id.clone(),
                grant_id: String::new(),
                action: "preview_auth.exchange".to_string(),
                project_id: Some(route.app_id.clone()),
                target_id: live.clone(),
                sha: None,
                scopes: vec![Scope::ProjectPreview],
                outcome: "refused_no_entitlement".to_string(),
            },
        )
        .await;
        return page(
            StatusCode::FORBIDDEN,
            "Private preview",
            "<p>Your passkey identity no longer holds <code>project:preview</code> \
             access on this preview. Ask an operator for access, then reopen \
             the preview.</p>",
            &home,
        )
        .into_response();
    }
    let token = mint_preview_session_token();
    let now = now_iso();
    let expires =
        (chrono::Utc::now() + chrono::Duration::seconds(env_gate::COOKIE_TTL_S)).to_rfc3339();
    if let Err(e) = sqlx::query(
        "INSERT INTO preview_session (id, token_digest, env_id, target_id, principal_id, \
         created_at, expires_at, revoked_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, NULL)",
    )
    .bind(new_id())
    .bind(authority::bearer_digest(&token))
    .bind(&route.id)
    .bind(&live)
    .bind(&principal_id)
    .bind(&now)
    .bind(&expires)
    .execute(&state.pool)
    .await
    {
        tracing::error!(error = format!("{e:#}"), "preview session mint failed");
        return page(
            StatusCode::SERVICE_UNAVAILABLE,
            "Preview unavailable",
            "<p>The preview authority is unavailable. Try again in a moment.</p>",
            &home,
        )
        .into_response();
    }
    let _ = authority::write_audit(
        &state.pool,
        &authority::AuditEntry {
            actor_id: principal_id.clone(),
            grant_id: String::new(),
            action: "preview_auth.exchange".to_string(),
            project_id: Some(route.app_id.clone()),
            target_id: live.clone(),
            sha: None,
            scopes: vec![Scope::ProjectPreview],
            outcome: "ok".to_string(),
        },
    )
    .await;
    let mut resp = bounce(&return_path);
    resp.headers_mut().insert(
        header::SET_COOKIE,
        header::HeaderValue::from_str(&env_gate::cookie_header(&state.config, &token))
            .expect("preview session token is hex"),
    );
    resp
}

/// Admit one request on a preview session cookie: the row must be live and
/// unexpired, bound to this environment, and the principal must still hold
/// `project:preview` here (not disabled). A revoked entitlement, a disabled
/// principal, an expired row, or a deleted target kills the cookie on the
/// very next request. Legacy HMAC cookies are NOT admitted here — see the
/// gate's fallback — so this verdict is always revocation-checked.
pub(crate) async fn verify_preview_session(
    pool: &sqlx::SqlitePool,
    route: &db::EnvironmentRoute,
    value: &str,
) -> bool {
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    let digest = authority::bearer_digest(value);
    let row: Option<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT env_id, principal_id, expires_at, revoked_at FROM preview_session \
         WHERE token_digest = ?",
    )
    .bind(&digest)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let Some((env_id, principal_id, expires_at, revoked_at)) = row else {
        return false;
    };
    if revoked_at.is_some() || expires_at <= now_iso() || env_id != route.id {
        return false;
    }
    let target = match preview_target_id(pool, route).await {
        Ok(target) => target,
        Err(_) => return false,
    };
    principal_may_preview(pool, &principal_id, &route.app_id, target.as_deref())
        .await
        .unwrap_or(false)
}

/// Per-IP backstop for the public preview-auth endpoints (same posture as
/// the `/auth` ceremony pages): the key is Caddy's `X-Noite-Client-Ip`
/// (validated visitor IP, overwriting client input); XFF is never read.
async fn backstop(
    State(limits): State<AuthLimits>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0);
    let key = farol_auth::client_ip(req.headers(), peer);
    if let Some(denied) = farol_auth::limited(&limits, &key).await {
        return denied;
    }
    next.run(req).await
}

/// Percent-encode a query value (RFC 3986 unreserved set).
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(serde::Deserialize)]
pub struct ShadowQuery {
    pub host: String,
}

/// `GET /v1/preview-host-shadowed?host=`: whether the host is taken by a
/// tenant slug host or a verified custom domain (the same
/// `flat_host_shadowed` rule the edge and the resolvers use). The dashboard
/// asks before bouncing a browser at a flat preview host, so a grant token
/// never lands on a tenant-owned host. Bearer-gated, unlike preview-auth
/// (this names no environment, but it is control-plane only). A database
/// error is a 500 — the caller treats any failure as shadowed (fail closed).
pub async fn preview_host_shadowed(
    State(state): State<AppState>,
    Query(q): Query<ShadowQuery>,
) -> Result<axum::Json<serde_json::Value>, crate::api_error::ApiError> {
    let shadowed = flat_host_shadowed(&state.pool, &state.config.tenant_bases(), &q.host)
        .await
        .map_err(|e| crate::api_error::ApiError::internal(e.to_string()))?;
    Ok(axum::Json(serde_json::json!({ "shadowed": shadowed })))
}

/// Public preview-auth routes. Mounted **outside** the bearer middleware
/// (same posture as the GitHub webhook): the browser flow authenticates
/// with the visitor's passkey session and one-time codes, and a browser
/// following the gate redirect carries no bearer.
pub fn router(state: &AppState) -> axum::Router<AppState> {
    let limits = farol_auth::limits_for(state);
    axum::Router::new()
        .route(PREVIEW_AUTH_PATH, axum::routing::get(preview_auth))
        .route(LEGACY_PREVIEW_AUTH_PATH, axum::routing::get(preview_auth))
        .route(PREVIEW_EXCHANGE_PATH, axum::routing::get(preview_exchange))
        .route_layer(middleware::from_fn_with_state(limits, backstop))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::DesiredState;

    fn route(slug: &str, app_id: &str, label: &str, git_ref: &str) -> db::EnvironmentRoute {
        db::EnvironmentRoute {
            id: format!("env-{app_id}-{label}"),
            app_id: app_id.into(),
            app_slug: slug.into(),
            label: label.into(),
            git_ref: git_ref.into(),
            listen_port: Some(20021),
            public: false,
            desired_state: DesiredState::Running,
            asleep_since: None,
            last_deployed_at: None,
        }
    }

    #[test]
    fn flat_hostname_shape_and_limits() {
        let host = flat_preview_hostname("my-app", "app-1", "refs/heads/feature-x", "example.com");
        let label = host.strip_suffix(".example.com").expect("base");
        assert!(label.len() <= 63, "{host}");
        assert!(label.contains("-p-"), "{host}");
        let hash = label.rsplit("-p-").next().expect("hash");
        assert_eq!(hash.len(), 8, "{host}");
        assert!(
            hash.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "{host}"
        );
        // Deterministic per (project, ref); distinct refs differ.
        assert_eq!(
            host,
            flat_preview_hostname("my-app", "app-1", "refs/heads/feature-x", "example.com")
        );
        assert_ne!(
            host,
            flat_preview_hostname("my-app", "app-1", "refs/heads/main", "example.com")
        );
    }

    /// A flat hostname two environment rows render is ambiguous: the edge
    /// publishes one winner, so neither project may claim the name's traffic.
    /// Two rows for one project and ref (a teardown duplicate) render one
    /// hostname naturally; the map omits it while a lone row keeps its host.
    #[test]
    fn duplicate_flat_hosts_are_ambiguous_and_owned_by_nobody() {
        let bases = vec!["localhost".to_string()];
        let live = FlatHostEnv {
            slug: "blog",
            app_id: "app-blog",
            environment_id: "env-live",
            git_ref: "refs/heads/feature",
        };
        let parked = FlatHostEnv {
            environment_id: "env-parked",
            ..live
        };
        let host = flat_preview_hostname(live.slug, live.app_id, live.git_ref, "localhost");
        assert_eq!(
            host,
            flat_preview_hostname(parked.slug, parked.app_id, parked.git_ref, "localhost"),
            "the duplicate rows render one hostname"
        );
        assert!(
            unique_flat_hosts(&[live, parked], &bases).is_empty(),
            "an ambiguous hostname has no owner, so no feed selects it"
        );

        let solo = FlatHostEnv {
            slug: "solo",
            app_id: "app-solo",
            environment_id: "env-solo",
            git_ref: "refs/heads/main",
        };
        let owners = unique_flat_hosts(&[solo], &bases);
        assert_eq!(
            owners.get(&flat_preview_hostname(
                "solo",
                "app-solo",
                "refs/heads/main",
                "localhost"
            )),
            Some(&("app-solo".to_string(), "env-solo".to_string())),
            "a hostname exactly one row renders keeps its owner"
        );
    }

    /// The ownership collapse is tested directly with already-rendered keys:
    /// two projects supplying the same hoststring have no owner, so neither
    /// consumer can select it. The keys are injected, never discovered by
    /// constructing inputs that really collide.
    #[test]
    fn synthetic_duplicate_rendered_keys_have_no_owner() {
        let shared = "shared-p-01234567.localhost".to_string();
        let solo = "solo-p-89abcdef.localhost".to_string();
        let owners = unique_flat_owners(
            [
                (
                    shared.clone(),
                    "app-alpha".to_string(),
                    "env-alpha".to_string(),
                ),
                (
                    shared.clone(),
                    "app-beta".to_string(),
                    "env-beta".to_string(),
                ),
                (solo.clone(), "app-solo".to_string(), "env-solo".to_string()),
            ]
            .into_iter(),
        );
        assert!(
            !owners.contains_key(&shared),
            "two rows rendering one key leave it with no owner"
        );
        assert_eq!(
            owners.get(&solo),
            Some(&("app-solo".to_string(), "env-solo".to_string()))
        );
    }

    #[test]
    fn long_slug_truncates_inside_63() {
        let host = flat_preview_hostname(
            "a-very-long-application-slug-that-keeps-going-past-any-sane-limit",
            "app-1",
            "refs/heads/x",
            "example.com",
        );
        let label = host.strip_suffix(".example.com").expect("base");
        assert!(label.len() <= 63, "{host}");
        assert!(!label.contains("--"), "{host}");
    }

    #[test]
    fn exact_lookup_never_splits_hyphens() {
        let envs = vec![route("my-app", "app-1", "feat", "refs/heads/my-feature")];
        let bases = vec!["example.com".to_string()];
        let flat = flat_preview_hostname("my-app", "app-1", "refs/heads/my-feature", "example.com");
        let (found, base) = find_flat_preview(&envs, &flat, &bases).expect("exact match");
        assert_eq!(found.id, "env-app-1-feat");
        assert_eq!(base, "example.com");
        // A slug-looking prefix that is not the exact hostname: no match.
        assert!(find_flat_preview(&envs, "my-app-p-00000000.example.com", &bases).is_none());
        // Case and trailing-dot tolerant, like the edge.
        assert!(find_flat_preview(&envs, &format!("{flat}."), &bases).is_some());
        assert!(find_flat_preview(&envs, &flat.to_uppercase(), &bases).is_some());
        // Unknown base or two-level host: no match.
        assert!(
            find_flat_preview(&envs, &flat.replace("example.com", "other.com"), &bases).is_none()
        );
        assert!(find_flat_preview(&envs, "feat.my-app.example.com", &bases).is_none());
    }

    #[test]
    fn ports_and_paths_do_not_match() {
        let envs = vec![route("my-app", "app-1", "feat", "refs/heads/x")];
        let bases = vec!["example.com".to_string()];
        let flat = flat_preview_hostname("my-app", "app-1", "refs/heads/x", "example.com");
        assert!(find_flat_preview(&envs, &format!("{flat}:443"), &bases).is_some());
        assert!(find_flat_preview(&envs, &format!("{flat}/evil"), &bases).is_none());
    }
}
