//! Release: install the built tree into the fleet and cut the route over.

use super::*;

#[allow(clippy::too_many_arguments)] // the deploy_app deps plus the trigger; same rationale as deploy_app
pub(crate) async fn deploy_inner_stages(
    pool: &SqlitePool,
    cfg: &Config,
    procs: &ProcMap,
    logs: &LogState,
    app: &App,
    target: &DeployTarget,
    object_key: &str,
    fetch_ref: &str,
    progress: &mut Progress<'_>,
    trigger: DeployTrigger,
    fence: &crate::edge::target_fence::TargetFence,
) -> anyhow::Result<()> {
    // Heavy jobs share one bounded pool (stack spec §9.2: builds, CI and Replay
    // cannot stack and OOM production). The permit covers the whole deploy,
    // so S3 upload and migrations never overlap with another app's build
    // either — and a queued production deploy jumps ahead of queued
    // previews instead of waiting behind them.
    let gate = heavy_gate(cfg);
    if gate.available() == 0 {
        tracing::info!(app = %app.slug, "waiting for a heavy-job slot");
    }
    let _slot = gate
        .acquire(HeavyPriority::for_deploy(target, trigger))
        .await;
    let fleet = fleet_label(app, target);
    let commit_sha = progress
        .sha
        .clone()
        .or_else(|| fetch::object_sha(object_key))
        .ok_or_else(|| anyhow::anyhow!("could not parse commit sha from {object_key}"))?;
    progress.sha = Some(commit_sha.clone());

    // Dedupe: webhook + tip-poll can both fire; claim serializes, re-read sha.
    // An explicit deploy of the live sha is a rebuild and runs. Production
    // dedupes against `app.last_deploy_sha`; an environment against its own,
    // so a preview can never make production skip (or the reverse). The tip
    // skip itself is decided in `run_pipeline` before the row exists.
    let production_bucket = match target {
        DeployTarget::Production => {
            let Some(fresh) = db::get_app(pool, &app.id).await? else {
                anyhow::bail!("app {} gone before deploy (deleted?)", app.id);
            };
            Some(fresh.fleet_bucket)
        }
        DeployTarget::Environment(env) => match db::get_environment(pool, &env.id).await? {
            Some(_) => None,
            None => anyhow::bail!("environment {} gone before deploy", env.id),
        },
    };
    // An environment deploy writes its own bucket; production keeps the app's
    // (re-read above so a concurrent rename cannot leave us writing the old
    // prefix).
    let bucket = match production_bucket {
        Some(bucket) => bucket,
        None => target.bucket(app),
    };

    let root = exec::work_root(cfg);
    // A clock before the epoch (operator-set time) must not panic the deploy
    // task: fall back to zero instead of unwrapping.
    let work = root.join("builds").join(&app.slug).join(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .to_string(),
    );
    tokio::fs::create_dir_all(&work).await?;
    // builds/<slug>/ is created private (umask 077); the app's build uid must
    // be able to reach its worktree through it, and bun lists parent
    // directories to resolve a project (see isolation::harden_data_dir).
    #[cfg(unix)]
    if let Some(slug_dir) = work.parent() {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(slug_dir, std::fs::Permissions::from_mode(0o755));
    }
    // The worktree wipes on every exit, not just the happy path below:
    // every early error past this point drops the future, and `Drop` is the
    // only cleanup that still runs. The drain is blocking file I/O, so the
    // guard hands it to the blocking pool under a runtime (or a detached
    // task), never the async worker it drops on. The success path disarms
    // the guard and keeps its own detached wipe.
    let mut work_guard = WorktreeGuard::new(work.clone());

    let src_dir = if let Some(sha) = fetch::artifact_sha(object_key) {
        // Platform source: the descriptor is the commit itself (bare sha or
        // the webhook tip key). The mirror serves it warm, or the node serves
        // it by hash — any reachable SHA deploys, rollbacks included.
        progress
            .step(
                "fetch",
                DeployStatus::Building,
                &format!(
                    "platform source {} (work={})",
                    &sha[..12.min(sha.len())],
                    work.display()
                ),
            )
            .await?;
        materialize_sha(pool, cfg, app, &work, &sha).await?
    } else {
        progress
            .step(
                "fetch",
                DeployStatus::Building,
                &format!(
                    "{} via {} (work={})",
                    cfg.s3_uri(object_key),
                    cfg.s3_endpoint,
                    work.display()
                ),
            )
            .await?;

        // T5.2: the bare mirror (`repos/<slug>.git`, same one the source preview
        // reads) already has this sha on a warm app — fetch from it instead of
        // re-downloading the full bundle from S3. The mirror only ever gains the
        // shas deploys fetched, so `cat-file -e` is the whole check.
        let bare = exec::work_root(cfg)
            .join("repos")
            .join(format!("{}.git", app.slug));
        let mirror_warm = bare.join("HEAD").exists()
            && exec::run_cmd(
                "git",
                &[
                    &format!("--git-dir={}", bare.display()),
                    "cat-file",
                    "-e",
                    &commit_sha,
                ],
                Some(&work),
                &[],
                Duration::from_secs(30),
            )
            .await
            .is_ok();
        let bundle_path = work.join(format!("{commit_sha}.bundle"));
        let fetch_from = if mirror_warm {
            tracing::info!(slug = %app.slug, sha = %&commit_sha[..12.min(commit_sha.len())], "mirror warm; skipping bundle download");
            progress
                .log(
                    DeployStatus::Building,
                    &format!(
                        "mirror warm ({}); skipping bundle download\n",
                        &commit_sha[..12.min(commit_sha.len())]
                    ),
                )
                .await?;
            bare.clone()
        } else {
            let uri = cfg.s3_uri(object_key);
            s3::s3_cp_download(cfg, &uri, &bundle_path).await?;
            let bytes = tokio::fs::metadata(&bundle_path).await?.len();
            progress
                .log(
                    DeployStatus::Building,
                    &format!(
                        "downloaded {bytes} bytes · {}\n",
                        &commit_sha[..12.min(commit_sha.len())]
                    ),
                )
                .await?;
            bundle_path.clone()
        };

        materialize_bundle(cfg, app, &work, &fetch_from, &commit_sha, fetch_ref).await?
    };
    // Tenant env (`.dev.vars` model): build + release see the same vars the
    // fleet gets at spawn. Reserved platform names filtered in db (now
    // including RUNNER_*/NOITE_*/BETTER_AUTH_*/CADDY_*/LD_*/NODE_OPTIONS/BUN_*).
    // A preview never inherits the app's variables (stack spec §4.2): the
    // fleet, the build and the release command see only its own overrides.
    // Sealed values unseal here (stack spec §4.8): the resolved path fails
    // the deploy on any unseal or list failure, never ships a missing or
    // empty secret.
    let mut stage_ms = None;
    let staged_res = run_build_stage(
        pool,
        cfg,
        app,
        target,
        work.as_path(),
        src_dir.as_path(),
        &mut DeployBuildLog(progress),
        &mut stage_ms,
    )
    .await;
    // Persist the measured builder stage before a failure can propagate: a
    // builder that ran and failed consumed exactly this much machine time. A
    // persist failure must not mask the build outcome, so it only warns and
    // leaves the row's NULL (unknown) in place.
    if let (Some(id), Some(ms)) = (progress.id.as_deref(), stage_ms) {
        if let Err(e) = db::set_deploy_build_stage_ms(pool, id, ms).await {
            tracing::warn!(
                deploy_id = %id,
                error = %format!("{e:#}"),
                "deploy: build-stage measurement not persisted"
            );
        }
    }
    let staged = staged_res?;
    let BuildStage {
        uid: build_uid,
        gid: build_gid,
        cache,
        cgroup,
        step_env,
        src: staged_src,
        deploy_root,
        generated,
        required_secrets,
        void_app,
    } = staged;
    // The sandbox view the release stage below borrows: the owned step env
    // outlives this block exactly as the original `tenant_refs` did.
    let step_env_refs: Vec<(&str, &str)> = step_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let sb = Sandbox {
        uid: build_uid,
        gid: build_gid,
        env: &step_env_refs,
        cache: Some(&cache),
        cgroup: cgroup.as_deref(),
        fail_closed: cfg.tenancy.is_cloud(),
    };

    if db::get_app(pool, &app.id).await?.is_none() {
        anyhow::bail!("app {} deleted during build; aborting cello deploy", app.id);
    }

    // One-shot release command (`"release": "bun run db:migrate"` in the
    // tenant wrangler config), run once after build, before `cello deploy`.
    // Failure aborts: the old release keeps serving. 10 min hard timeout.
    // Release must not see root keys (SPEC, Build and release sandbox): in multi it gets the scoped
    // credential or is disabled with a clear log line; single keeps root.
    if let Some(release) = release_cmd(&src_dir).await {
        // The scope whose key the release holds: the environment's own
        // prefix for a preview deploy, the app's for production.
        let scope = match target.environment() {
            Some(env) => credentials::Scope::environment(env),
            None => credentials::Scope::app(app),
        };
        progress
            .step("release", DeployStatus::Building, &release)
            .await?;
        let scoped = credentials::tenant_process_credentials(pool, cfg, &scope)
            .await
            .ok()
            .flatten();
        if scoped.is_none() {
            progress
                .log(
                    DeployStatus::Building,
                    "release skipped: multi-tenant mode runs release commands only with scoped bucket credentials (SPEC, Scoped credentials)\n",
                )
                .await?;
        } else {
            let mut owned: Vec<(String, String)> = Vec::new();
            if let Some(s) = scoped {
                owned.push(("AWS_ACCESS_KEY_ID".into(), s.access_key));
                owned.push(("AWS_SECRET_ACCESS_KEY".into(), s.secret_key));
                if let Some(token) = s.session_token {
                    owned.push(("AWS_SESSION_TOKEN".into(), token));
                }
                owned.push(("AWS_REGION".into(), cfg.aws_region.clone()));
                owned.push(("AWS_DEFAULT_REGION".into(), cfg.aws_region.clone()));
                owned.push(("AWS_EC2_METADATA_DISABLED".into(), "true".into()));
            }
            owned.push(("S3_ENDPOINT".into(), cfg.s3_endpoint.clone()));
            owned.push(("NOITE_S3_BUCKET".into(), cfg.s3_bucket.clone()));
            // The prefix this deploy owns: production's fleet bucket, or the
            // environment's own — a release command must never touch the
            // other.
            let prefix = match target.environment() {
                Some(env) => format!("envs/{}/{}", app.slug, env.label),
                None => format!("fleets/{}", app.slug),
            };
            owned.push(("NOITE_APP_PREFIX".into(), prefix));
            let mut cmd_env: Vec<(&str, &str)> = owned
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            cmd_env.extend(step_env_refs.iter().copied());
            let sb_release = Sandbox {
                uid: sb.uid,
                gid: sb.gid,
                env: &cmd_env,
                cache: sb.cache,
                cgroup: sb.cgroup,
                fail_closed: sb.fail_closed,
            };
            // The release command runs with the checkout handed over: resolve
            // its directory against the pin and refuse anything outside it
            // before the step spawns, like every other tenant step.
            let release_cwd = exec::contained_step_cwd(&staged_src, &src_dir)?;
            let out = exec::run_sandboxed(
                "sh",
                &["-c", &release],
                &release_cwd,
                &sb_release,
                Duration::from_secs(600),
            )
            .await?;
            progress.output(&out.stdout, out.truncated).await?;
        }
    }

    // The release command ran tenant code with the checkout handed over:
    // refuse a replaced or relinked tree before taking it back.
    staged_src.verify()?;
    // Tenant steps are over, and every one of them killed its own cgroup
    // leaf and confirmed it empty before returning: take the tree back from
    // the build uid, fd-anchored end to end with no check-then-reopen by
    // name, so nothing left behind can change the bundle `cello deploy`
    // uploads. A hardlinked file owned by the build uid stays with it until
    // the worktree is wiped — inert with no tenant process left — while one
    // owned by anyone else, or a walk past its bounds, refuses the run
    // instead of handing an outside file over. The walk is blocking file
    // I/O, so it runs off the async workers.
    #[cfg(unix)]
    if let Some(tenant_uid) = sb.uid {
        // SAFETY: geteuid/getegid cannot fail.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let work_path = work.to_path_buf();
        let report = tokio::task::spawn_blocking(move || {
            exec::take_back_tree(&work_path, uid, gid, tenant_uid)
        })
        .await?;
        if report.failed > 0 || report.limited {
            anyhow::bail!(
                "could not take the worktree back from the build uid; refusing to deploy it"
            );
        }
        tracing::debug!(
            slug = %app.slug,
            changed = report.changed,
            skipped_hardlinks = report.skipped_hardlinks,
            "took the worktree back from the build uid"
        );
    }
    // Only now, with the pinned identity re-verified past the take-back and
    // no tenant process left to swap it, is the deploy root final: `cello
    // deploy` runs as the runner, so neither the root nor its config may
    // lead out of the worktree (a `dist` symlink into /data would otherwise
    // ship platform files into the tenant's bucket).
    let src_dir = staged_src.verify()?;
    if let Some(plan) = &generated {
        generated_config::write(&src_dir, &app.slug, plan)?;
    }
    let deploy_root = contained_deploy_root(&src_dir, &deploy_root)?;
    // Cloud deploy admission: refuse more distinct D1 identities than the
    // usage sampler reads (same canonical parser), so a tenant cannot stay
    // unmetered by declaring 17 databases. Standalone/personal installs keep
    // their existing behaviour.
    tenant_d1::enforce_cloud_d1_identity_cap(cfg, &deploy_root)?;
    // `release` and `build` are keys the runner consumes: cello deploy
    // refuses any config key it does not know, so drop them once they ran.
    // Cloudflare-only keys Cello refuses are translated away too, and named
    // in the log: a Worker binding by the same name reads as missing.
    let (mut dropped, mut rules_added) =
        strip_runner_keys_checked(&deploy_root, &cfg.accepted_config_keys).await?;
    if deploy_root != src_dir {
        let (more, added) = strip_runner_keys_checked(&src_dir, &cfg.accepted_config_keys).await?;
        dropped.extend(more);
        rules_added |= added;
    }
    dropped.sort();
    dropped.dedup();
    if !dropped.is_empty() {
        progress
            .log(
                DeployStatus::Building,
                &format!(
                    "config: ignoring Cloudflare-only keys cello does not support: {}\n",
                    dropped.join(", ")
                ),
            )
            .await?;
    }
    if rules_added {
        progress
            .log(
                DeployStatus::Building,
                "config: adding Wrangler's default module rules (the config names none)\n",
            )
            .await?;
    }
    // A native wrangler-style app that declares Cello's `ai` or
    // `send_email` bindings gets the same cohosted proxy script as a Void
    // app (Cello resolves each binding's `service` target within the fleet).
    let proxies_runtime = void_app || config_uses_void_proxy(&deploy_root)?;
    // The version metadata binding's values come from the host: the
    // deployment id this attempt serves and its RFC 3339 creation time.
    let deployment_created_at = get_deployment(pool, &fence.deployment_id)
        .await?
        .map(|row| row.created_at)
        .unwrap_or_else(crate::models::now_iso);
    fill_version_metadata(&deploy_root, &fence.deployment_id, &deployment_created_at)?;
    // Artifact built and checks passed: the candidate stages next. A newer
    // generation that won the target while the build ran stops this run
    // before it stages anything, instead of burning the heavy slot further.
    // Required-checks gate (stack spec §8.1, branch protection on the runner):
    // only the runner's recorded pass for this exact SHA under the current
    // policy promotes the candidate. A failed or stale check fails the
    // deploy here — before staging, migrating, or activating — so the live
    // version is untouched.
    match crate::workflows::checks::promotion_allowed(pool, &app.id, &commit_sha).await {
        Ok(verdict) if verdict.is_allowed() => {}
        Ok(verdict) => {
            let detail = format!(
                "required checks not satisfied for {}: {}",
                commit_sha,
                verdict.missing().join(", ")
            );
            progress
                .log(DeployStatus::Building, &format!("{detail}\n"))
                .await?;
            crate::edge::target_fence::fail(pool, fence, false, &detail).await;
            anyhow::bail!("{detail}");
        }
        Err(e) => {
            let detail = format!("required-checks gate unavailable: {e}");
            crate::edge::target_fence::fail(pool, fence, false, &detail).await;
            anyhow::bail!("{detail}");
        }
    }
    // Publish gate (stack spec §4.6): the instance-configured hook (Outer
    // moderation/quota) is consulted synchronously after the build and
    // before anything stages. A refusal fails the deploy here — like the
    // required-checks gate above, the live version is untouched. Unset
    // means no hook: the consultation is a no-op. Cloud tenancy sends
    // the complete manifest and fails closed over its caps (the error
    // below propagates before staging); other tenancies keep the
    // sampled manifest.
    if crate::edge::publish_gate::is_configured(cfg) {
        let manifest = if crate::edge::publish_gate::uses_complete_manifest(cfg) {
            crate::edge::publish_gate::build_complete_text_manifest(&deploy_root)
        } else {
            crate::edge::publish_gate::build_text_manifest(&deploy_root)
        }
        .map_err(|e| anyhow::anyhow!("publish-gate manifest failed: {e:#}"))?;
        let target_label = match target.environment() {
            Some(env) => env.id.clone(),
            None => "production".to_string(),
        };
        let request = crate::edge::publish_gate::GateRequest {
            deploy_id: fence.deployment_id.clone(),
            project_id: app.id.clone(),
            slug: app.slug.clone(),
            sha: commit_sha.clone(),
            target: target_label,
            files: manifest.files,
            text: manifest.text,
        };
        let verdict = crate::edge::publish_gate::consult(cfg, &request).await;
        crate::edge::publish_gate::audit_gate(
            pool,
            &app.id,
            target.environment_id(),
            Some(&commit_sha),
            &verdict,
        )
        .await;
        if !verdict.log_line.is_empty() {
            progress
                .log(DeployStatus::Building, &format!("{}\n", verdict.log_line))
                .await?;
        }
        if !verdict.proceed {
            let detail = format!("publish gate refused the deploy ({})", verdict.decision);
            crate::edge::target_fence::fail(pool, fence, false, &detail).await;
            anyhow::bail!("{detail}");
        }
    }
    if !crate::edge::target_fence::step(pool, fence, TargetDeployStatus::Checking).await? {
        anyhow::bail!("deploy superseded: a newer generation won the target; not staging");
    }
    progress
        .step(
            "deploy",
            DeployStatus::Deploying,
            &format!("cello deploy → {bucket}"),
        )
        .await?;

    // Managed Void sandbox (SPEC, Void sandbox controller): a Void app
    // whose built config carries a `durable_object`-policy containers
    // entry gets a controller cohosted in its fleet. The entry moves out
    // of the app config now — the merges below never touch `containers`,
    // so stripping first changes nothing they see — and the held entry
    // stages the controller after the merges. Detected once, here: the
    // required-secrets check, the runner-owned merge and the staging all
    // key on this one value.
    let sandbox_entry = if void_app {
        void_sandbox::take_sandbox_entry(&deploy_root)?
    } else {
        None
    };
    let has_sandbox = sandbox_entry.is_some();

    // Settings → Worker `vars` (SPEC, Tenant env): the app's settings, or the
    // environment's overrides over them, become the deployed config's `vars`
    // (a setting wins over the config's own value), so Worker code reads them
    // as `env.NAME`. Reserved platform names and required secrets with no
    // value fail the deploy here, before `cello deploy`, naming the variables
    // — never their values — in the log.
    let settings_label = match target.environment() {
        Some(_) => "Settings → Environment or this environment's Variable overrides",
        None => "Settings → Environment",
    };
    // A Void app's `BETTER_AUTH_SECRET` provisions before the load: minted
    // once per fleet (the app row for production, the environment's own
    // override row for a preview — a preview deploy never writes the app
    // row), unless a value already exists, so it flows through the ordinary
    // settings load into the merge below like a setting. Gated on Void, not
    // on the name's presence in `secrets.required`: Void's auth signal is
    // build-time source inference (`manifest.auth`), which plain builds do
    // not repeat into `required` (only `VOID_CLOUDFLARE_DEPLOY_BUILD=1`
    // does), while the auth middleware fails every request without the
    // secret — so an unread extra var on a non-auth app beats a broken auth
    // app.
    if void_app {
        let environment_id = target.environment().map(|env| env.id.as_str());
        if void_deploy::ensure_auth_secret(pool, &app.id, environment_id).await? {
            let provisioned_label = match target.environment() {
                Some(_) => "this environment's Variable overrides",
                None => "Settings → Environment",
            };
            progress
                .log(
                    DeployStatus::Deploying,
                    &format!(
                        "worker vars: no BETTER_AUTH_SECRET setting, so one was generated and stored in {} (set your own value there to replace it)\n",
                        provisioned_label
                    ),
                )
                .await?;
        }
    }
    // Sealed values unseal here too (stack spec §4.8): fail-closed like the
    // process-env path above.
    let worker_settings = match target.environment() {
        Some(env) => crate::service::env::environment_worker_settings_resolved(
            pool,
            cfg.master_key.as_ref(),
            &env.id,
        )
        .await
        .context("read the environment's settings for the Worker")?,
        None => crate::service::env::worker_settings_resolved_parts(
            pool,
            cfg.master_key.as_ref(),
            &app.id,
        )
        .await
        .context("read the app's settings for the Worker")?,
    };
    worker_vars::check_required(
        &required_secrets,
        &worker_settings,
        &worker_vars::provisioned_names(void_app, cfg.void_proxy.email_enabled(), has_sandbox),
        settings_label,
    )?;
    // Proxy-only settings (Void apps): the three credential names split
    // out for the proxy render before the app merges — they are refused
    // as app Worker vars, so the merges must never see them. The
    // required check above already ran on the full list; anything else
    // `VOID_PROXY_*` stays in the remainder and fails its merge loudly.
    let (proxy_settings, worker_settings) = if proxies_runtime {
        void_proxy::split_proxy_settings(worker_settings)
    } else {
        (void_proxy::ProxySettings::default(), worker_settings)
    };
    if let Some(stats) =
        worker_vars::merge_deploy_root(&deploy_root, &worker_settings, settings_label)?
    {
        if stats.merged > 0 {
            progress
                .log(DeployStatus::Deploying, &stats.log_line())
                .await?;
        }
    }
    // Runner-owned Void entries (SPEC, Deploy pipeline): identity vars,
    // runner-owned `services` and the `ISR_CACHE` namespace, merged into
    // the same config file the settings merge just wrote. Void apps only.
    // Native apps that declare `ai`/`send_email` get the cohosted proxy
    // token for the proxy script itself, never identity vars, `ISR_CACHE`
    // or the `__VOID_PROXY` binding in their own config. The ensured token
    // rides along so the proxy render below reuses this deploy's value
    // instead of re-reading the row (a rotation landing between the two
    // would split app and proxy).
    let (void_proxy_token, proxy_runtime_log) = prepare_proxy_runtime(
        pool,
        app,
        target.environment(),
        target.environment_id(),
        &deploy_root,
        &worker_settings,
        cfg.void_proxy
            .email_enabled()
            .then_some(cfg.void_proxy.email_domain.as_str()),
        settings_label,
        has_sandbox,
        void_app,
        proxies_runtime,
    )
    .await?;
    if let Some(line) = proxy_runtime_log {
        progress.log(DeployStatus::Deploying, &line).await?;
    }

    // The sandbox controller stages after the merges (SPEC, Void sandbox
    // controller): protocol check, bundle load, admission name, and the
    // mapped entry written to a staging dir. Only for a merged root: a
    // TOML-only root stages nothing (Cello refuses it, as before).
    //
    // Stock-CLI upload trees carry no `package.json`, so the bundle's
    // `void`-major check cannot run on them: an upload-staged tree was
    // laid from a manifest the deploy boundary already validated
    // (protocol, image, admission), which is the upload path's
    // compatibility evidence. The flag names this deploy's fetch shape —
    // an `refs/noite/uploads/` ref only ever stages validated uploads —
    // never the app's persistent project marker, so a git-built tree (one
    // with a `package.json`) keeps the spec check wherever it comes from.
    let from_validated_manifest = crate::api::void_platform::drive::is_upload_ref(fetch_ref);
    let staged_sandbox = match (&void_proxy_token, sandbox_entry) {
        (Some(_), Some(entry)) => {
            let staged = void_sandbox::StagedSandbox::stage(
                pool,
                &app.id,
                target.environment_id(),
                &void_sandbox::StageInputs {
                    entry,
                    app_root: &deploy_root,
                    src_dir: &src_dir,
                    bundle_dir: Path::new(&cfg.void_sandbox_bundle_dir),
                    max_concurrent: cfg.void_sandbox_max_concurrent,
                    from_validated_manifest,
                },
            )
            .await?;
            progress
                .log(DeployStatus::Deploying, &staged.log_line())
                .await?;
            Some(staged)
        }
        _ => None,
    };

    // Cello pulls container images for linux/amd64 unless told otherwise;
    // pin the pull to the nodes' own arch so arm64 installs pull native
    // images. Without containers Cello never reads it.
    let container_platform = format!("linux/{}", go_arch(std::env::consts::ARCH));
    // Sandbox containers (SPEC, Tenant isolation): refuse what tenants must
    // not deploy before Cello sees it, normalize Void's shape, and prepare
    // each Dockerfile (checked to run nothing, its images vetted and
    // pinned). A config that declares containers also stretches the
    // timeout over a first image pull. The staged controller entry plans
    // through the same step (its `NOITE_SANDBOX` gate refuses a sandbox app
    // on an install with containers off), with an unpinned registry ref
    // refused before anything prepares.
    let mut app_plan = build_output::plan_containers(&deploy_root, cfg.sandbox_disabled)?;
    let mut sandbox_plan = match &staged_sandbox {
        None => None,
        Some(staged) => build_output::plan_containers(staged.dir(), cfg.sandbox_disabled)
            .with_context(|| "the managed sandbox containers entry")?,
    };
    if let Some(plan) = &sandbox_plan {
        void_sandbox::check_registry_pin(plan)?;
    }
    // The pinned Dockerfile behind the staged entry, if it builds from
    // one: the render hashes it beside its build context.
    let mut sandbox_pinned: Option<(crate::deploy::container_image::Request, PathBuf)> = None;
    if app_plan.is_some() || sandbox_plan.is_some() {
        // One bound over every pull and vet, like the deploy's own.
        tokio::time::timeout(PREPARE_IMAGES_TIMEOUT, async {
            if let Some(plan) = app_plan.as_mut() {
                for (index, request) in plan.dockerfiles.clone() {
                    let dockerfile = crate::deploy::container_image::prepare(
                        &src_dir,
                        index,
                        &request,
                        &container_platform,
                    )
                    .await
                    .map_err(|e| e.context(format!("containers[{}] image", index)))?;
                    plan.set_dockerfile(index, &dockerfile);
                }
            }
            if let Some(plan) = sandbox_plan.as_mut() {
                for (index, request) in plan.dockerfiles.clone() {
                    let dockerfile = crate::deploy::container_image::prepare(
                        &src_dir,
                        index,
                        &request,
                        &container_platform,
                    )
                    .await
                    .map_err(|e| e.context("prepare the managed sandbox image"))?;
                    plan.set_dockerfile_absolute(index, &dockerfile);
                    sandbox_pinned = Some((request, dockerfile));
                }
            }
            anyhow::Ok(())
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "preparing container images took longer than {} s",
                PREPARE_IMAGES_TIMEOUT.as_secs()
            )
        })??;
    }
    if let Some(plan) = &app_plan {
        plan.write()?;
    }
    let declares_containers = app_plan.is_some();

    let scope_key = match target.environment() {
        Some(env) => crate::credentials::Scope::environment(env).key(),
        None => crate::credentials::Scope::app(app).key(),
    };
    let env_owned = s3::cello_cli_env(cfg, &scope_key);
    let mut env: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    env.push(("CELLO_CONTAINER_PLATFORM", container_platform.as_str()));
    // The ordered fleet deploy (SPEC, Void platform proxy): every script
    // staged with `cello deploy --no-activate` — the cohosted scripts first
    // (each skipped when unchanged), the tenant app last — the Void
    // migrations of a redeploy running against that staged generation
    // through `cello invoke`, then one `cello activate` serving the
    // generation. A Void app with a merged root renders its proxy here —
    // with the token the merge above ensured, read once for the whole
    // deploy — plus its sandbox controller when one staged (the
    // controller's lower order stages it first), while any other app
    // stages exactly one script, as before. The shared invocation fails
    // the deploy on a non-UTF-8 deploy root (work-dir-derived paths are
    // operator-influenced) instead of panicking the deploy task.
    let cohosted = if let Some(proxy_token) = &void_proxy_token {
        let mut scripts = Vec::new();
        if let Some(staged) = &staged_sandbox {
            let planned = sandbox_plan
                .as_ref()
                .context("staged sandbox controller declares no containers")?;
            // Blocking tree I/O (the build context walk): off the async
            // workers, as the other blocking reads in this pipeline.
            let image_digest = match sandbox_pinned.clone() {
                None => None,
                Some((request, pinned)) => {
                    let src = src_dir.clone();
                    let context = tokio::task::spawn_blocking(move || {
                        crate::deploy::container_image::context_digest(&src, &request)
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("build context digest failed: {}", e))??;
                    Some(void_sandbox::dockerfile_image_digest(&pinned, &context)?)
                }
            };
            let mut rendered = staged.render(planned.value(), image_digest)?;
            // The controller deploys from a staging dir while its pinned
            // Dockerfile sits in the vetted build context: Cello builds it
            // only with that context named as a read root.
            rendered.read_root = sandbox_pinned
                .as_ref()
                .and_then(|(_, pinned)| pinned.parent())
                .map(Path::to_path_buf);
            scripts.push(rendered);
        }
        scripts.push(void_proxy::render_proxy(&void_proxy::ProxyRenderCtx {
            app_id: &app.id,
            app_slug: &app.slug,
            proxy_token,
            api_origin: &cfg.public_api_origin(),
            environment_id: target.environment().map(|env| env.id.as_str()),
            operator: &cfg.void_proxy,
            settings: &proxy_settings,
        }));
        scripts
    } else {
        Vec::new()
    };
    let cello = void_cohost::CelloDeploy {
        cello_bin: cfg.cello_bin.as_str(),
        env: &env,
        bucket: bucket.as_str(),
        endpoint: cfg.s3_endpoint.as_str(),
        region: cfg.aws_region.as_str(),
        timeout: Duration::from_secs(120),
        sourcemap: None,
    };
    // The Worker map Cello writes for the Errors tab: in the work dir beside
    // the checkout, never inside the deploy root. Cello warns and writes
    // nothing for asset-only and Python projects, and for a `no_bundle`
    // entry without a sibling map it accepts; a missing file below then
    // means no worker map.
    let worker_map_path = work.join("worker.js.map");
    // A tenant build script runs with the whole work dir writable, so it may
    // have planted this path — a decoy file Cello would leave in place for
    // unmapped projects, or a symlink Cello's runner-owned write would
    // follow. The tree is runner-owned again by now and no tenant process
    // runs past this point, so drop whatever sits there: whatever Cello
    // writes afterwards is its own. If anything survives, refuse to deploy:
    // Cello's write would follow a surviving symlink.
    let _ = tokio::fs::remove_file(&worker_map_path).await;
    let _ = tokio::fs::remove_dir_all(&worker_map_path).await;
    match tokio::fs::symlink_metadata(&worker_map_path).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => anyhow::bail!("could not clear the worker source map path before deploy"),
        Err(e) => return Err(e).context("check the worker source map path before deploy"),
    }
    let app_side = void_cohost::FleetApp {
        dir: &deploy_root,
        cwd: Some(&work),
        timeout: if declares_containers {
            void_cohost::CONTAINER_DEPLOY_TIMEOUT
        } else {
            Duration::from_secs(120)
        },
        sourcemap: Some(&worker_map_path),
        read_root: Some(&src_dir),
    };
    let mut migrated_staged = false;
    let mut migrated_tenant_staged = false;
    // A diverted flip (static live, or a live worker missing a database the
    // new generation migrates) holds its route from the canary to the
    // reload: hoisted here because the reload (and its failure path) runs
    // after both branches below join.
    let mut diverted = false;
    // True once this deploy recorded its own divert hold row: only its own
    // early-failure paths release the hold. A divert inheriting a row leaves
    // the row and the memory hold alone — only a successful publish releases
    // an inherited hold.
    let mut divert_hold_created = false;
    let mut route_hold: Option<crate::edge::edge_table::RouteHold> = None;
    let mut old_pins: Option<(Vec<(String, String)>, String)> = None;
    // Void apps split the ordered deploy around their migrations: every
    // script staged first, the migrations driven against that staged
    // generation, then the one activate serving it. Every other app stages
    // and activates as one step, as before.
    let (stats, environment) = if void_app {
        let staged = void_cohost::stage_fleet_in_order(
            pool,
            &app.id,
            target.environment_id(),
            &cello,
            &cohosted,
            &app_side,
        )
        .await?;
        // The row the deploy targets must still be there before the fleet
        // starts: for a preview, the environment's row (a delete raced
        // this build). The staged migrate below can (re)start the fleet,
        // so the check runs before it.
        let environment = load_deploy_target(pool, procs, app, target).await?;
        // Staged migrations run against the previous generation — but only
        // when one was ever deployed. A first deploy has no servable
        // generation (a fleet cannot serve before the first activate writes
        // its pointer, so a health gate here could never pass): it skips
        // straight to the canary and activate below, and the post-activation
        // delivery runs its migrations against the adopted fleet. A parked
        // (scale-to-zero) fleet still wakes here on redeploys, so the
        // candidate is available to run migrations without public traffic
        // on it — the edge still routes the old generation until the
        // activate below. A previously deployed fleet that cannot boot has
        // no node for the staged invoke: with pending migration files the
        // deploy fails here rather than serving the new code on the old
        // schema, and with an empty tree the post-activation delivery below
        // runs, as before.
        let previously_deployed = match target.environment() {
            Some(env) => env.is_deployed(),
            None => app.is_deployed(),
        };
        if previously_deployed {
            match ensure_prior_fleet_healthy(pool, cfg, procs, logs, app, environment.as_ref())
                .await
            {
                Ok(()) => {
                    let deploy_id = progress.id.clone().unwrap_or_else(|| commit_sha.clone());
                    snapshot_production_d1_before_migrate(
                        &cello,
                        SnapshotInputs {
                            cfg,
                            scope_key: &scope_key,
                            app,
                            target,
                            deploy_id: &deploy_id,
                            deploy_root: &deploy_root,
                            src_dir: &src_dir,
                            progress: &mut *progress,
                        },
                    )
                    .await?;
                    // Staged migrations invoke the new worker on the live
                    // node through `cello invoke` — but only when the serving
                    // worker binds every database about to be migrated (a
                    // staged invoke against a database the live version never
                    // bound fails the deploy at `migrate` with `D1_ERROR:
                    // route RPC __D1Database …` — proven live, the D1 route
                    // has no store behind it until the new worker runs, and
                    // only activation provisions the database). A worker
                    // live version binding every migrating database migrates
                    // here, before activation, so the previous generation
                    // keeps serving on any failure. A static/asset-only live
                    // version — or a live worker that never bound a migrating
                    // database — diverts below: hold its route (503
                    // Starting), activate, reload onto the new generation,
                    // then migrate against that reloaded fleet before the
                    // route publish below. New code never serves on an old
                    // schema: the old version is replaced by 503s for the
                    // window, never by the new worker unmigrated. Anything
                    // else (missing or unparsable live config) refuses
                    // rather than activating blind.
                    let live_json: Option<&str> = match target.environment() {
                        Some(env) => env.deployed_config.as_deref(),
                        None => app.deployed_config.as_deref(),
                    };
                    let migrating = migrating_d1_databases(&deploy_root).await?;

                    match decide_staged_delivery(live_json, &migrating) {
                        StagedDelivery::Staged => {
                            // A stop past here would leave D1 half-migrated:
                            // claim `Migrating` (and the point of no return)
                            // before the staged delivery runs.
                            claim_migrating_stage(pool, fence, &mut *progress).await?;
                            migrate_void_app_staged(
                                MigrateInputs {
                                    pool,
                                    cfg,
                                    app,
                                    target,
                                    src_dir: &src_dir,
                                    deploy_root: &deploy_root,
                                    commit_sha: &commit_sha,
                                    progress: &mut *progress,
                                },
                                &cello,
                                &staged,
                            )
                            .await?;
                            migrated_staged = true;
                            // Preview auto-seed: the synthetic seed lands
                            // right after the staged migrations, before any
                            // traffic can reach the candidate. Production
                            // never seeds; a missing seed file is a quiet
                            // skip.
                            seed_preview_after_migrate(
                                cfg,
                                &cello,
                                &scope_key,
                                &deploy_root,
                                &src_dir,
                                target,
                                &mut *progress,
                            )
                            .await?;
                        }
                        StagedDelivery::DivertStatic => {
                            progress
                                .log(
                                    DeployStatus::Deploying,
                                    "migrate: the live version is static/asset-only (no worker); holding its route (503 Starting) while the new worker activates, reloads and migrates before serving traffic\n",
                                )
                                .await?;
                            diverted = true;
                        }
                        StagedDelivery::DivertUnbound(missing) => {
                            progress
                                .log(
                                    DeployStatus::Deploying,
                                    &format!(
                                        "migrate: the live worker never bound {}; holding its route (503 Starting) while the new database is migrated — the app is briefly unavailable during activate→reload→migrate→publish, then serves the migrated generation\n",
                                        quoted(&missing.iter().map(String::as_str).collect::<Vec<_>>())
                                    ),
                                )
                                .await?;
                            diverted = true;
                        }
                        StagedDelivery::Refuse(reason) => {
                            anyhow::bail!(
                                "migrate: {reason} (the previous generation keeps serving; redeploy to retry)"
                            );
                        }
                    }
                }
                Err(error) => {
                    refuse_staged_unavailable(
                        &mut *progress,
                        has_pending_void_migrations(&src_dir).await?,
                        &error,
                    )
                    .await?;
                }
            }
        }
        // Pre-activation canary: the staged generation proves it serves
        // before the one activate moves the pointer — a redeploy after its
        // staged migrate above, a first deploy, and the staged-unreachable
        // fallback alike. A failed probe fails the deploy here with nothing
        // activated, so the previous generation keeps serving.
        probe_staged_generation(
            cfg,
            &cello,
            &staged,
            void_proxy_token.as_deref(),
            &mut *progress,
        )
        .await?;
        // A diverted flip holds its route from here: the hold
        // starts after the canary above, so a bad build fails with the
        // route untouched — and the serving pins are captured before the
        // activate moves the pointer, so a post-activate failure can
        // reactivate them. Until the release after the migrate below, the
        // held target's hosts answer 503 Starting instead of reaching the
        // new worker before its migrations complete. A row the last divert
        // left behind is the last good pins (its restore failed closed):
        // inherit it instead of capturing the current pointer — which may
        // already be the failed generation — and never overwrite it here.

        if diverted {
            let hold_key = divert_hold_key(app, target);
            let inherited_pins = inherited_divert_pins(pool, &hold_key).await?;
            let held_target = held_target_for(app, target);
            route_hold = Some(crate::edge::edge_table::RouteHold::hold(held_target));
            if let Err(e) = crate::edge::edge_table::push_routes(pool, cfg).await {
                if inherited_pins.is_none() {
                    drop(route_hold.take());
                    anyhow::bail!(
                        "migrate: holding the route failed ({e:#}); nothing activated, the previous version keeps serving"
                    );
                }
                // Inherited: the row still names the last good pins, so keep
                // the hold (disarm the guard's drop) instead of opening the
                // route onto a possibly failed generation.
                if let Some(held) = route_hold.as_mut() {
                    held.keep();
                }
                anyhow::bail!(
                    "migrate: holding the route failed ({e:#}); nothing activated, the route stays held (503) on the last good pins"
                );
            }
            match inherited_pins {
                Some(pins) => {
                    old_pins = Some(pins);
                }
                None => match capture_serving_pins(&cello, &staged.primary).await {
                    Ok(pins) => {
                        // Persist the hold with the pins before the activate moves
                        // the pointer: a restart from here on must re-hold the
                        // route and reactivate these pins. A failed persist fails
                        // the deploy with nothing activated, like a failed
                        // capture.
                        match serde_json::to_string(&pins.0) {
                            Ok(pins_json) => {
                                let env_id = target.environment().map(|env| env.id.as_str());
                                if let Err(e) = crate::deployment_target::record_divert_hold(
                                    pool, &hold_key, &app.id, env_id, &pins_json, &pins.1,
                                )
                                .await
                                {
                                    release_divert_hold(
                                        pool,
                                        cfg,
                                        &mut route_hold,
                                        &mut *progress,
                                        app,
                                        target,
                                    )
                                    .await;
                                    anyhow::bail!(
                                        "migrate: persisting the route hold failed ({e:#}); nothing activated, the previous version keeps serving"
                                    );
                                }
                            }
                            Err(e) => {
                                release_divert_hold(
                                    pool,
                                    cfg,
                                    &mut route_hold,
                                    &mut *progress,
                                    app,
                                    target,
                                )
                                .await;
                                anyhow::bail!(
                                    "migrate: encoding the serving pins failed ({e:#}); nothing activated, the previous version keeps serving"
                                );
                            }
                        }
                        divert_hold_created = true;
                        old_pins = Some(pins);
                    }
                    Err(e) => {
                        release_divert_hold(
                            pool,
                            cfg,
                            &mut route_hold,
                            &mut *progress,
                            app,
                            target,
                        )
                        .await;
                        anyhow::bail!(
                            "migrate: capturing the serving pins failed ({e:#}); nothing activated, the previous version keeps serving"
                        );
                    }
                },
            }
        }
        let stats = match activate_after_staged_migrate(pool, app, target, &cello, staged, progress)
            .await
        {
            Ok(stats) => stats,
            Err(e) => {
                if activate_failure_restores_inherited_hold(
                    divert_hold_created,
                    &route_hold,
                    &old_pins,
                ) {
                    if let Some(held) = route_hold.as_mut() {
                        // The pointer may have moved, so restore the row's
                        // pins fail-closed instead of releasing the hold onto
                        // a possibly new, unmigrated generation.
                        return Err(abort_diverted_deploy(
                            DivertAbort {
                                pool,
                                cfg,
                                procs,
                                logs,
                                app,
                                target,
                                cello: &cello,
                                old_pins: &old_pins,
                                hold: held,
                                progress: &mut *progress,
                            },
                            e,
                        )
                        .await);
                    }
                }
                release_divert_hold(pool, cfg, &mut route_hold, &mut *progress, app, target).await;
                return Err(e);
            }
        };
        (stats, environment)
    } else {
        // Non-Void apps stage the same ordered generation and run the tenant
        // D1 migrations between stage and activate — but only when a previous
        // generation was ever deployed. A first deploy has no servable
        // generation (a fleet cannot serve before the first activate writes
        // its pointer, so a health gate here could never pass): it migrates
        // after activation below, against the adopted fleet. A failed
        // migration still fails the deploy with nothing activated on a
        // redeploy, so the previous generation keeps serving. A native app
        // that declares an `ai`/`send_email` binding still carries the
        // cohosted proxy (and its token); other non-Void apps do not.
        let staged = void_cohost::stage_fleet_in_order(
            pool,
            &app.id,
            target.environment_id(),
            &cello,
            &cohosted,
            &app_side,
        )
        .await?;
        let environment_before_activate = load_deploy_target(pool, procs, app, target).await?;
        let previously_deployed = match target.environment() {
            Some(env) => env.is_deployed(),
            None => app.is_deployed(),
        };
        if previously_deployed {
            match ensure_prior_fleet_healthy(
                pool,
                cfg,
                procs,
                logs,
                app,
                environment_before_activate.as_ref(),
            )
            .await
            {
                Ok(()) => {
                    let deploy_id = progress.id.clone().unwrap_or_else(|| commit_sha.clone());
                    snapshot_production_d1_before_migrate(
                        &cello,
                        SnapshotInputs {
                            cfg,
                            scope_key: &scope_key,
                            app,
                            target,
                            deploy_id: &deploy_id,
                            deploy_root: &deploy_root,
                            src_dir: &src_dir,
                            progress: &mut *progress,
                        },
                    )
                    .await?;
                    // Same point of no return as the Void staged delivery:
                    // a stop mid-apply would leave D1 half-migrated.
                    claim_migrating_stage(pool, fence, &mut *progress).await?;
                    migrate_tenant_d1(cfg, &cello, &scope_key, &deploy_root, &mut *progress)
                        .await?;
                    migrated_tenant_staged = true;
                    seed_preview_after_migrate(
                        cfg,
                        &cello,
                        &scope_key,
                        &deploy_root,
                        &src_dir,
                        target,
                        &mut *progress,
                    )
                    .await?;
                }
                Err(error) => {
                    refuse_staged_unavailable(
                        &mut *progress,
                        has_pending_tenant_migrations(&deploy_root).await?,
                        &error,
                    )
                    .await?;
                }
            }
        }
        probe_staged_generation(
            cfg,
            &cello,
            &staged,
            void_proxy_token.as_deref(),
            &mut *progress,
        )
        .await?;
        // A stop in the probe window must not activate: the staged pointer is
        // the last irreversible step before the fleet serves it. The commit
        // and the stop check are one atomic step, so a 200 answer for a stop
        // always means this activation does not happen.
        progress.commit_cancel()?;
        let stats =
            void_cohost::activate_staged(pool, &app.id, target.environment_id(), &cello, staged)
                .await?;
        let environment = load_deploy_target(pool, procs, app, target).await?;
        (stats, environment)
    };
    // The activation above ran past the point of no return, so a stop from
    // here answers 409 (the run committed) and cannot abort the rest of the
    // pipeline: the generation is already on the fleet. Every failure below
    // runs the diverted abort (reactivate the captured pins, reload, release
    // the hold, push): one error route, so no post-activate exit can drop
    // the hold while the new, unmigrated generation serves. A non-diverted
    // run holds nothing, so its error returns unchanged.
    let mut fleet_stopped_early = false;
    // Cello's map (when it wrote one) is final: read it now, chained through
    // the build's own entry map when one exists. The sourcemap store below
    // runs past the error block, so this lives outside it — and it is
    // infallible (a missing map becomes a log string), never abort-worthy.
    let worker_map =
        crate::telemetry::sourcemaps::read_cello_worker_map(&deploy_root, &worker_map_path)
            .await
            .map_err(|e| format!("{e:#}"));
    // The exact config this attempt activates, captured from trusted deploy
    // data below and carried to the generation-checked activation. Never
    // re-read from the singleton app row as activation evidence.
    let mut activated_config_fingerprint: Option<String> = None;
    let post_activate: anyhow::Result<()> = async {
        for line in stats.log_lines() {
            progress.log(DeployStatus::Deploying, &line).await?;
        }

        // Only production records the deployed Wrangler config on the app row:
        // it is what the app's storage views render, and a preview's config
        // must not overwrite it. A preview records its own config on its
        // environment row (`environment.deployed_config`, F3) instead, so the
        // data routes resolve the preview's bindings from the preview's config,
        // never production's. The record lives on the row rather than in the
        // preview's bucket prefix because the prefix is tenant-writable (the
        // preview's own scoped key and release command can overwrite it) while
        // the runner reads it back to hand to `cello` as config. Unconditional —
        // except on a diverted flip, which records the new config only after its
        // post-reload migrate succeeds below: an abort reactivates the old pins,
        // so the row must keep describing the old (still serving) config, or the
        // next deploy would decide `Staged` and invoke against a live node that
        // never bound the database. A deploy that drops the config file clears
        // the row instead of resurrecting stale bindings.
        let new_config = effective_config(&deploy_root).await;
        activated_config_fingerprint =
            Some(crate::config_fingerprint::activated_config_fingerprint(new_config.as_deref()));
        if !diverted {
            if environment.is_none() {
                db::set_deployed_config(pool, &app.id, new_config.as_deref()).await?;
            } else if let Some(env) = target.environment() {
                db::set_environment_deployed_config(pool, &env.id, new_config.as_deref()).await?;
            }
        }

        progress.check_cancel()?;
        progress.step = "start";
        // A diverted flip reloads onto the new generation while the route stays
        // held; the migrate below runs against that reloaded fleet, and a
        // failure there restores the captured pins (the pointer moved at the
        // activate above), so the previous version keeps serving instead of
        // stranding the new code behind the hold. Any other deploy fails open
        // as before.
        async {
            match &environment {
                Some(_) => {
                    let Some(env) = target.environment() else {
                        anyhow::bail!("environment deploy without its environment row");
                    };
                    supervisor::ensure_environment_fleet(pool, cfg, procs, logs, env).await?;
                    // A failed adoption fails the deploy with Cello's error: without
                    // this the old generation keeps serving and the row still says
                    // Success.
                    supervisor::reload_environment_fleet(env)
                        .await
                        .fail_deploy_on_failed(&supervisor::env_fleet_key(
                            &env.app_slug,
                            &env.label,
                        ))?;
                    Ok(())
                }
                None => {
                    supervisor::ensure_fleet(pool, cfg, procs, logs, app).await?;
                    supervisor::reload_fleet(app)
                        .await
                        .fail_deploy_on_failed(&app.slug)?;
                    Ok(())
                }
            }
        }
        .await?;
        // A non-diverted deploy releases here (no hold exists for it): the
        // guarded publish below republishes the route. A diverted flip keeps
        // its hold through the migrate below and releases there, so the
        // publish only ever republishes a migrated generation. (The guard's
        // drop is the backstop for any later `?` — the next tick then rebuilds
        // the table with the route restored.)
        if !diverted {
            if let Some(mut held) = route_hold.take() {
                held.release();
            }
        }

        // "Running" (and this row's success) means the fleet answers its
        // health/ready gate — not just that Cello was spawned. The reload above
        // races a cold boot (`started Cello` then `reload failed (connection
        // error)` within milliseconds), so confirm the gate before calling the
        // deploy live. This deploy holds the app's claim, so the wait ends the
        // moment the fleet is no longer a live child: a crash fails the deploy at
        // once, and a stop or teardown in the window (nobody wants it serving,
        // and a delete is queued on the claim) completes it as before.
        let fleet_port = match &environment {
            Some(env) => env.listen_port,
            None => app.listen_port,
        };
        if let Some(port) = fleet_port {
            let budget = std::time::Duration::from_secs(cfg.wake_timeout_s.max(1));
            tokio::select! {
                healthy = crate::fleet::sleep::wait_healthy(cfg, port, budget) => {
                    if !healthy {
                        anyhow::bail!("fleet not healthy within {}s", cfg.wake_timeout_s);
                    }
                }
                fate = supervisor::fleet_gone(procs, &fleet) => match fate {
                    supervisor::FleetFate::Removed => {
                        tracing::info!(fleet = %fleet, "fleet stopped before its health gate; deploy recorded");
                        fleet_stopped_early = true;
                    }
                    supervisor::FleetFate::Exited(why) => {
                        anyhow::bail!("cello exited before answering its health gate: {why}");
                    }
                },
            }
        }
        // Candidate fleet healthy (or adopted): it stages next. A newer
        // generation that won meanwhile stops this run before any migration
        // touches durable state.
        if !crate::edge::target_fence::step(pool, fence, TargetDeployStatus::Staging).await? {
            anyhow::bail!("deploy superseded: a newer generation won the target; not migrating");
        }

        // Migrations resolve here (applied against the staged candidate above,
        // applied against the adopted fleet below, or verified current — a stop
        // in the window defers them with a redeploy note in the deploy log).
        if !crate::edge::target_fence::step(pool, fence, TargetDeployStatus::Migrating).await? {
            anyhow::bail!("deploy superseded: a newer generation won the target; not migrating");
        }

        // D1 migrations for Void apps (SPEC, Deploy pipeline): a staged-path
        // redeploy already ran them against the staged generation above, so only
        // a first deploy — a fleet no staged invoke could reach — or a diverted
        // flip runs them here, against the adopted fleet, before the deploy is
        // marked success. A diverted flip holds its route (503) across this, so
        // public traffic never reaches the new worker unmigrated; a failure
        // restores the captured pins. A stop in the window skips them like it
        // skips the gate (redeploy to run them); anything else failing fails
        // the deploy.
        if void_app && !migrated_staged && !fleet_stopped_early {
            if diverted {
                // The first touch creates databases the live version never
                // bound: a staged invoke cannot migrate them (the D1 route has
                // no store behind it until the worker runs — proven live, the
                // post-activate staged-pins invoke fails the same D1_ERROR as
                // the pre-activation one), so the diverted delivery runs
                // against the reloaded fleet, like a first deploy. The claim
                // is the point of no return: a stop past it is refused, like
                // the staged path. A newer generation cannot exist here
                // (same-app deploys serialize on the app claim), so a failure
                // restores the captured pins below.
                let diverted_migrate: anyhow::Result<()> = async {
                    claim_migrating_stage(pool, fence, &mut *progress).await?;
                    migrate_void_app(MigrateInputs {
                        pool,
                        cfg,
                        app,
                        target,
                        src_dir: &src_dir,
                        deploy_root: &deploy_root,
                        commit_sha: &commit_sha,
                        progress: &mut *progress,
                    })
                    .await?;
                    seed_preview_after_migrate(
                        cfg,
                        &cello,
                        &scope_key,
                        &deploy_root,
                        &src_dir,
                        target,
                        &mut *progress,
                    )
                    .await?;
                    Ok(())
                }
                .await;
                diverted_migrate?;
                // The reloaded fleet runs the migrated generation: the new
                // config describes what serves now, and the persisted hold
                // must go in the same transaction — a crash between the two
                // would leave boot reactivating the old pins while the row
                // already names the new config. Then release the memory hold
                // so the guarded publish below republishes the route.
                crate::deployment_target::record_deployed_config_and_clear_hold(
                    pool,
                    &app.id,
                    target.environment().map(|env| env.id.as_str()),
                    new_config.as_deref(),
                    &divert_hold_key(app, target),
                )
                .await?;
                if let Some(mut held) = route_hold.take() {
                    held.release();
                }
            } else {
                migrate_void_app(MigrateInputs {
                    pool,
                    cfg,
                    app,
                    target,
                    src_dir: &src_dir,
                    deploy_root: &deploy_root,
                    commit_sha: &commit_sha,
                    progress: &mut *progress,
                })
                .await?;
                seed_preview_after_migrate(
                    cfg,
                    &cello,
                    &scope_key,
                    &deploy_root,
                    &src_dir,
                    target,
                    &mut *progress,
                )
                .await?;
            }
        } else if void_app && !migrated_staged {
            if diverted {
                // The fleet vanished mid-deploy (a teardown raced it): nothing
                // can run the migrations, so unhold and let the publish below
                // point the route at the new generation like any other deploy
                // whose fleet stopped early — a redeploy recovers. The deploy
                // still publishes, so the new config is recorded as before.
                crate::deployment_target::record_deployed_config_and_clear_hold(
                    pool,
                    &app.id,
                    target.environment().map(|env| env.id.as_str()),
                    new_config.as_deref(),
                    &divert_hold_key(app, target),
                )
                .await?;
                if let Some(mut held) = route_hold.take() {
                    held.release();
                }
            }
            progress
            .log(
                DeployStatus::Deploying,
                "migrate: skipped (the fleet stopped before its health gate; redeploy to run migrations)\n",
            )
            .await?;
        }
        Ok(())
    }
    .await;
    // One error route for everything past the activate: a diverted flip
    // still holds its route here, so restore the captured pins (the abort
    // reactivates, reloads, releases and pushes); anything else returns the
    // failure unchanged.
    if let Err(e) = post_activate {
        if let Some(held) = route_hold.as_mut() {
            return Err(abort_diverted_deploy(
                DivertAbort {
                    pool,
                    cfg,
                    procs,
                    logs,
                    app,
                    target,
                    cello: &cello,
                    old_pins: &old_pins,
                    hold: held,
                    progress: &mut *progress,
                },
                e,
            )
            .await);
        }
        return Err(e);
    }
    // D1 migrations for non-Void apps: a redeploy already ran them between
    // stage and activate above, so only a first deploy — or a redeploy whose
    // prior fleet could not boot — runs them here, against the adopted fleet,
    // before the deploy is marked success. A stop in the window skips them
    // like it skips the gate (redeploy to run them); anything else failing
    // fails the deploy. A rollback to an older sha never un-applies: Cello
    // skips already-applied rows and only applies what is pending.
    if !void_app && !migrated_tenant_staged && !fleet_stopped_early {
        migrate_tenant_d1(cfg, &cello, &scope_key, &deploy_root, &mut *progress).await?;
        seed_preview_after_migrate(
            cfg,
            &cello,
            &scope_key,
            &deploy_root,
            &src_dir,
            target,
            &mut *progress,
        )
        .await?;
    } else if !void_app && !migrated_tenant_staged {
        progress
            .log(
                DeployStatus::Deploying,
                "migrate: skipped (the fleet stopped before its health gate; redeploy to run migrations)\n",
            )
            .await?;
    }

    // Healthy: route it at the edge before the row says so. Every Success
    // write below re-applies the same transition, but a client that waits
    // for the row (the CLI's push note, the UI, the e2e) must not reach the
    // edge before its table carries the new target and get "Starting".
    // A stop that landed while the fleet came up must not take traffic: the
    // row says failed and the previous generation keeps serving.
    progress.check_cancel()?;
    // Generation-fenced activation: only the winning generation flips the
    // serving pointer, in the same transaction that supersedes the previous
    // serving row. A stale run (or one whose row closed) never reaches the
    // edge push below — the previous generation keeps serving.
    if !crate::edge::target_fence::activate_for_route(
        pool,
        fence,
        activated_config_fingerprint.as_deref(),
    )
    .await?
    {
        anyhow::bail!("deploy superseded: a newer generation won the target; not routing");
    }
    // Generation enforced at push: re-read the committed serving state and
    // refuse to publish anything behind it. Guard, legacy mark, and push
    // are one critical section, so a back-to-back activation cannot land
    // its route underneath a newer one.
    publish_guarded_route(pool, cfg, app, target, &commit_sha, fence).await?;

    // Per-deploy source maps for the Errors tab (symbolication at read
    // time): the Worker map `cello deploy --sourcemap` wrote, plus every
    // client map the build emitted. Best-effort — the deploy already
    // succeeded — so a failure is a log line, never a failed deploy.
    match crate::telemetry::sourcemaps::store_deploy_maps(
        pool,
        cfg,
        &crate::telemetry::sourcemaps::StoreMaps {
            app_id: &app.id,
            environment_id: target.environment_id(),
            bucket_uri: &bucket,
            sha: &commit_sha,
            deploy_root: &deploy_root,
        },
        worker_map,
    )
    .await
    {
        Ok(summary) => {
            progress
                .log(DeployStatus::Success, &format!("sourcemaps: {summary}\n"))
                .await?;
        }
        Err(e) => {
            progress
                .log(
                    DeployStatus::Success,
                    &format!("sourcemaps skipped: {e:#}\n"),
                )
                .await?;
        }
    }

    progress
        .log(DeployStatus::Success, "deploy complete\n")
        .await?;
    // Workload identity the new generation serves (see
    // `deploy::oidc_identity`): when the activated config carries OIDC
    // bindings, ask the fleet binary (`cello deploy --dry-run --json`)
    // what the deployment reports and stamp the deploy row verbatim —
    // the dashboard trust snippets and the authority's workload-token
    // exchange read it back. Best-effort like the sourcemaps above:
    // traffic already routes to the new generation, so failing the row
    // now would lie about what serves — a failure is a log line, never a
    // failed deploy, and the exchange fails closed until the next
    // successful deploy records it. The stamp itself is a guarded writer
    // (the row must still read `success`). The config is re-read from the
    // staged deploy root (the trusted deploy data, never the app row),
    // the same source the success above recorded as the deployed config.
    {
        let (account_id, origin) = match target.environment() {
            Some(env) => (
                crate::deploy::oidc_identity::account_id_for_env(&env.id),
                crate::deploy::oidc_identity::origin_for_env(cfg, env),
            ),
            None => (
                crate::deploy::oidc_identity::account_id_for_app(&app.id),
                crate::deploy::oidc_identity::origin_for_app(cfg, app),
            ),
        };
        if let Some(deploy_id) = progress.id.clone() {
            let activated = crate::deploy::build::effective_config(&deploy_root).await;
            if let Err(e) = crate::deploy::oidc_identity::record_if_oidc(
                pool,
                &cfg.cello_bin,
                &deploy_id,
                &account_id,
                &origin,
                &deploy_root,
                activated.as_deref(),
                std::time::Duration::from_secs(cfg.build_timeout_s),
            )
            .await
            {
                tracing::warn!(deploy_id = %deploy_id, error = format!("{e:#}"), "workload identity not recorded");
            }
        }
    }
    tracing::info!(fleet = %fleet, sha = %&commit_sha[..12.min(commit_sha.len())], "deploy ok");
    // It is live: status, fleet and reload are all done above, so the
    // worktree wipe runs detached. Nothing that waits on this deploy — the app
    // lock, the next push, a delete — is held open by it.
    work_guard.disarm();
    tokio::spawn(wipe_worktree(work));
    Ok(())
}

/// Removes the deploy worktree when its deploy never reaches the happy-path
/// wipe: early errors (`?` past the worktree's creation) drop the future,
/// and `Drop` is the only cleanup that still runs. Removal itself cannot
/// await in `Drop`, so it goes to a detached task under the runtime (which
/// is all that exists on this path), with the system `rm` for
/// tenant-shaped trees.
struct WorktreeGuard {
    path: Option<std::path::PathBuf>,
}

impl WorktreeGuard {
    fn new(path: std::path::PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            // The removal cannot await in `Drop`, so it goes to a detached
            // task under the runtime; without one (only tests hit that) it
            // falls back to the blocking `rm`, never to a blocking walk.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Err(e) = crate::host::exec::remove_tree_rm(path.clone()).await {
                        tracing::warn!(path = %path.display(), error = %format!("{e:#}"), "deploy worktree wipe failed");
                    }
                });
            } else if let Err(e) = crate::host::exec::remove_tree_rm_blocking(&path) {
                tracing::warn!(path = %path.display(), error = %format!("{e:#}"), "deploy worktree wipe failed");
            }
        }
    }
}
