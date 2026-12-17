//! GitHub check runs for builds of GitHub-linked projects (port of Void's
//! `platform/packages/api/src/github/check-run.ts`, design doc 0075).
//!
//! A build started for a project bound to a GitHub repository through the
//! App reports one `Noite build` check run on the head SHA it built:
//! `in_progress` when the run starts, `completed` with `success`/`failure`
//! (or `cancelled` for an operator stop and `neutral` when a newer generation
//! superseded the run) and a summary plus a link to the deployment attempt.
//!
//! Everything is best effort: the GitHub calls run on a detached task, carry
//! their own request timeout, and only ever log a warning. A GitHub 5xx,
//! timeout or missing credential never fails or delays the build.
//!
//! ```mermaid
//! stateDiagram-v2
//!   [*] --> Disabled: source is not GitHub / no App credentials
//!   [*] --> Creating: build starts (in_progress POST)
//!   Creating --> Completed: build ends (completed PATCH)
//!   Creating --> [*]: create failed (logged, no completion call)
//! ```
//!
//! Only a project with a `github_project_binding` (the GitHub sync source)
//! has a check run: an unbound app makes no GitHub API call at all.

use std::time::Duration;

use serde_json::json;
use sqlx::SqlitePool;
use tokio::sync::oneshot;

use crate::config::Config;
use crate::host::reconcile::{self, GithubApi};

/// Name of the check run both create and complete publish under.
pub const CHECK_RUN_NAME: &str = "Noite build";

/// How long one create or complete GitHub request may take. The build never
/// waits for it; this bounds a stuck background task.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest failure detail embedded in a check summary.
const MAX_DETAIL_CHARS: usize = 500;

/// Terminal conclusion of a build's check run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckConclusion {
    Success,
    Failure,
    Cancelled,
    Neutral,
}

impl CheckConclusion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Cancelled => "cancelled",
            Self::Neutral => "neutral",
        }
    }
}

/// What the build's finish signals to the background reporter.
struct Outcome {
    conclusion: CheckConclusion,
    detail: Option<String>,
}

/// One build's check-run reporter. `finish` only hands the outcome to the
/// detached task; dropping the reporter without finishing lets the task
/// complete the run as `neutral` instead of leaving it `in_progress`.
pub struct BuildCheck {
    tx: Option<oneshot::Sender<Outcome>>,
    #[cfg(test)]
    task: Option<tokio::task::JoinHandle<()>>,
}

impl BuildCheck {
    fn disabled() -> Self {
        Self {
            tx: None,
            #[cfg(test)]
            task: None,
        }
    }

    /// Hand the build's outcome to the background task. Non-blocking: the
    /// GitHub PATCH happens off the build path and its failure is only
    /// logged.
    pub fn finish(&mut self, conclusion: CheckConclusion, detail: Option<&str>) {
        let Some(tx) = self.tx.take() else {
            return;
        };
        let detail = detail.map(|d| truncate_chars(d, MAX_DETAIL_CHARS));
        let _ = tx.send(Outcome { conclusion, detail });
    }

    /// Wait for the detached task to finish its GitHub calls. Tests use it
    /// to observe the final request; production drops the handle (which
    /// detaches the task instead of aborting it).
    #[cfg(test)]
    pub async fn wait(&mut self) {
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

/// Map a deploy pipeline result onto the check-run conclusion: a clean run
/// succeeded, an operator stop is `cancelled`, a newer generation winning the
/// target is `neutral` (not a build failure), everything else failed.
pub fn conclusion_for_result(result: &anyhow::Result<()>) -> CheckConclusion {
    match result {
        Ok(()) => CheckConclusion::Success,
        Err(e) => {
            let message = format!("{e:#}");
            if message.contains(crate::host::cancel::CANCELLED) {
                CheckConclusion::Cancelled
            } else if message.contains("deploy superseded") {
                CheckConclusion::Neutral
            } else {
                CheckConclusion::Failure
            }
        }
    }
}

/// The one-line failure detail for a failed build, if any.
pub fn detail_for_result(result: &anyhow::Result<()>) -> Option<String> {
    match result {
        Ok(()) => None,
        Err(e) => Some(truncate_chars(&format!("{e:#}"), MAX_DETAIL_CHARS)),
    }
}

/// Start reporting one build: checks whether the project's source is GitHub
/// and the App credentials are available locally, then spawns the detached
/// create/wait/complete task. Never fails and never performs a GitHub call on
/// the caller's path.
pub async fn start(
    pool: &SqlitePool,
    cfg: &Config,
    app_id: &str,
    sha: &str,
    deployment_id: &str,
    details_url: &str,
) -> BuildCheck {
    start_with_timeout(
        pool,
        cfg,
        app_id,
        sha,
        deployment_id,
        details_url,
        REQUEST_TIMEOUT,
    )
    .await
}

/// [`start`] with an explicit request timeout (tests use a short bound).
pub(crate) async fn start_with_timeout(
    pool: &SqlitePool,
    cfg: &Config,
    app_id: &str,
    sha: &str,
    deployment_id: &str,
    details_url: &str,
    timeout: Duration,
) -> BuildCheck {
    if !valid_sha(sha) || deployment_id.is_empty() {
        return BuildCheck::disabled();
    }
    // The source gate: only a project bound to a GitHub repository (the
    // GitHub sync binding) has a repository to report a check run on. An app
    // with no binding never makes a GitHub API call.
    let binding = match reconcile::binding_for_app(pool, app_id).await {
        Ok(Some(binding)) => binding,
        Ok(None) => return BuildCheck::disabled(),
        Err(e) => {
            tracing::warn!(
                app_id = %app_id,
                error = %format!("{e:#}"),
                "github check-run binding read failed; skipping"
            );
            return BuildCheck::disabled();
        }
    };
    let Some(master) = cfg.master_key.as_ref() else {
        tracing::warn!(
            app_id = %app_id,
            "no master key loaded; skipping github check run"
        );
        return BuildCheck::disabled();
    };
    let app = match reconcile::load_app(pool, master).await {
        Ok(Some(app)) => app,
        Ok(None) => {
            tracing::warn!(
                app_id = %app_id,
                "github app credentials are not configured; skipping check run"
            );
            return BuildCheck::disabled();
        }
        Err(e) => {
            tracing::warn!(
                app_id = %app_id,
                error = %format!("{e:#}"),
                "github app credentials do not open; skipping check run"
            );
            return BuildCheck::disabled();
        }
    };
    let api = match GithubApi::with_timeout(&cfg.github_api_base, app.app_id, app.pem, timeout) {
        Ok(api) => api,
        Err(e) => {
            tracing::warn!(
                app_id = %app_id,
                error = %format!("{e:#}"),
                "github check-run client failed; skipping"
            );
            return BuildCheck::disabled();
        }
    };
    let (installation_id, repository_id) = binding;
    let app_id = app_id.to_string();
    let short = short_sha(sha);
    let create_body = json!({
        "name": CHECK_RUN_NAME,
        "head_sha": sha,
        "status": "in_progress",
        "external_id": deployment_id,
        "details_url": details_url,
        "output": {
            "title": "Noite build in progress",
            "summary": format!("Building `{short}`."),
        },
    });
    let complete_url = details_url.to_string();
    let complete_sha = sha.to_string();
    let (tx, rx) = oneshot::channel::<Outcome>();
    let task = tokio::spawn(async move {
        let check_run_id = match api
            .create_check_run(installation_id, repository_id, &create_body)
            .await
        {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!(
                    app_id = %app_id,
                    error = %format!("{e:#}"),
                    "github check-run create failed (best effort)"
                );
                return;
            }
        };
        // The build may have finished while the create was in flight; the
        // buffered outcome is read immediately. A dropped sender without a
        // conclusion closes the run neutral rather than leaving it in flight.
        let outcome = rx.await.unwrap_or(Outcome {
            conclusion: CheckConclusion::Neutral,
            detail: None,
        });
        let (title, summary) =
            completion_output(outcome.conclusion, outcome.detail.as_deref(), &complete_sha);
        let body = json!({
            "status": "completed",
            "conclusion": outcome.conclusion.as_str(),
            "details_url": complete_url,
            "output": { "title": title, "summary": summary },
        });
        if let Err(e) = api
            .complete_check_run(installation_id, repository_id, &check_run_id, &body)
            .await
        {
            tracing::warn!(
                app_id = %app_id,
                check_run_id = %check_run_id,
                error = %format!("{e:#}"),
                "github check-run complete failed (best effort)"
            );
        }
    });
    #[cfg(not(test))]
    drop(task);
    BuildCheck {
        tx: Some(tx),
        #[cfg(test)]
        task: Some(task),
    }
}

fn completion_output(
    conclusion: CheckConclusion,
    detail: Option<&str>,
    sha: &str,
) -> (&'static str, String) {
    let short = short_sha(sha);
    match conclusion {
        CheckConclusion::Success => (
            "Noite build succeeded",
            format!("Build succeeded for `{short}`."),
        ),
        CheckConclusion::Failure => {
            let summary = match detail {
                Some(detail) if !detail.is_empty() => {
                    format!("Build failed for `{short}`: {detail}")
                }
                _ => format!("Build failed for `{short}`."),
            };
            ("Noite build failed", summary)
        }
        CheckConclusion::Cancelled => (
            "Noite build cancelled",
            format!("Build cancelled for `{short}`."),
        ),
        CheckConclusion::Neutral => (
            "Noite build superseded",
            format!("Build for `{short}` was superseded by a newer deploy."),
        ),
    }
}

fn valid_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, patch, post};
    use axum::{Json, Router};

    const INST: i64 = 10;
    const REPO: i64 = 20;
    const APP_ID: &str = "app-1";
    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const DEP_ID: &str = "dep-1";
    const DETAILS_URL: &str = "https://api.example/api/v1/projects/app-1/deployments/dep-1";

    #[derive(Clone, Debug, PartialEq)]
    struct Recorded {
        method: &'static str,
        path: String,
        body: serde_json::Value,
    }

    #[derive(Default)]
    struct MockState {
        requests: Mutex<Vec<Recorded>>,
        create_status: Mutex<u16>,
        patch_status: Mutex<u16>,
        hang_create: AtomicBool,
        gate: tokio::sync::Notify,
    }

    impl MockState {
        fn record(&self, method: &'static str, path: String, body: serde_json::Value) {
            self.requests
                .lock()
                .unwrap()
                .push(Recorded { method, path, body });
        }

        fn requests(&self) -> Vec<Recorded> {
            self.requests.lock().unwrap().clone()
        }

        fn creates(&self) -> Vec<Recorded> {
            self.requests()
                .into_iter()
                .filter(|r| r.method == "POST" && r.path.ends_with("/check-runs"))
                .collect()
        }

        fn patches(&self) -> Vec<Recorded> {
            self.requests()
                .into_iter()
                .filter(|r| r.method == "PATCH")
                .collect()
        }
    }

    async fn mint(State(mock): State<Arc<MockState>>, Path(id): Path<i64>) -> impl IntoResponse {
        mock.record(
            "POST",
            format!("/app/installations/{id}/access_tokens"),
            serde_json::Value::Null,
        );
        Json(json!({ "token": "test-token" }))
    }

    async fn repo_lookup(
        State(mock): State<Arc<MockState>>,
        Path(id): Path<i64>,
    ) -> impl IntoResponse {
        mock.record(
            "GET",
            format!("/repositories/{id}"),
            serde_json::Value::Null,
        );
        Json(json!({ "default_branch": "main", "full_name": "octo/repo" }))
    }

    async fn create_handler(
        State(mock): State<Arc<MockState>>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        mock.record("POST", "/repos/octo/repo/check-runs".to_string(), body);
        if mock.hang_create.load(Ordering::SeqCst) {
            mock.gate.notified().await;
        }
        let status = *mock.create_status.lock().unwrap();
        if status >= 400 {
            return (
                StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                Json(json!({ "message": "boom" })),
            )
                .into_response();
        }
        (StatusCode::CREATED, Json(json!({ "id": 4242 }))).into_response()
    }

    async fn patch_handler(
        State(mock): State<Arc<MockState>>,
        Path((owner, repo, id)): Path<(String, String, String)>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        mock.record(
            "PATCH",
            format!("/repos/{owner}/{repo}/check-runs/{id}"),
            body,
        );
        let status = *mock.patch_status.lock().unwrap();
        if status >= 400 {
            return (
                StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                Json(json!({ "message": "boom" })),
            )
                .into_response();
        }
        Json(json!({ "id": 4242 })).into_response()
    }

    async fn spawn_mock(mock: Arc<MockState>) -> String {
        let router = Router::new()
            .route("/app/installations/{id}/access_tokens", post(mint))
            .route("/repositories/{id}", get(repo_lookup))
            .route("/repos/{owner}/{repo}/check-runs", post(create_handler))
            .route(
                "/repos/{owner}/{repo}/check-runs/{id}",
                patch(patch_handler),
            )
            .with_state(mock);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock github");
        let addr = listener.local_addr().expect("mock addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{addr}")
    }

    struct Harness {
        pool: SqlitePool,
        cfg: Config,
        mock: Arc<MockState>,
    }

    async fn harness(github_source: bool) -> Harness {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        for schema in [
            include_str!("../../schema.sql"),
            reconcile::SCHEMA_RECONCILE,
        ] {
            sqlx::raw_sql(schema)
                .execute(&pool)
                .await
                .expect("test schema");
        }
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES (?, 'shop', 'seed', 'shop.localhost', 'git/shop/', 's3://noite/fleets/shop', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(APP_ID)
        .execute(&pool)
        .await
        .expect("seed app");
        reconcile::save_app(
            &pool,
            &crate::host::master_key::test_key(),
            42,
            &reconcile::test_app_pem(),
            b"secret",
        )
        .await
        .expect("app credentials");
        if github_source {
            reconcile::bind_project(&pool, APP_ID, INST, REPO)
                .await
                .expect("binding");
        }
        let mock = Arc::new(MockState::default());
        let base = spawn_mock(mock.clone()).await;
        let mut cfg = crate::config::config_for_tests();
        cfg.github_api_base = base;
        Harness { pool, cfg, mock }
    }

    /// A created check run carries the in-progress body on the build's head
    /// SHA, then completes success with the summary and build link.
    #[tokio::test]
    async fn creates_in_progress_then_completes_success() {
        let h = harness(true).await;
        let mut check = start_with_timeout(
            &h.pool,
            &h.cfg,
            APP_ID,
            SHA,
            DEP_ID,
            DETAILS_URL,
            Duration::from_secs(5),
        )
        .await;
        check.finish(CheckConclusion::Success, None);
        check.wait().await;

        let creates = h.mock.creates();
        assert_eq!(creates.len(), 1, "one create POST");
        let create = &creates[0].body;
        assert_eq!(create["name"], "Noite build");
        assert_eq!(create["head_sha"], SHA);
        assert_eq!(create["status"], "in_progress");
        assert_eq!(create["external_id"], DEP_ID);
        assert_eq!(create["details_url"], DETAILS_URL);
        assert!(create["output"]["summary"]
            .as_str()
            .expect("summary")
            .contains(&SHA[..7]));

        let patches = h.mock.patches();
        assert_eq!(patches.len(), 1, "one complete PATCH");
        assert_eq!(patches[0].path, "/repos/octo/repo/check-runs/4242");
        let complete = &patches[0].body;
        assert_eq!(complete["status"], "completed");
        assert_eq!(complete["conclusion"], "success");
        assert_eq!(complete["details_url"], DETAILS_URL);
        assert!(complete["output"]["summary"]
            .as_str()
            .expect("summary")
            .contains("succeeded"));
        h.pool.close().await;
    }

    /// A failed build completes the same check run with `failure` and the
    /// failure detail in the summary.
    #[tokio::test]
    async fn completes_failure_with_detail() {
        let h = harness(true).await;
        let mut check = start_with_timeout(
            &h.pool,
            &h.cfg,
            APP_ID,
            SHA,
            DEP_ID,
            DETAILS_URL,
            Duration::from_secs(5),
        )
        .await;
        check.finish(CheckConclusion::Failure, Some("build failed: boom"));
        check.wait().await;

        let patches = h.mock.patches();
        assert_eq!(patches.len(), 1);
        let complete = &patches[0].body;
        assert_eq!(complete["status"], "completed");
        assert_eq!(complete["conclusion"], "failure");
        let summary = complete["output"]["summary"].as_str().expect("summary");
        assert!(summary.contains("failed"), "got {summary}");
        assert!(summary.contains("boom"), "got {summary}");
        assert_eq!(complete["details_url"], DETAILS_URL);
        h.pool.close().await;
    }

    /// Operator cancel and a newer generation superseding the build both
    /// close the check run without a false failure: `cancelled` and `neutral`.
    #[tokio::test]
    async fn cancel_and_supersede_complete_cancelled_or_neutral() {
        let h = harness(true).await;
        let mut cancelled = start_with_timeout(
            &h.pool,
            &h.cfg,
            APP_ID,
            SHA,
            DEP_ID,
            DETAILS_URL,
            Duration::from_secs(5),
        )
        .await;
        cancelled.finish(CheckConclusion::Cancelled, None);
        cancelled.wait().await;
        let mut superseded = start_with_timeout(
            &h.pool,
            &h.cfg,
            APP_ID,
            SHA,
            "dep-2",
            DETAILS_URL,
            Duration::from_secs(5),
        )
        .await;
        superseded.finish(CheckConclusion::Neutral, None);
        superseded.wait().await;

        let patches = h.mock.patches();
        assert_eq!(patches.len(), 2);
        assert_eq!(patches[0].body["conclusion"], "cancelled");
        assert_eq!(patches[1].body["conclusion"], "neutral");
        for patch in &patches {
            assert_eq!(patch.body["status"], "completed");
            assert_eq!(patch.body["details_url"], DETAILS_URL);
        }
        h.pool.close().await;
    }

    /// The deploy result mapping: CANCELLED is cancelled, a superseded
    /// generation is neutral, every other error is a real failure.
    #[test]
    fn result_mapping_marks_cancel_and_supersede() {
        let ok: anyhow::Result<()> = Ok(());
        assert_eq!(conclusion_for_result(&ok), CheckConclusion::Success);
        let cancelled: anyhow::Result<()> = Err(anyhow::anyhow!(crate::host::cancel::CANCELLED));
        assert_eq!(
            conclusion_for_result(&cancelled),
            CheckConclusion::Cancelled
        );
        let superseded: anyhow::Result<()> = Err(anyhow::anyhow!(
            "deploy superseded: a newer generation won the target; not staging"
        ));
        assert_eq!(conclusion_for_result(&superseded), CheckConclusion::Neutral);
        let failed: anyhow::Result<()> = Err(anyhow::anyhow!("build failed: nope"));
        assert_eq!(conclusion_for_result(&failed), CheckConclusion::Failure);
        assert_eq!(
            detail_for_result(&failed).as_deref(),
            Some("build failed: nope")
        );
        assert_eq!(detail_for_result(&ok), None);
    }

    /// A GitHub 5xx on create or complete is logged and dropped: the build
    /// path never sees the error and no completion follows a failed create.
    #[tokio::test]
    async fn github_5xx_never_fails_or_blocks_the_build() {
        let h = harness(true).await;
        *h.mock.create_status.lock().unwrap() = 500;
        let mut check = start_with_timeout(
            &h.pool,
            &h.cfg,
            APP_ID,
            SHA,
            DEP_ID,
            DETAILS_URL,
            Duration::from_secs(5),
        )
        .await;
        check.finish(CheckConclusion::Success, None);
        check.wait().await;
        assert_eq!(h.mock.creates().len(), 1);
        assert!(
            h.mock.patches().is_empty(),
            "no PATCH after a failed create"
        );

        *h.mock.create_status.lock().unwrap() = 0;
        *h.mock.patch_status.lock().unwrap() = 503;
        let mut check = start_with_timeout(
            &h.pool,
            &h.cfg,
            APP_ID,
            SHA,
            "dep-2",
            DETAILS_URL,
            Duration::from_secs(5),
        )
        .await;
        check.finish(CheckConclusion::Failure, Some("build failed"));
        check.wait().await;
        assert_eq!(h.mock.creates().len(), 2);
        assert_eq!(
            h.mock.patches().len(),
            1,
            "one attempted PATCH, 503 dropped"
        );
        h.pool.close().await;
    }

    /// A hanging GitHub create times out on its own request timeout; the
    /// build's start/finish never await it and no completion is sent.
    #[tokio::test]
    async fn github_timeout_never_delays_the_build() {
        let h = harness(true).await;
        h.mock.hang_create.store(true, Ordering::SeqCst);
        let mut check = start_with_timeout(
            &h.pool,
            &h.cfg,
            APP_ID,
            SHA,
            DEP_ID,
            DETAILS_URL,
            Duration::from_millis(150),
        )
        .await;
        // Both calls return at once while the mocked GitHub is still hanging.
        check.finish(CheckConclusion::Success, None);
        assert!(h.mock.patches().is_empty());
        check.wait().await;
        assert_eq!(h.mock.creates().len(), 1);
        assert!(h.mock.patches().is_empty(), "timed-out create has no PATCH");
        h.mock.gate.notify_waiters();
        h.pool.close().await;
    }

    /// A project whose source is not GitHub (no App binding) makes no GitHub
    /// API call at all.
    #[tokio::test]
    async fn non_github_source_makes_no_call() {
        let h = harness(false).await;
        let mut check = start_with_timeout(
            &h.pool,
            &h.cfg,
            APP_ID,
            SHA,
            DEP_ID,
            DETAILS_URL,
            Duration::from_secs(5),
        )
        .await;
        check.finish(CheckConclusion::Success, None);
        check.wait().await;
        assert!(
            h.mock.requests().is_empty(),
            "no token mint, lookup, create or complete"
        );
        h.pool.close().await;
    }
}
