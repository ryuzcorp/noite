//! Publish gate (stack spec §4.6): the optional instance-configured HTTP
//! callback consulted synchronously after a build and before activation.
//!
//! The service (Outer moderation/quota) runs the hook on loopback; Noite
//! owns the call and the fail-closed policy. The request carries the deploy
//! coordinates plus an extracted text manifest of the built tree — paths,
//! sizes and content hashes for every file, plus content for reviewable
//! files, never live secrets (sealed env values are injected after
//! activation, so they cannot appear here). Cloud tenancy sends the
//! complete manifest ([`build_complete_text_manifest`]); other tenancies
//! keep the sampled excerpts. The hook answers `allow | deny | hold`
//! with an optional human reason.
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

use std::collections::{BTreeMap, BTreeSet};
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
        // Bounded like the complete builder's streaming hash: the hash
        // covers the whole file, but only the excerpt head (one byte past
        // the excerpt cutoff, so the cutoff decision stays exact) is ever
        // buffered — a large built file cannot bloat the worker.
        use sha2::Digest;
        use std::io::Read as _;
        let mut file = std::fs::File::open(&path)
            .map_err(|e| anyhow::anyhow!("gate manifest cannot read {rel}: {e}"))?;
        let mut hasher = Sha256::new();
        let mut content = Vec::new();
        let mut bytes = 0u64;
        let mut buf = [0u8; 8192];
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| anyhow::anyhow!("gate manifest cannot read {rel}: {e}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            bytes = bytes.saturating_add(n as u64);
            let room = (MAX_EXCERPT_BYTES as usize + 1).saturating_sub(content.len());
            if room > 0 {
                content.extend_from_slice(&buf[..n.min(room)]);
            }
        }
        let sha256 = hex_bytes(&hasher.finalize());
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

/// Cloud-profile manifest caps: the complete-manifest sibling of the
/// sampled builder above. The cloud receiver reviews only what it is
/// sent, so completeness is a sender obligation: every reviewable file
/// travels in full, and anything the caps cannot carry fails the deploy
/// here instead of travelling truncated or unnamed.
const MAX_COMPLETE_FILES: usize = 3000;
/// Per-file cap for reviewable content (the receiver's bound).
///
/// 1 MiB, not the old 256 KiB: legitimate framework bundles exceed
/// 256 KiB in a single chunk (void-debug's `virtual_void-routes`
/// chunk is 877,901 B, and manual chunk splitting breaks cyclic
/// framework graphs at boot), so a 256 KiB cap refused
/// real apps outright. Measured on those trees the rest stays far
/// inside the unchanged totals: ~2.1 MiB of reviewable text across
/// 63–134 files (largest other chunk 208,455 B), serializing to
/// ~2.1–2.2 MiB — well under the 8 MiB total cap and the 16 MiB
/// serialized request cap (the receiver's body bound), so only the
/// per-file bound moves. This value is kept in lockstep with the
/// receiver's per-file bound (Outer `moderation::extract::MAX_FILE_BYTES`):
/// the receiver rejects over-cap manifests fail-closed, so a sender cap
/// above the receiver's could never bypass review — it would only fail
/// the deploy at the hook instead of here.
const MAX_REVIEWABLE_FILE_BYTES: u64 = 1024 * 1024;
/// Total cap across all reviewable text in one manifest.
const MAX_REVIEWABLE_TEXT_BYTES: u64 = 8 * 1024 * 1024;
/// Longest accepted manifest path, in bytes (the receiver's bound).
const MAX_COMPLETE_PATH_BYTES: usize = 1024;
/// Largest serialized cloud gate request: the receiver's body bound.
/// Escaping can expand in-caps text past it, so the serialized length is
/// checked before sending (see `consult_inner`).
const MAX_CLOUD_REQUEST_BYTES: u64 = 16 * 1024 * 1024;
/// Script extensions that can carry visitor-visible copy (mirrors the
/// receiver's cloud classification exactly).
const SCRIPT_EXTS: &[&str] = &["ts", "tsx", "js", "jsx", "mjs"];

/// Whether the complete (cloud-profile) manifest applies: the gate is
/// configured and the instance runs cloud tenancy. Every other tenancy
/// keeps the sampled builder above, and an unconfigured gate builds no
/// manifest at all — disclosure never widens outside the cloud profile.
pub fn uses_complete_manifest(cfg: &Config) -> bool {
    is_configured(cfg) && cfg.tenancy.is_cloud()
}

/// Credential-shaped paths whose content never travels, whatever the
/// extension would otherwise classify as: environment files, private
/// keys and credential stores are not reviewable copy. Their
/// coordinates still travel like every other file; only the content is
/// withheld.
fn is_credential_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    for segment in lower.split('/') {
        if matches!(
            segment,
            ".env"
                | ".envrc"
                | ".netrc"
                | ".npmrc"
                | ".pypirc"
                | ".ssh"
                | ".aws"
                | ".gnupg"
                | "credentials"
                | "credentials.json"
        ) || segment.starts_with(".env.")
            || segment.ends_with(".env")
            || segment.starts_with("id_rsa")
            || segment.starts_with("id_ed25519")
            || segment.starts_with("id_dsa")
            || segment.starts_with("id_ecdsa")
        {
            return true;
        }
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    [".pem", ".key", ".p12", ".pfx", ".keystore", ".jks"]
        .iter()
        .any(|ext| base.ends_with(ext))
}

/// Test files never carry reviewable copy (mirrors the receiver).
fn is_test_file(lower: &str) -> bool {
    lower.contains(".test.")
        || lower.contains(".spec.")
        || lower.split('/').any(|c| {
            matches!(c, "test" | "tests" | "__tests__" | "__test__") || c.starts_with("test_")
        })
        || file_stem(lower).ends_with("_test")
}

fn file_stem(lower: &str) -> &str {
    lower
        .rsplit('/')
        .next()
        .unwrap_or(lower)
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(lower)
}

/// Whether `rel` carries reviewable copy in a built tree. This mirrors
/// the receiver's cloud classification verbatim — dot-segments and
/// `node_modules` segments are unreviewable, an exact
/// `manifest.webmanifest` basename is JSON, `.svg`/`.sql`/`.html`/
/// `.md`/`.txt`/`.json` anywhere in the built tree (any `dist/` prefix
/// included, built JSON anywhere) are reviewable, as are script
/// extensions outside test files — preceded by the credential exclusion
/// above, which the receiver applies identically. Any delta between
/// the two sides rejects the whole manifest, so the rules are kept in
/// lockstep, not approximated.
fn is_reviewable_path(rel: &str) -> bool {
    if is_credential_path(rel) {
        return false;
    }
    let lower = rel.to_ascii_lowercase();
    if lower
        .split('/')
        .any(|segment| segment.starts_with('.') || segment == "node_modules")
    {
        return false;
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if base == "manifest.webmanifest" {
        return true;
    }
    if lower.ends_with(".svg")
        || lower.ends_with(".sql")
        || lower.ends_with(".html")
        || lower.ends_with(".md")
        || lower.ends_with(".txt")
        || lower.ends_with(".json")
    {
        return true;
    }
    let ext = lower.rsplit('.').next().unwrap_or("");
    SCRIPT_EXTS.contains(&ext) && !is_test_file(&lower)
}

/// Whether reviewable bytes are binary (mirrors the receiver): any C0
/// control other than tab/newline/carriage-return, or DEL.
fn is_binary_text(content: &[u8]) -> bool {
    content
        .iter()
        .any(|&b| (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r')) || b == 0x7f)
}

/// Repo-relative, `/`-separated, no traversal and no absolute form (the
/// receiver's path rules, enforced sender-side before anything is read).
fn is_valid_manifest_path(rel: &str) -> bool {
    !rel.is_empty()
        && rel.len() <= MAX_COMPLETE_PATH_BYTES
        && !rel.starts_with('/')
        && !rel.contains('\\')
        && !rel.bytes().any(|b| b < 0x20 || b == 0x7f)
        && rel
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Walk `root` into a complete [`TextManifest`] for the cloud profile.
/// Deterministic: files sort by relative path. Fail-closed throughout —
/// over the file cap, a reviewable file over its cap or the total text
/// cap, binary or non-UTF-8 reviewable content, a symlink or unsupported
/// entry, and duplicate or invalid paths all error instead of travelling
/// partial. Non-reviewable files are hashed by streaming, so memory
/// stays bounded whatever their size; reviewable files are read through
/// a `take(cap + 1)` bound. Vendored directories ([`SKIPPED_DIRS`]) at
/// any depth travel neither as coordinates nor as text, matching the
/// receiver's exclusion. Errors name the kind (and the app's own path),
/// never content.
pub fn build_complete_text_manifest(root: &Path) -> anyhow::Result<TextManifest> {
    use sha2::Digest;
    use std::io::Read as _;

    let mut paths: Vec<PathBuf> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| anyhow::anyhow!("gate manifest cannot read a directory: {e}"))?;
        for entry in entries {
            let entry = entry.map_err(|e| anyhow::anyhow!("gate manifest entry failed: {e}"))?;
            let file_type = entry
                .file_type()
                .map_err(|e| anyhow::anyhow!("gate manifest stat failed: {e}"))?;
            let skipped_name = entry
                .file_name()
                .to_str()
                .is_some_and(|name| SKIPPED_DIRS.contains(&name));
            if file_type.is_symlink() {
                if skipped_name {
                    continue;
                }
                anyhow::bail!("gate manifest contains a symlink; refusing to guess its target");
            }
            if file_type.is_dir() {
                if skipped_name {
                    continue;
                }
                stack.push(entry.path());
            } else if file_type.is_file() {
                paths.push(entry.path());
                if paths.len() > MAX_COMPLETE_FILES {
                    anyhow::bail!(
                        "gate manifest over the {MAX_COMPLETE_FILES}-file cap; refusing to truncate the file list"
                    );
                }
            } else {
                anyhow::bail!("gate manifest contains an unsupported entry; refusing to skip it");
            }
        }
    }
    paths.sort();
    let mut manifest = TextManifest::default();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut total_text: u64 = 0;
    for path in paths {
        let rel = path
            .strip_prefix(root)
            .map_err(|_| anyhow::anyhow!("gate manifest escaped its root"))?;
        let mut rel_parts = Vec::new();
        for component in rel.components() {
            rel_parts.push(
                component
                    .as_os_str()
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("gate manifest path is not valid UTF-8"))?,
            );
        }
        let rel = rel_parts.join("/");
        if !is_valid_manifest_path(&rel) {
            anyhow::bail!("gate manifest path is invalid; refusing to send it");
        }
        if !seen.insert(rel.clone()) {
            anyhow::bail!("gate manifest path is duplicated; refusing to send it");
        }
        let (bytes, sha256) = if is_reviewable_path(&rel) {
            let mut file = std::fs::File::open(&path)
                .map_err(|e| anyhow::anyhow!("gate manifest cannot read {rel}: {e}"))?;
            let mut content = Vec::new();
            file.by_ref()
                .take(MAX_REVIEWABLE_FILE_BYTES + 1)
                .read_to_end(&mut content)
                .map_err(|e| anyhow::anyhow!("gate manifest cannot read {rel}: {e}"))?;
            if content.len() as u64 > MAX_REVIEWABLE_FILE_BYTES {
                anyhow::bail!(
                    "gate manifest reviewable file {rel} over the {} KiB per-file cap",
                    MAX_REVIEWABLE_FILE_BYTES / 1024
                );
            }
            if is_binary_text(&content) {
                anyhow::bail!("gate manifest reviewable file {rel} is binary; refusing to send it");
            }
            let text = std::str::from_utf8(&content).map_err(|_| {
                anyhow::anyhow!("gate manifest reviewable file {rel} is not valid UTF-8")
            })?;
            total_text = total_text.saturating_add(content.len() as u64);
            if total_text > MAX_REVIEWABLE_TEXT_BYTES {
                anyhow::bail!(
                    "gate manifest reviewable text over the {} MiB total cap",
                    MAX_REVIEWABLE_TEXT_BYTES / (1024 * 1024)
                );
            }
            let sha256 = hex_bytes(&Sha256::digest(&content));
            manifest.text.insert(rel.clone(), text.to_string());
            (content.len() as u64, sha256)
        } else {
            let mut file = std::fs::File::open(&path)
                .map_err(|e| anyhow::anyhow!("gate manifest cannot read {rel}: {e}"))?;
            let mut hasher = Sha256::new();
            let mut buf = [0u8; 8192];
            let mut bytes: u64 = 0;
            loop {
                let n = file
                    .read(&mut buf)
                    .map_err(|e| anyhow::anyhow!("gate manifest cannot read {rel}: {e}"))?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                bytes = bytes.saturating_add(n as u64);
            }
            (bytes, hex_bytes(&hasher.finalize()))
        };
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
        uses_complete_manifest(cfg),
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
    fail_closed_on_oversize: bool,
) -> GateVerdict {
    let body = match serde_json::to_vec(request) {
        Ok(body) => body,
        Err(e) => {
            return error_verdict(on_error, format!("gate request does not serialize: {e}"));
        }
    };
    // Cloud profile: the serialized request must fit the receiver's
    // body cap before anything is sent. This refuses regardless of the
    // on_error policy — escaping can push an in-caps manifest past the
    // receiver bound, and an allow-on-error must never wave content
    // through unreviewed.
    if fail_closed_on_oversize && body.len() as u64 > MAX_CLOUD_REQUEST_BYTES {
        return GateVerdict {
            proceed: false,
            decision: "error-deny".to_string(),
            log_line: format!(
                "publish gate: gate request over the {} MiB cap (failing closed)",
                MAX_CLOUD_REQUEST_BYTES / (1024 * 1024)
            ),
            latency_ms: 0,
        };
    }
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
/// readable through `GET /api/v1/audit`, so it carries outcomes, never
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

    fn write_under(root: &Path, rel: &str, content: impl AsRef<[u8]>) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, content).unwrap();
    }

    #[test]
    fn sampled_manifest_bounds_a_large_file() {
        use sha2::Digest;
        let dir = crate::testutil::TempDir::new("noite-gate-sampled-large");
        let root = dir.path();
        // Past the excerpt cutoff: coordinates and a full-content hash
        // travel, but only the bounded head is ever buffered.
        let big: Vec<u8> = (0..262_144u32).map(|i| (i % 251) as u8).collect();
        write_under(root, "bundle.js", &big);
        write_under(root, "index.html", "<h1>hi</h1>");
        let manifest = build_text_manifest(root).expect("sampled manifest builds");
        let entry = manifest
            .files
            .iter()
            .find(|f| f.path == "bundle.js")
            .expect("the large file keeps its coordinates");
        assert_eq!(entry.bytes, big.len() as u64);
        assert_eq!(
            entry.sha256,
            hex_bytes(&Sha256::digest(&big)),
            "the hash covers the whole file, not just the buffered head"
        );
        assert!(
            !manifest.text.contains_key("bundle.js"),
            "an over-cutoff file contributes coordinates only, no excerpt"
        );
        assert_eq!(
            manifest.text.get("index.html").map(String::as_str),
            Some("<h1>hi</h1>"),
            "small files are still excerpted"
        );
    }

    #[test]
    fn complete_manifest_is_cloud_only() {
        let mut cfg = crate::config::config_for_tests();
        assert!(
            !uses_complete_manifest(&cfg),
            "an unconfigured gate builds no manifest in any tenancy"
        );
        cfg.publish_gate_url = Some("http://127.0.0.1:9/gate".into());
        cfg.publish_gate_secret = Some("test-secret".into());
        assert!(
            !uses_complete_manifest(&cfg),
            "single tenancy keeps the sampled manifest"
        );
        cfg.tenancy = crate::config::Tenancy::Cloud;
        assert!(
            uses_complete_manifest(&cfg),
            "cloud tenancy with a configured gate sends the complete manifest"
        );
    }

    #[test]
    fn sampled_manifest_behavior_is_unchanged() {
        let dir = crate::testutil::TempDir::new("noite-gate-sampled-stays");
        let root = dir.path();
        write_under(root, "a.html", "a".repeat(10_000));
        for i in 0..2005 {
            write_under(root, &format!("f{i:04}.bin"), b"");
        }
        let manifest = build_text_manifest(root).expect("sampled manifest builds");
        assert_eq!(
            manifest.files.len(),
            MAX_MANIFEST_FILES,
            "sampled builder still truncates its file list"
        );
        assert_eq!(
            manifest.text.get("a.html").map(String::len),
            Some(EXCERPT_CAP),
            "sampled builder still excerpts instead of sending full text"
        );
    }

    #[test]
    fn complete_manifest_sends_full_reviewable_text() {
        use sha2::Digest;
        let dir = crate::testutil::TempDir::new("noite-gate-complete-full");
        let root = dir.path();
        let html = "a".repeat(10_000);
        let js = "b".repeat(100_000);
        write_under(root, "index.html", &html);
        write_under(root, "assets/app.js", &js);
        write_under(root, "empty.txt", b"");
        let bin = [0u8, 1, 255, 7];
        write_under(root, "data.bin", bin);
        let manifest = build_complete_text_manifest(root).expect("complete manifest builds");
        assert_eq!(
            manifest.text.get("index.html").map(String::as_str),
            Some(html.as_str()),
            "reviewable HTML travels in full, not excerpted"
        );
        assert_eq!(
            manifest.text.get("assets/app.js").map(String::as_str),
            Some(js.as_str()),
            "built JS travels in full"
        );
        assert_eq!(
            manifest.text.get("empty.txt").map(String::as_str),
            Some(""),
            "an empty reviewable file still carries an entry"
        );
        assert!(
            !manifest.text.contains_key("data.bin"),
            "non-reviewable content never travels as text"
        );
        let bin_file = manifest
            .files
            .iter()
            .find(|f| f.path == "data.bin")
            .expect("binary coordinates travel");
        assert_eq!(bin_file.bytes, bin.len() as u64);
        assert_eq!(bin_file.sha256, hex_bytes(&Sha256::digest(bin)));
    }

    #[test]
    fn complete_manifest_classification_matches_a_built_tree() {
        let dir = crate::testutil::TempDir::new("noite-gate-complete-classes");
        let root = dir.path();
        for rel in [
            "index.html",
            "assets/app.js",
            "assets/data.json",
            "data.json",
            "manifest.webmanifest",
            "dist/client/page.html",
            "dist/server/app.js",
            "dist/data.json",
            "dist/page.html",
            "src/worker.ts",
            "notes.md",
            "query.sql",
            "icon.svg",
        ] {
            write_under(root, rel, "copy");
        }
        for rel in [
            "src/app.test.js",
            "style.css",
            "image.png",
            ".well-known/assetlinks.json",
            ".hidden/app.js",
            "dir/.cache/x.ts",
            "page.htm",
            "notes.markdown",
            "app.mts",
            "assets/other.webmanifest",
        ] {
            write_under(root, rel, "copy");
        }
        let manifest = build_complete_text_manifest(root).expect("complete manifest builds");
        let text_paths: Vec<&str> = manifest.text.keys().map(String::as_str).collect();
        assert_eq!(
            text_paths,
            vec![
                "assets/app.js",
                "assets/data.json",
                "data.json",
                "dist/client/page.html",
                "dist/data.json",
                "dist/page.html",
                "dist/server/app.js",
                "icon.svg",
                "index.html",
                "manifest.webmanifest",
                "notes.md",
                "query.sql",
                "src/worker.ts",
            ],
            "mirrors the receiver's cloud classification: built JSON and any dist/ class are reviewable; dot-segments, test scripts and non-class extensions are not"
        );
        assert_eq!(
            manifest.files.len(),
            23,
            "every file still carries coordinates"
        );
    }

    #[test]
    fn complete_manifest_never_sends_credential_files() {
        let dir = crate::testutil::TempDir::new("noite-gate-complete-creds");
        let root = dir.path();
        write_under(root, "index.html", "<h1>hi</h1>");
        write_under(root, ".env", "SECRET=hunter2");
        write_under(root, "prod.env", "SECRET=hunter2");
        write_under(root, "config/credentials.json", "{\"token\":\"hunter2\"}");
        write_under(root, "tls/server.pem", "hunter2");
        let manifest = build_complete_text_manifest(root).expect("complete manifest builds");
        for rel in [
            ".env",
            "prod.env",
            "config/credentials.json",
            "tls/server.pem",
        ] {
            assert!(
                manifest.files.iter().any(|f| f.path == rel),
                "{rel} keeps its coordinates"
            );
            assert!(
                !manifest.text.contains_key(rel),
                "{rel} content never travels"
            );
        }
        assert!(
            manifest.text.values().all(|v| !v.contains("hunter2")),
            "no credential value leaks into any text entry"
        );
    }

    #[test]
    fn complete_manifest_fails_over_the_file_cap() {
        let dir = crate::testutil::TempDir::new("noite-gate-complete-files");
        let root = dir.path();
        for i in 0..=MAX_COMPLETE_FILES {
            write_under(root, &format!("f{i:04}.txt"), "x");
        }
        let err = build_complete_text_manifest(root)
            .expect_err("over the file cap must refuse, never truncate");
        assert!(
            err.to_string().contains("file cap"),
            "error names the cap: {err:#}"
        );
    }

    #[test]
    fn complete_manifest_carries_a_chunky_framework_file_in_full() {
        // void-debug's `virtual_void-routes` chunk (877,901 B) sits
        // between the old 256 KiB per-file cap and the 1 MiB cap: it
        // must travel in full, never refused or truncated. A file at
        // exactly the cap travels too.
        let dir = crate::testutil::TempDir::new("noite-gate-complete-chunky");
        write_under(
            dir.path(),
            "assets/virtual_void-routes.js",
            vec![b'a'; 877_901],
        );
        write_under(
            dir.path(),
            "assets/at-cap.js",
            vec![b'b'; MAX_REVIEWABLE_FILE_BYTES as usize],
        );
        let manifest = build_complete_text_manifest(dir.path())
            .expect("a chunky framework file at or under the cap must travel in full");
        assert_eq!(
            manifest.text["assets/virtual_void-routes.js"].len(),
            877_901,
            "the 877,901 B chunk travels untruncated"
        );
        assert_eq!(
            manifest.text["assets/at-cap.js"].len() as u64,
            MAX_REVIEWABLE_FILE_BYTES,
            "a file at exactly the per-file cap travels untruncated"
        );
    }

    #[test]
    fn complete_manifest_fails_over_reviewable_caps() {
        let dir = crate::testutil::TempDir::new("noite-gate-complete-bigfile");
        write_under(
            dir.path(),
            "index.html",
            vec![b'a'; (MAX_REVIEWABLE_FILE_BYTES + 1) as usize],
        );
        let err = build_complete_text_manifest(dir.path())
            .expect_err("one reviewable file over its cap must refuse");
        assert!(
            err.to_string().contains("per-file cap"),
            "error names the per-file cap: {err:#}"
        );

        let dir = crate::testutil::TempDir::new("noite-gate-complete-bigtext");
        let chunk = vec![b'b'; MAX_REVIEWABLE_FILE_BYTES as usize];
        let files = MAX_REVIEWABLE_TEXT_BYTES / MAX_REVIEWABLE_FILE_BYTES + 1;
        for i in 0..files {
            write_under(dir.path(), &format!("page{i:02}.html"), &chunk);
        }
        let err = build_complete_text_manifest(dir.path())
            .expect_err("reviewable text over the total cap must refuse");
        assert!(
            err.to_string().contains("total cap"),
            "error names the total cap: {err:#}"
        );
    }

    #[test]
    fn complete_manifest_rejects_binary_or_non_utf8_reviewable_text() {
        let dir = crate::testutil::TempDir::new("noite-gate-complete-binary");
        write_under(dir.path(), "index.html", [b'<', 0, b'h', 0xFF]);
        let err = build_complete_text_manifest(dir.path())
            .expect_err("binary reviewable content must refuse");
        assert!(
            err.to_string().contains("binary"),
            "error names the binary kind: {err:#}"
        );

        let dir = crate::testutil::TempDir::new("noite-gate-complete-c0");
        write_under(dir.path(), "app.js", [b'a', 0x0c, b'b', 0x7f]);
        let err = build_complete_text_manifest(dir.path())
            .expect_err("C0/DEL controls in reviewable content must refuse");
        assert!(
            err.to_string().contains("binary"),
            "error names the binary kind: {err:#}"
        );

        let dir = crate::testutil::TempDir::new("noite-gate-complete-utf8");
        write_under(dir.path(), "app.js", [0xFF, b'a']);
        let err = build_complete_text_manifest(dir.path())
            .expect_err("non-UTF-8 reviewable content must refuse");
        assert!(
            err.to_string().contains("UTF-8"),
            "error names the encoding kind: {err:#}"
        );
    }

    #[test]
    fn complete_manifest_rejects_symlinks_and_invalid_paths() {
        let dir = crate::testutil::TempDir::new("noite-gate-complete-symlink");
        write_under(dir.path(), "index.html", "hi");
        std::os::unix::fs::symlink(dir.path().join("index.html"), dir.path().join("link.html"))
            .unwrap();
        let err = build_complete_text_manifest(dir.path())
            .expect_err("a symlink must refuse instead of silently dropping a file");
        assert!(
            err.to_string().contains("symlink"),
            "error names the symlink kind: {err:#}"
        );

        let dir = crate::testutil::TempDir::new("noite-gate-complete-badpath");
        write_under(dir.path(), "bad\\name.html", "hi");
        let err = build_complete_text_manifest(dir.path())
            .expect_err("a backslash path is invalid on the wire and must refuse");
        assert!(
            err.to_string().contains("invalid"),
            "error names the invalid path kind: {err:#}"
        );
    }

    #[tokio::test]
    async fn cloud_oversize_request_is_refused_before_http_even_on_allow() {
        let stub = gate_stub("allow").await;
        let mut cfg = gated_cfg(&stub);
        cfg.tenancy = crate::config::Tenancy::Cloud;
        cfg.publish_gate_on_error = PublishGateOnError::Allow;
        let mut request = test_request();
        // 8 MiB of quotes serializes past 16 MiB (each quote escapes).
        request.text = BTreeMap::from([("index.html".to_string(), "\"".repeat(8 * 1024 * 1024))]);
        let verdict = consult(&cfg, &request).await;
        assert!(
            !verdict.proceed,
            "a cloud oversize request refuses even under on_error=allow: {}",
            verdict.log_line
        );
        assert_eq!(verdict.decision, "error-deny");
        assert!(
            verdict.log_line.contains("16 MiB"),
            "log line names the cap: {}",
            verdict.log_line
        );
        assert!(
            stub.seen.lock().unwrap().is_empty(),
            "no request reaches the hook"
        );
    }
}
