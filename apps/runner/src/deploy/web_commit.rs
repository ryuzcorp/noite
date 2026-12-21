//! Browser web-commit API: commit edited files without a worktree.
//!
//! The commit is built in the forge mirror (blobs via `hash-object`, tree via
//! a scratch index, `commit-tree`), then handed to [`forge::publish_ref`],
//! which compare-and-swaps against the platform node and pushes the objects
//! plus the ref update (the deploy notification travels through the platform
//! webhook when `main` moved). A root commit is allowed when the target
//! branch does not exist yet, so a browser commit works on a fresh empty
//! repository.
use std::collections::HashSet;
use std::time::Duration;

use anyhow::bail;
use base64::Engine;

use super::commit_ops;
use crate::git::forge::{self, infra, InvalidRef, RefConflict, DEFAULT_BRANCH};
use crate::git::git_http::list_refs;
use crate::git::git_identity::Identity;
use crate::host::exec;
use crate::models::App;
use crate::AppState;

/// Most files one browser commit may write, so a folder of uploads fits.
const MAX_COMMIT_WRITES: usize = 100;
/// Largest utf8 (text) file, as today.
const MAX_TEXT_BYTES: usize = 256 * 1024;
/// Largest base64 (uploaded) file, decoded.
const MAX_UPLOAD_BYTES: usize = 10 * 1024 * 1024;
/// Largest decoded total across one commit's writes.
const MAX_COMMIT_BYTES: usize = 25 * 1024 * 1024;
/// Request-body cap for the commit routes. Base64 inflates the 25 MiB decoded
/// total by 4/3 (~33.3 MiB), plus room for paths, moves and JSON keys. The
/// runner's axum `DefaultBodyLimit` uses it, so a max-size commit is never
/// refused at the runner.
pub const MAX_COMMIT_BODY_BYTES: usize = 40 * 1024 * 1024;

/// How a commit file's `content` is carried: `utf8` (or absent) is text,
/// `base64` is raw uploaded bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebEncoding {
    Utf8,
    Base64,
}

impl WebEncoding {
    /// Decode `content` as this encoding; `path` names the file in the error.
    pub fn decode(self, path: &str, content: &str) -> anyhow::Result<WebContent> {
        match self {
            Self::Utf8 => Ok(WebContent::Text(content.to_string())),
            Self::Base64 => base64::engine::general_purpose::STANDARD
                .decode(content)
                .map(WebContent::Bytes)
                .map_err(|_| anyhow::anyhow!("{path} is not valid base64")),
        }
    }
}

/// One browser-edited file's decoded content.
#[derive(Debug, Clone)]
pub enum WebContent {
    /// A `utf8` text file.
    Text(String),
    /// A `base64` upload: raw bytes, any content including NUL.
    Bytes(Vec<u8>),
}

/// One browser-edited file: validated path + decoded content.
#[derive(Debug, Clone)]
pub struct WebFile {
    pub path: String,
    pub content: WebContent,
}

/// One browser file move: the blob at `from` is re-pointed at `to`, so a move
/// never reads the content (untouched, binary and oversized files all move).
#[derive(Debug, Clone)]
pub struct WebMove {
    pub from: String,
    pub to: String,
}

/// A browser commit's changes: `files` are written (added or modified),
/// `moves` are re-pointed within the tree, and `deletes` are removed.
/// The edit ops (`edits`, `line_edits`, `inserts`, `patch`) apply
/// server-side against the base tree and land as full-file writes, patch
/// deletes and patch renames; a commit carrying `patch` carries nothing
/// else.
pub struct WebChanges<'a> {
    pub files: &'a [WebFile],
    pub moves: &'a [WebMove],
    pub deletes: &'a [String],
    pub edits: &'a [commit_ops::EditOp],
    pub line_edits: &'a [commit_ops::LineEditOp],
    pub inserts: &'a [commit_ops::InsertOp],
    pub patch: Option<&'a str>,
}

/// Reject worktree escapes, git internals and control characters (a newline
/// would split `update-index` input lines) before a path touches git.
fn validate_web_path(path: &str) -> anyhow::Result<()> {
    if path.is_empty()
        || path.len() > 512
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(|c| c.is_control())
    {
        bail!("bad path {}", path);
    }
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." || comp == ".git" {
            bail!("bad path {}", path);
        }
    }
    Ok(())
}

/// Commit browser edits as a branch commit without a worktree: the changes'
/// files are written (added or modified) and its deletes removed. `branch`
/// defaults to `main`; a branch that does not exist yet is created, from
/// `fromSha` when given, else from `main`, else as a root commit. Returns the
/// new commit sha.
///
/// `expected_tip` is the caller's compare-and-set precondition (an agent's
/// `commit_files`): the branch must still be at that commit — a ref or sha that
/// resolves to it — or the commit is refused with "tip moved" instead of
/// silently growing on top of a tip another writer moved. `None` keeps the
/// read-then-write behaviour a browser edit has always had.
#[allow(clippy::too_many_arguments)] // the commit surface: one call per field the body carries
pub async fn web_commit(
    state: &AppState,
    app: &App,
    actor: &Identity,
    message: &str,
    changes: WebChanges<'_>,
    branch: Option<&str>,
    from_sha: Option<&str>,
    expected_tip: Option<&str>,
) -> anyhow::Result<String> {
    commit_into(
        state,
        app,
        actor,
        message,
        changes,
        branch,
        from_sha,
        expected_tip,
    )
    .await
}

/// Which refs a commit may resolve its base and precondition against. The v1
/// browser flow resolves caller-side (reserved namespaces refused, shas only
/// when visible from a branch or tag); the API additionally understands
/// its own `refs/drafts/*` refs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolveScope {
    User,
    Api,
}

#[allow(clippy::too_many_arguments)] // the public surface shares one implementation
async fn commit_into(
    state: &AppState,
    app: &App,
    actor: &Identity,
    message: &str,
    changes: WebChanges<'_>,
    branch: Option<&str>,
    from_sha: Option<&str>,
    expected_tip: Option<&str>,
) -> anyhow::Result<String> {
    // A caller-supplied branch, never a full ref: `refs/…` would be stored as
    // `refs/heads/refs/…`, shadowing the runner's reserved namespaces. A branch
    // already stored under such a name stays readable, but no new commit grows it.
    let branch = branch.unwrap_or(DEFAULT_BRANCH);
    if !forge::valid_user_branch_name(branch) {
        bail!("invalid branch {branch:?}");
    }
    commit_inner(
        state,
        app,
        actor,
        message,
        changes,
        true,
        &format!("refs/heads/{branch}"),
        from_sha,
        expected_tip,
        None,
        &[],
        ResolveScope::User,
    )
    .await
}

/// Commit through the API onto any publishable ref (a branch or a draft
/// ref): `from_sha` starts a ref that does not exist yet (an existing ref
/// grows from its own tip; without either, `main`'s tip, else a root
/// commit), `expected_tip` is the compare-and-swap precondition (a moved ref
/// is refused with "tip moved" before any object lands), `copy_tree_from`
/// copies another commit's whole tree instead of applying `changes` (a
/// rollback in one commit; never mixed with changes, moves, deletes or blob
/// pins), and `expect_blobs` pins individual files to the blob id the caller
/// read (a stale file is refused with "blob conflict"). Returns the new
/// commit sha. Publishing follows the normal path (`publish_refname`):
/// moving `main` notifies the deploy pipeline, a draft move never deploys.
#[allow(clippy::too_many_arguments)] // the commit surface: one call per field the body carries
pub async fn commit_api_ref(
    state: &AppState,
    app: &App,
    actor: &Identity,
    message: &str,
    changes: WebChanges<'_>,
    include_closest: bool,
    refname: &str,
    from_sha: Option<&str>,
    expected_tip: Option<&str>,
    copy_tree_from: Option<&str>,
    expect_blobs: &[(String, String)],
) -> anyhow::Result<String> {
    if !forge::publishable_ref(refname) {
        return Err(InvalidRef::new(format!("invalid ref {refname:?}")).into());
    }
    commit_inner(
        state,
        app,
        actor,
        message,
        changes,
        include_closest,
        refname,
        from_sha,
        expected_tip,
        copy_tree_from,
        expect_blobs,
        ResolveScope::Api,
    )
    .await
}

/// A caller-supplied commit base (`parent`/`fromSha`/`copyTreeFrom`, or the
/// CAS `parent` on an existing ref) that does not resolve: the typed
/// refusal carries the base the caller named and the ref's current tip, so
/// the API can answer `unknown base` with both instead of a bare resolve
/// error. A reserved or malformed ref stays an `invalid ref` refusal with
/// no `current` attached: collapsing it into `unknown base` would turn the
/// refusal into a probe oracle for hidden namespaces.
fn unknown_base(
    base: &str,
    current: Option<&String>,
    err: anyhow::Error,
    disclose: bool,
) -> anyhow::Error {
    if err.downcast_ref::<InvalidRef>().is_some() {
        return err;
    }
    let current = current.cloned();
    let message = if disclose {
        format!("unknown base {base:?}; current tip is {current:?}")
    } else {
        // No read scope: the historical resolve error, byte for byte — the
        // tip stays out of both the message and `details`.
        format!("{err:#}")
    };
    anyhow::Error::new(UnknownBase {
        base: base.to_string(),
        current,
        disclose,
        message,
    })
}

/// Mark a failure from the commit build as infrastructure unless it is a
/// typed caller refusal (which the git/IO calls below never produce): the
/// commits error path downcasts the marker instead of parsing text, so IO
/// can never surface as a caller-facing 400.
fn mark_infra(e: anyhow::Error) -> anyhow::Error {
    if e.downcast_ref::<commit_ops::CommitRefusal>().is_some()
        || e.downcast_ref::<RefConflict>().is_some()
        || e.downcast_ref::<InvalidRef>().is_some()
    {
        return e;
    }
    infra(e)
}

/// An unresolvable caller-supplied base (`parent`/`fromSha`/`copyTreeFrom`,
/// or the CAS `parent` on an existing ref): the base the caller named and
/// the ref's current tip (`None` when the ref starts empty), with the read
/// gate applied. The rendered message names the tip only when `disclose`
/// is set — otherwise it repeats the historical resolve error verbatim —
/// and `details` omits `current` exactly then (`null` means the ref does
/// not exist). A deploy-only caller probing bases learns nothing beyond
/// what the old `ref … not found` refusal said.
#[derive(Debug, Clone)]
pub struct UnknownBase {
    /// The base the caller named.
    pub base: String,
    /// The ref's current tip (`None` when the ref starts empty).
    pub current: Option<String>,
    /// Whether the caller holds `project:read`: only then do the message
    /// and `details` name `current`.
    pub disclose: bool,
    /// The exact message to render.
    pub message: String,
}

impl std::fmt::Display for UnknownBase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for UnknownBase {}

/// `resolve_for` for one ref under `scope`.
async fn resolve_for(
    bare: &std::path::Path,
    scope: ResolveScope,
    reference: &str,
) -> anyhow::Result<String> {
    match scope {
        ResolveScope::User => forge::resolve_user_ref(bare, reference).await,
        ResolveScope::Api => forge::resolve_api_ref(bare, reference).await,
    }
}

/// The tip of one draft ref in the local read mirror, or `None` when the
/// ref is absent. `list_refs` covers only branches and tags (the Git
/// advertisement's scope), so only a validated draft ref is read here and a
/// branch keeps coming from `list_refs`.
///
/// `for-each-ref` exits 0 with empty output for a missing ref, so "absent" is
/// a real answer while a failed git run stays an error: folding the two
/// together would turn an append into the create-only CAS below and refuse
/// it as `tip_moved` even against the correct parent.
async fn draft_tip(bare: &std::path::Path, refname: &str) -> anyhow::Result<Option<String>> {
    debug_assert!(forge::is_draft_ref(refname));
    let out = forge::git_out(
        bare,
        &["for-each-ref", "--format=%(objectname) %(refname)", refname],
    )
    .await?;
    for line in out.lines() {
        let Some((sha, name)) = line.split_once(' ') else {
            continue;
        };
        if name.trim() == refname {
            return Ok(Some(sha.trim().to_lowercase()));
        }
    }
    Ok(None)
}

/// The shared commit path: validate, resolve the parent, check the
/// precondition and the blob pins, build the commit, publish with the same
/// CAS the check used so a racing writer cannot slip through.
#[allow(clippy::too_many_arguments)] // one implementation for both surfaces
async fn commit_inner(
    state: &AppState,
    app: &App,
    actor: &Identity,
    message: &str,
    changes: WebChanges<'_>,
    include_closest: bool,
    refname: &str,
    from_sha: Option<&str>,
    expected_tip: Option<&str>,
    copy_tree_from: Option<&str>,
    expect_blobs: &[(String, String)],
    scope: ResolveScope,
) -> anyhow::Result<String> {
    let WebChanges {
        files,
        moves,
        deletes,
        edits,
        line_edits,
        inserts,
        patch,
    } = changes;
    let ops_empty =
        edits.is_empty() && line_edits.is_empty() && inserts.is_empty() && patch.is_none();
    let copying = copy_tree_from.is_some();
    if copying && (!files.is_empty() || !moves.is_empty() || !deletes.is_empty() || !ops_empty) {
        bail!("a commit copying a tree carries no writes, moves, deletes or edit ops");
    }
    if copying && !expect_blobs.is_empty() {
        bail!("a commit copying a tree carries no blob pins");
    }
    if !copying && files.is_empty() && moves.is_empty() && deletes.is_empty() && ops_empty {
        bail!("commit needs at least one write, edit, line edit, insert, patch, move or delete");
    }
    let message = validate_inputs(
        actor, message, files, moves, deletes, edits, line_edits, inserts, patch,
    )?;
    let bare = forge::read_mirror(state, &app.slug)
        .await
        .map_err(mark_infra)?;
    let refs = list_refs(&bare).await.map_err(mark_infra)?;
    // The ref this commit moves, and the parent it grows from: an existing
    // ref grows from its own tip (fromSha/main/root on creation).
    //
    // `list_refs` indexes the Git advertisement's scope (branches and tags),
    // so a draft ref — hidden from that advertisement by design — is
    // never in it. Read a draft's tip straight from the same mirror instead:
    // missing must mean the ref really is absent, never that git failed, or
    // an append would degrade to a create-only CAS and be refused as
    // `tip_moved` even with the right parent.
    let draft_target = scope == ResolveScope::Api && forge::is_draft_ref(refname);
    let existing = if draft_target {
        draft_tip(&bare, refname).await.map_err(mark_infra)?
    } else {
        refs.get(refname).cloned()
    };
    let parent = match &existing {
        Some(sha) => Some(sha.clone()),
        None => match from_sha {
            Some(from) => Some(
                resolve_for(&bare, scope, from)
                    .await
                    .map_err(|e| unknown_base(from, existing.as_ref(), e, include_closest))?,
            ),
            None => refs.get(&format!("refs/heads/{DEFAULT_BRANCH}")).cloned(),
        },
    };
    // The caller's precondition, checked before any object is written: a tip
    // that moved since it read the ref is refused, and its commit never
    // lands. The publish below carries the same value, so the window between
    // this check and the ref write cannot let a racing push through either.
    // A draft target resolves its tip internally: the tip is usually a
    // draft-only sha no caller-side resolver would accept, and the equality
    // check below reveals nothing beyond the comparison itself.
    let expected_old = match expected_tip {
        // A ref that does not exist yet has no tip to compare: the caller
        // pinned the base with `parent`/`from_sha` instead, and the publish
        // below still carries `expected_old: None`, so a racing creator wins
        // the create-only CAS instead of us. The tip still resolves through
        // the caller scope first, so a hidden ref (a preview snapshot, a
        // seed ref) is refused as `invalid ref` instead of silently
        // accepted.
        Some(tip) if existing.is_none() => {
            if draft_target {
                forge::resolve_ref(&bare, tip)
                    .await
                    .map_err(|e| unknown_base(tip, existing.as_ref(), e, include_closest))?;
            } else {
                resolve_for(&bare, scope, tip)
                    .await
                    .map_err(|e| unknown_base(tip, existing.as_ref(), e, include_closest))?;
            }
            None
        }
        Some(tip) => {
            let tip_sha = if draft_target {
                forge::resolve_ref(&bare, tip)
                    .await
                    .map_err(|e| unknown_base(tip, existing.as_ref(), e, include_closest))?
            } else {
                resolve_for(&bare, scope, tip)
                    .await
                    .map_err(|e| unknown_base(tip, existing.as_ref(), e, include_closest))?
            };
            if existing.as_deref() != Some(tip_sha.as_str()) {
                return Err(commit_ops::CommitRefusal::TipMoved {
                    refname: refname.to_string(),
                    current: existing.clone(),
                    expected: tip_sha,
                }
                .into());
            }
            Some(tip_sha)
        }
        None => existing.clone(),
    };
    // Per-file pins, against the parent the commit will grow from: an absent
    // file and a changed blob both read as a conflict naming both sides, so
    // the caller re-reads and retries with the fresh blob.
    if !expect_blobs.is_empty() {
        let Some(parent) = parent.as_deref() else {
            bail!("blob pins need a base commit, but {refname} has none");
        };
        let git_dir = format!("--git-dir={}", bare.display());
        for (path, expected) in expect_blobs {
            validate_web_path(path)?;
            match tree_entry(&git_dir, parent, path).await? {
                Some(entry) if entry.kind == "blob" && entry.sha == *expected => {}
                Some(entry) => {
                    return Err(commit_ops::CommitRefusal::BlobConflict {
                        path: path.clone(),
                        expected: expected.clone(),
                        current: Some(entry.sha),
                    }
                    .into());
                }
                None => {
                    return Err(commit_ops::CommitRefusal::BlobConflict {
                        path: path.clone(),
                        expected: expected.clone(),
                        current: None,
                    }
                    .into());
                }
            }
        }
    }
    // Edit ops, applied server-side against the parent tree inside the same
    // CAS/collaborator guards as writes: exact edits, then line replaces
    // and inserts, then the patch. Op results land as full-file writes (and
    // patch deletes/renames); a rejected op fails the whole commit before
    // any object lands.
    let mut op_files: Vec<WebFile> = Vec::new();
    let mut op_moves: Vec<WebMove> = Vec::new();
    let mut op_deletes: Vec<String> = Vec::new();
    if !ops_empty {
        let git_dir = format!("--git-dir={}", bare.display());
        // The patch parses (and vets its paths) before any blob is read,
        // so a malformed patch fails before it can touch git.
        let planned = match patch {
            Some(patch) => Some(commit_ops::patch_plan(patch)?),
            None => None,
        };
        let content = commit_ops::content_paths(edits, line_edits, inserts, patch)?;
        for path in &content {
            validate_web_path(path)?;
        }
        if let Some((_, plan)) = &planned {
            for path in plan.need_blob.iter().chain(plan.need_absent.iter()) {
                validate_web_path(path)?;
            }
        }
        let mut base_texts = std::collections::HashMap::new();
        for path in &content {
            base_texts.insert(
                path.clone(),
                read_op_blob(&git_dir, parent.as_deref(), path).await?,
            );
        }
        let mut total: usize = files
            .iter()
            .map(|f| match &f.content {
                WebContent::Text(text) => text.len(),
                WebContent::Bytes(bytes) => bytes.len(),
            })
            .sum();
        let mut produced: Vec<(String, Vec<u8>)> = Vec::new();
        for (path, text) in commit_ops::apply_edits(&base_texts, edits, include_closest)? {
            commit_ops::push_text_result(&path, text, &mut produced, &mut total)?;
        }
        commit_ops::apply_line_ops(&base_texts, line_edits, inserts, &mut produced, &mut total)?;
        for (path, bytes) in produced {
            let text = String::from_utf8(bytes)
                .map_err(|_| anyhow::anyhow!("edit result for {path} is not UTF-8"))?;
            op_files.push(WebFile {
                path,
                content: WebContent::Text(text),
            });
        }
        if let Some((planned, plan)) = planned {
            apply_patch_ops(
                &git_dir,
                parent.as_deref(),
                &planned,
                &plan,
                &base_texts,
                &mut op_files,
                &mut op_deletes,
                &mut op_moves,
                &mut total,
            )
            .await?;
        }
    }
    let sha = match copy_tree_from {
        Some(src) => {
            let src_sha = resolve_for(&bare, scope, src)
                .await
                .map_err(|e| unknown_base(src, existing.as_ref(), e, include_closest))?;
            let tree = forge::git_out(&bare, &["rev-parse", &format!("{src_sha}^{{tree}}")])
                .await
                .map_err(mark_infra)?;
            commit_tree(&bare, parent.as_deref(), actor, message, tree.trim())
                .await
                .map_err(mark_infra)?
        }
        None => {
            let mut all_files: Vec<WebFile> = files.to_vec();
            all_files.extend(op_files);
            let mut all_moves: Vec<WebMove> = moves.to_vec();
            all_moves.extend(op_moves);
            let mut all_deletes: Vec<String> = deletes.to_vec();
            all_deletes.extend(op_deletes);
            build_commit(
                &bare,
                parent.as_deref(),
                actor,
                message,
                &all_files,
                &all_moves,
                &all_deletes,
            )
            .await
            .map_err(mark_infra)?
        }
    };
    forge::publish_refname(state, app, refname, expected_old.as_deref(), Some(&sha))
        .await
        .map_err(mark_infra)?;
    Ok(sha)
}

/// Load one base blob as UTF-8 text for the edit ops. The blob must fit in
/// the text cap (checked with `cat-file -s` before reading, so a huge blob
/// never lands in memory); a missing path, a non-blob entry and a root
/// commit all read as not-found, and a non-UTF-8 blob is refused — the same
/// errors the mirror engine reported client-side.
async fn read_op_blob(git_dir: &str, parent: Option<&str>, path: &str) -> anyhow::Result<String> {
    let not_found = || {
        anyhow::Error::new(commit_ops::CommitRefusal::FileNotFound {
            path: path.to_string(),
        })
    };
    let Some(parent) = parent else {
        return Err(not_found());
    };
    let entry = tree_entry(git_dir, parent, path)
        .await?
        .filter(|entry| entry.kind == "blob");
    let Some(entry) = entry else {
        return Err(not_found());
    };
    let size_out = exec::run_cmd(
        "git",
        &[git_dir, "cat-file", "-s", &entry.sha],
        None,
        &[],
        Duration::from_secs(15),
    )
    .await
    .map_err(mark_infra)?;
    let size: usize = size_out
        .trim()
        .parse()
        .map_err(|_| mark_infra(anyhow::anyhow!("bad blob size for {path}")))?;
    if size > commit_ops::MAX_TEXT_BYTES {
        bail!("{path} exceeds {} bytes", commit_ops::MAX_TEXT_BYTES);
    }
    let raw = exec::run_cmd_output(
        "git",
        &[git_dir, "cat-file", "-p", &entry.sha],
        None,
        &[],
        Duration::from_secs(30),
    )
    .await
    .map_err(mark_infra)?;
    if !raw.status.success() {
        return Err(not_found());
    }
    String::from_utf8(raw.stdout)
        .map_err(|_| anyhow::anyhow!("invalid edit in {path}: file is not UTF-8 text"))
}

/// Apply one parsed patch against the preloaded base texts, checking
/// existence against the parent tree first: adds and rename targets must
/// be absent, deletes and rename sources must be blobs, modifies read
/// their base text. Results accumulate locally and land atomically, so a
/// rejected hunk fails the whole commit and appends nothing.
#[allow(clippy::too_many_arguments)]
async fn apply_patch_ops(
    git_dir: &str,
    parent: Option<&str>,
    planned: &[commit_ops::PlannedFile],
    plan: &commit_ops::PatchPlan,
    base: &std::collections::HashMap<String, String>,
    files: &mut Vec<WebFile>,
    deletes: &mut Vec<String>,
    moves: &mut Vec<WebMove>,
    total: &mut usize,
) -> anyhow::Result<()> {
    use commit_ops::PatchKind;
    if parent.is_none() {
        let path = match &planned[0].kind {
            PatchKind::Add(p) | PatchKind::Delete(p) | PatchKind::Modify(p) => p.clone(),
            PatchKind::Rename { from, .. } => from.clone(),
        };
        return Err(commit_ops::CommitRefusal::FileNotFound { path }.into());
    }
    let parent = parent.unwrap_or_default();
    let mut is_blob = std::collections::HashMap::new();
    for path in plan.need_blob.iter().chain(plan.need_absent.iter()) {
        // Only blobs count: a tree or a missing path reads as absent, so a
        // patch add onto a directory collides and a patch delete of one
        // reports not-found, exactly like the mirror engine.
        let blob = tree_entry(git_dir, parent, path)
            .await?
            .is_some_and(|entry| entry.kind == "blob");
        is_blob.insert(path.clone(), blob);
    }
    for path in &plan.need_blob {
        if !is_blob.get(path).copied().unwrap_or(false) {
            return Err(commit_ops::CommitRefusal::FileNotFound { path: path.clone() }.into());
        }
    }
    for path in &plan.need_absent {
        if is_blob.get(path).copied().unwrap_or(false) {
            if planned
                .iter()
                .any(|p| matches!(&p.kind, PatchKind::Add(target) if target == path))
            {
                bail!("{path} already exists; a patch can only add new files");
            }
            bail!("{path} already exists");
        }
    }
    let mut new_files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut new_deletes: Vec<String> = Vec::new();
    let mut new_moves: Vec<commit_ops::MoveOp> = Vec::new();
    commit_ops::apply_patch_files(
        planned,
        base,
        &is_blob,
        &mut new_files,
        &mut new_deletes,
        &mut new_moves,
        total,
    )?;
    for (path, bytes) in new_files {
        let text = String::from_utf8(bytes)
            .map_err(|_| anyhow::anyhow!("edit result for {path} is not UTF-8"))?;
        files.push(WebFile {
            path,
            content: WebContent::Text(text),
        });
    }
    deletes.extend(new_deletes);
    for m in new_moves {
        moves.push(WebMove {
            from: m.from,
            to: m.to,
        });
    }
    Ok(())
}

/// Input validation both commit surfaces share: sizes, the message, the
/// actor, every path, and the move shape. Returns the trimmed message.
#[allow(clippy::too_many_arguments)]
fn validate_inputs<'m>(
    actor: &Identity,
    message: &'m str,
    files: &[WebFile],
    moves: &[WebMove],
    deletes: &[String],
    edits: &[commit_ops::EditOp],
    line_edits: &[commit_ops::LineEditOp],
    inserts: &[commit_ops::InsertOp],
    patch: Option<&str>,
) -> anyhow::Result<&'m str> {
    if files.len() > MAX_COMMIT_WRITES {
        bail!("commit exceeds {MAX_COMMIT_WRITES} writes");
    }
    if moves.len() > 1000 {
        bail!("commit exceeds 1000 moves");
    }
    if deletes.len() > 1000 {
        bail!("commit exceeds 1000 deletes");
    }
    let message = message.trim();
    if message.is_empty() || message.len() > 500 {
        bail!("commit needs a message (1-500 chars)");
    }
    if actor.email.is_empty() || actor.email.len() > 254 || !actor.email.contains('@') {
        bail!("commit needs an actor email");
    }
    let mut decoded = 0usize;
    for f in files {
        validate_web_path(&f.path)?;
        match &f.content {
            WebContent::Text(text) => {
                if text.len() > MAX_TEXT_BYTES {
                    bail!("{} exceeds 256 KB", f.path);
                }
                if text.as_bytes().contains(&0) {
                    bail!("{} looks binary", f.path);
                }
                decoded += text.len();
            }
            WebContent::Bytes(bytes) => {
                if bytes.len() > MAX_UPLOAD_BYTES {
                    bail!("{} exceeds 10 MB", f.path);
                }
                decoded += bytes.len();
            }
        }
    }
    if decoded > MAX_COMMIT_BYTES {
        bail!("commit exceeds 25 MB of files");
    }
    for path in deletes {
        validate_web_path(path)?;
        if files.iter().any(|f| f.path == *path) {
            bail!("{} is both written and deleted", path);
        }
    }
    // One path carries one write: a duplicate silently keeps the last
    // write, and the agent never learns the first was dropped.
    let mut seen_writes = HashSet::new();
    for f in files {
        if !seen_writes.insert(f.path.as_str()) {
            bail!(
                "{} is written more than once in one commit — a draft ships as one commit, so the rule spans every stage call: put the final content in one write, or ship/discard the draft and start over",
                f.path
            );
        }
    }
    // An op path is read from the base tree, so it is vetted before it
    // reaches git (the patch's own paths are vetted when the patch runs,
    // before any blob is read).
    for path in edits
        .iter()
        .map(|e| e.path.as_str())
        .chain(line_edits.iter().map(|e| e.path.as_str()))
        .chain(inserts.iter().map(|i| i.path.as_str()))
    {
        validate_web_path(path)?;
    }
    // A deleted path must not also be edited: the op applies against a
    // blob the commit then removes, and the delete would silently win.
    for path in deletes {
        if edits.iter().any(|e| e.path == *path)
            || line_edits.iter().any(|e| e.path == *path)
            || inserts.iter().any(|i| i.path == *path)
        {
            bail!(
                "{} is both written and deleted in one commit — a draft ships as one commit, so the rule spans every stage call: keep the write or the delete, not both; ship/discard the draft and start over",
                path
            );
        }
    }
    // Op shape (caps, single-file rules, patch mixing, move shape): the
    // same refusals the mirror engine produced client-side, in the same
    // order.
    let write_paths: HashSet<String> = files.iter().map(|f| f.path.clone()).collect();
    let op_moves: Vec<commit_ops::MoveOp> = moves
        .iter()
        .map(|m| commit_ops::MoveOp {
            from: m.from.clone(),
            to: m.to.clone(),
        })
        .collect();
    commit_ops::validate_op_shape(
        files.len(),
        edits,
        line_edits,
        inserts,
        patch,
        &write_paths,
        deletes,
        &op_moves,
    )?;
    validate_moves(moves, files, deletes)?;
    Ok(message)
}

/// A commit with an already-built tree (the copy-tree shape): the tree of
/// another commit, parented on the ref's current tip (or a root commit when
/// the ref starts empty).
async fn commit_tree(
    bare: &std::path::Path,
    parent: Option<&str>,
    actor: &Identity,
    message: &str,
    tree: &str,
) -> anyhow::Result<String> {
    let git_dir = format!("--git-dir={}", bare.display());
    let mut args = vec![git_dir.as_str(), "commit-tree", tree];
    if let Some(parent) = parent {
        args.push("-p");
        args.push(parent);
    }
    args.push("-m");
    args.push(message);
    let commit = exec::run_cmd(
        "git",
        &args,
        None,
        &[
            ("GIT_AUTHOR_NAME", &actor.name),
            ("GIT_AUTHOR_EMAIL", &actor.email),
            ("GIT_COMMITTER_NAME", &actor.name),
            ("GIT_COMMITTER_EMAIL", &actor.email),
        ],
        Duration::from_secs(30),
    )
    .await?;
    Ok(commit.trim().to_string())
}

/// Reject bad file moves before anything touches git: same path, duplicate
/// ends, and a `from` that is also written or deleted. The parent-tree checks
/// (a `from` must be a blob, a `to` must be free) happen in [`build_commit`].
fn validate_moves(moves: &[WebMove], files: &[WebFile], deletes: &[String]) -> anyhow::Result<()> {
    let mut froms = HashSet::new();
    let mut tos = HashSet::new();
    for m in moves {
        validate_web_path(&m.from)?;
        validate_web_path(&m.to)?;
        if m.from == m.to {
            bail!("invalid move: {} targets itself", m.from);
        }
        if !froms.insert(m.from.as_str()) {
            bail!("invalid move: {} is moved twice", m.from);
        }
        if !tos.insert(m.to.as_str()) {
            bail!("invalid move: {} is a target twice", m.to);
        }
        if deletes.contains(&m.from) {
            bail!("invalid move: {} is also deleted", m.from);
        }
        if files.iter().any(|f| f.path == m.from) {
            bail!("invalid move: {} is also written", m.from);
        }
    }
    Ok(())
}

/// `<mode> <kind> <sha>` of the entry at `path` in `tree`.
struct TreeEntry {
    mode: String,
    kind: String,
    sha: String,
}

/// The entry at `path` in `tree`, or `None` when the tree has none.
async fn tree_entry(git_dir: &str, tree: &str, path: &str) -> anyhow::Result<Option<TreeEntry>> {
    let listing = exec::run_cmd(
        "git",
        &[
            git_dir,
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
    .map_err(mark_infra)?;
    let mut fields = listing.split_whitespace();
    let Some(mode) = fields.next() else {
        return Ok(None);
    };
    Ok(Some(TreeEntry {
        mode: mode.to_string(),
        kind: fields.next().unwrap_or_default().to_string(),
        sha: fields.next().unwrap_or_default().to_string(),
    }))
}

/// [`tree_entry`] when `path` is a blob there, else an error naming the path.
async fn require_blob(git_dir: &str, tree: &str, path: &str) -> anyhow::Result<TreeEntry> {
    match tree_entry(git_dir, tree, path).await.map_err(infra)? {
        Some(entry) if entry.kind == "blob" => Ok(entry),
        _ => Err(commit_ops::CommitRefusal::FileNotFound {
            path: path.to_string(),
        }
        .into()),
    }
}

/// Tree + commit objects for the edited changes, in a scratch index so the
/// repository's own index (there is none) is never touched. Order: moves
/// (re-point blobs read from the parent tree), then writes, then deletes.
async fn build_commit(
    bare: &std::path::Path,
    parent: Option<&str>,
    actor: &Identity,
    message: &str,
    files: &[WebFile],
    moves: &[WebMove],
    deletes: &[String],
) -> anyhow::Result<String> {
    let git_dir = format!("--git-dir={}", bare.display());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let index =
        std::env::temp_dir().join(format!("noite-web-{}-{}.idx", std::process::id(), nanos));
    let index_str = index.to_string_lossy().to_string();
    let env_index = [("GIT_INDEX_FILE", index_str.as_str())];
    let result = async {
        // A root commit starts from an empty index (the scratch file does not
        // exist yet); any other commit starts from its parent's tree.
        if let Some(parent) = parent {
            exec::run_cmd(
                "git",
                &[git_dir.as_str(), "read-tree", parent],
                None,
                &env_index,
                Duration::from_secs(30),
            )
            .await?;
        }
        // Moves first: read every `from` blob from the parent tree (immutable),
        // then remove all `from`s and add all `to`s in one index update, so a
        // swap or a chain of moves lands on the right blobs.
        let mut removals = String::new();
        let mut additions = String::new();
        for m in moves {
            let Some(parent) = parent else {
                return Err(commit_ops::CommitRefusal::FileNotFound {
                    path: m.from.clone(),
                }
                .into());
            };
            let entry = require_blob(git_dir.as_str(), parent, &m.from).await?;
            // A `to` may only overwrite a path this commit already vacates:
            // another move's `from`, or a delete.
            let vacated = deletes.contains(&m.to) || moves.iter().any(|o| o.from == m.to);
            if !vacated && tree_entry(git_dir.as_str(), parent, &m.to).await?.is_some() {
                bail!("{} already exists", m.to);
            }
            removals.push_str(&format!("0 {}\t{}\0", "0".repeat(40), m.from));
            additions.push_str(&format!("{} {}\t{}\0", entry.mode, entry.sha, m.to));
        }
        if !moves.is_empty() {
            let info = format!("{removals}{additions}");
            exec::run_cmd_stdin(
                "git",
                &[git_dir.as_str(), "update-index", "-z", "--index-info"],
                info.as_bytes(),
                None,
                &env_index,
                Duration::from_secs(30),
            )
            .await?;
        }
        for f in files {
            // Only the executable bit survives a write (100755 stays, an
            // absent entry starts 100644): a PUT must never inherit 120000
            // (symlink) or 160000 (gitlink) from the entry it retargets, or
            // attacker bytes would land behind a link the reader follows.
            // `:(literal)` keeps glob chars in names from acting as pathspec.
            let mode = match parent {
                Some(parent) => {
                    let listing = exec::run_cmd(
                        "git",
                        &[
                            git_dir.as_str(),
                            "ls-tree",
                            parent,
                            "--",
                            &format!(":(literal){}", f.path),
                        ],
                        None,
                        &[],
                        Duration::from_secs(15),
                    )
                    .await
                    .unwrap_or_default();
                    match listing.split_whitespace().next() {
                        Some("100755") => "100755",
                        _ => "100644",
                    }
                    .to_string()
                }
                None => "100644".to_string(),
            };
            // Raw bytes, no filters: an upload's content is committed verbatim.
            let bytes: &[u8] = match &f.content {
                WebContent::Text(text) => text.as_bytes(),
                WebContent::Bytes(bytes) => bytes,
            };
            let blob = exec::run_cmd_stdin(
                "git",
                &[
                    git_dir.as_str(),
                    "hash-object",
                    "-w",
                    "--stdin",
                    "--no-filters",
                ],
                bytes,
                None,
                &[],
                Duration::from_secs(60),
            )
            .await?;
            let sha = String::from_utf8(blob)?.trim().to_string();
            exec::run_cmd(
                "git",
                &[
                    git_dir.as_str(),
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("{mode},{sha},{}", f.path),
                ],
                None,
                &env_index,
                Duration::from_secs(30),
            )
            .await?;
        }
        // Deletes last, so a moved-then-edited file is not removed after it
        // was written.
        for path in deletes {
            // Only a file in the parent's tree can be deleted; a folder is
            // deleted by naming every file under it, and a root commit has no
            // files to delete.
            let Some(parent) = parent else {
                return Err(commit_ops::CommitRefusal::FileNotFound { path: path.clone() }.into());
            };
            require_blob(git_dir.as_str(), parent, path).await?;
            // `--index-info` (mode 0) removes by name without stat'ing a work
            // tree: the mirror is bare, so `update-index <path>` is refused.
            let removal = format!("0 {}\t{path}\0", "0".repeat(40));
            exec::run_cmd_stdin(
                "git",
                &[git_dir.as_str(), "update-index", "-z", "--index-info"],
                removal.as_bytes(),
                None,
                &env_index,
                Duration::from_secs(30),
            )
            .await?;
        }
        let tree = exec::run_cmd(
            "git",
            &[git_dir.as_str(), "write-tree"],
            None,
            &env_index,
            Duration::from_secs(30),
        )
        .await?;
        let mut args = vec![git_dir.as_str(), "commit-tree", tree.trim()];
        if let Some(parent) = parent {
            args.push("-p");
            args.push(parent);
        }
        args.push("-m");
        args.push(message);
        let commit = exec::run_cmd(
            "git",
            &args,
            None,
            &[
                ("GIT_AUTHOR_NAME", &actor.name),
                ("GIT_AUTHOR_EMAIL", &actor.email),
                ("GIT_COMMITTER_NAME", &actor.name),
                ("GIT_COMMITTER_EMAIL", &actor.email),
            ],
            Duration::from_secs(30),
        )
        .await?;
        Ok::<_, anyhow::Error>(commit.trim().to_string())
    }
    .await;
    let _ = tokio::fs::remove_file(&index).await;
    result
}
