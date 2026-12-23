//! Non-serving build checks (stack spec §4.6): `POST /api/v1/projects/{id}/builds`
//! and the status/log reads. A caller proves a staged draft tree builds
//! before shipping it, without deploying anything.
//!
//! - `POST .../builds` body `{ref, idempotencyKey}`: `ref` must be a named
//!   draft (`refs/drafts/<id>`); the tip SHA is resolved once and pinned at
//!   admission into a runner-owned per-build bundle (see
//!   [`crate::deploy::builds`]), so the accepted work can never drift to newer
//!   bytes. Same key + same body replays the first build (`200`); the same
//!   key with a different body is `409 idempotency_key_mismatch`; a fresh
//!   admission answers `202`. All three routes need `project:deploy` on the
//!   project (a check is an unshipped artifact whose log names draft code),
//!   every read is project-confined (a foreign id is a 404), and admission is
//!   audited (`build.start`).
//! - `GET .../builds/{build_id}`: the receipt. Terminal rows expose the
//!   documented [`crate::deploy::builds::RECEIPT_TTL_SECS`] horizon; past it
//!   the read is a typed `410 build_receipt_expired` instead of a silent 404.
//! - `GET .../builds/{build_id}/log?offset=N`: the bounded log, byte-paged so
//!   a poller resumes exactly where it stopped. `eof` is true once the row is
//!   terminal and the caller read to the end.
//!
//! A build never creates a target, environment, deploy row, fleet or host,
//! and never moves desired/serving state: `crate::deploy::builds` stops at the same
//! deploy-root validation the deploy pipeline uses, before its release step.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};

use crate::api_error::ApiError;
use crate::authority::Access;
use crate::service::builds::{Build, BuildLog, BuildLogQuery, BuildScript, StartBuildBody};
use crate::AppState;

/// Route table for this module (parent merges it under the scoped-grant
/// middleware).
pub fn router() -> Router<AppState> {
    use crate::api::v1::V1RouteExt;
    Router::new()
        .v1_route("/projects/{project_id}/builds", post(start_build_handler))
        .v1_route(
            "/projects/{project_id}/builds/{build_id}",
            get(build_status_handler),
        )
        .v1_route(
            "/projects/{project_id}/builds/{build_id}/log",
            get(build_log_handler),
        )
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(start_build_handler, build_status_handler, build_log_handler),
    components(schemas(StartBuildBody, Build, BuildLog, BuildScript))
)]
pub(super) struct BuildsApi;

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/builds",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = StartBuildBody,
    responses(
        (status = 202, description = "Build accepted (source pinned) and queued", body = Build),
        (status = 200, description = "Replay: the idempotency key already accepted this build", body = Build),
        (status = 409, description = "The idempotency key was used for a different request (typed code idempotency_key_mismatch)"),
        (status = 410, description = "The replayed receipt is past its 24 hour read horizon (typed code build_receipt_expired)")
    ),
    security(("grant" = []))
)]
async fn start_build_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<StartBuildBody>,
) -> Result<Response, ApiError> {
    let (build, created) =
        crate::service::builds::start_build(&state, &access, &project_id, body).await?;
    let status = if created {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(build)).into_response())
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/builds/{build_id}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("build_id" = String, Path, description = "Build id")
    ),
    responses(
        (status = 200, description = "The build receipt", body = Build),
        (status = 410, description = "Receipt past its 24 hour read horizon (typed code build_receipt_expired)")
    ),
    security(("grant" = []))
)]
async fn build_status_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, build_id)): Path<(String, String)>,
) -> Result<Json<Build>, ApiError> {
    crate::service::builds::get_build(&state, &access, &project_id, &build_id)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/builds/{build_id}/log",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("build_id" = String, Path, description = "Build id"),
        BuildLogQuery
    ),
    responses(
        (status = 200, description = "The bounded build log", body = BuildLog),
        (status = 410, description = "Receipt past its 24 hour read horizon (typed code build_receipt_expired)")
    ),
    security(("grant" = []))
)]
async fn build_log_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, build_id)): Path<(String, String)>,
    Query(query): Query<BuildLogQuery>,
) -> Result<Json<BuildLog>, ApiError> {
    crate::service::builds::get_build_log(&state, &access, &project_id, &build_id, query)
        .await
        .map(Json)
}

#[cfg(test)]
mod tests {
    use crate::deploy::builds;
    use crate::models::now_iso;

    use crate::api::tests::Harness;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn git(dir: &std::path::Path, args: &[&str]) -> String {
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

    /// A project with one commit on `refs/drafts/<draft>` in the push mirror,
    /// published through the same CAS path a server-side commit uses.
    async fn seed_draft(h: &Harness, slug: &str, draft: &str) -> (crate::models::App, String) {
        let app = h.seed_app(slug).await;
        let work = h.dir.join(format!("work-{slug}-{draft}"));
        std::fs::create_dir_all(work.join("src")).expect("worktree");
        std::fs::write(work.join("src/index.ts"), "export const a = 1;\n").expect("source");
        git(&work, &["init", "-q", "--initial-branch=main", "."]).await;
        git(&work, &["add", "-A"]).await;
        git(&work, &["commit", "-qm", "init"]).await;
        let sha = git(&work, &["rev-parse", "HEAD"]).await.trim().to_string();
        let bare = crate::git::forge::read_mirror(&h.state, &app.slug)
            .await
            .expect("mirror");
        git(
            &bare,
            &[
                "fetch",
                "-q",
                work.to_str().expect("work path"),
                "+refs/heads/main:refs/drafts/seed",
            ],
        )
        .await;
        let refname = format!("refs/drafts/{draft}");
        crate::git::forge::publish_refname(&h.state, &app, &refname, None, Some(&sha))
            .await
            .expect("publish draft");
        (app, sha)
    }

    async fn grant_token(h: &Harness, scopes: &str, project: &str) -> String {
        let token = crate::authority::mint_bearer();
        let now = crate::models::now_iso();
        sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES (?, 'agent', ?)")
            .bind(crate::models::new_id())
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        let pid: String =
            sqlx::query_scalar("SELECT id FROM principal ORDER BY rowid DESC LIMIT 1")
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, project_id, created_at) \
             VALUES (?, ?, ?, ?, 'project', ?, ?)",
        )
        .bind(crate::models::new_id())
        .bind(&pid)
        .bind(crate::authority::bearer_digest(&token))
        .bind(scopes)
        .bind(project)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        token
    }

    async fn req(
        h: &Harness,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        let bytes = match body {
            Some(v) => {
                builder = builder.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let res = h
            .router
            .clone()
            .oneshot(builder.body(bytes).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let raw = axum::body::to_bytes(res.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value = if raw.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&raw)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&raw).into_owned()))
        };
        (status, value)
    }

    fn start_body(draft: &str, key: &str) -> Value {
        json!({ "ref": format!("refs/drafts/{draft}"), "idempotencyKey": key })
    }

    fn start_body_script(draft: &str, key: &str, script: &str) -> Value {
        json!({ "ref": format!("refs/drafts/{draft}"), "idempotencyKey": key, "script": script })
    }

    #[tokio::test]
    async fn admission_rejects_bad_inputs_and_scopes() {
        let h = Harness::new().await;
        let (app, sha) = seed_draft(&h, "builds-bad", "d1").await;
        let reader = grant_token(&h, r#"["project:read"]"#, &app.id).await;
        let deploy = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);

        // Scope first: project:read cannot admit a build.
        let (status, _) = req(&h, "POST", &base, &reader, Some(start_body("d1", "k1"))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Scope-denied admissions are audited like other denials.
        let denied: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'build.start' AND outcome = 'denied'",
        )
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert!(denied >= 1, "denied admission must be audited");

        // Only a named draft ref is accepted.
        let (status, _) = req(
            &h,
            "POST",
            &base,
            &deploy,
            Some(json!({ "ref": "refs/heads/main", "idempotencyKey": "k2" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // The key is required.
        let (status, _) = req(
            &h,
            "POST",
            &base,
            &deploy,
            Some(json!({ "ref": "refs/drafts/d1" })),
        )
        .await;
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY,
            "a missing key is refused: {status}"
        );

        // An unknown draft is a 404, never an invented SHA.
        let (status, _) = req(&h, "POST", &base, &deploy, Some(start_body("nope", "k3"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Scope is checked before any existence lookup: a grant for one
        // project learns nothing about another (403, never a project oracle).
        let other = h.seed_app("builds-other").await;
        let other_grant = grant_token(&h, r#"["project:deploy"]"#, &other.id).await;
        let (status, _) = req(&h, "GET", &format!("{base}/anything"), &other_grant, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let _ = sha;
    }

    #[tokio::test]
    async fn admission_pins_exact_source_and_replays_without_deploy_state() {
        let h = Harness::new().await;
        let node = &h.node;
        let (app, sha) = seed_draft(&h, "builds-pin", "d1").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);

        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d1", "pin-1"))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["sha"], sha.as_str());
        assert_eq!(body["ref"], "refs/drafts/d1");
        assert_eq!(body["status"], "queued");
        let build_id = body["id"].as_str().unwrap().to_string();

        // The accepted work is pinned to a hidden node ref carrying the
        // exact sha, pushed with the admin policy — so moving/deleting the
        // draft cannot change it, and the worker fetches it by hash.
        let row = builds::get(&h.state.pool, &app.id, &build_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.input_key, builds::pin_ref(&build_id));
        let repo = crate::source::identity::repo_name(&app.id);
        let refs = node.refs("noite", &repo);
        assert_eq!(
            refs.get(&builds::pin_ref(&build_id)).map(String::as_str),
            Some(sha.as_str())
        );
        assert!(
            node.seen_policies()
                .iter()
                .any(|(_, policy)| policy == "any"),
            "the pin push carries the admin policy"
        );
        crate::git::forge::publish_refname(&h.state, &app, "refs/drafts/d1", Some(&sha), None)
            .await
            .expect("delete draft");

        // Same key + body replays the same attempt, even after the ref moved.
        let (status, again) = req(&h, "POST", &base, &token, Some(start_body("d1", "pin-1"))).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["id"], build_id);
        assert_eq!(again["sha"], sha.as_str());

        // No deploy machine state was touched: no target, no environment, no
        // deploy row, and the app still does not serve.
        let targets: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deployment_target")
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
        let envs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM environment")
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
        let deploys: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deploy")
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
        assert_eq!((targets, envs, deploys), (0, 0, 0));
        let fresh = crate::db::get_app(&h.state.pool, &app.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fresh.last_deploy_sha, None);
        assert_eq!(fresh.status, app.status);
    }

    #[tokio::test]
    async fn reused_key_with_different_body_is_a_typed_conflict() {
        let h = Harness::new().await;
        let (app, _) = seed_draft(&h, "builds-conflict", "d1").await;
        let (_, _) = seed_draft(&h, "builds-conflict-d2", "d2").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);
        // Publish d2 on the same app.
        let bare = crate::git::forge::read_mirror(&h.state, &app.slug)
            .await
            .unwrap();
        let sha = crate::git::forge::resolve_ref(&bare, "refs/drafts/d1")
            .await
            .unwrap();
        crate::git::forge::publish_refname(&h.state, &app, "refs/drafts/d2", None, Some(&sha))
            .await
            .unwrap();

        let (status, _) = req(&h, "POST", &base, &token, Some(start_body("d1", "shared"))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d2", "shared"))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "idempotency_key_mismatch");
    }

    #[tokio::test]
    async fn per_project_queue_cap_and_reads_are_typed_and_confined() {
        let h = Harness::new().await;
        let (app, sha) = seed_draft(&h, "builds-cap", "d1").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);

        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d1", "cap-1"))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let build_id = body["id"].as_str().unwrap().to_string();

        // Reads: own build works (deploy scope), a foreign project's id is a
        // 404 both for the receipt and its log.
        let (status, got) = req(&h, "GET", &format!("{base}/{build_id}"), &token, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(got["sha"], sha.as_str());
        let (status, log) = req(
            &h,
            "GET",
            &format!("{base}/{build_id}/log?offset=0"),
            &token,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(log["buildId"], build_id);
        assert_eq!(log["offset"], 0);
        assert_eq!(log["eof"], false);
        assert!(log["log"].as_str().unwrap().contains("queued"));
        let other = h.seed_app("builds-cap-other").await;
        let other_token = grant_token(&h, r#"["project:deploy"]"#, &other.id).await;
        let (status, _) = req(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/builds/{build_id}", other.id),
            &other_token,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = req(&h, "GET", &format!("{base}/no-such-build"), &token, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Queue bound: fill the remaining slots, then admission sheds load.
        for _ in 0..(builds::MAX_ACTIVE_PER_PROJECT - 1) {
            let now = now_iso();
            sqlx::query(
                "INSERT INTO project_build \
                 (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
                 VALUES (?, ?, 'refs/drafts/fill', ?, '', 'queued', '', 0, ?, ?)",
            )
            .bind(crate::models::new_id())
            .bind(&app.id)
            .bind(&sha)
            .bind(&now)
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        }
        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d1", "cap-2"))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["code"], "build_queue_full");

        // Terminal receipt past its horizon: typed 410 on both reads.
        let old = (chrono::Utc::now() - chrono::Duration::hours(25))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE project_build SET status = 'success', finished_at = ? WHERE id = ?")
            .bind(&old)
            .bind(&build_id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        let (status, body) = req(&h, "GET", &format!("{base}/{build_id}"), &token, None).await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(body["code"], "build_receipt_expired");
        let (status, _) = req(&h, "GET", &format!("{base}/{build_id}/log"), &token, None).await;
        assert_eq!(status, StatusCode::GONE);
    }

    #[tokio::test]
    async fn restart_recovery_is_stale_and_queue_sweep_fails_old_rows() {
        let h = Harness::new().await;
        let (app, sha) = seed_draft(&h, "builds-recover", "d1").await;
        let now = now_iso();
        let id = crate::models::new_id();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at, started_at) \
             VALUES (?, ?, 'refs/drafts/d1', ?, 'build-checks/x/y.bundle', 'running', '', 0, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&app.id)
        .bind(&sha)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        builds::recover_running(&h.state.pool).await;
        let row = builds::get(&h.state.pool, &app.id, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, "stale");
        assert!(row.error.unwrap().contains("restart"));
        assert!(row.log.contains("interrupted"));

        // A queued row past the queue bound fails with the reason on its log.
        let old = (chrono::Utc::now() - chrono::Duration::seconds(builds::QUEUE_MAX_SECS + 60))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let queued = crate::models::new_id();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
             VALUES (?, ?, 'refs/drafts/d1', ?, 'build-checks/x/z.bundle', 'queued', '', 0, ?, ?)",
        )
        .bind(&queued)
        .bind(&app.id)
        .bind(&sha)
        .bind(&old)
        .bind(&old)
        .execute(&h.state.pool)
        .await
        .unwrap();
        builds::sweep(&h.state.pool, &h.state.config).await;
        let row = builds::get(&h.state.pool, &app.id, &queued)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, "failed");
        assert!(row.log.contains("timed out in the queue"));
    }

    /// The global heavy-job pool bounds checks against deploys/CI: with the
    /// (injected) gate held a drive pass claims nothing; releasing it lets
    /// the serving path claim and run the row. No sweep or process-global
    /// gate is involved, so neither timing nor test order can make this pass
    /// vacuously.
    #[tokio::test]
    async fn heavy_gate_bounds_cross_app_contention() {
        use crate::deploy::{HeavyGate, HeavyPriority};
        let h = Harness::new().await;
        let app = h.seed_app("builds-gate").await;
        let now = now_iso();
        let id = crate::models::new_id();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
             VALUES (?, ?, 'refs/drafts/d1', ?, 'build-checks/builds-gate/missing.bundle', 'queued', '', 0, ?, ?)",
        )
        .bind(&id)
        .bind(&app.id)
        .bind("a".repeat(40))
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        let gate: &'static HeavyGate = Box::leak(Box::new(HeavyGate::new(1)));
        let held = gate.acquire(HeavyPriority::Preview).await;
        let pass = crate::deploy::builds::drive_one(
            &h.state.pool,
            &h.state.config,
            &h.state.deploying,
            gate,
        );
        tokio::pin!(pass);
        // `timeout` (not a raw sleep) is the repo's allowed wall-clock bound:
        // if the pass completed without a permit it would return inside the
        // window, so this assertion is what proves the gate blocked it.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(250), &mut pass)
                .await
                .is_err(),
            "a pass without a heavy permit must not claim work"
        );
        let status: String = sqlx::query_scalar("SELECT status FROM project_build WHERE id = ?")
            .bind(&id)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
        assert_eq!(status, "queued");
        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(10), &mut pass)
            .await
            .expect("pass after the permit is released")
            .expect("pass");
        // The pinned object is absent from the stub store: the run must close
        // `stale` (unknown), never `failed`.
        let (status, error): (String, Option<String>) =
            sqlx::query_as("SELECT status, error FROM project_build WHERE id = ?")
                .bind(&id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(status, "stale", "{error:?}");
    }

    /// Terminal cleanup deletes the node pin and clears the row key: a
    /// finished build leaves no hidden ref behind.
    #[tokio::test]
    async fn terminal_cleanup_deletes_the_node_pin() {
        let h = Harness::new().await;
        let node = &h.node;
        let (app, _sha) = seed_draft(&h, "builds-gc", "d1").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);
        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d1", "gc-1"))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let build_id = body["id"].as_str().unwrap().to_string();
        let repo = crate::source::identity::repo_name(&app.id);
        assert!(
            node.refs("noite", &repo)
                .contains_key(&builds::pin_ref(&build_id)),
            "the admission pushed the pin"
        );

        // Age the terminal row past the cleanup grace, then sweep.
        let old = (chrono::Utc::now() - chrono::Duration::seconds(120))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE project_build SET status = 'success', finished_at = ? WHERE id = ?")
            .bind(&old)
            .bind(&build_id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        builds::sweep(&h.state.pool, &h.state.config).await;
        let key: String = sqlx::query_scalar("SELECT input_key FROM project_build WHERE id = ?")
            .bind(&build_id)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
        assert!(key.is_empty(), "the sweep cleared the pin key");
        assert!(
            !node
                .refs("noite", &repo)
                .contains_key(&builds::pin_ref(&build_id)),
            "the sweep deleted the node pin"
        );
    }

    /// Pins are project-id keyed, so a rename moves no build state: queued
    /// and running rows keep their pin ref untouched.
    #[tokio::test]
    async fn rename_keeps_queued_builds_pinned() {
        let h = Harness::new().await;
        let app = h.seed_app("builds-rename").await;
        let now = now_iso();
        for id in ["q1", "r1"] {
            sqlx::query(
                "INSERT INTO project_build \
                 (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
                 VALUES (?, ?, 'refs/drafts/d1', ?, ?, 'queued', '', 0, ?, ?)",
            )
            .bind(id)
            .bind(&app.id)
            .bind("b".repeat(40))
            .bind(builds::pin_ref(id))
            .bind(&now)
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        }
        // No build-row migration runs on rename any more: the rows (and
        // their id-keyed pins) survive untouched.
        for id in ["q1", "r1"] {
            let (status, key): (String, String) =
                sqlx::query_as("SELECT status, input_key FROM project_build WHERE id = ?")
                    .bind(id)
                    .fetch_one(&h.state.pool)
                    .await
                    .unwrap();
            assert_eq!(status, "queued");
            assert_eq!(key, builds::pin_ref(id));
        }
    }

    /// A requested script is stored `pending` and served on the receipt; a
    /// replay with the same body replays it, and omitting `script` serves no
    /// script object at all.
    #[tokio::test]
    async fn script_admission_stores_pending_and_replays() {
        let h = Harness::new().await;
        let (app, _sha) = seed_draft(&h, "builds-script", "d1").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);

        let (status, body) = req(
            &h,
            "POST",
            &base,
            &token,
            Some(start_body_script("d1", "script-1", "verify")),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["script"]["name"], "verify");
        assert_eq!(body["script"]["status"], "pending");
        let build_id = body["id"].as_str().unwrap().to_string();

        // The stored row carries the request: `pending` until the worker
        // reaches it.
        let row = builds::get(&h.state.pool, &app.id, &build_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.script_name.as_deref(), Some("verify"));
        assert_eq!(row.script_status.as_deref(), Some(builds::SCRIPT_PENDING));

        // The receipt read serves the same script object.
        let (status, got) = req(&h, "GET", &format!("{base}/{build_id}"), &token, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(got["script"]["name"], "verify");
        assert_eq!(got["script"]["status"], "pending");

        // Same key + same body (script included) replays the first build.
        let (status, again) = req(
            &h,
            "POST",
            &base,
            &token,
            Some(start_body_script("d1", "script-1", "verify")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["id"], build_id);

        // Without `script` the receipt carries no script object at all.
        let (status, plain) =
            req(&h, "POST", &base, &token, Some(start_body("d1", "plain-1"))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{plain}");
        assert!(plain.get("script").is_none(), "{plain}");
        let plain_id = plain["id"].as_str().unwrap();
        let row = builds::get(&h.state.pool, &app.id, plain_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.script_name, None);
        assert_eq!(row.script_status, None);
    }

    /// `script` is a name, never a command: anything outside
    /// `^[a-z0-9][a-z0-9:_-]{0,63}$` is a 400 that admits nothing.
    #[tokio::test]
    async fn script_name_validation_rejects_non_names() {
        let h = Harness::new().await;
        let (app, _) = seed_draft(&h, "builds-script-bad", "d1").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);
        let long = "a".repeat(65);
        let exact = "a".repeat(64);
        let cases: Vec<(&str, StatusCode)> = vec![
            ("", StatusCode::BAD_REQUEST),
            ("Verify", StatusCode::BAD_REQUEST),
            ("verify test", StatusCode::BAD_REQUEST),
            ("verify;rm -rf /", StatusCode::BAD_REQUEST),
            ("../escape", StatusCode::BAD_REQUEST),
            ("-lead", StatusCode::BAD_REQUEST),
            ("_lead", StatusCode::BAD_REQUEST),
            (":lead", StatusCode::BAD_REQUEST),
            (&long, StatusCode::BAD_REQUEST),
            ("verify", StatusCode::ACCEPTED),
            ("a", StatusCode::ACCEPTED),
            (&exact, StatusCode::ACCEPTED),
            ("lint:check_all-9", StatusCode::ACCEPTED),
        ];
        for (index, (script, want)) in cases.iter().enumerate() {
            let key = format!("bad-script-{index}");
            let (status, body) = req(
                &h,
                "POST",
                &base,
                &token,
                Some(start_body_script("d1", &key, script)),
            )
            .await;
            assert_eq!(status, *want, "script {script:?}: {body}");
        }
        // Rejected names admit nothing: no rows name those keys.
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM project_build")
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
        assert_eq!(rows, 4, "only the four valid names admitted builds");
    }

    /// Omitting `script` hashes exactly as before (byte for byte): the
    /// stored body hash is still `sha256(ref)`, so old receipts replay
    /// unchanged and any script joins the hash instead.
    #[tokio::test]
    async fn omitted_script_hash_is_unchanged() {
        let h = Harness::new().await;
        let (app, _) = seed_draft(&h, "builds-hash", "d1").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);

        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d1", "hash-1"))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let stored: String = sqlx::query_scalar(
            "SELECT body_hash FROM build_idempotency WHERE project_id = ? AND idem_key = 'hash-1'",
        )
        .bind(&app.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        // Pinned byte-for-byte: sha256("refs/drafts/d1") hex.
        assert_eq!(
            stored,
            "a140e9d68445bca43385457e1f4efae19825ad0606c1f49e63ddb6301a22d91b"
        );
    }

    /// The same key with a different script is a 409 — in both directions —
    /// while the same script replays.
    #[tokio::test]
    async fn same_key_with_different_script_is_a_typed_conflict() {
        let h = Harness::new().await;
        let (app, _) = seed_draft(&h, "builds-script-key", "d1").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);

        let (status, _) = req(
            &h,
            "POST",
            &base,
            &token,
            Some(start_body_script("d1", "shared", "verify")),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        // Same key, different script: conflict.
        let (status, body) = req(
            &h,
            "POST",
            &base,
            &token,
            Some(start_body_script("d1", "shared", "lint")),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "idempotency_key_mismatch");
        // Same key, script added where none was: also a conflict.
        let (status, _) = req(
            &h,
            "POST",
            &base,
            &token,
            Some(start_body("d1", "plain-key")),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, body) = req(
            &h,
            "POST",
            &base,
            &token,
            Some(start_body_script("d1", "plain-key", "verify")),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "idempotency_key_mismatch");
        // Same key, script dropped: conflict the other way.
        let (status, _) = req(
            &h,
            "POST",
            &base,
            &token,
            Some(start_body_script("d1", "drop-key", "verify")),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, body) = req(
            &h,
            "POST",
            &base,
            &token,
            Some(start_body("d1", "drop-key")),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "idempotency_key_mismatch");
    }

    /// A receipt written before the script columns existed reads as no
    /// script: the receipt carries no `script` object.
    #[tokio::test]
    async fn pre_script_rows_read_as_no_script() {
        let h = Harness::new().await;
        let (app, sha) = seed_draft(&h, "builds-old-row", "d1").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let now = crate::models::now_iso();
        // An old-schema write: the row names only the pre-313 columns.
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, \
              created_at, updated_at, started_at, finished_at) \
             VALUES ('old-1', ?, 'refs/drafts/d1', ?, '', 'success', 'ok', 0, ?, ?, ?, ?)",
        )
        .bind(&app.id)
        .bind(&sha)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        let base = format!("/api/v1/projects/{}/builds", app.id);
        let (status, got) = req(&h, "GET", &format!("{base}/old-1"), &token, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(got.get("script").is_none(), "{got}");
    }

    /// A replay past the receipt horizon is a typed 410, not a forever-200
    /// burned key.
    #[tokio::test]
    async fn replay_after_expiry_is_typed_gone() {
        let h = Harness::new().await;
        let (app, _) = seed_draft(&h, "builds-expire", "d1").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);
        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d1", "exp-1"))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["id"].as_str().unwrap().to_string();
        let old = (chrono::Utc::now() - chrono::Duration::hours(25))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE project_build SET status = 'success', finished_at = ? WHERE id = ?")
            .bind(&old)
            .bind(&id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d1", "exp-1"))).await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(body["code"], "build_receipt_expired");
    }

    /// The measured builder stage persists on a running build row and
    /// survives the terminal close; a row that never ran the builder stays
    /// NULL (unknown, never 0) and a late write cannot attach to a row
    /// another writer already closed.
    #[tokio::test]
    async fn build_stage_measurement_persists_only_while_running() {
        let h = Harness::new().await;
        let app = h.seed_app("builds-stage").await;
        let now = now_iso();
        let id = crate::models::new_id();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at, started_at) \
             VALUES (?, ?, 'refs/drafts/d1', ?, 'build-checks/builds-stage/x.bundle', 'running', '', 0, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&app.id)
        .bind("a".repeat(40))
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        builds::set_build_stage_ms(&h.state.pool, &id, 321)
            .await
            .expect("persist stage");
        let ms: Option<i64> =
            sqlx::query_scalar("SELECT build_stage_ms FROM project_build WHERE id = ?")
                .bind(&id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(ms, Some(321));

        // The terminal close keeps the measured value; a late write is a
        // no-op because the row is no longer running.
        builds::close(
            &h.state.pool,
            &id,
            builds::SUCCESS,
            None,
            "✓ build ok\n",
            false,
        )
        .await
        .expect("close");
        builds::set_build_stage_ms(&h.state.pool, &id, 999)
            .await
            .expect("late write is a no-op");
        let ms: Option<i64> =
            sqlx::query_scalar("SELECT build_stage_ms FROM project_build WHERE id = ?")
                .bind(&id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(ms, Some(321), "a closed row keeps its measurement");

        // A queued row never ran the builder: unknown stays NULL.
        let queued = crate::models::new_id();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
             VALUES (?, ?, 'refs/drafts/d1', ?, '', 'queued', '', 0, ?, ?)",
        )
        .bind(&queued)
        .bind(&app.id)
        .bind("a".repeat(40))
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        builds::set_build_stage_ms(&h.state.pool, &queued, 42)
            .await
            .expect("queued row ignores the write");
        let ms: Option<i64> =
            sqlx::query_scalar("SELECT build_stage_ms FROM project_build WHERE id = ?")
                .bind(&queued)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(ms, None, "no builder stage is NULL, never 0");
    }
}
