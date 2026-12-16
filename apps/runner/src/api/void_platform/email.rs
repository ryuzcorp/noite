//! Void platform email routes and the token-authenticated send engine.
//!
//! `void email` (void 1.17.1) talks to `/projects/{id}/email/*`; the tenant
//! app's `sendEmail()` reaches the platform proxy, which forwards
//! `/email/send` to [`proxy_send_handler`] on the public API origin. State
//! lives in the runner SQLite tables declared in `schema.sql`:
//! destinations, alias, custom domains, operations, quotas, 30-day metadata
//! logs and 30-day idempotency records. SMTP is the operator's single relay
//! (`NOITE_SMTP_*` / `NOITE_EMAIL_*`); inbound receiving stays unsupported.

use std::collections::{HashMap, HashSet};

use axum::{
    body::Bytes,
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    Json,
};
use chrono::{Datelike, Duration, SecondsFormat, TimeZone, Utc};
use constant_time_eq::constant_time_eq;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::{
    authority::{Access, Scope},
    config::EmailRecipientsPolicy,
    db,
    email::{self, Mailbox, MimeRefusal, RecipientOutcome},
    models::{self, App},
    AppState,
};

use super::{err, projects::app_scoped};

const EMAIL_MESSAGE: &str = "This Void platform does not enable email.";
const IDEMPOTENCY_TTL_DAYS: i64 = 30;
const LOG_RETENTION_DAYS: i64 = 30;
const DOMAIN_CHALLENGE_LABEL: &str = "_noite-email";
const DOMAIN_VERIFY_PREFIX: &str = "noite-email-verify=";

fn capability_email() -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({
            "error": "platform capability unavailable",
            "capability": "email",
            "message": EMAIL_MESSAGE,
        })),
    )
        .into_response()
}

fn email_enabled(state: &AppState) -> bool {
    state.config.void_proxy.email_enabled()
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn iso_after(now: chrono::DateTime<Utc>, duration: Duration) -> String {
    (now + duration).to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn body_error(code: &'static str, message: impl Into<String>, status: StatusCode) -> Response {
    (
        status,
        Json(json!({
            "ok": false,
            "error": { "code": code, "message": message.into() },
        })),
    )
        .into_response()
}

fn body_error_with_op(
    code: &'static str,
    message: impl Into<String>,
    status: StatusCode,
    operation_id: Option<&str>,
) -> Response {
    let mut object = Map::new();
    object.insert("ok".into(), Value::Bool(false));
    object.insert(
        "error".into(),
        json!({ "code": code, "message": message.into() }),
    );
    if let Some(operation_id) = operation_id {
        object.insert("operationId".into(), Value::String(operation_id.to_string()));
    }
    (status, Json(Value::Object(object))).into_response()
}

fn sha256_hex(value: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value);
    super::hex(hasher.finalize().as_slice())
}

fn token_digest(token: &str) -> String {
    sha256_hex(token.as_bytes())
}

fn new_token() -> String {
    crate::dns::new_token()
}

fn query_string(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

fn ensure_enabled(state: &AppState) -> Option<Response> {
    if email_enabled(state) {
        None
    } else {
        Some(capability_email())
    }
}

// ---------------------------------------------------------------------------
// Project-scoped routes (`/projects/{id}/email/*`)
// ---------------------------------------------------------------------------

pub async fn usage_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let now = Utc::now();
    let month = now.format("%Y-%m").to_string();
    let month_start = Utc
        .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .unwrap_or(now)
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let attempts: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_log WHERE project_id = ? AND direction = 'sent' AND timestamp >= ?",
    )
    .bind(&app.id)
    .bind(&month_start)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(0);
    let received: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_log WHERE project_id = ? AND direction = 'received' AND timestamp >= ?",
    )
    .bind(&app.id)
    .bind(&month_start)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(0);
    let (monthly, _burst) = match effective_limits(&state, &app.id).await {
        Ok(limits) => limits,
        Err(e) => {
            tracing::error!(error = %e, "email usage limits read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
    };
    Json(json!({
        "month": month,
        "suspended": false,
        "attempts": attempts,
        "limit": monthly,
        "remaining": (monthly as i64 - attempts).max(0),
        "received": received,
    }))
    .into_response()
}

async fn effective_limits(state: &AppState, project_id: &str) -> sqlx::Result<(u32, u32)> {
    let row: Option<(Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT monthly, burst FROM email_limit WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_optional(&state.pool)
    .await?;
    let monthly = row
        .as_ref()
        .and_then(|(monthly, _)| *monthly)
        .map(|v| v.clamp(0, u32::MAX as i64) as u32)
        .unwrap_or(state.config.void_proxy.email_monthly_limit);
    let burst = row
        .as_ref()
        .and_then(|(_, burst)| *burst)
        .map(|v| v.clamp(0, u32::MAX as i64) as u32)
        .unwrap_or(state.config.void_proxy.email_minute_limit);
    Ok((monthly, burst))
}

#[derive(Debug, Deserialize)]
pub struct LogsQuery {
    limit: Option<String>,
}

pub async fn logs_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let limit = match query.limit.as_deref() {
        None => 100i64,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(n) if (1..=100).contains(&n) => n,
            _ => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "limit must be a positive integer between 1 and 100".into(),
                )
            }
        },
    };
    let cutoff = (Utc::now() - Duration::days(LOG_RETENTION_DAYS))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let rows: Vec<(
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = match sqlx::query_as(
        "SELECT timestamp, direction, operation_id, status, recipient, \
                error_code, provider_reference \
         FROM email_log WHERE project_id = ? AND timestamp >= ? \
         ORDER BY timestamp DESC, id DESC LIMIT ?",
    )
    .bind(&app.id)
    .bind(&cutoff)
    .bind(limit)
    .fetch_all(&state.pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "email logs read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
    };
    let logs: Vec<Value> = rows
        .into_iter()
        .map(
            |(timestamp, direction, operation_id, status, recipient, error_code, provider_reference)| {
                json!({
                    "timestamp": timestamp,
                    "direction": direction,
                    "operationId": operation_id,
                    "recipient": recipient,
                    "status": status,
                    "errorCode": error_code,
                    "providerReference": provider_reference,
                })
            },
        )
        .collect();
    Json(json!({ "logs": logs })).into_response()
}

pub async fn operation_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, operation_id)): Path<(String, String)>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let row: Option<(String, String, Option<String>)> = match sqlx::query_as(
        "SELECT status, readiness_json, error FROM email_operation \
         WHERE project_id = ? AND operation_id = ?",
    )
    .bind(&app.id)
    .bind(&operation_id)
    .fetch_optional(&state.pool)
    .await
    {
        Ok(row) => row,
        Err(e) => {
            tracing::error!(error = %e, "email operation read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
    };
    let Some((status, readiness_json, error)) = row else {
        return err(
            StatusCode::NOT_FOUND,
            "not_found",
            "email operation not found".into(),
        );
    };
    let readiness: Value = serde_json::from_str(&readiness_json).unwrap_or_else(|_| json!({}));
    let mut body = Map::new();
    body.insert("operationId".into(), Value::String(operation_id));
    body.insert("status".into(), Value::String(status));
    body.insert("readiness".into(), readiness);
    if let Some(error) = error {
        body.insert("error".into(), Value::String(error));
    }
    Json(Value::Object(body)).into_response()
}

pub async fn destinations_list_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let rows: Vec<(String, String, String)> = match sqlx::query_as(
        "SELECT id, address, status FROM email_destination WHERE project_id = ? ORDER BY created_at, address",
    )
    .bind(&app.id)
    .fetch_all(&state.pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "email destinations read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
    };
    let destinations: Vec<Value> = rows
        .into_iter()
        .map(|(id, address, status)| json!({ "id": id, "address": address, "status": status }))
        .collect();
    Json(Value::Array(destinations)).into_response()
}

pub async fn destinations_add_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let Some(address) = body
        .get("address")
        .and_then(Value::as_str)
        .and_then(email::normalize_address)
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "address must be a valid email address".into(),
        );
    };
    // If the project was not created through the Void contract (or its
    // creator principal carries no email), register the acting operator's
    // account email as the creator destination on the first `allow`.
    ensure_creator_destination(
        &state,
        &app,
        &access.principal_id,
        Some(&address),
    )
    .await;
    let now = Utc::now();
    let existing: Option<(String, String)> = match sqlx::query_as(
        "SELECT id, status FROM email_destination WHERE project_id = ? AND address = ?",
    )
    .bind(&app.id)
    .bind(&address)
    .fetch_optional(&state.pool)
    .await
    {
        Ok(row) => row,
        Err(e) => {
            tracing::error!(error = %e, "email destination read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
    };
    let (destination_id, status, created) = match existing {
        Some((id, status)) if status == "verified" => {
            return Json(json!({
                "id": id,
                "address": address,
                "status": "verified",
                "verificationSent": false,
                "platformVerificationPending": false,
            }))
            .into_response();
        }
        Some((id, _)) => {
            let token = new_token();
            let digest = token_digest(&token);
            let expires = iso_after(now, Duration::days(7));
            if let Err(e) = sqlx::query(
                "UPDATE email_destination SET status = 'pending', verify_token_digest = ?, \
                 verify_expires_at = ? WHERE id = ? AND project_id = ?",
            )
            .bind(&digest)
            .bind(&expires)
            .bind(&id)
            .bind(&app.id)
            .execute(&state.pool)
            .await
            {
                tracing::error!(error = %e, "email destination update failed");
                return err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                    "email store unavailable".into(),
                );
            }
            if let Err(error) =
                send_verification_mail(&state, &app, &address, &token).await
            {
                tracing::warn!(error = %error, "email verification mail failed");
                return err(
                    StatusCode::BAD_GATEWAY,
                    "email_delivery_failed",
                    format!("verification email could not be sent: {error}"),
                );
            }
            (id, "pending".to_string(), false)
        }
        None => {
            let id = format!("ed_{}", models::new_id());
            let token = new_token();
            let digest = token_digest(&token);
            let expires = iso_after(now, Duration::days(7));
            if let Err(e) = sqlx::query(
                "INSERT INTO email_destination \
                 (id, project_id, address, status, verify_token_digest, verify_expires_at, created_at, source) \
                 VALUES (?, ?, ?, 'pending', ?, ?, ?, 'user')",
            )
            .bind(&id)
            .bind(&app.id)
            .bind(&address)
            .bind(&digest)
            .bind(&expires)
            .bind(now.to_rfc3339_opts(SecondsFormat::Millis, true))
            .execute(&state.pool)
            .await
            {
                tracing::error!(error = %e, "email destination insert failed");
                return err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                    "email store unavailable".into(),
                );
            }
            if let Err(error) =
                send_verification_mail(&state, &app, &address, &token).await
            {
                tracing::warn!(error = %error, "email verification mail failed");
                return err(
                    StatusCode::BAD_GATEWAY,
                    "email_delivery_failed",
                    format!("verification email could not be sent: {error}"),
                );
            }
            (id, "pending".to_string(), true)
        }
    };
    let response = json!({
        "id": destination_id,
        "address": address,
        "status": status,
        "verificationSent": true,
        "platformVerificationPending": true,
    });
    if created {
        (StatusCode::CREATED, Json(response)).into_response()
    } else {
        Json(response).into_response()
    }
}

pub async fn destination_remove_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, destination_id)): Path<(String, String)>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    match sqlx::query("DELETE FROM email_destination WHERE project_id = ? AND id = ?")
        .bind(&app.id)
        .bind(&destination_id)
        .execute(&state.pool)
        .await
    {
        Ok(result) if result.rows_affected() > 0 => {
            Json(json!({ "removed": true, "id": destination_id })).into_response()
        }
        Ok(_) => err(
            StatusCode::NOT_FOUND,
            "not_found",
            "email destination not found".into(),
        ),
        Err(e) => {
            tracing::error!(error = %e, "email destination delete failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            )
        }
    }
}

async fn alias_name(state: &AppState, project_id: &str) -> sqlx::Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT alias FROM email_project_settings WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(&state.pool)
            .await?,
    )
}

fn shared_inbound(recipient: &str) -> Value {
    json!({
        "recipient": recipient,
        "status": "unavailable",
        "reason": "Noite does not receive inbound email.",
    })
}

pub async fn settings_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let alias = match alias_name(&state, &app.id).await {
        Ok(alias) => alias,
        Err(e) => {
            tracing::error!(error = %e, "email settings read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
    };
    let domain = state.config.void_proxy.email_domain.clone();
    let primary_name = alias.clone().unwrap_or_else(|| app.slug.clone());
    Json(json!({
        "sharedDomain": domain,
        "emailAlias": alias,
        "domains": {
            "projectSlug": app.slug,
            "management": "self-serve",
        },
        "sharedInbound": shared_inbound(&format!("{primary_name}@{domain}")),
    }))
    .into_response()
}

fn valid_alias(alias: &str) -> bool {
    !alias.is_empty()
        && alias.len() <= 63
        && !alias.starts_with('-')
        && !alias.ends_with('-')
        && alias
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub async fn alias_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let Some(alias) = query_string(body.get("alias"))
        .map(|a| a.trim().to_ascii_lowercase())
        .filter(|a| valid_alias(a))
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "alias must be 1-63 lowercase letters, digits, or dashes".into(),
        );
    };
    let existing = match alias_name(&state, &app.id).await {
        Ok(existing) => existing,
        Err(e) => {
            tracing::error!(error = %e, "email alias read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
    };
    if let Some(existing) = existing {
        if existing == alias {
            let domain = state.config.void_proxy.email_domain.clone();
            let address = format!("{alias}@{domain}");
            return Json(json!({
                "alias": alias,
                "address": address,
                "sharedInbound": shared_inbound(&address),
            }))
            .into_response();
        }
        return err(
            StatusCode::CONFLICT,
            "alias_permanent",
            "the email alias is permanent and cannot be changed".into(),
        );
    }
    // Aliases share the platform mail domain with project slug addresses;
    // reserve names already used by another project's slug or alias.
    let slug_taken: Option<String> =
        match sqlx::query_scalar("SELECT id FROM app WHERE slug = ? AND id != ?")
            .bind(&alias)
            .bind(&app.id)
            .fetch_optional(&state.pool)
            .await
        {
            Ok(row) => row,
            Err(e) => {
                tracing::error!(error = %e, "email alias slug check failed");
                return err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                    "email store unavailable".into(),
                );
            }
        };
    if slug_taken.is_some() {
        return err(
            StatusCode::CONFLICT,
            "alias_unavailable",
            "that email alias is already used by another project".into(),
        );
    }
    let insert = sqlx::query(
        "INSERT INTO email_project_settings (project_id, alias, created_at) VALUES (?, ?, ?)",
    )
    .bind(&app.id)
    .bind(&alias)
    .bind(now_iso())
    .execute(&state.pool)
    .await;
    if let Err(e) = insert {
        let message = e.to_string();
        if message.contains("UNIQUE") {
            return err(
                StatusCode::CONFLICT,
                "alias_unavailable",
                "that email alias is already taken".into(),
            );
        }
        tracing::error!(error = %e, "email alias insert failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "email store unavailable".into(),
        );
    }
    let domain = state.config.void_proxy.email_domain.clone();
    let address = format!("{alias}@{domain}");
    Json(json!({
        "alias": alias,
        "address": address,
        "sharedInbound": shared_inbound(&address),
    }))
    .into_response()
}

fn normalize_domain(raw: &str) -> String {
    raw.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn valid_domain(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 || domain.contains('/') || domain.contains('@') {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

fn domain_challenge_name(domain: &str) -> String {
    format!("{DOMAIN_CHALLENGE_LABEL}.{domain}")
}

fn domain_challenge_value(token: &str) -> String {
    format!("{DOMAIN_VERIFY_PREFIX}{token}")
}

struct DomainRow {
    domain: String,
    project_id: String,
    status: String,
    verify_token: String,
    ingress_secret: String,
    verified_at: Option<String>,
    updated_at: String,
}

impl DomainRow {
    fn readiness(&self) -> Value {
        let observed = self.verified_at.clone().unwrap_or_else(|| self.updated_at.clone());
        let outbound = if self.status == "ready" {
            json!({
                "status": "ready",
                "reason": "the domain TXT record is verified; the operator SMTP relay must accept this sender domain",
                "observedAt": observed,
            })
        } else {
            json!({
                "status": "pending",
                "reason": format!(
                    "create a DNS TXT record at {} with value {}, then run `void email domain sync {}`",
                    domain_challenge_name(&self.domain),
                    domain_challenge_value(&self.verify_token),
                    self.domain
                ),
                "observedAt": observed,
            })
        };
        json!({
            "inbound": {
                "status": "unavailable",
                "reason": "Noite does not receive inbound email.",
                "observedAt": observed,
            },
            "outbound": outbound,
            "management": {
                "status": "ready",
                "reason": "managed by this Noite installation's DNS TXT ownership check",
                "observedAt": observed,
            },
        })
    }

    fn row_json(&self, operation_id: Option<&str>, operation_status: Option<&str>) -> Value {
        let status = if self.status == "ready" { "ready" } else { "pending" };
        let mut body = Map::new();
        body.insert("domain".into(), Value::String(self.domain.clone()));
        body.insert("status".into(), Value::String(status.into()));
        body.insert("managed_by".into(), Value::String("project".into()));
        body.insert("projectId".into(), Value::String(self.project_id.clone()));
        body.insert("readiness".into(), self.readiness());
        body.insert(
            "verification".into(),
            json!({
                "type": "TXT",
                "name": domain_challenge_name(&self.domain),
                "value": domain_challenge_value(&self.verify_token),
            }),
        );
        if let Some(operation_id) = operation_id {
            body.insert("operationId".into(), Value::String(operation_id.into()));
        }
        if let Some(operation_status) = operation_status {
            body.insert(
                "operationStatus".into(),
                Value::String(operation_status.into()),
            );
        }
        Value::Object(body)
    }
}

async fn load_domain(state: &AppState, domain: &str) -> sqlx::Result<Option<DomainRow>> {
    let row: Option<(String, String, String, String, String, Option<String>, String)> =
        sqlx::query_as(
            "SELECT domain, project_id, status, verify_token, ingress_secret, verified_at, updated_at \
             FROM email_domain WHERE domain = ?",
        )
        .bind(domain)
        .fetch_optional(&state.pool)
        .await?;
    Ok(row.map(
        |(domain, project_id, status, verify_token, ingress_secret, verified_at, updated_at)| {
            DomainRow {
                domain,
                project_id,
                status,
                verify_token,
                ingress_secret,
                verified_at,
                updated_at,
            }
        },
    ))
}

async fn save_operation(
    state: &AppState,
    project_id: &str,
    operation_id: &str,
    kind: &str,
    status: &str,
    readiness: &Value,
    error: Option<&str>,
) -> sqlx::Result<()> {
    let now = now_iso();
    sqlx::query(
        "INSERT INTO email_operation \
         (project_id, operation_id, kind, status, readiness_json, error, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (project_id, operation_id) DO UPDATE SET \
           status = excluded.status, readiness_json = excluded.readiness_json, \
           error = excluded.error, updated_at = excluded.updated_at",
    )
    .bind(project_id)
    .bind(operation_id)
    .bind(kind)
    .bind(status)
    .bind(readiness.to_string())
    .bind(error)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await?;
    Ok(())
}

fn attempt_id_from_body(body: &Value) -> String {
    body.get("attemptId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id.bytes().all(|b| (0x20..=0x7e).contains(&b))
        })
        .map(str::to_string)
        .unwrap_or_else(|| models::new_id())
}

pub async fn domains_list_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let rows: Vec<(String, String, String, String, String, Option<String>, String)> =
        match sqlx::query_as(
            "SELECT domain, project_id, status, verify_token, ingress_secret, verified_at, updated_at \
             FROM email_domain WHERE project_id = ? ORDER BY domain",
        )
        .bind(&app.id)
        .fetch_all(&state.pool)
        .await
        {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!(error = %e, "email domains read failed");
                return err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                    "email store unavailable".into(),
                );
            }
        };
    let list: Vec<Value> = rows
        .into_iter()
        .map(
            |(domain, project_id, status, verify_token, ingress_secret, verified_at, updated_at)| {
                DomainRow {
                    domain,
                    project_id,
                    status,
                    verify_token,
                    ingress_secret,
                    verified_at,
                    updated_at,
                }
                .row_json(None, None)
            },
        )
        .collect();
    Json(Value::Array(list)).into_response()
}

pub async fn domains_add_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let Some(domain) = query_string(body.get("domain")).map(normalize_domain) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "domain is required".into(),
        );
    };
    if !valid_domain(&domain) {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("invalid email domain `{domain}`"),
        );
    }
    if domain == state.config.void_proxy.email_domain.trim().to_ascii_lowercase() {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "the shared mail domain cannot be registered as a custom domain".into(),
        );
    }
    let operation_id = attempt_id_from_body(&body);
    let existing = match load_domain(&state, &domain).await {
        Ok(existing) => existing,
        Err(e) => {
            tracing::error!(error = %e, "email domain read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
    };
    if let Some(existing) = existing {
        if existing.project_id != app.id {
            return err(
                StatusCode::CONFLICT,
                "domain_taken",
                "that email domain is registered to another project".into(),
            );
        }
        let readiness = existing.readiness();
        if let Err(e) = save_operation(
            &state,
            &app.id,
            &operation_id,
            "domain-add",
            "completed",
            &readiness,
            None,
        )
        .await
        {
            tracing::error!(error = %e, "email operation write failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
        return Json(existing.row_json(Some(&operation_id), Some("completed"))).into_response();
    }
    let now = now_iso();
    let verify_token = new_token();
    let ingress_secret = new_token();
    if let Err(e) = sqlx::query(
        "INSERT INTO email_domain \
         (domain, project_id, status, verify_token, ingress_secret, created_at, updated_at) \
         VALUES (?, ?, 'pending', ?, ?, ?, ?)",
    )
    .bind(&domain)
    .bind(&app.id)
    .bind(&verify_token)
    .bind(&ingress_secret)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await
    {
        let message = e.to_string();
        if message.contains("UNIQUE") {
            return err(
                StatusCode::CONFLICT,
                "domain_taken",
                "that email domain is registered to another project".into(),
            );
        }
        tracing::error!(error = %e, "email domain insert failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "email store unavailable".into(),
        );
    }
    let row = DomainRow {
        domain,
        project_id: app.id.clone(),
        status: "pending".into(),
        verify_token,
        ingress_secret,
        verified_at: None,
        updated_at: now,
    };
    let readiness = row.readiness();
    if let Err(e) = save_operation(
        &state,
        &app.id,
        &operation_id,
        "domain-add",
        "completed",
        &readiness,
        None,
    )
    .await
    {
        tracing::error!(error = %e, "email operation write failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "email store unavailable".into(),
        );
    }
    Json(row.row_json(Some(&operation_id), Some("completed"))).into_response()
}

pub async fn domain_get_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, domain)): Path<(String, String)>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let domain = normalize_domain(&domain);
    match load_domain(&state, &domain).await {
        Ok(Some(row)) if row.project_id == app.id => {
            Json(row.row_json(None, None)).into_response()
        }
        Ok(_) => err(
            StatusCode::NOT_FOUND,
            "not_found",
            "email domain not found".into(),
        ),
        Err(e) => {
            tracing::error!(error = %e, "email domain read failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            )
        }
    }
}

pub async fn domain_sync_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, domain)): Path<(String, String)>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let domain = normalize_domain(&domain);
    let mut row = match load_domain(&state, &domain).await {
        Ok(Some(row)) if row.project_id == app.id => row,
        Ok(_) => {
            return err(
                StatusCode::NOT_FOUND,
                "not_found",
                "email domain not found".into(),
            )
        }
        Err(e) => {
            tracing::error!(error = %e, "email domain read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
    };
    let challenge_name = domain_challenge_name(&row.domain);
    let expected = domain_challenge_value(&row.verify_token);
    let records = match state.dns.txt_records(&challenge_name).await {
        Ok(records) => records,
        Err(error) => {
            // A transient resolver failure leaves the domain pending and
            // completes the reconciliation attempt with the readable reason.
            tracing::info!(%error, domain = %row.domain, "email domain TXT lookup failed");
            Vec::new()
        }
    };
    let verified = records.iter().any(|value| {
        value
            .trim()
            .trim_matches('"')
            .eq_ignore_ascii_case(&expected)
    });
    let now = now_iso();
    if verified && row.status != "ready" {
        if let Err(e) = sqlx::query(
            "UPDATE email_domain SET status = 'ready', verified_at = ?, updated_at = ? WHERE domain = ?",
        )
        .bind(&now)
        .bind(&now)
        .bind(&row.domain)
        .execute(&state.pool)
        .await
        {
            tracing::error!(error = %e, "email domain update failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
        row.status = "ready".into();
        row.verified_at = Some(now.clone());
        row.updated_at = now.clone();
    }
    let operation_id = models::new_id();
    let readiness = row.readiness();
    if let Err(e) = save_operation(
        &state,
        &app.id,
        &operation_id,
        "domain-sync",
        "completed",
        &readiness,
        None,
    )
    .await
    {
        tracing::error!(error = %e, "email operation write failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "email store unavailable".into(),
        );
    }
    let mut body = row.row_json(Some(&operation_id), Some("completed"));
    if !verified {
        if let Some(outbound) = body
            .get_mut("readiness")
            .and_then(|r| r.get_mut("outbound"))
            .and_then(Value::as_object_mut)
        {
            outbound.insert(
                "reason".into(),
                Value::String(format!(
                    "no TXT record at {challenge_name} with value {expected} found yet; publish it and run sync again"
                )),
            );
        }
    }
    Json(body).into_response()
}

pub async fn domain_rotate_secret_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, domain)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let domain = normalize_domain(&domain);
    let mut row = match load_domain(&state, &domain).await {
        Ok(Some(row)) if row.project_id == app.id => row,
        Ok(_) => {
            return err(
                StatusCode::NOT_FOUND,
                "not_found",
                "email domain not found".into(),
            )
        }
        Err(e) => {
            tracing::error!(error = %e, "email domain read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
    };
    let operation_id = attempt_id_from_body(&body);
    let secret = new_token();
    let now = now_iso();
    if let Err(e) = sqlx::query(
        "UPDATE email_domain SET ingress_secret = ?, updated_at = ? WHERE domain = ?",
    )
    .bind(&secret)
    .bind(&now)
    .bind(&row.domain)
    .execute(&state.pool)
    .await
    {
        tracing::error!(error = %e, "email domain secret rotate failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "email store unavailable".into(),
        );
    }
    row.ingress_secret = secret;
    row.updated_at = now;
    let readiness = row.readiness();
    if let Err(e) = save_operation(
        &state,
        &app.id,
        &operation_id,
        "domain-rotate-secret",
        "completed",
        &readiness,
        None,
    )
    .await
    {
        tracing::error!(error = %e, "email operation write failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "email store unavailable".into(),
        );
    }
    Json(row.row_json(Some(&operation_id), Some("completed"))).into_response()
}

pub async fn domain_remove_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, domain)): Path<(String, String)>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let domain = normalize_domain(&domain);
    let row = match load_domain(&state, &domain).await {
        Ok(Some(row)) if row.project_id == app.id => row,
        Ok(_) => {
            return err(
                StatusCode::NOT_FOUND,
                "not_found",
                "email domain not found".into(),
            )
        }
        Err(e) => {
            tracing::error!(error = %e, "email domain read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
    };
    let operation_id = models::new_id();
    if let Err(e) = sqlx::query("DELETE FROM email_domain WHERE domain = ? AND project_id = ?")
        .bind(&row.domain)
        .bind(&app.id)
        .execute(&state.pool)
        .await
    {
        tracing::error!(error = %e, "email domain delete failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "email store unavailable".into(),
        );
    }
    Json(json!({
        "removed": true,
        "operationId": operation_id,
        "operationStatus": "completed",
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Public verification link
// ---------------------------------------------------------------------------

pub async fn verify_email_handler(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Response {
    if token.is_empty() || token.len() > 256 || !token.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return (StatusCode::NOT_FOUND, Html("<h1>Verification link is invalid or expired.</h1>".to_string()))
            .into_response();
    }
    let digest = token_digest(&token);
    let now = now_iso();
    let updated = sqlx::query(
        "UPDATE email_destination SET status = 'verified', verified_at = ?, \
         verify_token_digest = NULL, verify_expires_at = NULL \
         WHERE verify_token_digest = ? AND status = 'pending' \
           AND (verify_expires_at IS NULL OR verify_expires_at > ?)",
    )
    .bind(&now)
    .bind(&digest)
    .bind(&now)
    .execute(&state.pool)
    .await;
    match updated {
        Ok(result) if result.rows_affected() > 0 => (
            StatusCode::OK,
            Html(
                "<h1>Email verified.</h1><p>You can return to your terminal and run <code>void email destinations</code>.</p>"
                    .to_string(),
            ),
        )
            .into_response(),
        Ok(_) => {
            // Already verified (token cleared) and a repeated click on the
            // original link cannot be distinguished; report expired/unknown.
            (
                StatusCode::GONE,
                Html("<h1>Verification link is invalid or has expired.</h1>".to_string()),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "email verification failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Html("<h1>Verification is temporarily unavailable.</h1>".to_string()),
            )
                .into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// Destination verification mail and creator auto-registration
// ---------------------------------------------------------------------------

async fn send_verification_mail(
    state: &AppState,
    app: &App,
    address: &str,
    token: &str,
) -> Result<(), email::EmailError> {
    let from = email::platform_from(&state.config);
    if from.is_empty() {
        return Err(email::EmailError::NotConfigured);
    }
    let link = format!(
        "{}/email/verify/{}",
        state.config.public_api_origin(),
        token
    );
    let subject = format!("Verify your email address for {}", app.slug);
    let text = format!(
        "Verify that you want to receive email from the project {slug} at {address}.\n\n\
         Click this link to verify the address:\n\n{link}\n\n\
         If you did not request this, ignore this message.\n",
        slug = app.slug,
        address = address,
        link = link,
    );
    email::send_text(&state.config, &from, address, &subject, &text).await
}

/// Register the project creator's account email (when the principal carries
/// one in `display`, as console accounts do) as a pending destination and
/// send its verification link best-effort. Safe to call on every project
/// create and again from the first `allow`; an existing row is reused.
pub(crate) async fn ensure_creator_destination(
    state: &AppState,
    app: &App,
    principal_id: &str,
    only_if_absent: Option<&str>,
) {
    let display: Option<String> =
        match sqlx::query_scalar("SELECT display FROM principal WHERE id = ?")
            .bind(principal_id)
            .fetch_optional(&state.pool)
            .await
        {
            Ok(display) => display,
            Err(error) => {
                tracing::warn!(error = %error, "email creator destination principal read failed");
                None
            }
        };
    let Some(creator_email) = display.as_deref().and_then(email::normalize_address) else {
        return;
    };
    let existing: Option<(String, String)> = match sqlx::query_as(
        "SELECT id, status FROM email_destination WHERE project_id = ? AND address = ?",
    )
    .bind(&app.id)
    .bind(&creator_email)
    .fetch_optional(&state.pool)
    .await
    {
        Ok(row) => row,
        Err(_) => None,
    };
    if let Some((id, status)) = existing {
        if let Some(address) = only_if_absent {
            if address == creator_email && status == "pending" {
                let _ = id;
            }
        }
        // Mark an existing matching row as the creator's own destination.
        let _ = sqlx::query(
            "UPDATE email_destination SET source = 'creator' WHERE project_id = ? AND address = ?",
        )
        .bind(&app.id)
        .bind(&creator_email)
        .execute(&state.pool)
        .await;
        return;
    }
    // If the project already has a creator-marked row under another address
    // (creator changed their account email), leave it and add this one only
    // when it is the address being allowed or the project has no creator row.
    let has_creator: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_destination WHERE project_id = ? AND source = 'creator'",
    )
    .bind(&app.id)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(0);
    if has_creator > 0 && only_if_absent.is_none() {
        return;
    }
    let id = format!("ed_{}", models::new_id());
    let token = new_token();
    let digest = token_digest(&token);
    let now = Utc::now();
    let expires = iso_after(now, Duration::days(7));
    if let Err(error) = sqlx::query(
        "INSERT INTO email_destination \
         (id, project_id, address, status, verify_token_digest, verify_expires_at, created_at, source) \
         VALUES (?, ?, ?, 'pending', ?, ?, ?, 'creator')",
    )
    .bind(&id)
    .bind(&app.id)
    .bind(&creator_email)
    .bind(&digest)
    .bind(&expires)
    .bind(now.to_rfc3339_opts(SecondsFormat::Millis, true))
    .execute(&state.pool)
    .await
    {
        tracing::warn!(error = %error, "email creator destination insert failed");
        return;
    }
    if email_enabled(state) {
        if let Err(error) = send_verification_mail(state, app, &creator_email, &token).await {
            tracing::warn!(error = %error, address = %creator_email, "email creator verification mail failed");
        }
    }
}

// ---------------------------------------------------------------------------
// Platform proxy `/email/send` engine (token-authenticated)
// ---------------------------------------------------------------------------

fn as_str_option(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

impl From<MimeRefusal> for (StatusCode, &'static str, String) {
    fn from(refusal: MimeRefusal) -> Self {
        match refusal {
            MimeRefusal::TooLargeEncoded => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "MIME_ERROR",
                "mime exceeds 5242880 bytes".to_string(),
            ),
            MimeRefusal::InvalidBase64 => (
                StatusCode::BAD_REQUEST,
                "MIME_ERROR",
                "invalid base64 mime".to_string(),
            ),
            MimeRefusal::TooLargeDecoded => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "MIME_ERROR",
                "mime exceeds 5242880 bytes".to_string(),
            ),
            MimeRefusal::HeadersTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "MIME_ERROR",
                "custom headers exceed the 16 KiB limit".to_string(),
            ),
        }
    }
}

struct Refusal {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl Refusal {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn into_response(self, operation_id: Option<&str>) -> Response {
        body_error_with_op(self.code, self.message, self.status, operation_id)
    }
}

fn normalize_recipients(
    raw: &[Value],
) -> Result<Vec<Mailbox>, Refusal> {
    let mut recipients = Vec::new();
    let mut seen = HashSet::new();
    for item in raw {
        let Some(item) = item.as_str() else {
            continue;
        };
        if item.len() > email::MAX_ADDRESS_LEN {
            return Err(Refusal::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "INVALID_TO",
                "recipient exceeds 320 characters",
            ));
        }
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if seen.contains(&lower) {
            continue;
        }
        let Some(mailbox) = email::parse_mailbox(&lower) else {
            return Err(Refusal::new(
                StatusCode::BAD_REQUEST,
                "INVALID_TO",
                "invalid recipient address",
            ));
        };
        seen.insert(mailbox.address.clone());
        recipients.push(mailbox);
    }
    if recipients.is_empty() {
        return Err(Refusal::new(
            StatusCode::OK,
            "INVALID_TO",
            "no recipients",
        ));
    }
    Ok(recipients)
}

fn shared_local_ok(local: &str) -> bool {
    let mut segments = local.split('+');
    let base = segments.next().unwrap_or("");
    if base.is_empty()
        || !base
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    {
        return false;
    }
    segments.all(|tag| {
        !tag.is_empty()
            && tag.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'.' | b'_' | b'=' | b'/' | b'-')
            })
    })
}

fn validate_sender(
    from: &str,
    slug: &str,
    alias: Option<&str>,
    shared_domain: &str,
    verified_domains: &HashSet<String>,
) -> Result<String, Refusal> {
    if from.len() > email::MAX_ADDRESS_LEN {
        return Err(Refusal::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "INVALID_FROM",
            "sender exceeds 320 characters",
        ));
    }
    if from.is_empty() || !from.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(Refusal::new(
            StatusCode::FORBIDDEN,
            "INVALID_FROM",
            "from address must be printable ASCII",
        ));
    }
    let lower = from.to_ascii_lowercase();
    let Some(at) = lower.find('@') else {
        return Err(Refusal::new(
            StatusCode::OK,
            "INVALID_FROM",
            "from address must be a single addr-spec",
        ));
    };
    if at != lower.rfind('@').unwrap_or(at) {
        return Err(Refusal::new(
            StatusCode::OK,
            "INVALID_FROM",
            "from address must be a single addr-spec",
        ));
    }
    let local = &lower[..at];
    let domain = &lower[at + 1..];
    if domain.is_empty() || local.is_empty() {
        return Err(Refusal::new(
            StatusCode::OK,
            "INVALID_FROM",
            "from address must be a single addr-spec",
        ));
    }
    let slug = slug.trim().to_ascii_lowercase();
    if slug.is_empty() {
        return Err(Refusal::new(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_ERROR",
            "email sender identity is not configured",
        ));
    }
    if domain == shared_domain {
        if !shared_local_ok(local) {
            return Err(Refusal::new(
                StatusCode::OK,
                "INVALID_FROM",
                format!("from address must be <{slug}>[+tag]@{shared_domain}"),
            ));
        }
        let prefix = local.split('+').next().unwrap_or("");
        let matches_alias = alias.is_some_and(|a| a.eq_ignore_ascii_case(prefix));
        if prefix != slug && !matches_alias {
            return Err(Refusal::new(
                StatusCode::OK,
                "INVALID_FROM",
                format!("from address must be <{slug}>[+tag]@{shared_domain}"),
            ));
        }
        return Ok(lower);
    }
    if verified_domains.contains(domain) && email::parse_mailbox(&lower).is_some() {
        return Ok(lower);
    }
    Err(Refusal::new(
        StatusCode::OK,
        "INVALID_FROM",
        format!(
            "from address must use the configured domain {shared_domain} or a verified custom email domain"
        ),
    ))
}

fn payload_digest(from: &str, recipients: &[Mailbox], mime_base64: &str) -> String {
    // Explicit unit separators between every field: addresses are strict
    // addr-specs and base64 has no U+001F, so the material is unambiguous.
    let mut sorted: Vec<&str> = recipients.iter().map(|r| r.address.as_str()).collect();
    sorted.sort_unstable();
    let material = format!("{from}\x1f{}\x1f{mime_base64}", sorted.join("\x1f"));
    sha256_hex(material.as_bytes())
}

async fn stored_proxy_token(
    state: &AppState,
    app_id: &str,
    environment_id: Option<&str>,
) -> sqlx::Result<Option<String>> {
    if let Some(environment_id) = environment_id.filter(|id| !id.trim().is_empty()) {
        let Some(environment) = db::get_environment(&state.pool, environment_id).await? else {
            return Ok(None);
        };
        if environment.app_id != app_id {
            return Ok(None);
        }
        return Ok(db::get_env_override(&state.pool, environment_id, "__VOID_PROXY_TOKEN")
            .await?
            .map(|row| row.value));
    }
    Ok(db::get_env(&state.pool, app_id, "__VOID_PROXY_TOKEN")
        .await?
        .map(|row| row.value))
}

/// `POST /void-proxy/email/send` on the public API origin: the cohosted
/// `noite-void-proxy` forwards the app's runtime request here after its own
/// service-binding auth. The same per-fleet token is verified again, pinned
/// to the app/environment.
pub async fn proxy_send_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid JSON body" })),
            )
                .into_response()
        }
    };
    let Some(object) = parsed.as_object() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid JSON body" })),
        )
            .into_response();
    };
    let project_id = object.get("projectId").and_then(Value::as_str);
    let token = object.get("aiToken").and_then(Value::as_str);
    let (Some(project_id), Some(token)) = (project_id.filter(|v| !v.is_empty()), token.filter(|v| !v.is_empty())) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "projectId and aiToken required" })),
        )
            .into_response();
    };
    let app = match db::get_app(&state.pool, project_id).await {
        Ok(Some(app)) => app,
        Ok(None) => {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "invalid project token" })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "email proxy app read failed");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "email store unavailable" })),
            )
                .into_response();
        }
    };
    let environment_id = headers
        .get("x-noite-environment-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let expected = match stored_proxy_token(&state, &app.id, environment_id).await {
        Ok(Some(value)) => value,
        Ok(None) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "proxy not configured" })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "email proxy token read failed");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "email store unavailable" })),
            )
                .into_response();
        }
    };
    if !constant_time_eq(token.as_bytes(), expected.as_bytes()) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "invalid project token" })),
        )
            .into_response();
    }

    if !email_enabled(&state) {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({ "error": "email not configured" })),
        )
            .into_response();
    }
    let Some(_) = email::smtp_params(&state.config) else {
        return body_error(
            "UPSTREAM_ERROR",
            "email sending is not configured",
            StatusCode::BAD_GATEWAY,
        );
    };

    handle_send(&state, &app, object).await
}

async fn handle_send(state: &AppState, app: &App, body: &Map<String, Value>) -> Response {
    let from = as_str_option(body.get("from")).filter(|v| !v.trim().is_empty());
    let mime_base64 = as_str_option(body.get("mimeBase64")).filter(|v| !v.is_empty());
    let Some(recipients_raw) = body.get("recipients").and_then(Value::as_array) else {
        return body_error("UPSTREAM_ERROR", "invalid body", StatusCode::BAD_REQUEST);
    };

    // Resolve the idempotency/operation key before any other validation,
    // matching Void's proxy precedence.
    let caller_key = as_str_option(body.get("idempotencyKey"));
    if let Some(key) = caller_key {
        if key.is_empty()
            || key.len() > 128
            || !key.bytes().all(|b| (0x20..=0x7e).contains(&b))
        {
            return body_error(
                "INVALID_TO",
                "invalid idempotency key",
                StatusCode::BAD_REQUEST,
            );
        }
    }
    let request_id = as_str_option(body.get("requestId"));
    let operation_key = caller_key
        .map(str::to_string)
        .or_else(|| {
            request_id
                .filter(|id| {
                    !id.is_empty()
                        && id.len() <= 128
                        && id.bytes().all(|b| (0x20..=0x7e).contains(&b))
                })
                .map(str::to_string)
        })
        .unwrap_or_else(|| models::new_id());

    let (Some(from), Some(mime_base64)) = (from, mime_base64) else {
        return body_error("UPSTREAM_ERROR", "invalid body", StatusCode::BAD_REQUEST);
    };
    if recipients_raw.len() > email::MAX_RECIPIENTS {
        return body_error(
            "INVALID_TO",
            format!(
                "too many recipients (max {}, got {})",
                email::MAX_RECIPIENTS,
                recipients_raw.len()
            ),
            StatusCode::PAYLOAD_TOO_LARGE,
        );
    }
    if from.len() > email::MAX_ADDRESS_LEN {
        return body_error(
            "INVALID_FROM",
            "sender exceeds 320 characters",
            StatusCode::PAYLOAD_TOO_LARGE,
        );
    }
    let shared_domain = state
        .config
        .void_proxy
        .email_domain
        .trim()
        .to_ascii_lowercase();
    if shared_domain.is_empty() {
        return body_error(
            "UPSTREAM_ERROR",
            "email sender domain is not configured",
            StatusCode::BAD_GATEWAY,
        );
    }
    let recipients = match normalize_recipients(recipients_raw) {
        Ok(recipients) => recipients,
        Err(refusal) => return refusal.into_response(None),
    };
    let raw = match email::validate_mime(mime_base64) {
        Ok(raw) => raw,
        Err(refusal) => {
            let (status, code, message) = refusal.into();
            return body_error(code, message, status);
        }
    };
    let alias = match alias_name(state, &app.id).await {
        Ok(alias) => alias,
        Err(e) => {
            tracing::error!(error = %e, "email alias read failed");
            return body_error(
                "UPSTREAM_ERROR",
                "email admission unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    let verified_domains: HashSet<String> = match sqlx::query_scalar::<_, String>(
        "SELECT domain FROM email_domain WHERE project_id = ? AND status = 'ready'",
    )
    .bind(&app.id)
    .fetch_all(&state.pool)
    .await
    {
        Ok(domains) => domains.into_iter().collect(),
        Err(e) => {
            tracing::error!(error = %e, "email domains read failed");
            return body_error(
                "UPSTREAM_ERROR",
                "email admission unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    let from_lower = match validate_sender(
        from.trim(),
        &app.slug,
        alias.as_deref(),
        &shared_domain,
        &verified_domains,
    ) {
        Ok(from) => from,
        Err(refusal) => return refusal.into_response(None),
    };
    if let Some(detail) = email::mime_from_mismatch(&raw, &from_lower) {
        return body_error("INVALID_FROM", detail, StatusCode::FORBIDDEN);
    }

    let digest = payload_digest(&from_lower, &recipients, mime_base64);
    let operation_id = models::new_id();
    let now = Utc::now();
    let now_iso = now.to_rfc3339_opts(SecondsFormat::Millis, true);

    // Reservation transaction: idempotency replay/conflict, quota check and
    // attempt rows in one BEGIN IMMEDIATE write lock.
    let mut tx = match crate::authority::begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error = %e, "email send transaction failed");
            return body_error(
                "UPSTREAM_ERROR",
                "email admission unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    let expires_old_cutoff = now_iso.clone();
    let _ = sqlx::query("DELETE FROM email_idempotency WHERE project_id = ? AND expires_at <= ?")
        .bind(&app.id)
        .bind(&expires_old_cutoff)
        .execute(&mut *tx)
        .await;
    let stored: Option<(String, String, i64, String)> = match sqlx::query_as(
        "SELECT digest, body_json, status, operation_id FROM email_idempotency \
         WHERE project_id = ? AND idem_key = ?",
    )
    .bind(&app.id)
    .bind(&operation_key)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(row) => row,
        Err(e) => {
            tracing::error!(error = %e, "email idempotency read failed");
            return body_error(
                "UPSTREAM_ERROR",
                "email idempotency store unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    if let Some((stored_digest, body_json, status, _stored_operation)) = stored {
        drop(tx);
        if stored_digest != digest {
            return body_error(
                "IDEMPOTENCY_CONFLICT",
                "idempotency key has different content",
                StatusCode::CONFLICT,
            );
        }
        let body_value: Value = serde_json::from_str(&body_json).unwrap_or(Value::Null);
        return (
            StatusCode::from_u16(status as u16).unwrap_or(StatusCode::OK),
            Json(body_value),
        )
            .into_response();
    }

    // Quota: count this project's sent attempts in the UTC month and the
    // rolling 60 seconds, including failed/unknown attempts.
    let month_start = Utc
        .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .unwrap_or(now)
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let minute_cutoff = (now - Duration::seconds(60))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let (monthly_limit, minute_limit) = match effective_limits(state, &app.id).await {
        Ok(limits) => limits,
        Err(e) => {
            tracing::error!(error = %e, "email limits read failed");
            return body_error(
                "UPSTREAM_ERROR",
                "email admission unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    let month_attempts: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_log WHERE project_id = ? AND direction = 'sent' AND timestamp >= ?",
    )
    .bind(&app.id)
    .bind(&month_start)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(count) => count,
        Err(e) => {
            tracing::error!(error = %e, "email quota read failed");
            return body_error(
                "UPSTREAM_ERROR",
                "email admission unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    let minute_attempts: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_log WHERE project_id = ? AND direction = 'sent' AND timestamp >= ?",
    )
    .bind(&app.id)
    .bind(&minute_cutoff)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(count) => count,
        Err(e) => {
            tracing::error!(error = %e, "email quota read failed");
            return body_error(
                "UPSTREAM_ERROR",
                "email admission unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    let requested_count = recipients.len() as i64;
    if month_attempts + requested_count > monthly_limit as i64
        || minute_attempts + requested_count > minute_limit as i64
    {
        drop(tx);
        return body_error_with_op(
            "QUOTA_EXCEEDED",
            "email recipient attempt quota exceeded",
            StatusCode::TOO_MANY_REQUESTS,
            Some(&operation_id),
        );
    }
    // Retain logs 30 days and reserve one attempt row per requested recipient
    // before provider submission (a crash still leaves them charged).
    let log_cutoff = (now - Duration::days(LOG_RETENTION_DAYS))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let _ = sqlx::query("DELETE FROM email_log WHERE project_id = ? AND timestamp < ?")
        .bind(&app.id)
        .bind(&log_cutoff)
        .execute(&mut *tx)
        .await;
    for recipient in &recipients {
        if let Err(e) = sqlx::query(
            "INSERT INTO email_log \
             (project_id, operation_id, timestamp, direction, recipient, status) \
             VALUES (?, ?, ?, 'sent', ?, 'attempt_started')",
        )
        .bind(&app.id)
        .bind(&operation_id)
        .bind(&now_iso)
        .bind(&recipient.address)
        .execute(&mut *tx)
        .await
        {
            tracing::error!(error = %e, "email attempt reserve failed");
            return body_error(
                "UPSTREAM_ERROR",
                "email admission unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    }
    if let Err(e) = tx.commit().await {
        tracing::error!(error = %e, "email reservation commit failed");
        return body_error(
            "UPSTREAM_ERROR",
            "email admission unavailable",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }

    // Admission under the operator recipient policy.
    let verified_destinations: HashSet<String> = if state.config.void_proxy.email_recipients
        == EmailRecipientsPolicy::Verified
    {
        match sqlx::query_scalar::<_, String>(
            "SELECT address FROM email_destination WHERE project_id = ? AND status = 'verified'",
        )
        .bind(&app.id)
        .fetch_all(&state.pool)
        .await
        {
            Ok(rows) => rows.into_iter().collect(),
            Err(e) => {
                tracing::error!(error = %e, "email destinations read failed");
                return body_error(
                    "UPSTREAM_ERROR",
                    "email admission unavailable",
                    StatusCode::SERVICE_UNAVAILABLE,
                );
            }
        }
    } else {
        HashSet::new()
    };
    let mut admitted = Vec::new();
    let mut rejected = HashSet::new();
    for recipient in &recipients {
        let allowed = state.config.void_proxy.email_recipients == EmailRecipientsPolicy::Any
            || verified_destinations.contains(&recipient.address);
        if allowed {
            admitted.push(recipient.address.clone());
        } else {
            rejected.insert(recipient.address.clone());
        }
    }

    let outcomes: HashMap<String, RecipientOutcome> = if admitted.is_empty() {
        HashMap::new()
    } else {
        let params = match email::smtp_params(&state.config) {
            Some(params) => params,
            None => {
                return body_error_with_op(
                    "UPSTREAM_ERROR",
                    "email sending is not configured",
                    StatusCode::BAD_GATEWAY,
                    Some(&operation_id),
                );
            }
        };
        email::smtp_submit(&params, &from_lower, &admitted, &raw)
            .await
            .into_iter()
            .map(|outcome| (outcome.recipient.clone(), outcome))
            .collect()
    };

    enum Delivery {
        Accepted { message_id: String },
        Rejected { code: String, message: String },
        Failed { code: String, message: String },
        Unknown { code: String, message: String },
    }
    let deliveries: Vec<(&Mailbox, Delivery)> = recipients
        .iter()
        .map(|recipient| {
            let delivery = if rejected.contains(&recipient.address) {
                Delivery::Rejected {
                    code: "UNVERIFIED_DESTINATION".to_string(),
                    message: format!("recipient '{}' is not verified", recipient.address),
                }
            } else {
                match outcomes.get(&recipient.address) {
                    Some(outcome) if outcome.ok => Delivery::Accepted {
                        message_id: outcome.message_id.clone().unwrap_or_default(),
                    },
                    Some(outcome) => {
                        let code = outcome
                            .code
                            .clone()
                            .unwrap_or_else(|| "UPSTREAM_ERROR".to_string());
                        let message = outcome
                            .message
                            .clone()
                            .unwrap_or_else(|| "email submission failed".to_string());
                        if outcome.state.as_deref() == Some("outcome_unknown") {
                            Delivery::Unknown { code, message }
                        } else {
                            Delivery::Failed { code, message }
                        }
                    }
                    None => Delivery::Unknown {
                        code: "OUTCOME_UNKNOWN".to_string(),
                        message: "provider outcome unknown; inspect email logs before retrying"
                            .to_string(),
                    },
                }
            };
            (recipient, delivery)
        })
        .collect();

    // Persist every recipient's final state in the logs store.
    for (recipient, delivery) in &deliveries {
        let (status, error_code, provider_reference): (&str, Option<String>, Option<String>) =
            match delivery {
                Delivery::Accepted { message_id } => {
                    ("provider_accepted", None, Some(message_id.clone()))
                }
                Delivery::Rejected { code, .. } => ("rejected", Some(code.clone()), None),
                Delivery::Failed { code, .. } => ("failed", Some(code.clone()), None),
                Delivery::Unknown { code, .. } => {
                    ("outcome_unknown", Some(code.clone()), None)
                }
            };
        if let Err(e) = sqlx::query(
            "UPDATE email_log SET status = ?, error_code = ?, provider_reference = ? \
             WHERE project_id = ? AND operation_id = ? AND recipient = ?",
        )
        .bind(status)
        .bind(&error_code)
        .bind(&provider_reference)
        .bind(&app.id)
        .bind(&operation_id)
        .bind(&recipient.address)
        .execute(&state.pool)
        .await
        {
            tracing::warn!(error = %e, "email log finalize failed");
        }
    }

    let all_accepted = deliveries
        .iter()
        .all(|(_, delivery)| matches!(delivery, Delivery::Accepted { .. }));
    let body_value = if all_accepted {
        let ids: Vec<Value> = deliveries
            .iter()
            .map(|(recipient, delivery)| match delivery {
                Delivery::Accepted { message_id } => json!({
                    "recipient": recipient.address,
                    "messageId": message_id,
                    "state": "provider_accepted",
                }),
                _ => Value::Null,
            })
            .collect();
        json!({ "ok": true, "ids": ids, "operationId": operation_id })
    } else {
        let deliveries_json: Vec<Value> = deliveries
            .iter()
            .map(|(recipient, delivery)| match delivery {
                Delivery::Accepted { message_id } => json!({
                    "recipient": recipient.address,
                    "ok": true,
                    "messageId": message_id,
                    "state": "provider_accepted",
                }),
                Delivery::Rejected { code, message } => json!({
                    "recipient": recipient.address,
                    "ok": false,
                    "error": { "code": code, "message": message },
                    "state": "rejected",
                }),
                Delivery::Failed { code, message } => json!({
                    "recipient": recipient.address,
                    "ok": false,
                    "error": { "code": code, "message": message },
                    "state": "failed",
                }),
                Delivery::Unknown { code, message } => json!({
                    "recipient": recipient.address,
                    "ok": false,
                    "error": { "code": code, "message": message },
                    "state": "outcome_unknown",
                }),
            })
            .collect();
        json!({
            "ok": false,
            "deliveries": deliveries_json,
            "operationId": operation_id,
        })
    };
    // Store the outcome for 30 days so a retry with the same key replays it
    // without another provider submission (best effort after a real send).
    let idem_expires = iso_after(now, Duration::days(IDEMPOTENCY_TTL_DAYS));
    if let Err(e) = sqlx::query(
        "INSERT INTO email_idempotency \
         (project_id, idem_key, digest, status, body_json, operation_id, created_at, expires_at) \
         VALUES (?, ?, ?, 200, ?, ?, ?, ?) \
         ON CONFLICT (project_id, idem_key) DO UPDATE SET \
           digest = excluded.digest, status = excluded.status, body_json = excluded.body_json, \
           operation_id = excluded.operation_id, created_at = excluded.created_at, \
           expires_at = excluded.expires_at",
    )
    .bind(&app.id)
    .bind(&operation_key)
    .bind(&digest)
    .bind(body_value.to_string())
    .bind(&operation_id)
    .bind(&now_iso)
    .bind(&idem_expires)
    .execute(&state.pool)
    .await
    {
        tracing::warn!(error = %e, "email idempotency store failed");
    }
    Json(body_value).into_response()
}

