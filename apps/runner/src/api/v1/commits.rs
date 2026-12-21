//! Typed commits API (stack spec §4.6): server-side commits without a
//! client, draft refs, and the reads Outer needs so it can stop running its
//! own git server.
//!
//! Writes need `project:deploy` on the project, reads `project:read`
//! (archives are read-scoped too):
//!
//! - `POST /api/v1/projects/{id}/commits` — file changes (put, exact-match
//!   edit, line edit, insert, one unified-diff/Codex patch, delete, rename),
//!   a message, an author, the expected parent (compare-and-swap) and a target
//!   ref. `mode: "draft"` writes `refs/drafts/<id>` instead of a branch; a
//!   draft move publishes exactly like a push but never deploys production
//!   (no deploy target tracks it — see `drain_tip`). Per-file `expectBlob`
//!   pins pin files to the blob the caller read (409 `blob_conflict` on a
//!   stale file); `copyTreeFrom` copies another commit's whole tree (rollback
//!   in one call, never mixed with changes). Idempotent on `idempotencyKey`.
//! - `POST /api/v1/projects/{id}/promote` — fast-forward `main` to a draft's tip
//!   (the CAS'd publish moves the production ref through the normal deploy
//!   path) and delete the draft. A moved `main` is refused with 409.
//! - `DELETE /api/v1/projects/{id}/drafts/{draft_id}` — discard a draft. A live
//!   preview on it is torn down with the ref (the env teardown path).
//! - Reads: `tree`, `files/{*path}`, `search`, `history`, `commits/{sha}`,
//!   `diff`, and `archives` (zip bytes uploaded to the store, answered as a
//!   presigned URL valid one hour; needs `project:read`).
//!
//! Size limits mirror the browser commit surface (100 files, 256 KB text,
//! 10 MB per upload, 25 MB decoded per commit); search caps matches at 200
//! per call and archives refuse trees over 64 MiB. Search takes at most 20
//! `paths` patterns with at most 4 `**` segments each (consecutive `**`
//! collapse to one) under a 5 s filter budget. Commits and archives share a
//! per-principal-per-project budget (60/min each, 429 past it). Paths are validated before
//! they touch git (no `..`, no absolute paths, no `.git` segments, no
//! control characters); a PUT writes 100644 unless the entry it retargets
//! is 100755 (never 120000/160000), and deleting the app purges its archive
//! zips and idempotency rows with it.
//!
//! The MCP/HTTP shared functions below are the seam a future Noite MCP
//! reuses, so HTTP and MCP cannot disagree.

use std::time::Duration;

use axum::{
    extract::{DefaultBodyLimit, Path, Query, RawQuery, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api_error::ApiError;
use crate::authority::{Access, Scope};
use crate::models::{now_iso, App};
use crate::service::git::{Archive, ArchiveBody};
use crate::AppState;
use crate::{
    deploy::web_commit::UnknownBase,
    deploy::{commit_ops::CommitRefusal, source, web_commit},
    git::{
        forge,
        forge::{InfraError, RefConflict},
        git_http, git_identity,
    },
    host::exec,
};

/// Max `idempotencyKey` length, in bytes (project-create parity).
const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;
/// Max files one search fans out to (per-file `git grep` calls).
const MAX_SEARCH_FILES: usize = 100;
/// Max matches one search returns.
const MAX_SEARCH_MATCHES: usize = 200;
/// Default/max search matches.
const DEFAULT_SEARCH_LIMIT: usize = 50;
/// Max query length, in bytes.
const MAX_QUERY_BYTES: usize = 512;
/// Max context lines each side of a search match.
const MAX_SEARCH_CONTEXT: u8 = 5;
/// Max search path patterns per call (Outer parity).
const MAX_SEARCH_PATHS: usize = 20;
/// Max `**` segments one search path pattern may carry (after collapsing
/// consecutive runs, which match what one `**` matches). Bounds the filter
/// loop's backtracking so a hostile pattern is a 400, not a worker hang.
const MAX_GLOB_STARSTAR: usize = 4;
/// CPU budget for the whole `paths` filter pass of one search.
const MAX_GLOB_FILTER_TIME: Duration = Duration::from_secs(5);

fn require_project_read(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectRead, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden("project not visible to this grant"))
    }
}

fn require_project_deploy(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectDeploy, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden("grant cannot change this project"))
    }
}

/// Best-effort mutation audit: a failure to append never fails the mutation
/// itself, it only logs.
async fn audit_mutation(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project_id: &str,
    sha: Option<&str>,
    outcome: &str,
) {
    use crate::authority::audit::{write_audit, AuditEntry};
    let entry = AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: action.to_string(),
        project_id: Some(project_id.to_string()),
        target_id: None,
        sha: sha.map(str::to_string),
        scopes: access.scopes.clone(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = write_audit(pool, &entry).await {
        tracing::warn!(error = %format!("{e:#}"), action, "commits audit write failed");
    }
}

/// The forge's error vocabulary for reads and ref moves: an unknown
/// ref is a 404, a malformed one a 400, a lost compare-and-swap a coded 409
/// (`tip_moved`, so Outer retries against the fresh tip instead of
/// re-reading), a stale blob pin a coded 409 (`blob_conflict`).
fn forge_error(e: anyhow::Error) -> ApiError {
    let msg = format!("{e:#}");
    if msg.contains("tip moved") {
        return ApiError::conflict_code("tip_moved", msg);
    }
    if msg.contains("blob conflict") {
        return ApiError::conflict_code("blob_conflict", msg);
    }
    if msg.contains("not found") {
        return ApiError::not_found(msg);
    }
    ApiError::bad(msg)
}

/// The commits API's error vocabulary, as machine-stable codes the caller
/// (Outer, now without its own mirror engine) matches on: a lost
/// compare-and-swap is a coded 409 (`tip_moved`, so Outer retries against
/// the fresh tip instead of re-reading), a stale blob pin a coded 409
/// (`blob_conflict`, naming the expected and current blob), a missing base
/// file a coded 404 (`not_found`, naming the path), and every other refusal
/// — caps, shapes, edit mismatches, out-of-range lines, patch rejects — a
/// coded 400 (`invalid_argument`) carrying the full refusal text the agent
/// retries from. Refusals the engine reports as a typed value (a
/// [`CommitRefusal`] from the op engine, or the forge's `RefConflict`
/// from a lost publish) also render a machine-readable `details` object
/// built from that same value — never parsed from the message — so the
/// client never matches on prose. Infrastructure the engine marks at its
/// source answers a generic 500 with the chain in the operator log.
/// Codes without `details` keep rendering exactly as before.
/// One lost compare-and-swap, from either the pre-publish check or the
/// publish itself: the typed 409 the client retries against `current`
/// with, rendered from the same typed value as the message.
fn tip_moved_failure(
    refname: String,
    current: Option<String>,
    expected: Option<String>,
    message: String,
) -> CommitFailure {
    CommitFailure {
        api: ApiError::conflict_code("tip_moved", message),
        details: Some(Box::new(CommitErrorDetails::TipMoved {
            r#ref: refname,
            current,
            expected,
        })),
    }
}

/// The typed half of a server-side ref-move failure (promote, draft
/// delete): a lost CAS becomes `tip_moved` with `details`, infrastructure
/// a generic 500. Anything else is the route's to shape, each keeping its
/// historical plain error.
fn ref_move_failure(e: &anyhow::Error) -> Option<CommitFailure> {
    if let Some(conflict) = e.downcast_ref::<RefConflict>() {
        return Some(tip_moved_failure(
            conflict.name.clone(),
            conflict.actual.clone(),
            conflict.expected.clone(),
            conflict.to_string(),
        ));
    }
    if let Some(infra) = e.downcast_ref::<InfraError>() {
        return Some(ApiError::internal(infra.report()).into());
    }
    None
}

fn commit_error(e: anyhow::Error, can_read: bool) -> CommitFailure {
    if let Some(conflict) = e.downcast_ref::<RefConflict>() {
        return tip_moved_failure(
            conflict.name.clone(),
            conflict.actual.clone(),
            conflict.expected.clone(),
            conflict.to_string(),
        );
    }
    if let Some(infra) = e.downcast_ref::<InfraError>() {
        // IO, git spawn, object store, database: never the caller's fault.
        // The body stays generic; the full chain goes to the operator log.
        return ApiError::internal(infra.report()).into();
    }
    if let Some(unknown) = e.downcast_ref::<UnknownBase>() {
        // The tip rides along only for callers who could read it: without
        // `project:read`, `current` is omitted (`null` means the ref does
        // not exist).
        let details = CommitErrorDetails::UnknownBase {
            base: unknown.base.clone(),
            current: unknown.current.clone(),
        };
        return CommitFailure {
            api: ApiError::bad_code("invalid_argument", unknown.to_string()),
            details: Some(Box::new(details)),
        };
    }
    if let Some(refusal) = e.downcast_ref::<CommitRefusal>() {
        let message = refusal.to_string();
        let (api, details) = match refusal {
            CommitRefusal::TipMoved {
                refname,
                current,
                expected,
            } => {
                return tip_moved_failure(
                    refname.clone(),
                    current.clone(),
                    Some(expected.clone()),
                    message,
                );
            }
            CommitRefusal::BlobConflict {
                path,
                expected,
                current,
            } => (
                ApiError::conflict_code("blob_conflict", message),
                CommitErrorDetails::BlobConflict {
                    path: path.clone(),
                    expected: expected.clone(),
                    current: current.clone(),
                },
            ),
            CommitRefusal::EditMismatches { failures } => (
                ApiError::bad_code("invalid_argument", message),
                CommitErrorDetails::EditMismatches {
                    failures: failures
                        .iter()
                        .map(|f| EditFailureBody {
                            index: f.index,
                            path: f.path.clone(),
                            matches: f.matches,
                            closest: (can_read).then(|| f.closest.clone()).flatten().map(|c| {
                                ClosestWindowBody {
                                    start_line: c.start_line,
                                    end_line: c.end_line,
                                    text: c.text.clone(),
                                    whitespace_only: c.whitespace_only,
                                }
                            }),
                        })
                        .collect(),
                },
            ),
            CommitRefusal::LineRangeOutOfRange {
                path,
                start_line,
                end_line,
                total,
            } => (
                ApiError::bad_code("invalid_argument", message),
                CommitErrorDetails::LineRangeOutOfRange {
                    path: path.clone(),
                    start_line: *start_line,
                    end_line: *end_line,
                    total: *total,
                },
            ),
            CommitRefusal::InsertOutOfRange {
                path,
                after_line,
                total,
            } => (
                ApiError::bad_code("invalid_argument", message),
                CommitErrorDetails::InsertOutOfRange {
                    path: path.clone(),
                    after_line: *after_line,
                    total: *total,
                },
            ),
            CommitRefusal::OverlappingLines { path } => (
                ApiError::bad_code("invalid_argument", message),
                CommitErrorDetails::OverlappingLines { path: path.clone() },
            ),
            CommitRefusal::PatchReject { file, hunk, reason } => (
                ApiError::bad_code("invalid_argument", message),
                CommitErrorDetails::PatchReject {
                    file: file.clone(),
                    hunk: *hunk,
                    reason: reason.clone(),
                },
            ),
            CommitRefusal::FileNotFound { path } => (
                ApiError::not_found_code("not_found", message),
                CommitErrorDetails::FileNotFound { path: path.clone() },
            ),
        };
        return CommitFailure {
            api,
            details: Some(Box::new(details)),
        };
    }
    // Everything else the engine reports is caller input (caps, shapes, bad
    // patches, malformed refs): a plain coded 400 with the historical
    // message and no `details`. Infrastructure is marked at its source and
    // routed above, so it can never land here.
    ApiError::bad_code("invalid_argument", format!("{e:#}")).into()
}

/// One exact-match edit that failed, in request order: the index into the
/// request's `edits`, the match count, and — for zero matches the caller
/// could read — the closest file window.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct EditFailureBody {
    /// Index into the request's `edits` array (0-based).
    pub index: usize,
    /// Repo-relative path of the file the edit targeted.
    pub path: String,
    /// How many times `old` occurred in the base file.
    pub matches: usize,
    /// The best-matching window, for zero matches only. Absent without
    /// `project:read`: the message withholds it there too, so `details`
    /// never reveals more than the message does for the same caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closest: Option<ClosestWindowBody>,
}

/// The file window a zero-match edit most resembles: 1-based inclusive
/// line numbers with the window rendered as numbered text.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClosestWindowBody {
    /// First line of the window (1-based).
    pub start_line: u64,
    /// Last line shown (1-based, inclusive).
    pub end_line: u64,
    /// The window as `N│ line` text.
    pub text: String,
    /// The window matches `old` once whitespace is ignored: the fix is
    /// `line_edits`, not a retried exact edit.
    pub whitespace_only: bool,
}

/// Machine-readable facts for a commit-op refusal: the same typed value
/// the message renders, so the client retries from `details` instead of
/// parsing prose. `kind` distinguishes refusals that share the generic
/// `invalid_argument` code; fields are camelCase like the rest of v1.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommitErrorDetails {
    /// The ref moved since the caller read it: retry against `current`.
    #[serde(rename_all = "camelCase")]
    TipMoved {
        /// The ref the caller tried to move.
        r#ref: String,
        /// The ref's current tip (`None` when the ref still does not exist).
        current: Option<String>,
        /// The tip the caller expected (`None` on a create-only move whose
        /// ref already exists).
        expected: Option<String>,
    },
    /// A per-file blob pin went stale: re-read and retry with `current`
    /// (`None` means the file is now absent).
    #[serde(rename_all = "camelCase")]
    BlobConflict {
        path: String,
        expected: String,
        current: Option<String>,
    },
    /// Exact-match edits that failed, in request order, with the match
    /// count (and the closest window for zero matches) per edit.
    #[serde(rename_all = "camelCase")]
    EditMismatches { failures: Vec<EditFailureBody> },
    /// A line-range replacement past the end of the file.
    #[serde(rename_all = "camelCase")]
    LineRangeOutOfRange {
        path: String,
        start_line: u64,
        end_line: u64,
        total: u64,
    },
    /// An insertion past the end of the file.
    #[serde(rename_all = "camelCase")]
    InsertOutOfRange {
        path: String,
        after_line: u64,
        total: u64,
    },
    /// Two line edits on one file overlap (or an insert lands inside a
    /// replaced range).
    #[serde(rename_all = "camelCase")]
    OverlappingLines { path: String },
    /// One patch hunk did not apply.
    #[serde(rename_all = "camelCase")]
    PatchReject {
        file: String,
        hunk: usize,
        reason: String,
    },
    /// An op read a base file that is not there.
    #[serde(rename_all = "camelCase")]
    FileNotFound { path: String },
    /// A caller-supplied base (`parent`, `fromSha` or `copyTreeFrom`) does
    /// not resolve. `current` is the ref's tip: a string when known, `null`
    /// when the ref does not exist, and absent when the caller holds no
    /// `project:read` (withheld exactly as the message withholds it).
    #[serde(rename_all = "camelCase")]
    UnknownBase {
        base: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        current: Option<Option<String>>,
    },
}

/// The `{code, message}` shape a commit refusal renders (which the
/// transport edge passes through untouched), plus the optional
/// machine-readable `details` object for typed commit-op refusals.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommitErrorBody {
    /// The machine-stable code the caller matches on.
    pub code: String,
    /// The human refusal text, rendered from the same typed value.
    pub message: String,
    /// Machine-readable refusal facts, for typed commit-op refusals only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<CommitErrorDetails>,
}

/// The failure of a commit mutation: the coded [`ApiError`] the route
/// would have answered, plus — for commit-op refusals the engine reports
/// as a typed [`CommitRefusal`] — the machine-readable
/// [`CommitErrorDetails`] built from the same typed value. Renders
/// exactly like the `ApiError` when there are no `details`, and
/// `{code, message, details}` with them.
pub struct CommitFailure {
    api: ApiError,
    details: Option<Box<CommitErrorDetails>>,
}

impl From<ApiError> for CommitFailure {
    fn from(api: ApiError) -> Self {
        Self { api, details: None }
    }
}

impl CommitFailure {
    /// Whether the wrapped error is a coded conflict: a lost
    /// compare-and-swap converges to a concurrent winner instead of
    /// answering bare.
    fn is_conflict(&self) -> bool {
        matches!(self.api, ApiError::ConflictCode { .. })
    }
}

impl IntoResponse for CommitFailure {
    fn into_response(self) -> Response {
        let Some(details) = self.details else {
            return self.api.into_response();
        };
        // One body type for every detailed refusal, so the openapi schema
        // and the wire cannot diverge: `{code, message, details}`.
        let (status, body) = match self.api {
            ApiError::ConflictCode { code, message } => (
                StatusCode::CONFLICT,
                CommitErrorBody {
                    code,
                    message,
                    details: Some(*details),
                },
            ),
            ApiError::BadCode { code, message } => (
                StatusCode::BAD_REQUEST,
                CommitErrorBody {
                    code,
                    message,
                    details: Some(*details),
                },
            ),
            ApiError::NotFoundCode { code, message } => (
                StatusCode::NOT_FOUND,
                CommitErrorBody {
                    code,
                    message,
                    details: Some(*details),
                },
            ),
            api => return api.into_response(),
        };
        (status, Json(body)).into_response()
    }
}

/// One file write: exactly one of `content` (UTF-8) or `contentBase64` (raw
/// bytes).
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommitPut {
    /// Repo-relative path.
    pub path: String,
    /// UTF-8 content (exactly one of `content`, `contentBase64`).
    #[serde(default)]
    pub content: Option<String>,
    /// Raw bytes, base64-encoded (exactly one of `content`, `contentBase64`).
    #[serde(default)]
    pub content_base64: Option<String>,
    /// Per-file compare-and-swap: the blob id the file read reported. A
    /// stale blob fails the whole commit with 409 `blob_conflict`, naming
    /// the current blob; unrelated files never conflict.
    #[serde(default)]
    pub expect_blob: Option<String>,
}

/// One file rename: the blob at `from` is re-pointed at `to` without reading
/// it (untouched, binary and oversized files all move; a symlink keeps its
/// mode).
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommitRename {
    /// Existing path.
    pub from: String,
    /// New path.
    pub to: String,
}

/// One exact-match edit: `old` must occur exactly once in the file at the
/// base commit (at least once with `replaceAll`), and the replacement
/// applies server-side in request order.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommitEdit {
    /// Repo-relative path.
    pub path: String,
    /// Text to replace (must not be empty).
    pub old: String,
    /// Replacement text.
    pub new: String,
    /// Replace every occurrence instead of requiring exactly one.
    #[serde(default)]
    pub replace_all: bool,
    /// Per-file compare-and-swap: the blob id the file read reported. A
    /// stale blob fails the whole commit with 409 `blob_conflict`. Edits
    /// to one file must name the same blob.
    #[serde(default)]
    pub expect_blob: Option<String>,
}

/// One line-range replacement: lines are 1-based and match `read_files`
/// numbering; the range is inclusive, and an empty `new` deletes the lines.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommitLineEdit {
    /// Repo-relative path.
    pub path: String,
    /// First line to replace (1-based).
    pub start_line: u64,
    /// Last line to replace (inclusive, at least `startLine`).
    pub end_line: u64,
    /// Replacement text (its lines swap in for the range).
    pub new: String,
    /// Per-file compare-and-swap: the blob id the file read reported.
    #[serde(default)]
    pub expect_blob: Option<String>,
}

/// One insertion after a line: `afterLine` 0 is the top of the file,
/// `afterLine` N (the file's line count) appends.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommitInsert {
    /// Repo-relative path.
    pub path: String,
    /// Line to insert after (0-based anchor, 0 = top of file).
    pub after_line: u64,
    /// Text to insert (its lines).
    pub text: String,
    /// Per-file compare-and-swap: the blob id the file read reported.
    #[serde(default)]
    pub expect_blob: Option<String>,
}

/// The commit's author: Outer passes the agent identity through.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommitAuthor {
    /// Display name (1–100 chars; `<`, `>`, newlines stripped).
    pub name: String,
    /// Email (must contain `@`, at most 254 bytes).
    pub email: String,
}

/// `POST /api/v1/projects/{project_id}/commits` body.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateCommitBody {
    /// Commit message, 1–500 bytes.
    pub message: String,
    /// Who the commit is attributed to.
    pub author: CommitAuthor,
    /// Expected parent (compare-and-swap): the sha the target ref must still
    /// be at. A moved ref is refused with 409 `tip_moved`. Absent keeps
    /// read-then-write (the ref's current tip, or `main`'s tip for a new
    /// ref, or a root commit).
    #[serde(default)]
    pub parent: Option<String>,
    /// Target ref for `mode: "direct"` (default `refs/heads/main`; must be
    /// `refs/heads/<branch>`). Absent with `mode: "draft"`.
    #[serde(default)]
    pub r#ref: Option<String>,
    /// `"direct"` (default) or `"draft"`. Draft mode writes
    /// `refs/drafts/<draft>`; the `draft` id is required and `ref` refused.
    #[serde(default)]
    pub mode: Option<String>,
    /// Draft id for `mode: "draft"` (`[A-Za-z0-9._-]{1,64}`).
    #[serde(default)]
    pub draft: Option<String>,
    /// Copy another commit's whole tree instead of applying changes (rollback
    /// in one commit): the commit's tree, parented on the target's tip.
    /// Never mixed with puts, deletes, renames or blob pins.
    #[serde(default)]
    pub copy_tree_from: Option<String>,
    /// Full-file writes (new files or replacements).
    #[serde(default)]
    pub puts: Vec<CommitPut>,
    /// Exact-match edits, applied server-side against the base commit in
    /// request order. Counts toward the 100-file op cap with puts,
    /// line edits and inserts.
    #[serde(default)]
    pub edits: Vec<CommitEdit>,
    /// Line-range replacements, applied server-side after exact edits.
    /// A file may not mix exact edits with line edits/inserts in one
    /// commit.
    #[serde(default)]
    pub line_edits: Vec<CommitLineEdit>,
    /// After-line insertions, applied server-side with the line edits.
    #[serde(default)]
    pub inserts: Vec<CommitInsert>,
    /// One unified diff (or Codex `*** Begin Patch` block), applied
    /// server-side with exact context. A commit carrying a patch carries
    /// nothing else.
    #[serde(default)]
    pub patch: Option<String>,
    /// Paths to delete.
    #[serde(default)]
    pub deletes: Vec<String>,
    /// File renames.
    #[serde(default)]
    pub renames: Vec<CommitRename>,
    /// Idempotency key (at most 128 bytes): the same key + principal + body
    /// replays the first call's sha (`200`); the same key with a different
    /// body is a 409.
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// The created (or replayed) commit.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommitCreated {
    /// The new commit sha.
    pub sha: String,
    /// The ref it landed on (`refs/heads/main`, `refs/drafts/<id>`, …).
    #[serde(rename = "ref")]
    pub git_ref: String,
}

/// `POST /api/v1/projects/{project_id}/promote` body: move `main` to a draft's
/// tip through the normal deploy path.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PromoteBody {
    /// Draft id to promote (`refs/drafts/<draft>` must exist).
    pub draft: String,
    /// Expected `main` tip (compare-and-swap): a moved `main` is refused
    /// with 409 `tip_moved`. Absent keeps read-then-write.
    #[serde(default)]
    pub parent: Option<String>,
    /// Idempotency key (at most 128 bytes): replays the first call's sha.
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// The promotion outcome.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Promoted {
    /// The `main` tip after promotion (the draft's former tip).
    pub sha: String,
    /// Always `refs/heads/main`.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// Whether the draft ref was deleted after the move.
    pub draft_deleted: bool,
}

/// Lowercase hex encoding for idempotency body hashes (house style: the
/// bearer digest in `authority.rs` formats the same way).
fn hex_digest(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// `GET /api/v1/projects/{project_id}/tree` query.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct TreeQuery {
    /// Branch, tag, `refs/drafts/<id>` or sha (default: `main`'s tip).
    #[serde(default)]
    #[param(required = false)]
    pub r#ref: Option<String>,
    /// Only files under this directory.
    #[serde(default)]
    #[param(required = false)]
    pub prefix: Option<String>,
    /// Also report each blob's line count (`null` for binary files and
    /// anything over the 256 KiB text cap, and once the 16 MiB aggregate
    /// read budget is spent). Off by default, so the listing stays a single
    /// `ls-tree`; an asked-for listing reads eligible blobs through one
    /// `git cat-file --batch`.
    #[serde(default)]
    #[param(required = false)]
    pub lines: bool,
}

/// `GET /api/v1/projects/{project_id}/files/{path}` query. One file read takes
/// only `ref`; the tree-only `prefix`/`lines` keys stay accepted (unknown
/// query keys are ignored), so older callers keep working.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct FileQuery {
    /// Branch, tag, `refs/drafts/<id>` or sha (default: `main`'s tip).
    #[serde(default)]
    #[param(required = false)]
    pub r#ref: Option<String>,
}

/// `GET /api/v1/projects/{project_id}/history` query.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct HistoryQuery {
    /// Branch, tag, `refs/drafts/<id>` or sha (default: `main`'s tip).
    #[serde(default)]
    #[param(required = false)]
    pub r#ref: Option<String>,
    /// Only commits touching this path.
    #[serde(default)]
    #[param(required = false)]
    pub path: Option<String>,
    /// Commits to skip (the `nextSkip` cursor).
    #[serde(default)]
    #[param(required = false)]
    pub skip: Option<i64>,
    /// Max commits (default 50, at most 100).
    #[serde(default)]
    #[param(required = false)]
    pub limit: Option<i64>,
}

/// How `GET /api/v1/projects/{project_id}/diff` compares the two revisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DiffMode {
    /// `git diff merge-base...head`: what would merge (the default, so
    /// existing callers are unchanged).
    #[default]
    ThreeDot,
    /// `git diff base head`: the literal tree difference, reversed ranges
    /// included. The commits list is the literal `base..head` log;
    /// `ahead`/`behind`, `mergeBase` and the merge check still describe the
    /// pair relationship.
    TwoDot,
}

/// `GET /api/v1/projects/{project_id}/diff` query.
#[derive(Debug, Clone, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct DiffQuery {
    /// Base: branch, tag, `refs/drafts/<id>` or sha.
    pub base: String,
    /// Head: branch, tag, `refs/drafts/<id>` or sha.
    pub head: String,
    /// `three-dot` (default) or `two-dot` (the literal `git diff base head`).
    #[serde(default)]
    #[param(required = false)]
    pub mode: DiffMode,
}

/// `GET /api/v1/projects/{project_id}/search` query.
#[derive(Debug, Clone, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct SearchQuery {
    /// Branch, tag, `refs/drafts/<id>` or sha (default: `main`'s tip).
    #[serde(default)]
    #[param(required = false)]
    pub r#ref: Option<String>,
    /// Text to find (fixed string unless `regex`).
    pub query: String,
    /// Treat the query as an extended regular expression.
    #[serde(default)]
    #[param(required = false)]
    pub regex: Option<bool>,
    /// Only files matching these globs (`*`, `?`, `**`; a pattern without
    /// `/` matches the basename at any depth). At most 20. Repeated `paths`
    /// keys, one pattern per key. Parsed from the raw query (see
    /// [`search_paths`]): `serde_urlencoded` cannot fill a `Vec` — a single
    /// key is a scalar, not a sequence, and a repeated key is a duplicate
    /// field — so serde skips this and the handler fills it in.
    #[serde(skip)]
    #[param(required = false)]
    pub paths: Option<Vec<String>>,
    /// Surrounding lines per match, 0–5 (default 0).
    #[serde(default)]
    #[param(required = false)]
    pub context: Option<u8>,
    /// Match case-insensitively.
    #[serde(default)]
    #[param(required = false)]
    pub case_insensitive: Option<bool>,
    /// Match whole words only.
    #[serde(default)]
    #[param(required = false)]
    pub word: Option<bool>,
    /// Search generated files too (`node_modules/`, `dist/`, lockfiles, …).
    /// Skipped by default.
    #[serde(default)]
    #[param(required = false)]
    pub include_generated: Option<bool>,
    /// Max matches (default 50, at most 200).
    #[serde(default)]
    #[param(required = false)]
    pub limit: Option<usize>,
}

/// One search hit.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SearchMatch {
    /// Repo-relative path.
    pub path: String,
    /// 1-based line number.
    pub line: u64,
    /// The line's text.
    pub text: String,
    /// Surrounding context (`context: true`), not the match itself.
    pub context: bool,
}

/// A bounded code search.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
    /// The resolved ref that was searched.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// The searched commit sha.
    pub sha: String,
    /// Matches, in `git grep` order.
    pub matches: Vec<SearchMatch>,
    /// `true` when more matches or files exist past the cap.
    pub truncated: bool,
}

/// Validate one idempotency key shape (project-create parity: required
/// non-empty, at most 128 bytes when present).
/// Route table for this module. The parent merges it into the combined
/// `/api/v1` router under the scoped-grant middleware and its 64 KiB body limit,
/// so the large commit body rides the dedicated `commit_router` below.
pub fn router() -> Router<AppState> {
    use crate::api::v1::V1RouteExt;
    Router::new()
        .v1_route("/projects/{project_id}/promote", post(promote_handler))
        .v1_route(
            "/projects/{project_id}/drafts/{draft_id}",
            delete(delete_draft_handler),
        )
        .v1_route("/projects/{project_id}/tree", get(tree_handler))
        .v1_route("/projects/{project_id}/files/{*path}", get(file_handler))
        .v1_route("/projects/{project_id}/search", get(search_handler))
        .v1_route("/projects/{project_id}/history", get(history_handler))
        .v1_route("/projects/{project_id}/commits/{sha}", get(commit_handler))
        .v1_route("/projects/{project_id}/diff", get(diff_handler))
        .v1_route("/projects/{project_id}/archives", post(archive_handler))
}

/// The large-body commit route with the same middleware stack as `/api/v1`
/// (scoped grant, response policy, dashboard CORS + origin check) but a
/// 25 MiB-decoded body budget instead of the 64 KiB one. Mounted beside the
/// `/api/v1` router, never inside it.
pub fn commit_router(state: &AppState) -> Router<AppState> {
    use crate::api::v1::{check_origin, grant, response_policy, DashboardOrigins, V1RouteExt};
    let origins: DashboardOrigins = state.config.dashboard_origins.clone();
    Router::new()
        .v1_route(
            "/projects/{project_id}/commits",
            post(create_commit_handler),
        )
        .route_layer(middleware::from_fn_with_state(state.clone(), grant))
        .layer(DefaultBodyLimit::max(web_commit::MAX_COMMIT_BODY_BYTES))
        .layer(middleware::from_fn(response_policy))
        .layer(crate::api::v1::dashboard_cors(&origins))
        .layer(middleware::from_fn_with_state(origins, check_origin))
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        create_commit_handler,
        promote_handler,
        delete_draft_handler,
        tree_handler,
        file_handler,
        search_handler,
        history_handler,
        commit_handler,
        diff_handler,
        archive_handler
    ),
    components(schemas(
        CommitPut,
        CommitRename,
        CommitEdit,
        CommitLineEdit,
        CommitInsert,
        CommitAuthor,
        CreateCommitBody,
        CommitCreated,
        CommitErrorBody,
        CommitErrorDetails,
        EditFailureBody,
        ClosestWindowBody,
        PromoteBody,
        Promoted,
        source::TreeResponse,
        source::TreeEntry,
        DiffMode,
        forge::GitLog,
        forge::GitCommitSummary,
        forge::GitCommitDetail,
        forge::GitFileStat,
        forge::GitFileStatus,
        forge::GitCompare,
        SearchMatch,
        SearchResponse,
        source::BlobResponse,
        ArchiveBody,
        Archive
    ))
)]
pub(super) struct CommitsApi;

fn idem_key(key: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(key) = key.map(str::trim).filter(|k| !k.is_empty()) else {
        return Ok(None);
    };
    if key.len() > MAX_IDEMPOTENCY_KEY_LEN {
        return Err(ApiError::bad("idempotencyKey is at most 128 bytes"));
    }
    Ok(Some(key.to_string()))
}

/// The stable refusal when one idempotency key carries two different
/// requests: `code` is what clients match on.
fn idempotency_mismatch() -> ApiError {
    ApiError::conflict_code(
        "idempotency_key_mismatch",
        "idempotency key was already used for a different request",
    )
}

enum ReceiptOutcome {
    Absent,
    Replay(String),
    Mismatch,
}

/// Load the receipt one idempotency key names: absent (or stored for another
/// principal) replays only for the same principal asking for the same body.
async fn resolve_receipt(
    pool: &sqlx::SqlitePool,
    access: &Access,
    project_id: &str,
    idem_key: &str,
    body_hash: &str,
) -> Result<ReceiptOutcome, ApiError> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT sha, body_hash FROM commit_idempotency \
         WHERE project_id = ? AND idem_key = ? AND principal_id = ?",
    )
    .bind(project_id)
    .bind(idem_key)
    .bind(&access.principal_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    match row {
        None => Ok(ReceiptOutcome::Absent),
        Some((sha, stored)) if stored == body_hash => Ok(ReceiptOutcome::Replay(sha)),
        Some(_) => Ok(ReceiptOutcome::Mismatch),
    }
}

async fn record_receipt(
    pool: &sqlx::SqlitePool,
    access: &Access,
    project_id: &str,
    idem_key: &str,
    body_hash: &str,
    sha: &str,
) -> Result<bool, ApiError> {
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO commit_idempotency \
         (project_id, idem_key, principal_id, sha, body_hash, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(project_id)
    .bind(idem_key)
    .bind(&access.principal_id)
    .bind(sha)
    .bind(body_hash)
    .bind(now_iso())
    .execute(pool)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(inserted.rows_affected() == 1)
}

/// Hash the commit request body, so a reused key with a different body is a
/// 409 instead of a replay. Content bytes hash by value (reordered or
/// retargeted writes are a different request).
fn commit_body_hash(body: &CreateCommitBody, target: &str) -> String {
    let mut hasher = Sha256::new();
    // Counts ride as full little-endian u64s: a bare `as u8` would collide a
    // 256-put commit with an empty one (writes are capped at 100 today, but
    // the hash must not depend on that).
    hasher.update((body.puts.len() as u64).to_le_bytes());
    hasher.update(body.message.as_bytes());
    hasher.update([0]);
    hasher.update(target.as_bytes());
    hasher.update([0]);
    if let Some(parent) = body.parent.as_deref() {
        hasher.update(parent.as_bytes());
    }
    hasher.update([0]);
    if let Some(src) = body.copy_tree_from.as_deref() {
        hasher.update(src.as_bytes());
    }
    hasher.update([0]);
    for put in &body.puts {
        hasher.update(put.path.as_bytes());
        hasher.update([0]);
        match (&put.content, &put.content_base64) {
            (Some(text), _) => hasher.update(text.as_bytes()),
            (_, Some(b64)) => hasher.update(b64.as_bytes()),
            _ => {}
        }
        hasher.update([1]);
        if let Some(blob) = put.expect_blob.as_deref() {
            hasher.update(blob.as_bytes());
        }
        hasher.update([2]);
    }
    for edit in &body.edits {
        hasher.update(edit.path.as_bytes());
        hasher.update([0]);
        hasher.update(edit.old.as_bytes());
        hasher.update([5]);
        hasher.update(edit.new.as_bytes());
        hasher.update([5]);
        hasher.update([u8::from(edit.replace_all)]);
        if let Some(blob) = edit.expect_blob.as_deref() {
            hasher.update(blob.as_bytes());
        }
        hasher.update([6]);
    }
    for edit in &body.line_edits {
        hasher.update(edit.path.as_bytes());
        hasher.update([0]);
        hasher.update(edit.start_line.to_le_bytes());
        hasher.update(edit.end_line.to_le_bytes());
        hasher.update(edit.new.as_bytes());
        hasher.update([5]);
        if let Some(blob) = edit.expect_blob.as_deref() {
            hasher.update(blob.as_bytes());
        }
        hasher.update([7]);
    }
    for insert in &body.inserts {
        hasher.update(insert.path.as_bytes());
        hasher.update([0]);
        hasher.update(insert.after_line.to_le_bytes());
        hasher.update(insert.text.as_bytes());
        hasher.update([5]);
        if let Some(blob) = insert.expect_blob.as_deref() {
            hasher.update(blob.as_bytes());
        }
        hasher.update([8]);
    }
    if let Some(patch) = body.patch.as_deref() {
        hasher.update(patch.as_bytes());
        hasher.update([9]);
    }
    for delete in &body.deletes {
        hasher.update(delete.as_bytes());
        hasher.update([3]);
    }
    for rename in &body.renames {
        hasher.update(rename.from.as_bytes());
        hasher.update([0]);
        hasher.update(rename.to.as_bytes());
        hasher.update([4]);
    }
    hex_digest(&hasher.finalize())
}

fn validate_author(author: &CommitAuthor) -> Result<git_identity::Identity, ApiError> {
    let name: String = author
        .name
        .chars()
        .filter(|c| !matches!(c, '<' | '>' | '\n' | '\r'))
        .collect();
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(ApiError::bad("author.name must be 1-100 chars"));
    }
    let email = author.email.trim();
    if email.is_empty()
        || email.len() > 254
        || !email.contains('@')
        || email.chars().any(char::is_whitespace)
    {
        return Err(ApiError::bad("author.email must be a single address"));
    }
    Ok(git_identity::Identity {
        name: name.to_string(),
        email: email.to_string(),
    })
}

fn decode_put(put: &CommitPut) -> Result<web_commit::WebContent, ApiError> {
    match (&put.content, &put.content_base64) {
        (Some(_), Some(_)) => Err(ApiError::bad(format!(
            "{} carries both content and contentBase64 (exactly one)",
            put.path
        ))),
        (None, None) => Err(ApiError::bad(format!(
            "{} needs content or contentBase64",
            put.path
        ))),
        (Some(text), None) => Ok(web_commit::WebContent::Text(text.clone())),
        (None, Some(b64)) => {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map(web_commit::WebContent::Bytes)
                .map_err(|_| ApiError::bad(format!("bad base64 in {}", put.path)))
        }
    }
}

fn validate_blob_pin(pin: Option<&str>, path: &str) -> Result<Option<String>, ApiError> {
    let Some(pin) = pin.map(str::trim).filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    if pin.len() != 40 || !pin.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::bad(format!(
            "expectBlob in {path} must be a 40-char hex blob id"
        )));
    }
    Ok(Some(pin.to_lowercase()))
}

/// Record one op's `expect_blob` pin for the request's per-file
/// compare-and-swap. Every op kind edits one base blob per file, so pins
/// naming the same file must agree no matter which op kind carries them —
/// puts, edits, line edits and inserts alike. A second pin for the same
/// path is a 400, so a stale read on one op kind cannot hide behind a fresh
/// pin on another.
fn push_blob_pin(
    expect_blobs: &mut Vec<(String, String)>,
    path: &str,
    op: &str,
    pin: String,
) -> Result<(), ApiError> {
    match expect_blobs.iter().find(|(p, _)| p == path) {
        Some((_, seen)) if *seen != pin => Err(ApiError::bad(format!(
            "invalid {op} in {path}: ops on one file must name the same expect_blob"
        ))),
        Some(_) => Ok(()),
        None => {
            expect_blobs.push((path.to_string(), pin));
            Ok(())
        }
    }
}

/// MCP/HTTP shared mutation: commit file changes to a branch or a draft
/// ref. Needs `project:deploy` on the project. A lost compare-and-swap is a
/// coded 409; a repeated idempotency key returns the first call's sha.
pub async fn create_commit(
    state: &AppState,
    access: &Access,
    project: &str,
    body: CreateCommitBody,
) -> Result<(CommitCreated, bool), CommitFailure> {
    let project = project.trim();
    if let Err(limited) = crate::service::git::mutation_rate_limit(access, project) {
        audit_mutation(
            &state.pool,
            access,
            "commit.create",
            project,
            None,
            "denied",
        )
        .await;
        return Err(limited.into());
    }
    let app = crate::service::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_deploy,
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;

    // Target: `mode: "draft"` writes `refs/drafts/<draft>`; otherwise `ref`
    // (default `main`).
    let mode = body.mode.as_deref().map(str::trim).unwrap_or("direct");
    let target = match mode {
        "draft" => {
            if body.r#ref.is_some() {
                return Err(ApiError::bad("draft mode takes draft, not ref").into());
            }
            let Some(draft) = body
                .draft
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty())
            else {
                return Err(ApiError::bad("draft mode needs a draft id").into());
            };
            if !forge::valid_draft_id(draft) {
                return Err(ApiError::bad(format!("invalid draft id {draft:?}")).into());
            }
            forge::draft_refname(draft)
        }
        "direct" | "" => {
            if body.draft.is_some() {
                return Err(ApiError::bad("direct mode takes ref, not draft").into());
            }
            match body
                .r#ref
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
            {
                None => format!("refs/heads/{}", forge::DEFAULT_BRANCH),
                Some(r#ref) => {
                    if !forge::publishable_ref(r#ref) || forge::is_draft_ref(r#ref) {
                        return Err(ApiError::bad(format!("invalid ref {ref:?}")).into());
                    }
                    r#ref.to_string()
                }
            }
        }
        other => return Err(ApiError::bad(format!("invalid mode {other:?}")).into()),
    };

    let actor = validate_author(&body.author)?;
    let mut files = Vec::with_capacity(body.puts.len());
    let mut expect_blobs = Vec::new();
    for put in &body.puts {
        let content = decode_put(put)?;
        if let Some(pin) = validate_blob_pin(put.expect_blob.as_deref(), &put.path)? {
            push_blob_pin(&mut expect_blobs, &put.path, "put", pin)?;
        }
        files.push(web_commit::WebFile {
            path: put.path.clone(),
            content,
        });
    }
    // Edit ops: same-file pins must agree across every op kind (they all
    // edit one base blob), and every pin joins the per-file compare-and-swap
    // the commit checks before anything lands.
    let mut edits = Vec::with_capacity(body.edits.len());
    for edit in &body.edits {
        if let Some(pin) = validate_blob_pin(edit.expect_blob.as_deref(), &edit.path)? {
            push_blob_pin(&mut expect_blobs, &edit.path, "edit", pin)?;
        }
        edits.push(crate::deploy::commit_ops::EditOp {
            path: edit.path.clone(),
            old: edit.old.clone(),
            new: edit.new.clone(),
            replace_all: edit.replace_all,
        });
    }
    let mut line_edits = Vec::with_capacity(body.line_edits.len());
    for edit in &body.line_edits {
        if let Some(pin) = validate_blob_pin(edit.expect_blob.as_deref(), &edit.path)? {
            push_blob_pin(&mut expect_blobs, &edit.path, "line edit", pin)?;
        }
        line_edits.push(crate::deploy::commit_ops::LineEditOp {
            path: edit.path.clone(),
            start_line: edit.start_line,
            end_line: edit.end_line,
            new: edit.new.clone(),
        });
    }
    let mut inserts = Vec::with_capacity(body.inserts.len());
    for insert in &body.inserts {
        if let Some(pin) = validate_blob_pin(insert.expect_blob.as_deref(), &insert.path)? {
            push_blob_pin(&mut expect_blobs, &insert.path, "insert", pin)?;
        }
        inserts.push(crate::deploy::commit_ops::InsertOp {
            path: insert.path.clone(),
            after_line: insert.after_line,
            text: insert.text.clone(),
        });
    }
    let moves: Vec<web_commit::WebMove> = body
        .renames
        .iter()
        .map(|rename| web_commit::WebMove {
            from: rename.from.clone(),
            to: rename.to.clone(),
        })
        .collect();
    let copy_tree_from = body
        .copy_tree_from
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // The zero-match hint quotes file text: only callers who could read the
    // file get it (a deploy-only grant must not gain a read oracle through
    // crafted edits). Counts still report, since applying the edit itself
    // already answers whether `old` occurs.
    let include_closest = access.allows(Scope::ProjectRead, Some(&app.id), None);
    let key = idem_key(body.idempotency_key.as_deref())?;
    let body_hash = commit_body_hash(&body, &target);
    if let Some(key) = key.as_deref() {
        match resolve_receipt(&state.pool, access, &app.id, key, &body_hash).await? {
            ReceiptOutcome::Replay(sha) => {
                audit_mutation(
                    &state.pool,
                    access,
                    "commit.create",
                    &app.id,
                    Some(&sha),
                    "ok",
                )
                .await;
                return Ok((
                    CommitCreated {
                        sha,
                        git_ref: target,
                    },
                    false,
                ));
            }
            ReceiptOutcome::Mismatch => {
                audit_mutation(
                    &state.pool,
                    access,
                    "commit.create",
                    &app.id,
                    None,
                    "denied",
                )
                .await;
                return Err(idempotency_mismatch().into());
            }
            ReceiptOutcome::Absent => {}
        }
    }

    let sha = match web_commit::commit_api_ref(
        state,
        &app,
        &actor,
        &body.message,
        web_commit::WebChanges {
            files: &files,
            moves: &moves,
            deletes: &body.deletes,
            edits: &edits,
            line_edits: &line_edits,
            inserts: &inserts,
            patch: body.patch.as_deref(),
        },
        include_closest,
        &target,
        body.parent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        // `parent` doubles as the compare-and-swap precondition: callers
        // that read the tip then write pass it twice, like Outer's `base`.
        body.parent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        copy_tree_from,
        &expect_blobs,
    )
    .await
    {
        Ok(sha) => sha,
        Err(e) => {
            let api = commit_error(e, include_closest);
            // A concurrent retry with the same key may have won while this
            // call lost the CAS: converge to the winner instead of a bare
            // conflict — unless the key belongs to another request.
            if let Some(key) = key.as_deref() {
                if api.is_conflict() {
                    match resolve_receipt(&state.pool, access, &app.id, key, &body_hash).await? {
                        ReceiptOutcome::Replay(sha) => {
                            audit_mutation(
                                &state.pool,
                                access,
                                "commit.create",
                                &app.id,
                                Some(&sha),
                                "ok",
                            )
                            .await;
                            return Ok((
                                CommitCreated {
                                    sha,
                                    git_ref: target,
                                },
                                false,
                            ));
                        }
                        ReceiptOutcome::Mismatch => {
                            audit_mutation(
                                &state.pool,
                                access,
                                "commit.create",
                                &app.id,
                                None,
                                "denied",
                            )
                            .await;
                            return Err(idempotency_mismatch().into());
                        }
                        ReceiptOutcome::Absent => {}
                    }
                }
            }
            audit_mutation(
                &state.pool,
                access,
                "commit.create",
                &app.id,
                None,
                "failed",
            )
            .await;
            return Err(api);
        }
    };
    if let Some(key) = key.as_deref() {
        // A concurrent winner may have recorded first: converge to it (this
        // call's commit then dangles, moving no ref twice) or refuse when
        // the key belongs to another request.
        if !record_receipt(&state.pool, access, &app.id, key, &body_hash, &sha).await? {
            match resolve_receipt(&state.pool, access, &app.id, key, &body_hash).await? {
                ReceiptOutcome::Replay(winner) => {
                    audit_mutation(
                        &state.pool,
                        access,
                        "commit.create",
                        &app.id,
                        Some(&winner),
                        "ok",
                    )
                    .await;
                    return Ok((
                        CommitCreated {
                            sha: winner,
                            git_ref: target,
                        },
                        false,
                    ));
                }
                ReceiptOutcome::Mismatch => {
                    audit_mutation(
                        &state.pool,
                        access,
                        "commit.create",
                        &app.id,
                        None,
                        "denied",
                    )
                    .await;
                    return Err(idempotency_mismatch().into());
                }
                ReceiptOutcome::Absent => {}
            }
        }
    }
    audit_mutation(
        &state.pool,
        access,
        "commit.create",
        &app.id,
        Some(&sha),
        "ok",
    )
    .await;
    Ok((
        CommitCreated {
            sha,
            git_ref: target,
        },
        true,
    ))
}

/// MCP/HTTP shared mutation: fast-forward `main` to a draft's tip and delete
/// the draft. Needs `project:deploy` on the project. A draft that is not an
/// ancestor of `main`'s tip is refused with 409 (rebase the draft and retry);
/// a moved `main` is refused with 409 `tip_moved` unless `parent` names it.
pub async fn promote_draft(
    state: &AppState,
    access: &Access,
    project: &str,
    body: PromoteBody,
) -> Result<(Promoted, bool), CommitFailure> {
    let project = project.trim();
    let app = crate::service::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_deploy,
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    let draft = body.draft.trim();
    if !forge::valid_draft_id(draft) {
        return Err(ApiError::bad(format!("invalid draft id {draft:?}")).into());
    }
    let draft_ref = forge::draft_refname(draft);
    let main_ref = format!("refs/heads/{}", forge::DEFAULT_BRANCH);

    let key = idem_key(body.idempotency_key.as_deref())?;
    let mut hasher = Sha256::new();
    hasher.update(b"promote");
    hasher.update([0]);
    hasher.update(draft.as_bytes());
    hasher.update([0]);
    if let Some(parent) = body
        .parent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        hasher.update(parent.as_bytes());
    }
    let body_hash = hex_digest(&hasher.finalize());
    if let Some(key) = key.as_deref() {
        match resolve_receipt(&state.pool, access, &app.id, key, &body_hash).await? {
            ReceiptOutcome::Replay(sha) => {
                let deleted = !ref_exists(state, &app, &draft_ref).await?;
                audit_mutation(
                    &state.pool,
                    access,
                    "draft.promote",
                    &app.id,
                    Some(&sha),
                    "ok",
                )
                .await;
                return Ok((
                    Promoted {
                        sha,
                        git_ref: main_ref,
                        draft_deleted: deleted,
                    },
                    false,
                ));
            }
            ReceiptOutcome::Mismatch => {
                audit_mutation(
                    &state.pool,
                    access,
                    "draft.promote",
                    &app.id,
                    None,
                    "denied",
                )
                .await;
                return Err(idempotency_mismatch().into());
            }
            ReceiptOutcome::Absent => {}
        }
    }

    let bare = forge::read_mirror(state, &app.slug)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let draft_sha = forge::resolve_ref(&bare, &draft_ref)
        .await
        .map_err(|_| ApiError::not_found(format!("unknown draft {draft:?}")))?;
    let refs = git_http::list_refs(&bare)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let main_tip = refs.get(&main_ref).cloned();
    if main_tip.as_deref() == Some(draft_sha.as_str()) {
        // Already promoted (or the draft is the tip): just clean up.
        let draft_deleted = delete_ref(state, &app, &draft_ref, &draft_sha).await?;
        if let Some(key) = key.as_deref() {
            let _ = record_receipt(&state.pool, access, &app.id, key, &body_hash, &draft_sha).await;
        }
        audit_mutation(
            &state.pool,
            access,
            "draft.promote",
            &app.id,
            Some(&draft_sha),
            "ok",
        )
        .await;
        return Ok((
            Promoted {
                sha: draft_sha,
                git_ref: main_ref,
                draft_deleted,
            },
            true,
        ));
    }
    if let Some(parent) = body
        .parent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if main_tip.as_deref() != Some(parent) {
            audit_mutation(
                &state.pool,
                access,
                "draft.promote",
                &app.id,
                None,
                "denied",
            )
            .await;
            return Err(tip_moved_failure(
                main_ref.clone(),
                main_tip.clone(),
                Some(parent.to_string()),
                format!("main moved under this promotion: is {main_tip:?}, expected {parent}"),
            ));
        }
    }
    // Fast-forward only: the draft must descend from the current tip (or the
    // repo starts empty), so promotion never rewrites history.
    if let Some(tip) = main_tip.as_deref() {
        let base = forge::git_out(&bare, &["merge-base", tip, &draft_sha])
            .await
            .map(|out| out.trim().to_string())
            .unwrap_or_default();
        if base != tip {
            audit_mutation(
                &state.pool,
                access,
                "draft.promote",
                &app.id,
                None,
                "denied",
            )
            .await;
            return Err(ApiError::conflict(format!(
                "draft {draft:?} is not a fast-forward of main ({tip}..{draft_sha}): rebase the draft and retry"
            ))
            .into());
        }
    }
    forge::publish_refname(
        state,
        &app,
        &main_ref,
        main_tip.as_deref(),
        Some(&draft_sha),
    )
    .await
    .map_err(|e| ref_move_failure(&e).unwrap_or_else(|| ApiError::bad(format!("{e:#}")).into()))?;
    let draft_deleted = delete_ref(state, &app, &draft_ref, &draft_sha).await?;
    if let Some(key) = key.as_deref() {
        let _ = record_receipt(&state.pool, access, &app.id, key, &body_hash, &draft_sha).await;
    }
    audit_mutation(
        &state.pool,
        access,
        "draft.promote",
        &app.id,
        Some(&draft_sha),
        "ok",
    )
    .await;
    Ok((
        Promoted {
            sha: draft_sha,
            git_ref: main_ref,
            draft_deleted,
        },
        true,
    ))
}

async fn ref_exists(state: &AppState, app: &App, refname: &str) -> Result<bool, ApiError> {
    let bare = forge::read_mirror(state, &app.slug)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let refs = git_http::list_refs(&bare)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(refs.contains_key(refname))
}

/// Delete one ref with a CAS on its current sha. A missing ref is a 404; a
/// delete that loses its race is a 409 `tip_moved`.
async fn delete_ref(
    state: &AppState,
    app: &App,
    refname: &str,
    expected: &str,
) -> Result<bool, CommitFailure> {
    match forge::publish_refname(state, app, refname, Some(expected), None).await {
        Ok(()) => Ok(true),
        Err(e) => {
            Err(ref_move_failure(&e).unwrap_or_else(|| ApiError::internal(format!("{e:#}")).into()))
        }
    }
}

/// MCP/HTTP shared mutation: discard a draft ref. Needs `project:deploy` on
/// the project. Deleting a draft with a live preview tears the preview down
/// with the ref (the environment teardown path); production is untouched.
pub async fn delete_draft(
    state: &AppState,
    access: &Access,
    project: &str,
    draft: &str,
) -> Result<(), CommitFailure> {
    let project = project.trim();
    let app = crate::service::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_deploy,
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    let draft = draft.trim();
    if !forge::valid_draft_id(draft) {
        return Err(ApiError::bad(format!("invalid draft id {draft:?}")).into());
    }
    let draft_ref = forge::draft_refname(draft);
    let bare = forge::read_mirror(state, &app.slug)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let current = forge::resolve_ref(&bare, &draft_ref)
        .await
        .map_err(|_| ApiError::not_found(format!("unknown draft {draft:?}")))?;
    delete_ref(state, &app, &draft_ref, &current).await?;
    audit_mutation(
        &state.pool,
        access,
        "draft.delete",
        &app.id,
        Some(&current),
        "ok",
    )
    .await;
    Ok(())
}

/// MCP/HTTP shared read: one page of the tree at `ref` (default `main`'s
/// tip), optionally narrowed to a path prefix. Needs `project:read`.
pub async fn read_tree(
    state: &AppState,
    access: &Access,
    project: &str,
    query: &TreeQuery,
) -> Result<source::TreeResponse, ApiError> {
    let (app, bare) =
        crate::service::git::scoped_app_repo(state, access, project, require_project_read).await?;
    let _ = app;
    let sha = crate::service::git::resolve_read_ref(&bare, query.r#ref.as_deref()).await?;
    let prefix = query
        .prefix
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| p.trim_matches('/'));
    if let Some(prefix) = prefix {
        if !source::valid_path(prefix) {
            return Err(ApiError::bad(format!("invalid prefix {prefix:?}")));
        }
    }
    // The prefix narrows the listing before the opt-in line pass, so a
    // subdirectory request never counts the whole tree.
    source::list_tree(&bare, &sha, prefix, query.lines)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))
}

/// MCP/HTTP shared read: one file at `ref` (default `main`'s tip), with the
/// blob id for `expectBlob` pins. Needs `project:read`.
pub async fn read_file(
    state: &AppState,
    access: &Access,
    project: &str,
    path: &str,
    reference: Option<&str>,
) -> Result<source::BlobResponse, ApiError> {
    let (app, bare) =
        crate::service::git::scoped_app_repo(state, access, project, require_project_read).await?;
    let _ = app;
    let sha = crate::service::git::resolve_read_ref(&bare, reference).await?;
    if !source::valid_path(path) {
        return Err(ApiError::bad(format!("invalid path {path:?}")));
    }
    source::read_blob(&bare, &sha, path).await.map_err(|e| {
        let msg = format!("{e:#}");
        if msg.contains("not found") {
            ApiError::not_found(msg)
        } else if msg.contains("invalid path") {
            ApiError::bad(msg)
        } else {
            ApiError::internal(msg)
        }
    })
}

/// A `*`/`?`/`**` glob over repo paths. A pattern without `/` matches the
/// basename at any depth (Outer `search_code` parity); otherwise every
/// segment must match, with `**` spanning segments.
fn glob_match(pattern: &str, path: &str) -> bool {
    if !pattern.contains('/') {
        let base = path.rsplit('/').next().unwrap_or(path);
        return segment_match(pattern, base);
    }
    segment_list_match(&split(pattern), &split(path))
}

fn split(s: &str) -> Vec<&str> {
    s.split('/').collect()
}

/// Collapse consecutive `**` (they match exactly what one `**` matches) so
/// a hostile run of them cannot fan the matcher out combinatorially.
fn collapse_starstar<'a>(segments: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(segments.len());
    for seg in segments {
        if *seg == "**" && out.last() == Some(&"**") {
            continue;
        }
        out.push(*seg);
    }
    out
}

/// Validate one search path pattern before it reaches the filter loop:
/// shape (no escapes, no control characters, at most [`MAX_GLOB_STARSTAR`]
/// `**` segments). Returns the collapsed pattern (`**/**` matches what one
/// `**` matches), so the loop can match through [`glob_match`] and keep its
/// basename-at-any-depth rule for patterns without `/`.
fn validate_search_pattern(pattern: &str) -> Result<String, ApiError> {
    if pattern.is_empty()
        || pattern.len() > MAX_QUERY_BYTES
        || pattern.contains('\0')
        || pattern.chars().any(|c| c.is_control())
    {
        return Err(ApiError::bad(format!("invalid path pattern {pattern:?}")));
    }
    if pattern.split('/').any(|seg| seg == "..") || pattern.starts_with('/') {
        return Err(ApiError::bad(format!("invalid path pattern {pattern:?}")));
    }
    let collapsed = collapse_starstar(&split(pattern));
    if collapsed.iter().filter(|seg| **seg == "**").count() > MAX_GLOB_STARSTAR {
        return Err(ApiError::bad(format!(
            "path pattern has more than {MAX_GLOB_STARSTAR} `**` segments: {pattern:?}"
        )));
    }
    Ok(collapsed.join("/"))
}

fn segment_match(pattern: &str, text: &str) -> bool {
    let (mut px, mut tx) = (pattern.as_bytes(), text.as_bytes());
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while !tx.is_empty() {
        if !px.is_empty() && (px[0] == b'?' || px[0] == tx[0]) {
            px = &px[1..];
            tx = &tx[1..];
        } else if !px.is_empty() && px[0] == b'*' {
            star = Some(px.len());
            mark = tx.len();
            px = &px[1..];
        } else if let Some(s) = star {
            px = &pattern.as_bytes()[pattern.len() - s..];
            mark -= 1;
            tx = &text.as_bytes()[text.len() - mark..];
        } else {
            return false;
        }
    }
    while !px.is_empty() && px[0] == b'*' {
        px = &px[1..];
    }
    px.is_empty()
}

/// Segment-list glob match in linear time: the classic two-pointer `**`
/// backtrack (last `**` remembers how many path segments it has eaten, and
/// gives it one more on mismatch) instead of recursing over every skip.
/// Callers pass collapsed patterns (no consecutive `**`); one `**` still
/// backtracks at most once per path segment, so a hostile pattern can never
/// fan out combinatorially.
fn segment_list_match(pattern: &[&str], path: &[&str]) -> bool {
    let collapsed;
    let pattern = if pattern.windows(2).any(|w| w[0] == "**" && w[1] == "**") {
        collapsed = collapse_starstar(pattern);
        &collapsed
    } else {
        pattern
    };
    let (mut pi, mut si) = (0usize, 0usize);
    let (mut star, mut ss) = (None::<usize>, 0usize);
    while si < path.len() {
        if pi < pattern.len() && pattern[pi] == "**" {
            star = Some(pi);
            pi += 1;
            ss = si;
        } else if pi < pattern.len() && segment_match(pattern[pi], path[si]) {
            pi += 1;
            si += 1;
        } else if let Some(s) = star {
            ss += 1;
            if ss > path.len() {
                return false;
            }
            si = ss;
            pi = s + 1;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == "**" {
        pi += 1;
    }
    pi == pattern.len()
}

/// Generated paths a default search skips (Outer `search_code` parity):
/// build outputs, vendored trees, and lockfiles.
fn is_generated(path: &str) -> bool {
    const DIRS: &[&str] = &[
        "node_modules",
        "dist",
        "build",
        ".next",
        "out",
        "coverage",
        "target",
        "vendor",
        "__pycache__",
        ".venv",
        "venv",
    ];
    const LOCKFILES: &[&str] = &[
        "package-lock.json",
        "bun.lock",
        "bun.lockb",
        "yarn.lock",
        "pnpm-lock.yaml",
        "Cargo.lock",
        "Gemfile.lock",
        "composer.lock",
        "poetry.lock",
        "Pipfile.lock",
    ];
    if path.split('/').any(|seg| DIRS.contains(&seg)) {
        return true;
    }
    path.rsplit('/')
        .next()
        .is_some_and(|base| LOCKFILES.contains(&base))
}

/// Whether git accepts `pattern` as an extended regex. Git compiles patterns
/// before it opens any object, so a grep over the empty tree (built into
/// every repository) fails only for the pattern itself.
async fn regex_compiles(git_dir: &str, pattern: &str) -> Result<bool, ApiError> {
    const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let args = [git_dir, "grep", "-q", "-E", "-e", pattern, EMPTY_TREE, "--"];
    let out = exec::run_cmd_output("git", &args, None, &[], Duration::from_secs(30))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(out.status.code() == Some(1))
}

/// MCP/HTTP shared read: fixed-string (or extended-regex) search over one
/// revision's tracked files. Needs `project:read`. Binary files are skipped;
/// generated trees are skipped unless asked for.
pub async fn search_code(
    state: &AppState,
    access: &Access,
    project: &str,
    query: &SearchQuery,
) -> Result<SearchResponse, ApiError> {
    if query.query.is_empty() || query.query.len() > MAX_QUERY_BYTES {
        return Err(ApiError::bad("query must be 1-512 bytes"));
    }
    if query.query.contains('\n') || query.query.contains('\0') {
        return Err(ApiError::bad("query must be one line"));
    }
    let raw_patterns = query.paths.clone().unwrap_or_default();
    if raw_patterns.len() > MAX_SEARCH_PATHS {
        return Err(ApiError::bad(format!(
            "at most {MAX_SEARCH_PATHS} path patterns"
        )));
    }
    // Validated + collapsed (`**/**` matches what one `**` matches): the
    // filter loop below matches through `glob_match` (linear per file), and
    // the `**` cap keeps even a pathological-but-accepted pattern cheap.
    let mut globs: Vec<String> = Vec::with_capacity(raw_patterns.len());
    for pattern in &raw_patterns {
        globs.push(validate_search_pattern(pattern)?);
    }
    let context = query.context.unwrap_or(0).min(MAX_SEARCH_CONTEXT);
    let limit = query
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_MATCHES);
    let include_generated = query.include_generated.unwrap_or(false);

    let (app, bare) =
        crate::service::git::scoped_app_repo(state, access, project, require_project_read).await?;
    let _ = app;
    let sha = crate::service::git::resolve_read_ref(&bare, query.r#ref.as_deref()).await?;
    let git_dir = format!("--git-dir={}", bare.display());

    // Phase 1: the matching files (NUL-separated, unambiguous even for
    // newline/colon names).
    let mut list_args: Vec<&str> = vec![
        &git_dir,
        "grep",
        "-l",
        "-z",
        "-I",
        "--no-color",
        if query.regex.unwrap_or(false) {
            "-E"
        } else {
            "-F"
        },
    ];
    if query.case_insensitive.unwrap_or(false) {
        list_args.push("-i");
    }
    if query.word.unwrap_or(false) {
        list_args.push("-w");
    }
    list_args.extend(["-e", &query.query, &sha, "--"]);
    // `git grep` exits 1 when nothing matches: an empty result, not an
    // error. Any other failure (bad revision, missing objects) stays a 500.
    let list_out = exec::run_cmd_output("git", &list_args, None, &[], Duration::from_secs(30))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !list_out.status.success() && list_out.status.code() != Some(1) {
        if query.regex.unwrap_or(false) && !regex_compiles(&git_dir, &query.query).await? {
            return Err(ApiError::bad_code(
                "invalid_argument",
                "query is not a valid POSIX extended regular expression",
            ));
        }
        let err = String::from_utf8_lossy(&list_out.stderr);
        return Err(ApiError::internal(format!(
            "git grep exit {:?}: {err}",
            list_out.status.code()
        )));
    }
    let list = String::from_utf8_lossy(&list_out.stdout).into_owned();
    // Tree grep prefixes every file with the searched revision (`<sha>:<path>`,
    // even with `-l -z`); strip it so the glob filter and the per-file pass
    // below see repo-relative paths.
    let rev_prefix = format!("{sha}:");
    let mut files: Vec<&str> = list
        .split('\0')
        .filter(|f| !f.is_empty())
        .map(|f| f.strip_prefix(rev_prefix.as_str()).unwrap_or(f))
        .collect();
    files.sort();
    files.dedup();
    let mut truncated = false;
    let filter_started = std::time::Instant::now();
    let mut kept: Vec<&str> = Vec::new();
    for file in files {
        if !include_generated && is_generated(file) {
            continue;
        }
        if !globs.is_empty() {
            // CPU budget for the whole filter pass: `**` matching is linear
            // per file, but a huge tree times 20 pathological patterns still
            // must not pin a worker.
            if filter_started.elapsed() > MAX_GLOB_FILTER_TIME {
                return Err(ApiError::bad(
                    "path patterns too expensive for this tree; narrow `paths`",
                ));
            }
            if !globs.iter().any(|g| glob_match(g, file)) {
                continue;
            }
        }
        if kept.len() >= MAX_SEARCH_FILES {
            truncated = true;
            break;
        }
        kept.push(file);
    }

    // Phase 2: per-file matches (`-h` drops the filename, so `N:`/`N-`
    // parse unambiguously; `:(literal)` keeps glob chars literal).
    let mut matches = Vec::new();
    for file in kept {
        if matches.len() >= limit {
            truncated = true;
            break;
        }
        let mut args: Vec<String> = vec![
            git_dir.clone(),
            "grep".to_string(),
            "-n".to_string(),
            "-h".to_string(),
            "-I".to_string(),
            "--no-color".to_string(),
            (if query.regex.unwrap_or(false) {
                "-E"
            } else {
                "-F"
            })
            .to_string(),
        ];
        if query.case_insensitive.unwrap_or(false) {
            args.push("-i".to_string());
        }
        if query.word.unwrap_or(false) {
            args.push("-w".to_string());
        }
        if context > 0 {
            args.push("-C".to_string());
            args.push(context.to_string());
        }
        args.extend([
            "-e".to_string(),
            query.query.clone(),
            sha.clone(),
            "--".to_string(),
            format!(":(literal){file}"),
        ]);
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        // Exit 1 is "no matches in this file" (a file the phase-1 `-l` pass
        // listed can still show none, e.g. a binary `-I` skip or a race
        // with a concurrent commit); it contributes nothing, it never fails.
        let out = exec::run_cmd_output("git", &arg_refs, None, &[], Duration::from_secs(30))
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
        if !out.status.success() && out.status.code() != Some(1) {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(ApiError::internal(format!(
                "git grep exit {:?}: {err}",
                out.status.code()
            )));
        }
        let out = String::from_utf8_lossy(&out.stdout).into_owned();
        for record in out.lines() {
            if matches.len() >= limit {
                truncated = true;
                break;
            }
            if record == "--" || record.is_empty() {
                continue;
            }
            let digits = record.len()
                - record
                    .trim_start_matches(|c: char| c.is_ascii_digit())
                    .len();
            let (num, rest) = record.split_at(digits);
            let (is_context, text) = match rest.strip_prefix(':') {
                Some(text) => (false, text),
                None => match rest.strip_prefix('-') {
                    Some(text) => (true, text),
                    None => continue,
                },
            };
            let Ok(line) = num.parse::<u64>() else {
                continue;
            };
            matches.push(SearchMatch {
                path: file.to_string(),
                line,
                text: text.to_string(),
                context: is_context,
            });
        }
    }
    Ok(SearchResponse {
        git_ref: query
            .r#ref
            .clone()
            .unwrap_or_else(|| format!("refs/heads/{}", forge::DEFAULT_BRANCH)),
        sha,
        matches,
        truncated,
    })
}

/// MCP/HTTP shared read: one page of history at `ref` (default `main`'s
/// tip), optionally for a single path. Needs `project:read`.
pub async fn read_history(
    state: &AppState,
    access: &Access,
    project: &str,
    query: &HistoryQuery,
) -> Result<forge::GitLog, ApiError> {
    if let Some(path) = query
        .path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        if !source::valid_path(path) {
            return Err(ApiError::bad(format!("invalid path {path:?}")));
        }
    }
    let (app, bare) =
        crate::service::git::scoped_app_repo(state, access, project, require_project_read).await?;
    let _ = app;
    let sha = match query
        .r#ref
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        Some(reference) => forge::resolve_api_ref(&bare, reference)
            .await
            .map_err(forge_error)?,
        None => {
            let refs = git_http::list_refs(&bare)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            match refs.get(&format!("refs/heads/{}", forge::DEFAULT_BRANCH)) {
                Some(sha) => sha.clone(),
                // forge::log's empty-repo rule: an unborn `main` is an empty
                // page, never an error.
                None => {
                    return Ok(forge::GitLog {
                        commits: Vec::new(),
                        next_skip: None,
                    });
                }
            }
        }
    };
    forge::log_at(
        &bare,
        &sha,
        query
            .path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty()),
        query.skip.unwrap_or(0),
        query.limit,
    )
    .await
    .map_err(forge_error)
}

/// MCP/HTTP shared read: one commit's metadata, files and patch. Needs
/// `project:read`.
pub async fn read_commit(
    state: &AppState,
    access: &Access,
    project: &str,
    sha: &str,
) -> Result<forge::GitCommitDetail, ApiError> {
    let (app, bare) =
        crate::service::git::scoped_app_repo(state, access, project, require_project_read).await?;
    let _ = app;
    let resolved = forge::resolve_api_ref(&bare, sha.trim())
        .await
        .map_err(forge_error)?;
    forge::commit_detail_at(&bare, &resolved)
        .await
        .map_err(forge_error)
}

/// MCP/HTTP shared read: `base..head` plus whether a squash merge lands
/// clean. Needs `project:read`.
pub async fn read_diff(
    state: &AppState,
    access: &Access,
    project: &str,
    query: &DiffQuery,
) -> Result<forge::GitCompare, ApiError> {
    if query.base.trim().is_empty() || query.head.trim().is_empty() {
        return Err(ApiError::bad("base and head are required"));
    }
    let (_app, bare) =
        crate::service::git::scoped_app_repo(state, access, project, require_project_read).await?;
    let base_sha = forge::resolve_api_ref(&bare, query.base.trim())
        .await
        .map_err(forge_error)?;
    let head_sha = forge::resolve_api_ref(&bare, query.head.trim())
        .await
        .map_err(forge_error)?;
    forge::compare_shas(
        &bare,
        query.base.trim(),
        &base_sha,
        query.head.trim(),
        &head_sha,
        query.mode == DiffMode::TwoDot,
    )
    .await
    .map_err(forge_error)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/commits",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = CreateCommitBody,
    responses(
        (status = 201, description = "The created commit", body = CommitCreated),
        (status = 200, description = "The commit the idempotency key already created", body = CommitCreated),
        (status = 400, description = "Coded `invalid_argument` with the refusal detail the caller retries from, plus a machine-readable `details` object (`kind` plus the refusal facts)", body = CommitErrorBody),
        (status = 404, description = "Coded `not_found` naming the missing base file, plus a machine-readable `details` object", body = CommitErrorBody),
        (status = 409, description = "Coded `tip_moved`, `blob_conflict` or `idempotency_key_mismatch` (`details` on the first two)", body = CommitErrorBody),
        (status = 429, description = "Per-principal-per-project mutation budget spent; retry after `Retry-After`")
    ),
    security(("grant" = []))
)]
async fn create_commit_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<CreateCommitBody>,
) -> Result<Response, CommitFailure> {
    let (created, is_new) = create_commit(&state, &access, &project_id, body).await?;
    if is_new {
        Ok((StatusCode::CREATED, Json(created)).into_response())
    } else {
        Ok(Json(created).into_response())
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/promote",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = PromoteBody,
    responses(
        (status = 200, description = "The promotion outcome", body = Promoted),
        (status = 409, description = "Coded `tip_moved` with a machine-readable `details` object when `main` moved", body = CommitErrorBody)
    ),
    security(("grant" = []))
)]
async fn promote_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<PromoteBody>,
) -> Result<Json<Promoted>, CommitFailure> {
    promote_draft(&state, &access, &project_id, body)
        .await
        .map(|(promoted, _)| Json(promoted))
}

#[utoipa::path(
    delete,
    path = "/api/v1/projects/{project_id}/drafts/{draft_id}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("draft_id" = String, Path, description = "Draft id")
    ),
    responses((status = 204, description = "The draft is discarded")),
    security(("grant" = []))
)]
async fn delete_draft_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, draft_id)): Path<(String, String)>,
) -> Result<Response, CommitFailure> {
    delete_draft(&state, &access, &project_id, &draft_id).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/tree",
    params(
        ("project_id" = String, Path, description = "Project id"),
        TreeQuery
    ),
    responses((status = 200, description = "The tree listing", body = source::TreeResponse)),
    security(("grant" = []))
)]
async fn tree_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<TreeQuery>,
) -> Result<Json<source::TreeResponse>, ApiError> {
    read_tree(&state, &access, &project_id, &query)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/files/{path}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("path" = String, Path, description = "Repo-relative file path"),
        FileQuery
    ),
    responses((status = 200, description = "The file at the revision", body = source::BlobResponse)),
    security(("grant" = []))
)]
async fn file_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, path)): Path<(String, String)>,
    Query(query): Query<FileQuery>,
) -> Result<Json<source::BlobResponse>, ApiError> {
    read_file(&state, &access, &project_id, &path, query.r#ref.as_deref())
        .await
        .map(Json)
}

/// Collect the repeated `paths` keys from the raw query, one glob per key.
/// `serde_urlencoded` cannot fill a `Vec` (single key: scalar, not sequence;
/// repeated key: duplicate field), so the struct skips `paths` and the
/// handler fills it here. `+` decodes to space (form encoding); a bad `%`
/// escape or non-UTF-8 is a 400, like any other malformed query value.
fn search_paths(raw: Option<&str>) -> Result<Option<Vec<String>>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for pair in raw.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if key != "paths" {
            continue;
        }
        let mut bytes = Vec::with_capacity(value.len());
        let mut rest = value.as_bytes();
        while let Some((head, tail)) = rest.split_at_checked(1) {
            rest = tail;
            match head[0] {
                b'+' => bytes.push(b' '),
                b'%' => {
                    let (hex, after) = tail
                        .split_at_checked(2)
                        .ok_or_else(|| ApiError::bad("invalid path pattern: bad % escape"))?;
                    let byte = u8::from_str_radix(
                        std::str::from_utf8(hex)
                            .map_err(|_| ApiError::bad("invalid path pattern: bad % escape"))?,
                        16,
                    )
                    .map_err(|_| ApiError::bad("invalid path pattern: bad % escape"))?;
                    bytes.push(byte);
                    rest = after;
                }
                b => bytes.push(b),
            }
        }
        out.push(
            String::from_utf8(bytes)
                .map_err(|_| ApiError::bad("invalid path pattern: not UTF-8"))?,
        );
    }
    Ok((!out.is_empty()).then_some(out))
}
#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/search",
    params(
        ("project_id" = String, Path, description = "Project id"),
        SearchQuery
    ),
    responses((status = 200, description = "Bounded code search", body = SearchResponse)),
    security(("grant" = []))
)]

async fn search_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(mut query): Query<SearchQuery>,
    RawQuery(raw): RawQuery,
) -> Result<Json<SearchResponse>, ApiError> {
    query.paths = search_paths(raw.as_deref())?;
    search_code(&state, &access, &project_id, &query)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/history",
    params(
        ("project_id" = String, Path, description = "Project id"),
        HistoryQuery
    ),
    responses((status = 200, description = "One page of history", body = forge::GitLog)),
    security(("grant" = []))
)]
async fn history_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<forge::GitLog>, ApiError> {
    read_history(&state, &access, &project_id, &query)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/commits/{sha}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("sha" = String, Path, description = "Commit sha, branch, tag or draft ref")
    ),
    responses((status = 200, description = "The commit with files and patch", body = forge::GitCommitDetail)),
    security(("grant" = []))
)]
async fn commit_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, sha)): Path<(String, String)>,
) -> Result<Json<forge::GitCommitDetail>, ApiError> {
    read_commit(&state, &access, &project_id, &sha)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/diff",
    params(
        ("project_id" = String, Path, description = "Project id"),
        DiffQuery
    ),
    responses((status = 200, description = "base..head with merge check", body = forge::GitCompare)),
    security(("grant" = []))
)]
async fn diff_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<DiffQuery>,
) -> Result<Json<forge::GitCompare>, ApiError> {
    read_diff(&state, &access, &project_id, &query)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/archives",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = ArchiveBody,
    responses(
        (status = 200, description = "One-hour presigned zip download", body = Archive),
        (status = 429, description = "Per-principal-per-project mutation budget spent; retry after `Retry-After`")
    ),
    security(("grant" = []))
)]
async fn archive_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<crate::service::git::ArchiveBody>,
) -> Result<Json<crate::service::git::Archive>, ApiError> {
    crate::service::git::create_archive(&state, &access, &project_id, &body)
        .await
        .map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn git(dir: &std::path::Path, args: &[&str]) -> String {
        crate::host::exec::run_cmd(
            "git",
            args,
            Some(dir),
            &[
                ("GIT_AUTHOR_NAME", "Test"),
                ("GIT_AUTHOR_EMAIL", "test@example.com"),
                ("GIT_COMMITTER_NAME", "Test"),
                ("GIT_COMMITTER_EMAIL", "test@example.com"),
            ],
            Duration::from_secs(30),
        )
        .await
        .unwrap_or_else(|e| panic!("git {args:?}: {e:#}"))
    }

    /// Point one app's node remote at a local bare repo (the fake platform
    /// node this test publishes to and reads from through the
    /// `source::mirror` test seam). Returns the seeded app row.
    async fn with_node(h: &Harness, slug: &str) -> crate::models::App {
        let app = crate::db::get_app_by_slug(&h.state.pool, slug)
            .await
            .expect("app row")
            .expect("app seeded");
        let node = h.dir.join(format!("node-{slug}.git"));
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
            Duration::from_secs(30),
        )
        .await
        .expect("init fake node");
        crate::host::exec::run_cmd(
            "git",
            &["symbolic-ref", "HEAD", "refs/heads/_fake-unborn"],
            Some(&node),
            &[],
            Duration::from_secs(30),
        )
        .await
        .expect("unborn fake head");
        crate::source::mirror::set_test_remote(&app.id, node.to_str().expect("node path"));
        app
    }

    /// Seed `main` the way a push leaves it: objects fetched into the forge
    /// mirror, then published through the same CAS path the push adapter
    /// uses, so the platform node (and the node ref state the commits API
    /// compares against) carries the tip. Returns the tip sha.
    async fn seed_main(h: &Harness, slug: &str) -> String {
        let app = with_node(h, slug).await;
        let work = h.dir.join(format!("work-{slug}"));
        std::fs::create_dir_all(work.join("src")).expect("worktree");
        std::fs::write(work.join("src/index.ts"), "export const a = 1;\n").expect("source");
        git(&work, &["init", "-q", "--initial-branch=main", "."]).await;
        git(&work, &["add", "-A"]).await;
        git(&work, &["commit", "-qm", "init"]).await;
        let sha = git(&work, &["rev-parse", "HEAD"]).await.trim().to_string();
        let bare = crate::git::forge::read_mirror(&h.state, &app.slug)
            .await
            .expect("mirror");
        git(
            &bare,
            &[
                "fetch",
                "-q",
                work.to_str().expect("work path"),
                "+refs/heads/*:refs/heads/*",
            ],
        )
        .await;
        crate::git::forge::publish_ref(&h.state, &app, "main", None, Some(&sha))
            .await
            .expect("publish main");
        sha
    }

    /// A project-scoped grant bearer (`scopes` is the JSON array literal).
    async fn grant_token(h: &Harness, scopes: &str, project: &str) -> String {
        let token = crate::authority::mint_bearer();
        let now = crate::models::now_iso();
        sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES (?, 'agent', ?)")
            .bind(crate::models::new_id())
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        let pid: String =
            sqlx::query_scalar("SELECT id FROM principal ORDER BY rowid DESC LIMIT 1")
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, project_id, created_at) \
             VALUES (?, ?, ?, ?, 'project', ?, ?)",
        )
        .bind(crate::models::new_id())
        .bind(&pid)
        .bind(crate::authority::bearer_digest(&token))
        .bind(scopes)
        .bind(project)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        token
    }

    async fn req(
        h: &Harness,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            builder = builder.header("authorization", format!("Bearer {t}"));
        }
        let bytes = match body {
            Some(v) => {
                builder = builder.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let res = h
            .router
            .clone()
            .oneshot(builder.body(bytes).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let raw = axum::body::to_bytes(res.into_body(), 64 * 1024 * 1024)
            .await
            .unwrap();
        let value = if raw.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&raw)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&raw).into_owned()))
        };
        (status, value)
    }

    async fn req_git_text(h: &Harness, uri: &str, token: &str) -> (StatusCode, String) {
        use base64::Engine as _;
        let creds = base64::engine::general_purpose::STANDARD.encode(format!("git:{token}"));
        let res = h
            .router
            .clone()
            .oneshot(
                Request::get(uri)
                    .header("authorization", format!("Basic {creds}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let raw = axum::body::to_bytes(res.into_body(), 64 * 1024 * 1024)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&raw).into_owned())
    }
    fn commit_put(path: &str, content: &str) -> Value {
        json!({
            "message": format!("add {path}"),
            "author": {"name": "Agent", "email": "agent@example.com"},
            "puts": [{"path": path, "content": content}],
        })
    }

    /// A fake platform node answering the smart-HTTP advertisement: the
    /// git surface proxies to the node, so tests that read the
    /// advertisement point the harness at this listener instead of a
    /// real Cello. Advertises one `main` tip, never any draft ref.
    async fn spawn_advertise_node(main_sha: &str) -> u16 {
        fn pkt_line(payload: &[u8]) -> Vec<u8> {
            let mut out = format!("{:04x}", payload.len() + 4).into_bytes();
            out.extend_from_slice(payload);
            out
        }
        let sha = main_sha.to_string();
        let app = axum::Router::new().route(
            "/git/{ns}/{repo}/info/refs",
            axum::routing::get(move || {
                let sha = sha.clone();
                async move {
                    let mut out = pkt_line(b"# service=git-upload-pack\n");
                    out.extend_from_slice(b"0000");
                    out.extend_from_slice(&pkt_line(format!("{sha} refs/heads/main\n").as_bytes()));
                    out.extend_from_slice(b"0000");
                    (
                        axum::http::StatusCode::OK,
                        [(
                            axum::http::header::CONTENT_TYPE,
                            "application/x-git-upload-pack-advertisement",
                        )],
                        out,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("advertise listener");
        let port = listener.local_addr().expect("port").port();
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serves") });
        port
    }

    fn commits_url(id: &str) -> String {
        format!("/api/v1/projects/{id}/commits")
    }

    /// Every route's scope gate: writes need `project:deploy` on the project,
    /// reads `project:read` (including archives, see the archive tests), and
    /// a grant for one project cannot touch another (scopes never imply each
    /// other, so `deploy` cannot read either).
    #[tokio::test]
    async fn scope_gates_and_cross_project_refusal() {
        let h = Harness::new().await;
        let app = h.seed_app("scope-app").await;
        let other = h.seed_app("scope-other").await;
        let tip = seed_main(&h, &app.slug).await;
        let read = grant_token(&h, r#"["project:read"]"#, &app.id).await;
        let deploy = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let both = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let body = commit_put("src/gated.ts", "export const g = 1;\n");
        // No bearer: the grant middleware answers before any route runs.
        assert_eq!(
            req(&h, "POST", &commits_url(&app.id), None, Some(body.clone()))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            req(
                &h,
                "GET",
                &format!("/api/v1/projects/{}/tree", app.id),
                None,
                None
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
        // A read grant cannot write …
        assert_eq!(
            req(
                &h,
                "POST",
                &commits_url(&app.id),
                Some(&read),
                Some(body.clone())
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        // … and a deploy grant cannot read (no scope implication) …
        assert_eq!(
            req(
                &h,
                "GET",
                &format!("/api/v1/projects/{}/tree", app.id),
                Some(&deploy),
                None
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        // … and neither grant reaches the other project (no oracle: 403).
        assert_eq!(
            req(
                &h,
                "POST",
                &commits_url(&other.id),
                Some(&deploy),
                Some(body.clone())
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            req(
                &h,
                "GET",
                &format!("/api/v1/projects/{}/tree", other.id),
                Some(&read),
                None
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        // The right grant on the right project writes and reads.
        let (status, created) =
            req(&h, "POST", &commits_url(&app.id), Some(&both), Some(body)).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(created["ref"], "refs/heads/main");
        let (status, tree) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tree", app.id),
            Some(&both),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(tree["sha"], created["sha"]);
        assert!(tree.to_string().contains("src/index.ts"));
        assert_ne!(tree["sha"], tip);
        h.finish().await;
    }

    /// Commit → tree → file → history → commit → diff round-trips on shas.
    #[tokio::test]
    async fn commit_read_round_trip() {
        let h = Harness::new().await;
        let app = h.seed_app("round-app").await;
        let t0 = seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let (status, c1) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(commit_put("src/a.ts", "export const a = 1;\n")),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let s1 = c1["sha"].as_str().expect("sha").to_string();
        let mut second = commit_put("src/b.ts", "export const b = 2;\n");
        second["parent"] = json!(s1.clone());
        let (status, c2) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(second)).await;
        assert_eq!(status, StatusCode::CREATED);
        let s2 = c2["sha"].as_str().expect("sha").to_string();
        // Tree at the new tip carries both files.
        let (status, tree) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tree?ref={s2}", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(tree.to_string().contains("src/a.ts"));
        assert!(tree.to_string().contains("src/b.ts"));
        // File read reports the content and the blob pin the next write uses.
        let (status, file) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/files/src/a.ts?ref={s2}", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(file["text"], "export const a = 1;\n");
        assert_eq!(file["blob"].as_str().map(str::len), Some(40));
        // History and the commit detail name both commits.
        let (status, log) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/history?ref=main", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(log.to_string().contains(&s2));
        assert!(log.to_string().contains(&t0));
        let (status, detail) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/commits/{s1}", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(detail.to_string().contains("src/a.ts"));
        // Diff spans the two commits.
        let (status, diff) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/diff?base={s1}&head={s2}", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(diff.to_string().contains("src/b.ts"));
        h.finish().await;
    }

    /// A moved target ref fails the compare-and-swap with coded 409.
    #[tokio::test]
    async fn stale_parent_is_tip_moved() {
        let h = Harness::new().await;
        let app = h.seed_app("cas-app").await;
        let t0 = seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut first = commit_put("src/one.ts", "1\n");
        first["parent"] = json!(t0.clone());
        let (status, created) =
            req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(first)).await;
        assert_eq!(status, StatusCode::CREATED);
        let s1 = created["sha"].as_str().expect("sha").to_string();
        let mut stale = commit_put("src/two.ts", "2\n");
        stale["parent"] = json!(t0.clone());
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(stale)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "tip_moved");
        assert_eq!(body["details"]["kind"], "tip_moved");
        assert_eq!(body["details"]["ref"], "refs/heads/main");
        assert_eq!(body["details"]["current"], json!(s1));
        assert_eq!(body["details"]["expected"], json!(t0));
        h.finish().await;
    }

    /// A stale per-file blob pin fails with coded 409 naming the conflict.
    #[tokio::test]
    async fn stale_blob_is_blob_conflict() {
        let h = Harness::new().await;
        let app = h.seed_app("blob-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let (_, file) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/files/src/index.ts", app.id),
            Some(&rw),
            None,
        )
        .await;
        let stale = file["blob"].as_str().expect("blob").to_string();
        let (status, _) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(commit_put("src/index.ts", "export const a = 2;\n")),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let mut pinned = commit_put("src/index.ts", "export const a = 3;\n");
        pinned["puts"][0]["expectBlob"] = json!(stale.clone());
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(pinned)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "blob_conflict");
        assert_ne!(body["message"].as_str().unwrap_or(""), "");
        assert_eq!(body["details"]["kind"], "blob_conflict");
        assert_eq!(body["details"]["path"], "src/index.ts");
        assert_eq!(body["details"]["expected"], json!(stale));
        // The fresh pin still writes.
        let (_, file) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/files/src/index.ts", app.id),
            Some(&rw),
            None,
        )
        .await;
        let fresh = file["blob"].as_str().expect("blob").to_string();
        assert_ne!(fresh, stale);
        assert_eq!(body["details"]["current"], json!(fresh));
        let mut pinned = commit_put("src/index.ts", "export const a = 3;\n");
        pinned["puts"][0]["expectBlob"] = json!(fresh.clone());
        let (status, _) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(pinned)).await;
        assert_eq!(status, StatusCode::CREATED);
        h.finish().await;
    }

    fn commit_edit(path: &str, old: &str, new: &str) -> Value {
        json!({
            "message": format!("edit {path}"),
            "author": {"name": "Agent", "email": "agent@example.com"},
            "edits": [{"path": path, "old": old, "new": new}],
        })
    }

    /// Exact-match edits apply server-side: the replacement lands verbatim,
    /// and a zero-match is a 400 naming the closest window.
    #[tokio::test]
    async fn commit_exact_edit_roundtrip_and_mismatches() {
        let h = Harness::new().await;
        let app = h.seed_app("edit-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let (status, created) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(commit_edit("src/index.ts", "a = 1", "a = 2")),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let s1 = created["sha"].as_str().expect("sha").to_string();
        let (status, file) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/files/src/index.ts?ref={s1}", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(file["text"], "export const a = 2;\n");
        // Zero matches: 400 with the closest-lines hint.
        let (status, body) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(commit_edit("src/index.ts", "nope", "x")),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert!(body["message"].to_string().contains("matched 0 times"));
        assert!(body["message"].to_string().contains("closest lines"));
        assert_eq!(body["details"]["kind"], "edit_mismatches");
        let failure = &body["details"]["failures"][0];
        assert_eq!(failure["index"], 0);
        assert_eq!(failure["path"], "src/index.ts");
        assert_eq!(failure["matches"], 0);
        assert_eq!(failure["closest"]["startLine"], 1);
        assert_eq!(failure["closest"]["endLine"], 1);
        assert!(failure["closest"]["text"]
            .as_str()
            .unwrap_or("")
            .contains("export const a = 2;"));
        assert_eq!(failure["closest"]["whitespaceOnly"], false);
        h.finish().await;
    }

    /// A deploy-only grant gets counts but no file text: the zero-match
    /// hint is withheld without the read scope.
    #[tokio::test]
    async fn commit_edit_mismatch_hides_hint_without_read() {
        let h = Harness::new().await;
        let app = h.seed_app("edit-scope-app").await;
        seed_main(&h, &app.slug).await;
        let deploy = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let (status, body) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&deploy),
            Some(commit_edit("src/index.ts", "nope", "x")),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert!(body["message"].to_string().contains("matched 0 times"));
        assert!(!body["message"].to_string().contains("closest lines"));
        // The typed facts still answer, but the file text stays withheld:
        // `closest` is absent from `details` exactly when the message
        // withholds it.
        assert_eq!(body["details"]["kind"], "edit_mismatches");
        let failure = &body["details"]["failures"][0];
        assert_eq!(failure["index"], 0);
        assert_eq!(failure["path"], "src/index.ts");
        assert_eq!(failure["matches"], 0);
        assert!(failure.get("closest").is_none());
        h.finish().await;
    }

    /// A stale per-file pin on an edit is a coded 409; the fresh pin edits.
    #[tokio::test]
    async fn commit_edit_blob_conflict() {
        let h = Harness::new().await;
        let app = h.seed_app("edit-pin-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let (_, file) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/files/src/index.ts", app.id),
            Some(&rw),
            None,
        )
        .await;
        let stale = file["blob"].as_str().expect("blob").to_string();
        let mut first = commit_put("src/index.ts", "export const a = 9;\n");
        first["parent"] = json!(file["sha"].clone());
        let (status, _) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(first)).await;
        assert_eq!(status, StatusCode::CREATED);
        let mut conflict = commit_edit("src/index.ts", "a = 9", "a = 10");
        conflict["edits"][0]["expectBlob"] = json!(stale.clone());
        let (status, body) =
            req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(conflict)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "blob_conflict");
        h.finish().await;
    }

    /// Line edits and inserts share request numbering: replaces run at
    /// their range, inserts after the line they follow, and an out-of-range
    /// line is a 400.
    #[tokio::test]
    async fn commit_line_edit_and_insert() {
        let h = Harness::new().await;
        let app = h.seed_app("line-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let body = json!({
            "message": "lines",
            "author": {"name": "Agent", "email": "agent@example.com"},
            "lineEdits": [{"path": "src/index.ts", "startLine": 1, "endLine": 1, "new": "export const b = 3;"}],
            "inserts": [{"path": "src/index.ts", "afterLine": 1, "text": "// inserted"}],
        });
        let (status, created) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::CREATED);
        let s1 = created["sha"].as_str().expect("sha").to_string();
        let (status, file) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/files/src/index.ts?ref={s1}", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(file["text"], "export const b = 3;\n// inserted\n");
        // Past-the-end lines are out of range, not silently clamped.
        let body = json!({
            "message": "oob",
            "author": {"name": "Agent", "email": "agent@example.com"},
            "lineEdits": [{"path": "src/index.ts", "startLine": 9, "endLine": 9, "new": "x"}],
        });
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert!(body["message"].to_string().contains("out of range"));
        assert_eq!(body["details"]["kind"], "line_range_out_of_range");
        assert_eq!(body["details"]["path"], "src/index.ts");
        assert_eq!(body["details"]["startLine"], 9);
        assert_eq!(body["details"]["endLine"], 9);
        assert_eq!(body["details"]["total"], 2);
        // An insert past the end of the file names the requested line.
        let body = json!({
            "message": "oob insert",
            "author": {"name": "Agent", "email": "agent@example.com"},
            "inserts": [{"path": "src/index.ts", "afterLine": 5, "text": "x"}],
        });
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert!(body["message"].to_string().contains("out of range"));
        assert_eq!(body["details"]["kind"], "insert_out_of_range");
        assert_eq!(body["details"]["path"], "src/index.ts");
        assert_eq!(body["details"]["afterLine"], 5);
        assert_eq!(body["details"]["total"], 2);
        // Overlapping ranges in one commit are refused.
        let body = json!({
            "message": "overlap",
            "author": {"name": "Agent", "email": "agent@example.com"},
            "lineEdits": [
                {"path": "src/index.ts", "startLine": 1, "endLine": 1, "new": "x"},
                {"path": "src/index.ts", "startLine": 1, "endLine": 1, "new": "y"}
            ],
        });
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert_eq!(body["details"]["kind"], "overlapping_lines");
        assert_eq!(body["details"]["path"], "src/index.ts");
        h.finish().await;
    }

    /// A unified-diff patch applies with exact context; a stale hunk fails
    /// the whole commit, and a patch mixed with other changes is refused.
    #[tokio::test]
    async fn commit_patch_roundtrip_and_reject() {
        let h = Harness::new().await;
        let app = h.seed_app("patch-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let patch = "--- a/src/index.ts\n+++ b/src/index.ts\n@@ -1 +1 @@\n-export const a = 1;\n+export const a = 7;\n";
        let body = json!({
            "message": "patch it",
            "author": {"name": "Agent", "email": "agent@example.com"},
            "patch": patch,
        });
        let (status, created) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::CREATED);
        let s1 = created["sha"].as_str().expect("sha").to_string();
        let (status, file) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/files/src/index.ts?ref={s1}", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(file["text"], "export const a = 7;\n");
        // The same patch is now stale: exact context no longer matches.
        let body = json!({
            "message": "patch again",
            "author": {"name": "Agent", "email": "agent@example.com"},
            "patch": patch,
        });
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert!(body["message"].to_string().contains("does not apply"));
        assert_eq!(body["details"]["kind"], "patch_reject");
        assert_eq!(body["details"]["file"], "src/index.ts");
        assert_eq!(body["details"]["hunk"], 1);
        assert!(body["details"]["reason"]
            .as_str()
            .unwrap_or("")
            .contains("removal mismatch at line 1"));
        // A patch carrying a write is refused, not half-applied.
        let body = json!({
            "message": "mixed",
            "author": {"name": "Agent", "email": "agent@example.com"},
            "patch": patch,
            "puts": [{"path": "src/other.ts", "content": "x\n"}],
        });
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        h.finish().await;
    }

    /// Every failing exact edit answers in request order: the match count
    /// always, the closest window only with the read scope.
    #[tokio::test]
    async fn commit_edit_mismatches_report_all_in_order() {
        let h = Harness::new().await;
        let app = h.seed_app("multi-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let body = json!({
            "message": "multi",
            "author": {"name": "Agent", "email": "agent@example.com"},
            "edits": [
                {"path": "src/index.ts", "old": "o", "new": "0"},
                {"path": "src/index.ts", "old": "zzz", "new": "q"}
            ],
        });
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert!(body["message"].to_string().contains("matched 2 times"));
        assert!(body["message"].to_string().contains("matched 0 times"));
        assert_eq!(body["details"]["kind"], "edit_mismatches");
        let failures = body["details"]["failures"].as_array().expect("failures");
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0]["index"], 0);
        assert_eq!(failures[0]["matches"], 2);
        assert!(failures[0].get("closest").is_none());
        assert_eq!(failures[1]["index"], 1);
        assert_eq!(failures[1]["matches"], 0);
        assert!(failures[1]["closest"]["text"]
            .as_str()
            .unwrap_or("")
            .contains("export const"));
        h.finish().await;
    }

    /// An edit on a missing base file is a 404 naming the path.
    #[tokio::test]
    async fn commit_edit_missing_file_is_not_found() {
        let h = Harness::new().await;
        let app = h.seed_app("gone-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let body = json!({
            "message": "gone",
            "author": {"name": "Agent", "email": "agent@example.com"},
            "edits": [{"path": "src/gone.ts", "old": "a", "new": "b"}],
        });
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], "not_found");
        assert_eq!(body["details"]["kind"], "file_not_found");
        assert_eq!(body["details"]["path"], "src/gone.ts");
        h.finish().await;
    }

    /// A blob pin on an absent file conflicts with `current: null`: the
    /// file is explicitly gone, not an unknown blob.
    #[tokio::test]
    async fn commit_blob_conflict_deleted_has_null_current() {
        let h = Harness::new().await;
        let app = h.seed_app("absent-pin-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut body = commit_put("src/fresh.ts", "export const f = 1;\n");
        body["puts"][0]["expectBlob"] = json!("0000000000000000000000000000000000000000");
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "blob_conflict");
        assert_eq!(body["details"]["kind"], "blob_conflict");
        assert_eq!(body["details"]["path"], "src/fresh.ts");
        assert_eq!(
            body["details"]["expected"],
            "0000000000000000000000000000000000000000"
        );
        assert!(body["details"]["current"].is_null());
        assert!(body["message"].to_string().contains("<deleted>"));
        h.finish().await;
    }

    /// A base the ref cannot resolve to is a 400 naming the base and the
    /// ref's current tip, so the caller re-reads instead of guessing.
    #[tokio::test]
    async fn commit_unknown_base_has_details() {
        let h = Harness::new().await;
        let app = h.seed_app("base-app").await;
        let t0 = seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let bogus = "0123456789abcdef0123456789abcdef01234567";
        let mut body = commit_put("src/after.ts", "1\n");
        body["parent"] = json!(bogus);
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert!(body["message"].to_string().contains("unknown base"));
        assert!(body["message"].to_string().contains(&t0));
        assert_eq!(body["details"]["kind"], "unknown_base");
        assert_eq!(body["details"]["base"], json!(bogus));
        assert_eq!(body["details"]["current"], json!(t0));
        // `copyTreeFrom` names a base the same way.
        let body = json!({
            "message": "copy bogus",
            "author": {"name": "Agent", "email": "agent@example.com"},
            "copyTreeFrom": bogus,
        });
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert!(body["message"].to_string().contains("unknown base"));
        assert!(body["message"].to_string().contains(&t0));
        assert_eq!(body["details"]["kind"], "unknown_base");
        assert_eq!(body["details"]["base"], json!(bogus));
        assert_eq!(body["details"]["current"], json!(t0));
        h.finish().await;
    }

    /// Two commits racing on the same parent: exactly one wins, and the
    /// loser is a typed `tip_moved` naming the winner — whether the race
    /// was lost at the pre-publish check or at the publish itself, the
    /// `details` are the same.
    #[tokio::test]
    async fn concurrent_commits_loser_is_typed_tip_moved() {
        let h = Harness::new().await;
        let app = h.seed_app("race-app").await;
        let t0 = seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut a = commit_put("src/a.ts", "1\n");
        a["parent"] = json!(t0.clone());
        let mut b = commit_put("src/b.ts", "2\n");
        b["parent"] = json!(t0.clone());
        let url = commits_url(&app.id);
        let (ra, rb) = tokio::join!(
            req(&h, "POST", &url, Some(&rw), Some(a)),
            req(&h, "POST", &url, Some(&rw), Some(b)),
        );
        let (winner, loser) = if ra.0 == StatusCode::CREATED {
            (ra, rb)
        } else {
            (rb, ra)
        };
        assert_eq!(winner.0, StatusCode::CREATED);
        assert_eq!(loser.0, StatusCode::CONFLICT);
        assert_eq!(loser.1["code"], "tip_moved");
        let sha = winner.1["sha"].as_str().expect("sha").to_string();
        assert_eq!(loser.1["details"]["kind"], "tip_moved");
        assert_eq!(loser.1["details"]["ref"], "refs/heads/main");
        assert_eq!(loser.1["details"]["current"], json!(sha));
        assert_eq!(loser.1["details"]["expected"], json!(t0));
        h.finish().await;
    }

    /// A promotion against a moved `main` is a typed `tip_moved` naming
    /// the current tip, so the caller retries the promotion itself.
    #[tokio::test]
    async fn promote_stale_parent_is_typed_tip_moved() {
        let h = Harness::new().await;
        let app = h.seed_app("promote-cas-app").await;
        let t0 = seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut draft = commit_put("src/draft.ts", "export const d = 1;\n");
        draft["mode"] = json!("draft");
        draft["draft"] = json!("d1");
        let (status, _) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(draft)).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(commit_put("src/main.ts", "export const m = 1;\n")),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let body = json!({
            "draft": "d1",
            "parent": t0,
        });
        let (status, body) = req(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/promote", app.id),
            Some(&rw),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "tip_moved");
        assert!(body["message"]
            .to_string()
            .contains("main moved under this promotion"));
        assert_eq!(body["details"]["kind"], "tip_moved");
        assert_eq!(body["details"]["ref"], "refs/heads/main");
        assert_ne!(body["details"]["current"], json!(t0));
        assert_eq!(body["details"]["expected"], json!(t0));
        h.finish().await;
    }

    /// A deploy-only caller probing bases learns nothing beyond the old
    /// refusal: no tip in the message, and `details` omits `current`
    /// (where `null` would mean the ref does not exist).
    #[tokio::test]
    async fn commit_unknown_base_withholds_tip_without_read() {
        let h = Harness::new().await;
        let app = h.seed_app("base-noread-app").await;
        let t0 = seed_main(&h, &app.slug).await;
        let deploy = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let bogus = "0123456789abcdef0123456789abcdef01234567";
        let mut body = commit_put("src/after.ts", "1\n");
        body["parent"] = json!(bogus);
        let (status, body) =
            req(&h, "POST", &commits_url(&app.id), Some(&deploy), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        // Names the missing base, never the tip the caller could not read
        // nor the host path of the mirror.
        assert_eq!(body["message"], json!(format!("ref {bogus:?} not found")));
        assert!(!body.to_string().contains(&t0));
        assert_eq!(body["details"]["kind"], "unknown_base");
        assert_eq!(body["details"]["base"], json!(bogus));
        assert!(body["details"].get("current").is_none());
        // A non-sha base keeps its exact old refusal text.
        let mut body = commit_put("src/after.ts", "1\n");
        body["parent"] = json!("nope");
        let (status, body) =
            req(&h, "POST", &commits_url(&app.id), Some(&deploy), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert_eq!(body["message"], json!("ref \"nope\" not found"));
        assert_eq!(body["details"]["kind"], "unknown_base");
        assert_eq!(body["details"]["base"], json!("nope"));
        assert!(body["details"].get("current").is_none());
        h.finish().await;
    }

    /// A malformed draft ref keeps its historical refusal text with no
    /// `details`, read scope or not.
    #[tokio::test]
    async fn commit_malformed_draft_ref_keeps_old_text() {
        let h = Harness::new().await;
        let app = h.seed_app("baddraft-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut body = commit_put("src/after.ts", "1\n");
        body["parent"] = json!("refs/drafts/a b");
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert_eq!(
            body["message"],
            json!("invalid draft ref \"refs/drafts/a b\"")
        );
        assert!(body.get("details").is_none());
        h.finish().await;
    }

    /// A malformed base stays a plain coded 400 with the historical text
    /// and no `details`: only resolvable-then-missing bases name a tip.
    #[tokio::test]
    async fn commit_malformed_base_has_no_details() {
        let h = Harness::new().await;
        let app = h.seed_app("badbase-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut body = commit_put("src/after.ts", "1\n");
        body["parent"] = json!("???");
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert!(body["message"].to_string().contains("invalid ref"));
        assert!(body.get("details").is_none());
        h.finish().await;
    }

    /// The engine's typed failures map without parsing: a publish CAS
    /// loss carries `tip_moved` details, infrastructure a generic 500.
    #[test]
    fn commit_error_maps_typed_failures() {
        use crate::git::forge::{InfraError, RefConflict};
        let conflict = anyhow::anyhow!(RefConflict {
            name: "refs/heads/main".to_string(),
            actual: Some("s1".to_string()),
            expected: Some("t0".to_string()),
        });
        let failure = super::commit_error(conflict, true);
        assert!(failure.details.is_some());
        let infra = anyhow::anyhow!(InfraError(anyhow::anyhow!(
            "git in /tmp/x exit status: 128"
        )));
        let failure = super::commit_error(infra, true);
        assert!(failure.details.is_none());
        assert!(matches!(failure.api, ApiError::Internal(_)));
    }

    /// Exact edits and line ops on one file need separate commits: line
    /// numbers would otherwise read against the already-edited text.
    #[tokio::test]
    async fn commit_mixed_exact_and_line_is_400() {
        let h = Harness::new().await;
        let app = h.seed_app("mixed-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let body = json!({
            "message": "mixed ops",
            "author": {"name": "Agent", "email": "agent@example.com"},
            "edits": [{"path": "src/index.ts", "old": "a = 1", "new": "a = 2"}],
            "lineEdits": [{"path": "src/index.ts", "startLine": 1, "endLine": 1, "new": "x"}],
        });
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert!(body["message"].to_string().contains("separate commits"));
        h.finish().await;
    }

    /// One idempotency key + principal + body replays the first sha (`200`);
    /// the same key with a different body is a coded 409.
    #[tokio::test]
    async fn idempotency_replay_and_mismatch() {
        let h = Harness::new().await;
        let app = h.seed_app("idem-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut body = commit_put("src/i.ts", "export const i = 1;\n");
        body["idempotencyKey"] = json!("k-1");
        let (status, first) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let sha = first["sha"].clone();
        let (status, replay) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(replay["sha"], sha);
        let mut other = body.clone();
        other["message"] = json!("different message");
        let (status, refused) =
            req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(other)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(refused["code"], "idempotency_key_mismatch");
        h.finish().await;
    }

    /// Drafts write `refs/drafts/<id>`, never move `main` (no production
    /// deploy), build as previews, and promote fast-forwards `main` to the
    /// draft tip before deleting the draft.
    #[tokio::test]
    async fn draft_preview_promote_flow() {
        let h = Harness::new().await;
        let app = h.seed_app("draft-app").await;
        let t0 = seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let preview_tok = grant_token(&h, r#"["project:preview","project:read"]"#, &app.id).await;
        let mut draft = commit_put("src/draft.ts", "export const d = 1;\n");
        draft["mode"] = json!("draft");
        draft["draft"] = json!("d1");
        let (status, created) =
            req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(draft)).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(created["ref"], "refs/drafts/d1");
        let dsha = created["sha"].as_str().expect("sha").to_string();
        // Production is untouched: `main` is still the seeded tip, with no
        // preview target tracking the draft yet.
        let (_, tree) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tree", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(tree["sha"], t0);
        assert!(!tree.to_string().contains("src/draft.ts"));
        let (_, targets) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/targets", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert!(!targets.to_string().contains("drafts/d1"));
        // The draft reads back through the draft-aware refs.
        let (status, dtree) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tree?ref=refs/drafts/d1", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(dtree["sha"], dsha);
        assert!(dtree.to_string().contains("src/draft.ts"));
        // … and builds as a preview (draft → preview build, not production).
        let (status, preview) = req(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/previews", app.id),
            Some(&preview_tok),
            Some(json!({"sourceRef": "refs/drafts/d1"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(preview["target"]["sourceRef"], "refs/drafts/d1");
        assert_eq!(preview["deployment"]["sha"], dsha);
        // Promote fast-forwards `main` to the draft tip and deletes it.
        let (status, promoted) = req(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/promote", app.id),
            Some(&rw),
            Some(json!({"draft": "d1", "parent": t0})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(promoted["sha"], dsha);
        assert_eq!(promoted["ref"], "refs/heads/main");
        assert_eq!(promoted["draftDeleted"], true);
        let (_, tree) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tree", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(tree["sha"], dsha);
        assert!(tree.to_string().contains("src/draft.ts"));
        // The draft is gone from reads and from promotion.
        let (status, _) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tree?ref=refs/drafts/d1", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = req(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/promote", app.id),
            Some(&rw),
            Some(json!({"draft": "d1"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        h.finish().await;
    }

    /// A draft ref is hidden from `list_refs` (branches and tags only), so an
    /// append must discover its real tip in the mirror: the second commit
    /// grows from the draft's own tip and CASes against it, a replay of the
    /// same key returns the first sha, and a stale parent is a 409 that
    /// leaves the ref and tree exactly where they were.
    #[tokio::test]
    async fn draft_append_cas_replay_and_stale() {
        // The git surface proxies the advertisement to the platform node.
        let advertise = spawn_advertise_node(&"a".repeat(40)).await;
        let h = Harness::with_config(|cfg| {
            cfg.source_listen_port = advertise;
        })
        .await;
        let app = h.seed_app("append-app").await;
        let t0 = seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;

        // Create the draft on top of `main`.
        let mut first = commit_put("src/one.ts", "one\n");
        first["mode"] = json!("draft");
        first["draft"] = json!("ap1");
        first["parent"] = json!(t0.clone());
        first["idempotencyKey"] = json!("append-1");
        let (status, created) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(first.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let d1 = created["sha"].as_str().expect("sha").to_string();
        assert_eq!(created["ref"], "refs/drafts/ap1");

        // Append: the explicit parent is the draft's own (draft-only) sha.
        let mut second = commit_put("src/two.ts", "two\n");
        second["mode"] = json!("draft");
        second["draft"] = json!("ap1");
        second["parent"] = json!(d1.clone());
        second["idempotencyKey"] = json!("append-2");
        let (status, created) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(second.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let d2 = created["sha"].as_str().expect("sha").to_string();
        assert_ne!(d2, d1);

        // The draft reads back at its new tip, carrying both files; `main`
        // never moved.
        let (status, dtree) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tree?ref=refs/drafts/ap1", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(dtree["sha"], d2);
        assert!(dtree.to_string().contains("src/one.ts"));
        assert!(dtree.to_string().contains("src/two.ts"));
        let (_, file) = req(
            &h,
            "GET",
            &format!(
                "/api/v1/projects/{}/files/src/two.ts?ref=refs/drafts/ap1",
                app.id
            ),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(file["text"], "two\n");
        let (_, main_tree) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tree", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(main_tree["sha"], t0);
        assert!(!main_tree.to_string().contains("src/one.ts"));

        // Replaying the same key and body returns the second commit, never a
        // new one.
        let (status, replay) =
            req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(second)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(replay["sha"], d2);

        // A stale parent (the pre-append tip) loses the compare-and-swap and
        // does not move the ref or change its tree.
        let mut stale = commit_put("src/three.ts", "three\n");
        stale["mode"] = json!("draft");
        stale["draft"] = json!("ap1");
        stale["parent"] = json!(d1.clone());
        stale["idempotencyKey"] = json!("append-3");
        let (status, body) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(stale)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "tip_moved");
        let (_, after) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tree?ref=refs/drafts/ap1", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(after["sha"], d2);
        assert!(!after.to_string().contains("src/three.ts"));

        // No parent still appends to the draft's current tip (never resets it
        // to `main`), CASing against that tip.
        let mut third = commit_put("src/four.ts", "four\n");
        third["mode"] = json!("draft");
        third["draft"] = json!("ap1");
        third["idempotencyKey"] = json!("append-4");
        let (status, created) =
            req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(third)).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let d3 = created["sha"].as_str().expect("sha").to_string();
        assert_ne!(d3, d1);
        let (_, after) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tree?ref=refs/drafts/ap1", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(after["sha"], d3);
        for name in ["src/one.ts", "src/two.ts", "src/four.ts"] {
            assert!(after.to_string().contains(name), "{name}");
        }

        // Git still hides the draft and advertises only `main` at `t0`.
        let (status, adv) = req_git_text(
            &h,
            &format!("/v1/git/{}/info/refs?service=git-upload-pack", app.slug),
            &rw,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(adv.contains("refs/heads/main"));
        assert!(!adv.contains("refs/drafts/"));
        h.finish().await;
    }

    /// Promotion is fast-forward-only: a moved `main` refuses with
    /// `tip_moved`, a diverged draft with a plain 409 (never a rewrite).
    #[tokio::test]
    async fn promote_is_fast_forward_only() {
        let h = Harness::new().await;
        let app = h.seed_app("ff-app").await;
        let t0 = seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut draft = commit_put("src/d.ts", "d\n");
        draft["mode"] = json!("draft");
        draft["draft"] = json!("dd");
        draft["parent"] = json!(t0.clone());
        assert_eq!(
            req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(draft))
                .await
                .0,
            StatusCode::CREATED
        );
        // `main` moves on without the draft.
        let mut direct = commit_put("src/m.ts", "m\n");
        direct["parent"] = json!(t0.clone());
        assert_eq!(
            req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(direct))
                .await
                .0,
            StatusCode::CREATED
        );
        // Stale CAS …
        let (status, body) = req(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/promote", app.id),
            Some(&rw),
            Some(json!({"draft": "dd", "parent": t0})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "tip_moved");
        // … and a non-descendant draft without a CAS never rewrites history.
        let (status, _) = req(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/promote", app.id),
            Some(&rw),
            Some(json!({"draft": "dd"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        h.finish().await;
    }

    /// Discarding a draft answers 204; its reads and promotions 404 after.
    #[tokio::test]
    async fn delete_draft_discards() {
        let h = Harness::new().await;
        let app = h.seed_app("del-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut draft = commit_put("src/gone.ts", "gone\n");
        draft["mode"] = json!("draft");
        draft["draft"] = json!("g1");
        assert_eq!(
            req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(draft))
                .await
                .0,
            StatusCode::CREATED
        );
        let (status, _) = req(
            &h,
            "DELETE",
            &format!("/api/v1/projects/{}/drafts/g1", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            req(
                &h,
                "GET",
                &format!("/api/v1/projects/{}/tree?ref=refs/drafts/g1", app.id),
                Some(&rw),
                None,
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            req(
                &h,
                "POST",
                &format!("/api/v1/projects/{}/promote", app.id),
                Some(&rw),
                Some(json!({"draft": "g1"})),
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        h.finish().await;
    }

    /// Drafts never cross the git protocol: the smart-HTTP advertisement
    /// hides them, and the push policy refuses them for every role.
    #[tokio::test]
    async fn drafts_hidden_from_git_and_push() {
        // The git surface proxies the advertisement to the platform node:
        // it advertises `main`, never the runner-side draft refs.
        let advertise = spawn_advertise_node(&"b".repeat(40)).await;
        let h = Harness::with_config(|cfg| {
            cfg.source_listen_port = advertise;
        })
        .await;
        let app = h.seed_app("hide-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut draft = commit_put("src/h.ts", "h\n");
        draft["mode"] = json!("draft");
        draft["draft"] = json!("h1");
        assert_eq!(
            req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(draft))
                .await
                .0,
            StatusCode::CREATED
        );
        // The smart-HTTP advertisement authenticates per slug (Basic `git` +
        // the read grant), and hides the draft namespace from the refs it
        // lists.
        let (status, adv) = req_git_text(
            &h,
            &format!("/v1/git/{}/info/refs?service=git-upload-pack", app.slug),
            &rw,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(adv.contains("refs/heads/main"));
        assert!(!adv.contains("refs/drafts/"));
        // Even an admin push of the draft ref is refused: drafts move only
        // through the commits API (CAS + idempotency + audit).
        for is_admin in [false, true] {
            let cmds = vec![crate::git::git_policy::PushCommand {
                old: "0000000000000000000000000000000000000000".to_string(),
                new: "1111111111111111111111111111111111111111".to_string(),
                refname: "refs/drafts/h1".to_string(),
            }];
            assert!(
                crate::git::git_policy::protocol_namespace_refusal(&cmds, is_admin)
                    .is_some_and(|msg| msg.contains("drafts")),
                "admin={is_admin}"
            );
        }
        h.finish().await;
    }

    /// Worktree escapes and git internals never reach git: `..`, absolute
    /// paths, `.git` segments, backslashes, NUL and empty paths are all 400.
    #[tokio::test]
    async fn paths_are_validated() {
        let h = Harness::new().await;
        let app = h.seed_app("path-app").await;
        seed_main(&h, &app.slug).await;
        let deploy = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        for bad in [
            "../escape.ts",
            "a/../../escape.ts",
            "/abs.ts",
            "a/.git/config",
            ".git/hooks/x",
            "a\\.ts",
            "a\0b.ts",
            "",
        ] {
            let mut body = commit_put(bad, "x\n");
            body["parent"] = json!("");
            let (status, _) =
                req(&h, "POST", &commits_url(&app.id), Some(&deploy), Some(body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "path {bad:?}");
        }
        h.finish().await;
    }

    /// The browser-commit budgets hold on the API too: at most 100 files and
    /// 256 KiB of UTF-8 text per commit.
    #[tokio::test]
    async fn write_limits_hold() {
        let h = Harness::new().await;
        let app = h.seed_app("lim-app").await;
        seed_main(&h, &app.slug).await;
        let deploy = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let mut many = commit_put("src/ok.ts", "ok\n");
        many["puts"] = Value::Array(
            (0..101)
                .map(|i| json!({"path": format!("src/f{i}.ts"), "content": "x\n"}))
                .collect(),
        );
        assert_eq!(
            req(&h, "POST", &commits_url(&app.id), Some(&deploy), Some(many))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        let big = "x".repeat(300 * 1024);
        assert_eq!(
            req(
                &h,
                "POST",
                &commits_url(&app.id),
                Some(&deploy),
                Some(commit_put("src/big.ts", &big))
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
        h.finish().await;
    }

    /// The commit route rides its own router: the grant middleware still
    /// guards it (401 without a bearer), but a body past the `/api/v1` 64 KiB
    /// limit commits fine inside the 40 MiB budget.
    #[tokio::test]
    async fn commit_router_has_grant_and_big_budget() {
        let h = Harness::new().await;
        let app = h.seed_app("big-app").await;
        seed_main(&h, &app.slug).await;
        let deploy = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let big = "y".repeat(200 * 1024);
        let body = commit_put("src/big.ts", &big);
        assert_eq!(
            req(&h, "POST", &commits_url(&app.id), None, Some(body.clone()))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        let (status, created) =
            req(&h, "POST", &commits_url(&app.id), Some(&deploy), Some(body)).await;
        assert_eq!(status, StatusCode::CREATED);
        assert!(created["sha"].as_str().is_some_and(|s| s.len() == 40));
        h.finish().await;
    }

    /// Search is bounded: overlong queries and too many patterns are 400, a
    /// `limit` past 200 clamps instead of failing, generated files stay out
    /// unless asked for, and context lines ride along.
    #[tokio::test]
    async fn search_is_bounded() {
        let h = Harness::new().await;
        let app = h.seed_app("search-app").await;
        with_node(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut seed = commit_put("src/needles.ts", "needle one\nneedle two\nneedle three\n");
        seed["puts"] = json!([
            {"path": "src/needles.ts", "content": "needle one\nneedle two\nneedle three\n"},
            {"path": "node_modules/dep/index.js", "content": "needle vendored\n"},
        ]);
        assert_eq!(
            req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(seed))
                .await
                .0,
            StatusCode::CREATED
        );
        let search = |q: &str| format!("/api/v1/projects/{}/search{q}", app.id);
        let (status, hits) = req(&h, "GET", &search("?query=needle"), Some(&rw), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(hits["matches"].as_array().map(Vec::len), Some(3));
        assert_eq!(hits["truncated"], false);
        // Generated files are skipped by default, included on request.
        let (status, hits) = req(
            &h,
            "GET",
            &search("?query=needle&paths=%2A.ts"),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(hits["matches"].as_array().map(Vec::len), Some(3));
        let (status, hits) = req(
            &h,
            "GET",
            &search("?query=needle&includeGenerated=true"),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(hits["matches"].as_array().map(Vec::len), Some(4));
        // A limit past the 200 cap clamps instead of failing.
        let (status, hits) = req(
            &h,
            "GET",
            &search("?query=needle&limit=1000"),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(hits["matches"].as_array().map(Vec::len), Some(3));
        // Bounds: overlong query, multiline query, too many patterns.
        for bad in [
            format!("?query={}", "q".repeat(600)),
            "?query=a%0Ab".to_string(),
            format!(
                "?query=needle&{}",
                (0..21)
                    .map(|i| format!("paths=p{i}"))
                    .collect::<Vec<_>>()
                    .join("&")
            ),
        ] {
            assert_eq!(
                req(&h, "GET", &search(&bad), Some(&rw), None).await.0,
                StatusCode::BAD_REQUEST,
                "{bad:?}"
            );
        }
        h.finish().await;
    }

    /// Archives are read-scoped (`project:read`), answer a one-hour presigned
    /// URL, and the object key carries the project id and the archived sha.
    #[tokio::test]
    async fn archive_presigned_scoped_expiring() {
        let h = Harness::new().await;
        let app = h.seed_app("arc-app").await;
        let other = h.seed_app("arc-other").await;
        seed_main(&h, &app.slug).await;
        let read = grant_token(&h, r#"["project:read"]"#, &app.id).await;
        let deploy = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let other_read = grant_token(&h, r#"["project:read"]"#, &other.id).await;
        let url = format!("/api/v1/projects/{}/archives", app.id);
        // No bearer: the grant middleware answers before any route runs.
        assert_eq!(
            req(&h, "POST", &url, None, Some(json!({}))).await.0,
            StatusCode::UNAUTHORIZED
        );
        // A grant for another project cannot archive this one (no oracle: 403).
        assert_eq!(
            req(&h, "POST", &url, Some(&other_read), Some(json!({})))
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        // A read-only grant can archive: the export is a read, not a deploy.
        let (status, archive) = req(&h, "POST", &url, Some(&read), Some(json!({}))).await;
        assert_eq!(status, StatusCode::OK);
        let sha = archive["sha"].as_str().expect("sha").to_string();
        assert_eq!(sha.len(), 40);
        assert!(
            archive["url"]
                .as_str()
                .unwrap_or("")
                .contains(&format!("archives/{}/{sha}.zip", app.id)),
            "{}",
            archive["url"]
        );
        let expires =
            chrono::DateTime::parse_from_rfc3339(archive["expiresAt"].as_str().expect("expiresAt"))
                .expect("rfc3339")
                .with_timezone(&chrono::Utc);
        let ttl = (expires - chrono::Utc::now()).num_seconds();
        assert!((3500..3700).contains(&ttl), "ttl {ttl}");
        // A deploy-only grant cannot export source: archives require read.
        let (status, _) = req(&h, "POST", &url, Some(&deploy), Some(json!({}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        h.finish().await;
    }

    /// Drafts the git layer cannot see stay out of every read: an invalid
    /// draft id is a 400 (never a resolve probe) and an unknown branch a 404.
    #[tokio::test]
    async fn read_refs_refuse_unknown() {
        let h = Harness::new().await;
        let app = h.seed_app("ref-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        assert_eq!(
            req(
                &h,
                "GET",
                &format!("/api/v1/projects/{}/tree?ref=refs/drafts/..", app.id),
                Some(&rw),
                None,
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            req(
                &h,
                "GET",
                &format!("/api/v1/projects/{}/tree?ref=never-pushed", app.id),
                Some(&rw),
                None,
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            req(
                &h,
                "GET",
                &format!("/api/v1/projects/{}/commits/deadbeef", app.id),
                Some(&rw),
                None,
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }

    /// Finding 1 (fail-before): a hostile `**` pattern must complete fast.
    /// The naive `segment_list_match` recursion is C(n+k,k) on consecutive
    /// `**`, so a 512-byte pattern hangs a worker with no timeout.
    #[tokio::test]
    async fn search_hostile_glob_completes_fast() {
        // Consecutive `**` is the blowup: each one fans out over every
        // remaining segment, so the naive recursion is C(n+k,k). A full
        // 512-byte run of `**` against a 25-segment path never finishes it.
        let pattern = vec!["**"; 40].join("/") + "/nomatch";
        assert!(pattern.len() <= 512, "{}", pattern.len());
        let path = (0..25)
            .map(|i| format!("seg{i:02}"))
            .collect::<Vec<_>>()
            .join("/")
            + "/file.ts";
        let done = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let mut hits = 0u32;
                for _ in 0..100 {
                    if glob_match(&pattern, &path) {
                        hits += 1;
                    }
                }
                hits
            }),
        )
        .await;
        assert!(done.is_ok(), "hostile glob did not finish in 5 s");
    }

    /// Finding 1 (fail-before): more than a handful of `**` segments in one
    /// search pattern is a 400, not a filter pass.
    #[tokio::test]
    async fn search_too_many_starstar_is_400() {
        let h = Harness::new().await;
        let app = h.seed_app("glob-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        // Separated `**` segments (consecutive runs collapse to one `**`,
        // which is why this pattern interleaves literals): five is over cap.
        let uri = format!(
            "/api/v1/projects/{}/search?query=index&paths=**/a/**/b/**/c/**/d/**/e",
            app.id
        );
        assert_eq!(
            req(&h, "GET", &uri, Some(&rw), None).await.0,
            StatusCode::BAD_REQUEST
        );
        h.finish().await;
    }

    /// A regex git cannot compile is the caller's mistake, not a 500; the
    /// same text as a fixed string still searches.
    #[tokio::test]
    async fn search_invalid_regex_is_400() {
        let h = Harness::new().await;
        let app = h.seed_app("regex-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        for (query, regex, expected, code) in [
            (
                "(unclosed",
                true,
                StatusCode::BAD_REQUEST,
                json!("invalid_argument"),
            ),
            (
                "x%7B99999%7D",
                true,
                StatusCode::BAD_REQUEST,
                json!("invalid_argument"),
            ),
            ("(unclosed", false, StatusCode::OK, json!(null)),
            ("ind.x", true, StatusCode::OK, json!(null)),
        ] {
            let uri = format!(
                "/api/v1/projects/{}/search?query={query}&regex={regex}",
                app.id
            );
            let (status, body) = req(&h, "GET", &uri, Some(&rw), None).await;
            assert_eq!(status, expected, "{query} regex={regex}");
            assert_eq!(body["code"], code, "{query} regex={regex}");
        }
        h.finish().await;
    }

    /// Finding 2 (fail-before): PUT over a pre-existing symlink must write a
    /// regular file (100644), never inherit 120000; 100755 still survives.
    #[tokio::test]
    async fn put_over_symlink_writes_regular_file() {
        let h = Harness::new().await;
        let app = h.seed_app("link-app").await;
        with_node(&h, &app.slug).await;
        let work = h.dir.join("work-link");
        std::fs::create_dir_all(work.join("src")).expect("worktree");
        std::fs::write(work.join("src/index.ts"), "export const a = 1;\n").expect("source");
        #[cfg(unix)]
        std::os::unix::fs::symlink("src/index.ts", work.join("link.ts")).expect("symlink");
        git(&work, &["init", "-q", "--initial-branch=main", "."]).await;
        git(&work, &["add", "-A"]).await;
        git(&work, &["commit", "-qm", "init"]).await;
        let sha = git(&work, &["rev-parse", "HEAD"]).await.trim().to_string();
        let bare = crate::git::forge::read_mirror(&h.state, &app.slug)
            .await
            .expect("mirror");
        git(
            &bare,
            &[
                "fetch",
                "-q",
                work.to_str().expect("work path"),
                "+refs/heads/*:refs/heads/*",
            ],
        )
        .await;
        crate::git::forge::publish_ref(&h.state, &app, "main", None, Some(&sha))
            .await
            .expect("publish main");
        let before = git(&bare, &["ls-tree", "HEAD", "--", "link.ts"]).await;
        assert!(before.starts_with("120000"), "{before}");
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let (status, _) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(commit_put("link.ts", "export const link = 1;\n")),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let after = git(&bare, &["ls-tree", "HEAD", "--", "link.ts"]).await;
        assert!(after.starts_with("100644"), "{after}");
        h.finish().await;
    }

    /// Minor (fail-before): control characters (including newline) in commit
    /// paths and tree prefixes are a 400, never a git argument.
    #[tokio::test]
    async fn control_chars_in_paths_are_400() {
        let h = Harness::new().await;
        let app = h.seed_app("ctl-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let (status, _) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(commit_put("a\nb.ts", "export const x = 1;\n")),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            req(
                &h,
                "GET",
                &format!("/api/v1/projects/{}/tree?prefix=a%0Ab", app.id),
                Some(&rw),
                None,
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
        h.finish().await;
    }

    /// Pins for one file must agree across every op kind: a `lineEdits` pin
    /// conflicting with a `put`/`edits` pin is the same 400 `edits`
    /// already answered, and a repeated pin dedupes instead of doubling.
    #[test]
    fn blob_pins_must_agree_across_op_kinds() {
        use axum::response::IntoResponse;
        let (pin_a, pin_b) = ("a".repeat(40), "b".repeat(40));
        let mut pins = Vec::new();
        push_blob_pin(&mut pins, "f.txt", "put", pin_a.clone()).unwrap();
        push_blob_pin(&mut pins, "f.txt", "line edit", pin_a.clone()).unwrap();
        assert_eq!(pins, vec![("f.txt".to_string(), pin_a.clone())]);
        let err = push_blob_pin(&mut pins, "f.txt", "insert", pin_b).unwrap_err();
        assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
        // Other files are unaffected.
        push_blob_pin(&mut pins, "g.txt", "insert", "c".repeat(40)).unwrap();
        assert_eq!(pins.len(), 2);
        // Limiter keys split by project, not by endpoint: commit and
        // archive share one budget per principal+project.
        assert_eq!(
            crate::service::git::mutation_limit_key("p", "a"),
            crate::service::git::mutation_limit_key("p", "a")
        );
        assert_ne!(
            crate::service::git::mutation_limit_key("p", "a"),
            crate::service::git::mutation_limit_key("p", "b")
        );
        assert_ne!(
            crate::service::builds::admission_limit_key("p", "a"),
            crate::service::builds::admission_limit_key("p", "b")
        );
    }

    /// Commit + archive share one per-principal-per-project budget (grants
    /// parity); past it both answer 429 with `Retry-After`.
    #[tokio::test]
    async fn commit_and_archive_rate_limited_per_principal() {
        let h = Harness::new().await;
        let app = h.seed_app("limit-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let bad_archive = json!({"ref": "refs/heads/no-such-branch"});
        for _ in 0..60 {
            assert_eq!(
                req(
                    &h,
                    "POST",
                    &format!("/api/v1/projects/{}/archives", app.id),
                    Some(&rw),
                    Some(bad_archive.clone()),
                )
                .await
                .0,
                StatusCode::NOT_FOUND
            );
        }
        let (status, _) = req(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/archives", app.id),
            Some(&rw),
            Some(bad_archive),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        // The same principal is spent on the commit endpoint too.
        let (status, _) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(commit_put("src/late.ts", "export const late = 1;\n")),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        h.finish().await;
    }

    /// The mutation budget is per principal *and* project: one principal
    /// spending the full 60/min on one project still gets a full budget on
    /// another (Outer's single service principal fronts every project).
    #[tokio::test]
    async fn commit_budget_is_per_project() {
        let h = Harness::new().await;
        let a = h.seed_app("budget-a").await;
        let b = h.seed_app("budget-b").await;
        seed_main(&h, &a.slug).await;
        seed_main(&h, &b.slug).await;
        // One principal holding a deploy+read grant on each project.
        let pid: String = {
            let id = crate::models::new_id();
            let now = crate::models::now_iso();
            sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES (?, 'agent', ?)")
                .bind(&id)
                .bind(&now)
                .execute(&h.state.pool)
                .await
                .unwrap();
            id
        };
        let mut tokens = Vec::new();
        for app in [&a, &b] {
            let token = crate::authority::mint_bearer();
            sqlx::query(
                "INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, project_id, created_at) \
                 VALUES (?, ?, ?, ?, 'project', ?, ?)",
            )
            .bind(crate::models::new_id())
            .bind(&pid)
            .bind(crate::authority::bearer_digest(&token))
            .bind(r#"["project:deploy","project:read"]"#)
            .bind(&app.id)
            .bind(crate::models::now_iso())
            .execute(&h.state.pool)
            .await
            .unwrap();
            tokens.push(token);
        }
        let bad_archive = json!({"ref": "refs/heads/no-such-branch"});
        for _ in 0..60 {
            assert_eq!(
                req(
                    &h,
                    "POST",
                    &format!("/api/v1/projects/{}/archives", a.id),
                    Some(&tokens[0]),
                    Some(bad_archive.clone()),
                )
                .await
                .0,
                StatusCode::NOT_FOUND
            );
        }
        assert_eq!(
            req(
                &h,
                "POST",
                &format!("/api/v1/projects/{}/archives", a.id),
                Some(&tokens[0]),
                Some(bad_archive.clone()),
            )
            .await
            .0,
            StatusCode::TOO_MANY_REQUESTS
        );
        // The sibling project under the same principal is untouched: a
        // full 60 requests still answer (here 404 on the bad ref), and
        // the 61st is the first 429.
        for _ in 0..60 {
            assert_eq!(
                req(
                    &h,
                    "POST",
                    &format!("/api/v1/projects/{}/archives", b.id),
                    Some(&tokens[1]),
                    Some(bad_archive.clone()),
                )
                .await
                .0,
                StatusCode::NOT_FOUND
            );
        }
        assert_eq!(
            req(
                &h,
                "POST",
                &format!("/api/v1/projects/{}/archives", b.id),
                Some(&tokens[1]),
                Some(bad_archive),
            )
            .await
            .0,
            StatusCode::TOO_MANY_REQUESTS
        );
        h.finish().await;
    }

    /// Finding 3 (fail-before): deleting the app purges its archive zips
    /// (`archives/<app_id>/`) and its commit idempotency rows.
    #[tokio::test]
    async fn delete_purges_archives_and_idempotency() {
        let h = Harness::new().await;
        let app = h.seed_app("wipe-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut keyed = commit_put("src/wiped.ts", "export const wiped = 1;\n");
        keyed["idempotencyKey"] = json!("wipe-1");
        let (status, _) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(keyed)).await;
        assert_eq!(status, StatusCode::CREATED);
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM commit_idempotency WHERE project_id = ?")
                .bind(&app.id)
                .fetch_one(&h.state.pool)
                .await
                .expect("receipt rows");
        assert_eq!(rows, 1);
        let (status, _) = req(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/archives", app.id),
            Some(&rw),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let prefix = format!("archives/{}/", app.id);
        assert!(
            h.s3_objects
                .lock()
                .unwrap()
                .keys()
                .any(|k| k.starts_with(&prefix)),
            "archive zip stored"
        );
        // A loaded runner may answer before the detached delete work is done
        // (202): the work's own end, not the answer, is the signal that the
        // app's rows and archives are gone. The archive wipe is its own
        // detached purge task spawned before the delete's end signal fires.
        let freed = crate::service::detached::finished(&format!("app:{}", app.id));
        let purged = crate::service::detached::finished(&format!("purge:{}", app.slug));
        let (status, _) = h
            .rest("DELETE", &format!("/v1/apps/{}", app.id), None)
            .await;
        assert!(
            matches!(status, StatusCode::NO_CONTENT | StatusCode::ACCEPTED),
            "delete answered {status}"
        );
        tokio::time::timeout(Duration::from_secs(120), async {
            freed.notified().await;
            purged.notified().await;
        })
        .await
        .expect("the delete never finished");
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM commit_idempotency WHERE project_id = ?")
                .bind(&app.id)
                .fetch_one(&h.state.pool)
                .await
                .expect("receipt rows after delete");
        assert_eq!(rows, 0, "idempotency rows go with the app");
        assert!(
            h.s3_objects
                .lock()
                .unwrap()
                .keys()
                .all(|k| !k.starts_with(&prefix)),
            "archive zips go with the app"
        );
        h.finish().await;
    }

    /// A delete that cannot finish within `DELETE_ANSWER_WITHIN` (here a
    /// deploy holds the claim) answers 202 with the running marker on the
    /// `/api/v1/apps` route, hides the app from reads immediately, and its
    /// detached work finishes once the claim frees.
    #[tokio::test]
    async fn delete_app_beyond_answer_budget_answers_202_and_finishes() {
        let h = Harness::new().await;
        let app = h.seed_app("busy-del-app").await;
        let claim = crate::deploy::claim_owned(&h.state.deploying, &app.id)
            .await
            .expect("fake deploy takes the claim");
        let freed = crate::service::detached::finished(&format!("app:{}", app.id));
        let purged = crate::service::detached::finished(&format!("purge:{}", app.slug));
        let (status, body) = h
            .rest("DELETE", &format!("/v1/apps/{}", app.id), None)
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "slow delete answers 202");
        assert_eq!(body["deleting"], json!(true));
        let (status, _) = h.rest("GET", &format!("/v1/apps/{}", app.id), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "a deleting app is hidden");
        drop(claim);
        tokio::time::timeout(Duration::from_secs(120), async {
            freed.notified().await;
            purged.notified().await;
        })
        .await
        .expect("the delete never finished");
        assert!(
            crate::db::get_app(&h.state.pool, &app.id)
                .await
                .expect("lookup")
                .is_none(),
            "the row is gone once the delete finishes"
        );
        h.finish().await;
    }
    /// History summaries and the detail view carry the commit body (the
    /// message after the subject line); subject-only messages read "".
    #[tokio::test]
    async fn history_and_detail_carry_body() {
        let h = Harness::new().await;
        let app = h.seed_app("body-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut put = commit_put("src/a.ts", "export const a = 1;\n");
        put["message"] = json!("add src/a.ts\n\nwhy this exists");
        let (status, c1) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(put)).await;
        assert_eq!(status, StatusCode::CREATED);
        let s1 = c1["sha"].as_str().expect("sha").to_string();
        let (status, log) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/history?ref=main", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let entry = log["commits"]
            .as_array()
            .expect("commits")
            .iter()
            .find(|c| c["sha"] == s1)
            .expect("commit in history");
        assert_eq!(entry["subject"], "add src/a.ts");
        assert_eq!(entry["body"], "why this exists");
        let seeded = log["commits"]
            .as_array()
            .expect("commits")
            .iter()
            .find(|c| c["subject"] == "init")
            .expect("seed commit in history");
        assert_eq!(seeded["body"], "");
        let (status, detail) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/commits/{s1}", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(detail["body"], "why this exists");
        assert_eq!(detail["commit"]["body"], "why this exists");
        h.finish().await;
    }

    /// Tree line counts are opt-in (`?lines=true`): absent without the flag,
    /// counted for small text blobs, null for binary.
    #[tokio::test]
    async fn tree_lines_are_opt_in() {
        use base64::Engine as _;
        let h = Harness::new().await;
        let app = h.seed_app("lines-app").await;
        seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let (status, _) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(json!({
                "message": "add text and binary",
                "author": {"name": "Agent", "email": "agent@example.com"},
                "puts": [
                    {"path": "src/two.ts", "content": "one\ntwo\n"},
                    {"path": "bin.dat", "contentBase64": base64::engine::general_purpose::STANDARD.encode("a\0b")},
                ],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let plain = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tree?ref=main", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(plain.0, StatusCode::OK);
        let text_entry = plain.1["files"]
            .as_array()
            .expect("files")
            .iter()
            .find(|f| f["path"] == "src/two.ts")
            .expect("text file listed");
        assert!(text_entry.get("lines").is_some(), "lines key present");
        assert!(text_entry["lines"].is_null(), "lines null without the flag");
        let counted = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tree?ref=main&lines=true", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(counted.0, StatusCode::OK);
        let files = counted.1["files"].as_array().expect("files").clone();
        let text_entry = files
            .iter()
            .find(|f| f["path"] == "src/two.ts")
            .expect("text file listed");
        assert_eq!(text_entry["lines"], 2);
        let bin_entry = files
            .iter()
            .find(|f| f["path"] == "bin.dat")
            .expect("binary listed");
        assert!(bin_entry["lines"].is_null(), "binary lines are null");
        // A prefix narrows the listing before the line pass.
        let (status, prefixed) = req(
            &h,
            "GET",
            &format!(
                "/api/v1/projects/{}/tree?ref=main&lines=true&prefix=src",
                app.id
            ),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let prefixed_files = prefixed["files"].as_array().expect("files");
        assert!(
            prefixed_files.iter().all(|f| f["path"]
                .as_str()
                .is_some_and(|p| p == "src" || p.starts_with("src/"))),
            "only the prefix is listed: {prefixed_files:?}"
        );
        let two = prefixed_files
            .iter()
            .find(|f| f["path"] == "src/two.ts")
            .expect("src/two.ts listed");
        assert_eq!(two["lines"], 2);
        // The file read owns `ref` only, but the tree-only keys it used to
        // share stay accepted (unknown query keys are ignored).
        let (status, blob) = req(
            &h,
            "GET",
            &format!(
                "/api/v1/projects/{}/files/src/two.ts?ref=main&lines=true&prefix=src",
                app.id
            ),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(blob["text"], "one\ntwo\n");
        h.finish().await;
    }

    /// A multipart subject paragraph belongs to `subject` alone: history,
    /// diff and the detail's nested commit carry the same `%b` body (its
    /// subject lines are never repeated), while the detail's legacy
    /// top-level body keeps its `%B` first-line split.
    #[tokio::test]
    async fn multipart_subject_body_matches_history_and_detail() {
        let h = Harness::new().await;
        let app = h.seed_app("multipart-body-app").await;
        let t0 = seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let mut separated = commit_put("src/a.ts", "aaa\n");
        separated["message"] = json!("deploy api\nand worker\n\nbecause reasons");
        let (status, c1) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(separated),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let s1 = c1["sha"].as_str().expect("sha").to_string();
        let mut unseparated = commit_put("src/b.ts", "bbb\n");
        unseparated["message"] = json!("quick fix\nwith detail");
        unseparated["parent"] = json!(s1.clone());
        let (status, c2) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(unseparated),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let s2 = c2["sha"].as_str().expect("sha").to_string();
        let (status, log) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/history?ref=main", app.id),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let commits = log["commits"].as_array().expect("commits");
        let first = commits
            .iter()
            .find(|c| c["sha"] == s1)
            .expect("separated commit");
        assert_eq!(first["subject"], "deploy api and worker");
        assert_eq!(first["body"], "because reasons");
        assert!(
            !first["body"]
                .as_str()
                .is_some_and(|b| b.contains("deploy api") || b.contains("and worker")),
            "a multipart subject is not repeated in body: {first:?}"
        );
        let second = commits
            .iter()
            .find(|c| c["sha"] == s2)
            .expect("unseparated commit");
        assert_eq!(second["subject"], "quick fix with detail");
        assert_eq!(second["body"], "", "no separate body reads empty");
        for (sha, subject, body, legacy) in [
            (
                &s1,
                "deploy api and worker",
                "because reasons",
                "and worker\n\nbecause reasons",
            ),
            (&s2, "quick fix with detail", "", "with detail"),
        ] {
            let (status, detail) = req(
                &h,
                "GET",
                &format!("/api/v1/projects/{}/commits/{sha}", app.id),
                Some(&rw),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(detail["commit"]["subject"], subject);
            assert_eq!(detail["commit"]["body"], body, "detail agrees with history");
            assert_eq!(detail["body"], legacy, "legacy top-level body is unchanged");
        }
        // The diff's commit list goes through the same `%b` normalization.
        let (status, diff) = req(
            &h,
            "GET",
            &format!(
                "/api/v1/projects/{}/diff?base={t0}&head={s1}&mode=two-dot",
                app.id
            ),
            Some(&rw),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let entry = diff["commits"]
            .as_array()
            .expect("commits")
            .iter()
            .find(|c| c["sha"] == s1)
            .expect("commit in diff");
        assert_eq!(entry["body"], "because reasons");
        h.finish().await;
    }

    /// Two-dot diffs compare the two trees literally (`git diff base head`):
    /// linear ranges agree with the three-dot default, reversed ranges show
    /// the removal, and divergent ranges show both sides. An unknown mode is
    /// a 400.
    #[tokio::test]
    async fn diff_two_dot_mode() {
        let h = Harness::new().await;
        let app = h.seed_app("twodot-app").await;
        let t0 = seed_main(&h, &app.slug).await;
        let rw = grant_token(&h, r#"["project:deploy","project:read"]"#, &app.id).await;
        let (status, c1) = req(
            &h,
            "POST",
            &commits_url(&app.id),
            Some(&rw),
            Some(commit_put("src/a.ts", "aaa\n")),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let s1 = c1["sha"].as_str().expect("sha").to_string();
        let mut second = commit_put("src/b.ts", "bbb\n");
        second["parent"] = json!(s1.clone());
        let (status, c2) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(second)).await;
        assert_eq!(status, StatusCode::CREATED);
        let s2 = c2["sha"].as_str().expect("sha").to_string();
        // One diff call: a macro, because a closure returning a future over
        // its borrowed query cannot name the lifetimes involved.
        macro_rules! diff {
            ($($arg:tt)*) => {
                req(
                    &h,
                    "GET",
                    &format!("/api/v1/projects/{}/diff{}", app.id, format!($($arg)*)),
                    Some(&rw),
                    None,
                )
                .await
            };
        }
        // Linear: the default three-dot and an explicit two-dot agree.
        let (status, three) = diff!("?base={t0}&head={s2}");
        assert_eq!(status, StatusCode::OK);
        let (status, two) = diff!("?base={t0}&head={s2}&mode=two-dot");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(three["patch"], two["patch"], "linear ranges agree");
        assert!(two.to_string().contains("src/a.ts"));
        assert!(two.to_string().contains("src/b.ts"));
        // An unknown mode is a 400, like any other malformed query value.
        let (status, _) = diff!("?base={t0}&head={s2}&mode=sideways");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Reversed: three-dot diffs the merge-base against itself (empty),
        // two-dot shows the removal.
        let (status, rev_three) = diff!("?base={s2}&head={t0}");
        assert_eq!(status, StatusCode::OK);
        assert!(rev_three["files"].as_array().expect("files").is_empty());
        assert_eq!(rev_three["patch"], "");
        let (status, rev_two) = diff!("?base={s2}&head={t0}&mode=two-dot");
        assert_eq!(status, StatusCode::OK);
        let rev_files = rev_two["files"].as_array().expect("files").clone();
        assert_eq!(rev_files.len(), 2);
        for entry in &rev_files {
            assert_eq!(entry["status"], "deleted");
        }
        assert!(rev_two["patch"].as_str().expect("patch").contains("-aaa"));
        assert!(rev_two["patch"].as_str().expect("patch").contains("-bbb"));
        // Divergent: a draft off the seed tip adds x.ts while main moved on.
        let mut draft = commit_put("src/x.ts", "xxx\n");
        draft["mode"] = json!("draft");
        draft["draft"] = json!("dx");
        draft["parent"] = json!(t0.clone());
        let (status, _) = req(&h, "POST", &commits_url(&app.id), Some(&rw), Some(draft)).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, div_three) = diff!("?base=main&head=refs/drafts/dx");
        assert_eq!(status, StatusCode::OK);
        let div_three_files = div_three["files"].as_array().expect("files");
        assert_eq!(div_three_files.len(), 1);
        assert_eq!(div_three_files[0]["path"], "src/x.ts");
        let (status, div_two) = diff!("?base=main&head=refs/drafts/dx&mode=two-dot");
        assert_eq!(status, StatusCode::OK);
        let div_two_files = div_two["files"].as_array().expect("files").clone();
        assert_eq!(div_two_files.len(), 3, "added x.ts plus removed a.ts/b.ts");
        let added = div_two_files
            .iter()
            .find(|f| f["path"] == "src/x.ts")
            .expect("x.ts listed");
        assert_eq!(added["status"], "added");
        assert!(div_two["patch"].as_str().expect("patch").contains("+xxx"));
        assert!(div_two["patch"].as_str().expect("patch").contains("-aaa"));
        h.finish().await;
    }
}
