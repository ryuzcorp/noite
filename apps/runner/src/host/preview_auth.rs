//! Flat preview hostnames + runner preview-auth (SPEC-V2 §5.3).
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
//! Unauthenticated hits to a private preview redirect to the runner's own
//! [`PREVIEW_AUTH_PATH`] on `api.<base>` (no hosted sign-in involved), which
//! verifies the caller's preview grant token and bounces them back to the
//! preview host's `/__noite/auth` — the one place that can set the
//! host-only `__noite_preview` cookie.

use axum::{
    extract::{Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};

use crate::config::is_localhost_domain;
use crate::{db, AppState};

use super::env_gate;

/// Runner-owned auth bounce for private previews (SPEC-V2 §5.3): reached at
/// [`crate::config::Config::public_api_origin`] + [`PREVIEW_AUTH_PATH`]
/// (`https://api.<base>` under every tenant base), public (it authenticates
/// with the caller's grant token, never a runner bearer).
pub const PREVIEW_AUTH_PATH: &str = "/v2/preview-auth";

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

#[derive(serde::Deserialize)]
struct PreviewAuthQuery {
    host: String,
    token: String,
    #[serde(default)]
    ret: String,
}

/// `GET /v2/preview-auth?host=&token=[&return=]`: verify the grant the
/// dashboard or CLI handed the caller, then bounce them to the preview
/// host's `/__noite/auth`, which sets the host-only cookie there. A token
/// for another environment — or a host that is not that environment's flat
/// or legacy hostname — is a 404, never a bounce (unknown/fork refs never
/// execute and never learn which refs exist).
async fn preview_auth(
    State(state): State<AppState>,
    Query(q): Query<PreviewAuthQuery>,
) -> Response {
    let cfg = &state.config;
    let (env_id, _user) = match env_gate::verify_grant(cfg, q.token.trim()) {
        Some(pair) => pair,
        None => return StatusCode::NOT_FOUND.into_response(),
    };
    let envs = match db::list_environment_routes(&state.pool).await {
        Ok(envs) => envs,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let Some(env) = envs.iter().find(|e| e.id == env_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let host = q.host.trim().trim_matches('.').to_lowercase();
    let bases = cfg.tenant_bases();
    let mut ok = false;
    for base in &bases {
        let base = base.trim().trim_matches('.').to_lowercase();
        if base.is_empty() {
            continue;
        }
        if host == flat_preview_hostname(&env.app_slug, &env.app_id, &env.git_ref, &base)
            || host == format!("{}.{}.{base}", env.label, env.app_slug).to_lowercase()
        {
            ok = true;
            break;
        }
    }
    if !ok {
        return StatusCode::NOT_FOUND.into_response();
    }
    // The matched host must still belong to the preview: a flat host taken
    // by a tenant slug host or a verified custom domain serves the tenant
    // on the edge, so bouncing the grant there would hand a preview token
    // to a tenant-owned host. A database error refuses the bounce.
    if flat_host_shadowed(&state.pool, &bases, &host)
        .await
        .unwrap_or(true)
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let scheme = if is_localhost_domain(&cfg.base_domain) {
        "http"
    } else {
        "https"
    };
    let dest = format!(
        "{scheme}://{host}{}?token={}&return={}",
        env_gate::AUTH_PATH,
        percent_encode(q.token.trim()),
        percent_encode(&env_gate::safe_return_path(Some(&q.ret))),
    );
    let mut resp = StatusCode::FOUND.into_response();
    let headers = resp.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    match header::HeaderValue::from_str(&dest) {
        Ok(value) => headers.insert(header::LOCATION, value),
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    resp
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
/// `flat_host_shadowed` rule the edge and the resolvers use). The control UI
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
/// (same posture as the GitHub webhook): it authenticates with the caller's
/// grant token, and a browser following the gate redirect carries no bearer.
pub fn router() -> axum::Router<AppState> {
    axum::Router::new().route(PREVIEW_AUTH_PATH, axum::routing::get(preview_auth))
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
