//! Hosted pages and browser-facing ceremonies on `id.<base>`: edge authorize
//! hand-off, passkey sign-in/sign-up, account management, and email recovery
//! codes. Real pages are minimal HTML with a per-response nonce CSP in the
//! same style as the operator `/auth/*` pages.

use axum::{
    extract::{OriginalUri, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use crate::AppState;

use super::store::{self, normalize_binding_host};

#[derive(Debug, Deserialize)]
pub(crate) struct EdgeAuthorizeQuery {
    project: Option<String>,
    return_to: Option<String>,
    state: Option<String>,
}

fn text_error(status: StatusCode, message: &'static str) -> Response {
    let mut res = (status, message).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn redirect(location: String) -> Response {
    let mut res = (StatusCode::FOUND, "").into_response();
    match HeaderValue::from_str(&location) {
        Ok(value) => {
            res.headers_mut().insert(header::LOCATION, value);
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        Err(_) => text_error(StatusCode::BAD_REQUEST, "invalid redirect"),
    }
}

/// `next` must be a same-origin path (never an absolute URL).
fn next_path(uri: &axum::http::Uri) -> String {
    uri.path_and_query()
        .map(|p| p.as_str().to_string())
        .filter(|p| p.starts_with('/'))
        .unwrap_or_else(|| "/".to_string())
}

pub(crate) fn identity_cookie(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    cookie.split(';').find_map(|part| {
        part.trim()
            .strip_prefix(&format!("{}=", store::SESSION_COOKIE))
            .map(str::to_string)
    })
}

/// Whether `host` is a host the app is served on: its tenant slug host under
/// any base, or a verified custom domain.
pub(crate) async fn app_serves_host(
    pool: &sqlx::SqlitePool,
    cfg: &crate::config::Config,
    app: &crate::models::App,
    host: &str,
) -> Result<bool, sqlx::Error> {
    let host = normalize_binding_host(host);
    if cfg
        .tenant_bases()
        .iter()
        .any(|base| format!("{}.{}", app.slug, base).eq_ignore_ascii_case(&host))
    {
        return Ok(true);
    }
    let row: Option<(i64,)> = sqlx::query_as(
        "SELECT 1 FROM app_domain WHERE app_id = ? AND lower(hostname) = ? AND status = 'verified'",
    )
    .bind(&app.id)
    .bind(&host)
    .fetch_optional(pool)
    .await?;
    Ok(row.is_some())
}

/// `GET /edge/authorize?project=<id>&return_to=<absolute url>&state=<random>`
///
/// The protected project's edge sends an unauthenticated visitor here. With
/// a live identity session the visitor is bounced straight back to the
/// project host's `/__noite/auth/callback` with a one-time code bound to
/// `(project, host)`; without one the sign-in page collects a passkey first
/// and returns to this exact URL.
pub(crate) async fn edge_authorize(
    State(state): State<AppState>,
    Query(q): Query<EdgeAuthorizeQuery>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let Some(project_id) = q.project.filter(|s| !s.is_empty() && s.len() <= 128) else {
        return text_error(StatusCode::BAD_REQUEST, "project is required");
    };
    let Some(state_param) = q.state.filter(|s| !s.is_empty() && s.len() <= 512) else {
        return text_error(StatusCode::BAD_REQUEST, "state is required");
    };
    let Some(return_to) = q.return_to.filter(|s| !s.is_empty() && s.len() <= 2048) else {
        return text_error(StatusCode::BAD_REQUEST, "return_to is required");
    };
    let Ok(mut url) = reqwest::Url::parse(&return_to) else {
        return text_error(StatusCode::BAD_REQUEST, "return_to must be an absolute URL");
    };
    let localhost = crate::config::is_localhost_domain(&state.config.base_domain);
    let scheme_ok = match url.scheme() {
        "https" => true,
        "http" => localhost,
        _ => false,
    };
    if !scheme_ok
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return text_error(
            StatusCode::BAD_REQUEST,
            "return_to must be an absolute http(s) URL",
        );
    }
    let app = match crate::db::get_app(&state.pool, &project_id).await {
        Ok(Some(app)) => app,
        Ok(None) => return text_error(StatusCode::NOT_FOUND, "project not found"),
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "identity edge authorize app lookup failed"
            );
            return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
        }
    };
    let host = url.host_str().unwrap_or_default().to_string();
    match app_serves_host(&state.pool, &state.config, &app, &host).await {
        Ok(true) => {}
        Ok(false) => {
            return text_error(
                StatusCode::BAD_REQUEST,
                "return_to host does not belong to project",
            )
        }
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "identity edge authorize host lookup failed"
            );
            return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
        }
    }
    let session = match identity_cookie(&headers) {
        Some(token) => match store::load_session(&state.pool, &token).await {
            Ok(session) => session,
            Err(e) => {
                tracing::error!(
                    error = format!("{e:#}"),
                    "identity edge authorize session lookup failed"
                );
                return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
            }
        },
        None => None,
    };
    let Some(session) = session else {
        let next = next_path(&uri);
        let mut target = reqwest::Url::parse(&state.config.public_identity_origin())
            .expect("identity origin parses");
        target.set_path("/signin");
        target.query_pairs_mut().append_pair("next", &next);
        return redirect(target.to_string());
    };
    let code =
        match super::edge::mint_edge_code(&state.pool, &session.user.id, &app.id, &host).await {
            Ok(code) => code,
            Err(e) => {
                tracing::error!(
                    error = format!("{e:#}"),
                    "identity edge authorize code mint failed"
                );
                return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
            }
        };
    url.set_path("/__noite/auth/callback");
    url.set_query(None);
    url.set_fragment(None);
    url.query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &state_param);
    redirect(url.to_string())
}
