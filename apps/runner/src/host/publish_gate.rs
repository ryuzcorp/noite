//! Publish gate (stack spec §4.6): the optional instance-configured HTTP
//! callback consulted synchronously after a build and before activation.
//!
//! The service (Outer moderation/quota) runs the hook on loopback; Noite
//! owns the call and the fail-closed policy. The request carries the deploy
//! coordinates plus an extracted text manifest of the built tree — paths,
//! sizes, content hashes and bounded excerpts, never live secrets (sealed
//! env values are injected after activation, so they cannot appear here).
//! The hook answers `allow | deny | hold` with an optional human reason.
//!
//! - Signed: HMAC-SHA256 over `<timestamp>.<body>` with
//!   `NOITE_PUBLISH_GATE_SECRET`, sent as
//!   `X-Noite-Gate-Signature: sha256=<hex>` plus `X-Noite-Gate-Timestamp`.
//! - Timeout: `NOITE_PUBLISH_GATE_TIMEOUT_SECS` (default 10 s).
//! - Fail-closed: any transport/parse/refusal failure denies the deploy
//!   unless `NOITE_PUBLISH_GATE_ON_ERROR=allow` explicitly opts out.
//! - Audited: one `deploy.publish_gate` row per consultation (decision and
//!   latency only — never the manifest or the reason's secrets; the hook's
//!   own reason is operator text and stays in the deploy log, not the
//!   audit trail).
//!
//! `hold` parks like `deny`: the pipeline has no resume lane, so a held
//! deploy fails with its reason and the operator retriggers after approval.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::authority::audit::{write_audit, AuditEntry};
use crate::config::{Config, PublishGateOnError};

/// HMAC construction for gate signatures.
type GateHmac = Hmac<Sha256>;

/// One file in the built tree, for the gate's text manifest.
#[derive(Debug, Clone, serde::Serialize)]
pub struct GateFile {
    /// Repo-relative path with `/` separators, sorted in the manifest.
    pub path: String,
    /// Full file size in bytes (excerpts are bounded; this is not).
    pub bytes: u64,
    /// sha256 of the full content, hex.
    pub sha256: String,
}

/// The extracted text manifest: every built file's coordinates plus bounded
/// excerpts of the text files. Caps keep one consultation small no matter
/// how large the built tree is.
#[derive(Debug, Clone, Default)]
pub struct TextManifest {
    /// All files, sorted by path.
    pub files: Vec<GateFile>,
    /// `path → excerpt` for text files only (UTF-8, bounded).
    pub text: BTreeMap<String, String>,
}

/// Max files walked into one manifest (sorted; the rest still deploy, they
/// just travel unnamed — the gate sees coordinates, not content).
const MAX_MANIFEST_FILES: usize = 2000;
/// A file at or above this size contributes coordinates only, no excerpt.
const MAX_EXCERPT_BYTES: u64 = 64 * 1024;
/// Per-file excerpt cap.
const EXCERPT_CAP: usize = 4096;
/// Total excerpt budget across the manifest.
const EXCERPT_BUDGET: usize = 128 * 1024;
/// Directories never walked (build output should not contain them; a stray
/// one must not bloat the manifest or leak vendored sources).
const SKIPPED_DIRS: &[&str] = &["node_modules", ".git", "target", ".hg", ".svn"];

/// Walk `root` into a [`TextManifest`]. Deterministic: files sort by
/// relative path. Symlinks are not followed (the pipeline canonicalized the
/// root before this runs). I/O errors fail — a manifest that silently drops
/// half the tree would let the gate approve what it never saw.
pub fn build_text_manifest(root: &Path) -> anyhow::Result<TextManifest> {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| anyhow::anyhow!("gate manifest cannot read {}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| anyhow::anyhow!("gate manifest entry failed: {e}"))?;
            let file_type = entry
                .file_type()
                .map_err(|e| anyhow::anyhow!("gate manifest stat failed: {e}"))?;
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                let skip = entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| SKIPPED_DIRS.contains(&name));
                if skip {
                    continue;
                }
                stack.push(entry.path());
            } else if file_type.is_file() {
                paths.push(entry.path());
            }
        }
    }
    paths.sort();
    paths.truncate(MAX_MANIFEST_FILES);
    let mut manifest = TextManifest::default();
    let mut budget = EXCERPT_BUDGET;
    for path in paths {
        let rel = path
            .strip_prefix(root)
            .map_err(|_| anyhow::anyhow!("gate manifest escaped {}", root.display()))?;
        let rel = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let bytes = std::fs::metadata(&path)
            .map_err(|e| anyhow::anyhow!("gate manifest cannot stat {rel}: {e}"))?
            .len();
        let content = std::fs::read(&path)
            .map_err(|e| anyhow::anyhow!("gate manifest cannot read {rel}: {e}"))?;
        use sha2::Digest;
        let sha256 = hex_bytes(&Sha256::digest(&content));
        if bytes < MAX_EXCERPT_BYTES && budget > 0 {
            if let Ok(text) = std::str::from_utf8(&content) {
                let take = text
                    .char_indices()
                    .take_while(|(i, _)| *i < EXCERPT_CAP.min(budget))
                    .last()
                    .map(|(i, c)| i + c.len_utf8())
                    .unwrap_or(0);
                if take > 0 {
                    manifest.text.insert(rel.clone(), text[..take].to_string());
                    budget = budget.saturating_sub(take);
                }
            }
        }
        manifest.files.push(GateFile {
            path: rel,
            bytes,
            sha256,
        });
    }
    Ok(manifest)
}

/// Lowercase hex of raw bytes (no extra dep for one encoding).
fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from_digit((b >> 4) as u32, 16).expect("nibble is hex"));
        out.push(char::from_digit((b & 0xf) as u32, 16).expect("nibble is hex"));
    }
    out
}

/// The gate request body: deploy coordinates plus the text manifest.
/// `target` is `"production"` or the preview environment id.
#[derive(Debug, Clone, serde::Serialize)]
pub struct GateRequest {
    pub deploy_id: String,
    pub project_id: String,
    pub slug: String,
    pub sha: String,
    pub target: String,
    pub files: Vec<GateFile>,
    pub text: BTreeMap<String, String>,
}

/// The hook's answer: `decision` is `allow`, `deny` or `hold`; `reason` is
/// short operator text (shown in the deploy log, never in audit).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct GateResponse {
    pub decision: String,
    #[serde(default)]
    pub reason: Option<String>,
}

/// What one consultation decided.
#[derive(Debug, Clone)]
pub struct GateVerdict {
    /// Whether the deploy may proceed.
    pub proceed: bool,
    /// `disabled`, `allow`, `deny`, `hold`, or `error-<policy>`.
    pub decision: String,
    /// Operator-facing line for the deploy log (no secrets: the HMAC key,
    /// the body and the manifest never render here).
    pub log_line: String,
    /// Milliseconds the hook took (0 when disabled).
    pub latency_ms: u64,
}
/// The largest gate answer the runner buffers (64 KiB): the hook speaks
/// one small JSON verdict, and anything bigger is refused unparsed.
const MAX_GATE_BODY_BYTES: u64 = 64 * 1024;

/// The signature over `<timestamp>.<body>`: `sha256=<hex>`.
pub fn signature(secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut mac = GateHmac::new_from_slice(secret.as_bytes()).expect("HMAC takes any key size");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    format!("sha256={}", hex_bytes(&mac.finalize().into_bytes()))
}

/// Whether the instance configured a gate at all.
pub fn is_configured(cfg: &Config) -> bool {
    cfg.publish_gate_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty())
}

/// Consult the gate, or report `disabled` when unconfigured. Never throws
/// the secret, the body or the manifest into any error: failures name the
/// kind (timeout, status, parse, decision), never the payload.
pub async fn consult(cfg: &Config, request: &GateRequest) -> GateVerdict {
    let Some(url) = cfg
        .publish_gate_url
        .as_deref()
        .filter(|u| !u.trim().is_empty())
    else {
        return GateVerdict {
            proceed: true,
            decision: "disabled".to_string(),
            log_line: String::new(),
            latency_ms: 0,
        };
    };
    // URL without a secret refuses the boot, so the expect below cannot
    // fire on a configured instance; it guards direct struct construction
    // (tests) the same fail-closed way.
    let secret = cfg
        .publish_gate_secret
        .as_deref()
        .filter(|s| !s.is_empty())
        .expect("publish gate URL needs NOITE_PUBLISH_GATE_SECRET");
    let started = Instant::now();
    let verdict = consult_inner(
        url,
        secret,
        cfg.publish_gate_timeout_secs,
        cfg.publish_gate_on_error,
        request,
    )
    .await;
    let latency_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    let log_line = if verdict.log_line.is_empty() {
        verdict.log_line
    } else {
        format!("{} ({latency_ms}ms)", verdict.log_line)
    };
    GateVerdict {
        log_line,
        latency_ms,
        ..verdict
    }
}

async fn consult_inner(
    url: &str,
    secret: &str,
    timeout_secs: u64,
    on_error: PublishGateOnError,
    request: &GateRequest,
) -> GateVerdict {
    let body = match serde_json::to_vec(request) {
        Ok(body) => body,
        Err(e) => {
            return error_verdict(on_error, format!("gate request does not serialize: {e}"));
        }
    };
    let timestamp = crate::models::now_iso();
    let sig = signature(secret, &timestamp, &body);
    // The client never follows redirects: the signed manifest is POSTed to
    // the configured hook only, never re-POSTed to a redirect target (the
    // spec names a loopback hook). A 3xx therefore fails closed below.
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(e) => {
            return error_verdict(
                on_error,
                format!("gate client unavailable: {}", short_error(&e)),
            );
        }
    };
    let response = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("X-Noite-Gate-Timestamp", &timestamp)
        .header("X-Noite-Gate-Signature", sig)
        .timeout(std::time::Duration::from_secs(timeout_secs.max(1)))
        .body(body)
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(e) if e.is_timeout() => {
            return error_verdict(on_error, "gate timed out".to_string());
        }
        Err(_) => {
            // Kind-only: reqwest transport errors echo the request URL,
            // and this line lands in the tenant-visible deploy log.
            return error_verdict(on_error, "gate unreachable: connection error".to_string());
        }
    };
    let status = response.status();
    if !status.is_success() {
        return error_verdict(on_error, format!("gate answered HTTP {status}"));
    }
    // Bound the buffered answer: a rogue hook must not make the runner
    // hold an unbounded body. The length pre-check skips the read; the
    // post-read check covers chunked answers with no length.
    if response
        .content_length()
        .is_some_and(|n| n > MAX_GATE_BODY_BYTES)
    {
        return error_verdict(
            on_error,
            format!(
                "gate answer over the {} KiB cap",
                MAX_GATE_BODY_BYTES / 1024
            ),
        );
    }
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(e) => {
            return error_verdict(
                on_error,
                format!("gate answer does not parse: {}", short_error(&e)),
            );
        }
    };
    if bytes.len() > MAX_GATE_BODY_BYTES as usize {
        return error_verdict(
            on_error,
            format!(
                "gate answer over the {} KiB cap",
                MAX_GATE_BODY_BYTES / 1024
            ),
        );
    }
    let parsed: Result<GateResponse, _> = serde_json::from_slice(&bytes);
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(e) => {
            return error_verdict(
                on_error,
                format!("gate answer does not parse: {}", short_error(&e)),
            );
        }
    };
    let reason = parsed
        .reason
        .unwrap_or_default()
        .chars()
        .take(500)
        .collect::<String>();
    match parsed.decision.trim().to_ascii_lowercase().as_str() {
        "allow" => GateVerdict {
            proceed: true,
            decision: "allow".to_string(),
            log_line: "publish gate: allow".to_string(),
            latency_ms: 0,
        },
        "deny" => GateVerdict {
            proceed: false,
            decision: "deny".to_string(),
            log_line: format!("publish gate: deny{}", suffix(&reason)),
            latency_ms: 0,
        },
        "hold" => GateVerdict {
            proceed: false,
            decision: "hold".to_string(),
            log_line: format!(
                "publish gate: hold (no resume lane: retrigger after approval){}",
                suffix(&reason)
            ),
            latency_ms: 0,
        },
        other => error_verdict(
            on_error,
            format!("gate answered unknown decision {other:?}"),
        ),
    }
}

/// One-line error text with no payload. Transport errors never reach this
/// helper (the call site reports them kind-only: reqwest errors echo the
/// request URL, which must never reach the tenant-visible deploy log).
/// Parse errors carry no URL, so truncation here is enough. Tests assert
/// the secret and the URL host never appear in any gate log line.
fn short_error(e: &dyn std::fmt::Display) -> String {
    let text = e.to_string();
    text.chars().take(120).collect()
}

fn suffix(reason: &str) -> String {
    if reason.trim().is_empty() {
        String::new()
    } else {
        format!(": {}", reason.trim())
    }
}

fn error_verdict(on_error: PublishGateOnError, what: String) -> GateVerdict {
    match on_error {
        PublishGateOnError::Allow => GateVerdict {
            proceed: true,
            decision: "error-allow".to_string(),
            log_line: format!(
                "publish gate: {what} (NOITE_PUBLISH_GATE_ON_ERROR=allow: proceeding)"
            ),
            latency_ms: 0,
        },
        PublishGateOnError::Deny => GateVerdict {
            proceed: false,
            decision: "error-deny".to_string(),
            log_line: format!("publish gate: {what} (failing closed)"),
            latency_ms: 0,
        },
    }
}

/// One audit row per consultation: decision and latency only. The manifest,
/// the hook's reason and every credential stay out (the audit trail is
/// readable through `GET /v2/audit`, so it carries outcomes, never
/// content).
pub async fn audit_gate(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    target_id: Option<&str>,
    sha: Option<&str>,
    verdict: &GateVerdict,
) {
    let outcome = if verdict.proceed { "ok" } else { "failed" };
    // The audit row carries the decision; the latency rides the debug log
    // (the audit trail serves outcomes, never measurements per row).
    tracing::debug!(
        decision = %verdict.decision,
        latency_ms = verdict.latency_ms,
        "publish gate consulted"
    );
    let entry = AuditEntry {
        actor_id: String::new(),
        grant_id: String::new(),
        action: format!("deploy.publish_gate:{}", verdict.decision),
        project_id: Some(project_id.to_string()),
        target_id: target_id.map(str::to_string),
        sha: sha.map(str::to_string),
        scopes: Vec::new(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = write_audit(pool, &entry).await {
        tracing::warn!("publish-gate audit failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A stub gate hook: verifies the HMAC signature, captures the body,
    /// and answers the configured decision. The runner talks to it through
    /// the gate URL, so no real call ever leaves the test.
    struct Stub {
        url: String,
        seen: Arc<Mutex<Vec<serde_json::Value>>>,
    }

    async fn gate_stub(decision: &str) -> Stub {
        let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let capture = seen.clone();
        let decision = decision.to_string();
        let app = axum::Router::new().route(
            "/gate",
            axum::routing::post(
                move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                    let capture = capture.clone();
                    let decision = decision.clone();
                    async move {
                        let timestamp = headers
                            .get("X-Noite-Gate-Timestamp")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        let sig = headers
                            .get("X-Noite-Gate-Signature")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        // The shared secret is test-only; the point is the
                        // runner signs what it sends.
                        let expect = signature("test-secret", &timestamp, &body);
                        if sig != expect || timestamp.is_empty() {
                            return (
                                axum::http::StatusCode::UNAUTHORIZED,
                                axum::Json(serde_json::json!({"decision": "deny"})),
                            );
                        }
                        let value: serde_json::Value =
                            serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                        capture.lock().unwrap().push(value);
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "decision": decision,
                                "reason": "test reason",
                            })),
                        )
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let addr = listener.local_addr().expect("stub addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("stub serves");
        });
        Stub {
            url: format!("http://127.0.0.1:{}/gate", addr.port()),
            seen,
        }
    }

    fn gated_cfg(stub: &Stub) -> Config {
        let mut cfg = crate::config::config_for_tests();
        cfg.publish_gate_url = Some(stub.url.clone());
        cfg.publish_gate_secret = Some("test-secret".into());
        cfg.publish_gate_timeout_secs = 5;
        cfg.publish_gate_on_error = PublishGateOnError::Deny;
        cfg
    }

    fn test_request() -> GateRequest {
        GateRequest {
            deploy_id: "dep-1".into(),
            project_id: "proj-1".into(),
            slug: "site".into(),
            sha: "abc123".into(),
            target: "production".into(),
            files: vec![GateFile {
                path: "index.html".into(),
                bytes: 11,
                sha256: "x".into(),
            }],
            text: BTreeMap::from([("index.html".to_string(), "hello".to_string())]),
        }
    }

    #[tokio::test]
    async fn unconfigured_gate_is_a_no_op() {
        let cfg = crate::config::config_for_tests();
        assert!(cfg.publish_gate_url.is_none());
        let verdict = consult(&cfg, &test_request()).await;
        assert!(verdict.proceed);
        assert_eq!(verdict.decision, "disabled");
    }

    #[tokio::test]
    async fn allow_proceeds_and_denies_carry_the_reason() {
        let stub = gate_stub("allow").await;
        let cfg = gated_cfg(&stub);
        let verdict = consult(&cfg, &test_request()).await;
        assert!(verdict.proceed, "allow proceeds: {}", verdict.log_line);
        assert_eq!(verdict.decision, "allow");
        assert_eq!(stub.seen.lock().unwrap().len(), 1);

        let stub = gate_stub("deny").await;
        let cfg = gated_cfg(&stub);
        let verdict = consult(&cfg, &test_request()).await;
        assert!(!verdict.proceed, "deny refuses");
        assert_eq!(verdict.decision, "deny");
        assert!(
            verdict.log_line.contains("test reason"),
            "log line carries the reason: {}",
            verdict.log_line
        );
        assert!(
            !verdict.log_line.contains("test-secret"),
            "log line never carries the secret: {}",
            verdict.log_line
        );
    }

    #[tokio::test]
    async fn hold_parks_like_deny() {
        let stub = gate_stub("hold").await;
        let cfg = gated_cfg(&stub);
        let verdict = consult(&cfg, &test_request()).await;
        assert!(!verdict.proceed, "hold refuses (no resume lane)");
        assert_eq!(verdict.decision, "hold");
    }

    #[tokio::test]
    async fn transport_failure_fails_closed_by_default() {
        let mut cfg = crate::config::config_for_tests();
        cfg.publish_gate_url = Some("http://127.0.0.1:1/gate".into());
        cfg.publish_gate_secret = Some("test-secret".into());
        cfg.publish_gate_timeout_secs = 2;
        cfg.publish_gate_on_error = PublishGateOnError::Deny;
        let verdict = consult(&cfg, &test_request()).await;
        assert!(!verdict.proceed, "unreachable gate denies by default");
        assert_eq!(verdict.decision, "error-deny");
        assert!(
            !verdict.log_line.contains("test-secret"),
            "error line never carries the secret: {}",
            verdict.log_line
        );
    }

    /// Tenant-visible deploy logs never carry the hook URL: transport
    /// errors report the kind, never the address they failed to reach.
    #[tokio::test]
    async fn transport_failure_names_no_url_host() {
        let mut cfg = crate::config::config_for_tests();
        cfg.publish_gate_url = Some("http://127.0.0.1:1/gate".into());
        cfg.publish_gate_secret = Some("test-secret".into());
        cfg.publish_gate_timeout_secs = 2;
        cfg.publish_gate_on_error = PublishGateOnError::Deny;
        let verdict = consult(&cfg, &test_request()).await;
        assert!(!verdict.proceed);
        assert!(
            !verdict.log_line.contains("127.0.0.1"),
            "error line never carries the URL host: {}",
            verdict.log_line
        );
        assert!(
            !verdict.log_line.contains("test-secret"),
            "error line never carries the secret: {}",
            verdict.log_line
        );
    }

    /// A redirect is never followed: the signed manifest must not be
    /// re-POSTed to wherever the hook points, so a 3xx fails closed.
    #[tokio::test]
    async fn redirect_is_never_followed() {
        let app = axum::Router::new()
            .route(
                "/gate",
                axum::routing::post(|| async {
                    (
                        axum::http::StatusCode::TEMPORARY_REDIRECT,
                        [("location", "/target")],
                        String::new(),
                    )
                }),
            )
            .route(
                "/target",
                axum::routing::post(|| async {
                    axum::Json(serde_json::json!({"decision": "allow"}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let addr = listener.local_addr().expect("stub addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("stub serves");
        });
        let mut cfg = crate::config::config_for_tests();
        cfg.publish_gate_url = Some(format!("http://127.0.0.1:{}/gate", addr.port()));
        cfg.publish_gate_secret = Some("test-secret".into());
        cfg.publish_gate_timeout_secs = 5;
        cfg.publish_gate_on_error = PublishGateOnError::Deny;
        let verdict = consult(&cfg, &test_request()).await;
        assert!(
            !verdict.proceed,
            "a redirecting gate denies instead of following: {}",
            verdict.log_line
        );
        assert_eq!(verdict.decision, "error-deny");
    }

    /// An oversized answer is refused without parsing: a rogue hook
    /// cannot make the runner buffer an unbounded body.
    #[tokio::test]
    async fn oversized_answer_is_refused_without_parsing() {
        let big = "x".repeat(100 * 1024);
        let app = axum::Router::new().route(
            "/gate",
            axum::routing::post(move || {
                let big = big.clone();
                async move { axum::Json(serde_json::json!({"decision": "allow", "reason": big})) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let addr = listener.local_addr().expect("stub addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("stub serves");
        });
        let mut cfg = crate::config::config_for_tests();
        cfg.publish_gate_url = Some(format!("http://127.0.0.1:{}/gate", addr.port()));
        cfg.publish_gate_secret = Some("test-secret".into());
        cfg.publish_gate_timeout_secs = 5;
        cfg.publish_gate_on_error = PublishGateOnError::Deny;
        let verdict = consult(&cfg, &test_request()).await;
        assert!(
            !verdict.proceed,
            "an oversized gate answer denies: {}",
            verdict.log_line
        );
        assert_eq!(verdict.decision, "error-deny");
    }

    #[tokio::test]
    async fn explicit_allow_policy_survives_a_dead_gate() {
        let mut cfg = crate::config::config_for_tests();
        cfg.publish_gate_url = Some("http://127.0.0.1:1/gate".into());
        cfg.publish_gate_secret = Some("test-secret".into());
        cfg.publish_gate_timeout_secs = 2;
        cfg.publish_gate_on_error = PublishGateOnError::Allow;
        let verdict = consult(&cfg, &test_request()).await;
        assert!(verdict.proceed, "explicit allow policy proceeds");
        assert_eq!(verdict.decision, "error-allow");
    }

    #[tokio::test]
    async fn unknown_decision_fails_closed() {
        let stub = gate_stub("maybe").await;
        let cfg = gated_cfg(&stub);
        let verdict = consult(&cfg, &test_request()).await;
        assert!(!verdict.proceed, "unknown decision denies");
    }

    #[tokio::test]
    async fn gate_audit_carries_outcome_never_content() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("mem pool");
        sqlx::query(
            "CREATE TABLE audit_log (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, ts TEXT NOT NULL, \
             actor_id TEXT NOT NULL DEFAULT '', grant_id TEXT NOT NULL DEFAULT '', action TEXT NOT NULL, \
             project_id TEXT, target_id TEXT, sha TEXT, scopes TEXT NOT NULL DEFAULT '[]', outcome TEXT NOT NULL)",
        )
        .execute(&pool)
        .await
        .expect("audit table");
        let verdict = GateVerdict {
            proceed: false,
            decision: "deny".to_string(),
            log_line: "publish gate: deny: test reason".to_string(),
            latency_ms: 42,
        };
        audit_gate(&pool, "proj-1", None, Some("abc123"), &verdict).await;
        let rows: Vec<(String, Option<String>, Option<String>, String)> =
            sqlx::query_as("SELECT action, project_id, sha, outcome FROM audit_log")
                .fetch_all(&pool)
                .await
                .expect("read audit");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "deploy.publish_gate:deny");
        assert_eq!(rows[0].1.as_deref(), Some("proj-1"));
        assert_eq!(rows[0].2.as_deref(), Some("abc123"));
        assert_eq!(rows[0].3, "failed");
    }

    #[test]
    fn manifest_walks_text_and_skips_vendored_dirs() {
        let dir = crate::testutil::TempDir::new("noite-gate-manifest");
        let root = dir.path();
        std::fs::write(root.join("index.html"), "<h1>hi</h1>").unwrap();
        std::fs::create_dir(root.join("node_modules")).unwrap();
        std::fs::write(root.join("node_modules").join("bundle.js"), "x".repeat(100)).unwrap();
        std::os::unix::fs::symlink(root.join("index.html"), root.join("link.html")).unwrap();
        let manifest = build_text_manifest(root).expect("manifest builds");
        let paths: Vec<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["index.html"],
            "symlinks and vendored dirs skipped"
        );
        assert_eq!(
            manifest.text.get("index.html").map(String::as_str),
            Some("<h1>hi</h1>")
        );
    }
}
