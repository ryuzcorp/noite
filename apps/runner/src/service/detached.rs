//! Destructive work that must outlive its caller.
//!
//! The control plane times its runner calls out after 5 s, and an HTTP
//! handler whose client went away is dropped. A delete dropped halfway
//! leaves the row, the fleet or the scoped credentials behind, so the work
//! runs as its own task: dropping the caller only drops the waiter, and a
//! connected caller still gets the real outcome.

use std::future::Future;

use crate::api_error::ApiError;

/// Run `work` as its own task and await it. `task` names it in errors and
/// logs (`app:<id>`, `env:<id>`); tests wait on [`finished`] under the same
/// name, because a dropped caller has no other way to observe the end.
pub(crate) async fn run<T: Send + 'static>(
    task: String,
    work: impl Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    let name = task.clone();
    let handle = tokio::spawn(async move {
        #[cfg(test)]
        started(&name).notify_one();
        let out = work.await;
        tracing::debug!(task = %name, ok = out.is_ok(), "detached work finished");
        #[cfg(test)]
        finished(&name).notify_one();
        out
    });
    match handle.await {
        Ok(out) => out,
        Err(join) => Err(ApiError::internal(format!("{task} task failed: {join}"))),
    }
}

/// Start `work` as a background task and do not wait for it. Unlike [`run`],
/// the caller gets no result: this is for chores that must happen after the
/// answer (`purge:<slug>`), where the answer is already on its way. The task
/// is detached from the caller by construction, so a dropped client cancels
/// nothing; tests still observe its end through [`finished`].
pub(crate) fn spawn(task: String, work: impl Future<Output = ()> + Send + 'static) {
    let name = task.clone();
    tokio::spawn(async move {
        #[cfg(test)]
        started(&name).notify_one();
        work.await;
        tracing::debug!(task = %name, "background work finished");
        #[cfg(test)]
        finished(&name).notify_one();
    });
}

/// The one notification slot for one detached task event (start or finish).
#[cfg(test)]
fn signal(slot: &str) -> std::sync::Arc<tokio::sync::Notify> {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex};
    static SLOTS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Notify>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    SLOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(slot.to_string())
        .or_default()
        .clone()
}

/// Fired once when the detached work named `task` starts running: a test
/// that drops the caller can still know the owned work exists before it
/// aborts the caller. `notify_one` keeps a permit, so waiting after the
/// event is fine too.
#[cfg(test)]
pub(crate) fn started(task: &str) -> std::sync::Arc<tokio::sync::Notify> {
    signal(&format!("start:{task}"))
}

/// Fired once when the detached work named `task` has finished, every
/// effect included. `notify_one` keeps a permit, so a test may start
/// waiting after the work already ended.
#[cfg(test)]
pub(crate) fn finished(task: &str) -> std::sync::Arc<tokio::sync::Notify> {
    signal(&format!("done:{task}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Aborting the waiter before it spawns the owned task means no work
    /// ever exists, so `finished` never fires. On a current-thread runtime
    /// a spawned task cannot poll before the spawner awaits, so aborting
    /// with no await in between deterministically aborts before the spawn:
    /// this is the race the dropped-caller tests rendezvous out of with
    /// `started` (a blind sleep is not proof the spawn happened under load).
    #[tokio::test(flavor = "current_thread")]
    async fn abort_before_spawn_never_reports_finish() {
        let done = finished("abort-race-demo");
        let caller = tokio::spawn(async move {
            run("abort-race-demo".to_string(), async {
                Ok::<(), ApiError>(())
            })
            .await
        });
        caller.abort();
        tokio::task::yield_now().await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), done.notified())
                .await
                .is_err(),
            "nothing was ever spawned, so no finish may fire"
        );
    }

    /// The rendezvous the dropped-caller tests use: `started` fires when the
    /// owned task first polls, so waiting for it before aborting guarantees
    /// the work exists no matter how late the caller was scheduled.
    #[tokio::test(flavor = "current_thread")]
    async fn started_rendezvous_covers_a_late_caller() {
        let done = finished("late-caller-demo");
        let caller = tokio::spawn(async move {
            run("late-caller-demo".to_string(), async {
                Ok::<(), ApiError>(())
            })
            .await
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            started("late-caller-demo").notified(),
        )
        .await
        .expect("the owned task must spawn");
        caller.abort();
        tokio::time::timeout(std::time::Duration::from_secs(5), done.notified())
            .await
            .expect("the spawned work still finishes after the abort");
    }
}
