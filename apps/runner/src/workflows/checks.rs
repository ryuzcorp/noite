//! Runner-enforced required checks (stack spec §8.1): branch protection that a
//! branch cannot edit away.
//!
//! The policy lives on the runner (one row per `(project_id, check)` in
//! `workflow_required_check`); the repo YAML only *produces* check results.
//! Only the runner's recorded pass for the exact SHA under the current
//! policy satisfies [`promotion_allowed`], which the deploy pipeline calls
//! before it stages a candidate. A failed or stale-SHA check blocks
//! promotion; an empty policy allows everything (checks are opt-in).

/// Longest accepted check identity, in chars.
pub const MAX_CHECK_NAME_LEN: usize = 128;

/// Why promotion may proceed or not. [`GateVerdict::is_allowed`] is the one
/// predicate the pipeline branches on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateVerdict {
    Allowed,
    Blocked { missing: Vec<String> },
}

impl GateVerdict {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }

    pub fn missing(&self) -> &[String] {
        match self {
            Self::Allowed => &[],
            Self::Blocked { missing } => missing,
        }
    }
}

/// One check identity: non-empty, bounded, no control characters, no
/// leading/trailing whitespace. Job names arrive verbatim from YAML, so this
/// is validation, not transformation — a name that fails here fails the run
/// at queue time instead of silently never satisfying the gate.
pub fn valid_check_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_CHECK_NAME_LEN
        && !name.bytes().any(|b| b.is_ascii_control())
        && name == name.trim()
}

/// Pure gate: the policy is satisfied only when every required check has a
/// recorded pass for this exact SHA. Passes for other SHAs (stale results),
/// unknown check names, and duplicate rows change nothing.
pub fn evaluate(policy: &[String], passes_for_sha: &[String]) -> GateVerdict {
    let mut missing = Vec::new();
    for required in policy {
        if !passes_for_sha.iter().any(|pass| pass == required) {
            missing.push(required.clone());
        }
    }
    missing.sort();
    missing.dedup();
    if missing.is_empty() {
        GateVerdict::Allowed
    } else {
        GateVerdict::Blocked { missing }
    }
}

/// Replace a project's required-check policy. Returns the normalized policy
/// in sorted order. An empty list clears the gate (checks are opt-in).
pub async fn set_required_checks(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    checks: &[String],
) -> Result<Vec<String>, String> {
    let mut normalized: Vec<String> = checks.to_vec();
    normalized.sort();
    normalized.dedup();
    for name in &normalized {
        if !valid_check_name(name) {
            return Err(format!("invalid required check name {name:?}"));
        }
    }
    let now = crate::models::now_iso();
    let mut tx = pool.begin().await.map_err(|e| format!("db: {e}"))?;
    sqlx::query("DELETE FROM workflow_required_check WHERE project_id = ?")
        .bind(project_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("db: {e}"))?;
    for name in &normalized {
        sqlx::query(
            "INSERT INTO workflow_required_check (project_id, name, created_at) VALUES (?, ?, ?)",
        )
        .bind(project_id)
        .bind(name)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("db: {e}"))?;
    }
    tx.commit().await.map_err(|e| format!("db: {e}"))?;
    Ok(normalized)
}

/// Read a project's required-check policy in sorted order.
pub async fn required_checks(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> Result<Vec<String>, String> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT name FROM workflow_required_check WHERE project_id = ? ORDER BY name",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(rows.into_iter().map(|(name,)| name).collect())
}

/// Record that one check passed for one exact SHA (idempotent per
/// `(project_id, sha, check)`; a rerun refreshes the run link, never
/// duplicates the pass).
pub async fn record_pass(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    sha: &str,
    check: &str,
    run_id: &str,
) -> Result<(), String> {
    if !valid_check_name(check) {
        return Err(format!("invalid check name {check:?}"));
    }
    let now = crate::models::now_iso();
    sqlx::query(
        "INSERT INTO workflow_check_pass (project_id, sha, check_name, run_id, recorded_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT (project_id, sha, check_name) DO UPDATE SET run_id = excluded.run_id, recorded_at = excluded.recorded_at",
    )
    .bind(project_id)
    .bind(sha)
    .bind(check)
    .bind(run_id)
    .bind(&now)
    .execute(pool)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(())
}

/// The promotion gate: `Allowed` only when the current policy is empty or
/// every required check has a recorded pass for this exact SHA.
pub async fn promotion_allowed(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    sha: &str,
) -> Result<GateVerdict, String> {
    let policy = required_checks(pool, project_id).await?;
    if policy.is_empty() {
        return Ok(GateVerdict::Allowed);
    }
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT check_name FROM workflow_check_pass WHERE project_id = ? AND sha = ?",
    )
    .bind(project_id)
    .bind(sha)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(evaluate(
        &policy,
        &rows.into_iter().map(|(name,)| name).collect::<Vec<_>>(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil;

    #[test]
    fn empty_policy_allows_everything() {
        assert!(evaluate(&[], &[]).is_allowed());
        assert!(evaluate(&[], &["lint".to_string()]).is_allowed());
    }

    #[test]
    fn every_required_check_needs_an_exact_sha_pass() {
        let policy = vec!["lint".to_string(), "test".to_string()];
        assert!(!evaluate(&policy, &[]).is_allowed());
        assert!(!evaluate(&policy, &["lint".to_string()]).is_allowed());
        assert!(evaluate(&policy, &["lint".to_string(), "test".to_string()]).is_allowed());
    }

    #[test]
    fn stale_sha_passes_and_unknown_checks_do_not_satisfy() {
        // Passes are pre-filtered by SHA in SQL; the pure gate ignores
        // anything outside the policy.
        let policy = vec!["test".to_string()];
        assert!(!evaluate(&policy, &["lint".to_string(), "other".to_string()]).is_allowed());
        assert_eq!(
            evaluate(&policy, &["lint".to_string()]),
            GateVerdict::Blocked {
                missing: vec!["test".to_string()],
            }
        );
    }

    async fn pool() -> (sqlx::SqlitePool, testutil::TempDir) {
        let dir = testutil::TempDir::new("workflow-checks");
        let pool = sqlx::SqlitePool::connect(&format!(
            "sqlite:{}?mode=rwc",
            dir.path().join("t.db").display()
        ))
        .await
        .expect("pool");
        crate::workflows::apply_schema(&pool)
            .await
            .expect("workflow schema");
        (pool, dir)
    }

    #[test]
    fn check_names_reject_control_chars_and_padding() {
        assert!(valid_check_name("lint"));
        assert!(valid_check_name("build (22)"));
        assert!(!valid_check_name(""));
        assert!(!valid_check_name(" padded "));
        assert!(!valid_check_name("bad\nname"));
        assert!(!valid_check_name(&"x".repeat(MAX_CHECK_NAME_LEN + 1)));
    }

    #[tokio::test]
    async fn a_failed_or_stale_check_blocks_promotion() {
        let (pool, _dir) = pool().await;
        let project = "proj-gate";
        set_required_checks(&pool, project, &["lint".to_string(), "test".to_string()])
            .await
            .expect("set policy");
        let sha = "a".repeat(40);
        // One pass recorded: still blocked on the other.
        record_pass(&pool, project, &sha, "lint", "run-1")
            .await
            .expect("record");
        assert_eq!(
            promotion_allowed(&pool, project, &sha).await.expect("gate"),
            GateVerdict::Blocked {
                missing: vec!["test".to_string()],
            }
        );
        // A pass at a *different* SHA does not unblock this one.
        record_pass(&pool, project, &"b".repeat(40), "test", "run-2")
            .await
            .expect("record stale");
        assert!(!promotion_allowed(&pool, project, &sha)
            .await
            .expect("gate")
            .is_allowed());
        // The exact-SHA pass opens the gate.
        record_pass(&pool, project, &sha, "test", "run-3")
            .await
            .expect("record");
        assert!(promotion_allowed(&pool, project, &sha)
            .await
            .expect("gate")
            .is_allowed());
    }

    #[tokio::test]
    async fn clearing_the_policy_reopens_the_gate() {
        let (pool, _dir) = pool().await;
        let project = "proj-clear";
        set_required_checks(&pool, project, &["lint".to_string()])
            .await
            .expect("set");
        set_required_checks(&pool, project, &[])
            .await
            .expect("clear");
        assert!(promotion_allowed(&pool, project, &"a".repeat(40))
            .await
            .expect("gate")
            .is_allowed());
    }

    #[tokio::test]
    async fn invalid_check_names_are_refused() {
        let (pool, _dir) = pool().await;
        assert!(set_required_checks(&pool, "p", &[" bad".to_string()])
            .await
            .is_err());
        assert!(record_pass(&pool, "p", &"a".repeat(40), "", "r")
            .await
            .is_err());
    }
}
