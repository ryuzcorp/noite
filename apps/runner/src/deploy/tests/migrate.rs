use super::*;

/// The detached end-of-deploy step: the build worktree is gone afterwards.
#[tokio::test]
async fn wipe_worktree_drops_the_build_worktree() {
    let base =
        std::env::temp_dir().join(format!("noite-wipe-worktree-{}", crate::models::new_id()));
    let work = base.join("build");
    std::fs::create_dir_all(work.join("src/node_modules/dep")).unwrap();
    std::fs::write(work.join("src/node_modules/dep/index.d.ts"), "export {};\n").unwrap();

    wipe_worktree(work.clone()).await;

    assert!(!work.exists(), "the worktree is wiped");
    let _ = std::fs::remove_dir_all(&base);
}

// --- migrate step -------------------------------------------------------

/// One `migrate` step against a fake worker with no v2 handler (every
/// probe 404s, so the step takes the legacy path) and an empty pushed
/// tree: returns the step's outcome and the deploy log. `upload` marks
/// the app upload-sourced (a `void_project` row, like `void deploy`
/// leaves), so the prebuilt-upload+D1 refusal applies; git-built trees
/// keep main's quiet skip.
async fn run_migrate_once(
    tag: &str,
    wrangler_json: &str,
    upload: bool,
) -> (Result<(), String>, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new()).await.unwrap();
    });
    let pool = crate::db::connect("sqlite::memory:").await.unwrap();
    let cfg = crate::config::config_for_tests();
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "migtest",
            slug: "migtest",
            user_id: "local",
            subdomain: "migtest.localhost",
            listen: i64::from(port),
            internal: 30101,
        },
    )
    .await
    .unwrap();
    if upload {
        sqlx::query("INSERT INTO void_project (app_id, created_at) VALUES (?, ?)")
            .bind(&app.id)
            .bind("2026-01-01T00:00:00Z")
            .execute(&pool)
            .await
            .unwrap();
    }
    let base =
        std::env::temp_dir().join(format!("noite-migrate-{}-{}", tag, crate::models::new_id()));
    let src = base.join("src");
    let root = base.join("root");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("wrangler.json"), wrangler_json).unwrap();
    let target = DeployTarget::Production;
    let mut progress = Progress {
        pool: &pool,
        app_id: &app.id,
        cancel: None,
        environment_id: None,
        sha: Some("abc123".to_string()),
        id: None,
        step: "migrate",
    };
    let outcome = migrate_void_app(MigrateInputs {
        pool: &pool,
        cfg: &cfg,
        app: &app,
        target: &target,
        src_dir: &src,
        deploy_root: &root,
        commit_sha: "abc123",
        progress: &mut progress,
    })
    .await
    .map_err(|e| e.to_string());
    let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
        .bind(progress.id.clone().unwrap_or_default())
        .fetch_one(&pool)
        .await
        .unwrap_or_default();
    handle.abort();
    let _ = std::fs::remove_dir_all(&base);
    (outcome, log)
}

/// A prebuilt pg tree (no `db/migrations`, older runtime with no v2
/// handler) is refused loudly: the hyperdrive check runs before the
/// empty-tree early return, so the deploy can never go green with an
/// empty database.
#[tokio::test]
async fn legacy_pg_app_with_no_tree_files_is_still_refused() {
    let (outcome, _) = run_migrate_once(
        "pg",
        r#"{"hyperdrive": [{"binding": "HYPERDRIVE"}]}"#,
        false,
    )
    .await;
    let err = outcome.unwrap_err();
    assert!(
        err.contains("refusing to deploy with an empty database"),
        "{}",
        err
    );
}

/// The same empty tree without hyperdrive still skips quietly (main
/// #138, faa159d): a git-built tree with D1 but no `db/migrations`
/// takes the legacy path, which logs "no migrations to run".
#[tokio::test]
async fn legacy_empty_sqlite_tree_skips_migrations() {
    let (outcome, log) =
        run_migrate_once("sqlite", r#"{"d1_databases": [{"binding": "DB"}]}"#, false).await;
    outcome.expect("an empty sqlite tree skips the step");
    assert!(log.contains("migrate: no migrations to run"), "{}", log);
}

/// The same empty tree on an upload-sourced project is refused: with no
/// db/migrations files the bundled migrations cannot be verified any
/// other way, so a legacy 404 fails the deploy instead of logging
/// "no migrations to run".
#[tokio::test]
async fn legacy_empty_sqlite_upload_tree_with_d1_is_refused() {
    let (outcome, _) = run_migrate_once(
        "sqlite-upload",
        r#"{"d1_databases": [{"binding": "DB"}]}"#,
        true,
    )
    .await;
    let err = outcome.unwrap_err();
    assert!(err.contains("pushes no db/migrations tree"), "{err}");
}

// --- tenant D1 migrations -------------------------------------------------

/// One tenant `migrate` step against the fake Cello: a deploy root with
/// the config and migration files, canned `execute` rows before/after,
/// and an optional `apply.fail`. Returns the step outcome, the deploy
/// log, and the fake's argv log.
async fn run_tenant_migrate_once(
    tag: &str,
    wrangler_json: &str,
    files: &[(&str, &str)],
    before: &str,
    after: &str,
    apply_fail: Option<&str>,
) -> (Result<(), String>, String, String) {
    let pool = crate::db::connect("sqlite::memory:").await.unwrap();
    let mut cfg = crate::config::config_for_tests();
    let dir = crate::testutil::TempDir::new(&format!("noite-tenant-d1-{tag}"));
    let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/fake-cello-tenant-d1.sh");
    std::os::unix::fs::symlink(&fixture, dir.path().join("cello")).unwrap();
    cfg.cello_bin = dir.path().join("cello").to_string_lossy().into_owned();
    std::fs::write(dir.path().join("execute-before"), before).unwrap();
    std::fs::write(dir.path().join("execute-after"), after).unwrap();
    if let Some(message) = apply_fail {
        std::fs::write(dir.path().join("apply.fail"), message).unwrap();
    }
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "tenant-d1",
            slug: "tenant-d1",
            user_id: "local",
            subdomain: "tenant-d1.localhost",
            listen: 30300,
            internal: 30301,
        },
    )
    .await
    .unwrap();
    let base = std::env::temp_dir().join(format!(
        "noite-tenant-mig-{tag}-{}",
        crate::models::new_id()
    ));
    let root = base.join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("wrangler.json"), wrangler_json).unwrap();
    for (rel, contents) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, contents).unwrap();
    }
    let log_path = dir.path().join("argv.log");
    let _ = std::fs::write(&log_path, "");
    let log_env = log_path.to_string_lossy().into_owned();
    let dir_env = dir.path().to_string_lossy().into_owned();
    let cello_bin = cfg.cello_bin.clone();
    let env: Vec<(&str, &str)> = vec![
        ("FAKE_CELLO_LOG", log_env.as_str()),
        ("FAKE_CELLO_DIR", dir_env.as_str()),
    ];
    let cello = crate::data::void_cohost::CelloDeploy {
        cello_bin: cello_bin.as_str(),
        env: &env,
        bucket: "s3://noite/fleets/tenant-d1",
        endpoint: "http://rustfs:9000",
        region: "us-east-1",
        timeout: std::time::Duration::from_secs(30),
        sourcemap: None,
    };
    let mut progress = Progress {
        pool: &pool,
        app_id: &app.id,
        cancel: None,
        environment_id: None,
        sha: Some("abc123".to_string()),
        id: None,
        step: "deploy",
    };
    let scope_key = crate::credentials::Scope::app(&app).key();
    let outcome = super::migrate_tenant_d1(&cfg, &cello, &scope_key, &root, &mut progress)
        .await
        .map_err(|e| e.to_string());
    let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
        .bind(progress.id.clone().unwrap_or_default())
        .fetch_one(&pool)
        .await
        .unwrap_or_default();
    let argv = std::fs::read_to_string(&log_path).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&base);
    (outcome, log, argv)
}

/// A deploy with a `migrations_dir` applies it through Cello and names
/// the migration in the log. Before this step existed the same deploy
/// left the table missing (Cello recorded the declaration but nothing
/// applied it).
#[tokio::test]
async fn tenant_d1_apply_runs_per_binding_and_names_each() {
    let (outcome, log, argv) = run_tenant_migrate_once(
        "apply",
        r#"{"name": "a", "d1_databases": [{"binding": "DB", "database_name": "demo"}]}"#,
        &[("migrations/0001_init.sql", "CREATE TABLE t (id INTEGER);")],
        "",
        "{\"name\":\"0001_init.sql\"}\n",
        None,
    )
    .await;
    outcome.expect("apply succeeds");
    assert!(
        argv.contains("migrations") && argv.contains("apply") && argv.contains("demo"),
        "{}",
        argv
    );
    assert!(
        log.contains("migrate: D1 `demo`: applied \"0001_init.sql\""),
        "{}",
        log
    );
}

/// A failing migration fails the deploy (the caller runs this before
/// activate on a redeploy, so the previous generation keeps serving).
#[tokio::test]
async fn tenant_d1_failing_migration_fails_the_deploy() {
    let (outcome, _, _) = run_tenant_migrate_once(
        "fail",
        r#"{"name": "a", "d1_databases": [{"binding": "DB", "database_name": "demo"}]}"#,
        &[("migrations/0001_init.sql", "BAD SQL")],
        "",
        "",
        Some("near \"BAD\": syntax error"),
    )
    .await;
    let err = outcome.unwrap_err();
    assert!(
        err.contains("demo") && err.contains("migrations failed"),
        "{}",
        err
    );
}

/// A binding with no migration files skips quietly.
#[tokio::test]
async fn tenant_d1_no_files_skips_quietly() {
    let (outcome, log, argv) = run_tenant_migrate_once(
        "empty",
        r#"{"name": "a", "d1_databases": [{"binding": "DB", "database_name": "demo"}]}"#,
        &[],
        "",
        "",
        None,
    )
    .await;
    outcome.expect("empty dir skips");
    assert!(!argv.contains("apply"), "{}", argv);
    assert!(log.contains("migrate: no migrations to run"), "{}", log);
}

/// One cohosted script render for the staged-migrate seam: the proxy
/// stages beside the app, so the invoke pins prove the cohosted
/// scripts ride staged together with the app as `--target`.
static STAGED_PROXY: crate::data::void_cohost::CohostedScript =
    crate::data::void_cohost::CohostedScript {
        name: "test-proxy",
        main: "worker.js",
        sources: &[],
        order: 0,
    };

fn staged_proxy() -> crate::data::void_cohost::RenderedCohost {
    crate::data::void_cohost::RenderedCohost {
        script: &STAGED_PROXY,
        secret_vars: &[],
        config: json!({
            "name": "test-proxy",
            "main": "worker.js",
            "compatibility_date": "2026-09-01",
        }),
        extra_sources: Vec::new(),
        extra_hash_input: Vec::new(),
        declares_containers: false,
        read_root: None,
    }
}

/// The staged-migrate seam: a memory pool, a test app, a pushed tree
/// with one migration, a deploy root, and the fake Cello answering
/// `deploy` plus fixture-driven `invoke`. Every guard cleans up on
/// drop, including on a failing assert.
struct StagedSeam {
    pool: sqlx::SqlitePool,
    cfg: crate::config::Config,
    app: crate::models::App,
    dir: crate::testutil::TempDir,
    src: crate::testutil::TempDir,
    root: crate::testutil::TempDir,
    bin: String,
    list_hash: String,
}

impl StagedSeam {
    async fn spawn(tag: &str) -> Self {
        let pool = crate::db::connect("sqlite::memory:").await.unwrap();
        let dir = crate::testutil::TempDir::new(&format!("noite-staged-{tag}"));
        // A symlink to the committed script, never a fresh file: the
        // cohost seam's rule (ETXTBSY under parallel load).
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fake-cello-cohost.sh");
        std::os::unix::fs::symlink(&fixture, dir.path().join("cello")).unwrap();
        let mut cfg = crate::config::config_for_tests();
        let bin = dir.path().join("cello").to_string_lossy().into_owned();
        cfg.cello_bin = bin.clone();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "staged-mig",
                slug: "staged-mig",
                user_id: "local",
                subdomain: "staged-mig.localhost",
                listen: 30200,
                internal: 30201,
            },
        )
        .await
        .unwrap();
        let src = crate::testutil::TempDir::new(&format!("noite-staged-src-{tag}"));
        std::fs::create_dir_all(src.path().join("db/migrations")).unwrap();
        std::fs::write(
            src.path().join("db/migrations/0001.sql"),
            "CREATE TABLE users (\n  id INTEGER PRIMARY KEY,\n  email TEXT NOT NULL\n);\n",
        )
        .unwrap();
        let root = crate::testutil::TempDir::new(&format!("noite-staged-root-{tag}"));
        std::fs::write(
            root.path().join("wrangler.json"),
            r#"{"name": "test-app", "main": "worker.js"}"#,
        )
        .unwrap();
        let files = crate::data::void_migrate::collect_migrations(
            &crate::data::void_migrate::resolve_migrations_dir(src.path()).unwrap(),
        )
        .unwrap();
        let bundle = crate::data::void_migrate::build_plan_bundle(&files).unwrap();
        Self {
            pool,
            cfg,
            app,
            dir,
            src,
            root,
            bin,
            list_hash: bundle.migration_list_hash,
        }
    }

    /// The `cello` invocation shape the stage and the staged migrate
    /// share: the fake's log and dir ride the env, like the operator
    /// token and bucket credentials ride `CELLO_*` in production.
    fn cello<'x>(
        &'x self,
        env: &'x [(&'x str, &'x str)],
    ) -> crate::data::void_cohost::CelloDeploy<'x> {
        crate::data::void_cohost::CelloDeploy {
            cello_bin: &self.bin,
            env,
            bucket: "s3://noite/fleets/staged-mig",
            endpoint: "http://rustfs:9000",
            region: "us-east-1",
            timeout: std::time::Duration::from_secs(30),
            sourcemap: None,
        }
    }

    /// Write one `--json` invoke fixture: the full result envelope the
    /// fake cats to stdout for the endpoint `name`.
    fn write_invoke(&self, name: &str, status: u16, body: &str) {
        use base64::Engine as _;
        let envelope = serde_json::json!({
            "status": status,
            "headers": {},
            "body": base64::engine::general_purpose::STANDARD.encode(body),
        });
        std::fs::write(
            self.dir.path().join(name),
            serde_json::to_string(&envelope).unwrap(),
        )
        .unwrap();
    }

    fn fail_invoke(&self, name: &str, message: &str) {
        std::fs::write(self.dir.path().join(format!("{name}.fail")), message).unwrap();
    }

    fn write_capabilities(&self) {
        let body = serde_json::json!({
            "protocolVersion": 2,
            "dialect": "sqlite",
            "classifierVersion": crate::data::void_migrate::CLASSIFIER_VERSION,
            "migrationListHash": self.list_hash,
            "destructiveValidation": "passed",
            "endpoints": {"auth": "/auth"},
        });
        self.write_invoke("invoke-capabilities", 200, &body.to_string());
    }

    fn invocations(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("invocations.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The fake's env, owned: the log and dir paths the fake reads, like
    /// the operator token and bucket credentials ride `CELLO_*`.
    fn fake_env(&self) -> (String, String) {
        (
            self.dir
                .path()
                .join("invocations.log")
                .to_string_lossy()
                .into_owned(),
            self.dir.path().to_string_lossy().into_owned(),
        )
    }
}

/// The `activate` invocations among the fake's log lines.
fn staged_activates(calls: &[String]) -> Vec<&String> {
    calls
        .iter()
        .filter(|call| call.starts_with("activate "))
        .collect()
}

/// The staged-migrate sequencing: a failing migrate runs no activate,
/// so the old version keeps serving. The fake stages proxy + app, the
/// capabilities probe negotiates v2, the app endpoint answers `ok:
/// false` — definitive — and the activate never runs.
#[tokio::test]
async fn staged_migrate_failure_runs_no_activate() {
    let seam = StagedSeam::spawn("fail").await;
    seam.write_capabilities();
    seam.write_invoke(
        "invoke-app",
        200,
        r#"{"ok":false,"migrations":[],"error":"boom"}"#,
    );
    let log = seam
        .dir
        .path()
        .join("invocations.log")
        .to_string_lossy()
        .into_owned();
    let dir = seam.dir.path().to_string_lossy().into_owned();
    let env = vec![
        ("FAKE_CELLO_LOG", log.as_str()),
        ("FAKE_CELLO_DIR", dir.as_str()),
    ];
    let cello = seam.cello(&env);
    let target = DeployTarget::Production;
    let app_side = crate::data::void_cohost::FleetApp {
        dir: seam.root.path(),
        cwd: None,
        timeout: std::time::Duration::from_secs(30),
        sourcemap: None,
        read_root: None,
    };
    let staged = crate::data::void_cohost::stage_fleet_in_order(
        &seam.pool,
        &seam.app.id,
        None,
        &cello,
        &[staged_proxy()],
        &app_side,
    )
    .await
    .expect("stage");
    assert_eq!(
        staged.generation,
        vec![
            ("test-proxy".to_string(), "0000000000000001".to_string()),
            ("test-app".to_string(), "0000000000000002".to_string()),
        ]
    );
    let mut progress = Progress {
        pool: &seam.pool,
        app_id: &seam.app.id,
        cancel: None,
        environment_id: None,
        sha: Some("abc123".to_string()),
        id: None,
        step: "migrate",
    };
    let err = migrate_void_app_staged(
        MigrateInputs {
            pool: &seam.pool,
            cfg: &seam.cfg,
            app: &seam.app,
            target: &target,
            src_dir: seam.src.path(),
            deploy_root: seam.root.path(),
            commit_sha: "abc123",
            progress: &mut progress,
        },
        &cello,
        &staged,
    )
    .await
    .expect_err("a failed migrate fails the deploy");
    assert!(
        format!("{err:#}").contains("migration failed: boom"),
        "{err:#}"
    );
    let calls = seam.invocations();
    let app_invoke = calls
        .iter()
        .find(|call| call.contains("--path /__void/migrate/app "))
        .expect("the app endpoint runs through invoke");
    // The invoke pinned the staged generation together, app as target.
    for pinned in [
        "test-proxy=0000000000000001",
        "test-app=0000000000000002",
        "--target test-app",
        "--header-env x-void-internal=NOITE_VOID_PROXY_TOKEN",
        "--json",
        "--bucket s3://noite/fleets/staged-mig",
    ] {
        assert!(app_invoke.contains(pinned), "{app_invoke}");
    }
    assert!(
        staged_activates(&calls).is_empty(),
        "no activate after a failed migrate: {calls:?}"
    );
    // Nothing committed: no cohost hash names staged content.
    let stored = crate::db::get_cohost_hash(&seam.pool, &seam.app.id, None, "test-proxy")
        .await
        .unwrap();
    assert_eq!(stored, None);
}

/// A successful staged migrate activates the staged generation: the
/// same pins the invoke saw, with the app as primary — and the auth
/// migrations run before activation too.
#[tokio::test]
async fn staged_migrate_success_activates_the_staged_generation() {
    let seam = StagedSeam::spawn("ok").await;
    seam.write_capabilities();
    seam.write_invoke(
        "invoke-app",
        200,
        r#"{"ok":true,"migrations":[{"name":"0001.sql","applied":true}]}"#,
    );
    seam.write_invoke("invoke-auth", 200, r#"{"ok":true}"#);
    let log = seam
        .dir
        .path()
        .join("invocations.log")
        .to_string_lossy()
        .into_owned();
    let dir = seam.dir.path().to_string_lossy().into_owned();
    let env = vec![
        ("FAKE_CELLO_LOG", log.as_str()),
        ("FAKE_CELLO_DIR", dir.as_str()),
    ];
    let cello = seam.cello(&env);
    let target = DeployTarget::Production;
    let app_side = crate::data::void_cohost::FleetApp {
        dir: seam.root.path(),
        cwd: None,
        timeout: std::time::Duration::from_secs(30),
        sourcemap: None,
        read_root: None,
    };
    let staged = crate::data::void_cohost::stage_fleet_in_order(
        &seam.pool,
        &seam.app.id,
        None,
        &cello,
        &[staged_proxy()],
        &app_side,
    )
    .await
    .expect("stage");
    let mut progress = Progress {
        pool: &seam.pool,
        app_id: &seam.app.id,
        cancel: None,
        environment_id: None,
        sha: Some("abc123".to_string()),
        id: None,
        step: "migrate",
    };
    migrate_void_app_staged(
        MigrateInputs {
            pool: &seam.pool,
            cfg: &seam.cfg,
            app: &seam.app,
            target: &target,
            src_dir: seam.src.path(),
            deploy_root: seam.root.path(),
            commit_sha: "abc123",
            progress: &mut progress,
        },
        &cello,
        &staged,
    )
    .await
    .expect("staged migrate");
    let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
        .bind(progress.id.clone().unwrap_or_default())
        .fetch_one(&seam.pool)
        .await
        .unwrap();
    assert!(log.contains("migrate: applied 1"), "{log}");
    assert!(log.contains("migrate: auth migrations applied"), "{log}");
    let stats =
        crate::data::void_cohost::activate_staged(&seam.pool, &seam.app.id, None, &cello, staged)
            .await
            .expect("activate");
    assert_eq!(stats.activate_attempts, 1);
    let calls = seam.invocations();
    let activates = staged_activates(&calls);
    assert_eq!(activates.len(), 1, "{calls:?}");
    for pinned in [
        "test-proxy=0000000000000001",
        "test-app=0000000000000002",
        "--primary test-app",
    ] {
        assert!(activates[0].contains(pinned), "{}", activates[0]);
    }
    let stored = crate::db::get_cohost_hash(&seam.pool, &seam.app.id, None, "test-proxy")
        .await
        .unwrap();
    assert!(stored.is_some());
}

/// An activate failure after a successful staged migrate is reported
/// under `deploy`, not the finished `migrate` step: the activate runs
/// through the helper that resumes the deploy step first.
#[tokio::test]
async fn staged_migrate_success_then_failed_activate_reports_deploy() {
    let seam = StagedSeam::spawn("activate-fail").await;
    seam.write_capabilities();
    seam.write_invoke(
        "invoke-app",
        200,
        r#"{"ok":true,"migrations":[{"name":"0001.sql","applied":true}]}"#,
    );
    seam.write_invoke("invoke-auth", 200, r#"{"ok":true}"#);
    let log = seam
        .dir
        .path()
        .join("invocations.log")
        .to_string_lossy()
        .into_owned();
    let dir = seam.dir.path().to_string_lossy().into_owned();
    let env = vec![
        ("FAKE_CELLO_LOG", log.as_str()),
        ("FAKE_CELLO_DIR", dir.as_str()),
    ];
    let cello = seam.cello(&env);
    let target = DeployTarget::Production;
    let app_side = crate::data::void_cohost::FleetApp {
        dir: seam.root.path(),
        cwd: None,
        timeout: std::time::Duration::from_secs(30),
        sourcemap: None,
        read_root: None,
    };
    let staged = crate::data::void_cohost::stage_fleet_in_order(
        &seam.pool,
        &seam.app.id,
        None,
        &cello,
        &[staged_proxy()],
        &app_side,
    )
    .await
    .expect("stage");
    let mut progress = Progress {
        pool: &seam.pool,
        app_id: &seam.app.id,
        cancel: None,
        environment_id: None,
        sha: Some("abc123".to_string()),
        id: None,
        step: "deploy",
    };
    migrate_void_app_staged(
        MigrateInputs {
            pool: &seam.pool,
            cfg: &seam.cfg,
            app: &seam.app,
            target: &target,
            src_dir: seam.src.path(),
            deploy_root: seam.root.path(),
            commit_sha: "abc123",
            progress: &mut progress,
        },
        &cello,
        &staged,
    )
    .await
    .expect("staged migrate");
    assert_eq!(progress.step, "migrate");
    // Fail the activate: the next Cello call, plus one more for the
    // infra retry a loud failure earns.
    let n = seam.invocations().len();
    for i in [n, n + 1] {
        std::fs::write(
            seam.dir.path().join(format!("fail-{i}")),
            "activate blew up",
        )
        .unwrap();
    }
    let err = activate_after_staged_migrate(
        &seam.pool,
        &seam.app,
        &target,
        &cello,
        staged,
        &mut progress,
    )
    .await
    .expect_err("a failed activate fails the deploy");
    progress.fail(&err).await.unwrap();
    let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
        .bind(progress.id.clone().unwrap_or_default())
        .fetch_one(&seam.pool)
        .await
        .unwrap();
    assert!(log.contains("ERROR: deploy failed"), "{log}");
    assert!(!log.contains("migrate failed"), "{log}");
}

/// An unknown staged outcome reconciles: no envelope from the app
/// endpoint reconciles through the attempt endpoint, like the fleet
/// path, and the deploy proceeds to the activate.
#[tokio::test]
async fn staged_migrate_unknown_outcome_reconciles() {
    let seam = StagedSeam::spawn("unknown").await;
    seam.write_capabilities();
    seam.fail_invoke("invoke-app", "invoke blew up");
    seam.write_invoke(
        "invoke-attempt",
        200,
        r#"{"ok":true,"migrations":[{"name":"0001.sql","applied":true}]}"#,
    );
    seam.write_invoke("invoke-auth", 200, r#"{"ok":true}"#);
    let log = seam
        .dir
        .path()
        .join("invocations.log")
        .to_string_lossy()
        .into_owned();
    let dir = seam.dir.path().to_string_lossy().into_owned();
    let env = vec![
        ("FAKE_CELLO_LOG", log.as_str()),
        ("FAKE_CELLO_DIR", dir.as_str()),
    ];
    let cello = seam.cello(&env);
    let target = DeployTarget::Production;
    let app_side = crate::data::void_cohost::FleetApp {
        dir: seam.root.path(),
        cwd: None,
        timeout: std::time::Duration::from_secs(30),
        sourcemap: None,
        read_root: None,
    };
    let staged = crate::data::void_cohost::stage_fleet_in_order(
        &seam.pool,
        &seam.app.id,
        None,
        &cello,
        &[],
        &app_side,
    )
    .await
    .expect("stage");
    let mut progress = Progress {
        pool: &seam.pool,
        app_id: &seam.app.id,
        cancel: None,
        environment_id: None,
        sha: Some("abc123".to_string()),
        id: None,
        step: "migrate",
    };
    migrate_void_app_staged(
        MigrateInputs {
            pool: &seam.pool,
            cfg: &seam.cfg,
            app: &seam.app,
            target: &target,
            src_dir: seam.src.path(),
            deploy_root: seam.root.path(),
            commit_sha: "abc123",
            progress: &mut progress,
        },
        &cello,
        &staged,
    )
    .await
    .expect("reconciled migrate succeeds");
    let calls = seam.invocations();
    let reconciles: Vec<_> = calls
        .iter()
        .filter(|call| call.contains("--path /__void/migrate/app/attempt/"))
        .collect();
    assert_eq!(reconciles.len(), 1, "{calls:?}");
}

/// Stage proxy + app through the fake and run the pre-activation canary,
/// like `deploy_inner` does between stage and activate: the `cello`
/// shape rides `env` (owned by the caller), the proxy token rides the
/// staged client when the seam has one — `None` for a plain worker.
/// Returns the staged generation and the probe outcome.
async fn stage_and_probe<'a>(
    seam: &'a StagedSeam,
    env: &[(&str, &str)],
    token: Option<&str>,
    progress: &mut Progress<'a>,
) -> (crate::data::void_cohost::StagedFleet, anyhow::Result<()>) {
    let cello = seam.cello(env);
    let app_side = crate::data::void_cohost::FleetApp {
        dir: seam.root.path(),
        cwd: None,
        timeout: std::time::Duration::from_secs(30),
        sourcemap: None,
        read_root: None,
    };
    let staged = crate::data::void_cohost::stage_fleet_in_order(
        &seam.pool,
        &seam.app.id,
        None,
        &cello,
        &[staged_proxy()],
        &app_side,
    )
    .await
    .expect("stage");
    let outcome = probe_staged_generation(&seam.cfg, &cello, &staged, token, progress).await;
    (staged, outcome)
}

fn probe_progress<'a>(seam: &'a StagedSeam) -> Progress<'a> {
    Progress {
        pool: &seam.pool,
        app_id: &seam.app.id,
        cancel: None,
        environment_id: None,
        sha: Some("abc123".to_string()),
        id: None,
        step: "deploy",
    }
}

/// The full pre-activation sequence: the staged generation answers the
/// canary, so the deploy activates the staged pins with the app as
/// primary. The probe rides `cello invoke` with the staged pins,
/// `--target` the app, `HEAD` and the configured path; the proxy token
/// travels in the environment, never argv.
#[tokio::test]
async fn staged_probe_200_then_activate_serves_the_staged_generation() {
    let seam = StagedSeam::spawn("probe-ok").await;
    seam.write_invoke("invoke-probe", 200, "");
    let (log, dir) = seam.fake_env();
    let env = vec![
        ("FAKE_CELLO_LOG", log.as_str()),
        ("FAKE_CELLO_DIR", dir.as_str()),
    ];
    let mut progress = probe_progress(&seam);
    let (staged, outcome) = stage_and_probe(&seam, &env, Some("proxy-secret"), &mut progress).await;
    outcome.expect("a 200 probe passes");
    let calls = seam.invocations();
    let probe = calls
        .iter()
        .find(|call| call.contains("--method HEAD"))
        .expect("the probe runs through invoke");
    for pinned in [
        "test-proxy=0000000000000001",
        "test-app=0000000000000002",
        "--target test-app",
        "--path / ",
        "--header-env x-void-internal=NOITE_VOID_PROXY_TOKEN",
        "--json",
        "--bucket s3://noite/fleets/staged-mig",
    ] {
        assert!(probe.contains(pinned), "{probe}");
    }
    assert!(
        !probe.contains("proxy-secret"),
        "no secret on argv: {probe}"
    );
    let token_log =
        std::fs::read_to_string(seam.dir.path().join("invoke-token.log")).unwrap_or_default();
    assert!(
        token_log.lines().any(|line| line == "proxy-secret"),
        "the proxy token rides the environment: {token_log:?}"
    );
    let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
        .bind(progress.id.clone().unwrap_or_default())
        .fetch_one(&seam.pool)
        .await
        .unwrap();
    assert!(
        log.contains("probe: staged generation answered HEAD / with 200"),
        "{log}"
    );
    let cello = seam.cello(&env);
    let stats =
        crate::data::void_cohost::activate_staged(&seam.pool, &seam.app.id, None, &cello, staged)
            .await
            .expect("activate");
    assert_eq!(stats.activate_attempts, 1);
    let calls = seam.invocations();
    let activates = staged_activates(&calls);
    assert_eq!(activates.len(), 1, "{calls:?}");
    for pinned in [
        "test-proxy=0000000000000001",
        "test-app=0000000000000002",
        "--primary test-app",
    ] {
        assert!(activates[0].contains(pinned), "{}", activates[0]);
    }
}

/// A 500 probe fails the deploy with nothing activated, so the previous
/// generation keeps serving. A plain worker has no proxy token, so none
/// rides along — the probe still runs.
#[tokio::test]
async fn staged_probe_500_runs_no_activate() {
    let seam = StagedSeam::spawn("probe-500").await;
    seam.write_invoke("invoke-probe", 500, "broken");
    let (log, dir) = seam.fake_env();
    let env = vec![
        ("FAKE_CELLO_LOG", log.as_str()),
        ("FAKE_CELLO_DIR", dir.as_str()),
    ];
    let mut progress = probe_progress(&seam);
    let (_staged, outcome) = stage_and_probe(&seam, &env, None, &mut progress).await;
    let err = outcome.expect_err("a 500 probe fails the deploy");
    let detail = format!("{err:#}");
    assert!(detail.contains("failed its probe (HTTP 500)"), "{detail}");
    assert!(
        detail.contains("previous version still serving"),
        "{detail}"
    );
    let calls = seam.invocations();
    assert!(
        calls.iter().any(|call| call.contains("--method HEAD")),
        "the probe ran: {calls:?}"
    );
    assert!(
        staged_activates(&calls).is_empty(),
        "no activate after a failed probe: {calls:?}"
    );
}

/// A probe the staged generation never answers fails closed: no
/// activate, so the previous generation keeps serving.
#[tokio::test]
async fn staged_probe_transport_failure_runs_no_activate() {
    let seam = StagedSeam::spawn("probe-transport").await;
    seam.fail_invoke("invoke-probe", "invoke blew up");
    let (log, dir) = seam.fake_env();
    let env = vec![
        ("FAKE_CELLO_LOG", log.as_str()),
        ("FAKE_CELLO_DIR", dir.as_str()),
    ];
    let mut progress = probe_progress(&seam);
    let (_staged, outcome) = stage_and_probe(&seam, &env, None, &mut progress).await;
    let err = outcome.expect_err("a missing probe answer fails the deploy");
    let detail = format!("{err:#}");
    assert!(detail.contains("transport failure"), "{detail}");
    assert!(
        detail.contains("previous version still serving"),
        "{detail}"
    );
    let calls = seam.invocations();
    assert!(
        staged_activates(&calls).is_empty(),
        "no activate after a failed probe: {calls:?}"
    );
}

/// A first deploy (no node lease yet) cannot run `cello invoke`: the
/// probe skips and the deploy activates, because no old version is
/// serving to protect.
#[tokio::test]
async fn staged_probe_without_a_live_fleet_activates() {
    let seam = StagedSeam::spawn("probe-no-fleet").await;
    seam.fail_invoke(
        "invoke-probe",
        "no node leases in the bucket; cello invoke needs a running fleet",
    );
    let (log, dir) = seam.fake_env();
    let env = vec![
        ("FAKE_CELLO_LOG", log.as_str()),
        ("FAKE_CELLO_DIR", dir.as_str()),
    ];
    let mut progress = probe_progress(&seam);
    let (staged, outcome) = stage_and_probe(&seam, &env, None, &mut progress).await;
    outcome.expect("no live fleet skips the probe");
    let cello = seam.cello(&env);
    let stats =
        crate::data::void_cohost::activate_staged(&seam.pool, &seam.app.id, None, &cello, staged)
            .await
            .expect("activate");
    assert_eq!(stats.activate_attempts, 1);
    let calls = seam.invocations();
    assert!(
        staged_activates(&calls).len() == 1,
        "no-fleet probe still activates: {calls:?}"
    );
}

/// An empty probe path disables the canary: no invoke runs, and the
/// deploy activates unprobed, as before.
#[tokio::test]
async fn staged_probe_disabled_runs_no_probe_call() {
    let mut seam = StagedSeam::spawn("probe-disabled").await;
    seam.cfg.deploy_probe_path = String::new();
    let (log, dir) = seam.fake_env();
    let env = vec![
        ("FAKE_CELLO_LOG", log.as_str()),
        ("FAKE_CELLO_DIR", dir.as_str()),
    ];
    let mut progress = probe_progress(&seam);
    let (staged, outcome) = stage_and_probe(&seam, &env, None, &mut progress).await;
    outcome.expect("a disabled probe passes");
    let calls = seam.invocations();
    assert!(
        !calls.iter().any(|call| call.contains("--method HEAD")),
        "no probe call when disabled: {calls:?}"
    );
    let cello = seam.cello(&env);
    let stats =
        crate::data::void_cohost::activate_staged(&seam.pool, &seam.app.id, None, &cello, staged)
            .await
            .expect("activate");
    assert_eq!(stats.activate_attempts, 1);
}

/// Worker warnings land as one write: the first twenty lines plus a
/// count covering the rest and the entries the array cap dropped — never
/// one sqlite write per warning.
#[tokio::test]
async fn migrate_warnings_log_first_twenty_plus_a_count() {
    let pool = crate::db::connect("sqlite::memory:").await.unwrap();
    let cfg = crate::config::config_for_tests();
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "migwarn",
            slug: "migwarn",
            user_id: "local",
            subdomain: "migwarn.localhost",
            listen: 30100,
            internal: 30101,
        },
    )
    .await
    .unwrap();
    let mut progress = Progress {
        pool: &pool,
        app_id: &app.id,
        cancel: None,
        environment_id: None,
        sha: Some("abc123".to_string()),
        id: None,
        step: "migrate",
    };
    let response = crate::data::void_migrate::MigrateResponse {
        ok: true,
        attempt_id: None,
        migrations: Vec::new(),
        confirmed_applied: Vec::new(),
        confirmed_skipped: Vec::new(),
        stability: None,
        warnings: (0..25).map(|i| format!("warning {}", i)).collect(),
        error: None,
        warnings_dropped: 100,
        migrations_dropped: 0,
    };
    log_migrate_warnings(&mut progress, &response)
        .await
        .expect("log warnings");
    let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
        .bind(progress.id.clone().unwrap_or_default())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(log.contains("migrate: warning: warning 0\n"), "{}", log);
    assert!(log.contains("migrate: warning: warning 19\n"), "{}", log);
    assert!(!log.contains("warning 20"), "{}", log);
    assert!(
        log.contains("migrate: ...and 105 more warnings\n"),
        "{}",
        log
    );
}

/// Outcome name lists show the first twenty with a count, and stay one
/// line: quoting flattens U+2028 instead of passing it through.
#[test]
fn quoted_caps_names_and_flattens_separators() {
    let names: Vec<String> = (0..25).map(|i| format!("{:04}.sql", i)).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let out = quoted(&refs);
    assert!(out.contains("\"0019.sql\""), "{}", out);
    assert!(!out.contains("0020.sql"), "{}", out);
    assert!(out.contains("...and 5 more"), "{}", out);
    let sneaky = quoted(&["a\u{2028}b.sql"]);
    assert!(!sneaky.contains('\u{2028}'), "{:?}", sneaky);
    assert_eq!(sneaky.lines().count(), 1);
}

/// A run the operator stopped records `cancelled`, not `failed`: the row
/// says who ended it, its own error names the stop, and the target's chip
/// is `failed` (nothing is building for it, the previous release keeps
/// serving).
#[tokio::test]
async fn a_stopped_run_closes_its_row_as_cancelled() {
    let pool = crate::db::connect("sqlite::memory:")
        .await
        .expect("memory db");
    let cfg = crate::config::config_for_tests();
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "stopped",
            slug: "stopped",
            user_id: "local",
            subdomain: "stopped.localhost",
            listen: 30110,
            internal: 30111,
        },
    )
    .await
    .expect("seed app");
    let row = crate::db::upsert_deploy(
        &pool,
        None,
        &app.id,
        None,
        DeployStatus::Building,
        Some("abc123"),
        "▸ build: bun run build\n",
    )
    .await
    .expect("deploy row");
    let token = crate::deploy::cancel::CANCELS.register(&row.id);
    assert_eq!(
        crate::deploy::cancel::CANCELS.cancel(&row.id),
        crate::deploy::cancel::CancelOutcome::Signalled
    );

    let mut progress = Progress {
        cancel: Some(token),
        environment_id: None,
        id: Some(row.id.clone()),
        pool: &pool,
        app_id: &app.id,
        sha: Some("abc123".into()),
        step: "build",
    };
    progress
        .fail(&anyhow::anyhow!(crate::deploy::cancel::CANCELLED))
        .await
        .expect("record the stop");

    let closed = crate::db::get_deploy(&pool, &app.id, &row.id)
        .await
        .expect("read deploy")
        .expect("deploy row");
    assert_eq!(closed.status, DeployStatus::Cancelled);
    assert_eq!(
        closed.error.as_deref(),
        Some(crate::deploy::cancel::CANCELLED)
    );
    assert!(
        closed.updated_at >= closed.created_at,
        "the cancel is the row's last write"
    );
    assert!(
        closed.log.contains("ERROR: cancelled by the operator"),
        "{}",
        closed.log
    );
    let stopped = crate::db::get_app(&pool, &app.id)
        .await
        .expect("read app")
        .expect("app row");
    assert_eq!(stopped.status, crate::models::AppStatus::Failed);
    assert_eq!(
        stopped.last_error, None,
        "the stop is the deploy row's error, not the app's last error"
    );
    crate::deploy::cancel::CANCELS.release(&row.id);
}

// --- live staging / migration safety (§3.2, gate 2) --------------------------

/// The pending detectors see the files the migrate steps would apply: a
/// Void `db/migrations` tree and a tenant `migrations_dir` each flip the
/// gate, while a missing or empty dir leaves it clear. The first-deploy
/// and parked fail-closed paths below key on exactly this.
#[tokio::test]
async fn pending_detectors_find_the_files_the_migrate_steps_would_apply() {
    let src = crate::testutil::TempDir::new("noite-pending-void");
    assert!(
        !has_pending_void_migrations(src.path()).await.unwrap(),
        "a tree without db/migrations has nothing pending"
    );
    std::fs::create_dir_all(src.path().join("db/migrations")).unwrap();
    std::fs::write(
        src.path().join("db/migrations/seed.sql"),
        "INSERT INTO t VALUES (1);",
    )
    .unwrap();
    assert!(
        !has_pending_void_migrations(src.path()).await.unwrap(),
        "seed.sql is not a migration (Void collect rule)"
    );
    std::fs::write(
        src.path().join("db/migrations/0001.sql"),
        "CREATE TABLE users (id INTEGER PRIMARY KEY);",
    )
    .unwrap();
    assert!(has_pending_void_migrations(src.path()).await.unwrap());

    let root = crate::testutil::TempDir::new("noite-pending-tenant");
    std::fs::write(
        root.path().join("wrangler.json"),
        r#"{"d1_databases": [{"binding": "DB", "database_name": "demo"}]}"#,
    )
    .unwrap();
    assert!(
        !has_pending_tenant_migrations(root.path()).await.unwrap(),
        "a binding without a migrations dir has nothing pending"
    );
    std::fs::create_dir_all(root.path().join("migrations")).unwrap();
    assert!(
        !has_pending_tenant_migrations(root.path()).await.unwrap(),
        "an empty migrations dir has nothing pending"
    );
    std::fs::write(
        root.path().join("migrations/0001_init.sql"),
        "CREATE TABLE t (id INTEGER);",
    )
    .unwrap();
    assert!(has_pending_tenant_migrations(root.path()).await.unwrap());
}

/// The unreachable-staged gate fails closed with pending files and falls
/// back with an empty tree: a first deploy or a parked fleet that cannot
/// boot never activates the new code on the old schema, while a
/// migration-free tree still activates and migrates after, as before.
#[tokio::test]
async fn unreachable_staged_migrate_with_pending_files_refuses_activate() {
    let pool = crate::db::connect("sqlite::memory:").await.unwrap();
    let cfg = crate::config::config_for_tests();
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "staged-gate",
            slug: "staged-gate",
            user_id: "local",
            subdomain: "staged-gate.localhost",
            listen: 30400,
            internal: 30401,
        },
    )
    .await
    .unwrap();
    let mut progress = Progress {
        pool: &pool,
        app_id: &app.id,
        cancel: None,
        environment_id: None,
        sha: Some("abc123".to_string()),
        id: None,
        step: "deploy",
    };
    let err = refuse_staged_unavailable(
        &mut progress,
        true,
        &anyhow::anyhow!("no node leases in the bucket"),
    )
    .await
    .expect_err("pending files refuse the activate");
    assert!(
        format!("{err:#}").contains("refusing to activate with pending migrations"),
        "{err:#}"
    );
    refuse_staged_unavailable(
        &mut progress,
        false,
        &anyhow::anyhow!("no node leases in the bucket"),
    )
    .await
    .expect("an empty tree falls back to post-activation");
    let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
        .bind(progress.id.clone().unwrap_or_default())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(log.contains("migrating after activation"), "{log}");
}

/// Snapshot keys land under the deploy's snapshot dir with the database
/// name flattened into a file: tenant-controlled `/` and `..` cannot
/// escape the dir, and an empty name still names a file.
#[test]
fn snapshot_keys_are_scoped_and_safe() {
    assert_eq!(
        snapshot_object_key("blog", "dep1", "demo"),
        "fleets/blog/snapshots/pre-dep1/demo.sql"
    );
    assert_eq!(
        snapshot_object_key("blog", "dep1", "../../evil"),
        "fleets/blog/snapshots/pre-dep1/.._.._evil.sql"
    );
    assert_eq!(sanitize_snapshot_name(""), "_");
    assert_eq!(sanitize_snapshot_name("demo-2.0_x"), "demo-2.0_x");
}

/// Retention keeps the newest snapshots and prunes the rest: seven
/// `pre-<id>` dirs under the bound of five prune exactly the two oldest
/// by mtime, while foreign keys and unparseable listings prune nothing.
#[test]
fn snapshot_retention_prunes_oldest_beyond_keep() {
    let mut contents = Vec::new();
    for day in 1..=7 {
        contents.push(serde_json::json!({
            "Key": format!("fleets/blog/snapshots/pre-d{day}/demo.sql"),
            "LastModified": format!("2026-12-{day:02}T00:00:00.000Z"),
            "Size": 10,
            "ETag": "\"x\"",
        }));
    }
    contents.push(serde_json::json!({
        "Key": "fleets/blog/snapshots/manual/demo.sql",
        "LastModified": "2020-01-01T00:00:00.000Z",
        "Size": 10,
        "ETag": "\"x\"",
    }));
    let listing = serde_json::json!({ "Contents": contents }).to_string();
    assert_eq!(
        pre_migration_snapshot_dirs_to_prune(
            &listing,
            "fleets/blog/snapshots/",
            PRE_MIGRATION_SNAPSHOT_KEEP
        ),
        vec![
            "fleets/blog/snapshots/pre-d2/".to_string(),
            "fleets/blog/snapshots/pre-d1/".to_string(),
        ]
    );
    assert!(pre_migration_snapshot_dirs_to_prune(
        "not json",
        "fleets/blog/snapshots/",
        PRE_MIGRATION_SNAPSHOT_KEEP
    )
    .is_empty());
}
/// The staged-delivery decision table: a worker live version binding
/// every migrating database stages; a static/asset-only live version —
/// or a live worker that never bound a migrating database — diverts
/// (hold the route across activate→reload→migrate→publish, restore the
/// old pins on failure); a missing or unreadable live config refuses
/// with an actionable message, never a blind activation.
#[test]
fn staged_delivery_decides_divert_or_refusal() {
    let dbs = vec!["appdb".to_string()];
    // No recorded live config: refuse, naming the remediation.
    let StagedDelivery::Refuse(reason) = decide_staged_delivery(None, &dbs) else {
        panic!("missing live config must refuse");
    };
    assert!(reason.contains("no recorded live config"), "{reason}");
    assert!(reason.contains("no pending migrations"), "{reason}");
    // Static/asset-only live version (no `main`): divert.
    assert_eq!(
        decide_staged_delivery(Some(r#"{"name":"a"}"#), &dbs),
        StagedDelivery::DivertStatic
    );
    // A worker live version that never bound the database: divert like
    // the static case, carrying the missing databases for the log line.
    assert_eq!(
        decide_staged_delivery(
            Some(
                r#"{"name":"a","main":"w.js","d1_databases":[{"binding":"DB","database_name":"other"}]}"#,
            ),
            &dbs
        ),
        StagedDelivery::DivertUnbound(vec!["appdb".to_string()])
    );
    // A worker live version binding one of two migrating databases:
    // divert, carrying only the missing one for the log line.
    assert_eq!(
        decide_staged_delivery(
            Some(
                r#"{"name":"a","main":"w.js","d1_databases":[{"binding":"DB","database_name":"appdb"}]}"#,
            ),
            &["appdb".to_string(), "newdb".to_string()],
        ),
        StagedDelivery::DivertUnbound(vec!["newdb".to_string()])
    );
    // A worker live version binding the same database: staged runs.
    assert_eq!(
        decide_staged_delivery(
            Some(
                r#"{"name":"a","main":"w.js","d1_databases":[{"binding":"DB","database_name":"appdb"}]}"#
            ),
            &dbs
        ),
        StagedDelivery::Staged
    );
    // Nothing to migrate: the staged delivery is a no-op whatever live is.
    assert_eq!(
        decide_staged_delivery(Some(r#"{"name":"a"}"#), &[]),
        StagedDelivery::Staged
    );
    assert_eq!(decide_staged_delivery(None, &[]), StagedDelivery::Staged);
    // An unreadable live config refuses, like a missing one.
    let StagedDelivery::Refuse(reason) = decide_staged_delivery(Some("not json"), &dbs) else {
        panic!("unparsable live config must refuse");
    };
    assert!(reason.contains("does not parse"), "{reason}");
}
/// N3: a failed divert restores the old pins without touching the
/// recorded config (the new config lands only after a successful
/// post-reload migrate), so a retry with the same pending migrations
/// decides the divert path again — never `Staged` (which would invoke
/// against a live node that never bound the database).
#[test]
fn a_failed_divert_retries_on_the_divert_path() {
    let dbs = vec!["appdb".to_string()];
    // Worker live, still missing the database: divert again.
    assert_eq!(
        decide_staged_delivery(
            Some(
                r#"{"name":"a","main":"w.js","d1_databases":[{"binding":"DB","database_name":"other"}]}"#,
            ),
            &dbs
        ),
        StagedDelivery::DivertUnbound(vec!["appdb".to_string()])
    );
    // Static live: divert again.
    assert_eq!(
        decide_staged_delivery(Some(r#"{"name":"a"}"#), &dbs),
        StagedDelivery::DivertStatic
    );
}
/// Dead-lock recovery reclaims only a holder that is provably dead: a
/// known runner-driven id, a closed deployment, the lock row still
/// naming it, and a stale lock. Any other combination keeps the lock.
#[test]
fn dead_lock_recovery_needs_every_guard() {
    assert!(dead_lock_reclaimable(true, true, true, true));
    assert!(!dead_lock_reclaimable(false, true, true, true));
    assert!(!dead_lock_reclaimable(true, false, true, true));
    assert!(!dead_lock_reclaimable(true, true, false, true));
    assert!(!dead_lock_reclaimable(true, true, true, false));
    // Holder ids interpolate into SQL: only `migatt_` alphanumerics.
    assert!(migration_holder_id_valid("migatt_abc123XYZ_9"));
    assert!(!migration_holder_id_valid("migatt_"));
    assert!(!migration_holder_id_valid("other_abc"));
    assert!(!migration_holder_id_valid("migatt_a-b"));
    assert!(!migration_holder_id_valid("migatt_a'; DROP TABLE x; --"));
    // Staleness is 30 minutes past any live run; garbage fails closed.
    let now_ms = chrono::DateTime::parse_from_rfc3339("2026-06-01T00:00:00.000Z")
        .expect("now")
        .timestamp_millis();
    assert!(migration_lock_stale("2020-01-01T00:00:00.000Z", now_ms));
    assert!(!migration_lock_stale("2026-06-01T00:00:00.000Z", now_ms));
    assert!(!migration_lock_stale("not a timestamp", now_ms));
}
/// `d1_first_row` reads every `cello d1 execute --json` row shape: the
/// bare object the CLI returns for a single-row `SELECT` (the shape a
/// planted stale lock answered live while the old code vetoed on it),
/// plus the bare-array and `{results}` envelopes. Scalars and empty
/// arrays are no row, so a lock read that answers one keeps the lock.
#[test]
fn d1_first_row_reads_the_cli_row_shapes() {
    // Observed live from the lock read: a bare row object.
    let bare: serde_json::Value = serde_json::from_str(
        r#"{"acquired_at":"2026-12-07T03:00:00.000Z","attempt_id":"migatt_30zs90p1wcm1"}"#,
    )
    .expect("bare row parses");
    let row = d1_first_row(&bare).expect("bare object is the row");
    assert_eq!(
        row.get("attempt_id").and_then(|v| v.as_str()),
        Some("migatt_30zs90p1wcm1")
    );
    // Bare array: the first object wins, an empty one is no row.
    let array: serde_json::Value =
        serde_json::from_str(r#"[{"attempt_id":"migatt_aaa"},{"attempt_id":"migatt_bbb"}]"#)
            .expect("array parses");
    assert_eq!(
        d1_first_row(&array)
            .expect("array row")
            .get("attempt_id")
            .and_then(|v| v.as_str()),
        Some("migatt_aaa")
    );
    assert!(
        d1_first_row(&serde_json::Value::Array(vec![])).is_none(),
        "empty array is no row"
    );
    // `{results}` envelope.
    let enveloped: serde_json::Value =
        serde_json::from_str(r#"{"results":[{"attempt_id":"migatt_ccc"}],"success":true}"#)
            .expect("envelope parses");
    assert_eq!(
        d1_first_row(&enveloped)
            .expect("envelope row")
            .get("attempt_id")
            .and_then(|v| v.as_str()),
        Some("migatt_ccc")
    );
    // Scalars are no row.
    assert!(d1_first_row(&serde_json::Value::Null).is_none());
    assert!(d1_first_row(&serde_json::json!(42)).is_none());
}

/// The closed check: a live token vetoes, an in-flight legacy row
/// vetoes, a terminal row (or no row and no token) frees the lock.
#[tokio::test]
async fn dead_lock_recovery_vetoes_live_deployments() {
    let pool = crate::db::connect("sqlite::memory:")
        .await
        .expect("memory db");
    let cfg = crate::config::config_for_tests();
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "deadlock",
            slug: "deadlock",
            user_id: "local",
            subdomain: "deadlock.localhost",
            listen: 30120,
            internal: 30121,
        },
    )
    .await
    .expect("seed app");
    // Unknown key with no token: closed (nothing could own it).
    assert!(migration_deployment_closed(&pool, &app.id, "missing").await);
    let row = crate::db::upsert_deploy(
        &pool,
        None,
        &app.id,
        None,
        DeployStatus::Building,
        Some("abc123"),
        "▸ build\n",
    )
    .await
    .expect("deploy row");
    // In-flight legacy row: not closed.
    assert!(!migration_deployment_closed(&pool, &app.id, &row.id).await);
    // A live token vetoes even a terminal row.
    let token = crate::deploy::cancel::CANCELS.register(&row.id);
    let _ = token;
    crate::db::upsert_deploy(
        &pool,
        Some(&row.id),
        &app.id,
        None,
        DeployStatus::Failed,
        Some("abc123"),
        "ERROR: boom\n",
    )
    .await
    .expect("close row");
    assert!(!migration_deployment_closed(&pool, &app.id, &row.id).await);
    crate::deploy::cancel::CANCELS.release(&row.id);
    // Terminal row, no token: closed.
    assert!(migration_deployment_closed(&pool, &app.id, &row.id).await);
}

/// `cello versions --json` parsing: `current` rows become the restore
/// pins, the lease's `serving.script_name` the primary — the static
/// row shape (no proxy, no lease script ambiguity) included.
#[test]
fn serving_pins_parse_current_rows_and_lease_primary() {
    // Worker live: app plus proxy pins, lease names the app.
    let (pins, primary) = parse_serving_pins(
            concat!(
                "{\"current\":true,\"script\":\"expe2\",\"version\":\"04d5ab42fa69d1a5\"}\n",
                "{\"current\":false,\"script\":\"expe2\",\"version\":\"374b738cf0dda5ef\"}\n",
                "{\"current\":true,\"script\":\"noite-void-proxy\",\"version\":\"e003e59b0492bb98\"}\n",
                "{\"live\":true,\"node\":\"node_x\",\"serving\":{\"components\":{},\"prefix\":\"p\",\"script_name\":\"expe2\",\"version\":\"04d5ab42fa69d1a5\"},\"stale\":false}\n",
            ),
            "expe2",
        )
        .expect("worker versions parse");
    assert_eq!(
        pins,
        vec![
            ("expe2".to_string(), "04d5ab42fa69d1a5".to_string()),
            (
                "noite-void-proxy".to_string(),
                "e003e59b0492bb98".to_string()
            ),
        ]
    );
    assert_eq!(primary, "expe2");
    // Static live: one current row, lease names it.
    let (pins, primary) = parse_serving_pins(
            concat!(
                "{\"current\":true,\"script\":\"expstatic\",\"version\":\"6272102d8ff2a1f2\"}\n",
                "{\"live\":true,\"node\":\"node_y\",\"serving\":{\"script_name\":\"expstatic\"},\"stale\":false}\n",
            ),
            "exp1",
        )
        .expect("static versions parse");
    assert_eq!(
        pins,
        vec![("expstatic".to_string(), "6272102d8ff2a1f2".to_string())]
    );
    assert_eq!(primary, "expstatic");
    // No lease: the staged primary wins when it names a serving script.
    let (pins, primary) = parse_serving_pins(
        "{\"current\":true,\"script\":\"app\",\"version\":\"aaaaaaaaaaaaaaaa\"}\n",
        "app",
    )
    .expect("leaseless versions parse");
    assert_eq!(pins.len(), 1);
    assert_eq!(primary, "app");
    // No serving version at all: bail rather than divert unrestorable.
    assert!(parse_serving_pins("{\"live\":true,\"node\":\"node_z\"}\n", "app").is_err());
    // Ambiguous primary (two scripts, no lease, staged names neither):
    // bail rather than reactivate the wrong pointer.
    assert!(parse_serving_pins(
        concat!(
            "{\"current\":true,\"script\":\"a\",\"version\":\"aaaaaaaaaaaaaaaa\"}\n",
            "{\"current\":true,\"script\":\"b\",\"version\":\"bbbbbbbbbbbbbbbb\"}\n",
        ),
        "other",
    )
    .is_err());
}

/// The abort plan pins the restore order: reactivate before reload (so
/// the reload runs the restored generation), release before push (so
/// the push republishes the restored route). Nothing activated yet
/// (capture/activate failure) restores with unhold + push only.
#[test]
fn divert_restore_plan_orders_reactivate_reload_release_push() {
    assert_eq!(
        divert_restore_plan(true),
        vec![
            DivertRestoreStep::ReactivateOldPins,
            DivertRestoreStep::ReloadFleet,
            DivertRestoreStep::ReleaseHold,
            DivertRestoreStep::PushRoutes,
        ]
    );
    assert_eq!(
        divert_restore_plan(false),
        vec![
            DivertRestoreStep::ReleaseHold,
            DivertRestoreStep::PushRoutes
        ]
    );
}
/// R1: a failed reactivate fails the abort closed — no later step runs
/// (reloading would load the unmigrated generation, releasing + pushing
/// would serve it), so the memory hold and the persisted row stay until
/// a redeploy or a restart. Any other failure still runs the rest, so a
/// failed push never strands the hold.
#[test]
fn abort_skips_everything_after_a_failed_reactivate() {
    for step in [
        DivertRestoreStep::ReactivateOldPins,
        DivertRestoreStep::ReloadFleet,
        DivertRestoreStep::ReleaseHold,
        DivertRestoreStep::PushRoutes,
    ] {
        assert!(
            abort_step_runs(false, step),
            "{step:?} runs when nothing failed"
        );
    }
    assert!(abort_step_runs(true, DivertRestoreStep::ReactivateOldPins));
    for step in [
        DivertRestoreStep::ReloadFleet,
        DivertRestoreStep::ReleaseHold,
        DivertRestoreStep::PushRoutes,
    ] {
        assert!(
            !abort_step_runs(true, step),
            "{step:?} must not run after a failed reactivate"
        );
    }
}

/// The snapshot export reads the tenant's own D1 through the same
/// bucket/endpoint/region invocation shape as the migrate apply: the
/// fake's argv carries `d1 export`, the database, `--output` and the
/// fleet flags, and the dump lands at the output path.
#[tokio::test]
async fn d1_export_invocation_writes_the_dump_through_cello() {
    let mut cfg = crate::config::config_for_tests();
    let dir = crate::testutil::TempDir::new("noite-snap-export");
    let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/fake-cello-tenant-d1.sh");
    std::os::unix::fs::symlink(&fixture, dir.path().join("cello")).unwrap();
    cfg.cello_bin = dir.path().join("cello").to_string_lossy().into_owned();
    let base = std::env::temp_dir().join(format!("noite-snap-exp-{}", crate::models::new_id()));
    let root = base.join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("wrangler.json"), r#"{"name": "a"}"#).unwrap();
    let log_path = dir.path().join("argv.log");
    let _ = std::fs::write(&log_path, "");
    let log_env = log_path.to_string_lossy().into_owned();
    let dir_env = dir.path().to_string_lossy().into_owned();
    let export_sql = dir.path().join("dump.sql");
    std::fs::write(&export_sql, "CREATE TABLE t (id INTEGER);\n").unwrap();
    let export_env = export_sql.to_string_lossy().into_owned();
    let env: Vec<(&str, &str)> = vec![
        ("FAKE_CELLO_LOG", log_env.as_str()),
        ("FAKE_CELLO_DIR", dir_env.as_str()),
        ("FAKE_CELLO_EXPORT_SQL", export_env.as_str()),
    ];
    let cello = crate::data::void_cohost::CelloDeploy {
        cello_bin: cfg.cello_bin.as_str(),
        env: &env,
        bucket: "s3://noite/fleets/snap-export",
        endpoint: "http://rustfs:9000",
        region: "us-east-1",
        timeout: std::time::Duration::from_secs(30),
        sourcemap: None,
    };
    let binding = crate::data::tenant_d1::TenantD1Binding {
        database_name: "demo".to_string(),
        migrations_dir: "migrations".to_string(),
        migrations_table: "d1_migrations".to_string(),
    };
    let out = base.join("demo.sql");
    export_d1_database(&cello, &env, &root, &binding, &out)
        .await
        .expect("export writes the dump");
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "CREATE TABLE t (id INTEGER);\n"
    );
    let argv = std::fs::read_to_string(&log_path).unwrap_or_default();
    for pinned in [
        "d1 export demo",
        "--output",
        "--bucket s3://noite/fleets/snap-export",
        "--endpoint",
        "--region",
    ] {
        assert!(argv.contains(pinned), "{argv}");
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// One production snapshot run against the fake Cello plus the shared
/// stateful S3 stub: PUTs land in the stub's object map, listings render
/// them back. Returns the outcome, the deploy log, the stub's PUT keys
/// and the fake's argv. `export_fail` breaks the dump, `execute_fail`
/// hides the database (a first deploy with nothing to snapshot yet).
async fn run_snapshot_once(
    tag: &str,
    export_fail: bool,
    execute_fail: bool,
    preview: bool,
) -> (Result<(), String>, String, Vec<String>, String) {
    let pool = crate::db::connect("sqlite::memory:").await.unwrap();
    let mut cfg = crate::config::config_for_tests();
    let (endpoint, objects) = crate::testutil::spawn_stateful_s3_stub().await;
    cfg.s3_endpoint = endpoint;
    let dir = crate::testutil::TempDir::new(&format!("noite-snap-{tag}"));
    let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/fake-cello-tenant-d1.sh");
    std::os::unix::fs::symlink(&fixture, dir.path().join("cello")).unwrap();
    cfg.cello_bin = dir.path().join("cello").to_string_lossy().into_owned();
    if export_fail {
        std::fs::write(dir.path().join("export.fail"), "export blew up").unwrap();
    }
    if execute_fail {
        std::fs::write(dir.path().join("execute.fail"), "no such database").unwrap();
    }
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "snaptest",
            slug: "snaptest",
            user_id: "local",
            subdomain: "snaptest.localhost",
            listen: 30420,
            internal: 30421,
        },
    )
    .await
    .unwrap();
    let target = if preview {
        let env = crate::db::create_environment(
            &pool,
            &cfg,
            crate::db::NewEnvironment {
                app_id: &app.id,
                slug: &app.slug,
                label: "preview",
                kind: crate::models::EnvironmentKind::Branch,
                git_ref: "refs/heads/feature",
                created_by: "local",
                listen: 30422,
                internal: 30423,
            },
        )
        .await
        .unwrap();
        DeployTarget::Environment(Box::new(env))
    } else {
        DeployTarget::Production
    };
    let base =
        std::env::temp_dir().join(format!("noite-snap-run-{tag}-{}", crate::models::new_id()));
    let root = base.join("root");
    std::fs::create_dir_all(root.join("migrations")).unwrap();
    std::fs::write(
        root.join("wrangler.json"),
        r#"{"d1_databases": [{"binding": "DB", "database_name": "demo"}]}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("migrations/0001_init.sql"),
        "CREATE TABLE t (id INTEGER);",
    )
    .unwrap();
    let log_path = dir.path().join("argv.log");
    let _ = std::fs::write(&log_path, "");
    let log_env = log_path.to_string_lossy().into_owned();
    let dir_env = dir.path().to_string_lossy().into_owned();
    let env: Vec<(&str, &str)> = vec![
        ("FAKE_CELLO_LOG", log_env.as_str()),
        ("FAKE_CELLO_DIR", dir_env.as_str()),
    ];
    let cello = crate::data::void_cohost::CelloDeploy {
        cello_bin: cfg.cello_bin.as_str(),
        env: &env,
        bucket: "s3://noite/fleets/snaptest",
        endpoint: "http://rustfs:9000",
        region: "us-east-1",
        timeout: std::time::Duration::from_secs(30),
        sourcemap: None,
    };
    let mut progress = Progress {
        pool: &pool,
        app_id: &app.id,
        cancel: None,
        environment_id: None,
        sha: Some("abc123".to_string()),
        id: None,
        step: "deploy",
    };
    let scope_key = crate::credentials::Scope::app(&app).key();
    // The tmp dir and the snapshot dir both derive from the deploy id,
    // so it carries the test tag: parallel tests never share either.
    let deploy_id = format!("dep-snap-{tag}");
    let outcome = snapshot_production_d1_before_migrate(
        &cello,
        SnapshotInputs {
            cfg: &cfg,
            scope_key: &scope_key,
            app: &app,
            target: &target,
            deploy_id: &deploy_id,
            deploy_root: &root,
            src_dir: &root,
            progress: &mut progress,
        },
    )
    .await
    .map_err(|e| e.to_string());
    let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
        .bind(progress.id.clone().unwrap_or_default())
        .fetch_one(&pool)
        .await
        .unwrap_or_default();
    let argv = std::fs::read_to_string(&log_path).unwrap_or_default();
    let keys: Vec<String> = objects
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .keys()
        .filter(|key| !key.starts_with('\u{0}'))
        .cloned()
        .collect();
    let _ = std::fs::remove_dir_all(&base);
    (outcome, log, keys, argv)
}

/// Pending files on production upload the dump before any migrate would
/// apply: the stub S3 holds the snapshot key and the log names it, while
/// the fake's argv proves the dump read the tenant's own fleet.
#[tokio::test]
async fn production_snapshot_uploads_before_migrate_would_apply() {
    let (outcome, log, keys, argv) = run_snapshot_once("prod", false, false, false).await;
    outcome.expect("the snapshot lands");
    assert_eq!(
        keys,
        vec!["fleets/snaptest/snapshots/pre-dep-snap-prod/demo.sql".to_string()],
        "one PUT under the deploy's snapshot dir: {keys:?}"
    );
    assert!(
        log.contains("snapshot: D1 `demo` → fleets/snaptest/snapshots/pre-dep-snap-prod/demo.sql"),
        "{log}"
    );
    assert!(argv.contains("d1 export demo"), "{argv}");
    assert!(!argv.contains("migrations apply"), "{argv}");
}

/// A preview migrates its own isolated D1 and never production's: no
/// export runs and nothing uploads, even with pending files.
#[tokio::test]
async fn preview_migration_takes_no_production_snapshot() {
    let (outcome, _, keys, argv) = run_snapshot_once("preview", false, false, true).await;
    outcome.expect("previews skip the snapshot");
    assert!(
        keys.is_empty(),
        "no snapshot upload for a preview: {keys:?}"
    );
    assert!(!argv.contains("d1 export"), "{argv}");
}

/// A first deploy has no database until the migrations apply: an
/// unreachable export against a missing database skips the snapshot
/// loudly instead of failing the deploy — there is nothing to protect
/// yet, and the migrate still runs.
#[tokio::test]
async fn snapshot_skips_a_database_that_does_not_exist_yet() {
    let (outcome, log, keys, _) = run_snapshot_once("missing", true, true, false).await;
    outcome.expect("a missing database is not a snapshot failure");
    assert!(keys.is_empty(), "nothing to upload: {keys:?}");
    assert!(
        log.contains("has no database yet; nothing to snapshot"),
        "{log}"
    );
}

/// A reachable database that refuses the export fails the deploy with
/// nothing activated: migrating without the safety net is not an option.
#[tokio::test]
async fn snapshot_export_failure_fails_the_deploy() {
    let (outcome, _, keys, _) = run_snapshot_once("export-fail", true, false, false).await;
    let err = outcome.expect_err("a failed export fails the deploy");
    assert!(
        err.contains("pre-migration snapshot export failed"),
        "{err}"
    );
    assert!(keys.is_empty(), "no partial snapshot left behind: {keys:?}");
}

/// A runner restart after staged migrations completed (target row in
/// `Migrating`) is recovered on boot as a failed, retryable deploy: the
/// target attempt and its linked legacy deploy row close immediately,
/// the app chip says failed, the Void event stream gets its terminal
/// error event, and the same SHA can advance a fresh attempt whose
/// migration step is skipped because this tree already migrated.
#[tokio::test]
async fn restart_after_migrations_before_activation_recovers_failed_and_retryable() {
    use crate::deployment_target::{
        advance_desired, ensure_production_target, get_deployment, record_attempt_deploy_id,
        record_migration_done, transition, AdvanceOutcome, TargetDeployStatus, TargetIntent,
        TransitionOutcome,
    };
    let harness = crate::api::tests::Harness::new().await;
    let pool = &harness.state.pool;
    crate::deployment_target::store::apply_schema(pool)
        .await
        .expect("targets schema");
    let app = harness.seed_app("restartrec").await;
    let target = ensure_production_target(pool, &app.id)
        .await
        .expect("target");
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let AdvanceOutcome::Advanced {
        generation,
        deployment_id,
    } = advance_desired(pool, &target.id, sha, TargetIntent::Deploy)
        .await
        .expect("advance")
    else {
        panic!("first advance must allocate");
    };
    // The pipeline created its legacy deploy row, linked it, and walked
    // the target through the staged migrate to `Migrating`.
    let deploy = crate::db::upsert_deploy(
        pool,
        None,
        &app.id,
        None,
        crate::models::DeployStatus::Deploying,
        Some(sha),
        "▸ migrate: D1 migrations via the staged worker\n",
    )
    .await
    .expect("deploy row");
    assert!(
        record_attempt_deploy_id(pool, &target.id, &deployment_id, generation, &deploy.id)
            .await
            .expect("link")
    );
    for next in [
        TargetDeployStatus::Building,
        TargetDeployStatus::Checking,
        TargetDeployStatus::Staging,
        TargetDeployStatus::Migrating,
    ] {
        assert_eq!(
            transition(pool, &target.id, &deployment_id, generation, next, None)
                .await
                .expect("stage"),
            TransitionOutcome::Applied,
            "{next:?}"
        );
    }
    // The staged migration completed, the deploy is a Void upload stream.
    record_migration_done(pool, &app.id, None, sha, &deploy.id)
        .await
        .expect("record migration");
    sqlx::query("INSERT INTO void_deploy_event (deployment_id, seq, event_json) VALUES (?, 1, ?)")
        .bind(&deployment_id)
        .bind(r#"{"event":"start"}"#)
        .execute(pool)
        .await
        .expect("event");
    // A restart: the in-memory run is gone (no cancel token) and the row
    // is older than the boot sweep's zero budget.
    sqlx::query("UPDATE target_deployment SET updated_at = ? WHERE id = ?")
        .bind("2020-01-01T00:00:00.000Z")
        .bind(&deployment_id)
        .execute(pool)
        .await
        .expect("backdate");
    let closed = crate::deployment_target::sweep_orphaned_attempts(pool, 0, None, &|_| false)
        .await
        .expect("sweep");
    assert_eq!(closed.len(), 1);
    super::recover_orphaned_deployments(pool, &closed).await;

    let attempt = get_deployment(pool, &deployment_id)
        .await
        .expect("read")
        .expect("attempt");
    assert_eq!(attempt.status, TargetDeployStatus::Failed);
    let detail = attempt.error.clone().expect("orphan detail");
    assert!(detail.contains("orphaned attempt"), "{detail}");

    let v1 = crate::db::get_deploy(pool, &app.id, &deploy.id)
        .await
        .expect("read v1")
        .expect("v1 row");
    assert_eq!(v1.status, crate::models::DeployStatus::Failed);
    assert!(v1
        .error
        .as_deref()
        .unwrap_or("")
        .contains("orphaned attempt"));
    assert!(v1.log.contains("ERROR: orphaned attempt"), "{}", v1.log);
    assert_eq!(
        crate::db::get_app(pool, &app.id)
            .await
            .expect("read app")
            .expect("app")
            .status,
        crate::models::AppStatus::Failed
    );

    let events: Vec<(String,)> = sqlx::query_as(
        "SELECT event_json FROM void_deploy_event WHERE deployment_id = ? ORDER BY seq",
    )
    .bind(&deployment_id)
    .fetch_all(pool)
    .await
    .expect("events");
    let last: serde_json::Value =
        serde_json::from_str(&events.last().expect("terminal event").0).expect("json");
    assert_eq!(last["event"], "error", "{last}");
    assert_eq!(last["message"], detail.as_str(), "{last}");

    // The migration marker survives the restart; a retry of the same SHA
    // allocates a fresh queued attempt.
    assert!(
        crate::deployment_target::migration_done(pool, &app.id, None, sha)
            .await
            .expect("marker")
    );
    let AdvanceOutcome::Advanced {
        generation: retry_generation,
        deployment_id: retry_id,
    } = advance_desired(pool, &target.id, sha, TargetIntent::Deploy)
        .await
        .expect("retry advance")
    else {
        panic!("a failed attempt must be retryable for the same SHA");
    };
    assert!(retry_generation > generation);
    assert_ne!(retry_id, deployment_id);
    assert_eq!(
        get_deployment(pool, &retry_id)
            .await
            .expect("read")
            .expect("retry")
            .status,
        TargetDeployStatus::Queued
    );
}

/// The migration guard skips re-invoking the migration endpoints when a
/// retry re-advances the same deploy tree, while a different SHA still
/// runs the protocol.
#[tokio::test]
async fn staged_migrate_skips_when_the_tree_already_migrated() {
    let seam = StagedSeam::spawn("migskip").await;
    crate::deployment_target::store::apply_schema(&seam.pool)
        .await
        .expect("targets schema");
    seam.write_capabilities();
    seam.write_invoke(
        "invoke-app",
        200,
        r#"{"ok":true,"migrations":[{"name":"0001.sql","applied":true}]}"#,
    );
    seam.write_invoke("invoke-auth", 200, r#"{"ok":true}"#);
    let (log, dir) = seam.fake_env();
    let env = vec![
        ("FAKE_CELLO_LOG", log.as_str()),
        ("FAKE_CELLO_DIR", dir.as_str()),
    ];
    let cello = seam.cello(&env);
    let target = DeployTarget::Production;
    let app_side = crate::data::void_cohost::FleetApp {
        dir: seam.root.path(),
        cwd: None,
        timeout: std::time::Duration::from_secs(30),
        sourcemap: None,
        read_root: None,
    };
    let staged = crate::data::void_cohost::stage_fleet_in_order(
        &seam.pool,
        &seam.app.id,
        None,
        &cello,
        &[],
        &app_side,
    )
    .await
    .expect("stage");
    let app_calls = |calls: &[String]| {
        calls
            .iter()
            .filter(|call| call.contains("--path /__void/migrate/app "))
            .count()
    };
    let mut first = Progress {
        pool: &seam.pool,
        app_id: &seam.app.id,
        cancel: None,
        environment_id: None,
        sha: Some("abc123".to_string()),
        id: None,
        step: "migrate",
    };
    migrate_void_app_staged(
        MigrateInputs {
            pool: &seam.pool,
            cfg: &seam.cfg,
            app: &seam.app,
            target: &target,
            src_dir: seam.src.path(),
            deploy_root: seam.root.path(),
            commit_sha: "abc123",
            progress: &mut first,
        },
        &cello,
        &staged,
    )
    .await
    .expect("first migrate");
    assert_eq!(app_calls(&seam.invocations()), 1);

    // The runner restarted and a retry re-runs the same SHA: no
    // migration endpoint is invoked again.
    let mut retry = Progress {
        pool: &seam.pool,
        app_id: &seam.app.id,
        cancel: None,
        environment_id: None,
        sha: Some("abc123".to_string()),
        id: None,
        step: "migrate",
    };
    migrate_void_app_staged(
        MigrateInputs {
            pool: &seam.pool,
            cfg: &seam.cfg,
            app: &seam.app,
            target: &target,
            src_dir: seam.src.path(),
            deploy_root: seam.root.path(),
            commit_sha: "abc123",
            progress: &mut retry,
        },
        &cello,
        &staged,
    )
    .await
    .expect("retry migrate skips");
    assert_eq!(
        app_calls(&seam.invocations()),
        1,
        "the same tree never migrates twice"
    );
    let retry_log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
        .bind(retry.id.clone().expect("retry deploy row"))
        .fetch_one(&seam.pool)
        .await
        .expect("log");
    assert!(retry_log.contains("already applied"), "{retry_log}");

    // A different SHA is a different deploy tree and runs migrations.
    let mut other = Progress {
        pool: &seam.pool,
        app_id: &seam.app.id,
        cancel: None,
        environment_id: None,
        sha: Some("def456".to_string()),
        id: None,
        step: "migrate",
    };
    migrate_void_app_staged(
        MigrateInputs {
            pool: &seam.pool,
            cfg: &seam.cfg,
            app: &seam.app,
            target: &target,
            src_dir: seam.src.path(),
            deploy_root: seam.root.path(),
            commit_sha: "def456",
            progress: &mut other,
        },
        &cello,
        &staged,
    )
    .await
    .expect("different sha migrates");
    assert_eq!(app_calls(&seam.invocations()), 2);
}
