// Source preview: serve a commit's tree / blobs from the push mirror
// (RUNNER_WORK_DIR/git-http/{slug}.git), the same mirror the smart-HTTP
// adapter writes and the one that holds every pushed branch. The mirror is
// materialized and manifest-synced by the service layer before these run
// (`forge::read_mirror`); a server-side ref move materializes it the same way.
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context};
use serde::Serialize;

use crate::config::Config;
use crate::{git::forge, host::exec, transfer::rehydrate};

pub const MAX_BLOB: usize = 256 * 1024;
pub const MAX_PATCH: usize = 1024 * 1024;

/// The tree listing's file cap: one page of a repository's blobs (the editor's
/// tree), not a checkout size. `truncated` marks a capped listing.
pub const MAX_TREE_FILES: usize = 5_000;

/// Aggregate blob bytes one opt-in line-count pass may read, accounted from
/// `ls-tree` sizes before anything is fetched. Past it the remaining entries
/// keep `lines: null`, so `?lines=true` cannot turn a huge tree into an
/// unbounded read.
const MAX_LINES_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TreeEntry {
    pub path: String,
    pub size: u64,
    /// Git blob id (40 hex): the Workspace hashes its checkout against it.
    pub sha: String,
    /// Blob mode: `100644`, `100755` or `120000` (symlink).
    pub mode: String,
    /// Line count, only when the caller asked (`?lines=true`): `null`
    /// otherwise, for binary blobs, and above the 256 KiB text cap.
    pub lines: Option<u64>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TreeResponse {
    pub sha: String,
    pub files: Vec<TreeEntry>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobResponse {
    /// The resolved revision this blob was read at.
    pub sha: String,
    pub path: String,
    /// The blob id (40 hex): the commits API takes it back as a per-file
    /// compare-and-swap pin (`expectBlob`).
    pub blob: String,
    pub size: u64,
    pub truncated: bool,
    pub binary: bool,
    pub text: String,
}

/// The deploy mirror: `repos/{slug}.git`, where the deploy pipeline fetches
/// the tip it builds. Reads do not use it (see `forge::read_mirror`).
pub fn bare_repo(cfg: &Config, slug: &str) -> PathBuf {
    exec::work_root(cfg)
        .join("repos")
        .join(format!("{slug}.git"))
}

/// Materialize `rev` from the bare mirror into `dest`, force-overwriting what
/// is there, without touching the mirror's index or `HEAD`.
///
/// One mirror is shared by everything that needs a worktree for an app — the
/// deploy's build tree, each environment's, the d1 project dir — so the
/// mirror's single `index` (and its `index.lock`) must never be the
/// checkout's state: a deploy that is stopped mid-checkout leaves the lock
/// behind and every later checkout of that app fails, two concurrent
/// checkouts fight over one lock, and `git checkout -f` also moves the
/// mirror's `HEAD` (so a read could change what a deploy builds).
///
/// Each call therefore gets its own index file (`GIT_INDEX_FILE`, a sibling
/// of `dest`, never inside the repository) and `read-tree -u --reset` writes
/// the tree: it overwrites tracked and untracked files alike, recreates
/// symlinks and exec bits from the tree's modes, and leaves submodules as an
/// empty directory — the same result as a force checkout of a bare mirror,
/// which never initializes them either.
pub async fn checkout_into(
    bare: &std::path::Path,
    rev: &str,
    dest: &std::path::Path,
) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(dest).await?;
    let index_dir = dest.parent().unwrap_or(dest);
    let index = index_dir.join(format!(".git-index-{}", crate::models::new_id()));
    let Some(index_arg) = index.to_str() else {
        anyhow::bail!(
            "checkout index path is not valid UTF-8: {}",
            index.display()
        );
    };
    let result = exec::run_cmd(
        "git",
        &[
            &format!("--git-dir={}", bare.display()),
            &format!("--work-tree={}", dest.display()),
            "read-tree",
            "-u",
            "--reset",
            rev,
        ],
        Some(dest),
        &[("GIT_INDEX_FILE", index_arg)],
        Duration::from_secs(30),
    )
    .await;
    let _ = tokio::fs::remove_file(&index).await;
    result.map(|_| ())
}

/// Force-checkout `rev` from the bare mirror into `dest` (shared by storage
/// preview and any other worktree materialization).
pub async fn checkout_worktree(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    slug: &str,
    rev: &str,
    dest: &std::path::Path,
) -> anyhow::Result<()> {
    let bare = bare_repo(cfg, slug);
    // Ephemeral disk: sync the deploy mirror from the platform node, then
    // retry once. The test is the
    // mirror's state, not `HEAD` alone: a hydrate that crashed between
    // `git init --bare` and its fetch leaves `HEAD` and no objects, and the
    // old check then sent every read at a mirror that could never serve
    // ("unknown revision") instead of finishing the hydrate. A `Ready` mirror
    // is never touched here, so a live deploy's `main` ref cannot be moved by
    // a read.
    if rehydrate::mirror_state(cfg, slug) != rehydrate::MirrorState::Ready {
        rehydrate::ensure_deploy_mirror(pool, cfg, slug).await?;
    }
    if rehydrate::mirror_state(cfg, slug) == rehydrate::MirrorState::Absent {
        anyhow::bail!("no bare mirror for {slug} yet");
    }
    let checkout = checkout_into(&bare, rev, dest).await;
    match checkout {
        Ok(_) => Ok(()),
        // An `Incomplete` mirror is not rejected up front: it may still hold
        // the revision being asked for (an environment ref survives a partial
        // main-tip hydrate). The failure is reported with the mirror's state
        // so an operator can tell "never hydrated" from "bad revision" — a
        // debug assertion here used to panic instead, and release builds said
        // only "unknown revision".
        Err(error) => anyhow::bail!(
            "checkout of {rev} from {slug}'s mirror failed ({:?}): {error:#}",
            rehydrate::mirror_state(cfg, slug)
        ),
    }
}

/// Full recursive listing (git's own tree order — server-sorted, so the UI
/// can use preparePresortedFileTreeInput), optionally narrowed to `prefix`.
/// With `with_lines`, small text blobs also report their line count through
/// one `git cat-file --batch` (binary and oversized blobs read `null`, as do
/// blobs that would exceed the aggregate budget), so the default listing
/// stays a single `ls-tree` and no eligible blob means no second process.
pub async fn list_tree(
    bare: &std::path::Path,
    rev: &str,
    prefix: Option<&str>,
    with_lines: bool,
) -> anyhow::Result<TreeResponse> {
    list_tree_capped(bare, rev, prefix, with_lines, MAX_LINES_BYTES).await
}

/// [`list_tree`] with the line-read budget injected, so a test can prove the
/// aggregate cap without a 16 MiB fixture.
async fn list_tree_capped(
    bare: &std::path::Path,
    rev: &str,
    prefix: Option<&str>,
    with_lines: bool,
    line_budget: u64,
) -> anyhow::Result<TreeResponse> {
    let out = forge::git_out(bare, &["ls-tree", "-r", "-z", "-l", rev]).await?;
    let needle = prefix.map(|prefix| format!("{prefix}/"));
    let mut files = Vec::new();
    let mut truncated = false;
    for rec in out.trim_end_matches('\0').split('\0') {
        if rec.is_empty() {
            continue;
        }
        let Some((ty, sha, size, path, mode)) = parse_tree_record(rec) else {
            continue;
        };
        if ty != "blob" {
            continue;
        }
        if let Some(prefix) = prefix {
            let under = path == prefix
                || needle
                    .as_deref()
                    .is_some_and(|needle| path.starts_with(needle));
            if !under {
                continue;
            }
        }
        if files.len() >= MAX_TREE_FILES {
            truncated = true;
            break;
        }
        files.push(TreeEntry {
            path,
            size,
            sha,
            mode,
            lines: None,
        });
    }
    if with_lines {
        fill_line_counts(bare, &mut files, line_budget).await?;
    }
    Ok(TreeResponse {
        sha: rev.to_string(),
        files,
        truncated,
    })
}

/// Add line counts to a filtered listing under one aggregate byte budget:
/// blobs over the text cap and blobs that would overrun the remaining budget
/// keep `lines: null`. A listing with no eligible blob spawns nothing.
async fn fill_line_counts(
    bare: &std::path::Path,
    files: &mut [TreeEntry],
    line_budget: u64,
) -> anyhow::Result<()> {
    let mut spent = 0u64;
    let mut pending = Vec::new();
    let mut request = String::new();
    for (idx, entry) in files.iter().enumerate() {
        if entry.size > MAX_BLOB as u64 {
            continue;
        }
        if spent.saturating_add(entry.size) > line_budget {
            continue;
        }
        spent += entry.size;
        pending.push(idx);
        request.push_str(&entry.sha);
        request.push('\n');
    }
    if pending.is_empty() {
        return Ok(());
    }
    let out = forge::git_stdin(bare, &["cat-file", "--batch"], request.as_bytes()).await?;
    let mut cursor = 0usize;
    for idx in pending {
        let Some(header_end) = out[cursor..].iter().position(|b| *b == b'\n') else {
            bail!("cat-file --batch ended before {}", files[idx].sha);
        };
        let header_end = cursor + header_end;
        let header = String::from_utf8_lossy(&out[cursor..header_end]);
        let mut parts = header.split(' ');
        let _sha = parts.next();
        let ty = parts.next().unwrap_or_default();
        let size = parts.next().and_then(|n| n.parse::<usize>().ok());
        cursor = header_end + 1;
        if ty != "blob" {
            // "missing" (or anything unexpected): no content follows.
            continue;
        }
        let Some(size) = size else {
            bail!(
                "cat-file --batch answered a bad header for {}",
                files[idx].sha
            );
        };
        let end = cursor
            .checked_add(size)
            .filter(|end| *end <= out.len())
            .with_context(|| format!("cat-file --batch truncated {}", files[idx].sha))?;
        let content = &out[cursor..end];
        // The protocol ends each object with one newline.
        cursor = (end + 1).min(out.len());
        if !content.contains(&0) {
            files[idx].lines = Some(count_lines(content));
        }
    }
    Ok(())
}

/// `str::lines().count()` over bytes: split at `\n` (a trailing `\r` does not
/// change the count), with a final unterminated line still counted. Counting
/// bytes avoids a lossy UTF-8 copy of every blob in the batch.
fn count_lines(content: &[u8]) -> u64 {
    let newlines = content.iter().filter(|byte| **byte == b'\n').count() as u64;
    newlines + u64::from(!content.is_empty() && !content.ends_with(b"\n"))
}

fn parse_tree_record(rec: &str) -> Option<(String, String, u64, String, String)> {
    // Layout varies: with -z the size is space-padded into the head
    // ("<mode> <type> <sha>   <size>\t<path>"); without -z it is its own
    // column ("<mode> <type> <sha>\t<size>\t<path>"). The one invariant is
    // the LAST tab separates the path. Split on whitespace tokens.
    let (head, path) = rec.rsplit_once('\t')?;
    let tokens: Vec<&str> = head.split_whitespace().collect();
    if tokens.len() < 3 {
        return None;
    }
    let mode = tokens[0].to_string();
    let ty = tokens[1].to_string();
    let sha = tokens[2].to_string();
    let size: u64 = match tokens.get(3) {
        Some(s) => s.parse().unwrap_or(0),
        None => 0,
    };
    Some((ty, sha, size, path.to_string(), mode))
}

/// Validate a browser-supplied path before it touches git: no escapes, no
/// NUL, and no control characters (a newline would split NUL-joined record
/// parsing and the prefix filter).
pub(crate) fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\0')
        && !path.chars().any(|c| c.is_control())
        && !path.split('/').any(|seg| seg == "..")
}

pub async fn read_blob(
    bare: &std::path::Path,
    rev: &str,
    path: &str,
) -> anyhow::Result<BlobResponse> {
    if !valid_path(path) {
        bail!("invalid path");
    }
    let out = forge::git_out(bare, &["ls-tree", "-z", "-l", rev, "--", path]).await?;
    let Some((_, sha, size, _, _)) = parse_tree_record(out.trim_end_matches('\0')) else {
        bail!("file not found in {rev}");
    };
    let truncated = size > MAX_BLOB as u64;
    let text = if truncated {
        String::new()
    } else {
        // cat-file by the object id we resolved — never from user input.
        forge::git_out(bare, &["cat-file", "blob", &sha]).await?
    };
    let binary = size > 0 && !truncated && text.contains('\u{0}');
    let text = if binary { String::new() } else { text };
    Ok(BlobResponse {
        sha: rev.to_string(),
        path: path.to_string(),
        blob: sha,
        size,
        truncated,
        binary,
        text,
    })
}

#[cfg(test)]
mod tests {

    //! Checkout and tree reads against a real bare mirror.

    use super::*;
    use crate::api::tests::Harness;

    /// A mirror that cannot serve the requested revision is a runtime error
    /// naming the mirror's state, never a panic: a debug assertion used to fire
    /// on an `Incomplete` mirror, and release builds said only "unknown
    /// revision". An `Incomplete` mirror is still checked out (it may hold an
    /// environment ref), so the failure has to come from the checkout itself.
    #[tokio::test]
    async fn a_checkout_of_a_missing_revision_names_the_mirror_state() {
        let h = Harness::new().await;
        let cfg = &h.state.config;
        let bare = bare_repo(cfg, "readybrew");
        std::fs::create_dir_all(bare.join("refs/heads")).expect("bare dir");
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").expect("head");
        std::fs::write(bare.join("refs/heads/main"), "0".repeat(40)).expect("main ref");
        assert_eq!(
            crate::transfer::rehydrate::mirror_state(cfg, "readybrew"),
            crate::transfer::rehydrate::MirrorState::Ready,
            "a Ready mirror is never hydrated from a read"
        );
        let dest = h.dir.join("dest");

        let err = checkout_worktree(&h.state.pool, cfg, "readybrew", "no-such-rev", &dest)
            .await
            .expect_err("the revision does not exist");

        let text = format!("{err:#}");
        assert!(
            text.contains("no-such-rev") && text.contains("Ready"),
            "the error names the revision and the mirror state: {text}"
        );
    }

    /// A checkout against a half-hydrated mirror must try to finish the
    /// hydrate. It used to look at `HEAD` alone, so a hydrate that crashed
    /// between `git init --bare` and its fetch made every read fail with
    /// "unknown revision" — the mirror looked present forever.
    #[tokio::test]
    async fn a_checkout_retries_a_half_hydrated_mirror() {
        let h = Harness::new().await;
        h.seed_app("halfbrew").await;
        let cfg = &h.state.config;
        // The debris: a bare repo with `HEAD` and no `main` ref.
        let bare = bare_repo(cfg, "halfbrew");
        std::fs::create_dir_all(bare.join("refs/heads")).expect("bare dir");
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").expect("head");
        assert_eq!(
            crate::transfer::rehydrate::mirror_state(cfg, "halfbrew"),
            crate::transfer::rehydrate::MirrorState::Incomplete
        );
        let dest = h.dir.join("dest");

        let err = checkout_worktree(&h.state.pool, cfg, "halfbrew", "main", &dest)
            .await
            .expect_err("the hydrate cannot reach the node in a test");

        // The error is the hydrate's, not a checkout of a mirror that has no
        // objects: the retry happened (the node sync fails with no node
        // behind the test's loopback port).
        let text = format!("{err:#}");
        assert!(
            text.contains("fetch") || text.contains("token"),
            "the checkout tried to finish the hydrate: {text}"
        );
        for checkout_error in ["unknown revision", "not a valid object name"] {
            assert!(
                !text.contains(checkout_error),
                "it failed in the hydrate, not in a checkout of an empty mirror: {text}"
            );
        }
    }

    const GIT_ENV: &[(&str, &str)] = &[
        ("GIT_AUTHOR_NAME", "Test"),
        ("GIT_AUTHOR_EMAIL", "test@example.com"),
        ("GIT_COMMITTER_NAME", "Test"),
        ("GIT_COMMITTER_EMAIL", "test@example.com"),
    ];

    async fn git(dir: &std::path::Path, args: &[&str]) -> String {
        exec::run_cmd("git", args, Some(dir), GIT_ENV, Duration::from_secs(30))
            .await
            .unwrap_or_else(|e| panic!("git {args:?} in {}: {e:#}", dir.display()))
    }

    /// A source repo with `main` (an exec script, a symlink and a data file)
    /// and a `preview` branch that changes the data file, cloned bare into
    /// `repos/<slug>.git` — the mirror layout the runner uses.
    async fn bare_mirror(dir: &std::path::Path, slug: &str) -> PathBuf {
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = dir.to_string_lossy().into_owned();
        let bare = bare_repo(&cfg, slug);
        tokio::fs::create_dir_all(bare.parent().expect("repos dir"))
            .await
            .expect("repos dir");
        let source = dir.join("source");
        std::fs::create_dir_all(&source).expect("source dir");
        git(&source, &["init", "-q", "--initial-branch=main", "."]).await;
        std::fs::write(source.join("app.js"), "main\n").expect("app.js");
        std::fs::write(source.join("run.sh"), "#!/bin/sh\necho hi\n").expect("run.sh");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                source.join("run.sh"),
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("exec bit");
            std::os::unix::fs::symlink("app.js", source.join("link.js")).expect("symlink");
        }
        git(&source, &["add", "-A"]).await;
        git(&source, &["commit", "-qm", "main"]).await;
        git(&source, &["checkout", "-q", "-b", "preview"]).await;
        std::fs::write(source.join("app.js"), "preview\n").expect("app.js");
        git(&source, &["commit", "-qam", "preview"]).await;
        git(&source, &["checkout", "-q", "main"]).await;
        git(
            dir,
            &[
                "clone",
                "-q",
                "--bare",
                source.to_str().expect("source path"),
                bare.to_str().expect("bare path"),
            ],
        )
        .await;
        bare
    }

    /// A deploy that is stopped or killed mid-checkout used to leave the
    /// mirror's own `index.lock` behind, and every later checkout of that app
    /// failed with "Unable to create '…/index.lock': File exists". The
    /// checkout owns its index, so the mirror's debris is irrelevant — and
    /// the tree comes out with the modes and links git recorded.
    #[tokio::test]
    async fn a_stale_index_lock_in_the_mirror_does_not_fail_a_checkout() {
        let h = Harness::new().await;
        let cfg = &h.state.config;
        let app = h.seed_app("lockbrew").await;
        // The deploy mirror hydrates from the node now, so seed through it:
        // one commit published to main on the harness fake.
        let work = h.dir.join("lockbrew-work");
        std::fs::create_dir_all(&work).expect("work");
        std::fs::write(work.join("app.js"), "main\n").expect("app.js");
        std::fs::write(work.join("run.sh"), "#!/bin/sh\necho hi\n").expect("run.sh");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(work.join("run.sh"), std::fs::Permissions::from_mode(0o755))
                .expect("exec bit");
            std::os::unix::fs::symlink("app.js", work.join("link.js")).expect("symlink");
        }
        git(&work, &["init", "-q", "--initial-branch=main", "."]).await;
        git(&work, &["add", "-A"]).await;
        git(&work, &["commit", "-qm", "main"]).await;
        let sha = git(&work, &["rev-parse", "HEAD"]).await.trim().to_string();
        let forge = crate::git::git_http::http_bare(cfg, &app.slug);
        std::fs::create_dir_all(forge.parent().expect("forge parent")).expect("forge parent");
        git(
            &h.dir,
            &["init", "-q", "--bare", forge.to_str().expect("forge")],
        )
        .await;
        git(
            &forge,
            &[
                "fetch",
                "-q",
                work.to_str().expect("work path"),
                "HEAD:refs/heads/main",
            ],
        )
        .await;
        crate::git::forge::publish_refname(&h.state, &app, "refs/heads/main", None, Some(&sha))
            .await
            .expect("publish main");

        // First checkout hydrates the deploy mirror; the stale lock lands
        // after, the way a killed checkout used to leave it.
        let first = h.dir.join("dest-first");
        checkout_worktree(&h.state.pool, cfg, "lockbrew", "refs/heads/main", &first)
            .await
            .expect("hydrate");
        let mirror = bare_repo(cfg, "lockbrew");
        std::fs::write(mirror.join("index.lock"), "").expect("stale lock");

        let dest = h.dir.join("dest");
        checkout_worktree(&h.state.pool, cfg, "lockbrew", "refs/heads/main", &dest)
            .await
            .expect("a stale lock in the mirror is not the checkout's state");

        assert_eq!(
            std::fs::read_to_string(dest.join("app.js")).expect("app.js"),
            "main\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dest.join("run.sh"))
                .expect("run.sh")
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111, "the exec bit survives: {mode:o}");
            assert_eq!(
                std::fs::read_link(dest.join("link.js")).expect("symlink"),
                std::path::Path::new("app.js")
            );
        }
    }

    /// Two checkouts of one mirror at different revs, into different
    /// directories, at the same time: a deploy plus a d1/project read, or a
    /// production deploy plus a preview. With one shared index they fought
    /// over `index.lock`; each own index makes them independent.
    #[tokio::test]
    async fn concurrent_checkouts_of_different_revs_do_not_share_state() {
        let dir = std::env::temp_dir().join(format!("noite-src-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bare = bare_mirror(&dir, "racebrew").await;
        let main_dest = dir.join("main");
        let preview_dest = dir.join("preview");

        let (main, preview) = tokio::join!(
            checkout_into(&bare, "refs/heads/main", &main_dest),
            checkout_into(&bare, "refs/heads/preview", &preview_dest),
        );
        main.expect("main checkout");
        preview.expect("preview checkout");

        assert_eq!(
            std::fs::read_to_string(main_dest.join("app.js")).expect("main app.js"),
            "main\n"
        );
        assert_eq!(
            std::fs::read_to_string(preview_dest.join("app.js")).expect("preview app.js"),
            "preview\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `git checkout -f <ref>` detached the mirror at that rev as a side
    /// effect, so a read (d1's project dir, a source preview) rewrote what a
    /// concurrent deploy looked at. A checkout leaves `HEAD` alone.
    #[tokio::test]
    async fn a_checkout_does_not_move_the_mirror_head() {
        let dir = std::env::temp_dir().join(format!("noite-src-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bare = bare_mirror(&dir, "headbrew").await;
        let head_before = std::fs::read_to_string(bare.join("HEAD")).expect("HEAD");

        checkout_into(&bare, "refs/heads/preview", &dir.join("dest"))
            .await
            .expect("checkout");

        assert_eq!(
            std::fs::read_to_string(bare.join("HEAD")).expect("HEAD"),
            head_before,
            "the mirror's HEAD still names its own branch"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A bare mirror with one commit of `files` at `main`, written through
    /// git plumbing (no worktree): the smallest fixture the tree reads need.
    async fn bare_with_files(bare: &std::path::Path, files: &[(&str, &[u8])]) -> String {
        std::fs::create_dir_all(bare).expect("bare dir");
        git(bare, &["init", "-q", "--bare", "."]).await;
        // A bare repo has no index; the fixture owns a scratch one so nested
        // paths work (mktree takes one tree level only).
        let index = bare.join("test-index");
        let index = index.to_string_lossy().into_owned();
        let mut env = GIT_ENV.to_vec();
        env.push(("GIT_INDEX_FILE", index.as_str()));
        for (path, content) in files {
            let sha = exec::run_cmd_stdin(
                "git",
                &["hash-object", "-w", "--stdin"],
                content,
                Some(bare),
                GIT_ENV,
                Duration::from_secs(30),
            )
            .await
            .expect("hash-object");
            let sha = String::from_utf8(sha).expect("sha");
            exec::run_cmd(
                "git",
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("100644,{},{}", sha.trim(), path),
                ],
                Some(bare),
                &env,
                Duration::from_secs(30),
            )
            .await
            .expect("update-index");
        }
        let tree = exec::run_cmd(
            "git",
            &["write-tree"],
            Some(bare),
            &env,
            Duration::from_secs(30),
        )
        .await
        .expect("write-tree");
        let commit = git(bare, &["commit-tree", tree.trim(), "-m", "seed"]).await;
        git(bare, &["update-ref", "refs/heads/main", commit.trim()]).await;
        commit.trim().to_string()
    }

    fn temp_bare(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("noite-src-{}-{}", name, crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bare = dir.join("probe.git");
        (dir, bare)
    }

    /// The prefix narrows the listing before the line pass: files outside it
    /// neither appear nor spend the read budget, and the aggregate budget
    /// stops further reads once spent.
    #[tokio::test]
    async fn tree_prefix_and_line_budget_apply_before_blob_reads() {
        let (dir, bare) = temp_bare("budget");
        let large = "a".repeat(100);
        bare_with_files(
            &bare,
            &[
                ("a-large.txt", large.as_bytes()),
                ("dir/one.txt", b"one\n"),
                ("dir/two.txt", b"two\n"),
            ],
        )
        .await;

        let prefixed = list_tree_capped(&bare, "main", Some("dir"), true, 4)
            .await
            .expect("prefixed tree");
        let paths: Vec<&str> = prefixed.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["dir/one.txt", "dir/two.txt"]);
        assert_eq!(prefixed.files[0].lines, Some(1));
        assert_eq!(
            prefixed.files[1].lines, None,
            "the 4-byte budget is spent after the first blob"
        );

        let all = list_tree_capped(&bare, "main", None, true, 4)
            .await
            .expect("full tree");
        assert_eq!(all.files[0].path, "a-large.txt");
        assert_eq!(
            all.files[0].lines, None,
            "a blob over the remaining budget is never read"
        );
        assert_eq!(all.files[1].lines, Some(1), "a later blob still fits");
        assert_eq!(all.files[2].lines, None, "budget spent");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Binary, empty and oversized blobs keep `lines: null` (empty counts 0),
    /// the listing keeps its size/mode fields, and no opt-in means no counts.
    #[tokio::test]
    async fn tree_lines_keep_binary_empty_and_oversize_blobs_null() {
        let (dir, bare) = temp_bare("blobs");
        let big = vec![b'x'; MAX_BLOB + 1];
        bare_with_files(
            &bare,
            &[
                ("bin.dat", b"a\0b"),
                ("empty.txt", b""),
                ("big.txt", &big),
                ("two.txt", b"one\ntwo\n"),
            ],
        )
        .await;

        let tree = list_tree(&bare, "main", None, true)
            .await
            .expect("tree with lines");
        let entry = |path: &str| {
            tree.files
                .iter()
                .find(|e| e.path == path)
                .unwrap_or_else(|| panic!("{path} listed"))
        };
        assert_eq!(entry("bin.dat").lines, None, "binary is null");
        assert_eq!(entry("empty.txt").lines, Some(0), "empty blob counts zero");
        assert_eq!(entry("big.txt").lines, None, "over the text cap is null");
        assert_eq!(entry("two.txt").lines, Some(2));
        assert_eq!(entry("big.txt").size, (MAX_BLOB + 1) as u64);
        assert_eq!(entry("two.txt").mode, "100644");

        let plain = list_tree(&bare, "main", None, false)
            .await
            .expect("tree without lines");
        assert!(
            plain.files.iter().all(|e| e.lines.is_none()),
            "line counts are opt-in"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
