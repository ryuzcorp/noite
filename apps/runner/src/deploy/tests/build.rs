use super::*;

/// The builder stopwatch measures only an actual tenant step: a tree with
/// nothing to build (or a config rejected before the first step) yields
/// unknown, while a step that ran and failed is measured — not dropped
/// and not replaced by queue/activation time.
#[tokio::test]
async fn builder_stage_measures_only_the_tenant_steps() {
    let cfg = crate::config::config_for_tests();
    let work = crate::testutil::TempDir::new("noite-stage-work");
    let cache = crate::testutil::TempDir::new("noite-stage-cache");

    // No CI, no package manager, no build command: no builder step ran,
    // so there is nothing to measure and nothing built.
    let empty = crate::testutil::TempDir::new("noite-stage-empty");
    let empty_id = crate::host::exec::pin_src_dir(empty.path()).unwrap();
    let mut log = NullLog;
    let mut clock = BuildStageClock::default();
    let built = run_builder_steps(
        &cfg,
        "stage-empty",
        &empty_id,
        work.path(),
        &builder_sandbox(cache.path()),
        None,
        None,
        &mut log,
        &mut clock,
    )
    .await
    .expect("an empty tree is not a build failure");
    assert!(!built);
    assert_eq!(
        clock.elapsed_ms(),
        None,
        "no builder step must not report 0"
    );

    // A build command that runs and fails: the actual elapsed time is
    // measured even though the stage failed.
    let failing = crate::testutil::TempDir::new("noite-stage-failing");
    std::fs::write(
        failing.path().join("wrangler.json"),
        r#"{"name":"a","build":{"command":"exit 7"}}"#,
    )
    .unwrap();
    let failing_id = crate::host::exec::pin_src_dir(failing.path()).unwrap();
    let mut log = NullLog;
    let mut clock = BuildStageClock::default();
    run_builder_steps(
        &cfg,
        "stage-failing",
        &failing_id,
        work.path(),
        &builder_sandbox(cache.path()),
        None,
        None,
        &mut log,
        &mut clock,
    )
    .await
    .expect_err("exit 7 fails the stage");
    assert!(
        clock.elapsed_ms().is_some(),
        "a failed builder step is still measured"
    );

    // A config rejected before any step (build cwd escapes the tree) is
    // unknown: the clock never started.
    let rejected = crate::testutil::TempDir::new("noite-stage-rejected");
    std::fs::write(
        rejected.path().join("wrangler.json"),
        r#"{"name":"a","build":{"command":"true","cwd":"../up"}}"#,
    )
    .unwrap();
    let rejected_id = crate::host::exec::pin_src_dir(rejected.path()).unwrap();
    let mut log = NullLog;
    let mut clock = BuildStageClock::default();
    run_builder_steps(
        &cfg,
        "stage-rejected",
        &rejected_id,
        work.path(),
        &builder_sandbox(cache.path()),
        None,
        None,
        &mut log,
        &mut clock,
    )
    .await
    .expect_err("an escaping build cwd is rejected");
    assert_eq!(
        clock.elapsed_ms(),
        None,
        "pre-build rejection is unknown, never 0"
    );
}

/// The CI path starts the stopwatch on the engine's first validated
/// `StepStarted`, not before `run_with_events`: an allowed workflow whose
/// step runs and fails is measured, while an image the allowlist rejects
/// (a pre-run refusal that emits no event) stays unknown.
#[tokio::test]
async fn ci_measures_a_failed_step_but_not_a_rejected_run() {
    let work = crate::testutil::TempDir::new("noite-ci-work");
    let cache = crate::testutil::TempDir::new("noite-ci-cache");

    let run = crate::testutil::TempDir::new("noite-ci-run");
    let docker = run.path().join("docker");
    std::fs::write(
        &docker,
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/fake-docker.sh"
        )),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(run.path().join("step-exit"), "7").unwrap();
    std::fs::write(
            run.path().join("noite.ci.yaml"),
            "jobs:\n  build:\n    image: oven/bun:1.4.4\n    steps:\n      - name: build\n        run: bun run build\n",
        )
        .unwrap();
    let mut cfg = crate::config::config_for_tests();
    cfg.ci_docker_bin = docker.to_string_lossy().into_owned();
    let run_id = crate::host::exec::pin_src_dir(run.path()).unwrap();
    let mut log = NullLog;
    let mut clock = BuildStageClock::default();
    run_builder_steps(
        &cfg,
        "ci-failed",
        &run_id,
        work.path(),
        &builder_sandbox(cache.path()),
        None,
        None,
        &mut log,
        &mut clock,
    )
    .await
    .expect_err("the failing step fails the CI stage");
    assert!(
        clock.elapsed_ms().is_some(),
        "an allowed step that ran and failed is measured"
    );

    // Image outside the allowlist: `run_with_events` refuses before it
    // emits any event, so no step ran and the stage is unknown.
    let rejected = crate::testutil::TempDir::new("noite-ci-rejected");
    std::fs::write(
        rejected.path().join("noite.ci.yaml"),
        "jobs:\n  build:\n    image: evil:1\n    steps:\n      - name: build\n        run: true\n",
    )
    .unwrap();
    let ci_rejected_id = crate::host::exec::pin_src_dir(rejected.path()).unwrap();
    let mut clock = BuildStageClock::default();
    let mut log = NullLog;
    run_builder_steps(
        &cfg,
        "ci-rejected",
        &ci_rejected_id,
        work.path(),
        &builder_sandbox(cache.path()),
        None,
        None,
        &mut log,
        &mut clock,
    )
    .await
    .expect_err("a disallowed image is rejected");
    assert_eq!(
        clock.elapsed_ms(),
        None,
        "a pre-run image rejection is unknown, never 0"
    );
}

#[test]
fn measured_stage_ms_rejects_only_unrepresentable_durations() {
    assert_eq!(measured_stage_ms(Duration::from_millis(0)), Some(0));
    assert_eq!(measured_stage_ms(Duration::from_millis(1234)), Some(1234));
    assert_eq!(
        measured_stage_ms(Duration::from_millis(MAX_BUILD_STAGE_MS as u64)),
        Some(MAX_BUILD_STAGE_MS)
    );
    assert_eq!(
        measured_stage_ms(Duration::from_millis(MAX_BUILD_STAGE_MS as u64 + 1)),
        None,
        "an implausible monotonic elapsed is unknown, not clamped"
    );
}

/// Cello workload identity deploys: `oidc_tokens` / `federated_credentials`
/// are allowlisted, survive the runner-key strip, and reach the staged
/// config verbatim for Cello to enforce. Without the allowlist entries the
/// same wrangler would fail with `unknown wrangler key` before staging.
#[tokio::test]
async fn oidc_wrangler_keys_stage_verbatim_for_cello() {
    let tree = crate::testutil::TempDir::new("noite-allowlist-oidc");
    let original = "{\"name\": \"a\", \"main\": \"w.js\", \
         \"oidc_tokens\": [{\"binding\": \"OIDC\", \"audience\": \"https://api.example\"}], \
         \"federated_credentials\": [{\"provider\": \"aws\", \"role\": \"arn:aws:iam::1:role/x\"}]}";
    std::fs::write(tree.path().join("wrangler.json"), original).unwrap();
    let allowed: Vec<String> = crate::config::DEFAULT_ACCEPTED_CONFIG_KEYS
        .iter()
        .map(|k| k.to_string())
        .collect();
    assert!(allowed.contains(&"oidc_tokens".to_string()));
    assert!(allowed.contains(&"federated_credentials".to_string()));
    let (_warnings, _stripped) = super::strip_runner_keys_checked(tree.path(), &allowed)
        .await
        .expect("OIDC keys are allowlisted");
    // The staged file keeps both arrays verbatim for Cello to enforce (plus
    // the injected default rules).
    let staged = std::fs::read_to_string(tree.path().join("wrangler.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&staged).unwrap();
    assert_eq!(v["oidc_tokens"][0]["binding"], "OIDC");
    assert_eq!(v["federated_credentials"][0]["provider"], "aws");
    assert!(v["rules"].is_array());
    assert!(crate::deploy::oidc_identity::config_has_oidc_bindings(
        &staged
    ));
    // And translation of the original is a pass-through for these keys.
    let (out, _, _) = super::translate_wrangler_config(original)
        .unwrap()
        .expect("rewritten");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["oidc_tokens"][0]["binding"], "OIDC");
    assert_eq!(v["federated_credentials"][0]["provider"], "aws");
}

/// Instance accepted-config-keys allowlist (stack spec §4.6): a config
/// using a key outside the allowlist fails the deploy with the key
/// named, before staging. Runner-consumed keys (`release`, `build`)
/// always pass — Noite strips them itself.
#[tokio::test]
async fn unknown_wrangler_key_fails_the_deploy_before_staging() {
    let tree = crate::testutil::TempDir::new("noite-allowlist-unknown");
    std::fs::write(
        tree.path().join("wrangler.json"),
        "{\"name\": \"a\", \"ai_gateway\": true}",
    )
    .unwrap();
    let allowed: Vec<String> = crate::config::DEFAULT_ACCEPTED_CONFIG_KEYS
        .iter()
        .map(|k| k.to_string())
        .collect();
    let err = super::strip_runner_keys_checked(tree.path(), &allowed)
        .await
        .expect_err("an unknown wrangler key must fail the deploy");
    assert!(
        err.to_string().contains("ai_gateway"),
        "the refusal names the key: {err:#}"
    );
}
/// A redirected or paged probe with pending migrations fails the deploy
/// instead of logging "no migrations to run": the exact shape that used
/// to activate new code over the old schema. A legacy 404 with tree
/// files still falls through to the legacy endpoint, while a prebuilt
/// upload bundle (no tree) with D1 refuses on any answered miss — its
/// bundled migrations cannot be verified any other way. A git-built tree
/// with D1 but no `db/migrations` keeps main's quiet skip: only
/// upload-sourced projects refuse there. Anything at all passes when
/// nothing is pending (empty tree, no D1).
#[test]
fn probe_miss_fails_closed_only_with_pending_migrations() {
    use crate::data::void_migrate::ProbeError;
    let redirected = ProbeError::Http {
        status: 308,
        preview: "https://new.example/x".to_string(),
    };
    let paged = ProbeError::Shape {
        preview: "<!doctype html>".to_string(),
    };
    let legacy_404 = ProbeError::Http {
        status: 404,
        preview: "not found".to_string(),
    };
    // Tree files pending: redirect and page answers fail closed.
    let reason =
        refuse_probe_miss(&redirected, false, false, false).expect("3xx with tree files fails");
    assert!(reason.contains("redirected"), "{reason}");
    let reason =
        refuse_probe_miss(&paged, false, false, false).expect("page with tree files fails");
    assert!(
        reason.contains("without the v2 migration shape"),
        "{reason}"
    );
    // Tree files + legacy 404: the legacy-endpoint path, not a refusal —
    // pre-v2 runtimes keep working.
    assert!(
        refuse_probe_miss(&legacy_404, false, false, false).is_none(),
        "legacy 404 with tree files keeps the legacy-endpoint path"
    );
    assert!(
        refuse_probe_miss(&legacy_404, false, true, false).is_none(),
        "legacy 404 with tree files keeps the legacy-endpoint path even with D1"
    );
    // Git-built tree with D1 but no `db/migrations`: the legacy path
    // logs the quiet skip, like on main — even on a 404.
    assert!(
        refuse_probe_miss(&legacy_404, true, true, false).is_none(),
        "git tree with D1 but no migrations keeps the legacy skip"
    );
    // Prebuilt upload bundle with D1 (no tree): any answered miss refuses.
    let reason =
        refuse_probe_miss(&legacy_404, true, true, true).expect("prebuilt-upload+D1 404 fails");
    assert!(reason.contains("no db/migrations tree"), "{reason}");
    assert!(
        refuse_probe_miss(&redirected, true, true, true).is_some()
            && refuse_probe_miss(&paged, true, true, true).is_some(),
        "prebuilt-upload+D1 redirect/page fail too"
    );
    // Nothing pending (empty tree, no D1): every miss passes through.
    assert!(
        refuse_probe_miss(&redirected, true, false, true).is_none()
            && refuse_probe_miss(&paged, true, false, true).is_none()
            && refuse_probe_miss(&legacy_404, true, false, true).is_none(),
        "no pending work, no failure"
    );
}

/// The CI lane sizes its flags from the container's own budget, never the
/// cgroup globals: a capped leaf on a 32-thread box gets heap 459 and 1
/// worker, and an uncapped install keeps the old 1024 MiB fallback —
/// even where containment is unavailable and the globals stay unset.
#[test]
fn the_ci_lane_sizes_flags_from_its_own_container() {
    let (memory, cpus) = ci_container_budgets(613, 32);
    assert_eq!((memory, cpus), (613, 31));
    assert_eq!(
        crate::host::exec::node_heap_flag_for(memory, 0),
        Some("--max-old-space-size=459".to_string())
    );
    assert_eq!(
        crate::host::exec::pnpm_workers_flag_for(memory, cpus),
        Some("1".to_string())
    );
    // Uncapped builds keep the old 1024 MiB fallback.
    let (memory, cpus) = ci_container_budgets(0, 8);
    assert_eq!((memory, cpus), (1024, 7));
    assert_eq!(
        crate::host::exec::node_heap_flag_for(memory, 0),
        Some("--max-old-space-size=768".to_string())
    );
    assert_eq!(
        crate::host::exec::pnpm_workers_flag_for(memory, cpus),
        Some("2".to_string())
    );
}

/// Rollback is operator authority, not a preview build: it claims the
/// production heavy lane whatever the target, so gate 2 holds — a
/// rollback preempts queued previews under load instead of waiting
/// behind them.
#[test]
fn rollback_claims_the_production_lane_on_any_target() {
    let preview = DeployTarget::Environment(Box::new(crate::models::Environment {
        id: "env-1".to_string(),
        app_id: "app-1".to_string(),
        label: "feat".to_string(),
        kind: crate::models::EnvironmentKind::Branch,
        git_ref: "refs/heads/feat".to_string(),
        created_by: String::new(),
        fleet_bucket: String::new(),
        listen_port: None,
        internal_port: None,
        status: crate::models::AppStatus::Pending,
        desired_state: crate::models::DesiredState::Running,
        asleep_since: None,
        woke_at: None,
        last_deploy_sha: None,
        last_deployed_at: None,
        seeded_at: None,
        public: false,
        last_error: None,
        deployed_config: None,
        auto_deploy: crate::models::AutoDeploy::default(),
        created_at: String::new(),
        updated_at: String::new(),
        app_slug: "shop".to_string(),
    }));
    assert_eq!(
        HeavyPriority::for_deploy(&DeployTarget::Production, DeployTrigger::Tip),
        HeavyPriority::Production
    );
    assert_eq!(
        HeavyPriority::for_deploy(&preview, DeployTrigger::Explicit),
        HeavyPriority::Preview
    );
    assert_eq!(
        HeavyPriority::for_deploy(&preview, DeployTrigger::Rollback),
        HeavyPriority::Production,
        "a rollback preempts previews even when it retires a preview target"
    );
}

/// One permit, held: a queued preview and a queued rollback race for
/// it, and the rollback wins — the gate drains production first no
/// matter who queued first. No sleeps: the loser stays pending until
/// the winner's guard drops, which the test observes directly.
#[tokio::test]
async fn rollback_preempts_queued_preview_on_one_permit() {
    let gate = std::sync::Arc::new(HeavyGate::new(1));
    let held = gate.acquire(HeavyPriority::Background).await;
    let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let preview_gate = gate.clone();
    let preview_order = order.clone();
    let rollback_gate = gate.clone();
    let rollback_order = order.clone();
    let preview = tokio::spawn(async move {
        let _slot = preview_gate.acquire(HeavyPriority::Preview).await;
        preview_order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push("preview");
    });
    // Yield once so the preview waiter enqueues before the rollback
    // waiter: winning from behind is the assertion, not FIFO luck.
    tokio::task::yield_now().await;
    let rollback = tokio::spawn(async move {
        let _slot = rollback_gate.acquire(HeavyPriority::Production).await;
        rollback_order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push("rollback");
    });
    // Both waiters must be enqueued before the permit frees: poll the
    // queue (no sleeps — a waiter that never enqueues trips the join
    // deadline below instead of wedging the test).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while gate.queued() < 2 {
        if tokio::time::Instant::now() > deadline {
            panic!("waiters never queued");
        }
        tokio::task::yield_now().await;
    }
    drop(held);
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        preview.await.expect("preview waiter");
        rollback.await.expect("rollback waiter");
    })
    .await;
    assert!(outcome.is_ok(), "both waiters drain");
    let seen = order
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(seen, vec!["rollback", "preview"], "rollback drains first");
}

/// A convert-step heap abort keeps its header: the mapper strips only
/// the invocation line (the whole converter script), and the V8 header
/// sits on line two — so the final message still names both budgets
/// instead of a raw V8 dump.
#[test]
fn convert_heap_abort_keeps_its_header() {
    let message = "node [\"--input-type=module\", \"-e\", \"...\"] exit None\nthe build step ran out of JavaScript heap (Node aborted with `FATAL ERROR: Reached heap limit`; the V8 ceiling is 459 MiB from a 613 MiB RAM budget, RUNNER_BUILD_MEMORY_MB, plus 600 MiB swap, RUNNER_BUILD_SWAP_MB). Raise the budget (if the box has the RAM for it) or deploy a prebuilt dist from CI; the runner and the apps kept serving\n<--- Last few GCs --->\nFATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory\n";
    let detail = convert_failure_detail(message);
    assert!(
        detail.contains("RUNNER_BUILD_MEMORY_MB"),
        "header survives, got {detail:?}"
    );
    assert!(
        detail.contains("RUNNER_BUILD_SWAP_MB"),
        "header survives, got {detail:?}"
    );
    assert!(
        !detail.contains("--input-type=module"),
        "argv stripped, got {detail:?}"
    );
}

/// A 30 KiB log ending in a V8 abort still persists the budget header:
/// the summary reads the whole message, not the 24 KiB tail the detail
/// keeps — so the row's `ERROR:` line names the budgets even when the
/// header itself falls outside the tail.
#[tokio::test]
async fn fail_persists_the_heap_header_past_a_long_tail() {
    let pool = crate::db::connect("sqlite::memory:").await.unwrap();
    let cfg = crate::config::config_for_tests();
    let app = crate::db::create_app(
        &pool,
        &cfg,
        crate::db::NewApp {
            name: "failhead",
            slug: "failhead",
            user_id: "local",
            subdomain: "failhead.localhost",
            listen: 0,
            internal: 30103,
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
        step: "install",
    };
    let filler = "x".repeat(30 * 1024);
    let err = anyhow::anyhow!(
            "jup [\"install\"] exit None\nthe build step ran out of JavaScript heap (Node aborted with `FATAL ERROR: Reached heap limit`; the V8 ceiling is 459 MiB from a 613 MiB RAM budget, RUNNER_BUILD_MEMORY_MB, plus 600 MiB swap, RUNNER_BUILD_SWAP_MB). Raise the budget (if the box has the RAM for it) or deploy a prebuilt dist from CI; the runner and the apps kept serving\n{filler}\nFATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory\n"
        );
    progress.fail(&err).await.unwrap();
    let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
        .bind(progress.id.clone().unwrap_or_default())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        log.contains("RUNNER_BUILD_MEMORY_MB"),
        "header survives the tail cut"
    );
    assert!(
        log.contains("RUNNER_BUILD_SWAP_MB"),
        "header survives the tail cut"
    );
}

/// The CI cache volume is keyed by the app id, so a slug freed by a delete
/// and taken by another app never mounts the departed tenant's package
/// caches — and by this install's tag, so two installs sharing a container
/// daemon never sweep away each other's caches.
#[test]
fn the_ci_cache_volume_is_keyed_by_app_id_and_install() {
    let cfg = crate::config::config_for_tests();
    let prefix = ci_cache_volume_prefix();
    let name = ci_cache_volume(&cfg, "6f1e-4a");
    assert!(name.starts_with(&ci_cache_volume_install_prefix(&cfg)));
    assert!(name.starts_with(prefix));
    assert!(name.ends_with("-6f1e-4a"));
    assert_ne!(
        ci_cache_volume(&cfg, "6f1e-4a"),
        ci_cache_volume(&cfg, "6f1e-4b")
    );
    let mut other = crate::config::config_for_tests();
    other.s3_bucket = format!("{}-other", cfg.s3_bucket);
    assert!(
        !name.starts_with(&ci_cache_volume_install_prefix(&other)),
        "another install's namespace is not ours"
    );
}

/// `package.json` as a link out of the tree is refused unread: the outside
/// bytes never decide the package manager, and the error names no content.
#[tokio::test]
async fn hostile_package_json_link_is_refused_unread() {
    use std::os::unix::fs::symlink;
    let guard_outside = crate::testutil::TempDir::new("noite-pkg-outside");
    let victim = guard_outside.path().join("secret.json");
    std::fs::write(&victim, r#"{"name":"stolen-outside"}"#).unwrap();
    let guard_link = crate::testutil::TempDir::new("noite-pkg-link");
    let dir = guard_link.path().canonicalize().unwrap();
    symlink(&victim, dir.join("package.json")).unwrap();
    let err = read_package_json(&dir).await.unwrap_err().to_string();
    assert!(!err.contains("stolen-outside"), "{err}");
    // The victim was never opened for parsing: still exactly as planted.
    assert_eq!(
        std::fs::read_to_string(&victim).unwrap(),
        r#"{"name":"stolen-outside"}"#
    );
}

/// `package.json` as a fifo cannot hang the worker: the strict read refuses
/// it without blocking (off-thread with a deadline, so a regression fails
/// by timeout instead of hanging the suite).
#[tokio::test]
async fn fifo_package_json_never_blocks() {
    let guard_fifo = crate::testutil::TempDir::new("noite-pkg-fifo");
    let dir = guard_fifo.path().canonicalize().unwrap();
    let fifo = dir.join("package.json");
    let raw = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let _ = done_tx.send(runtime.block_on(read_package_json(&dir)));
    });
    let result = done_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("package.json read blocked past 10s");
    assert!(result.is_err(), "a fifo manifest must fail, not parse");
}

/// A named check script exists only when `scripts.<name>` is a non-empty
/// string: a missing or blank entry is `missing`, never a failure.
#[test]
fn has_script_needs_a_non_empty_entry() {
    let package = serde_json::json!({
        "scripts": { "verify": "node scripts/verify.mjs", "blank": "  ", "build": "vite build" }
    });
    assert!(crate::deploy::has_script(&package, "verify"));
    assert!(crate::deploy::has_script(&package, "build"));
    assert!(!crate::deploy::has_script(&package, "lint"));
    assert!(!crate::deploy::has_script(&package, "blank"));
    assert!(!crate::deploy::has_script(&serde_json::json!({}), "verify"));
    assert!(!crate::deploy::has_script(
        &serde_json::json!({"scripts": {"verify": 7}}),
        "verify"
    ));
}

/// An oversized `package.json` fails closed on the cap, never on a parse
/// of its bytes; a missing one still reads as absent.
#[tokio::test]
async fn oversize_and_missing_package_json() {
    use crate::deploy::tenant_read::MAX_CONFIG_BYTES;
    let guard_big = crate::testutil::TempDir::new("noite-pkg-big");
    let dir = guard_big.path().canonicalize().unwrap();
    std::fs::write(dir.join("package.json"), vec![b'x'; MAX_CONFIG_BYTES + 1]).unwrap();
    let err = read_package_json(&dir).await.unwrap_err().to_string();
    assert!(err.contains("over the"), "{err}");
    let guard_missing = crate::testutil::TempDir::new("noite-pkg-missing");
    assert!(
        read_package_json(&guard_missing.path().canonicalize().unwrap())
            .await
            .unwrap()
            .is_none()
    );
}
