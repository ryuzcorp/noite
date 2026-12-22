//! Ephemeral Cello side fleets for Noite Replay (stack spec §7.2).
//!
//! [`CelloSideProvisioner`] is the delivery-wave [`SideProvisioner`][run]
//! behind the replay queue worker: for each claimed run it provisions two
//! disposable sides (`base` and `head`), each an isolated Cello namespace
//! under `replays/<replay_id>/<side>/`, and tears both down on every exit
//! path. The executor ([`run`][run]) only relies on the trait contract —
//! same fixture bytes in, fenced fleet out, teardown always — so unit tests
//! drive the worker with a fake provisioner and no live Cello.
//!
//! Isolation properties (fail-closed, never touching production):
//!
//! - **Namespace:** every side serves its own bucket prefix
//!   (`s3://<bucket>/replays/<replay_id>/<side>`). A prefix outside
//!   `replays/` is refused before any fleet work, so a miscoded caller can
//!   never aim a side at `fleets/` or `envs/`.
//! - **Credentials:** each side mints an ephemeral prefix-scoped bucket key
//!   (the store provider's own [`prefix_policy`][policy], limited to the
//!   side's prefix) that is revoked at teardown. No production scope key is
//!   ever minted, read, or placed in a side's environment: on `root`
//!   installs replay refuses to provision in multi tenancy and warns in
//!   single (the same trust rule tenant process credentials follow).
//! - **Code:** the side serves the pinned SHA checked out from the project's
//!   own bare mirror at the recorded revision — never a branch tip, never
//!   another app's tree. The staged generation is content-addressed, and
//!   its `worker=version` pair is recorded as the run's artifact pin.
//! - **Identity:** in cloud tenancy every side runs as the project's own
//!   allocated uid/gid from `app_uid` (the same identity as its fleets and
//!   builds), and the state dir is handed to that uid/gid. Without a project
//!   uid the side refuses; cloud never falls back to the shared fleet uid or
//!   root.
//! - **Fence:** every side has a mandatory cgroup v2 leaf, and a per-side
//!   `inet noite_replay` nftables table keyed by that leaf's cgroup id
//!   (`crate::replay::nft_egress`) accepts only loopback, the configured store
//!   endpoint, and DNS to the configured nameservers, then drops the rest.
//!   Provisioning installs the table and verifies it from inside the side's
//!   cgroup before returning; a missing anchor/leaf/nft install or a
//!   successful outbound canary dial fails closed in every tenancy.
//!   `CELLO_EGRESS=public` plus the store exception stays as defense in
//!   depth.
//! - **Teardown:** the fleet child is killed (TERM, then KILL), the side's
//!   cgroup id is removed from the replay fence table, the side prefix is
//!   wiped, the ephemeral key is revoked, the state dir and the cgroup leaf
//!   are removed. Every step is best-effort with a log line — teardown never
//!   fails the run — and every provision failure path aborts whatever it
//!   already created.
//!
//! v1 scope notes (honest limits, not silent gaps):
//!
//! - One disposable D1 per side: checkouts declaring more than one D1
//!   database refuse, instead of seeding several bindings into one handle.
//! - The revision's tree is staged as-is (`cello deploy --no-activate` +
//!   one `cello activate`, the same ordered-fleet seam production deploys
//!   use). Repos whose serving bundle needs a runner build step stay a
//!   delivery follow-up; the executor contract is unchanged.
//!
//! [run]: crate::replay::run
//! [policy]: crate::credentials::prefix_policy

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sqlx::SqlitePool;

use crate::config::{Config, Tenancy};
use crate::replay::egress::{check_host_capability, FenceKind, FenceReceipt};
use crate::replay::materialize::materialize;
use crate::replay::run::{
    is_pinned_sha, CelloD1, ProvisionedSide, RunError, Side, SideError, SideProvisioner,
};
use crate::replay::scenario::Scenario;
use crate::replay::store::{ReplayClaim, ReplayStore};
use crate::{db, models};

/// Bound for one `cello --version` probe: a version string must never stall
/// the worker's claim loop.
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound for staging one revision's tree (`cello deploy --no-activate` with
/// one infra retry inside, like production deploys).
const STAGE_TIMEOUT: Duration = Duration::from_secs(180);
/// Bound for the one `cello activate` serving the staged generation.
const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(60);
/// Bound for a side fleet to accept loopback traffic after spawn.
const FLEET_READY_TIMEOUT: Duration = Duration::from_secs(90);
/// Grace between SIGTERM and SIGKILL at teardown.
const FLEET_TERM_GRACE: Duration = Duration::from_secs(5);
/// Kept stderr lines per side fleet child, for the runner log only.
const STDERR_TAIL_LINES: usize = 50;
/// Largest single migration file read, in bytes (matches the seed-file cap).
const MAX_MIGRATION_BYTES: usize = 1024 * 1024;
/// Largest total migration SQL read per side (a dump is not a migration).
const MAX_MIGRATIONS_TOTAL_BYTES: usize = 4 * 1024 * 1024;

/// The Cello-backed [`SideProvisioner`][run]: ephemeral isolated namespace
/// per side, real checkout at the recorded SHA, staged generation served on
/// loopback, teardown on every exit path.
pub struct CelloSideProvisioner {
    pool: SqlitePool,
    config: Arc<Config>,
    active: tokio::sync::Mutex<HashMap<String, SideChild>>,
}

/// One running side fleet, held until [`SideProvisioner::teardown`].
struct SideChild {
    child: tokio::process::Child,
    state_dir: PathBuf,
    key: Option<EphemeralKey>,
    bucket: String,
    prefix: String,
    cgroup_dir: Option<PathBuf>,
}

/// The bucket credential a side fleet holds: an ephemeral prefix-scoped key
/// (revoked at teardown), or the runner's own store env on single-tenancy
/// `root` installs where scoped keys do not exist.
#[derive(Clone)]
enum EphemeralKey {
    Scoped {
        provider: Arc<dyn crate::credentials::CredentialProvider>,
        handle: String,
    },
    Root,
}

impl CelloSideProvisioner {
    /// Build from the runner's pool and config. Infallible: misconfiguration
    /// surfaces per-run at [`SideProvisioner::provision`] (fail-closed),
    /// never at worker boot.
    pub fn new(pool: SqlitePool, config: Arc<Config>) -> Self {
        Self {
            pool,
            config,
            active: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Abort a half-provisioned side: kill the child, revoke the key, wipe
    /// the prefix and the state dir, drop the cgroup leaf. Best-effort with
    /// log lines; used by every provision failure path and by teardown.
    #[allow(clippy::too_many_arguments)]
    async fn abort_partial(
        &self,
        replay_id: &str,
        side: Side,
        child: Option<tokio::process::Child>,
        state_dir: &Path,
        bucket: &str,
        prefix: &str,
        key: Option<EphemeralKey>,
        cgroup_dir: Option<PathBuf>,
    ) {
        if let Some(child) = child {
            kill_child(child).await;
        }
        if let Some(key) = key {
            revoke_key(&key).await;
        }
        if let Err(e) = crate::host::s3::s3_rm_prefix(&self.config, bucket, prefix).await {
            tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %format!("{e:#}"), "replay side prefix wipe failed");
        }
        if let Err(e) = tokio::fs::remove_dir_all(state_dir).await {
            tracing::warn!(replay = %replay_id, side = %side.as_str(), dir = %state_dir.display(), error = %e, "replay side state dir removal failed");
        }
        if let Some(dir) = cgroup_dir {
            // Drop the side from the replay fence table before removing its
            // leaf (child is already dead). Best-effort at teardown; a failed
            // re-render leaves a stale drop keyed by a dead cgroup id that
            // the next install re-render clears.
            if let Ok(id) = crate::replay::nft_egress::cgroup_id(&dir) {
                if let Err(e) = crate::replay::nft_egress::uninstall(id).await {
                    tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %e, "replay side egress fence removal failed");
                }
            }
            crate::fleet::cgroups::remove_fleet_cgroup(&dir);
        }
    }
}

/// Kill a side fleet child: SIGTERM, a short grace, then SIGKILL.
/// Best-effort; the caller logs nothing (teardown already narrates).
async fn kill_child(mut child: tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: `kill` with a signal number only queues a signal; no
        // invariants to uphold across the call.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
        if tokio::time::timeout(FLEET_TERM_GRACE, child.wait())
            .await
            .is_ok()
        {
            return;
        }
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

/// Revoke an ephemeral side key. Best-effort; failures stay in the log —
/// the key is prefix-scoped, so a missed revoke narrows to the dead side.
async fn revoke_key(key: &EphemeralKey) {
    if let EphemeralKey::Scoped { provider, handle } = key {
        if let Err(e) = provider.revoke(handle).await {
            tracing::warn!(handle = %handle, error = %format!("{e:#}"), "replay side key revoke failed");
        }
    }
}

/// Parse the side's bucket prefix back to its run: `replays/<id>/<side>/`.
/// Anything else — including any production prefix — is refused before any
/// fleet, checkout, or key work.
fn parse_side_prefix(bucket_prefix: &str, side: Side) -> Result<String, RunError> {
    let malformed = || {
        RunError::Side(SideError::new(
            None,
            "prepare",
            "replay side prefix is outside the replay namespace; refusing",
        ))
    };
    let rest = bucket_prefix
        .strip_prefix("replays/")
        .ok_or_else(malformed)?;
    let (replay_id, side_seg) = rest.split_once('/').ok_or_else(malformed)?;
    if side_seg.trim_end_matches('/') != side.as_str()
        || replay_id.is_empty()
        || !replay_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(malformed());
    }
    Ok(replay_id.to_string())
}

/// Re-verify a claimed run's recorded pins before any fleet work: the
/// scenario, fixture, and env bytes the worker is about to execute must
/// still digest to the pins the enqueue call recorded. A mismatch fails the
/// run closed without provisioning. Shared by the worker loop (fast fail
/// before the heavy permit) and the provisioner (defense in depth).
pub async fn verify_claim_pins(store: &ReplayStore, claim: &ReplayClaim) -> Result<(), String> {
    let row = store
        .get_run(&claim.replay_id)
        .await
        .map_err(|e| format!("run row lookup failed ({e})"))?
        .ok_or_else(|| "run row vanished before execution".to_string())?;
    if row.base_sha != claim.base_sha.to_lowercase()
        || row.head_sha != claim.head_sha.to_lowercase()
    {
        return Err("recorded revision pins moved under the claim; refusing".to_string());
    }
    let scenario = Scenario::parse_yaml(&claim.scenario_text)
        .map_err(|e| format!("queued scenario refused ({e})"))?;
    let fixture_texts: BTreeMap<String, String> = serde_json::from_str(&claim.fixtures_text)
        .map_err(|e| format!("queued fixtures refused ({e})"))?;
    serde_json::from_str::<serde_json::Value>(&claim.env_text)
        .map_err(|e| format!("queued env refused ({e})"))?;
    let fixtures: BTreeMap<String, Vec<u8>> = fixture_texts
        .into_iter()
        .map(|(binding, text)| (binding, text.into_bytes()))
        .collect();
    let materialized =
        materialize(&scenario, &fixtures).map_err(|e| format!("queued inputs refused ({e})"))?;
    if materialized.scenario_digest != row.scenario_digest {
        return Err(
            "recorded scenario digest no longer matches the queued scenario; refusing".to_string(),
        );
    }
    let recorded: BTreeMap<String, String> = serde_json::from_str(&row.fixture_digests)
        .map_err(|e| format!("recorded fixture pins unreadable ({e})"))?;
    if materialized.fixture_digests != recorded {
        return Err(
            "recorded fixture pack digest no longer matches the queued fixtures; refusing"
                .to_string(),
        );
    }
    Ok(())
}

/// The failure for one provision step: fixed words plus the side, never
/// paths, buckets, or subprocess text (those stay in the runner log).
fn provision_error(side: Option<Side>, stage: &str, what: &str) -> RunError {
    RunError::Side(SideError::new(side, stage, what.to_string()))
}

/// Pick the uid/gid a replay side fleet runs as. Cloud tenancy uses the
/// project's own allocated uid for both (one uid per project for fleets and
/// builds, gid == uid) and never falls back to the shared fleet uid or root;
/// without a uid it refuses. Other tenancies keep the install's shared fleet
/// identity, mirroring `supervisor::fleet_identity`.
fn select_side_identity(
    tenancy: Tenancy,
    project_uid: Option<u32>,
    fleet_uid: Option<u32>,
    fleet_gid: Option<u32>,
) -> Result<(Option<u32>, Option<u32>), &'static str> {
    if tenancy.is_cloud() {
        match project_uid {
            Some(uid) if uid != 0 => Ok((Some(uid), Some(uid))),
            Some(_) => Err("cloud project uid 0 is never a valid replay identity"),
            None => Err(
                "cloud project has no allocated uid; refusing to run replay as a shared identity",
            ),
        }
    } else {
        Ok((fleet_uid, fleet_gid))
    }
}

/// Resolve the replay side identity for `project_id`: in cloud tenancy this
/// allocates the project's uid on first need through `app_uid` (same call as
/// `supervisor::fleet_identity`) and fails closed when allocation is absent
/// or exhausted.
async fn resolve_side_identity(
    pool: &SqlitePool,
    config: &Config,
    project_id: &str,
) -> Result<(Option<u32>, Option<u32>), String> {
    let project_uid = if config.tenancy.is_cloud() {
        db::alloc::ensure_app_uid(pool, config.app_uid_base, config.app_uid_range, project_id)
            .await
            .map_err(|e| format!("project uid allocation failed: {e}"))?
    } else {
        None
    };
    select_side_identity(
        config.tenancy,
        project_uid,
        config.fleet_uid,
        config.fleet_gid,
    )
    .map_err(str::to_string)
}

#[async_trait::async_trait]
impl SideProvisioner for CelloSideProvisioner {
    async fn cello_version(&self) -> String {
        match crate::host::exec::run_cmd(
            &self.config.cello_bin,
            &["--version"],
            None,
            &[],
            VERSION_TIMEOUT,
        )
        .await
        {
            Ok(out) => {
                let first = out.lines().next().unwrap_or("").trim();
                if first.is_empty() {
                    "unknown".to_string()
                } else {
                    first.chars().take(128).collect()
                }
            }
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "replay cello version probe failed");
                "unknown".to_string()
            }
        }
    }

    async fn provision(
        &self,
        side: Side,
        sha: &str,
        env: &BTreeMap<String, String>,
        bucket_prefix: &str,
    ) -> Result<ProvisionedSide, RunError> {
        if !is_pinned_sha(sha) {
            return Err(RunError::BadSha {
                sha: sha.to_string(),
            });
        }
        let sha = sha.to_lowercase();
        let replay_id = parse_side_prefix(bucket_prefix, side)?;
        let prefix = format!("replays/{}/{}/", replay_id, side.as_str());
        let bucket = self.config.s3_bucket.clone();

        let store = ReplayStore::new(self.pool.clone());
        let row = store
            .get_run(&replay_id)
            .await?
            .ok_or_else(|| provision_error(None, "prepare", "replay run is unknown; refusing"))?;
        let expected = match side {
            Side::Base => &row.base_sha,
            Side::Head => &row.head_sha,
        };
        if *expected != sha {
            return Err(provision_error(
                Some(side),
                "prepare",
                "recorded revision pin moved under the claim; refusing",
            ));
        }
        let app = db::get_app(&self.pool, &row.project_id)
            .await?
            .ok_or_else(|| provision_error(None, "prepare", "replay project is gone; refusing"))?;
        // Fetch at the recorded digest: the queued bytes must still pin to
        // the enqueue-time digests before anything expensive or trusted.
        let claim_like = ReplayClaim {
            replay_id: replay_id.clone(),
            base_sha: row.base_sha.clone(),
            head_sha: row.head_sha.clone(),
            scenario_text: row.scenario_text.clone(),
            fixtures_text: row.fixtures_text.clone(),
            env_text: row.env_text.clone(),
        };
        verify_claim_pins(&store, &claim_like)
            .await
            .map_err(|reason| provision_error(Some(side), "prepare", &reason))?;

        // Cloud tenancy guarantees one uid per project for fleets AND builds:
        // resolve it before any fleet work and fail closed when absent or
        // unallocatable — never fall back to the shared fleet uid or root.
        let (side_uid, side_gid) =
            resolve_side_identity(&self.pool, &self.config, &row.project_id)
                .await
                .map_err(|reason| {
                    tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %reason, "replay side identity refused");
                    provision_error(
                        Some(side),
                        "prepare",
                        "replay project has no isolated uid; refusing to run as a shared identity",
                    )
                })?;

        // The fence probe runs before any fleet work: no primitive, no replay.
        // Only the nftables fence is installed by this provisioner (via
        // crate::replay::nft_egress); a netns receipt is never claimed as installed.
        let receipt = check_host_capability().map_err(RunError::Egress)?;
        if receipt.kind != FenceKind::Nftables {
            return Err(provision_error(
                Some(side),
                "egress-fence",
                "host nftables fence is unavailable; refusing replay side",
            ));
        }
        let fence = FenceReceipt {
            kind: receipt.kind,
            detail: format!("replay {}/{}: {}", replay_id, side.as_str(), receipt.detail),
        };

        let state_dir: PathBuf = Path::new(&self.config.work_dir)
            .join("replays")
            .join(&replay_id)
            .join(side.as_str());
        let src_dir = state_dir.join("src");
        // A previous attempt's residue must never seed this side: start clean.
        let _ = tokio::fs::remove_dir_all(&state_dir).await;
        if let Err(e) = crate::deploy::source::checkout_worktree(
            &self.pool,
            &self.config,
            &app.slug,
            &sha,
            &src_dir,
        )
        .await
        {
            tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %format!("{e:#}"), "replay checkout failed");
            let _ = tokio::fs::remove_dir_all(&state_dir).await;
            return Err(provision_error(
                Some(side),
                "checkout",
                "pinned revision checkout failed",
            ));
        }

        // One disposable D1 per side (v1 scope): several declared databases
        // refuse instead of seeding several bindings into one handle.
        let bindings =
            crate::data::tenant_d1::collect_d1_bindings(&src_dir).map_err(|e| {
                tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %format!("{e:#}"), "replay d1 bindings unreadable");
                provision_error(Some(side), "prepare", "project d1 bindings unreadable")
            })?;
        let mut databases: Vec<&str> = bindings.iter().map(|b| b.database_name.as_str()).collect();
        databases.sort();
        databases.dedup();
        if databases.len() > 1 {
            let _ = tokio::fs::remove_dir_all(&state_dir).await;
            return Err(provision_error(
                Some(side),
                "prepare",
                "project declares several d1 databases; replay v1 provisions one disposable d1 per side",
            ));
        }
        let database = databases.first().copied().unwrap_or("DB").to_string();
        let mut migrations: Vec<(String, String)> = Vec::new();
        let mut migration_bytes: usize = 0;
        for binding in &bindings {
            let dir = crate::data::tenant_d1::resolve_migrations_dir(&src_dir, binding)
                .map_err(|e| {
                    tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %format!("{e:#}"), "replay migrations dir refused");
                    provision_error(Some(side), "prepare", "project migrations dir refused")
                })?;
            let Some(dir) = dir else { continue };
            let files =
                crate::data::tenant_d1::collect_migration_files(&dir).map_err(|e| {
                    tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %format!("{e:#}"), "replay migration files refused");
                    provision_error(Some(side), "prepare", "project migration files refused")
                })?;
            for name in files {
                // Strict, capped and non-blocking: `dir` is canonicalized
                // inside the tree and `collect_migration_files` admitted
                // only regular files; the open re-checks on the descriptor
                // so a swap past the listing still cannot hang this read or
                // feed it outside bytes. The name travels to the log; bytes
                // never do.
                let bytes = match crate::deploy::tenant_read::read_tenant_bytes(
                    &dir,
                    &name,
                    MAX_MIGRATION_BYTES,
                ) {
                    Ok(bytes) => bytes,
                    // The strict read stops one byte past the cap: same
                    // refusal and teardown as the oversized read before it.
                    Err(crate::deploy::tenant_read::TenantReadError::TooLarge { .. }) => {
                        let _ = tokio::fs::remove_dir_all(&state_dir).await;
                        return Err(provision_error(
                            Some(side),
                            "prepare",
                            "project migration too large",
                        ));
                    }
                    Err(e) => {
                        tracing::warn!(replay = %replay_id, side = %side.as_str(), file = %name, error = %e, "replay migration unreadable");
                        return Err(provision_error(
                            Some(side),
                            "prepare",
                            "project migration unreadable",
                        ));
                    }
                };
                // The total still accumulates here.
                migration_bytes = migration_bytes.saturating_add(bytes.len());
                if migration_bytes > MAX_MIGRATIONS_TOTAL_BYTES {
                    let _ = tokio::fs::remove_dir_all(&state_dir).await;
                    return Err(provision_error(
                        Some(side),
                        "prepare",
                        "project migrations too large in total",
                    ));
                }
                let sql = String::from_utf8(bytes).map_err(|_| {
                    provision_error(Some(side), "prepare", "project migration is not text")
                })?;
                migrations.push((name, sql));
            }
        }

        // Ephemeral prefix-scoped bucket key for this side only. Production
        // scopes are never minted, read, or inherited here.
        let (ephemeral_key, ephemeral_access, ephemeral_secret, ephemeral_session) = match &self
            .config
            .credentials
        {
            crate::credentials::Credentials::Scoped(provider) => {
                let minted = provider.mint(&bucket, &prefix).await.map_err(|e| {
                        tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %format!("{e:#}"), "replay side key mint failed");
                        provision_error(Some(side), "prepare", "side bucket key mint failed")
                    })?;
                (
                    EphemeralKey::Scoped {
                        provider: provider.clone(),
                        handle: minted.handle.clone(),
                    },
                    minted.access_key,
                    minted.secret_key,
                    minted.session_token,
                )
            }
            crate::credentials::Credentials::Root { .. }
                if self.config.tenancy == Tenancy::Single =>
            {
                tracing::warn!(replay = %replay_id, side = %side.as_str(), "replay side runs with the runner store env (single-tenancy root install has no scoped keys)");
                (EphemeralKey::Root, String::new(), String::new(), None)
            }
            _ => {
                let _ = tokio::fs::remove_dir_all(&state_dir).await;
                return Err(provision_error(
                    Some(side),
                    "prepare",
                    "no safe bucket key for a replay side on this install; refusing",
                ));
            }
        };
        // Abort helper state from here on: remote objects/keys/children exist.
        let abort = |child: Option<tokio::process::Child>,
                     cgroup_dir: Option<PathBuf>,
                     key: Option<EphemeralKey>| {
            let this = self;
            let replay_id = replay_id.clone();
            let state_dir = state_dir.clone();
            let bucket = bucket.clone();
            let prefix = prefix.clone();
            async move {
                this.abort_partial(
                    &replay_id, side, child, &state_dir, &bucket, &prefix, key, cgroup_dir,
                )
                .await;
            }
        };

        // Stage the revision's tree into the side prefix, then serve exactly
        // that generation: the ordered-fleet seam production deploys use,
        // with no cohosted scripts and no pointer the next run could share.
        let side_bucket = format!("s3://{}/{}", bucket, prefix.trim_end_matches('/'));
        let scope_key = format!("replay:{replay_id}:{}", side.as_str());
        let cli_env: Vec<(String, String)> =
            crate::host::s3::cello_cli_env(&self.config, &scope_key)
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
        let cli_refs: Vec<(&str, &str)> = cli_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let cello = crate::data::void_cohost::CelloDeploy {
            cello_bin: &self.config.cello_bin,
            env: &cli_refs,
            bucket: &side_bucket,
            endpoint: &self.config.s3_endpoint,
            region: &self.config.aws_region,
            timeout: STAGE_TIMEOUT,
            sourcemap: None,
        };
        let staged = match crate::data::void_cohost::cello_stage(
            &cello,
            &src_dir,
            Some(&state_dir),
            None,
        )
        .await
        {
            Ok((_, staged)) => staged,
            Err(e) => {
                tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %format!("{e:#}"), "replay stage failed");
                abort(None, None, Some(ephemeral_key)).await;
                return Err(provision_error(
                    Some(side),
                    "stage",
                    "revision stage into the side namespace failed",
                ));
            }
        };
        let cello_activate = crate::data::void_cohost::CelloDeploy {
            timeout: ACTIVATE_TIMEOUT,
            ..cello
        };
        if let Err(e) = crate::data::void_cohost::cello_activate(
            &cello_activate,
            &[(staged.worker.clone(), staged.version.clone())],
            &staged.worker,
        )
        .await
        {
            tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %format!("{e:#}"), "replay activate failed");
            abort(None, None, Some(ephemeral_key)).await;
            return Err(provision_error(
                Some(side),
                "stage",
                "staged generation activate failed",
            ));
        }
        let artifact_id = format!(
            "replay:{replay_id}:{}:{}={}",
            side.as_str(),
            staged.worker,
            staged.version
        );

        // Boot the side fleet: loopback listeners only, its own state dir,
        // the platform env with the egress policy forced on in every
        // tenancy, no engine socket, and its own mandatory cgroup leaf —
        // the host nft fence is keyed by that leaf's cgroup v2 id, so no
        // leaf means no fence and no replay (in every tenancy). Tenant
        // settings ride `tenant_env` exactly like a production spawn
        // (platform wins by construction).
        let fleet_key = format!("replay-{replay_id}-{}", side.as_str());
        let (listen_port, internal_port) = allocate_loopback_ports().map_err(|e| {
            tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %e, "replay port allocation failed");
            provision_error(Some(side), "boot", "no loopback ports for the side fleet")
        })?;
        let leaf = match crate::fleet::cgroups::anchor() {
            None => {
                abort(None, None, Some(ephemeral_key)).await;
                return Err(provision_error(
                    Some(side),
                    "egress-fence",
                    "replay side needs a cgroup anchor for its egress fence; refusing unfenced run",
                ));
            }
            Some(anchor) => match crate::fleet::cgroups::ensure_fleet_cgroup(
                &anchor,
                &fleet_key,
                u64::from(self.config.fleet_memory_mb),
                &self.config.fleet_cpu_max,
                crate::fleet::cgroups::FLEET_PIDS_MAX,
            ) {
                Ok(dir) => dir,
                Err(e) => {
                    tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %format!("{e:#}"), "replay side cgroup refused");
                    abort(None, None, Some(ephemeral_key)).await;
                    return Err(provision_error(
                        Some(side),
                        "egress-fence",
                        "side fleet cgroup unavailable; refusing unfenced replay side",
                    ));
                }
            },
        };
        let cgroup_id = match crate::replay::nft_egress::cgroup_id(&leaf) {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %e, "replay side cgroup id unreadable");
                abort(None, Some(leaf), Some(ephemeral_key)).await;
                return Err(provision_error(
                    Some(side),
                    "egress-fence",
                    "side fleet cgroup id unavailable; refusing unfenced replay side",
                ));
            }
        };
        let storage = crate::host::netisolation::storage_target(&self.config.s3_endpoint).await;
        if storage.addrs.is_empty() {
            tracing::warn!(replay = %replay_id, side = %side.as_str(), endpoint = %self.config.s3_endpoint, "replay store endpoint unresolved for egress fence");
            abort(None, Some(leaf), Some(ephemeral_key)).await;
            return Err(provision_error(
                Some(side),
                "egress-fence",
                "store endpoint unresolved; refusing to install an incomplete replay egress fence",
            ));
        }
        let nameservers = crate::replay::nft_egress::system_nameservers();
        if let Err(e) = crate::replay::nft_egress::install(cgroup_id, &storage, &nameservers).await
        {
            tracing::warn!(replay = %replay_id, side = %side.as_str(), cgroup = cgroup_id, error = %e, "replay egress fence install failed");
            abort(None, Some(leaf), Some(ephemeral_key)).await;
            return Err(provision_error(
                Some(side),
                "egress-fence",
                "side egress fence could not be installed; refusing replay",
            ));
        }
        if let Err(e) = crate::replay::nft_egress::verify_side_fence(&leaf).await {
            tracing::warn!(replay = %replay_id, side = %side.as_str(), cgroup = cgroup_id, error = %e, "replay egress fence verification failed");
            abort(None, Some(leaf), Some(ephemeral_key)).await;
            return Err(provision_error(
                Some(side),
                "egress-fence",
                "side egress fence verification failed; refusing replay",
            ));
        }
        // From here on the leaf is held for teardown/abort cleanup (fence
        // removal + cgroup removal), so keep it as the original Option.
        let cgroup_dir = Some(leaf);

        let mut tenant_env: Vec<(String, String)> =
            env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        tenant_env.sort();
        let operator_token = models::new_id();
        let install_tag = crate::fleet::fleet_orphans::install_tag_for(&self.config);
        let state_dir_str = state_dir.to_string_lossy().into_owned();
        let inherited = crate::deploy::fleet_env::runner_inherited();
        let mut fleet_env =
            crate::deploy::fleet_env::tenant_fleet_env(&crate::deploy::fleet_env::TenantFleetEnv {
                cfg: &self.config,
                state_dir: &state_dir_str,
                access_key: &ephemeral_access,
                secret_key: &ephemeral_secret,
                session_token: ephemeral_session.as_deref(),
                operator_token: &operator_token,
                tenant_env: &tenant_env,
                has_cgroup_leaf: true,
                engine_socket: None,
                install_tag: &install_tag,
                inherited: &inherited,
                // Replay sides are never served on a public host: no issuer
                // origin, so the fleet falls back to its loopback issuer.
                public_origin: None,
                // ... and they never record workload identity: no explicit
                // account, so Cello hashes the side bucket (unrecorded).
                oidc_account_id: None,
            });
        // Replay sides are fenced in every tenancy: the public-egress
        // policy tenant fleets only get in multi, with the store as the one
        // exception so the node keeps reaching its bucket. (Worker fetch to
        // public hosts stays Cello-policy-limited; the host nft fence
        // installed for this side's cgroup, and verified from inside it, is
        // the hard fence.)
        upsert_env(&mut fleet_env, "CELLO_EGRESS", "public");
        if let Some(allow) = crate::deploy::fleet_env::egress_allow(&self.config.s3_endpoint) {
            upsert_env(&mut fleet_env, "CELLO_EGRESS_ALLOW", &allow);
        }
        // Single-tenancy root installs have no scoped keys: the fleet env
        // then carries the runner store env, exactly like tenant fleets
        // there do — and only there.
        if ephemeral_access.is_empty() {
            for (k, v) in crate::host::s3::aws_env(&self.config) {
                upsert_env(&mut fleet_env, k, &v);
            }
            upsert_env(&mut fleet_env, "S3_ENDPOINT", &self.config.s3_endpoint);
        }

        if let Err(e) = tokio::fs::create_dir_all(&state_dir).await {
            tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %e, "replay state dir failed");
            abort(None, cgroup_dir, Some(ephemeral_key)).await;
            return Err(provision_error(Some(side), "boot", "side state dir failed"));
        }
        // `work/replays/` and `work/replays/<id>/` are created under the
        // runner's umask 077, but the side's uid must traverse them to reach
        // its own 0700 state dir. Traversal-only 0755 on the two parents,
        // matching supervisor::spawn_fleet_inner's envs/<slug>/ handling.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let replay_id_dir = state_dir.parent().map(Path::to_path_buf);
            for dir in [
                replay_id_dir.as_deref(),
                replay_id_dir.as_deref().and_then(Path::parent),
            ]
            .into_iter()
            .flatten()
            {
                if let Err(e) =
                    tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).await
                {
                    tracing::warn!(replay = %replay_id, side = %side.as_str(), dir = %dir.display(), error = %e, "replay state parent traversal failed");
                    abort(None, cgroup_dir, Some(ephemeral_key)).await;
                    return Err(provision_error(
                        Some(side),
                        "boot",
                        "side state dir parent not traversable",
                    ));
                }
            }
        }
        #[cfg(unix)]
        if let Some(uid) = side_uid {
            if !crate::host::exec::lchown_tree(&state_dir, uid, side_gid.unwrap_or(uid)) {
                tracing::warn!(replay = %replay_id, side = %side.as_str(), uid, "could not hand replay side state dir to its uid");
                abort(None, cgroup_dir, Some(ephemeral_key)).await;
                return Err(provision_error(
                    Some(side),
                    "boot",
                    "side state dir ownership transfer failed",
                ));
            }
        }
        let mut cmd = tokio::process::Command::new(&self.config.cello_bin);
        cmd.arg0(crate::fleet::fleet_orphans::fleet_argv0(&install_tag));
        let (listen_addr, internal_addr, advertise_addr) =
            crate::fleet::supervisor::fleet_listen_addrs(
                i64::from(listen_port),
                i64::from(internal_port),
            );
        cmd.args([
            "--bucket",
            side_bucket.as_str(),
            "--endpoint",
            self.config.s3_endpoint.as_str(),
            "--region",
            self.config.aws_region.as_str(),
            "--listen",
            listen_addr.as_str(),
            "--internal-listen",
            internal_addr.as_str(),
            "--advertise",
            advertise_addr.as_str(),
        ]);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.as_std_mut().process_group(0);
            match (side_uid, side_gid) {
                (Some(uid), Some(gid)) => unsafe {
                    cmd.as_std_mut().pre_exec(move || {
                        if libc::geteuid() != 0 {
                            return Err(std::io::Error::from_raw_os_error(libc::EPERM));
                        }
                        let groups = [gid as libc::gid_t];
                        let mut ret = libc::setgroups(groups.len(), groups.as_ptr());
                        if ret == 0 {
                            ret = libc::setgid(gid as libc::gid_t);
                        }
                        if ret == 0 {
                            ret = libc::setuid(uid as libc::uid_t);
                        }
                        if ret != 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                },
                (Some(uid), None) => {
                    cmd.as_std_mut().uid(uid);
                }
                (None, Some(gid)) => {
                    cmd.as_std_mut().gid(gid);
                }
                (None, None) => {}
            }
        }
        crate::deploy::fleet_env::apply(&mut cmd, &fleet_env);
        let stderr_tail: Arc<std::sync::Mutex<VecDeque<String>>> =
            Arc::new(std::sync::Mutex::new(VecDeque::new()));
        let mut child = match cmd
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %e, "replay side fleet spawn failed");
                abort(None, cgroup_dir, Some(ephemeral_key)).await;
                return Err(provision_error(
                    Some(side),
                    "boot",
                    "side fleet spawn failed",
                ));
            }
        };
        // The fence rule is keyed by this leaf's cgroup v2 id: entering the
        // leaf is part of fencing, so failure here fails provisioning closed
        // in every tenancy (never a side outside the fenced cgroup).
        let Some(pid) = child.id() else {
            tracing::warn!(replay = %replay_id, side = %side.as_str(), "replay side exited before its cgroup move");
            abort(Some(child), cgroup_dir, Some(ephemeral_key)).await;
            return Err(provision_error(
                Some(side),
                "egress-fence",
                "side fleet exited before entering its fenced cgroup; refusing",
            ));
        };
        let dir = cgroup_dir
            .as_deref()
            .expect("replay side cgroup leaf is mandatory");
        if let Err(e) = crate::fleet::cgroups::enter_cgroup(dir, pid) {
            tracing::warn!(replay = %replay_id, side = %side.as_str(), error = %format!("{e:#}"), "replay side missed its cgroup");
            abort(Some(child), cgroup_dir, Some(ephemeral_key)).await;
            return Err(provision_error(
                Some(side),
                "egress-fence",
                "side fleet missed its fenced cgroup; refusing uncapped and unfenced",
            ));
        }
        if let Some(err) = child.stderr.take() {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncBufReadExt as _;
                let mut lines = tokio::io::BufReader::new(err).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(mut tail) = tail.lock() {
                        tail.push_back(line);
                        while tail.len() > STDERR_TAIL_LINES {
                            tail.pop_front();
                        }
                    }
                }
            });
        }
        if let Some(out) = child.stdout.take() {
            tokio::spawn(async move {
                use tokio::io::AsyncBufReadExt as _;
                let mut lines = tokio::io::BufReader::new(out).lines();
                while lines.next_line().await.ok().flatten().is_some() {}
            });
        }
        // Prove the side serves before handing it to the executor: loopback
        // TCP accept, then one HTTP reply of any status (a 500 still proves
        // the node is up; the steps judge behavior). An early exit fails
        // fast with the fleet's own last words — in the log, never the row.
        if let Err(reason) = wait_for_side(&mut child, listen_port).await {
            let tail = stderr_tail
                .lock()
                .map(|tail| tail.iter().cloned().collect::<Vec<_>>().join("\n"))
                .unwrap_or_default();
            let tail: String = tail.chars().take(2000).collect();
            tracing::warn!(replay = %replay_id, side = %side.as_str(), reason = %reason, stderr = %tail, "replay side fleet unhealthy");
            abort(Some(child), cgroup_dir, Some(ephemeral_key)).await;
            return Err(provision_error(
                Some(side),
                "boot",
                "side fleet never served its staged generation",
            ));
        }

        let cello_env: BTreeMap<String, String> = cli_env.into_iter().collect();
        let provisioned = ProvisionedSide {
            base_url: format!("http://127.0.0.1:{listen_port}"),
            fence,
            read: Arc::new(CelloD1::new(
                PathBuf::from(&self.config.cello_bin),
                database.clone(),
                side_bucket.clone(),
                cello_env.clone(),
                true,
            )),
            write: Arc::new(CelloD1::new(
                PathBuf::from(&self.config.cello_bin),
                database,
                side_bucket,
                cello_env,
                false,
            )),
            artifact_id: artifact_id.clone(),
            migrations,
        };
        if self
            .active
            .lock()
            .await
            .insert(
                artifact_id,
                SideChild {
                    child,
                    state_dir: state_dir.clone(),
                    key: Some(ephemeral_key),
                    bucket: bucket.clone(),
                    prefix: prefix.clone(),
                    cgroup_dir,
                },
            )
            .is_some()
        {
            tracing::warn!(replay = %replay_id, side = %side.as_str(), "replay side replaced a live fleet entry");
        }
        Ok(provisioned)
    }

    async fn teardown(&self, side: Side, provisioned: ProvisionedSide) {
        let handle = self.active.lock().await.remove(&provisioned.artifact_id);
        let Some(handle) = handle else {
            tracing::warn!(artifact = %provisioned.artifact_id, side = %side.as_str(), "replay side already torn down or never registered");
            return;
        };
        self.abort_partial(
            handle
                .prefix
                .strip_prefix("replays/")
                .unwrap_or(&handle.prefix),
            side,
            Some(handle.child),
            &handle.state_dir,
            &handle.bucket,
            &handle.prefix,
            handle.key,
            handle.cgroup_dir,
        )
        .await;
        tracing::info!(artifact = %provisioned.artifact_id, side = %side.as_str(), "replay side torn down");
    }
}

/// Platform wins: replace an existing entry or push a new one. The fleet env
/// builder already orders platform-after-tenant, but replay-only overrides
/// (the forced egress policy, the root-install store env) apply here so the
/// builder's tenant-shape never needs replay knowledge.
fn upsert_env(env: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some(slot) = env.iter_mut().find(|(k, _)| k == key) {
        slot.1 = value.to_string();
    } else {
        env.push((key.to_string(), value.to_string()));
    }
}

/// Two ephemeral loopback ports: bind-then-release (the fleet rebinds).
/// Loopback-only, so the race window cannot expose the side publicly.
fn allocate_loopback_ports() -> std::io::Result<(u16, u16)> {
    let first = std::net::TcpListener::bind("127.0.0.1:0")?;
    let second = std::net::TcpListener::bind("127.0.0.1:0")?;
    let a = first.local_addr()?.port();
    let b = second.local_addr()?.port();
    drop(first);
    drop(second);
    Ok((a, b))
}

/// Wait for the side fleet's loopback listener to answer HTTP: TCP accept,
/// then one `HTTP/` reply. An early exit reports `exited`, a quiet port
/// past the deadline reports `timeout`.
async fn wait_for_side(
    child: &mut tokio::process::Child,
    listen_port: u16,
) -> Result<(), &'static str> {
    let deadline = Instant::now() + FLEET_READY_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                tracing::warn!(status = ?status, "replay side fleet exited during boot");
                return Err("exited");
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(error = %e, "replay side fleet wait failed");
                return Err("wait failed");
            }
        }
        if tcp_accepts(listen_port).await && http_replies(listen_port).await {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return match child.try_wait() {
                Ok(Some(_)) => Err("exited"),
                _ => Err("timeout"),
            };
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// One loopback TCP dial with a short budget.
async fn tcp_accepts(port: u16) -> bool {
    tokio::time::timeout(
        Duration::from_millis(500),
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .ok()
    .is_some_and(|r| r.is_ok())
}

/// One minimal HTTP probe: any `HTTP/` reply proves the node serves (status
/// is the steps' business, not the boot's).
async fn http_replies(port: u16) -> bool {
    let dial = tokio::time::timeout(
        Duration::from_millis(500),
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await;
    let Ok(Ok(mut stream)) = dial else {
        return false;
    };
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    if tokio::time::timeout(
        Duration::from_secs(5),
        stream.write_all(b"GET / HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"),
    )
    .await
    .is_err()
    {
        return false;
    }
    let mut head = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut head))
        .await
        .ok()
        .is_some_and(|r| r.is_ok() && head == *b"HTTP/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_side_identity_uses_project_uid_and_never_falls_back() {
        // Cloud ignores the shared fleet identity even when it is configured.
        assert_eq!(
            select_side_identity(Tenancy::Cloud, Some(200_007), Some(10020), Some(10020)),
            Ok((Some(200_007), Some(200_007)))
        );
        assert_eq!(
            select_side_identity(Tenancy::Cloud, Some(200_007), None, None),
            Ok((Some(200_007), Some(200_007)))
        );
        // Absent, root, or unallocatable project uid refuses; never falls
        // back to the shared fleet uid or to root.
        assert!(select_side_identity(Tenancy::Cloud, None, Some(10020), Some(10020)).is_err());
        assert!(select_side_identity(Tenancy::Cloud, None, None, None).is_err());
        assert!(select_side_identity(Tenancy::Cloud, Some(0), Some(10020), Some(10020)).is_err());
    }

    #[test]
    fn non_cloud_side_identity_keeps_shared_fleet_identity() {
        assert_eq!(
            select_side_identity(Tenancy::Multi, None, Some(10020), Some(10021)),
            Ok((Some(10020), Some(10021)))
        );
        assert_eq!(
            select_side_identity(Tenancy::Single, Some(200_007), Some(10020), None),
            Ok((Some(10020), None))
        );
        assert_eq!(
            select_side_identity(Tenancy::Single, None, None, None),
            Ok((None, None))
        );
    }
}
