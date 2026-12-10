//! One async mutex per project for lifecycle operations that must not
//! interleave: a migration export and the fence `resume` that could release
//! its fence mid-copy. (`quiesce` does not take this lock.)
//!
//! Only the async mutex is held across I/O. The process-wide map behind it is
//! a `std::sync::Mutex` held for one lookup only, never across an await, so
//! there is no lock-order interaction with the database or the Git WAL locks.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

static LOCKS: LazyLock<Mutex<BTreeMap<String, Arc<AsyncMutex<()>>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn lock_for(app_id: &str) -> Arc<AsyncMutex<()>> {
    let mut locks = LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    locks
        .entry(app_id.to_string())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone()
}

/// Hold the project's lifecycle lock for the rest of the guard's scope.
pub(crate) async fn acquire(app_id: &str) -> OwnedMutexGuard<()> {
    lock_for(app_id).lock_owned().await
}
