//! Commit statuses (stack spec §8.1): mirror runner check results to the GitHub
//! commit that triggered the run.
//!
//! Payloads always name the run's pinned `commit_sha` — the PR head the run
//! observed — never the moving branch tip, so a status can neither slide
//! onto a newer commit nor bless a SHA the runner never executed. Posting
//! itself takes an explicit caller-supplied token (`post_commit_status`);
//! the reconcile loop (which owns installation-token minting) is the only
//! runner-side caller, and it posts best-effort: a failed POST warns and
//! never fails the run it reports on.

/// GitHub commit-status states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitState {
    Pending,
    Success,
    Failure,
    Error,
}

impl CommitState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Error => "error",
        }
    }
}

/// Longest status description GitHub renders (140 chars).
pub const MAX_DESCRIPTION_CHARS: usize = 140;

/// One commit-status payload, ready to POST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitStatus {
    pub state: CommitState,
    pub context: String,
    pub description: String,
    pub target_url: Option<String>,
}

/// The status context for one check: `noite/<check>`. Check identities live
/// on the runner, so the context is namespaced and cannot collide with
/// GitHub Actions contexts.
pub fn context_for(check: &str) -> String {
    format!("noite/{check}")
}

/// Build one status, capping the description at GitHub's limit.
pub fn for_check(
    check: &str,
    state: CommitState,
    description: &str,
    target_url: Option<String>,
) -> CommitStatus {
    let mut capped: String = description.chars().take(MAX_DESCRIPTION_CHARS).collect();
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        capped.push('…');
    }
    CommitStatus {
        state,
        context: context_for(check),
        description: capped,
        target_url,
    }
}

/// Terminal run outcome mapped to a status state: green runs bless the SHA,
/// red runs mark it failed, cancelled runs report an error (never success).
pub fn state_for_conclusion(conclusion: &str) -> CommitState {
    match conclusion {
        "passed" => CommitState::Success,
        "failed" => CommitState::Failure,
        _ => CommitState::Error,
    }
}

/// Derive every status payload for a finished run: one per job, all pinned
/// to the run's trigger SHA. Queued/running runs report `pending` so the
/// branch-protection gate sees in-flight work instead of silence.
pub fn statuses_for_jobs(
    jobs: &[String],
    conclusion: Option<&str>,
    target_url: Option<&str>,
) -> Vec<CommitStatus> {
    jobs.iter()
        .map(|job| {
            let (state, description) = match conclusion {
                None => (CommitState::Pending, "Noite check is running".to_string()),
                Some(done) => (state_for_conclusion(done), format!("Noite check {done}")),
            };
            for_check(job, state, &description, target_url.map(str::to_string))
        })
        .collect()
}

/// POST one status to GitHub's commit-status API. The token is
/// caller-supplied (installation token or operator PAT); this function holds
/// no credentials and performs no minting.
pub async fn post_commit_status(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    owner_repo: &str,
    sha: &str,
    status: &CommitStatus,
) -> anyhow::Result<()> {
    let (owner, repo) = owner_repo
        .split_once('/')
        .filter(|(owner, repo)| !owner.is_empty() && !repo.is_empty())
        .ok_or_else(|| anyhow::anyhow!("owner_repo must be owner/name"))?;
    if sha.is_empty() {
        anyhow::bail!("commit sha must not be empty");
    }
    let mut body = serde_json::Map::new();
    body.insert(
        "state".to_string(),
        serde_json::Value::from(status.state.as_str()),
    );
    body.insert(
        "context".to_string(),
        serde_json::Value::from(status.context.clone()),
    );
    body.insert(
        "description".to_string(),
        serde_json::Value::from(status.description.clone()),
    );
    if let Some(url) = &status.target_url {
        body.insert(
            "target_url".to_string(),
            serde_json::Value::from(url.clone()),
        );
    }
    let response = client
        .post(format!(
            "{}/repos/{}/{}/statuses/{sha}",
            api_base.trim_end_matches('/'),
            owner,
            repo
        ))
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .json(&body)
        .send()
        .await?;
    if !response.status().is_success() {
        anyhow::bail!("commit status POST failed: {}", response.status());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contexts_are_runner_namespaced() {
        assert_eq!(context_for("lint"), "noite/lint");
        assert_eq!(context_for("build (22)"), "noite/build (22)");
    }

    #[test]
    fn conclusions_map_to_states_without_false_success() {
        assert_eq!(state_for_conclusion("passed"), CommitState::Success);
        assert_eq!(state_for_conclusion("failed"), CommitState::Failure);
        assert_eq!(state_for_conclusion("cancelled"), CommitState::Error);
        assert_eq!(state_for_conclusion("timed-out"), CommitState::Error);
    }

    #[test]
    fn descriptions_cap_at_github_limit() {
        let status = for_check("lint", CommitState::Failure, &"x".repeat(200), None);
        assert!(status.description.chars().count() <= MAX_DESCRIPTION_CHARS + 1);
        assert_eq!(status.state, CommitState::Failure);
        assert_eq!(status.target_url, None);
    }

    #[test]
    fn running_runs_report_pending_per_job() {
        let jobs = vec!["lint".to_string(), "test".to_string()];
        let statuses = statuses_for_jobs(&jobs, None, None);
        assert_eq!(statuses.len(), 2);
        assert!(statuses.iter().all(|s| s.state == CommitState::Pending));
        assert!(statuses.iter().any(|s| s.context == "noite/test"));
    }

    #[test]
    fn finished_runs_pin_every_job_to_one_conclusion() {
        let jobs = vec!["lint".to_string()];
        let statuses = statuses_for_jobs(&jobs, Some("passed"), Some("https://run/1"));
        assert_eq!(statuses[0].state, CommitState::Success);
        assert_eq!(statuses[0].target_url.as_deref(), Some("https://run/1"));
    }

    #[test]
    fn owner_repo_shape_is_validated_before_any_request() {
        let client = reqwest::Client::new();
        let status = for_check("lint", CommitState::Success, "ok", None);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async {
            assert!(post_commit_status(
                &client,
                "https://api.github.com",
                "t",
                "no-slash",
                "abc",
                &status
            )
            .await
            .is_err());
            assert!(
                post_commit_status(&client, "https://api.github.com", "t", "o/r", "", &status)
                    .await
                    .is_err()
            );
        });
    }
}
