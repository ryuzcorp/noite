//! Git smart-HTTP adapter: stock `git push`/`fetch` → local bare → S3 tip bundles.
//!
//! Clients talk HTTP Basic (`git` / opaque runner grant as password). The
//! runner resolves the project from the URL slug first, then authenticates
//! the grant locally against runner SQLite
//! (`crate::authority::authenticate`) and checks one scope per operation:
//! `ProjectRead` for fetch (`upload-pack`, including its `info/refs`
//! advertisement) and `ProjectDeploy` for push (`receive-pack`, including
//! its advertisement). There is no control-worker round-trip, no
//! push-to-create, and no bearer or legacy-key fallback: an unknown slug is
//! a plain 404, an unknown/revoked grant or a missing scope is a uniform
//! 401, and a datastore failure fails closed (5xx, never served).
//!
//! Git ref implications of target grants: git authorizes at project level
//! (`allows(scope, Some(app.id), None)`), so a grant scoped to a narrower
//! target (e.g. a preview environment) does not confer fetch or push access.
//! Only an untargeted project grant — or instance admin, which additionally
//! restores the old `admin` push policy (force-push, delete, protected
//! `main`) while plain `ProjectDeploy` keeps the `push` policy
//! (create + fast-forward only) — satisfies the check.
//!
//! Object layout stays `git/{slug}/refs/heads/<branch>/<sha>.bundle` plus one
//! `git/{slug}/MANIFEST.json` linearization point, so tip-poll and deploy keep
//! working without git-remote-s3 on the client.
//!
//! Push hardening (walgit-inspired): the request head is parsed before git runs
//! so per-role policy (`push` = create + fast-forward only, `admin` = anything)
//! rejects before mutation; pushes to one slug are serialized by an in-process
//! mutex; all ref bundles land first and the manifest flips once, so readers
//! never see a half-written push.
//!
//! Cross-app races close with the slug guard: reads hold the runner's
//! per-slug lock from app-id revalidation through the git process itself, so
//! a rename or purge cannot repoint the slug mid-read; the write path
//! re-authenticates the bearer at the mutation boundary (after the upload and
//! the guard), so a grant revoked mid-push refuses before any ref moves.
//! Pushes audit who landed what (`git.receive-pack` rows keyed by the
//! grant's principal/grant ids, one per landed tip plus refusals and errors,
//! never secrets). Audit rows are observational: SQLite and S3 share no
//! transaction, so nothing here claims cross-store atomicity — admission is
//! recorded before mutation, the durable outcome after.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use axum::{
    body::{Body, Bytes},
    extract::{Path as AxumPath, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use base64::Engine;
use http_body_util::BodyExt;
use serde::Deserialize;

use crate::authority::audit::{write_audit, AuditEntry};
use crate::authority::{Access, Scope};
use crate::config::Config;
use crate::db;
use crate::git::git_policy;
use crate::host::exec;
use crate::models::App;
use crate::AppState;

const GIT_USER: &str = "git";

#[derive(Debug, Deserialize)]
pub struct InfoRefsQuery {
    pub service: Option<String>,
}

/// What `authorize` resolved for one request: the row the bearer was checked
/// against. Callers re-resolve under the slug guard before touching any repo.
struct Authed {
    app: App,
}

/// The write grant re-checked at the mutation boundary: the bearer that
/// passed `authorize` before a (possibly large) upload may have been revoked
/// — or narrowed to another project — while the body streamed or the push
/// waited on the slug lock. A grant that is gone or no longer covers this
/// project refuses here, before git touches any ref. Datastore failures fail
/// closed; the returned [`Access`] carries the principal/grant ids the push
/// audits under.
#[allow(clippy::result_large_err)]
async fn revalidate_write(
    state: &AppState,
    headers: &HeaderMap,
    app_id: &str,
) -> Result<Access, Response> {
    let Some(token) = decode_basic(headers).and_then(|(user, pass)| extract_grant(&user, &pass))
    else {
        return Err(unauthorized());
    };
    let access: Access = match crate::authority::authenticate(&state.pool, &token).await {
        Ok(Some(access)) => access,
        Ok(None) => return Err(unauthorized()),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "git receive: grant revalidation failed");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response());
        }
    };
    if !access.allows(Scope::ProjectDeploy, Some(app_id), None) {
        return Err(unauthorized());
    }
    Ok(access)
}

/// Record permission to start the external Git write at one SQLite commit
/// point. The grant's scope and resource are immutable and already checked;
/// a revocation or expiry before this statement refuses admission. Once
/// admitted, an in-flight Git operation is not interrupted by revocation.
async fn admit_push(
    pool: &sqlx::SqlitePool,
    access: &Access,
    project_id: &str,
) -> sqlx::Result<bool> {
    let now = crate::models::now_iso();
    sqlx::query(
        "INSERT INTO audit_log (ts, actor_id, grant_id, action, project_id, outcome, scopes)
         SELECT ?, g.principal_id, g.id, 'git.receive-pack', ?, 'admitted', g.scopes
         FROM grant g JOIN principal p ON p.id = g.principal_id
         WHERE g.id = ? AND g.principal_id = ? AND g.revoked_at IS NULL
           AND (g.expires_at IS NULL OR g.expires_at > ?) AND p.disabled_at IS NULL",
    )
    .bind(&now)
    .bind(project_id)
    .bind(&access.grant_id)
    .bind(&access.principal_id)
    .bind(&now)
    .execute(pool)
    .await
    .map(|done| done.rows_affected() == 1)
}

/// Outcome audit. A failure to record the final outcome cannot roll back an
/// already durable S3 write; the committed admission remains visible.
async fn audit_push(
    pool: &sqlx::SqlitePool,
    access: &Access,
    project_id: &str,
    sha: Option<&str>,
    outcome: &str,
) {
    let entry = AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: "git.receive-pack".to_string(),
        project_id: Some(project_id.to_string()),
        target_id: None,
        sha: sha.map(str::to_string),
        outcome: outcome.to_string(),
        scopes: access.scopes.clone(),
    };
    if let Err(e) = write_audit(pool, &entry).await {
        tracing::warn!(error = %format!("{e:#}"), "git receive: audit write failed");
    }
}

/// The scope each advertised service needs: fetching (clone/fetch) reads,
/// pushing deploys. Unknown services are refused before any auth runs.
fn scope_for_service(service: &str) -> Option<Scope> {
    match service {
        "git-upload-pack" => Some(Scope::ProjectRead),
        "git-receive-pack" => Some(Scope::ProjectDeploy),
        _ => None,
    }
}

// The Err variant carries a full Response (over the lint's size budget),
// but every construction site and all three callers already speak Response
// and the error path runs at most once per request — boxing would churn
// nine sites for no measurable gain.
#[allow(clippy::result_large_err)]
async fn authorize(
    state: &AppState,
    slug: &str,
    headers: &HeaderMap,
    scope: Scope,
) -> Result<Authed, Response> {
    let Some((user, pass)) = decode_basic(headers) else {
        return Err(unauthorized());
    };
    let Some(token) = extract_grant(&user, &pass) else {
        return Err(unauthorized());
    };
    let app = match db::get_app_by_slug(&state.pool, slug).await {
        Ok(Some(app)) => app,
        Ok(None) => return Err(unauthorized()),
        Err(e) => {
            tracing::warn!(slug = %slug, error = %format!("{e:#}"), "git-auth: project lookup failed");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response());
        }
    };
    let access: Access = match crate::authority::authenticate(&state.pool, &token).await {
        Ok(Some(access)) => access,
        Ok(None) => return Err(unauthorized()),
        Err(e) => {
            tracing::warn!(slug = %slug, error = %format!("{e:#}"), "git-auth: grant lookup failed");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response());
        }
    };
    // Uniform 401 on a missing scope: a valid grant for another project reads
    // exactly like no grant, so scope failures are not a project oracle.
    if !access.allows(scope, Some(&app.id), None) {
        return Err(unauthorized());
    }
    Ok(Authed { app })
}

/// The platform operator token for one proxied call, or the 500 the handler
/// answers when the instance cannot mint one (missing master key, sealed row
/// that no longer opens): fail closed, never unauthenticated.
#[allow(clippy::result_large_err)]
async fn platform_token(state: &AppState) -> Result<String, Response> {
    match crate::source::platform::platform_operator_token(&state.pool, &state.config).await {
        Ok(token) => Ok(token),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "git proxy: operator token unavailable");
            Err((StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response())
        }
    }
}

/// Canonical push-mirror path (`Wal::mirror_path`): `<work>/git-http/<slug>.git`,
/// holding the real pushed refs. Writers go through the WAL under the slug
/// lock; lock-free readers (the deploy driver's ancestry probe) may read refs
/// directly — a concurrent push only ever shows the previous ref. Tests seed
/// bare mirrors at this path directly.
pub fn http_bare(cfg: &Config, slug: &str) -> PathBuf {
    exec::work_root(cfg)
        .join("git-http")
        .join(format!("{slug}.git"))
}

fn pkt_line(payload: &str) -> Vec<u8> {
    pkt_line_bytes(payload.as_bytes())
}

fn pkt_line_bytes(payload: &[u8]) -> Vec<u8> {
    let total = payload.len() + 4;
    let mut out = format!("{total:04x}").into_bytes();
    out.extend_from_slice(payload);
    out
}

fn decode_basic(headers: &HeaderMap) -> Option<(String, String)> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let b64 = raw.strip_prefix("Basic ")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()?;
    let decoded = String::from_utf8(bytes).ok()?;
    let (user, pass) = decoded.split_once(':')?;
    Some((user.to_string(), pass.to_string()))
}

/// The Basic convention: username `git`, opaque runner grant as password. The
/// password is the whole credential — legacy fallbacks (the bare user as key,
/// profile API keys, bearer tokens) are refused.
fn extract_grant(user: &str, pass: &str) -> Option<String> {
    if user != GIT_USER || pass.is_empty() {
        return None;
    }
    Some(pass.to_string())
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Basic realm=\"noite-git\"")],
        "unauthorized",
    )
        .into_response()
}

/// Create a bare repo whose HEAD points at the default branch (A0), so a fresh
/// repo advertises "empty repository" (+ push instructions) instead of an
/// unborn `master`, and a browser commit can create `main`.
pub(crate) async fn init_bare(repo: &Path) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(repo).await?;
    let path = repo.to_string_lossy().into_owned();
    let branch = format!("--initial-branch={}", crate::git::forge::DEFAULT_BRANCH);
    exec::run_cmd(
        "git",
        &["init", "--bare", &branch, &path],
        None,
        &[],
        Duration::from_secs(30),
    )
    .await?;
    Ok(())
}

/// A0: initialize both bare mirrors a new app owns — the push mirror the Git
/// adapter writes and the source mirror previews/deploys read — with HEAD at
/// the default branch. `apps.create` calls this before the row lands, so a
/// fresh app never has an unborn default branch. The caller holds the slug's
/// lock, so the locked sync variant runs here: re-taking it would
/// self-deadlock.
pub(crate) async fn init_repos(state: &AppState, slug: &str) -> anyhow::Result<()> {
    state.wal.ensure_synced_locked(slug).await?;
    let source = crate::deploy::source::bare_repo(&state.config, slug);
    if !source.join("HEAD").exists() {
        init_bare(&source).await?;
    }
    Ok(())
}

/// The reserved hidden preview namespace. Nothing writes it any more, the
/// boot sweep deletes what an upgrade left, every caller-ref surface refuses
/// it, and the Git advertisement and fetch paths hide it.
pub const PREVIEW_REF_PREFIX: &str = "refs/previews/";

/// The draft namespace (`POST /api/v1/projects/{id}/commits` with a draft
/// target). Drafts move only through the commits API (compare-and-swap
/// writes, promotion to `main`); the Git advertisement and fetch paths hide
/// them exactly like the retired preview namespace, and the push policy
/// below refuses them to non-admin roles.
pub const DRAFT_REF_PREFIX: &str = "refs/drafts/";

/// Runner-owned hidden namespaces: build-input pins (`refs/noite/builds/`)
/// and Void upload staging (`refs/noite/uploads/`), plus the drafts API
/// namespace above. Nothing but server-side code may write here (the pins
/// move through `push_objects` with the operator token, never a user
/// grant), and no read surface advertises or serves them: the fetch paths
/// hide them by name, and the push policy below refuses them to every
/// role, admins included.
pub const RESERVED_REF_PREFIXES: &[&str] = &["refs/noite/", "refs/drafts/"];

/// True for a ref no read surface may advertise or serve: the reserved
/// runner-owned namespaces above, plus the retired preview namespace the
/// boot sweep is still deleting.
pub fn is_hidden_ref(name: &str) -> bool {
    RESERVED_REF_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || name.starts_with(PREVIEW_REF_PREFIX)
        || name.strip_suffix("^{}").is_some_and(is_hidden_ref)
}

/// Every ref the runner tracks in a mirror: branches and tags.
pub(crate) async fn list_refs(bare: &Path) -> anyhow::Result<HashMap<String, String>> {
    let out = exec::run_cmd(
        "git",
        &[
            &format!("--git-dir={}", bare.display()),
            "show-ref",
            "--heads",
            "--tags",
        ],
        None,
        &[],
        Duration::from_secs(15),
    )
    .await;
    let text = out.unwrap_or_default();
    let mut map = HashMap::new();
    for line in text.lines() {
        let Some((sha, name)) = line.split_once(' ') else {
            continue;
        };
        map.insert(name.trim().to_string(), sha.trim().to_lowercase());
    }
    Ok(map)
}

pub async fn info_refs(
    State(state): State<AppState>,
    AxumPath(slug): AxumPath<String>,
    Query(q): Query<InfoRefsQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(service) = q.service.as_deref() else {
        return (StatusCode::FORBIDDEN, "service required").into_response();
    };
    let Some(scope) = scope_for_service(service) else {
        return (StatusCode::FORBIDDEN, "unsupported service").into_response();
    };
    let Authed { app } = match authorize(&state, &slug, &headers, scope).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    // One-shot legacy migration: a project whose import has not verified
    // refuses here, before any read or write reaches the node.
    if let Err((status, message)) =
        crate::source::import::require_imported(&state.pool, &app.id).await
    {
        return (status, message).into_response();
    }
    // The guard stays held across the proxy call below: a rename or purge
    // cannot repoint the slug at another app's repo mid-read. The repo is
    // keyed by project id, so the guard only protects the slug-to-app mapping
    // the bearer was authorized for.
    let _guard = state.wal.lock(&slug).await;
    match db::get_app_by_slug(&state.pool, &slug).await {
        Ok(Some(current)) if current.id == app.id => {}
        Ok(_) => {
            return (
                StatusCode::CONFLICT,
                "the app was deleted or renamed; fetch again",
            )
                .into_response();
        }
        Err(e) => {
            tracing::warn!(slug = %slug, error = %format!("{e:#}"), "git-auth: project revalidation failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    let token = match platform_token(&state).await {
        Ok(token) => token,
        Err(r) => return r,
    };
    let name = crate::source::proxy::repo_for(&app.id);
    let base = crate::source::proxy::upstream_url(
        &crate::source::platform::public_base(&state.config),
        crate::source::identity::NAMESPACE,
        &name,
        "info/refs",
    );
    let url = format!("{base}?service={service}");
    // Hidden refs never reach the client: pins, drafts and retired preview
    // refs are filtered out of the advertisement by name, so a bearer can
    // neither discover nor negotiate them.
    match crate::source::proxy::forward_raw(
        reqwest::Method::GET,
        &url,
        &token,
        None,
        None,
        Vec::new(),
    )
    .await
    {
        Ok(answer) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, answer.content_type)],
            axum::body::Body::from(crate::source::proxy::filter_advertisement(&answer.body)),
        )
            .into_response(),
        Err(response) => response,
    }
}

pub async fn upload_pack(
    State(state): State<AppState>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Authed { app } = match authorize(&state, &slug, &headers, Scope::ProjectRead).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    // Same migration gate as the advertisement: an unverified project
    // refuses the fetch instead of serving a half-migrated repo.
    if let Err((status, message)) =
        crate::source::import::require_imported(&state.pool, &app.id).await
    {
        return (status, message).into_response();
    }
    // Same guard as the advertisement: the fetch reads only the repo the
    // bearer was authorized for, even across a concurrent rename or purge.
    let _guard = state.wal.lock(&slug).await;
    match db::get_app_by_slug(&state.pool, &slug).await {
        Ok(Some(current)) if current.id == app.id => {}
        Ok(_) => {
            return (
                StatusCode::CONFLICT,
                "the app was deleted or renamed; fetch again",
            )
                .into_response();
        }
        Err(e) => {
            tracing::warn!(slug = %slug, error = %format!("{e:#}"), "git-auth: project revalidation failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    // The fetch is served from the runner's mirror, not proxied: hidden
    // refs (`refs/noite/*` pins/uploads, `refs/drafts/*`, retired
    // `refs/previews/*`) must be neither advertised nor fetchable, and a
    // proxy cannot enforce `want <sha>` (the sha names no ref). The mirror
    // syncs from the node first, then a local `upload-pack` with
    // `uploadpack.hideRefs` enforces the hiding exactly the way git does —
    // the advertisement filter above and this fetch cannot disagree.
    let bare = match crate::git::forge::read_mirror_for_app(&state, &app).await {
        Ok(bare) => bare,
        Err(e) => {
            tracing::warn!(slug = %app.slug, error = %format!("{e:#}"), "git fetch: mirror unavailable");
            return (
                StatusCode::BAD_GATEWAY,
                "noite: source backend unreachable; retry",
            )
                .into_response();
        }
    };
    let out = match tokio::process::Command::new("git")
        .arg("-c")
        .arg("uploadpack.hideRefs=refs/noite")
        .arg("-c")
        .arg("uploadpack.hideRefs=refs/drafts")
        .arg("-c")
        .arg("uploadpack.hideRefs=refs/previews")
        .arg("upload-pack")
        .arg("--stateless-rpc")
        .arg(&bare)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            tracing::warn!(slug = %app.slug, error = %e, "git fetch: upload-pack spawn failed");
            return (
                StatusCode::BAD_GATEWAY,
                "noite: source backend unreachable; retry",
            )
                .into_response();
        }
    };
    let output = async {
        let mut child = out;
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt as _;
            stdin.write_all(&body).await?;
            stdin.shutdown().await?;
        }
        child.wait_with_output().await
    };
    let output = match tokio::time::timeout(std::time::Duration::from_secs(300), output).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => {
            tracing::warn!(slug = %app.slug, error = %e, "git fetch: upload-pack io failed");
            return (
                StatusCode::BAD_GATEWAY,
                "noite: source backend unreachable; retry",
            )
                .into_response();
        }
        Err(_) => {
            tracing::warn!(slug = %app.slug, "git fetch: upload-pack timed out");
            return (
                StatusCode::BAD_GATEWAY,
                "noite: source backend unreachable; retry",
            )
                .into_response();
        }
    };
    if !output.status.success() {
        tracing::warn!(
            slug = %app.slug,
            error = %String::from_utf8_lossy(&output.stderr).trim(),
            "git fetch: upload-pack refused the request"
        );
        // Fail closed with a stable message: the request named a ref or sha
        // the caller may not read (hidden refs error here), or the mirror
        // disagreed with the node — either way nothing leaks which.
        return (
            StatusCode::FORBIDDEN,
            "noite: refused: the ref is not available to this token".to_string(),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/x-git-upload-pack-result")],
        axum::body::Body::from(output.stdout),
    )
        .into_response()
}

/// git's RPC probe (`remote-curl.c: probe_rpc`): when a push body exceeds
/// `http.postBuffer` (1 MiB default), git first POSTs a flush-only body to the
/// same receive-pack URL, and only streams the real pack (chunked, no
/// Content-Length) on a 200. The probe is exactly `0000` — anything else
/// without commands stays refused by `policy_head` below.
fn is_probe_request(body: &[u8]) -> bool {
    body == b"0000"
}

/// The empty receive-pack result the RPC probe gets: `unpack ok` and the
/// flush, shaped like git-http-backend's answer to an empty push. The client
/// discards it and streams the real pack; no ref is read or written.
fn probe_response() -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "application/x-git-receive-pack-result",
        )],
        [pkt_line("unpack ok\n"), b"0000".to_vec()].concat(),
    )
        .into_response()
}

/// Bytes of push head the policy layer reads before grant auth (order
/// below): enough for any realistic command section (~5000 ref updates). The
/// full body is never buffered pre-auth — in RAM (frames stream through) or
/// on disk (the pump stops here until auth succeeds).
const PUSH_HEAD_MAX: u64 = 1024 * 1024;

/// Spool files live in their own subdirectory of the work dir, so the boot
/// sweep below can clear crash leftovers without touching anything else.
const SPOOL_SUBDIR: &str = "push-spool";

/// The spool directory for this install. Created on demand by the first
/// push, cleared of crash leftovers at boot.
pub(crate) fn spool_dir(cfg: &Config) -> PathBuf {
    exec::work_root(cfg).join(SPOOL_SUBDIR)
}

/// Remove `push-*.pack` files (and `ff-*.quarantine` dirs) a killed runner left
/// in the spool dir (SIGKILL skips every `Drop`). Runs once at boot; anything
/// else in the directory is left alone.
pub(crate) async fn sweep_orphaned_spools(dir: &Path) -> usize {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(_) => return 0,
    };
    let mut swept = 0;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("push-")
            && name.ends_with(".pack")
            && tokio::fs::remove_file(entry.path()).await.is_ok()
        {
            swept += 1;
        }
    }
    swept
}
/// A push body spooled to disk under the work dir: the full request in a
/// temp file, the head (through the first flush, bounded by PUSH_HEAD_MAX)
/// in memory for the policy layer. The file is removed on drop, so pre-auth
/// refusals, 413s and crashes all clean it.
struct SpooledPush {
    path: PathBuf,
    head: Vec<u8>,
}

impl Drop for SpooledPush {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
/// The pump behind [`SpooledPush`]: frames stream into the temp file with a
/// running byte count, so the pack is never held in RAM. The temp file
/// exists from creation, so dropping the pump on any pre-finish exit (413,
/// 403, 401, crash) removes it — the guard below only covers the finished
/// push, which `receive_pack` drops after git runs.
struct SpoolPump {
    file: tokio::fs::File,
    path: Option<PathBuf>,
    len: u64,
    head: Vec<u8>,
    /// Offset of the next length prefix the boundary walk has not parsed:
    /// the walk resumes there, so each head byte is scanned once.
    head_pos: usize,
    /// The pump stops here; the command section is not necessarily complete.
    head_done: bool,
    /// A flush packet ended the command section inside the bound: only then
    /// is the head valid policy input. A head that runs past the bound (or a
    /// malformed one) is refused even when it parses — the parser accepts a
    /// prefix cut at a packet boundary, which would let trailing commands
    /// bypass the policy while git still runs them.
    head_complete: bool,
    /// Refuse past this many bytes with 413: the worktree quota, since a
    /// bigger bundle could never deploy.
    cap: u64,
}

impl SpoolPump {
    async fn create(parent: &Path, cap: u64) -> anyhow::Result<Self> {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = parent.join(SPOOL_SUBDIR);
        tokio::fs::create_dir_all(&dir)
            .await
            .with_context(|| format!("create push spool dir {}", dir.display()))?;
        let name = format!(
            "push-{}-{}-{:016x}.pack",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            rand::random::<u64>()
        );
        let path = dir.join(name);
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .await
            .with_context(|| format!("create push spool {}", path.display()))?;
        Ok(Self {
            file,
            path: Some(path),
            len: 0,
            head: Vec::new(),
            head_pos: 0,
            head_done: false,
            head_complete: false,
            cap,
        })
    }

    /// Write one frame, 413 past the cap, and extend the boundary-walked
    /// head. The walk parses packet boundaries like the policy parser, so a
    /// `0000` inside a payload cannot end the head early.
    async fn write_frame(&mut self, data: &[u8]) -> Result<(), (StatusCode, String)> {
        use tokio::io::AsyncWriteExt as _;
        if self.len.saturating_add(data.len() as u64) > self.cap {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "noite: push exceeds the {}-byte worktree quota (RUNNER_BUILD_MAX_MB)",
                    self.cap
                ),
            ));
        }
        self.file.write_all(data).await.map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("noite: could not spool the push: {e:#}"),
            )
        })?;
        self.len += data.len() as u64;
        if !self.head_done {
            self.head.extend_from_slice(data);
            self.scan_head();
        }
        Ok(())
    }

    /// Walk packet boundaries from the last parsed prefix: a flush ends the
    /// head, the bound or a malformed prefix stops the scan (the policy
    /// parser refuses those — and a malformed prefix already decides it, so
    /// the pump stops pulling). Truncated prefixes simply wait for more data.
    fn scan_head(&mut self) {
        let mut pos = self.head_pos;
        while pos + 4 <= self.head.len() {
            let Ok(len) = usize::from_str_radix(
                std::str::from_utf8(&self.head[pos..pos + 4]).unwrap_or(""),
                16,
            ) else {
                // Present but unparseable: more bytes cannot fix these four.
                self.head_done = true;
                break;
            };
            if len == 0 {
                self.head.truncate(pos + 4);
                self.head_done = true;
                self.head_complete = true;
                return;
            }
            if len < 4 {
                // The parser bails on these the same way.
                self.head_done = true;
                break;
            }
            pos += len;
            if pos as u64 > PUSH_HEAD_MAX {
                break;
            }
        }
        self.head_pos = pos;
        if self.head.len() as u64 > PUSH_HEAD_MAX {
            self.head.truncate(PUSH_HEAD_MAX as usize);
            self.head_done = true;
        }
    }

    /// Poll `body` until the head is complete, the head bound lands, or the
    /// stream ends. True on a clean EOF (probes and small pushes end here —
    /// the caller keeps `body` for the rest after auth).
    async fn pump_head(&mut self, body: &mut Body) -> Result<bool, (StatusCode, String)> {
        while !self.head_done && self.len < PUSH_HEAD_MAX {
            match body.frame().await {
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        self.write_frame(data).await?;
                    }
                }
                Some(Err(_)) => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "noite: could not read the push body".to_string(),
                    ));
                }
                None => return Ok(true),
            }
        }
        Ok(false)
    }

    /// Poll the rest after auth, enforcing the cap.
    async fn pump_rest(&mut self, mut body: Body) -> Result<(), (StatusCode, String)> {
        while let Some(frame) = body.frame().await {
            match frame {
                Ok(frame) => {
                    if let Some(data) = frame.data_ref() {
                        self.write_frame(data).await?;
                    }
                }
                Err(_) => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "noite: could not read the push body".to_string(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Hand the spool to git. `tokio::fs::File` completes writes on a
    /// blocking thread: `write_all` returns once the last chunk is queued, not
    /// written, so the file must be flushed before git opens the path, or git
    /// can read a truncated pack. A late write error surfaces here too.
    async fn finish(mut self) -> Result<SpooledPush, (StatusCode, String)> {
        use tokio::io::AsyncWriteExt as _;
        if let Err(e) = self.file.flush().await {
            tracing::warn!(error = %e, "git receive: could not write the push spool");
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "noite: could not spool the push".to_string(),
            ));
        }
        let path = self.path.take().expect("spool path");
        Ok(SpooledPush {
            path,
            head: std::mem::take(&mut self.head),
        })
    }
}

impl Drop for SpoolPump {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The head the push policy works on, or the response receive-pack answers when
/// it cannot be read. NOITE-GIT-001: an unreadable head (malformed pkt-lines, a
/// ref name this layer cannot decode, or no commands at all) is refused — the
/// request is never handed to git with every check skipped.
#[allow(clippy::result_large_err)]
fn policy_head(body: &[u8]) -> Result<Vec<git_policy::PushCommand>, (StatusCode, String)> {
    let refused = (
        StatusCode::FORBIDDEN,
        "noite: refused: the push request could not be parsed".to_string(),
    );
    match git_policy::parse_receive_commands(body) {
        Ok(cmds) if !cmds.is_empty() => Ok(cmds),
        _ => Err(refused),
    }
}

pub async fn receive_pack(
    State(state): State<AppState>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    // The push cap is the platform node's own (`NOITE_SOURCE_MAX_PUSH_BYTES`,
    // enforced again upstream): a pack that does not fit can never land, so
    // it is refused at the door (413) instead of spooled past it. The floor
    // keeps probes and small pushes working when the knob is zeroed.
    let cap = state.config.source_max_push_bytes.max(1024 * 1024);
    // Phase one runs before any auth decision and stays bounded either way:
    // frames stream into the spool file (never RAM) and the pump stops at
    // the head, the head bound, or EOF. An unauthenticated client therefore
    // pins at most a head window of disk and memory — never the pack.
    let mut pump = match SpoolPump::create(&exec::work_root(&state.config), cap).await {
        Ok(pump) => pump,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    };
    let mut body = body;
    let _head_eof = match pump.pump_head(&mut body).await {
        Ok(eof) => eof,
        Err((status, message)) => return (status, message).into_response(),
    };
    // The RPC probe is not a push: constant empty answer, no auth, no DB, no
    // mutation. `pump_head` stops at the head without polling for EOF, so a
    // lone `0000` needs one more poll to prove it is the whole body: EOF
    // answers the probe, data is spooled for the refusal below, error 400s.
    // A head that ended at EOF already (empty or truncated body) falls
    // through to the policy refusal; the extra poll on it answers None at
    // once.
    if pump.len == 4 && is_probe_request(&pump.head) {
        match body.frame().await {
            None => return probe_response(),
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    if let Err((status, message)) = pump.write_frame(data).await {
                        return (status, message).into_response();
                    }
                }
            }
            Some(Err(_)) => {
                return (
                    StatusCode::BAD_REQUEST,
                    "noite: could not read the push body".to_string(),
                )
                    .into_response();
            }
        }
    }
    // The command section must end with a flush inside the bound: the policy
    // parser accepts a prefix cut at a packet boundary, so without this gate
    // a head past the bound would let trailing commands bypass the policy
    // while git still runs them.
    if !pump.head_complete {
        tracing::warn!(slug = %slug, "git receive: refused a head with no flush");
        return (
            StatusCode::FORBIDDEN,
            "noite: refused: the push request could not be parsed".to_string(),
        )
            .into_response();
    }
    // NOITE-GIT-001: the parsed head IS the policy input, so a head the policy
    // layer cannot read is refused outright — it is never handed to git with
    // every check skipped. This runs before `authorize`, so a malformed push
    // is refused on the bounded head alone, before any project lookup or
    // grant evaluation.
    let parsed = match policy_head(&pump.head) {
        Ok(cmds) => cmds,
        Err((status, message)) => {
            tracing::warn!(slug = %slug, "git receive: refused an unparseable request head");
            return (status, message).into_response();
        }
    };
    let Authed { app } = match authorize(&state, &slug, &headers, Scope::ProjectDeploy).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    // Same migration gate, before the body spools: an unverified project
    // refuses the push instead of writing history the import would clobber.
    if let Err((status, message)) =
        crate::source::import::require_imported(&state.pool, &app.id).await
    {
        return (status, message).into_response();
    }
    // Phase two runs only after auth, still under the cap; the finished
    // spool drops its file after git runs below.
    if let Err((status, message)) = pump.pump_rest(body).await {
        return (status, message).into_response();
    }
    let spooled = match pump.finish().await {
        Ok(spooled) => spooled,
        Err((status, message)) => return (status, message).into_response(),
    };
    // Serialize pushes per slug: policy + fast-forward checks stay valid
    // through git + S3 + manifest with no interleaving push. This is the
    // innermost lock (AppLock → the slug lock, see [`ryuz_git::GitSync`]):
    // rename/purge/create hold this same guard across their own moves and
    // wipes, so a push lands fully before or fully after those operations.
    let _push_guard = state.wal.lock(&app.slug).await;
    // The authorization above ran before the guard. A delete holds this guard
    // while it removes the row, and a create (or rename) can take it and put a
    // *different* app on the same slug while this push waited: hydrating and
    // writing now would land on the successor's repository. Require the row
    // the push was authorized for to still be the row behind this slug.
    match crate::db::get_app(&state.pool, &app.id).await {
        Ok(Some(current)) if current.slug == app.slug => {}
        Ok(_) => {
            return (
                StatusCode::CONFLICT,
                "rule push-policy: the app was deleted or renamed; fetch and push again"
                    .to_string(),
            )
                .into_response();
        }
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
    // A migration fence makes the project's source read-only: refuse the
    // push before git runs, so no ref moves and no bundle is published.
    if let Err(error) = crate::service::fence::require_writable(&state.pool, &app.id).await {
        return error.into_response();
    }
    // The bearer passed `authorize` before the upload and may have been
    // revoked — or narrowed to another project — while the body streamed or
    // the push waited on this guard. Re-authenticate at the mutation
    // boundary: a grant that is gone or no longer covers this project refuses
    // here, before git touches any ref. Everything below (policy role, audit
    // identity) derives from this check, not the pre-upload one.
    let access = match revalidate_write(&state, &headers, &app.id).await {
        Ok(access) => access,
        Err(r) => return r,
    };
    // The grant scope decided auth above; the push policy keeps its old shape:
    // plain `ProjectDeploy` pushes like the old `push` role, instance admin
    // like the old `admin` one. `git_policy` still speaks roles, so this is
    // the only translation point.
    let role = if access.allows(Scope::InstanceAdmin, None, None) {
        "admin"
    } else {
        "push"
    };
    // v2.1 outage mode (stack spec §6.2): while GitHub is unreachable, mirrored
    // upstream refs are read-only and authorized pushes land on
    // `refs/heads/local/*` only. Admins keep the full policy; everyone else
    // moves through the outage gate, which directs them at `local/<name>`.
    if role != "admin"
        && crate::git::mirror::outage_active(&state.pool)
            .await
            .unwrap_or(false)
    {
        let flags: Vec<(String, bool, bool)> = parsed
            .iter()
            .map(|cmd| {
                (
                    cmd.refname.clone(),
                    crate::git::git_policy::is_zero_oid(&cmd.new),
                    crate::git::git_policy::is_zero_oid(&cmd.old),
                )
            })
            .collect();
        let updates = crate::git::git_policy::updates_needing_ff(&parsed)
            .into_iter()
            .map(|(r, o, n)| (r.to_string(), o.to_string(), n.to_string()))
            .collect();
        match crate::git::mirror::check_local_push(&flags, updates) {
            // `NeedsFfCheck` used to fall through to the runner-side ancestry
            // probe; the platform node enforces fast-forward now, so both
            // outcomes that reach the node are allowed here.
            crate::git::mirror::LocalPush::Allow
            | crate::git::mirror::LocalPush::NeedsFfCheck(_) => {}
            crate::git::mirror::LocalPush::Deny(msg) => {
                audit_push(&state.pool, &access, &app.id, None, "refused").await;
                return (StatusCode::FORBIDDEN, msg).into_response();
            }
        }
    }
    // Ref-namespace authz (retired previews, drafts-API-only, `refs/heads/refs/`,
    // heads/tags-only below admin): evaluated before the forward. Everything
    // else — fast-forward, deletes — is the platform node's call per the
    // policy header below.
    if let Some(reason) = git_policy::protocol_namespace_refusal(&parsed, role == "admin") {
        audit_push(&state.pool, &access, &app.id, None, "refused").await;
        return (StatusCode::FORBIDDEN, reason).into_response();
    }
    // The role above maps to the node's per-request push policy: plain pushes
    // stay fast-forward-only, admins get full semantics. The node is the
    // single enforcer — refused refs come back as `ng` lines in the report,
    // never as runner-side 403s.
    let policy = crate::source::proxy::policy_for_role(role == "admin");
    match admit_push(&state.pool, &access, &app.id).await {
        Ok(true) => {}
        Ok(false) => return unauthorized(),
        Err(e) => {
            tracing::error!(error = %e, "git receive: could not audit push admission");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "noite: push admission unavailable",
            )
                .into_response();
        }
    }
    // The forward: the exact bytes the client sent (bounded by the cap at
    // admission) stream to the node's receive-pack with the operator token
    // and this push's policy. The spool drops its file on the way out.
    let token = match platform_token(&state).await {
        Ok(token) => token,
        Err(r) => return r,
    };
    let name = crate::source::proxy::repo_for(&app.id);
    let url = crate::source::proxy::upstream_url(
        &crate::source::platform::public_base(&state.config),
        crate::source::identity::NAMESPACE,
        &name,
        "git-receive-pack",
    );
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/x-git-receive-pack-request")
        .to_string();
    let body_bytes = match tokio::fs::read(&spooled.path).await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!(slug = %slug, error = %format!("{e:#}"), "git receive: spooled push unreadable");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "noite: could not forward the push".to_string(),
            )
                .into_response();
        }
    };
    let head = spooled.head.clone();
    drop(spooled);
    let answer = match crate::source::proxy::forward_raw(
        reqwest::Method::POST,
        &url,
        &token,
        Some(&content_type),
        Some(policy),
        body_bytes,
    )
    .await
    {
        Ok(answer) => answer,
        Err(response) => {
            audit_push(&state.pool, &access, &app.id, None, "error").await;
            return response;
        }
    };
    // The node answered with a receive-pack report: per-ref `ok`/`ng` lines
    // are the enforcement outcome. `ok` refs landed on the node; `ng` refs
    // were refused by the node's policy and never moved. SHAs come from the
    // parsed commands (the report names refs only).
    let (ok_refs, ng) = crate::source::proxy::parse_receive_report(&answer.body);
    for line in &ng {
        audit_push(&state.pool, &access, &app.id, None, "refused").await;
        tracing::info!(slug = %slug, report = %line, "git receive: node refused a ref");
    }
    let by_ref: std::collections::HashMap<&str, &git_policy::PushCommand> = parsed
        .iter()
        .map(|cmd| (cmd.refname.as_str(), cmd))
        .collect();
    let mut tips: Vec<(String, String)> = Vec::new();
    let mut deleted: Vec<(String, String)> = Vec::new();
    for refname in &ok_refs {
        match by_ref.get(refname.as_str()) {
            Some(cmd) if git_policy::is_zero_oid(&cmd.new) => {
                deleted.push((refname.clone(), cmd.old.clone()))
            }
            Some(cmd) => tips.push((refname.clone(), cmd.new.clone())),
            None => {
                tracing::warn!(slug = %slug, refname = %refname, "git receive: node confirmed a ref outside the parsed commands");
            }
        }
    }
    // The durable outcome, one row per landed tip (plus one per deleted ref,
    // keyed by its removed pre-image): which commits this grant actually
    // moved, under whose identity.
    for (_, sha) in &tips {
        audit_push(&state.pool, &access, &app.id, Some(sha), "ok").await;
    }
    for (_, old) in &deleted {
        audit_push(&state.pool, &access, &app.id, Some(old), "ok").await;
    }
    // Outage resume set (stack spec §6.2, v2.1): every local-only tip is
    // tracked in the mirror queue, so the reconnect pass reconciles
    // exactly what moved while GitHub was unreachable. Best-effort:
    // a dropped enqueue never fails the push it records.
    for (git_ref, sha) in &tips {
        if git_ref.starts_with(crate::git::mirror::LOCAL_REF_PREFIX) {
            if let Err(e) =
                crate::git::mirror::enqueue_sync(&state.pool, &app.id, git_ref, sha).await
            {
                tracing::warn!(refname = %git_ref, error = %e, "mirror queue enqueue failed");
            }
        }
    }
    // A deleted ref's environment is torn down on its own task, so the push
    // does not wait for a fleet drain.
    let deleted_refs: Vec<String> = deleted.iter().map(|(r, _)| r.clone()).collect();
    crate::transfer::env_teardown::on_refs_deleted(&state, &app, &deleted_refs).await;
    // Post-push mirror sync: pull every landed tip into the deploy mirror now
    // (latency), while the tip notification itself travels through the
    // platform webhook — never both, so a push deploys exactly once. A sync
    // failure only warns: the webhook tip still deploys via fetch-by-sha.
    if !tips.is_empty() {
        let mirror = crate::source::mirror::bare_repo(&state.config, &app.slug);
        if let Err(e) =
            crate::source::mirror::sync_mirror(&state.config, &token, &app.id, &mirror).await
        {
            tracing::warn!(slug = %app.slug, error = %format!("{e:#}"), "git receive: post-push mirror sync failed");
        }
    }
    // Native forge PRs are deleted in Farol (stack spec §2): GitHub owns pull
    // requests, so a push moves branch tips and nothing else follows them.
    // A created `main` prints the app URL as a `remote:` line, where the
    // client already looks for push feedback.
    let first_main_push = ok_refs.iter().any(|r| r == "refs/heads/main")
        && by_ref
            .get("refs/heads/main")
            .is_some_and(|cmd| git_policy::is_zero_oid(&cmd.old));
    let mut out = answer.body;
    if first_main_push && wants_sideband(&head) {
        let url = state.config.public_app_url(&app.subdomain);
        out = with_notes(out, &[format!("noite: {url}")]);
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, answer.content_type)],
        out,
    )
        .into_response()
}

/// The sideband channel git's demuxer prints to stderr (prefixed `remote: `).
const SIDE_BAND_PROGRESS: u8 = 2;

/// Whether the push asked for sideband progress. Without it our channel byte
/// would be read as a protocol line, so the note is skipped instead.
fn wants_sideband(body: &[u8]) -> bool {
    // The capability list rides the first command packet, far inside the head.
    let head = &body[..body.len().min(512)];
    head.windows(b"side-band-64k".len())
        .any(|w| w == b"side-band-64k")
}

/// Append sideband (`remote:`) lines to a receive-pack result. They go *before*
/// the final flush packet: the client stops reading at the flush, so a packet
/// appended after it would never be printed. A body without the flush is passed
/// through untouched (advisory output must never break a push).
fn with_notes(out: Vec<u8>, notes: &[String]) -> Vec<u8> {
    let Some(body) = out.strip_suffix(b"0000") else {
        return out;
    };
    let mut merged = body.to_vec();
    for note in notes {
        let mut payload = vec![SIDE_BAND_PROGRESS];
        payload.extend_from_slice(note.as_bytes());
        payload.push(b'\n');
        merged.extend(pkt_line_bytes(&payload));
    }
    merged.extend_from_slice(b"0000");
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_push_note_links_the_public_edge_url() {
        // The note must name the edge tenants serve on — never the runner
        // API's raw port, even when the git remote points straight at it.
        let mut cfg = crate::config::config_for_tests();
        cfg.base_domain = "noite.localhost".into();
        cfg.git_public_base = "http://localhost:8080/v1/git".into();
        assert_eq!(
            cfg.public_app_url("blog.noite.localhost"),
            "http://blog.noite.localhost:9080"
        );
        cfg.base_domain = "noite.now".into();
        cfg.auto_https = true;
        cfg.https_port = 443;
        assert_eq!(
            cfg.public_app_url("blog.noite.now"),
            "https://blog.noite.now"
        );
        cfg.auto_https = false;
        cfg.http_port = 80;
        assert_eq!(
            cfg.public_app_url("blog.noite.now"),
            "http://blog.noite.now"
        );
    }

    fn temp_dir(tag: &str) -> crate::testutil::TempDir {
        crate::testutil::TempDir::new(&format!("noite-git-http-{tag}"))
    }

    /// A0: a bare repo the runner creates points HEAD at `main`, so a fresh app
    /// advertises an empty `main` (push instructions) instead of `master`.
    #[tokio::test]
    async fn init_bare_points_head_at_main() {
        let guard_head = temp_dir("head");
        let dir = guard_head.path().to_path_buf();
        let repo = dir.join("app.git");
        init_bare(&repo).await.expect("init");
        let head = std::fs::read_to_string(repo.join("HEAD")).expect("HEAD");
        assert_eq!(head.trim(), "ref: refs/heads/main");
        // Idempotent: a second init on an existing repo is never reached by the
        // callers, but the helper itself must not need an empty directory.
        init_bare(&repo).await.expect("re-init");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The first-push note is a sideband packet before the flush (after it the
    /// client would never read it) and is skipped entirely when the push did
    /// not ask for sideband.
    #[test]
    fn notes_land_before_the_flush() {
        let out = b"000dunpack ok\n0000".to_vec();
        let noted = with_notes(out.clone(), &["noite: http://a.localhost".to_string()]);
        assert!(noted.ends_with(b"0000"));
        let text = String::from_utf8_lossy(&noted);
        assert!(text.contains("noite: http://a.localhost"));
        let note_at = text.find("noite:").expect("note");
        let flush_at = text.rfind("0000").expect("flush");
        assert!(note_at < flush_at, "note must precede the flush: {text}");
        // A body without a flush is passed through untouched.
        let bare = b"000dunpack ok\n".to_vec();
        assert_eq!(with_notes(bare.clone(), &["x".to_string()]), bare);
    }

    #[test]
    fn sideband_capability_is_detected() {
        let line = format!(
            "{} {} refs/heads/main\0report-status side-band-64k\n",
            "0".repeat(40),
            "a".repeat(40)
        );
        let mut body = pkt_line_bytes(line.as_bytes());
        body.extend_from_slice(b"0000");
        assert!(wants_sideband(&body));
        assert!(!wants_sideband(b"0000"));
    }

    /// NOITE-GIT-001: the head is the policy input, so a head the policy layer
    /// cannot read is refused instead of skipping every check.
    #[test]
    fn an_unreadable_head_is_refused() {
        let valid = format!(
            "{} {} refs/heads/feat\0report-status\n",
            "a".repeat(40),
            "b".repeat(40)
        );
        let mut body = pkt_line_bytes(valid.as_bytes());
        body.extend_from_slice(b"0000");
        assert_eq!(policy_head(&body).expect("a readable head").len(), 1);

        // Not pkt-lines at all.
        let (status, message) = policy_head(b"not a pkt line").err().expect("refused");
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(message.contains("refused"), "{message}");
        // An empty command list is not a push either.
        assert!(policy_head(b"0000").is_err());
        // A non-UTF-8 refname is legal for git but unreadable here: exactly the
        // divergence the fail-open path turned into a bypass.
        let mut weird = pkt_line_bytes(&[0xff, 0xfe, 0xfd, 0x00, b'a']);
        weird.extend_from_slice(b"0000");
        assert!(policy_head(&weird).is_err());
    }

    /// Only `git` + a non-empty grant password authenticates: legacy fallbacks
    /// (the bare user as key, profile API keys under another name, an empty
    /// password) never reach grant evaluation.
    #[test]
    fn git_basic_takes_only_git_user_with_grant_password() {
        assert_eq!(
            extract_grant("git", "opaque-grant"),
            Some("opaque-grant".to_string())
        );
        for (user, pass) in [
            ("git", ""),
            ("", "opaque-grant"),
            ("deploy-key-user", "opaque-grant"),
            ("GIT", "opaque-grant"),
            ("git ", "opaque-grant"),
            ("", ""),
        ] {
            assert_eq!(extract_grant(user, pass), None, "{user:?}");
        }
    }

    /// Hidden refs are neither advertised nor fetchable by a user token
    /// (real node, `CELLO_BIN`): a pin and a draft live on the node, but
    /// the `ProjectRead` advertisement carries only branches/tags and a
    /// `want` for either hidden sha is refused — while the branch tip
    /// still fetches fine.
    #[tokio::test]
    async fn hidden_refs_are_neither_advertised_nor_fetchable() {
        use crate::api::tests::Harness;
        use crate::source::tests as node_tests;
        let Some(bin) = node_tests::real_node_bin() else {
            eprintln!("SKIP hidden refs: set CELLO_BIN to a 0.8 artifacts-host cello binary");
            return;
        };
        let listen = node_tests::free_port();
        let internal = node_tests::free_port();
        let h = Harness::with_config(move |cfg| {
            cfg.source_listen_port = listen;
            cfg.source_internal_port = internal;
        })
        .await;
        let app = h.seed_app("hidden-refs").await;
        let token =
            crate::source::platform::platform_operator_token(&h.state.pool, &h.state.config)
                .await
                .expect("harness token");
        let (s3_endpoint, _s3) = node_tests::spawn_stub_s3().await;
        let (webhook_url, _sink) = node_tests::spawn_sink().await;
        let work =
            std::env::temp_dir().join(format!("noite-hidden-refs-it-{}", std::process::id()));
        let _node = node_tests::boot_node(
            &bin,
            node_tests::NodeOpts {
                s3_endpoint: &s3_endpoint,
                webhook_url: &webhook_url,
                work: &work,
                token: &token,
                secret: "it-webhook-secret",
                ports: Some((listen, internal)),
            },
        )
        .await;
        // One commit, published to main and to a draft through the CAS path.
        let local = work.join("local");
        std::fs::create_dir_all(&local).expect("local");
        node_tests::git(&work, &["init", local.to_str().expect("utf8")]).await;
        std::fs::write(local.join("f.txt"), "v1\n").expect("write");
        node_tests::git(&local, &["add", "."]).await;
        node_tests::git(&local, &["commit", "-qm", "one"]).await;
        node_tests::git(&local, &["branch", "-M", "main"]).await;
        let sha = String::from_utf8(node_tests::git(&local, &["rev-parse", "HEAD"]).await)
            .expect("utf8")
            .trim()
            .to_string();
        let bare = http_bare(&h.state.config, &app.slug);
        std::fs::create_dir_all(bare.parent().expect("mirror parent")).expect("mirror parent");
        node_tests::git(
            &h.dir,
            &["init", "--quiet", "--bare", bare.to_str().expect("bare")],
        )
        .await;
        node_tests::git(
            &bare,
            &[
                "fetch",
                "-q",
                work.join("local").to_str().expect("local path"),
                "HEAD:refs/heads/main",
            ],
        )
        .await;
        crate::git::forge::publish_refname(&h.state, &app, "refs/heads/main", None, Some(&sha))
            .await
            .expect("publish main");
        crate::git::forge::publish_refname(&h.state, &app, "refs/drafts/d1", None, Some(&sha))
            .await
            .expect("publish draft");
        // A build-input pin on the node, the way the pin path writes it.
        let build_id = crate::models::new_id();
        crate::deploy::builds::pin_input(
            &h.state.pool,
            &h.state.config,
            &app.id,
            &bare,
            &build_id,
            &sha,
        )
        .await
        .expect("pin input");
        let pin = crate::deploy::builds::pin_ref(&build_id);
        // User grants: ProjectRead fetches, ProjectDeploy pushes. Neither
        // advertisement may carry hidden refs.
        let project = crate::authority::Resource::Project {
            project_id: app.id.clone(),
        };
        let read_bearer =
            seed_grant(&h.state.pool, vec![Scope::ProjectRead], project.clone()).await;
        let push_bearer = seed_grant(&h.state.pool, vec![Scope::ProjectDeploy], project).await;
        let headers = git_headers(&read_bearer);
        for (service, bearer) in [
            ("git-upload-pack", read_bearer.as_str()),
            ("git-receive-pack", push_bearer.as_str()),
        ] {
            let res = info_refs(
                State(h.state.clone()),
                AxumPath(app.slug.clone()),
                Query(InfoRefsQuery {
                    service: Some(service.to_string()),
                }),
                git_headers(bearer),
            )
            .await;
            assert_eq!(res.status(), StatusCode::OK, "{service} advertisement");
            let bytes = axum::body::to_bytes(res.into_body(), 4 * 1024 * 1024)
                .await
                .expect("advertisement body");
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                text.contains("refs/heads/main"),
                "{service} advertises main"
            );
            for hidden in [pin.as_str(), "refs/drafts/d1"] {
                assert!(
                    !text.contains(hidden),
                    "{service} advertisement leaks {hidden}"
                );
            }
        }
        // Fetching the hidden shas is refused; the branch tip fetches.
        async fn fetch(h: &Harness, slug: &str, bearer: &HeaderMap, sha: &str) -> StatusCode {
            let line = format!("want {sha}\n");
            let mut body = format!("{:04x}", line.len() + 4).into_bytes();
            body.extend_from_slice(line.as_bytes());
            body.extend_from_slice(b"0000");
            body.extend_from_slice(b"0009done\n");
            let res = upload_pack(
                State(h.state.clone()),
                AxumPath(slug.to_string()),
                bearer.clone(),
                Bytes::from(body),
            )
            .await;
            res.status()
        }
        assert_eq!(
            fetch(&h, &app.slug, &headers, &sha).await,
            StatusCode::OK,
            "the branch tip fetches"
        );
        let draft_tip = sha.clone();
        assert_eq!(
            fetch(&h, &app.slug, &headers, &draft_tip).await,
            StatusCode::OK,
            "a sha reachable from main fetches even when a hidden ref names it"
        );
        // A commit only a hidden ref carries is refused.
        node_tests::git(
            &local,
            &["commit", "-q", "--allow-empty", "-m", "hidden-only"],
        )
        .await;
        let hidden_only = String::from_utf8(node_tests::git(&local, &["rev-parse", "HEAD"]).await)
            .expect("utf8")
            .trim()
            .to_string();
        node_tests::git(
            &bare,
            &[
                "fetch",
                "-q",
                work.join("local").to_str().expect("local path"),
                "HEAD:refs/heads/hidden-src",
            ],
        )
        .await;
        // Move the pin onto the hidden-only commit through the node tip CAS.
        crate::deploy::builds::unpin_input(&h.state.pool, &h.state.config, &app.id, &build_id)
            .await
            .expect("unpin");
        crate::deploy::builds::pin_input(
            &h.state.pool,
            &h.state.config,
            &app.id,
            &bare,
            &build_id,
            &hidden_only,
        )
        .await
        .expect("repin on hidden commit");
        assert_eq!(
            fetch(&h, &app.slug, &headers, &hidden_only).await,
            StatusCode::FORBIDDEN,
            "a sha reachable only from hidden refs is refused"
        );
        let _ = std::fs::remove_dir_all(&work);
    }

    /// Fetch advertises under `ProjectRead`, push under `ProjectDeploy`: a
    /// read grant must never satisfy the receive-pack advertisement, and an
    /// unknown service is refused before any auth runs.
    #[test]
    fn advertised_services_map_to_their_scopes() {
        assert_eq!(
            scope_for_service("git-upload-pack"),
            Some(Scope::ProjectRead)
        );
        assert_eq!(
            scope_for_service("git-receive-pack"),
            Some(Scope::ProjectDeploy)
        );
        assert_eq!(scope_for_service("git-foo-pack"), None);
        assert_eq!(scope_for_service(""), None);
    }

    /// The mutation boundary re-checks the bearer: a grant revoked (or
    /// narrowed to another project, or read-only) after the pre-upload
    /// `authorize` refuses here, before git touches any ref.
    #[tokio::test]
    async fn write_grant_lost_mid_push_is_refused_at_the_boundary() {
        let guard = temp_dir("revalidate-revoked");
        let (state, config, pool) = handler_state(guard.path()).await;
        let app = seed_app(&pool, &config, "blog").await;
        let project = |id: &str| crate::authority::Resource::Project {
            project_id: id.to_string(),
        };
        let bearer = seed_grant(&pool, vec![Scope::ProjectDeploy], project(&app.id)).await;
        // A live grant passes and attributes who pushed.
        let access = revalidate_write(&state, &git_headers(&bearer), &app.id)
            .await
            .expect("live grant passes");
        assert!(access.allows(Scope::ProjectDeploy, Some(app.id.as_str()), None));
        assert!(!access.principal_id.is_empty() && !access.grant_id.is_empty());
        // Revocation lands synchronously: the same bearer refuses on the very
        // next check, with no new DB failure involved.
        assert!(
            crate::authority::grants::revoke_grant(&pool, &access.grant_id)
                .await
                .expect("revoke")
        );
        let refused = revalidate_write(&state, &git_headers(&bearer), &app.id)
            .await
            .expect_err("revoked grant refuses");
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        // A grant for another project, and a read-only grant for this one,
        // both refuse at the same boundary with the same status.
        let other = seed_app(&pool, &config, "other").await;
        let foreign = seed_grant(&pool, vec![Scope::ProjectDeploy], project(&other.id)).await;
        let refused = revalidate_write(&state, &git_headers(&foreign), &app.id)
            .await
            .expect_err("foreign grant refuses");
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        let reader = seed_grant(&pool, vec![Scope::ProjectRead], project(&app.id)).await;
        let refused = revalidate_write(&state, &git_headers(&reader), &app.id)
            .await
            .expect_err("read grant cannot push");
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        let _ = std::fs::remove_dir_all(guard.path());
    }

    /// Push audit rows record who landed what without secrets: actor and
    /// grant ids, the fixed action word, project, tip sha, and outcome — and
    /// no field anywhere containing the bearer itself.
    #[tokio::test]
    async fn push_audit_records_identity_and_outcome_without_secrets() {
        let guard = temp_dir("audit-push");
        let (state, config, pool) = handler_state(guard.path()).await;
        let app = seed_app(&pool, &config, "blog").await;
        let bearer = seed_grant(
            &pool,
            vec![Scope::ProjectDeploy],
            crate::authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let access = revalidate_write(&state, &git_headers(&bearer), &app.id)
            .await
            .expect("live grant passes");
        assert!(admit_push(&pool, &access, &app.id).await.unwrap());
        crate::authority::grants::revoke_grant(&pool, &access.grant_id)
            .await
            .unwrap();
        assert!(!admit_push(&pool, &access, &app.id).await.unwrap());
        audit_push(&pool, &access, &app.id, Some("abc123"), "ok").await;
        let row: (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        ) = sqlx::query_as(
            "SELECT actor_id, grant_id, action, project_id, target_id, sha, outcome \
                 FROM audit_log ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .expect("audit row");
        assert_eq!(row.0, access.principal_id);
        assert_eq!(row.1, access.grant_id);
        assert_eq!(row.2, "git.receive-pack");
        assert_eq!(row.3.as_deref(), Some(app.id.as_str()));
        assert_eq!(row.4, None);
        assert_eq!(row.5.as_deref(), Some("abc123"));
        assert_eq!(row.6, "ok");
        for field in [
            row.0.as_str(),
            row.1.as_str(),
            row.2.as_str(),
            row.3.as_deref().unwrap_or(""),
            row.5.as_deref().unwrap_or(""),
            row.6.as_str(),
        ] {
            assert!(
                !field.contains(&bearer),
                "audit must never store the bearer"
            );
        }
        let _ = std::fs::remove_dir_all(guard.path());
    }

    /// The runner never enforces fast-forward/delete itself: a plain push
    /// forwards with the `fast-forward` policy and an instance admin with
    /// `any`, and the node's answer passes straight through to the client.
    /// The fake node below records the header and answers a canned report —
    /// no local git runs, no WAL moves.
    #[tokio::test]
    async fn push_role_forwards_fast_forward_policy_and_admin_forwards_any() {
        for (scopes, resource_admin, want_policy) in [
            (vec![Scope::ProjectDeploy], false, "fast-forward"),
            (vec![Scope::InstanceAdmin], true, "any"),
        ] {
            let guard = temp_dir("forward-policy");
            let seen: Arc<std::sync::Mutex<Vec<String>>> =
                Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen_route = seen.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("fake node listener");
            let port = listener.local_addr().expect("port").port();
            let app = axum::Router::new()
                .route(
                    "/git/{ns}/{repo}/git-receive-pack",
                    axum::routing::post(move |headers: HeaderMap, body: axum::body::Bytes| {
                        let seen_route = seen_route.clone();
                        async move {
                            if let Some(policy) =
                                headers.get(crate::source::proxy::PUSH_POLICY_HEADER)
                            {
                                seen_route
                                    .lock()
                                    .expect("seen")
                                    .push(policy.to_str().unwrap_or("?").to_string());
                            }
                            let mut out = pkt_line_bytes(b"unpack ok\n");
                            out.extend_from_slice(&pkt_line_bytes(b"ok refs/heads/main\n"));
                            out.extend_from_slice(b"0000");
                            let _ = body;
                            (
                                StatusCode::OK,
                                [(
                                    header::CONTENT_TYPE,
                                    "application/x-git-receive-pack-result",
                                )],
                                out,
                            )
                        }
                    }),
                )
                .fallback(|| async {
                    (
                        StatusCode::NOT_FOUND,
                        "no fake route for this smart-HTTP call",
                    )
                });
            tokio::spawn(async move {
                axum::serve(listener, app).await.expect("fake node serves");
            });
            let (state, config, pool) =
                handler_state_with_source_listen_port(guard.path(), port).await;
            let app_row = seed_app(&pool, &config, "blog").await;
            let bearer = if resource_admin {
                seed_grant(&pool, scopes, crate::authority::Resource::Instance).await
            } else {
                seed_grant(
                    &pool,
                    scopes,
                    crate::authority::Resource::Project {
                        project_id: app_row.id.clone(),
                    },
                )
                .await
            };
            let res = receive_pack(
                State(state),
                AxumPath("blog".to_string()),
                git_headers(&bearer),
                Body::from(valid_head()),
            )
            .await;
            assert_eq!(res.status(), StatusCode::OK);
            let body = axum::body::to_bytes(res.into_body(), 1024 * 1024)
                .await
                .expect("report body");
            assert!(
                String::from_utf8_lossy(&body).contains("ok refs/heads/main"),
                "the node report passes through"
            );
            assert_eq!(
                seen.lock().expect("seen").as_slice(),
                &[want_policy.to_string()],
                "role maps to exactly one policy header"
            );
            let _ = std::fs::remove_dir_all(guard.path());
        }
    }

    /// A node refusal arrives as `ng` in the 200 report, not as a runner-side
    /// 403: the client sees which ref the node refused, and the audit row
    /// records the refusal.
    #[tokio::test]
    async fn node_refusal_arrives_as_ng_not_a_local_403() {
        let guard = temp_dir("forward-ng");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fake node listener");
        let port = listener.local_addr().expect("port").port();
        let app = axum::Router::new().route(
            "/git/{ns}/{repo}/git-receive-pack",
            axum::routing::post(|| async {
                let mut out = pkt_line_bytes(b"unpack ok\n");
                out.extend_from_slice(&pkt_line_bytes(
                    b"ng refs/heads/main non-fast-forward (policy fast-forward)\n",
                ));
                out.extend_from_slice(b"0000");
                (
                    StatusCode::OK,
                    [(
                        header::CONTENT_TYPE,
                        "application/x-git-receive-pack-result",
                    )],
                    out,
                )
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("fake node serves");
        });
        let (state, _config, pool) =
            handler_state_with_source_listen_port(guard.path(), port).await;
        let app_row = seed_app(&pool, &_config, "blog").await;
        let bearer = seed_grant(
            &pool,
            vec![Scope::ProjectDeploy],
            crate::authority::Resource::Project {
                project_id: app_row.id.clone(),
            },
        )
        .await;
        let res = receive_pack(
            State(state),
            AxumPath("blog".to_string()),
            git_headers(&bearer),
            Body::from(valid_head()),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1024 * 1024)
            .await
            .expect("report body");
        assert!(
            String::from_utf8_lossy(&body).contains("ng refs/heads/main"),
            "the node refusal passes through"
        );
        let outcome: String =
            sqlx::query_scalar("SELECT outcome FROM audit_log ORDER BY id DESC LIMIT 1")
                .fetch_one(&pool)
                .await
                .expect("refusal audit row");
        assert_eq!(outcome, "refused");
        let _ = std::fs::remove_dir_all(guard.path());
    }

    /// git's RPC probe is exactly one flush packet: a large push POSTs `0000`
    /// first and streams the real pack only on a 200. Anything else without
    /// commands — empty, doubled, or garbage — stays refused.
    #[test]
    fn rpc_probe_is_detected_exactly() {
        assert!(is_probe_request(b"0000"));
        assert!(!is_probe_request(b""));
        assert!(!is_probe_request(b"00000000"));
        assert!(!is_probe_request(b"not a pkt line"));
        // A real head is not a probe, even a command-less one with trailing bytes.
        let mut head = pkt_line_bytes(
            format!(
                "{} {} refs/heads/main\0report-status\n",
                "a".repeat(40),
                "b".repeat(40)
            )
            .as_bytes(),
        );
        head.extend_from_slice(b"0000");
        assert!(!is_probe_request(&head));
    }

    /// The probe answers 200 with an empty receive-pack result (`unpack ok`
    /// and the flush), like git-http-backend's answer to an empty push — the
    /// client discards it and streams the real pack.
    #[tokio::test]
    async fn probe_answers_200_with_an_empty_result() {
        let res = probe_response();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1024)
            .await
            .expect("probe body");
        assert_eq!(&body[..], b"000eunpack ok\n0000");
    }

    /// Frames stream into the spool file with a running count; the head stops
    /// at the first flush while the pack keeps spooling. The finished spool
    /// reads back whole, and dropping it removes the file.
    #[tokio::test]
    async fn spooled_push_holds_frames_on_disk_not_in_memory() {
        let guard = temp_dir("spool-disk");
        let dir = guard.path().join("work");
        std::fs::create_dir_all(&dir).expect("work dir");
        let mut head = pkt_line_bytes(
            format!(
                "{} {} refs/heads/main\0report-status side-band-64k\n",
                "a".repeat(40),
                "b".repeat(40)
            )
            .as_bytes(),
        );
        head.extend_from_slice(b"0000");
        let pack: Vec<u8> = (0..3)
            .map(|i| vec![i; 512 * 1024])
            .collect::<Vec<_>>()
            .concat();
        let mut pump = SpoolPump::create(&dir, 100 * 1024 * 1024)
            .await
            .expect("spool");
        let frames = futures::stream::iter(
            std::iter::once(head.clone())
                .chain((0..3).map(|i| vec![i; 512 * 1024]))
                .map(|chunk| Ok::<Bytes, axum::Error>(Bytes::from(chunk))),
        );
        // The head completes on its frame; the pack streams after, frame by frame.
        let mut body = Body::from_stream(frames);
        pump.pump_head(&mut body).await.expect("head");
        pump.pump_rest(body).await.expect("rest");
        let spooled = pump.finish().await.expect("finish");
        assert_eq!(spooled.head, head, "head stops at the flush");
        let on_disk = std::fs::read(&spooled.path).expect("spool file");
        assert_eq!(on_disk.len(), head.len() + pack.len());
        assert_eq!(on_disk, [head.clone(), pack].concat());
        let path = spooled.path.clone();
        drop(spooled);
        assert!(!path.exists(), "the spool file is removed on drop");
        let _ = std::fs::remove_dir_all(guard.path());
    }

    /// git opens the spool the moment `finish` returns, so every byte must be
    /// on disk by then: `tokio::fs::File` writes the last chunk of a large
    /// frame on a blocking thread after `write_all` has already returned.
    #[tokio::test]
    async fn a_finished_spool_holds_every_byte_of_a_large_last_frame() {
        let guard = temp_dir("spool-flush");
        let dir = guard.path().join("work");
        std::fs::create_dir_all(&dir).expect("work dir");
        let mut head = pkt_line_bytes(
            format!(
                "{} {} refs/heads/main\0report-status\n",
                "a".repeat(40),
                "b".repeat(40)
            )
            .as_bytes(),
        );
        head.extend_from_slice(b"0000");
        // Two full tokio write chunks (2 MiB each): the second is still in
        // flight on a blocking thread when `write_all` returns.
        let pack = vec![7u8; 4 * 1024 * 1024];
        for _ in 0..200 {
            let mut pump = SpoolPump::create(&dir, 1024 * 1024 * 1024)
                .await
                .expect("spool");
            let frames = futures::stream::iter(
                [head.clone(), pack.clone()]
                    .into_iter()
                    .map(|chunk| Ok::<Bytes, axum::Error>(Bytes::from(chunk))),
            );
            let mut body = Body::from_stream(frames);
            pump.pump_head(&mut body).await.expect("head");
            pump.pump_rest(body).await.expect("rest");
            let spooled = pump.finish().await.expect("finish");
            let on_disk = std::fs::metadata(&spooled.path).expect("spool file").len();
            assert_eq!(
                on_disk,
                (head.len() + pack.len()) as u64,
                "git must see the whole pack"
            );
        }
        let _ = std::fs::remove_dir_all(guard.path());
    }

    /// Over the cap answers 413 and deletes the partial spool: a refused
    /// push leaves no file behind.
    #[tokio::test]
    async fn spool_refuses_past_the_cap_and_deletes_the_file() {
        let guard = temp_dir("spool-cap");
        let dir = guard.path().join("work");
        std::fs::create_dir_all(&dir).expect("work dir");
        let mut pump = SpoolPump::create(&dir, 1024).await.expect("spool");
        let path = pump.path.clone().expect("spool path");
        let mut body = Body::from(vec![0u8; 2048]);
        let refused = pump.pump_head(&mut body).await.expect_err("over cap");
        assert_eq!(refused.0, StatusCode::PAYLOAD_TOO_LARGE);
        drop(pump);
        assert!(!path.exists(), "the partial spool is removed");
        let _ = std::fs::remove_dir_all(guard.path());
    }

    /// A spooled file with no finished push behind it is removed when its
    /// pump drops: every pre-finish exit (401, 403, 413, crash) cleans up.
    #[tokio::test]
    async fn unfinished_spools_are_removed_on_drop() {
        let guard = temp_dir("spool-drop");
        let dir = guard.path().join("work");
        std::fs::create_dir_all(&dir).expect("work dir");
        let path = {
            let mut pump = SpoolPump::create(&dir, 1024 * 1024).await.expect("spool");
            let path = pump.path.clone().expect("spool path");
            pump.write_frame(b"0000").await.expect("frame");
            assert!(path.exists(), "the spool file exists while pumping");
            path
        };
        assert!(!path.exists(), "dropping the pump removes the file");
        let _ = std::fs::remove_dir_all(guard.path());
    }

    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    };

    /// A body that counts the bytes the handler actually polls: proves what a
    /// refused push consumed, frame by frame.
    fn counting_body(chunks: Vec<Vec<u8>>, count: Arc<AtomicU64>) -> Body {
        Body::from_stream(futures::stream::iter(chunks.into_iter().map(
            move |chunk| {
                let count = count.clone();
                Ok::<Bytes, axum::Error>(Bytes::from({
                    count.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    chunk
                }))
            },
        )))
    }

    /// A handler state with a migrated file DB, a seeded app, and the spool
    /// dir inside the test's temp dir: refusals must leave it file-free.
    /// The fake-node tests point the platform smart-HTTP base at their own
    /// listener through `port`.
    async fn handler_state_with_source_listen_port(
        dir: &std::path::Path,
        port: u16,
    ) -> (AppState, Arc<Config>, sqlx::SqlitePool) {
        let mut cfg = crate::config::config_for_tests();
        cfg.source_listen_port = port;
        cfg.database_url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        cfg.work_dir = dir.join("work").to_string_lossy().into_owned();
        std::fs::create_dir_all(&cfg.work_dir).expect("work dir");
        let config = Arc::new(cfg);
        let pool = crate::db::connect(&config.database_url)
            .await
            .expect("connect db");
        let (tip_tx, _tip_rx) = crate::git::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        let state = AppState {
            pool: pool.clone(),
            config: config.clone(),
            procs: crate::fleet::supervisor::new_procs(),
            logs: crate::telemetry::logs::new_state(),
            deploying: crate::deploy::new_deploying(),
            log_notify,
            wal: crate::git::git_store::build_wal(&config),
            tip_tx,
            ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            isolation: Arc::new(tokio::sync::RwLock::new(
                crate::host::isolation::IsolationStatus::default(),
            )),
            state_sync: crate::host::state::StateSync::new(),
            dns: Arc::new(crate::dns::FakeResolver::default()),
            bucket_ok: Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: chrono::Utc::now(),
            source_maps: Default::default(),
        };
        (state, config, pool)
    }

    /// The default handler state: the platform smart-HTTP base keeps the
    /// test default (no node is dialed unless a test overrides the port).
    async fn handler_state(dir: &std::path::Path) -> (AppState, Arc<Config>, sqlx::SqlitePool) {
        handler_state_with_source_listen_port(dir, crate::config::source::DEFAULT_LISTEN_PORT).await
    }

    async fn seed_app(pool: &sqlx::SqlitePool, cfg: &Config, slug: &str) -> App {
        crate::db::create_app(
            pool,
            cfg,
            crate::db::NewApp {
                name: slug,
                slug,
                user_id: "local",
                subdomain: &format!("{slug}.localhost"),
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app")
    }

    /// A real runner grant for one project: exercises `authenticate` +
    /// `allows` against the same SQLite the handlers read, so revocation and
    /// scope tests below observe the production path, not a stub.
    async fn seed_grant(
        pool: &sqlx::SqlitePool,
        scopes: Vec<Scope>,
        resource: crate::authority::Resource,
    ) -> String {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let principal_id = format!("test-git-principal-{n}");
        crate::authority::create_principal(pool, &principal_id, "operator", "git test")
            .await
            .expect("principal");
        let (_, bearer) = crate::authority::grants::create_grant(
            pool,
            &crate::authority::grants::NewGrant {
                principal_id,
                label: "git test grant".to_string(),
                scopes,
                resource,
                expires_at: None,
            },
        )
        .await
        .expect("grant");
        bearer
    }

    fn git_headers(bearer: &str) -> HeaderMap {
        let b64 = base64::engine::general_purpose::STANDARD.encode(format!("git:{bearer}"));
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Basic {b64}").parse().expect("basic header"),
        );
        headers
    }

    fn spool_files(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("work dir")
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().to_string_lossy().into_owned();
                name.starts_with("push-").then_some(name)
            })
            .collect()
    }

    fn valid_head() -> Vec<u8> {
        let mut head = pkt_line_bytes(
            format!(
                "{} {} refs/heads/main\0report-status\n",
                "c".repeat(40),
                "d".repeat(40)
            )
            .as_bytes(),
        );
        head.extend_from_slice(b"0000");
        head
    }

    /// Key auth runs before the bulk: a valid head with no credentials gets
    /// 401 after only the bounded head window, and the spool is gone.
    #[tokio::test]
    async fn unauthenticated_large_push_is_refused_inside_the_head_bound() {
        let guard = temp_dir("refuse-noauth");
        let (state, config, pool) = handler_state(guard.path()).await;
        seed_app(&pool, &config, "blog").await;
        let count = Arc::new(AtomicU64::new(0));
        let mut chunks = vec![valid_head()];
        chunks.extend((0..96).map(|_| vec![7u8; 65536]));
        let body = counting_body(chunks, count.clone());
        let res = receive_pack(
            State(state),
            AxumPath("blog".to_string()),
            HeaderMap::new(),
            body,
        )
        .await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        let consumed = count.load(Ordering::Relaxed);
        assert!(
            consumed <= PUSH_HEAD_MAX + 65536,
            "unauthenticated push consumed {consumed} bytes"
        );
        assert!(spool_files(&spool_dir(&config)).is_empty());
        let _ = std::fs::remove_dir_all(guard.path());
    }

    /// Garbage to an unknown slug never reaches auth: the bounded head
    /// decides the 403, and the spool is gone.
    #[tokio::test]
    async fn garbage_to_an_unknown_slug_is_refused_inside_the_head_bound() {
        let guard = temp_dir("refuse-garbage");
        let (state, config, _pool) = handler_state(guard.path()).await;
        let count = Arc::new(AtomicU64::new(0));
        let chunks = (0..96).map(|_| vec![9u8; 65536]).collect();
        let body = counting_body(chunks, count.clone());
        let res = receive_pack(
            State(state),
            AxumPath("ghost".to_string()),
            HeaderMap::new(),
            body,
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let consumed = count.load(Ordering::Relaxed);
        assert!(
            consumed <= PUSH_HEAD_MAX + 65536,
            "garbage push consumed {consumed} bytes"
        );
        assert!(spool_files(&spool_dir(&config)).is_empty());
        let _ = std::fs::remove_dir_all(guard.path());
    }

    fn probe_body(frames: Vec<Bytes>) -> Body {
        Body::from_stream(futures::stream::iter(
            frames.into_iter().map(Ok::<Bytes, axum::Error>),
        ))
    }

    /// An exact single-frame probe answers 200 with no auth, no DB and no
    /// mutation — and leaves no spool behind.
    #[tokio::test]
    async fn exact_probe_answers_200_unauthenticated() {
        let guard = temp_dir("probe-exact");
        let (state, config, _pool) = handler_state(guard.path()).await;
        let res = receive_pack(
            State(state),
            AxumPath("ghost".to_string()),
            HeaderMap::new(),
            probe_body(vec![Bytes::from_static(b"0000")]),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1024)
            .await
            .expect("probe body");
        assert_eq!(&body[..], b"000eunpack ok\n0000");
        assert!(spool_files(&spool_dir(&config)).is_empty());
        let _ = std::fs::remove_dir_all(guard.path());
    }

    /// A probe split across frames is still exactly four bytes on the wire.
    #[tokio::test]
    async fn split_frame_probe_answers_200() {
        let guard = temp_dir("probe-split");
        let (state, config, _pool) = handler_state(guard.path()).await;
        let res = receive_pack(
            State(state),
            AxumPath("ghost".to_string()),
            HeaderMap::new(),
            probe_body(vec![Bytes::from_static(b"00"), Bytes::from_static(b"00")]),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(spool_files(&spool_dir(&config)).is_empty());
        let _ = std::fs::remove_dir_all(guard.path());
    }

    /// `0000` with pack bytes behind it is an empty command list, not a
    /// probe: the policy layer refuses it and the spool is gone.
    #[tokio::test]
    async fn probe_head_with_trailing_bytes_is_refused() {
        let guard = temp_dir("probe-trailing");
        let (state, config, _pool) = handler_state(guard.path()).await;
        let res = receive_pack(
            State(state),
            AxumPath("ghost".to_string()),
            HeaderMap::new(),
            probe_body(vec![
                Bytes::from_static(b"0000"),
                Bytes::from_static(b"PACK junk"),
            ]),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(spool_files(&spool_dir(&config)).is_empty());
        let _ = std::fs::remove_dir_all(guard.path());
    }
    /// The boot sweep removes only crash leftovers: `push-*.pack` files and
    /// `ff-*.quarantine` dirs go, anything else stays.
    #[tokio::test]
    async fn boot_sweep_removes_only_orphaned_spools() {
        let guard = temp_dir("spool-sweep");
        let dir = guard.path().join("work").join("push-spool");
        std::fs::create_dir_all(&dir).expect("spool dir");
        std::fs::write(dir.join("push-1-2-0000000000000000.pack"), b"x").expect("orphan");
        std::fs::write(dir.join("push-3-4-ffffffffffffffff.pack"), b"y").expect("orphan");
        std::fs::write(dir.join("keep.txt"), b"z").expect("keeper");
        std::fs::create_dir(dir.join("ff-keep")).expect("keeper dir");
        assert_eq!(sweep_orphaned_spools(&dir).await, 2);
        assert!(dir.join("keep.txt").exists(), "non-spool files stay");
        assert!(dir.join("ff-keep").exists(), "unmatched dirs stay");
        assert!(spool_files(&dir).is_empty());
        // Missing directory sweeps zero, not an error.
        assert_eq!(sweep_orphaned_spools(&dir.join("nope")).await, 0);
        let _ = std::fs::remove_dir_all(guard.path());
    }
    /// A command section that runs past the head bound with no flush is
    /// refused even when it parses: the parser accepts a prefix cut at a
    /// packet boundary, which would let trailing commands bypass the policy
    /// while git still runs them.
    #[tokio::test]
    async fn flushless_head_past_the_bound_is_refused() {
        let guard = temp_dir("refuse-noflush");
        let (state, config, _pool) = handler_state(guard.path()).await;
        // Valid command packets, no flush, past the head bound — each packet
        // exactly 128 bytes so the bound cut lands on a packet boundary (the
        // parser accepts that prefix, which is the bypass).
        let mut giant: Vec<u8> = Vec::new();
        for i in 0..9_000u32 {
            let line = format!(
                "{} {} refs/heads/b{i:015}\0report-status\n",
                "e".repeat(40),
                "f".repeat(40)
            );
            let packet = pkt_line_bytes(line.as_bytes());
            assert_eq!(packet.len(), 128, "test packets must tile the bound");
            giant.extend_from_slice(&packet);
        }
        assert!(
            giant.len() as u64 > PUSH_HEAD_MAX,
            "test head must pass the bound"
        );
        let res = receive_pack(
            State(state),
            AxumPath("ghost".to_string()),
            HeaderMap::new(),
            Body::from(giant),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(spool_files(&spool_dir(&config)).is_empty());
        let _ = std::fs::remove_dir_all(guard.path());
    }
}
