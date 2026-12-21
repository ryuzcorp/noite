//! Void platform email routes and the token-authenticated send engine.
//!
//! `void email` (void 1.17.1) talks to `/projects/{id}/email/*`; the tenant
//! app's `sendEmail()` reaches the platform proxy, which forwards
//! `/email/send` to [`proxy_send_handler`] — on the public API origin from
//! per-fleet proxies, over the runner's loopback listener from the platform
//! proxy (same handler and token auth, so the platform uid needs no public
//! egress for it). State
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
use base64::Engine as _;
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

use super::{
    err,
    operator_core::{
        dry_run, err_json, invalid_argument, ok_json, page_fields, pagination, preview,
        OperatorAuth, OperatorBody,
    },
    projects::app_scoped,
};

const EMAIL_MESSAGE: &str = "This Void platform does not enable email.";
const IDEMPOTENCY_TTL_DAYS: i64 = 30;
const LOG_RETENTION_DAYS: i64 = 30;
const DOMAIN_CHALLENGE_LABEL: &str = "_noite-email";
const DOMAIN_VERIFY_PREFIX: &str = "noite-email-verify=";
const POLICY_SETTING_KEY: &str = "email.recipients_policy";
const DOMAINS_MANAGEMENT_SETTING_KEY: &str = "email.domains_management";
const VERIFICATION_OP_PREFIX: &str = "verify:";
const VERIFICATION_COOLDOWN_SECS: i64 = 600;
const VERIFICATION_PROJECT_DAILY_CAP: i64 = 20;
const VERIFICATION_TARGET_DAILY_CAP: i64 = 5;

type EmailLogRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);
type EmailDomainRow = (
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    String,
);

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

async fn effective_recipients_policy(state: &AppState) -> EmailRecipientsPolicy {
    match db::get_setting(&state.pool, POLICY_SETTING_KEY)
        .await
        .ok()
        .flatten()
        .as_deref()
    {
        Some("any") => EmailRecipientsPolicy::Any,
        Some("verified") => EmailRecipientsPolicy::Verified,
        _ => state.config.void_proxy.email_recipients,
    }
}

async fn effective_domains_management(state: &AppState) -> String {
    match db::get_setting(&state.pool, DOMAINS_MANAGEMENT_SETTING_KEY)
        .await
        .ok()
        .flatten()
        .as_deref()
    {
        Some("admin") => "admin".to_string(),
        _ => "self-serve".to_string(),
    }
}

async fn ensure_self_serve_email_domains(state: &AppState) -> Option<Response> {
    if effective_domains_management(state).await == "admin" {
        return Some(err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "email domains are managed by the instance operator".into(),
        ));
    }
    None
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
        object.insert(
            "operationId".into(),
            Value::String(operation_id.to_string()),
        );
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
    let row: Option<(Option<i64>, Option<i64>)> =
        sqlx::query_as("SELECT monthly, burst FROM email_limit WHERE project_id = ?")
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
    let rows: Vec<EmailLogRow> = match sqlx::query_as(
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
            |(
                timestamp,
                direction,
                operation_id,
                status,
                recipient,
                error_code,
                provider_reference,
            )| {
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
            mark_first_allowed_as_creator(&state, &app.id, &address).await;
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
            let verification_op = match reserve_verification_mail(&state, &app, &address).await {
                Ok(op) => op,
                Err(response) => return response,
            };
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
                send_verification_mail(&state, &app, &address, &token, &verification_op).await
            {
                tracing::warn!(error = %error, "email verification mail failed");
                finish_verification_mail(&state, &app.id, &verification_op, false).await;
                return err(
                    StatusCode::BAD_GATEWAY,
                    "email_delivery_failed",
                    format!("verification email could not be sent: {error}"),
                );
            }
            finish_verification_mail(&state, &app.id, &verification_op, true).await;
            mark_first_allowed_as_creator(&state, &app.id, &address).await;
            (id, "pending".to_string(), false)
        }
        None => {
            let verification_op = match reserve_verification_mail(&state, &app, &address).await {
                Ok(op) => op,
                Err(response) => return response,
            };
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
                send_verification_mail(&state, &app, &address, &token, &verification_op).await
            {
                tracing::warn!(error = %error, "email verification mail failed");
                finish_verification_mail(&state, &app.id, &verification_op, false).await;
                return err(
                    StatusCode::BAD_GATEWAY,
                    "email_delivery_failed",
                    format!("verification email could not be sent: {error}"),
                );
            }
            finish_verification_mail(&state, &app.id, &verification_op, true).await;
            mark_first_allowed_as_creator(&state, &app.id, &address).await;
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
    sqlx::query_scalar("SELECT alias FROM email_project_settings WHERE project_id = ?")
        .bind(project_id)
        .fetch_optional(&state.pool)
        .await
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
    let management = effective_domains_management(&state).await;
    Json(json!({
        "sharedDomain": domain,
        "emailAlias": alias,
        "domains": {
            "projectSlug": app.slug,
            "management": management,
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
        && !email::local_part_reserved(alias)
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
    match email::alias_taken(&state.pool, &alias, Some(&app.id)).await {
        Ok(true) => {
            return err(
                StatusCode::CONFLICT,
                "alias_unavailable",
                "that email alias is already taken".into(),
            )
        }
        Ok(false) => {}
        Err(e) => {
            tracing::error!(error = %e, "email alias check failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            );
        }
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

/// Resolve the ownership TXT record once and persist `ready` when it matches.
/// Returns whether the current record proves ownership.
async fn check_domain_dns(state: &AppState, row: &mut DomainRow) -> bool {
    let challenge_name = domain_challenge_name(&row.domain);
    let expected = domain_challenge_value(&row.verify_token);
    let records = match state.dns.txt_records(&challenge_name).await {
        Ok(records) => records,
        Err(error) => {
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
    if verified && row.status != "ready" {
        let now = now_iso();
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
            return false;
        }
        row.status = "ready".into();
        row.verified_at = Some(now.clone());
        row.updated_at = now;
    }
    verified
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
        let observed = self
            .verified_at
            .clone()
            .unwrap_or_else(|| self.updated_at.clone());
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
        let status = if self.status == "ready" {
            "ready"
        } else {
            "pending"
        };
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
    let row: Option<EmailDomainRow> = sqlx::query_as(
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
            !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| (0x20..=0x7e).contains(&b))
        })
        .map(str::to_string)
        .unwrap_or_else(models::new_id)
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
    let rows: Vec<EmailDomainRow> = match sqlx::query_as(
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
            |(
                domain,
                project_id,
                status,
                verify_token,
                ingress_secret,
                verified_at,
                updated_at,
            )| {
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
    if let Some(res) = ensure_self_serve_email_domains(&state).await {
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
    if domain
        == state
            .config
            .void_proxy
            .email_domain
            .trim()
            .to_ascii_lowercase()
    {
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
        Ok(Some(row)) if row.project_id == app.id => Json(row.row_json(None, None)).into_response(),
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
    if let Some(res) = ensure_self_serve_email_domains(&state).await {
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
    let verified = check_domain_dns(&state, &mut row).await;
    let challenge_name = domain_challenge_name(&row.domain);
    let expected = domain_challenge_value(&row.verify_token);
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
    if let Some(res) = ensure_self_serve_email_domains(&state).await {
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
    if let Err(e) =
        sqlx::query("UPDATE email_domain SET ingress_secret = ?, updated_at = ? WHERE domain = ?")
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
    if let Some(res) = ensure_self_serve_email_domains(&state).await {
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

fn confirmation_page_html(embedded_token: Option<&str>) -> String {
    let embedded = match embedded_token {
        Some(token) => serde_json::to_string(token)
            .unwrap_or_else(|_| "\"\"".into())
            .replace('<', "\\u003c"),
        None => "null".into(),
    };
    format!(
        r#"<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><meta name="referrer" content="no-referrer"><title>Verify email</title></head>
<body>
<h1>Verify your email address</h1>
<p id="status">Click the button below to confirm this address.</p>
<button id="confirm" type="button">Verify email</button>
<script>
const embeddedToken = {embedded};
const token = decodeURIComponent(location.hash.slice(1)) || embeddedToken || "";
const status = document.getElementById("status");
const button = document.getElementById("confirm");
button.addEventListener("click", async () => {{
  button.disabled = true;
  status.textContent = "Verifying...";
  try {{
    const response = await fetch("/email/verify", {{
      method: "POST",
      headers: {{ "content-type": "application/json" }},
      body: JSON.stringify({{ token }})
    }});
    const body = await response.json().catch(() => ({{}}));
    status.textContent = body.message || (response.ok ? "Email verified." : "Verification failed.");
  }} catch (error) {{
    status.textContent = "Verification is temporarily unavailable.";
  }}
}});
if (!token) {{
  status.textContent = "Verification link is invalid or has expired.";
  button.disabled = true;
}}
</script>
</body>
</html>"#
    )
}

/// Link token stays in the URL fragment so it never reaches access logs.
pub async fn verify_email_page_handler() -> Response {
    Html(confirmation_page_html(None)).into_response()
}

/// Non-mutating confirmation page for a token carried in the path; GET never
/// verifies, the page's button POSTs to `/email/verify`.
pub async fn verify_email_link_page_handler(Path(token): Path<String>) -> Response {
    if token.is_empty()
        || token.len() > 256
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return (
            StatusCode::GONE,
            Html("<h1>Verification link is invalid or has expired.</h1>".to_string()),
        )
            .into_response();
    }
    Html(confirmation_page_html(Some(&token))).into_response()
}

pub async fn verify_email_post_handler(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let Some(token) = body.get("token").and_then(Value::as_str) else {
        return err_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "verification token is required",
        );
    };
    if token.is_empty() || token.len() > 256 || !token.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return err_json(
            StatusCode::GONE,
            "not_found",
            "Verification link is invalid or has expired.",
        );
    }
    let digest = token_digest(token);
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
        Ok(result) if result.rows_affected() > 0 => Json(json!({
            "ok": true,
            "message": "Email verified. You can return to your terminal and run void email destinations.",
        }))
        .into_response(),
        Ok(_) => err_json(
            StatusCode::GONE,
            "not_found",
            "Verification link is invalid or has expired.",
        ),
        Err(e) => {
            tracing::error!(error = %e, "email verification failed");
            err_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "Verification is temporarily unavailable.",
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Destination verification mail and creator auto-registration
// ---------------------------------------------------------------------------

fn escape_plain(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            ch if ch.is_control() => out.push(' '),
            ch => out.push(ch),
        }
    }
    out
}

#[allow(clippy::result_large_err)]
async fn reserve_verification_mail(
    state: &AppState,
    app: &App,
    address: &str,
) -> Result<String, Response> {
    let operation_id = format!("{VERIFICATION_OP_PREFIX}{}", models::new_id());
    let now = Utc::now();
    let now_text = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let cooldown_cutoff = iso_after(now, Duration::seconds(-VERIFICATION_COOLDOWN_SECS));
    let daily_cutoff = iso_after(now, Duration::days(-1));
    let month_start = Utc
        .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .unwrap_or(now)
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let minute_cutoff = iso_after(now, Duration::seconds(-60));
    let mut tx = match crate::authority::begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error = %e, "email verification transaction failed");
            return Err(err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            ));
        }
    };
    let cooldown: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_log WHERE recipient = ? \
         AND operation_id LIKE 'verify:%' AND timestamp >= ?",
    )
    .bind(address)
    .bind(&cooldown_cutoff)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(value) => value,
        Err(e) => {
            tracing::error!(error = %e, "email verification cooldown read failed");
            return Err(err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            ));
        }
    };
    if cooldown > 0 {
        return Err(err_json(
            StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            "a verification email was sent recently; wait before requesting another.",
        ));
    }
    let target_daily: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_log WHERE recipient = ? \
         AND operation_id LIKE 'verify:%' AND timestamp >= ?",
    )
    .bind(address)
    .bind(&daily_cutoff)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(value) => value,
        Err(e) => {
            tracing::error!(error = %e, "email verification target cap read failed");
            return Err(err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            ));
        }
    };
    let project_daily: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_log WHERE project_id = ? \
         AND operation_id LIKE 'verify:%' AND timestamp >= ?",
    )
    .bind(&app.id)
    .bind(&daily_cutoff)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(value) => value,
        Err(e) => {
            tracing::error!(error = %e, "email verification project cap read failed");
            return Err(err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            ));
        }
    };
    if target_daily >= VERIFICATION_TARGET_DAILY_CAP
        || project_daily >= VERIFICATION_PROJECT_DAILY_CAP
    {
        return Err(err_json(
            StatusCode::TOO_MANY_REQUESTS,
            "RATE_LIMITED",
            "verification email limit reached; try again later.",
        ));
    }
    let limit_row: Option<(Option<i64>, Option<i64>)> =
        match sqlx::query_as("SELECT monthly, burst FROM email_limit WHERE project_id = ?")
            .bind(&app.id)
            .fetch_optional(&mut *tx)
            .await
        {
            Ok(row) => row,
            Err(e) => {
                tracing::error!(error = %e, "email verification limits read failed");
                return Err(err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                    "email store unavailable".into(),
                ));
            }
        };
    let monthly_limit = limit_row
        .as_ref()
        .and_then(|(monthly, _)| *monthly)
        .map(|value| value.clamp(0, i64::from(u32::MAX)))
        .unwrap_or(i64::from(state.config.void_proxy.email_monthly_limit));
    let minute_limit = limit_row
        .as_ref()
        .and_then(|(_, burst)| *burst)
        .map(|value| value.clamp(0, i64::from(u32::MAX)))
        .unwrap_or(i64::from(state.config.void_proxy.email_minute_limit));
    let month_attempts: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_log WHERE project_id = ? AND direction = 'sent' AND timestamp >= ?",
    )
    .bind(&app.id)
    .bind(&month_start)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(value) => value,
        Err(e) => {
            tracing::error!(error = %e, "email verification quota read failed");
            return Err(err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            ));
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
        Ok(value) => value,
        Err(e) => {
            tracing::error!(error = %e, "email verification quota read failed");
            return Err(err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "email store unavailable".into(),
            ));
        }
    };
    if month_attempts + 1 > monthly_limit || minute_attempts + 1 > minute_limit {
        return Err(body_error_with_op(
            "QUOTA_EXCEEDED",
            "email recipient attempt quota exceeded",
            StatusCode::TOO_MANY_REQUESTS,
            Some(&operation_id),
        ));
    }
    if let Err(e) = sqlx::query(
        "INSERT INTO email_log \
         (project_id, operation_id, timestamp, direction, recipient, status) \
         VALUES (?, ?, ?, 'sent', ?, 'verification_pending')",
    )
    .bind(&app.id)
    .bind(&operation_id)
    .bind(&now_text)
    .bind(address)
    .execute(&mut *tx)
    .await
    {
        tracing::error!(error = %e, "email verification attempt reserve failed");
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "email store unavailable".into(),
        ));
    }
    if let Err(e) = tx.commit().await {
        tracing::error!(error = %e, "email verification reservation commit failed");
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "email store unavailable".into(),
        ));
    }
    Ok(operation_id)
}

async fn finish_verification_mail(
    state: &AppState,
    project_id: &str,
    operation_id: &str,
    sent: bool,
) {
    let status = if sent {
        "verification_sent"
    } else {
        "verification_failed"
    };
    if let Err(e) = sqlx::query(
        "UPDATE email_log SET status = ?, error_code = ? WHERE project_id = ? AND operation_id = ?",
    )
    .bind(status)
    .bind(if sent { None } else { Some("UPSTREAM_ERROR") })
    .bind(project_id)
    .bind(operation_id)
    .execute(&state.pool)
    .await
    {
        tracing::warn!(error = %e, "email verification log update failed");
    }
}

#[cfg(test)]
static TEST_PLATFORM_PROXY_URL: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn set_test_platform_proxy_url(url: Option<String>) {
    if let Ok(mut slot) = TEST_PLATFORM_PROXY_URL.lock() {
        *slot = url;
    }
}

async fn send_verification_mail(
    state: &AppState,
    app: &App,
    address: &str,
    token: &str,
    operation_id: &str,
) -> Result<(), email::EmailError> {
    let from = email::platform_from(&state.config);
    if from.is_empty() {
        return Err(email::EmailError::NotConfigured);
    }
    let link = format!(
        "{}/email/verify#{}",
        state.config.public_api_origin(),
        token
    );
    let slug = escape_plain(&app.slug);
    let subject = format!("Verify your email address for {slug}");
    let text = format!(
        "Verify that you want to receive email from the project {slug} at {address}.\n\n\
         Click this link to verify the address:\n\n{link}\n\n\
         If you did not request this, ignore this message.\n",
        slug = slug,
        address = address,
        link = link,
    );
    // The single project send path: the runner builds the platform MIME and
    // submits it through the platform proxy, which forwards to the send
    // engine (`proxy_send_handler`, platform-token authed) — the same
    // outcome shapes a runtime send reports. The verification reserve owns
    // quotas/cooldowns/caps; the operation id rides as the idempotency key
    // so a retried verification replays instead of resending.
    let raw = email::build_text_mime(&from, address, &subject, &text)?;
    let proxy_token =
        crate::source::platform_proxy::platform_proxy_token(&state.pool, &state.config)
            .await
            .map_err(|_| email::EmailError::NotConfigured)?;
    #[cfg(test)]
    let public_base = TEST_PLATFORM_PROXY_URL
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .unwrap_or_else(|| crate::source::platform::public_base(&state.config));
    #[cfg(not(test))]
    let public_base = crate::source::platform::public_base(&state.config);
    let outcome: Value = reqwest::Client::new()
        .post(format!("{public_base}/email/send"))
        .header("content-type", "application/json")
        .json(&serde_json::json!({
            "projectId": app.id,
            "aiToken": proxy_token,
            "from": from,
            "recipients": [address],
            "mimeBase64": base64::engine::general_purpose::STANDARD.encode(&raw),
            "idempotencyKey": operation_id,
        }))
        .send()
        .await
        .map_err(|error| email::EmailError::Smtp(format!("platform proxy send: {error}")))?
        .json()
        .await
        .map_err(|error| email::EmailError::Smtp(format!("platform proxy reply: {error}")))?;
    if outcome.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    Err(email::EmailError::Smtp(verification_failure_message(
        &outcome,
    )))
}

/// The human-readable refusal for a failed runner-originated send, mirroring
/// the proxy's flattening: a top-level `{error, message}`, a bare string
/// error, or the first failed delivery's nested error.
fn verification_failure_message(outcome: &Value) -> String {
    if let Some(error) = outcome.get("error") {
        if let Some(message) = error.get("message").and_then(Value::as_str) {
            return message.to_string();
        }
        if let Some(code) = error.as_str() {
            return code.to_string();
        }
    }
    if let Some(deliveries) = outcome.get("deliveries").and_then(Value::as_array) {
        for delivery in deliveries {
            let failed = delivery.get("ok").and_then(Value::as_bool) == Some(false);
            if !failed {
                continue;
            }
            if let Some(message) = delivery
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
            {
                return message.to_string();
            }
        }
    }
    "email delivery was refused".to_string()
}

/// When a project was created by a principal whose `display` is not an
/// email (operator principals often carry a name or login), the first
/// `void email allow` marks its address as the creator fallback destination.
async fn mark_first_allowed_as_creator(state: &AppState, project_id: &str, address: &str) {
    if let Err(error) = sqlx::query(
        "UPDATE email_destination SET source = 'creator' \
         WHERE project_id = ? AND address = ? AND NOT EXISTS ( \
           SELECT 1 FROM email_destination existing \
           WHERE existing.project_id = email_destination.project_id \
             AND existing.source = 'creator')",
    )
    .bind(project_id)
    .bind(address)
    .execute(&state.pool)
    .await
    {
        tracing::warn!(error = %error, "email creator fallback mark failed");
    }
}

/// Register the project creator's account email (when the principal carries
/// one in `display`, as console accounts do) as a pending destination and
/// send its verification link best-effort at project creation.
pub(crate) async fn ensure_creator_destination(state: &AppState, app: &App, principal_id: &str) {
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
    let existing: Option<(String, String)> = sqlx::query_as(
        "SELECT id, status FROM email_destination WHERE project_id = ? AND address = ?",
    )
    .bind(&app.id)
    .bind(&creator_email)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or_default();
    if let Some((_id, _status)) = existing {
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
    let has_creator: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_destination WHERE project_id = ? AND source = 'creator'",
    )
    .bind(&app.id)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(0);
    if has_creator > 0 {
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
        if let Ok(verification_op) = reserve_verification_mail(state, app, &creator_email).await {
            match send_verification_mail(state, app, &creator_email, &token, &verification_op).await
            {
                Ok(()) => finish_verification_mail(state, &app.id, &verification_op, true).await,
                Err(error) => {
                    tracing::warn!(error = %error, address = %creator_email, "email creator verification mail failed");
                    finish_verification_mail(state, &app.id, &verification_op, false).await;
                }
            }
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
            MimeRefusal::BareLineEnding => (
                StatusCode::BAD_REQUEST,
                "MIME_ERROR",
                "mime must use CRLF line endings".to_string(),
            ),
            MimeRefusal::HeaderControl => (
                StatusCode::BAD_REQUEST,
                "MIME_ERROR",
                "mime headers contain control characters".to_string(),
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

fn normalize_recipients(raw: &[Value]) -> Result<Vec<Mailbox>, Refusal> {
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
        return Err(Refusal::new(StatusCode::OK, "INVALID_TO", "no recipients"));
    }
    Ok(recipients)
}

fn shared_local_ok(local: &str) -> bool {
    let mut segments = local.split('+');
    let base = segments.next().unwrap_or("");
    if base.is_empty()
        || !base.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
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
        let reserved_prefix = local.split('+').next().unwrap_or("");
        if email::local_part_reserved(reserved_prefix) {
            return Err(Refusal::new(
                StatusCode::OK,
                "INVALID_FROM",
                "from local part is reserved for the platform".to_string(),
            ));
        }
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

/// Collect `boundary=` parameter values from one (possibly folded) MIME
/// header field, preserving appearance order and deduplicating.
fn collect_header_boundaries(header: &str, boundaries: &mut Vec<String>) {
    let lower = header.to_ascii_lowercase();
    let mut search = 0;
    while let Some(offset) = lower[search..].find("boundary=") {
        let value_start = search + offset + "boundary=".len();
        let rest = &header[value_start..];
        let leading = rest.len() - rest.trim_start().len();
        let start = value_start + leading;
        let after = &header[start..];
        let value = if let Some(quoted) = after.strip_prefix('"') {
            match quoted.find('"') {
                Some(end) => &quoted[..end],
                None => quoted.split_ascii_whitespace().next().unwrap_or(""),
            }
        } else {
            let end = after
                .find(|ch: char| ch == ';' || ch.is_ascii_whitespace())
                .unwrap_or(after.len());
            &after[..end]
        };
        if !value.is_empty() && !boundaries.iter().any(|existing| existing == value) {
            boundaries.push(value.to_string());
        }
        search = value_start;
    }
}

/// Normalize random MIME fields Void's builder adds per attempt (`Message-ID`,
/// `Date`, multipart boundaries) before hashing idempotent payloads.
fn normalize_mime_for_digest(raw: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(raw);
    let (headers, body) = text
        .split_once("\r\n\r\n")
        .map_or((text.as_ref(), ""), |(headers, body)| (headers, body));
    let mut kept_headers = String::new();
    let mut skipping = false;
    for line in headers.split("\r\n") {
        if skipping && (line.starts_with(' ') || line.starts_with('\t')) {
            continue;
        }
        skipping = false;
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("message-id:") || lower.starts_with("date:") {
            skipping = true;
            continue;
        }
        kept_headers.push_str(line);
        kept_headers.push_str("\r\n");
    }
    let mut normalized = format!("{kept_headers}\r\n{body}");
    // Walk MIME header blocks, including nested multipart part headers, and
    // collect every boundary parameter. Void folds long boundaries onto a
    // continuation line, so parse complete folded header fields.
    let mut boundaries: Vec<String> = Vec::new();
    {
        let mut in_headers = true;
        let mut field = String::new();
        let mut has_field = false;
        for line in normalized.split("\r\n") {
            if in_headers {
                if line.is_empty() {
                    if has_field {
                        collect_header_boundaries(&field, &mut boundaries);
                        field.clear();
                        has_field = false;
                    }
                    in_headers = false;
                    continue;
                }
                if line.starts_with(' ') || line.starts_with('\t') {
                    if has_field {
                        field.push(' ');
                        field.push_str(line.trim_start());
                    } else {
                        field.push_str(line);
                        has_field = true;
                    }
                    continue;
                }
                if has_field {
                    collect_header_boundaries(&field, &mut boundaries);
                    field.clear();
                }
                field.push_str(line);
                has_field = true;
                continue;
            }
            if let Some(rest) = line.trim_end().strip_prefix("--") {
                let matched = boundaries.iter().find(|boundary| {
                    rest == boundary.as_str() || rest.strip_suffix("--") == Some(boundary.as_str())
                });
                if let Some(boundary) = matched {
                    let closing = rest.len() == boundary.len() + 2
                        && rest.starts_with(boundary.as_str())
                        && rest.ends_with("--");
                    if !closing {
                        in_headers = true;
                    }
                }
            }
        }
        if has_field {
            collect_header_boundaries(&field, &mut boundaries);
        }
    }
    // Replace each boundary everywhere (headers, nested part headers and
    // delimiter lines). Longest first avoids a shorter token matching inside
    // another boundary value.
    let mut indexed: Vec<(usize, &str)> = boundaries
        .iter()
        .enumerate()
        .map(|(index, boundary)| (index, boundary.as_str()))
        .collect();
    indexed.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
    for (index, boundary) in indexed {
        normalized = normalized.replace(boundary, &format!("__VOID_BOUNDARY_{index}__"));
    }
    normalized.into_bytes()
}

fn payload_digest(from: &str, recipients: &[Mailbox], raw_mime: &[u8]) -> String {
    // Explicit separators: from cannot contain unit separators, recipients are
    // validated addr-specs without them, and the MIME follows the last one.
    let mut sorted: Vec<&str> = recipients.iter().map(|r| r.address.as_str()).collect();
    sorted.sort_unstable();
    let mut hasher = Sha256::new();
    hasher.update(from.as_bytes());
    for recipient in sorted {
        hasher.update(b"\x1f");
        hasher.update(recipient.as_bytes());
    }
    hasher.update(b"\x1f");
    hasher.update(normalize_mime_for_digest(raw_mime));
    crate::api::void_platform::hex(&hasher.finalize())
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
        return Ok(
            db::get_env_override(&state.pool, environment_id, "__VOID_PROXY_TOKEN")
                .await?
                .map(|row| row.value),
        );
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
    let (Some(project_id), Some(token)) = (
        project_id.filter(|v| !v.is_empty()),
        token.filter(|v| !v.is_empty()),
    ) else {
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
    let fleet = match stored_proxy_token(&state, &app.id, environment_id).await {
        Ok(value) => value,
        Err(e) => {
            tracing::error!(error = %e, "email proxy token read failed");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "email store unavailable" })),
            )
                .into_response();
        }
    };
    // Either the fleet's own proxy token (runtime sends through the
    // cohosted proxy) or the platform proxy token (runner-originated sends
    // through the platform proxy): both pin to the app, and the platform
    // token additionally marks the send as runner-pre-authorized — quotas
    // and verification state were settled by the verification reserve, so
    // the platform engine below skips admission and quota re-checks. The
    // fleet lookup runs first so a project that never deployed (no fleet
    // token row yet) still verifies through the platform token.
    let platform_token =
        crate::source::platform_proxy::platform_proxy_token(&state.pool, &state.config)
            .await
            .ok();
    let runner_originated = platform_token
        .as_deref()
        .is_some_and(|platform| constant_time_eq(token.as_bytes(), platform.as_bytes()));
    if !runner_originated {
        let Some(expected) = fleet else {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "proxy not configured" })),
            )
                .into_response();
        };
        if !constant_time_eq(token.as_bytes(), expected.as_bytes()) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "invalid project token" })),
            )
                .into_response();
        }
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

    if runner_originated {
        return handle_platform_send(&state, &app, object).await;
    }
    handle_send(&state, &app, object).await
}

/// One recipient's provider outcome, shared by the runtime send engine and
/// the runner-originated platform engine below.
enum Delivery {
    Accepted { message_id: String },
    Rejected { code: String, message: String },
    Failed { code: String, message: String },
    Unknown { code: String, message: String },
}

/// The project-mail delivery code for one SMTP outcome. The shared submit
/// path distinguishes a permanent RCPT 5xx (`RECIPIENT_REJECTED`) for the
/// instance route, but the project runtime contract predates that code, so
/// project deliveries — bodies and `email_log` rows alike — keep reporting
/// `UPSTREAM_ERROR` there.
fn project_outcome_code(outcome: &email::RecipientOutcome) -> String {
    match outcome.code.as_deref() {
        Some("RECIPIENT_REJECTED") | None => "UPSTREAM_ERROR".to_string(),
        Some(code) => code.to_string(),
    }
}

/// The Void runtime outcome shape both engines answer: `{ok: true, ids,
/// operationId}` when every recipient was accepted, `{ok: false,
/// deliveries, operationId}` otherwise. The platform proxy forwards the
/// body verbatim, so runner-originated sends report the same shapes a
/// runtime send would.
fn send_outcome_body(operation_id: &str, deliveries: &[(&Mailbox, Delivery)]) -> Value {
    let all_accepted = deliveries
        .iter()
        .all(|(_, delivery)| matches!(delivery, Delivery::Accepted { .. }));
    if all_accepted {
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
    }
}

/// Idempotency lookup shared by both engines: expire old keys, then replay
/// a stored outcome, report a pending send as unknown, or refuse a key
/// whose content changed. `Ok(None)` = fresh key, the caller reserves it.
/// Runs inside the caller's reservation transaction so a concurrent retry
/// sees the committed row instead of double-sending.
async fn check_send_idempotency(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    app_id: &str,
    operation_key: &str,
    digest: &str,
    now_iso: &str,
) -> Result<Option<Response>, Box<Response>> {
    let _ = sqlx::query("DELETE FROM email_idempotency WHERE project_id = ? AND expires_at <= ?")
        .bind(app_id)
        .bind(now_iso)
        .execute(&mut **tx)
        .await;
    let stored: Option<(String, String, i64, String)> = match sqlx::query_as(
        "SELECT digest, body_json, status, operation_id FROM email_idempotency \
         WHERE project_id = ? AND idem_key = ?",
    )
    .bind(app_id)
    .bind(operation_key)
    .fetch_optional(&mut **tx)
    .await
    {
        Ok(row) => row,
        Err(e) => {
            tracing::error!(error = %e, "email idempotency read failed");
            return Err(Box::new(body_error(
                "UPSTREAM_ERROR",
                "email idempotency store unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
            )));
        }
    };
    if let Some((stored_digest, body_json, status, stored_operation)) = stored {
        if stored_digest != digest {
            return Ok(Some(body_error(
                "IDEMPOTENCY_CONFLICT",
                "idempotency key has different content",
                StatusCode::CONFLICT,
            )));
        }
        if status == 202 {
            return Ok(Some(body_error_with_op(
                "OUTCOME_UNKNOWN",
                "email send outcome is unknown; inspect email logs before retrying",
                StatusCode::BAD_GATEWAY,
                Some(&stored_operation),
            )));
        }
        let body_value: Value = serde_json::from_str(&body_json).unwrap_or(Value::Null);
        return Ok(Some(
            (
                StatusCode::from_u16(status as u16).unwrap_or(StatusCode::OK),
                Json(body_value),
            )
                .into_response(),
        ));
    }
    Ok(None)
}

/// One stored send outcome: the idempotency key, payload digest and outcome
/// body both engines record after submitting.
struct SendOutcome<'a> {
    app_id: &'a str,
    operation_key: &'a str,
    digest: &'a str,
    operation_id: &'a str,
    body: &'a Value,
    now: chrono::DateTime<Utc>,
    now_iso: &'a str,
}

/// Store one send outcome for 30 days so a retry with the same key replays
/// it without another provider submission (best effort after a real send).
async fn store_send_outcome(state: &AppState, outcome: &SendOutcome<'_>) {
    let SendOutcome {
        app_id,
        operation_key,
        digest,
        operation_id,
        body,
        now,
        now_iso,
    } = outcome;
    let idem_expires = iso_after(*now, Duration::days(IDEMPOTENCY_TTL_DAYS));
    if let Err(e) = sqlx::query(
        "INSERT INTO email_idempotency \
         (project_id, idem_key, digest, status, body_json, operation_id, created_at, expires_at) \
         VALUES (?, ?, ?, 200, ?, ?, ?, ?) \
         ON CONFLICT (project_id, idem_key) DO UPDATE SET \
           digest = excluded.digest, status = excluded.status, body_json = excluded.body_json, \
           operation_id = excluded.operation_id, created_at = excluded.created_at, \
           expires_at = excluded.expires_at",
    )
    .bind(app_id)
    .bind(operation_key)
    .bind(digest)
    .bind(body.to_string())
    .bind(operation_id)
    .bind(now_iso)
    .bind(&idem_expires)
    .execute(&state.pool)
    .await
    {
        tracing::warn!(error = %e, "email idempotency store failed");
    }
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
        if key.is_empty() || key.len() > 128 || !key.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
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
        .unwrap_or_else(models::new_id);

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
    let policy = effective_recipients_policy(state).await;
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

    let digest = payload_digest(&from_lower, &recipients, &raw);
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
    match check_send_idempotency(&mut tx, &app.id, &operation_key, &digest, &now_iso).await {
        Ok(Some(replay)) => return replay,
        Ok(None) => {}
        Err(unavailable) => return *unavailable,
    }

    // Quota: count this project's sent attempts in the UTC month and the
    // rolling 60 seconds, including failed/unknown attempts.
    let month_start = Utc
        .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .unwrap_or(now)
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let minute_cutoff = (now - Duration::seconds(60)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let limit_row: Result<Option<(Option<i64>, Option<i64>)>, _> =
        sqlx::query_as("SELECT monthly, burst FROM email_limit WHERE project_id = ?")
            .bind(&app.id)
            .fetch_optional(&mut *tx)
            .await;
    let limit_row = match limit_row {
        Ok(row) => row,
        Err(e) => {
            tracing::error!(error = %e, "email limits read failed");
            return body_error(
                "UPSTREAM_ERROR",
                "email admission unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    let monthly_limit = limit_row
        .as_ref()
        .and_then(|(monthly, _)| *monthly)
        .map(|value| value.clamp(0, u32::MAX as i64) as u32)
        .unwrap_or(state.config.void_proxy.email_monthly_limit);
    let minute_limit = limit_row
        .and_then(|(_, burst)| burst)
        .map(|value| value.clamp(0, i64::from(u32::MAX)) as u32)
        .unwrap_or(state.config.void_proxy.email_minute_limit);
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
    let log_cutoff =
        (now - Duration::days(LOG_RETENTION_DAYS)).to_rfc3339_opts(SecondsFormat::Millis, true);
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
    // Reserve the idempotency key while the admission write lock is held.
    // A crash after this commit leaves a pending row, so a retry sees
    // OUTCOME_UNKNOWN with the same operationId instead of sending again.
    let pending_expires = iso_after(now, Duration::days(IDEMPOTENCY_TTL_DAYS));
    if let Err(e) = sqlx::query(
        "INSERT INTO email_idempotency \
         (project_id, idem_key, digest, status, body_json, operation_id, created_at, expires_at) \
         VALUES (?, ?, ?, 202, '', ?, ?, ?)",
    )
    .bind(&app.id)
    .bind(&operation_key)
    .bind(&digest)
    .bind(&operation_id)
    .bind(&now_iso)
    .bind(&pending_expires)
    .execute(&mut *tx)
    .await
    {
        tracing::error!(error = %e, "email idempotency reserve failed");
        return body_error(
            "UPSTREAM_ERROR",
            "email admission unavailable",
            StatusCode::SERVICE_UNAVAILABLE,
        );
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
    let verified_destinations: HashSet<String> = if policy == EmailRecipientsPolicy::Verified {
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
        let allowed = policy == EmailRecipientsPolicy::Any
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
        match tokio::time::timeout(
            email::SMTP_TOTAL_DEADLINE,
            email::smtp_submit(&params, &from_lower, &admitted, &raw),
        )
        .await
        {
            Ok(outcomes) => outcomes
                .into_iter()
                .map(|outcome| (outcome.recipient.clone(), outcome))
                .collect(),
            Err(_) => admitted
                .iter()
                .map(|recipient| {
                    (
                        recipient.clone(),
                        RecipientOutcome {
                            recipient: recipient.clone(),
                            ok: false,
                            message_id: None,
                            state: Some("outcome_unknown".to_string()),
                            code: Some("OUTCOME_UNKNOWN".to_string()),
                            message: Some(
                                "email delivery deadline exceeded; outcome unknown".to_string(),
                            ),
                        },
                    )
                })
                .collect(),
        }
    };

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
                        let code = project_outcome_code(outcome);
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
                Delivery::Unknown { code, .. } => ("outcome_unknown", Some(code.clone()), None),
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

    let body_value = send_outcome_body(&operation_id, &deliveries);
    store_send_outcome(
        state,
        &SendOutcome {
            app_id: &app.id,
            operation_key: &operation_key,
            digest: &digest,
            operation_id: &operation_id,
            body: &body_value,
            now,
            now_iso: &now_iso,
        },
    )
    .await;
    Json(body_value).into_response()
}

/// Runner-originated project sends (platform-token authed): the verification
/// reserve already settled quotas, cooldowns, caps and its own log rows, so
/// this engine skips admission and quota re-checks and writes no attempt
/// rows — but it keeps the shared pieces: MIME/recipient validation,
/// idempotency replay, the operator relay submit and the Void outcome
/// shapes. The sender must be the platform's own sender: runner
/// pre-authorization covers platform mail only, never a project sender.
async fn handle_platform_send(state: &AppState, app: &App, body: &Map<String, Value>) -> Response {
    let from = as_str_option(body.get("from")).filter(|v| !v.trim().is_empty());
    let mime_base64 = as_str_option(body.get("mimeBase64")).filter(|v| !v.is_empty());
    let Some(recipients_raw) = body.get("recipients").and_then(Value::as_array) else {
        return body_error("UPSTREAM_ERROR", "invalid body", StatusCode::BAD_REQUEST);
    };
    let caller_key = as_str_option(body.get("idempotencyKey"));
    if let Some(key) = caller_key {
        if key.is_empty() || key.len() > 128 || !key.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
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
        .unwrap_or_else(models::new_id);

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
    let platform_sender = email::platform_from(&state.config).to_ascii_lowercase();
    if from.trim().to_ascii_lowercase() != platform_sender {
        return body_error(
            "INVALID_FROM",
            "runner-originated sends must use the platform sender",
            StatusCode::FORBIDDEN,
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

    let digest = payload_digest(&platform_sender, &recipients, &raw);
    let operation_id = models::new_id();
    let now = Utc::now();
    let now_iso = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut tx = match crate::authority::begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error = %e, "email platform send transaction failed");
            return body_error(
                "UPSTREAM_ERROR",
                "email admission unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };
    match check_send_idempotency(&mut tx, &app.id, &operation_key, &digest, &now_iso).await {
        Ok(Some(replay)) => return replay,
        Ok(None) => {}
        Err(unavailable) => return *unavailable,
    }
    let pending_expires = iso_after(now, Duration::days(IDEMPOTENCY_TTL_DAYS));
    if let Err(e) = sqlx::query(
        "INSERT INTO email_idempotency \
         (project_id, idem_key, digest, status, body_json, operation_id, created_at, expires_at) \
         VALUES (?, ?, ?, 202, '', ?, ?, ?)",
    )
    .bind(&app.id)
    .bind(&operation_key)
    .bind(&digest)
    .bind(&operation_id)
    .bind(&now_iso)
    .bind(&pending_expires)
    .execute(&mut *tx)
    .await
    {
        tracing::error!(error = %e, "email platform idempotency reserve failed");
        return body_error(
            "UPSTREAM_ERROR",
            "email admission unavailable",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }
    if let Err(e) = tx.commit().await {
        tracing::error!(error = %e, "email platform reservation commit failed");
        return body_error(
            "UPSTREAM_ERROR",
            "email admission unavailable",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }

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
    let admitted: Vec<String> = recipients
        .iter()
        .map(|recipient| recipient.address.clone())
        .collect();
    let outcomes: Vec<email::RecipientOutcome> = match tokio::time::timeout(
        email::SMTP_TOTAL_DEADLINE,
        email::smtp_submit(&params, &platform_sender, &admitted, &raw),
    )
    .await
    {
        Ok(outcomes) => outcomes,
        Err(_) => admitted
            .iter()
            .map(|recipient| email::RecipientOutcome {
                recipient: recipient.clone(),
                ok: false,
                message_id: None,
                state: Some("outcome_unknown".to_string()),
                code: Some("OUTCOME_UNKNOWN".to_string()),
                message: Some("email delivery deadline exceeded; outcome unknown".to_string()),
            })
            .collect(),
    };
    let by_recipient: HashMap<String, &email::RecipientOutcome> = outcomes
        .iter()
        .map(|outcome| (outcome.recipient.clone(), outcome))
        .collect();
    let deliveries: Vec<(&Mailbox, Delivery)> = recipients
        .iter()
        .map(|recipient| {
            let delivery = match by_recipient.get(&recipient.address) {
                Some(outcome) if outcome.ok => Delivery::Accepted {
                    message_id: outcome.message_id.clone().unwrap_or_default(),
                },
                Some(outcome) => {
                    let code = project_outcome_code(outcome);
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
            };
            (recipient, delivery)
        })
        .collect();

    let body_value = send_outcome_body(&operation_id, &deliveries);
    store_send_outcome(
        state,
        &SendOutcome {
            app_id: &app.id,
            operation_key: &operation_key,
            digest: &digest,
            operation_id: &operation_id,
            body: &body_value,
            now,
            now_iso: &now_iso,
        },
    )
    .await;
    Json(body_value).into_response()
}

// ---------------------------------------------------------------------------
// Operator routes (`/operator/v1/email/*`)
// ---------------------------------------------------------------------------

fn operator_store_unavailable() -> Response {
    err_json(
        StatusCode::SERVICE_UNAVAILABLE,
        "temporarily_unavailable",
        "email store unavailable",
    )
}

fn operator_project_not_found() -> Response {
    err_json(
        StatusCode::NOT_FOUND,
        "not_found",
        "Email project not found.",
    )
}

async fn operator_audit(
    state: &AppState,
    auth: &OperatorAuth,
    action: &str,
    project_id: Option<&str>,
    target_id: Option<&str>,
) {
    super::operator_core::authority_audit(
        &state.pool,
        auth,
        action,
        project_id,
        target_id,
        None,
        "ok",
    )
    .await;
}

async fn resolve_project_ref(
    state: &AppState,
    reference: &str,
) -> sqlx::Result<Option<(String, String)>> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    sqlx::query_as("SELECT id, slug FROM app WHERE id = ? OR slug = ? LIMIT 1")
        .bind(trimmed)
        .bind(trimmed)
        .fetch_optional(&state.pool)
        .await
}

fn paged_body(page: super::operator_core::Page, total: i64, key: &str, value: Value) -> Value {
    let mut body = page_fields(page, total)
        .as_object()
        .cloned()
        .unwrap_or_default();
    body.insert("allOk".to_string(), Value::Bool(true));
    body.insert(key.to_string(), value);
    Value::Object(body)
}

#[allow(clippy::result_large_err)]
fn policy_from_body(body: &Map<String, Value>) -> Result<EmailRecipientsPolicy, Response> {
    let raw = body
        .get("mode")
        .and_then(Value::as_str)
        .map(|mode| mode.trim().to_ascii_lowercase());
    match raw.as_deref() {
        Some("verified") => Ok(EmailRecipientsPolicy::Verified),
        Some("any") => Ok(EmailRecipientsPolicy::Any),
        Some("domains") => Err(invalid_argument(
            "recipient policy `domains` is not supported on Noite; use verified or any.",
        )),
        _ => Err(invalid_argument("mode must be verified or any.")),
    }
}

pub(super) async fn operator_policy_get(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let policy = effective_recipients_policy(&state).await;
    ok_json(json!({ "mode": policy.as_str(), "domains": [] }))
}

pub(super) async fn operator_policy_set(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let policy = match policy_from_body(&body.0) {
        Ok(policy) => policy,
        Err(res) => return res,
    };
    let target = json!({ "mode": policy.as_str(), "domains": [] });
    if dry_run(&body.0) {
        return ok_json(preview("email.policy.set", target, json!({})));
    }
    if let Err(error) = db::set_setting(&state.pool, POLICY_SETTING_KEY, policy.as_str()).await {
        tracing::error!(error = %error, "operator email policy write failed");
        return operator_store_unavailable();
    }
    operator_audit(&state, &auth, "operator.email.policy.set", None, None).await;
    ok_json(json!({
        "action": "email.policy.set",
        "target": target,
        "mode": policy.as_str(),
        "domains": [],
    }))
}

pub(super) async fn operator_settings_get(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let management = effective_domains_management(&state).await;
    ok_json(json!({ "domains": { "management": management } }))
}

pub(super) async fn operator_settings_set(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let management = body
        .0
        .get("domains")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase());
    let Some(management) = management.filter(|value| value == "self-serve" || value == "admin")
    else {
        return invalid_argument("domains must be `self-serve` or `admin`.");
    };
    let target = json!({ "domains": { "management": management } });
    if dry_run(&body.0) {
        return ok_json(preview("email.settings.set", target, json!({})));
    }
    if let Err(error) =
        db::set_setting(&state.pool, DOMAINS_MANAGEMENT_SETTING_KEY, &management).await
    {
        tracing::error!(error = %error, "operator email settings write failed");
        return operator_store_unavailable();
    }
    operator_audit(&state, &auth, "operator.email.settings.set", None, None).await;
    ok_json(json!({
        "action": "email.settings.set",
        "target": target,
        "domains": { "management": management },
    }))
}

#[allow(clippy::result_large_err)]
fn optional_limit(body: &Map<String, Value>, key: &str) -> Result<Option<i64>, Response> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .filter(|value| *value <= u64::from(u32::MAX))
            .map(|value| Some(value as i64))
            .ok_or_else(|| invalid_argument(format!("{key} must be a non-negative whole number."))),
        Some(Value::String(raw)) => raw
            .trim()
            .parse::<u32>()
            .map(|value| Some(i64::from(value)))
            .map_err(|_| invalid_argument(format!("{key} must be a non-negative whole number."))),
        Some(_) => Err(invalid_argument(format!(
            "{key} must be a non-negative whole number."
        ))),
    }
}

pub(super) async fn operator_limit_set(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(project): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let project = match resolve_project_ref(&state, &project).await {
        Ok(Some(project)) => project,
        Ok(None) => return operator_project_not_found(),
        Err(error) => {
            tracing::error!(error = %error, "operator email limit project read failed");
            return operator_store_unavailable();
        }
    };
    let monthly = match optional_limit(&body.0, "monthly") {
        Ok(value) => value,
        Err(res) => return res,
    };
    let burst = match optional_limit(&body.0, "burst") {
        Ok(value) => value,
        Err(res) => return res,
    };
    if monthly.is_none() && burst.is_none() {
        return invalid_argument("provide monthly and/or burst.");
    }
    let target = json!({
        "project": project.0,
        "monthly": monthly,
        "burst": burst,
    });
    if dry_run(&body.0) {
        return ok_json(preview("email.limit.set", target, json!({})));
    }
    let existing: Result<Option<(Option<i64>, Option<i64>)>, _> =
        sqlx::query_as("SELECT monthly, burst FROM email_limit WHERE project_id = ?")
            .bind(&project.0)
            .fetch_optional(&state.pool)
            .await;
    let existing = match existing {
        Ok(row) => row.unwrap_or((None, None)),
        Err(error) => {
            tracing::error!(error = %error, "operator email limit read failed");
            return operator_store_unavailable();
        }
    };
    let new_monthly = monthly.or(existing.0);
    let new_burst = burst.or(existing.1);
    if let Err(error) = sqlx::query(
        "INSERT INTO email_limit (project_id, monthly, burst, updated_at) VALUES (?, ?, ?, ?) \
         ON CONFLICT(project_id) DO UPDATE SET \
           monthly = excluded.monthly, burst = excluded.burst, updated_at = excluded.updated_at",
    )
    .bind(&project.0)
    .bind(new_monthly)
    .bind(new_burst)
    .bind(now_iso())
    .execute(&state.pool)
    .await
    {
        tracing::error!(error = %error, "operator email limit write failed");
        return operator_store_unavailable();
    }
    operator_audit(
        &state,
        &auth,
        "operator.email.limit.set",
        Some(&project.0),
        Some(&project.0),
    )
    .await;
    let (effective_monthly, effective_burst) = match effective_limits(&state, &project.0).await {
        Ok(limits) => limits,
        Err(error) => {
            tracing::error!(error = %error, "operator email limit reread failed");
            return operator_store_unavailable();
        }
    };
    ok_json(json!({
        "action": "email.limit.set",
        "target": target,
        "project": project.0,
        "monthly": effective_monthly,
        "burst": effective_burst,
    }))
}

pub(super) async fn operator_logs(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Path(project): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let project = match resolve_project_ref(&state, &project).await {
        Ok(Some(project)) => project,
        Ok(None) => return operator_project_not_found(),
        Err(error) => {
            tracing::error!(error = %error, "operator email logs project read failed");
            return operator_store_unavailable();
        }
    };
    let page = match pagination(&query) {
        Ok(page) => page,
        Err(res) => return res,
    };
    let cutoff = (Utc::now() - Duration::days(LOG_RETENTION_DAYS))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let total: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_log WHERE project_id = ? AND timestamp >= ?",
    )
    .bind(&project.0)
    .bind(&cutoff)
    .fetch_one(&state.pool)
    .await
    {
        Ok(total) => total,
        Err(error) => {
            tracing::error!(error = %error, "operator email log count failed");
            return operator_store_unavailable();
        }
    };
    let rows: Vec<EmailLogRow> = match sqlx::query_as(
        "SELECT timestamp, direction, operation_id, status, recipient, \
                error_code, provider_reference \
         FROM email_log WHERE project_id = ? AND timestamp >= ? \
         ORDER BY timestamp DESC, id DESC LIMIT ? OFFSET ?",
    )
    .bind(&project.0)
    .bind(&cutoff)
    .bind(page.limit as i64)
    .bind(page.offset as i64)
    .fetch_all(&state.pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::error!(error = %error, "operator email log read failed");
            return operator_store_unavailable();
        }
    };
    let logs: Vec<Value> = rows
        .into_iter()
        .map(
            |(
                timestamp,
                direction,
                operation_id,
                status,
                recipient,
                error_code,
                provider_reference,
            )| {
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
    ok_json(paged_body(page, total, "logs", Value::Array(logs)))
}

pub(super) async fn operator_attempts(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    if let Some(project) = query.get("project") {
        match resolve_project_ref(&state, project).await {
            Ok(Some(_)) => {}
            Ok(None) => return operator_project_not_found(),
            Err(error) => {
                tracing::error!(error = %error, "operator email attempts project read failed");
                return operator_store_unavailable();
            }
        }
    }
    let page = match pagination(&query) {
        Ok(page) => page,
        Err(res) => return res,
    };
    ok_json(paged_body(page, 0, "attempts", json!([])))
}

pub(super) async fn operator_attempt_resolve(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Path(_id): Path<String>,
    Extension(_body): Extension<OperatorBody>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    err_json(
        StatusCode::NOT_FOUND,
        "not_found",
        "Email attempt not found.",
    )
}

pub(super) async fn operator_shared_recipients(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    if let Some(project) = query.get("project") {
        match resolve_project_ref(&state, project).await {
            Ok(Some(_)) => {}
            Ok(None) => return operator_project_not_found(),
            Err(error) => {
                tracing::error!(error = %error, "operator shared recipients project read failed");
                return operator_store_unavailable();
            }
        }
    }
    let page = match pagination(&query) {
        Ok(page) => page,
        Err(res) => return res,
    };
    ok_json(paged_body(page, 0, "recipients", json!([])))
}

pub(super) async fn operator_shared_recipient_resolve(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Path(_id): Path<String>,
    Extension(_body): Extension<OperatorBody>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    err_json(
        StatusCode::NOT_FOUND,
        "not_found",
        "Shared inbound recipient not found; Noite does not receive inbound email.",
    )
}

pub(super) async fn operator_operation_resolve(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Extension(_body): Extension<OperatorBody>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let row: Result<Option<(String, String)>, _> = sqlx::query_as(
        "SELECT project_id, status FROM email_operation WHERE operation_id = ? LIMIT 1",
    )
    .bind(&id)
    .fetch_optional(&state.pool)
    .await;
    match row {
        Ok(None) => err_json(
            StatusCode::NOT_FOUND,
            "not_found",
            "Email operation not found.",
        ),
        Ok(Some(_)) => err_json(
            StatusCode::CONFLICT,
            "conflict",
            "Email operation is not awaiting operator resolution.",
        ),
        Err(error) => {
            tracing::error!(error = %error, "operator email operation read failed");
            operator_store_unavailable()
        }
    }
}

async fn operator_domains_rows(
    state: &AppState,
    project_id: Option<&str>,
) -> sqlx::Result<Vec<Value>> {
    type RawRow = (
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        String,
    );
    let rows: Vec<RawRow> = if let Some(project_id) = project_id {
        sqlx::query_as(
            "SELECT domain, project_id, status, verify_token, ingress_secret, verified_at, updated_at \
             FROM email_domain WHERE project_id = ? ORDER BY domain",
        )
        .bind(project_id)
        .fetch_all(&state.pool)
        .await?
    } else {
        sqlx::query_as(
            "SELECT domain, project_id, status, verify_token, ingress_secret, verified_at, updated_at \
             FROM email_domain ORDER BY domain",
        )
        .fetch_all(&state.pool)
        .await?
    };
    Ok(rows
        .into_iter()
        .map(
            |(
                domain,
                project_id,
                status,
                verify_token,
                ingress_secret,
                verified_at,
                updated_at,
            )| {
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
        .collect())
}

pub(super) async fn operator_domains_list(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let project_id = if let Some(project) = query.get("project") {
        match resolve_project_ref(&state, project).await {
            Ok(Some((id, _))) => Some(id),
            Ok(None) => return operator_project_not_found(),
            Err(error) => {
                tracing::error!(error = %error, "operator email domains project read failed");
                return operator_store_unavailable();
            }
        }
    } else {
        None
    };
    match operator_domains_rows(&state, project_id.as_deref()).await {
        Ok(domains) => ok_json(json!({ "domains": domains })),
        Err(error) => {
            tracing::error!(error = %error, "operator email domains read failed");
            operator_store_unavailable()
        }
    }
}

pub(super) async fn operator_domain_get(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Path(domain): Path<String>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let domain = normalize_domain(&domain);
    match load_domain(&state, &domain).await {
        Ok(Some(row)) => ok_json(row.row_json(None, None)),
        Ok(None) => err_json(
            StatusCode::NOT_FOUND,
            "not_found",
            "Email domain not found.",
        ),
        Err(error) => {
            tracing::error!(error = %error, "operator email domain read failed");
            operator_store_unavailable()
        }
    }
}

pub(super) async fn operator_domain_add(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let Some(domain) = query_string(body.0.get("domain")).map(normalize_domain) else {
        return invalid_argument("domain is required.");
    };
    if !valid_domain(&domain) {
        return invalid_argument(format!("invalid email domain `{domain}`"));
    }
    if domain
        == state
            .config
            .void_proxy
            .email_domain
            .trim()
            .to_ascii_lowercase()
    {
        return invalid_argument("the shared mail domain cannot be registered as a custom domain.");
    }
    let Some(project_ref) = body.0.get("project").and_then(Value::as_str) else {
        return invalid_argument("project is required.");
    };
    let project = match resolve_project_ref(&state, project_ref).await {
        Ok(Some(project)) => project,
        Ok(None) => return operator_project_not_found(),
        Err(error) => {
            tracing::error!(error = %error, "operator email domain project read failed");
            return operator_store_unavailable();
        }
    };
    let existing = match load_domain(&state, &domain).await {
        Ok(existing) => existing,
        Err(error) => {
            tracing::error!(error = %error, "operator email domain read failed");
            return operator_store_unavailable();
        }
    };
    if let Some(existing) = existing {
        if existing.project_id != project.0 {
            return err_json(
                StatusCode::CONFLICT,
                "conflict",
                "that email domain is registered to another project.",
            );
        }
        return ok_json(existing.row_json(None, None));
    }
    let target = json!({ "domain": domain, "project": project.0 });
    if dry_run(&body.0) {
        return ok_json(preview("email.domain.add", target, json!({})));
    }
    let operation_id = attempt_id_from_body(&Value::Object(body.0.clone()));
    let now = now_iso();
    let verify_token = new_token();
    let ingress_secret = new_token();
    if let Err(error) = sqlx::query(
        "INSERT INTO email_domain \
         (domain, project_id, status, verify_token, ingress_secret, created_at, updated_at) \
         VALUES (?, ?, 'pending', ?, ?, ?, ?)",
    )
    .bind(&domain)
    .bind(&project.0)
    .bind(&verify_token)
    .bind(&ingress_secret)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await
    {
        tracing::error!(error = %error, "operator email domain insert failed");
        return operator_store_unavailable();
    }
    let row = DomainRow {
        domain,
        project_id: project.0.clone(),
        status: "pending".into(),
        verify_token,
        ingress_secret,
        verified_at: None,
        updated_at: now,
    };
    let readiness = row.readiness();
    if let Err(error) = save_operation(
        &state,
        &project.0,
        &operation_id,
        "domain-add",
        "completed",
        &readiness,
        None,
    )
    .await
    {
        tracing::error!(error = %error, "operator email domain operation write failed");
        return operator_store_unavailable();
    }
    operator_audit(
        &state,
        &auth,
        "operator.email.domain.add",
        Some(&project.0),
        Some(&row.domain),
    )
    .await;
    ok_json(row.row_json(Some(&operation_id), Some("completed")))
}

#[allow(clippy::result_large_err)]
async fn operator_load_domain(state: &AppState, domain: &str) -> Result<DomainRow, Response> {
    match load_domain(state, &normalize_domain(domain)).await {
        Ok(Some(row)) => Ok(row),
        Ok(None) => Err(err_json(
            StatusCode::NOT_FOUND,
            "not_found",
            "Email domain not found.",
        )),
        Err(error) => {
            tracing::error!(error = %error, "operator email domain read failed");
            Err(operator_store_unavailable())
        }
    }
}

pub(super) async fn operator_domain_sync(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(domain): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let mut row = match operator_load_domain(&state, &domain).await {
        Ok(row) => row,
        Err(res) => return res,
    };
    let target = json!({ "domain": row.domain.clone() });
    if dry_run(&body.0) {
        return ok_json(preview("email.domain.sync", target, json!({})));
    }
    let verified = check_domain_dns(&state, &mut row).await;
    let operation_id = models::new_id();
    let readiness = row.readiness();
    if let Err(error) = save_operation(
        &state,
        &row.project_id,
        &operation_id,
        "domain-sync",
        "completed",
        &readiness,
        None,
    )
    .await
    {
        tracing::error!(error = %error, "operator email domain sync operation failed");
        return operator_store_unavailable();
    }
    operator_audit(
        &state,
        &auth,
        "operator.email.domain.sync",
        Some(&row.project_id),
        Some(&row.domain),
    )
    .await;
    let mut result = row.row_json(Some(&operation_id), Some("completed"));
    if !verified {
        let challenge = domain_challenge_name(&row.domain);
        let expected = domain_challenge_value(&row.verify_token);
        if let Some(outbound) = result
            .get_mut("readiness")
            .and_then(|r| r.get_mut("outbound"))
            .and_then(Value::as_object_mut)
        {
            outbound.insert(
                "reason".into(),
                Value::String(format!(
                    "no TXT record at {challenge} with value {expected} found yet; publish it and run sync again"
                )),
            );
        }
    }
    ok_json(result)
}

pub(super) async fn operator_domain_rotate_secret(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(domain): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let mut row = match operator_load_domain(&state, &domain).await {
        Ok(row) => row,
        Err(res) => return res,
    };
    let target = json!({ "domain": row.domain.clone() });
    if dry_run(&body.0) {
        return ok_json(preview("email.domain.rotate-secret", target, json!({})));
    }
    let operation_id = attempt_id_from_body(&Value::Object(body.0.clone()));
    let secret = new_token();
    let now = now_iso();
    if let Err(error) =
        sqlx::query("UPDATE email_domain SET ingress_secret = ?, updated_at = ? WHERE domain = ?")
            .bind(&secret)
            .bind(&now)
            .bind(&row.domain)
            .execute(&state.pool)
            .await
    {
        tracing::error!(error = %error, "operator email domain rotate failed");
        return operator_store_unavailable();
    }
    row.ingress_secret = secret;
    row.updated_at = now;
    let readiness = row.readiness();
    if let Err(error) = save_operation(
        &state,
        &row.project_id,
        &operation_id,
        "domain-rotate-secret",
        "completed",
        &readiness,
        None,
    )
    .await
    {
        tracing::error!(error = %error, "operator email domain rotate operation failed");
        return operator_store_unavailable();
    }
    operator_audit(
        &state,
        &auth,
        "operator.email.domain.rotate-secret",
        Some(&row.project_id),
        Some(&row.domain),
    )
    .await;
    ok_json(row.row_json(Some(&operation_id), Some("completed")))
}

pub(super) async fn operator_domain_remove(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(domain): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    if let Some(res) = ensure_enabled(&state) {
        return res;
    }
    let row = match operator_load_domain(&state, &domain).await {
        Ok(row) => row,
        Err(res) => return res,
    };
    let target = json!({ "domain": row.domain.clone() });
    if dry_run(&body.0) {
        return ok_json(preview("email.domain.remove", target, json!({})));
    }
    if let Err(error) = sqlx::query("DELETE FROM email_domain WHERE domain = ? AND project_id = ?")
        .bind(&row.domain)
        .bind(&row.project_id)
        .execute(&state.pool)
        .await
    {
        tracing::error!(error = %error, "operator email domain delete failed");
        return operator_store_unavailable();
    }
    let operation_id = models::new_id();
    operator_audit(
        &state,
        &auth,
        "operator.email.domain.remove",
        Some(&row.project_id),
        Some(&row.domain),
    )
    .await;
    ok_json(json!({
        "action": "email.domain.remove",
        "target": target,
        "removed": true,
        "domain": row.domain,
        "operationId": operation_id,
        "operationStatus": "completed",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::Resource;
    use axum::extract::State;
    use axum::Extension;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    struct Sink {
        port: u16,
        data: Arc<Mutex<Vec<String>>>,
        mail_from: Arc<Mutex<Vec<String>>>,
        rcpt: Arc<Mutex<Vec<String>>>,
    }

    async fn sink_conn(
        stream: TcpStream,
        rcpt_reply: &'static str,
        data: Arc<Mutex<Vec<String>>>,
        mail_from: Arc<Mutex<Vec<String>>>,
        rcpt: Arc<Mutex<Vec<String>>>,
    ) {
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        if write.write_all(b"220 sink ESMTP\r\n").await.is_err() {
            return;
        }
        let mut line = String::new();
        let mut in_data = false;
        let mut message = String::new();
        loop {
            line.clear();
            let Ok(read) = reader.read_line(&mut line).await else {
                break;
            };
            if read == 0 {
                break;
            }
            if in_data {
                if line == ".\r\n" || line == ".\n" {
                    in_data = false;
                    data.lock().expect("sink data").push(message.clone());
                    message.clear();
                    let _ = write.write_all(b"250 2.0.0 queued\r\n").await;
                } else {
                    message.push_str(&line);
                }
            } else {
                let upper = line.trim_end().to_ascii_uppercase();
                if upper.starts_with("EHLO") {
                    let _ = write.write_all(b"250-sink\r\n250 OK\r\n").await;
                } else if upper.starts_with("MAIL FROM") {
                    mail_from
                        .lock()
                        .expect("sink from")
                        .push(line.trim().to_string());
                    let _ = write.write_all(b"250 2.1.0 ok\r\n").await;
                } else if upper.starts_with("RCPT TO") {
                    rcpt.lock()
                        .expect("sink rcpt")
                        .push(line.trim().to_string());
                    let _ = write
                        .write_all(format!("{rcpt_reply}\r\n").as_bytes())
                        .await;
                } else if upper == "DATA" {
                    in_data = true;
                    let _ = write.write_all(b"354 end with .\r\n").await;
                } else if upper == "QUIT" {
                    let _ = write.write_all(b"221 bye\r\n").await;
                    let _ = write.flush().await;
                    break;
                } else {
                    let _ = write.write_all(b"250 ok\r\n").await;
                }
            }
            if write.flush().await.is_err() {
                break;
            }
        }
    }

    /// Serializes the verification-mail tests: the platform base override
    /// is process-global, so the fakes below must never overlap.
    static PLATFORM_PROXY_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Fake platform proxy for verification-mail tests: serves `/email/send`
    /// by calling the real [`super::proxy_send_handler`] in-process, so a
    /// runner-originated send exercises the full platform loop (runner →
    /// proxy → engine → stub SMTP) without a Cello node. Dropping the
    /// guard aborts the server and clears the base override. Hold
    /// [`PLATFORM_PROXY_TEST_LOCK`] for the whole test.
    struct PlatformProxyGuard {
        _server: tokio::task::JoinHandle<()>,
    }

    impl Drop for PlatformProxyGuard {
        fn drop(&mut self) {
            self._server.abort();
            super::set_test_platform_proxy_url(None);
        }
    }

    async fn start_platform_proxy(state: &AppState) -> PlatformProxyGuard {
        crate::credentials::cache_operator_token_for_test("platform-proxy", "test-platform-token");
        let handler_state = state.clone();
        let app = axum::Router::new().route(
            "/email/send",
            axum::routing::post(
                move |headers: axum::http::HeaderMap, body: axum::body::Bytes| async move {
                    super::proxy_send_handler(State(handler_state.clone()), headers, body).await
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake platform proxy");
        let addr = listener.local_addr().expect("fake proxy addr");
        let base = format!("http://{addr}");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        // The bind is done but the accept loop may not be: wait for the
        // port to answer before the test's first send.
        for _ in 0..1000 {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                break;
            }
            tokio::task::yield_now().await;
        }
        super::set_test_platform_proxy_url(Some(base));
        PlatformProxyGuard { _server: server }
    }

    async fn start_sink(rcpt_reply: &'static str) -> Sink {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind sink");
        let port = listener.local_addr().expect("sink addr").port();
        let data = Arc::new(Mutex::new(Vec::new()));
        let mail_from = Arc::new(Mutex::new(Vec::new()));
        let rcpt = Arc::new(Mutex::new(Vec::new()));
        let (d, f, r) = (data.clone(), mail_from.clone(), rcpt.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (d, f, r) = (d.clone(), f.clone(), r.clone());
                tokio::spawn(sink_conn(stream, rcpt_reply, d, f, r));
            }
        });
        Sink {
            port,
            data,
            mail_from,
            rcpt,
        }
    }

    async fn test_state(
        port: Option<u16>,
        policy: EmailRecipientsPolicy,
    ) -> (AppState, Arc<crate::dns::FakeResolver>) {
        test_state_with_domains(port, policy, "mail.example.test", Vec::new()).await
    }

    async fn test_state_with_domains(
        port: Option<u16>,
        policy: EmailRecipientsPolicy,
        email_domain: &str,
        instance_domains: Vec<String>,
    ) -> (AppState, Arc<crate::dns::FakeResolver>) {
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
        cfg.work_dir = std::env::temp_dir()
            .join(format!("void-email-test-{}", models::new_id()))
            .to_string_lossy()
            .into_owned();
        cfg.void_proxy = crate::config::VoidProxyConfig {
            email_domain: email_domain.into(),
            smtp_host: port.map(|_| "127.0.0.1".to_string()).unwrap_or_default(),
            smtp_port: port,
            smtp_security: crate::config::SmtpSecurity::None,
            email_recipients: policy,
            email_monthly_limit: 200,
            email_minute_limit: 10,
            instance_email_from_domains: instance_domains,
            ..crate::config::VoidProxyConfig::default()
        };
        let dns = Arc::new(crate::dns::FakeResolver::default());
        let (tip_tx, _tip_rx) = crate::git::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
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
            dns: dns.clone(),
            bucket_ok: Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: Utc::now(),
            source_maps: Default::default(),
        };
        (state, dns)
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

    fn access_for(project: &str) -> Access {
        Access {
            grant_id: "grant-test".into(),
            principal_id: "owner".into(),
            scopes: vec![Scope::ProjectRead, Scope::ProjectDeploy],
            resource: Resource::Project {
                project_id: project.into(),
            },
            expires_at: None,
        }
    }

    async fn body_json(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn send_body(from: &str, to: &str, key: Option<&str>, subject: &str) -> Map<String, Value> {
        use base64::Engine as _;
        let raw = email::build_text_mime(from, to, subject, "Welcome body").expect("mime");
        let encoded = base64::engine::general_purpose::STANDARD.encode(raw);
        let mut map = Map::new();
        map.insert("from".into(), json!(from));
        map.insert("recipients".into(), json!([to]));
        map.insert("mimeBase64".into(), json!(encoded));
        map.insert("requestId".into(), json!(format!("req-{from}-{subject}")));
        if let Some(key) = key {
            map.insert("idempotencyKey".into(), json!(key));
        }
        map
    }

    fn send_body_from_raw(
        from: &str,
        to: &str,
        key: Option<&str>,
        raw: &[u8],
    ) -> Map<String, Value> {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(raw);
        let mut map = Map::new();
        map.insert("from".into(), json!(from));
        map.insert("recipients".into(), json!([to]));
        map.insert("mimeBase64".into(), json!(encoded));
        map.insert("requestId".into(), json!(format!("req-{from}-{to}")));
        if let Some(key) = key {
            map.insert("idempotencyKey".into(), json!(key));
        }
        map
    }

    fn extract_token(message: &str) -> String {
        let marker = "/email/verify#";
        let start = message.find(marker).expect("verify link") + marker.len();
        message[start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect()
    }

    #[tokio::test]
    async fn verified_policy_rejects_unverified_and_any_policy_sends_real_mime() {
        let sink = start_sink("250 2.1.5 ok").await;
        let (state, _) = test_state(Some(sink.port), EmailRecipientsPolicy::Verified).await;
        insert_app(&state, "app_1", "app-one").await;
        let app = db::get_app(&state.pool, "app_1").await.unwrap().unwrap();
        let from = "app-one+noreply@mail.example.test";
        let (status, body) = body_json(
            handle_send(
                &state,
                &app,
                &send_body(from, "stranger@example.org", None, "Hello"),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], false);
        assert!(body.get("operationId").and_then(Value::as_str).is_some());
        assert_eq!(
            body["deliveries"][0]["error"]["code"],
            "UNVERIFIED_DESTINATION"
        );
        assert!(
            sink.data.lock().unwrap().is_empty(),
            "unverified destination must not reach SMTP"
        );
        let (logs_status, logs) = body_json(
            logs_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path("app_1".into()),
                Query(LogsQuery { limit: None }),
            )
            .await,
        )
        .await;
        assert_eq!(logs_status, StatusCode::OK);
        assert_eq!(logs["logs"][0]["status"], "rejected");
        assert_eq!(logs["logs"][0]["errorCode"], "UNVERIFIED_DESTINATION");

        let (any_state, _) = test_state(Some(sink.port), EmailRecipientsPolicy::Any).await;
        insert_app(&any_state, "app_2", "app-two").await;
        let app2 = db::get_app(&any_state.pool, "app_2")
            .await
            .unwrap()
            .unwrap();
        let (status, body) = body_json(
            handle_send(
                &any_state,
                &app2,
                &send_body(
                    "app-two@mail.example.test",
                    "stranger@example.org",
                    Some("idem-any"),
                    "Hello",
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(sink.data.lock().unwrap().len(), 1);
        assert!(sink.data.lock().unwrap()[0].contains("Subject: Hello"));
        assert!(!sink.mail_from.lock().unwrap().is_empty());
        assert_eq!(
            sink.rcpt.lock().unwrap()[0],
            "RCPT TO:<stranger@example.org>"
        );
    }

    /// A permanent 5xx on RCPT stays `UPSTREAM_ERROR` on the project path:
    /// the shared submitter's `RECIPIENT_REJECTED` code is the instance
    /// route's vocabulary only, and project bodies and `email_log` rows
    /// keep the code project clients already match on.
    #[tokio::test]
    async fn project_send_keeps_upstream_error_on_permanent_rcpt_refusal() {
        let sink = start_sink("550 5.1.1 user unknown").await;
        let (state, _) = test_state(Some(sink.port), EmailRecipientsPolicy::Any).await;
        insert_app(&state, "app_1", "app-one").await;
        let app = db::get_app(&state.pool, "app_1").await.unwrap().unwrap();
        let (status, body) = body_json(
            handle_send(
                &state,
                &app,
                &send_body(
                    "app-one@mail.example.test",
                    "gone@example.org",
                    Some("idem-550"),
                    "Hello",
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], false, "{body}");
        assert_eq!(
            body["deliveries"][0]["error"]["code"], "UPSTREAM_ERROR",
            "{body}"
        );
        let rows: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT status, error_code FROM email_log WHERE project_id = 'app_1'")
                .fetch_all(&state.pool)
                .await
                .expect("log rows");
        assert_eq!(
            rows,
            vec![("failed".to_string(), Some("UPSTREAM_ERROR".to_string()))]
        );
    }

    /// Instance-only mode (relay plus instance allowlist, no shared
    /// domain): the project send route answers not-configured exactly as
    /// it does with no SMTP, so tenant apps cannot send from the relay.
    #[tokio::test]
    async fn project_send_answers_not_configured_without_shared_domain() {
        let sink = start_sink("250 2.1.5 ok").await;
        let (state, _) = test_state_with_domains(
            Some(sink.port),
            EmailRecipientsPolicy::Any,
            "",
            vec!["mail.example.test".to_string()],
        )
        .await;
        insert_app(&state, "app_1", "app-one").await;
        db::set_env(&state.pool, "app_1", "__VOID_PROXY_TOKEN", "fleet-token")
            .await
            .expect("fleet token");
        let mut body = send_body(
            "app-one@mail.example.test",
            "user@example.org",
            None,
            "Hello",
        );
        body.insert("projectId".into(), json!("app_1"));
        body.insert("aiToken".into(), json!("fleet-token"));
        let (status, refused) = body_json(
            proxy_send_handler(
                State(state.clone()),
                HeaderMap::new(),
                Bytes::from(Value::Object(body).to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{refused}");
        assert_eq!(refused["error"], "email not configured", "{refused}");
        assert!(
            sink.data.lock().unwrap().is_empty(),
            "project mail must not reach the relay in instance-only mode"
        );
    }

    #[tokio::test]
    async fn allow_verifies_then_sends_and_creator_fallback_registers_on_first_allow() {
        let _lock = PLATFORM_PROXY_TEST_LOCK.lock().await;
        let sink = start_sink("250 2.1.5 ok").await;
        let (state, _) = test_state(Some(sink.port), EmailRecipientsPolicy::Verified).await;
        let _proxy = start_platform_proxy(&state).await;
        insert_app(&state, "app_1", "app-one").await;
        sqlx::query("INSERT INTO principal (id, kind, display, created_at) VALUES ('owner', 'operator', 'Operator Name', ?)")
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .unwrap();
        let (status, added) = body_json(
            destinations_add_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path("app_1".into()),
                Json(json!({ "address": "User@Example.ORG" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{added}");
        assert_eq!(added["status"], "pending");
        assert_eq!(added["verificationSent"], true);
        let message = sink.data.lock().unwrap()[0].clone();
        let token = extract_token(&message);
        let (verify_status, _) = body_json(
            verify_email_post_handler(State(state.clone()), Json(json!({ "token": token }))).await,
        )
        .await;
        assert_eq!(verify_status, StatusCode::OK);
        let (_, listed) = body_json(
            destinations_list_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path("app_1".into()),
            )
            .await,
        )
        .await;
        assert_eq!(listed[0]["address"], "user@example.org");
        assert_eq!(listed[0]["status"], "verified");
        let source: String =
            sqlx::query_scalar("SELECT source FROM email_destination WHERE project_id = 'app_1'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(
            source, "creator",
            "first allow is the creator fallback when display has no email"
        );
        let app = db::get_app(&state.pool, "app_1").await.unwrap().unwrap();
        let (status, sent) = body_json(
            handle_send(
                &state,
                &app,
                &send_body(
                    "app-one@mail.example.test",
                    "user@example.org",
                    None,
                    "Welcome",
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sent["ok"], true, "{sent}");
        assert_eq!(sink.data.lock().unwrap().len(), 2);
        assert!(sink.data.lock().unwrap()[1].contains("Subject: Welcome"));
    }

    #[tokio::test]
    async fn creator_display_email_registers_at_project_creation() {
        let _lock = PLATFORM_PROXY_TEST_LOCK.lock().await;
        let sink = start_sink("250 2.1.5 ok").await;
        let (state, _) = test_state(Some(sink.port), EmailRecipientsPolicy::Verified).await;
        let _proxy = start_platform_proxy(&state).await;
        insert_app(&state, "app_1", "app-one").await;
        sqlx::query("INSERT INTO principal (id, kind, display, created_at) VALUES ('owner', 'operator', 'Owner@Example.ORG', ?)")
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .unwrap();
        let app = db::get_app(&state.pool, "app_1").await.unwrap().unwrap();
        ensure_creator_destination(&state, &app, "owner").await;
        let (address, status, source): (String, String, String) = sqlx::query_as(
            "SELECT address, status, source FROM email_destination WHERE project_id = 'app_1'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(address, "owner@example.org");
        assert_eq!(status, "pending");
        assert_eq!(source, "creator");
        assert_eq!(sink.data.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn monthly_and_minute_quotas_count_attempts_and_fail_with_quota_exceeded() {
        let sink = start_sink("250 2.1.5 ok").await;
        let (state, _) = test_state(Some(sink.port), EmailRecipientsPolicy::Any).await;
        insert_app(&state, "app_1", "app-one").await;
        let app = db::get_app(&state.pool, "app_1").await.unwrap().unwrap();
        let cfg = crate::config::config_for_tests();
        let mut monthly_cfg = (*state.config).clone();
        monthly_cfg.void_proxy.email_monthly_limit = 1;
        monthly_cfg.void_proxy.email_minute_limit = 10;
        let monthly_state = AppState {
            config: Arc::new(monthly_cfg),
            ..state.clone()
        };
        let body = send_body(
            "app-one@mail.example.test",
            "a@example.org",
            Some("quota-1"),
            "One",
        );
        let (status, first) = body_json(handle_send(&monthly_state, &app, &body).await).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["ok"], true);
        let (status, second) = body_json(
            handle_send(
                &monthly_state,
                &app,
                &send_body(
                    "app-one@mail.example.test",
                    "a@example.org",
                    Some("quota-2"),
                    "Two",
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(second["error"]["code"], "QUOTA_EXCEEDED");
        assert!(second.get("operationId").is_some());
        let _ = cfg;

        let mut minute_cfg = (*state.config).clone();
        minute_cfg.void_proxy.email_monthly_limit = 100;
        minute_cfg.void_proxy.email_minute_limit = 1;
        let minute_state = AppState {
            config: Arc::new(minute_cfg),
            ..state.clone()
        };
        let (_, usage) = body_json(
            usage_handler(
                State(minute_state.clone()),
                Extension(access_for("app_1")),
                Path("app_1".into()),
            )
            .await,
        )
        .await;
        assert_eq!(usage["attempts"], 1);
        assert_eq!(usage["limit"], 100);
        let (status, blocked) = body_json(
            handle_send(
                &minute_state,
                &app,
                &send_body(
                    "app-one@mail.example.test",
                    "a@example.org",
                    Some("quota-3"),
                    "Three",
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(blocked["error"]["code"], "QUOTA_EXCEEDED");
        assert_eq!(sink.data.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn idempotency_key_matches_void_character_set_and_error_code() {
        let sink = start_sink("250 2.1.5 ok").await;
        let (state, _) = test_state(Some(sink.port), EmailRecipientsPolicy::Any).await;
        insert_app(&state, "app_1", "app-one").await;
        let app = db::get_app(&state.pool, "app_1").await.unwrap().unwrap();
        let from = "app-one@mail.example.test";
        // Void accepts printable ASCII including space in the idempotency key.
        let body = send_body(from, "a@example.org", Some("key with space"), "Space");
        let (status, first) = body_json(handle_send(&state, &app, &body).await).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["ok"], true, "{first}");
        let (_, replay) = body_json(handle_send(&state, &app, &body).await).await;
        assert_eq!(replay["operationId"], first["operationId"]);
        assert_eq!(sink.data.lock().unwrap().len(), 1);

        // Outside printable ASCII: refused with Void's INVALID_TO code.
        for key in ["has\nnewline", "has\x7fdel"] {
            let (status, refused) = body_json(
                handle_send(
                    &state,
                    &app,
                    &send_body(from, "a@example.org", Some(key), "Bad"),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
            assert_eq!(refused["error"]["code"], "INVALID_TO", "{refused}");
        }
        assert_eq!(sink.data.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn idempotency_replays_and_conflicts_for_thirty_days() {
        let sink = start_sink("250 2.1.5 ok").await;
        let (state, _) = test_state(Some(sink.port), EmailRecipientsPolicy::Any).await;
        insert_app(&state, "app_1", "app-one").await;
        let app = db::get_app(&state.pool, "app_1").await.unwrap().unwrap();
        let body = send_body(
            "app-one@mail.example.test",
            "a@example.org",
            Some("idem-key-1"),
            "One",
        );
        let (s1, first) = body_json(handle_send(&state, &app, &body).await).await;
        let (s2, replay) = body_json(handle_send(&state, &app, &body).await).await;
        assert_eq!((s1, s2), (StatusCode::OK, StatusCode::OK));
        assert_eq!(first["operationId"], replay["operationId"]);
        assert_eq!(sink.data.lock().unwrap().len(), 1);
        let attempts: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM email_log WHERE project_id = 'app_1'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(attempts, 1);
        let (status, conflict) = body_json(
            handle_send(
                &state,
                &app,
                &send_body(
                    "app-one@mail.example.test",
                    "a@example.org",
                    Some("idem-key-1"),
                    "Different",
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["error"]["code"], "IDEMPOTENCY_CONFLICT");
        let (created, expires): (String, String) = sqlx::query_as(
            "SELECT created_at, expires_at FROM email_idempotency WHERE project_id = 'app_1' AND idem_key = 'idem-key-1'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap();
        let created = chrono::DateTime::parse_from_rfc3339(&created).unwrap();
        let expires = chrono::DateTime::parse_from_rfc3339(&expires).unwrap();
        let days = (expires - created).num_days();
        assert!((29..=30).contains(&days), "expires in 30 days: {days}");
    }

    #[tokio::test]
    async fn void_nested_mime_fixtures_replay_and_conflict() {
        // Fixtures are raw messages produced by Void 1.17.1 buildMime for the
        // same nested multipart email (text+html+attachment) with fresh random
        // Message-ID, Date and top-level/nested boundaries, plus a different
        // body variant.
        let fixture_a = include_bytes!("../../../tests/fixtures/void-email/nested-a.eml");
        let fixture_b = include_bytes!("../../../tests/fixtures/void-email/nested-b.eml");
        let fixture_other = include_bytes!("../../../tests/fixtures/void-email/nested-other.eml");
        assert_ne!(&fixture_a[..], &fixture_b[..]);
        let sink = start_sink("250 2.1.5 ok").await;
        let (state, _) = test_state(Some(sink.port), EmailRecipientsPolicy::Any).await;
        insert_app(&state, "app_1", "app-one").await;
        let app = db::get_app(&state.pool, "app_1").await.unwrap().unwrap();
        let from = "app-one+news@mail.example.test";
        let to = "user@example.org";

        let (status, first) = body_json(
            handle_send(
                &state,
                &app,
                &send_body_from_raw(from, to, Some("nested-key"), fixture_a),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(sink.data.lock().unwrap().len(), 1);
        let operation_id = first["operationId"].clone();

        let (status, replay) = body_json(
            handle_send(
                &state,
                &app,
                &send_body_from_raw(from, to, Some("nested-key"), fixture_b),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay["operationId"], operation_id);
        assert_eq!(sink.data.lock().unwrap().len(), 1, "replay must not resend");

        let (status, conflict) = body_json(
            handle_send(
                &state,
                &app,
                &send_body_from_raw(from, to, Some("nested-key"), fixture_other),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
        assert_eq!(conflict["error"]["code"], "IDEMPOTENCY_CONFLICT");
        assert_eq!(sink.data.lock().unwrap().len(), 1);
    }

    #[test]
    fn payload_digest_uses_explicit_field_separators() {
        let recipients = vec![
            Mailbox {
                address: "b@example.org".into(),
                local: "b".into(),
                domain: "example.org".into(),
            },
            Mailbox {
                address: "a@example.org".into(),
                local: "a".into(),
                domain: "example.org".into(),
            },
        ];
        let digest = payload_digest("from@example.org", &recipients, b"base64mime");
        let expected =
            sha256_hex(b"from@example.org\x1fa@example.org\x1fb@example.org\x1fbase64mime\r\n\r\n");
        assert_eq!(digest, expected);
        assert_ne!(
            digest,
            sha256_hex(b"from@example.orga@example.orgb@example.orgbase64mime")
        );
        let first = b"From: from@example.org\r\nMessage-ID: <one@example.org>\r\nDate: Mon, 1 Jan 2024 00:00:00 +0000\r\nContent-Type: multipart/mixed; boundary=\"bound-one\"\r\n\r\n--bound-one\r\nbody\r\n--bound-one--\r\n";
        let second = b"From: from@example.org\r\nMessage-ID: <two@example.org>\r\nDate: Tue, 2 Jan 2024 00:00:00 +0000\r\nContent-Type: multipart/mixed; boundary=\"bound-two\"\r\n\r\n--bound-two\r\nbody\r\n--bound-two--\r\n";
        assert_eq!(
            payload_digest("from@example.org", &recipients, first),
            payload_digest("from@example.org", &recipients, second)
        );
    }

    #[tokio::test]
    async fn alias_domain_verification_and_invalid_from() {
        let sink = start_sink("250 2.1.5 ok").await;
        let (state, dns) = test_state(Some(sink.port), EmailRecipientsPolicy::Any).await;
        insert_app(&state, "app_1", "app-one").await;
        let app = db::get_app(&state.pool, "app_1").await.unwrap().unwrap();
        let (status, alias) = body_json(
            alias_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path("app_1".into()),
                Json(json!({ "alias": "acme" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{alias}");
        assert_eq!(alias["address"], "acme@mail.example.test");
        let (_, sent) = body_json(
            handle_send(
                &state,
                &app,
                &send_body(
                    "acme+news@mail.example.test",
                    "a@example.org",
                    None,
                    "Alias",
                ),
            )
            .await,
        )
        .await;
        assert_eq!(sent["ok"], true, "{sent}");
        let (_, bad) = body_json(
            handle_send(
                &state,
                &app,
                &send_body("other@mail.example.test", "a@example.org", None, "Bad"),
            )
            .await,
        )
        .await;
        assert_eq!(bad["error"]["code"], "INVALID_FROM");

        let (_, added) = body_json(
            domains_add_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path("app_1".into()),
                Json(json!({ "domain": "Brand.Example.", "attemptId": "att-1" })),
            )
            .await,
        )
        .await;
        assert_eq!(added["domain"], "brand.example");
        assert_eq!(added["readiness"]["outbound"]["status"], "pending");
        assert_eq!(added["verification"]["type"], "TXT");
        assert_eq!(added["verification"]["name"], "_noite-email.brand.example");
        let value = added["verification"]["value"].as_str().unwrap().to_string();
        let (_, before) = body_json(
            handle_send(
                &state,
                &app,
                &send_body("support@brand.example", "a@example.org", None, "Before"),
            )
            .await,
        )
        .await;
        assert_eq!(before["error"]["code"], "INVALID_FROM");
        dns.set("_noite-email.brand.example", vec![value]);
        let (status, synced) = body_json(
            domain_sync_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path(("app_1".into(), "brand.example".into())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{synced}");
        assert_eq!(synced["status"], "ready");
        assert_eq!(synced["readiness"]["outbound"]["status"], "ready");
        let (_, after) = body_json(
            handle_send(
                &state,
                &app,
                &send_body("support@brand.example", "a@example.org", None, "After"),
            )
            .await,
        )
        .await;
        assert_eq!(after["ok"], true, "{after}");
        let (_, ops) = body_json(
            operation_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path((
                    "app_1".into(),
                    synced["operationId"].as_str().unwrap().to_string(),
                )),
            )
            .await,
        )
        .await;
        assert_eq!(ops["status"], "completed");
        let (_, settings) = body_json(
            settings_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path("app_1".into()),
            )
            .await,
        )
        .await;
        assert_eq!(settings["sharedDomain"], "mail.example.test");
        assert_eq!(settings["domains"]["projectSlug"], "app-one");
        assert_eq!(settings["sharedInbound"]["status"], "unavailable");
        let (status, removed) = body_json(
            domain_remove_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path(("app_1".into(), "brand.example".into())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(removed["removed"], true);
    }

    #[tokio::test]
    async fn operator_email_routes_use_preview_then_apply() {
        let sink = start_sink("250 2.1.5 ok").await;
        let (state, _) = test_state(Some(sink.port), EmailRecipientsPolicy::Verified).await;
        insert_app(&state, "app_1", "app-one").await;
        let auth = OperatorAuth {
            access: access_for("app_1"),
            session_id: "s1".into(),
            login: "owner".into(),
        };
        let mut body = Map::new();
        body.insert("mode".into(), json!("any"));
        body.insert("dryRun".into(), json!(true));
        let (status, preview_body) = body_json(
            operator_policy_set(
                State(state.clone()),
                Extension(auth.clone()),
                Extension(OperatorBody(body)),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{preview_body}");
        assert_eq!(preview_body["dryRun"], true);
        assert_eq!(preview_body["action"], "email.policy.set");
        let mut apply = Map::new();
        apply.insert("mode".into(), json!("any"));
        let (_, applied) = body_json(
            operator_policy_set(
                State(state.clone()),
                Extension(auth.clone()),
                Extension(OperatorBody(apply)),
            )
            .await,
        )
        .await;
        assert_eq!(applied["mode"], "any");
        let (_, policy) =
            body_json(operator_policy_get(State(state.clone()), Extension(auth.clone())).await)
                .await;
        assert_eq!(policy["mode"], "any");
        let mut limit = Map::new();
        limit.insert("monthly".into(), json!("5"));
        let (_, lim) = body_json(
            operator_limit_set(
                State(state.clone()),
                Extension(auth.clone()),
                Path("app_1".into()),
                Extension(OperatorBody(limit)),
            )
            .await,
        )
        .await;
        assert_eq!(lim["monthly"], 5);
        let (status, _) = body_json(
            operator_domains_list(State(state.clone()), Extension(auth), Query(HashMap::new()))
                .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn capability_refusal_when_email_disabled() {
        let (state, _) = test_state(None, EmailRecipientsPolicy::Verified).await;
        insert_app(&state, "app_1", "app-one").await;
        let (status, body) = body_json(
            usage_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path("app_1".into()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body["capability"], "email");
    }

    #[tokio::test]
    async fn verification_mail_cooldown_and_fragment_confirm_page() {
        let _lock = PLATFORM_PROXY_TEST_LOCK.lock().await;
        let sink = start_sink("250 2.1.5 ok").await;
        let (state, _) = test_state(Some(sink.port), EmailRecipientsPolicy::Verified).await;
        let _proxy = start_platform_proxy(&state).await;
        insert_app(&state, "app_1", "app-one").await;
        let (status, added) = body_json(
            destinations_add_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path("app_1".into()),
                Json(json!({ "address": "limit@example.org" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{added}");
        let message = sink.data.lock().unwrap()[0].clone();
        let token = extract_token(&message);
        assert!(
            !message.contains("/email/verify/"),
            "token must not be in the GET path"
        );
        assert!(
            message.contains("/email/verify#"),
            "verification link uses fragment"
        );
        let (status, page) = body_json(verify_email_page_handler().await).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.is_null(), "page is HTML");
        let (status, resend) = body_json(
            destinations_add_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path("app_1".into()),
                Json(json!({ "address": "limit@example.org" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resend["error"], "RATE_LIMITED");
        assert_eq!(sink.data.lock().unwrap().len(), 1);
        let (status, _) = body_json(
            verify_email_post_handler(State(state.clone()), Json(json!({ "token": token }))).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn idempotency_pending_replays_unknown_and_unsafe_mime_refused() {
        let sink = start_sink("250 2.1.5 ok").await;
        let (state, _) = test_state(Some(sink.port), EmailRecipientsPolicy::Any).await;
        insert_app(&state, "app_1", "app-one").await;
        let app = db::get_app(&state.pool, "app_1").await.unwrap().unwrap();
        let from = "app-one@mail.example.test";
        let raw = email::build_text_mime(from, "a@example.org", "Pending", "Welcome body").unwrap();
        let recipients = vec![email::parse_mailbox("a@example.org").unwrap()];
        let digest = payload_digest(from, &recipients, &raw);
        sqlx::query(
            "INSERT INTO email_idempotency \
             (project_id, idem_key, digest, status, body_json, operation_id, created_at, expires_at) \
             VALUES ('app_1', 'pending-key', ?, 202, '', 'op_pending', ?, ?)",
        )
        .bind(&digest)
        .bind(now_iso())
        .bind(iso_after(Utc::now(), Duration::days(30)))
        .execute(&state.pool)
        .await
        .unwrap();
        let body = send_body(from, "a@example.org", Some("pending-key"), "Pending");
        let (status, replay) = body_json(handle_send(&state, &app, &body).await).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{replay}");
        assert_eq!(replay["error"]["code"], "OUTCOME_UNKNOWN");
        assert_eq!(replay["operationId"], "op_pending");
        assert!(sink.data.lock().unwrap().is_empty());

        use base64::Engine as _;
        for unsafe_raw in [
            b"From: app-one@mail.example.test\r\nTo: a@example.org\r\n\r\nbare\nline".as_slice(),
            b"From: app-one@mail.example.test\r\nX-Bad: a\x01b\r\n\r\nbody".as_slice(),
        ] {
            let mut map = send_body(from, "a@example.org", None, "Unsafe");
            map.insert(
                "mimeBase64".into(),
                json!(base64::engine::general_purpose::STANDARD.encode(unsafe_raw)),
            );
            let (status, refused) = body_json(handle_send(&state, &app, &map).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(refused["error"]["code"], "MIME_ERROR");
        }
    }

    #[tokio::test]
    async fn reserved_names_sender_and_admin_managed_domains() {
        let sink = start_sink("250 2.1.5 ok").await;
        let (state, _) = test_state(Some(sink.port), EmailRecipientsPolicy::Any).await;
        insert_app(&state, "app_1", "app-one").await;
        let app = db::get_app(&state.pool, "app_1").await.unwrap().unwrap();
        assert!(!crate::api::void_platform::projects::valid_slug("noreply"));
        let (status, reserved_alias) = body_json(
            alias_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path("app_1".into()),
                Json(json!({ "alias": "noreply" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reserved_alias}");
        let (_, reserved_from) = body_json(
            handle_send(
                &state,
                &app,
                &send_body("noreply@mail.example.test", "a@example.org", None, "From"),
            )
            .await,
        )
        .await;
        assert_eq!(reserved_from["error"]["code"], "INVALID_FROM");

        db::set_setting(&state.pool, DOMAINS_MANAGEMENT_SETTING_KEY, "admin")
            .await
            .unwrap();
        let (status, refused) = body_json(
            domains_add_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path("app_1".into()),
                Json(json!({ "domain": "brand.example" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
        let (status, _) = body_json(
            domain_sync_handler(
                State(state.clone()),
                Extension(access_for("app_1")),
                Path(("app_1".into(), "brand.example".into())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let auth = OperatorAuth {
            access: access_for("app_1"),
            session_id: "s1".into(),
            login: "owner".into(),
        };
        let mut body = Map::new();
        body.insert("domain".into(), json!("brand.example"));
        body.insert("project".into(), json!("app_1"));
        let (status, added) = body_json(
            operator_domain_add(
                State(state.clone()),
                Extension(auth),
                Extension(OperatorBody(body)),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{added}");
        assert_eq!(added["domain"], "brand.example");
    }

    #[test]
    fn config_debug_redacts_smtp_password_and_ai_key() {
        let mut cfg = crate::config::config_for_tests();
        cfg.void_proxy.smtp_password = Some("super-secret-smtp".into());
        cfg.void_proxy.ai_api_key = "super-secret-ai".into();
        let rendered = format!("{:?}", cfg.void_proxy);
        assert!(!rendered.contains("super-secret-smtp"), "{rendered}");
        assert!(!rendered.contains("super-secret-ai"), "{rendered}");
        assert!(rendered.contains("<redacted>"));
        assert_eq!(escape_plain("<a>&\"'"), "&lt;a&gt;&amp;&quot;&#39;");
    }
}
