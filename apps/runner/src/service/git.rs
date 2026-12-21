//! Git remote info + forge operations (branch/history/compare reads and the
//! branch mutations) for the control UI. Reads run on the forge mirror, which
//! the platform node fills (every pushed branch, pruned on delete); branch
//! create/delete go through [`forge::publish_ref`], so they publish to the
//! node exactly like a push and a deleted branch leaves the node.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::Access;
use crate::git::forge::{self, GitBranch, GitCommitDetail, GitCompare, GitLog, GitRefs};
use crate::git::git_http::list_refs;
use crate::host::exec;
use crate::models::App;
use crate::AppState;

use super::limits::KeyRateLimiter;
use super::projects::app_or_404;

/// Clone/browse coordinates. `url` is the stock remote; `s3Remote` is the
/// internal layout (debug).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitRemote {
    pub url: String,
    pub username: String,
    pub s3_remote: String,
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
}

pub async fn remote(state: &AppState, id: &str) -> Result<GitRemote, ApiError> {
    let app = app_or_404(state, id).await?;
    Ok(GitRemote {
        url: state.config.git_http_url(&app.slug),
        username: "git".into(),
        s3_remote: state.config.s3_git_remote(&app.slug),
        endpoint: state.config.s3_public_endpoint.clone(),
        bucket: state.config.s3_bucket.clone(),
        prefix: app.git_prefix,
    })
}

/// The forge's error vocabulary: an unknown ref is a 404, a malformed one a
/// 400, a lost compare-and-swap a 409.
fn forge_error(e: anyhow::Error) -> ApiError {
    let msg = format!("{e:#}");
    if msg.contains("not found") {
        ApiError::not_found(msg)
    } else if msg.contains("invalid ref") || msg.contains("invalid branch name") {
        ApiError::bad(msg)
    } else if msg.contains("quiesced for migration") {
        ApiError::conflict_code(
            crate::service::fence::CODE_QUIESCED,
            "project is quiesced for migration; resume it before writing",
        )
    } else if msg.contains("tip moved") {
        ApiError::conflict(msg)
    } else {
        ApiError::internal(msg)
    }
}

/// The app plus its node-synced forge mirror.
async fn app_repo(state: &AppState, id: &str) -> Result<(App, PathBuf), ApiError> {
    let app = app_or_404(state, id).await?;
    let bare = forge::read_mirror_for_app(state, &app)
        .await
        .map_err(ApiError::from_anyhow)?;
    Ok((app, bare))
}

/// Every branch, with distance from `main` and the deployed sha.
pub async fn refs(state: &AppState, id: &str) -> Result<GitRefs, ApiError> {
    let (app, bare) = app_repo(state, id).await?;
    forge::refs(&bare, app.last_deploy_sha.as_deref())
        .await
        .map_err(forge_error)
}

/// One page of history, optionally for a single file.
pub async fn log(
    state: &AppState,
    id: &str,
    reference: Option<&str>,
    path: Option<&str>,
    skip: Option<i64>,
    limit: Option<i64>,
) -> Result<GitLog, ApiError> {
    let (_app, bare) = app_repo(state, id).await?;
    let path = match path {
        Some(path) if !crate::deploy::source::valid_path(path) => {
            return Err(ApiError::bad("invalid path"));
        }
        other => other,
    };
    forge::log(&bare, reference, path, skip.unwrap_or(0), limit)
        .await
        .map_err(forge_error)
}

/// One commit's metadata, body, files and patch.
pub async fn commit(state: &AppState, id: &str, sha: &str) -> Result<GitCommitDetail, ApiError> {
    let (_app, bare) = app_repo(state, id).await?;
    forge::commit_detail(&bare, sha).await.map_err(forge_error)
}

/// `base..head` plus whether a squash merge of `head` into `base` is clean.
pub async fn compare(
    state: &AppState,
    id: &str,
    base: &str,
    head: &str,
) -> Result<GitCompare, ApiError> {
    let (_app, bare) = app_repo(state, id).await?;
    forge::compare(&bare, base, head).await.map_err(forge_error)
}

/// Create a branch at `from`. An existing branch is a 409.
pub async fn branch_create(
    state: &AppState,
    id: &str,
    name: &str,
    from: &str,
) -> Result<GitBranch, ApiError> {
    // A caller-supplied name, never a full ref: `refs/…` would be stored as
    // `refs/heads/refs/…`, shadowing the runner's reserved namespaces.
    if !forge::valid_user_branch_name(name) {
        return Err(ApiError::bad(format!("invalid branch name {name:?}")));
    }
    // `from` may be a branch, a tag or a sha; `resolve_user_ref` refuses the
    // runner's own namespaces, so a hidden workspace preview ref cannot start
    // an advertised branch (and publish another collaborator's snapshot).
    let (app, bare) = app_repo(state, id).await?;
    let sha = forge::resolve_user_ref(&bare, from)
        .await
        .map_err(forge_error)?;
    forge::publish_ref(state, &app, name, None, Some(&sha))
        .await
        .map_err(forge_error)?;
    forge::refs(&bare, app.last_deploy_sha.as_deref())
        .await
        .map_err(forge_error)?
        .branches
        .into_iter()
        .find(|branch| branch.name == name)
        .ok_or_else(|| ApiError::internal("branch missing after create"))
}

/// Delete a branch. Refuses `main` (400); an unknown branch is a 404 — unless
/// its name is itself `refs/…`-shaped, which is a 400. A branch already stored
/// under such a name (written before the validator) still deletes, so a repo
/// can be cleaned up; reads of it keep working through the same exact ref.
pub async fn branch_delete(state: &AppState, id: &str, name: &str) -> Result<(), ApiError> {
    if name == forge::DEFAULT_BRANCH {
        return Err(ApiError::bad("cannot delete the default branch"));
    }
    let (app, bare) = app_repo(state, id).await?;
    let refname = format!("refs/heads/{name}");
    let refs = list_refs(&bare).await.map_err(ApiError::from_anyhow)?;
    let Some(old) = refs.get(&refname).cloned() else {
        if !forge::valid_user_branch_name(name) {
            return Err(ApiError::bad(format!("invalid branch name {name:?}")));
        }
        return Err(ApiError::not_found(format!("branch {name:?} not found")));
    };
    forge::publish_ref(state, &app, name, Some(&old), None)
        .await
        .map_err(forge_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    async fn git(dir: &Path, args: &[&str]) -> String {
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
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap_or_else(|e| panic!("git {args:?}: {e:#}"))
    }

    struct Harness {
        state: AppState,
        app: App,
        dir: PathBuf,
        _tip_rx: crate::git::tips::TipReceiver,
    }

    impl Harness {
        async fn new(slug: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("noite-git-branches-{}", crate::models::new_id()));
            std::fs::create_dir_all(&dir).expect("temp dir");
            let (s3, _objects) = crate::testutil::spawn_stateful_s3_stub().await;
            let mut cfg = crate::config::config_for_tests();
            cfg.database_url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
            cfg.s3_endpoint = s3.clone();
            cfg.s3_public_endpoint = s3;
            cfg.base_domain = "noite.test".to_string();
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
                dns: Arc::new(crate::dns::FakeResolver::default()),
                bucket_ok: Arc::new(tokio::sync::RwLock::new((
                    true,
                    String::new(),
                    std::time::Instant::now(),
                ))),
                started_at: chrono::Utc::now(),
                source_maps: Default::default(),
            };
            let app = crate::db::create_app(
                &state.pool,
                &config,
                crate::db::NewApp {
                    name: slug,
                    slug,
                    user_id: "user_owner",
                    subdomain: &format!("{slug}.localhost"),
                    listen: 0,
                    internal: 0,
                },
            )
            .await
            .expect("app row");
            // The fake platform node the branch mutations push to (and the
            // reads fetch from) through the `source::mirror` test seam. HEAD
            // stays unborn (the node has no checkout), so deleting the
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
            Self {
                state,
                app,
                dir,
                _tip_rx: tip_rx,
            }
        }

        /// A bare mirror holding one commit on `main`, published like a push.
        async fn seed_main(&self) -> String {
            let bare = crate::git::git_http::http_bare(&self.state.config, &self.app.slug);
            let root = crate::host::exec::work_root(&self.state.config);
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
            let work = self.dir.join("scratch");
            std::fs::create_dir_all(&work).expect("work dir");
            git(&work, &["init", "-q", "--initial-branch=main", "."]).await;
            std::fs::write(work.join("a.txt"), "a\n").expect("write");
            git(&work, &["add", "-A"]).await;
            git(&work, &["commit", "-qm", "init"]).await;
            let sha = git(&work, &["rev-parse", "HEAD"]).await.trim().to_string();
            // Seed through the node (like a real push): the branch mutations
            // below resolve `from` against the node-synced mirror, and a
            // local-only ref would not survive the fetch that sync does.
            let node = crate::source::mirror::project_remote(&self.state.config, &self.app.id);
            git(
                &work,
                &[
                    "push",
                    "-q",
                    node.as_str(),
                    "+refs/heads/main:refs/heads/main",
                ],
            )
            .await;
            sha
        }

        async fn finish(self) {
            crate::source::mirror::remove_test_remote(&self.app.id);
            self.state.pool.close().await;
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            crate::source::mirror::remove_test_remote(&self.app.id);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn commit_body(branch: &str) -> super::super::source::SourceCommitBody {
        super::super::source::SourceCommitBody {
            actor: crate::git::git_identity::Actor {
                user_id: "user_1".into(),
                name: "Ada".into(),
            },
            files: vec![super::super::source::SourceCommitFile {
                path: "web.txt".into(),
                content: "hello\n".into(),
                encoding: None,
            }],
            moves: vec![],
            deletes: vec![],
            message: "web edit".into(),
            branch: Some(branch.into()),
            from_sha: None,
            expected_tip: None,
            role: Some("admin".into()),
        }
    }

    /// A caller-supplied `refs/…` name must not become a branch: it would be
    /// stored as `refs/heads/refs/…`, shadowing the reserved namespaces.
    #[tokio::test]
    async fn branch_create_refuses_a_refs_shaped_name() {
        let h = Harness::new("refs-create").await;
        h.seed_main().await;
        for name in ["refs/previews/x", "refs/notes/x", "refs/heads/main"] {
            let err = branch_create(&h.state, &h.app.id, name, "main")
                .await
                .expect_err("refs-shaped branch create must fail");
            assert!(
                format!("{err:?}").contains("invalid branch name"),
                "unexpected error for {name:?}: {err:?}"
            );
        }
        let refs = list_refs(&crate::git::git_http::http_bare(
            &h.state.config,
            &h.app.slug,
        ))
        .await
        .expect("refs");
        assert!(
            refs.keys().all(|key| !key.starts_with("refs/heads/refs/")),
            "nothing refs-shaped was published: {refs:?}"
        );
        h.finish().await;
    }

    /// The web commit's `branch` is caller input too (MCP `commit_files`
    /// reaches it through REST): a full ref there must be refused.
    #[tokio::test]
    async fn web_commit_refuses_a_refs_shaped_branch() {
        let h = Harness::new("refs-webcommit").await;
        h.seed_main().await;
        for branch in ["refs/heads/main", "refs/previews/x"] {
            let err = super::super::source::commit(&h.state, &h.app.id, &commit_body(branch))
                .await
                .expect_err("refs-shaped web commit must fail");
            assert!(
                format!("{err:?}").contains("invalid branch"),
                "unexpected error for {branch:?}: {err:?}"
            );
        }
        h.finish().await;
    }

    /// The ordinary case keeps working: a plain `feature/x` branch is created
    /// at the requested tip.
    #[tokio::test]
    async fn branch_create_accepts_a_plain_name() {
        let h = Harness::new("refs-plain").await;
        let sha = h.seed_main().await;
        let created = branch_create(&h.state, &h.app.id, "feature/x", "main")
            .await
            .expect("plain branch create");
        assert_eq!(created.name, "feature/x");
        assert_eq!(created.sha, sha);
        h.finish().await;
    }

    /// A branch already stored as `refs/heads/refs/…` (written before the
    /// validator) can still be deleted, so a repo can be cleaned up; an
    /// unknown one is refused as an invalid name rather than lingering.
    #[tokio::test]
    async fn branch_delete_cleans_up_a_legacy_refs_shaped_branch() {
        let h = Harness::new("refs-delete").await;
        let sha = h.seed_main().await;
        forge::publish_ref(&h.state, &h.app, "refs/previews/x", None, Some(&sha))
            .await
            .expect("seed legacy refs-shaped branch");
        branch_delete(&h.state, &h.app.id, "refs/previews/x")
            .await
            .expect("legacy refs-shaped branch deletes");
        let refs = list_refs(&crate::git::git_http::http_bare(
            &h.state.config,
            &h.app.slug,
        ))
        .await
        .expect("refs");
        assert!(!refs.contains_key("refs/heads/refs/previews/x"));
        let err = branch_delete(&h.state, &h.app.id, "refs/previews/y")
            .await
            .expect_err("unknown refs-shaped branch must fail");
        assert!(
            format!("{err:?}").contains("invalid branch name"),
            "unexpected error: {err:?}"
        );
        h.finish().await;
    }

    /// An environment tracks a real branch: a `refs/…` name is refused before
    /// the existence check runs.
    #[tokio::test]
    async fn environment_create_refuses_a_refs_shaped_branch() {
        let h = Harness::new("refs-env").await;
        h.seed_main().await;
        let err = super::super::environments::create(
            &h.state,
            &h.app.id,
            "refs/previews/x",
            None,
            Some("push"),
        )
        .await
        .expect_err("refs-shaped environment branch must fail");
        assert!(
            format!("{err:?}").contains("invalid branch name"),
            "unexpected error: {err:?}"
        );
        h.finish().await;
    }

    /// A one-off branch deploy names a branch, never a full ref in disguise.
    #[tokio::test]
    async fn branch_deploy_refuses_a_refs_shaped_reference() {
        let h = Harness::new("refs-deploy").await;
        h.seed_main().await;
        let err = super::super::deploys::prepare_branch_deploy(
            &h.state,
            &h.app.id,
            "refs/heads/refs/previews/x",
            Some("admin"),
        )
        .await
        .err()
        .expect("refs-shaped deploy reference must fail");
        assert!(
            format!("{err:?}").contains("must be a branch"),
            "unexpected error: {err:?}"
        );
        h.finish().await;
    }
}

/// Per-principal mutation budget for the commit + archive endpoints (grants
/// parity: commits hash, build and publish, archives zip and upload, so one
/// principal may drive neither without bound). Past it both answer 429 with
/// `Retry-After`. Checked before any authz detail, so a spent principal
/// learns nothing new past this point, valid request or not.
/// Hard ceiling on one archive's total blob bytes.
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
/// Presigned archive URL lifetime, in seconds (stack spec §4.6: 1 h).
const ARCHIVE_URL_SECS: u64 = 3600;

pub(crate) static COMMIT_MUTATION_LIMITER: LazyLock<KeyRateLimiter> =
    LazyLock::new(|| KeyRateLimiter::with_budget(60, Duration::from_secs(60)));

/// Limiter key for the commit/archive budget: principal *and* project, so
/// one service principal fronting many projects (Outer) gets a full budget
/// per project while one principal still cannot flood a single project.
pub(crate) fn mutation_limit_key(principal_id: &str, project: &str) -> String {
    format!("commit-mutation:{principal_id}:{project}")
}

pub(crate) fn mutation_rate_limit(access: &Access, project: &str) -> Result<(), ApiError> {
    // Keyed on the raw path value because the check runs before authz (a
    // spent caller learns nothing new past this point); slug/id spellings
    // are at most two buckets.
    if let Err(retry_after) = COMMIT_MUTATION_LIMITER.decision(
        &mutation_limit_key(&access.principal_id, project),
        Instant::now(),
    ) {
        return Err(ApiError::rate_limited(retry_after.as_secs().max(1)));
    }
    Ok(())
}

/// `POST /api/v1/projects/{project_id}/archives` body.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveBody {
    /// Branch, tag, `refs/drafts/<id>` or sha (default: `main`'s tip).
    #[serde(default)]
    pub r#ref: Option<String>,
}

/// A one-hour presigned download of the revision's zip.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Archive {
    /// The archived commit sha.
    pub sha: String,
    /// Zip size, in bytes.
    pub size_bytes: u64,
    /// Presigned GET URL, valid one hour.
    pub url: String,
    /// When the URL stops working (ISO-8601 UTC).
    pub expires_at: String,
}

/// Resolve a read/commit ref: absent means `main`'s tip (a repo whose `main`
/// has no commit yet reads 404 with the push hint, like the v1 source
/// reads); an explicit ref goes through the draft-aware resolver.
/// The archive read vocabulary: an unknown ref is a 404, a malformed one a
/// 400 (the commits flavor — `tip_moved`/`blob_conflict` coded conflicts —
/// kept verbatim from the API layer so wire behavior never changes).
fn archive_forge_error(e: anyhow::Error) -> ApiError {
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

pub(crate) async fn resolve_read_ref(
    bare: &std::path::Path,
    reference: Option<&str>,
) -> Result<String, ApiError> {
    match reference.map(str::trim).filter(|r| !r.is_empty()) {
        Some(reference) => forge::resolve_api_ref(bare, reference)
            .await
            .map_err(archive_forge_error),
        None => {
            let refs = list_refs(bare)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            refs.get(&format!("refs/heads/{}", forge::DEFAULT_BRANCH))
                .cloned()
                .ok_or_else(|| {
                    ApiError::not_found("repository has no commits yet (push to create it)")
                })
        }
    }
}

/// The app plus its node-synced forge mirror, resolved by id or slug
/// under `check` (scope before existence).
pub(crate) async fn scoped_app_repo(
    state: &AppState,
    access: &Access,
    id: &str,
    check: fn(&Access, &str) -> Result<(), ApiError>,
) -> Result<(App, std::path::PathBuf), ApiError> {
    let app =
        super::projects::resolve_scoped_project(&state.pool, access, id.trim(), check).await?;
    let bare = forge::read_mirror(state, &app.slug)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok((app, bare))
}

/// Total blob bytes under `rev` (symlinks count their target path length,
/// like the tree does).
async fn tree_bytes(bare: &std::path::Path, rev: &str) -> anyhow::Result<u64> {
    let out = forge::git_out(bare, &["ls-tree", "-r", "-z", "-l", rev]).await?;
    let mut total = 0u64;
    for record in out.trim_end_matches('\0').split('\0') {
        if record.is_empty() {
            continue;
        }
        let Some((head, _)) = record.rsplit_once('\t') else {
            continue;
        };
        let tokens: Vec<&str> = head.split_whitespace().collect();
        if tokens.len() < 4 || tokens[1] != "blob" {
            continue;
        }
        total += tokens[3].parse::<u64>().unwrap_or(0);
        if total > MAX_ARCHIVE_BYTES {
            break;
        }
    }
    Ok(total)
}

/// MCP/HTTP shared mutation: zip one revision into the store and answer a
/// one-hour presigned download. Needs `project:read` even though it writes a
/// content-addressed store object, because no project state moves. Trees over
/// 64 MiB are refused with 400.
/// Best-effort mutation audit for the archive path: a failure to append
/// never fails the request itself, it only logs.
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

pub async fn create_archive(
    state: &AppState,
    access: &Access,
    project: &str,
    body: &ArchiveBody,
) -> Result<Archive, ApiError> {
    let project = project.trim();
    if let Err(limited) = mutation_rate_limit(access, project) {
        audit_mutation(
            &state.pool,
            access,
            "archive.create",
            project,
            None,
            "denied",
        )
        .await;
        return Err(limited);
    }
    let (app, bare) = scoped_app_repo(
        state,
        access,
        project,
        super::projects::require_project_read,
    )
    .await?;
    let sha = resolve_read_ref(&bare, body.r#ref.as_deref()).await?;
    if tree_bytes(&bare, &sha)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        > MAX_ARCHIVE_BYTES
    {
        return Err(ApiError::bad(
            "revision is larger than 64 MiB; fetch it through tree/file reads instead",
        ));
    }
    let bytes = exec::run_cmd(
        "git",
        &[
            &format!("--git-dir={}", bare.display()),
            "archive",
            "--format=zip",
            &sha,
        ],
        None,
        &[],
        Duration::from_secs(60),
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let size_bytes = bytes.len() as u64;
    // Deterministic key: re-archiving one sha rewrites the same bytes, so
    // the object never accumulates.
    let key = format!("archives/{}/{sha}.zip", app.id);
    let tmp = std::env::temp_dir().join(format!(
        "noite-archive-{}-{sha}.zip",
        crate::models::new_id()
    ));
    tokio::fs::write(&tmp, bytes)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let put = crate::host::s3::s3_cp_upload(&state.config, &tmp, &key).await;
    let _ = tokio::fs::remove_file(&tmp).await;
    put.map_err(|e| ApiError::internal(e.to_string()))?;
    use rusty_s3::S3Action as _;
    let (handle, creds) = crate::host::s3::s3_bucket(&state.config, &state.config.s3_bucket)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let url = handle
        .get_object(Some(&creds), &key)
        .sign(Duration::from_secs(ARCHIVE_URL_SECS));
    let expires_at = chrono::Utc::now() + chrono::Duration::seconds(ARCHIVE_URL_SECS as i64);
    audit_mutation(
        &state.pool,
        access,
        "archive.create",
        &app.id,
        Some(&sha),
        "ok",
    )
    .await;
    Ok(Archive {
        sha,
        size_bytes,
        url: url.as_str().to_string(),
        expires_at: expires_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    })
}
