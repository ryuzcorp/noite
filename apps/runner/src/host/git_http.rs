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
use crate::host::exec;
use crate::host::git_policy::{self, PolicyDecision};
use crate::host::s3;
use crate::host::tips::{RefTip, TipBundle};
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

/// The race a slug-keyed remote always carries: authorize, open, and read can
/// straddle a rename or purge that repoints the slug at a different app (or
/// nothing). Reads close it by holding the runner's per-slug lock from the
/// app-id revalidation through the git process itself — rename/purge/create
/// take the same guard, so the repo opened here cannot belong to a successor
/// app. Uses the locked sync variant: the unlocked one would re-take this
/// guard inside `rehydrate` and self-deadlock. The guard is returned held so
/// the caller keeps it across the git invocation.
#[allow(clippy::result_large_err)]
async fn guarded_bare(
    state: &AppState,
    slug: &str,
    app_id: &str,
) -> Result<(App, PathBuf, tokio::sync::OwnedMutexGuard<()>), Response> {
    let guard = state.wal.lock(slug).await;
    let current = match db::get_app_by_slug(&state.pool, slug).await {
        Ok(Some(current)) if current.id == app_id => current,
        Ok(_) => {
            return Err((
                StatusCode::CONFLICT,
                "the app was deleted or renamed; fetch again",
            )
                .into_response());
        }
        Err(e) => {
            tracing::warn!(slug = %slug, error = %format!("{e:#}"), "git-auth: project revalidation failed");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response());
        }
    };
    let bare = match state.wal.ensure_synced_locked(slug).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(slug = %slug, error = %format!("{e:#}"), "git-auth: worktree sync failed");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response());
        }
    };
    Ok((current, bare, guard))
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

fn flush_pkt() -> &'static [u8] {
    b"0000"
}

fn wrap_advertise(service: &str, refs: &[u8]) -> Vec<u8> {
    let mut out = pkt_line(&format!("# service={service}\n"));
    out.extend_from_slice(flush_pkt());
    out.extend_from_slice(refs);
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
    let branch = format!("--initial-branch={}", crate::host::forge::DEFAULT_BRANCH);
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
    let source = crate::host::source::bare_repo(&state.config, slug);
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
/// target). Drafts move only through the v2 commits API (compare-and-swap
/// writes, promotion to `main`); the Git advertisement and fetch paths hide
/// them exactly like the retired preview namespace, and the push policy
/// below refuses them to non-admin roles.
pub const DRAFT_REF_PREFIX: &str = "refs/drafts/";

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

/// Drop superseded tip bundles for a ref (keep the live one). Runs only
/// after the manifest flip, so concurrent readers already moved on.
pub(crate) async fn prune_old_bundles(cfg: &Config, slug: &str, refname: &str, keep_key: &str) {
    let prefix = format!("git/{slug}/{refname}/");
    let Ok(json) = s3::s3_list_prefix(cfg, &cfg.s3_bucket, &prefix).await else {
        return;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) else {
        return;
    };
    let Some(contents) = v.get("Contents").and_then(|c| c.as_array()) else {
        return;
    };
    for obj in contents {
        let Some(key) = obj.get("Key").and_then(|k| k.as_str()) else {
            continue;
        };
        if key != keep_key && key.ends_with(".bundle") {
            let _ = s3::s3_delete_key(cfg, key).await;
        }
    }
}

/// Best-effort recursive delete of one ref's prefix (ref deletions).
pub(crate) async fn delete_ref_prefix(cfg: &Config, slug: &str, refname: &str) {
    let bucket = cfg.s3_bucket.clone();
    let prefix = format!("git/{slug}/{refname}/");
    let _ = s3::s3_rm_prefix(cfg, &bucket, &prefix).await;
}

/// Prefix for the throwaway quarantine dirs a fast-forward probe indexes a
/// push's pack into. Removed after the probe; the boot sweep clears leftovers
/// from a killed probe the same way it clears orphaned spools.
const FF_QUARANTINE_PREFIX: &str = "ff-";

/// `old` must be an ancestor of `new` for a fast-forward update. `alternates`
/// adds a quarantine object dir to the lookup, so objects the bare mirror has
/// not seen yet (the push's own pack) resolve without touching the live repo.
async fn is_fast_forward_in(bare: &Path, old: &str, new: &str, alternates: Option<&str>) -> bool {
    let git_dir = format!("--git-dir={}", bare.display());
    let mut env: Vec<(&str, &str)> = Vec::new();
    if let Some(dir) = alternates {
        env.push(("GIT_ALTERNATE_OBJECT_DIRECTORIES", dir));
    }
    exec::run_cmd(
        "git",
        &[git_dir.as_str(), "merge-base", "--is-ancestor", old, new],
        None,
        &env,
        Duration::from_secs(15),
    )
    .await
    .is_ok()
}

/// A throwaway quarantine dir that removes itself on drop: a cancelled or
/// disconnected probe future never runs its cleanup tail, so without this the
/// indexed pack copy would linger in the spool dir until the next boot. Best
/// effort like every other drop cleanup (SIGKILL still skips it; the boot
/// sweep covers that).
struct QuarantineGuard {
    path: PathBuf,
}

impl QuarantineGuard {
    /// Create the dir and wrap it in one synchronous stretch: there is no
    /// await between the `mkdir` and the guard value, so a cancel can never
    /// land with the dir on disk and no guard owning it (an async
    /// `create_dir_all` publishes the dir from a blocking thread before the
    /// awaiting task resumes to build the guard). One metadata `mkdir` never
    /// blocks the executor the way a pack-sized read would.
    fn create(spool_dir: &Path) -> std::io::Result<Self> {
        let path = spool_dir.join(format!(
            "{FF_QUARANTINE_PREFIX}{}-{:016x}.quarantine",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for QuarantineGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
/// The first update in `updates` that is not a fast-forward, evaluated
/// against the received objects (`None` when every update fast-forwards).
///
/// The bare mirror does not contain the pushed commits yet — they arrive in
/// the spooled request — so `merge-base --is-ancestor` on the bare repo alone
/// refuses every genuine update (every non-admin push looked like a
/// force-push). The pack section of the spooled body (everything past the
/// command head) streams from the spool file into `index-pack --stdin` inside
/// a throwaway quarantine dir, and the ancestry probe reads the bare repo
/// with that dir as an alternate object store.
/// Nothing is written to the live repo and no ref moves; the guard removes
/// the quarantine dir on return or on drop, and the boot sweep clears
/// leftovers from a kill. Any failure — a missing pack, corrupt objects, an
/// unknown revision — refuses: fail closed, never open.
async fn ff_updates_allowed(
    bare: &Path,
    updates: &[(&str, &str, &str)],
    spooled: &SpooledPush,
    spool_dir: &Path,
) -> Option<String> {
    // No-op updates (`old == new`) resolve without any objects.
    let pending: Vec<(&str, &str, &str)> = updates
        .iter()
        .copied()
        .filter(|(_, old, new)| old != new)
        .collect();
    if pending.is_empty() {
        return None;
    }
    // The file is the head followed by the raw pack: the head is exactly the
    // prefix the pump walked through the first flush. Only the head-sized
    // prefix is ever read — the pack (up to the 2 GiB spool cap) is never
    // held in RAM, and every read below is async, never blocking the
    // executor.
    if !spool_head_matches(&spooled.path, &spooled.head).await {
        return Some(pending[0].0.to_string());
    }
    let quarantine = match QuarantineGuard::create(spool_dir) {
        Ok(quarantine) => quarantine,
        Err(_) => return Some(pending[0].0.to_string()),
    };
    // The guard owns the dir from here: whatever happens below — refusal,
    // timeout, operator cancel, dropped connection — dropping it removes the
    // quarantine. The pack streams straight from the spool file into
    // `index-pack --stdin`; there is no second copy on disk.
    let refused = ff_probe(
        quarantine.path(),
        bare,
        &spooled.path,
        spooled.head.len() as u64,
        &pending,
    )
    .await;
    drop(quarantine);
    refused
}

/// Compare the spool file's head-sized prefix against the in-memory head
/// without reading the pack behind it. Any I/O failure refuses (fail
/// closed): a head that cannot be proven is not the head the pump walked.
async fn spool_head_matches(path: &Path, head: &[u8]) -> bool {
    use tokio::io::AsyncReadExt;
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut prefix = vec![0u8; head.len()];
    let mut file = file.take(head.len() as u64);
    if file.read_exact(&mut prefix).await.is_err() {
        return false;
    }
    prefix == head
}

/// Index the spool file's pack section (everything past `pack_offset`) into
/// the quarantine dir and run the ancestry probe for every update, returning
/// the first ref the probe cannot prove fast-forward (an unevaluable pack
/// refuses on the first pending ref). The quarantine is a throwaway bare
/// repo whose objects stay out of the live mirror: `index-pack --fix-thin`
/// resolves thin deltas against the live repo through alternates, and the
/// probe reads the live repo with the quarantine as its alternate.
async fn ff_probe(
    quarantine: &Path,
    bare: &Path,
    spool_path: &Path,
    pack_offset: u64,
    pending: &[(&str, &str, &str)],
) -> Option<String> {
    let (Some(quarantine_str), Some(bare_objects), Some(quarantine_objects)) = (
        quarantine.to_str(),
        bare.join("objects").to_str().map(str::to_string),
        quarantine.join("objects").to_str().map(str::to_string),
    ) else {
        return Some(pending[0].0.to_string());
    };
    if exec::run_cmd(
        "git",
        &["init", "--bare", "--quiet", quarantine_str],
        None,
        &[],
        Duration::from_secs(60),
    )
    .await
    .is_err()
    {
        return Some(pending[0].0.to_string());
    }
    let index = [
        "--git-dir",
        quarantine_str,
        "index-pack",
        "--stdin",
        "--fix-thin",
    ];
    if exec::run_cmd_file_stdin_at(
        "git",
        &index,
        spool_path,
        pack_offset,
        None,
        &[("GIT_ALTERNATE_OBJECT_DIRECTORIES", bare_objects.as_str())],
        Duration::from_secs(300),
    )
    .await
    .is_err()
    {
        return Some(pending[0].0.to_string());
    }
    for (refname, old, new) in pending {
        if !is_fast_forward_in(bare, old, new, Some(quarantine_objects.as_str())).await {
            return Some(refname.to_string());
        }
    }
    None
}

/// What one `after_receive` landed: the moved refs' tip bundles, and the refs
/// that disappeared in this write (a deleted branch takes its preview
/// environment with it).
pub(crate) struct MovedRefs {
    pub tips: Vec<crate::host::tips::RefTip>,
    pub deleted: Vec<String>,
}

/// Persist a push git already accepted: the WAL cuts one tip bundle per
/// changed ref and flips the manifest once, then the superseded bundles and
/// deleted-ref prefixes are pruned. Returns a tip per moved ref
/// (production's `refs/heads/main` and every branch a preview environment
/// may track), so a push to `refs/heads/<branch>` reaches the deploy
/// pipeline.
///
/// The caller holds the slug's lock (`receive_pack`, `forge::publish_refname`
/// take it across the whole mutation), so the locked record runs inside it:
/// re-taking the guard here would self-deadlock.
pub(crate) async fn after_receive(
    state: &AppState,
    app: &App,
    bare: &Path,
    before: &HashMap<String, String>,
) -> anyhow::Result<MovedRefs> {
    let mut refs: std::collections::BTreeMap<String, String> = before
        .iter()
        .map(|(name, sha)| (name.clone(), sha.clone()))
        .collect();
    // The WAL tracks the retired preview namespace (so the boot sweep can
    // delete what an upgrade left), and its snapshot must cover the same refs
    // or a surviving preview ref reads as a create while the manifest already
    // has it — that conflict would fail the whole push. Carry whatever the
    // mirror still holds through unchanged.
    let git_dir = format!("--git-dir={}", bare.display());
    let retired = exec::run_cmd(
        "git",
        &[
            &git_dir,
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            PREVIEW_REF_PREFIX,
        ],
        None,
        &[],
        Duration::from_secs(30),
    )
    .await?;
    for line in retired.lines() {
        let Some((sha, refname)) = line.trim().split_once(' ') else {
            continue;
        };
        if refname.starts_with(PREVIEW_REF_PREFIX) {
            refs.insert(refname.to_string(), sha.to_string());
        }
    }
    let snapshot = ryuz_git::git::RefSnapshot {
        refs,
        head: None,
        peeled: Default::default(),
    };
    let outcome = state
        .wal
        .record_push_locked(&app.slug, &snapshot, None)
        .await?;
    // Prune superseded bundles + deleted-ref prefixes (readers moved on to
    // the flipped manifest), exactly as the old bundle-then-flip path did.
    for moved_ref in &outcome.moved {
        if let Some(bundle) = &moved_ref.bundle {
            prune_old_bundles(&state.config, &app.slug, &moved_ref.refname, bundle).await;
        } else {
            tracing::warn!(
                refname = %moved_ref.refname,
                "push recorded without a tip bundle; deploy falls back to the tip sweep"
            );
        }
    }
    for refname in &outcome.deleted {
        delete_ref_prefix(&state.config, &app.slug, refname).await;
    }
    // Every moved ref, not only `main`: the loop decides what tracks a ref
    // (production, or a preview environment).
    Ok(MovedRefs {
        tips: outcome
            .moved
            .iter()
            .filter_map(|moved_ref| {
                moved_ref.bundle.as_ref().map(|bundle| RefTip {
                    git_ref: moved_ref.refname.clone(),
                    bundle: TipBundle {
                        key: bundle.clone(),
                        sha: moved_ref.sha.clone(),
                    },
                })
            })
            .collect(),
        deleted: outcome.deleted.clone(),
    })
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
    // The guard stays held across the git invocation below: a rename or purge
    // cannot repoint the slug at another app's repo mid-read.
    let (_, bare, _guard) = match guarded_bare(&state, &slug, &app.id).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let prog = if service == "git-upload-pack" {
        "upload-pack"
    } else {
        "receive-pack"
    };
    let Some(bare_arg) = bare.to_str() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("bare mirror path is not valid UTF-8: {}", bare.display()),
        )
            .into_response();
    };
    let out = match exec::run_cmd(
        "git",
        &[
            "-c",
            &format!("uploadpack.hideRefs={PREVIEW_REF_PREFIX}"),
            "-c",
            &format!("uploadpack.hideRefs={DRAFT_REF_PREFIX}"),
            prog,
            "--stateless-rpc",
            "--advertise-refs",
            bare_arg,
        ],
        None,
        &[],
        Duration::from_secs(30),
    )
    .await
    {
        Ok(s) => s.into_bytes(),
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response();
        }
    };
    let body = wrap_advertise(service, &out);
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                format!("application/x-{service}-advertisement"),
            ),
            (header::CACHE_CONTROL, "no-cache".into()),
        ],
        body,
    )
        .into_response()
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
    // Same guard as the advertisement: the fetch reads only the repo the
    // bearer was authorized for, even across a concurrent rename or purge.
    let (_, bare, _guard) = match guarded_bare(&state, &slug, &app.id).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let Some(bare_arg) = bare.to_str() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("bare mirror path is not valid UTF-8: {}", bare.display()),
        )
            .into_response();
    };
    match exec::run_cmd_stdin(
        "git",
        &[
            "-c",
            &format!("uploadpack.hideRefs={PREVIEW_REF_PREFIX}"),
            "-c",
            &format!("uploadpack.hideRefs={DRAFT_REF_PREFIX}"),
            "upload-pack",
            "--stateless-rpc",
            bare_arg,
        ],
        &body,
        None,
        &[],
        Duration::from_secs(300),
    )
    .await
    {
        Ok(out) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/x-git-upload-pack-result")],
            out,
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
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
        if name.starts_with(FF_QUARANTINE_PREFIX)
            && name.ends_with(".quarantine")
            && tokio::fs::remove_dir_all(entry.path()).await.is_ok()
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

/// The `git receive-pack` argv for one push. `deny` mirrors the push policy in
/// git itself (non-fast-forward updates and ref deletions need admin), so a
/// parsing divergence cannot become a force-push or a delete (NOITE-GIT-001).
/// `-c` must precede the subcommand.
fn receive_argv(bare: &Path, deny: bool) -> anyhow::Result<Vec<String>> {
    let mut argv: Vec<String> = Vec::new();
    if deny {
        argv.extend(
            [
                "-c",
                "receive.denyNonFastForwards=true",
                "-c",
                "receive.denyDeletes=true",
            ]
            .map(str::to_string),
        );
    }
    let Some(bare_arg) = bare.to_str() else {
        anyhow::bail!("bare mirror path is not valid UTF-8: {}", bare.display());
    };
    argv.extend(["receive-pack", "--stateless-rpc", bare_arg].map(str::to_string));
    Ok(argv)
}

pub async fn receive_pack(
    State(state): State<AppState>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    // The push cap is the worktree quota: a bundle that does not fit
    // `RUNNER_BUILD_MAX_MB` can never deploy past the worktree check, so it
    // is refused at the door (413) instead of spooled past it. The floor
    // keeps probes and small pushes working when the quota is zeroed.
    let cap = state
        .config
        .build_max_mb
        .saturating_mul(1024 * 1024)
        .max(1024 * 1024);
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
        && crate::host::mirror::outage_active(&state.pool)
            .await
            .unwrap_or(false)
    {
        let flags: Vec<(String, bool, bool)> = parsed
            .iter()
            .map(|cmd| {
                (
                    cmd.refname.clone(),
                    crate::host::git_policy::is_zero_oid(&cmd.new),
                    crate::host::git_policy::is_zero_oid(&cmd.old),
                )
            })
            .collect();
        let updates = crate::host::git_policy::updates_needing_ff(&parsed)
            .into_iter()
            .map(|(r, o, n)| (r.to_string(), o.to_string(), n.to_string()))
            .collect();
        match crate::host::mirror::check_local_push(&flags, updates) {
            // `NeedsFfCheck` falls through to the shared ancestry probe below:
            // the outage gate already constrained the refs to `local/*`, and
            // git's own deny flags stay on as the second enforcement.
            crate::host::mirror::LocalPush::Allow
            | crate::host::mirror::LocalPush::NeedsFfCheck(_) => {}
            crate::host::mirror::LocalPush::Deny(msg) => {
                audit_push(&state.pool, &access, &app.id, None, "refused").await;
                return (StatusCode::FORBIDDEN, msg).into_response();
            }
        }
    } else {
        match git_policy::check_push_policy(role, &parsed) {
            PolicyDecision::Allow => {}
            PolicyDecision::Deny(msg) => {
                audit_push(&state.pool, &access, &app.id, None, "refused").await;
                return (StatusCode::FORBIDDEN, msg).into_response();
            }
        }
    }
    let bare = match state.wal.ensure_synced_locked(&app.slug).await {
        Ok(b) => b,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    };
    if role != "admin" {
        // Evaluated against the received objects (quarantine), not the bare
        // mirror alone: a genuine update's commits only arrive in this push.
        let updates = git_policy::updates_needing_ff(&parsed);
        if let Some(refname) =
            ff_updates_allowed(&bare, &updates, &spooled, &spool_dir(&state.config)).await
        {
            audit_push(&state.pool, &access, &app.id, None, "refused").await;
            return (
                StatusCode::FORBIDDEN,
                format!("rule push-policy: 'push' may not force-push {refname} (admin only)"),
            )
                .into_response();
        }
    }
    let before = match list_refs(&bare).await {
        Ok(m) => m,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    };
    // A `main` that does not exist yet is the first push this repo ever sees.
    let first_main_push = !before.contains_key("refs/heads/main");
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
    // Defense in depth for the policy above: git itself refuses non-fast-forward
    // updates and ref deletions for anything below admin, so a parsing
    // divergence can never become a force-push or a delete (NOITE-GIT-001).
    let argv = match receive_argv(&bare, role != "admin") {
        Ok(argv) => argv,
        Err(e) => {
            audit_push(&state.pool, &access, &app.id, None, "error").await;
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response();
        }
    };
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let out = match exec::run_cmd_file_stdin(
        "git",
        &argv,
        &spooled.path,
        None,
        &[],
        Duration::from_secs(300),
    )
    .await
    {
        Ok(o) => o,
        Err(e) => {
            audit_push(&state.pool, &access, &app.id, None, "error").await;
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response();
        }
    };
    // Push-driven deploy (T2.2): notify the reconcile loop, which drains the
    // channel every tick and deploys. A crash here only delays the deploy to
    // the next fallback sweep — the bundle and manifest are already stored.
    match after_receive(&state, &app, &bare, &before).await {
        Ok(moved) => {
            // The durable outcome, one row per landed tip (plus one per
            // deleted ref, keyed by its removed pre-image): which commits
            // this grant actually moved, under whose identity.
            for tip in &moved.tips {
                audit_push(&state.pool, &access, &app.id, Some(&tip.bundle.sha), "ok").await;
            }
            for refname in &moved.deleted {
                audit_push(
                    &state.pool,
                    &access,
                    &app.id,
                    before.get(refname).map(String::as_str),
                    "ok",
                )
                .await;
            }
            // Outage resume set (stack spec §6.2, v2.1): every local-only tip is
            // tracked in the mirror queue, so the reconnect pass reconciles
            // exactly what moved while GitHub was unreachable. Best-effort:
            // a dropped enqueue never fails the push it records.
            for tip in &moved.tips {
                if tip
                    .git_ref
                    .starts_with(crate::host::mirror::LOCAL_REF_PREFIX)
                {
                    if let Err(e) = crate::host::mirror::enqueue_sync(
                        &state.pool,
                        &app.id,
                        &tip.git_ref,
                        &tip.bundle.sha,
                    )
                    .await
                    {
                        tracing::warn!(refname = %tip.git_ref, error = %e, "mirror queue enqueue failed");
                    }
                }
            }
            // A deleted ref's environment is torn down on its own task, so the
            // push does not wait for a fleet drain; `moved.tips` below holds
            // the refs that still exist, so nothing deploys into a gone
            // environment in the meantime.
            crate::host::env_teardown::on_refs_deleted(&state, &app, &moved.deleted).await;
            if !app.is_stopped() {
                for tip in &moved.tips {
                    let _ = state.tip_tx.send(crate::host::tips::TipNotify {
                        app_id: app.id.clone(),
                        git_ref: tip.git_ref.clone(),
                        tip: tip.bundle.clone(),
                    });
                }
            }
        }
        Err(e) => {
            audit_push(&state.pool, &access, &app.id, None, "error").await;
            tracing::error!(slug = %app.slug, error = %format!("{e:#}"), "git receive sync to s3 failed");
            // The pusher gets a stable message; the cause stays in the log.
            return (
                StatusCode::CONFLICT,
                "noite: the push could not be recorded; retry, and contact the operator if it persists",
            )
                .into_response();
        }
    }
    // Native forge PRs are deleted in Farol (stack spec §2): GitHub owns pull
    // requests, so a push moves branch tips and nothing else follows them.
    // The push that created `main` was the first one to this app — print the
    // app URL as a `remote:` line, where the client already looks for push
    // feedback.
    let mut out = out;
    if first_main_push && wants_sideband(&spooled.head) {
        let url = state.config.public_app_url(&app.subdomain);
        out = with_notes(out, &[format!("noite: {url}")]);
    }
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "application/x-git-receive-pack-result",
        )],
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

    /// Run git in one directory with a fixed test identity (panics on failure).
    async fn git_in(cwd: &std::path::Path, args: &[&str]) -> String {
        exec::run_cmd(
            "git",
            args,
            Some(cwd),
            &[
                ("GIT_AUTHOR_NAME", "Up"),
                ("GIT_AUTHOR_EMAIL", "up@example.com"),
                ("GIT_COMMITTER_NAME", "Up"),
                ("GIT_COMMITTER_EMAIL", "up@example.com"),
            ],
            Duration::from_secs(60),
        )
        .await
        .unwrap_or_else(|e| panic!("git {args:?}: {e:#}"))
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

    /// A non-UTF-8 mirror path (an operator mount) is an error, never a panic:
    /// every argv/path conversion in this module reports instead of unwrapping.
    #[cfg(unix)]
    #[test]
    fn non_utf8_mirror_paths_are_errors_not_panics() {
        use std::os::unix::ffi::OsStrExt;
        let bad = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/tmp/\xff.git"));
        let err = receive_argv(bad, true).expect_err("refused");
        assert!(format!("{err:#}").contains("not valid UTF-8"), "{err:#}");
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

    /// Reads open only the repo the bearer was authorized for: if the slug is
    /// reassigned (or deleted) between `authorize` and the repo open, the
    /// guard re-resolves the app id first and refuses instead of serving the
    /// successor's refs. The refusal lands before any mirror sync, so this
    /// holds even with the object store unreachable.
    #[tokio::test]
    async fn slug_reassigned_between_auth_and_read_is_refused() {
        let guard = temp_dir("guarded-race");
        let (state, config, pool) = handler_state(guard.path()).await;
        let stale = seed_app(&pool, &config, "blog").await;
        // The slug now belongs to a different app: same name, new row.
        sqlx::query("DELETE FROM app WHERE id = ?")
            .bind(&stale.id)
            .execute(&pool)
            .await
            .expect("delete");
        let _successor = seed_app(&pool, &config, "blog").await;
        let refused = guarded_bare(&state, "blog", &stale.id)
            .await
            .expect_err("stale app id refuses");
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        // A deleted slug refuses the same way, never as another app's repo.
        sqlx::query("DELETE FROM app WHERE slug = ?")
            .bind("blog")
            .execute(&pool)
            .await
            .expect("delete");
        let refused = guarded_bare(&state, "blog", &stale.id)
            .await
            .expect_err("missing slug refuses");
        assert_eq!(refused.status(), StatusCode::CONFLICT);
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

    /// NOITE-GIT-001: git itself refuses a delete for a role below admin, with
    /// the policy layer bypassed entirely (this drives `receive-pack` with the
    /// exact argv `receive_pack` builds for `push`), and the ref survives. The
    /// same request is served with the admin argv.
    #[tokio::test]
    async fn git_refuses_a_delete_for_the_push_role() {
        let guard_deny = temp_dir("deny");
        let dir = guard_deny.path().to_path_buf();
        let bare = dir.join("t.git");
        init_bare(&bare).await.expect("init");
        let work = dir.join("w");
        std::fs::create_dir_all(&work).expect("work");
        git_in(&work, &["init", "-b", "main"]).await;
        std::fs::write(work.join("f.txt"), "hi").expect("write");
        git_in(&work, &["add", "-A"]).await;
        git_in(&work, &["commit", "-m", "one"]).await;
        let sha = git_in(&work, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        // `main` is HEAD; `gone`/`kept` are ordinary branches, so a refused
        // delete of those can only be `receive.denyDeletes`.
        for branch in ["main", "gone", "kept"] {
            git_in(
                &dir,
                &[
                    &format!("--git-dir={}", bare.display()),
                    "fetch",
                    work.to_str().unwrap(),
                    &format!("+refs/heads/main:refs/heads/{branch}"),
                ],
            )
            .await;
        }
        let delete_request = |refname: &str| {
            let payload = format!("{sha} {} {refname}\0report-status", "0".repeat(40));
            let mut body = pkt_line_bytes(payload.as_bytes());
            body.extend_from_slice(b"0000");
            body
        };
        let run = |deny: bool, body: Vec<u8>| {
            let argv = receive_argv(&bare, deny).expect("argv");
            async move {
                let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
                exec::run_cmd_stdin("git", &refs, &body, None, &[], Duration::from_secs(60))
                    .await
                    .expect("receive-pack")
            }
        };

        let refused = run(true, delete_request("refs/heads/main")).await;
        let text = String::from_utf8_lossy(&refused).into_owned();
        assert!(text.contains("ng refs/heads/main"), "{text}");
        assert!(text.contains("prohibited"), "{text}");
        let text = String::from_utf8_lossy(&run(true, delete_request("refs/heads/gone")).await)
            .into_owned();
        assert!(text.contains("ng refs/heads/gone"), "{text}");
        assert!(text.contains("deletion prohibited"), "{text}");
        let refs = list_refs(&bare).await.expect("refs");
        assert_eq!(
            refs.get("refs/heads/gone").map(String::as_str),
            Some(sha.as_str())
        );

        // Admin (`deny = false`): the same request goes through, which is what
        // makes the flag pair — not git's default — the enforcement.
        let allowed = run(false, delete_request("refs/heads/kept")).await;
        let text = String::from_utf8_lossy(&allowed).into_owned();
        assert!(text.contains("ok refs/heads/kept"), "{text}");
        assert!(!list_refs(&bare)
            .await
            .expect("refs")
            .contains_key("refs/heads/kept"));
        let _ = std::fs::remove_dir_all(&dir);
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
    async fn handler_state(dir: &std::path::Path) -> (AppState, Arc<Config>, sqlx::SqlitePool) {
        let mut cfg = crate::config::config_for_tests();
        cfg.database_url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        cfg.work_dir = dir.join("work").to_string_lossy().into_owned();
        std::fs::create_dir_all(&cfg.work_dir).expect("work dir");
        let config = Arc::new(cfg);
        let pool = crate::db::connect(&config.database_url)
            .await
            .expect("connect db");
        let (tip_tx, _tip_rx) = crate::host::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        let state = AppState {
            pool: pool.clone(),
            config: config.clone(),
            procs: crate::host::supervisor::new_procs(),
            logs: crate::host::logs::new_state(),
            deploying: crate::host::deploy::new_deploying(),
            log_notify,
            wal: crate::host::git_store::build_wal(&config),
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
        std::fs::create_dir(dir.join("ff-5-0000000000000000.quarantine")).expect("quarantine");
        std::fs::write(dir.join("keep.txt"), b"z").expect("keeper");
        std::fs::create_dir(dir.join("ff-keep")).expect("keeper dir");
        assert_eq!(sweep_orphaned_spools(&dir).await, 3);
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
    /// Non-admin updates evaluate fast-forward against the received objects,
    /// not the bare mirror alone: a genuine child commit is accepted where the
    /// bare-only probe refused everything, a diverged tip is still refused,
    /// and an unevaluable pack refuses (fail closed). The live mirror gains
    /// no objects and the quarantine dir is gone afterwards.
    #[tokio::test]
    async fn fast_forward_evaluated_against_received_objects() {
        let guard = temp_dir("ff-quarantine");
        let dir = guard.path().to_path_buf();
        let bare = dir.join("t.git");
        init_bare(&bare).await.expect("init");
        let work = dir.join("w");
        std::fs::create_dir_all(&work).expect("work");
        git_in(&work, &["init", "-b", "main"]).await;
        git_in(&work, &["commit", "--allow-empty", "-m", "one"]).await;
        let a = git_in(&work, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        // The mirror tracks `main` at A; the push's own objects are not there.
        git_in(
            &dir,
            &[
                &format!("--git-dir={}", bare.display()),
                "fetch",
                work.to_str().expect("work path"),
                "+refs/heads/main:refs/heads/main",
            ],
        )
        .await;
        // A child commit B, packed the way send-pack ships a push: a thin
        // pack of exactly the new objects.
        git_in(&work, &["commit", "--allow-empty", "-m", "two"]).await;
        let b = git_in(&work, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        let pack_obj = |revs: String| {
            let work = work.clone();
            async move {
                exec::run_cmd_stdin(
                    "git",
                    &["pack-objects", "--revs", "--thin", "--stdout"],
                    revs.as_bytes(),
                    Some(&work),
                    &[],
                    Duration::from_secs(60),
                )
                .await
                .expect("pack")
            }
        };
        let pack_b = pack_obj(format!("{b}\n^{a}\n")).await;
        let spooled = |tag: &str, old: &str, new: &str, pack: &[u8]| {
            let mut head =
                pkt_line_bytes(format!("{old} {new} refs/heads/main\0report-status\n").as_bytes());
            head.extend_from_slice(b"0000");
            let path = dir.join(format!("push-{tag}.pack"));
            std::fs::write(&path, [head.clone(), pack.to_vec()].concat()).expect("spool");
            SpooledPush { path, head }
        };
        let spooled_b = spooled("b", &a, &b, &pack_b);
        let updates = vec![("refs/heads/main", a.as_str(), b.as_str())];
        // The bare-only probe cannot see B: this refusal is the bug (every
        // non-admin update looked like a force-push).
        assert!(!is_fast_forward_in(&bare, &a, &b, None).await);
        // Against the received objects the child is accepted...
        assert_eq!(
            ff_updates_allowed(&bare, &updates, &spooled_b, &dir).await,
            None
        );
        // ...the quarantine dir is gone, and the live mirror gained no refs.
        assert!(
            std::fs::read_dir(&dir).expect("read").all(|entry| !entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .starts_with(FF_QUARANTINE_PREFIX)),
            "quarantine removed"
        );
        let refs = list_refs(&bare).await.expect("refs");
        assert_eq!(
            refs.get("refs/heads/main").map(String::as_str),
            Some(a.as_str())
        );
        // A sibling commit C is not a descendant of B: the same probe refuses
        // it, so the fix cannot become a force-push.
        git_in(&work, &["checkout", "-b", "side", &a]).await;
        git_in(&work, &["commit", "--allow-empty", "-m", "side"]).await;
        let c = git_in(&work, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        let pack_bc = pack_obj(format!("{c}\n{b}\n^{a}\n")).await;
        let spooled_c = spooled("c", &b, &c, &pack_bc);
        let updates = vec![("refs/heads/main", b.as_str(), c.as_str())];
        assert_eq!(
            ff_updates_allowed(&bare, &updates, &spooled_c, &dir).await,
            Some("refs/heads/main".to_string())
        );
        // A no-op update (`old == new`) needs no objects at all.
        let missing = SpooledPush {
            path: dir.join("push-missing.pack"),
            head: b"0000".to_vec(),
        };
        assert_eq!(
            ff_updates_allowed(
                &bare,
                &[("refs/heads/main", a.as_str(), a.as_str())],
                &missing,
                &dir
            )
            .await,
            None
        );
        // An unevaluable pack refuses instead of skipping the check.
        let junk = spooled("junk", &a, &b, b"junk");
        assert_eq!(
            ff_updates_allowed(
                &bare,
                &[("refs/heads/main", a.as_str(), b.as_str())],
                &junk,
                &dir
            )
            .await,
            Some("refs/heads/main".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Our own VmRSS in KiB: the bounded-memory probe below asserts the delta,
    /// not the absolute value (the allocator keeps arenas across tests).
    fn rss_kib() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").expect("status");
        status
            .lines()
            .find_map(|line| {
                line.strip_prefix("VmRSS:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .expect("VmRSS")
    }

    fn quarantine_dirs(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .expect("spool dir")
            .filter_map(|entry| {
                let entry = entry.expect("entry");
                let name = entry.file_name().to_string_lossy().into_owned();
                (name.starts_with(FF_QUARANTINE_PREFIX) && name.ends_with(".quarantine"))
                    .then(|| entry.path())
            })
            .collect()
    }

    /// A dropped quarantine guard removes its dir: the probe's cleanup tail
    /// never runs on cancel, so the guard is the cleanup.
    #[tokio::test]
    async fn dropped_quarantine_guard_removes_its_dir() {
        let guard = temp_dir("ff-guard-drop");
        let dir = guard.path().join("spool");
        std::fs::create_dir_all(&dir).expect("spool dir");
        let path = {
            let quarantine = QuarantineGuard::create(&dir).expect("create");
            assert!(quarantine.path().is_dir(), "guard creates the dir");
            quarantine.path().to_path_buf()
        };
        assert!(!path.exists(), "drop removes the dir");
        let _ = std::fs::remove_dir_all(guard.path());
    }

    /// The probe streams a large pack from the spool file: a ~48 MiB
    /// incompressible pack is accepted as a fast-forward while our own RSS
    /// grows by far less than the pack (the old full-read-then-copy path
    /// held two copies, ~96 MiB). No `received.pack` second copy is ever
    /// written — the pack reaches `index-pack` straight from the spool.
    /// Set in the isolated child so the probe body runs instead of
    /// re-spawning itself.
    const RSS_CHILD_ENV: &str = "NOITE_FF_LARGE_PACK_CHILD";
    /// The exact harness name, for the child's `--exact` filter.
    const RSS_TEST_NAME: &str =
        "host::git_http::tests::fast_forward_streams_a_large_pack_with_bounded_memory";

    #[tokio::test]
    async fn fast_forward_streams_a_large_pack_with_bounded_memory() {
        // RSS is process-wide and the test harness runs tests in parallel
        // threads: another test's allocation inside the measurement window
        // made this probe flake on main (run 48450258504, RSS assertion).
        // Run this probe alone in a fresh child so the delta measures only
        // the pack path; a buffering regression still fails the same bound.
        if std::env::var_os(RSS_CHILD_ENV).is_none() {
            let exe = std::env::current_exe().expect("test binary path");
            let out = std::process::Command::new(exe)
                .args(["--exact", RSS_TEST_NAME, "--nocapture", "--test-threads=1"])
                .env(RSS_CHILD_ENV, "1")
                .output()
                .expect("spawn the isolated bounded-memory probe");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "isolated bounded-memory probe failed\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
            );
            assert!(
                stdout.contains("bounded-memory probe:"),
                "the child ran no probe body (filter matched nothing)\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
            );
            return;
        }
        let guard = temp_dir("ff-large-pack");
        let dir = guard.path().to_path_buf();
        let bare = dir.join("t.git");
        init_bare(&bare).await.expect("init");
        let work = dir.join("w");
        std::fs::create_dir_all(&work).expect("work");
        git_in(&work, &["init", "-b", "main"]).await;
        git_in(&work, &["commit", "--allow-empty", "-m", "one"]).await;
        let a = git_in(&work, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        git_in(
            &dir,
            &[
                &format!("--git-dir={}", bare.display()),
                "fetch",
                work.to_str().expect("work path"),
                "+refs/heads/main:refs/heads/main",
            ],
        )
        .await;
        // Incompressible payload: zeros would deflate to kilobytes and prove
        // nothing about memory, so the blob comes from the kernel RNG.
        let blob = work.join("big.bin");
        let rand = std::fs::File::open("/dev/urandom").expect("urandom");
        let out = std::fs::File::create(&blob).expect("blob");
        const BLOB_LEN: u64 = 48 * 1024 * 1024;
        use std::io::{Read, Write};
        let mut out = std::io::BufWriter::new(out);
        let mut rand = std::io::BufReader::new(rand);
        std::io::copy(&mut rand.by_ref().take(BLOB_LEN), &mut out).expect("fill");
        out.flush().expect("flush");
        drop(out);
        git_in(&work, &["add", "big.bin"]).await;
        git_in(&work, &["commit", "-m", "big"]).await;
        let b = git_in(&work, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        let pack = exec::run_cmd_stdin(
            "git",
            &["pack-objects", "--revs", "--thin", "--stdout"],
            format!("{b}\n^{a}\n").as_bytes(),
            Some(&work),
            &[],
            Duration::from_secs(120),
        )
        .await
        .expect("pack");
        assert!(
            pack.len() as u64 > 40 * 1024 * 1024,
            "the test pack must stay incompressible, got {} bytes",
            pack.len()
        );
        let mut head =
            pkt_line_bytes(format!("{a} {b} refs/heads/main\0report-status\n").as_bytes());
        head.extend_from_slice(b"0000");
        let path = dir.join("push-big.pack");
        let pack_len = pack.len();
        std::fs::write(&path, [head.clone(), pack].concat()).expect("spool");
        std::fs::remove_file(&blob).expect("free the worktree blob");
        let spooled = SpooledPush { path, head };
        let updates = vec![("refs/heads/main", a.as_str(), b.as_str())];
        let before = rss_kib();
        let refused = ff_updates_allowed(&bare, &updates, &spooled, &dir).await;
        let after = rss_kib();
        assert_eq!(refused, None, "the large child pack fast-forwards");
        let delta = after.saturating_sub(before);
        // Isolated process: the only allocations in this window are the pack
        // path itself. The bound stays strict — a load-then-copy regression
        // (~2x48 MiB) is far past it.
        assert!(
            delta < 32 * 1024,
            "RSS grew by {delta} KiB across a 48 MiB pack; the pack must stream, not load"
        );
        println!(
            "bounded-memory probe: RSS delta {delta} KiB across {} bytes",
            pack_len
        );
        assert!(
            quarantine_dirs(&dir).is_empty(),
            "quarantine removed after a large probe"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Cancelling the probe mid-index still removes the quarantine dir: the
    /// guard owns the cleanup, not the future's tail. The pack is large so
    /// the abort lands while `index-pack` is still running.
    #[tokio::test]
    async fn cancelled_probe_removes_its_quarantine() {
        let guard = temp_dir("ff-cancel");
        let dir = guard.path().to_path_buf();
        let bare = dir.join("t.git");
        init_bare(&bare).await.expect("init");
        let work = dir.join("w");
        std::fs::create_dir_all(&work).expect("work");
        git_in(&work, &["init", "-b", "main"]).await;
        git_in(&work, &["commit", "--allow-empty", "-m", "one"]).await;
        let a = git_in(&work, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        git_in(
            &dir,
            &[
                &format!("--git-dir={}", bare.display()),
                "fetch",
                work.to_str().expect("work path"),
                "+refs/heads/main:refs/heads/main",
            ],
        )
        .await;
        let blob = work.join("big.bin");
        let rand = std::fs::File::open("/dev/urandom").expect("urandom");
        let out = std::fs::File::create(&blob).expect("blob");
        use std::io::{Read, Write};
        let mut out = std::io::BufWriter::new(out);
        let mut rand = std::io::BufReader::new(rand);
        std::io::copy(&mut rand.by_ref().take(64 * 1024 * 1024), &mut out).expect("fill");
        out.flush().expect("flush");
        drop(out);
        git_in(&work, &["add", "big.bin"]).await;
        git_in(&work, &["commit", "-m", "big"]).await;
        let b = git_in(&work, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        // Past the 64 MiB stdout cap, so the pack goes to disk, never RAM:
        // `pack-objects` writes `<prefix>-<hash>.pack`, which is appended
        // behind the head with a kernel-buffered copy.
        let prefix = dir.join("packsrc").to_string_lossy().into_owned();
        let pack_name = exec::run_cmd_stdin(
            "git",
            &["pack-objects", "--revs", prefix.as_str()],
            format!("{b}\n^{a}\n").as_bytes(),
            Some(&work),
            &[],
            Duration::from_secs(120),
        )
        .await
        .expect("pack");
        let pack_name = String::from_utf8(pack_name).expect("pack name");
        let pack_name = pack_name.trim().to_string();
        let mut head =
            pkt_line_bytes(format!("{a} {b} refs/heads/main\0report-status\n").as_bytes());
        head.extend_from_slice(b"0000");
        let path = dir.join("push-cancel.pack");
        {
            use std::io::Write;
            let mut spool = std::fs::File::create(&path).expect("spool");
            spool.write_all(&head).expect("head");
            let mut pack_file =
                std::fs::File::open(format!("{prefix}-{pack_name}.pack")).expect("pack file");
            assert!(
                pack_file.metadata().expect("pack stat").len() > 40 * 1024 * 1024,
                "the test pack must stay incompressible"
            );
            std::io::copy(&mut pack_file, &mut spool).expect("append pack");
        }
        let spooled = SpooledPush { path, head };
        let dir_task = dir.clone();
        let bare_task = bare.clone();
        let handle = tokio::spawn(async move {
            let updates = vec![("refs/heads/main", a.as_str(), b.as_str())];
            ff_updates_allowed(&bare_task, &updates, &spooled, &dir_task).await
        });
        // Wait for the probe to create its quarantine dir (yield, never
        // sleep), then cancel while `index-pack` is still indexing.
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            if !quarantine_dirs(&dir).is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the probe never created its quarantine dir"
            );
            tokio::task::yield_now().await;
        }
        handle.abort();
        let _ = handle.await;
        let leftovers = quarantine_dirs(&dir);
        assert!(
            leftovers.is_empty(),
            "a cancelled probe leaves no quarantine dir, left: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
