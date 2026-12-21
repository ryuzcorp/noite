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
use crate::service::builds::{Build, BuildLog, BuildLogQuery, StartBuildBody};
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
    components(schemas(StartBuildBody, Build, BuildLog))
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
    /// published through the same CAS path a server-side commit uses. The
    /// returned fake is the test's platform node: it must stay alive (keep
    /// the binding) until the test's last mirror read or publish.
    async fn seed_draft(
        h: &Harness,
        slug: &str,
        draft: &str,
    ) -> (
        crate::models::App,
        String,
        crate::source::mirror::FakeNode,
    ) {
        let app = h.seed_app(slug).await;
        let _fake = crate::source::mirror::FakeNode::seed(&h.dir, &app.id)
            .await
            .expect("fake node");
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
        (app, sha, _fake)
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

    /// The pinned input object is a real git bundle that contains exactly the
    /// pinned sha — never a live ref's newer bytes.
    async fn pinned_bundle_heads(h: &Harness, slug: &str, app: &crate::models::App) -> Vec<String> {
        let key = format!("build-checks/{slug}/");
        let objects: Vec<String> = h.s3_objects.lock().unwrap().keys().cloned().collect();
        let mut found = Vec::new();
        for stored in objects {
            if !stored.ends_with(".bundle") || !stored.starts_with(&key) {
                continue;
            }
            let Some(bytes) = crate::testutil::stub_object_bytes(&h.s3_objects, &stored) else {
                continue;
            };
            let path = h
                .dir
                .join(format!("pinned-{}.bundle", stored.replace('/', "-")));
            std::fs::write(&path, bytes).unwrap();
            let out = crate::host::exec::run_cmd(
                "git",
                &["bundle", "list-heads", path.to_str().unwrap()],
                None,
                &[],
                std::time::Duration::from_secs(30),
            )
            .await
            .expect("bundle list-heads");
            found.extend(
                out.lines()
                    .filter_map(|line| line.split_whitespace().next().map(str::to_string)),
            );
        }
        let _ = app;
        found
    }

    #[tokio::test]
    async fn admission_rejects_bad_inputs_and_scopes() {
        let h = Harness::new().await;
        let (app, sha, _fake) = seed_draft(&h, "builds-bad", "d1").await;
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
        let (app, sha, _fake) = seed_draft(&h, "builds-pin", "d1").await;
        let token = grant_token(&h, r#"["project:deploy"]"#, &app.id).await;
        let base = format!("/api/v1/projects/{}/builds", app.id);

        let (status, body) = req(&h, "POST", &base, &token, Some(start_body("d1", "pin-1"))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["sha"], sha.as_str());
        assert_eq!(body["ref"], "refs/drafts/d1");
        assert_eq!(body["status"], "queued");
        let build_id = body["id"].as_str().unwrap().to_string();

        // The accepted work is pinned in a runner-owned bundle that contains
        // the exact sha, so moving/deleting the draft cannot change it.
        let pinned = format!("build-checks/{}/{build_id}.bundle", app.slug);
        assert!(
            h.s3_objects.lock().unwrap().contains_key(&pinned),
            "pinned input missing"
        );
        assert!(
            pinned_bundle_heads(&h, &app.slug, &app)
                .await
                .contains(&sha),
            "pinned bundle does not carry the accepted sha"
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
        let (app, _, _fake) = seed_draft(&h, "builds-conflict", "d1").await;
        let (_, _, _fake2) = seed_draft(&h, "builds-conflict-d2", "d2").await;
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
        let (app, sha, _fake) = seed_draft(&h, "builds-cap", "d1").await;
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
        let (app, sha, _fake) = seed_draft(&h, "builds-recover", "d1").await;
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

    /// GC only considers pins older than the cutoff, and the window rotates
    /// so every candidate is eventually examined.
    #[tokio::test]
    async fn gc_cutoff_rotation_and_row_existence() {
        let old = json!({
            "Key": "build-checks/slug/orphan.bundle",
            "LastModified": "2026-01-01T00:00:00.000Z"
        });
        let fresh = json!({
            "Key": "build-checks/slug/fresh.bundle",
            "LastModified": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        });
        let candidates = builds::orphan_pin_candidates(
            &[old, fresh],
            chrono::Utc::now() - chrono::Duration::hours(1),
        );
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].1, "orphan");
        assert_eq!(builds::rotated_indices(3, 2, 2), vec![2, 0]);
        assert_eq!(builds::rotated_indices(0, 0, 2), Vec::<usize>::new());

        let h = Harness::new().await;
        let app = h.seed_app("builds-gc").await;
        let now = now_iso();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
             VALUES ('known-build', ?, 'refs/drafts/d1', ?, 'build-checks/builds-gc/known-build.bundle', 'success', '', 0, ?, ?)",
        )
        .bind(&app.id)
        .bind("d".repeat(40))
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        {
            let mut store = h.s3_objects.lock().unwrap();
            store.insert(
                "build-checks/builds-gc/known-build.bundle".to_string(),
                "known".to_string(),
            );
            store.insert(
                "build-checks/builds-gc/orphan.bundle".to_string(),
                "orphan".to_string(),
            );
        }
        builds::gc_orphan_pins_pass(
            &h.state.pool,
            &h.state.config,
            chrono::Utc::now() - chrono::Duration::hours(1),
        )
        .await
        .unwrap();
        let store = h.s3_objects.lock().unwrap();
        assert!(store.contains_key("build-checks/builds-gc/known-build.bundle"));
        assert!(
            !store.contains_key("build-checks/builds-gc/orphan.bundle"),
            "a pin with no row must be deleted"
        );
    }

    /// A rename between loading the row and the download is retried against
    /// the committed key, not failed on the stale one.
    #[tokio::test]
    async fn fetch_retries_a_renamed_pin_key() {
        let h = Harness::new().await;
        let app = h.seed_app("builds-fetch-retry").await;
        let now = now_iso();
        let id = crate::models::new_id();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
             VALUES (?, ?, 'refs/drafts/d1', ?, ?, 'running', '', 0, ?, ?)",
        )
        .bind(&id)
        .bind(&app.id)
        .bind("e".repeat(40))
        .bind(format!("build-checks/old/{id}.bundle"))
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        // Snapshot before the rename (the worker's loaded row).
        let stale_row = builds::get(&h.state.pool, &app.id, &id)
            .await
            .unwrap()
            .unwrap();
        let new_key = format!("build-checks/new/{id}.bundle");
        sqlx::query("UPDATE project_build SET input_key = ? WHERE id = ?")
            .bind(&new_key)
            .bind(&id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        h.s3_objects
            .lock()
            .unwrap()
            .insert(new_key.clone(), "not a git bundle".to_string());
        let work = h.dir.join("fetch-retry-work");
        std::fs::create_dir_all(&work).unwrap();
        let err = builds::fetch_pinned(&h.state.pool, &h.state.config, &stale_row, &work)
            .await
            .expect_err("the placeholder is not a bundle");
        assert!(
            format!("{err:#}").contains(&new_key),
            "must retry the committed key, got: {err:#}"
        );
    }

    /// Rename closes queued checks and rewrites every remaining key, so a
    /// running fetch retries the moved object and no key points at the old
    /// prefix.
    #[tokio::test]
    async fn rename_stales_queued_and_rewrites_pins() {
        let h = Harness::new().await;
        let app = h.seed_app("builds-rename").await;
        let now = now_iso();
        for (id, status) in [("q1", "queued"), ("r1", "running")] {
            sqlx::query(
                "INSERT INTO project_build \
                 (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at) \
                 VALUES (?, ?, 'refs/drafts/d1', ?, ?, ?, '', 0, ?, ?)",
            )
            .bind(id)
            .bind(&app.id)
            .bind("b".repeat(40))
            .bind(format!("build-checks/old-slug/{id}.bundle"))
            .bind(status)
            .bind(&now)
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        }
        builds::on_slug_moved(
            &h.state.pool,
            &app.id,
            "build-checks/old-slug/",
            "build-checks/new-slug/",
        )
        .await
        .unwrap();
        let (queued, key, error): (String, String, Option<String>) =
            sqlx::query_as("SELECT status, input_key, error FROM project_build WHERE id = 'q1'")
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(queued, "stale");
        assert!(error.unwrap().contains("renamed"));
        assert_eq!(key, "build-checks/new-slug/q1.bundle");
        let (running, key): (String, String) =
            sqlx::query_as("SELECT status, input_key FROM project_build WHERE id = 'r1'")
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(running, "running", "a running build must not be disturbed");
        assert_eq!(key, "build-checks/new-slug/r1.bundle");
    }

    /// A replay past the receipt horizon is a typed 410, not a forever-200
    /// burned key.
    #[tokio::test]
    async fn replay_after_expiry_is_typed_gone() {
        let h = Harness::new().await;
        let (app, _, _fake) = seed_draft(&h, "builds-expire", "d1").await;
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
        builds::close(&h.state.pool, &id, builds::SUCCESS, None, "✓ build ok\n")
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
