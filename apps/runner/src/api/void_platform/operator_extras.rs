//! Void operator feature families beyond the slice-5 core (`/operator/v1`).
//!
//! Mounted through [`super::operator_core::router_with_extras`], so every
//! route here shares the core middleware chain: strict JSON object parsing,
//! operator-session bearer authentication with independent instance-admin
//! standing, and `void_operator_event` audit rows. Error envelopes are the
//! CLI's `{error, message, details?}`; capability-gated refusals use the
//! upstream `{error: "platform capability unavailable", capability, message}`
//! 501 shape (the stock CLI's operator security wrapper maps that code to
//! its upgrade hint, and the plain refusal texts print cleanly).
//!
//! Families and why they are backed or refused:
//!
//! - **Invitations** (`/invitations`, `/invitations/send`,
//!   `/invitations/:id/revoke`): real adapter over Noite's authority invite
//!   tokens (`auth_token` rows with `kind = 'invite'`, the same rows
//!   `POST /api/v1/invites` mints). Sending mints one seven-day instance invite
//!   per email carrying the ordinary human scope set
//!   (`void_platform::auth::HUMAN_SCOPES`) and labels the token with the
//!   email; because Noite has no email sender, delivery status is
//!   `unavailable` and the created invite link is returned once in
//!   `inviteUrl` for the operator to deliver. Listing maps the token's
//!   reservation/consumption lifecycle onto Void's invitation shape
//!   (`consumed_at` plus an `operator.invitation.revoke` or
//!   `invite.revoke` audit row targeting the token distinguishes accepted
//!   from revoked). Revocation consumes the token exactly like
//!   `DELETE /api/v1/invites/:id`.
//! - **Cloudflare-runtime families with no Noite backing subsystem**:
//!   Zero Trust/Access, security audits/scans/finding workflows, hosted Void platform workers, signup
//!   allowlists, system maintenance operations, and Cloudflare plan/auth
//!   configuration. Each route answers a loud structured 501 before any
//!   preview (a mutation that cannot apply never returns a preview), never
//!   a fake success and never a bodyless 404 that breaks the CLI parser.
//!   Noite's own project-level `/projects/:id/security*` routes are
//!   untouched: the CLI's graceful bodyless-404 path there stays intact.
//! - **Operator project extras** (`normalize`, `ai-logging`,
//!   `browser-rate`): native Noite deployments have no legacy Cloudflare
//!   identity layout to normalize, and Noite has no AI Gateway or Browser
//!   Run plane, so these are structured capability refusals.
//!
//! ## Invitation scope model (accepted)
//!
//! Invites admit new human operators with the same instance-wide project
//! scopes as browser login ([`HUMAN_SCOPES`] on [`Resource::Instance`]).
//! This is an accepted Noite model decision: browser-login grants already
//! carry the same instance-wide scopes, invite minting is instance-admin
//! only, and tenants never hold instance grants. Do not enable operator
//! invitations on a runner that serves untrusted tenants who expect
//! signup-only (project-scoped) access.

use std::collections::HashMap;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Map, Value};
use sqlx::SqlitePool;

use crate::authority::{self, AuditEntry, Resource};
use crate::models;
use crate::AppState;

use super::auth::HUMAN_SCOPES;
use super::email as platform_email;
use super::{
    operator_core::{
        dry_run, err_json, err_json_details, internal_error, ok_json, page_fields, pagination,
        preview, OperatorAuth, OperatorBody,
    },
    zero_trust,
};

/// Standard upstream capability refusal (`capabilityUnavailable`): 501 with
/// `error: "platform capability unavailable"`, the capability name and the
/// human sentence the CLI prints.
fn capability_response(capability: &str, message: &str) -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({
            "error": "platform capability unavailable",
            "capability": capability,
            "message": message,
        })),
    )
        .into_response()
}

/// Structured refusal for a family Noite lacks where upstream names no
/// capability flag. Still a JSON operator error envelope with a clear
/// sentence, never a fabricated capability token.
fn unsupported_response(message: &str) -> Response {
    err_json(
        StatusCode::NOT_IMPLEMENTED,
        "capability_unavailable",
        message,
    )
}

macro_rules! capability_refusal {
    ($name:ident, $capability:literal, $message:literal) => {
        async fn $name() -> Response {
            capability_response($capability, $message)
        }
    };
}

macro_rules! unsupported_refusal {
    ($name:ident, $message:literal) => {
        async fn $name() -> Response {
            unsupported_response($message)
        }
    };
}

// --- Operator project extras ------------------------------------------------

unsupported_refusal!(
    project_normalize,
    "Noite deployment and queue identities are native to the runner; there is no legacy Cloudflare identity layout to normalize."
);
capability_refusal!(
    project_ai_logging,
    "ai",
    "This Void platform does not enable AI Gateway logging."
);
capability_refusal!(
    project_browser_rate,
    "browserRun",
    "This Void platform does not enable Browser Run request limits."
);

// --- Security audits --------------------------------------------------------

capability_refusal!(
    security,
    "securityAudits",
    "This Void platform does not enable security audits."
);

// --- Email ------------------------------------------------------------------
// Real adapter over the runner's platform email tables, SMTP config, quota
// overrides and DNS TXT ownership checks (`super::email`); when the operator
// has not configured SMTP every route still answers the structured
// capability refusal above.

// --- Signup -----------------------------------------------------------------

unsupported_refusal!(
    signup,
    "Noite is a single-operator instance with explicit invitations; there is no open signup or signup allowlist."
);

// --- Hosted platform workers ------------------------------------------------

unsupported_refusal!(
    workers,
    "Noite runs applications on its own runner; it has no hosted Cloudflare platform workers to manage."
);

// --- System maintenance -----------------------------------------------------

unsupported_refusal!(
    system_cli_versions,
    "Noite does not collect Void CLI version adoption statistics."
);
unsupported_refusal!(
    system_asset_migrations,
    "Noite stores deployment assets in its own content-addressed store; there are no legacy Cloudflare R2 assets to inventory or migrate."
);
unsupported_refusal!(
    system_backfill_queue_tokens,
    "Noite queues authenticate through its own runner configuration; there are no Cloudflare queue tokens to backfill."
);
unsupported_refusal!(
    system_materialize_durable_snapshots,
    "Noite durable object state uses its own storage layout; there are no legacy release snapshots to materialize."
);
unsupported_refusal!(
    system_sandbox_drain,
    "Noite manages sandboxes with its own runner; there are no Cloudflare managed Sandbox containers to drain."
);
unsupported_refusal!(
    system_rotate_proxy_tokens,
    "Noite has no tenant Worker proxy tokens to rotate."
);

// --- Plan and authentication configuration ----------------------------------

unsupported_refusal!(
    plans_config,
    "Noite has no plan catalog or per-account plan assignments; limits are set per project through app limits, edge caps, and retention."
);
unsupported_refusal!(
    auth_config,
    "Noite manages human authentication with passkeys, OAuth 2.1, OIDC trust, and invitations rather than Void's multi-provider login configuration."
);

/// The `/operator/v1` extra-family router. Mounted inside
/// `operator_core::router_with_extras`, never as a separate merge after the
/// core catch-all.
pub(super) fn router() -> Router<AppState> {
    Router::new()
        // Operator project extras (slice 5 core owns list/show/delete/owner).
        .route(
            "/operator/v1/projects/{id}/normalize",
            post(project_normalize),
        )
        .route(
            "/operator/v1/projects/{id}/ai-logging",
            post(project_ai_logging),
        )
        .route(
            "/operator/v1/projects/{id}/browser-rate",
            post(project_browser_rate),
        )
        // Zero Trust / project protection (Noite ID mapping).
        .route("/operator/v1/zero-trust", get(zero_trust::operator_status))
        .route(
            "/operator/v1/zero-trust/public-requests",
            get(zero_trust::operator_public_requests),
        )
        .route(
            "/operator/v1/zero-trust/configure",
            post(zero_trust::operator_configure),
        )
        .route(
            "/operator/v1/zero-trust/reconcile",
            post(zero_trust::operator_reconcile),
        )
        .route(
            "/operator/v1/zero-trust/disable",
            post(zero_trust::operator_disable),
        )
        .route(
            "/operator/v1/zero-trust/projects/{id}",
            get(zero_trust::operator_project_status).post(zero_trust::operator_project_set),
        )
        .route(
            "/operator/v1/zero-trust/projects/{id}/reconcile",
            post(zero_trust::operator_project_reconcile),
        )
        // Security audits (capability `securityAudits`).
        .route("/operator/v1/security/status", get(security))
        .route("/operator/v1/security/policy", get(security).post(security))
        .route("/operator/v1/security/webhook", post(security))
        .route("/operator/v1/security/provider-keys", post(security))
        .route("/operator/v1/security/probe", post(security))
        .route("/operator/v1/security/budget", get(security).post(security))
        .route("/operator/v1/security/findings", get(security))
        .route("/operator/v1/security/scans", get(security))
        .route("/operator/v1/security/scans/{sid}", get(security))
        .route("/operator/v1/security/scans/{sid}/cancel", post(security))
        .route("/operator/v1/security/public-requests", get(security))
        .route("/operator/v1/security/bypasses", get(security))
        .route("/operator/v1/security/backfill", post(security))
        .route(
            "/operator/v1/projects/{id}/security/findings/{fid}",
            get(security),
        )
        .route(
            "/operator/v1/projects/{id}/security/findings/{fid}/comments",
            post(security),
        )
        .route(
            "/operator/v1/projects/{id}/security/findings/{fid}/resolve",
            post(security),
        )
        .route(
            "/operator/v1/projects/{id}/security/findings/{fid}/reopen",
            post(security),
        )
        .route("/operator/v1/projects/{id}/security/scans", post(security))
        .route("/operator/v1/projects/{id}/security/model", post(security))
        .route("/operator/v1/projects/{id}/security/budget", post(security))
        .route("/operator/v1/projects/{id}/security/policy", post(security))
        .route(
            "/operator/v1/projects/{id}/security/public-request/bypass",
            post(security),
        )
        // Email (capability `email`; real adapter when SMTP is configured).
        .route(
            "/operator/v1/email/policy",
            get(platform_email::operator_policy_get).post(platform_email::operator_policy_set),
        )
        .route(
            "/operator/v1/email/settings",
            get(platform_email::operator_settings_get).post(platform_email::operator_settings_set),
        )
        .route(
            "/operator/v1/email/projects/{project}/limit",
            post(platform_email::operator_limit_set),
        )
        .route(
            "/operator/v1/email/projects/{project}/logs",
            get(platform_email::operator_logs),
        )
        .route(
            "/operator/v1/email/attempts",
            get(platform_email::operator_attempts),
        )
        .route(
            "/operator/v1/email/attempts/{id}/resolve",
            post(platform_email::operator_attempt_resolve),
        )
        .route(
            "/operator/v1/email/shared-recipients",
            get(platform_email::operator_shared_recipients),
        )
        .route(
            "/operator/v1/email/shared-recipients/{id}/resolve",
            post(platform_email::operator_shared_recipient_resolve),
        )
        .route(
            "/operator/v1/email/operations/{id}/resolve",
            post(platform_email::operator_operation_resolve),
        )
        .route(
            "/operator/v1/email/domains",
            get(platform_email::operator_domains_list).post(platform_email::operator_domain_add),
        )
        .route(
            "/operator/v1/email/domains/{domain}",
            get(platform_email::operator_domain_get),
        )
        .route(
            "/operator/v1/email/domains/{domain}/sync",
            post(platform_email::operator_domain_sync),
        )
        .route(
            "/operator/v1/email/domains/{domain}/rotate-secret",
            post(platform_email::operator_domain_rotate_secret),
        )
        .route(
            "/operator/v1/email/domains/{domain}/remove",
            post(platform_email::operator_domain_remove),
        )
        // Signup restrictions/allowlist (single-operator invite model).
        .route("/operator/v1/signup", get(signup))
        .route("/operator/v1/signup/restrict", post(signup))
        .route("/operator/v1/signup/open", post(signup))
        .route("/operator/v1/signup/allow", post(signup))
        .route("/operator/v1/signup/disallow", post(signup))
        .route("/operator/v1/signup/remove", post(signup))
        // Hosted Void platform workers.
        .route("/operator/v1/workers", get(workers))
        .route("/operator/v1/workers/events", get(workers))
        .route("/operator/v1/workers/events/{batch_id}", get(workers))
        .route("/operator/v1/workers/rollback-all", post(workers))
        .route("/operator/v1/workers/{id}", get(workers))
        .route("/operator/v1/workers/{id}/rollback", post(workers))
        // System maintenance (events/overview/health live in slice 5).
        .route("/operator/v1/system/cli-versions", get(system_cli_versions))
        .route(
            "/operator/v1/system/asset-migrations",
            get(system_asset_migrations),
        )
        .route(
            "/operator/v1/system/backfill-queue-tokens",
            post(system_backfill_queue_tokens),
        )
        .route(
            "/operator/v1/system/materialize-durable-snapshots",
            post(system_materialize_durable_snapshots),
        )
        .route(
            "/operator/v1/system/sandbox-drain",
            post(system_sandbox_drain),
        )
        .route(
            "/operator/v1/system/rotate-proxy-tokens",
            post(system_rotate_proxy_tokens),
        )
        // Plan configuration.
        .route("/operator/v1/config/plans", get(plans_config))
        .route("/operator/v1/config/plans/add", post(plans_config))
        .route("/operator/v1/config/plans/default", post(plans_config))
        .route("/operator/v1/config/plans/sync", post(plans_config))
        .route("/operator/v1/config/plans/{id}", get(plans_config))
        .route("/operator/v1/config/plans/{id}/set", post(plans_config))
        .route("/operator/v1/config/plans/{id}/reset", post(plans_config))
        .route("/operator/v1/config/plans/{id}/archive", post(plans_config))
        .route("/operator/v1/config/plans/{id}/remove", post(plans_config))
        // Authentication configuration.
        .route("/operator/v1/config/auth", get(auth_config))
        .route("/operator/v1/config/auth/initialize", post(auth_config))
        .route("/operator/v1/config/auth/admission", post(auth_config))
        .route(
            "/operator/v1/config/auth/protection",
            get(auth_config).post(auth_config),
        )
        .route(
            "/operator/v1/config/auth/connections/{id}/configure",
            post(auth_config),
        )
        .route(
            "/operator/v1/config/auth/connections/{id}/test",
            post(auth_config),
        )
        .route(
            "/operator/v1/config/auth/connections/{id}/enable",
            post(auth_config),
        )
        .route(
            "/operator/v1/config/auth/connections/{id}/disable",
            post(auth_config),
        )
        .route(
            "/operator/v1/config/auth/connections/{id}/link",
            post(auth_config),
        )
        .route("/operator/v1/config/auth/tests/{id}", get(auth_config))
        // Invitations (real Noite authority invite-token adapter).
        .route("/operator/v1/invitations", get(list_invitations))
        .route("/operator/v1/invitations/send", post(send_invitations))
        .route(
            "/operator/v1/invitations/{id}/revoke",
            post(revoke_invitation),
        )
}

// ---------------------------------------------------------------------------
// Invitations adapter
// ---------------------------------------------------------------------------

fn valid_email(value: &str) -> bool {
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !value.chars().any(|c| c.is_whitespace() || c == ',')
}

fn invalid_email_list() -> Response {
    err_json(
        StatusCode::BAD_REQUEST,
        "operator_error",
        "Invalid email address list; supply between 1 and 100 email addresses.",
    )
}

/// Parse `emails` with upstream's order: array-of-strings check first, then
/// the 1–100 / length / shape gate, then trimmed lowercase dedupe.
#[allow(clippy::result_large_err)]
fn parse_invitation_emails(body: &Map<String, Value>) -> Result<Vec<String>, Response> {
    let not_strings = || {
        err_json(
            StatusCode::BAD_REQUEST,
            "operator_error",
            "emails must be an array of strings.",
        )
    };
    let Some(items) = body.get("emails").and_then(Value::as_array) else {
        return Err(not_strings());
    };
    let mut raw: Vec<&str> = Vec::with_capacity(items.len());
    for item in items {
        let Some(email) = item.as_str() else {
            return Err(not_strings());
        };
        raw.push(email);
    }
    if raw.is_empty()
        || raw.len() > 100
        || raw
            .iter()
            .any(|email| email.len() > 320 || !valid_email(email.trim()))
    {
        return Err(invalid_email_list());
    }
    let mut emails: Vec<String> = Vec::with_capacity(raw.len());
    for email in raw {
        let normalized = email.trim().to_lowercase();
        if !emails.contains(&normalized) {
            emails.push(normalized);
        }
    }
    Ok(emails)
}

fn is_expired(expires_at: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(expires_at)
        .map(|value| value.with_timezone(&chrono::Utc) <= chrono::Utc::now())
        .unwrap_or(false)
}

async fn pending_invitations<'e, E>(
    executor: E,
    emails: &[String],
) -> sqlx::Result<Vec<(String, String)>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    if emails.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; emails.len()].join(",");
    let sql = format!(
        "SELECT label, expires_at FROM auth_token \
         WHERE kind = 'invite' AND consumed_at IS NULL \
           AND lower(label) IN ({placeholders})"
    );
    let mut query = sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(sql));
    for email in emails {
        query = query.bind(email);
    }
    query.fetch_all(executor).await
}

fn has_pending_invitation(rows: &[(String, String)]) -> bool {
    rows.iter().any(|(_, expires_at)| !is_expired(expires_at))
}

fn pending_invitation_response() -> Response {
    err_json(
        StatusCode::BAD_REQUEST,
        "operator_error",
        "A pending invitation already exists for one of these emails.",
    )
}

/// Resolve an authority principal id to the login the CLI displays
/// (`operator_core`'s display-or-id rule).
async fn actor_login(pool: &SqlitePool, id: &str) -> sqlx::Result<String> {
    let display: Option<String> = sqlx::query_scalar("SELECT display FROM principal WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    let display = display.unwrap_or_default();
    let trimmed = display.trim();
    Ok(if trimmed.is_empty() {
        id.trim().to_string()
    } else {
        trimmed.to_string()
    })
}

/// `GET /operator/v1/invitations?page=&limit=`
async fn list_invitations(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let page = match pagination(&query) {
        Ok(page) => page,
        Err(response) => return response,
    };
    let result: sqlx::Result<Response> = async {
        let total: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM auth_token WHERE kind = 'invite'")
                .fetch_one(&state.pool)
                .await?;
        type InviteRow = (
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let rows: Vec<InviteRow> = sqlx::query_as(
            "SELECT t.id, t.label, t.created_at, t.expires_at, t.consumed_at, \
               (SELECT a.actor_id FROM audit_log a \
                WHERE a.action IN ('operator.invitation.send', 'invite.create') \
                  AND a.target_id = t.id \
                ORDER BY a.id DESC LIMIT 1), \
               (SELECT a.actor_id FROM audit_log a \
                WHERE a.action IN ('operator.invitation.revoke', 'invite.revoke') \
                  AND a.outcome = 'ok' AND a.target_id = t.id \
                ORDER BY a.id DESC LIMIT 1) \
             FROM auth_token t WHERE t.kind = 'invite' \
             ORDER BY t.created_at DESC, t.id DESC LIMIT ? OFFSET ?",
        )
        .bind(page.limit as i64)
        .bind(page.offset as i64)
        .fetch_all(&state.pool)
        .await?;
        let mut invitations = Vec::with_capacity(rows.len());
        for (id, label, created_at, expires_at, consumed_at, invited_by, revoked_by) in rows {
            let email = label;
            let invited_by_login = match &invited_by {
                Some(actor) => Some(actor_login(&state.pool, actor).await?),
                None => None,
            };
            let revoked_by_login = match &revoked_by {
                Some(actor) => Some(actor_login(&state.pool, actor).await?),
                None => None,
            };
            let revoked = revoked_by.is_some();
            let accepted = consumed_at.is_some() && !revoked;
            let status = if revoked {
                "revoked"
            } else if accepted {
                "accepted"
            } else if is_expired(&expires_at) {
                "expired"
            } else {
                "pending"
            };
            // Invitations minted through this adapter have no mail sender.
            let delivery = if invited_by.is_some() {
                Value::String("unavailable".to_string())
            } else {
                Value::Null
            };
            invitations.push(json!({
                "id": id,
                "email": email,
                "status": status,
                "email_delivery_status": delivery,
                "invited_by": invited_by,
                "invited_by_login": invited_by_login,
                "accepted_by": Value::Null,
                "accepted_at": if accepted { consumed_at.clone() } else { None },
                "revoked_at": if revoked { consumed_at.clone() } else { None },
                "revoked_by": revoked_by,
                "revoked_by_login": revoked_by_login,
                "created_at": created_at,
                "expires_at": expires_at,
            }));
        }
        let mut body = page_fields(page, total)
            .as_object()
            .cloned()
            .unwrap_or_default();
        body.insert("invitations".to_string(), Value::Array(invitations));
        Ok(ok_json(Value::Object(body)))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator invitation list failed");
        internal_error()
    })
}

/// `POST /operator/v1/invitations/send {emails, dryRun?}`
async fn send_invitations(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    let emails = match parse_invitation_emails(&body.0) {
        Ok(emails) => emails,
        Err(response) => return response,
    };
    let target = json!({ "emails": emails });
    if dry_run(&body.0) {
        let result: sqlx::Result<Response> = async {
            let pending = pending_invitations(&state.pool, &emails).await?;
            if has_pending_invitation(&pending) {
                return Ok(pending_invitation_response());
            }
            Ok(ok_json(preview(
                "invitation.send",
                target,
                json!({
                    "emailDelivery": "unavailable",
                    "addsSignupAccess": true,
                }),
            )))
        }
        .await;
        return result.unwrap_or_else(|error| {
            tracing::error!(error = %error, "operator invitation preview failed");
            internal_error()
        });
    }
    let result: sqlx::Result<Response> = async {
        let mut tx = authority::begin_immediate(&state.pool).await?;
        let pending = pending_invitations(&mut *tx, &emails).await?;
        if has_pending_invitation(&pending) {
            return Ok(pending_invitation_response());
        }
        let origin = state.config.public_api_origin();
        let mut created = Vec::with_capacity(emails.len());
        let mut email_delivery = Vec::with_capacity(emails.len());
        let mut warnings = Vec::with_capacity(emails.len());
        for email in &emails {
            let (id, token) = authority::mint_token(
                &mut *tx,
                authority::TokenKind::Invite,
                None,
                &HUMAN_SCOPES,
                Some(&Resource::Instance),
                authority::INVITE_TTL_SECS,
                email,
            )
            .await?;
            authority::write_audit(
                &mut *tx,
                &AuditEntry {
                    actor_id: auth.access.principal_id.clone(),
                    grant_id: auth.access.grant_id.clone(),
                    action: "operator.invitation.send".to_string(),
                    project_id: None,
                    target_id: Some(id.clone()),
                    sha: None,
                    scopes: auth.access.scopes.clone(),
                    outcome: "ok".to_string(),
                },
            )
            .await?;
            let expires_at: String =
                sqlx::query_scalar("SELECT expires_at FROM auth_token WHERE id = ?")
                    .bind(&id)
                    .fetch_one(&mut *tx)
                    .await?;
            let created_at: String =
                sqlx::query_scalar("SELECT created_at FROM auth_token WHERE id = ?")
                    .bind(&id)
                    .fetch_one(&mut *tx)
                    .await?;
            created.push(json!({
                "id": id,
                "email": email,
                "status": "pending",
                "email_delivery_status": "unavailable",
                "invited_by": auth.access.principal_id,
                "invited_by_login": auth.login,
                "accepted_by": Value::Null,
                "accepted_at": Value::Null,
                "revoked_at": Value::Null,
                "revoked_by": Value::Null,
                "revoked_by_login": Value::Null,
                "created_at": created_at,
                "expires_at": expires_at,
                "invite_url": format!("{origin}/auth/redeem#{token}"),
            }));
            email_delivery.push(json!({ "email": email, "status": "unavailable" }));
            warnings.push(format!(
                "Email unavailable: {email}. Signup access was granted."
            ));
        }
        tx.commit().await?;
        Ok(ok_json(json!({
            "action": "invitation.send",
            "target": target,
            "invitations": created,
            "emailDelivery": email_delivery,
            "warnings": warnings,
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator invitation send failed");
        internal_error()
    })
}

/// `POST /operator/v1/invitations/:id/revoke {dryRun?}`
async fn revoke_invitation(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    let result: sqlx::Result<Response> = async {
        if id.is_empty() || id.len() > 128 {
            return Ok(err_json(
                StatusCode::NOT_FOUND,
                "operator_error",
                "Invitation not found.",
            ));
        }
        let mut tx = authority::begin_immediate(&state.pool).await?;
        let row: Option<(String, Option<String>, String)> = sqlx::query_as(
            "SELECT label, consumed_at, expires_at FROM auth_token \
             WHERE id = ? AND kind = 'invite'",
        )
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((email, consumed_at, expires_at)) = row else {
            return Ok(err_json(
                StatusCode::NOT_FOUND,
                "operator_error",
                "Invitation not found.",
            ));
        };
        if consumed_at.is_some() || is_expired(&expires_at) {
            return Ok(err_json(
                StatusCode::CONFLICT,
                "operator_error",
                "Invitation is not pending.",
            ));
        }
        let target = json!({ "id": id, "email": email });
        if dry_run(&body.0) {
            return Ok(ok_json(preview(
                "invitation.revoke",
                target,
                json!({ "removesSignupEntries": 0 }),
            )));
        }
        let now = models::now_iso();
        let updated = sqlx::query(
            "UPDATE auth_token SET consumed_at = ? \
             WHERE id = ? AND kind = 'invite' AND consumed_at IS NULL",
        )
        .bind(&now)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            return Ok(err_json_details(
                StatusCode::CONFLICT,
                "conflict",
                "Invitation changed while revoking; inspect its current status.",
                Some(json!({
                    "partial": true,
                    "target": target,
                    "allowlistUpdated": false,
                })),
            ));
        }
        authority::write_audit(
            &mut *tx,
            &AuditEntry {
                actor_id: auth.access.principal_id.clone(),
                grant_id: auth.access.grant_id.clone(),
                action: "operator.invitation.revoke".to_string(),
                project_id: None,
                target_id: Some(id.clone()),
                sha: None,
                scopes: auth.access.scopes.clone(),
                outcome: "ok".to_string(),
            },
        )
        .await?;
        tx.commit().await?;
        Ok(ok_json(json!({
            "action": "invitation.revoke",
            "target": target,
            "revoked": true,
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator invitation revoke failed");
        internal_error()
    })
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{HeaderMap, Request, StatusCode};
    use axum::Router;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use crate::api::void_platform::auth::{HUMAN_SCOPES, LOGIN_GRANT_LABEL};
    use crate::authority::{self, AuditEntry, NewEntitlement, NewGrant, Resource, Scope};
    use crate::models;
    use crate::AppState;

    fn now_iso() -> String {
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    async fn caddy_admin_stub() -> String {
        let app = axum::Router::new().route(
            "/edge/routes",
            axum::routing::get(|| async { axum::Json(serde_json::json!({ "generation": 1 })) })
                .post(|| async { axum::Json(serde_json::json!({ "accepted": true })) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind admin stub");
        let addr = listener.local_addr().expect("admin addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    async fn test_state() -> AppState {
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
        sqlx::raw_sql("ATTACH DATABASE ':memory:' AS metrics")
            .execute(&pool)
            .await
            .expect("metrics attach");
        sqlx::raw_sql(include_str!("../../../schema.metrics.sql"))
            .execute(&pool)
            .await
            .expect("metrics schema");
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = std::env::temp_dir()
            .join(format!("void-operator-extras-test-{}", models::new_id()))
            .to_string_lossy()
            .into_owned();
        cfg.caddy_admin_url = caddy_admin_stub().await;
        cfg.routes_path = format!("{}/routes.json", cfg.work_dir);
        let (tip_tx, _tip_rx) = crate::host::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        AppState {
            pool,
            config: std::sync::Arc::new(cfg),
            procs: crate::host::supervisor::new_procs(),
            logs: crate::host::logs::new_state(),
            deploying: crate::host::deploy::new_deploying(),
            log_notify,
            wal: crate::host::git_store::build_wal(&crate::config::config_for_tests()),
            tip_tx,
            ready: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            isolation: std::sync::Arc::new(tokio::sync::RwLock::new(
                crate::host::isolation::IsolationStatus::default(),
            )),
            state_sync: crate::host::state::StateSync::new(),
            dns: std::sync::Arc::new(crate::dns::FakeResolver::default()),
            bucket_ok: std::sync::Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: chrono::Utc::now(),
            source_maps: Default::default(),
        }
    }

    fn app(state: &AppState) -> Router {
        super::super::router(state).with_state(state.clone())
    }

    async fn call(app: Router, req: Request<Body>) -> (StatusCode, Value, HeaderMap) {
        let res = app.oneshot(req).await.expect("oneshot");
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), 8 * 1024 * 1024)
            .await
            .expect("body");
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json, headers)
    }

    fn get_req(uri: &str, token: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().method("GET").uri(uri);
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        builder.body(Body::empty()).expect("request")
    }

    fn post_req(uri: &str, token: Option<&str>, body: Value) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        builder.body(Body::from(body.to_string())).expect("request")
    }

    async fn seed_principal(state: &AppState, id: &str, kind: &str, display: &str) {
        authority::create_principal(&state.pool, id, kind, display)
            .await
            .expect("principal");
    }

    async fn seed_entitlement(state: &AppState, principal_id: &str, scopes: Vec<Scope>) {
        authority::create_entitlement(
            &state.pool,
            &NewEntitlement {
                principal_id: principal_id.to_string(),
                label: "test".to_string(),
                scopes,
                resource: Resource::Instance,
            },
        )
        .await
        .expect("entitlement");
    }

    async fn mint_grant(
        state: &AppState,
        principal_id: &str,
        scopes: Vec<Scope>,
        resource: Resource,
    ) -> String {
        let (_, bearer) = authority::create_grant(
            &state.pool,
            &NewGrant {
                principal_id: principal_id.to_string(),
                label: LOGIN_GRANT_LABEL.to_string(),
                scopes,
                resource,
                expires_at: None,
            },
        )
        .await
        .expect("grant");
        bearer
    }

    async fn admin_session(state: &AppState) -> String {
        seed_principal(state, "admin", "operator", "root").await;
        seed_entitlement(state, "admin", vec![Scope::InstanceAdmin]).await;
        let api_token = mint_grant(
            state,
            "admin",
            vec![Scope::ProjectRead, Scope::ProjectDeploy],
            Resource::Instance,
        )
        .await;
        let (status, body, _) = call(
            app(state),
            post_req("/operator/v1/session", Some(&api_token), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["token"].as_str().expect("operator token").to_string()
    }

    fn refusal_routes() -> Vec<(&'static str, &'static str, Option<&'static str>)> {
        vec![
            // project extras
            ("POST", "/operator/v1/projects/p1/normalize", None),
            ("POST", "/operator/v1/projects/p1/ai-logging", Some("ai")),
            (
                "POST",
                "/operator/v1/projects/p1/browser-rate",
                Some("browserRun"),
            ),
            // security audits
            (
                "GET",
                "/operator/v1/security/status",
                Some("securityAudits"),
            ),
            (
                "GET",
                "/operator/v1/security/policy",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/security/policy",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/security/webhook",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/security/provider-keys",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/security/probe",
                Some("securityAudits"),
            ),
            (
                "GET",
                "/operator/v1/security/budget",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/security/budget",
                Some("securityAudits"),
            ),
            (
                "GET",
                "/operator/v1/security/findings",
                Some("securityAudits"),
            ),
            ("GET", "/operator/v1/security/scans", Some("securityAudits")),
            (
                "GET",
                "/operator/v1/security/scans/s1",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/security/scans/s1/cancel",
                Some("securityAudits"),
            ),
            (
                "GET",
                "/operator/v1/security/public-requests",
                Some("securityAudits"),
            ),
            (
                "GET",
                "/operator/v1/security/bypasses",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/security/backfill",
                Some("securityAudits"),
            ),
            (
                "GET",
                "/operator/v1/projects/p1/security/findings/f1",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/projects/p1/security/findings/f1/comments",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/projects/p1/security/findings/f1/resolve",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/projects/p1/security/findings/f1/reopen",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/projects/p1/security/scans",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/projects/p1/security/model",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/projects/p1/security/budget",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/projects/p1/security/policy",
                Some("securityAudits"),
            ),
            (
                "POST",
                "/operator/v1/projects/p1/security/public-request/bypass",
                Some("securityAudits"),
            ),
            // email
            ("GET", "/operator/v1/email/policy", Some("email")),
            ("POST", "/operator/v1/email/policy", Some("email")),
            ("GET", "/operator/v1/email/settings", Some("email")),
            ("POST", "/operator/v1/email/settings", Some("email")),
            (
                "POST",
                "/operator/v1/email/projects/p1/limit",
                Some("email"),
            ),
            ("GET", "/operator/v1/email/projects/p1/logs", Some("email")),
            ("GET", "/operator/v1/email/attempts", Some("email")),
            (
                "POST",
                "/operator/v1/email/attempts/a1/resolve",
                Some("email"),
            ),
            ("GET", "/operator/v1/email/shared-recipients", Some("email")),
            (
                "POST",
                "/operator/v1/email/shared-recipients/r1/resolve",
                Some("email"),
            ),
            (
                "POST",
                "/operator/v1/email/operations/o1/resolve",
                Some("email"),
            ),
            ("GET", "/operator/v1/email/domains", Some("email")),
            ("POST", "/operator/v1/email/domains", Some("email")),
            (
                "GET",
                "/operator/v1/email/domains/example.com",
                Some("email"),
            ),
            (
                "POST",
                "/operator/v1/email/domains/example.com/sync",
                Some("email"),
            ),
            (
                "POST",
                "/operator/v1/email/domains/example.com/rotate-secret",
                Some("email"),
            ),
            (
                "POST",
                "/operator/v1/email/domains/example.com/remove",
                Some("email"),
            ),
            // signup
            ("GET", "/operator/v1/signup", None),
            ("POST", "/operator/v1/signup/restrict", None),
            ("POST", "/operator/v1/signup/open", None),
            ("POST", "/operator/v1/signup/allow", None),
            ("POST", "/operator/v1/signup/disallow", None),
            ("POST", "/operator/v1/signup/remove", None),
            // workers
            ("GET", "/operator/v1/workers", None),
            ("GET", "/operator/v1/workers/events", None),
            ("GET", "/operator/v1/workers/events/b1", None),
            ("GET", "/operator/v1/workers/w1", None),
            ("POST", "/operator/v1/workers/w1/rollback", None),
            ("POST", "/operator/v1/workers/rollback-all", None),
            // system maintenance
            ("GET", "/operator/v1/system/cli-versions", None),
            ("GET", "/operator/v1/system/asset-migrations", None),
            ("POST", "/operator/v1/system/backfill-queue-tokens", None),
            (
                "POST",
                "/operator/v1/system/materialize-durable-snapshots",
                None,
            ),
            ("POST", "/operator/v1/system/sandbox-drain", None),
            ("POST", "/operator/v1/system/rotate-proxy-tokens", None),
            // plans
            ("GET", "/operator/v1/config/plans", None),
            ("GET", "/operator/v1/config/plans/free", None),
            ("POST", "/operator/v1/config/plans/add", None),
            ("POST", "/operator/v1/config/plans/default", None),
            ("POST", "/operator/v1/config/plans/sync", None),
            ("POST", "/operator/v1/config/plans/free/set", None),
            ("POST", "/operator/v1/config/plans/free/reset", None),
            ("POST", "/operator/v1/config/plans/free/archive", None),
            ("POST", "/operator/v1/config/plans/free/remove", None),
            // auth config
            ("GET", "/operator/v1/config/auth", None),
            ("POST", "/operator/v1/config/auth/initialize", None),
            ("POST", "/operator/v1/config/auth/admission", None),
            ("GET", "/operator/v1/config/auth/protection", None),
            ("POST", "/operator/v1/config/auth/protection", None),
            (
                "POST",
                "/operator/v1/config/auth/connections/github/configure",
                None,
            ),
            (
                "POST",
                "/operator/v1/config/auth/connections/github/test",
                None,
            ),
            (
                "POST",
                "/operator/v1/config/auth/connections/github/enable",
                None,
            ),
            (
                "POST",
                "/operator/v1/config/auth/connections/github/disable",
                None,
            ),
            (
                "POST",
                "/operator/v1/config/auth/connections/github/link",
                None,
            ),
            ("GET", "/operator/v1/config/auth/tests/t1", None),
        ]
    }

    #[tokio::test]
    async fn refusal_families_require_operator_auth_and_return_structured_501() {
        let state = test_state().await;
        let token = admin_session(&state).await;
        for (method, path, capability) in refusal_routes() {
            let request = |auth: Option<&str>| {
                if method == "GET" {
                    get_req(path, auth)
                } else {
                    post_req(path, auth, json!({ "dryRun": true }))
                }
            };
            // No bearer: the operator middleware refuses before the handler.
            let (status, body, _) = call(app(&state), request(None)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}: {body}");
            assert_eq!(body["error"], "unauthorized", "{method} {path}");

            // An operator session gets the structured 501 refusal.
            let (status, body, headers) = call(app(&state), request(Some(&token))).await;
            assert_eq!(
                status,
                StatusCode::NOT_IMPLEMENTED,
                "{method} {path}: {body}"
            );
            assert_eq!(headers.get("cache-control").unwrap(), "no-store");
            assert_eq!(headers.get("x-void-operator-api-version").unwrap(), "1");
            match capability {
                Some(capability) => {
                    assert_eq!(
                        body["error"], "platform capability unavailable",
                        "{method} {path}"
                    );
                    assert_eq!(body["capability"], capability, "{method} {path}");
                }
                None => {
                    assert_eq!(body["error"], "capability_unavailable", "{method} {path}");
                    assert!(body.get("capability").is_none(), "{method} {path}");
                }
            }
            assert!(
                body["message"]
                    .as_str()
                    .is_some_and(|message| !message.is_empty()),
                "{method} {path}"
            );
        }
    }

    #[tokio::test]
    async fn zero_trust_operator_routes_map_project_protection() {
        let state = test_state().await;
        let token = admin_session(&state).await;
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('p1', 'proj-one', 'Proj One', 'proj-one', 'g', 'b', ?, ?)",
        )
        .bind(now_iso())
        .bind(now_iso())
        .execute(&state.pool)
        .await
        .expect("app row");

        let (status, body, headers) = call(
            app(&state),
            get_req("/operator/v1/zero-trust", Some(&token)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers.get("cache-control").unwrap(), "no-store");
        assert_eq!(headers.get("x-void-operator-api-version").unwrap(), "1");
        assert_eq!(body["configuration"]["status"], "ready");
        assert_eq!(body["configuration"]["provider"], "noite-id");
        assert_eq!(body["counts"]["protected"], 0);
        assert_eq!(body["counts"]["public"], 1);

        let (status, body, _) = call(
            app(&state),
            get_req("/operator/v1/zero-trust/public-requests", Some(&token)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["requests"], json!([]));
        assert_eq!(body["total"], 0);

        // Cloudflare Access configuration is honestly refused (not a stub).
        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/zero-trust/configure",
                Some(&token),
                json!({"dryRun": true, "apiToken": "x", "identityProviderIds": [], "policyIds": []}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_zero_trust_configuration");
        let (status, body, _) = call(
            app(&state),
            post_req("/operator/v1/zero-trust/disable", Some(&token), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Project overrides work through the CLI's preview/apply shape.
        let (status, body, _) = call(
            app(&state),
            get_req("/operator/v1/zero-trust/projects/p1", Some(&token)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["project"]["effective_protected"], false);
        assert_eq!(body["project"]["state"], "public");

        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/zero-trust/projects/p1",
                Some(&token),
                json!({"protected": true, "dryRun": true}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["dryRun"], true);
        assert_eq!(body["action"], "zeroTrust.project.set");
        assert_eq!(body["target"]["protected"], true);
        // A dry run changed nothing.
        let (_, after_dry, _) = call(
            app(&state),
            get_req("/operator/v1/zero-trust/projects/p1", Some(&token)),
        )
        .await;
        assert_eq!(after_dry["project"]["effective_protected"], false);

        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/zero-trust/projects/p1",
                Some(&token),
                json!({"protected": true}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["project"]["effective_protected"], true);
        assert_eq!(body["project"]["state"], "protected");
        assert_eq!(body["project"]["audience"], "p1");

        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/zero-trust/projects/p1/reconcile",
                Some(&token),
                json!({"dryRun": true}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["dryRun"], true);
        assert_eq!(body["action"], "zeroTrust.project.reconcile");

        let (status, body, _) = call(
            app(&state),
            post_req("/operator/v1/zero-trust/reconcile", Some(&token), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], true);
        assert_eq!(body["configuration"]["status"], "ready");
    }

    #[tokio::test]
    async fn zero_trust_operator_project_set_reports_failed_push() {
        let mut state = test_state().await;
        let token = admin_session(&state).await;
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('p1', 'proj-one', 'Proj One', 'proj-one', 'g', 'b', ?, ?)",
        )
        .bind(now_iso())
        .bind(now_iso())
        .execute(&state.pool)
        .await
        .expect("app row");
        let mut cfg = (*state.config).clone();
        cfg.caddy_admin_url = "http://127.0.0.1:1".into();
        cfg.routes_path = format!("{}/routes-fail.json", cfg.work_dir);
        state.config = std::sync::Arc::new(cfg);

        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/zero-trust/projects/p1",
                Some(&token),
                json!({"protected": true}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["error"], "internal_error");
        assert_eq!(
            body["message"],
            "The operator request failed. Inspect platform events before retrying a mutation."
        );
        assert!(
            crate::protection::get(&state.pool, "p1")
                .await
                .unwrap()
                .protected
        );

        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/zero-trust/projects/p1/reconcile",
                Some(&token),
                json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["error"], "internal_error");
    }

    #[tokio::test]
    async fn extras_refuse_unexchanged_and_demoted_operator_credentials() {
        let state = test_state().await;
        seed_principal(&state, "admin", "operator", "root").await;
        seed_entitlement(&state, "admin", vec![Scope::InstanceAdmin]).await;
        let api_token = mint_grant(
            &state,
            "admin",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        // A raw API session bearer is not an operator token.
        let (status, body, _) = call(
            app(&state),
            get_req("/operator/v1/config/plans", Some(&api_token)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "unauthorized");

        // A non-admin principal cannot even exchange a session.
        seed_principal(&state, "member", "operator", "member").await;
        let member_token = mint_grant(
            &state,
            "member",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let (status, body, _) = call(
            app(&state),
            post_req("/operator/v1/session", Some(&member_token), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "forbidden");

        let token = {
            let (status, body, _) = call(
                app(&state),
                post_req("/operator/v1/session", Some(&api_token), json!({})),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["token"].as_str().expect("token").to_string()
        };
        // Revoking admin standing invalidates the extra-family routes too.
        let entitlement_id: String = sqlx::query_scalar(
            "SELECT id FROM entitlement WHERE principal_id = 'admin' AND revoked_at IS NULL LIMIT 1",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap();
        let mut conn = state.pool.acquire().await.unwrap();
        authority::revoke_grant_match(&mut conn, &entitlement_id)
            .await
            .expect("revoke standing");
        drop(conn);
        let (status, body, _) = call(
            app(&state),
            get_req("/operator/v1/invitations", Some(&token)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "forbidden");
        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/config/auth/initialize",
                Some(&token),
                json!({ "dryRun": true }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn invitations_send_list_revoke_adapter() {
        let state = test_state().await;
        let token = admin_session(&state).await;

        let (status, body, _) = call(
            app(&state),
            get_req("/operator/v1/invitations", Some(&token)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["invitations"], json!([]));
        assert_eq!(body["page"], 1);
        assert_eq!(body["limit"], 20);
        assert_eq!(body["total"], 0);
        assert_eq!(body["totalPages"], 1);

        // Validation matches upstream's envelopes.
        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/invitations/send",
                Some(&token),
                json!({ "emails": "alice@example.com", "dryRun": true }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "emails must be an array of strings.");
        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/invitations/send",
                Some(&token),
                json!({ "emails": ["not-an-email"], "dryRun": true }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["message"],
            "Invalid email address list; supply between 1 and 100 email addresses."
        );
        let too_many: Vec<String> = (0..101).map(|i| format!("user{i}@example.com")).collect();
        let (status, _, _) = call(
            app(&state),
            post_req(
                "/operator/v1/invitations/send",
                Some(&token),
                json!({ "emails": too_many, "dryRun": true }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Preview touches nothing.
        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/invitations/send",
                Some(&token),
                json!({
                    "emails": ["Alice@Example.com", " alice@example.com ", "bob@example.com"],
                    "dryRun": true,
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["dryRun"], true);
        assert_eq!(body["action"], "invitation.send");
        assert_eq!(
            body["target"],
            json!({ "emails": ["alice@example.com", "bob@example.com"] })
        );
        assert_eq!(body["emailDelivery"], "unavailable");
        assert_eq!(body["addsSignupAccess"], true);
        let invite_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM auth_token WHERE kind = 'invite'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(invite_count, 0);

        // Apply mints real authority invite tokens with the human scope set.
        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/invitations/send",
                Some(&token),
                json!({ "emails": ["alice@example.com", "bob@example.com"] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["action"], "invitation.send");
        assert_eq!(
            body["target"],
            json!({ "emails": ["alice@example.com", "bob@example.com"] })
        );
        let created = body["invitations"].as_array().expect("invitations");
        assert_eq!(created.len(), 2);
        assert_eq!(created[0]["email"], "alice@example.com");
        assert_eq!(created[0]["status"], "pending");
        assert_eq!(created[0]["email_delivery_status"], "unavailable");
        assert_eq!(created[0]["invited_by"], "admin");
        assert_eq!(created[0]["invited_by_login"], "root");
        let invite_url = created[0]["invite_url"].as_str().expect("invite url");
        assert!(invite_url.contains("/auth/redeem#ni_"), "{invite_url}");
        assert_eq!(
            body["emailDelivery"],
            json!([
                { "email": "alice@example.com", "status": "unavailable" },
                { "email": "bob@example.com", "status": "unavailable" }
            ])
        );
        assert_eq!(
            body["warnings"][0],
            "Email unavailable: alice@example.com. Signup access was granted."
        );
        let stored: Vec<(String, String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT label, kind, resource_type, scopes, principal_id FROM auth_token \
             WHERE kind = 'invite' ORDER BY label ASC",
        )
        .fetch_all(&state.pool)
        .await
        .unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].0, "alice@example.com");
        assert_eq!(stored[0].2, "instance");
        assert_eq!(authority::parse_scopes(&stored[0].3), HUMAN_SCOPES.to_vec());
        assert!(!stored[0].3.contains("instance:admin"), "{}", stored[0].3);
        assert!(stored[0].4.is_none());
        let send_target: String = sqlx::query_scalar(
            "SELECT target FROM void_operator_event \
             WHERE action = 'invitations/send' AND status = 'success' LIMIT 1",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(
            send_target,
            json!({ "emails": ["alice@example.com", "bob@example.com"] }).to_string()
        );
        let alice_id = created[0]["id"].as_str().unwrap().to_string();

        // Listing shows the created invitations and their inviter.
        let (status, body, _) = call(
            app(&state),
            get_req("/operator/v1/invitations", Some(&token)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 2);
        assert_eq!(body["totalPages"], 1);
        let listed = body["invitations"].as_array().expect("list");
        assert_eq!(listed.len(), 2);
        let alice = listed
            .iter()
            .find(|item| item["id"] == alice_id.as_str())
            .expect("alice listed");
        assert_eq!(alice["email"], "alice@example.com");
        assert_eq!(alice["status"], "pending");
        assert_eq!(alice["invited_by"], "admin");
        assert_eq!(alice["invited_by_login"], "root");
        assert_eq!(alice["email_delivery_status"], "unavailable");
        assert!(alice["expires_at"].as_str().is_some());
        assert!(alice["created_at"].as_str().is_some());

        // Pagination honours page/limit and validates the query shape.
        let (status, body, _) = call(
            app(&state),
            get_req("/operator/v1/invitations?limit=1&page=2", Some(&token)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["invitations"].as_array().unwrap().len(), 1);
        assert_eq!(body["total"], 2);
        assert_eq!(body["totalPages"], 2);
        let (status, body, _) = call(
            app(&state),
            get_req("/operator/v1/invitations?page=0", Some(&token)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_argument");

        // A pending invitation for the same email refuses a second send.
        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/invitations/send",
                Some(&token),
                json!({ "emails": ["alice@example.com"] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["message"],
            "A pending invitation already exists for one of these emails."
        );

        // Revoke preview touches nothing; apply consumes the token and audits.
        let (status, body, _) = call(
            app(&state),
            post_req(
                &format!("/operator/v1/invitations/{alice_id}/revoke"),
                Some(&token),
                json!({ "dryRun": true }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["dryRun"], true);
        assert_eq!(body["action"], "invitation.revoke");
        assert_eq!(
            body["target"],
            json!({ "id": alice_id, "email": "alice@example.com" })
        );
        assert_eq!(body["removesSignupEntries"], 0);
        let consumed: Option<String> =
            sqlx::query_scalar("SELECT consumed_at FROM auth_token WHERE id = ?")
                .bind(&alice_id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert!(consumed.is_none());

        let (status, body, _) = call(
            app(&state),
            post_req(
                &format!("/operator/v1/invitations/{alice_id}/revoke"),
                Some(&token),
                json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["action"], "invitation.revoke");
        assert_eq!(body["revoked"], true);
        let consumed: Option<String> =
            sqlx::query_scalar("SELECT consumed_at FROM auth_token WHERE id = ?")
                .bind(&alice_id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert!(consumed.is_some());
        let revoke_audit: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log \
             WHERE action = 'operator.invitation.revoke' AND target_id = ? AND outcome = 'ok'",
        )
        .bind(&alice_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(revoke_audit, 1);
        let send_audit: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'operator.invitation.send'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(send_audit, 2);
        let events: Vec<String> = sqlx::query_scalar(
            "SELECT target FROM void_operator_event \
             WHERE action LIKE 'invitations/%/revoke' AND status = 'success'",
        )
        .fetch_all(&state.pool)
        .await
        .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0], json!({ "invitationId": &alice_id }).to_string());

        // A second revoke conflicts; an unknown id is 404.
        let (status, body, _) = call(
            app(&state),
            post_req(
                &format!("/operator/v1/invitations/{alice_id}/revoke"),
                Some(&token),
                json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["message"], "Invitation is not pending.");
        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/invitations/missing/revoke",
                Some(&token),
                json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "Invitation not found.");

        // Revoked invitations remain listed with their revoker.
        let (status, body, _) = call(
            app(&state),
            get_req("/operator/v1/invitations", Some(&token)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let alice = body["invitations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == alice_id.as_str())
            .expect("alice listed after revoke");
        assert_eq!(alice["status"], "revoked");
        assert_eq!(alice["revoked_by"], "admin");
        assert_eq!(alice["revoked_by_login"], "root");
        assert!(alice["revoked_at"].as_str().is_some());

        // Consumed without our revoke marker reads accepted; expired reads expired.
        let bob_id: String =
            sqlx::query_scalar("SELECT id FROM auth_token WHERE label = 'bob@example.com'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        sqlx::query("UPDATE auth_token SET consumed_at = ? WHERE id = ?")
            .bind(now_iso())
            .bind(&bob_id)
            .execute(&state.pool)
            .await
            .unwrap();
        let (carol_id, _) = authority::mint_token(
            &state.pool,
            authority::TokenKind::Invite,
            None,
            &[Scope::ProjectRead],
            Some(&Resource::Instance),
            authority::INVITE_TTL_SECS,
            "carol@example.com",
        )
        .await
        .unwrap();
        sqlx::query("UPDATE auth_token SET expires_at = '2000-01-01T00:00:00+00:00' WHERE id = ?")
            .bind(&carol_id)
            .execute(&state.pool)
            .await
            .unwrap();
        seed_principal(&state, "v2admin", "operator", "v2root").await;
        let (erin_id, _) = authority::mint_token(
            &state.pool,
            authority::TokenKind::Invite,
            None,
            &[Scope::ProjectRead],
            Some(&Resource::Instance),
            authority::INVITE_TTL_SECS,
            "erin@example.com",
        )
        .await
        .unwrap();
        authority::write_audit(
            &state.pool,
            &AuditEntry {
                actor_id: "v2admin".to_string(),
                grant_id: "g_v2".to_string(),
                action: "invite.create".to_string(),
                project_id: None,
                target_id: Some(erin_id.clone()),
                sha: None,
                scopes: vec![Scope::ProjectRead],
                outcome: "ok".to_string(),
            },
        )
        .await
        .unwrap();
        let (dave_id, _) = authority::mint_token(
            &state.pool,
            authority::TokenKind::Invite,
            None,
            &[Scope::ProjectRead],
            Some(&Resource::Instance),
            authority::INVITE_TTL_SECS,
            "dave@example.com",
        )
        .await
        .unwrap();
        sqlx::query("UPDATE auth_token SET consumed_at = ? WHERE id = ?")
            .bind(now_iso())
            .bind(&dave_id)
            .execute(&state.pool)
            .await
            .unwrap();
        authority::write_audit(
            &state.pool,
            &AuditEntry {
                actor_id: "v2admin".to_string(),
                grant_id: "g_v2".to_string(),
                action: "invite.revoke".to_string(),
                project_id: None,
                target_id: Some(dave_id.clone()),
                sha: None,
                scopes: vec![Scope::ProjectRead],
                outcome: "ok".to_string(),
            },
        )
        .await
        .unwrap();
        let (status, body, _) = call(
            app(&state),
            get_req("/operator/v1/invitations", Some(&token)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let listed = body["invitations"].as_array().unwrap();
        let bob = listed
            .iter()
            .find(|item| item["id"] == bob_id.as_str())
            .expect("bob listed");
        assert_eq!(bob["status"], "accepted");
        assert!(bob["accepted_at"].as_str().is_some());
        let carol = listed
            .iter()
            .find(|item| item["id"] == carol_id.as_str())
            .expect("carol listed");
        assert_eq!(carol["status"], "expired");
        let dave = listed
            .iter()
            .find(|item| item["id"] == dave_id.as_str())
            .expect("dave listed");
        assert_eq!(dave["status"], "revoked");
        assert_eq!(dave["revoked_by"], "v2admin");
        let erin = listed
            .iter()
            .find(|item| item["id"] == erin_id.as_str())
            .expect("erin listed");
        assert_eq!(erin["status"], "pending");
        assert_eq!(erin["invited_by"], "v2admin");
        assert_eq!(erin["invited_by_login"], "v2root");

        // An expired invitation is not pending: revoke returns 409 and does not
        // flip it to revoked.
        let (status, body, _) = call(
            app(&state),
            post_req(
                &format!("/operator/v1/invitations/{carol_id}/revoke"),
                Some(&token),
                json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["message"], "Invitation is not pending.");
        let consumed: Option<String> =
            sqlx::query_scalar("SELECT consumed_at FROM auth_token WHERE id = ?")
                .bind(&carol_id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert!(consumed.is_none());
    }

    #[tokio::test]
    async fn invitation_routes_require_operator_auth_and_deny_non_admins() {
        let state = test_state().await;
        let (status, body, _) = call(app(&state), get_req("/operator/v1/invitations", None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, body, _) = call(
            app(&state),
            post_req(
                "/operator/v1/invitations/send",
                None,
                json!({ "emails": ["alice@example.com"] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, body, _) = call(
            app(&state),
            post_req("/operator/v1/invitations/inv1/revoke", None, json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        // A non-admin login grant cannot exchange for an operator token.
        seed_principal(&state, "plain", "operator", "plain").await;
        let plain = mint_grant(
            &state,
            "plain",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let (status, body, _) = call(
            app(&state),
            post_req("/operator/v1/session", Some(&plain), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
}
