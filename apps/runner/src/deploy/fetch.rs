//! Source fetch: bundle gating, mirror probing, and materializing the build worktree.

use super::*;

/// What the bundle gate decided for one queued attempt: the S3 tip bundle
/// the push path lays, a SHA on this ref's pushed history (which the
/// pipeline materializes from the warm deploy mirror instead), a store
/// outage the driver must ride out, or a cold mirror it cannot judge yet —
/// never a silent skip. Only rollback attempts fail fast on a
/// healthy-but-empty listing (their SHA is historical and can never land
/// later); `Deploy` and `Resume` rows stay queued until they outlive the
/// missing-bundle grace so a bundle that simply hasn't landed yet still
/// drives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BundleGate {
    /// Deployable now: the S3 tip bundle, or the canonical key served
    /// from the warm deploy mirror (a rollback past the previous push
    /// still builds — the pipeline skips the download when the objects
    /// are local and the SHA is on the ref's pushed history).
    Ready(String),
    /// The listing succeeded and names no bundle, and the synced mirrors
    /// cannot serve the SHA either: final for rollbacks (fail the
    /// attempt), grace-bound for deploys and resumes.
    Missing,
    /// The push mirror has no resolvable HEAD even after a sync
    /// (wipe/restore with the store still converging, or an empty shell
    /// the sync left behind): no history to judge against, so the row
    /// stays queued — never failed.
    NotFinal,
    /// The listing itself failed, or the mirror sync did: a store outage
    /// retries on a later tick, never fails the attempt.
    StoreUnavailable,
}

/// Prove this SHA is drivable on this target's ref before the driver spends
/// a heavy slot: the exact S3 key the push path lays
/// (`git/<slug>/<ref>/…`), or a commit on the ref's pushed history whose
/// objects sit in the deploy mirror. A missing bundle on a healthy
/// listing fails a rollback attempt, grace-bounds a deploy or resume,
/// and stays queued while a mirror is too cold to judge; an unreadable
/// listing (store outage) always retries.
pub(crate) async fn gate_bundle(
    cfg: &Config,
    wal: &GitWal,
    slug: &str,
    git_ref: &str,
    sha: &str,
) -> BundleGate {
    let key = format!("git/{slug}/{git_ref}/{sha}.bundle");
    let prefix = format!("git/{slug}/{git_ref}/");
    let listing = match s3::s3_list_prefix(cfg, &cfg.s3_bucket, &prefix).await {
        Ok(listing) => listing,
        Err(_) => return BundleGate::StoreUnavailable,
    };
    let value: serde_json::Value = match serde_json::from_str(&listing) {
        Ok(value) => value,
        Err(_) => return BundleGate::StoreUnavailable,
    };
    // A parseable listing is authoritative: S3 names every key under the
    // prefix, so a missing key means the bundle is gone (pruned by a
    // newer push), not merely slow. An absent `Contents` is the empty
    // prefix — equally authoritative.
    let present = value
        .get("Contents")
        .and_then(|c| c.as_array())
        .is_some_and(|contents| {
            contents
                .iter()
                .any(|obj| obj.get("Key").and_then(|k| k.as_str()) == Some(key.as_str()))
        });
    if present {
        return BundleGate::Ready(key);
    }
    match mirror_probe(cfg, wal, slug, git_ref, sha).await {
        MirrorProbe::Ready => BundleGate::Ready(key),
        MirrorProbe::Absent => BundleGate::Missing,
        MirrorProbe::NotFinal => BundleGate::NotFinal,
        MirrorProbe::StoreDown => BundleGate::StoreUnavailable,
    }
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

/// What the two-mirror probe found: the push mirror holds the real pushed
/// refs, the deploy mirror the objects the pipeline reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MirrorProbe {
    /// The deploy mirror holds the objects and the SHA is on the ref's
    /// pushed history: the pipeline builds without the S3 bundle.
    Ready,
    /// Both mirrors are warm enough to judge and the SHA is not servable:
    /// not on the pushed history, or objects the pipeline reads are
    /// absent. Final.
    Absent,
    /// The push mirror has no resolvable HEAD even after a sync
    /// (wipe/restore with the store still converging, or an empty shell
    /// the sync left behind): no history to judge against. Never
    /// final — the row stays queued.
    NotFinal,
    /// The mirror sync itself failed: treat like a store outage.
    StoreDown,
}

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

/// The pipeline's warm-mirror read, reused by the driver gate and bound
/// to this target's ref. Two mirrors compose here on purpose:
/// - the deploy mirror (`repos/<slug>.git`) must hold the objects the
///   pipeline will read (`cat-file -e`);
/// - the SHA must be an ancestor of `git_ref` in the push mirror
///   (`git-http/<slug>.git`), which holds the real pushed refs.
///
/// The deploy mirror's own refs cannot answer ancestry: `materialize_bundle`
/// force-moves them on every production run (rollbacks included), so they
/// track the last deploy, not upstream history — reading them would fail a
/// roll-forward between rollbacks and admit branch-deploy commits. When the
/// push mirror's HEAD won't resolve, the probe syncs it through the
/// process WAL (never a second WAL, whose locks wouldn't be shared): a
/// sync error reads as a store outage. What is judged afterwards is the
/// target ref itself, so a preview ref drives while `main` is still
/// unborn; a ref that still won't resolve is not final. Both probes are
/// read-only and bounded; an unknown SHA is simply absent.
pub(crate) async fn mirror_probe(
    cfg: &Config,
    wal: &GitWal,
    slug: &str,
    git_ref: &str,
    sha: &str,
) -> MirrorProbe {
    let push_bare = crate::git::git_http::http_bare(cfg, slug);
    let push_dir = format!("--git-dir={}", push_bare.display());
    // Resolvability, not mere existence: a sync against an empty store
    // leaves a dangling HEAD behind, which judges nothing.
    if !rev_parse_commit(&push_dir, "HEAD").await {
        // Cold or empty-shell push mirror (wipe/restore): rebuild from
        // the store before judging history. Only this case syncs — a
        // warm mirror's refs move on pushes, which the probe reads
        // lock-free.
        if wal.ensure_synced(slug).await.is_err() {
            return MirrorProbe::StoreDown;
        }
        if !rev_parse_commit(&push_dir, git_ref).await {
            return MirrorProbe::NotFinal;
        }
    }
    let deploy_bare = crate::deploy::source::bare_repo(cfg, slug);
    if !deploy_bare.join("HEAD").exists() {
        return MirrorProbe::NotFinal;
    }
    if exec::run_cmd(
        "git",
        &[
            &format!("--git-dir={}", deploy_bare.display()),
            "cat-file",
            "-e",
            sha,
        ],
        None,
        &[],
        Duration::from_secs(10),
    )
    .await
    .is_err()
    {
        return MirrorProbe::Absent;
    }
    // Lock-free read of the WAL-managed push mirror: a concurrent push only
    // ever shows the previous ref, which delays a drive by one tick at worst.
    if exec::run_cmd(
        "git",
        &[
            &format!("--git-dir={}", push_bare.display()),
            "merge-base",
            "--is-ancestor",
            sha,
            git_ref,
        ],
        None,
        &[],
        Duration::from_secs(10),
    )
    .await
    .is_ok()
    {
        MirrorProbe::Ready
    } else {
        MirrorProbe::Absent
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
/// a failure only leaks the tree until the next deploy replaces it.
pub(crate) async fn wipe_worktree(work: PathBuf) {
    let _ = tokio::fs::remove_dir_all(&work).await;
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
