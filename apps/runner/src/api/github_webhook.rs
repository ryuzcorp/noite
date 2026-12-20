//! GitHub App webhook receiver (stack spec §6.1): verify, dedupe, persist, wake.
//!
//! This module owns the wire and the durable delivery log. It mints no
//! installation tokens and performs no remote credential exchange — that
//! belongs to the reconciler slice, which reads the hints persisted here.
//!
//! Mount + SQL contract for the parent (boot owns config and routes):
//! - Add `pub mod github_webhook;` to `api.rs` and merge
//!   `github_webhook::router(secret, waker)` **outside**
//!   `auth::require_bearer` (same posture as `farol_ingest`): GitHub signs
//!   with the webhook secret, not a runner bearer.
//! - Build `WebhookSecret` from the configured webhook secret (config/env in
//!   the parent — this module never reads env) and keep one `ReconcileWaker`
//!   for the reconciler loop.
//! - Apply `schema.github.sql` at boot next to `schema.sql` (idempotent
//!   CREATEs; `ensure_schema` does it on any pool).
//!
//! Reconcile consumer contract (`crate::fleet::reconcile::run_forever`, spawned at
//! boot):
//! - Boot: call `requeue_claims` (crash recovery for rows orphaned between
//!   claim and mark), then drain `claim_pending` before serving.
//! - Tick: every 60 s AND on `ReconcileWaker` change. `claim_pending(BATCH)`
//!   atomically claims a batch, then for each delivery resolve the CURRENT
//!   tip through the GitHub API (minting a short-lived installation token
//!   there) and finish with `mark_reconciled`. Polling is authoritative:
//!   duplicate or reordered deliveries converge on the same observed tip.
//! - Never deploy a push SHA from a webhook body and never check anything
//!   out from it: `installation_id` / `repository_id` are reconcile hints
//!   that locate the project binding, nothing more.

use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use bytes::Bytes;
use hmac::{Hmac, KeyInit, Mac};
use serde::Serialize;
use sha2::Sha256;
use sqlx::SqlitePool;
use tokio::sync::watch;

use crate::fleet::reconcile;
use crate::service::github_sync;
use crate::AppState;

/// Largest webhook body the runner buffers: push events carry up to 20
/// commits plus head/base metadata, which stays far below this; anything
/// larger is a 413 before any HMAC or JSON work.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// How many deliveries one reconciler pass claims at most.
pub const CLAIM_BATCH: i64 = 32;

/// Longest accepted `X-GitHub-Delivery` value (GitHub sends UUIDs).
const MAX_DELIVERY_LEN: usize = 128;

/// Longest accepted `X-GitHub-Event` value (`push`, `pull_request`, …).
const MAX_EVENT_LEN: usize = 64;

/// The delivery-log shape for fresh databases and tests. The parent applies
/// it at boot; statements are idempotent CREATEs.
pub const DELIVERY_SCHEMA: &str = include_str!("../../schema.github.sql");

/// Apply [`DELIVERY_SCHEMA`] on a pool. Idempotent; safe to run on every boot
/// next to `schema.sql`.
pub async fn ensure_schema(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    sqlx::Executor::execute(&mut *conn, sqlx::raw_sql(DELIVERY_SCHEMA)).await?;
    Ok(())
}

/// The configured GitHub webhook secret, injected by the parent through
/// [`router`]. An empty secret refuses every delivery (an HMAC under an empty
/// key proves nothing), so a misconfigured install fails closed with a
/// warning instead of accepting unsigned webhooks.
#[derive(Clone, Debug)]
pub struct WebhookSecret(Arc<[u8]>);

impl WebhookSecret {
    pub fn new(secret: Vec<u8>) -> Self {
        Self(secret.into())
    }

    pub fn is_configured(&self) -> bool {
        !self.0.is_empty()
    }
}

/// Best-effort wake for the reconciler loop. The durable pending set is
/// `reconciled_at IS NULL` in SQLite (drained on every tick and on boot), so
/// a dropped wake only delays work until the next poll — it can never lose a
/// webhook.
#[derive(Clone, Debug)]
pub struct ReconcileWaker {
    tx: watch::Sender<u64>,
}

impl ReconcileWaker {
    pub fn new() -> (Self, watch::Receiver<u64>) {
        let (tx, rx) = watch::channel(0);
        (Self { tx }, rx)
    }

    pub fn wake(&self) {
        self.tx.send_modify(|n| *n = n.wrapping_add(1));
    }
}

/// Self-contained webhook routes. Handlers read the pool from `AppState` and
/// the secret + waker from `Extension` layers installed here, so the parent
/// only passes owned values — no env reads, no `AppState` changes.
pub fn router(secret: WebhookSecret, waker: ReconcileWaker) -> Router<AppState> {
    if !secret.is_configured() {
        tracing::warn!(
            "github webhook secret is empty: every delivery will be refused until configured"
        );
    }
    Router::new()
        .route("/webhooks/github", post(handle))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(Extension(secret))
        .layer(Extension(waker))
}

/// What an accepted delivery answers: GitHub retries anything else, so a
/// persisted duplicate still answers 200 with `deduplicated: true` rather
/// than an error that would multiply retries.
#[derive(Debug, Serialize)]
struct Accepted {
    accepted: bool,
    deduplicated: bool,
}

/// The outcome of [`accept`], before HTTP mapping. Kept separate from the
/// handler so tests exercise the full decision chain on a bare pool.
#[derive(Debug, PartialEq, Eq)]
pub enum Accept {
    Accepted {
        deduplicated: bool,
    },
    Rejected {
        status: StatusCode,
        message: &'static str,
    },
}

/// Verify `X-Hub-Signature-256` (`sha256=<hex>`) over the raw body with a
/// constant-time comparison. False for a missing, malformed, or wrong
/// signature — and always false when no secret is configured.
pub fn verify_signature(secret: &[u8], body: &[u8], header: Option<&str>) -> bool {
    if secret.is_empty() {
        return false;
    }
    let Some(hex) = header.and_then(|h| h.strip_prefix("sha256=")) else {
        return false;
    };
    let Ok(expected) = decode_sha256_hex(hex) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else {
        return false;
    };
    mac.update(body);
    let got = mac.finalize().into_bytes();
    constant_time_eq::constant_time_eq(&got[..], &expected[..])
}

fn decode_sha256_hex(hex: &str) -> Result<[u8; 32], ()> {
    if hex.len() != 64 {
        return Err(());
    }
    let mut out = [0u8; 32];
    for (i, chunk) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let hi = hex_val(chunk[0]).ok_or(())?;
        let lo = hex_val(chunk[1]).ok_or(())?;
        out[i] = hi << 4 | lo;
    }
    Ok(out)
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn valid_delivery_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_DELIVERY_LEN
        && raw
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c == b'.')
}

fn valid_event(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_EVENT_LEN
        && raw
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c == b'-')
}

/// Immutable reconcile hints from a webhook body: numeric GitHub
/// (`installation.id`, `repository.id`) or absent. Anything else —
/// negatives, strings, floats — decodes to `None`: hints only locate the
/// project binding, so a malformed hint must not refuse the delivery. Push
/// SHAs (`after`, `head_commit.id`, …) are deliberately never read here.
fn extract_hints(body: &serde_json::Value) -> (Option<i64>, Option<i64>) {
    let installation_id = body
        .get("installation")
        .and_then(|v| v.get("id"))
        .and_then(serde_json::Value::as_i64)
        .filter(|id| *id >= 0);
    let repository_id = body
        .get("repository")
        .and_then(|v| v.get("id"))
        .and_then(serde_json::Value::as_i64)
        .filter(|id| *id >= 0);
    (installation_id, repository_id)
}

/// The full receive decision on a bare pool: bounds, HMAC, JSON, then the
/// atomic dedup insert. Every accepted delivery is a persisted row before
/// this returns — there is no accept without reconciliation work stored.
pub async fn accept(
    pool: &SqlitePool,
    secret: &[u8],
    delivery: Option<&str>,
    event: Option<&str>,
    signature: Option<&str>,
    body: &[u8],
) -> Accept {
    if secret.is_empty() {
        return Accept::Rejected {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "github webhooks are not configured",
        };
    }
    let Some(delivery) = delivery.filter(|d| valid_delivery_id(d)) else {
        return Accept::Rejected {
            status: StatusCode::BAD_REQUEST,
            message: "missing or invalid X-GitHub-Delivery",
        };
    };
    let Some(event) = event.filter(|e| valid_event(e)) else {
        return Accept::Rejected {
            status: StatusCode::BAD_REQUEST,
            message: "missing or invalid X-GitHub-Event",
        };
    };
    if body.len() > MAX_BODY_BYTES {
        return Accept::Rejected {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            message: "webhook body exceeds limit",
        };
    }
    if !verify_signature(secret, body, signature) {
        return Accept::Rejected {
            status: StatusCode::UNAUTHORIZED,
            message: "invalid webhook signature",
        };
    }
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Accept::Rejected {
            status: StatusCode::BAD_REQUEST,
            message: "webhook body is not valid JSON",
        };
    };
    let (installation_id, repository_id) = extract_hints(&json);
    match record_delivery(pool, delivery, event, installation_id, repository_id).await {
        Ok(inserted) => Accept::Accepted {
            deduplicated: !inserted,
        },
        Err(e) => {
            tracing::error!("github delivery store unavailable: {e:#}");
            Accept::Rejected {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: "delivery store unavailable",
            }
        }
    }
}

/// Atomically record a delivery. `INSERT OR IGNORE` on the delivery-id
/// primary key is the dedup: true when this delivery is new, false when it
/// is a retry, a duplicate, or an older change arriving out of order (each
/// distinct delivery still gets its own row — only the exact same delivery
/// id collapses).
pub async fn record_delivery(
    pool: &SqlitePool,
    delivery_id: &str,
    event: &str,
    installation_id: Option<i64>,
    repository_id: Option<i64>,
) -> Result<bool, sqlx::Error> {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let done = sqlx::query(
        "INSERT OR IGNORE INTO github_delivery
         (delivery_id, event, installation_id, repository_id, received_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(event)
    .bind(installation_id)
    .bind(repository_id)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Deliveries still owed reconciliation (`reconciled_at IS NULL`,
/// claimed or not).
pub async fn pending_count(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    let (n,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM github_delivery WHERE reconciled_at IS NULL")
            .fetch_one(pool)
            .await?;
    Ok(n)
}

/// Atomically claim up to `limit` unreconciled deliveries, oldest first. One
/// statement (`UPDATE ... RETURNING`), so two racing reconciler passes can
/// never claim the same delivery.
pub async fn claim_pending(pool: &SqlitePool, limit: i64) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "UPDATE github_delivery SET claimed = 1 WHERE delivery_id IN (
           SELECT delivery_id FROM github_delivery
           WHERE reconciled_at IS NULL AND claimed = 0
           ORDER BY received_at ASC, delivery_id ASC LIMIT ?
         ) RETURNING delivery_id",
    )
    .bind(limit.max(1))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|row| row.0).collect())
}

/// One claimed delivery's reconcile hints, for grouping: the immutable
/// (`installation_id`, `repository_id`) pair that locates the project
/// binding, plus when it arrived (mirror-lag accounting). Push SHAs are
/// never stored and therefore never readable here — the loop resolves the
/// current tip through the GitHub API instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryHint {
    pub delivery_id: String,
    pub installation_id: Option<i64>,
    pub repository_id: Option<i64>,
    pub received_at: String,
}

/// Read back the hints for claimed delivery ids. Empty in, empty out (no
/// `IN ()` query); unknown ids are skipped, so a concurrent cleanup can
/// never fail a batch.
pub async fn delivery_hints(
    pool: &SqlitePool,
    ids: &[String],
) -> Result<Vec<DeliveryHint>, sqlx::Error> {
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let row: Option<(String, Option<i64>, Option<i64>, String)> = sqlx::query_as(
            "SELECT delivery_id, installation_id, repository_id, received_at \
             FROM github_delivery WHERE delivery_id = ?",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        if let Some((delivery_id, installation_id, repository_id, received_at)) = row {
            out.push(DeliveryHint {
                delivery_id,
                installation_id,
                repository_id,
                received_at,
            });
        }
    }
    out.sort_by(|a, b| {
        a.received_at
            .cmp(&b.received_at)
            .then_with(|| a.delivery_id.cmp(&b.delivery_id))
    });
    Ok(out)
}

/// Mark claimed deliveries reconciled. Idempotent: already-marked rows are
/// left alone and not counted.
pub async fn mark_reconciled(pool: &SqlitePool, ids: &[String]) -> Result<u64, sqlx::Error> {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut marked = 0u64;
    for id in ids {
        let done = sqlx::query(
            "UPDATE github_delivery SET reconciled_at = ? \
             WHERE delivery_id = ? AND reconciled_at IS NULL",
        )
        .bind(&now)
        .bind(id)
        .execute(pool)
        .await?;
        marked += done.rows_affected();
    }
    Ok(marked)
}

/// Reset claims orphaned by a crash between `claim_pending` and
/// `mark_reconciled`. The loop runs this once at boot before draining, so
/// a crash can delay reconciliation but never strand it. Returns how many
/// rows were requeued.
pub async fn requeue_claims(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE github_delivery SET claimed = 0 \
         WHERE reconciled_at IS NULL AND claimed != 0",
    )
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

/// A `pull_request` event worth acting on: routing only, never authority.
/// `branch` + `pr_number` locate the branch target and its PR metadata; the
/// tip itself always comes from the GitHub API at trigger time, never from
/// the body. `None` for anything else (pushes, unknown actions, fork-shaped
/// payloads that fail branch validation).
#[derive(Debug, Clone, PartialEq, Eq)]
struct PrDispatch {
    close: bool,
    branch: String,
    pr_number: i64,
}

/// Parse the routing fields of a `pull_request` webhook body. Pure, so tests
/// pin the mapping without a pool: `opened`/`reopened`/`synchronize`
/// trigger the branch target, `closed` detaches the PR metadata, and
/// anything else (including an unusable branch name) dispatches nowhere.
fn parse_pr_dispatch(body: &serde_json::Value) -> Option<PrDispatch> {
    let action = body.get("action")?.as_str()?;
    let close = match action {
        "opened" | "reopened" | "synchronize" => false,
        "closed" => true,
        _ => return None,
    };
    let pr = body.get("pull_request")?;
    let pr_number = pr.get("number")?.as_i64()?;
    if pr_number <= 0 {
        return None;
    }
    let branch = pr.get("head")?.get("ref")?.as_str()?;
    reconcile::branch_source_ref(branch)?;
    Some(PrDispatch {
        close,
        branch: branch.to_string(),
        pr_number,
    })
}

/// Run one parsed PR dispatch: locate the project from the delivery hints,
/// then trigger or detach through `service::github_sync`. Fire-and-forget
/// from the request path (the delivery is already durable, and the 60 s
/// poll converges tips anyway): every outcome — advanced, coalesced, held
/// pin, parked pointer, or a failed trigger — is a log line, never a
/// panic and never a second HTTP response.
async fn run_pr_dispatch(
    state: AppState,
    dispatch: PrDispatch,
    installation_id: Option<i64>,
    repository_id: Option<i64>,
) {
    let (Some(installation_id), Some(repository_id)) = (installation_id, repository_id) else {
        tracing::info!(
            branch = %dispatch.branch,
            pr_number = dispatch.pr_number,
            "pull_request event without repository hints; nothing to trigger"
        );
        return;
    };
    let binding = match reconcile::binding_for_repo(&state.pool, installation_id, repository_id)
        .await
    {
        Ok(binding) => binding,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "project binding read failed; PR trigger dropped");
            return;
        }
    };
    let Some(binding) = binding else {
        tracing::info!(
            installation_id,
            repository_id,
            "pull_request event for an unbound repository; marking reconciled without a trigger"
        );
        return;
    };
    let app_id = binding.app_id;
    if dispatch.close {
        let before = reconcile::pr_for_branch(&state.pool, &app_id, &dispatch.branch)
            .await
            .ok()
            .flatten()
            .map(|meta| meta.pr_number);
        match github_sync::pr_closed(&state, &app_id, &dispatch.branch).await {
            Ok(detached) => tracing::info!(
                app_id = %app_id,
                branch = %dispatch.branch,
                pr_number = before.unwrap_or(dispatch.pr_number),
                detached,
                "PR closed; metadata detached, branch target kept"
            ),
            Err(e) => tracing::warn!(
                app_id = %app_id,
                branch = %dispatch.branch,
                error = %format!("{e:#}"),
                "PR-close detach failed; next delivery retries"
            ),
        }
        return;
    }
    match github_sync::pr_opened(&state, &app_id, &dispatch.branch, dispatch.pr_number).await {
        Ok(outcome) => {
            tracing::info!(
                app_id = %app_id,
                branch = %dispatch.branch,
                pr_number = dispatch.pr_number,
                outcome = ?outcome,
                "PR trigger outcome"
            );
            if matches!(
                outcome,
                reconcile::PrTriggerOutcome::Advanced { .. }
                    | reconcile::PrTriggerOutcome::Coalesced { .. }
            ) {
                refresh_sticky_comment(&state, &app_id, &dispatch.branch, dispatch.pr_number).await;
            }
        }
        Err(e) => tracing::warn!(
            app_id = %app_id,
            branch = %dispatch.branch,
            error = %format!("{e:#}"),
            "PR trigger failed; the reconcile poll converges the tip, next delivery retries the metadata"
        ),
    }
}

/// Follow-up to a successful PR trigger: refresh the one sticky comment to
/// the committed preview state. A comment outage never fails the trigger —
/// it is a warning, and the next event re-converges the comment.
async fn refresh_sticky_comment(state: &AppState, app_id: &str, branch: &str, pr_number: i64) {
    let master = match state.config.require_master_key() {
        Ok(master) => master,
        Err(e) => {
            tracing::info!(
                app_id = %app_id,
                pointer = %format!("{e:#}"),
                "sticky PR comment parked; trigger already advanced the target"
            );
            return;
        }
    };
    match reconcile::sync_pr_comment(
        &state.pool,
        &state.config,
        master,
        app_id,
        branch,
        pr_number,
    )
    .await
    {
        Ok(outcome) => tracing::info!(
            app_id = %app_id,
            branch = %branch,
            outcome = ?outcome,
            "sticky PR comment outcome"
        ),
        Err(e) => tracing::warn!(
            app_id = %app_id,
            branch = %branch,
            error = %format!("{e:#}"),
            "sticky PR comment refresh failed; next event retries"
        ),
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

async fn handle(
    State(state): State<AppState>,
    Extension(secret): Extension<WebhookSecret>,
    Extension(waker): Extension<ReconcileWaker>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let is_pull_request = header_str(&headers, "x-github-event") == Some("pull_request");
    let outcome = accept(
        &state.pool,
        &secret.0,
        header_str(&headers, "x-github-delivery"),
        header_str(&headers, "x-github-event"),
        header_str(&headers, "x-hub-signature-256"),
        &body,
    )
    .await;
    match outcome {
        Accept::Accepted { deduplicated } => {
            // Every accepted delivery — first sight or retry — wakes the
            // loop: the wake is coalesced and the pending set is the durable
            // truth, so a redundant wake is a cheap no-op poll.
            waker.wake();
            // PR triggers run beside the loop, never in it: the loop only
            // advances existing targets to API tips, while open/synchronize
            // creates the branch target (to the API-resolved tip, never the
            // body SHA) and close detaches the PR metadata. Spawned, so a
            // slow GitHub API call never holds the webhook 200.
            if is_pull_request {
                if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&body) {
                    if let Some(dispatch) = parse_pr_dispatch(&json) {
                        let (installation_id, repository_id) = extract_hints(&json);
                        tokio::spawn(run_pr_dispatch(
                            state.clone(),
                            dispatch,
                            installation_id,
                            repository_id,
                        ));
                    } else if let Some(tip) = crate::git::mirror::parse_fork_tip(&json) {
                        // Fork watch (stack spec §6.2, v2.1): fork PRs never
                        // execute, but their tips are watched so the
                        // reconnect pass reconciles them. Fire-and-forget —
                        // the delivery is already durable.
                        let pool = state.pool.clone();
                        tokio::spawn(async move {
                            if let Err(e) = crate::git::mirror::note_fork_tip(
                                &pool,
                                &tip.repo,
                                &tip.refname,
                                &tip.sha,
                            )
                            .await
                            {
                                tracing::warn!(error = %e, "fork tip watch failed");
                            }
                        });
                    }
                }
            }
            (
                StatusCode::OK,
                Json(Accepted {
                    accepted: true,
                    deduplicated,
                }),
            )
                .into_response()
        }
        Accept::Rejected { status, message } => (status, message).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"webhook-secret-for-tests";

    async fn pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory pool");
        ensure_schema(&pool).await.expect("delivery schema");
        pool
    }

    fn sign(secret: &[u8], body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("hmac key");
        mac.update(body);
        let bytes = mac.finalize().into_bytes();
        let mut hex = String::with_capacity(7 + 64);
        hex.push_str("sha256=");
        for b in bytes {
            hex.push_str(&format!("{b:02x}"));
        }
        hex
    }

    fn push_body() -> Vec<u8> {
        serde_json::json!({
            "installation": { "id": 4242 },
            "repository": { "id": 9001, "full_name": "acme/app" },
            "after": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            "head_commit": { "id": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef" },
        })
        .to_string()
        .into_bytes()
    }

    #[tokio::test]
    async fn missing_signature_is_refused_without_storage() {
        let pool = pool().await;
        let body = push_body();
        let out = accept(&pool, SECRET, Some("d-1"), Some("push"), None, &body).await;
        assert_eq!(
            out,
            Accept::Rejected {
                status: StatusCode::UNAUTHORIZED,
                message: "invalid webhook signature",
            }
        );
        assert_eq!(pending_count(&pool).await.expect("count"), 0);
    }

    #[tokio::test]
    async fn wrong_signature_is_refused_without_storage() {
        let pool = pool().await;
        let body = push_body();
        let out = accept(
            &pool,
            SECRET,
            Some("d-1"),
            Some("push"),
            Some(&sign(b"other", &body)),
            &body,
        )
        .await;
        assert_eq!(
            out,
            Accept::Rejected {
                status: StatusCode::UNAUTHORIZED,
                message: "invalid webhook signature",
            }
        );
        assert_eq!(pending_count(&pool).await.expect("count"), 0);
    }

    #[tokio::test]
    async fn malformed_signatures_are_refused() {
        let pool = pool().await;
        let body = push_body();
        for bad in [
            "deadbeef".to_string(),
            "sha256=zz".to_string(),
            "sha256=".to_string(),
            format!("sha256={}", "ab".repeat(31)),
        ] {
            let out = accept(&pool, SECRET, Some("d-1"), Some("push"), Some(&bad), &body).await;
            assert_eq!(
                out,
                Accept::Rejected {
                    status: StatusCode::UNAUTHORIZED,
                    message: "invalid webhook signature",
                },
                "header {bad:?}"
            );
        }
        assert_eq!(pending_count(&pool).await.expect("count"), 0);
    }

    #[tokio::test]
    async fn valid_push_is_accepted_and_pending() {
        let pool = pool().await;
        let body = push_body();
        let sig = sign(SECRET, &body);
        let out = accept(&pool, SECRET, Some("d-1"), Some("push"), Some(&sig), &body).await;
        assert_eq!(
            out,
            Accept::Accepted {
                deduplicated: false
            }
        );
        assert_eq!(pending_count(&pool).await.expect("count"), 1);
        let (event, installation, repository): (String, Option<i64>, Option<i64>) =
            sqlx::query_as(
                "SELECT event, installation_id, repository_id FROM github_delivery WHERE delivery_id = 'd-1'",
            )
            .fetch_one(&pool)
            .await
            .expect("row");
        assert_eq!(event, "push");
        assert_eq!(installation, Some(4242));
        assert_eq!(repository, Some(9001));
    }

    #[tokio::test]
    async fn delivery_replay_dedupes_without_new_work() {
        let pool = pool().await;
        let body = push_body();
        let sig = sign(SECRET, &body);
        let first = accept(&pool, SECRET, Some("d-1"), Some("push"), Some(&sig), &body).await;
        let second = accept(&pool, SECRET, Some("d-1"), Some("push"), Some(&sig), &body).await;
        assert_eq!(
            first,
            Accept::Accepted {
                deduplicated: false
            }
        );
        assert_eq!(second, Accept::Accepted { deduplicated: true });
        assert_eq!(pending_count(&pool).await.expect("count"), 1);
    }

    #[tokio::test]
    async fn older_change_arriving_late_is_its_own_pending_row() {
        let pool = pool().await;
        // Newer change first, older change reordered behind it: both are
        // distinct deliveries, so both persist and the reconciler's poll
        // converges them in arrival order.
        for id in ["d-new", "d-old"] {
            let body = push_body();
            let sig = sign(SECRET, &body);
            let out = accept(&pool, SECRET, Some(id), Some("push"), Some(&sig), &body).await;
            assert_eq!(
                out,
                Accept::Accepted {
                    deduplicated: false
                },
                "id {id}"
            );
        }
        assert_eq!(pending_count(&pool).await.expect("count"), 2);
        let claimed = claim_pending(&pool, CLAIM_BATCH).await.expect("claim");
        assert_eq!(claimed.len(), 2);
        // Second claim sees nothing: no double reconcile work.
        assert!(claim_pending(&pool, CLAIM_BATCH)
            .await
            .expect("reclaim")
            .is_empty());
        assert_eq!(mark_reconciled(&pool, &claimed).await.expect("mark"), 2);
        assert_eq!(pending_count(&pool).await.expect("count"), 0);
        assert!(claim_pending(&pool, CLAIM_BATCH)
            .await
            .expect("empty")
            .is_empty());
    }

    #[tokio::test]
    async fn crash_between_claim_and_mark_is_recoverable() {
        let pool = pool().await;
        let body = push_body();
        let sig = sign(SECRET, &body);
        let out = accept(&pool, SECRET, Some("d-1"), Some("push"), Some(&sig), &body).await;
        assert_eq!(
            out,
            Accept::Accepted {
                deduplicated: false
            }
        );
        assert_eq!(
            claim_pending(&pool, CLAIM_BATCH)
                .await
                .expect("claim")
                .len(),
            1
        );
        // Crash: claimed but never marked. Boot requeues, drain recovers it.
        assert!(claim_pending(&pool, CLAIM_BATCH)
            .await
            .expect("stuck")
            .is_empty());
        assert_eq!(requeue_claims(&pool).await.expect("requeue"), 1);
        let recovered = claim_pending(&pool, CLAIM_BATCH).await.expect("recovered");
        assert_eq!(recovered, vec!["d-1".to_string()]);
        assert_eq!(mark_reconciled(&pool, &recovered).await.expect("mark"), 1);
        // Marking twice is a no-op, never an error.
        assert_eq!(mark_reconciled(&pool, &recovered).await.expect("remark"), 0);
    }

    #[tokio::test]
    async fn oversized_body_is_rejected_before_hmac() {
        let pool = pool().await;
        let body = vec![b'{'; MAX_BODY_BYTES + 1];
        let sig = sign(SECRET, &body);
        let out = accept(&pool, SECRET, Some("d-1"), Some("push"), Some(&sig), &body).await;
        assert_eq!(
            out,
            Accept::Rejected {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                message: "webhook body exceeds limit",
            }
        );
        assert_eq!(pending_count(&pool).await.expect("count"), 0);
    }

    #[tokio::test]
    async fn invalid_json_is_rejected_after_valid_signature() {
        let pool = pool().await;
        let body = b"not json";
        let sig = sign(SECRET, body);
        let out = accept(&pool, SECRET, Some("d-1"), Some("push"), Some(&sig), body).await;
        assert_eq!(
            out,
            Accept::Rejected {
                status: StatusCode::BAD_REQUEST,
                message: "webhook body is not valid JSON",
            }
        );
        assert_eq!(pending_count(&pool).await.expect("count"), 0);
    }

    #[tokio::test]
    async fn bad_delivery_and_event_ids_are_rejected() {
        let pool = pool().await;
        let body = push_body();
        let sig = sign(SECRET, &body);
        for (delivery, event) in [
            (None, Some("push")),
            (Some(""), Some("push")),
            (Some("d 1!"), Some("push")),
            (Some("d-1"), None),
            (Some("d-1"), Some("")),
            (Some("d-1"), Some("push;rm")),
        ] {
            let out = accept(&pool, SECRET, delivery, event, Some(&sig), &body).await;
            assert!(
                matches!(
                    out,
                    Accept::Rejected {
                        status: StatusCode::BAD_REQUEST,
                        ..
                    }
                ),
                "delivery {delivery:?} event {event:?} -> {out:?}"
            );
        }
        assert_eq!(pending_count(&pool).await.expect("count"), 0);
    }

    #[tokio::test]
    async fn unconfigured_secret_refuses_everything_closed() {
        let pool = pool().await;
        let body = push_body();
        let sig = sign(SECRET, &body);
        let out = accept(&pool, b"", Some("d-1"), Some("push"), Some(&sig), &body).await;
        assert_eq!(
            out,
            Accept::Rejected {
                status: StatusCode::SERVICE_UNAVAILABLE,
                message: "github webhooks are not configured",
            }
        );
        assert_eq!(pending_count(&pool).await.expect("count"), 0);
    }

    #[test]
    fn hints_keep_only_immutable_ids() {
        // The push SHA riding in the body is never extracted: hints locate
        // the binding, the poll resolves the tip.
        let (installation, repository) = extract_hints(&serde_json::json!({
            "installation": { "id": 7 },
            "repository": { "id": 9 },
            "after": "abc123",
            "head_commit": { "id": "abc123" },
        }));
        assert_eq!((installation, repository), (Some(7), Some(9)));
        // Negative, string, and float ids are not GitHub ids: hint absent,
        // delivery still accepted (checked in `malformed_hints_do_not_refuse`).
        let (installation, repository) = extract_hints(&serde_json::json!({
            "installation": { "id": -1 },
            "repository": { "id": "9001" },
        }));
        assert_eq!((installation, repository), (None, None));
    }

    #[tokio::test]
    async fn malformed_hints_do_not_refuse_the_delivery() {
        let pool = pool().await;
        let body = serde_json::json!({
            "installation": { "id": -1 },
            "zen": "Keep it logically awesome.",
        })
        .to_string()
        .into_bytes();
        let sig = sign(SECRET, &body);
        let out = accept(
            &pool,
            SECRET,
            Some("ping-1"),
            Some("ping"),
            Some(&sig),
            &body,
        )
        .await;
        assert_eq!(
            out,
            Accept::Accepted {
                deduplicated: false
            }
        );
        let (installation, repository): (Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT installation_id, repository_id FROM github_delivery WHERE delivery_id = 'ping-1'",
        )
        .fetch_one(&pool)
        .await
        .expect("row");
        assert_eq!((installation, repository), (None, None));
    }

    #[test]
    fn waker_coalesces_without_receivers() {
        let (waker, rx) = ReconcileWaker::new();
        // No lost-wakeup panic path when the loop is not listening yet.
        waker.wake();
        waker.wake();
        assert_eq!(*rx.borrow(), 2);
    }

    fn pr_body(action: &str, branch: &str, pr_number: i64) -> serde_json::Value {
        serde_json::json!({
            "action": action,
            "installation": { "id": 4242 },
            "repository": { "id": 9001, "full_name": "acme/app" },
            "pull_request": {
                "number": pr_number,
                "head": { "ref": branch, "sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" },
            },
        })
    }

    #[test]
    fn pr_open_actions_route_to_the_branch_target() {
        for action in ["opened", "reopened", "synchronize"] {
            assert_eq!(
                parse_pr_dispatch(&pr_body(action, "feat", 7)),
                Some(PrDispatch {
                    close: false,
                    branch: "feat".to_string(),
                    pr_number: 7,
                }),
                "action {action}"
            );
        }
    }

    #[test]
    fn pr_closed_detaches() {
        assert_eq!(
            parse_pr_dispatch(&pr_body("closed", "feat", 7)),
            Some(PrDispatch {
                close: true,
                branch: "feat".to_string(),
                pr_number: 7,
            })
        );
    }

    #[test]
    fn pr_dispatch_ignores_non_triggers_and_bad_branches() {
        // Non-trigger actions dispatch nowhere.
        assert_eq!(parse_pr_dispatch(&pr_body("labeled", "feat", 7)), None);
        assert_eq!(
            parse_pr_dispatch(&pr_body("review_requested", "feat", 7)),
            None
        );
        // The body SHA is never authority, but the branch still has to be a
        // usable ref: production, escapes, and blanks dispatch nowhere.
        for branch in ["production", "../evil", "", "feat//x", "-x"] {
            assert_eq!(
                parse_pr_dispatch(&pr_body("opened", branch, 7)),
                None,
                "branch {branch:?}"
            );
        }
        // A missing or non-positive PR number dispatches nowhere.
        let mut no_number = pr_body("opened", "feat", 7);
        no_number
            .get_mut("pull_request")
            .expect("pr")
            .as_object_mut()
            .expect("object")
            .remove("number");
        assert_eq!(parse_pr_dispatch(&no_number), None);
        assert_eq!(parse_pr_dispatch(&pr_body("opened", "feat", 0)), None);
        // Nested branches are fine.
        assert_eq!(
            parse_pr_dispatch(&pr_body("synchronize", "feat/x", 9)),
            Some(PrDispatch {
                close: false,
                branch: "feat/x".to_string(),
                pr_number: 9,
            })
        );
    }
}
