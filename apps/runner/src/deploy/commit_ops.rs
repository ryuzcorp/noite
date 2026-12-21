// Derived from ryuzcorp/outer crates/outer/src/platform/git/commit.rs @
// feat/commit-edit-ops base (Apache-2.0): exact-match edits, line-anchored
// line edits and inserts, and unified-diff / Codex `*** Begin Patch` patch
// application. Outer change: none — this module is the server-side home of
// those semantics so Outer can delete its client-side mirror engine and
// send the ops straight through the commits API.
//
// The functions here are pure (no git IO): the caller preloads every base
// blob the ops read (through `content_paths` plus the existence sets from
// `patch_plan`), then `apply_ops` runs the same order with the same
// errors Outer's `apply_changes` produced. Refusals with facts the caller
// retries from are the typed [`CommitRefusal`]: its `Display` keeps the
// strings identical to Outer's `CommitError` displays on purpose (so prose
// readers keep working), while the API layer maps the variant — never the
// text — to a stable `code` plus a `details` object.

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, bail};

/// Most files one commit may touch through writes, edits, line edits and
/// inserts (a `patch` touches at most this many files).
pub const MAX_OP_FILES: usize = 100;
/// Largest `patch` input, in bytes.
pub const MAX_PATCH_BYTES: usize = 1024 * 1024;
/// Largest base blob an op may read, in bytes (checked before reading, so a
/// huge blob never lands in memory).
pub const MAX_TEXT_BYTES: usize = 256 * 1024;
/// Largest decoded total across one commit's writes and op results.
pub const MAX_COMMIT_BYTES: usize = 25 * 1024 * 1024;
/// Most lines [`ClosestRegion::text`] carries: the hint stays scannable.
pub const MAX_CLOSEST_LINES: usize = 15;
/// Most `old` lines the zero-match hint compares: the search costs file
/// windows × distinct `old` lines, so an uncapped `old` (bounded only by
/// the body cap) turns one zero-match edit into seconds of CPU. A larger
/// `old` skips the hint; the match count still reports.
pub const MAX_CLOSEST_OLD_LINES: usize = 256;
/// Total hint work units (file windows × distinct `old` lines) one
/// [`apply_edits`] call spends across all its failing edits. A spent budget
/// skips the remaining hints; the match counts still report.
pub const MAX_CLOSEST_WORK_PER_REQUEST: u64 = 4_000_000;

/// One exact-match replacement in the file at the base commit.
#[derive(Debug, Clone)]
pub struct EditOp {
    pub path: String,
    pub old: String,
    pub new: String,
    pub replace_all: bool,
}

/// One line-range replacement in the file at the base commit. Lines are
/// 1-based and match `read_files` numbering; the range is inclusive, and
/// an empty `new` deletes the lines.
#[derive(Debug, Clone)]
pub struct LineEditOp {
    pub path: String,
    pub start_line: u64,
    pub end_line: u64,
    pub new: String,
}

/// One insertion after a line in the file at the base commit.
/// `after_line` 0 is the top of the file; `after_line` N (the file's line
/// count) appends.
#[derive(Debug, Clone)]
pub struct InsertOp {
    pub path: String,
    pub after_line: u64,
    pub text: String,
}

/// One blob re-pointed within the tree, without reading its content.
#[derive(Debug, Clone)]
pub struct MoveOp {
    pub from: String,
    pub to: String,
}

/// One exact-match edit that failed: its index into the request's `edits`,
/// the match count (0, or more than one without `replace_all`), and — for
/// zero matches — the file region the `old` text most resembles.
#[derive(Debug, Clone)]
pub struct EditFailure {
    /// Index into the request's `edits` array (0-based).
    pub index: usize,
    /// Repo-relative path of the file the edit targeted.
    pub path: String,
    /// How many times `old` occurred in the base file.
    pub matches: usize,
    /// The best-matching window, for zero matches only.
    pub closest: Option<ClosestRegion>,
}

/// The file window a zero-match edit most resembles: 1-based inclusive
/// line numbers with the window rendered as numbered text (at most
/// [`MAX_CLOSEST_LINES`] lines, in `read_files` numbering).
#[derive(Debug, Clone)]
pub struct ClosestRegion {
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

/// Every way a commit op can be refused with facts the caller retries from.
/// The `Display` is the refusal message the API renders (byte-identical to
/// the historical strings Outer matched on, so prose readers keep working);
/// the API layer maps the variant to a stable `code` plus a `details`
/// object built from these same fields, never by parsing the message.
#[derive(Debug, Clone)]
pub enum CommitRefusal {
    /// The ref moved since the caller read it: which ref, its current tip
    /// (`None` when the ref still does not exist) and the expected tip.
    TipMoved {
        refname: String,
        current: Option<String>,
        expected: String,
    },
    /// A per-file blob pin went stale: the path, the expected blob, and
    /// the current blob (`None` when the file is now absent).
    BlobConflict {
        path: String,
        expected: String,
        current: Option<String>,
    },
    /// Exact-match edits that failed, in request order (all of them, so
    /// the caller fixes every edit in one retry). Counts always report;
    /// `closest` quotes file text only when the caller could read the file.
    EditMismatches { failures: Vec<EditFailure> },
    /// A line-range replacement past the end of the file, with the
    /// requested range and the file's line count.
    LineRangeOutOfRange {
        path: String,
        start_line: u64,
        end_line: u64,
        total: u64,
    },
    /// An insertion past the end of the file, with the requested line and
    /// the file's line count.
    InsertOutOfRange {
        path: String,
        after_line: u64,
        total: u64,
    },
    /// Two line edits on one file overlap (or an insert lands inside a
    /// replaced range).
    OverlappingLines { path: String },
    /// One patch hunk did not apply: the file, the 1-based hunk number
    /// and the reason (line numbers and counts only, never file text).
    PatchReject {
        file: String,
        hunk: usize,
        reason: String,
    },
    /// An op read a base file that is not there.
    FileNotFound { path: String },
    /// A caller-supplied base (`parent`, `fromSha` or `copyTreeFrom`) does
    /// not resolve: the base it named and the ref's current tip (`None`
    /// when the ref starts empty).
    UnknownBase {
        base: String,
        current: Option<String>,
    },
}

impl std::fmt::Display for CommitRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TipMoved {
                refname,
                current,
                expected,
            } => write!(
                f,
                "tip moved under this update: {refname} is {current:?}, expected {expected}"
            ),
            Self::BlobConflict {
                path,
                expected,
                current,
            } => match current {
                Some(current) => write!(
                    f,
                    "blob conflict in {path}: expected {expected}, current {current}"
                ),
                None => write!(
                    f,
                    "blob conflict in {path}: expected {expected}, current <deleted>"
                ),
            },
            Self::EditMismatches { failures } => write!(f, "{}", edit_mismatches_message(failures)),
            Self::LineRangeOutOfRange {
                path,
                start_line,
                end_line,
                total,
            } => write!(
                f,
                "line range {start_line}-{end_line} in {path} is out of range (the file has {total} lines)"
            ),
            Self::InsertOutOfRange {
                path,
                after_line,
                total,
            } => write!(
                f,
                "insert after line {after_line} in {path} is out of range (the file has {total} lines)"
            ),
            Self::OverlappingLines { path } => write!(
                f,
                "overlapping line edits in {path}: ranges must not overlap, and inserts must not land inside a replaced range"
            ),
            Self::PatchReject { file, hunk, reason } => {
                write!(f, "patch hunk {hunk} in {file} does not apply: {reason}")
            }
            Self::FileNotFound { path } => write!(f, "{path} not found"),
            Self::UnknownBase { base, current } => write!(
                f,
                "unknown base {base:?}; current tip is {current:?}"
            ),
        }
    }
}

impl std::error::Error for CommitRefusal {}

fn edit_mismatches_message(failures: &[EditFailure]) -> String {
    // Byte-identical to Outer's `EditMismatches` display: failures join
    // with `"; "` after a leading space each (`";  "` between failures).
    let mut out = String::from("exact edits do not match:");
    for (i, failure) in failures.iter().enumerate() {
        if i > 0 {
            out.push_str("; ");
        }
        out.push(' ');
        if failure.matches == 0 {
            out.push_str(&format!(
                "edit {} in {:?} matched 0 times (need exactly 1, or set replace_all)",
                failure.index, failure.path,
            ));
            if let Some(closest) = &failure.closest {
                out.push_str(&format!(
                    "; closest lines {}-{}:\n{}",
                    closest.start_line, closest.end_line, closest.text,
                ));
                if closest.whitespace_only {
                    out.push_str(&format!(
                        "\ndiffers only in whitespace; use line_edits lines {}-{} instead",
                        closest.start_line, closest.end_line,
                    ));
                } else {
                    out.push_str(&format!(
                        "\nadjust `old` to match that text, or use line_edits lines {}-{}",
                        closest.start_line, closest.end_line,
                    ));
                }
            }
        } else {
            out.push_str(&format!(
                "edit {} in {:?} matched {} times (need exactly 1, or set replace_all)",
                failure.index, failure.path, failure.matches,
            ));
        }
    }
    out
}

/// Shape validation for the op side of a commit: caps, single-file rules
/// and move shape. Mirrors the op-related half of Outer's
/// `validate_request` in the same order, so the first refusal matches.
#[allow(clippy::too_many_arguments)]
pub fn validate_op_shape(
    write_count: usize,
    edits: &[EditOp],
    line_edits: &[LineEditOp],
    inserts: &[InsertOp],
    patch: Option<&str>,
    write_paths: &HashSet<String>,
    deletes: &[String],
    moves: &[MoveOp],
) -> anyhow::Result<()> {
    let touched = write_count + edits.len() + line_edits.len() + inserts.len();
    if touched > MAX_OP_FILES {
        bail!("commit exceeds {MAX_OP_FILES} combined writes, edits, line edits and inserts (got {touched})");
    }
    if let Some(patch) = patch {
        if touched > 0 || !moves.is_empty() || !deletes.is_empty() {
            bail!(
                "a commit carrying patch cannot also carry writes, edits, line edits, inserts, deletes or moves"
            );
        }
        if patch.len() > MAX_PATCH_BYTES {
            bail!(
                "patch is too large ({} bytes, over {MAX_PATCH_BYTES})",
                patch.len()
            );
        }
        if patch.trim().is_empty() {
            bail!("bad patch: patch is empty");
        }
    }
    let line_touched = |path: &str| {
        line_edits.iter().any(|e| e.path == path) || inserts.iter().any(|i| i.path == path)
    };
    for e in edits {
        if e.old.is_empty() {
            bail!("invalid edit in {}: `old` must not be empty", e.path);
        }
        if write_paths.contains(&e.path) {
            bail!(
                "{} is both written and edited in one commit — a draft ships as one commit, so the rule spans every stage call: keep the write or the edit, not both; put the final content in one write, or ship/discard the draft and start over",
                e.path
            );
        }
    }
    for e in line_edits {
        if e.start_line < 1 {
            bail!("invalid edit in {}: start_line is 1-based", e.path);
        }
        if e.end_line < e.start_line {
            bail!(
                "invalid edit in {}: end_line must not precede start_line",
                e.path
            );
        }
        if write_paths.contains(&e.path) {
            bail!(
                "{} is both written and edited in one commit — a draft ships as one commit, so the rule spans every stage call: keep the write or the edit, not both; put the final content in one write, or ship/discard the draft and start over",
                e.path
            );
        }
        if deletes.iter().any(|d| d == &e.path) {
            bail!(
                "{} is both written and deleted in one commit — a draft ships as one commit, so the rule spans every stage call: keep the write or the delete, not both; ship/discard the draft and start over",
                e.path
            );
        }
    }
    for i in inserts {
        if write_paths.contains(&i.path) {
            bail!(
                "{} is both written and edited in one commit — a draft ships as one commit, so the rule spans every stage call: keep the write or the edit, not both; put the final content in one write, or ship/discard the draft and start over",
                i.path
            );
        }
        if deletes.iter().any(|d| d == &i.path) {
            bail!(
                "{} is both written and deleted in one commit — a draft ships as one commit, so the rule spans every stage call: keep the write or the delete, not both; ship/discard the draft and start over",
                i.path
            );
        }
    }
    // Exact edits apply before line replaces and inserts, so a same-file
    // mix would interpret line numbers against the already-edited text.
    // Refuse it: the caller retries as two commits.
    for e in edits {
        if line_touched(&e.path) {
            bail!(
                "{} mixes exact edits with line edits or inserts in one commit; send them as separate commits",
                e.path
            );
        }
    }
    validate_line_overlap(line_edits, inserts)?;
    validate_moves(moves, write_paths, deletes, edits, line_edits, inserts)?;
    Ok(())
}

/// Line replaces in one file must not overlap, and an insert must not land
/// strictly inside a replaced range (its line would not survive).
fn validate_line_overlap(line_edits: &[LineEditOp], inserts: &[InsertOp]) -> anyhow::Result<()> {
    let mut ranges: HashMap<&str, Vec<(u64, u64)>> = HashMap::new();
    for e in line_edits {
        ranges
            .entry(e.path.as_str())
            .or_default()
            .push((e.start_line, e.end_line));
    }
    for (path, mut spans) in ranges {
        spans.sort();
        for w in spans.windows(2) {
            if w[0].1 >= w[1].0 {
                return Err(CommitRefusal::OverlappingLines {
                    path: path.to_string(),
                }
                .into());
            }
        }
    }
    for i in inserts {
        if line_edits
            .iter()
            .any(|e| e.path == i.path && e.start_line <= i.after_line && i.after_line < e.end_line)
        {
            return Err(CommitRefusal::OverlappingLines {
                path: i.path.clone(),
            }
            .into());
        }
    }
    Ok(())
}

/// Reject bad file moves: same path, duplicate ends, a `from` that is also
/// written, edited (exact, line or insert) or deleted, and a `to` that is
/// also edited (an edit needs the base blob the move would clobber or
/// replace, so the pair can never land). A write or a delete targeting a
/// move's `to` stays allowed: the tree build applies moves first, so the
/// write wins and the delete removes the moved blob — long-standing Noite
/// behavior the `web_commit_moves_files` test pins. A `to` that is another
/// move's `from` stays allowed: that is a chain (or swap), resolved from
/// the parent tree. The parent-tree checks (a `from` must be a blob, a `to`
/// must be free) happen when the commit builds.
fn validate_moves(
    moves: &[MoveOp],
    write_paths: &HashSet<String>,
    deletes: &[String],
    edits: &[EditOp],
    line_edits: &[LineEditOp],
    inserts: &[InsertOp],
) -> anyhow::Result<()> {
    let edited = |path: &str| {
        edits.iter().any(|e| e.path == path)
            || line_edits.iter().any(|e| e.path == path)
            || inserts.iter().any(|i| i.path == path)
    };
    let mut froms = HashSet::new();
    let mut tos = HashSet::new();
    for m in moves {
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
        if write_paths.contains(&m.from) || edited(&m.from) {
            bail!("invalid move: {} is also written", m.from);
        }
        if edited(&m.to) {
            bail!("invalid move: {} is also edited", m.to);
        }
    }
    Ok(())
}

/// Every base-tree path whose text the ops read: all edit/line/insert
/// paths, plus a patch's modify sides and the hunks-carrying sides of its
/// deletes and renames (adds read nothing; a hunk-less delete or rename
/// only needs existence). The caller loads these blobs (with the size cap
/// and UTF-8 checks) before calling `apply_ops`.
pub fn content_paths(
    edits: &[EditOp],
    line_edits: &[LineEditOp],
    inserts: &[InsertOp],
    patch: Option<&str>,
) -> anyhow::Result<Vec<String>> {
    let mut paths = Vec::new();
    for e in edits {
        paths.push(e.path.clone());
    }
    for e in line_edits {
        paths.push(e.path.clone());
    }
    for i in inserts {
        paths.push(i.path.clone());
    }
    if let Some(patch) = patch {
        for f in parse_patch(patch)? {
            match patch_kind(&f)? {
                PatchKind::Add(_) => {}
                PatchKind::Delete(path) => {
                    if !f.hunks.is_empty() {
                        paths.push(path);
                    }
                }
                PatchKind::Modify(path) => paths.push(path),
                PatchKind::Rename { from, .. } => {
                    if !f.hunks.is_empty() {
                        paths.push(from);
                    }
                }
            }
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// A parsed patch's plan: what each file block does plus the existence
/// facts the caller checks against the parent tree (adds and rename
/// targets must be absent; deletes and rename sources must be blobs).
pub struct PatchPlan {
    /// `(path, must_exist_as_blob)` for old sides the caller reads.
    pub need_blob: Vec<String>,
    /// Add targets and rename targets: must be absent from the parent tree.
    pub need_absent: Vec<String>,
}

/// One parsed patch file plus what it does: the caller matches on `kind`
/// and never touches the hunks directly.
pub struct PlannedFile {
    pub kind: PatchKind,
    hunks: Vec<Hunk>,
}

/// Resolve what a parsed patch does and what the caller must check, before
/// anything is read. A patch-only commit carries nothing else, so no
/// cross-checks with writes or deletes apply here.
pub fn patch_plan(patch: &str) -> anyhow::Result<(Vec<PlannedFile>, PatchPlan)> {
    let parsed = parse_patch(patch)?;
    if parsed.is_empty() {
        bail!("bad patch: patch touches no files");
    }
    if parsed.len() > MAX_OP_FILES {
        bail!(
            "commit exceeds {MAX_OP_FILES} combined writes, edits, line edits and inserts (got {})",
            parsed.len()
        );
    }
    let mut kinds: Vec<PlannedFile> = Vec::with_capacity(parsed.len());
    let mut seen = HashSet::new();
    let mut plan = PatchPlan {
        need_blob: Vec::new(),
        need_absent: Vec::new(),
    };
    for f in &parsed {
        let kind = patch_kind(f)?;
        let target = match &kind {
            PatchKind::Add(p) | PatchKind::Delete(p) | PatchKind::Modify(p) => p.clone(),
            PatchKind::Rename { to, .. } => to.clone(),
        };
        // Paths are validated by the caller before they touch git; re-check
        // here is belt and braces for direct users of this module.
        validate_op_path(&target)?;
        if !seen.insert(target.clone()) {
            bail!("bad patch: patch touches {target} twice");
        }
        match &kind {
            PatchKind::Add(p) => plan.need_absent.push(p.clone()),
            PatchKind::Delete(p) => plan.need_blob.push(p.clone()),
            PatchKind::Modify(_) => {}
            PatchKind::Rename { from, to } => {
                plan.need_blob.push(from.clone());
                plan.need_absent.push(to.clone());
            }
        }
        kinds.push(PlannedFile {
            kind,
            hunks: f.hunks.clone(),
        });
    }
    Ok((kinds, plan))
}

/// Apply every parsed file against the preloaded base texts. `is_blob` maps
/// every add target, delete path and rename side to whether a blob sits at
/// that path in the parent tree (the caller checks the tree; this stays
/// pure). Results accumulate in local vectors and extend the outputs only
/// on full success, so a rejected hunk fails the whole commit atomically.
#[allow(clippy::too_many_arguments)]
pub fn apply_patch_files(
    planned: &[PlannedFile],
    base: &HashMap<String, String>,
    is_blob: &HashMap<String, bool>,
    files: &mut Vec<(String, Vec<u8>)>,
    deletes: &mut Vec<String>,
    moves: &mut Vec<MoveOp>,
    total: &mut usize,
) -> anyhow::Result<()> {
    let mut new_files = Vec::new();
    let mut new_deletes = Vec::new();
    let mut new_moves = Vec::new();
    for planned in planned {
        apply_patch_file(
            base,
            is_blob,
            planned,
            &mut new_files,
            &mut new_deletes,
            &mut new_moves,
            total,
        )?;
    }
    files.extend(new_files);
    deletes.extend(new_deletes);
    moves.extend(new_moves);
    Ok(())
}

/// Apply one parsed file: check existence against the parent tree, run the
/// hunks, and stage the result.
#[allow(clippy::too_many_arguments)]
fn apply_patch_file(
    base: &HashMap<String, String>,
    is_blob: &HashMap<String, bool>,
    planned: &PlannedFile,
    files: &mut Vec<(String, Vec<u8>)>,
    deletes: &mut Vec<String>,
    moves: &mut Vec<MoveOp>,
    total: &mut usize,
) -> anyhow::Result<()> {
    let kind = &planned.kind;
    let hunks = &planned.hunks;
    match kind {
        PatchKind::Add(path) => {
            if is_blob.get(path).copied().unwrap_or(false) {
                bail!("bad patch: {path} already exists; a patch can only add new files");
            }
            let (lines, trailing) = apply_hunks(&[], false, hunks, path)?;
            let mut content = lines.join("\n");
            if trailing {
                content.push('\n');
            }
            push_text_result(path, content, files, total)?;
        }
        PatchKind::Delete(path) => {
            if !is_blob.get(path).copied().unwrap_or(false) {
                return Err(CommitRefusal::FileNotFound { path: path.clone() }.into());
            }
            if !hunks.is_empty() {
                // A delete hunk removes every line; anything left behind
                // means the hunk is stale.
                let text = base
                    .get(path)
                    .ok_or_else(|| CommitRefusal::FileNotFound { path: path.clone() })?;
                let old: Vec<String> = text.lines().map(str::to_string).collect();
                let (lines, _) = apply_hunks(&old, text.ends_with('\n'), hunks, path)?;
                if !lines.is_empty() {
                    return Err(CommitRefusal::PatchReject {
                        file: path.clone(),
                        hunk: hunks.len(),
                        reason: "delete hunk leaves lines behind".to_string(),
                    }
                    .into());
                }
            }
            deletes.push(path.clone());
        }
        PatchKind::Modify(path) => {
            let text = base
                .get(path)
                .ok_or_else(|| CommitRefusal::FileNotFound { path: path.clone() })?;
            let old: Vec<String> = text.lines().map(str::to_string).collect();
            let (lines, trailing) = apply_hunks(&old, text.ends_with('\n'), hunks, path)?;
            let mut content = lines.join("\n");
            if trailing {
                content.push('\n');
            }
            push_text_result(path, content, files, total)?;
        }
        PatchKind::Rename { from, to } => {
            if !is_blob.get(from).copied().unwrap_or(false) {
                return Err(CommitRefusal::FileNotFound { path: from.clone() }.into());
            }
            if is_blob.get(to).copied().unwrap_or(false) {
                bail!("bad patch: {to} already exists");
            }
            if hunks.is_empty() {
                moves.push(MoveOp {
                    from: from.clone(),
                    to: to.clone(),
                });
            } else {
                let text = base
                    .get(from)
                    .ok_or_else(|| CommitRefusal::FileNotFound { path: from.clone() })?;
                let old: Vec<String> = text.lines().map(str::to_string).collect();
                let (lines, trailing) = apply_hunks(&old, text.ends_with('\n'), hunks, to)?;
                let mut content = lines.join("\n");
                if trailing {
                    content.push('\n');
                }
                // The move re-points the blob and the write carries the
                // modified content; the tree build applies moves first.
                moves.push(MoveOp {
                    from: from.clone(),
                    to: to.clone(),
                });
                let len = content.len();
                if len > MAX_TEXT_BYTES {
                    bail!("{to} exceeds {MAX_TEXT_BYTES} bytes");
                }
                if content.as_bytes().contains(&0) {
                    bail!("{to} looks binary (NUL byte in text)");
                }
                *total = total.saturating_add(len);
                if *total > MAX_COMMIT_BYTES {
                    bail!("commit exceeds 25 MB of files");
                }
                files.push((to.clone(), content.into_bytes()));
            }
        }
    }
    Ok(())
}

/// Reject worktree escapes and git internals before a path touches git.
pub fn validate_op_path(path: &str) -> anyhow::Result<()> {
    let bad = |reason: &str| anyhow!("bad path {path:?}: {reason}");
    if path.is_empty() {
        return Err(bad("must not be empty"));
    }
    if path.chars().count() > 512 {
        return Err(bad("longer than 512 chars"));
    }
    if path.starts_with('/') {
        return Err(bad("must be relative, not absolute"));
    }
    if path.contains('\\') {
        return Err(bad("must not contain backslashes"));
    }
    if path.contains('\0') {
        return Err(bad("must not contain NUL"));
    }
    for comp in path.split('/') {
        if comp.is_empty() {
            return Err(bad("must not contain empty segments"));
        }
        if comp == "." {
            return Err(bad("must not contain `.`"));
        }
        if comp == ".." {
            return Err(bad("must not escape with `..`"));
        }
        if comp == ".git" {
            return Err(bad("must not touch `.git`"));
        }
    }
    Ok(())
}

/// Apply exact-match edits against the preloaded base texts. A file may
/// carry several edits: they apply in request order, each against the text
/// the previous ones left, so an `old` quoted from the file as read still
/// matches unless an earlier edit rewrote it. `old` must occur exactly
/// once unless `replace_all` (then at least once).
///
/// Every edit is checked before any is applied, so one bad `old` never
/// hides another: all failures come back in one error. A failed edit
/// leaves its file's text unchanged for the edits after it.
pub fn apply_edits(
    base: &HashMap<String, String>,
    edits: &[EditOp],
    include_closest: bool,
) -> anyhow::Result<Vec<(String, String)>> {
    if edits.is_empty() {
        return Ok(Vec::new());
    }
    let mut failures = Vec::new();
    let mut hint_work = MAX_CLOSEST_WORK_PER_REQUEST;
    // Path → evolving text, in first-edit order so results are deterministic.
    let mut texts: Vec<(String, String)> = Vec::new();
    for (index, e) in edits.iter().enumerate() {
        let slot = match texts.iter().position(|(path, _)| *path == e.path) {
            Some(slot) => slot,
            None => {
                let content = base
                    .get(&e.path)
                    .ok_or_else(|| CommitRefusal::FileNotFound {
                        path: e.path.clone(),
                    })?;
                texts.push((e.path.clone(), content.clone()));
                texts.len() - 1
            }
        };
        let content = &texts[slot].1;
        let count = content.matches(&e.old).count();
        if count == 0 || (!e.replace_all && count > 1) {
            failures.push(EditFailure {
                index,
                path: e.path.clone(),
                matches: count,
                closest: (count == 0 && include_closest)
                    .then(|| closest_region(content, &e.old, &mut hint_work))
                    .flatten(),
            });
            continue;
        }
        let next = if e.replace_all {
            content.replace(&e.old, &e.new)
        } else {
            content.replacen(&e.old, &e.new, 1)
        };
        texts[slot].1 = next;
    }
    if !failures.is_empty() {
        return Err(CommitRefusal::EditMismatches { failures }.into());
    }
    Ok(texts)
}

/// Collapse every whitespace run: two lines that differ only in
/// indentation or spacing compare equal, so the closest-window search
/// forgives them.
fn squish(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The window of `content`'s lines that best matches `old`: the window with
/// the most whitespace-normalised lines in common (multiset overlap, first
/// window wins ties). `None` when either side has no lines. The window is
/// `old`'s line count wide (or the whole file when shorter) and shows at
/// most [`MAX_CLOSEST_LINES`] lines.
///
/// Bounded work: an `old` past [`MAX_CLOSEST_OLD_LINES`] lines skips the
/// hint, and each call charges file windows × distinct `old` lines against
/// `budget` (shared across one request's failing edits), skipping the hint
/// when the budget is spent. Skipped hints return `None`; counts still
/// report, so the refusal never depends on the hint.
fn closest_region(content: &str, old: &str, budget: &mut u64) -> Option<ClosestRegion> {
    let old_lines: Vec<&str> = old.lines().collect();
    if old_lines.is_empty() || old_lines.len() > MAX_CLOSEST_OLD_LINES {
        return None;
    }
    let file_lines: Vec<&str> = content.lines().collect();
    if file_lines.is_empty() {
        return None;
    }
    let old_norm: Vec<String> = old_lines.iter().map(|l| squish(l)).collect();
    let mut need: HashMap<&str, usize> = HashMap::new();
    for line in &old_norm {
        *need.entry(line.as_str()).or_default() += 1;
    }
    let work = file_lines.len() as u64 * need.len().max(1) as u64;
    if work > *budget {
        return None;
    }
    *budget -= work;
    let file_norm: Vec<String> = file_lines.iter().map(|l| squish(l)).collect();
    let width = old_norm.len().min(file_norm.len());
    let overlap = |have: &HashMap<&str, usize>| -> usize {
        need.iter()
            .map(|(line, n)| (*n).min(have.get(line).copied().unwrap_or(0)))
            .sum()
    };
    let mut have: HashMap<&str, usize> = HashMap::new();
    for line in &file_norm[..width] {
        *have.entry(line.as_str()).or_default() += 1;
    }
    let mut best = 0usize;
    let mut best_score = overlap(&have);
    for start in 1..=(file_norm.len() - width) {
        let out = file_norm[start - 1].as_str();
        if let Some(left) = have.get_mut(out) {
            *left -= 1;
            if *left == 0 {
                have.remove(out);
            }
        }
        let pushed = file_norm[start + width - 1].as_str();
        *have.entry(pushed).or_default() += 1;
        let score = overlap(&have);
        if score > best_score {
            best_score = score;
            best = start;
        }
    }
    let end = best + width;
    let shown = end.min(best + MAX_CLOSEST_LINES);
    let text: Vec<String> = file_lines[best..shown]
        .iter()
        .enumerate()
        .map(|(i, line)| format!("{}│ {line}", best + i + 1))
        .collect();
    let whitespace_only = width == old_norm.len()
        && file_norm[best..end] == old_norm[..]
        && file_lines[best..end] != old_lines[..];
    Some(ClosestRegion {
        start_line: (best + 1) as u64,
        end_line: shown as u64,
        text: text.join("\n"),
        whitespace_only,
    })
}

/// Check one produced text file against the caps and account its bytes,
/// like an exact-match edit result.
pub fn push_text_result(
    path: &str,
    content: String,
    files: &mut Vec<(String, Vec<u8>)>,
    total: &mut usize,
) -> anyhow::Result<()> {
    if content.len() > MAX_TEXT_BYTES {
        bail!("{path} exceeds {MAX_TEXT_BYTES} bytes");
    }
    if content.as_bytes().contains(&0) {
        bail!("{path} looks binary (NUL byte in text)");
    }
    *total = total.saturating_add(content.len());
    if *total > MAX_COMMIT_BYTES {
        bail!("commit exceeds 25 MB of files");
    }
    match files.iter_mut().find(|(p, _)| p == path) {
        Some(slot) => slot.1 = content.into_bytes(),
        None => files.push((path.to_string(), content.into_bytes())),
    }
    Ok(())
}

/// Apply line replaces and inserts for every touched file in one ascending
/// pass over the original `read_files` numbering: replaces run first at
/// their range, inserts run after the line they follow (several inserts at
/// one line run in input order). An insert after a replaced range's last
/// line lands after the new block.
///
/// Line ops edit lines, not the file terminator: the trailing-newline state
/// is preserved (an empty result stays empty). The only exception is an
/// empty file, which has no state to preserve: there the inserted text's
/// ending decides.
pub fn apply_line_ops(
    base: &HashMap<String, String>,
    line_edits: &[LineEditOp],
    inserts: &[InsertOp],
    files: &mut Vec<(String, Vec<u8>)>,
    total: &mut usize,
) -> anyhow::Result<()> {
    if line_edits.is_empty() && inserts.is_empty() {
        return Ok(());
    }
    let mut order: Vec<&str> = Vec::new();
    let mut grouped: HashMap<&str, (Vec<&LineEditOp>, Vec<&InsertOp>)> = HashMap::new();
    for e in line_edits {
        grouped
            .entry(e.path.as_str())
            .or_insert_with(|| {
                order.push(e.path.as_str());
                (Vec::new(), Vec::new())
            })
            .0
            .push(e);
    }
    for i in inserts {
        grouped
            .entry(i.path.as_str())
            .or_insert_with(|| {
                order.push(i.path.as_str());
                (Vec::new(), Vec::new())
            })
            .1
            .push(i);
    }
    for path in order {
        let (replaces, insertions) = &grouped[path];
        let base_text = base.get(path).ok_or_else(|| anyhow!("{path} not found"))?;
        let lines: Vec<&str> = base_text.lines().collect();
        let n = lines.len() as u64;
        let base_trailing = base_text.ends_with('\n');
        let mut reps: Vec<&LineEditOp> = replaces.to_vec();
        reps.sort_by_key(|e| e.start_line);
        for e in &reps {
            if e.end_line > n {
                return Err(CommitRefusal::LineRangeOutOfRange {
                    path: path.to_string(),
                    start_line: e.start_line,
                    end_line: e.end_line,
                    total: n,
                }
                .into());
            }
        }
        for i in insertions.iter() {
            if i.after_line > n {
                return Err(CommitRefusal::InsertOutOfRange {
                    path: path.to_string(),
                    after_line: i.after_line,
                    total: n,
                }
                .into());
            }
        }
        let mut out: Vec<String> = Vec::new();
        for i in insertions.iter().filter(|i| i.after_line == 0) {
            out.extend(i.text.lines().map(str::to_string));
        }
        let mut ri = 0usize;
        let mut line = 1u64;
        while line <= n {
            if ri < reps.len() && reps[ri].start_line == line {
                let e = reps[ri];
                out.extend(e.new.lines().map(str::to_string));
                for i in insertions.iter().filter(|i| i.after_line == e.end_line) {
                    out.extend(i.text.lines().map(str::to_string));
                }
                line = e.end_line + 1;
                ri += 1;
                continue;
            }
            out.push(lines[(line - 1) as usize].to_string());
            for i in insertions.iter().filter(|i| i.after_line == line) {
                out.extend(i.text.lines().map(str::to_string));
            }
            line += 1;
        }
        let trailing = if out.is_empty() {
            false
        } else if n == 0 {
            insertions
                .iter()
                .rev()
                .find(|i| i.after_line == 0)
                .is_some_and(|last| last.text.ends_with('\n'))
        } else {
            base_trailing
        };
        let mut content = out.join("\n");
        if trailing {
            content.push('\n');
        }
        push_text_result(path, content, files, total)?;
    }
    Ok(())
}

/// One hunk line: ` ` context, `-` removal, `+` addition, or the
/// `\ No newline at end of file` marker, which always directly follows the
/// line it applies to.
#[derive(Debug, Clone)]
enum HunkLine {
    Context(String),
    Remove(String),
    Add(String),
    NoNewline,
}

/// One hunk: `old_start` is 1-based (`Some(0)` with an empty old range
/// means before line 1); `None` is a Codex bare `@@`, located by unique
/// context.
#[derive(Debug, Clone)]
struct Hunk {
    old_start: Option<u64>,
    old_count: u64,
    new_count: u64,
    /// False for Codex bare `@@` hunks, whose counts are inferred.
    numbered: bool,
    lines: Vec<HunkLine>,
}

/// One file block of a patch: either side is `None` for `/dev/null`.
#[derive(Debug, Clone)]
struct PatchFile {
    old_path: Option<String>,
    new_path: Option<String>,
    rename_from: Option<String>,
    rename_to: Option<String>,
    hunks: Vec<Hunk>,
}

/// What a [`PatchFile`] does, resolved before anything is read.
#[derive(Debug, Clone)]
pub enum PatchKind {
    Add(String),
    Delete(String),
    Modify(String),
    Rename { from: String, to: String },
}

/// Parse a unified diff, or a Codex `*** Begin Patch` block when it starts
/// with that marker, into its file blocks.
fn parse_patch(patch: &str) -> anyhow::Result<Vec<PatchFile>> {
    if patch.trim_start().starts_with("*** Begin Patch") {
        parse_codex_patch(patch)
    } else {
        parse_unified_patch(patch)
    }
}

/// Resolve what a parsed file block does. Renames come only from explicit
/// `rename from`/`rename to` headers (or Codex `*** Move to:`): differing
/// `---`/`+++` paths without them are refused, so the classic
/// `--- foo.orig` / `+++ foo` pair never renames by accident.
fn patch_kind(f: &PatchFile) -> anyhow::Result<PatchKind> {
    match (&f.rename_from, &f.rename_to) {
        (Some(from), Some(to)) => {
            validate_op_path(from)?;
            validate_op_path(to)?;
            if from == to {
                bail!("invalid move: {from} targets itself");
            }
            return Ok(PatchKind::Rename {
                from: from.clone(),
                to: to.clone(),
            });
        }
        (Some(_), None) | (None, Some(_)) => {
            bail!("bad patch: rename needs both `rename from` and `rename to`");
        }
        (None, None) => {}
    }
    match (&f.old_path, &f.new_path) {
        (None, Some(new)) => Ok(PatchKind::Add(new.clone())),
        (Some(old), None) => Ok(PatchKind::Delete(old.clone())),
        (Some(old), Some(new)) if old == new => Ok(PatchKind::Modify(new.clone())),
        (Some(old), Some(new)) => bail!(
            "bad patch: patch renames {old} to {new} without `rename from`/`rename to` headers"
        ),
        (None, None) => bail!("bad patch: patch file block has no paths"),
    }
}

/// Parse a unified diff into file blocks. `diff --git` lines only separate
/// blocks; renames come from explicit `rename from`/`rename to` headers.
/// A `--- ` line starts a file block only when a `+++ ` line follows —
/// otherwise it removes a line starting with `--`.
fn parse_unified_patch(patch: &str) -> anyhow::Result<Vec<PatchFile>> {
    let bad = |msg: String| anyhow!("bad patch: {msg}");
    let lines: Vec<&str> = patch
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut i = 0;
    while i < lines.len() && lines[i].trim().is_empty() {
        i += 1;
    }
    let mut out = Vec::new();
    let mut rename_from: Option<String> = None;
    let mut rename_to: Option<String> = None;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        if line.starts_with("diff --git ") {
            rename_from = None;
            rename_to = None;
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename from ") {
            rename_from = Some(clean_patch_path(rest));
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename to ") {
            rename_to = Some(clean_patch_path(rest));
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("Binary files ") {
            let who = rest.strip_suffix(" differ").unwrap_or(rest);
            return Err(bad(format!(
                "binary patches are refused ({who}); use full-file writes with base64"
            )));
        }
        if line.starts_with("old mode")
            || line.starts_with("new mode")
            || line.starts_with("new file")
            || line.starts_with("deleted file")
            || line.starts_with("index ")
            || line.starts_with("similarity ")
            || line.starts_with("dissimilarity ")
        {
            i += 1;
            continue;
        }
        if line.starts_with("--- ")
            && lines
                .get(i + 1)
                .is_some_and(|next| next.starts_with("+++ "))
        {
            let old_raw = clean_patch_path(&line[4..]);
            let new_raw = clean_patch_path(&lines[i + 1][4..]);
            i += 2;
            let old_path = if old_raw == "/dev/null" {
                None
            } else {
                Some(strip_patch_prefix(&old_raw, 'a'))
            };
            let new_path = if new_raw == "/dev/null" {
                None
            } else {
                Some(strip_patch_prefix(&new_raw, 'b'))
            };
            let label = old_path
                .as_deref()
                .or(new_path.as_deref())
                .unwrap_or("patch")
                .to_string();
            let mut hunks = Vec::new();
            while i < lines.len() && lines[i].starts_with("@@") {
                let (hunk, next) = parse_numbered_hunk(&lines, i, &label)?;
                hunks.push(hunk);
                i = next;
            }
            out.push(PatchFile {
                old_path,
                new_path,
                rename_from: rename_from.take(),
                rename_to: rename_to.take(),
                hunks,
            });
            continue;
        }
        return Err(bad(format!("bad patch: unexpected line {line:?}")));
    }
    Ok(out)
}

/// Drop the timestamp (`\t...`) and surrounding quotes git appends to `---`
/// and `+++` paths.
fn clean_patch_path(raw: &str) -> String {
    let cut = raw.split('\t').next().unwrap_or("").trim_end();
    if cut.len() >= 2 && cut.starts_with('"') && cut.ends_with('"') {
        cut[1..cut.len() - 1].to_string()
    } else {
        cut.to_string()
    }
}

/// Drop one `a/` or `b/` prefix from a diff path, leaving other paths alone.
fn strip_patch_prefix(path: &str, prefix: char) -> String {
    let mut chars = path.chars();
    if chars.next() == Some(prefix) && chars.next() == Some('/') {
        path[2..].to_string()
    } else {
        path.to_string()
    }
}

/// Parse one `@@ -a[,b] +c[,d] @@` hunk and its body. A body line starting
/// with `---` removes a `--` line unless a `+++ ` line follows it.
fn parse_numbered_hunk(lines: &[&str], i: usize, label: &str) -> anyhow::Result<(Hunk, usize)> {
    let bad = |msg: String| anyhow!("bad patch: {msg}");
    let header = lines[i];
    let after_first = header
        .strip_prefix("@@")
        .ok_or_else(|| bad(format!("bad hunk header in {label}: {header:?}")))?;
    let end = after_first
        .find("@@")
        .ok_or_else(|| bad(format!("bad hunk header in {label}: {header:?}")))?;
    let (old_start, old_count, _new_start, new_count) =
        parse_hunk_ranges(after_first[..end].trim(), label)?;
    let mut j = i + 1;
    let mut body = Vec::new();
    while j < lines.len() {
        let l = lines[j];
        if l.starts_with("@@") || l.starts_with("diff --git ") {
            break;
        }
        if l.starts_with("--- ")
            && lines
                .get(j + 1)
                .is_some_and(|next| next.starts_with("+++ "))
        {
            break;
        }
        if let Some(text) = l.strip_prefix('+') {
            body.push(HunkLine::Add(text.to_string()));
        } else if let Some(text) = l.strip_prefix('-') {
            body.push(HunkLine::Remove(text.to_string()));
        } else if let Some(text) = l.strip_prefix(' ') {
            body.push(HunkLine::Context(text.to_string()));
        } else if l == "\\ No newline at end of file" {
            body.push(HunkLine::NoNewline);
        } else if l.is_empty() {
            body.push(HunkLine::Context(String::new()));
        } else {
            return Err(bad(format!("bad patch line in {label}: {l:?}")));
        }
        j += 1;
    }
    Ok((
        Hunk {
            old_start: Some(old_start),
            old_count,
            new_count,
            numbered: true,
            lines: body,
        },
        j,
    ))
}

/// Parse the `-a[,b] +c[,d]` ranges of a hunk header.
fn parse_hunk_ranges(s: &str, label: &str) -> anyhow::Result<(u64, u64, u64, u64)> {
    let bad = |msg: String| anyhow!("bad patch: {msg}");
    let mut parts = s.split_whitespace();
    let old = parts
        .next()
        .ok_or_else(|| bad(format!("bad hunk header in {label}: {s:?}")))?;
    let new = parts
        .next()
        .ok_or_else(|| bad(format!("bad hunk header in {label}: {s:?}")))?;
    if parts.next().is_some() {
        return Err(bad(format!("bad hunk header in {label}: {s:?}")));
    }
    let (old_start, old_count) = parse_hunk_range(old, '-', label)?;
    let (new_start, new_count) = parse_hunk_range(new, '+', label)?;
    Ok((old_start, old_count, new_start, new_count))
}

/// Parse one `-a[,b]` range: a bare number covers one line.
fn parse_hunk_range(s: &str, sign: char, label: &str) -> anyhow::Result<(u64, u64)> {
    let bad = |msg: String| anyhow!("bad patch: {msg}");
    let body = s
        .strip_prefix(sign)
        .ok_or_else(|| bad(format!("bad hunk header in {label}: {s:?}")))?;
    match body.split_once(',') {
        Some((start, count)) => {
            let start: u64 = start
                .parse()
                .map_err(|_| bad(format!("bad hunk header in {label}: {s:?}")))?;
            let count: u64 = count
                .parse()
                .map_err(|_| bad(format!("bad hunk header in {label}: {s:?}")))?;
            Ok((start, count))
        }
        None => {
            let start: u64 = body
                .parse()
                .map_err(|_| bad(format!("bad hunk header in {label}: {s:?}")))?;
            Ok((start, 1))
        }
    }
}

/// Parse a Codex `*** Begin Patch` block into the same file blocks. Update
/// hunks take an optional numbered header; a bare `@@` hunk is located by
/// unique context. Blank lines separate sections; an empty line inside an
/// added file or a hunk cannot be expressed (use a unified diff for those).
fn parse_codex_patch(patch: &str) -> anyhow::Result<Vec<PatchFile>> {
    let bad = |msg: String| anyhow!("bad patch: {msg}");
    let mut out = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_add = false;
    let mut cur_hunks: Vec<Hunk> = Vec::new();
    let mut cur_hunk: Option<Hunk> = None;
    let mut rename_to: Option<String> = None;
    let mut begun = false;
    let mut done = false;
    for raw in patch.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if !begun {
            if line.trim().is_empty() {
                continue;
            }
            if line == "*** Begin Patch" {
                begun = true;
                continue;
            }
            return Err(bad(format!("bad patch: unexpected line {line:?}")));
        }
        if line == "*** End Patch" {
            flush_file(
                &mut cur_path,
                &mut cur_add,
                &mut cur_hunk,
                &mut cur_hunks,
                &mut rename_to,
                &mut out,
            );
            done = true;
            break;
        }
        if line == "*** Begin Patch" {
            return Err(bad("bad patch: nested `*** Begin Patch`".to_string()));
        }
        if let Some(path) = line.strip_prefix("*** Update File: ") {
            flush_file(
                &mut cur_path,
                &mut cur_add,
                &mut cur_hunk,
                &mut cur_hunks,
                &mut rename_to,
                &mut out,
            );
            cur_path = Some(path.trim().to_string());
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            flush_file(
                &mut cur_path,
                &mut cur_add,
                &mut cur_hunk,
                &mut cur_hunks,
                &mut rename_to,
                &mut out,
            );
            cur_path = Some(path.trim().to_string());
            cur_add = true;
            cur_hunk = Some(Hunk {
                old_start: Some(0),
                old_count: 0,
                new_count: 0,
                numbered: false,
                lines: Vec::new(),
            });
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Delete File: ") {
            flush_file(
                &mut cur_path,
                &mut cur_add,
                &mut cur_hunk,
                &mut cur_hunks,
                &mut rename_to,
                &mut out,
            );
            let path = path.trim().to_string();
            out.push(PatchFile {
                old_path: Some(path),
                new_path: None,
                rename_from: None,
                rename_to: None,
                hunks: Vec::new(),
            });
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Move to: ") {
            let to = path.trim().to_string();
            if to.is_empty() {
                return Err(bad("bad patch: empty `*** Move to:`".to_string()));
            }
            if cur_path.is_none() {
                return Err(bad("bad patch: `*** Move to:` without a file".to_string()));
            }
            if rename_to.replace(to).is_some() {
                return Err(bad("bad patch: two `*** Move to:` for one file".to_string()));
            }
            continue;
        }
        if line.starts_with("*** ") {
            return Err(bad(format!("bad patch: unexpected line {line:?}")));
        }
        if let Some(inner) = line.strip_prefix("@@") {
            if cur_path.is_none() {
                return Err(bad(format!("bad patch: hunk outside a file: {line:?}")));
            }
            if cur_add {
                return Err(bad(
                    "bad patch: hunks are refused in `*** Add File:`".to_string()
                ));
            }
            flush_hunk(&mut cur_hunk, &mut cur_hunks);
            let end = inner.find("@@");
            let numbered =
                end.is_some_and(|e| parse_hunk_ranges(inner[..e].trim(), "__codex__").is_ok());
            if numbered {
                let end = end.unwrap_or(0);
                let (old_start, old_count, _, new_count) =
                    parse_hunk_ranges(inner[..end].trim(), "__codex__")?;
                cur_hunk = Some(Hunk {
                    old_start: Some(old_start),
                    old_count,
                    new_count,
                    numbered: true,
                    lines: Vec::new(),
                });
            } else {
                cur_hunk = Some(Hunk {
                    old_start: None,
                    old_count: 0,
                    new_count: 0,
                    numbered: false,
                    lines: Vec::new(),
                });
            }
            continue;
        }
        if line.trim().is_empty() {
            // A blank line ends the open hunk, so formatting blanks never
            // become content; an empty line inside a hunk or an added file
            // cannot be expressed (use a unified diff for those).
            flush_hunk(&mut cur_hunk, &mut cur_hunks);
            continue;
        }
        if line == "\\ No newline at end of file" {
            match cur_hunk.as_mut() {
                Some(h) => h.lines.push(HunkLine::NoNewline),
                None => return Err(bad("bad patch: content outside a hunk".to_string())),
            }
            continue;
        }
        if cur_add {
            match cur_hunk.as_mut() {
                Some(h) => {
                    if let Some(text) = line.strip_prefix('+') {
                        h.lines.push(HunkLine::Add(text.to_string()));
                    } else {
                        return Err(bad(format!("bad patch line: {line:?}")));
                    }
                }
                None => return Err(bad("bad patch: content outside a file".to_string())),
            }
            continue;
        }
        if let Some(h) = cur_hunk.as_mut() {
            if let Some(text) = line.strip_prefix('+') {
                h.lines.push(HunkLine::Add(text.to_string()));
            } else if let Some(text) = line.strip_prefix('-') {
                h.lines.push(HunkLine::Remove(text.to_string()));
            } else if let Some(text) = line.strip_prefix(' ') {
                h.lines.push(HunkLine::Context(text.to_string()));
            } else {
                return Err(bad(format!("bad patch line: {line:?}")));
            }
            continue;
        }
        return Err(bad("bad patch: content outside a hunk".to_string()));
    }
    if !done {
        return Err(bad("bad patch: missing `*** End Patch`".to_string()));
    }
    Ok(out)
}

/// Push the open Codex hunk, inferring its line counts for a bare `@@`.
fn flush_hunk(cur_hunk: &mut Option<Hunk>, cur_hunks: &mut Vec<Hunk>) {
    if let Some(mut h) = cur_hunk.take() {
        if !h.numbered {
            let (mut old_count, mut new_count) = (0u64, 0u64);
            for line in &h.lines {
                match line {
                    HunkLine::Context(_) => {
                        old_count += 1;
                        new_count += 1;
                    }
                    HunkLine::Remove(_) => old_count += 1,
                    HunkLine::Add(_) => new_count += 1,
                    HunkLine::NoNewline => {}
                }
            }
            h.old_count = old_count;
            h.new_count = new_count;
        }
        cur_hunks.push(h);
    }
}

/// Push the open Codex file: an add, or an update (possibly renamed by a
/// following `*** Move to:`, carried in `rename_to`).
fn flush_file(
    cur_path: &mut Option<String>,
    cur_add: &mut bool,
    cur_hunk: &mut Option<Hunk>,
    cur_hunks: &mut Vec<Hunk>,
    rename_to: &mut Option<String>,
    out: &mut Vec<PatchFile>,
) {
    flush_hunk(cur_hunk, cur_hunks);
    if let Some(path) = cur_path.take() {
        let hunks = std::mem::take(cur_hunks);
        if *cur_add {
            out.push(PatchFile {
                old_path: None,
                new_path: Some(path),
                rename_from: None,
                rename_to: rename_to.take(),
                hunks,
            });
        } else {
            out.push(PatchFile {
                old_path: Some(path.clone()),
                new_path: Some(path),
                rename_from: None,
                rename_to: rename_to.take(),
                hunks,
            });
        }
        *cur_add = false;
    } else {
        rename_to.take();
    }
}

/// Run a file's hunks over its lines with exact context. `old_trailing` is
/// the base file's trailing-newline state. Returns the new lines and their
/// trailing-newline state: false when the last emitted line carries a
/// `\ No newline` marker, true when a hunk touches end-of-file, else the
/// base state.
fn apply_hunks(
    old_lines: &[String],
    old_trailing: bool,
    hunks: &[Hunk],
    file: &str,
) -> anyhow::Result<(Vec<String>, bool)> {
    // Markers must directly follow a content line; a marker after an added
    // or context line must sit on the file's last emitted new line (it
    // states the new file has no trailing newline), while a marker after a
    // removal only notes the old side and is ignored.
    for (hi, h) in hunks.iter().enumerate() {
        for (li, line) in h.lines.iter().enumerate() {
            if matches!(line, HunkLine::NoNewline) {
                match li.checked_sub(1).and_then(|p| h.lines.get(p)) {
                    Some(HunkLine::Context(_))
                    | Some(HunkLine::Remove(_))
                    | Some(HunkLine::Add(_)) => {}
                    _ => {
                        bail!(
                            "bad patch: stray `\\ No newline at end of file` marker in hunk {} of {file}",
                            hi + 1
                        );
                    }
                }
            }
        }
    }
    let mut last_emit: Option<(usize, usize)> = None;
    for (hi, h) in hunks.iter().enumerate() {
        for (li, line) in h.lines.iter().enumerate() {
            if matches!(line, HunkLine::Context(_) | HunkLine::Add(_)) {
                last_emit = Some((hi, li));
            }
        }
    }
    for (hi, h) in hunks.iter().enumerate() {
        for (li, line) in h.lines.iter().enumerate() {
            if matches!(line, HunkLine::NoNewline) {
                let prev = li.checked_sub(1).and_then(|p| h.lines.get(p));
                if matches!(prev, Some(HunkLine::Add(_) | HunkLine::Context(_)))
                    && last_emit != Some((hi, li - 1))
                {
                    bail!(
                        "bad patch: stray `\\ No newline at end of file` marker in hunk {} of {file}",
                        hi + 1
                    );
                }
            }
        }
    }
    let marked_final = last_emit
        .is_some_and(|(hi, li)| matches!(hunks[hi].lines.get(li + 1), Some(HunkLine::NoNewline)));
    let mut new_lines: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    let mut touches_eof = false;
    for (hi, h) in hunks.iter().enumerate() {
        let hunk_no = hi + 1;
        let reject = |reason: String| {
            anyhow::Error::new(CommitRefusal::PatchReject {
                file: file.to_string(),
                hunk: hunk_no,
                reason,
            })
        };
        let start = match h.old_start {
            Some(s) => {
                if s == 0 {
                    if h.old_count != 0 {
                        return Err(reject("old start 0 with a nonempty old range".to_string()));
                    }
                    if cursor != 0 {
                        return Err(reject("hunk overlaps an earlier hunk".to_string()));
                    }
                    0
                } else {
                    // `s` is 1-based and unbounded (u64): a past-EOF start is
                    // a typed refusal, never a wrap or a panicking slice.
                    let start: usize = usize::try_from(s - 1)
                        .map_err(|_| reject("hunk starts past the end of the file".to_string()))?;
                    if start > old_lines.len() {
                        return Err(reject("hunk starts past the end of the file".to_string()));
                    }
                    start
                }
            }
            None => locate_hunk(old_lines, h).map_err(reject)?,
        };
        if start < cursor {
            return Err(reject("hunk overlaps an earlier hunk".to_string()));
        }
        let (mut want_old, mut want_new) = (0u64, 0u64);
        for line in &h.lines {
            match line {
                HunkLine::Context(_) => {
                    want_old += 1;
                    want_new += 1;
                }
                HunkLine::Remove(_) => want_old += 1,
                HunkLine::Add(_) => want_new += 1,
                HunkLine::NoNewline => {}
            }
        }
        if h.numbered && (want_old != h.old_count || want_new != h.new_count) {
            bail!(
                "bad patch: hunk {hunk_no} of {file} holds {want_old}/{want_new} old/new lines, header says {}/{}",
                h.old_count, h.new_count
            );
        }
        let want_old_lines: usize = usize::try_from(want_old)
            .map_err(|_| reject("hunk runs past the end of the file".to_string()))?;
        let end = start
            .checked_add(want_old_lines)
            .filter(|end| *end <= old_lines.len())
            .ok_or_else(|| reject("hunk runs past the end of the file".to_string()))?;
        if start == old_lines.len() || (want_old_lines > 0 && end == old_lines.len()) {
            touches_eof = true;
        }
        new_lines.extend(old_lines[cursor..start].iter().cloned());
        cursor = start;
        for line in &h.lines {
            match line {
                HunkLine::Context(t) => {
                    if old_lines.get(cursor) != Some(t) {
                        return Err(reject(format!("context mismatch at line {}", cursor + 1)));
                    }
                    new_lines.push(t.clone());
                    cursor += 1;
                }
                HunkLine::Remove(t) => {
                    if old_lines.get(cursor) != Some(t) {
                        return Err(reject(format!("removal mismatch at line {}", cursor + 1)));
                    }
                    cursor += 1;
                }
                HunkLine::Add(t) => new_lines.push(t.clone()),
                HunkLine::NoNewline => {}
            }
        }
    }
    new_lines.extend(old_lines[cursor..].iter().cloned());
    let trailing = if new_lines.is_empty() || marked_final {
        false
    } else if touches_eof {
        true
    } else {
        old_trailing
    };
    Ok((new_lines, trailing))
}

/// Locate a Codex bare-`@@` hunk: its context and removal lines must occur
/// as one window exactly once in the file.
fn locate_hunk(old_lines: &[String], hunk: &Hunk) -> Result<usize, String> {
    let seq: Vec<&str> = hunk
        .lines
        .iter()
        .filter_map(|line| match line {
            HunkLine::Context(t) | HunkLine::Remove(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    if seq.is_empty() {
        return Err("hunk has no context to locate it".to_string());
    }
    let mut found = Vec::new();
    if seq.len() <= old_lines.len() {
        for w in 0..=old_lines.len() - seq.len() {
            if old_lines[w..w + seq.len()]
                .iter()
                .map(String::as_str)
                .eq(seq.iter().copied())
            {
                found.push(w);
            }
        }
    }
    match found.as_slice() {
        [one] => Ok(*one),
        [] => Err("context matches nowhere in the file".to_string()),
        _ => Err(format!(
            "context matches {} places; use numbered hunks",
            found.len()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(text: &str) -> HashMap<String, String> {
        let mut m = HashMap::new();
        m.insert("f.txt".to_string(), text.to_string());
        m
    }

    fn edit(path: &str, old: &str, new: &str, replace_all: bool) -> EditOp {
        EditOp {
            path: path.to_string(),
            old: old.to_string(),
            new: new.to_string(),
            replace_all,
        }
    }

    #[test]
    fn edits_apply_in_order_and_report_all_failures() {
        let b = base("a\nb\na\n");
        // Two matches without replace_all: one failure naming both.
        let err = apply_edits(&b, &[edit("f.txt", "a\n", "x\n", false)], true).unwrap_err();
        assert!(err.to_string().contains("matched 2 times"), "{err:#}");
        // replace_all clears both.
        let out = apply_edits(&b, &[edit("f.txt", "a\n", "x\n", true)], true).unwrap();
        assert_eq!(out, vec![("f.txt".to_string(), "x\nb\nx\n".to_string())]);
        // A zero-match names the closest window.
        let err = apply_edits(&b, &[edit("f.txt", "zzz\n", "x\n", false)], true).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("matched 0 times"), "{msg}");
        assert!(msg.contains("closest lines"), "{msg}");
        // Without the read scope the hint is withheld: counts still report,
        // but no file text leaks through a deploy-only grant.
        let err = apply_edits(&b, &[edit("f.txt", "zzz\n", "x\n", false)], false).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("matched 0 times"), "{msg}");
        assert!(!msg.contains("closest lines"), "{msg}");
    }

    #[test]
    fn edits_on_one_file_share_evolving_text() {
        let b = base("foo\n");
        let out = apply_edits(
            &b,
            &[
                edit("f.txt", "foo\n", "bar\n", false),
                edit("f.txt", "bar\n", "baz\n", false),
            ],
            true,
        )
        .unwrap();
        assert_eq!(out, vec![("f.txt".to_string(), "baz\n".to_string())]);
    }

    #[test]
    fn edits_missing_file_and_caps() {
        let b = HashMap::new();
        let err = apply_edits(&b, &[edit("gone.txt", "a", "b", false)], true).unwrap_err();
        assert_eq!(err.to_string(), "gone.txt not found");
        // Oversized results are refused like writes.
        let mut total = MAX_COMMIT_BYTES;
        let err =
            push_text_result("f.txt", "x".to_string(), &mut Vec::new(), &mut total).unwrap_err();
        assert!(err.to_string().contains("25 MB"), "{err:#}");
    }

    #[test]
    fn line_ops_replace_insert_and_keep_terminator() {
        let b = base("one\ntwo\nthree\n");
        let mut files = Vec::new();
        let mut total = 0;
        apply_line_ops(
            &b,
            &[LineEditOp {
                path: "f.txt".to_string(),
                start_line: 2,
                end_line: 2,
                new: "TWO\n2".to_string(),
            }],
            &[InsertOp {
                path: "f.txt".to_string(),
                after_line: 3,
                text: "four\n".to_string(),
            }],
            &mut files,
            &mut total,
        )
        .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(
            String::from_utf8(files[0].1.clone()).unwrap(),
            "one\nTWO\n2\nthree\nfour\n"
        );
    }

    #[test]
    fn line_ops_bounds_and_overlap() {
        let b = base("one\ntwo\n");
        let mut files = Vec::new();
        let mut total = 0;
        let err = apply_line_ops(
            &b,
            &[LineEditOp {
                path: "f.txt".to_string(),
                start_line: 2,
                end_line: 5,
                new: String::new(),
            }],
            &[],
            &mut files,
            &mut total,
        )
        .unwrap_err();
        assert!(err.to_string().contains("out of range"), "{err:#}");
        // Overlapping ranges fail validation, not application.
        let err = validate_line_overlap(
            &[
                LineEditOp {
                    path: "f.txt".to_string(),
                    start_line: 1,
                    end_line: 2,
                    new: String::new(),
                },
                LineEditOp {
                    path: "f.txt".to_string(),
                    start_line: 2,
                    end_line: 3,
                    new: String::new(),
                },
            ],
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("overlapping"), "{err:#}");
    }

    #[test]
    fn unified_patch_modifies_adds_and_deletes() {
        let mut b = base("a\nb\nc\n");
        b.insert("gone.txt".to_string(), "bye\n".to_string());
        let patch = "--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n\
             --- a/gone.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-bye\n\
             --- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+hello\n";
        let (planned, _) = patch_plan(patch).unwrap();
        assert_eq!(planned.len(), 3);
        let is_blob: HashMap<String, bool> = [
            ("f.txt".to_string(), true),
            ("gone.txt".to_string(), true),
            ("new.txt".to_string(), false),
        ]
        .into_iter()
        .collect();
        let mut files = Vec::new();
        let mut deletes = Vec::new();
        let mut moves = Vec::new();
        let mut total = 0;
        apply_patch_files(
            &planned,
            &b,
            &is_blob,
            &mut files,
            &mut deletes,
            &mut moves,
            &mut total,
        )
        .unwrap();
        files.sort();
        assert_eq!(
            files,
            vec![
                ("f.txt".to_string(), b"a\nB\nc\n".to_vec()),
                ("new.txt".to_string(), b"hello\n".to_vec()),
            ]
        );
        assert_eq!(deletes, vec!["gone.txt".to_string()]);
        assert!(moves.is_empty());
    }

    #[test]
    fn patch_rejects_stale_hunks_and_bad_headers() {
        let b = base("a\nb\nc\n");
        let is_blob: HashMap<String, bool> = [("f.txt".to_string(), true)].into_iter().collect();
        // Context mismatch: the hunk names line 1 as `zzz`.
        let patch = "--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n zzz\n-b\n+B\n c\n";
        let (planned, _) = patch_plan(patch).unwrap();
        let mut files = Vec::new();
        let err = apply_patch_files(
            &planned,
            &b,
            &is_blob,
            &mut files,
            &mut Vec::new(),
            &mut Vec::new(),
            &mut 0,
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not apply"), "{err:#}");
        // Count lies in a numbered header are refused as bad patches.
        let patch = "--- a/f.txt\n+++ b/f.txt\n@@ -1,9 +1,9 @@\n a\n";
        assert!(patch_plan(patch).is_ok());
        let (planned, _) = patch_plan(patch).unwrap();
        let err = apply_patch_files(
            &planned,
            &b,
            &is_blob,
            &mut Vec::new(),
            &mut Vec::new(),
            &mut Vec::new(),
            &mut 0,
        )
        .unwrap_err();
        assert!(err.to_string().contains("bad patch"), "{err:#}");
    }

    #[test]
    fn codex_patch_updates_adds_and_moves() {
        let b = base("a\nb\n");
        let patch = "*** Begin Patch\n*** Update File: f.txt\n@@\n a\n-b\n+B\n\
             *** End Patch\n";
        let (planned, _) = patch_plan(patch).unwrap();
        let is_blob: HashMap<String, bool> = [("f.txt".to_string(), true)].into_iter().collect();
        let mut files = Vec::new();
        apply_patch_files(
            &planned,
            &b,
            &is_blob,
            &mut files,
            &mut Vec::new(),
            &mut Vec::new(),
            &mut 0,
        )
        .unwrap();
        assert_eq!(files, vec![("f.txt".to_string(), b"a\nB\n".to_vec())]);
        // A bare hunk matching twice must use numbered hunks.
        let b2 = base("x\nx\n");
        let patch = "*** Begin Patch\n*** Update File: f.txt\n@@\n-x\n+y\n*** End Patch\n";
        let (planned, _) = patch_plan(patch).unwrap();
        let err = apply_patch_files(
            &planned,
            &b2,
            &is_blob,
            &mut Vec::new(),
            &mut Vec::new(),
            &mut Vec::new(),
            &mut 0,
        )
        .unwrap_err();
        assert!(err.to_string().contains("2 places"), "{err:#}");
    }

    #[test]
    fn zero_match_hint_is_bounded() {
        // A large file with a large non-matching `old`: the hint must skip
        // instead of burning seconds of CPU (windows × distinct lines).
        let mut file = String::new();
        for i in 0..20_000 {
            file.push_str(&format!("file line {i} with some padding text\n"));
        }
        let b = base(&file);
        let mut old = String::new();
        for i in 0..5_000 {
            old.push_str(&format!("needle line {i} that matches nothing\n"));
        }
        let start = std::time::Instant::now();
        let err = apply_edits(&b, &[edit("f.txt", &old, "x", false)], true).unwrap_err();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "hint took {:?}",
            start.elapsed()
        );
        let msg = err.to_string();
        assert!(msg.contains("matched 0 times"), "{msg}");
        assert!(!msg.contains("closest lines"), "{msg}");
        // A spent per-request budget skips the hint the same way.
        assert!(closest_region("a\nb\nc\nd\n", "zzz\n", &mut 0).is_none());
        let mut budget = u64::MAX;
        assert!(closest_region("a\nb\nc\nd\n", "zzz\n", &mut budget).is_some());
    }

    #[test]
    fn numbered_hunk_start_overflow_is_a_typed_error() {
        let b = base("a\nb\nc\n");
        let is_blob: HashMap<String, bool> = [("f.txt".to_string(), true)].into_iter().collect();
        // u64::MAX and past-EOF starts refuse; neither panics nor wraps.
        for header in ["@@ -18446744073709551615,1 +1,1 @@", "@@ -100,1 +1,1 @@"] {
            let patch = format!("--- a/f.txt\n+++ b/f.txt\n{header}\n a\n");
            let (planned, _) = patch_plan(&patch).unwrap();
            let mut files = Vec::new();
            let err = apply_patch_files(
                &planned,
                &b,
                &is_blob,
                &mut files,
                &mut Vec::new(),
                &mut Vec::new(),
                &mut 0,
            )
            .unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("does not apply") || msg.contains("bad patch"),
                "unexpected error for {header}: {msg}"
            );
        }
    }

    #[test]
    fn op_shape_refuses_mixing_and_empty() {
        let writes = HashSet::from(["f.txt".to_string()]);
        let err =
            validate_op_shape(0, &[], &[], &[], Some(""), &HashSet::new(), &[], &[]).unwrap_err();
        assert!(err.to_string().contains("patch is empty"), "{err:#}");
        let err = validate_op_shape(
            1,
            &[],
            &[],
            &[],
            Some("--- a/f\n+++ b/f\n"),
            &writes,
            &[],
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("cannot also carry"), "{err:#}");
    }
}
