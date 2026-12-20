use super::*;

/// The preview auto-seed runs once per fresh preview database: a stamped
/// environment skips it (even with a fixed-PK seed file present and a
/// cello binary that could never run), while a fresh row still discovers
/// a missing seed file — and an unapplied seed leaves no stamp.
#[tokio::test]
async fn preview_seed_runs_once_per_environment_row() {
    let dir = std::env::temp_dir().join(format!("noite-seed-once-{}", crate::models::new_id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
    let pool = crate::db::connect(&url).await.expect("connect");
    let cfg = crate::config::config_for_tests();
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "seed-app",
            slug: "seed-app",
            user_id: "local",
            subdomain: "seed-app.localhost",
            listen: 30000,
            internal: 30001,
        },
    )
    .await
    .expect("seed app");
    let src = dir.join("src");
    let root = dir.join("root");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::write(
        src.join("noite.seed.sql"),
        "INSERT INTO notes (id, body) VALUES (1, 'seed');",
    )
    .expect("seed file");
    let cello = crate::host::void_cohost::CelloDeploy {
        cello_bin: "cello-test-no-such-binary",
        env: &[],
        bucket: "test-bucket",
        endpoint: "http://localhost:9000",
        region: "test",
        timeout: std::time::Duration::from_secs(5),
        sourcemap: None,
    };
    async fn run_seed(
        pool: &sqlx::SqlitePool,
        cfg: &crate::config::Config,
        cello: &crate::host::void_cohost::CelloDeploy<'_>,
        root: &std::path::Path,
        src: &std::path::Path,
        env: &crate::models::Environment,
    ) -> String {
        let target = DeployTarget::Environment(Box::new(env.clone()));
        let mut progress = Progress {
            pool,
            app_id: env.app_id.as_str(),
            cancel: None,
            environment_id: Some(env.id.clone()),
            sha: Some("abc123".to_string()),
            id: None,
            step: "migrate",
        };
        seed_preview_after_migrate(cfg, cello, "scope", root, src, &target, &mut progress)
            .await
            .expect("seed");
        progress.id.clone().expect("deploy row")
    }
    // A stamped environment skips before the seed file, the bindings, or
    // cello are ever touched.
    let stamped = crate::db::create_environment(
        &pool,
        &cfg,
        crate::db::NewEnvironment {
            app_id: &app.id,
            slug: &app.slug,
            label: "stamped",
            kind: crate::models::EnvironmentKind::Branch,
            git_ref: "refs/heads/stamped",
            created_by: "test",
            listen: 30010,
            internal: 30011,
        },
    )
    .await
    .expect("stamped env");
    crate::db::environments::mark_environment_seeded(&pool, &stamped.id)
        .await
        .expect("stamp");
    let row_id = run_seed(&pool, &cfg, &cello, &root, &src, &stamped).await;
    let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
        .bind(&row_id)
        .fetch_one(&pool)
        .await
        .expect("log");
    assert!(log.contains("already applied"), "redeploys skip: {log}");
    // A fresh row with no seed file discovers it quietly and stamps
    // nothing; a fresh row with a seed file but no D1 bindings applies
    // nothing and stamps nothing either.
    let _ = std::fs::remove_file(src.join("noite.seed.sql"));
    let fresh = crate::db::create_environment(
        &pool,
        &cfg,
        crate::db::NewEnvironment {
            app_id: &app.id,
            slug: &app.slug,
            label: "fresh",
            kind: crate::models::EnvironmentKind::Branch,
            git_ref: "refs/heads/fresh",
            created_by: "test",
            listen: 30012,
            internal: 30013,
        },
    )
    .await
    .expect("fresh env");
    let row_id = run_seed(&pool, &cfg, &cello, &root, &src, &fresh).await;
    let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
        .bind(&row_id)
        .fetch_one(&pool)
        .await
        .expect("log");
    assert!(log.contains("no noite.seed.sql"), "missing seed: {log}");
    assert_eq!(
        crate::db::get_environment(&pool, &fresh.id)
            .await
            .expect("read back")
            .expect("row")
            .seeded_at,
        None,
        "no seed file, no stamp"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
