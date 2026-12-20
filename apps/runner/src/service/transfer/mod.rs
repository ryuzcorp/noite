//! Project transfer: the copy-a-project service plane (stack spec §7).
//!
//! One module per phase: [`export`] copies a certified project to an
//! operator destination, [`artifact`] verifies a stored artifact,
//! [`import`] installs a verified artifact into a held, empty destination
//! (parse/plan in [`import_plan`], the install in [`import_apply`], abort
//! and resumability in [`import_resume`]), and [`verification`] projects
//! the read-only transfer state. This root holds the vocabulary every
//! phase shares: the operation-key rules, the destination-key rules, the
//! manifest/project formats, and the test gates.

pub mod artifact;
pub mod export;
pub mod import;
pub mod import_apply;
pub mod import_plan;
pub mod import_resume;
pub mod verification;

use crate::api_error::ApiError;

pub(crate) const MAX_FENCE_ID_BYTES: usize = 64;
/// S3 caps one object key at 1024 UTF-8 bytes (not characters).
pub(crate) const MAX_OBJECT_KEY_BYTES: usize = 1024;

pub(crate) const MAX_OPERATION_KEY_BYTES: usize = 128;

pub(crate) const MANIFEST_FORMAT: &str = "noite-transfer-manifest-v1";
pub(crate) const PROJECT_FORMAT: &str = "noite-transfer-project-v1";

pub(crate) fn idem_key(raw: &str) -> Result<String, ApiError> {
    let key = raw.trim();
    if key.is_empty() {
        return Err(ApiError::bad("operationKey is required"));
    }
    if key.len() > MAX_OPERATION_KEY_BYTES {
        return Err(ApiError::bad(format!(
            "operationKey is at most {MAX_OPERATION_KEY_BYTES} bytes"
        )));
    }
    Ok(key.to_string())
}

pub(crate) fn normalize_prefix(raw: Option<&str>) -> Result<String, ApiError> {
    let raw = raw.unwrap_or("").trim();
    if raw.is_empty() {
        return Ok(String::new());
    }
    if raw.chars().any(|c| c.is_control() || c == '\\') {
        return Err(ApiError::bad(
            "destination prefix contains a control character",
        ));
    }
    let parts: Vec<&str> = raw
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if parts
        .iter()
        .any(|segment| *segment == "." || *segment == "..")
    {
        return Err(ApiError::bad(
            "destination prefix must not contain `.` or `..` segments",
        ));
    }
    Ok(parts.join("/"))
}

pub(crate) fn destination_key(prefix: &str, relative: &str) -> String {
    if prefix.is_empty() {
        relative.to_string()
    } else {
        format!("{prefix}/{relative}")
    }
}

/// Test-only pause between fence validation and the first copy, so a router
/// test can hold an export open and prove a competing resume waits for it.
#[cfg(test)]
pub(crate) mod test_gate {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock};

    use tokio::sync::{Mutex, Notify};

    pub(crate) struct Gate {
        pub(crate) entered: Notify,
        pub(crate) release: Notify,
        /// Fired after the completed receipt is stored, so a test that
        /// dropped the caller can observe the detached task finishing
        /// without a wall-clock poll.
        pub(crate) completed: Notify,
    }

    static GATES: LazyLock<Mutex<HashMap<String, Arc<Gate>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub(crate) async fn arm(app_id: &str) -> Arc<Gate> {
        let gate = Arc::new(Gate {
            entered: Notify::new(),
            release: Notify::new(),
            completed: Notify::new(),
        });
        GATES.lock().await.insert(app_id.to_string(), gate.clone());
        gate
    }

    pub(crate) async fn clear(app_id: &str) {
        GATES.lock().await.remove(app_id);
    }

    pub(crate) async fn fire(app_id: &str) -> Option<Arc<Gate>> {
        GATES.lock().await.get(app_id).cloned()
    }

    /// Signal a stored completed receipt to the armed gate, if any.
    pub(crate) async fn finished(app_id: &str) {
        if let Some(gate) = fire(app_id).await {
            gate.completed.notify_one();
        }
    }
}
