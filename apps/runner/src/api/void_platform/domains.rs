//! `void domain add|list|status|delete` backed by Noite's custom-domain
//! service (`app_domain` + `domain_cf`, `service::domains`).
//!
//! Wire (stock `void` 1.17.1, `packages/void/src/cli/client.ts:2278-2310`,
//! `cli/domain.ts:105-277`):
//! - `POST /projects/:id/domains {hostname}` -> `DomainResponse`
//! - `GET /projects/:id/domains` -> `DomainResponse[]`
//! - `GET /projects/:id/domains/:domainId` -> `DomainStatusResponse`
//! - `DELETE /projects/:id/domains/:domainId` -> `{ ok: true }`
//!
//! Noite has no separate domain id: its claim is keyed by `(app_id,
//! hostname)`, so the normalized hostname is the stable id. Hostnames are
//! validated and normalized by `service::domains`; this module only maps
//! auth scopes and the wire shapes. Reads need `project:read` or
//! `instance:domains`; mutations (add, remove, verify-on-status) follow
//! the runner API's `require_mutation(..., Scope::InstanceDomains, ...)` gate. Pending
//! challenge tokens (`ownership_verification`) are revealed only to callers
//! that may manage domains (`instance:domains`), matching the runner API's
//! `settings_domain`. The traffic target is the operator's
//! `NOITE_CF_FALLBACK_HOST` when configured, else the install's base domain
//! (a CNAME to the instance resolves to the runner's edge).
//!
//! `void domain status` is a read route in the CLI, but upstream's status
//! route polls ownership and activates the claim. Here a pending claim is
//! re-checked through `service::domains::verify` when the caller also holds
//! `instance:domains` (a read-only grant inspects state without mutating or
//! seeing the token); `no TXT record` is reported as pending/awaiting DNS,
//! any other proof failure rides `verification_errors`, and a temporarily
//! unavailable Cloudflare check returns the stored claim state as a
//! verification error instead of a 503.

use std::collections::HashMap;

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    api_error::ApiError,
    authority::{Access, Scope},
    db,
    models::{App, AppDomain},
    service, AppState,
};

use super::{
    err,
    projects::{app_scoped, app_scoped_any},
};

fn normalize_hostname(raw: &str) -> String {
    raw.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Traffic CNAME target shown in DNS setup/status: the configured CF
/// fallback host, else the install's base domain.
fn cname_target(state: &AppState) -> String {
    if let Some(host) = state.config.cf_fallback_host.as_deref() {
        let host = normalize_hostname(host);
        if !host.is_empty() {
            return host;
        }
    }
    normalize_hostname(&state.config.base_domain)
}

fn status_word(row: &AppDomain) -> &'static str {
    if row.is_verified() {
        "active"
    } else {
        "pending"
    }
}

/// Pending claims surface Noite's TXT challenge in Void's shape only to
/// callers that may manage domains (`instance:domains`), matching the runner API's
/// `settings_domain`; verified claims drop it (upstream drops the challenge
/// once ownership is proven).
fn ownership_verification(row: &AppDomain, can_manage: bool) -> Option<Value> {
    if row.is_verified() || !can_manage {
        return None;
    }
    Some(json!({
        "type": "txt",
        "name": crate::dns::challenge_name(&row.hostname),
        "value": row.token,
    }))
}

fn domain_response(
    state: &AppState,
    app: &App,
    row: &AppDomain,
    cf: Option<&db::DomainCf>,
    can_manage: bool,
) -> Value {
    let mut out = json!({
        "id": row.hostname,
        "project_id": app.id,
        "hostname": row.hostname,
        "cf_hostname_id": cf.map(|c| c.cf_id.as_str()).unwrap_or(""),
        "status": status_word(row),
        "created_at": row.created_at,
        "cname_target": cname_target(state),
        "ssl_validation_records": [],
    });
    if let Some(verification) = ownership_verification(row, can_manage) {
        out["ownership_verification"] = verification;
    }
    out
}

/// `DomainStatusResponse` = `DomainResponse` plus the status rollup fields
/// `cli/domain.ts:158-215` reads. For a pending claim, a stored CF state
/// other than `active` passes through so the CLI can show the right step;
/// `active` is only ever reported from a verified Noite claim.
fn domain_status_response(
    state: &AppState,
    app: &App,
    row: &AppDomain,
    cf: Option<&db::DomainCf>,
    can_manage: bool,
    awaiting_deployment: bool,
    verification_errors: &[String],
) -> Value {
    let mut out = domain_response(state, app, row, cf, can_manage);
    if row.is_verified() {
        out["ssl_status"] = json!("active");
        out["cf_status"] = json!("active");
    } else {
        out["ssl_status"] = json!("pending");
        let cf_status = match cf.map(|c| c.cf_status.as_str()) {
            Some(status) if !status.is_empty() && !status.eq_ignore_ascii_case("active") => {
                status.to_string()
            }
            _ => "pending".to_string(),
        };
        out["cf_status"] = json!(cf_status);
    }
    out["awaiting_deployment"] = json!(awaiting_deployment);
    if !verification_errors.is_empty() {
        out["verification_errors"] = json!(verification_errors);
    }
    out
}

fn domain_error(error: ApiError, what: &str) -> Response {
    match error {
        ApiError::BadRequest(message) => err(StatusCode::BAD_REQUEST, "invalid_request", message),
        ApiError::BadCode { code, message } => err(StatusCode::BAD_REQUEST, &code, message),
        ApiError::Forbidden(message) => err(StatusCode::FORBIDDEN, "forbidden", message),
        ApiError::NotFound(message) => err(StatusCode::NOT_FOUND, "not_found", message),
        ApiError::NotFoundCode { code, message } => err(StatusCode::NOT_FOUND, &code, message),
        ApiError::Conflict(message) => err(StatusCode::CONFLICT, "conflict", message),
        ApiError::ConflictCode { code, message } => err(StatusCode::CONFLICT, &code, message),
        ApiError::GoneCode { code, message } => err(StatusCode::GONE, &code, message),
        ApiError::RateLimited { message, .. } => {
            err(StatusCode::TOO_MANY_REQUESTS, "rate_limited", message)
        }
        ApiError::Busy { message, .. } => err(StatusCode::SERVICE_UNAVAILABLE, "busy", message),
        ApiError::InternalFixed(message) => {
            tracing::warn!(what, message, "custom domain operation failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "custom domain service unavailable".into(),
            )
        }
        ApiError::Internal(detail) => {
            tracing::warn!(what, error = %detail, "custom domain operation failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "custom domain service unavailable".into(),
            )
        }
    }
}

async fn cf_map(state: &AppState, app_id: &str) -> HashMap<String, db::DomainCf> {
    db::list_cf_for_app(&state.pool, app_id)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|row| (row.hostname.clone(), row))
        .collect()
}

async fn has_live_deployment(pool: &sqlx::SqlitePool, app_id: &str) -> bool {
    let row: Option<(Option<String>,)> = sqlx::query_as(
        "SELECT serving_deployment_id FROM deployment_target WHERE app_id = ? AND source_ref = 'production'",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    matches!(row, Some((Some(id),)) if !id.is_empty())
}

async fn audit_domain(
    state: &AppState,
    access: &Access,
    action: &str,
    project_id: &str,
    hostname: &str,
) {
    crate::authority::write_audit(
        &state.pool,
        &crate::authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: action.to_string(),
            project_id: Some(project_id.to_string()),
            target_id: Some(hostname.to_string()),
            sha: None,
            scopes: access.scopes.clone(),
            outcome: "ok".to_string(),
        },
    )
    .await
    .ok();
}

#[derive(Deserialize)]
pub struct AddBody {
    #[serde(default)]
    hostname: Option<String>,
}

pub async fn add_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<AddBody>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::InstanceDomains, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let can_manage = access.allows(Scope::InstanceDomains, Some(&app.id), None);
    let Some(raw) = body
        .hostname
        .as_deref()
        .map(str::trim)
        .filter(|hostname| !hostname.is_empty())
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "hostname is required".into(),
        );
    };
    let hostname = normalize_hostname(raw);
    match service::domains::add(&state, &app.id, &hostname, Some("admin")).await {
        Ok(rows) => {
            let Some(row) = rows.iter().find(|row| row.hostname == hostname) else {
                tracing::error!(app_id = %app.id, hostname, "domain claim missing after add");
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "domain claim missing after add".into(),
                );
            };
            audit_domain(&state, &access, "void.domain.add", &app.id, &hostname).await;
            let cf = db::get_cf(&state.pool, &row.hostname, &app.id)
                .await
                .ok()
                .flatten();
            (
                StatusCode::OK,
                Json(domain_response(&state, &app, row, cf.as_ref(), can_manage)),
            )
                .into_response()
        }
        Err(error) => domain_error(error, "add"),
    }
}

pub async fn list_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let app = match app_scoped_any(
        &state.pool,
        &access,
        &[Scope::ProjectRead, Scope::InstanceDomains],
        &id,
    )
    .await
    {
        Ok(app) => app,
        Err(res) => return res,
    };
    let can_manage = access.allows(Scope::InstanceDomains, Some(&app.id), None);
    match service::domains::list(&state, &app.id, Some("view")).await {
        Ok(rows) => {
            let cfs = cf_map(&state, &app.id).await;
            let out: Vec<Value> = rows
                .iter()
                .map(|row| domain_response(&state, &app, row, cfs.get(&row.hostname), can_manage))
                .collect();
            (StatusCode::OK, Json(out)).into_response()
        }
        Err(error) => domain_error(error, "list"),
    }
}

pub async fn status_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, domain_id)): Path<(String, String)>,
) -> impl IntoResponse {
    let app = match app_scoped_any(
        &state.pool,
        &access,
        &[Scope::ProjectRead, Scope::InstanceDomains],
        &id,
    )
    .await
    {
        Ok(app) => app,
        Err(res) => return res,
    };
    let can_manage = access.allows(Scope::InstanceDomains, Some(&app.id), None);
    let hostname = normalize_hostname(&domain_id);
    if hostname.is_empty() {
        return err(
            StatusCode::NOT_FOUND,
            "not_found",
            "domain not found".into(),
        );
    }
    let mut claim = match db::domain_claim(&state.pool, &app.id, &hostname).await {
        Ok(Some(claim)) => claim,
        Ok(None) => {
            return err(
                StatusCode::NOT_FOUND,
                "not_found",
                "domain not found".into(),
            )
        }
        Err(e) => {
            tracing::error!(error = %e, "domain claim read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "custom domain service unavailable".into(),
            );
        }
    };
    let mut verification_errors: Vec<String> = Vec::new();
    // Verifying flips a pending claim (a write), so only a caller that holds
    // `instance:domains` triggers the DNS/CF poll (matching the runner API's mutation
    // scope); other readers see the stored state without the token.
    if !claim.is_verified() && can_manage {
        match service::domains::verify(&state, &app.id, &hostname, Some("admin")).await {
            Ok(rows) => {
                if let Some(fresh) = rows.into_iter().find(|row| row.hostname == hostname) {
                    claim = fresh;
                }
                if claim.is_verified() {
                    audit_domain(&state, &access, "void.domain.verify", &app.id, &hostname).await;
                }
            }
            Err(ApiError::BadRequest(message)) => {
                // Still waiting for the TXT record is the normal pending
                // state; a wrong value or DNS failure is a verification
                // error the status rollup surfaces.
                if !message.starts_with("no TXT record at") {
                    verification_errors.push(message);
                }
                if let Ok(Some(fresh)) = db::domain_claim(&state.pool, &app.id, &hostname).await {
                    claim = fresh;
                }
            }
            Err(ApiError::NotFound(_)) => {
                return err(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    "domain not found".into(),
                );
            }
            Err(ApiError::Conflict(message)) => {
                // A rival claim verified and dropped ours; report it as a
                // missing domain just like a removed claim.
                match db::domain_claim(&state.pool, &app.id, &hostname).await {
                    Ok(Some(fresh)) => {
                        claim = fresh;
                        verification_errors.push(message);
                    }
                    _ => {
                        return err(
                            StatusCode::NOT_FOUND,
                            "not_found",
                            "domain not found".into(),
                        )
                    }
                }
            }
            Err(error) => {
                // A Cloudflare/registry outage during verify-on-status must
                // not turn the read into a 503: return the stored claim state
                // with a safe verification error the CLI can render.
                match error {
                    ApiError::Internal(detail) => {
                        tracing::warn!(error = %detail, "domain verify check failed");
                        verification_errors
                            .push("custom domain verification unavailable; retry shortly".into());
                    }
                    ApiError::InternalFixed(message) => {
                        tracing::warn!(message, "domain verify check failed");
                        verification_errors.push(message.to_string());
                    }
                    ApiError::Busy { message, .. } | ApiError::RateLimited { message, .. } => {
                        verification_errors.push(message);
                    }
                    other => return domain_error(other, "verify"),
                }
                match db::domain_claim(&state.pool, &app.id, &hostname).await {
                    Ok(Some(fresh)) => claim = fresh,
                    Ok(None) => {
                        return err(
                            StatusCode::NOT_FOUND,
                            "not_found",
                            "domain not found".into(),
                        )
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "domain claim read failed");
                        return err(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "temporarily_unavailable",
                            "custom domain service unavailable".into(),
                        );
                    }
                }
            }
        }
    }
    let cf = db::get_cf(&state.pool, &hostname, &app.id)
        .await
        .ok()
        .flatten();
    let awaiting_deployment =
        claim.is_verified() && !has_live_deployment(&state.pool, &app.id).await;
    (
        StatusCode::OK,
        Json(domain_status_response(
            &state,
            &app,
            &claim,
            cf.as_ref(),
            can_manage,
            awaiting_deployment,
            &verification_errors,
        )),
    )
        .into_response()
}

pub async fn remove_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, domain_id)): Path<(String, String)>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::InstanceDomains, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let hostname = normalize_hostname(&domain_id);
    if hostname.is_empty() {
        return err(
            StatusCode::NOT_FOUND,
            "not_found",
            "domain not found".into(),
        );
    }
    match db::domain_claim(&state.pool, &app.id, &hostname).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return err(
                StatusCode::NOT_FOUND,
                "not_found",
                "domain not found".into(),
            )
        }
        Err(e) => {
            tracing::error!(error = %e, "domain claim read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "custom domain service unavailable".into(),
            );
        }
    }
    match service::domains::remove(&state, &app.id, &hostname, Some("admin")).await {
        Ok(_) => {
            audit_domain(&state, &access, "void.domain.remove", &app.id, &hostname).await;
            (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
        }
        Err(error) => domain_error(error, "remove"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{public_router, router as void_router};
    use super::*;
    use crate::{
        authority::{NewGrant, Resource},
        config::Tenancy,
        dns::FakeResolver,
        models::DomainStatus,
    };
    use axum::body::Body;
    use axum::http::Request;
    use std::sync::Arc;
    use tower::ServiceExt;

    fn now_iso() -> String {
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    async fn test_state(tenancy: Tenancy) -> (AppState, Arc<FakeResolver>) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        sqlx::raw_sql(include_str!("../../../schema.sql"))
            .execute(&pool)
            .await
            .expect("base schema");
        crate::deployment_target::store::apply_schema(&pool)
            .await
            .expect("targets schema");
        super::super::schema::apply_schema(&pool)
            .await
            .expect("void schema");
        let mut cfg = crate::config::config_for_tests();
        cfg.tenancy = tenancy;
        cfg.work_dir = std::env::temp_dir()
            .join(format!("void-domains-test-{}", crate::models::new_id()))
            .to_string_lossy()
            .into_owned();
        let (tip_tx, _tip_rx) = crate::git::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        let fake = Arc::new(FakeResolver::default());
        let state = AppState {
            pool,
            config: Arc::new(cfg),
            procs: crate::fleet::supervisor::new_procs(),
            logs: crate::telemetry::logs::new_state(),
            deploying: crate::deploy::new_deploying(),
            log_notify,
            wal: crate::git::git_store::build_wal(&crate::config::config_for_tests()),
            tip_tx,
            ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            isolation: Arc::new(tokio::sync::RwLock::new(
                crate::host::isolation::IsolationStatus::default(),
            )),
            state_sync: crate::host::state::StateSync::new(),
            dns: fake.clone(),
            bucket_ok: Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: chrono::Utc::now(),
            source_maps: Default::default(),
        };
        insert_app(&state, "app_1", "void-test").await;
        insert_app(&state, "app_2", "void-other").await;
        (state, fake)
    }

    async fn insert_app(state: &AppState, id: &str, slug: &str) {
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'g', 'b', ?, ?)",
        )
        .bind(id)
        .bind(slug)
        .bind(slug)
        .bind(format!("{slug}.localhost"))
        .bind(now_iso())
        .bind(now_iso())
        .execute(&state.pool)
        .await
        .expect("app row");
    }

    async fn mint(
        state: &AppState,
        principal: &str,
        scopes: Vec<Scope>,
        resource: Resource,
    ) -> String {
        sqlx::query("INSERT OR IGNORE INTO principal (id, created_at) VALUES (?, ?)")
            .bind(principal)
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("principal");
        let (_, bearer) = crate::authority::create_grant(
            &state.pool,
            &NewGrant {
                principal_id: principal.to_string(),
                label: "test".to_string(),
                scopes,
                resource,
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        bearer
    }

    fn router_app(state: &AppState) -> axum::Router {
        public_router()
            .merge(void_router(state))
            .with_state(state.clone())
    }

    async fn roundtrip(app: axum::Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let res = app.oneshot(req).await.expect("oneshot");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 8 * 1024 * 1024)
            .await
            .expect("body");
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    fn request(method: &str, uri: &str, token: &str, body: Option<Value>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        match body {
            Some(body) => {
                builder = builder.header("content-type", "application/json");
                builder.body(Body::from(body.to_string())).expect("request")
            }
            None => builder.body(Body::empty()).expect("request"),
        }
    }

    async fn seed_deployment(state: &AppState, app_id: &str, serving: Option<&str>) {
        sqlx::query(
            "INSERT INTO deployment_target \
             (id, app_id, kind, source_ref, current_generation, serving_deployment_id, created_at, updated_at) \
             VALUES (?, ?, 'production', 'production', 0, ?, ?, ?)",
        )
        .bind(format!("tgt-{app_id}"))
        .bind(app_id)
        .bind(serving)
        .bind(now_iso())
        .bind(now_iso())
        .execute(&state.pool)
        .await
        .expect("target row");
    }

    #[tokio::test]
    async fn domain_lifecycle_matches_void_wire_and_authz() {
        let (state, fake) = test_state(Tenancy::Multi).await;
        let human = mint(
            &state,
            "human",
            vec![
                Scope::ProjectRead,
                Scope::ProjectDeploy,
                Scope::InstanceDomains,
            ],
            Resource::Instance,
        )
        .await;
        let reader = mint(
            &state,
            "reader",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let project_token = mint(
            &state,
            "proj-deploy",
            vec![Scope::ProjectRead, Scope::ProjectDeploy],
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;
        let foreign = mint(
            &state,
            "foreign",
            vec![Scope::ProjectRead, Scope::ProjectDeploy],
            Resource::Project {
                project_id: "app_2".to_string(),
            },
        )
        .await;

        // Scope before existence: foreign and missing projects both 403.
        for uri in [
            "/projects/app_1/domains",
            "/projects/app_1/domains/shop.example.com",
            "/projects/missing/domains",
            "/projects/missing/domains/shop.example.com",
        ] {
            let (status, body) =
                roundtrip(router_app(&state), request("GET", uri, &foreign, None)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "GET {uri}");
            assert_eq!(body["error"], json!("forbidden"), "GET {uri}");
        }
        for uri in ["/projects/app_1/domains", "/projects/missing/domains"] {
            let (status, _) = roundtrip(
                router_app(&state),
                request(
                    "POST",
                    uri,
                    &foreign,
                    Some(json!({ "hostname": "shop.example.com" })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "POST {uri}");
        }
        // A read-only grant can list/read but not add/remove.
        let (status, body) = roundtrip(
            router_app(&state),
            request("GET", "/projects/app_1/domains", &reader, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!([]));
        let (status, _) = roundtrip(
            router_app(&state),
            request(
                "POST",
                "/projects/app_1/domains",
                &reader,
                Some(json!({ "hostname": "shop.example.com" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = roundtrip(
            router_app(&state),
            request(
                "DELETE",
                "/projects/app_1/domains/shop.example.com",
                &reader,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // A project-scoped deploy token cannot manage domains even on its
        // own project: domain mutations need `instance:domains` (runner API parity).
        let (status, body) = roundtrip(
            router_app(&state),
            request(
                "POST",
                "/projects/app_1/domains",
                &project_token,
                Some(json!({ "hostname": "shop.example.com" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = roundtrip(
            router_app(&state),
            request(
                "DELETE",
                "/projects/app_1/domains/shop.example.com",
                &project_token,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // Missing/empty hostname is a 400, not a crash or 403 on our own project.
        for body in [json!({}), json!({ "hostname": "   " })] {
            let (status, json_body) = roundtrip(
                router_app(&state),
                request("POST", "/projects/app_1/domains", &human, Some(body)),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(json_body["message"].as_str().is_some());
        }

        // Add: normalized hostname is the id; pending claim carries the TXT
        // challenge and the CNAME target.
        let (status, added) = roundtrip(
            router_app(&state),
            request(
                "POST",
                "/projects/app_1/domains",
                &human,
                Some(json!({ "hostname": " Shop.Example.COM. " })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{added}");
        assert_eq!(added["id"], json!("shop.example.com"));
        assert_eq!(added["project_id"], json!("app_1"));
        assert_eq!(added["hostname"], json!("shop.example.com"));
        assert_eq!(added["status"], json!("pending"));
        assert_eq!(added["cf_hostname_id"], json!(""));
        assert_eq!(added["cname_target"], json!("localhost"));
        assert_eq!(
            added["ownership_verification"],
            json!({
                "type": "txt",
                "name": "_noite-challenge.shop.example.com",
                "value": added["ownership_verification"]["value"],
            })
        );
        let token = added["ownership_verification"]["value"]
            .as_str()
            .expect("challenge token")
            .to_string();
        assert!(!token.is_empty());

        // A project-scoped token can read its own project's domains but sees
        // no pending challenge token and cannot trigger verify.
        let (status, project_list) = roundtrip(
            router_app(&state),
            request("GET", "/projects/app_1/domains", &project_token, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(project_list[0]["status"], json!("pending"));
        assert!(project_list[0].get("ownership_verification").is_none());
        let (status, project_status) = roundtrip(
            router_app(&state),
            request(
                "GET",
                "/projects/app_1/domains/shop.example.com",
                &project_token,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(project_status["status"], json!("pending"));
        assert!(project_status.get("ownership_verification").is_none());

        // List returns the same DomainResponse shape; readers that cannot
        // manage domains never receive the pending challenge token.
        let (status, listed) = roundtrip(
            router_app(&state),
            request("GET", "/projects/app_1/domains", &reader, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed.as_array().map(Vec::len), Some(1));
        assert_eq!(listed[0]["id"], json!("shop.example.com"));
        assert_eq!(listed[0]["status"], json!("pending"));
        assert!(listed[0].get("ownership_verification").is_none());

        // Status before TXT exists: pending, awaiting DNS, no errors. The
        // read-only grant gets the state without the token; the
        // `instance:domains` grant gets the TXT challenge and a pending
        // verify (no TXT published yet) stays pending, not an error.
        let (status, pending) = roundtrip(
            router_app(&state),
            request(
                "GET",
                "/projects/app_1/domains/shop.example.com",
                &reader,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{pending}");
        assert_eq!(pending["status"], json!("pending"));
        assert_eq!(pending["cf_status"], json!("pending"));
        assert_eq!(pending["ssl_status"], json!("pending"));
        assert_eq!(pending["awaiting_deployment"], json!(false));
        assert!(pending.get("ownership_verification").is_none());
        assert!(pending.get("verification_errors").is_none());

        let (status, human_pending) = roundtrip(
            router_app(&state),
            request(
                "GET",
                "/projects/app_1/domains/shop.example.com",
                &human,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{human_pending}");
        assert_eq!(human_pending["status"], json!("pending"));
        assert_eq!(
            human_pending["ownership_verification"],
            json!({
                "type": "txt",
                "name": "_noite-challenge.shop.example.com",
                "value": token,
            })
        );
        assert!(human_pending.get("verification_errors").is_none());

        // A read-only grant or project token does not mutate a claim, even
        // with the TXT live.
        fake.set(
            &crate::dns::challenge_name("shop.example.com"),
            vec![token.clone()],
        );
        for token_reader in [&reader, &project_token] {
            let (status, still_pending) = roundtrip(
                router_app(&state),
                request(
                    "GET",
                    "/projects/app_1/domains/shop.example.com",
                    token_reader,
                    None,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(still_pending["status"], json!("pending"));
            assert!(still_pending.get("ownership_verification").is_none());
        }

        // Human (deploy) status poll verifies; verified with no deployment
        // reports awaiting_deployment, then false once a deployment serves.
        let (status, verified) = roundtrip(
            router_app(&state),
            request(
                "GET",
                "/projects/app_1/domains/shop.example.com",
                &human,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{verified}");
        assert_eq!(verified["status"], json!("active"));
        assert_eq!(verified["ssl_status"], json!("active"));
        assert_eq!(verified["cf_status"], json!("active"));
        assert_eq!(verified["awaiting_deployment"], json!(true));
        assert!(verified.get("ownership_verification").is_none());

        seed_deployment(&state, "app_1", Some("dep_1")).await;
        let (status, live) = roundtrip(
            router_app(&state),
            request(
                "GET",
                "/projects/app_1/domains/shop.example.com",
                &human,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(live["awaiting_deployment"], json!(false));

        // Wrong TXT content surfaces as verification_errors, not a 500.
        let (status, second) = roundtrip(
            router_app(&state),
            request(
                "POST",
                "/projects/app_1/domains",
                &human,
                Some(json!({ "hostname": "blog.example.com" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let blog_token = second["ownership_verification"]["value"]
            .as_str()
            .expect("token")
            .to_string();
        fake.set(
            &crate::dns::challenge_name("blog.example.com"),
            vec!["wrong-token".to_string()],
        );
        let (status, wrong) = roundtrip(
            router_app(&state),
            request(
                "GET",
                "/projects/app_1/domains/blog.example.com",
                &human,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{wrong}");
        assert_eq!(wrong["status"], json!("pending"));
        let errors = wrong["verification_errors"]
            .as_array()
            .expect("verification errors");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].as_str().unwrap_or_default().contains("token"));
        assert_ne!(blog_token, "wrong-token");

        // Cross-project isolation: app_2 cannot see app_1's claim.
        let (status, _) = roundtrip(
            router_app(&state),
            request(
                "GET",
                "/projects/app_2/domains/shop.example.com",
                &foreign,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // A verified hostname cannot be claimed by another project (the
        // cross-project refusal itself needs an instance domain grant).
        let (status, conflict) = roundtrip(
            router_app(&state),
            request(
                "POST",
                "/projects/app_2/domains",
                &human,
                Some(json!({ "hostname": "shop.example.com" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{conflict}");

        // Invalid hostname is a 400.
        let (status, invalid) = roundtrip(
            router_app(&state),
            request(
                "POST",
                "/projects/app_1/domains",
                &human,
                Some(json!({ "hostname": "not a host" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");

        // Remove: present, then 404; DB row is gone.
        let (status, removed) = roundtrip(
            router_app(&state),
            request(
                "DELETE",
                "/projects/app_1/domains/shop.example.com",
                &human,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(removed, json!({ "ok": true }));
        assert!(db::domain_claim(&state.pool, "app_1", "shop.example.com")
            .await
            .expect("claim read")
            .is_none());
        let (status, missing) = roundtrip(
            router_app(&state),
            request(
                "DELETE",
                "/projects/app_1/domains/shop.example.com",
                &human,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(missing["error"], json!("not_found"));

        // Mutations are audited with the acting grant.
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT action, outcome FROM audit_log WHERE action LIKE 'void.domain.%' ORDER BY rowid",
        )
        .fetch_all(&state.pool)
        .await
        .expect("audit read");
        let actions: Vec<String> = rows.iter().map(|(action, _)| action.clone()).collect();
        assert!(
            actions.iter().any(|a| a == "void.domain.add"),
            "{actions:?}"
        );
        assert!(
            actions.iter().any(|a| a == "void.domain.verify"),
            "{actions:?}"
        );
        assert!(
            actions.iter().any(|a| a == "void.domain.remove"),
            "{actions:?}"
        );
        assert!(rows.iter().all(|(_, outcome)| outcome == "ok"));
    }

    #[tokio::test]
    async fn single_tenancy_claim_is_active_immediately() {
        let (state, _fake) = test_state(Tenancy::Single).await;
        let human = mint(
            &state,
            "human",
            vec![
                Scope::ProjectRead,
                Scope::ProjectDeploy,
                Scope::InstanceDomains,
            ],
            Resource::Instance,
        )
        .await;
        let (status, added) = roundtrip(
            router_app(&state),
            request(
                "POST",
                "/projects/app_1/domains",
                &human,
                Some(json!({ "hostname": "solo.example.com" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{added}");
        assert_eq!(added["status"], json!("active"));
        assert!(added.get("ownership_verification").is_none());

        let (status, current) = roundtrip(
            router_app(&state),
            request(
                "GET",
                "/projects/app_1/domains/solo.example.com",
                &human,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(current["status"], json!("active"));
        assert_eq!(current["ssl_status"], json!("active"));
    }

    #[tokio::test]
    async fn no_records_status_is_pending_not_verification_error() {
        let (mut state, _fake) = test_state(Tenancy::Multi).await;
        // A resolver that answers with hickory's NoRecordsFound path (mapped
        // to an empty TXT answer like NXDOMAIN/NODATA in production).
        state.dns = Arc::new(crate::dns::NoRecordsResolver);
        let deployer = mint(
            &state,
            "deployer",
            vec![
                Scope::ProjectRead,
                Scope::ProjectDeploy,
                Scope::InstanceDomains,
            ],
            Resource::Instance,
        )
        .await;
        let (status, added) = roundtrip(
            router_app(&state),
            request(
                "POST",
                "/projects/app_1/domains",
                &deployer,
                Some(json!({ "hostname": "nx.example.com" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{added}");
        let token = added["ownership_verification"]["value"]
            .as_str()
            .expect("token")
            .to_string();

        let (status, current) = roundtrip(
            router_app(&state),
            request(
                "GET",
                "/projects/app_1/domains/nx.example.com",
                &deployer,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{current}");
        assert_eq!(current["status"], json!("pending"));
        assert!(current.get("verification_errors").is_none());
        assert_eq!(
            current["ownership_verification"],
            json!({
                "type": "txt",
                "name": "_noite-challenge.nx.example.com",
                "value": token,
            })
        );
    }

    #[tokio::test]
    async fn unreachable_cloudflare_status_returns_stored_state() {
        let (mut state, fake) = test_state(Tenancy::Multi).await;
        {
            let cfg = Arc::get_mut(&mut state.config).expect("unique test config");
            cfg.cf_api_token = Some("test-token".to_string());
            cfg.cf_zone_id = Some("test-zone".to_string());
            // Connection refused, fast and offline: Cloudflare is unreachable.
            cfg.cf_api_base = "http://127.0.0.1:1".to_string();
        }
        db::add_domain(
            &state.pool,
            "app_1",
            "cf.example.com",
            DomainStatus::Pending,
            "challenge-token",
            None,
        )
        .await
        .expect("pending claim");
        // The TXT proof matches, so verify reaches the Cloudflare registration
        // step that fails while Cloudflare is unreachable.
        fake.set(
            &crate::dns::challenge_name("cf.example.com"),
            vec!["challenge-token".to_string()],
        );
        let operator = mint(
            &state,
            "operator",
            vec![
                Scope::ProjectRead,
                Scope::ProjectDeploy,
                Scope::InstanceDomains,
            ],
            Resource::Instance,
        )
        .await;
        let (status, current) = roundtrip(
            router_app(&state),
            request(
                "GET",
                "/projects/app_1/domains/cf.example.com",
                &operator,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{current}");
        assert_eq!(current["status"], json!("pending"));
        let errors = current["verification_errors"]
            .as_array()
            .expect("stored-state verification error");
        assert!(!errors.is_empty());
        assert_eq!(
            current["ownership_verification"]["value"],
            json!("challenge-token")
        );
        let claim = db::domain_claim(&state.pool, "app_1", "cf.example.com")
            .await
            .expect("claim read")
            .expect("claim remains");
        assert!(!claim.is_verified());
    }
}
