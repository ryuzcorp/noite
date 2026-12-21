//! Small git forge: the primitives the runner uses to move refs itself
//! (browser commits, imports, merges) and the read routes behind the Source
//! page (branches, history, compare).
//!
//! Everything here works on the forge mirror (`RUNNER_WORK_DIR/git-http/
//! {slug}.git`), a cache the platform Cello node fills: before a read (or a
//! server-side ref move) the mirror is fetched from the node (`+refs/*`,
//! pruning deleted refs), so it holds every pushed branch, not only `main`.
//! A fetch that fails on a hot mirror only warns and serves what is local;
//! a cold mirror with no fetch has nothing to serve and refuses.
//!
//! A server-side ref move goes through [`publish_ref`]: compare-and-swap
//! against the node's tip, then a `git push` of the locally built objects
//! plus the ref update (operator token, fast-forward policy for moves and
//! `any` for deletes — the node is the single enforcer). The deploy
//! notification travels through the platform webhook, exactly like a stock
//! push. A root commit is allowed when the target branch does not exist yet,
//! so a browser commit works on a fresh empty repository.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context};
use serde::Serialize;

use crate::config::Config;
use crate::deploy::source::MAX_PATCH;
use crate::git::git_http::list_refs;
use crate::host::exec;
use crate::models::App;
use crate::AppState;

/// The only default branch Noite ever creates.
pub const DEFAULT_BRANCH: &str = "main";
/// `git.log` page ceiling, and its default.
const MAX_LOG_LIMIT: i64 = 100;
const DEFAULT_LOG_LIMIT: i64 = 50;
/// A compare lists at most this many commits (newest first, then reversed).
const MAX_COMPARE_COMMITS: usize = 250;
/// Cap on the summary `body` (`%b`) one commit carries. Git-pushed messages
/// are not size-capped, so a single huge body would otherwise be echoed on
/// every history/diff read.
const MAX_SUMMARY_BODY: usize = 8 * 1024;
/// Field separator inside one `git log` record (`%x1f` in the format).
const US: char = '\u{1f}';

/// One commit's metadata, as the UI lists it.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitSummary {
    pub sha: String,
    pub parents: Vec<String>,
    pub author_name: String,
    pub author_email: String,
    pub authored_at: i64,
    pub committer_name: String,
    pub committed_at: i64,
    pub subject: String,
    /// The commit message after the subject paragraph (`%b`, `""` for
    /// messages with no separate body), capped at 8 KiB on a UTF-8 boundary.
    /// The API reads need it without a second round-trip; the v1 surfaces
    /// gain the same additive key.
    pub body: String,
}

/// One branch tip, with its distance from `main`.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitBranch {
    pub name: String,
    pub sha: String,
    pub committed_at: i64,
    pub author_name: String,
    pub subject: String,
    pub ahead: i64,
    pub behind: i64,
}

/// Every branch plus what the Source page needs to pick a default: the
/// deployed sha when there is one.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitRefs {
    pub default_branch: String,
    pub deployed_sha: Option<String>,
    pub branches: Vec<GitBranch>,
}

/// One page of history. `nextSkip` is null on the last page.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitLog {
    pub commits: Vec<GitCommitSummary>,
    pub next_skip: Option<i64>,
}

/// How one file changed between two trees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum GitFileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
}

/// One file in a diff. `additions`/`deletions` are null for a binary file.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitFileStat {
    pub path: String,
    pub old_path: Option<String>,
    pub additions: Option<i64>,
    pub deletions: Option<i64>,
    pub status: GitFileStatus,
}

/// One commit: metadata, body, files and the patch against its first parent
/// (or the empty tree for a root commit). The nested `commit.body` is the
/// normalized `%b` summary; the top-level `body` keeps its legacy shape
/// (`%B` minus its first line) for existing callers.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitDetail {
    pub commit: GitCommitSummary,
    pub body: String,
    pub files: Vec<GitFileStat>,
    pub patch: String,
    pub truncated: bool,
}

/// `base..head`: the commits only on `head`, the three-dot file list and
/// patch, and whether a squash merge would land cleanly.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitCompare {
    pub base: String,
    pub head: String,
    pub base_sha: String,
    pub head_sha: String,
    pub merge_base: Option<String>,
    pub ahead: i64,
    pub behind: i64,
    pub commits: Vec<GitCommitSummary>,
    pub files: Vec<GitFileStat>,
    pub patch: String,
    pub truncated: bool,
    pub mergeable: bool,
    pub conflicts: Vec<String>,
}

/// Result of the merge check: the merged tree when clean, otherwise the
/// conflicted paths (never both).
#[derive(Debug, Clone)]
pub struct MergeTree {
    pub tree: Option<String>,
    pub conflicts: Vec<String>,
}

/// `git check-ref-format` rules for a branch the server will write: 1..=200
/// chars, no leading '-', no "..", no "@{", and never "HEAD".
pub fn valid_branch_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 200 || name == "HEAD" || name.starts_with('-') {
        return false;
    }
    if name.ends_with('/') || name.ends_with('.') || name == "@" {
        return false;
    }
    if name.contains("..") || name.contains("@{") || name.contains("//") {
        return false;
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\'))
    {
        return false;
    }
    // No empty component, nothing hidden, no ".lock" tail.
    !name
        .split('/')
        .any(|c| c.is_empty() || c.starts_with('.') || c.ends_with(".lock"))
}

/// `true` for 7..=40 hex digits: what the UI passes when it already holds a
/// sha.
fn is_hex_sha(reference: &str) -> bool {
    (7..=40).contains(&reference.len()) && reference.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A ref the forge will hand to git: a branch or tag name, or a full-ish sha.
/// A `refs/`-prefixed name must be under `refs/heads/` or `refs/tags/`: the
/// retired `refs/previews/*` refs (and anything else hidden) must not be
/// readable through `source.tree`/`source.blob`.
fn valid_ref(reference: &str) -> bool {
    if let Some(rest) = reference.strip_prefix("refs/") {
        if let Some(id) = rest.strip_prefix("drafts/") {
            return valid_draft_id(id);
        }
        let readable = rest.starts_with("heads/") || rest.starts_with("tags/");
        return readable && valid_branch_name(reference);
    }
    is_hex_sha(reference) || valid_branch_name(reference)
}

/// A branch name a caller may name: a plain branch, never a full ref (which
/// could name a hidden namespace such as `refs/previews/…`).
pub fn valid_user_branch_name(name: &str) -> bool {
    valid_branch_name(name) && !name.starts_with("refs/")
}

/// The ref namespaces the runner owns: they are never resolved for a
/// caller-supplied ref, because they hold state a caller does not own or
/// should not see — the hidden workspace-preview snapshots
/// (`refs/previews/<user>/<branch>`, another collaborator's uncommitted work),
/// git's own notes and stash namespaces, and the temporary seed refs a
/// repository import writes before it publishes. One list, so every
/// caller-facing surface (`resolve_user_ref`, and the readers and comparers
/// built on it) refuses the same set; an internal caller that must resolve a
/// stored ref uses `resolve_ref` instead.
const RESERVED_REF_PREFIXES: &[&str] = &[
    crate::git::git_http::PREVIEW_REF_PREFIX,
    "refs/notes/",
    "refs/stash/",
    "refs/seed/",
];

/// Reserved namespaces whose name is itself a ref (`refs/stash` is a ref, its
/// children are not; the others are directories git never resolves on their
/// own).
const RESERVED_REF_NAMES: &[&str] = &["refs/stash"];

/// `true` when `reference` names (or starts) a namespace the runner owns.
/// Both spellings git accepts are checked: a full `refs/…` name, and the bare
/// name git rewrites to `refs/<name>` (so `previews/<user>/<branch>` reaches
/// the same hidden ref as `refs/previews/<user>/<branch>`). A bare name that is
/// only a namespace directory (`previews`, `notes`, `seed`) is an ordinary
/// branch name and stays resolvable.
pub fn is_reserved_ref(reference: &str) -> bool {
    let in_namespace = |candidate: &str| {
        RESERVED_REF_PREFIXES
            .iter()
            .any(|prefix| candidate.starts_with(prefix))
            || RESERVED_REF_NAMES.contains(&candidate)
    };
    if reference.starts_with("refs/") {
        return in_namespace(reference);
    }
    in_namespace(&format!("refs/{reference}"))
}

/// Outcome of trying to sync the forge mirror from the platform node. The
/// `Cold`/`Hot` decision and the degraded fallback live here, so the forge
/// reads cannot drift.
///
/// stateDiagram-v2
///   [*] --> Cold: no local HEAD
///   [*] --> Hot: local HEAD present
///   Cold --> Synced: node fetch applied
///   Cold --> Refused: node fetch failed (nothing to serve)
///   Hot --> Synced: node fetch applied
///   Hot --> Degraded: node fetch failed; serve local mirror
#[derive(Debug)]
pub enum MirrorPhase {
    Synced {
        bare: std::path::PathBuf,
    },
    /// Hot mirror whose refresh failed: reads keep serving what is local.
    Degraded {
        bare: std::path::PathBuf,
    },
    /// Cold mirror whose sync failed: there is nothing to serve.
    Refused(anyhow::Error),
}

/// One attempt at syncing the forge mirror from the platform node (healing a
/// missing node repo first). The only place that decides whether a failed
/// sync may be served from local state.
pub async fn hydrate(state: &AppState, slug: &str) -> MirrorPhase {
    let app = match crate::db::get_app_by_slug(&state.pool, slug).await {
        Ok(Some(app)) => app,
        Ok(None) => {
            return MirrorPhase::Refused(anyhow::anyhow!("unknown app for slug {slug}"));
        }
        Err(e) => return MirrorPhase::Refused(anyhow::anyhow!("{e:#}")),
    };
    hydrate_app(state, &app).await
}

/// [`hydrate`] when the caller already holds the app row: sync the forge
/// mirror from the node, degrading to local state on a hot mirror.
async fn hydrate_app(state: &AppState, app: &App) -> MirrorPhase {
    let bare = crate::git::git_http::http_bare(&state.config, &app.slug);
    let cold = !bare.join("HEAD").exists();
    if cold {
        if let Some(parent) = bare.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // `git fetch` needs a repo to fetch into; a cold mirror starts as an
        // empty bare repo (replaces the old `init_repos` for this path).
        let inited = crate::host::exec::run_cmd(
            "git",
            &[
                "init",
                "--quiet",
                "--bare",
                "--initial-branch=main",
                bare.to_str().unwrap_or_default(),
            ],
            None,
            &[],
            std::time::Duration::from_secs(30),
        )
        .await
        .is_ok();
        if !inited && !bare.join("HEAD").exists() {
            return MirrorPhase::Refused(anyhow::anyhow!(
                "could not init forge mirror for {}",
                app.slug
            ));
        }
    }
    match crate::source::mirror::ensure_synced(&state.config, &state.pool, &app.id, &bare).await {
        Ok(()) => MirrorPhase::Synced { bare },
        Err(e) if !cold => {
            tracing::warn!(slug = %app.slug, error = %format!("{e:#}"), "forge mirror refresh");
            MirrorPhase::Degraded { bare }
        }
        Err(e) => MirrorPhase::Refused(e),
    }
}

/// A CAS conflict on a server-side ref move. The `Display` text is the
/// callers' 409 vocabulary, kept byte-identical for the rollout window, so
/// typed callers downcast while prose readers keep working. `expected` is
/// the tip the caller compared against (`None` on a create-only move whose
/// ref already exists); `actual` is the node's tip after the loss (`None`
/// only when the ref does not exist).
#[derive(Debug)]
pub struct RefConflict {
    pub name: String,
    pub actual: Option<String>,
    pub expected: Option<String>,
}

impl std::fmt::Display for RefConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "tip moved under this update: {} is {}",
            self.name,
            self.actual.as_deref().unwrap_or("<absent>")
        )
    }
}

impl std::error::Error for RefConflict {}

/// A caller-supplied ref the runner refuses outright: malformed, or in a
/// namespace the runner owns. The message is the historical refusal text,
/// kept byte-identical; the type — never the text — routes it to a plain
/// 400. (A ref that fails to resolve stays "not found", so the commits API
/// can answer `unknown base` with the current tip.)
#[derive(Debug, Clone)]
pub struct InvalidRef {
    message: String,
}

impl InvalidRef {
    pub fn new(message: String) -> Self {
        Self { message }
    }
}

impl std::fmt::Display for InvalidRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for InvalidRef {}

/// An infrastructure failure behind a request (IO, git spawn, object store,
/// database): never the caller's fault. The API answers a generic 500 and
/// logs the full chain; the type — never the text — routes it there.
#[derive(Debug)]
pub struct InfraError(pub anyhow::Error);

impl InfraError {
    /// The full error chain for the operator log.
    pub fn report(&self) -> String {
        format!("{:#}", self.0)
    }
}

impl std::fmt::Display for InfraError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for InfraError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

/// Mark an infrastructure failure at its source: the commits error path
/// downcasts this instead of parsing text, so IO can never surface as a
/// caller-facing 400.
pub(crate) fn infra(e: impl Into<anyhow::Error>) -> anyhow::Error {
    anyhow::Error::new(InfraError(e.into()))
}

/// Fetch the forge mirror from the platform node, then return it. Reads and
/// server-side ref moves both start here, so neither ever sees a branch the
/// node dropped (deleted refs prune locally, like the old manifest-exact
/// sync); a hot mirror whose refresh fails still serves from what is local,
/// warn-only.
pub async fn read_mirror(state: &AppState, slug: &str) -> anyhow::Result<PathBuf> {
    match hydrate(state, slug).await {
        MirrorPhase::Synced { bare } | MirrorPhase::Degraded { bare, .. } => Ok(bare),
        MirrorPhase::Refused(e) => Err(anyhow!("{e:#}")),
    }
}

/// [`read_mirror`] when the caller already holds the app row: one fewer
/// slug-to-app lookup on the read/write paths that resolved it already.
pub async fn read_mirror_for_app(state: &AppState, app: &App) -> anyhow::Result<PathBuf> {
    match hydrate_app(state, app).await {
        MirrorPhase::Synced { bare } | MirrorPhase::Degraded { bare, .. } => Ok(bare),
        MirrorPhase::Refused(e) => Err(anyhow!("{e:#}")),
    }
}

/// [`read_mirror`] for callers that only hold a `Config` (deploy-side config
/// discovery): hot config readers serve local, like every other hot reader.
/// A cold mirror has nothing local and no operator token to fetch with, so
/// it refuses instead of syncing.
pub async fn read_mirror_cfg(cfg: &Config, slug: &str) -> anyhow::Result<PathBuf> {
    let bare = crate::git::git_http::http_bare(cfg, slug);
    if bare.join("HEAD").exists() {
        // Hot: config discovery deliberately serves local (fetching here
        // could prune a just-created branch the node has not seen yet).
        return Ok(bare);
    }
    anyhow::bail!("forge mirror for {slug} is not synced yet")
}

/// Rev to browse on the read mirror: an explicit `ref` (branch, tag or sha),
/// else the last deployed sha, else the mirror's HEAD. `None` means the
/// repository has no commit to show, which includes asking for the default
/// branch before its first commit; any other unknown explicit ref is an error.
pub async fn read_rev(
    bare: &Path,
    app: &App,
    reference: Option<&str>,
) -> anyhow::Result<Option<String>> {
    if let Some(reference) = reference {
        return match resolve_user_ref(bare, reference).await {
            Ok(sha) => Ok(Some(sha)),
            Err(_) if unborn_default(bare, reference).await? => Ok(None),
            Err(e) => Err(e),
        };
    }
    if let Some(sha) = app.last_deploy_sha.as_deref() {
        return Ok(Some(sha.to_string()));
    }
    match git_out(bare, &["rev-parse", "--verify", "--quiet", "HEAD"]).await {
        Ok(out) => Ok(Some(out.trim().to_string())),
        // Unborn HEAD: a fresh repository with nothing to browse.
        Err(_) => Ok(None),
    }
}

/// `reference` names the default branch and that branch has no commit yet:
/// a fresh repository, which readers show as empty rather than an unknown
/// ref. Only consulted after a failed resolve, so reads that succeed never
/// list the refs.
async fn unborn_default(bare: &Path, reference: &str) -> anyhow::Result<bool> {
    if reference != DEFAULT_BRANCH {
        return Ok(false);
    }
    let main = format!("refs/heads/{DEFAULT_BRANCH}");
    Ok(!list_refs(bare).await?.contains_key(&main))
}

/// CAS-update `refs/heads/<branch>` on the platform node: the commit is built
/// in the forge mirror as today, then pushed with the operator token (the
/// node decides fast-forward/delete). `new = None` deletes the branch;
/// `expected_old = None` asserts the branch does not exist yet. A CAS
/// mismatch is an error whose message contains "tip moved", which callers
/// map to Conflict.
pub async fn publish_ref(
    state: &AppState,
    app: &App,
    branch: &str,
    expected_old: Option<&str>,
    new: Option<&str>,
) -> anyhow::Result<()> {
    if !valid_branch_name(branch) {
        bail!("invalid branch name {branch:?}");
    }
    publish_refname(
        state,
        app,
        &format!("refs/heads/{branch}"),
        expected_old,
        new,
    )
    .await
}

/// Refuse a publish whose app row is gone or now carries another slug: the
/// row is the authority for "this slug is mine", and the check runs under the
/// slug's push guard (see [`publish_refname`]).
async fn ensure_app_row(state: &AppState, app: &App) -> anyhow::Result<()> {
    match crate::db::get_app(&state.pool, &app.id)
        .await
        .map_err(infra)?
    {
        Some(row) if row.slug == app.slug => Ok(()),
        _ => bail!(
            "app {} no longer owns the slug {}; refusing to publish",
            app.id,
            app.slug
        ),
    }
}

/// [`publish_ref`] for a full ref name: `refs/heads/<branch>`, or a draft
/// ref. Anything else is refused.
pub async fn publish_refname(
    state: &AppState,
    app: &App,
    refname: &str,
    expected_old: Option<&str>,
    new: Option<&str>,
) -> anyhow::Result<()> {
    if !publishable_ref(refname) {
        return Err(InvalidRef::new(format!("invalid ref name {refname:?}")).into());
    }
    if new.is_none() && expected_old.is_none() {
        bail!("nothing to publish for {refname}");
    }
    // Serialize with pushes and other server-side ref moves. The mirror sync
    // and the push below run inside this guard, so no interleaving writer can
    // land between the CAS read and the push.
    let _push_guard = state.wal.lock(&app.slug).await;
    // Inside the guard, and only here: the caller's `App` may be a snapshot
    // from before a delete or a rename freed this slug, and a ref move made
    // for it would create the *next* app's history (the tip sweep would
    // deploy it). Checked under the lock so create/rename cannot interleave.
    ensure_app_row(state, app).await?;
    // A migration fence makes every ref read-only: pushes are gated at
    // `receive_pack`, and this is the chokepoint for every server-side ref
    // move (web commits, branch create/delete, import, GitHub sync).
    if crate::db::fence::active(&state.pool, &app.id)
        .await
        .map_err(infra)?
        .is_some()
    {
        anyhow::bail!("project is quiesced for migration; refs are read-only");
    }
    // Sync the mirror inside the guard before the CAS: a cold mirror has no
    // objects to push, and its refs seed nothing (the node is the authority).
    let bare = match hydrate_app(state, app).await {
        MirrorPhase::Synced { bare } | MirrorPhase::Degraded { bare, .. } => bare,
        MirrorPhase::Refused(e) => return Err(infra(anyhow!("{e:#}"))),
    };
    let token = crate::source::platform::platform_operator_token(&state.pool, &state.config)
        .await
        .map_err(infra)?;
    // Exact compare-and-swap against the node's tip (the single authority):
    // a move the caller did not see is refused before any object lands, with
    // the same `RefConflict` vocabulary the old WAL path answered. A missing repo
    // heals once (a retried create converges); anything past that is the
    // transport error the caller degrades or refuses with.
    let current =
        match crate::source::mirror::node_tip(&state.config, &token, &app.id, refname).await {
            Ok(tip) => tip,
            Err(_) => {
                crate::source::platform::ensure_repo(&state.pool, &state.config, &app.id)
                    .await
                    .map_err(infra)?;
                crate::source::mirror::node_tip(&state.config, &token, &app.id, refname)
                    .await
                    .map_err(infra)?
            }
        };
    let dominated = match (expected_old, &current) {
        (Some(expected), Some(tip)) if expected == tip => true,
        (None, None) => true,
        _ => false,
    };
    if !dominated {
        return Err(anyhow::Error::new(RefConflict {
            name: refname.to_string(),
            actual: current,
            expected: expected_old.map(str::to_string),
        }));
    }
    // Moves stay fast-forward-only; deletes need the admin-equivalent policy
    // (the old path allowed a CAS'd delete outright). The node enforces both.
    let policy = if new.is_some() {
        crate::source::proxy::PushPolicy::FastForward
    } else {
        crate::source::proxy::PushPolicy::Any
    };
    if let Err(e) = crate::source::mirror::push_objects(
        &state.config,
        &token,
        &app.id,
        &bare,
        refname,
        new,
        policy,
    )
    .await
    {
        // A push that lands on a moved ref lost its race (another writer won
        // between the CAS read and the push); anything else is the transport.
        // A re-read that fails is the transport too — never a conflict.
        match crate::source::mirror::node_tip(&state.config, &token, &app.id, refname).await {
            Ok(now) => {
                let moved = match (&expected_old, &now) {
                    (Some(expected), Some(tip)) => expected != tip,
                    (None, some) => some.is_some(),
                    (Some(_), None) => true,
                };
                if moved {
                    return Err(anyhow::Error::new(RefConflict {
                        name: refname.to_string(),
                        actual: now,
                        expected: expected_old.map(str::to_string),
                    }));
                }
            }
            Err(_) => return Err(infra(anyhow!("{e:#}"))),
        }
        return Err(infra(anyhow!("{e:#}")));
    }
    // The local ref tracks the node, so reads serve the move until the next
    // fetch (which converges to the same tip).
    if let Some(sha) = new {
        let _ = git_out(&bare, &["update-ref", refname, sha]).await;
    } else {
        let _ = git_out(&bare, &["update-ref", "-d", refname]).await;
    }
    if new.is_none() {
        crate::transfer::env_teardown::on_refs_deleted(state, app, &[refname.to_string()]).await;
    }
    // No direct tip notification: the deploy trigger travels through the
    // platform webhook, exactly like a stock push — a server-side move
    // deploys exactly once. Draft moves never deploy (no target tracks
    // them), the same as before.
    Ok(())
}

/// A draft id the commits API will write: 1..=64 chars over
/// `[A-Za-z0-9._-]`, never starting with `.` or `-` (git's own rules plus
/// CLI-flag safety), never ending with `.`, no `..`, no `.lock` tail — the
/// branch-name shape minus `/`, so one id can never name two refs.
pub fn valid_draft_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 64 || id.starts_with(['.', '-']) {
        return false;
    }
    if id.ends_with('/') || id.ends_with('.') || id == "@" {
        return false;
    }
    if id.contains("..") || id.contains("@{") || id.contains("//") {
        return false;
    }
    if id.chars().any(|c| {
        c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\' | '/')
    }) {
        return false;
    }
    !id.split('.').any(|c| c.is_empty()) && !id.ends_with(".lock")
}

/// The full ref a draft id lives at.
pub fn draft_refname(id: &str) -> String {
    format!("{}{id}", crate::git::git_http::DRAFT_REF_PREFIX)
}

/// Whether `reference` names a draft ref with a valid id.
pub fn is_draft_ref(reference: &str) -> bool {
    reference
        .strip_prefix(crate::git::git_http::DRAFT_REF_PREFIX)
        .is_some_and(valid_draft_id)
}

/// Resolve an API ref: a draft ref resolves internally (validated first,
/// so an invalid id is a 400, never a resolve probe), anything else goes
/// through the caller-side resolver (reserved namespaces refused, shas only
/// when visible from a branch or tag). Only the commits/reads API and preview
/// paths use this; the v1 surfaces keep `resolve_user_ref` and never see
/// drafts.
pub async fn resolve_api_ref(bare: &Path, reference: &str) -> anyhow::Result<String> {
    if let Some(id) = reference.strip_prefix(crate::git::git_http::DRAFT_REF_PREFIX) {
        if !valid_draft_id(id) {
            return Err(InvalidRef::new(format!("invalid draft ref {reference:?}")).into());
        }
        return resolve_ref(bare, reference).await;
    }
    resolve_user_ref(bare, reference).await
}

/// A ref a server-side move may write: a branch, or a draft ref. Drafts
/// publish exactly like a push (then deploy through the webhook when a deploy
/// target tracks the ref) but no deploy target tracks a draft, so a draft
/// move never deploys production — see `drain_tip`.
pub fn publishable_ref(refname: &str) -> bool {
    match refname.strip_prefix("refs/heads/") {
        Some(branch) => valid_branch_name(branch),
        None => is_draft_ref(refname),
    }
}

/// Remove every ref under the retired `refs/previews/` namespace from the
/// platform node and the forge mirror, so old hidden snapshots are gone from
/// the durable state too (a re-sync cannot bring them back). Idempotent;
/// returns how many refs it removed. A ref another runner already deleted
/// converges instead of erroring.
pub async fn delete_retired_refs(state: &AppState, slug: &str) -> anyhow::Result<usize> {
    let retired = crate::git::git_http::PREVIEW_REF_PREFIX;
    let app = match crate::db::get_app_by_slug(&state.pool, slug).await? {
        Some(app) => app,
        None => return Ok(0),
    };
    let _push_guard = state.wal.lock(slug).await;
    let bare = match hydrate_app(state, &app).await {
        MirrorPhase::Synced { bare } | MirrorPhase::Degraded { bare, .. } => bare,
        MirrorPhase::Refused(e) => return Err(anyhow!("{e:#}")),
    };
    let token = crate::source::platform::platform_operator_token(&state.pool, &state.config)
        .await
        .map_err(|e| anyhow!("{e:#}"))?;
    let tips = crate::source::mirror::node_refs(&state.config, &token, &app.id, retired).await?;
    let mut count = 0;
    for (refname, sha) in tips {
        // CAS'd deletes with the admin-equivalent policy: the retired
        // namespace is runner-owned, and the old sweep deleted it outright.
        match crate::source::mirror::push_objects(
            &state.config,
            &token,
            &app.id,
            &bare,
            &refname,
            None,
            crate::source::proxy::PushPolicy::Any,
        )
        .await
        {
            Ok(()) => count += 1,
            Err(_) => {
                // A concurrent sweep (or a push racing the boot) already
                // moved it: converge when the ref is gone, error when it
                // changed under us.
                let now = crate::source::mirror::node_tip(&state.config, &token, &app.id, &refname)
                    .await?;
                if now.as_deref() == Some(sha.as_str()) {
                    return Err(anyhow!(
                        "the retired preview refs of {slug} changed during the sweep"
                    ));
                }
            }
        }
        let _ = git_out(&bare, &["update-ref", "-d", &refname]).await;
    }
    Ok(count)
}

/// `git merge-tree --write-tree` of `ours` and `theirs` in the forge mirror
/// (which the caller synced from the node). A clean merge yields the tree; a
/// conflict yields the conflicted paths and no tree.
pub async fn merge_tree(bare: &Path, ours: &str, theirs: &str) -> anyhow::Result<MergeTree> {
    for reference in [ours, theirs] {
        if !valid_ref(reference) {
            bail!("invalid ref {reference:?}");
        }
    }
    let (clean, out) = git_status(
        bare,
        &["merge-tree", "--write-tree", "--name-only", ours, theirs],
    )
    .await?;
    let mut lines = out.split('\n');
    let tree = lines
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string);
    if clean {
        return Ok(MergeTree {
            tree,
            conflicts: Vec::new(),
        });
    }
    let conflicts: Vec<String> = lines
        .take_while(|line| !line.trim().is_empty())
        .map(|line| line.trim_end().to_string())
        .collect();
    if conflicts.is_empty() {
        bail!("merge-tree failed: {}", out.trim());
    }
    Ok(MergeTree {
        tree: None,
        conflicts,
    })
}

/// Every branch, `main` first then newest tip first.
pub async fn refs(bare: &Path, deployed_sha: Option<&str>) -> anyhow::Result<GitRefs> {
    let mut branches = branch_rows(bare).await?;
    let has_main = branches.iter().any(|b| b.name == DEFAULT_BRANCH);
    if has_main {
        for branch in &mut branches {
            if branch.name != DEFAULT_BRANCH {
                let (behind, ahead) = ahead_behind(bare, DEFAULT_BRANCH, &branch.name).await?;
                branch.ahead = ahead;
                branch.behind = behind;
            }
        }
    }
    branches.sort_by(|a, b| {
        let main_first = (a.name != DEFAULT_BRANCH).cmp(&(b.name != DEFAULT_BRANCH));
        main_first
            .then(b.committed_at.cmp(&a.committed_at))
            .then(a.name.cmp(&b.name))
    });
    Ok(GitRefs {
        default_branch: DEFAULT_BRANCH.to_string(),
        deployed_sha: deployed_sha.map(str::to_string),
        branches,
    })
}

async fn branch_rows(bare: &Path) -> anyhow::Result<Vec<GitBranch>> {
    // `for-each-ref` has no `%x1f` escape, so the separator is a literal
    // unit separator in the format string.
    let format = format!(
        "%(refname:short){US}%(objectname){US}%(committerdate:unix){US}%(authorname){US}%(subject)"
    );
    let out = git_out(
        bare,
        &["for-each-ref", &format!("--format={format}"), "refs/heads/"],
    )
    .await?;
    let mut branches = Vec::new();
    for line in out.lines() {
        let fields: Vec<&str> = line.split(US).collect();
        if fields.len() < 5 {
            continue;
        }
        branches.push(GitBranch {
            name: fields[0].to_string(),
            sha: fields[1].to_string(),
            committed_at: fields[2].parse().unwrap_or(0),
            author_name: fields[3].to_string(),
            subject: fields[4].to_string(),
            ahead: 0,
            behind: 0,
        });
    }
    Ok(branches)
}

/// `(behind, ahead)` of `head` against `base`.
async fn ahead_behind(bare: &Path, base: &str, head: &str) -> anyhow::Result<(i64, i64)> {
    let out = git_out(
        bare,
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{base}...{head}"),
        ],
    )
    .await?;
    let mut counts = out.split_whitespace();
    let behind = counts.next().unwrap_or("0").parse().unwrap_or(0);
    let ahead = counts.next().unwrap_or("0").parse().unwrap_or(0);
    Ok((behind, ahead))
}

/// Resolve an **internal** ref: a stored row's ref or a name this module
/// built. Caller-supplied refs go through [`resolve_user_ref`], which refuses
/// the reserved namespaces first; this raw form exists so the preview deploy
/// can resolve the `refs/previews/…` row it owns.
pub async fn resolve_ref(bare: &Path, reference: &str) -> anyhow::Result<String> {
    if !valid_ref(reference) {
        return Err(InvalidRef::new(format!("invalid ref {reference:?}")).into());
    }
    let spec = format!("{reference}^{{commit}}");
    let out = git_out(bare, &["rev-parse", "--verify", "--end-of-options", &spec])
        .await
        .with_context(|| format!("ref {reference:?} not found"))?;
    Ok(out.trim().to_string())
}

/// Resolve a ref a caller supplied: a branch, tag or sha resolves, while a
/// ref in a namespace the runner owns (a hidden `refs/previews/…` workspace
/// snapshot, notes, stash, a seed ref) is refused. The refusal is the same
/// whether or not that hidden ref exists, so a caller cannot use resolution
/// (or its error) to confirm one.
///
/// Resolution is explicit rather than git's DWIM order: only
/// `refs/heads/<name>` and `refs/tags/<name>` are tried (or the full
/// `refs/heads/…`/`refs/tags/…` the caller gave). DWIM also reads
/// `$GIT_DIR/<name>`, and `FETCH_HEAD` — written by every bundle fetch the WAL
/// rehydrate runs — can carry a hidden preview tip. A sha is accepted only
/// when it is reachable from a branch or tag, so a preview-only commit whose
/// sha leaked through a deploy or environment row is not a readable object.
pub async fn resolve_user_ref(bare: &Path, reference: &str) -> anyhow::Result<String> {
    if is_reserved_ref(reference) {
        return Err(InvalidRef::new(format!("invalid ref {reference:?}")).into());
    }
    if is_hex_sha(reference) {
        let sha = resolve_ref(bare, reference).await?;
        if !visible_from_refs(bare, &sha).await? {
            bail!("ref {reference:?} not found");
        }
        return Ok(sha);
    }
    if !valid_branch_name(reference) {
        return Err(InvalidRef::new(format!("invalid ref {reference:?}")).into());
    }
    let candidates = if reference.starts_with("refs/heads/") || reference.starts_with("refs/tags/")
    {
        vec![reference.to_string()]
    } else {
        vec![
            format!("refs/heads/{reference}"),
            format!("refs/tags/{reference}"),
        ]
    };
    for name in candidates {
        let spec = format!("{name}^{{commit}}");
        if let Ok(out) = git_out(bare, &["rev-parse", "--verify", "--end-of-options", &spec]).await
        {
            return Ok(out.trim().to_string());
        }
    }
    bail!("ref {reference:?} not found")
}

/// Whether `sha` is reachable from a branch or tag. The forge's own hidden
/// namespaces (`refs/previews/…`) and git's internal ones are excluded, so a
/// commit only they carry is not caller-visible even by sha.
async fn visible_from_refs(bare: &Path, sha: &str) -> anyhow::Result<bool> {
    let out = git_out(
        bare,
        &[
            "for-each-ref",
            "--contains",
            sha,
            "--format=%(refname)",
            "refs/heads/",
            "refs/tags/",
        ],
    )
    .await?;
    Ok(!out.trim().is_empty())
}

/// One page of history. `reference = None` means `main`; an empty repository
/// (including an explicit `main` before its first commit) is an empty page,
/// never an error.
pub async fn log(
    bare: &Path,
    reference: Option<&str>,
    path: Option<&str>,
    skip: i64,
    limit: Option<i64>,
) -> anyhow::Result<GitLog> {
    let empty = GitLog {
        commits: Vec::new(),
        next_skip: None,
    };
    let start = match reference {
        Some(reference) => match resolve_user_ref(bare, reference).await {
            Ok(sha) => sha,
            Err(_) if unborn_default(bare, reference).await? => return Ok(empty),
            Err(e) => return Err(e),
        },
        None => {
            let main = format!("refs/heads/{DEFAULT_BRANCH}");
            match list_refs(bare).await?.get(&main) {
                Some(sha) => sha.clone(),
                None => return Ok(empty),
            }
        }
    };
    log_at(bare, &start, path, skip, limit).await
}

/// One page of history from an already-resolved commit sha. The API reads use
/// this after draft-aware resolution (`resolve_api_ref`); `log` keeps the
/// caller-side resolver for the v1 surfaces.
pub async fn log_at(
    bare: &Path,
    start: &str,
    path: Option<&str>,
    skip: i64,
    limit: Option<i64>,
) -> anyhow::Result<GitLog> {
    let skip = skip.max(0);
    let limit = limit.unwrap_or(DEFAULT_LOG_LIMIT).clamp(1, MAX_LOG_LIMIT);
    let start = start.to_string();
    // One extra commit tells us whether another page exists.
    let probe = limit + 1;
    let mut args: Vec<String> = vec![
        "log".into(),
        "-z".into(),
        format!("--format={}", log_format()),
        format!("--skip={skip}"),
        format!("--max-count={probe}"),
        start,
    ];
    if let Some(path) = path {
        // The revision comes before `--`: anything after it is a pathspec.
        args.push("--".into());
        args.push(path.to_string());
    }
    let out = git_out(bare, &borrowed(&args)).await?;
    let mut commits: Vec<GitCommitSummary> = Vec::new();
    for record in out.split('\0').filter(|record| !record.is_empty()) {
        if let Some(commit) = parse_commit(record) {
            commits.push(commit);
        }
    }
    let next_skip = (commits.len() as i64 > limit).then(|| skip + limit);
    commits.truncate(limit as usize);
    Ok(GitLog { commits, next_skip })
}

/// One commit with its files and patch, against its first parent (or the
/// empty tree for a root commit).
pub async fn commit_detail(bare: &Path, reference: &str) -> anyhow::Result<GitCommitDetail> {
    let sha = resolve_user_ref(bare, reference).await?;
    commit_detail_at(bare, &sha).await
}

/// One commit with its files and patch from an already-resolved sha. The API
/// reads use this after draft-aware resolution (`resolve_api_ref`).
pub async fn commit_detail_at(bare: &Path, sha: &str) -> anyhow::Result<GitCommitDetail> {
    let summary = git_out(
        bare,
        &["show", "-s", &format!("--format={}", log_format()), sha],
    )
    .await?;
    let commit = parse_commit(summary.trim_end_matches('\n'))
        .with_context(|| format!("unreadable commit {sha}"))?;
    // Legacy top-level body: `%B` minus its first line. The nested
    // `commit.body` keeps the normalized `%b` `parse_commit` read, so the
    // detail agrees with history and diff (no overwrite with the first-line
    // split, which would duplicate a multipart subject).
    let body = git_out(bare, &["show", "-s", "--format=%B", sha]).await?;
    let body = commit_body(&body);
    let target = match commit.parents.first() {
        Some(parent) => DiffTarget::Pair(parent.clone(), sha.to_string()),
        None => DiffTarget::Root(sha.to_string()),
    };
    let files = diff_files(bare, &target).await?;
    let (patch, truncated) = cap_patch(diff_patch(bare, &target).await?);
    Ok(GitCommitDetail {
        commit,
        body,
        files,
        patch,
        truncated,
    })
}

/// `base..head` on the node-synced mirror: commits only on `head` (oldest
/// first), the three-dot diff, and the merge check.
pub async fn compare(bare: &Path, base: &str, head: &str) -> anyhow::Result<GitCompare> {
    let base_sha = resolve_user_ref(bare, base).await?;
    let head_sha = resolve_user_ref(bare, head).await?;
    compare_shas(bare, base, &base_sha, head, &head_sha, false).await
}

/// `base..head` from already-resolved shas, echoing the caller's labels. The
/// diff API uses this after draft-aware resolution (`resolve_api_ref`); the
/// merge check still runs `merge-tree` on the resolved pair. With `two_dot`,
/// the commits list is the literal `base..head` log and the files/patch are
/// `git diff base head` (reversed ranges show the removal); otherwise both
/// are three-dot (merge-base against head: what would merge).
#[allow(clippy::too_many_arguments)] // label/sha pairs are the caller's vocabulary; a context struct would only obfuscate the two call sites
pub async fn compare_shas(
    bare: &Path,
    base: &str,
    base_sha: &str,
    head: &str,
    head_sha: &str,
    two_dot: bool,
) -> anyhow::Result<GitCompare> {
    let merge_base = merge_base(bare, base_sha, head_sha).await?;
    let (behind, ahead) = ahead_behind(bare, base_sha, head_sha).await?;
    let commits = if two_dot {
        log_range(bare, &format!("{base_sha}..{head_sha}")).await?
    } else {
        let range = match &merge_base {
            // `base..head` and `mergeBase..head` select the same commits;
            // naming the merge base keeps the intent explicit.
            Some(merge_base) => format!("{merge_base}..{head_sha}"),
            None => format!("{base_sha}..{head_sha}"),
        };
        log_range(bare, &range).await?
    };
    let target = if two_dot {
        DiffTarget::Dots2(base_sha.to_string(), head_sha.to_string())
    } else {
        DiffTarget::Range(format!("{base_sha}...{head_sha}"))
    };
    let files = diff_files(bare, &target).await?;
    let (patch, truncated) = cap_patch(diff_patch(bare, &target).await?);
    let merged = merge_tree(bare, base_sha, head_sha).await?;
    Ok(GitCompare {
        base: base.to_string(),
        head: head.to_string(),
        base_sha: base_sha.to_string(),
        head_sha: head_sha.to_string(),
        merge_base,
        ahead,
        behind,
        commits,
        files,
        patch,
        truncated,
        // A clean merge is one merge-tree produced a tree for; the conflicted
        // paths (when there are any) are what a blocked merge reports.
        mergeable: merged.tree.is_some() && merged.conflicts.is_empty(),
        conflicts: merged.conflicts,
    })
}

/// Newest `MAX_COMPARE_COMMITS` commits of a range, oldest first.
async fn log_range(bare: &Path, range: &str) -> anyhow::Result<Vec<GitCommitSummary>> {
    let out = git_out(
        bare,
        &[
            "log",
            "-z",
            &format!("--format={}", log_format()),
            &format!("--max-count={MAX_COMPARE_COMMITS}"),
            range,
        ],
    )
    .await?;
    let mut commits: Vec<GitCommitSummary> = out
        .split('\0')
        .filter(|record| !record.is_empty())
        .filter_map(parse_commit)
        .collect();
    commits.reverse();
    Ok(commits)
}

async fn merge_base(bare: &Path, base: &str, head: &str) -> anyhow::Result<Option<String>> {
    match git_out(bare, &["merge-base", base, head]).await {
        Ok(out) => {
            let sha = out.trim();
            Ok((!sha.is_empty()).then(|| sha.to_string()))
        }
        // Exit 1 = no common ancestor, which the caller renders as null.
        Err(_) => Ok(None),
    }
}

fn log_format() -> String {
    format!("%H{US}%P{US}%an{US}%ae{US}%at{US}%cn{US}%ct{US}%s{US}%b")
}

fn parse_commit(record: &str) -> Option<GitCommitSummary> {
    let fields: Vec<&str> = record.splitn(9, US).collect();
    if fields.len() < 9 {
        return None;
    }
    Some(GitCommitSummary {
        sha: fields[0].to_string(),
        parents: fields[1].split_whitespace().map(str::to_string).collect(),
        author_name: fields[2].to_string(),
        author_email: fields[3].to_string(),
        authored_at: fields[4].parse().unwrap_or(0),
        committer_name: fields[5].to_string(),
        committed_at: fields[6].parse().unwrap_or(0),
        subject: fields[7].to_string(),
        body: summary_body(fields[8]),
    })
}

/// The summary body (`%b`), trimmed and capped at [`MAX_SUMMARY_BODY`] bytes
/// without splitting a UTF-8 codepoint. Git already drops the subject
/// paragraph from `%b`, so a multipart subject never appears here.
fn summary_body(raw: &str) -> String {
    let body = raw.trim_start_matches('\n').trim_end();
    if body.len() <= MAX_SUMMARY_BODY {
        return body.to_string();
    }
    let mut end = MAX_SUMMARY_BODY;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    body[..end].to_string()
}

/// `%B` minus the subject line: what the commit page shows under the title.
fn commit_body(message: &str) -> String {
    match message.split_once('\n') {
        Some((_, body)) => body.trim_start_matches('\n').trim_end().to_string(),
        None => String::new(),
    }
}

/// What two trees to diff: a parent/commit pair, one range (three-dot for
/// compare), a literal two-point diff (`git diff base head`, reversed ranges
/// included), or a root commit against the empty tree.
enum DiffTarget {
    Pair(String, String),
    Range(String),
    Dots2(String, String),
    Root(String),
}

impl DiffTarget {
    /// `git diff-tree`/`git diff` invocation for a mode flag. diff-tree keeps
    /// the root case and the explicit first-parent pair working in a bare
    /// mirror; `diff` is used for ranges and two-point diffs.
    fn command(&self, mode: &[&str]) -> Vec<String> {
        let mut args = match self {
            Self::Pair(a, b) => vec![
                "diff-tree".into(),
                "-r".into(),
                "-M".into(),
                a.clone(),
                b.clone(),
            ],
            Self::Root(commit) => vec![
                "diff-tree".into(),
                "-r".into(),
                "-M".into(),
                "--root".into(),
                commit.clone(),
            ],
            Self::Range(range) => vec!["diff".into(), "-M".into(), range.clone()],
            Self::Dots2(a, b) => vec!["diff".into(), "-M".into(), a.clone(), b.clone()],
        };
        // Options go before the revisions/pathspecs they modify.
        let insert_at = if matches!(self, Self::Range(_) | Self::Dots2(..)) {
            1
        } else {
            3
        };
        for flag in mode.iter().rev() {
            args.insert(insert_at, (*flag).to_string());
        }
        args
    }
}

async fn diff_files(bare: &Path, target: &DiffTarget) -> anyhow::Result<Vec<GitFileStat>> {
    let numstat = git_out(bare, &borrowed(&target.command(&["--numstat", "-z"]))).await?;
    let name_status = git_out(bare, &borrowed(&target.command(&["--name-status", "-z"]))).await?;
    let counts = parse_numstat(&numstat);
    Ok(parse_name_status(&name_status)
        .into_iter()
        .map(|(status, path, old_path)| {
            let (additions, deletions) = counts.get(&path).copied().unwrap_or((None, None));
            GitFileStat {
                path,
                old_path,
                additions,
                deletions,
                status,
            }
        })
        .collect())
}

async fn diff_patch(bare: &Path, target: &DiffTarget) -> anyhow::Result<String> {
    git_out(bare, &borrowed(&target.command(&["-p"]))).await
}

/// `adds<TAB>dels<TAB>path` per entry; a rename carries an empty path then two
/// NUL-separated names, so a path with tabs still parses.
fn parse_numstat(out: &str) -> HashMap<String, (Option<i64>, Option<i64>)> {
    let tokens: Vec<&str> = out.split('\0').collect();
    let mut counts = HashMap::new();
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i];
        i += 1;
        if token.is_empty() {
            continue;
        }
        let parts: Vec<&str> = token.splitn(3, '\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let adds = parts[0].parse().ok();
        let dels = parts[1].parse().ok();
        let path = if parts[2].is_empty() {
            // Rename: old name then new name.
            let new_path = tokens.get(i + 1).copied().unwrap_or_default();
            i += 2;
            new_path
        } else {
            parts[2]
        };
        if !path.is_empty() {
            counts.insert(path.to_string(), (adds, dels));
        }
    }
    counts
}

/// `(status, path, oldPath)` per entry, in git's own (path) order.
fn parse_name_status(out: &str) -> Vec<(GitFileStatus, String, Option<String>)> {
    let tokens: Vec<&str> = out.split('\0').collect();
    let mut entries = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let code = tokens[i];
        i += 1;
        if code.is_empty() {
            continue;
        }
        let letter = code.as_bytes()[0];
        let renamed = letter == b'R' || letter == b'C';
        let status = match letter {
            b'A' | b'C' => GitFileStatus::Added,
            b'D' => GitFileStatus::Deleted,
            b'R' => GitFileStatus::Renamed,
            _ => GitFileStatus::Modified,
        };
        if renamed {
            let old_path = tokens.get(i).copied().unwrap_or_default().to_string();
            let path = tokens.get(i + 1).copied().unwrap_or_default().to_string();
            i += 2;
            entries.push((status, path, Some(old_path)));
        } else {
            let path = tokens.get(i).copied().unwrap_or_default().to_string();
            i += 1;
            entries.push((status, path, None));
        }
    }
    entries
}

/// Cap a patch at `MAX_PATCH` bytes without splitting a UTF-8 codepoint.
fn cap_patch(patch: String) -> (String, bool) {
    if patch.len() <= MAX_PATCH {
        return (patch, false);
    }
    let mut end = MAX_PATCH;
    while end > 0 && !patch.is_char_boundary(end) {
        end -= 1;
    }
    (patch[..end].to_string(), true)
}

/// Borrow a built argument vector as `&[&str]`.
fn borrowed(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

/// Run git against a bare mirror; a non-zero exit is an error whose message
/// carries stderr and stdout.
pub(crate) async fn git_out(bare: &Path, args: &[&str]) -> anyhow::Result<String> {
    let git_dir = format!("--git-dir={}", bare.display());
    let mut full = Vec::with_capacity(args.len() + 1);
    full.push(git_dir.as_str());
    full.extend_from_slice(args);
    exec::run_cmd("git", &full, None, &[], Duration::from_secs(30))
        .await
        .with_context(|| format!("git in {}", bare.display()))
}

/// Run git against a bare mirror with stdin, returning raw stdout bytes
/// (batch `cat-file` answers binary content; a lossy UTF-8 decode would
/// corrupt it).
pub(crate) async fn git_stdin(bare: &Path, args: &[&str], stdin: &[u8]) -> anyhow::Result<Vec<u8>> {
    let git_dir = format!("--git-dir={}", bare.display());
    let mut full = Vec::with_capacity(args.len() + 1);
    full.push(git_dir.as_str());
    full.extend_from_slice(args);
    exec::run_cmd_stdin("git", &full, stdin, None, &[], Duration::from_secs(30))
        .await
        .with_context(|| format!("git in {}", bare.display()))
}

/// Run git and return `(success, stdout)` without failing on a non-zero exit:
/// `merge-tree` reports conflicts through the exit code and still prints the
/// merged tree.
async fn git_status(bare: &Path, args: &[&str]) -> anyhow::Result<(bool, String)> {
    use tokio::process::Command;
    let mut cmd = Command::new("git");
    cmd.arg(format!("--git-dir={}", bare.display()))
        .args(args)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .env("HOME", "/root")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let out = cmd.output().await.context("spawn git")?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

#[cfg(test)]
mod tests {
    //! Integration tests against real bare repositories: every case seeds a
    //! mirror in the work dir and drives the same functions the routes call.
    //! The fake platform node is a local bare repo behind the
    //! `source::mirror` test seam, so `publish_ref` runs its whole
    //! compare-and-swap plus `git push` path with no Cello node.
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;
    use tower::ServiceExt;

    use super::*;
    use crate::git::git_http::http_bare;
    use crate::host::exec;
    use crate::models::{AppStatus, DesiredState};

    /// A text (`utf8`) browser file.
    fn text_file(path: &str, content: &str) -> crate::deploy::web_commit::WebFile {
        crate::deploy::web_commit::WebFile {
            path: path.to_string(),
            content: crate::deploy::web_commit::WebContent::Text(content.to_string()),
        }
    }

    const GIT_ENV: &[(&str, &str)] = &[
        ("GIT_AUTHOR_NAME", "Test"),
        ("GIT_AUTHOR_EMAIL", "test@example.com"),
        ("GIT_COMMITTER_NAME", "Test"),
        ("GIT_COMMITTER_EMAIL", "test@example.com"),
    ];

    async fn git(dir: &Path, args: &[&str]) -> String {
        exec::run_cmd("git", args, Some(dir), GIT_ENV, Duration::from_secs(30))
            .await
            .unwrap_or_else(|e| panic!("git {args:?} in {}: {e:#}", dir.display()))
    }

    fn test_app(slug: &str) -> App {
        App {
            id: format!("app_{slug}"),
            slug: slug.to_string(),
            name: slug.to_string(),
            user_id: "user_test".to_string(),
            status: AppStatus::Running,
            subdomain: format!("{slug}.localhost"),
            git_prefix: format!("git/{slug}/"),
            fleet_bucket: format!("fleet-{slug}"),
            listen_port: None,
            internal_port: None,
            last_deploy_sha: None,
            last_error: None,
            desired_state: DesiredState::Running,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            asleep_since: None,
            woke_at: None,
            deployed_config: None,
            import_source: None,
            last_sync_sha: None,
            imported: false,
            fleet_hold: None,
            auto_deploy: crate::models::AutoDeploy::Eligible,
        }
    }

    struct Harness {
        state: AppState,
        app: App,
        dir: PathBuf,
        node: PathBuf,
        _tip_rx: crate::git::tips::TipReceiver,
    }

    impl Harness {
        async fn new(slug: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("noite-forge-{}", crate::models::new_id()));
            std::fs::create_dir_all(&dir).expect("temp dir");
            let mut cfg = crate::config::config_for_tests();
            cfg.database_url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
            cfg.work_dir = dir.join("work").to_string_lossy().into_owned();
            let config = Arc::new(cfg);
            let pool = crate::db::connect(&config.database_url)
                .await
                .expect("connect db");
            let (tip_tx, tip_rx) = crate::git::tips::channel();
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
            let app = test_app(slug);
            // The fake platform node: one bare repo per harness, standing in
            // for the Cello node the publish path pushes to (and the reads
            // fetch from). Pointed at through the `source::mirror` test seam
            // so every test drives the real `git fetch`/`push` transport.
            // HEAD stays unborn (the node has no checkout): deleting the
            // default branch is allowed, like on the real node.
            let node = dir.join("node.git");
            git(
                &dir,
                &[
                    "init",
                    "--quiet",
                    "--bare",
                    "--initial-branch=main",
                    node.to_str().expect("node path"),
                ],
            )
            .await;
            git(&node, &["symbolic-ref", "HEAD", "refs/heads/_fake-unborn"]).await;
            crate::source::mirror::set_test_remote(&app.id, node.to_str().expect("node path"));
            // The publish guard reads the row (a publish is only ever for an
            // app that still owns its slug), so the fixture app needs one.
            sqlx::query(
                "INSERT INTO app (id, slug, name, user_id, status, subdomain, git_prefix, \
                 fleet_bucket, listen_port, internal_port, desired_state, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, 'provisioned', ?, ?, ?, 30100, 30101, 'running', \
                 '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            )
            .bind(&app.id)
            .bind(&app.slug)
            .bind(&app.name)
            .bind(&app.user_id)
            .bind(&app.subdomain)
            .bind(&app.git_prefix)
            .bind(&app.fleet_bucket)
            .execute(&state.pool)
            .await
            .expect("seed app row");
            Self {
                state,
                app,
                dir,
                node,
                _tip_rx: tip_rx,
            }
        }

        /// A bare forge mirror at the canonical path, HEAD on `main`.
        async fn mirror(&self) -> PathBuf {
            let bare = http_bare(&self.state.config, &self.app.slug);
            let root = exec::work_root(&self.state.config);
            std::fs::create_dir_all(&root).expect("work root");
            std::fs::create_dir_all(bare.parent().expect("parent")).expect("mirror parent");
            git(
                &root,
                &[
                    "init",
                    "--bare",
                    "--initial-branch=main",
                    bare.to_str().expect("mirror path"),
                ],
            )
            .await;
            bare
        }

        /// Push one ref straight to the fake node, bypassing the CAS path
        /// (what an out-of-band writer — another runner, a stale bundle —
        /// leaves behind). Objects come from the local mirror.
        async fn seed_node(&self, bare: &Path, sha: &str, refname: &str) {
            git(
                bare,
                &[
                    "push",
                    self.node.to_str().expect("node path"),
                    &format!("{sha}:{refname}"),
                ],
            )
            .await;
        }

        async fn finish(self) {
            crate::source::mirror::remove_test_remote(&self.app.id);
            self.state.pool.close().await;
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            // `finish` is the tidy path (it closes the pool first); this is
            // the panic path, so a failing assert never leaves the dir behind.
            crate::source::mirror::remove_test_remote(&self.app.id);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A scratch worktree that pushes into the mirror, so tests control
    /// parents, branches and conflicts the way a user would.
    struct Work {
        dir: PathBuf,
    }

    impl Work {
        async fn new(dir: &Path) -> Self {
            std::fs::create_dir_all(dir).expect("work dir");
            git(dir, &["init", "-q", "--initial-branch=main", "."]).await;
            Self {
                dir: dir.to_path_buf(),
            }
        }

        fn write(&self, path: &str, content: &str) {
            let full = self.dir.join(path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).expect("file parent");
            }
            std::fs::write(full, content).expect("write");
        }

        async fn commit(&self, message: &str) -> String {
            git(&self.dir, &["add", "-A"]).await;
            git(&self.dir, &["commit", "-qm", message]).await;
            git(&self.dir, &["rev-parse", "HEAD"])
                .await
                .trim()
                .to_string()
        }

        async fn branch(&self, name: &str, start: &str) {
            git(&self.dir, &["checkout", "-q", "-B", name, start]).await;
        }
    }

    /// Copy every branch of `work` into the mirror's object store without
    /// moving a head ref (what an import leaves behind before `publish_ref`),
    /// and return each branch tip.
    async fn seed_objects(bare: &Path, work: &Work) -> HashMap<String, String> {
        let source = work.dir.to_str().expect("work path");
        git(bare, &["fetch", "-q", source, "+refs/heads/*:refs/seed/*"]).await;
        let mut tips = HashMap::new();
        let out = git(bare, &["for-each-ref", "--format=%(refname)", "refs/seed/"]).await;
        for refname in out.lines().map(str::trim).filter(|line| !line.is_empty()) {
            let sha = git(bare, &["rev-parse", refname]).await.trim().to_string();
            if let Some(name) = refname.strip_prefix("refs/seed/") {
                tips.insert(name.to_string(), sha);
            }
        }
        for refname in tips.keys() {
            let seed_ref = format!("refs/seed/{refname}");
            git(bare, &["update-ref", "-d", &seed_ref]).await;
        }
        tips
    }

    #[test]
    fn branch_names_follow_check_ref_format() {
        for bad in [
            "-x", "a..b", "a@{0}", "HEAD", "@", ".hidden", "a.lock", "a//b", "/a", "a/", "a.",
            "a b", "a~1", "a^", "a:b", "a?b", "a*b", "a[b", "a\\b", "", "x/",
        ] {
            assert!(!valid_branch_name(bad), "{bad:?} must be rejected");
        }
        assert!(!valid_branch_name(&"x".repeat(201)));
        for good in [
            "main",
            "feature/x",
            "release-1.0",
            "v1.2.3",
            "a_b-c.d",
            "Ünicode",
        ] {
            assert!(valid_branch_name(good), "{good:?} must be accepted");
        }
        // `ref` params also accept a short or full sha, and nothing else odd.
        assert!(valid_ref(&"a".repeat(40)));
        assert!(valid_ref("abcdef1"));
        assert!(!valid_ref("a..b"));
        assert!(!valid_ref("-x"));
    }

    #[test]
    fn user_branch_names_reject_full_refs() {
        // A caller may name a branch, never a full ref: `refs/…` would be
        // stored as `refs/heads/refs/…`, shadowing the reserved namespaces.
        for bad in [
            "refs/heads/main",
            "refs/previews/x",
            "refs/notes/x",
            "refs/tags/v1",
        ] {
            assert!(!valid_user_branch_name(bad), "{bad:?} must be rejected");
        }
        for good in ["main", "feature/x"] {
            assert!(valid_user_branch_name(good), "{good:?} must be accepted");
        }
    }

    /// A publish is only ever for an app that still owns its slug. A delete
    /// (or a rename) frees the slug; a caller holding the old row must be
    /// refused inside the push guard, or a late import would create
    /// `refs/heads/main` for the *next* app that takes that slug.
    #[tokio::test]
    async fn a_publish_for_a_gone_or_renamed_app_is_refused() {
        let h = Harness::new("publishguard").await;
        assert!(
            ensure_app_row(&h.state, &h.app).await.is_ok(),
            "the live app owns its slug"
        );

        // A rename: the row keeps the id but carries another slug.
        sqlx::query("UPDATE app SET slug = ? WHERE id = ?")
            .bind("renamed")
            .bind(&h.app.id)
            .execute(&h.state.pool)
            .await
            .expect("rename row");
        let renamed = ensure_app_row(&h.state, &h.app).await;
        assert!(renamed.is_err(), "the old slug is not this app's any more");

        // A delete: no row at all.
        sqlx::query("DELETE FROM app WHERE id = ?")
            .bind(&h.app.id)
            .execute(&h.state.pool)
            .await
            .expect("delete row");
        let gone = ensure_app_row(&h.state, &h.app).await;
        assert!(gone.is_err(), "a deleted app cannot publish");
        assert!(
            format!("{:#}", gone.unwrap_err()).contains("refusing to publish"),
            "the refusal names the reason"
        );
        h.finish().await;
    }

    #[tokio::test]
    async fn resolve_ref_rejects_before_git_runs() {
        let h = Harness::new("resolve").await;
        let bare = h.mirror().await;
        for bad in ["-x", "a..b", "a@{0}", "HEAD"] {
            let err = resolve_ref(&bare, bad).await.expect_err("rejected");
            assert!(
                format!("{err:#}").contains("invalid ref"),
                "{bad:?} -> {err:#}"
            );
        }
        let err = resolve_ref(&bare, "nope").await.expect_err("unknown");
        assert!(format!("{err:#}").contains("not found"));
        h.finish().await;
    }

    #[tokio::test]
    async fn caller_refs_refuse_reserved_namespaces() {
        let h = Harness::new("refguard").await;
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        work.write("a.txt", "one\n");
        work.commit("one").await;
        let tips = seed_objects(&bare, &work).await;
        let main = tips.get("main").expect("main tip").clone();
        publish_ref(&h.state, &h.app, "main", None, Some(&main))
            .await
            .expect("publish main");
        // A second commit that only the hidden preview ref will carry.
        work.write("a.txt", "two\n");
        work.commit("two").await;
        let seeded = seed_objects(&bare, &work).await;
        let preview_only = seeded.get("main").expect("second tip").clone();
        assert_ne!(preview_only, main);
        // The hidden snapshot another collaborator's workspace preview writes.
        let preview = format!("{}user_1/feature", crate::git::git_http::PREVIEW_REF_PREFIX);
        // Seeded out-of-band: the runner no longer writes the reserved
        // namespace (pushes there are refused), but the node still holds one.
        h.seed_node(&bare, &preview_only, &preview).await;
        read_mirror_for_app(&h.state, &h.app)
            .await
            .expect("fetch the hidden ref down");
        // A fetch rewrites `FETCH_HEAD` to whatever it fetched last; pin it
        // back at the hidden tip — the pseudo-ref a caller resolves raw but
        // never through the caller-facing resolver.
        std::fs::write(bare.join("FETCH_HEAD"), format!("{preview_only}\n"))
            .expect("pin fetch head");
        let short = &main[..7];

        // The bare spellings matter too: git's DWIM rewrites `previews/…` to
        // `refs/previews/…`, so the guard has to know both.
        let bare_preview = preview["refs/".len()..].to_string();
        for reserved in [
            preview.as_str(),
            bare_preview.as_str(),
            "refs/previews/",
            "previews/user_1/feature",
            "refs/notes/commits",
            "notes/commits",
            "refs/stash",
            "stash",
            "refs/seed/main",
            "seed/main",
        ] {
            assert!(is_reserved_ref(reserved), "{reserved:?} is reserved");
            let err = resolve_user_ref(&bare, reserved)
                .await
                .expect_err("reserved ref");
            assert!(
                format!("{err:#}").contains("invalid ref"),
                "{reserved:?} -> {err:#}"
            );
        }
        assert!(!is_reserved_ref("main"));
        assert!(!is_reserved_ref("refs/heads/main"));
        assert!(!is_reserved_ref("refs/tags/v1"));
        // A branch merely named like a namespace directory is not internal.
        for branch in ["previews", "notes", "seed"] {
            assert!(!is_reserved_ref(branch), "{branch:?} is a branch name");
        }
        // A reserved name reads as an invalid ref whether it exists or not: the
        // refusal never confirms the hidden ref is there.
        for reserved in [preview.as_str(), "refs/previews/user_9/gone"] {
            let err = format!("{:#}", resolve_user_ref(&bare, reserved).await.unwrap_err());
            assert!(err.contains("invalid ref"), "{reserved}: {err}");
            assert!(!err.contains("not found"), "{reserved}: {err}");
        }

        // git's `$GIT_DIR/<name>` pseudo-refs are not caller refs either: the
        // raw resolver reaches the hidden tip through `FETCH_HEAD`, the
        // caller-facing one does not.
        assert_eq!(
            resolve_ref(&bare, "FETCH_HEAD")
                .await
                .expect("raw fetch head"),
            preview_only
        );
        let err = resolve_user_ref(&bare, "FETCH_HEAD")
            .await
            .expect_err("pseudo-ref");
        assert!(format!("{err:#}").contains("not found"), "{err:#}");
        // A commit reachable only from the hidden ref is not readable by sha,
        // even when its sha leaked through a deploy or environment row.
        for leaked in [preview_only.as_str(), &preview_only[..7]] {
            let err = resolve_user_ref(&bare, leaked)
                .await
                .expect_err("leaked sha");
            assert!(
                format!("{err:#}").contains("not found"),
                "{leaked}: {err:#}"
            );
            assert!(read_rev(&bare, &h.app, Some(leaked)).await.is_err());
            assert!(log(&bare, Some(leaked), None, 0, None).await.is_err());
            assert!(commit_detail(&bare, leaked).await.is_err());
        }

        // Caller-facing reads still resolve branches, tags and shas. The tag
        // lives on the node (a local-only tag would not survive the next
        // node fetch, which prunes refs the node dropped).
        h.seed_node(&bare, &main, "refs/tags/v1").await;
        read_mirror_for_app(&h.state, &h.app)
            .await
            .expect("fetch the tag down");
        // The fetch rewrites `FETCH_HEAD`; the pseudo-ref assertions above
        // already ran, so nothing re-pins it here.
        assert_eq!(
            resolve_user_ref(&bare, "v1").await.expect("tag"),
            main,
            "a tag resolves by its bare name"
        );
        assert_eq!(resolve_user_ref(&bare, "main").await.expect("branch"), main);
        // A branch named like a namespace directory is just a branch.
        publish_ref(&h.state, &h.app, "previews", None, Some(&main))
            .await
            .expect("publish previews branch");
        assert_eq!(
            resolve_user_ref(&bare, "previews")
                .await
                .expect("branch named previews"),
            main
        );
        assert_eq!(resolve_user_ref(&bare, short).await.expect("sha"), main);
        assert_eq!(
            read_rev(&bare, &h.app, Some("main")).await.expect("rev"),
            Some(main.clone())
        );
        assert_eq!(
            read_rev(&bare, &h.app, Some(short)).await.expect("sha rev"),
            Some(main.clone())
        );
        assert_eq!(
            log(&bare, Some("main"), None, 0, None)
                .await
                .expect("log")
                .commits
                .len(),
            1
        );
        assert!(commit_detail(&bare, short).await.is_ok());
        // The view-only source reads (repo_tree/repo_blob) go through
        // `read_rev`, so the preview ref is invisible there too.
        let err = read_rev(&bare, &h.app, Some(&preview))
            .await
            .expect_err("preview read");
        assert!(format!("{err:#}").contains("invalid ref"), "{err:#}");
        let err = log(&bare, Some(&preview), None, 0, None)
            .await
            .expect_err("preview log");
        assert!(format!("{err:#}").contains("invalid ref"), "{err:#}");
        let err = commit_detail(&bare, &preview)
            .await
            .expect_err("preview commit");
        assert!(format!("{err:#}").contains("invalid ref"), "{err:#}");
        let err = compare(&bare, "main", &preview)
            .await
            .expect_err("preview compare");
        assert!(format!("{err:#}").contains("invalid ref"), "{err:#}");

        h.finish().await;
    }

    #[tokio::test]
    async fn log_pages_through_history() {
        let h = Harness::new("logpaging").await;
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        let mut expected = Vec::new();
        for i in 1..=5 {
            work.write("a.txt", &format!("{i}\n"));
            expected.push(work.commit(&format!("commit {i}")).await);
        }
        work.write("b.txt", "only once\n");
        expected.push(work.commit("add b").await);
        let tips = seed_objects(&bare, &work).await;
        assert_eq!(tips.get("main"), expected.last());
        let tip = expected.last().expect("tip");
        publish_ref(&h.state, &h.app, "main", None, Some(tip))
            .await
            .expect("publish");

        // Newest first, one extra commit probes for the next page.
        let page1 = log(&bare, None, None, 0, Some(2)).await.expect("page 1");
        assert_eq!(page1.commits.len(), 2);
        assert_eq!(page1.commits[0].sha, expected[5]);
        assert_eq!(page1.commits[0].subject, "add b");
        assert_eq!(page1.next_skip, Some(2));

        let page2 = log(&bare, None, None, 2, Some(2)).await.expect("page 2");
        assert_eq!(page2.commits.len(), 2);
        assert_eq!(page2.next_skip, Some(4));

        let page3 = log(&bare, None, None, 4, Some(2)).await.expect("page 3");
        assert_eq!(page3.commits.len(), 2);
        assert_eq!(page3.next_skip, None, "last page");

        // A path filter narrows the same history.
        let filtered = log(&bare, None, Some("b.txt"), 0, None)
            .await
            .expect("path");
        assert_eq!(filtered.commits.len(), 1);
        assert_eq!(filtered.commits[0].subject, "add b");

        // An empty repository is an empty page, not an error.
        let empty = Harness::new("logempty").await;
        let empty_mirror = empty.mirror().await;
        let empty_log = log(&empty_mirror, None, None, 0, None)
            .await
            .expect("empty log");
        assert!(empty_log.commits.is_empty());
        assert_eq!(empty_log.next_skip, None);
        let empty_refs = refs(&empty_mirror, None).await.expect("empty refs");
        assert!(empty_refs.branches.is_empty());
        assert_eq!(empty_refs.deployed_sha, None);
        // Code mode names `main` explicitly: before its first commit that is
        // the same empty repository, while any other unknown ref still fails.
        let main_log = log(&empty_mirror, Some(DEFAULT_BRANCH), None, 0, None)
            .await
            .expect("empty main log");
        assert!(main_log.commits.is_empty());
        let main_rev = read_rev(&empty_mirror, &empty.app, Some(DEFAULT_BRANCH))
            .await
            .expect("empty main rev");
        assert_eq!(main_rev, None);
        let err = read_rev(&empty_mirror, &empty.app, Some("feature"))
            .await
            .expect_err("unknown branch");
        assert!(format!("{err:#}").contains("not found"));
        assert!(log(&empty_mirror, Some("feature"), None, 0, None)
            .await
            .is_err());

        h.finish().await;
        empty.finish().await;
    }

    #[tokio::test]
    async fn compare_reports_distance_and_conflicts() {
        let h = Harness::new("compare").await;
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        work.write("f.txt", "base\n");
        let base = work.commit("base").await;

        work.branch("feature", &base).await;
        work.write("f.txt", "feature\n");
        let feature = work.commit("feature change").await;

        work.branch("main", &base).await;
        work.write("f.txt", "main\n");
        let main = work.commit("main change").await;

        work.branch("clean", &main).await;
        work.write("g.txt", "clean\n");
        work.commit("clean change").await;

        let tips = seed_objects(&bare, &work).await;
        assert_eq!(tips.get("main").map(String::as_str), Some(main.as_str()));
        assert_eq!(
            tips.get("feature").map(String::as_str),
            Some(feature.as_str())
        );
        for (branch, sha) in &tips {
            publish_ref(&h.state, &h.app, branch, None, Some(sha.as_str()))
                .await
                .expect("publish");
        }

        let conflicting = compare(&bare, "main", "feature").await.expect("compare");
        assert_eq!(conflicting.base_sha, main);
        assert_eq!(conflicting.head_sha, feature);
        assert_eq!(conflicting.merge_base.as_deref(), Some(base.as_str()));
        assert_eq!(conflicting.ahead, 1);
        assert_eq!(conflicting.behind, 1);
        assert_eq!(conflicting.commits.len(), 1);
        assert_eq!(conflicting.commits[0].sha, feature);
        assert!(!conflicting.mergeable);
        assert_eq!(conflicting.conflicts, vec!["f.txt".to_string()]);
        assert!(conflicting.patch.contains("+feature"));

        let clean = compare(&bare, "main", "clean")
            .await
            .expect("clean compare");
        assert_eq!(clean.ahead, 1);
        assert_eq!(clean.behind, 0);
        assert!(clean.mergeable);
        assert!(clean.conflicts.is_empty());
        assert_eq!(clean.files.len(), 1);
        assert_eq!(clean.files[0].path, "g.txt");
        assert_eq!(clean.files[0].status, GitFileStatus::Added);
        assert_eq!(clean.files[0].additions, Some(1));

        // `refs` carries the distance from main.
        let refs_out = refs(&bare, Some(&main)).await.expect("refs");
        assert_eq!(refs_out.default_branch, "main");
        assert_eq!(refs_out.deployed_sha.as_deref(), Some(main.as_str()));
        assert_eq!(refs_out.branches[0].name, "main");
        assert_eq!(refs_out.branches[0].ahead, 0);
        assert_eq!(refs_out.branches[0].behind, 0);
        let feature_row = refs_out
            .branches
            .iter()
            .find(|b| b.name == "feature")
            .expect("feature row");
        assert_eq!(feature_row.ahead, 1);
        assert_eq!(feature_row.behind, 1);
        assert_eq!(feature_row.author_name, "Test");

        // A commit detail ranges over the first parent.
        let detail = commit_detail(&bare, &main).await.expect("detail");
        assert_eq!(detail.commit.sha, main);
        assert_eq!(detail.commit.parents, vec![base.clone()]);
        assert_eq!(detail.files.len(), 1);
        assert_eq!(detail.files[0].path, "f.txt");
        assert_eq!(detail.files[0].status, GitFileStatus::Modified);
        assert_eq!(detail.files[0].additions, Some(1));
        assert_eq!(detail.files[0].deletions, Some(1));
        assert!(detail.patch.contains("+main"));

        h.finish().await;
    }

    #[tokio::test]
    async fn publish_ref_compare_and_swap() {
        let h = Harness::new("cas").await;
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        work.write("a.txt", "one\n");
        let first = work.commit("one").await;
        let tips = seed_objects(&bare, &work).await;
        assert_eq!(tips.get("main"), Some(&first));

        publish_ref(&h.state, &h.app, "main", None, Some(&first))
            .await
            .expect("create main");
        let refs_now = list_refs(&bare).await.expect("list");
        assert_eq!(refs_now.get("refs/heads/main"), Some(&first));
        // The node carries the ref now (the local mirror tracks it after the
        // push, and the node is the authority a fresh fetch would serve).
        let node_tip = crate::source::mirror::node_tip(
            &h.state.config,
            "test-token",
            &h.app.id,
            "refs/heads/main",
        )
        .await
        .expect("node tip")
        .expect("main on the node");
        assert_eq!(node_tip, first);

        // Creating a ref that exists is a conflict.
        let err = publish_ref(&h.state, &h.app, "main", None, Some(&first))
            .await
            .expect_err("exists");
        assert!(format!("{err:#}").contains("tip moved"), "{err:#}");
        let conflict = err
            .downcast_ref::<RefConflict>()
            .expect("a CAS conflict carries its state");
        assert_eq!(conflict.name, "refs/heads/main");
        assert_eq!(conflict.actual.as_deref(), Some(first.as_str()));
        assert_eq!(conflict.expected, None);

        // A stale expectation is a conflict.
        let wrong = "1".repeat(40);
        let err = publish_ref(&h.state, &h.app, "main", Some(&wrong), Some(&first))
            .await
            .expect_err("stale");
        assert!(format!("{err:#}").contains("tip moved"), "{err:#}");
        // The move is a typed conflict, not only an error string.
        let conflict = err
            .downcast_ref::<RefConflict>()
            .expect("a CAS conflict carries its state");
        assert_eq!(conflict.name, "refs/heads/main");
        assert_eq!(conflict.actual.as_deref(), Some(first.as_str()));
        assert_eq!(conflict.expected.as_deref(), Some(wrong.as_str()));

        // The right expectation deletes, and the node drops the ref (a fresh
        // fetch would prune it locally too).
        publish_ref(&h.state, &h.app, "main", Some(&first), None)
            .await
            .expect("delete main");
        assert!(!list_refs(&bare)
            .await
            .expect("list")
            .contains_key("refs/heads/main"));
        let node_tip = crate::source::mirror::node_tip(
            &h.state.config,
            "test-token",
            &h.app.id,
            "refs/heads/main",
        )
        .await
        .expect("node tip");
        assert_eq!(node_tip, None, "deleted branch left the node");

        // A create after a delete converges (the repo is still there, the
        // ref is simply absent again).
        publish_ref(&h.state, &h.app, "main", None, Some(&first))
            .await
            .expect("recreate main");
        assert_eq!(
            list_refs(&bare).await.expect("list").get("refs/heads/main"),
            Some(&first)
        );

        h.finish().await;
    }

    #[tokio::test]
    async fn a_deleted_branch_is_not_resurrected_by_rehydration() {
        let h = Harness::new("rehydrate").await;
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        work.write("f.txt", "base\n");
        let base = work.commit("base").await;
        work.branch("feature", &base).await;
        work.write("g.txt", "feature\n");
        let feature = work.commit("feature").await;
        work.branch("main", &base).await;
        let tips = seed_objects(&bare, &work).await;
        let main = tips.get("main").expect("main tip").clone();
        assert_eq!(tips.get("feature"), Some(&feature));
        publish_ref(&h.state, &h.app, "main", None, Some(&main))
            .await
            .expect("publish main");
        publish_ref(&h.state, &h.app, "feature", None, Some(&feature))
            .await
            .expect("publish feature");

        // Delete the branch on the node; the local mirror tracks the delete.
        publish_ref(&h.state, &h.app, "feature", Some(&feature), None)
            .await
            .expect("delete feature");
        assert!(!list_refs(&bare)
            .await
            .expect("list")
            .contains_key("refs/heads/feature"));

        // A fresh work dir: rehydrate from the node (which no longer names
        // the deleted branch, so it stays buried).
        std::fs::remove_dir_all(&bare).expect("wipe mirror");
        let bare = read_mirror(&h.state, &h.app.slug).await.expect("rehydrate");
        let refs_now = list_refs(&bare).await.expect("list");
        assert_eq!(refs_now.get("refs/heads/main"), Some(&main));
        assert!(
            !refs_now.contains_key("refs/heads/feature"),
            "deleted branch came back: {refs_now:?}"
        );

        h.finish().await;
    }
    #[tokio::test]
    async fn a_node_fetch_prunes_local_only_refs_and_propagates_deletes() {
        // The mirror is the node's cache, not its truth: a ref that only
        // exists locally (never pushed) is pruned by the next fetch, while a
        // delete that landed on the node propagates to the mirror.
        let h = Harness::new("stale-refs").await;
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        work.write("f.txt", "base\n");
        let base = work.commit("base").await;
        work.branch("topic", &base).await;
        work.write("t.txt", "topic\n");
        let topic = work.commit("topic").await;
        work.branch("main", &base).await;
        let tips = seed_objects(&bare, &work).await;
        let main = tips.get("main").expect("main tip").clone();
        publish_ref(&h.state, &h.app, "main", None, Some(&main))
            .await
            .expect("publish main");
        publish_ref(&h.state, &h.app, "topic", None, Some(&topic))
            .await
            .expect("publish topic");

        // A ref that only exists locally (never pushed) is not the node's
        // truth: the next fetch prunes it, exactly like the old
        // manifest-exact sync dropped refs the manifest no longer carried.
        git(&bare, &["update-ref", "refs/heads/stale-local", &topic]).await;
        let bare = read_mirror(&h.state, &h.app.slug)
            .await
            .expect("read mirror");
        let refs_now = refs(&bare, None).await.expect("refs");
        let names: Vec<&str> = refs_now
            .branches
            .iter()
            .map(|branch| branch.name.as_str())
            .collect();
        assert!(
            names.contains(&"topic"),
            "fresh branch lost to a node fetch: {names:?}"
        );
        assert!(
            !names.contains(&"stale-local"),
            "local-only ref survived the fetch: {names:?}"
        );

        // A delete that landed on the node (another writer) propagates on
        // the next fetch.
        git(
            &bare,
            &[
                "push",
                h.node.to_str().expect("node path"),
                ":refs/heads/topic",
            ],
        )
        .await;
        let bare = read_mirror(&h.state, &h.app.slug)
            .await
            .expect("read mirror");
        let refs_now = refs(&bare, None).await.expect("refs");
        assert!(
            !refs_now
                .branches
                .iter()
                .any(|branch| branch.name == "topic"),
            "node delete did not propagate: {:?}",
            refs_now
                .branches
                .iter()
                .map(|branch| branch.name.as_str())
                .collect::<Vec<_>>()
        );

        h.finish().await;
    }
    #[tokio::test]
    async fn hot_config_reads_serve_local_after_a_create() {
        // Hot config readers serve local: a node-side delete that the guarded
        // path already propagates still reads stale from the config path
        // until its next caller fetches. Only a cold mirror refuses.
        let h = Harness::new("hot-cfg-local").await;
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        work.write("f.txt", "base\n");
        let base = work.commit("base").await;
        work.branch("topic", &base).await;
        work.write("t.txt", "topic\n");
        let topic = work.commit("topic").await;
        work.branch("main", &base).await;
        let tips = seed_objects(&bare, &work).await;
        let main = tips.get("main").expect("main tip").clone();
        publish_ref(&h.state, &h.app, "main", None, Some(&main))
            .await
            .expect("publish main");
        publish_ref(&h.state, &h.app, "topic", None, Some(&topic))
            .await
            .expect("publish topic");

        // The deploy-config read lists the branch, straight from local.
        let bare = read_mirror_cfg(&h.state.config, &h.app.slug)
            .await
            .expect("config mirror");
        let local = list_refs(&bare).await.expect("local refs");
        assert!(
            local.get("refs/heads/topic") == Some(&topic),
            "hot config read lost the fresh branch"
        );

        // A delete lands on the node out-of-band; the guarded path propagates
        // it while the config path keeps serving what is local.
        git(
            &bare,
            &[
                "push",
                h.node.to_str().expect("node path"),
                ":refs/heads/topic",
            ],
        )
        .await;
        let bare = read_mirror(&h.state, &h.app.slug)
            .await
            .expect("read mirror");
        assert!(
            !list_refs(&bare)
                .await
                .expect("list")
                .contains_key("refs/heads/topic"),
            "guarded path did not propagate the node delete"
        );
        let bare = read_mirror_cfg(&h.state.config, &h.app.slug)
            .await
            .expect("config mirror");
        assert!(
            list_refs(&bare)
                .await
                .expect("list")
                .contains_key("refs/heads/main"),
            "hot config read lost the mirror entirely"
        );

        // A cold mirror refuses instead of syncing without a token.
        std::fs::remove_dir_all(http_bare(&h.state.config, &h.app.slug)).expect("wipe mirror");
        let err = read_mirror_cfg(&h.state.config, &h.app.slug)
            .await
            .expect_err("cold config read");
        assert!(
            format!("{err:#}").contains("not synced yet"),
            "unexpected cold error: {err:#}"
        );

        h.finish().await;
    }

    #[tokio::test]
    async fn concurrent_readers_never_lose_a_create() {
        // Readers racing a create must never lose the fresh ref: the
        // interleave is not forced, but the invariant holds for every
        // interleave — each read succeeds, and once the create lands the
        // branch is listed.
        let h = Harness::new("guarded-race").await;
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        work.write("f.txt", "base\n");
        let base = work.commit("base").await;
        work.branch("topic", &base).await;
        work.write("t.txt", "topic\n");
        let topic = work.commit("topic").await;
        work.branch("main", &base).await;
        let tips = seed_objects(&bare, &work).await;
        let main = tips.get("main").expect("main tip").clone();
        publish_ref(&h.state, &h.app, "main", None, Some(&main))
            .await
            .expect("publish main");

        // A storm of readers races the create; every read must succeed.
        let readers: Vec<_> = (0..8)
            .map(|_| {
                let state = h.state.clone();
                let slug = h.app.slug.clone();
                tokio::spawn(async move { read_mirror(&state, &slug).await })
            })
            .collect();
        publish_ref(&h.state, &h.app, "topic", None, Some(&topic))
            .await
            .expect("publish topic");
        for reader in readers {
            reader.await.expect("reader task").expect("read mirror");
        }

        // The settled state lists the fresh branch.
        let bare = read_mirror(&h.state, &h.app.slug)
            .await
            .expect("read mirror");
        let refs_now = refs(&bare, None).await.expect("refs");
        assert!(
            refs_now
                .branches
                .iter()
                .any(|branch| branch.name == "topic"),
            "fresh branch lost to a racing read: {:?}",
            refs_now
                .branches
                .iter()
                .map(|branch| branch.name.as_str())
                .collect::<Vec<_>>()
        );

        h.finish().await;
    }

    #[tokio::test]
    async fn a_wiped_mirror_rehydrates_the_first_branch_from_the_node() {
        // The old generation tests pinned WAL `applied_seq` (gone with the
        // bucket WAL): what remains is the recreate invariant — a mirror
        // wiped after a purge-equivalent delete still rehydrates the branch
        // the node carries.
        let h = Harness::new("purge-forget").await;
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        work.write("f.txt", "base\n");
        let base = work.commit("base").await;
        work.branch("main", &base).await;
        let tips = seed_objects(&bare, &work).await;
        let main = tips.get("main").expect("main tip").clone();
        publish_ref(&h.state, &h.app, "main", None, Some(&main))
            .await
            .expect("publish main");
        std::fs::remove_dir_all(&bare).expect("wipe mirror");
        let bare = read_mirror(&h.state, &h.app.slug)
            .await
            .expect("read mirror");
        let refs_now = refs(&bare, None).await.expect("refs");
        assert!(
            refs_now.branches.iter().any(|branch| branch.name == "main"),
            "recreated slug lost its first branch"
        );

        h.finish().await;
    }

    #[tokio::test]
    async fn concurrent_pushes_serialize_on_the_slug_guard() {
        // The node is the single authority, but one runner's writers still
        // serialize on the slug guard: racing publishes of the same branch
        // converge — exactly one wins the compare-and-swap, the loser reads
        // "tip moved" instead of silently growing on a stale tip.
        let h = Harness::new("push-race").await;
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        work.write("f.txt", "base\n");
        let base = work.commit("base").await;
        work.branch("main", &base).await;
        let tips = seed_objects(&bare, &work).await;
        let main = tips.get("main").expect("main tip").clone();
        publish_ref(&h.state, &h.app, "main", None, Some(&main))
            .await
            .expect("publish main");

        // Two writers build on the same tip; both CAS against it.
        work.write("g.txt", "a\n");
        let _a = work.commit("a").await;
        let tips_a = seed_objects(&bare, &work).await;
        let sha_a = tips_a.get("main").expect("a tip").clone();
        work.write("g.txt", "b\n");
        let _b = work.commit("b").await;
        let tips_b = seed_objects(&bare, &work).await;
        let sha_b = tips_b.get("main").expect("b tip").clone();
        assert_ne!(sha_a, sha_b);

        let (first, second) = tokio::join!(
            publish_ref(&h.state, &h.app, "main", Some(&main), Some(&sha_a)),
            publish_ref(&h.state, &h.app, "main", Some(&main), Some(&sha_b)),
        );
        let wins = [first.is_ok(), second.is_ok()];
        assert_eq!(
            wins.iter().filter(|w| **w).count(),
            1,
            "exactly one racing publish wins: {wins:?}"
        );
        let err = first.err().or(second.err()).expect("one loser");
        assert!(
            format!("{err:#}").contains("tip moved"),
            "the loser reads a conflict: {err:#}"
        );

        h.finish().await;
    }

    #[tokio::test]
    async fn web_commit_makes_a_root_commit_then_a_new_branch() {
        let h = Harness::new("webcommit").await;
        let actor = crate::git::git_identity::noreply(&h.state.config, "user_1", "Ada");
        // No mirror at all: the first browser commit creates one.
        let files = vec![text_file("README.md", "# hello\n")];
        let first = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "first",
            crate::deploy::web_commit::WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect("root commit");

        let bare = http_bare(&h.state.config, &h.app.slug);
        let refs_now = list_refs(&bare).await.expect("list");
        assert_eq!(refs_now.get("refs/heads/main"), Some(&first));
        let detail = commit_detail(&bare, &first).await.expect("detail");
        assert!(
            detail.commit.parents.is_empty(),
            "root commit has no parent"
        );
        assert_eq!(detail.commit.author_name, "Ada");
        assert_eq!(detail.commit.author_email, "user_1@users.noreply.localhost");

        // `require_pr`-style UI flow: commit to a new branch off main.
        let files = vec![text_file("feature.txt", "wip\n")];
        let second = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "on a branch",
            crate::deploy::web_commit::WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            Some("feature/x"),
            Some(&first),
            None,
        )
        .await
        .expect("branch commit");

        let refs_now = list_refs(&bare).await.expect("list");
        assert_eq!(
            refs_now.get("refs/heads/main"),
            Some(&first),
            "main untouched"
        );
        assert_eq!(refs_now.get("refs/heads/feature/x"), Some(&second));
        let detail = commit_detail(&bare, &second).await.expect("detail");
        assert_eq!(detail.commit.parents, vec![first.clone()]);
        assert_eq!(detail.files.len(), 1);
        assert_eq!(detail.files[0].status, GitFileStatus::Added);

        // The node carries both, so a fresh fetch sees both.
        let nodes = crate::source::mirror::node_refs(
            &h.state.config,
            "test-token",
            &h.app.id,
            "refs/heads/",
        )
        .await
        .expect("node refs");
        let names: Vec<&str> = nodes.iter().map(|(name, _)| name.as_str()).collect();
        assert!(names.contains(&"refs/heads/main"), "{names:?}");
        assert!(names.contains(&"refs/heads/feature/x"), "{names:?}");

        // A commit to an existing branch appends (and a stale `fromSha` does
        // not fight the CAS).
        let files = vec![text_file("feature.txt", "more\n")];
        let third = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "more",
            crate::deploy::web_commit::WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            Some("feature/x"),
            None,
            None,
        )
        .await
        .expect("append");
        let detail = commit_detail(&bare, &third).await.expect("detail");
        assert_eq!(detail.commit.parents, vec![second.clone()]);

        h.finish().await;
    }

    #[tokio::test]
    async fn web_commit_rejects_bad_input() {
        let h = Harness::new("webbad").await;
        let actor = crate::git::git_identity::noreply(&h.state.config, "user_1", "Ada");
        let files = vec![text_file("../escape", "x")];
        let err = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "bad",
            crate::deploy::web_commit::WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect_err("traversal");
        assert!(format!("{err:#}").contains("bad path"), "{err:#}");

        let files = vec![text_file("ok.txt", "x")];
        let err = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "bad branch",
            crate::deploy::web_commit::WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            Some("a..b"),
            None,
            None,
        )
        .await
        .expect_err("bad branch");
        assert!(format!("{err:#}").contains("invalid branch"), "{err:#}");
        h.finish().await;
    }

    /// A caller-chosen `fromSha`/`expectedTip` may not name a hidden
    /// namespace: the preview ref holds another collaborator's uncommitted
    /// snapshot, and a branch published from it would advertise it. A branch
    /// or sha still starts the branch and still works as the tip precondition.
    #[tokio::test]
    async fn web_commit_refuses_a_preview_base() {
        use crate::deploy::web_commit::WebChanges;
        let h = Harness::new("webref").await;
        let actor = crate::git::git_identity::noreply(&h.state.config, "user_1", "Ada");
        let root_files = vec![text_file("README.md", "# hello\n")];
        let main = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "root",
            WebChanges {
                files: &root_files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect("root commit");
        // A preview snapshot on top of main, as another user's workspace wrote.
        let preview = format!("{}user_2/feature", crate::git::git_http::PREVIEW_REF_PREFIX);
        h.seed_node(&http_bare(&h.state.config, &h.app.slug), &main, &preview)
            .await;
        let files = vec![text_file("feature.txt", "wip\n")];

        // `fromSha` naming the preview ref is refused before any object write.
        let err = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "leak",
            WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            Some("feature/leak"),
            Some(&preview),
            None,
        )
        .await
        .expect_err("preview base");
        assert!(format!("{err:#}").contains("invalid ref"), "{err:#}");
        let bare = http_bare(&h.state.config, &h.app.slug);
        let refs_now = list_refs(&bare).await.expect("list");
        assert!(
            !refs_now.contains_key("refs/heads/feature/leak"),
            "nothing was published"
        );

        // A branch or sha still starts a new branch.
        let mut from_main = String::new();
        for from in ["main", main.as_str()] {
            let name = format!("feature/from-{}", &from[..4.min(from.len())]);
            let sha = crate::deploy::web_commit::web_commit(
                &h.state,
                &h.app,
                &actor,
                "ok",
                WebChanges {
                    files: &files,
                    moves: &[],
                    edits: &[],
                    line_edits: &[],
                    inserts: &[],
                    patch: None,
                    deletes: &[],
                },
                Some(&name),
                Some(from),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("from {from:?}: {e:#}"));
            let detail = commit_detail(&bare, &sha).await.expect("detail");
            assert_eq!(detail.commit.parents, vec![main.clone()]);
            if from == "main" {
                from_main = sha;
            }
        }

        // `expectedTip` naming the preview ref is refused too.
        let err = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "tip",
            WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            Some("feature/tip"),
            None,
            Some(&preview),
        )
        .await
        .expect_err("preview tip");
        assert!(format!("{err:#}").contains("invalid ref"), "{err:#}");
        // The real tip still works on the branch it names.
        let sha = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "tip",
            WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            Some("feature/from-main"),
            None,
            Some(&from_main),
        )
        .await
        .expect("real tip");
        assert_ne!(sha, main);
        h.finish().await;
    }

    #[tokio::test]
    async fn web_commit_deletes_files_and_rejects_missing() {
        let h = Harness::new("webdelete").await;
        let actor = crate::git::git_identity::noreply(&h.state.config, "user_1", "Ada");
        let files = vec![
            text_file("keep.txt", "keep\n"),
            text_file("gone.txt", "gone\n"),
        ];
        let first = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "first",
            crate::deploy::web_commit::WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect("root commit");

        // One commit: delete a file and write another.
        let files = vec![text_file("added.txt", "added\n")];
        let deletes = vec!["gone.txt".to_string()];
        let second = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "delete gone",
            crate::deploy::web_commit::WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &deletes,
            },
            None,
            None,
            None,
        )
        .await
        .expect("delete commit");

        let bare = http_bare(&h.state.config, &h.app.slug);
        let detail = commit_detail(&bare, &second).await.expect("detail");
        assert_eq!(detail.commit.parents, vec![first.clone()]);
        let status = |path: &str| {
            detail
                .files
                .iter()
                .find(|f| f.path == path)
                .map(|f| f.status)
        };
        assert_eq!(status("gone.txt"), Some(GitFileStatus::Deleted));
        assert_eq!(status("added.txt"), Some(GitFileStatus::Added));

        // The new tree holds the written files and no longer the deleted one.
        let git_dir = format!("--git-dir={}", bare.display());
        let tree = exec::run_cmd(
            "git",
            &[
                git_dir.as_str(),
                "ls-tree",
                "-r",
                "--name-only",
                second.as_str(),
            ],
            None,
            &[],
            Duration::from_secs(15),
        )
        .await
        .expect("ls-tree");
        let names: Vec<&str> = tree.split_whitespace().collect();
        assert!(names.contains(&"keep.txt"), "{names:?}");
        assert!(names.contains(&"added.txt"), "{names:?}");
        assert!(!names.contains(&"gone.txt"), "{names:?}");

        // Deleting a path that is not a file in the base tree is refused.
        let deletes = vec!["missing.txt".to_string()];
        let err = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "bad delete",
            crate::deploy::web_commit::WebChanges {
                files: &[],
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &deletes,
            },
            None,
            None,
            None,
        )
        .await
        .expect_err("missing delete");
        assert!(
            format!("{err:#}").contains("missing.txt not found"),
            "{err:#}"
        );

        h.finish().await;
    }

    #[tokio::test]
    async fn web_commit_expected_tip_refuses_a_moved_branch() {
        // `commit_files`' compare-and-set: the commit lands only while the
        // branch is still at the tip the caller read; a tip another writer
        // moved is refused before any object is written, so the branch keeps
        // the commit that won.
        let h = Harness::new("webcas").await;
        let actor = crate::git::git_identity::noreply(&h.state.config, "user_1", "Ada");
        let files = vec![text_file("README.md", "# hello\n")];
        let first = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "root",
            crate::deploy::web_commit::WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect("root commit");

        let files = vec![text_file("b.txt", "b\n")];
        let second = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "on the tip",
            crate::deploy::web_commit::WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            Some(&first),
        )
        .await
        .expect("matched tip");

        let files = vec![text_file("c.txt", "c\n")];
        let err = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "stale tip",
            crate::deploy::web_commit::WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            Some(&first),
        )
        .await
        .expect_err("stale tip");

        assert!(format!("{err:#}").contains("tip moved"), "{err:#}");
        let bare = http_bare(&h.state.config, &h.app.slug);
        let refs_now = list_refs(&bare).await.expect("list");
        assert_eq!(refs_now.get("refs/heads/main"), Some(&second));

        h.finish().await;
    }

    /// One `GET /v1/edge/tls-ask?domain=` (public route) and its status.
    async fn ask_tls(router: &axum::Router, domain: &str) -> axum::http::StatusCode {
        let request = axum::http::Request::builder()
            .method("GET")
            .uri(format!("/v1/edge/tls-ask?domain={domain}"))
            .body(axum::body::Body::empty())
            .expect("build request");
        router
            .clone()
            .oneshot(request)
            .await
            .expect("dispatch")
            .status()
    }

    /// The raw `ls-tree` line for `path` in `tree` (empty when absent).
    async fn tree_line(bare: &std::path::Path, tree: &str, path: &str) -> String {
        exec::run_cmd(
            "git",
            &[
                &format!("--git-dir={}", bare.display()),
                "ls-tree",
                tree,
                "--",
                &format!(":(literal){}", path),
            ],
            None,
            &[],
            Duration::from_secs(15),
        )
        .await
        .unwrap_or_default()
    }

    #[tokio::test]
    async fn web_commit_moves_files() {
        let h = Harness::new("webmove").await;
        let actor = crate::git::git_identity::noreply(&h.state.config, "user_1", "Ada");
        let files = vec![
            text_file("keep.txt", "keep\n"),
            text_file("a.txt", "a\n"),
            text_file("b.txt", "b\n"),
        ];
        let first = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "first",
            crate::deploy::web_commit::WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect("root commit");

        let bare = http_bare(&h.state.config, &h.app.slug);
        let a_blob = tree_line(&bare, &first, "a.txt")
            .await
            .split_whitespace()
            .nth(2)
            .expect("a.txt blob")
            .to_string();
        let b_blob = tree_line(&bare, &first, "b.txt")
            .await
            .split_whitespace()
            .nth(2)
            .expect("b.txt blob")
            .to_string();

        // A move re-points the blob and drops the old path, without reading it.
        let moves = vec![crate::deploy::web_commit::WebMove {
            from: "a.txt".to_string(),
            to: "renamed.txt".to_string(),
        }];
        let second = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "move a",
            crate::deploy::web_commit::WebChanges {
                files: &[],
                moves: &moves,
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect("move commit");
        assert!(
            tree_line(&bare, &second, "a.txt").await.is_empty(),
            "a.txt still in the tree"
        );
        assert_eq!(
            tree_line(&bare, &second, "renamed.txt")
                .await
                .split_whitespace()
                .nth(2),
            Some(a_blob.as_str()),
            "moved blob sha"
        );

        // A write targeting a move's `to` wins (moved + edited).
        let moves = vec![crate::deploy::web_commit::WebMove {
            from: "b.txt".to_string(),
            to: "c.txt".to_string(),
        }];
        let files = vec![text_file("c.txt", "edited\n")];
        let third = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "move and edit",
            crate::deploy::web_commit::WebChanges {
                files: &files,
                moves: &moves,
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect("move+write commit");
        assert!(
            tree_line(&bare, &third, "b.txt").await.is_empty(),
            "b.txt still in the tree"
        );
        let tree = tree_line(&bare, &third, "c.txt").await;
        let c_sha = tree.split_whitespace().nth(2).expect("c.txt blob");
        assert_ne!(c_sha, b_blob.as_str(), "write replaced the moved blob");
        let content = exec::run_cmd(
            "git",
            &[
                &format!("--git-dir={}", bare.display()),
                "cat-file",
                "blob",
                c_sha,
            ],
            None,
            &[],
            Duration::from_secs(15),
        )
        .await
        .expect("cat-file");
        assert_eq!(content, "edited\n");

        // A swap works because each `to` is the other move's `from`.
        let renamed_sha = tree_line(&bare, &third, "renamed.txt")
            .await
            .split_whitespace()
            .nth(2)
            .expect("renamed.txt blob")
            .to_string();
        let moves = vec![
            crate::deploy::web_commit::WebMove {
                from: "renamed.txt".to_string(),
                to: "c.txt".to_string(),
            },
            crate::deploy::web_commit::WebMove {
                from: "c.txt".to_string(),
                to: "renamed.txt".to_string(),
            },
        ];
        let fourth = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "swap",
            crate::deploy::web_commit::WebChanges {
                files: &[],
                moves: &moves,
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect("swap commit");
        assert_eq!(
            tree_line(&bare, &fourth, "c.txt")
                .await
                .split_whitespace()
                .nth(2),
            Some(renamed_sha.as_str()),
            "c.txt got renamed.txt's blob"
        );
        assert_eq!(
            tree_line(&bare, &fourth, "renamed.txt")
                .await
                .split_whitespace()
                .nth(2),
            Some(c_sha),
            "renamed.txt got c.txt's blob"
        );

        // Moving onto a path this commit does not vacate is refused.
        let moves = vec![crate::deploy::web_commit::WebMove {
            from: "renamed.txt".to_string(),
            to: "keep.txt".to_string(),
        }];
        let err = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "bad move",
            crate::deploy::web_commit::WebChanges {
                files: &[],
                moves: &moves,
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect_err("move onto an existing path");
        assert!(
            format!("{err:#}").contains("keep.txt already exists"),
            "{err:#}"
        );

        h.finish().await;
    }

    #[tokio::test]
    async fn web_commit_uploaded_files() {
        use crate::deploy::web_commit::{WebChanges, WebContent, WebFile};

        let h = Harness::new("webupload").await;
        let actor = crate::git::git_identity::noreply(&h.state.config, "user_1", "Ada");
        // A PNG-ish payload: NUL and non-UTF-8 bytes must survive verbatim.
        let png: Vec<u8> = vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x49, 0xff, 0xfe, 0x00,
        ];
        let files = vec![
            WebFile {
                path: "logo.png".to_string(),
                content: WebContent::Bytes(png.clone()),
            },
            text_file("readme.md", "# hi\n"),
        ];
        let first = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "upload",
            WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect("upload commit");

        let bare = http_bare(&h.state.config, &h.app.slug);
        let blob = tree_line(&bare, &first, "logo.png")
            .await
            .split_whitespace()
            .nth(2)
            .expect("logo blob")
            .to_string();
        let git_dir = format!("--git-dir={}", bare.display());
        let bytes = exec::run_cmd_stdin(
            "git",
            &[git_dir.as_str(), "cat-file", "blob", blob.as_str()],
            &[],
            None,
            &[],
            Duration::from_secs(15),
        )
        .await
        .expect("cat-file");
        assert_eq!(bytes, png, "uploaded bytes round-trip exactly");
        assert!(
            tree_line(&bare, &first, "logo.png")
                .await
                .starts_with("100644"),
            "uploaded file mode"
        );

        // A NUL in a utf8 file is still refused.
        let files = vec![WebFile {
            path: "text.txt".to_string(),
            content: WebContent::Text("a\0b".to_string()),
        }];
        let err = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "nul",
            WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect_err("nul in text");
        assert!(format!("{err:#}").contains("looks binary"), "{err:#}");

        // An upload over the 10 MiB decoded per-file cap is refused.
        let files = vec![WebFile {
            path: "big.bin".to_string(),
            content: WebContent::Bytes(vec![0u8; 10 * 1024 * 1024 + 1]),
        }];
        let err = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "too big",
            WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect_err("oversized upload");
        assert!(
            format!("{err:#}").contains("big.bin exceeds 10 MB"),
            "{err:#}"
        );

        // Three files within the per-file cap but over the 25 MiB total are
        // refused too.
        let chunk = vec![0u8; 9 * 1024 * 1024];
        let files = vec![
            WebFile {
                path: "a.bin".to_string(),
                content: WebContent::Bytes(chunk.clone()),
            },
            WebFile {
                path: "b.bin".to_string(),
                content: WebContent::Bytes(chunk.clone()),
            },
            WebFile {
                path: "c.bin".to_string(),
                content: WebContent::Bytes(chunk),
            },
        ];
        let err = crate::deploy::web_commit::web_commit(
            &h.state,
            &h.app,
            &actor,
            "too big total",
            WebChanges {
                files: &files,
                moves: &[],
                edits: &[],
                line_edits: &[],
                inserts: &[],
                patch: None,
                deletes: &[],
            },
            None,
            None,
            None,
        )
        .await
        .expect_err("oversized total");
        assert!(
            format!("{err:#}").contains("commit exceeds 25 MB"),
            "{err:#}"
        );

        h.finish().await;
    }
    /// One REST call with an optional JSON body: the status and the raw body
    /// text (error answers are plain text, success answers JSON).
    async fn rest_call(
        router: &axum::Router,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> (axum::http::StatusCode, String) {
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer test-token");
        let payload = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                value.to_string()
            }
            None => String::new(),
        };
        let request = builder
            .body(axum::body::Body::from(payload))
            .expect("build request");
        let response = router.clone().oneshot(request).await.expect("dispatch");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// One successful call's JSON answer.
    async fn rest_json(
        router: &axum::Router,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> serde_json::Value {
        let (status, text) = rest_call(router, method, path, body).await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "{method} {path}: {text}"
        );
        serde_json::from_str(&text).expect("json body")
    }

    /// One successful GET.
    async fn rest(router: &axum::Router, path: &str) -> serde_json::Value {
        rest_json(router, "GET", path, None).await
    }

    /// A rejected call's status and the runner's message.
    async fn rest_error(
        router: &axum::Router,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> (u16, String) {
        let (status, text) = rest_call(router, method, path, body).await;
        (status.as_u16(), text)
    }

    /// The forge contract end to end against a real bare repo: every route
    /// answers its shape, and the rejections keep their statuses.
    #[tokio::test]
    async fn the_forge_serves_its_contract() {
        let h = Harness::new("forge").await;
        let app = h.app.clone();
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        work.write("f.txt", "base\n");
        let base = work.commit("base").await;
        work.branch("feature", &base).await;
        work.write("f.txt", "feature\n");
        let feature = work.commit("feature change").await;
        work.branch("main", &base).await;
        work.write("f.txt", "main\n");
        let main = work.commit("main change").await;
        let tips = seed_objects(&bare, &work).await;
        for (branch, sha) in &tips {
            publish_ref(&h.state, &app, branch, None, Some(sha.as_str()))
                .await
                .expect("publish");
        }

        let router = crate::api::router::router_for_tests(h.state.clone());
        let app_path = format!("/v1/apps/{}", app.id);

        let refs_out = rest(&router, &format!("{app_path}/git/refs")).await;
        assert_eq!(refs_out["defaultBranch"], "main");
        assert_eq!(refs_out["branches"][0]["name"], "main");
        let feature_row = refs_out["branches"]
            .as_array()
            .expect("branches")
            .iter()
            .find(|row| row["name"] == "feature")
            .expect("feature row");
        assert_eq!(feature_row["ahead"], 1);
        assert_eq!(feature_row["behind"], 1);

        let log_out = rest(&router, &format!("{app_path}/git/log?ref=feature&limit=1")).await;
        assert_eq!(log_out["commits"][0]["sha"], json!(feature));
        assert_eq!(log_out["nextSkip"], 1, "feature has two commits");
        let log_page2 = rest(
            &router,
            &format!("{app_path}/git/log?ref=feature&limit=1&skip=1"),
        )
        .await;
        assert_eq!(log_page2["commits"][0]["sha"], json!(base));
        assert_eq!(log_page2["nextSkip"], serde_json::Value::Null);

        let filtered = rest(&router, &format!("{app_path}/git/log?path=f.txt&skip=0")).await;
        assert_eq!(filtered["commits"].as_array().map(Vec::len), Some(2));

        let commit_out = rest(&router, &format!("{app_path}/git/commits/{feature}")).await;
        assert_eq!(commit_out["commit"]["sha"], json!(feature));
        assert_eq!(commit_out["files"][0]["status"], "modified");

        let compared = rest(
            &router,
            &format!("{app_path}/git/compare?base=main&head=feature"),
        )
        .await;
        assert_eq!(compared["mergeable"], false);
        assert_eq!(compared["conflicts"], json!(["f.txt"]));
        assert_eq!(compared["ahead"], 1);

        let created = rest_json(
            &router,
            "POST",
            &format!("{app_path}/git/branches"),
            Some(json!({ "name": "topic", "from": "main" })),
        )
        .await;
        assert_eq!(created["name"], "topic");
        assert_eq!(created["sha"], json!(main));
        // Creating it again is a conflict (the compare-and-swap refuses it).
        let (status, message) = rest_error(
            &router,
            "POST",
            &format!("{app_path}/git/branches"),
            Some(json!({ "name": "topic", "from": "main" })),
        )
        .await;
        assert_eq!(status, 409, "{message}");

        // `ref` on the source reads: the topic branch is tree-identical to main.
        let tree_out = rest(&router, &format!("{app_path}/tree?ref=topic")).await;
        assert_eq!(tree_out["sha"], json!(main));
        assert_eq!(
            tree_out["files"].as_array().map(Vec::len),
            Some(1),
            "topic tree"
        );
        let blob_out = rest(&router, &format!("{app_path}/blob/f.txt?ref=feature")).await;
        assert_eq!(blob_out["text"], "feature\n");

        // Unknown refs, malformed refs and protected branches map onto the
        // right statuses.
        let (status, message) =
            rest_error(&router, "GET", &format!("{app_path}/tree?ref=nope"), None).await;
        assert_eq!(status, 404, "{message}");
        assert!(message.contains("not found"), "{message}");
        let (status, message) = rest_error(
            &router,
            "GET",
            &format!("{app_path}/git/log?ref=a..b"),
            None,
        )
        .await;
        assert_eq!(status, 400, "{message}");
        assert!(message.contains("invalid ref"), "{message}");
        let (status, message) = rest_error(
            &router,
            "DELETE",
            &format!("{app_path}/git/branches/main"),
            None,
        )
        .await;
        assert_eq!(status, 400, "{message}");
        assert!(message.contains("default branch"), "{message}");
        let (status, message) = rest_error(
            &router,
            "DELETE",
            &format!("{app_path}/git/branches/ghost"),
            None,
        )
        .await;
        assert_eq!(status, 404, "{message}");

        let deleted = rest_json(
            &router,
            "DELETE",
            &format!("{app_path}/git/branches/topic"),
            None,
        )
        .await;
        assert_eq!(deleted["ok"], true);
        assert!(!list_refs(&bare)
            .await
            .expect("list")
            .contains_key("refs/heads/topic"));

        // `source.commit`: a branch commit and then a commit to main, both
        // attributed to the session actor.
        let committed = rest_json(
            &router,
            "POST",
            &format!("{app_path}/source/commit"),
            Some(json!({
                "actor": { "userId": "user_test", "name": "Test User" },
                "message": "from the api",
                "branch": "from-the-api",
                "fromSha": main,
                "files": [{ "path": "new.txt", "content": "hi\n" }],
            })),
        )
        .await;
        let branch_sha = committed["sha"].as_str().expect("sha").to_string();
        let refs_now = list_refs(&bare).await.expect("list");
        assert_eq!(refs_now.get("refs/heads/from-the-api"), Some(&branch_sha));
        assert_eq!(
            refs_now.get("refs/heads/main"),
            Some(&main),
            "main untouched"
        );
        let detail = commit_detail(&bare, &branch_sha).await.expect("detail");
        assert_eq!(detail.commit.parents, vec![main.clone()]);
        assert_eq!(
            detail.commit.author_email,
            "user_test@users.noreply.localhost"
        );

        let on_main = rest_json(
            &router,
            "POST",
            &format!("{app_path}/source/commit"),
            Some(json!({
                "actor": { "userId": "user_test", "name": "Test User" },
                "role": "admin",
                "message": "onto main",
                "files": [{ "path": "new.txt", "content": "there\n" }],
                "deletes": ["f.txt"],
            })),
        )
        .await;
        let main_sha = on_main["sha"].as_str().expect("sha").to_string();
        let refs_now = list_refs(&bare).await.expect("list");
        assert_eq!(refs_now.get("refs/heads/main"), Some(&main_sha));
        assert_ne!(main_sha, main);
        let main_detail = commit_detail(&bare, &main_sha).await.expect("detail");
        let deleted = main_detail
            .files
            .iter()
            .find(|f| f.path == "f.txt")
            .expect("f.txt in diff");
        assert_eq!(deleted.status, GitFileStatus::Deleted);

        // A base64 upload round-trips byte-exact through the API.
        let png: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff];
        let encoded = {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(&png)
        };
        let uploaded = rest_json(
            &router,
            "POST",
            &format!("{app_path}/source/commit"),
            Some(json!({
                "actor": { "userId": "user_test", "name": "Test User" },
                "role": "admin",
                "message": "upload",
                "files": [{ "path": "logo.png", "content": encoded, "encoding": "base64" }],
            })),
        )
        .await;
        let upload_sha = uploaded["sha"].as_str().expect("sha").to_string();
        let logo_blob = tree_line(&bare, &upload_sha, "logo.png")
            .await
            .split_whitespace()
            .nth(2)
            .expect("logo blob")
            .to_string();
        let git_dir = format!("--git-dir={}", bare.display());
        let bytes = exec::run_cmd_stdin(
            "git",
            &[git_dir.as_str(), "cat-file", "blob", logo_blob.as_str()],
            &[],
            None,
            &[],
            Duration::from_secs(15),
        )
        .await
        .expect("cat-file");
        assert_eq!(bytes, png, "uploaded bytes round-trip exactly");

        // Invalid base64 is a 400 naming the file.
        let (status, message) = rest_error(
            &router,
            "POST",
            &format!("{app_path}/source/commit"),
            Some(json!({
                "actor": { "userId": "user_test", "name": "Test User" },
                "role": "admin",
                "message": "bad upload",
                "files": [{ "path": "bad.bin", "content": "not base64!", "encoding": "base64" }],
            })),
        )
        .await;
        assert_eq!(status, 400, "{message}");
        assert!(message.contains("bad.bin is not valid base64"), "{message}");

        // A body above axum's 2 MiB default reaches the commit route.
        let big = json!({
            "actor": { "userId": "user_test", "name": "Test User" },
            "role": "admin",
                "message": "big upload",
            "files": [{
                "path": "big.bin",
                "content": "A".repeat(3 * 1024 * 1024),
                "encoding": "base64",
            }],
        })
        .to_string();
        let request = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/v1/apps/{}/source/commit", app.id))
            .header("authorization", "Bearer test-token")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(big))
            .expect("build request");
        let response = router.clone().oneshot(request).await.expect("dispatch");
        assert_eq!(response.status(), axum::http::StatusCode::OK);

        h.finish().await;
    }

    /// The runner-token gate runs ahead of the body limit: an unauthenticated
    /// body larger than the default 2 MiB is refused with 401, never buffered.
    #[tokio::test]
    async fn unauthenticated_bodies_are_refused_before_the_limit() {
        let h = Harness::new("bodyauth").await;
        let router = crate::api::router::router_for_tests(h.state.clone());
        let big = format!("{{\"pad\":\"{}\"}}", "x".repeat(2 * 1024 * 1024 + 16));
        for path in ["/v1/errors/ingest", "/v1/apps/anything/source/commit"] {
            let request = axum::http::Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(big.clone()))
                .expect("build request");
            let response = router.clone().oneshot(request).await.expect("dispatch");
            assert_eq!(
                response.status(),
                axum::http::StatusCode::UNAUTHORIZED,
                "{path}"
            );
        }
        h.finish().await;
    }

    /// The tree listing carries each blob's sha and mode (binary,
    /// executable, symlink included).
    #[tokio::test]
    async fn source_tree_carries_blob_sha_and_mode() {
        use std::os::unix::fs::PermissionsExt;

        let h = Harness::new("archive").await;
        let app = h.app.clone();
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        work.write("dir/file.txt", "hello\n");
        work.write("run.sh", "#!/bin/sh\n");
        std::fs::write(work.dir.join("bin.dat"), [0x00_u8, 0xff, 0x01, 0x80]).expect("binary");
        std::fs::set_permissions(
            work.dir.join("run.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        std::os::unix::fs::symlink("bin.dat", work.dir.join("link")).expect("symlink");
        let main = work.commit("initial").await;
        let tips = seed_objects(&bare, &work).await;
        for (branch, sha) in &tips {
            publish_ref(&h.state, &app, branch, None, Some(sha.as_str()))
                .await
                .expect("publish");
        }

        let router = crate::api::router::router_for_tests(h.state.clone());
        let tree = rest(&router, &format!("/v1/apps/{}/tree?ref=main", app.id)).await;
        assert_eq!(tree["sha"], json!(main));
        let entries = tree["files"].as_array().expect("files").clone();
        let entry = |path: &str| {
            entries
                .iter()
                .find(|f| f["path"] == path)
                .unwrap_or_else(|| panic!("{path} missing"))
                .clone()
        };
        assert_eq!(entry("run.sh")["mode"], "100755");
        assert_eq!(entry("link")["mode"], "120000");
        let binary = entry("bin.dat");
        assert_eq!(binary["mode"], "100644");
        assert_eq!(binary["size"], 4);
        let blob = git(&bare, &["rev-parse", &format!("{main}:bin.dat")])
            .await
            .trim()
            .to_string();
        assert_eq!(binary["sha"], json!(blob), "tree carries the blob id");

        h.finish().await;
    }

    /// The TLS ask mints nothing for the retired pod origin: its slug
    /// namespace is reserved and no app can own it.
    #[tokio::test]
    async fn tls_ask_admits_no_retired_pod_host() {
        let h = Harness::new("previewtls").await;
        let app = crate::db::create_app(
            &h.state.pool,
            &h.state.config,
            crate::db::NewApp {
                name: "previewtls-pod",
                slug: "previewtls-pod",
                user_id: "user_test",
                subdomain: "previewtls-pod.localhost",
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app");
        let router = crate::api::router::router_for_tests(h.state.clone());
        // A pod-shaped host names no live app and cannot become one.
        assert_eq!(
            ask_tls(&router, &format!("pod-{}.localhost", app.id)).await,
            axum::http::StatusCode::NOT_FOUND
        );
        assert_eq!(
            ask_tls(&router, "app-0.preview.ghost.localhost").await,
            axum::http::StatusCode::NOT_FOUND
        );
        h.finish().await;
    }

    #[test]
    fn preview_refs_are_not_readable() {
        // Source reads accept branches, tags and shas; the retired hidden
        // namespace stays unreachable by an explicit ref.
        assert!(valid_ref("main"));
        assert!(valid_ref("feature/x"));
        assert!(valid_ref("refs/heads/main"));
        assert!(valid_ref("refs/tags/v1"));
        assert!(valid_ref("0123456789abcdef0123456789abcdef01234567"));
        assert!(!valid_ref("refs/previews/user/feature"));
        assert!(!valid_ref("refs/pull/1/head"));
        assert!(!valid_ref("refs/"));
    }

    /// The retirement sweep removes every `refs/previews/*` ref from the
    /// platform node and the mirror, so a rehydrate cannot bring the hidden
    /// snapshots back.
    #[tokio::test]
    async fn retired_preview_refs_are_deleted_from_node_and_mirror() {
        let h = Harness::new("retiredrefs").await;
        let app = h.app.clone();
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        work.write("a.txt", "a\n");
        let sha = work.commit("one").await;
        let tips = seed_objects(&bare, &work).await;
        for (branch, sha) in &tips {
            publish_ref(&h.state, &app, branch, None, Some(sha.as_str()))
                .await
                .expect("publish");
        }
        // The old preview writer put the snapshot on a hidden ref; seed it
        // straight on the node (the runner no longer writes the namespace).
        h.seed_node(&bare, &sha, "refs/previews/user/wip").await;
        read_mirror_for_app(&h.state, &app)
            .await
            .expect("fetch the hidden ref down");
        assert!(
            !git(&bare, &["show-ref", "--verify", "refs/previews/user/wip"])
                .await
                .is_empty()
        );

        assert_eq!(
            delete_retired_refs(&h.state, &app.slug)
                .await
                .expect("sweep"),
            1
        );
        assert!(
            exec::run_cmd(
                "git",
                &[
                    &format!("--git-dir={}", bare.display()),
                    "show-ref",
                    "--verify",
                    "refs/previews/user/wip",
                ],
                None,
                &[],
                Duration::from_secs(15),
            )
            .await
            .is_err(),
            "the hidden ref is gone"
        );
        // A later branch push still records on a swept namespace.
        publish_ref(&h.state, &h.app, "next", None, Some(sha.as_str()))
            .await
            .expect("branch push after cleanup");
        assert_eq!(
            delete_retired_refs(&h.state, &app.slug)
                .await
                .expect("idempotent sweep"),
            0
        );
        h.finish().await;
    }

    /// Two runners can sweep the same install (a restart overlapping the old
    /// process). The loser of the CAS finds the ref already gone and reports
    /// success, not an error that would keep the install's marker unset.
    #[tokio::test]
    async fn concurrent_sweeps_tolerate_an_already_gone_ref() {
        let h = Harness::new("racesweep").await;
        let app = h.app.clone();
        let bare = h.mirror().await;
        let work = Work::new(&h.dir.join("scratch")).await;
        work.write("a.txt", "a\n");
        let sha = work.commit("one").await;
        let tips = seed_objects(&bare, &work).await;
        for (branch, sha) in &tips {
            publish_ref(&h.state, &app, branch, None, Some(sha.as_str()))
                .await
                .expect("publish");
        }
        h.seed_node(&bare, &sha, "refs/previews/user/wip").await;

        let (a, b) = tokio::join!(
            delete_retired_refs(&h.state, &app.slug),
            delete_retired_refs(&h.state, &app.slug),
        );
        let counts = [a.expect("first sweep"), b.expect("second sweep")];
        assert_eq!(
            counts.iter().sum::<usize>(),
            1,
            "exactly one sweep deletes the ref: {counts:?}"
        );
        assert_eq!(
            delete_retired_refs(&h.state, &app.slug)
                .await
                .expect("idempotent"),
            0
        );
        h.finish().await;
    }

    #[test]
    fn merge_tree_args_are_added_before_revisions() {
        assert_eq!(
            DiffTarget::Pair("a".into(), "b".into()).command(&["--numstat", "-z"]),
            vec!["diff-tree", "-r", "-M", "--numstat", "-z", "a", "b"]
        );
        assert_eq!(
            DiffTarget::Root("c".into()).command(&["-p"]),
            vec!["diff-tree", "-r", "-M", "-p", "--root", "c"]
        );
        assert_eq!(
            DiffTarget::Range("a...b".into()).command(&["--name-status", "-z"]),
            vec!["diff", "--name-status", "-z", "-M", "a...b"]
        );
        assert_eq!(
            DiffTarget::Dots2("a".into(), "b".into()).command(&["-p"]),
            vec!["diff", "-p", "-M", "a", "b"]
        );
    }

    /// A huge body is capped without splitting a codepoint: the cap lands on
    /// the last whole character before the byte limit.
    #[test]
    fn summary_body_caps_on_a_utf8_boundary() {
        assert_eq!(summary_body("\n\nshort body\n"), "short body");
        // One ASCII byte then two-byte characters: the 8 KiB cap falls inside
        // a codepoint, so the result stops one byte earlier.
        let mut raw = String::from("a");
        raw.push_str(&"é".repeat(MAX_SUMMARY_BODY));
        let capped = summary_body(&raw);
        assert_eq!(capped.len(), MAX_SUMMARY_BODY - 1);
        assert!(capped.ends_with('é'));
        assert!(raw.starts_with(&capped));
    }
}
