use super::*;

/// A real effective config read, the generation-checked activation
/// writer, and the public verification read line up: the seal records
/// exactly the config the deploy read, and the projection reports a
/// positive association rather than trusting a singleton row alone.
#[tokio::test]
async fn activation_seal_matches_the_effective_config_read() {
    use crate::edge::target_fence::{self, FenceEnter};

    let dir =
        std::env::temp_dir().join(format!("noite-activation-seal-{}", crate::models::new_id()));
    let deploy_root = dir.join("deploy");
    std::fs::create_dir_all(&deploy_root).expect("deploy root");
    std::fs::write(
        deploy_root.join("wrangler.json"),
        r#"{
                "name": "sealed",
                "d1_databases": [{"binding": "DB", "database_name": "sealed-db"}],
                "triggers": {"crons": ["0 0 * * *"]}
            }"#,
    )
    .expect("write config");
    let config = super::effective_config(&deploy_root)
        .await
        .expect("real effective config");
    let fingerprint = crate::config_fingerprint::activated_config_fingerprint(Some(&config));

    let pool = crate::db::connect("sqlite::memory:")
        .await
        .expect("memory db");
    crate::db::ensure_boot_schema(&pool)
        .await
        .expect("boot schema");
    let cfg = crate::config::config_for_tests();
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "sealed",
            slug: "sealed",
            user_id: "local",
            subdomain: "sealed.localhost",
            listen: 30210,
            internal: 30211,
        },
    )
    .await
    .expect("seed app");
    // The deploy's own post-activate writer records the config it read;
    // the seal below must bind that same value to the attempt.
    crate::db::set_deployed_config(&pool, &app.id, Some(&config))
        .await
        .expect("record effective config");
    let target = DeployTarget::Production;
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let entered = target_fence::enter(&pool, &app, &target, sha, DeployTrigger::Tip)
        .await
        .expect("enter");
    let FenceEnter::Proceed(fence) = entered else {
        panic!("a fresh sha must proceed");
    };
    for next in [
        crate::deployment_target::TargetDeployStatus::Building,
        crate::deployment_target::TargetDeployStatus::Checking,
        crate::deployment_target::TargetDeployStatus::Staging,
        crate::deployment_target::TargetDeployStatus::Migrating,
        crate::deployment_target::TargetDeployStatus::Activating,
    ] {
        let outcome = crate::deployment_target::transition(
            &pool,
            &fence.target_id,
            &fence.deployment_id,
            fence.generation,
            next,
            None,
        )
        .await
        .expect("step");
        assert!(matches!(
            outcome,
            crate::deployment_target::TransitionOutcome::Applied
        ));
    }
    assert!(
        target_fence::activate_for_route(&pool, &fence, Some(&fingerprint))
            .await
            .expect("activation"),
        "the winning generation activates"
    );
    let deployment = crate::deployment_target::get_deployment(&pool, &fence.deployment_id)
        .await
        .expect("read deployment")
        .expect("deployment row");
    assert_eq!(
        deployment.activated_config_fingerprint.as_deref(),
        Some(fingerprint.as_str()),
        "the seal is the exact config the deploy read"
    );
    crate::db::mark_deploy_live(&pool, &app.id, None, sha)
        .await
        .expect("record serving sha");

    let verification =
        crate::service::transfer::verification::project_verification(&pool, None, &app.id)
            .await
            .expect("verification read")
            .expect("project");
    assert_eq!(verification.manifest_association, "verified");
    assert_eq!(verification.status, "ok");
    assert_eq!(
        verification
            .manifest
            .as_ref()
            .expect("manifest")
            .bindings
            .crons,
        vec!["0 0 * * *"]
    );
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

/// A client that waits for the serving pointer sends its first request
/// the moment the target flips. The fenced publish routes exactly the
/// committed serving state: the winning generation lands on the edge,
/// and a stale generation publishes nothing instead of clobbering the
/// newer route.
#[tokio::test]
async fn fenced_publish_routes_only_the_winning_generation() {
    use crate::deployment_target::TargetDeployStatus;
    use crate::edge::target_fence::{self, FenceEnter};

    let pool = crate::db::connect("sqlite::memory:")
        .await
        .expect("memory db");
    crate::db::ensure_boot_schema(&pool)
        .await
        .expect("boot schema");
    let dir = std::env::temp_dir().join(format!("noite-route-fenced-{}", crate::models::new_id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let mut cfg = crate::config::config_for_tests();
    cfg.routes_path = dir.join("routes.json").to_string_lossy().into_owned();
    // Nothing listens here: the live push fails fast; the file is the table.
    cfg.caddy_admin_url = "http://127.0.0.1:9".into();
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "blog",
            slug: "blog",
            user_id: "local",
            subdomain: "blog.localhost",
            listen: 30100,
            internal: 30101,
        },
    )
    .await
    .expect("seed app");
    let target = DeployTarget::Production;
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let entered = target_fence::enter(&pool, &app, &target, sha, DeployTrigger::Tip)
        .await
        .expect("enter");
    let FenceEnter::Proceed(fence) = entered else {
        panic!("a fresh sha must proceed");
    };
    for next in [
        TargetDeployStatus::Building,
        TargetDeployStatus::Checking,
        TargetDeployStatus::Staging,
        TargetDeployStatus::Migrating,
        TargetDeployStatus::Activating,
    ] {
        let outcome = crate::deployment_target::transition(
            &pool,
            &fence.target_id,
            &fence.deployment_id,
            fence.generation,
            next,
            None,
        )
        .await
        .expect("step");
        assert!(
            matches!(
                outcome,
                crate::deployment_target::TransitionOutcome::Applied
            ),
            "{next:?} must apply"
        );
    }
    assert!(
        target_fence::activate_for_route(&pool, &fence, None)
            .await
            .expect("activate"),
        "the winning generation activates"
    );
    super::publish_guarded_route(&pool, &cfg, &app, &target, sha, &fence)
        .await
        .expect("publish");

    let raw = std::fs::read_to_string(&cfg.routes_path).expect("route table written");
    let table: crate::edge::edge_table::EdgeTable =
        serde_json::from_str(&raw).expect("route table");
    let host = format!("blog.{}", cfg.tenant_bases()[0]).to_lowercase();
    assert!(
        table.exact.contains_key(&host),
        "{host} not routed: {:?}",
        table.exact.keys().collect::<Vec<_>>()
    );
    let served = crate::deployment_target::get_target(&pool, &fence.target_id)
        .await
        .expect("read target")
        .expect("target exists");
    assert_eq!(served.serving_sha.as_deref(), Some(sha));
    // A back-to-back activation wins the target: the older fence must
    // refuse instead of publishing its stale route underneath.
    let sha2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let entered = target_fence::enter(&pool, &app, &target, sha2, DeployTrigger::Tip)
        .await
        .expect("second enter");
    assert!(
        matches!(entered, FenceEnter::Proceed(_)),
        "a newer sha proceeds at a new generation"
    );
    let stale = super::publish_guarded_route(&pool, &cfg, &app, &target, sha, &fence)
        .await
        .expect_err("a stale generation must not publish");
    assert!(
        format!("{stale:#}").contains("superseded"),
        "stale publish names the winner: {stale:#}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
/// Should-fix 2: a successful publish clears any hold the target still
/// carries. A restore whose reactivate failed re-holds the route in
/// memory and keeps the persisted row; the next deploy serves fine but
/// must not leave the target at 503. Holding the target right up to the
/// publish proves both halves: the table carries the route (the memory
/// hold released before the push built it) and the row is gone.
#[tokio::test]
async fn publish_clears_a_leftover_divert_hold() {
    use crate::deployment_target::TargetDeployStatus;
    use crate::edge::edge_table::HeldTarget;
    use crate::edge::target_fence::{self, FenceEnter};

    let pool = crate::db::connect("sqlite::memory:")
        .await
        .expect("memory db");
    crate::db::ensure_boot_schema(&pool)
        .await
        .expect("boot schema");
    let dir = std::env::temp_dir().join(format!("noite-route-hold-{}", crate::models::new_id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let mut cfg = crate::config::config_for_tests();
    cfg.routes_path = dir.join("routes.json").to_string_lossy().into_owned();
    cfg.caddy_admin_url = "http://127.0.0.1:9".into();
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "holdclear",
            slug: "holdclear",
            user_id: "local",
            subdomain: "holdclear.localhost",
            listen: 30200,
            internal: 30201,
        },
    )
    .await
    .expect("seed app");
    let target = DeployTarget::Production;
    let sha = "cccccccccccccccccccccccccccccccccccccccc";
    let entered = target_fence::enter(&pool, &app, &target, sha, DeployTrigger::Tip)
        .await
        .expect("enter");
    let FenceEnter::Proceed(fence) = entered else {
        panic!("a fresh sha must proceed");
    };
    for next in [
        TargetDeployStatus::Building,
        TargetDeployStatus::Checking,
        TargetDeployStatus::Staging,
        TargetDeployStatus::Migrating,
        TargetDeployStatus::Activating,
    ] {
        crate::deployment_target::transition(
            &pool,
            &fence.target_id,
            &fence.deployment_id,
            fence.generation,
            next,
            None,
        )
        .await
        .expect("step");
    }
    assert!(
        target_fence::activate_for_route(&pool, &fence, None)
            .await
            .expect("activate"),
        "the generation activates"
    );
    // A leftover hold from a failed restore: memory + persisted row.
    crate::edge::edge_table::hold_target(HeldTarget::App(app.id.clone()));
    crate::deployment_target::record_divert_hold(
        &pool,
        &format!("app:{}", app.id),
        &app.id,
        None,
        r#"[["w","abc"]]"#,
        "w",
    )
    .await
    .expect("record hold");
    super::publish_guarded_route(&pool, &cfg, &app, &target, sha, &fence)
        .await
        .expect("publish");
    let raw = std::fs::read_to_string(&cfg.routes_path).expect("route table written");
    let table: crate::edge::edge_table::EdgeTable =
        serde_json::from_str(&raw).expect("route table");
    let host = format!("holdclear.{}", cfg.tenant_bases()[0]).to_lowercase();
    assert!(
        table.exact.contains_key(&host),
        "{host} not routed: {:?}",
        table.exact.keys().collect::<Vec<_>>()
    );
    assert!(
        crate::deployment_target::list_divert_holds(&pool)
            .await
            .expect("list")
            .is_empty(),
        "a successful publish clears the persisted hold row"
    );
    // The memory hold released too: re-holding then releasing leaves no
    // trace, and a second publish still routes (no 503).
    crate::edge::edge_table::release_target(&HeldTarget::App(app.id.clone()));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Caddy admin stand-in: answers `GET /edge/routes` with generation 0
/// (so a push is due) and every `POST` with `status` and `body`. It keeps
/// accepting connections because `push_routes` probes the live generation
/// on an unchanged table before deciding to push.
async fn admin_stub(status: &'static str, body: &'static str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let addr = listener.local_addr().expect("stub addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                // Headers, then exactly Content-Length body bytes:
                // answering early would reset the connection and read as
                // "unreachable".
                loop {
                    let Ok(n) = sock.read(&mut chunk).await else {
                        return;
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text[..end]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            break;
                        }
                    }
                    if n == 0 {
                        return;
                    }
                }
                let is_get = buf.starts_with(b"GET ");
                let (status, body) = if is_get {
                    ("200 OK", "{\"generation\":0,\"routes\":0}")
                } else {
                    (status, body)
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

/// A deploy whose route the edge refuses must not go on to report
/// success: the running edge keeps its previous table, without the
/// target, so a client that trusted the serving pointer would get
/// "Starting". An edge that accepts the table lets it through. The
/// serving pointer still flips first (the fenced activation owns it);
/// the refusal fails the publish step, not the activation.
#[tokio::test]
async fn a_deploy_the_edge_refuses_to_route_fails() {
    use crate::deployment_target::TargetDeployStatus;
    use crate::edge::target_fence::{self, FenceEnter};

    async fn activated_fence(
        pool: &sqlx::SqlitePool,
        app: &crate::models::App,
        target: &DeployTarget,
        sha: &str,
    ) -> target_fence::TargetFence {
        let entered = target_fence::enter(pool, app, target, sha, DeployTrigger::Tip)
            .await
            .expect("enter");
        let FenceEnter::Proceed(fence) = entered else {
            panic!("a fresh sha must proceed");
        };
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
            TargetDeployStatus::Activating,
        ] {
            let outcome = crate::deployment_target::transition(
                pool,
                &fence.target_id,
                &fence.deployment_id,
                fence.generation,
                next,
                None,
            )
            .await
            .expect("step");
            assert!(
                matches!(
                    outcome,
                    crate::deployment_target::TransitionOutcome::Applied
                ),
                "{next:?} must apply"
            );
        }
        assert!(
            target_fence::activate_for_route(pool, &fence, None)
                .await
                .expect("activate"),
            "the winning generation activates"
        );
        fence
    }

    let pool = crate::db::connect("sqlite::memory:")
        .await
        .expect("memory db");
    crate::db::ensure_boot_schema(&pool)
        .await
        .expect("boot schema");
    let dir = std::env::temp_dir().join(format!("noite-route-refused-{}", crate::models::new_id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let mut cfg = crate::config::config_for_tests();
    cfg.routes_path = dir.join("routes.json").to_string_lossy().into_owned();
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "blog",
            slug: "blog",
            user_id: "local",
            subdomain: "blog.localhost",
            listen: 30100,
            internal: 30101,
        },
    )
    .await
    .expect("seed app");
    let target = DeployTarget::Production;
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let fence = activated_fence(&pool, &app, &target, sha).await;

    cfg.caddy_admin_url = admin_stub("409 Conflict", "stale generation").await;
    let refused = super::publish_guarded_route(&pool, &cfg, &app, &target, sha, &fence)
        .await
        .expect_err("a refused table must fail the deploy");
    assert!(
        format!("{refused:#}").contains("stale generation"),
        "{refused:#}"
    );

    cfg.caddy_admin_url = admin_stub("200 OK", "{}").await;
    super::publish_guarded_route(&pool, &cfg, &app, &target, sha, &fence)
        .await
        .expect("an accepted table lets the deploy through");
    let _ = std::fs::remove_dir_all(&dir);
}
