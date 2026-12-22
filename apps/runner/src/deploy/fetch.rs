//! Source fetch: proving one SHA is servable (artifacts gate), and
//! materializing the build worktree from the deploy mirror — by hash from
//! the platform node, or from a bundle for Void upload artifacts.

use super::*;

/// What the artifacts gate decided for one queued attempt: the SHA is already
/// in the deploy mirror or the platform node served it by hash, the node is
/// reachable but cannot serve it, or the node cannot be reached at all —
/// never a silent skip. Only rollback attempts fail fast on a reachable node
/// that cannot serve the SHA (their SHA is historical and can never land
/// later); `Deploy` and `Resume` rows stay queued until they outlive the
/// missing-bundle grace so a SHA that simply hasn't synced yet still drives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ArtifactGate {
    /// Deployable now: the SHA resolves in the deploy mirror (seeded by the
    /// post-push sync, an earlier gate, or the materialize step's own fetch).
    Ready,
    /// The node is reachable but cannot serve this SHA (no ref advertises
    /// it and no object answers by hash): final for rollbacks, grace-bound
    /// for deploys and resumes.
    Missing,
    /// The node cannot be reached, or its answer cannot be judged (no
    /// operator token, missing repo row, transport error): the row stays
    /// queued and retries on a later tick.
    StoreUnavailable,
}

/// Prove this SHA is drivable before the driver spends a heavy slot: it
/// resolves in the deploy mirror already, or the platform node serves it by
/// hash (which also warms the mirror for the materialize step). Rollbacks of
/// any reachable SHA work — not only SHAs that are still some ref's tip.
pub(crate) async fn gate_artifacts(
    cfg: &Config,
    pool: &SqlitePool,
    app: &App,
    sha: &str,
) -> ArtifactGate {
    let mirror = crate::source::mirror::bare_repo(cfg, &app.slug);
    let dir = format!("--git-dir={}", mirror.display());
    if rev_parse_commit(&dir, sha).await {
        return ArtifactGate::Ready;
    }
    let token = match crate::source::platform::platform_operator_token(pool, cfg).await {
        Ok(token) => token,
        Err(e) => {
            tracing::warn!(slug = %app.slug, error = %format!("{e:#}"), "artifacts gate: no operator token");
            return ArtifactGate::StoreUnavailable;
        }
    };
    if crate::source::mirror::fetch_sha(cfg, &token, &app.id, &mirror, sha)
        .await
        .is_ok()
    {
        return ArtifactGate::Ready;
    }
    // The fetch failed: a reachable node means the SHA is truly absent
    // (Missing); an unreachable node means the row must wait (outage).
    match repo_is_reachable(pool, cfg, &app.id).await {
        true => ArtifactGate::Missing,
        false => ArtifactGate::StoreUnavailable,
    }
}

/// True when the platform node answers for this project's repo: the control
/// plane is up and the repo row exists. Any failure (transport, auth, an
/// unknown repo a later sweep heals) reads as unreachable — the gate stays
/// queued instead of failing an attempt it cannot judge.
async fn repo_is_reachable(pool: &SqlitePool, cfg: &Config, app_id: &str) -> bool {
    let client = match crate::source::platform::host_client(pool, cfg).await {
        Ok(client) => client,
        Err(_) => return false,
    };
    client
        .repo_info(
            crate::source::identity::NAMESPACE,
            &crate::source::identity::repo_name(app_id),
        )
        .await
        .is_ok()
}

/// Fetch one SHA into the app's deploy mirror and check it out into the
/// build worktree. The mirror persists across deploys, so repeated deploys of
/// one SHA never re-fetch; a cold mirror fetches by hash from the platform
/// node (no ref advertisement needed — rollbacks of pruned SHAs work as
/// long as the node still serves the objects).
/// True when `rev` resolves to a commit in the bare mirror. Resolvability,
/// not mere existence: a sync against an empty store leaves a dangling
/// HEAD behind, and a dangling ref judges no history.
pub(crate) async fn rev_parse_commit(git_dir: &str, rev: &str) -> bool {
    exec::run_cmd(
        "git",
        &[
            git_dir,
            "rev-parse",
            "--verify",
            &format!("{rev}^{{commit}}"),
        ],
        None,
        &[],
        Duration::from_secs(10),
    )
    .await
    .is_ok()
}
pub(crate) async fn materialize_sha(
    pool: &SqlitePool,
    cfg: &Config,
    app: &App,
    work: &Path,
    sha: &str,
) -> anyhow::Result<PathBuf> {
    let bare = crate::source::mirror::bare_repo(cfg, &app.slug);
    let Some(bare_arg) = bare.to_str() else {
        anyhow::bail!("deploy mirror path is not valid UTF-8: {}", bare.display());
    };
    tokio::fs::create_dir_all(&bare).await?;
    if !tokio::fs::try_exists(bare.join("HEAD")).await? {
        exec::run_cmd(
            "git",
            &["init", "--bare", bare_arg],
            Some(work),
            &[],
            Duration::from_secs(30),
        )
        .await?;
    }
    let dir = format!("--git-dir={}", bare.display());
    if !rev_parse_commit(&dir, sha).await {
        let token = crate::source::platform::platform_operator_token(pool, cfg)
            .await
            .map_err(|e| anyhow::anyhow!("artifacts fetch: no operator token: {e:#}"))?;
        crate::source::mirror::fetch_sha(cfg, &token, &app.id, &bare, sha)
            .await
            .map_err(|e| anyhow::anyhow!("platform node cannot serve {sha}: {e:#}"))?;
    }
    let src_dir = work.join("src");
    let _ = tokio::fs::remove_dir_all(&src_dir).await;
    tokio::fs::create_dir_all(&src_dir).await?;
    source::checkout_into(&bare, sha, &src_dir).await?;
    // The worktree stays 0700 (the runner's umask): the build stage hands it
    // to the app's build uid next, and any other app's uid must fail to
    // traverse it. Opening the mode here leaks every live worktree to every
    // other app's build (hostile `read:sibling-build-cache`).
    Ok(src_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;

    /// The platform fetch must leave the deploy worktree 0700: the build
    /// stage hands it to the app's build uid next, and any other app's uid
    /// must fail to traverse it. An opened mode leaks every live worktree
    /// to every other app's build (hostile `read:sibling-build-cache`).
    #[tokio::test]
    async fn platform_fetch_keeps_the_worktree_private() {
        let h = Harness::new().await;
        let app = h.seed_app("closedbrew").await;
        let cfg = &h.state.config;
        // Seed the deploy mirror with one commit so the fetch never dials
        // the platform node.
        let bare = crate::source::mirror::bare_repo(cfg, &app.slug);
        let seed = h.dir.join("seed");
        std::fs::create_dir_all(&seed).expect("seed dir");
        crate::source::tests::git(&seed, &["init", "-q", "-b", "main", "."]).await;
        std::fs::write(seed.join("app.js"), "main\n").expect("app.js");
        crate::source::tests::git(&seed, &["add", "-A"]).await;
        crate::source::tests::git(&seed, &["commit", "-qm", "main"]).await;
        crate::source::tests::git(
            &seed,
            &["init", "-q", "--bare", bare.to_str().expect("utf8")],
        )
        .await;
        crate::source::tests::git(&seed, &["push", "-q", bare.to_str().expect("utf8"), "main"])
            .await;
        let sha = String::from_utf8(crate::source::tests::git(&seed, &["rev-parse", "HEAD"]).await)
            .expect("utf8")
            .trim()
            .to_string();
        let work = h.dir.join("work");
        tokio::fs::create_dir_all(&work).await.expect("work");
        // Production preconditions: the runner boots with umask 077, so the
        // worktree starts private (the test harness inherits umask 022).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o700))
                .expect("private work");
        }
        let src = materialize_sha(&h.state.pool, cfg, &app, &work, &sha)
            .await
            .expect("materialize");
        assert!(src.join("app.js").is_file(), "the sha checks out");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&work)
                    .expect("stat work")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700,
                "the deploy worktree stays private to the app's build uid"
            );
        }
    }
}

/// The commit sha a fetch descriptor names, when it names one without the
/// store: the bare hex sha (the artifacts driver descriptor), the
/// `artifacts/<repo>/<sha>` tip key the webhook receiver mints, or the
/// legacy `/sha.bundle` suffix both bundle eras share. Bundle keys that name
/// no sha (and Void upload descriptors) return `None` — the caller keeps the
/// legacy bundle path for those.
pub(crate) fn object_sha(object_key: &str) -> Option<String> {
    let key = object_key.trim();
    if is_hex_sha(key) {
        return Some(key.to_lowercase());
    }
    if let Some(rest) = key.strip_prefix("artifacts/") {
        if let Some(sha) = rest.rsplit('/').next().filter(|s| is_hex_sha(s)) {
            return Some(sha.to_lowercase());
        }
    }
    regex::Regex::new(r"(?i)/([0-9a-f]{7,40})\.bundle$")
        .ok()?
        .captures(key)
        .and_then(|c| c.get(1).map(|m| m.as_str().to_lowercase()))
}

/// The artifacts fetch descriptor's sha: the bare hex sha the driver stores,
/// or the `artifacts/<repo>/<sha>` tip key. `None` keeps the legacy bundle
/// path (bundle keys of either era, Void upload descriptors).
pub(crate) fn artifact_sha(object_key: &str) -> Option<String> {
    let key = object_key.trim();
    if is_hex_sha(key) {
        return Some(key.to_lowercase());
    }
    key.strip_prefix("artifacts/")
        .and_then(|rest| rest.rsplit('/').next())
        .filter(|s| is_hex_sha(s))
        .map(|s| s.to_lowercase())
}

fn is_hex_sha(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_hexdigit())
}

/// What the upload gate decided for one queued attempt on a Void-created
/// project: the content-addressed bundle the deploy POST laid, the store
/// being unreadable, or a confirmed absence. The listing is authoritative
/// for the `noite-uploads/` prefix (nothing prunes it), so a missing key
/// is final for every intent — never a silent wedge, never a grace wait
/// for a push that will never come.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UploadGate {
    Ready(String),
    StoreUnavailable,
    Missing,
}

pub(crate) async fn gate_upload(
    cfg: &Config,
    app_slug: &str,
    app_id: &str,
    sha: &str,
) -> UploadGate {
    let key = crate::api::void_platform::drive::upload_bundle_key(app_slug, app_id, sha);
    let prefix = crate::api::void_platform::drive::upload_bundle_prefix(app_slug, app_id);
    let listing = match s3::s3_list_prefix(cfg, &cfg.s3_bucket, &prefix).await {
        Ok(listing) => listing,
        Err(_) => return UploadGate::StoreUnavailable,
    };
    let present: bool = serde_json::from_str::<serde_json::Value>(&listing)
        .ok()
        .and_then(|v| v.get("Contents")?.as_array().cloned())
        .is_some_and(|contents| {
            contents
                .iter()
                .any(|obj| obj.get("Key").and_then(|k| k.as_str()) == Some(key.as_str()))
        });
    if present {
        UploadGate::Ready(key)
    } else {
        UploadGate::Missing
    }
}

/// Close a bundleless attempt through the queued-only writer and log the
/// outcome at the level an operator tailing the driver needs: a warning
/// when the row actually closed, debug when a concurrent adoption won the
/// race and owns the attempt now.
pub(crate) async fn close_missing(
    pool: &SqlitePool,
    slug: &str,
    target_id: &str,
    row: &TargetDeployment,
    detail: &str,
) -> anyhow::Result<()> {
    let outcome: FailQueuedOutcome =
        fail_if_queued(pool, target_id, &row.id, row.generation, detail).await?;
    if outcome.is_applied() {
        tracing::warn!(slug = %slug, sha = %row.sha, "target driver: {detail}");
    } else {
        tracing::debug!(
            slug = %slug,
            sha = %row.sha,
            "target driver: row left queued state under the gate; leaving it"
        );
    }
    Ok(())
}

/// True when the row outlived the missing-bundle grace, measured from its
/// creation: the commit then provably never reached the ref. Unparseable
/// or future timestamps fail open (stay queued), never fail the attempt.
pub(crate) fn row_outlived_grace(row: &TargetDeployment, grace_s: u64) -> bool {
    let Ok(created) = chrono::DateTime::parse_from_rfc3339(&row.created_at) else {
        return false;
    };
    let age = chrono::Utc::now().signed_duration_since(created.with_timezone(&chrono::Utc));
    age.num_seconds() >= i64::try_from(grace_s).unwrap_or(i64::MAX)
}

/// Short human form of the grace for attempt errors: "15 min", "2 h", "45 s".
pub(crate) fn render_grace(grace_s: u64) -> String {
    if grace_s >= 3600 && grace_s.is_multiple_of(3600) {
        format!("{} h", grace_s / 3600)
    } else if grace_s.is_multiple_of(60) {
        format!("{} min", grace_s / 60)
    } else {
        format!("{grace_s} s")
    }
}

/// Drop the build worktree after a successful deploy. Best-effort by contract:
/// a failure only leaks the tree until the next deploy replaces it. Tenant
/// shapes of any depth go through `rm`, never a recursive removal.
pub(crate) async fn wipe_worktree(work: PathBuf) {
    if let Err(e) = exec::remove_tree_rm(work.clone()).await {
        tracing::warn!(work = %work.display(), error = %format!("{e:#}"), "deploy worktree wipe failed");
    }
}

/// Fetch one bundle's sha into the app's bare mirror at `git_ref` and check
/// that ref out into the worktree. Production checks out `refs/heads/main`;
/// an environment checks out its own branch or hidden preview ref, so two
/// targets of one app share the mirror (and the serialized build) without
/// checking out each other's tree.
pub(crate) async fn materialize_bundle(
    cfg: &Config,
    app: &App,
    work: &Path,
    bundle_path: &Path,
    sha: &str,
    git_ref: &str,
) -> anyhow::Result<PathBuf> {
    let bare = exec::work_root(cfg)
        .join("repos")
        .join(format!("{}.git", app.slug));
    let src_dir = work.join("src");
    tokio::fs::create_dir_all(&bare).await?;
    tokio::fs::create_dir_all(&src_dir).await?;
    if !tokio::fs::try_exists(bare.join("HEAD")).await? {
        let Some(bare_arg) = bare.to_str() else {
            anyhow::bail!("bare mirror path is not valid UTF-8: {}", bare.display());
        };
        exec::run_cmd(
            "git",
            &["init", "--bare", bare_arg],
            Some(work),
            &[],
            Duration::from_secs(30),
        )
        .await?;
    }
    let refspec = format!("+{sha}:{git_ref}");
    let Some(bundle_arg) = bundle_path.to_str() else {
        anyhow::bail!("bundle path is not valid UTF-8: {}", bundle_path.display());
    };
    exec::run_cmd(
        "git",
        &[
            &format!("--git-dir={}", bare.display()),
            "fetch",
            bundle_arg,
            &refspec,
        ],
        Some(work),
        &[],
        Duration::from_secs(60),
    )
    .await?;
    let _ = tokio::fs::remove_dir_all(&src_dir).await;
    tokio::fs::create_dir_all(&src_dir).await?;
    source::checkout_into(&bare, git_ref, &src_dir).await?;
    Ok(src_dir)
}
