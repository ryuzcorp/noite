//! Build stage: the shared tenant-sandbox build shared by deploys and build-only checks, plus config translation.

use super::*;

/// What the shared build stage produced: the exact inputs the deploy's
/// release/activation stages need, and the deploy root a build-only check
/// stops at. Split out of `deploy_inner_stages` verbatim so a build-only
/// run (`crate::deploy::builds`) executes the same tenant sandbox, uid, cgroup leaf,
/// install/build/CI steps and deploy-root validation as a deploy — and so
/// the two cannot drift apart.
pub(crate) struct BuildStage {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub cache: std::path::PathBuf,
    pub cgroup: Option<std::path::PathBuf>,
    pub step_env: Vec<(String, String)>,
    /// The pinned source identity: the only containment base the deploy
    /// uses afterwards. The caller verifies it and contains the logical
    /// deploy root under it before anything runner-owned reads the tree.
    pub src: exec::SrcId,
    /// The logical deploy root (inside `src_dir`); the caller canonicalizes
    /// and contains it before anything runner-owned reads it.
    pub deploy_root: std::path::PathBuf,
    pub generated: Option<generated_config::Plan>,
    pub required_secrets: Vec<String>,
    pub void_app: bool,
}

/// How a build run writes its progress. The deploy maps it onto its
/// `Progress` row; the build-only worker onto `project_build`.
#[async_trait::async_trait]
pub(crate) trait BuildLog: Send {
    async fn step(&mut self, step: &'static str, detail: &str) -> anyhow::Result<()>;
    async fn log(&mut self, text: &str) -> anyhow::Result<()>;
    /// A step's bounded output tail. `truncated` marks a step that dropped
    /// head bytes, so the log's truncation flag survives even when the kept
    /// tail plus the lines before it stay under the row cap.
    async fn output(&mut self, out: &str, truncated: bool) -> anyhow::Result<()>;
}

pub(crate) struct DeployBuildLog<'a, 'b>(pub(crate) &'a mut Progress<'b>);

#[async_trait::async_trait]
impl BuildLog for DeployBuildLog<'_, '_> {
    async fn step(&mut self, step: &'static str, detail: &str) -> anyhow::Result<()> {
        self.0.step(step, DeployStatus::Building, detail).await
    }

    async fn log(&mut self, text: &str) -> anyhow::Result<()> {
        self.0.log(DeployStatus::Building, text).await
    }

    async fn output(&mut self, out: &str, truncated: bool) -> anyhow::Result<()> {
        self.0.output(out, truncated).await
    }
}

/// Upper bound on a plausible builder-stage measurement (24 h). A longer
/// monotonic elapsed is a clock anomaly, not a real build: the outcome is
/// unknown (omit), never a clamped understatement.
pub(crate) const MAX_BUILD_STAGE_MS: i64 = 24 * 60 * 60 * 1000;

/// One monotonic elapsed reading as persisted milliseconds. `None` (unknown)
/// only when the reading cannot be a real build duration; a measured
/// sub-millisecond stage is `0`, which is not the same as unknown.
pub(crate) fn measured_stage_ms(elapsed: Duration) -> Option<i64> {
    i64::try_from(elapsed.as_millis())
        .ok()
        .filter(|ms| *ms <= MAX_BUILD_STAGE_MS)
}

/// The tenant builder-stage stopwatch shared by a deploy and a build check.
/// It starts at the first tenant step — CI workflow, install, or a build
/// command — never at queue admission, the source fetch or sandbox setup,
/// and it is idempotent so a later step cannot reset the start.
#[derive(Default)]
pub(crate) struct BuildStageClock {
    started: Option<std::time::Instant>,
}

impl BuildStageClock {
    fn start(&mut self) {
        if self.started.is_none() {
            self.started = Some(std::time::Instant::now());
        }
    }

    /// The measured builder-stage duration, `None` until a tenant step ran.
    pub(crate) fn elapsed_ms(&self) -> Option<i64> {
        measured_stage_ms(self.started?.elapsed())
    }
}

/// The tenant builder steps a deploy and a build-only check share: the
/// Noite CI workflow, or the package manager install plus Wrangler/package
/// `build`. Returns whether the tree produced a build (CI ran or a build
/// command ran), which the caller uses to decide where the deploy root may
/// come from. The stopwatch covers exactly this work.
#[allow(clippy::too_many_arguments)] // run_build_stage's context, minus what this stage does not use
pub(crate) async fn run_builder_steps<L: BuildLog + ?Sized>(
    cfg: &Config,
    app_id: &str,
    src_id: &exec::SrcId,
    work: &Path,
    sb: &Sandbox<'_>,
    manager: Option<&package_manager::PackageManager>,
    package: Option<&serde_json::Value>,
    log: &mut L,
    clock: &mut BuildStageClock,
) -> anyhow::Result<bool> {
    let step_timeout = Duration::from_secs(cfg.build_timeout_s);
    // The only directory any step below runs in: the verified pin, never a
    // fresh resolution. A replaced or relinked checkout refuses the stage
    // before the first step spawns.
    let src_dir = src_id.verify()?;
    // Noite CI (SPEC): a repo-root `noite.ci.yaml` runs the jobs in
    // containers and replaces the built-in install/build; the workflow must
    // leave a `dist/` for the deploy. A failure here runs no release or
    // activate, so the live version is untouched. The engine is the shared
    // `ryuz_workflow` crate (parsed here, integrated here); its events format
    // into the same log lines the deploy progress records.
    let mut ci_ran = false;
    if cfg.ci_enabled {
        // Strict, capped and non-blocking: the tree is a fresh checkout
        // here, so a committed link or fifo must fail (or be absent),
        // never hang the worker or read out of the tree.
        let ci_text = crate::deploy::tenant_read::read_tenant_opt_str(
            &src_dir,
            CI_CONFIG_NAME,
            crate::deploy::tenant_read::MAX_CONFIG_BYTES,
        )
        .map_err(anyhow::Error::from)
        .context("read noite.ci.yaml")?;
        if let Some(contents) = ci_text {
            // The parser echoes the offending key: bound it, like the
            // standalone lane does, so a hostile document cannot bloat the
            // deploy log through the error.
            let workflow = ryuz_workflow::parse(&contents).map_err(|e| {
                anyhow::anyhow!(
                    "{CI_CONFIG_NAME} is invalid: {}",
                    crate::workflows::spec::bounded_error(&e.to_string())
                )
            })?;
            log.step("ci", CI_CONFIG_NAME).await?;
            let cores = crate::fleet::memory::cores().max(1) as u64;
            // Effective budgets for this container: it is sized from
            // these whether or not cgroup containment is active (without
            // containment the cgroup globals stay unset, so the
            // globals-based flags would silently vanish here).
            let (ci_memory_mb, ci_cpu_cores) = ci_container_budgets(cfg.build_memory_mb, cores);
            let mut ci_env: Vec<(String, String)> = sb
                .env
                .iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                .collect();
            // The runner's own V8 ceiling, like the built-in steps — but
            // RAM-only: CI containers run with `--memory-swap` equal to
            // `--memory`, so there is no swap allowance to extend into.
            // CI config (workflow/job/step) env applies over this default
            // downstream, so a step may still override it inside its own
            // memory-capped container; tenant `NODE_OPTIONS` rows are
            // dropped upstream, so this default is always the runner's.
            if let Some(flag) = exec::node_heap_flag_for(ci_memory_mb, 0) {
                ci_env.push(("NODE_OPTIONS".to_string(), flag));
            }
            // The runner's own pnpm worker cap, like the heap ceiling
            // above (a CI step may likewise override it; tenant
            // `PNPM_MAX_WORKERS` rows are dropped upstream).
            if let Some(workers) = exec::pnpm_workers_flag_for(ci_memory_mb, ci_cpu_cores) {
                ci_env.push(("PNPM_MAX_WORKERS".to_string(), workers));
            }
            let settings = ryuz_workflow::Settings {
                docker_bin: cfg.ci_docker_bin.clone(),
                default_image: cfg.ci_default_image.clone(),
                allowed_images: cfg.ci_allowed_images.clone(),
                network: cfg.ci_network.clone(),
                memory_mb: ci_memory_mb,
                cpus: ci_cpu_cores as f64,
                uid: sb.uid.unwrap_or(0),
                gid: sb.gid.unwrap_or(0),
                cache_volume: Some(ci_cache_volume(cfg, app_id)),
                env: ci_env,
                container_prefix: "noite-ci".to_string(),
                artifact_dir: Some("dist".to_string()),
                platform: None,
                pull: ryuz_workflow::PullPolicy::Missing,
                max_parallel: 1,
                run_timeout: None,
            };
            // The engine's events begin only after it validated the run
            // (settings, work dir, image allowlist) and started a job; the
            // first `StepStarted` is the first real workflow step, so a
            // pre-run rejection or a container that never starts stays
            // unknown instead of measuring orchestration as build time.
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, bool)>();
            let running =
                ryuz_workflow::run_with_events(&settings, &src_dir, &workflow, move |event| {
                    let step_started = matches!(&event, ryuz_workflow::Event::StepStarted { .. });
                    if let Some(line) = ryuz_workflow::format_event(&event) {
                        let _ = tx.send((line, step_started));
                    }
                });
            tokio::pin!(running);
            let outcome = loop {
                tokio::select! {
                    Some((line, step_started)) = rx.recv() => {
                        if step_started {
                            clock.start();
                        }
                        log
                            .log(&format!("{line}\n"))
                            .await?;
                    }
                    result = &mut running => break result?,
                }
            };
            while let Ok((line, step_started)) = rx.try_recv() {
                if step_started {
                    clock.start();
                }
                log.log(&format!("{line}\n")).await?;
            }
            if !outcome.success() {
                let failed = outcome
                    .jobs
                    .iter()
                    .filter(|job| !job.success())
                    .map(|job| job.name.as_str())
                    .collect::<Vec<_>>();
                anyhow::bail!("{CI_CONFIG_NAME} failed: {}", failed.join(", "));
            }
            if outcome.artifact_path.is_none() {
                anyhow::bail!("{CI_CONFIG_NAME} finished but produced no dist/ to deploy");
            }
            exec::check_work_quota(work, cfg.build_max_mb)?;
            ci_ran = true;
        }
    }
    // CI's `dist/` is the build output: let the build-output selection rank it
    // above a root Wrangler config, exactly as a built-in build does.
    let mut built = ci_ran;
    if !ci_ran {
        let wrangler_build = wrangler_build(&src_dir).await?;
        if let Some(pm) = manager {
            let (program, args) = pm.install();
            log.step("install", &format!("{} install ({})", pm.name, pm.reason))
                .await?;
            clock.start();
            let out = exec::run_sandboxed(program, &args, &src_dir, sb, step_timeout).await?;
            log.output(&out.stdout, out.truncated).await?;
            exec::check_work_quota(work, cfg.build_max_mb)?;
        }
        // Wrangler's own custom build (`build.command`, run from `build.cwd`)
        // wins over the package `build` script, as it does for `wrangler deploy`.
        if let Some(build) = &wrangler_build {
            log.step("build", &build.command).await?;
            // `build.cwd` is tenant config: resolve it against the pin and
            // refuse anything that escapes, before the step spawns.
            let cwd = exec::contained_step_cwd(src_id, &src_dir.join(&build.cwd))?;
            clock.start();
            let out =
                exec::run_sandboxed("sh", &["-c", &build.command], &cwd, sb, step_timeout).await?;
            log.output(&out.stdout, out.truncated).await?;
            built = true;
        } else if let Some(pm) = manager.filter(|_| package.is_some_and(has_build_script)) {
            let (program, args) = pm.run("build");
            log.step("build", &format!("{} run build", pm.name)).await?;
            clock.start();
            let out = exec::run_sandboxed(program, &args, &src_dir, sb, step_timeout).await?;
            log.output(&out.stdout, out.truncated).await?;
            built = true;
        }
        if built {
            exec::check_work_quota(work, cfg.build_max_mb)?;
        }
    }
    Ok(built)
}

/// Resolve, sandbox and build one worktree up to the deploy root. Runs the
/// tenant env resolution, the tenancy/uid gate, the capped build cgroup,
/// the persistent build cache, install/`build`/Noite CI/`cf` conversion and
/// the build-output/config resolution — exactly the stages a deploy runs
/// before its release command. Stops there: no release, no D1 migration,
/// no `cello deploy`, no activation, no fleet.
///
/// `stage_ms` receives the measured tenant builder stage (monotonic
/// install/build/CI milliseconds) only when one of those steps actually ran:
/// `None` for a run rejected or failed before the first step, a tree with
/// nothing to build, or a call whose future was cut mid-stage. The caller
/// persists it; the value never includes queue wait, fetching or activation.
#[allow(clippy::too_many_arguments)] // the deploy's own context; a struct would only obscure it
pub(crate) async fn run_build_stage<L: BuildLog + ?Sized>(
    pool: &SqlitePool,
    cfg: &Config,
    app: &App,
    target: &DeployTarget,
    work: &Path,
    src_dir: &Path,
    log: &mut L,
    stage_ms: &mut Option<i64>,
) -> anyhow::Result<BuildStage> {
    let tenant = match target.environment() {
        Some(env) => {
            crate::service::env::environment_tenant_env_resolved(
                pool,
                cfg.master_key.as_ref(),
                &env.id,
            )
            .await?
        }
        None => {
            crate::service::env::tenant_env_resolved_parts(pool, cfg.master_key.as_ref(), &app.id)
                .await?
        }
    };
    let tenant_refs: Vec<(&str, &str)> = tenant
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    // Pin the source checkout before anything below hands it to the tenant
    // uid: every containment decision after this point (the deploy root, the
    // generated config, key stripping, `cello deploy --read-root`) derives
    // from the verified identity, never from a fresh resolution.
    let src_id = exec::pin_src_dir(src_dir)?;

    // Tenancy gate (SPEC, Tenancy mode): multi/cloud-tenant builds require the
    // uid drop. Without CAP_SETUID/CAP_SETGID the runner refuses builds rather
    // than running tenant scripts as itself with platform secrets in reach.
    let enforcing = cfg.tenancy.enforces_isolation();
    let cloud = cfg.tenancy.is_cloud();
    if enforcing && !cloud && cfg.build_uid_base.is_none() {
        anyhow::bail!(
            "build sandbox unavailable (RUNNER_BUILD_UID_BASE=none); refusing build in multi-tenant mode"
        );
    }
    if cloud && cfg.app_uid_base.is_none() {
        anyhow::bail!(
            "build sandbox unavailable (RUNNER_APP_UID_BASE=none); refusing build in cloud mode"
        );
    }
    // One uid per app (multi: `db::ensure_app_build_uid`; cloud: the
    // project's own `db::ensure_app_uid`, shared with its fleets): builds of
    // two different apps never share an identity, so neither can read the
    // other's worktree or cache. gid mirrors the uid (a group per app).
    let build_uid = if cloud {
        db::alloc::ensure_app_uid(pool, cfg.app_uid_base, cfg.app_uid_range, &app.id).await?
    } else {
        db::alloc::ensure_app_build_uid(pool, cfg.build_uid_base, cfg.build_uid_range, &app.id)
            .await?
    };
    let sandbox_ok = match build_uid {
        Some(u) => exec::can_drop_uid(u, u),
        None => false,
    };
    if enforcing && build_uid.is_none() {
        anyhow::bail!(
            "build sandbox unavailable (no per-app build uid); refusing build in multi-tenant mode"
        );
    }
    if enforcing && !sandbox_ok {
        anyhow::bail!(
            "build sandbox unavailable (no CAP_SETUID/SETGID for build uid); refusing build in multi-tenant mode"
        );
    }
    let sandbox_id = build_uid.filter(|_| sandbox_ok);

    // The package manager (package_manager.rs). An unpinned project's spec
    // goes beside the tree, not in it, and is written before the handover
    // below so the build uid can read it.
    let package = read_package_json(src_dir).await?;
    let manager = package
        .as_ref()
        .map(|p| package_manager::detect(src_dir, p));
    // A lockfile `detect` ignored (a planted link, fifo, or other
    // non-regular file) is named here instead of silently switching
    // managers on outside bytes.
    for lock in package_manager::ignored_lockfiles(src_dir) {
        log.log(&format!(
            "warning: {lock} is not a regular file; ignoring it\n"
        ))
        .await?;
    }
    let spec_path = work.join("package-manager.json");
    let spec_env = match manager
        .as_ref()
        .and_then(package_manager::PackageManager::spec_file)
    {
        Some(spec) => {
            tokio::fs::write(&spec_path, spec).await?;
            Some(spec_path.to_string_lossy().into_owned())
        }
        None => None,
    };
    let mut step_env = tenant_refs.clone();
    if let Some(path) = &spec_env {
        step_env.push(("JUP_SPEC_FILE", path.as_str()));
    }

    // One capped leaf per deploy key (production and each preview have
    // their own): the install, build and release steps enter it before the
    // build uid drops. `None` when the install has no cgroup containment, in
    // which case the step runs uncapped, exactly as before. Created before
    // any handover, cache repair or seeding below, and swept before this
    // run's first handover: the leaf is reused across runs under the same
    // deploy key with a stable uid per app, so a crashed run can leave that
    // uid's processes behind — and no stale tenant process may race the new
    // tree. Cloud refuses on an unconfirmed leaf; other tenancies warn and
    // run uncapped-equivalent, exactly as before.
    let build_cgroup = crate::fleet::cgroups::build_leaf_for(
        &fleet_label(app, target),
        cfg.build_memory_mb,
        cfg.build_swap_mb,
    )
    .with_context(|| "prepare the build cgroup")?;
    if let Some(leaf) = build_cgroup.as_deref() {
        if !crate::fleet::cgroups::kill_and_wait_empty(leaf, Duration::from_secs(10)).await {
            if cloud {
                anyhow::bail!("stale build processes could not be cleared from the build leaf; refusing to build");
            }
            tracing::warn!(slug = %app.slug, "stale build leaf still populated; continuing without confirmed containment");
        }
    }
    // The per-run work dir stays runner-owned: the tenant group may traverse
    // it but never write or rename entries in it, and no other app's uid —
    // neither root nor in this group — can read into it at all. Only the
    // source checkout below it (and the step caches) belongs to the tenant
    // uid. The ownership walks are blocking file I/O, so they run off the
    // async workers.
    #[cfg(unix)]
    if let Some(gid) = sandbox_id {
        let work_path = work.to_path_buf();
        if !tokio::task::spawn_blocking(move || exec::confine_work_dir(&work_path, gid))
            .await
            .unwrap_or(false)
        {
            tracing::warn!(slug = %app.slug, "confine work dir failed; continuing (needs CAP_CHOWN)");
        }
    }
    // The spec beside the tree (not in it) stays runner-owned so the build
    // uid cannot rewrite what the install step resolves: group-readable for
    // this app's uid through the confined work dir above. The tenant group
    // has traverse-only rights on the work dir, so it cannot rename or
    // replace this path; the name still addresses the file the runner wrote.
    #[cfg(unix)]
    if let Some(gid) = sandbox_id {
        use std::os::unix::fs::PermissionsExt;
        if tokio::fs::try_exists(&spec_path).await.unwrap_or(false) {
            let _ = std::os::unix::fs::chown(&spec_path, Some(0), Some(gid));
            let _ = std::fs::set_permissions(&spec_path, std::fs::Permissions::from_mode(0o640));
        }
    }
    // Hand only the source checkout to the app's build uid before tenant
    // scripts run. Ordinary modes survive the handover (a `COPY` of the
    // taken-back tree into a container image stays readable for a non-root
    // image user); containment rests on the `0750` work dir above, which no
    // other uid can traverse — not on stripping other-read here.
    if let Some(uid) = sandbox_id {
        let src_path = src_dir.to_path_buf();
        if !tokio::task::spawn_blocking(move || {
            exec::handover_tree(&src_path, uid, uid, Some(0o755))
        })
        .await
        .unwrap_or(false)
        {
            tracing::warn!(slug = %app.slug, "chown worktree to build uid failed; continuing (needs CAP_CHOWN)");
        }
    }
    // T5.1: persistent per-app build cache (bun, jup's package managers, and
    // HOME for npm/pnpm/Yarn; exec::base_env). The root stays runner-owned
    // with real subdirectories (a planted link is repaired, never followed);
    // the tenant owns only what is inside them. It outlives the per-deploy
    // worktree wiped below.
    let cache = exec::build_cache_dir(cfg, &app.slug);
    if let Err(e) = exec::ensure_build_cache_dirs(&cache) {
        anyhow::bail!("build cache {} is unusable: {e:#}", cache.display());
    }
    // Bundled npm/pnpm (SPEC, Package managers): seed the app's JUP_HOME from
    // the image's read-only store before the handover below, so the install
    // step runs the bundled release with no registry request. A missing seed
    // (dev, old image) only warns: jup then downloads the release. The copy
    // is tens of MB of blocking file I/O, so it runs off the async workers.
    if let Some((name, version)) = manager
        .as_ref()
        .and_then(package_manager::PackageManager::bundled)
    {
        let (seed_cache, seed_name, seed_version) =
            (cache.clone(), name.to_string(), version.to_string());
        let seeded = tokio::task::spawn_blocking(move || {
            exec::seed_bundled_manager(
                Path::new(exec::BUNDLED_SEED_DIR),
                &seed_cache,
                &seed_name,
                &seed_version,
            )
        })
        .await
        .unwrap_or(false);
        if !seeded {
            tracing::warn!(slug = %app.slug, name, version, "bundled manager seed missing; jup will download the release");
        }
    }
    #[cfg(unix)]
    if let Some(parent) = cache.parent() {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755));
    }
    // Hand the cache contents (never the root or the subdirs) to the build
    // uid off the async workers; a repair the seed or a previous deploy left
    // behind is still real dirs, so this walk stays anchored.
    if let Some(uid) = sandbox_id {
        let cache_path = cache.clone();
        if !tokio::task::spawn_blocking(move || {
            exec::handover_cache_contents(&cache_path, uid, uid)
        })
        .await
        .unwrap_or(false)
        {
            tracing::warn!(slug = %app.slug, "chown build cache to build uid failed; continuing (needs CAP_CHOWN)");
        }
    }
    let sb = Sandbox {
        uid: sandbox_id,
        gid: sandbox_id,
        env: &step_env,
        cache: Some(&cache),
        cgroup: build_cgroup.as_deref(),
        fail_closed: cloud,
    };

    exec::check_work_quota(work, cfg.build_max_mb)?;
    // The tenant builder stage is the only time this run measures: install,
    // the CI workflow, and the build command, starting at the first of them.
    // Queue wait, source fetch and sandbox setup happened above; everything
    // after this call (deploy-root validation, migrations, release,
    // activation) stays out.
    let mut clock = BuildStageClock::default();
    let builder = run_builder_steps(
        cfg,
        &app.id,
        &src_id,
        work,
        &sb,
        manager.as_ref(),
        package.as_ref(),
        log,
        &mut clock,
    )
    .await;
    // Capture the measurement *before* propagating a failure: a builder that
    // ran and then failed consumed exactly this much machine time.
    *stage_ms = clock.elapsed_ms();
    let built = builder?;

    // `cf` CLI apps declare the Worker in cloudflare.config.ts; generate the
    // wrangler.json Cello deploys, unless the tree or the build has one.
    if tokio::fs::try_exists(src_dir.join(CF_CONFIG)).await?
        && !has_wrangler_config(src_dir).await?
    {
        log.step("convert", &format!("{CF_CONFIG} → wrangler.json"))
            .await?;
        let convert_cwd = exec::contained_step_cwd(&src_id, src_dir)?;
        exec::run_sandboxed(
            "node",
            &["--input-type=module", "-e", CF_CONFIG_CONVERTER, CF_CONFIG],
            &convert_cwd,
            &sb,
            Duration::from_secs(60),
        )
        .await
        .map_err(|e| anyhow::anyhow!("{}", convert_failure_detail(&e.to_string())))?;
    }

    // The builder and the converter ran tenant code with the checkout handed
    // over: refuse a tree that was replaced or relinked under them before
    // reading anything it produced. Every containment decision below derives
    // from this identity.
    src_id.verify()?;

    // What the build produced outranks the source config (build_output.rs).
    let built_root = if built {
        build_output::built_deploy_root(src_dir)?
    } else {
        None
    };
    // The deploy-root resolution and the generated-config plan both walk the
    // tree the tenant just wrote: re-verify the identity first, so a swap
    // between the builder and this read is refused rather than deployed.
    src_id.verify()?;
    // No config anywhere: generate one from what the build left
    // (generated_config.rs). Decided now, so a tree with nothing to deploy
    // fails before its release command; written only once the tree is the
    // runner's again, below.
    let mut generated = None;
    // Void's required secrets, captured before the build-output rewrite
    // dropped the key Cello refuses: checked against settings below.
    let required_secrets = built_root
        .as_ref()
        .map(|built| built.required_secrets.clone())
        .unwrap_or_default();
    // The Void gate for the runner-owned injections below: only a root from
    // Void's own build output gets identity vars, provisioned secrets and
    // the `ISR_CACHE` namespace.
    let void_app = void_deploy::is_void_build(built_root.as_ref());
    let deploy_root = match built_root {
        Some(built) => {
            log.log(&format!("config: {}\n", built.note)).await?;
            built.dir
        }
        None => match find_deploy_root(src_dir).await? {
            Some(root) => root,
            None => {
                log.step("generate", "no Wrangler config: generating one")
                    .await?;
                let plan = generated_config::plan(src_dir, package.as_ref())?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "nothing to deploy: no Wrangler config, no index.html in dist/, build/ or \
                         out/, and no package.json main exporting a fetch handler"
                    )
                })?;
                log.log(&format!("config: {}\n", plan.note())).await?;
                generated = Some(plan);
                src_dir.to_path_buf()
            }
        },
    };

    Ok(BuildStage {
        uid: sandbox_id,
        gid: sandbox_id,
        cache,
        cgroup: build_cgroup,
        step_env: step_env
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        src: src_id,
        deploy_root,
        generated,
        required_secrets,
        void_app,
    })
}

/// One-shot release command from the tenant's wrangler config
/// (`"release": "bun run db:migrate"`), capped at 500 chars.
pub(crate) async fn release_cmd(src_dir: &Path) -> Option<String> {
    for name in ["wrangler.jsonc", "wrangler.json"] {
        // Strict, capped and non-blocking (see the CI read above); an
        // unreadable config contributes no release command, as before.
        let Ok(Some(text)) = crate::deploy::tenant_read::read_tenant_opt_str(
            src_dir,
            name,
            crate::deploy::tenant_read::MAX_CONFIG_BYTES,
        ) else {
            continue;
        };
        let Ok(v) = crate::data::storage::parse_wrangler(&text) else {
            continue;
        };
        if let Some(r) = v.get("release").and_then(|r| r.as_str()).map(str::trim) {
            if !r.is_empty() {
                return Some(r.chars().take(500).collect());
            }
        }
    }
    None
}

/// `root` resolved, proven to lie inside `src` (canonical), with no Wrangler
/// config in it that is a symlink.
pub(crate) fn contained_deploy_root(src: &Path, root: &Path) -> anyhow::Result<PathBuf> {
    let resolved = root.canonicalize()?;
    if !resolved.starts_with(src) {
        anyhow::bail!(
            "deploy root {} resolves outside the worktree",
            root.display()
        );
    }
    for name in ["wrangler.jsonc", "wrangler.json", "wrangler.toml"] {
        let is_link = std::fs::symlink_metadata(resolved.join(name))
            .is_ok_and(|m| m.file_type().is_symlink());
        if is_link {
            anyhow::bail!("{name} in the deploy root is a symlink; refusing to deploy it");
        }
    }
    Ok(resolved)
}

/// Wrangler's custom build (`"build": { "command": "…", "cwd": "…" }`).
#[derive(Debug, PartialEq)]
pub(crate) struct WranglerBuild {
    pub(crate) command: String,
    /// Relative to the project root; empty for the root itself.
    pub(crate) cwd: PathBuf,
}

/// `build.command` from the tenant's wrangler.json(c), capped at 500 chars.
/// A `cwd` must stay inside the project.
async fn wrangler_build(src_dir: &Path) -> anyhow::Result<Option<WranglerBuild>> {
    for name in ["wrangler.jsonc", "wrangler.json"] {
        // Strict, capped and non-blocking (see the CI read above); an
        // unreadable config contributes no build command, as before.
        let Ok(Some(text)) = crate::deploy::tenant_read::read_tenant_opt_str(
            src_dir,
            name,
            crate::deploy::tenant_read::MAX_CONFIG_BYTES,
        ) else {
            continue;
        };
        let Ok(v) = crate::data::storage::parse_wrangler(&text) else {
            continue;
        };
        return parse_wrangler_build(&v).map_err(|e| anyhow::anyhow!("{name}: {e}"));
    }
    Ok(None)
}

pub(crate) fn parse_wrangler_build(
    config: &serde_json::Value,
) -> anyhow::Result<Option<WranglerBuild>> {
    let Some(build) = config.get("build") else {
        return Ok(None);
    };
    let Some(command) = build.get("command").and_then(|c| c.as_str()).map(str::trim) else {
        return Ok(None);
    };
    if command.is_empty() {
        return Ok(None);
    }
    let cwd = PathBuf::from(build.get("cwd").and_then(|c| c.as_str()).unwrap_or(""));
    if !cwd.components().all(|c| {
        matches!(
            c,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    }) {
        anyhow::bail!("build.cwd must be a path inside the project");
    }
    Ok(Some(WranglerBuild {
        command: command.chars().take(500).collect(),
        cwd,
    }))
}

pub(crate) async fn read_package_json(src_dir: &Path) -> anyhow::Result<Option<serde_json::Value>> {
    // Strict, capped and non-blocking: only a missing manifest is "no
    // manifest". A link, fifo, oversized or non-UTF-8 file fails the
    // deploy instead of running the wrong manager on outside bytes.
    let text = match crate::deploy::tenant_read::read_tenant_opt_str(
        src_dir,
        "package.json",
        crate::deploy::tenant_read::MAX_CONFIG_BYTES,
    )? {
        Some(text) => text,
        None => return Ok(None),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| anyhow::anyhow!("package.json: {e}"))
}

/// A non-empty `scripts.build`.
pub(crate) fn has_build_script(package: &serde_json::Value) -> bool {
    has_script(package, "build")
}

/// A non-empty `scripts.<name>`: the named check script exists and runs
/// something. A missing or blank entry is `missing`, never a failure — the
/// check passes on the build alone.
pub(crate) fn has_script(package: &serde_json::Value, name: &str) -> bool {
    package
        .get("scripts")
        .and_then(|s| s.get(name))
        .and_then(|b| b.as_str())
        .is_some_and(|b| !b.trim().is_empty())
}

/// Config keys the runner consumes from the tenant's Wrangler file that
/// Cello does not accept: Noite's `release` and Wrangler's `build`.
const RUNNER_WRANGLER_KEYS: &[&str] = &["release", "build"];

/// Cloudflare-only config keys `cello deploy` refuses that the runner
/// translates away instead of failing the deploy:
/// - deployment-target metadata with no Noite equivalent: `observability`,
///   `upload_source_maps`, `workers_dev`, `preview_urls`, `previews`;
/// - `images` (Cloudflare Images), which Noite does not provide. The Worker
///   reads it as missing (`env.IMAGES` is `undefined`): an app that degrades
///   without it (Ember falls back to file previews) deploys and serves;
///   anything else fails at runtime, named in the deploy log — never silently.
///
/// `send_email`, `ai`, `version_metadata`, `limits` and `placement` are no
/// longer translated away: `send_email` and `ai` are mapped to Cello's native
/// bindings backed by the cohosted void-proxy, `version_metadata` is filled
/// from the deployment identity, and `placement` is validated and dropped as
/// a single-host no-op. Anything else Cello refuses still fails the deploy,
/// so a typo'd key can never silently lose a binding.
const CELLO_UNSUPPORTED_KEYS: &[&str] = &[
    "images",
    "observability",
    "upload_source_maps",
    "workers_dev",
    "preview_urls",
    "previews",
];

/// Map Wrangler-shaped `send_email` and `ai` declarations onto Cello's native
/// bindings. Cello requires the delivery/AI `service` to name the cohosted
/// script; Noite owns that script (`noite-void-proxy`), so an entry without a
/// service gets it and an entry naming a different service is refused. A
/// Wrangler `placement` is validated with Void's exact shape and dropped: a
/// single-host platform has nothing to place and the Worker semantics match
/// `mode: "off"`.
fn translate_platform_bindings(
    obj: &mut serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<bool> {
    let mut changed = false;
    if let Some(send_email) = obj.get_mut("send_email") {
        let entries = send_email
            .as_array_mut()
            .with_context(|| "wrangler config `send_email` must be an array of binding objects")?;
        for (index, entry) in entries.iter_mut().enumerate() {
            let entry = entry.as_object_mut().with_context(|| {
                format!("wrangler config `send_email[{index}]` must be an object")
            })?;
            if let Some(key) = entry.keys().find(|key| {
                !matches!(
                    key.as_str(),
                    "name"
                        | "destination_address"
                        | "allowed_destination_addresses"
                        | "allowed_sender_addresses"
                        | "service"
                )
            }) {
                anyhow::bail!(
                    "wrangler config `send_email[{index}]` declares `{key}`, which this platform does not support"
                );
            }
            if !entry
                .get("name")
                .and_then(serde_json::Value::as_str)
                .is_some_and(crate::api::void_platform::is_send_email_binding_name)
            {
                anyhow::bail!("wrangler config `send_email[{index}]` needs a valid string `name`");
            }
            match entry.get("service").and_then(serde_json::Value::as_str) {
                Some(service) if service == void_deploy::PROXY_SCRIPT_NAME => {}
                Some(service) => anyhow::bail!(
                    "wrangler config `send_email[{index}]` service {service:?} is platform-owned"
                ),
                None => {
                    entry.insert(
                        "service".into(),
                        serde_json::Value::String(void_deploy::PROXY_SCRIPT_NAME.to_string()),
                    );
                    changed = true;
                }
            }
        }
    }
    if let Some(ai) = obj.get_mut("ai") {
        let ai = ai
            .as_object_mut()
            .with_context(|| "wrangler config `ai` must be an object")?;
        if let Some(key) = ai
            .keys()
            .find(|key| !matches!(key.as_str(), "binding" | "service"))
        {
            anyhow::bail!(
                "wrangler config `ai` declares `{key}`, which this platform does not support"
            );
        }
        ai.get("binding")
            .and_then(serde_json::Value::as_str)
            .filter(|name| crate::api::void_platform::is_application_binding_name(name))
            .with_context(|| "wrangler config `ai` needs a valid string `binding`")?;
        match ai.get("service").and_then(serde_json::Value::as_str) {
            Some(service) if service == void_deploy::PROXY_SCRIPT_NAME => {}
            Some(service) => {
                anyhow::bail!("wrangler config `ai` service {service:?} is platform-owned")
            }
            None => {
                ai.insert(
                    "service".into(),
                    serde_json::Value::String(void_deploy::PROXY_SCRIPT_NAME.to_string()),
                );
                changed = true;
            }
        }
    }
    if let Some(placement) = obj.remove("placement") {
        let shape_ok = placement.as_object().is_some_and(|p| {
            p.get("mode")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|mode| matches!(mode, "smart" | "off"))
                && p.keys().all(|key| key == "mode" || key == "hint")
                && p.get("hint").is_none_or(serde_json::Value::is_string)
        });
        if !shape_ok {
            anyhow::bail!(
                "invalid manifest shape: placement must be {{ mode: \"smart\" | \"off\", hint?: string }}"
            );
        }
        changed = true;
    }
    Ok(changed)
}

/// Wrangler's default module rules (`DEFAULT_MODULE_RULES` in its bundle),
/// minus what Cello cannot express: Text for `**/*.txt`, `**/*.html` and
/// `**/*.sql`, Data for `**/*.bin`, CompiledWasm for `**/*.wasm`. Wrangler's
/// `**/*.wasm?module` is left out: Cello takes `**/*.<ext>` globs only and
/// refuses the whole deploy on any other shape. Cello honors declared `rules`
/// but ships no defaults, so a worker importing a text file would fail its
/// build; the runner injects these when the config names no `rules` of its
/// own.
pub(crate) fn wrangler_default_module_rules() -> serde_json::Value {
    serde_json::json!([
        { "type": "Text", "globs": ["**/*.txt", "**/*.html", "**/*.sql"] },
        { "type": "Data", "globs": ["**/*.bin"] },
        { "type": "CompiledWasm", "globs": ["**/*.wasm"] },
    ])
}

/// Translate `dir`'s wrangler.json(c) for `cello deploy`: drop
/// runner-consumed and Cloudflare-only keys (answering the translated
/// Cloudflare-only keys for the deploy log), and inject Wrangler's default
/// module rules when the config names none. A file is rewritten only when it
/// needs one of those; comments in a .jsonc are dropped then.
///
/// The rewrite runs as the runner, so a config that is a symlink is refused
/// rather than followed: a tenant tree could otherwise point it at any JSON
/// object the runner can write and have it rewritten. No tenant process is
/// left to swap the file after this check (the worktree was taken back).
pub(crate) async fn strip_runner_keys(dir: &Path) -> anyhow::Result<(Vec<String>, bool)> {
    let mut dropped = Vec::new();
    let mut rules_added = false;
    for name in ["wrangler.jsonc", "wrangler.json"] {
        let path = dir.join(name);
        match tokio::fs::symlink_metadata(&path).await {
            Ok(meta) if meta.file_type().is_symlink() => {
                anyhow::bail!("{name} is a symlink; refusing to deploy it");
            }
            Ok(_) => {}
            Err(_) => continue,
        }
        // Strict, capped and non-blocking: the symlink check above is the
        // admission message; anything the strict read still refuses (a fifo
        // swapped in, an oversized file) fails the deploy instead of
        // hanging it or feeding outside bytes to cello.
        let text = match crate::deploy::tenant_read::read_tenant_opt_str(
            dir,
            name,
            crate::deploy::tenant_read::MAX_CONFIG_BYTES,
        )? {
            Some(text) => text,
            None => continue,
        };
        let Some((stripped, names, added)) = translate_wrangler_config(&text)? else {
            continue;
        };
        for name in names {
            if !dropped.contains(&name) {
                dropped.push(name);
            }
        }
        rules_added |= added;
        // Never through a planted link: `write_fresh` removes whatever sits
        // at the target and creates the file without following anything.
        crate::deploy::build_output::write_fresh(&path, &stripped)?;
    }
    Ok((dropped, rules_added))
}

/// `strip_runner_keys` against the instance accepted-config-keys allowlist
/// (stack spec §4.6): keys outside the allowlist fail the deploy with the
/// key named, before anything stages.
/// Refuse a wrangler config that uses a key outside the instance
/// allowlist, naming the first offender Outer-style
/// (`unknown wrangler key "ai_gateway"`). Runner-consumed keys always
/// pass: Noite strips them itself during translation.
fn check_accepted_keys(value: &serde_json::Value, allowed: &[String]) -> anyhow::Result<()> {
    let Some(obj) = value.as_object() else {
        anyhow::bail!("wrangler config must be a JSON object");
    };
    for key in obj.keys() {
        if RUNNER_WRANGLER_KEYS.contains(&key.as_str()) {
            continue;
        }
        if !allowed.iter().any(|k| k == key) {
            anyhow::bail!("unknown wrangler key {key:?}");
        }
    }
    Ok(())
}

/// `strip_runner_keys` against the instance accepted-config-keys allowlist
/// (stack spec §4.6): keys outside the allowlist fail the deploy with the
/// key named, before anything stages. Runner-consumed keys (`release`,
/// `build`) always pass — Noite strips them itself just below.
pub(crate) async fn strip_runner_keys_checked(
    dir: &Path,
    allowed: &[String],
) -> anyhow::Result<(Vec<String>, bool)> {
    // Validate before translating: the runner's own keys are permitted
    // here and stripped during translation, so a tenant key they shadow
    // can never smuggle a binding past the gate.
    for name in ["wrangler.jsonc", "wrangler.json"] {
        let path = dir.join(name);
        if tokio::fs::symlink_metadata(&path)
            .await
            .is_ok_and(|meta| meta.file_type().is_symlink())
        {
            anyhow::bail!("{name} is a symlink; refusing to deploy it");
        }
        // Strict, capped and non-blocking (see `strip_runner_keys`).
        let text = match crate::deploy::tenant_read::read_tenant_opt_str(
            dir,
            name,
            crate::deploy::tenant_read::MAX_CONFIG_BYTES,
        )? {
            Some(text) => text,
            None => continue,
        };
        let Ok(value) = crate::data::storage::parse_wrangler(&text) else {
            continue;
        };
        check_accepted_keys(&value, allowed)?;
    }
    strip_runner_keys(dir).await
}

/// The runner's arch as a container platform suffix for
/// `CELLO_CONTAINER_PLATFORM`. Unknown arches pass through (Go names most
/// like Rust does).
pub(crate) fn go_arch(arch: &str) -> &str {
    match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// The config translated for `cello deploy`: runner-consumed and
/// Cloudflare-only keys removed (the latter answered for the deploy log),
/// plus Wrangler's default module rules when the config names none (answered
/// alongside) — or `None` when the config needs no translation at all.
pub(crate) fn translate_wrangler_config(
    text: &str,
) -> anyhow::Result<Option<(String, Vec<String>, bool)>> {
    let mut value = crate::data::storage::parse_wrangler(text)?;
    let Some(obj) = value.as_object_mut() else {
        return Ok(None);
    };
    let mut changed = false;
    for key in RUNNER_WRANGLER_KEYS {
        changed |= obj.remove(*key).is_some();
    }
    let mut dropped = Vec::new();
    for key in CELLO_UNSUPPORTED_KEYS {
        if obj.remove(*key).is_some() {
            dropped.push((*key).to_string());
            changed = true;
        }
    }
    changed |= translate_platform_bindings(obj)?;
    // Cello refuses `rules` next to `no_bundle` (the files deploy as-is, so
    // there is nothing to apply them to): inject only for bundled configs.
    let no_bundle = obj.get("no_bundle").and_then(serde_json::Value::as_bool) == Some(true);
    let mut rules_added = false;
    if !no_bundle && !obj.contains_key("rules") {
        obj.insert("rules".to_string(), wrangler_default_module_rules());
        rules_added = true;
        changed = true;
    }
    if !changed {
        return Ok(None);
    }
    Ok(Some((
        serde_json::to_string_pretty(&value)?,
        dropped,
        rules_added,
    )))
}

/// The `cf` CLI config (https://github.com/cloudflare/cf).
pub(crate) const CF_CONFIG: &str = "cloudflare.config.ts";
const CF_CONFIG_CONVERTER: &str = include_str!("cf-config.mjs");

/// A Wrangler config at the root of `dir` or in its build output.
pub(crate) async fn has_wrangler_config(dir: &Path) -> anyhow::Result<bool> {
    for name in [
        "wrangler.jsonc",
        "wrangler.json",
        "wrangler.toml",
        "dist/wrangler.json",
        build_output::DEPLOY_REDIRECT,
    ] {
        if tokio::fs::try_exists(dir.join(name)).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Fill Cello's host-supplied `version_metadata` fields for the deploy root's
/// config. Wrangler/Void configs may carry only `{ "binding": "..." }` (or
/// omit the fields entirely); Cello requires `id`, `tag` and `timestamp`. The
/// id is the deployment id this run serves, the tag is the config's existing
/// tag (empty when absent), and the timestamp is the deployment's creation
/// time in RFC 3339. A config without `version_metadata` is left untouched.
pub(crate) fn fill_version_metadata(
    deploy_root: &Path,
    deployment_id: &str,
    created_at: &str,
) -> anyhow::Result<bool> {
    for name in ["wrangler.jsonc", "wrangler.json"] {
        let path = deploy_root.join(name);
        // Strict, capped and non-blocking (see `strip_runner_keys`).
        let text = match crate::deploy::tenant_read::read_tenant_opt_str(
            deploy_root,
            name,
            crate::deploy::tenant_read::MAX_CONFIG_BYTES,
        )? {
            Some(text) => text,
            None => continue,
        };
        let mut value = crate::data::storage::parse_wrangler(&text)?;
        let Some(obj) = value.as_object_mut() else {
            continue;
        };
        let Some(version) = obj.get_mut("version_metadata") else {
            return Ok(false);
        };
        let meta = version
            .as_object_mut()
            .with_context(|| "config `version_metadata` must be an object")?;
        if let Some(key) = meta
            .keys()
            .find(|key| !matches!(key.as_str(), "binding" | "id" | "tag" | "timestamp"))
        {
            anyhow::bail!("config `version_metadata` declares `{key}`, which cello does not model");
        }
        let binding = meta
            .get("binding")
            .and_then(serde_json::Value::as_str)
            .filter(|binding| !binding.is_empty())
            .with_context(|| "config `version_metadata` has no `binding`")?
            .to_string();
        let tag = meta
            .get("tag")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let next = serde_json::json!({
            "binding": binding,
            "id": deployment_id,
            "tag": tag,
            "timestamp": created_at,
        });
        if !meta
            .get("id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| id == deployment_id)
            || meta.get("tag").and_then(serde_json::Value::as_str) != Some(tag.as_str())
            || meta.get("timestamp").and_then(serde_json::Value::as_str) != Some(created_at)
        {
            *version = next;
            build_output::write_fresh(&path, &serde_json::to_string_pretty(&value)?)?;
            return Ok(true);
        }
        return Ok(false);
    }
    Ok(false)
}

/// Prepare the cohosted proxy runtime for a deploy. A Void app gets the
/// runner-owned config merge (identity vars, `__VOID_PROXY`, `ISR_CACHE`)
/// and its token; a native app that declares `ai`/`send_email` gets only
/// the proxy's token (for the proxy script's own env) and its config is
/// left untouched. Returns the proxy token and an optional deploy log line.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_proxy_runtime(
    pool: &SqlitePool,
    app: &crate::models::App,
    environment: Option<&crate::models::Environment>,
    environment_id: Option<&str>,
    deploy_root: &Path,
    worker_settings: &[(String, String)],
    email_domain: Option<&str>,
    settings_label: &str,
    has_sandbox: bool,
    void_app: bool,
    proxies_runtime: bool,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    if !proxies_runtime {
        return Ok((None, None));
    }
    if !void_app {
        let (token, minted) =
            void_deploy::ensure_proxy_token(pool, &app.id, environment_id).await?;
        let line = minted.then(|| {
            "void: minted the fleet's __VOID_PROXY_TOKEN (stored in Settings → Environment; redeploying reuses it)\n"
                .to_string()
        });
        return Ok((Some(token), line));
    }
    let merged = void_deploy::merge_void_root(
        pool,
        app,
        environment,
        &void_deploy::VoidMergeCtx {
            deploy_root,
            settings: worker_settings,
            email_domain,
            settings_label,
            sandbox: has_sandbox,
        },
    )
    .await?;
    Ok(match merged {
        Some((stats, token)) => (Some(token), Some(stats.log_line(settings_label))),
        None => (None, None),
    })
}

/// Whether the deploy root's config declares Node-bridged `ai` or
/// `send_email` bindings backed by the cohosted proxy, so a native
/// wrangler-style app gets the same proxy script as a Void app.
pub(crate) fn config_uses_void_proxy(deploy_root: &Path) -> anyhow::Result<bool> {
    for name in ["wrangler.jsonc", "wrangler.json"] {
        // Strict, capped and non-blocking (see `strip_runner_keys`).
        let text = match crate::deploy::tenant_read::read_tenant_opt_str(
            deploy_root,
            name,
            crate::deploy::tenant_read::MAX_CONFIG_BYTES,
        )? {
            Some(text) => text,
            None => continue,
        };
        let value = crate::data::storage::parse_wrangler(&text)?;
        let uses = value.get("ai").is_some_and(|ai| {
            ai.get("service").and_then(serde_json::Value::as_str)
                == Some(void_deploy::PROXY_SCRIPT_NAME)
        }) || value
            .get("send_email")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|entries| {
                entries.iter().any(|entry| {
                    entry.get("service").and_then(serde_json::Value::as_str)
                        == Some(void_deploy::PROXY_SCRIPT_NAME)
                })
            });
        return Ok(uses);
    }
    Ok(false)
}

/// The config `cello deploy` uploads, as JSON, for the storage views: a
/// generated or built config is not in the pushed source they otherwise read.
pub(crate) async fn effective_config(deploy_root: &Path) -> Option<String> {
    for name in ["wrangler.jsonc", "wrangler.json"] {
        // Strict, capped and non-blocking (see `strip_runner_keys`); an
        // unreadable config simply contributes nothing to the stored view.
        let Ok(Some(text)) = crate::deploy::tenant_read::read_tenant_opt_str(
            deploy_root,
            name,
            crate::deploy::tenant_read::MAX_CONFIG_BYTES,
        ) else {
            continue;
        };
        let value = crate::data::storage::parse_wrangler(&text).ok()?;
        return serde_json::to_string(&value).ok();
    }
    None
}

pub(crate) async fn find_deploy_root(dir: &Path) -> anyhow::Result<Option<PathBuf>> {
    for name in ["wrangler.jsonc", "wrangler.json", "wrangler.toml"] {
        if tokio::fs::try_exists(dir.join(name)).await? {
            return Ok(Some(dir.to_path_buf()));
        }
    }
    if tokio::fs::try_exists(dir.join("dist/wrangler.json")).await? {
        return Ok(Some(dir.join("dist")));
    }
    let mut rd = tokio::fs::read_dir(dir).await?;
    while let Some(ent) = rd.next_entry().await? {
        if !ent.file_type().await?.is_dir() {
            continue;
        }
        let name = ent.file_name();
        let name = name.to_string_lossy();
        // A dependency's own Wrangler file is never the app's.
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        if let Some(found) = Box::pin(find_deploy_root(&ent.path())).await? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}
