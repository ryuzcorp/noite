//! Concurrency claims for deploys: the app lock, per-app claims, and the heavy-build gate.

use super::*;

pub(crate) const CI_CONFIG_NAME: &str = "noite.ci.yaml";

/// The container volume a tenant's CI cache lives in. Keyed by the app id and
/// not the slug: a freed slug is re-created by another tenant, and a
/// slug-keyed volume was inherited by that new app's first build — one
/// tenant's package caches readable by another, and never removed by the
/// delete's wipe (merge-group e2e finding, 2026-11-12). The name also carries
/// this install's tag: two installs can share one container daemon, and each
/// sweep must only see (and remove) the volumes it created.
pub fn ci_cache_volume(cfg: &Config, app_id: &str) -> String {
    format!("{}{app_id}", ci_cache_volume_install_prefix(cfg))
}

/// Every CI cache volume's name starts with this; only the ones carrying this
/// install's tag belong to it.
pub fn ci_cache_volume_prefix() -> &'static str {
    "noite-ci-cache-"
}

/// The per-install volume namespace: [`ci_cache_volume_prefix`] plus the
/// install tag. The tag is stable across restarts and distinct per store
/// (endpoint, bucket, region), exactly like the credential principal tag.
pub fn ci_cache_volume_install_prefix(cfg: &Config) -> String {
    format!(
        "{}{}-",
        ci_cache_volume_prefix(),
        crate::host::credentials::install_tag(
            &cfg.s3_endpoint_as_configured,
            &cfg.s3_bucket,
            &cfg.aws_region
        )
    )
}

/// Effective budgets for one Noite CI container: its memory cap in MiB and
/// its CPU share in cores, sized from config whether or not cgroup
/// containment is active (without containment the cgroup globals stay unset,
/// so the globals-based flags would silently vanish in the lane). `0` keeps
/// the old 1024 MiB fallback, matching the container's `memory_mb`.
pub fn ci_container_budgets(build_memory_mb: u64, cores: u64) -> (u64, u64) {
    let memory_mb = if build_memory_mb == 0 {
        1024
    } else {
        build_memory_mb
    };
    (memory_mb, cores.saturating_sub(1).max(1))
}

/// Per-app exclusive lock shared by deploy and purge/delete so S3 fleets/git
/// never see overlapping writers (ghost LTX / RestoreFailed after partial wipe).
/// A plain mutex: every critical section below is brief and never held across
/// an await, so a blocking lock here always succeeds promptly (and it lets
/// the guard below release synchronously on drop).
pub type AppLock = Arc<Mutex<HashSet<String>>>;

pub type Deploying = AppLock;

pub fn new_deploying() -> Deploying {
    Arc::new(Mutex::new(HashSet::new()))
}

/// Holding the per-app build/delete/rename claim. The claim releases when
/// this drops, so a cancelled, failed or panicked task can never wedge later
/// callers behind a stale "deploy in flight" — a retried delete finishes
/// instead of 409ing forever.
pub struct AppClaim {
    app_id: String,
    deploying: Deploying,
}

impl AppClaim {
    fn take(deploying: &Deploying, app_id: &str) -> Option<Self> {
        let mut claimed = deploying
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if claimed.contains(app_id) {
            return None;
        }
        claimed.insert(app_id.to_string());
        Some(Self {
            app_id: app_id.to_string(),
            deploying: deploying.clone(),
        })
    }
}

impl Drop for AppClaim {
    fn drop(&mut self) {
        deploying_remove(&self.deploying, &self.app_id);
    }
}

fn deploying_remove(deploying: &Deploying, app_id: &str) {
    deploying
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(app_id);
}

/// Heavy-job priority (stack spec §9.2): production deploys preempt previews
/// under load, operator control outranks automation, and background work
/// yields to everything. Lower wins; FIFO within one level.
// REMAINDER (Replay): the queued worker claims `Replay` (and control flows
// claim `Control`/`Background`) once the worker spawn lands; `Production`
// and `Preview` are live via `for_target`.
#[allow(dead_code)] // Control/Replay/Background lanes land with the queued worker spawn
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HeavyPriority {
    Production = 0,
    Control = 1,
    Replay = 2,
    Preview = 3,
    Background = 4,
}

impl HeavyPriority {
    /// The deploy pipeline's lane: production serves traffic, everything
    /// else is a preview or an explicit one-off on a preview fleet. A
    /// rollback is operator authority (§3.2), not a background preview
    /// build: it claims the production lane even when it retires a
    /// preview target, so a rollback always preempts queued previews.
    pub fn for_deploy(target: &DeployTarget, trigger: DeployTrigger) -> Self {
        if trigger == DeployTrigger::Rollback {
            return Self::Production;
        }
        Self::for_target(target)
    }

    /// The deploy pipeline's lane: production serves traffic, everything
    /// else is a preview or an explicit one-off on a preview fleet.
    pub fn for_target(target: &DeployTarget) -> Self {
        match target {
            DeployTarget::Production => Self::Production,
            DeployTarget::Environment(_) => Self::Preview,
        }
    }
}

struct HeavyWaiter {
    priority: HeavyPriority,
    seq: u64,
    tx: tokio::sync::oneshot::Sender<()>,
}

struct HeavyState {
    permits: usize,
    next_seq: u64,
    queue: std::collections::VecDeque<HeavyWaiter>,
}

/// Priority semaphore for heavy jobs (stack spec §9.2): builds, CI jobs and
/// dual-fleet Replay runs share one bounded pool so they cannot stack and
/// OOM production. Unlike a plain semaphore, a queued production deploy
/// jumps ahead of queued previews: under pressure the pool drains previews
/// first and production never waits behind them. Cancellation is safe — a
/// dropped waiter is skipped when its turn comes, and its permit passes on.
pub struct HeavyGate {
    state: std::sync::Mutex<HeavyState>,
}

impl HeavyGate {
    pub fn new(permits: usize) -> Self {
        Self {
            state: std::sync::Mutex::new(HeavyState {
                permits: permits.max(1),
                next_seq: 0,
                queue: std::collections::VecDeque::new(),
            }),
        }
    }

    /// Queue depth, for tests and `/ready`: how many heavy jobs are waiting.
    // REMAINDER (Delivery): surfaced on `/ready` with the reconciler loop.
    #[cfg(test)]
    pub fn queued(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .queue
            .len()
    }

    /// Free permits right now (a hint for log lines, not a reservation).
    pub fn available(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .permits
    }
    /// Hold one permit until the guard drops. Higher priority (lower value)
    /// wins; equal priority is FIFO.
    pub async fn acquire(&self, priority: HeavyPriority) -> HeavyPermit<'_> {
        let rx = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.permits > 0 && state.queue.is_empty() {
                state.permits -= 1;
                None
            } else {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let seq = state.next_seq;
                state.next_seq += 1;
                let pos = state
                    .queue
                    .iter()
                    .position(|w| (w.priority, w.seq) > (priority, seq))
                    .unwrap_or(state.queue.len());
                state.queue.insert(pos, HeavyWaiter { priority, seq, tx });
                Some(rx)
            }
        };
        if let Some(rx) = rx {
            // The gate never closes: the sender is only dropped with the
            // gate itself, so a failure here is a bug, not a shutdown.
            let _ = rx.await;
        }
        HeavyPermit { gate: self }
    }

    fn release(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.permits += 1;
        while state.permits > 0 {
            let Some(waiter) = state.queue.pop_front() else {
                break;
            };
            // A cancelled waiter holds no permit (permits move only on a
            // delivered wake): skip it and offer the permit onward.
            if waiter.tx.send(()).is_ok() {
                state.permits -= 1;
            }
        }
    }
}

/// One held heavy-job permit; returns it on drop, including on cancel.
pub struct HeavyPermit<'a> {
    gate: &'a HeavyGate,
}

impl Drop for HeavyPermit<'_> {
    fn drop(&mut self) {
        self.gate.release();
    }
}

/// One global pool per process (`RUNNER_BUILD_CONCURRENCY`, default 1 per
/// stack spec §9.2). Sized once from the boot config; the permit covers the
/// whole deploy, so S3 upload and migrations never overlap with another
/// app's build either.
pub(crate) fn heavy_gate(cfg: &Config) -> &'static HeavyGate {
    static GATE: std::sync::OnceLock<HeavyGate> = std::sync::OnceLock::new();
    GATE.get_or_init(|| HeavyGate::new(cfg.build_concurrency.max(1) as usize))
}

/// The process's one heavy-job pool (stack spec §9.2) for non-deploy lanes:
/// standalone CI claims it at preview priority so production deploys always
/// preempt queued checks. Same static as the deploy lane — never a second
/// semaphore.
pub fn shared_heavy_gate(cfg: &Config) -> &'static HeavyGate {
    heavy_gate(cfg)
}

pub async fn claim_owned(deploying: &Deploying, app_id: &str) -> Option<AppClaim> {
    AppClaim::take(deploying, app_id)
}

/// Wait up to `timeout` to acquire the lock (delete waits out an in-flight deploy).
pub async fn claim_wait_owned(
    deploying: &Deploying,
    app_id: &str,
    timeout: Duration,
) -> Option<AppClaim> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(claim) = claim_owned(deploying, app_id).await {
            return Some(claim);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

pub async fn snapshot_claimed(deploying: &Deploying) -> HashSet<String> {
    deploying
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}
