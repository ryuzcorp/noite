//! In-memory per-project barrier between remote storage mutations and the
//! migration fence's certification (stack spec §7 phase 4).
//!
//! [`crate::service::fence::require_writable`] at request admission is not a
//! barrier: a request the fence admitted can spool a body for its own client
//! budget and only reach the R2 backend after quiesce certified. Every remote
//! storage mutation therefore re-enters here at the backend boundary: it takes
//! this project's shared guard, reads the durable fence row under it, and only
//! then calls the backend. A request that crossed the fence while spooling is
//! refused with the typed `409 project_quiesced` without touching the store.
//!
//! Quiesce publishes the durable row and the hold first (new admission is
//! refused from that commit), then takes the exclusive side of the same gate
//! **before it takes the deploy claim and stops the fleet**, and holds it
//! through the certification transition. If an admitted mutation still holds
//! the shared side, quiesce answers `202 fence_pending` before it stops
//! anything and a retry certifies after the mutation drains — the same
//! nonblocking shape as an in-flight deploy.
//!
//! ## Ordering and lifetime
//!
//! A mutation takes the gate before the preview environment lock and before
//! any backend call, and never holds it across a spool or a database write
//! transaction. Quiesce holds the exclusive side across the deploy claim, the
//! fleet stop and the fence row's transition; only the backend call holds the
//! shared side. Nothing else acquires the gate while holding the slug lock,
//! the lifecycle mutex or the environment lock, so there is no inversion. The
//! guard belongs to the spawned mutation task, not to the HTTP future: a
//! dropped caller still finishes the backend call under the guard instead of
//! releasing certification early.
//!
//! ## What it does not prove
//!
//! The guard proves the runner was inside, and finished, its own local backend
//! call before certification. It cannot prove what a store already did with a
//! request whose response was lost (a `cello r2` timeout or a runner crash mid
//! call): the process is the only holder of the in-memory guard, so a write
//! issued before a restart may settle remotely after it. A lost
//! acknowledgement, timeout or restart is a **hard cutover block** until the
//! remote outcome is conclusively resolved against the certified snapshot.
//! Re-reading the source once after certification does not settle that
//! ambiguity, and this barrier never turns it into a quiescence receipt.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

use crate::api_error::ApiError;

type Gate = Arc<RwLock<()>>;

static GATES: LazyLock<Mutex<BTreeMap<String, Weak<RwLock<()>>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn gate_for(app_id: &str) -> Gate {
    let mut gates = GATES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(gate) = gates.get(app_id).and_then(Weak::upgrade) {
        return gate;
    }
    // Drop entries whose last mutation finished, so a project id is not kept
    // in the map forever. The gate itself lives only as long as a waiter or
    // guard holds the strong reference.
    gates.retain(|_, gate| gate.strong_count() > 0);
    let gate = Arc::new(RwLock::new(()));
    gates.insert(app_id.to_string(), Arc::downgrade(&gate));
    gate
}

/// One remote storage mutation's shared guard, owned by the task that
/// completes the backend call.
pub(crate) struct ProjectMutation {
    _guard: OwnedRwLockReadGuard<()>,
    #[cfg(test)]
    app_id: String,
}

impl Drop for ProjectMutation {
    fn drop(&mut self) {
        #[cfg(test)]
        test_gate::finished(&self.app_id);
    }
}

/// The exclusive side quiesce holds across the certification transition.
pub(crate) struct Certification {
    _guard: OwnedRwLockWriteGuard<()>,
}

/// Admit one remote storage mutation at its backend boundary.
///
/// Takes the project's shared guard, then re-reads the durable fence row. A
/// live fence (including one published after the request passed its admission
/// check) refuses with the typed `409 project_quiesced`; a resumed row admits.
pub(crate) async fn acquire(
    pool: &sqlx::SqlitePool,
    app_id: &str,
) -> Result<ProjectMutation, ApiError> {
    #[cfg(test)]
    test_gate::pause(app_id, test_gate::Stage::BeforeRead).await;
    let guard = gate_for(app_id).read_owned().await;
    // The decisive check: the row may have been published while this request
    // spooled, so admission alone is not enough. Read it under the guard so a
    // certification that already took the write side cannot slip behind us.
    crate::service::fence::require_writable(pool, app_id).await?;
    Ok(ProjectMutation {
        _guard: guard,
        #[cfg(test)]
        app_id: app_id.to_string(),
    })
}

/// Try to take the exclusive side for a certification transition.
///
/// Never waits: a backend call can outlast the control-plane budget, so the
/// caller answers its nonblocking pending receipt and a retry reconciles. The
/// returned guard is held until the fence row is certified.
pub(crate) fn try_certify(app_id: &str) -> Option<Certification> {
    gate_for(app_id)
        .try_write_owned()
        .ok()
        .map(|guard| Certification { _guard: guard })
}

#[cfg(test)]
pub(crate) mod test_gate {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex, PoisonError};
    use tokio::sync::Notify;

    /// Where the test observes a mutation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Stage {
        /// Pause before the shared guard: the request is admitted but has not
        /// reached the post-fence boundary yet.
        BeforeRead,
        /// Never pause; only fire `finished` when the guard drops. The fake
        /// backend owns the in-call barrier for these tests.
        Watch,
    }

    pub(crate) struct Gate {
        pub(crate) entered: Notify,
        pub(crate) release: Notify,
        pub(crate) finished: Notify,
    }

    struct Armed {
        stage: Stage,
        gate: Arc<Gate>,
    }

    static GATES: LazyLock<Mutex<HashMap<String, Armed>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    fn map() -> std::sync::MutexGuard<'static, HashMap<String, Armed>> {
        GATES.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Arm one app's gate; other tests and projects are untouched.
    pub(crate) async fn arm(app_id: &str, stage: Stage) -> Arc<Gate> {
        let gate = Arc::new(Gate {
            entered: Notify::new(),
            release: Notify::new(),
            finished: Notify::new(),
        });
        map().insert(
            app_id.to_string(),
            Armed {
                stage,
                gate: gate.clone(),
            },
        );
        gate
    }

    pub(crate) async fn clear(app_id: &str) {
        map().remove(app_id);
    }

    pub(crate) async fn pause(app_id: &str, stage: Stage) {
        let gate = {
            let gates = map();
            match gates.get(app_id) {
                Some(armed) if armed.stage == stage => Some(armed.gate.clone()),
                _ => None,
            }
        };
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    pub(crate) fn finished(app_id: &str) {
        if let Some(armed) = map().get(app_id) {
            armed.gate.finished.notify_one();
        }
    }
}
