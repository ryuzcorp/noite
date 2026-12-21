//! Push webhook receiver: the platform node POSTs ref-change batches here.
//!
//! Delivery is at-least-once (the node's cursor advances only on 2xx, and
//! crashes replay), so receivers dedupe on `events[].dedupKey` — a stable hex
//! sha256 across retries. Accepted ref events translate to the existing tip
//! notification path (`TipNotify` over `tip_tx`, drained by the reconcile
//! loop), keyed by the immutable project id parsed from the repo name.
//!
//! Mounted at `/internal/source-webhook`: the api./id. full-path proxies
//! forward it, so the runner refuses non-loopback peers itself (below) —
//! and every delivery still carries the HMAC, so a wrong secret refuses
//! even there.

use std::net::SocketAddr;

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Router,
};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};

use crate::git::tips::{TipBundle, TipNotify};
use crate::AppState;

use super::identity;

/// Longest accepted batch body (a window of ref events, not a pack).
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Delivery-log DDL for fresh databases and tests. Applied at boot next to
/// the other per-request schemas; statements are idempotent CREATEs.
pub const DELIVERY_SCHEMA: &str = include_str!("../../schema.source.sql");

/// Apply [`DELIVERY_SCHEMA`] on a pool. Idempotent; safe on every boot.
pub async fn ensure_schema(pool: &sqlx::SqlitePool) -> Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    sqlx::Executor::execute(&mut *conn, sqlx::raw_sql(DELIVERY_SCHEMA)).await?;
    Ok(())
}

/// The configured webhook secret, injected through [`router`]. An empty
/// secret refuses every delivery (an HMAC under an empty key proves
/// nothing), so a misconfigured install fails closed.
///
/// `Debug` is redacted by hand: the secret must never land in a log line,
/// a panic, or an error chain that formats the secret.
#[derive(Clone)]
pub struct WebhookSecret(std::sync::Arc<[u8]>);

impl std::fmt::Debug for WebhookSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("WebhookSecret").field(&"<redacted>").finish()
    }
}

impl WebhookSecret {
    pub fn new(secret: Vec<u8>) -> Self {
        Self(secret.into())
    }

    pub fn is_configured(&self) -> bool {
        !self.0.is_empty()
    }

    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

/// Self-contained webhook routes. The handler reads the pool + `tip_tx` from
/// `AppState` and the secret from an `Extension`, so the parent only passes
/// the owned secret — no `AppState` shape change.
pub fn router(secret: WebhookSecret) -> Router<AppState> {
    if !secret.is_configured() {
        tracing::warn!(
            "source webhook secret is empty: every platform delivery will be refused until configured"
        );
    }
    Router::new()
        .route("/internal/source-webhook", post(handle))
        .route_layer(axum::middleware::from_fn(refuse_non_loopback))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(Extension(secret))
}

/// Only loopback peers may deliver (the node dials loopback): the api./id.
/// full-path proxies forward the path, so anything else is refused here even
/// with a valid signature. HMAC still gates loopback deliveries below.
fn peer_allowed(peer: &SocketAddr) -> bool {
    peer.ip().is_loopback()
}

async fn refuse_non_loopback(
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Response {
    if !peer_allowed(&peer) {
        tracing::warn!(%peer, "source webhook refused for non-loopback peer");
        return (StatusCode::FORBIDDEN, "refused").into_response();
    }
    next.run(req).await
}

/// One ref change inside a batch, exactly as the node signs it.
#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)] // Wire format: the node signs every field; the receiver reads a subset.
pub struct RefEvent {
    pub event: String,
    pub namespace: String,
    pub repo: String,
    #[serde(default, rename = "repoId")]
    pub repo_id: String,
    #[serde(rename = "ref")]
    pub ref_name: String,
    #[serde(default, rename = "refType")]
    pub ref_type: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default, rename = "oldSha")]
    pub old_sha: Option<String>,
    #[serde(default, rename = "newSha")]
    pub new_sha: Option<String>,
    #[serde(default)]
    pub seq: u64,
    #[serde(default, rename = "dedupKey")]
    pub dedup_key: String,
}

/// One webhook POST body: a batch of ref events plus the cursor the batch
/// leaves behind.
#[derive(Debug, Deserialize)]
#[allow(dead_code)] // Wire format: the batch carries the cursor; the receiver keys on events.
struct RefBatch {
    #[serde(default)]
    events: Vec<RefEvent>,
    #[serde(default)]
    delivery: String,
}

/// What an accepted delivery answers. A persisted duplicate still answers
/// 200 with `deduplicated: true` rather than an error that would multiply
/// node retries.
#[derive(Debug, Serialize)]
struct Accepted {
    accepted: bool,
    deduplicated: bool,
    notifications: usize,
}

/// The outcome of [`accept`], before HTTP mapping. Kept separate from the
/// handler so tests exercise the full decision chain on a bare pool.
#[derive(Debug)]
pub enum Accept {
    Accepted {
        deduplicated: bool,
        tips: Vec<TipNotify>,
    },
    Rejected {
        status: StatusCode,
        message: &'static str,
    },
}

/// Verify `X-Artifacts-Signature` (`sha256=<hex HMAC-SHA256(exact body)>`)
/// with a constant-time comparison. False for a missing, malformed, or wrong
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
    use sha2::Sha256;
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
        out[i] = hex_val(chunk[0]).ok_or(())? << 4 | hex_val(chunk[1]).ok_or(())?;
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

/// Sign one exact body (the test oracle for [`verify_signature`], and the
/// real-node test's delivery signer).
#[allow(dead_code)] // No prod signer: the runner only verifies node deliveries.
pub fn sign_body(secret: &[u8], body: &[u8]) -> String {
    use sha2::Sha256;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("hmac key");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

/// The full receive decision on a bare pool: bounds, HMAC, JSON, then the
/// atomic per-event dedup insert. New events translate to [`TipNotify`] rows
/// the caller sends over `tip_tx`; a batch whose every event is a repost
/// still answers 200 with `deduplicated: true` and no tips.
pub async fn accept(
    pool: &sqlx::SqlitePool,
    secret: &[u8],
    signature: Option<&str>,
    body: &[u8],
) -> Accept {
    if secret.is_empty() {
        return Accept::Rejected {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "source webhooks are not configured",
        };
    }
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
    let Ok(batch) = serde_json::from_slice::<RefBatch>(body) else {
        return Accept::Rejected {
            status: StatusCode::BAD_REQUEST,
            message: "webhook body is not valid JSON",
        };
    };
    // Malformed ref events are refused before anything records: an empty
    // dedup key would collapse every retry into one delivery row (the
    // cursor advances and the trigger is lost), and a non-hex new sha
    // names no commit. Deletions carry no new sha; lifecycle and foreign
    // events are ignored, never validated.
    for event in &batch.events {
        let is_ref_event = !event.ref_name.is_empty()
            && event.namespace == identity::NAMESPACE
            && identity::parse_repo_name(&event.repo).is_some();
        if !is_ref_event {
            continue;
        }
        if event.dedup_key.is_empty() {
            return Accept::Rejected {
                status: StatusCode::BAD_REQUEST,
                message: "webhook event is missing its dedup key",
            };
        }
        if let Some(sha) = &event.new_sha {
            if !is_hex_sha(sha) {
                return Accept::Rejected {
                    status: StatusCode::BAD_REQUEST,
                    message: "webhook event carries a non-hex new sha",
                };
            }
        }
    }
    let mut tips = Vec::new();
    let mut any_duplicate = false;
    for event in &batch.events {
        // Only project repos translate: lifecycle events
        // (`repository.created`) and foreign namespaces never tip a deploy.
        let Some(app_id) = identity::parse_repo_name(&event.repo) else {
            continue;
        };
        if event.namespace != identity::NAMESPACE {
            continue;
        }
        // A deletion carries no new sha — nothing to deploy.
        let Some(new_sha) = event.new_sha.clone().filter(|s| is_hex_sha(s)) else {
            continue;
        };
        match record_delivery(pool, &event.dedup_key).await {
            Ok(true) => tips.push(TipNotify {
                app_id: app_id.to_string(),
                git_ref: event.ref_name.clone(),
                tip: TipBundle {
                    key: artifacts_tip_key(&event.repo, &new_sha),
                    sha: new_sha,
                },
            }),
            Ok(false) => any_duplicate = true,
            Err(e) => {
                tracing::error!("source delivery store unavailable: {e:#}");
                return Accept::Rejected {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: "delivery store unavailable",
                };
            }
        }
    }
    Accept::Accepted {
        deduplicated: any_duplicate && tips.is_empty(),
        tips,
    }
}

fn is_hex_sha(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_hexdigit())
}

/// The tip key for an Artifacts-sourced tip. Legacy tips carry the S3 bundle
/// key the deploy gate reads; Artifacts tips carry no bundle, so the key
/// names the new home (`artifacts/<repo>/<sha>`) — opaque to every reader
/// except logging, since the deploy gate re-resolves the sha from the
/// platform node.
fn artifacts_tip_key(repo: &str, sha: &str) -> String {
    format!("artifacts/{repo}/{sha}")
}

/// Atomically record one delivery key. `INSERT OR IGNORE` on the primary key
/// is the dedup: true when this event is new, false when it is a retry of an
/// already-seen event (at-least-once replay).
pub async fn record_delivery(pool: &sqlx::SqlitePool, dedup_key: &str) -> sqlx::Result<bool> {
    let now = chrono::Utc::now().to_rfc3339();
    let done = sqlx::query(
        "INSERT OR IGNORE INTO source_webhook_delivery (dedup_key, seen_at) VALUES (?, ?)",
    )
    .bind(dedup_key)
    .bind(&now)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(done == 1)
}

/// Drop delivery keys older than `retention_days` (bounded retention: the
/// table only needs the recent replay window). Runs on the reconcile loop's
/// slow tick; returns the dropped rows.
pub async fn prune_deliveries(pool: &sqlx::SqlitePool, retention_days: i64) -> sqlx::Result<u64> {
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(retention_days)).to_rfc3339();
    Ok(
        sqlx::query("DELETE FROM source_webhook_delivery WHERE seen_at < ?")
            .bind(&cutoff)
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

async fn handle(
    State(state): State<AppState>,
    Extension(secret): Extension<WebhookSecret>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let signature = headers
        .get(super::platform::SIGNATURE_HEADER)
        .and_then(|v| v.to_str().ok());
    match accept(&state.pool, secret.expose(), signature, &body).await {
        Accept::Accepted { deduplicated, tips } => {
            let notifications = tips.len();
            for tip in tips {
                let _ = state.tip_tx.send(tip);
            }
            (
                StatusCode::OK,
                axum::Json(Accepted {
                    accepted: true,
                    deduplicated,
                    notifications,
                }),
            )
                .into_response()
        }
        Accept::Rejected { status, message } => (status, message).into_response(),
    }
}

/// Minimal hex encoding without a new dependency (the runner has no `hex`
/// crate; the webhook signs 32 bytes).
#[allow(dead_code)] // Only the test-only signer uses it today.
mod hex {
    pub fn encode(bytes: impl AsRef<[u8]>) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let bytes = bytes.as_ref();
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> sqlx::SqlitePool {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("pool");
        ensure_schema(&pool).await.expect("schema");
        pool
    }

    #[test]
    fn secrets_never_render() {
        let rendered = format!(
            "{:?} {:?}",
            WebhookSecret::new(b"super-secret".to_vec()),
            crate::source::client::ArtifactsHost::new("http://127.0.0.1:9", "operator-token"),
        );
        assert!(!rendered.contains("super-secret"), "{rendered}");
        assert!(!rendered.contains("operator-token"), "{rendered}");
    }

    #[test]
    fn only_loopback_peers_may_deliver() {
        assert!(super::peer_allowed(&"127.0.0.1:9".parse().unwrap()));
        assert!(super::peer_allowed(&"[::1]:9".parse().unwrap()));
        assert!(!super::peer_allowed(&"203.0.113.7:443".parse().unwrap()));
        assert!(!super::peer_allowed(&"10.0.0.2:8080".parse().unwrap()));
    }

    #[test]
    fn signature_covers_the_exact_body() {
        let secret = b"s3cret";
        let body = br#"{"events":[]}"#;
        let sig = sign_body(secret, body);
        assert!(sig.starts_with("sha256="));
        assert!(verify_signature(secret, body, Some(&sig)));
        assert!(!verify_signature(
            secret,
            body,
            Some(&sign_body(b"other", body))
        ));
        assert!(!verify_signature(secret, b"{\"events\":[] }", Some(&sig)));
        assert!(!verify_signature(b"", body, Some(&sig)));
        assert!(!verify_signature(secret, body, None));
        assert!(!verify_signature(secret, body, Some("sha256=zz")));
    }

    fn batch(events: serde_json::Value) -> Vec<u8> {
        serde_json::json!({ "events": events, "delivery": "d1", "fromSeq": 0, "cursor": 1 })
            .to_string()
            .into_bytes()
    }

    fn ref_event(repo: &str, git_ref: &str, sha: Option<&str>, dedup: &str) -> serde_json::Value {
        serde_json::json!({
            "event": "ref.updated",
            "namespace": "noite",
            "repo": repo,
            "repoId": "repo_abc",
            "ref": git_ref,
            "refType": "branch",
            "action": "update",
            "oldSha": "0000000",
            "newSha": sha,
            "seq": 7,
            "dedupKey": dedup,
            "pusher": "op",
            "correlationId": "c1",
        })
    }

    #[tokio::test]
    async fn new_event_tips_the_project() {
        let pool = pool().await;
        let body = batch(serde_json::json!([ref_event(
            "p-app-1",
            "refs/heads/main",
            Some("ab12cd34ef56"),
            "key-1"
        )]));
        let sig = sign_body(b"s", &body);
        let Accept::Accepted { tips, deduplicated } = accept(&pool, b"s", Some(&sig), &body).await
        else {
            panic!("must accept");
        };
        assert!(!deduplicated);
        assert_eq!(tips.len(), 1);
        assert_eq!(tips[0].app_id, "app-1");
        assert_eq!(tips[0].git_ref, "refs/heads/main");
        assert_eq!(tips[0].tip.sha, "ab12cd34ef56");
    }

    #[tokio::test]
    async fn replay_is_a_deduplicated_no_tip() {
        let pool = pool().await;
        let body = batch(serde_json::json!([ref_event(
            "p-app-1",
            "refs/heads/main",
            Some("ab12cd34ef56"),
            "key-9"
        )]));
        let sig = sign_body(b"s", &body);
        let first = accept(&pool, b"s", Some(&sig), &body).await;
        assert!(matches!(first, Accept::Accepted { tips, .. } if tips.len() == 1));
        // Exact-byte retry (the node's crash replay): same dedup key, no tip.
        let second = accept(&pool, b"s", Some(&sig), &body).await;
        let Accept::Accepted { tips, deduplicated } = second else {
            panic!("replay must still 200");
        };
        assert!(deduplicated);
        assert!(tips.is_empty());
    }

    #[tokio::test]
    async fn empty_dedup_key_and_non_hex_sha_refuse() {
        let pool = pool().await;
        // Empty dedup key: recording it would collapse every retry into one
        // delivery row while the cursor advances past the trigger.
        let body = batch(serde_json::json!([ref_event(
            "p-app-1",
            "refs/heads/main",
            Some("ab12cd34ef56"),
            ""
        )]));
        let sig = sign_body(b"s", &body);
        assert!(matches!(
            accept(&pool, b"s", Some(&sig), &body).await,
            Accept::Rejected {
                status: StatusCode::BAD_REQUEST,
                ..
            }
        ));
        // Non-hex new sha: no commit by that name exists to tip to.
        let body = batch(serde_json::json!([ref_event(
            "p-app-1",
            "refs/heads/main",
            Some("not-a-sha!!"),
            "key-2"
        )]));
        let sig = sign_body(b"s", &body);
        assert!(matches!(
            accept(&pool, b"s", Some(&sig), &body).await,
            Accept::Rejected {
                status: StatusCode::BAD_REQUEST,
                ..
            }
        ));
        // Neither refusal recorded a delivery: a fixed retry still tips.
        let body = batch(serde_json::json!([ref_event(
            "p-app-1",
            "refs/heads/main",
            Some("ab12cd34ef56"),
            "key-3"
        )]));
        let sig = sign_body(b"s", &body);
        let Accept::Accepted { tips, .. } = accept(&pool, b"s", Some(&sig), &body).await else {
            panic!("fixed retry must tip");
        };
        assert_eq!(tips.len(), 1);
    }

    #[tokio::test]
    async fn deletions_and_foreign_repos_never_tip() {
        let pool = pool().await;
        let body = batch(serde_json::json!([
            ref_event("p-app-1", "refs/heads/gone", Option::<&str>::None, "k-del"),
            ref_event("foreign", "refs/heads/main", Some("ab12cd34"), "k-for"),
        ]));
        let sig = sign_body(b"s", &body);
        let Accept::Accepted { tips, .. } = accept(&pool, b"s", Some(&sig), &body).await else {
            panic!("must accept");
        };
        assert!(tips.is_empty());
    }

    #[tokio::test]
    async fn bad_signature_and_empty_secret_refuse() {
        let pool = pool().await;
        let body = batch(serde_json::json!([]));
        assert!(matches!(
            accept(&pool, b"s", Some("sha256=00"), &body).await,
            Accept::Rejected {
                status: StatusCode::UNAUTHORIZED,
                ..
            }
        ));
        assert!(matches!(
            accept(&pool, b"", None, &body).await,
            Accept::Rejected {
                status: StatusCode::SERVICE_UNAVAILABLE,
                ..
            }
        ));
    }
}
