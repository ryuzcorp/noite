/// The target driver, standing in where the real Cello would run: a fake
/// [`AttemptExecutor`] that walks the generation fence exactly like the
/// legacy stages do (Checking → Staging → Migrating → Activating, then
/// the guarded activation), so trigger → queued → driven → serving is
/// deterministic without a fleet.
mod driver {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use super::super::super::{
        drive_ready_targets_with, gate_bundle, AttemptExecutor, BundleGate, DeployTarget,
        DeployTrigger, DriveReport, LogState, PreparedAttempt, ProcMap,
    };
    use crate::api::tests::Harness;
    use crate::deployment_target::{
        advance_desired, ensure_preview_target, ensure_production_target, get_deployment,
        get_target, transition, try_activate, AdvanceOutcome, TargetDeployStatus, TargetIntent,
        TransitionOutcome,
    };

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[derive(Debug, Default)]
    struct FakeExecutor {
        walked: Mutex<Vec<(String, DeployTrigger)>>,
    }

    #[async_trait::async_trait]
    impl AttemptExecutor for FakeExecutor {
        async fn execute(
            &self,
            pool: &sqlx::SqlitePool,
            _cfg: &crate::config::Config,
            _procs: &ProcMap,
            _logs: &LogState,
            prepared: PreparedAttempt,
        ) -> anyhow::Result<()> {
            // The prepared row is already `Building` (the claim); walk it
            // through the remaining stages exactly as the legacy pipeline
            // would, then flip the route through the guarded activation.
            let fence = &prepared.fence;
            for next in [
                TargetDeployStatus::Checking,
                TargetDeployStatus::Staging,
                TargetDeployStatus::Migrating,
            ] {
                let outcome = transition(
                    pool,
                    &fence.target_id,
                    &fence.deployment_id,
                    fence.generation,
                    next,
                    None,
                )
                .await?;
                assert_eq!(outcome, TransitionOutcome::Applied, "{next:?} must apply");
            }
            assert_eq!(
                transition(
                    pool,
                    &fence.target_id,
                    &fence.deployment_id,
                    fence.generation,
                    TargetDeployStatus::Activating,
                    None,
                )
                .await?,
                TransitionOutcome::Applied
            );
            assert!(
                try_activate(
                    pool,
                    &fence.target_id,
                    &fence.deployment_id,
                    fence.generation,
                    None
                )
                .await?
                .is_applied(),
                "the current generation activates"
            );
            self.walked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((prepared.sha.clone(), prepared.trigger));
            Ok(())
        }
    }

    /// A harness whose S3 is the stateful stub, so tests lay tip bundles
    /// exactly where the push path would (`git/<slug>/<ref>/<sha>.bundle`).
    async fn driver_harness() -> (Harness, Arc<Mutex<BTreeMap<String, String>>>) {
        let (endpoint, objects) = crate::testutil::spawn_stateful_s3_stub().await;
        let harness = Harness::with_config(|cfg| {
            cfg.s3_endpoint = endpoint.clone();
            cfg.s3_public_endpoint = endpoint;
        })
        .await;
        crate::deployment_target::store::apply_schema(&harness.state.pool)
            .await
            .expect("targets schema");
        (harness, objects)
    }

    fn bundle_key(slug: &str, git_ref: &str, sha: &str) -> String {
        format!("git/{slug}/{git_ref}/{sha}.bundle")
    }

    /// Trigger → queued → driven → serving: the driver claims the queued
    /// row, proves the mirror holds the bundle, and walks it to the
    /// serving pointer through the guarded writers.
    #[tokio::test]
    async fn driver_drives_queued_attempt_to_serving() {
        let (harness, objects) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("driven").await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced {
            generation,
            deployment_id,
        } = advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
            .await
            .expect("advance")
        else {
            panic!("first advance must allocate");
        };
        objects.lock().unwrap().insert(
            bundle_key(&app.slug, "refs/heads/main", SHA_A),
            "bundle-bytes".to_string(),
        );
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 1
            }
        );
        assert_eq!(
            *executor.walked.lock().unwrap(),
            vec![(SHA_A.to_string(), DeployTrigger::Explicit)]
        );
        let row = get_deployment(pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.status, TargetDeployStatus::Serving);
        assert_eq!(row.generation, generation);
        let target = get_target(pool, &target.id)
            .await
            .expect("read")
            .expect("target");
        assert_eq!(target.serving_sha.as_deref(), Some(SHA_A));
        assert_eq!(
            target.serving_deployment_id.as_deref(),
            Some(deployment_id.as_str())
        );
    }

    /// A stop between claim and pipeline start ends the attempt
    /// cancelled: the token is registered when the row is created, so
    /// the endpoint signals a live run instead of closing the row
    /// itself (which the run would then fail on).
    #[tokio::test]
    async fn stop_between_claim_and_pipeline_start_cancels() {
        let (harness, objects) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("stopgap").await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                .await
                .expect("advance")
        else {
            panic!("first advance must allocate");
        };
        objects.lock().unwrap().insert(
            bundle_key(&app.slug, "refs/heads/main", SHA_A),
            "bundle-bytes".to_string(),
        );
        let row = get_deployment(pool, &deployment_id)
            .await
            .expect("read")
            .expect("queued row");
        let prepared = super::super::prepare_attempt(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.deploying,
            &row,
        )
        .await
        .expect("prepare")
        .expect("drivable");
        let deploy_id = prepared
            .deploy_id
            .clone()
            .expect("claim pre-creates the row");
        // The stop lands before the pipeline starts: a live token
        // answers, so the endpoint signals instead of closing the row
        // itself.
        assert_eq!(
            crate::deploy::cancel::CANCELS.cancel(&deploy_id),
            crate::deploy::cancel::CancelOutcome::Signalled
        );
        assert!(prepared
            .early_cancel
            .as_ref()
            .is_some_and(|token| token.is_cancelled()));
        // The pipeline observes the tripped token at its first step: the
        // attempt closes as cancelled, never failed.
        let mut progress = super::super::Progress {
            pool,
            app_id: &app.id,
            cancel: prepared.early_cancel.clone(),
            environment_id: None,
            sha: Some(SHA_A.to_string()),
            id: Some(deploy_id.clone()),
            step: "fetch",
        };
        progress
            .fail(&anyhow::anyhow!(crate::deploy::cancel::CANCELLED))
            .await
            .expect("record the stop");
        crate::edge::target_fence::fail(
            pool,
            &prepared.fence,
            true,
            crate::deploy::cancel::CANCELLED,
        )
        .await;
        let closed = get_deployment(pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(closed.status, TargetDeployStatus::Cancelled);
        let v1 = crate::db::get_deploy(pool, &app.id, &deploy_id)
            .await
            .expect("read")
            .expect("v1 row");
        assert_eq!(v1.status, crate::models::DeployStatus::Cancelled);
        crate::deploy::cancel::CANCELS.release(&deploy_id);
    }

    /// A duplicate tip run leaves no row at all: the fence coalesces
    /// onto the in-flight attempt before any row exists, so neither
    /// `prepare_rollback` nor `sweep_needs_tip` ever sees a phantom
    /// success for the SHA.
    #[tokio::test]
    async fn skip_same_sha_creates_no_row() {
        let (harness, _objects) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("skipless").await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced { .. } =
            advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                .await
                .expect("advance")
        else {
            panic!("first advance must allocate");
        };
        let app_id = app.id.clone();
        let key = format!("git/{}/refs/heads/main/{SHA_A}.bundle", app.slug);
        let claim = super::super::claim_owned(&harness.state.deploying, &app.id)
            .await
            .expect("claim");
        super::super::run_pipeline(
            pool,
            &harness.state.config,
            &harness.state.procs,
            &harness.state.logs,
            app,
            super::super::DeployTarget::Production,
            &key,
            "refs/heads/main",
            Some(SHA_A),
            DeployTrigger::Tip,
            None,
            None,
            claim,
            super::super::EnterMode::Auto,
        )
        .await;
        // A duplicate tip run leaves no row at all: the fence coalesces
        // onto the in-flight attempt before any row exists, so neither
        // `prepare_rollback` nor `sweep_needs_tip` ever sees a phantom
        // success for the SHA.
        let recent = crate::db::latest_deploy_status(pool, &app_id)
            .await
            .expect("read");
        assert!(recent.is_empty(), "got {recent:?}");
        assert!(crate::db::get_success_deploy(pool, &app_id, SHA_A, None)
            .await
            .expect("read")
            .is_none());
    }

    /// A tip run for the already-live SHA leaves no row and closes the
    /// attempt it advanced: nothing built, so neither the v1 history nor
    /// the attempt stays open behind the duplicate run.
    #[tokio::test]
    async fn already_at_sha_creates_no_row_and_closes_attempt() {
        let (harness, _objects) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("alreadyat").await;
        crate::db::mark_deploy_live(pool, &app.id, None, SHA_A)
            .await
            .expect("mark live");
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let app_id = app.id.clone();
        let key = format!("git/{}/refs/heads/main/{SHA_A}.bundle", app.slug);
        let claim = super::super::claim_owned(&harness.state.deploying, &app.id)
            .await
            .expect("claim");
        super::super::run_pipeline(
            pool,
            &harness.state.config,
            &harness.state.procs,
            &harness.state.logs,
            app,
            super::super::DeployTarget::Production,
            &key,
            "refs/heads/main",
            Some(SHA_A),
            DeployTrigger::Tip,
            None,
            None,
            claim,
            super::super::EnterMode::Auto,
        )
        .await;
        let recent = crate::db::latest_deploy_status(pool, &app_id)
            .await
            .expect("read");
        assert!(recent.is_empty(), "got {recent:?}");
        assert!(crate::db::get_success_deploy(pool, &app_id, SHA_A, None)
            .await
            .expect("read")
            .is_none());
        // The fresh attempt the run advanced closes as superseded: the
        // target already serves this commit, so the generation will never
        // drive.
        let attempt: Option<(String, String)> = sqlx::query_as(
            "SELECT id, status FROM target_deployment WHERE target_id = ? \
                 ORDER BY generation DESC LIMIT 1",
        )
        .bind(&target.id)
        .fetch_optional(pool)
        .await
        .expect("read");
        let (id, status) = attempt.expect("the run advanced an attempt");
        assert_eq!(status, TargetDeployStatus::Superseded.as_str(), "{id}");
    }

    /// The gate's four outcomes: a listed bundle is ready; a healthy
    /// but empty listing with a push mirror too cold to judge stays
    /// queued instead of failing; a failed mirror sync reads as a
    #[tokio::test]
    async fn gate_bundle_names_the_four_outcomes() {
        let (harness, objects) = driver_harness().await;
        let cfg = &harness.state.config;
        objects.lock().unwrap().insert(
            bundle_key("gate", "refs/heads/main", SHA_A),
            "bundle-bytes".to_string(),
        );
        assert_eq!(
            gate_bundle(cfg, &harness.state.wal, "gate", "refs/heads/main", SHA_A).await,
            BundleGate::Ready(bundle_key("gate", "refs/heads/main", SHA_A))
        );
        // Healthy listing, absent key, cold push mirror: not final.
        assert_eq!(
            gate_bundle(cfg, &harness.state.wal, "gate", "refs/heads/main", SHA_B).await,
            BundleGate::NotFinal
        );
        // A mirror sync failure reads as a store outage: unavailable.
        let mut offline = (**cfg).clone();
        offline.s3_endpoint = "http://127.0.0.1:1".to_string();
        let wal_offline = crate::git::git_store::build_wal(&offline);
        assert_eq!(
            gate_bundle(cfg, &wal_offline, "gate", "refs/heads/main", SHA_B).await,
            BundleGate::StoreUnavailable
        );
        // An unreadable endpoint is a store outage: unavailable.
        assert_eq!(
            gate_bundle(
                &offline,
                &harness.state.wal,
                "gate",
                "refs/heads/main",
                SHA_A
            )
            .await,
            BundleGate::StoreUnavailable
        );
    }

    /// A superseded row never drives: after a newer SHA advances, only
    /// the current generation's row is prepared, and the stale row is
    /// never handed to the pipeline.
    #[tokio::test]
    async fn driver_never_drives_superseded_rows() {
        let (harness, objects) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("superseded").await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced {
            deployment_id: old_id,
            ..
        } = advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
            .await
            .expect("advance aaa")
        else {
            panic!("must allocate");
        };
        let AdvanceOutcome::Advanced {
            deployment_id: new_id,
            ..
        } = advance_desired(pool, &target.id, SHA_B, TargetIntent::Deploy)
            .await
            .expect("advance bbb")
        else {
            panic!("newer SHA must allocate");
        };
        objects.lock().unwrap().insert(
            bundle_key(&app.slug, "refs/heads/main", SHA_B),
            "bundle-bytes".to_string(),
        );
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 1
            }
        );
        assert_eq!(
            *executor.walked.lock().unwrap(),
            vec![(SHA_B.to_string(), DeployTrigger::Explicit)]
        );
        assert_eq!(
            get_deployment(pool, &old_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Superseded
        );
        assert_eq!(
            get_deployment(pool, &new_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Serving
        );
    }

    /// Only rollbacks fail fast on a missing bundle: their SHA is
    /// historical, so a healthy listing without its tip bundle (every
    /// push prunes superseded bundles via `prune_old_bundles`) plus
    /// synced mirrors that cannot serve it is final. The driver closes
    /// the attempt as failed with the recovery instruction, so the
    /// next status read explains it instead of polling a row the idle
    /// driver will never drive.
    #[tokio::test]
    async fn driver_fails_a_bundleless_rollback_fast() {
        let (harness, _) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("pruned").await;
        let work = std::path::PathBuf::from(&harness.state.config.work_dir);
        // Warm mirrors with real history not containing the rollback
        // SHA: the production shape. (A push mirror too cold to judge
        // would stay queued instead — see
        // `rollback_waits_out_a_cold_push_mirror`.)
        let _ = seed_linear_mirror(&work, &app.slug).await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        // Healthy store, no bundle: the previous push pruned it.
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, SHA_A, TargetIntent::Rollback)
                .await
                .expect("advance")
        else {
            panic!("must allocate");
        };
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 0
            }
        );
        assert!(executor.walked.lock().unwrap().is_empty());
        let row = get_deployment(pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.status, TargetDeployStatus::Failed);
        let error = row.error.expect("a failed attempt names its cause");
        assert!(
            error.contains(&SHA_A[..12]) && error.contains("the rollback target is unavailable"),
            "actionable cause, got: {error}"
        );
    }
    /// R2(a): a row surviving to boot is the last good pins, never a
    /// stale marker. A failing reactivate keeps the row and re-holds
    /// the route (the target keeps answering 503); the next boot
    /// reactivates the row's pins and clears the row — with no
    /// in-flight attempt anywhere in either leg.
    #[tokio::test]
    async fn boot_restore_reactivates_last_good_pins_and_holds_on_failure() {
        let fixture_dir =
            std::env::temp_dir().join(format!("noite-divert-boot-{}", crate::models::new_id()));
        std::fs::create_dir_all(&fixture_dir).expect("temp dir");
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fake-cello-divert.sh");
        std::os::unix::fs::symlink(&fixture, fixture_dir.join("cello"))
            .expect("symlink fake cello");
        let harness = Harness::with_config(|cfg| {
            cfg.cello_bin = fixture_dir.join("cello").to_string_lossy().into_owned();
            cfg.caddy_admin_url = "http://127.0.0.1:9".into();
            cfg.routes_path = fixture_dir
                .join("routes.json")
                .to_string_lossy()
                .into_owned();
        })
        .await;
        crate::deployment_target::store::apply_schema(&harness.state.pool)
            .await
            .expect("targets schema");
        let pool = &harness.state.pool;
        let app = harness.seed_app("divertrestore").await;
        crate::db::mark_deploy_live(
            pool,
            &app.id,
            None,
            "0000000000000000000000000000000000000000",
        )
        .await
        .expect("mark live");
        let host = format!(
            "divertrestore.{}",
            harness.state.config.tenant_bases()[0].to_lowercase()
        );
        // Sanity: the table carries the route while the target is open.
        crate::edge::edge_table::push_routes(pool, &harness.state.config)
            .await
            .expect("push");
        let raw =
            std::fs::read_to_string(fixture_dir.join("routes.json")).expect("route table written");
        let table: crate::edge::edge_table::EdgeTable =
            serde_json::from_str(&raw).expect("route table");
        assert!(
            table.exact.contains_key(&host),
            "{host} must route while the target is open"
        );
        crate::deployment_target::record_divert_hold(
            pool,
            &format!("app:{}", app.id),
            &app.id,
            None,
            r#"[["w","good"]]"#,
            "w",
        )
        .await
        .expect("record");
        // A failing reactivate keeps the row and re-holds the route.
        std::fs::write(fixture_dir.join("activate.fail"), "boom").expect("fail file");
        super::super::restore_interrupted_diverts(pool, &harness.state.config).await;
        assert_eq!(
            crate::deployment_target::list_divert_holds(pool)
                .await
                .expect("list")
                .len(),
            1,
            "a failed reactivate keeps the row"
        );
        crate::edge::edge_table::push_routes(pool, &harness.state.config)
            .await
            .expect("push");
        let raw =
            std::fs::read_to_string(fixture_dir.join("routes.json")).expect("route table written");
        let table: crate::edge::edge_table::EdgeTable =
            serde_json::from_str(&raw).expect("route table");
        assert!(
            !table.exact.contains_key(&host),
            "{host} must stay held (503) after a failed reactivate"
        );
        // The next boot reactivates the row's pins and clears the row.
        std::fs::remove_file(fixture_dir.join("activate.fail")).expect("clear fail file");
        super::super::restore_interrupted_diverts(pool, &harness.state.config).await;
        assert!(
            crate::deployment_target::list_divert_holds(pool)
                .await
                .expect("list")
                .is_empty(),
            "a successful reactivate clears the row"
        );
        let argv = std::fs::read_to_string(fixture_dir.join("argv.log")).unwrap_or_default();
        assert!(
            argv.lines().any(|line| line.starts_with("activate ")
                && line.contains("w=good")
                && line.contains("--primary w")),
            "boot reactivates the row's last good pins, got: {argv}"
        );
        crate::edge::edge_table::release_target(&crate::edge::edge_table::HeldTarget::App(
            app.id.clone(),
        ));
        let _ = std::fs::remove_dir_all(&fixture_dir);
    }

    /// R2(b): a divert starting on a row inherits the row's pins — the
    /// current pointer may already be the failed generation — and never
    /// captures or overwrites the row. The resolved pins are what a
    /// later failure reactivates, so they must be the last good ones.
    #[tokio::test]
    async fn divert_inherits_row_pins_without_capturing_or_overwriting() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        crate::deployment_target::store::apply_schema(&pool)
            .await
            .expect("targets schema");

        let dir =
            std::env::temp_dir().join(format!("noite-divert-inherit-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fake-cello-divert.sh");
        std::os::unix::fs::symlink(&fixture, dir.join("cello")).expect("symlink fake cello");
        // The pointer serves a failed generation the row must not pick up.
        std::fs::write(
            dir.join("versions.json"),
            r#"{"script":"w","version":"failed","current":true,"serving":{"script_name":"w"}}"#,
        )
        .expect("versions fixture");
        crate::deployment_target::record_divert_hold(
            &pool,
            "app:hold-inherit",
            "app-hold-inherit",
            None,
            r#"[["w","good"]]"#,
            "w",
        )
        .await
        .expect("record");
        let resolved = super::super::inherited_divert_pins(&pool, "app:hold-inherit")
            .await
            .expect("resolve");
        assert_eq!(
            resolved,
            Some((vec![("w".to_string(), "good".to_string())], "w".to_string())),
            "the row's last good pins win over the current pointer"
        );
        assert!(
            !dir.join("argv.log").exists(),
            "resolving inherited pins never shells out to capture"
        );
        let row = crate::deployment_target::get_divert_hold(&pool, "app:hold-inherit")
            .await
            .expect("read")
            .expect("row survives");
        assert_eq!(row.pins_json, r#"[["w","good"]]"#);
        assert_eq!(
            super::super::inherited_divert_pins(&pool, "app:missing")
                .await
                .expect("resolve"),
            None,
            "no row means capture-and-record as before"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R2(c): only the deploy that created a hold releases it on its
    /// early-failure paths. An inherited hold (no fresh record, but a
    /// hold and pins from the row) restores instead; without a divert
    /// the release is a no-op as before.
    #[test]
    fn activate_failure_restores_only_inherited_holds() {
        use crate::edge::edge_table::{HeldTarget, RouteHold};
        let pins = Some((vec![("w".to_string(), "good".to_string())], "w".to_string()));
        let held = RouteHold::hold(HeldTarget::App("predicate-test-target".to_string()));
        let route_hold = Some(held);
        let no_hold: Option<RouteHold> = None;
        assert!(super::super::activate_failure_restores_inherited_hold(
            false,
            &route_hold,
            &pins
        ));
        assert!(!super::super::activate_failure_restores_inherited_hold(
            true,
            &route_hold,
            &pins
        ));
        assert!(!super::super::activate_failure_restores_inherited_hold(
            false, &no_hold, &pins
        ));
        assert!(!super::super::activate_failure_restores_inherited_hold(
            false,
            &route_hold,
            &None
        ));
    }

    /// A deploy whose bundle simply hasn't landed yet stays queued:
    /// reconcile and trigger paths queue the row before the mirror
    /// push lays the bundle, and failing it would record a spurious
    /// failure for every mirrored push. Once the bundle appears the
    /// next tick drives it.
    #[tokio::test]
    async fn driver_holds_deploy_rows_until_the_bundle_lands() {
        let (harness, objects) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("landing").await;
        let work = std::path::PathBuf::from(&harness.state.config.work_dir);
        // Warm mirrors without the deploy SHA: the first tick reads a
        // true Missing (not a cold mirror), and still waits.
        let _ = seed_linear_mirror(&work, &app.slug).await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                .await
                .expect("advance")
        else {
            panic!("must allocate");
        };
        // No bundle yet: the row waits, it does not fail.
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 0
            }
        );
        assert!(executor.walked.lock().unwrap().is_empty());
        assert_eq!(
            get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Queued
        );
        // The mirror push lands the bundle: the next tick drives it.
        objects.lock().unwrap().insert(
            bundle_key(&app.slug, "refs/heads/main", SHA_A),
            "bundle-bytes".to_string(),
        );
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 1
            }
        );
        assert_eq!(
            get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Serving
        );
    }

    /// A deploy row that outlives the missing-bundle grace closes as
    /// failed: the commit provably never reached the ref, so leaving
    /// it queued would wedge it the way rollbacks used to wedge.
    #[tokio::test]
    async fn driver_fails_graceless_deploy_rows() {
        let (harness, _) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("graceless").await;
        let work = std::path::PathBuf::from(&harness.state.config.work_dir);
        // Warm mirrors without the deploy SHA: a true Missing, final
        // once the row outlives the grace.
        let _ = seed_linear_mirror(&work, &app.slug).await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                .await
                .expect("advance")
        else {
            panic!("must allocate");
        };
        // Older than the default 15-minute grace, and still no bundle.
        sqlx::query("UPDATE target_deployment SET created_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00.000Z")
            .bind(&deployment_id)
            .execute(pool)
            .await
            .expect("backdate");
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 0
            }
        );
        assert!(executor.walked.lock().unwrap().is_empty());
        let row = get_deployment(pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.status, TargetDeployStatus::Failed);
        let error = row.error.expect("a failed attempt names its cause");
        assert!(
            error.contains(&SHA_A[..12])
                && error.contains("never reached refs/heads/main")
                && error.contains("15 min"),
            "actionable cause, got: {error}"
        );
    }

    /// Inside the grace the row still waits: a row created a minute
    /// ago with no bundle yet is the normal reconcile-before-mirror
    /// ordering, not a failure.
    #[tokio::test]
    async fn driver_holds_deploy_rows_inside_the_grace() {
        let (harness, _) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("ingrace").await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                .await
                .expect("advance")
        else {
            panic!("must allocate");
        };
        let recent = (chrono::Utc::now() - chrono::Duration::seconds(60))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE target_deployment SET created_at = ? WHERE id = ?")
            .bind(&recent)
            .bind(&deployment_id)
            .execute(pool)
            .await
            .expect("backdate");
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 0
            }
        );
        assert!(executor.walked.lock().unwrap().is_empty());
        assert_eq!(
            get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Queued
        );
    }

    /// A store outage only defers the close: even a row far older than
    /// `missing_bundle_grace_s` stays queued while the listing itself
    /// fails (wall-clock age keeps accruing, so it would close on the
    /// first healthy tick). It drives, or fails on its merits, once
    /// the store answers again.
    #[tokio::test]
    async fn driver_retries_aged_rows_through_a_store_outage() {
        let harness = Harness::with_config(|cfg| {
            cfg.s3_endpoint = "http://127.0.0.1:1".to_string();
            cfg.s3_public_endpoint = "http://127.0.0.1:1".to_string();
        })
        .await;
        crate::deployment_target::store::apply_schema(&harness.state.pool)
            .await
            .expect("targets schema");
        let pool = &harness.state.pool;
        let app = harness.seed_app("oldoutage").await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                .await
                .expect("advance")
        else {
            panic!("must allocate");
        };
        sqlx::query("UPDATE target_deployment SET created_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00.000Z")
            .bind(&deployment_id)
            .execute(pool)
            .await
            .expect("backdate");
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 0
            }
        );
        assert!(executor.walked.lock().unwrap().is_empty());
        assert_eq!(
            get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Queued
        );
    }

    /// A deploy that outlives the grace with no resolvable ref closes
    /// too: when the push mirror has nothing to judge (a first mirror
    /// push that never arrives), the commit provably never reached the
    /// runner, so staying queued would wedge it silently. Rollbacks in
    /// the same state keep waiting (see
    /// `rollback_waits_out_a_cold_push_mirror`).
    #[tokio::test]
    async fn driver_fails_graceless_deploys_without_a_ref() {
        let (harness, _) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("noref").await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                .await
                .expect("advance")
        else {
            panic!("must allocate");
        };
        // No mirrors at all, and older than the default grace: the
        // sync rebuilds nothing from the empty store, so there is no
        // ref to judge — and the row is old enough to call it final.
        sqlx::query("UPDATE target_deployment SET created_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00.000Z")
            .bind(&deployment_id)
            .execute(pool)
            .await
            .expect("backdate");
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 0
            }
        );
        assert!(executor.walked.lock().unwrap().is_empty());
        let row = get_deployment(pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.status, TargetDeployStatus::Failed);
        let error = row.error.expect("a failed attempt names its cause");
        assert!(
            error.contains(&SHA_A[..12]) && error.contains("never reached"),
            "actionable cause, got: {error}"
        );
    }

    /// A store outage still retries: when the listing itself fails the
    /// driver cannot tell "pruned" from "unreachable", so the row stays
    /// queued for a later tick instead of failing.
    #[tokio::test]
    async fn driver_retries_queued_rows_through_a_store_outage() {
        let harness = Harness::with_config(|cfg| {
            cfg.s3_endpoint = "http://127.0.0.1:1".to_string();
            cfg.s3_public_endpoint = "http://127.0.0.1:1".to_string();
        })
        .await;
        crate::deployment_target::store::apply_schema(&harness.state.pool)
            .await
            .expect("targets schema");
        let pool = &harness.state.pool;
        let app = harness.seed_app("outage").await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, SHA_A, TargetIntent::Rollback)
                .await
                .expect("advance")
        else {
            panic!("must allocate");
        };
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 0
            }
        );
        assert!(executor.walked.lock().unwrap().is_empty());
        assert_eq!(
            get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Queued
        );
    }

    /// A rollback past the previous push still drives when the local
    /// bare mirror holds the SHA: the pipeline skips the S3 download
    /// on a warm mirror, so the driver's gate accepts the mirror as
    /// proof instead of demanding the pruned tip bundle.
    #[tokio::test]
    async fn rollback_to_a_pruned_sha_drives_from_the_warm_mirror() {
        use std::time::Duration;

        let (harness, _) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("warmmirror").await;
        // A real commit in the app's bare mirror, the way the receive
        // path leaves history behind: no S3 bundle is laid for it.
        let src = harness.dir.join("src");
        std::fs::create_dir_all(&src).expect("src dir");
        std::fs::write(src.join("index.txt"), "warm").expect("write");
        async fn git(src: &std::path::Path, args: Vec<String>) -> String {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            crate::host::exec::run_cmd(
                "git",
                &refs,
                Some(src),
                &[("GIT_CONFIG_NOSYSTEM", "1")],
                Duration::from_secs(30),
            )
            .await
            .expect("git")
        }
        git(
            &src,
            vec!["init".to_string(), "-b".to_string(), "main".to_string()],
        )
        .await;
        git(&src, vec!["add".to_string(), ".".to_string()]).await;
        git(
            &src,
            vec![
                "-c".to_string(),
                "user.email=test@example.com".to_string(),
                "-c".to_string(),
                "user.name=test".to_string(),
                "commit".to_string(),
                "-m".to_string(),
                "warm".to_string(),
            ],
        )
        .await;
        let sha = git(&src, vec!["rev-parse".to_string(), "HEAD".to_string()]).await;
        let sha = sha.trim().to_lowercase();
        assert_eq!(sha.len(), 40, "a real commit SHA, got {sha:?}");
        // Both mirrors, the way the receive path leaves them: the push
        // mirror keeps the real refs, the deploy mirror the objects the
        // pipeline reads.
        let work = std::path::PathBuf::from(&harness.state.config.work_dir);
        for dir in ["repos", "git-http"] {
            let bare = work.join(dir).join(format!("{}.git", app.slug));
            std::fs::create_dir_all(bare.parent().expect("mirror dir")).expect("mirror dir");
            crate::host::exec::run_cmd(
                "git",
                &[
                    "clone",
                    "--bare",
                    &src.to_string_lossy(),
                    &bare.to_string_lossy(),
                ],
                None,
                &[("GIT_CONFIG_NOSYSTEM", "1")],
                Duration::from_secs(30),
            )
            .await
            .expect("clone bare");
        }
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, &sha, TargetIntent::Rollback)
                .await
                .expect("advance")
        else {
            panic!("must allocate");
        };
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 1
            }
        );
        assert_eq!(
            *executor.walked.lock().unwrap(),
            vec![(sha.clone(), DeployTrigger::Rollback)]
        );
        assert_eq!(
            get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Serving
        );
    }

    /// Both mirrors seeded the way the receive path leaves them: the
    /// push mirror (`git-http/<slug>.git`) holds the real pushed refs
    /// and the deploy mirror (`repos/<slug>.git`) holds the same
    /// objects. No S3 bundle is laid for either commit.
    /// Returns `(main_sha, feature_sha)` for a `main` tip with
    /// `refs/heads/feature` one commit ahead.
    async fn seed_mirror_with_branch(work_dir: &std::path::Path, slug: &str) -> (String, String) {
        use std::time::Duration;

        async fn git(dir: &std::path::Path, args: Vec<String>) -> String {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            crate::host::exec::run_cmd(
                "git",
                &refs,
                Some(dir),
                &[("GIT_CONFIG_NOSYSTEM", "1")],
                Duration::from_secs(30),
            )
            .await
            .expect("git")
        }
        let src = work_dir.join(format!("{slug}-src"));
        std::fs::create_dir_all(&src).expect("src dir");
        std::fs::write(src.join("index.txt"), "base").expect("write");
        git(
            &src,
            vec!["init".to_string(), "-b".to_string(), "main".to_string()],
        )
        .await;
        git(&src, vec!["add".to_string(), ".".to_string()]).await;
        git(
            &src,
            vec![
                "-c".to_string(),
                "user.email=test@example.com".to_string(),
                "-c".to_string(),
                "user.name=test".to_string(),
                "commit".to_string(),
                "-m".to_string(),
                "base".to_string(),
            ],
        )
        .await;
        git(
            &src,
            vec![
                "checkout".to_string(),
                "-b".to_string(),
                "feature".to_string(),
            ],
        )
        .await;
        std::fs::write(src.join("index.txt"), "feature").expect("write");
        git(&src, vec!["add".to_string(), ".".to_string()]).await;
        git(
            &src,
            vec![
                "-c".to_string(),
                "user.email=test@example.com".to_string(),
                "-c".to_string(),
                "user.name=test".to_string(),
                "commit".to_string(),
                "-m".to_string(),
                "feature".to_string(),
            ],
        )
        .await;
        let main_sha = git(&src, vec!["rev-parse".to_string(), "main".to_string()]).await;
        let feature_sha = git(&src, vec!["rev-parse".to_string(), "feature".to_string()]).await;
        // Both mirrors, the way the receive path leaves them: the push
        // mirror keeps the real refs, the deploy mirror the objects the
        // pipeline reads.
        for dir in ["repos", "git-http"] {
            let bare = work_dir.join(dir).join(format!("{slug}.git"));
            std::fs::create_dir_all(bare.parent().expect("mirror dir")).expect("mirror dir");
            let (src_s, bare_s) = (
                src.to_string_lossy().into_owned(),
                bare.to_string_lossy().into_owned(),
            );
            git(
                work_dir,
                vec![
                    "-c".to_string(),
                    "protocol.file.allow=always".to_string(),
                    "clone".to_string(),
                    "--bare".to_string(),
                    src_s,
                    bare_s,
                ],
            )
            .await;
        }
        (
            main_sha.trim().to_lowercase(),
            feature_sha.trim().to_lowercase(),
        )
    }

    /// Three linear commits on `main` in both mirrors, the way the
    /// receive path leaves them: no S3 bundle is laid for any of them.
    /// Returns `(a, b, c)` oldest first.
    async fn seed_linear_mirror(
        work_dir: &std::path::Path,
        slug: &str,
    ) -> (String, String, String) {
        use std::time::Duration;

        async fn git(dir: &std::path::Path, args: Vec<String>) -> String {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            crate::host::exec::run_cmd(
                "git",
                &refs,
                Some(dir),
                &[("GIT_CONFIG_NOSYSTEM", "1")],
                Duration::from_secs(30),
            )
            .await
            .expect("git")
        }
        let src = work_dir.join(format!("{slug}-linear-src"));
        std::fs::create_dir_all(&src).expect("src dir");
        git(
            &src,
            vec!["init".to_string(), "-b".to_string(), "main".to_string()],
        )
        .await;
        // A closure would borrow `src` while its future outlives the
        // call; the per-commit helper below takes the dir instead.
        async fn commit_one(dir: &std::path::Path, body: &str) -> String {
            use std::time::Duration;
            async fn git(dir: &std::path::Path, args: Vec<String>) -> String {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                crate::host::exec::run_cmd(
                    "git",
                    &refs,
                    Some(dir),
                    &[("GIT_CONFIG_NOSYSTEM", "1")],
                    Duration::from_secs(30),
                )
                .await
                .expect("git")
            }
            std::fs::write(dir.join("index.txt"), body).expect("write");
            git(dir, vec!["add".to_string(), ".".to_string()]).await;
            git(
                dir,
                vec![
                    "-c".to_string(),
                    "user.email=test@example.com".to_string(),
                    "-c".to_string(),
                    "user.name=test".to_string(),
                    "commit".to_string(),
                    "-m".to_string(),
                    body.to_string(),
                ],
            )
            .await;
            git(dir, vec!["rev-parse".to_string(), "HEAD".to_string()]).await
        }
        let a = commit_one(&src, "a").await;
        let b = commit_one(&src, "b").await;
        let c = commit_one(&src, "c").await;
        for dir in ["repos", "git-http"] {
            let bare = work_dir.join(dir).join(format!("{slug}.git"));
            std::fs::create_dir_all(bare.parent().expect("mirror dir")).expect("mirror dir");
            let (src_s, bare_s) = (
                src.to_string_lossy().into_owned(),
                bare.to_string_lossy().into_owned(),
            );
            git(
                work_dir,
                vec![
                    "-c".to_string(),
                    "protocol.file.allow=always".to_string(),
                    "clone".to_string(),
                    "--bare".to_string(),
                    src_s,
                    bare_s,
                ],
            )
            .await;
        }
        let clean = |s: String| s.trim().to_lowercase();
        (clean(a), clean(b), clean(c))
    }

    /// The mirror fallback is bound to the target's ref: a production
    /// rollback to a preview-only commit fails fast instead of
    /// building a SHA that was never on `main`'s history.
    #[tokio::test]
    async fn production_rollback_refuses_preview_only_commits() {
        let (harness, _) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("refscope").await;
        let work = std::path::PathBuf::from(&harness.state.config.work_dir);
        let (_main_sha, feature_sha) = seed_mirror_with_branch(&work, &app.slug).await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, &feature_sha, TargetIntent::Rollback)
                .await
                .expect("advance")
        else {
            panic!("must allocate");
        };
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 0
            }
        );
        assert!(executor.walked.lock().unwrap().is_empty());
        let row = get_deployment(pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.status, TargetDeployStatus::Failed);
        let error = row.error.expect("a failed attempt names its cause");
        assert!(
            error.contains("the rollback target is unavailable"),
            "actionable cause, got: {error}"
        );
    }

    /// The same preview-only commit drives on its own preview target:
    /// the gate follows the target's ref, so a preview rollback to a
    /// SHA on the preview ref's history is served from the warm
    /// mirror.
    #[tokio::test]
    async fn preview_rollback_drives_from_its_own_ref_history() {
        let (harness, _) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("ownref").await;
        let work = std::path::PathBuf::from(&harness.state.config.work_dir);
        let (_main_sha, feature_sha) = seed_mirror_with_branch(&work, &app.slug).await;
        let env = crate::db::create_environment(
            pool,
            &harness.state.config,
            crate::db::NewEnvironment {
                app_id: &app.id,
                slug: &app.slug,
                label: "feature",
                kind: crate::models::EnvironmentKind::Branch,
                git_ref: "refs/heads/feature",
                created_by: "local",
                listen: 31222,
                internal: 31223,
            },
        )
        .await
        .expect("preview environment");
        assert_eq!(env.git_ref, "refs/heads/feature");
        let target = ensure_preview_target(pool, &app.id, "refs/heads/feature")
            .await
            .expect("preview target");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, &feature_sha, TargetIntent::Rollback)
                .await
                .expect("advance")
        else {
            panic!("must allocate");
        };
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 1
            }
        );
        assert_eq!(
            *executor.walked.lock().unwrap(),
            vec![(feature_sha.clone(), DeployTrigger::Rollback)]
        );
        let target = get_target(pool, &target.id)
            .await
            .expect("read")
            .expect("target");
        assert_eq!(target.serving_sha.as_deref(), Some(feature_sha.as_str()));
        assert_eq!(
            get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Serving
        );
    }

    /// A preview ref drives while `main` is still unborn: the probe
    /// judges the target ref itself, not HEAD, so a dangling HEAD
    /// with a live preview ref still serves. A HEAD-only check would
    /// leave this row queued until the grace.
    #[tokio::test]
    async fn preview_drives_while_main_is_unborn() {
        use std::time::Duration;

        let (harness, _) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("unbornmain").await;
        let work = std::path::PathBuf::from(&harness.state.config.work_dir);
        let (_main_sha, feature_sha) = seed_mirror_with_branch(&work, &app.slug).await;
        // Unborn main on the push mirror only: delete the ref and
        // point HEAD at it, the way a feature-only repo looks.
        let push = work.join("git-http").join(format!("{}.git", app.slug));
        let git_dir = format!("--git-dir={}", push.display());
        for args in [
            vec!["update-ref", "-d", "refs/heads/main"],
            vec!["symbolic-ref", "HEAD", "refs/heads/main"],
        ] {
            let mut refs = vec![git_dir.as_str()];
            refs.extend(args.iter().copied());
            crate::host::exec::run_cmd(
                "git",
                &refs,
                None,
                &[("GIT_CONFIG_NOSYSTEM", "1")],
                Duration::from_secs(30),
            )
            .await
            .expect("reshape push mirror");
        }
        let env = crate::db::create_environment(
            pool,
            &harness.state.config,
            crate::db::NewEnvironment {
                app_id: &app.id,
                slug: &app.slug,
                label: "feature",
                kind: crate::models::EnvironmentKind::Branch,
                git_ref: "refs/heads/feature",
                created_by: "local",
                listen: 31224,
                internal: 31225,
            },
        )
        .await
        .expect("preview environment");
        assert_eq!(env.git_ref, "refs/heads/feature");
        let target = ensure_preview_target(pool, &app.id, "refs/heads/feature")
            .await
            .expect("preview target");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, &feature_sha, TargetIntent::Deploy)
                .await
                .expect("advance")
        else {
            panic!("must allocate");
        };
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 1
            }
        );
        assert_eq!(
            get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Serving
        );
    }

    /// Rolling forward between rollbacks drives: with `main` at C,
    /// roll back to B, then A, then B again. The deploy mirror's
    /// `main` tracks the last deploy (B, then A), so ancestry read
    /// there would fail the final roll-forward; ancestry against the
    /// push mirror's real refs keeps it drivable.
    #[tokio::test]
    async fn rollback_forward_between_rollbacks_drives() {
        use std::time::Duration;

        async fn move_deploy_main(work_dir: &std::path::Path, slug: &str, sha: &str) {
            let bare = work_dir.join("repos").join(format!("{slug}.git"));
            crate::host::exec::run_cmd(
                "git",
                &[
                    &format!("--git-dir={}", bare.display()),
                    "update-ref",
                    "refs/heads/main",
                    sha,
                ],
                None,
                &[],
                Duration::from_secs(30),
            )
            .await
            .expect("move deploy main");
        }
        let (harness, _) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("rollforward").await;
        let work = std::path::PathBuf::from(&harness.state.config.work_dir);
        let (a, b, c) = seed_linear_mirror(&work, &app.slug).await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let executor = Arc::new(FakeExecutor::default());
        for (sha, intent) in [
            (c.as_str(), TargetIntent::Deploy),
            (b.as_str(), TargetIntent::Rollback),
            (a.as_str(), TargetIntent::Rollback),
            (b.as_str(), TargetIntent::Rollback),
        ] {
            let AdvanceOutcome::Advanced { .. } = advance_desired(pool, &target.id, sha, intent)
                .await
                .expect("advance")
            else {
                panic!("must allocate");
            };
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 1
                },
                "rollback to {sha} must drive"
            );
            // `materialize_bundle` force-moves the deploy mirror's ref
            // to whatever just deployed — never the push mirror's.
            move_deploy_main(&work, &app.slug, sha).await;
        }
        assert_eq!(
            *executor.walked.lock().unwrap(),
            vec![
                (c.clone(), DeployTrigger::Explicit),
                (b.clone(), DeployTrigger::Rollback),
                (a.clone(), DeployTrigger::Rollback),
                (b.clone(), DeployTrigger::Rollback),
            ]
        );
        let target = get_target(pool, &target.id)
            .await
            .expect("read")
            .expect("target");
        assert_eq!(target.serving_sha.as_deref(), Some(b.as_str()));
    }

    /// A wiped push mirror never fails a rollback: with no resolvable
    /// HEAD the probe cannot judge history, so the row stays queued
    /// with no error. Once the mirror is rebuilt the next tick drives
    /// it — the disaster-recovery shape (wipe/restore), where operators
    /// roll back before any git request re-touches the slug.
    #[tokio::test]
    async fn rollback_waits_out_a_cold_push_mirror() {
        use std::time::Duration;

        let (harness, _) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("coldmirror").await;
        let work = std::path::PathBuf::from(&harness.state.config.work_dir);
        let (_a, b, _c) = seed_linear_mirror(&work, &app.slug).await;
        // Post-wipe state: the push mirror is gone and the stub store
        // holds no manifest, so the sync rebuilds nothing.
        std::fs::remove_dir_all(work.join("git-http").join(format!("{}.git", app.slug)))
            .expect("wipe push mirror");
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, &b, TargetIntent::Rollback)
                .await
                .expect("advance")
        else {
            panic!("must allocate");
        };
        let executor = Arc::new(FakeExecutor::default());
        let tick = |executor: Arc<FakeExecutor>| {
            drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor,
            )
        };
        let report = tick(executor.clone()).await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 0
            }
        );
        assert!(executor.walked.lock().unwrap().is_empty());
        let row = get_deployment(pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.status, TargetDeployStatus::Queued);
        assert_eq!(row.error, None);
        // The mirror rebuilt (what the sync restores from the store):
        // clear the empty shell the cold sync left behind, then lay
        // the real refs. The next tick drives the rollback.
        let src = work.join(format!("{}-linear-src", app.slug));
        let bare = work.join("git-http").join(format!("{}.git", app.slug));
        std::fs::remove_dir_all(&bare).ok();
        std::fs::create_dir_all(bare.parent().expect("mirror dir")).expect("mirror dir");
        crate::host::exec::run_cmd(
            "git",
            &[
                "clone",
                "--bare",
                &src.to_string_lossy(),
                &bare.to_string_lossy(),
            ],
            None,
            &[("GIT_CONFIG_NOSYSTEM", "1")],
            Duration::from_secs(30),
        )
        .await
        .expect("rebuild push mirror");
        let report = tick(executor.clone()).await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 1
            }
        );
        assert_eq!(
            get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Serving
        );
    }

    /// A row already adopted to `Building` is left to its owner: the
    /// driver never reaches the gate for non-queued rows, so the tick
    /// leaves the adopted attempt untouched. The gate-to-close
    /// interleave itself (an adoption landing between the gate and
    /// `fail_if_queued`) is covered at the store level by
    /// `fail_if_queued_only_closes_still_queued_rows` — the gate
    /// offers no deterministic hook to land an adoption mid-flight
    /// without test-only production plumbing.
    #[tokio::test]
    async fn adopted_building_rows_are_left_to_their_owner() {
        let (harness, _) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("adopted").await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, SHA_A, TargetIntent::Rollback)
                .await
                .expect("advance")
        else {
            panic!("must allocate");
        };
        // A concurrent explicit run coalesces onto the queued row and
        // adopts it, exactly like a legacy branch deploy racing the
        // driver tick.
        assert!(matches!(
            crate::edge::target_fence::enter(
                pool,
                &app,
                &DeployTarget::Production,
                SHA_A,
                DeployTrigger::Explicit,
            )
            .await
            .expect("fence enter"),
            crate::edge::target_fence::FenceEnter::Proceed(_)
        ));
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 0,
                driven: 0
            }
        );
        assert!(executor.walked.lock().unwrap().is_empty());
        let row = get_deployment(pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.status, TargetDeployStatus::Building);
        assert_eq!(row.error, None);
    }

    /// A rollback attempt keeps its intent into the pipeline: the driver
    /// claims the production lane for operator authority, and the pin
    /// the rollback recorded beforehand is untouched by the drive.
    #[tokio::test]
    async fn rollback_attempt_claims_the_production_lane() {
        use crate::deployment_target::record_pin;
        use crate::deployment_target::status::PinReason;

        let (harness, objects) = driver_harness().await;
        let pool = &harness.state.pool;
        let app = harness.seed_app("rollback").await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        record_pin(pool, &target.id, PinReason::Rollback, SHA_A)
            .await
            .expect("pin the rejected tip");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(pool, &target.id, SHA_B, TargetIntent::Rollback)
                .await
                .expect("advance rollback")
        else {
            panic!("must allocate");
        };
        objects.lock().unwrap().insert(
            bundle_key(&app.slug, "refs/heads/main", SHA_B),
            "bundle-bytes".to_string(),
        );
        let executor = Arc::new(FakeExecutor::default());
        let report = drive_ready_targets_with(
            pool,
            &harness.state.config,
            &harness.state.wal,
            &harness.state.procs,
            &harness.state.logs,
            &harness.state.deploying,
            executor.clone(),
        )
        .await;
        assert_eq!(
            report,
            DriveReport {
                checked: 1,
                driven: 1
            }
        );
        assert_eq!(
            *executor.walked.lock().unwrap(),
            vec![(SHA_B.to_string(), DeployTrigger::Rollback)]
        );
        // The pin survives the drive: reconciliation still cannot redeploy
        // the rejected tip while the rollback serves.
        let target = get_target(pool, &target.id)
            .await
            .expect("read")
            .expect("target");
        assert_eq!(target.pinned_sha.as_deref(), Some(SHA_A));
        assert_eq!(target.serving_sha.as_deref(), Some(SHA_B));
        assert_eq!(
            get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Serving
        );
    }
}

/// A crash after sweep_orphaned_attempts committed but before the
/// follow-up cleanup ran must not strand the deploy: the next boot
/// reselects the sweep-failed attempt and finishes the same guarded
/// cleanup, and repeating recovery changes nothing.
#[tokio::test]
async fn boot_recovery_resumes_after_crash_between_sweep_and_cleanup() {
    use crate::deployment_target::{
        advance_desired, ensure_production_target, get_deployment, record_attempt_deploy_id,
        transition, AdvanceOutcome, TargetDeployStatus, TargetIntent, TransitionOutcome,
    };
    let harness = crate::api::tests::Harness::new().await;
    let pool = &harness.state.pool;
    crate::deployment_target::store::apply_schema(pool)
        .await
        .expect("targets schema");
    let app = harness.seed_app("restartcrash").await;
    let target = ensure_production_target(pool, &app.id)
        .await
        .expect("target");
    let sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let AdvanceOutcome::Advanced {
        generation,
        deployment_id,
    } = advance_desired(pool, &target.id, sha, TargetIntent::Deploy)
        .await
        .expect("advance")
    else {
        panic!("first advance must allocate");
    };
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
    sqlx::query("INSERT INTO void_deploy_event (deployment_id, seq, event_json) VALUES (?, 1, ?)")
        .bind(&deployment_id)
        .bind(r#"{"event":"start"}"#)
        .execute(pool)
        .await
        .expect("event");
    sqlx::query("UPDATE target_deployment SET updated_at = ? WHERE id = ?")
        .bind("2020-01-01T00:00:00.000Z")
        .bind(&deployment_id)
        .execute(pool)
        .await
        .expect("backdate");

    // Boot 1: the sweep commits the failed attempt, then the runner
    // crashes before the linked-row/event cleanup runs.
    let closed = crate::deployment_target::sweep_orphaned_attempts(pool, 0, None, &|_| false)
        .await
        .expect("sweep");
    assert_eq!(closed.len(), 1);
    assert_eq!(
        get_deployment(pool, &deployment_id)
            .await
            .expect("read")
            .expect("attempt")
            .status,
        TargetDeployStatus::Failed
    );
    let still_open = crate::db::get_deploy(pool, &app.id, &deploy.id)
        .await
        .expect("read v1")
        .expect("v1 row");
    assert_eq!(
        still_open.status,
        crate::models::DeployStatus::Deploying,
        "the crash left the linked row in flight"
    );
    let events: Vec<(String,)> = sqlx::query_as(
        "SELECT event_json FROM void_deploy_event WHERE deployment_id = ? ORDER BY seq",
    )
    .bind(&deployment_id)
    .fetch_all(pool)
    .await
    .expect("events");
    assert_eq!(events.len(), 1, "no terminal event yet");

    // Boot 2: the sweep skips the already-failed row; recovery reselects
    // it by the orphan prefix and finishes the cleanup.
    let next_sweep = crate::deployment_target::sweep_orphaned_attempts(pool, 0, None, &|_| false)
        .await
        .expect("second sweep");
    assert!(next_sweep.is_empty());
    super::recover_orphaned_deployments(pool, &next_sweep).await;

    let attempt = get_deployment(pool, &deployment_id)
        .await
        .expect("read")
        .expect("attempt");
    let detail = attempt.error.clone().expect("orphan detail");
    let v1 = crate::db::get_deploy(pool, &app.id, &deploy.id)
        .await
        .expect("read v1")
        .expect("v1 row");
    assert_eq!(v1.status, crate::models::DeployStatus::Failed);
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
    assert_eq!(events.len(), 2, "{events:?}");
    let last: serde_json::Value = serde_json::from_str(&events[1].0).expect("terminal event json");
    assert_eq!(last["event"], "error", "{last}");
    assert_eq!(last["message"], detail.as_str(), "{last}");

    // Repeating recovery on the next boot is a no-op: no duplicate log
    // line or terminal event.
    let empty = crate::deployment_target::sweep_orphaned_attempts(pool, 0, None, &|_| false)
        .await
        .expect("third sweep");
    super::recover_orphaned_deployments(pool, &empty).await;
    let v1_again = crate::db::get_deploy(pool, &app.id, &deploy.id)
        .await
        .expect("read v1")
        .expect("v1 row");
    assert_eq!(
        v1_again.log.matches("ERROR: orphaned attempt").count(),
        1,
        "{}",
        v1_again.log
    );
    let event_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM void_deploy_event WHERE deployment_id = ?")
            .bind(&deployment_id)
            .fetch_one(pool)
            .await
            .expect("event count");
    assert_eq!(event_count, 2, "no duplicate terminal event");
}
