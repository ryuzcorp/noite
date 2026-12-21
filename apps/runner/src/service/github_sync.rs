//! Force sync with the GitHub origin ("Sync from GitHub").
//!
//! An app created by a GitHub import keeps its import source on the row. This
//! lane re-fetches that source's ref through the same hardened clone path and
//! validators the import uses, and makes the production branch's tree equal
//! to the origin's tree at its current tip by writing **one** new commit on
//! top of the current tip (message names the repo and the origin sha). Local
//! edits made in Noite are overwritten in the tree but stay in history, so
//! nothing is lost.
//!
//! Flow (all synchronous; a small repo syncs in seconds):
//! 1. Load the stored source; refuse an app that was not imported (400).
//! 2. Refuse while an import runs here (409) and while the branch is
//!    protected for the caller's role (409, same rule as a web commit).
//! 3. Clone the origin (size-capped, https-only, no redirects — the import's
//!    [`crate::transfer::import`] path) and resolve the tree to publish (the
//!    whole tree, or the imported subdirectory's tree).
//! 4. If the trees are already equal, it is a no-op answering `upToDate`
//!    (the last-synced sha is still recorded).
//! 5. If the branch holds commits since the last sync and the caller did not
//!    confirm, refuse with the count (409) — the UI turns that into its
//!    "will be overwritten in the tree; they stay in history" confirmation.
//! 6. Commit the origin tree on top of the current tip and move `main` with
//!    [`crate::git::forge::publish_ref`]'s compare-and-swap: a push that
//!    raced the sync keeps its tip and the sync is refused with "tip moved"
//!    instead of clobbering it. The move publishes exactly like a push, so
//!    the normal deploy pipeline, branch rules and environments apply.
//!
//! `file://` clones exist only behind [`crate::transfer::import::Protocols`]'s
//! test seam, which the REST path never enables.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::models::{new_id, now_iso, App, AppSource, GitSource};
use crate::AppState;
use crate::{
    git::{forge, git_identity},
    host::exec,
    transfer::import,
};

use super::projects::app_or_404;

/// Temp ref the fetched origin is staged under in the push mirror. Separate
/// from the import's staging ref, so a sync can never collide with one; it is
/// deleted before the publish so it never reaches the manifest.
const SYNC_REF: &str = "refs/noite/sync";

/// Channel for the sync's `app_event` lines (best effort, like the import's).
const CHANNEL: &str = "sync";

/// What the Sync button needs before it asks: the stored origin, the last
/// synced sha, the local tip, the origin's tip and how many Noite commits a
/// sync would overwrite in the tree. `current_tip` is the mirror's `main`
/// (the compare-and-swap the sync builds on); `origin_tip` is GitHub's tip
/// from an `ls-remote` of the stored source through the hardened clone path
/// (`None` when that lookup fails — the local counts stay authoritative).
/// No clone, so no `upToDate`: the sync answer itself says whether the
/// origin moved.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GithubSyncStatus {
    pub imported: bool,
    pub owner: Option<String>,
    pub repo: Option<String>,
    #[serde(default, rename = "ref")]
    pub reference: Option<String>,
    pub path: Option<String>,
    pub last_sync_sha: Option<String>,
    pub current_tip: Option<String>,
    pub origin_tip: Option<String>,
    pub noite_commits: u64,
}

/// The sync request body. `confirm` acknowledges overwriting the counted
/// Noite commits; `expectedTip` is the compare-and-set the status showed, so
/// a push that raced the confirmation is refused instead of being silently
/// built upon. `role` is the caller's app role for the protected-branch rule.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GithubSyncBody {
    #[serde(default)]
    pub expected_tip: Option<String>,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub role: Option<String>,
}

/// One new commit with the origin's tree, on top of the previous tip.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncedDetail {
    pub sha: String,
    pub origin_sha: String,
    pub noite_overwritten: u64,
}

/// The origin's tree already matches the branch: no commit, no deploy.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpToDateDetail {
    pub sha: String,
    pub origin_sha: String,
}

/// What a sync did, as the UI's button states read it: `synced` (new commit
/// + deploy), `upToDate` (no-op), or a 409 (`confirmRequired` count, `tip
/// moved`, import running, protected branch).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum GithubSyncOutcome {
    Synced(SyncedDetail),
    UpToDate(UpToDateDetail),
}

/// The stored import source, or a refusal for an app that was not imported.
/// Template apps carry the same Git source shape, so they sync too.
fn stored_source(app: &App) -> Result<GitSource, ApiError> {
    let Some(stored) = app.import_source.clone() else {
        return Err(ApiError::bad(
            "this app was not created from a GitHub import",
        ));
    };
    let source: AppSource = serde_json::from_str(&stored)
        .map_err(|e| ApiError::internal(format!("stored import source is unreadable: {e}")))?;
    match source {
        AppSource::Git(git) => Ok(git),
        AppSource::Blank => Err(ApiError::bad(
            "this app was not created from a GitHub import",
        )),
    }
}

/// Resolve the clone target: the hardened GitHub allowlist, or — only behind
/// the test seam — a `file://` fixture the tests clone instead of the network.
fn resolve_target(url: &str, protocols: import::Protocols) -> Result<import::ImportTarget, String> {
    if protocols.file && url.starts_with("file://") {
        if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err("file URL must not contain whitespace".to_string());
        }
        return Ok(import::ImportTarget {
            owner: "fixture".to_string(),
            repo: "fixture".to_string(),
            clone_url: url.to_string(),
        });
    }
    import::github_url(url)
}

/// `app_event` line for the sync feed (best effort: a lost event never fails
/// the sync itself).
async fn note(state: &AppState, app: &App, event: &str, description: &str) {
    let _ = crate::db::insert_app_event(
        &state.pool,
        &new_id(),
        &app.id,
        CHANNEL,
        event,
        description,
        "🔄",
        "{}",
        "",
        &now_iso(),
    )
    .await;
}

fn git_dir_arg(mirror: &Path) -> String {
    format!("--git-dir={}", mirror.display())
}

async fn current_tip(mirror: &Path) -> anyhow::Result<Option<String>> {
    Ok(crate::git::git_http::list_refs(mirror)
        .await?
        .get("refs/heads/main")
        .cloned())
}

/// The origin's tip from an `ls-remote` of the stored source, through the
/// same hardened path the clone uses: the protocol allowlist (https-only,
/// `file://` only behind the test seam) and no redirects, with the URL built
/// from the validated owner/repo so nothing the caller typed reaches git
/// verbatim. `reference` pins the query to the imported ref; absent queries
/// `HEAD`. A sha-pinned source needs no lookup — the pin is the tip. `None`
/// on any failure: the status answers the local counts anyway.
async fn origin_tip(
    target: &import::ImportTarget,
    reference: Option<&str>,
    protocols: import::Protocols,
) -> Option<String> {
    if let Some(pinned) = reference {
        if pinned.len() == 40 && pinned.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(pinned.to_string());
        }
    }
    let mut owned = protocols.args();
    owned.extend([
        "ls-remote".to_string(),
        "--".to_string(),
        target.clone_url.clone(),
        reference.unwrap_or("HEAD").to_string(),
    ]);
    let args: Vec<&str> = owned.iter().map(String::as_str).collect();
    let out = exec::run_cmd("git", &args, None, &[], GIT_TIMEOUT)
        .await
        .ok()?;
    // `<sha>\t<ref>` per line; the first 40-hex field is the tip.
    out.lines().find_map(|line| {
        let sha = line.split_whitespace().next()?;
        (sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit())).then(|| sha.to_string())
    })
}

async fn tree_of(mirror: &Path, rev: &str) -> anyhow::Result<String> {
    import::rev_parse(mirror, &format!("{rev}^{{tree}}")).await
}

/// How many commits on the branch the new tree would overwrite: the commits
/// since the last sync, or the whole history when nothing was recorded (or
/// the recorded sha is not an ancestor — a hand-moved branch). Never fails:
/// an unresolvable history counts everything rather than blocking the sync.
async fn local_commits(mirror: &Path, last_sync: Option<&str>, tip: &str) -> u64 {
    let dir = git_dir_arg(mirror);
    if let Some(last) = last_sync {
        let range = format!("{last}..{tip}");
        if let Ok(out) = exec::run_cmd(
            "git",
            &[&dir, "rev-list", "--count", &range],
            None,
            &[],
            GIT_TIMEOUT,
        )
        .await
        {
            if let Ok(n) = out.trim().parse::<u64>() {
                return n;
            }
        }
    }
    exec::run_cmd(
        "git",
        &[&dir, "rev-list", "--count", tip],
        None,
        &[],
        GIT_TIMEOUT,
    )
    .await
    .ok()
    .and_then(|out| out.trim().parse::<u64>().ok())
    .unwrap_or(0)
}

const GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// The sync status: the stored origin, the origin's tip, and the local
/// counts the confirmation dialog shows. Reads the mirror plus one
/// `ls-remote` of the stored source; never clones.
pub async fn status(state: &AppState, id: &str) -> Result<GithubSyncStatus, ApiError> {
    status_with(state, id, import::Protocols::default()).await
}

/// [`status`] with the lookup's protocol set: the tests pass `file: true`
/// so a fixture repo stands in for github.com. The REST path never does.
pub(crate) async fn status_with(
    state: &AppState,
    id: &str,
    protocols: import::Protocols,
) -> Result<GithubSyncStatus, ApiError> {
    let app = app_or_404(state, id).await?;
    let empty = || GithubSyncStatus {
        imported: false,
        owner: None,
        repo: None,
        reference: None,
        path: None,
        last_sync_sha: None,
        current_tip: None,
        origin_tip: None,
        noite_commits: 0,
    };
    let source = match stored_source(&app) {
        Ok(source) => source,
        Err(_) => return Ok(empty()),
    };
    // A stored source was validated at creation; a parse failure here only
    // hides the owner/repo, never the imported gate.
    let (owner, repo) = match import::github_url(&source.url) {
        Ok(target) => (Some(target.owner), Some(target.repo)),
        Err(_) => (None, None),
    };
    let bare = forge::read_mirror(state, &app.slug)
        .await
        .map_err(ApiError::from_anyhow)?;
    let tip = current_tip(&bare).await.map_err(ApiError::from_anyhow)?;
    let noche = match &tip {
        Some(sha) => local_commits(&bare, app.last_sync_sha.as_deref(), sha).await,
        None => 0,
    };
    // Best effort: a failed lookup leaves `origin_tip` empty while the
    // local counts above stay authoritative.
    let origin = match resolve_target(&source.url, protocols) {
        Ok(target) => origin_tip(&target, source.reference.as_deref(), protocols).await,
        Err(_) => None,
    };
    Ok(GithubSyncStatus {
        imported: true,
        owner,
        repo,
        reference: source.reference,
        path: source.path,
        last_sync_sha: app.last_sync_sha,
        current_tip: tip,
        origin_tip: origin,
        noite_commits: noche,
    })
}

/// A sync that would overwrite Noite commits without `confirm`. Carried as a
/// typed error (like [`crate::git::forge::RefConflict]`), so the 409 survives
/// [`sync_error`]'s string mapping instead of collapsing into a 500.
#[derive(Debug)]
struct ConfirmRequired {
    count: u64,
}

impl std::fmt::Display for ConfirmRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let noun = if self.count == 1 { "commit" } else { "commits" };
        write!(
            f,
            "{} Noite {noun} will be overwritten in the tree; they stay in history. Retry the sync with confirm.",
            self.count
        )
    }
}

impl std::error::Error for ConfirmRequired {}

/// Map a sync failure onto the runner's error vocabulary: an unknown ref is a
/// 400, a lost compare-and-swap or an unconfirmed overwrite a 409, anything
/// else a 500.
fn sync_error(e: anyhow::Error) -> ApiError {
    let msg = format!("{e:#}");
    if e.downcast_ref::<ConfirmRequired>().is_some() || msg.contains("tip moved") {
        ApiError::conflict(msg)
    } else if msg.contains("not found")
        || msg.contains("unknown revision")
        || msg.contains("unknown field")
        || msg.contains("Could not find")
    {
        ApiError::bad(msg)
    } else {
        ApiError::internal(msg)
    }
}

pub async fn sync(
    state: &AppState,
    id: &str,
    body: &GithubSyncBody,
) -> Result<GithubSyncOutcome, ApiError> {
    sync_with(state, id, body, import::Protocols::default()).await
}

/// [`sync`] with the clone's protocol set: the tests pass `file: true` so a
/// fixture repo stands in for github.com. The REST path never does.
pub(crate) async fn sync_with(
    state: &AppState,
    id: &str,
    body: &GithubSyncBody,
    protocols: import::Protocols,
) -> Result<GithubSyncOutcome, ApiError> {
    if super::projects::deleting(id) {
        return Err(ApiError::conflict("the app is being deleted"));
    }
    let app = app_or_404(state, id).await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    let source = stored_source(&app)?;
    if import::is_running(&app.id) {
        return Err(ApiError::conflict("an import is already running"));
    }
    let target = resolve_target(&source.url, protocols).map_err(ApiError::bad)?;
    if let Some(reference) = &source.reference {
        import::import_ref(reference).map_err(ApiError::bad)?;
    }
    if let Some(path) = &source.path {
        import::import_path(path).map_err(ApiError::bad)?;
    }
    // Native branch rules are deleted (stack spec §2: GitHub owns review
    // policy). A sync writes a commit to `main`, exactly like a browser
    // commit, so it keeps the admin gate unconditionally: default-deny.
    if body.role.as_deref() != Some("admin") {
        return Err(ApiError::conflict(
            "refs/heads/main is protected; a sync needs an admin (open a pull request on GitHub for review)",
        ));
    }
    // Short locked phase: make sure the forge mirror exists and is synced
    // from the platform node, read the tip the commit and the CAS below
    // build on, and fail a stale confirmation fast — before the clone. The
    // lock is dropped before the network step, so a slow origin never stalls
    // pushes; the publish's compare-and-swap is the race guard.
    let tip = {
        let _push = state.wal.lock(&app.slug).await;
        let bare = crate::git::forge::read_mirror_for_app(state, &app)
            .await
            .map_err(|e| ApiError::internal(format!("{e:#}")))?;
        current_tip(&bare).await.map_err(ApiError::from_anyhow)?
    };
    if let (Some(wanted), Some(have)) = (body.expected_tip.as_deref(), tip.as_deref()) {
        if wanted != have {
            return Err(ApiError::conflict(
                "the branch moved during the sync; retry",
            ));
        }
    }
    // The clone is the long step: the row may have been deleted (or renamed)
    // while it ran, and the slug may already belong to another app.
    let scratch = exec::work_root(&state.config)
        .join("github-sync")
        .join(format!("{}-{}", app.slug, new_id()));
    tokio::fs::create_dir_all(&scratch)
        .await
        .map_err(|e| ApiError::internal(format!("could not make the sync scratch dir: {e}")))?;
    let outcome = sync_into(
        state,
        &app,
        &source,
        &target,
        tip.as_deref(),
        body.confirm,
        &scratch,
        protocols,
    )
    .await;
    let _ = tokio::fs::remove_dir_all(&scratch).await;
    outcome.map_err(sync_error)
}

/// The body of [`sync_with`] with the scratch dir already made, so the
/// cleanup above runs on every path.
#[allow(clippy::too_many_arguments)]
async fn sync_into(
    state: &AppState,
    app: &App,
    source: &GitSource,
    target: &import::ImportTarget,
    tip: Option<&str>,
    confirm: bool,
    scratch: &Path,
    protocols: import::Protocols,
) -> anyhow::Result<GithubSyncOutcome> {
    let origin_sha =
        import::clone_scratch(target, source.reference.as_deref(), scratch, protocols).await?;
    import::ensure_app_target(state, app).await?;
    // The mirror the clone lands in: node-synced (the node is the store),
    // then the GitHub fetch stages under the temp ref, and
    // `publish_ref` does the one visible ref move below, exactly like the
    // import.
    let mirror = crate::git::forge::read_mirror_for_app(state, app)
        .await
        .map_err(|e| anyhow::anyhow!("{e:#}"))?;
    import::fetch_into(&mirror, &scratch.join("upstream.git"), "HEAD", SYNC_REF).await?;
    let staged = import::rev_parse(&mirror, SYNC_REF).await?;
    let subdir = source
        .path
        .as_deref()
        .map(import::import_path)
        .transpose()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let origin_tree = if source.squash || subdir.is_some() {
        let short = &origin_sha[..origin_sha.len().min(7)];
        match import::squash_tree(&mirror, &staged, target, subdir.as_deref(), short).await {
            Ok((tree, _)) => tree,
            Err(e) => {
                import::drop_ref(&mirror, SYNC_REF).await?;
                return Err(e);
            }
        }
    } else {
        tree_of(&mirror, &staged).await?
    };
    let current_tree = match tip {
        Some(sha) => Some(tree_of(&mirror, sha).await?),
        None => None,
    };
    if current_tree.as_deref() == Some(origin_tree.as_str()) {
        import::drop_ref(&mirror, SYNC_REF).await?;
        // Still the latest observation: record the tip carrying it, best
        // effort. The tip is what the next Noite-commit count is based from,
        // so a base that already carries the origin never counts itself.
        if let Some(tip_sha) = tip {
            if let Err(e) = crate::db::set_last_sync_sha(&state.pool, &app.id, tip_sha).await {
                tracing::warn!(app_id = %app.id, error = %format!("{e:#}"), "sync last-sync record");
            }
        }
        note(
            state,
            app,
            "GitHub sync",
            &format!("already up to date at {origin_sha:.7}"),
        )
        .await;
        let sha = tip.unwrap_or_default().to_string();
        return Ok(GithubSyncOutcome::UpToDate(UpToDateDetail {
            sha,
            origin_sha,
        }));
    }
    let noche = match tip {
        Some(sha) => local_commits(&mirror, app.last_sync_sha.as_deref(), sha).await,
        None => 0,
    };
    if noche > 0 && !confirm {
        import::drop_ref(&mirror, SYNC_REF).await?;
        return Err(ConfirmRequired { count: noche }.into());
    }
    let short = &origin_sha[..origin_sha.len().min(7)];
    let origin_name = match &subdir {
        Some(path) => format!("{}/{}/{path}", target.owner, target.repo),
        None => format!("{}/{}", target.owner, target.repo),
    };
    let message = format!("Sync from {origin_name}@{short}");
    let identity = git_identity::noreply(&state.config, &source.actor.user_id, &source.actor.name);
    let dir = git_dir_arg(&mirror);
    let parent = tip.map(|sha| format!("-p{sha}"));
    let mut args: Vec<&str> = vec![&dir, "commit-tree", &origin_tree];
    if let Some(parent) = parent.as_deref() {
        args.push(parent);
    }
    args.extend(["-m", &message]);
    let new_sha = exec::run_cmd(
        "git",
        &args,
        None,
        &[
            ("GIT_AUTHOR_NAME", identity.name.as_str()),
            ("GIT_AUTHOR_EMAIL", identity.email.as_str()),
            ("GIT_COMMITTER_NAME", identity.name.as_str()),
            ("GIT_COMMITTER_EMAIL", identity.email.as_str()),
        ],
        GIT_TIMEOUT,
    )
    .await
    .map(|out| out.trim().to_string())?;
    import::drop_ref(&mirror, SYNC_REF).await?;
    // Compare-and-swap on the branch tip: a push that raced the sync wins and
    // this move is refused with "tip moved" instead of losing the push.
    forge::publish_ref(state, app, forge::DEFAULT_BRANCH, tip, Some(&new_sha)).await?;
    // The new commit carries the origin tree: it becomes the base the next
    // Noite-commit count is measured from, so a sync never counts itself.
    if let Err(e) = crate::db::set_last_sync_sha(&state.pool, &app.id, &new_sha).await {
        tracing::warn!(app_id = %app.id, error = %format!("{e:#}"), "sync last-sync record");
    }
    note(
        state,
        app,
        "GitHub sync",
        &format!("synced to {origin_name}@{short} ({noche} overwritten)"),
    )
    .await;
    Ok(GithubSyncOutcome::Synced(SyncedDetail {
        sha: new_sha,
        origin_sha,
        noite_overwritten: noche,
    }))
}

/// PR triggers (stack spec §6.1; Farol delivery slice).
///
/// A pull request attaches to its branch's preview target — it never
/// allocates a second environment. `pr_opened` advances the branch target
/// to the API-resolved tip (the webhook body's SHA is never authority) and
/// records the PR metadata; `pr_closed` detaches the metadata without
/// deleting the target, so a pinned or explicitly configured branch preview
/// survives its PR. Without App credentials (or without an attached
/// repository) the open path parks with the owner step as its pointer —
/// the reconcile loop parks the same way — and the close path still
/// detaches local metadata it can reach.
pub async fn pr_opened(
    state: &AppState,
    app_id: &str,
    branch: &str,
    pr_number: i64,
) -> anyhow::Result<crate::fleet::reconcile::PrTriggerOutcome> {
    use crate::fleet::reconcile as trigger;
    let master = state
        .config
        .require_master_key()
        .map_err(|e| anyhow::anyhow!("{e:#}"))?;
    let app = trigger::load_app(&state.pool, master)
        .await
        .map_err(|e| anyhow::anyhow!("github app credentials do not open: {e:#}"))?;
    let Some(app) = app else {
        return Ok(trigger::PrTriggerOutcome::Parked {
            pointer: trigger::parked_pointer("PR trigger + sticky PR comment"),
        });
    };
    let binding = trigger::binding_for_app(&state.pool, app_id)
        .await
        .map_err(|e| anyhow::anyhow!("project binding read failed: {e:#}"))?;
    let Some((installation_id, repository_id)) = binding else {
        return Ok(trigger::PrTriggerOutcome::Parked {
            pointer: "project is not attached to a GitHub repository \
                 (owner step: attach-github provisioning); PR trigger parked until then"
                .to_string(),
        });
    };
    let api = trigger::GithubApi::new(&state.config.github_api_base, app.app_id, app.pem)
        .map_err(|e| anyhow::anyhow!("github api client failed: {e:#}"))?;
    trigger::pr_opened_with(
        &state.pool,
        &api,
        installation_id,
        repository_id,
        app_id,
        branch,
        pr_number,
    )
    .await
}

/// Detach PR metadata on PR close. Local-only: needs no App credentials
/// and deletes only the metadata row, never the branch target itself.
pub async fn pr_closed(state: &AppState, app_id: &str, branch: &str) -> anyhow::Result<bool> {
    crate::fleet::reconcile::detach_pr_on_close(&state.pool, app_id, branch)
        .await
        .map_err(|e| anyhow::anyhow!("pr metadata detach failed: {e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use std::sync::Arc;
    use tower::ServiceExt;

    /// The API harness with a stateful S3 stub: the GitHub clone path needs
    /// the same PUT/HEAD behavior production uses, which the shared
    /// harness's LIST-only stub refuses.
    ///
    /// Everything else mirrors [`crate::api::tests::Harness`].
    struct SyncHarness {
        router: axum::Router,
        state: AppState,
        dir: PathBuf,
    }

    impl SyncHarness {
        async fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("noite-sync-{}", new_id()));
            std::fs::create_dir_all(&dir).expect("temp dir");
            let (s3, _objects) = crate::testutil::spawn_stateful_s3_stub().await;
            let mut cfg = crate::config::config_for_tests();
            cfg.database_url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
            cfg.s3_endpoint = s3.clone();
            cfg.s3_public_endpoint = s3;
            cfg.work_dir = dir.join("work").to_string_lossy().into_owned();
            cfg.caddyfile_path = dir.join("Caddyfile").to_string_lossy().into_owned();
            cfg.caddy_access_log = dir.join("access.log").to_string_lossy().into_owned();
            let config = Arc::new(cfg);
            let pool = crate::db::connect(&config.database_url)
                .await
                .expect("connect db");
            let (tip_tx, _tip_rx) = crate::git::tips::channel();
            let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
            let state = AppState {
                pool,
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
                dns: std::sync::Arc::new(crate::dns::FakeResolver::default()),
                bucket_ok: Arc::new(tokio::sync::RwLock::new((
                    true,
                    String::new(),
                    std::time::Instant::now(),
                ))),
                started_at: chrono::Utc::now(),
                source_maps: Default::default(),
            };
            let router = crate::api::router::router_for_tests(state.clone());
            Self { router, state, dir }
        }

        async fn seed_app(&self, slug: &str) -> App {
            crate::db::create_app(
                &self.state.pool,
                &self.state.config,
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

        async fn rest(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
            let mut builder = Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", "Bearer test-token");
            let body = match body {
                Some(value) => {
                    builder = builder.header("content-type", "application/json");
                    Body::from(value.to_string())
                }
                None => Body::empty(),
            };
            let request = builder.body(body).expect("build request");
            let response = self
                .router
                .clone()
                .oneshot(request)
                .await
                .expect("router call");
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("read body");
            let value = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes)
                    .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
            };
            (status, value)
        }

        async fn finish(&self) {
            self.state.pool.clone().close().await;
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Drop for SyncHarness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn git(cwd: &Path, args: &[&str]) -> String {
        crate::host::exec::run_cmd(
            "git",
            args,
            Some(cwd),
            &[
                ("GIT_AUTHOR_NAME", "Test"),
                ("GIT_AUTHOR_EMAIL", "test@example.com"),
                ("GIT_COMMITTER_NAME", "Test"),
                ("GIT_COMMITTER_EMAIL", "test@example.com"),
            ],
            Duration::from_secs(60),
        )
        .await
        .unwrap_or_else(|e| panic!("git {args:?}: {e:#}"))
    }

    fn file_protocols() -> import::Protocols {
        import::Protocols { file: true }
    }

    /// A fixture "GitHub origin": a plain repo with one commit. Callers add
    /// commits to move the origin, exactly like pushing upstream.
    async fn fixture(dir: &Path, name: &str, body: &str) -> PathBuf {
        let upstream = dir.join(name);
        std::fs::create_dir_all(&upstream).expect("dirs");
        std::fs::write(upstream.join("index.html"), body).expect("write");
        git(&upstream, &["init", "-b", "main"]).await;
        git(&upstream, &["add", "-A"]).await;
        git(&upstream, &["commit", "-m", "one"]).await;
        upstream
    }

    async fn commit_all(upstream: &Path, body: &str, message: &str) {
        std::fs::write(upstream.join("index.html"), body).expect("write");
        git(upstream, &["add", "-A"]).await;
        git(upstream, &["commit", "-m", message]).await;
    }

    fn test_actor() -> git_identity::Actor {
        git_identity::Actor {
            user_id: "user_1".to_string(),
            name: "User One".to_string(),
        }
    }

    /// Point one app's node remote at a local bare repo (the fake platform
    /// node this sync pushes to through the `source::mirror` test seam).
    async fn with_node(h: &SyncHarness, app: &App) -> PathBuf {
        let node = h.dir.join(format!("node-{}.git", app.slug));
        crate::host::exec::run_cmd(
            "git",
            &[
                "init",
                "--quiet",
                "--bare",
                "--initial-branch=main",
                node.to_str().expect("node path"),
            ],
            None,
            &[],
            Duration::from_secs(60),
        )
        .await
        .expect("init fake node");
        crate::host::exec::run_cmd(
            "git",
            &["symbolic-ref", "HEAD", "refs/heads/_fake-unborn"],
            Some(&node),
            &[],
            Duration::from_secs(60),
        )
        .await
        .expect("unborn fake head");
        crate::source::mirror::set_test_remote(&app.id, node.to_str().expect("node path"));
        node
    }

    async fn seed_imported(h: &SyncHarness, slug: &str, upstream: &Path) -> App {
        let app = h.seed_app(slug).await;
        with_node(h, &app).await;
        let source = AppSource::Git(GitSource {
            url: format!("file://{}", upstream.display()),
            reference: None,
            squash: false,
            path: None,
            actor: test_actor(),
        });
        let stored = serde_json::to_string(&source).expect("source json");
        crate::db::set_app_import_source(&h.state.pool, &app.id, Some(&stored))
            .await
            .expect("store source");
        app_or_404(&h.state, &app.id).await.expect("reload")
    }

    fn confirm(role: Option<&str>) -> GithubSyncBody {
        GithubSyncBody {
            expected_tip: None,
            confirm: true,
            role: role.map(str::to_string),
        }
    }

    async fn mirror_of(state: &AppState, app: &App) -> PathBuf {
        let bare = forge::read_mirror(state, &app.slug).await.expect("mirror");
        bare
    }

    async fn rev_list_count(mirror: &Path, rev: &str) -> u64 {
        let dir = git_dir_arg(mirror);
        exec::run_cmd(
            "git",
            &[&dir, "rev-list", "--count", rev],
            None,
            &[],
            GIT_TIMEOUT,
        )
        .await
        .expect("count")
        .trim()
        .parse()
        .expect("number")
    }

    async fn tree_rev(mirror: &Path, rev: &str) -> String {
        tree_of(mirror, rev).await.expect("tree")
    }

    /// A sync to a changed origin writes exactly one commit with the origin's
    /// tree, on top of the previous tip, and moves `main` to it — the move
    /// that publishes to the platform node and starts the deploy.
    #[tokio::test]
    async fn sync_to_a_changed_origin_writes_one_commit_with_the_origin_tree() {
        let h = SyncHarness::new().await;
        let upstream = fixture(&h.dir, "upstream", "v1").await;
        let app = seed_imported(&h, "sync-changed", &upstream).await;

        let first = sync_with(&h.state, &app.id, &confirm(Some("admin")), file_protocols())
            .await
            .expect("first sync");
        let GithubSyncOutcome::Synced(first) = first else {
            panic!("a fresh app always syncs, got {first:?}");
        };
        let mirror = mirror_of(&h.state, &app).await;
        assert_eq!(rev_list_count(&mirror, "refs/heads/main").await, 1);
        assert_eq!(
            tree_rev(&mirror, "refs/heads/main").await,
            tree_rev(&mirror, &first.sha).await
        );

        commit_all(&upstream, "v2", "two").await;
        let origin_v2 = git(&upstream, &["rev-parse", "HEAD"]).await;
        let second = sync_with(&h.state, &app.id, &confirm(Some("admin")), file_protocols())
            .await
            .expect("second sync");
        let GithubSyncOutcome::Synced(second) = second else {
            panic!("a moved origin syncs, got {second:?}");
        };
        assert_eq!(second.origin_sha, origin_v2.trim());
        // Exactly one new commit, on top of the previous tip, with the
        // origin's tree — and the message names the repo and the origin sha.
        assert_eq!(rev_list_count(&mirror, "refs/heads/main").await, 2);
        let dir = git_dir_arg(&mirror);
        let parent = exec::run_cmd(
            "git",
            &[&dir, "rev-parse", &format!("{}^", second.sha)],
            None,
            &[],
            GIT_TIMEOUT,
        )
        .await
        .expect("parent");
        assert_eq!(parent.trim(), first.sha);
        assert_eq!(
            tree_rev(&mirror, &second.sha).await,
            tree_rev(&mirror, origin_v2.trim()).await
        );
        let subject = exec::run_cmd(
            "git",
            &[&dir, "log", "-1", "--format=%s", &second.sha],
            None,
            &[],
            GIT_TIMEOUT,
        )
        .await
        .expect("subject");
        assert!(
            subject.trim().starts_with("Sync from fixture/fixture@"),
            "message names the repo and sha: {subject}"
        );
        // The publish moved `main` to the new commit: the same move a push
        // makes, which is what starts the deploy.
        let tip = current_tip(&mirror).await.expect("tip").expect("main");
        assert_eq!(tip, second.sha);
        // The sync commit is recorded as the base for the next confirmation
        // count, so the sync never counts itself.
        let row = app_or_404(&h.state, &app.id).await.expect("reload");
        assert_eq!(row.last_sync_sha.as_deref(), Some(second.sha.as_str()));
        h.finish().await;
    }

    /// An unchanged origin is a no-op: no commit, no deploy, same tip.
    #[tokio::test]
    async fn sync_to_an_unchanged_origin_is_a_no_op() {
        let h = SyncHarness::new().await;
        let upstream = fixture(&h.dir, "upstream", "v1").await;
        let app = seed_imported(&h, "sync-clean", &upstream).await;

        let first = sync_with(&h.state, &app.id, &confirm(Some("admin")), file_protocols())
            .await
            .expect("first sync");
        let GithubSyncOutcome::Synced(first) = first else {
            panic!("a fresh app always syncs, got {first:?}");
        };
        let mirror = mirror_of(&h.state, &app).await;
        let again = sync_with(&h.state, &app.id, &confirm(Some("admin")), file_protocols())
            .await
            .expect("second sync");
        let GithubSyncOutcome::UpToDate(again) = again else {
            panic!("an unchanged origin is up to date, got {again:?}");
        };
        assert_eq!(again.sha, first.sha);
        assert_eq!(again.origin_sha, first.origin_sha);
        assert_eq!(rev_list_count(&mirror, "refs/heads/main").await, 1);
        h.finish().await;
    }

    /// An app that was not created from an import is refused, without cloning.
    #[tokio::test]
    async fn sync_refuses_an_app_that_was_not_imported() {
        let h = SyncHarness::new().await;
        let app = h.seed_app("sync-blank").await;
        let err = sync_with(&h.state, &app.id, &confirm(Some("admin")), file_protocols())
            .await
            .expect_err("a blank app has no origin");
        assert!(matches!(err, ApiError::BadRequest(_)), "{err:?}");
        assert!(
            format!("{err:?}").contains("not created from a GitHub import"),
            "{err:?}"
        );
        // The REST surface answers the same refusal.
        let (status, _) = h
            .rest(
                "POST",
                &format!("/v1/apps/{}/sync-from-github", app.id),
                Some(json!({})),
            )
            .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        h.finish().await;
    }

    /// A sync that raced a push is refused rather than clobbering it: the
    /// confirmation read tip T1, the push moved to T2, and the sync's
    /// compare-and-set keeps T2's tree and writes nothing.
    #[tokio::test]
    async fn sync_racing_a_push_is_refused_and_writes_nothing() {
        let h = SyncHarness::new().await;
        let upstream = fixture(&h.dir, "upstream", "v1").await;
        let app = seed_imported(&h, "sync-race", &upstream).await;
        let first = sync_with(&h.state, &app.id, &confirm(Some("admin")), file_protocols())
            .await
            .expect("first sync");
        let GithubSyncOutcome::Synced(first) = first else {
            panic!("a fresh app always syncs, got {first:?}");
        };

        // The push wins: a web commit on top of the synced tip.
        let pushed = crate::deploy::web_commit::web_commit(
            &h.state,
            &app,
            &git_identity::noreply(&h.state.config, "user_1", "User One"),
            "push wins",
            crate::deploy::web_commit::WebChanges {
                files: &[crate::deploy::web_commit::WebFile {
                    path: "pushed.txt".to_string(),
                    content: crate::deploy::web_commit::WebContent::Text("push".to_string()),
                }],
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            Some("main"),
            None,
            None,
        )
        .await
        .expect("push");
        assert_ne!(pushed, first.sha);

        // The stale confirmation (read at `first.sha`) must not build on it.
        commit_all(&upstream, "v2", "two").await;
        let body = GithubSyncBody {
            expected_tip: Some(first.sha.clone()),
            confirm: true,
            role: Some("admin".to_string()),
        };
        let err = sync_with(&h.state, &app.id, &body, file_protocols())
            .await
            .expect_err("a moved branch refuses the stale sync");
        assert!(matches!(err, ApiError::Conflict(_)), "{err:?}");
        assert!(format!("{err:?}").contains("moved"), "{err:?}");

        // Nothing was written: the tip is still the push, with its tree.
        let mirror = mirror_of(&h.state, &app).await;
        let tip = current_tip(&mirror).await.expect("tip").expect("main");
        assert_eq!(tip, pushed);
        assert_eq!(rev_list_count(&mirror, "refs/heads/main").await, 2);
        h.finish().await;
    }

    /// Without confirmation, a sync that would overwrite Noite commits names
    /// the count and writes nothing; with it, the sync lands. The sync's own
    /// commit is the base, so only genuine Noite-side commits count.
    #[tokio::test]
    async fn sync_without_confirmation_names_the_overwritten_commits() {
        let h = SyncHarness::new().await;
        let upstream = fixture(&h.dir, "upstream", "v1").await;
        let app = seed_imported(&h, "sync-confirm", &upstream).await;
        let first = sync_with(&h.state, &app.id, &confirm(Some("admin")), file_protocols())
            .await
            .expect("first sync");
        assert!(matches!(first, GithubSyncOutcome::Synced(_)));

        crate::deploy::web_commit::web_commit(
            &h.state,
            &app,
            &git_identity::noreply(&h.state.config, "user_1", "User One"),
            "noite-side edit",
            crate::deploy::web_commit::WebChanges {
                files: &[crate::deploy::web_commit::WebFile {
                    path: "noite.txt".to_string(),
                    content: crate::deploy::web_commit::WebContent::Text("mine".to_string()),
                }],
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            Some("main"),
            None,
            None,
        )
        .await
        .expect("push");

        commit_all(&upstream, "v2", "two").await;
        let body = GithubSyncBody {
            expected_tip: None,
            confirm: false,
            role: Some("admin".to_string()),
        };
        let err = sync_with(&h.state, &app.id, &body, file_protocols())
            .await
            .expect_err("unconfirmed overwrite is refused");
        assert!(matches!(err, ApiError::Conflict(_)), "{err:?}");
        let text = format!("{err:?}");
        assert!(
            text.contains("1 Noite commit will be overwritten in the tree"),
            "{text}"
        );

        let mirror = mirror_of(&h.state, &app).await;
        assert_eq!(rev_list_count(&mirror, "refs/heads/main").await, 2);

        let landed = sync_with(&h.state, &app.id, &confirm(Some("admin")), file_protocols())
            .await
            .expect("confirmed sync");
        let GithubSyncOutcome::Synced(landed) = landed else {
            panic!("a confirmed sync lands, got {landed:?}");
        };
        assert_eq!(landed.noite_overwritten, 1);
        assert_eq!(rev_list_count(&mirror, "refs/heads/main").await, 3);
        h.finish().await;
    }

    /// A protected branch keeps the push role out of the sync, like a commit.
    #[tokio::test]
    async fn sync_to_a_protected_branch_needs_an_admin() {
        let h = SyncHarness::new().await;
        let upstream = fixture(&h.dir, "upstream", "v1").await;
        let app = seed_imported(&h, "sync-protected", &upstream).await;
        // Native branch rules are deleted: `main` is protected by default
        // (GitHub owns review policy), so a push sync is refused outright.
        let err = sync_with(&h.state, &app.id, &confirm(Some("push")), file_protocols())
            .await
            .expect_err("push cannot sync a protected branch");
        assert!(matches!(err, ApiError::Conflict(_)), "{err:?}");

        let ok = sync_with(&h.state, &app.id, &confirm(Some("admin")), file_protocols())
            .await
            .expect("an admin syncs");
        assert!(matches!(ok, GithubSyncOutcome::Synced(_)));
        h.finish().await;
    }

    /// The status names the origin's tip from an `ls-remote` of the stored
    /// source — not the local mirror's `main` — and still reports the app's
    /// own tip separately for the sync's compare-and-set.
    #[tokio::test]
    async fn status_reports_the_origin_tip_not_the_local_main() {
        let h = SyncHarness::new().await;
        let upstream = fixture(&h.dir, "upstream", "v1").await;
        let app = seed_imported(&h, "sync-status-tip", &upstream).await;

        // Before the first sync the mirror has no `main`, but the origin
        // tip is already known.
        let before = status_with(&h.state, &app.id, file_protocols())
            .await
            .expect("status");
        let origin_v1 = git(&upstream, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        assert_eq!(before.origin_tip.as_deref(), Some(origin_v1.as_str()));
        assert_eq!(before.current_tip, None);
        assert!(before.imported);

        // Sync, then move the origin without syncing: the local tip stays
        // behind while the reported origin tip follows the move.
        let first = sync_with(&h.state, &app.id, &confirm(Some("admin")), file_protocols())
            .await
            .expect("first sync");
        let GithubSyncOutcome::Synced(first) = first else {
            panic!("a fresh app always syncs, got {first:?}");
        };
        commit_all(&upstream, "v2", "two").await;
        let origin_v2 = git(&upstream, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        assert_ne!(origin_v1, origin_v2);

        let after = status_with(&h.state, &app.id, file_protocols())
            .await
            .expect("status");
        assert_eq!(after.origin_tip.as_deref(), Some(origin_v2.as_str()));
        assert_eq!(after.current_tip.as_deref(), Some(first.sha.as_str()));
        h.finish().await;
    }

    /// A Noite-side commit after the last sync counts toward the
    /// confirmation while the origin tip stays the origin's own.
    #[tokio::test]
    async fn status_counts_noite_commits_against_the_local_tip() {
        let h = SyncHarness::new().await;
        let upstream = fixture(&h.dir, "upstream", "v1").await;
        let app = seed_imported(&h, "sync-status-count", &upstream).await;
        let first = sync_with(&h.state, &app.id, &confirm(Some("admin")), file_protocols())
            .await
            .expect("first sync");
        let GithubSyncOutcome::Synced(first) = first else {
            panic!("a fresh app always syncs, got {first:?}");
        };

        let pushed = crate::deploy::web_commit::web_commit(
            &h.state,
            &app,
            &git_identity::noreply(&h.state.config, "user_1", "User One"),
            "noite-side edit",
            crate::deploy::web_commit::WebChanges {
                files: &[crate::deploy::web_commit::WebFile {
                    path: "noite.txt".to_string(),
                    content: crate::deploy::web_commit::WebContent::Text("mine".to_string()),
                }],
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            Some("main"),
            None,
            None,
        )
        .await
        .expect("push");

        let status = status_with(&h.state, &app.id, file_protocols())
            .await
            .expect("status");
        let origin = git(&upstream, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        assert_eq!(status.current_tip.as_deref(), Some(pushed.as_str()));
        assert_eq!(status.origin_tip.as_deref(), Some(origin.as_str()));
        // Only the Noite-side commit: the sync records its own commit as the
        // base, so it never counts itself toward the next confirmation.
        assert_eq!(status.noite_commits, 1);
        assert_eq!(status.last_sync_sha.as_deref(), Some(first.sha.as_str()));
        h.finish().await;
    }

    /// Right after a sync nothing counts: the sync's own commit is the new
    /// base, so a second click syncs straight through with no confirmation.
    /// A real Noite-side commit after the sync counts again.
    #[tokio::test]
    async fn status_counts_no_noite_commits_right_after_a_sync() {
        let h = SyncHarness::new().await;
        let upstream = fixture(&h.dir, "upstream", "v1").await;
        let app = seed_imported(&h, "sync-status-fresh", &upstream).await;
        let first = sync_with(&h.state, &app.id, &confirm(Some("admin")), file_protocols())
            .await
            .expect("first sync");
        let GithubSyncOutcome::Synced(first) = first else {
            panic!("a fresh app always syncs, got {first:?}");
        };

        let status = status_with(&h.state, &app.id, file_protocols())
            .await
            .expect("status");
        assert_eq!(status.noite_commits, 0);
        assert_eq!(status.last_sync_sha.as_deref(), Some(first.sha.as_str()));

        // No confirmation needed: the origin has not moved and the tree
        // already carries it, so the second sync is a no-op.
        let second = sync_with(
            &h.state,
            &app.id,
            &GithubSyncBody {
                expected_tip: None,
                confirm: false,
                role: Some("admin".to_string()),
            },
            file_protocols(),
        )
        .await
        .expect("second sync needs no confirmation");
        assert!(matches!(second, GithubSyncOutcome::UpToDate(_)));

        crate::deploy::web_commit::web_commit(
            &h.state,
            &app,
            &git_identity::noreply(&h.state.config, "user_1", "User One"),
            "noite-side edit",
            crate::deploy::web_commit::WebChanges {
                files: &[crate::deploy::web_commit::WebFile {
                    path: "noite.txt".to_string(),
                    content: crate::deploy::web_commit::WebContent::Text("mine".to_string()),
                }],
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            Some("main"),
            None,
            None,
        )
        .await
        .expect("push");

        let status = status_with(&h.state, &app.id, file_protocols())
            .await
            .expect("status");
        assert_eq!(status.noite_commits, 1);
        h.finish().await;
    }
}
