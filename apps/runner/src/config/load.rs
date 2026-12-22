//! Assembling a `Config` from the environment: `from_env`, validation,
//! credential resolution. `mod.rs` keeps the `Config` struct and the
//! `from_env` entry; everything here is the assembly behind it.
use std::env;

use super::common::*;
use super::edge::*;
use super::fleet::*;
use super::sandbox::*;
use super::storage::*;
use super::telemetry::*;
use super::tenancy::*;
use super::void_proxy::*;
use super::Config;
use crate::credentials::master_key::MasterKey;
use crate::credentials::{Credentials, ProviderSetting, StoreAccess};

impl super::Config {
    pub(crate) fn from_env_inner() -> anyhow::Result<Config> {
        let runner_token = env_or(&["RUNNER_TOKEN"], "dev-runner-token");
        if runner_token.is_empty() {
            anyhow::bail!("RUNNER_TOKEN must not be empty");
        }
        let base_domain =
            normalize_host(&env::var("BASE_DOMAIN").unwrap_or_else(|_| "localhost".into()));
        if base_domain.is_empty() {
            anyhow::bail!(
                "BASE_DOMAIN must not be empty (got blank); set it to your domain, e.g. noite.now"
            );
        }
        if !is_localhost_domain(&base_domain) && runner_token == "dev-runner-token" {
            anyhow::bail!(
                "refusing default RUNNER_TOKEN on non-localhost {base_domain}; set RUNNER_TOKEN in .env"
            );
        }
        let db = env::var("NOITE_DB").unwrap_or_else(|_| "./data/noite.sqlite".into());
        let database_url = if db.starts_with("sqlite:") {
            db
        } else {
            format!("sqlite:{db}?mode=rwc")
        };
        let mut env_problems: Vec<String> = Vec::new();
        let http_port: u16 = env_num("HTTP_PORT", 9080, "a port number", &mut env_problems);
        let https_port: u16 = env_num("HTTPS_PORT", 9443, "a port number", &mut env_problems);
        let git_public_base = env::var("GIT_PUBLIC_BASE").unwrap_or_else(|_| {
            if is_localhost_domain(&base_domain) {
                format!("http://git.{base_domain}:{http_port}")
            } else {
                format!("https://git.{base_domain}")
            }
        });
        let auto_https =
            parse_auto_https(env::var("CADDY_AUTO_HTTPS").ok().as_deref(), &base_domain);
        let tenancy = match parse_tenancy(env::var("NOITE_TENANCY").ok().as_deref(), &base_domain) {
            Ok(tenancy) => tenancy,
            Err(problem) => {
                env_problems.push(problem);
                if is_localhost_domain(&base_domain) {
                    Tenancy::Single
                } else {
                    Tenancy::Multi
                }
            }
        };
        let credential_setting = ProviderSetting::parse(
            env::var("NOITE_CREDENTIAL_PROVIDER").ok().as_deref(),
            &mut env_problems,
        );
        let (fleet_port_min, fleet_port_max) = parse_fleet_ports(&mut env_problems);
        let source_ports = crate::config::source::parse_source(&mut env_problems);
        // The per-app ceiling defaults to the effective platform default, so
        // in multi a tenant can only lower its cap until the operator raises
        // the ceiling.
        let fleet_memory_mb: u32 = env_num(
            "RUNNER_FLEET_MEMORY_MB",
            512,
            "a non-negative integer",
            &mut env_problems,
        );
        let fleet_cpu_max = parse_cpu_max(
            "RUNNER_FLEET_CPU_MAX",
            FLEET_CPU_MAX_DEFAULT,
            &mut env_problems,
        );
        // The same detection sizes the resident set: one budget for the
        // per-fleet caches and the shared-cgroup shed threshold, and the
        // core count for how many fleets and builds may start at once.
        let total_memory = crate::fleet::memory::total_bytes();
        let cores = crate::fleet::memory::cores();
        let fleet_local_cache_default = fleet_local_cache_default_mb(total_memory);
        let container_shed_default = container_shed_default_mb(total_memory);
        let fleet_spawn_batch_default = fleet_spawn_batch_default(cores);
        let build_concurrency_default = build_concurrency_default(cores);
        // Read once, stripped, for `s3_endpoint` and the credential
        // provider's `StoreAccess` alike: provider detection, the install tag
        // and request URLs must see the same endpoint the rest of the runner
        // does.
        let s3_endpoint_as_configured =
            env::var("S3_ENDPOINT").unwrap_or_else(|_| "http://rustfs:9000".into());
        let s3_endpoint = strip_endpoint_userinfo(&s3_endpoint_as_configured);
        // Concurrent builds share the box: split the build half of memory
        // between them, so the default budget does not multiply by the slot
        // count.
        let build_concurrency: u32 = env_num(
            "RUNNER_BUILD_CONCURRENCY",
            build_concurrency_default,
            "an integer",
            &mut env_problems,
        );
        let build_memory_default = build_memory_default_mb(total_memory, build_concurrency);
        let build_swap_default =
            build_swap_default_mb(crate::fleet::memory::swap_total_bytes(), build_concurrency);
        // An explicit threshold (minutes or hours, including 0 = never)
        // always wins; only an unset/blank pair derives from detected memory,
        // so a small host sleeps sooner without the operator sizing anything.
        let sleep_default_s = sleep_after_default_s(total_memory);
        let sleep_after_s = sleep_after_setting_s(sleep_default_s, &mut env_problems);
        // Noite CI (SPEC): a repo's `noite.ci.yaml` runs in containers. The
        // default image is always in the allowlist, so a config that names
        // nothing still runs; `RUNNER_CI_IMAGES` replaces the rest.
        let ci_default_image = env_or(&["RUNNER_CI_IMAGE"], "oven/bun:1.4.4");
        let mut ci_allowed_images: Vec<String> = env::var("RUNNER_CI_IMAGES")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(|v| {
                v.split(',')
                    .map(str::trim)
                    .filter(|image| !image.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if !ci_allowed_images
            .iter()
            .any(|image| image == &ci_default_image)
        {
            ci_allowed_images.push(ci_default_image.clone());
        }
        let ci_network = env_or(&["RUNNER_CI_NETWORK"], "bridge");
        let tunnel_ingress =
            crate::edge::tunnel::ingress_enabled(std::env::var("NOITE_INGRESS").ok().as_deref())
                .unwrap_or(false);
        // The one tunnel edge address (see `tunnel_edge_bind`): parsed here
        // for the Caddy listener and by `TunnelConfig::from_map` for the
        // cloudflared target, from the same env var through the same parse.
        // Recorded as an env problem (never a silent default) so `validate`
        // refuses the boot naming the var.
        let tunnel_edge_bind = match crate::edge::tunnel::parse_edge_bind(
            std::env::var("NOITE_TUNNEL_EDGE_UPSTREAM").ok().as_deref(),
        ) {
            Ok(bind) => bind.authority(),
            Err(e) => {
                env_problems.push(e);
                crate::edge::tunnel::TUNNEL_EDGE_BIND.to_string()
            }
        };
        // Unknown values refuse the boot (fail closed); the default keeps
        // the API off the public tunnel. `TunnelConfig::from_map` parses
        // the same var for the child, so the two cannot disagree.
        let tunnel_public_api = match std::env::var("NOITE_TUNNEL_PUBLIC_API") {
            Err(_) => crate::edge::tunnel::PublicApiMode::TailscaleOnly,
            Ok(raw) if raw.trim().is_empty() => crate::edge::tunnel::PublicApiMode::TailscaleOnly,
            Ok(raw) => match crate::edge::tunnel::PublicApiMode::parse(&raw) {
                Ok(mode) => mode,
                Err(e) => {
                    env_problems.push(e);
                    crate::edge::tunnel::PublicApiMode::TailscaleOnly
                }
            },
        };
        let external_ingress =
            crate::edge::tunnel::external_ingress(std::env::var("NOITE_INGRESS").ok().as_deref())
                .unwrap_or(false);
        let external_ingress_uids = env_external_ingress_uids(&mut env_problems);
        // Reserved state-page prefix (stack spec §4.5): must name a real
        // path, never the whole site — `/` would swallow every app route.
        let mut state_path_prefix =
            env::var("NOITE_STATE_PATH_PREFIX").unwrap_or_else(|_| "/.noite".into());
        // `reserved()` matches on the literal prefix: a trailing slash would
        // reserve `/.outer/` but miss `/.outer`, so normalize before the
        // edge and the hook both read it.
        while state_path_prefix.len() > 1 && state_path_prefix.ends_with('/') {
            state_path_prefix.pop();
        }
        if !state_path_prefix.starts_with('/') || state_path_prefix.len() < 2 {
            env_problems.push(format!(
                "NOITE_STATE_PATH_PREFIX={state_path_prefix:?} must start with `/` and name a path (e.g. `/.noite`)"
            ));
        }
        let edge_auth = parse_edge_auth(&state_path_prefix, &mut env_problems);
        // Hostile strangers share base domains in every multi-tenant mode
        // (`multi` and `cloud`), so isolation defaults on there: reaching
        // boot with it off means an explicit opt-out, which the boot log
        // warns about and `/ready` reports. Any other explicit value besides
        // the bool spellings below is a boot problem, like every other
        // strictly-parsed flag.
        let cookie_isolation = match env::var("NOITE_COOKIE_ISOLATION")
            .ok()
            .map(|raw| raw.trim().to_ascii_lowercase())
            .as_deref()
        {
            None | Some("") => !tenancy.is_single(),
            Some("1") | Some("true") | Some("yes") | Some("on") => true,
            Some("0") | Some("false") | Some("no") | Some("off") => false,
            Some(other) => {
                env_problems.push(format!(
                    "NOITE_COOKIE_ISOLATION={other:?} must be a bool (1/true/yes/on or 0/false/no/off); unset defaults to the tenancy (on for multi and cloud)"
                ));
                false
            }
        };
        // The isolation prefix must itself be `__Host-`: only a host-locked
        // name is safe to mint, since a tossed `Domain=` cookie can never
        // carry a `__Host-` name back.
        // A bare compose `NOITE_COOKIE_PREFIX:` forwards nothing when unset,
        // and every other reader treats blank as unset: an explicit empty
        // keeps the default instead of refusing the boot.
        let cookie_prefix = env::var("NOITE_COOKIE_PREFIX")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "__Host-n.".into());
        if !cookie_prefix.starts_with("__Host-") || cookie_prefix.len() < "__Host-x".len() {
            env_problems.push(format!(
                "NOITE_COOKIE_PREFIX={cookie_prefix:?} must start with `__Host-` (e.g. `__Host-n.`)"
            ));
        }
        let cf_api_token = env::var("NOITE_CF_API_TOKEN")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let cf_zone_id = env::var("NOITE_CF_ZONE_ID")
            .ok()
            .filter(|v| !v.trim().is_empty());
        if cf_api_token.is_some() != cf_zone_id.is_some() {
            env_problems.push(
                "NOITE_CF_API_TOKEN and NOITE_CF_ZONE_ID must be set together (cache purge needs both)".into(),
            );
        }
        let cf_api_base = env::var("NOITE_CF_API_BASE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "https://api.cloudflare.com".into());
        let cf_fallback_host =
            match parse_cf_fallback_host(env::var("NOITE_CF_FALLBACK_HOST").ok().as_deref()) {
                Ok(host) => host,
                Err(problem) => {
                    env_problems.push(problem);
                    None
                }
            };
        let otel_collector =
            match parse_otel_collector(env::var("RUNNER_OTEL_COLLECTOR").ok().as_deref()) {
                Ok(collector) => collector,
                Err(problem) => {
                    env_problems.push(problem);
                    None
                }
            };
        let otel_headers = match parse_otel_headers(env::var("RUNNER_OTEL_HEADERS").ok().as_deref())
        {
            Ok(headers) => headers,
            Err(problem) => {
                env_problems.push(problem);
                OtelHeaders::default()
            }
        };
        if otel_collector.is_none() && !otel_headers.is_empty() {
            env_problems.push(
                "RUNNER_OTEL_HEADERS needs RUNNER_OTEL_COLLECTOR (headers ride the collector export, which is off)".into(),
            );
        }
        let accepted_config_keys: Vec<String> = match env::var("NOITE_ACCEPTED_CONFIG_KEYS") {
            Ok(raw) if !raw.trim().is_empty() => raw
                .split(',')
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .map(str::to_string)
                .collect(),
            _ => DEFAULT_ACCEPTED_CONFIG_KEYS
                .iter()
                .map(|k| k.to_string())
                .collect(),
        };
        if accepted_config_keys.is_empty() {
            env_problems.push(
                "NOITE_ACCEPTED_CONFIG_KEYS parsed to no keys; unset it for the default allowlist"
                    .into(),
            );
        }
        let publish_gate_url = env::var("NOITE_PUBLISH_GATE_URL")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let publish_gate_secret = env::var("NOITE_PUBLISH_GATE_SECRET")
            .ok()
            .filter(|v| !v.trim().is_empty());
        if publish_gate_url.is_some() && publish_gate_secret.is_none() {
            env_problems.push(
                "NOITE_PUBLISH_GATE_URL needs NOITE_PUBLISH_GATE_SECRET (unsigned gate requests are refused)".into(),
            );
        }
        let publish_gate_timeout_secs = match env::var("NOITE_PUBLISH_GATE_TIMEOUT_SECS") {
            Ok(raw) if !raw.trim().is_empty() => match raw.trim().parse::<u64>() {
                Ok(secs) if (1..=300).contains(&secs) => secs,
                _ => {
                    env_problems.push(format!(
                        "NOITE_PUBLISH_GATE_TIMEOUT_SECS={raw:?} must be 1-300 (seconds)"
                    ));
                    10
                }
            },
            _ => 10,
        };
        let on_error_raw = env::var("NOITE_PUBLISH_GATE_ON_ERROR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(|v| v.trim().to_ascii_lowercase());
        let publish_gate_on_error = match on_error_raw.as_deref() {
            None | Some("deny") => PublishGateOnError::Deny,
            Some("allow") => PublishGateOnError::Allow,
            Some(raw) => {
                env_problems.push(format!(
                    "NOITE_PUBLISH_GATE_ON_ERROR={raw:?} must be `deny` or `allow` (default `deny`)"
                ));
                PublishGateOnError::Deny
            }
        };
        let transfer_destination = parse_transfer_destination(&mut env_problems);
        let transfer_scratch = parse_transfer_scratch(&mut env_problems);
        let transfer_source_hosts = parse_transfer_source_hosts(&mut env_problems);
        let transfer_import = parse_transfer_import_limits(&mut env_problems);
        let cfg = Config {
            bind: env_or(&["RUNNER_BIND"], "0.0.0.0:8080"),
            runner_token,
            dashboard_origins: crate::api::v1::DashboardOrigins::parse(
                env::var("NOITE_DASHBOARD_ORIGINS").ok().as_deref(),
            )?,
            database_url,
            // Set by boot from `master_key::load_or_init` before any bucket
            // mutation; credential paths fail closed while it is `None`.
            master_key: None,
            github_api_base: env_or(&["GITHUB_API_BASE"], "https://api.github.com"),
            s3_endpoint: s3_endpoint.clone(),
            s3_endpoint_as_configured: s3_endpoint_as_configured.clone(),
            s3_public_endpoint: env::var("S3_PUBLIC_ENDPOINT")
                .unwrap_or_else(|_| "http://127.0.0.1:9000".into()),
            s3_bucket: env_or(&["NOITE_S3_BUCKET"], "noite"),
            transfer_destination,
            transfer_scratch,
            transfer_source_hosts,
            transfer_import,
            aws_region: env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".into()),
            aws_access_key_id: env::var("AWS_ACCESS_KEY_ID")
                .or_else(|_| env::var("RUSTFS_ACCESS_KEY"))
                .unwrap_or_else(|_| DEV_S3_ACCESS_KEY.into()),
            aws_secret_access_key: env::var("AWS_SECRET_ACCESS_KEY")
                .or_else(|_| env::var("RUSTFS_SECRET_KEY"))
                .unwrap_or_else(|_| DEV_S3_SECRET_KEY.into()),
            base_domain: base_domain.clone(),
            control_extra_hosts: env::var("CONTROL_EXTRA_HOSTS")
                .map(|v| {
                    parse_host_list(&v)
                        .into_iter()
                        .map(|host| normalize_host(&host))
                        .collect()
                })
                .unwrap_or_default(),
            work_dir: env_or(&["RUNNER_WORK_DIR"], "/data/runner"),
            caddyfile_path: env::var("CADDYFILE_PATH")
                .unwrap_or_else(|_| "/data/caddy/Caddyfile".into()),
            routes_path: env::var("CADDY_ROUTES_PATH")
                .unwrap_or_else(|_| "/data/caddy/routes.json".into()),
            caddy_access_log: env::var("CADDY_ACCESS_LOG")
                .unwrap_or_else(|_| "/data/caddy/access.log".into()),
            cello_bin: env_or(&["CELLO_BIN"], "cello"),
            r2_upload_cap: env_num(
                "RUNNER_FAROL_R2_UPLOAD_CAP",
                104_857_600usize,
                "a non-negative integer",
                &mut env_problems,
            ),
            fleet_port_min,
            fleet_port_max,
            poll_ms: env_num(
                "RUNNER_POLL_MS",
                5000,
                "a non-negative integer",
                &mut env_problems,
            ),
            tip_sweep_s: env_num(
                "RUNNER_TIP_SWEEP_S",
                60,
                "a non-negative integer",
                &mut env_problems,
            ),
            // Everything Caddy proxies to lives in this container.
            caddy_upstream_host: "127.0.0.1".into(),
            http_port,
            https_port,
            auto_https,
            caddy_api_upstream: API_UPSTREAM.into(),
            caddy_admin_url: env::var("CADDY_ADMIN_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:2019".into()),
            git_public_base,
            source_listen_port: source_ports.listen_port,
            source_internal_port: source_ports.internal_port,
            source_max_push_bytes: source_ports.max_push_bytes,
            max_apps_per_user: env_num(
                "RUNNER_MAX_APPS_PER_USER",
                10,
                "a non-negative integer",
                &mut env_problems,
            ),
            max_environments_per_app: env_num(
                "RUNNER_MAX_ENVIRONMENTS_PER_APP",
                5,
                "a non-negative integer",
                &mut env_problems,
            ),
            max_environments: env_num(
                "RUNNER_MAX_ENVIRONMENTS",
                25,
                "a non-negative integer",
                &mut env_problems,
            ),
            fleet_max_rss_mb: env_num(
                "RUNNER_FLEET_MAX_RSS_MB",
                0,
                "a non-negative integer",
                &mut env_problems,
            ),
            fleet_memory_mb,
            fleet_cpu_max,
            fleet_memory_max_mb: env_num(
                "RUNNER_FLEET_MEMORY_MAX_MB",
                fleet_memory_mb,
                "a non-negative integer",
                &mut env_problems,
            ),
            cgroup_root: std::path::PathBuf::from(env_or(
                &["RUNNER_CGROUP_ROOT"],
                "/sys/fs/cgroup",
            )),
            fleet_log: env_or(&["RUNNER_FLEET_LOG"], "error,cello=warn"),
            fleet_idle_evict_s: env_num(
                "RUNNER_FLEET_IDLE_EVICT_S",
                120,
                "a non-negative integer",
                &mut env_problems,
            ),
            fleet_lease_ttl_ms: env_num(
                "RUNNER_FLEET_LEASE_TTL_MS",
                60_000,
                "a whole number of milliseconds",
                &mut env_problems,
            ),
            fleet_deploy_poll_s: env_num(
                "RUNNER_FLEET_DEPLOY_POLL_S",
                300,
                "a non-negative integer",
                &mut env_problems,
            ),
            sleep_after_s,
            sleep_sweep_s: env_num(
                "RUNNER_SLEEP_SWEEP_S",
                sleep_sweep_default_s(sleep_after_s),
                "a non-negative integer",
                &mut env_problems,
            ),
            wake_timeout_s: env_num(
                "RUNNER_WAKE_TIMEOUT_S",
                120,
                "a non-negative integer",
                &mut env_problems,
            ),
            fleet_asset_cache_mb: env_num(
                "RUNNER_FLEET_ASSET_CACHE_MB",
                64,
                "a non-negative integer",
                &mut env_problems,
            ),
            fleet_local_cache_mb: env_num(
                "RUNNER_FLEET_LOCAL_CACHE_MB",
                fleet_local_cache_default,
                "an integer",
                &mut env_problems,
            ),
            container_shed_mb: container_shed_default,
            fleet_spawn_batch: env_num(
                "RUNNER_FLEET_SPAWN_BATCH",
                fleet_spawn_batch_default,
                "an integer",
                &mut env_problems,
            ),
            build_concurrency,
            build_memory_mb: env_num(
                "RUNNER_BUILD_MEMORY_MB",
                build_memory_default,
                "an integer",
                &mut env_problems,
            ),
            build_swap_mb: env_num(
                "RUNNER_BUILD_SWAP_MB",
                build_swap_default,
                "an integer",
                &mut env_problems,
            ),
            pressure_pct: env_num("RUNNER_PRESSURE_PCT", 85, "an integer", &mut env_problems),
            pressure_idle_s: env_num(
                "RUNNER_PRESSURE_IDLE_S",
                300,
                "a non-negative integer",
                &mut env_problems,
            ),
            pressure_sweep_s: env_num(
                "RUNNER_PRESSURE_SWEEP_S",
                30,
                "a non-negative integer",
                &mut env_problems,
            ),
            void_cas_gc_s: env_num(
                "RUNNER_VOID_CAS_GC_S",
                3600,
                "a non-negative integer",
                &mut env_problems,
            ),
            void_cas_retention_s: env_num(
                "RUNNER_VOID_CAS_RETENTION_S",
                7 * 24 * 3600,
                "a non-negative integer",
                &mut env_problems,
            ),
            void_cas_gc_batch: env_num(
                "RUNNER_VOID_CAS_GC_BATCH",
                250,
                "an integer",
                &mut env_problems,
            ),
            void_asset_fallback_deploys: env_num(
                "RUNNER_VOID_ASSET_FALLBACK_DEPLOYS",
                3,
                "a non-negative integer",
                &mut env_problems,
            ),
            void_asset_fallback_window_s: env_num(
                "RUNNER_VOID_ASSET_FALLBACK_WINDOW_S",
                7 * 24 * 3600,
                "a non-negative integer",
                &mut env_problems,
            ),
            tenancy,
            credentials: Credentials::configure_with_r2(
                credential_setting,
                &StoreAccess {
                    // The same stripped endpoint as `s3_endpoint` above; the
                    // other fields resolve from the same vars as the literal
                    // below, kept inline so the two cannot drift.
                    endpoint: s3_endpoint,
                    identity_endpoint: s3_endpoint_as_configured.clone(),
                    region: env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".into()),
                    access_key: env::var("AWS_ACCESS_KEY_ID")
                        .or_else(|_| env::var("RUSTFS_ACCESS_KEY"))
                        .unwrap_or_else(|_| DEV_S3_ACCESS_KEY.into()),
                    secret_key: env::var("AWS_SECRET_ACCESS_KEY")
                        .or_else(|_| env::var("RUSTFS_SECRET_KEY"))
                        .unwrap_or_else(|_| DEV_S3_SECRET_KEY.into()),
                },
                // The install tag derives from the configured store (see
                // `crate::credentials::install_tag`); read the same var as
                // `s3_bucket` above so the two cannot drift.
                &env_or(&["NOITE_S3_BUCKET"], "noite"),
                // Cloudflare temporary-credential inputs for `r2` (and
                // `auto` on R2 endpoints); problems land in the boot report.
                parse_r2_temp_config(
                    credential_setting,
                    &s3_endpoint_as_configured,
                    &env_or(&["NOITE_S3_BUCKET"], "noite"),
                    &mut env_problems,
                ),
            ),
            stop_budget_ms: env_num(
                "NOITE_STOP_BUDGET_MS",
                25000,
                "a non-negative integer",
                &mut env_problems,
            ),
            build_max_mb: env_num(
                "RUNNER_BUILD_MAX_MB",
                2048,
                "a non-negative integer",
                &mut env_problems,
            ),
            build_cache_mb: env_num(
                "RUNNER_BUILD_CACHE_MB",
                1024,
                "a non-negative integer",
                &mut env_problems,
            ),
            build_timeout_s: env_num(
                "RUNNER_BUILD_TIMEOUT_S",
                1800,
                "a non-negative integer",
                &mut env_problems,
            ),
            ci_enabled: ci_enabled_from_env(&mut env_problems),
            ci_default_image,
            ci_allowed_images,
            ci_network,
            ci_docker_bin: env_or(&["RUNNER_CI_DOCKER_BIN"], "docker"),
            telemetry_retention_days: env_num(
                "RUNNER_TELEMETRY_RETENTION_DAYS",
                30,
                "an integer",
                &mut env_problems,
            ),
            snapshot_max_bytes: env_num(
                "NOITE_SNAPSHOT_MAX_BYTES",
                32 * 1024 * 1024,
                "a non-negative integer",
                &mut env_problems,
            ),
            otel_flush_ms: env_num(
                "RUNNER_OTEL_FLUSH_MS",
                30000,
                "a non-negative integer",
                &mut env_problems,
            ),
            otel_collector,
            otel_headers,
            build_uid_base: env_opt_uid("RUNNER_BUILD_UID_BASE", BUILD_UID_BASE, &mut env_problems),
            build_uid_range: env_num(
                "RUNNER_BUILD_UID_RANGE",
                BUILD_UID_RANGE,
                "a non-negative integer",
                &mut env_problems,
            ),
            app_uid_base: env_opt_uid("RUNNER_APP_UID_BASE", APP_UID_BASE, &mut env_problems),
            app_uid_range: env_num(
                "RUNNER_APP_UID_RANGE",
                APP_UID_RANGE,
                "a non-negative integer",
                &mut env_problems,
            ),
            fleet_uid: env_opt_uid("RUNNER_FLEET_UID", 10020, &mut env_problems),
            fleet_gid: env_opt_uid("RUNNER_FLEET_GID", 10020, &mut env_problems),
            tunnel_ingress,
            tunnel_edge_bind,
            tunnel_public_api,
            external_ingress,
            external_ingress_uids,
            state_path_prefix,
            edge_auth,
            edge_internal_secret: crate::models::new_id(),
            cookie_isolation,
            cookie_prefix,
            cf_api_token,
            cf_zone_id,
            cf_api_base,
            cf_fallback_host,
            accepted_config_keys,
            publish_gate_url,
            publish_gate_secret,
            publish_gate_timeout_secs,
            publish_gate_on_error,
            edge: EdgeLimits::from_env(&mut env_problems)?,
            void_proxy: VoidProxyConfig::from_env(&mut env_problems),
            void_sandbox_max_concurrent: env_num(
                "NOITE_VOID_SANDBOX_MAX_CONCURRENT",
                4,
                "a non-negative integer",
                &mut env_problems,
            ),
            void_sandbox_bundle_dir: env::var("VOID_SANDBOX_BUNDLE_DIR")
                .unwrap_or_else(|_| "/opt/noite/void-sandbox".into()),
            telemetry_disabled: parse_telemetry_disabled(
                env::var("NOITE_TELEMETRY").ok().as_deref(),
            ),
            do_not_track: parse_do_not_track(env::var("DO_NOT_TRACK").ok().as_deref()),
            update_check_disabled: parse_update_check_disabled(
                env::var("NOITE_UPDATE_CHECK").ok().as_deref(),
            ),
            sandbox_disabled: parse_sandbox_disabled(env::var("NOITE_SANDBOX").ok().as_deref()),
            sandbox_engine: match ContainerEngine::parse(env::var("NOITE_ENGINE").ok().as_deref()) {
                Ok(engine) => engine,
                Err(e) => {
                    env_problems.push(e);
                    ContainerEngine::Docker
                }
            },
            sandbox_policy: SandboxPolicy::from_env(&mut env_problems),
            // Unset means the default probe path; an explicit empty disables
            // the canary (`env_or` would swallow that empty as unset).
            deploy_probe_path: env::var("RUNNER_DEPLOY_PROBE_PATH").unwrap_or_else(|_| "/".into()),
            deploy_probe_timeout_s: env_num(
                "RUNNER_DEPLOY_PROBE_TIMEOUT_S",
                30,
                "a non-negative integer",
                &mut env_problems,
            ),
            missing_bundle_grace_s: env_num(
                "RUNNER_MISSING_BUNDLE_GRACE_S",
                900,
                "a non-negative integer",
                &mut env_problems,
            ),
            auth_rate_per_min: env_num(
                "NOITE_AUTH_RATE_PER_MIN",
                60,
                "a positive integer",
                &mut env_problems,
            ),
            env_problems,
        };
        cfg.validate()?;
        Ok(cfg)
    }
    /// Finish resolving where tenant keys come from, once the bucket
    /// answers. `auto` against an unknown store probes it for the MinIO
    /// admin API; anything already decided stays. Runs before the first
    /// fleet spawn (existing installs mint their keys lazily from there).
    pub async fn resolve_credentials(&mut self) -> anyhow::Result<()> {
        if matches!(self.credentials, Credentials::Detect) {
            self.credentials = crate::credentials::detect(
                &StoreAccess::from_config(self),
                &self.s3_bucket.clone(),
            )
            .await?;
        }
        Ok(())
    }
    /// Why `cloud` cannot boot with these credentials, if it cannot:
    /// mutually hostile strangers require prefix-scoped keys per project, so
    /// the root fallback `multi` names as a warned mode is a refusal here
    /// (stack spec §4.4). `auto` against an unidentified store is still
    /// undecided when [`from_env`](Self::from_env) validates; the same call
    /// after [`resolve_credentials`](Self::resolve_credentials) refuses the
    /// boot there. Other tenancies always keep the root mode unchanged.
    pub fn cloud_credentials_refusal(&self) -> Option<String> {
        if !self.tenancy.is_cloud() {
            return None;
        }
        match &self.credentials {
            Credentials::Scoped(_) => None,
            Credentials::Root { reason } => Some(format!(
                "NOITE_TENANCY=cloud requires prefix-scoped bucket credentials, but the provider \
                 fell back to the root keys ({reason}); configure R2 temporary credentials \
                 (NOITE_CREDENTIAL_PROVIDER=r2 with NOITE_R2_ACCOUNT_ID and NOITE_R2_API_TOKEN) or \
                 an IAM provider for this store, or run NOITE_TENANCY=multi"
            )),
            Credentials::Detect => Some(
                "NOITE_TENANCY=cloud cannot boot until the bucket credentials resolve to a \
                 scoped provider (NOITE_CREDENTIAL_PROVIDER=auto against an unidentified store)"
                    .into(),
            ),
        }
    }
    /// The instance KEK root for sealed rows. Fails closed while boot has
    /// not loaded it: every credential mint/open path goes through here so
    /// a missing key refuses the operation instead of minting under a
    /// fallback or fabricating material.
    pub fn require_master_key(&self) -> anyhow::Result<&MasterKey> {
        self.master_key.as_ref().ok_or_else(|| {
            anyhow::anyhow!("instance master key is not loaded; refusing sealed-credential use")
        })
    }
    /// Boot validation (SPEC, Configuration): fail fast with a
    /// list of problems instead of serving half-configured.
    pub fn validate(&self) -> anyhow::Result<()> {
        // Malformed numeric env values never fall back silently: `from_env`
        // records each one (var, value, expected form) and the boot fails
        // here naming them all, before any range complaint below.
        let mut problems: Vec<String> = self.env_problems.clone();
        let dev_token = self.runner_token == "dev-runner-token";
        let dev_s3 = self.aws_access_key_id == DEV_S3_ACCESS_KEY
            || self.aws_secret_access_key == DEV_S3_SECRET_KEY;
        if !is_localhost_domain(&self.base_domain) {
            if dev_token {
                problems
                    .push("RUNNER_TOKEN is the dev default on a non-localhost BASE_DOMAIN".into());
            }
            if dev_s3 {
                problems
                    .push("S3 keys are RustFS dev defaults on a non-localhost BASE_DOMAIN".into());
            }
        }
        if self.fleet_port_min >= self.fleet_port_max {
            problems.push("NOITE_FLEET_PORTS min must be below max".into());
        }
        // The platform source node owns every project's repos plus the
        // operator token, so its dedicated uid must belong to no tenant and
        // its loopback ports must belong to no fleet: otherwise a tenant's
        // own-ports nft allowance (or a fleet uid collision) would aim at
        // the platform listeners or identity.
        {
            use crate::config::PLATFORM_UID;
            if self.fleet_uid == Some(PLATFORM_UID) {
                problems.push(format!(
                    "RUNNER_FLEET_UID {PLATFORM_UID} is the platform source node's dedicated uid"
                ));
            }
            if let Some(base) = self.build_uid_base {
                let end = base.saturating_add(self.build_uid_range);
                if PLATFORM_UID >= base && PLATFORM_UID < end {
                    problems.push(format!(
                        "RUNNER_BUILD_UID_BASE range {base}..{end} covers the platform uid {PLATFORM_UID}"
                    ));
                }
            }
            // No app-range check: cloud project uids must stay >= 100000
            // (`APP_UID_MIN`), far above the platform uid, and anything
            // lower is refused by that floor — so no app range can cover it.
            for (key, port) in [
                ("NOITE_SOURCE_LISTEN_PORT", self.source_listen_port),
                ("NOITE_SOURCE_INTERNAL_PORT", self.source_internal_port),
            ] {
                if port >= self.fleet_port_min && port <= self.fleet_port_max {
                    problems.push(format!(
                        "{key}={port} is inside the fleet port range {}..{}: a tenant fleet \
                         would share the platform listener's port",
                        self.fleet_port_min, self.fleet_port_max
                    ));
                }
            }
        }
        // Tenant identities must never be root: dropping to uid/gid 0 runs
        // tenant code as the container's root (the drop itself succeeds, so
        // nothing fails loudly at runtime). Range bases carry the same rule,
        // though their floors (`>= 1000` for builds, `>= APP_UID_MIN` for app
        // projects) already refuse 0 below.
        if self.fleet_uid == Some(0) {
            problems.push("RUNNER_FLEET_UID 0 is root: tenant fleets must not run as root".into());
        }
        if self.fleet_gid == Some(0) {
            problems.push(
                "RUNNER_FLEET_GID 0 is root: tenant fleets must not run with the root group".into(),
            );
        }
        // Dropping to the runner's own uid is a silent no-op: setuid to self
        // succeeds, so the fleet keeps the runner's identity and files with
        // no runtime error. In multi/cloud that collapses tenant isolation,
        // so a shared fleet uid equal to the boot euid refuses here. (Root
        // is refused by the ==0 rule above.)
        if matches!(self.tenancy, Tenancy::Multi | Tenancy::Cloud) {
            // SAFETY: geteuid cannot fail.
            let euid = unsafe { libc::geteuid() };
            if euid != 0 && self.fleet_uid == Some(euid) {
                problems.push(format!(
                    "RUNNER_FLEET_UID {euid} is the runner's own uid: tenant fleets must run as another user"
                ));
            }
        }
        if self.stop_budget_ms < 5000 {
            problems.push("NOITE_STOP_BUDGET_MS must be >= 5000".into());
        }
        if self.snapshot_max_bytes < 1024 * 1024 {
            problems.push("NOITE_SNAPSHOT_MAX_BYTES must be >= 1048576".into());
        }
        if let Some(scratch) = &self.transfer_scratch {
            // The child verifier receives a key minted for exactly its
            // operation prefix, on the same store the scoped provider
            // administers. The fleet bucket and root-key topologies are
            // refused: the runner's control credentials mint and sign the
            // probe but never reach the child.
            if scratch.endpoint.trim_end_matches('/') != self.s3_endpoint.trim_end_matches('/') {
                problems.push(
                    "NOITE_TRANSFER_SCRATCH_ENDPOINT must be the configured scoped credential \
                     provider's endpoint (S3_ENDPOINT)"
                        .into(),
                );
            }
            if scratch.bucket == self.s3_bucket {
                problems.push(
                    "NOITE_TRANSFER_SCRATCH_BUCKET must be a dedicated bucket, not the fleet \
                     bucket; the D1 verifier deletes its own prefix"
                        .into(),
                );
            }
            match &self.credentials {
                Credentials::Root { reason } => problems.push(format!(
                    "NOITE_TRANSFER_SCRATCH_* needs a scoped credential provider to mint the \
                     one-operation key, but the runner is on root keys ({reason})"
                )),
                Credentials::Scoped(provider) if provider.name() == "r2" => problems.push(
                    "NOITE_TRANSFER_SCRATCH_* cannot use R2 temporary credentials: they are \
                     minted for the configured fleet bucket and cannot be revoked individually"
                        .into(),
                ),
                _ => {}
            }
        }
        // Cello's own default is the floor: shorter only self-fences fleets
        // sooner on a slow store, and 0 would stop every Cello node from booting.
        if self.fleet_lease_ttl_ms < 10_000 {
            problems.push("RUNNER_FLEET_LEASE_TTL_MS must be >= 10000".into());
        }
        // The platform default shares the per-app override's floor: below it
        // a Cello node cannot boot, so a typo'd `1` refuses loudly instead of
        // OOM-looping every fleet. In multi the default is the enforced cap,
        // so 0 there means "no containment at all" and refuses; single keeps
        // 0 as no cap.
        if self.tenancy.enforces_isolation() && self.fleet_memory_mb == 0 {
            problems.push(
                "RUNNER_FLEET_MEMORY_MB must be >= 64 in multi/cloud (0 would leave every fleet uncapped)".into(),
            );
        }
        if self.fleet_memory_mb != 0 && self.fleet_memory_mb < 64 {
            problems.push("RUNNER_FLEET_MEMORY_MB must be 0 (no cap) or >= 64".into());
        }
        // The operator ceiling binds every per-app override in multi, so it
        // carries the same floor (0 must not mean uncapped here) and must
        // cover the default: a ceiling below the default would silently
        // lower every fleet, including untouched ones. Inert only for an
        // uncapped single install, where the ceiling binds nothing.
        let ceiling_inert = !self.tenancy.enforces_isolation() && self.fleet_memory_mb == 0;
        if !ceiling_inert {
            if self.fleet_memory_max_mb < 64 {
                problems.push(
                    "RUNNER_FLEET_MEMORY_MAX_MB must be >= 64 (0 must not mean uncapped)".into(),
                );
            } else if self.fleet_memory_max_mb < self.fleet_memory_mb {
                problems.push(format!(
                    "RUNNER_FLEET_MEMORY_MAX_MB ({}) must cover RUNNER_FLEET_MEMORY_MB ({})",
                    self.fleet_memory_max_mb, self.fleet_memory_mb
                ));
            }
        }
        if self.otel_flush_ms < 1000 {
            problems.push("RUNNER_OTEL_FLUSH_MS must be >= 1000".into());
        }
        if self.auth_rate_per_min == 0 {
            problems.push("NOITE_AUTH_RATE_PER_MIN must be >= 1".into());
        }
        // Farol project sandboxes (stack spec §8.2): the bounds are checked
        // even when disabled (a typo'd ceiling must fail loudly, never arm
        // a wider policy on a later enable), and enabling without an image
        // allowlist or with zero quotas refuses: an empty allowlist opens
        // nothing, so `enabled` with nothing openable is a misconfig.
        if self.sandbox_policy.ttl_s > self.sandbox_policy.max_lifetime_s {
            problems.push(format!(
                "NOITE_FAROL_SANDBOX_TTL_S ({}) must not exceed NOITE_FAROL_SANDBOX_MAX_LIFETIME_S ({})",
                self.sandbox_policy.ttl_s, self.sandbox_policy.max_lifetime_s
            ));
        }
        if self.sandbox_policy.enabled {
            if self.sandbox_policy.allowed_images.is_empty() {
                problems.push(
                    "NOITE_FAROL_SANDBOX_ENABLE needs NOITE_FAROL_SANDBOX_IMAGES (empty allows nothing)".into(),
                );
            }
            if self.sandbox_policy.max_per_project == 0 || self.sandbox_policy.max_total == 0 {
                problems.push(
                    "NOITE_FAROL_SANDBOX_MAX_PER_PROJECT and NOITE_FAROL_SANDBOX_MAX_TOTAL must be >= 1 when enabled"
                        .into(),
                );
            }
            // Project sandbox exec still runs tenant commands as the runner
            // itself (no uid drop, no container), so on a shared install it
            // would hand every opted-in project the master key and the
            // database: refuse to boot there until exec runs in a real
            // sandbox. Operators who enabled the policy on multi or cloud
            // must turn it back off; single-tenant installs are unaffected.
            if self.tenancy.enforces_isolation() {
                problems.push(
                    "NOITE_FAROL_SANDBOX_ENABLE refuses to boot with NOITE_TENANCY=multi or cloud: project sandbox exec runs as the runner with no isolation; only single-tenant installs may enable it"
                        .into(),
                );
            }
        }
        // Every edge-facing domain must be what a Host header can carry: a
        // bare DNS name or IP literal. A scheme/port/path value would key a
        // route the edge can never match while its short form stays a
        // claimable host (see `normalize_host`).
        let base = normalize_host(&self.base_domain);
        if !bare_host_ok(&base) {
            problems.push(format!(
                "BASE_DOMAIN must be a bare DNS name or IP literal, got {:?}",
                self.base_domain
            ));
        }
        // The admin API can install a route table carrying the hook secret.
        // A remote URL would send that secret over the network, and the
        // no_proxy client cannot protect it from a deliberate host change.
        match reqwest::Url::parse(&self.caddy_admin_url) {
            Ok(url)
                if url.scheme() == "http"
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url
                        .host_str()
                        .is_some_and(is_loopback_host) => {}
            _ => problems.push(format!(
                "CADDY_ADMIN_URL must be an http loopback URL (for example http://127.0.0.1:2019), got {:?}",
                self.caddy_admin_url
            )),
        }
        // An extra host may not spell an api/git route: the collision would
        // be resolved first-wins by `build_table`, but the operator's intent
        // and the api/git host are contradictory.
        let bases = self.tenant_bases();
        for raw in &self.control_extra_hosts {
            let host = normalize_host(raw);
            if !host.is_empty() && !bare_host_ok(&host) {
                problems.push(format!(
                    "CONTROL_EXTRA_HOSTS entries must be bare DNS names or IP literals, got {raw:?}"
                ));
                continue;
            }
            if bases
                .iter()
                .any(|base| host == format!("api.{base}") || host == format!("git.{base}"))
            {
                problems.push(format!(
                    "CONTROL_EXTRA_HOSTS entry {host:?} collides with an api./git. platform route"
                ));
            }
        }
        if self.fleet_local_cache_mb < 16 {
            problems.push("RUNNER_FLEET_LOCAL_CACHE_MB must be >= 16".into());
        }
        if self.fleet_spawn_batch == 0 {
            problems.push("RUNNER_FLEET_SPAWN_BATCH must be >= 1".into());
        }
        if self.build_concurrency == 0 {
            problems.push("RUNNER_BUILD_CONCURRENCY must be >= 1".into());
        }
        if self.build_memory_mb != 0 && self.build_memory_mb < 256 {
            problems.push("RUNNER_BUILD_MEMORY_MB must be 0 (uncapped) or >= 256".into());
        }
        if self.ci_network != "bridge" && self.ci_network != "none" {
            problems.push("RUNNER_CI_NETWORK must be `bridge` or `none`".into());
        }
        if self.ci_default_image.trim().is_empty() {
            problems.push("RUNNER_CI_IMAGE must not be empty".into());
        }
        if self.pressure_pct > 100 {
            problems.push("RUNNER_PRESSURE_PCT must be 0 (disabled) or <= 100".into());
        }
        if self.pressure_sweep_s < 10 {
            problems.push("RUNNER_PRESSURE_SWEEP_S must be >= 10".into());
        }
        if self.void_cas_gc_s != 0 && self.void_cas_gc_s < 60 {
            problems.push("RUNNER_VOID_CAS_GC_S must be 0 (disabled) or >= 60".into());
        }
        if self.void_cas_retention_s < 1800 {
            problems.push(
                "RUNNER_VOID_CAS_RETENTION_S must be >= 1800 (the 30-minute staged-upload TTL)"
                    .into(),
            );
        }
        if self.void_cas_gc_batch == 0 {
            problems.push("RUNNER_VOID_CAS_GC_BATCH must be >= 1".into());
        }
        if self.void_asset_fallback_deploys > 50 {
            problems.push("RUNNER_VOID_ASSET_FALLBACK_DEPLOYS must be <= 50".into());
        }
        self.void_proxy.validate(self.tenancy, &mut problems);
        if self.build_uid_range == 0 {
            problems.push("RUNNER_BUILD_UID_RANGE must be >= 1".into());
        }
        if let Some(base) = self.build_uid_base {
            let end = base.saturating_add(self.build_uid_range);
            if base < 1000 {
                problems.push("RUNNER_BUILD_UID_BASE must be >= 1000 (system users below)".into());
            }
            if end > 65534 {
                problems.push(format!(
                    "RUNNER_BUILD_UID_BASE({base}) + RUNNER_BUILD_UID_RANGE({}) must stay below 65534",
                    self.build_uid_range
                ));
            }
            if let Some(fleet) = self.fleet_uid {
                if fleet >= base && fleet < end {
                    problems.push(format!(
                        "RUNNER_BUILD_UID_BASE range {base}..{end} covers the fleet uid {fleet}"
                    ));
                }
            }
            // The fleet group must not be a build identity: sharing it with
            // a build uid's primary group would let a fleet read (and, where
            // group-write survives, write) another app's handed-over tree
            // through the group.
            if let Some(gid) = self.fleet_gid {
                if gid >= base && gid < end {
                    problems.push(format!(
                        "RUNNER_BUILD_UID_BASE range {base}..{end} covers the fleet gid {gid}"
                    ));
                }
            }
        }
        // Cloud tenancy is one uid per project: without the range there is
        // nothing to allocate from, so cloud refuses at boot rather than
        // sharing an identity. Multi and single keep the shared fleet uid.
        if self.tenancy.is_cloud() && self.app_uid_base.is_none() {
            problems.push(
                "RUNNER_APP_UID_BASE=none with NOITE_TENANCY=cloud: cloud needs one uid per project; set a range"
                    .into(),
            );
        }
        // Cloud tenants never share the object store's root keys. A
        // provider already resolved to root (explicit `root`, missing
        // `NOITE_R2_*` on R2, a refused minter) refuses the boot here;
        // `auto` against an unidentified store stays undecided until the
        // boot probe, which main.rs re-checks with the same helper.
        if !matches!(self.credentials, Credentials::Detect) {
            if let Some(refusal) = self.cloud_credentials_refusal() {
                problems.push(refusal);
            }
        }
        if self.app_uid_range == 0 {
            problems.push("RUNNER_APP_UID_RANGE must be >= 1".into());
        }
        if let Some(base) = self.app_uid_base {
            let end = base.saturating_add(self.app_uid_range);
            // Hostile tenants read numeric ids: stay clear of system users
            // and of the subuid ranges container runtimes hand out below.
            if base < APP_UID_MIN {
                problems.push(format!(
                    "RUNNER_APP_UID_BASE must be >= {APP_UID_MIN} (system and container users below)"
                ));
            }
            if end > APP_UID_MAX_END {
                problems.push(format!(
                    "RUNNER_APP_UID_BASE({base}) + RUNNER_APP_UID_RANGE({}) must stay below \
                     {APP_UID_MAX_END}",
                    self.app_uid_range
                ));
            }
            let overlaps = |other_base: u32, other_range: u32| {
                let other_end = other_base.saturating_add(other_range);
                base < other_end && other_base < end
            };
            if let Some(build) = self.build_uid_base {
                if overlaps(build, self.build_uid_range) {
                    problems.push(format!(
                        "RUNNER_APP_UID_BASE range {base}..{end} overlaps the build range {build}..{}",
                        build.saturating_add(self.build_uid_range)
                    ));
                }
            }
            if let Some(fleet) = self.fleet_uid {
                if fleet >= base && fleet < end {
                    problems.push(format!(
                        "RUNNER_APP_UID_BASE range {base}..{end} covers the fleet uid {fleet}"
                    ));
                }
            }
        }
        // The hook's trusted socket parent owner is an authority uid, not a
        // tenant: a pin inside any policed range would let that tenant
        // replace the socket and answer its own authorization requests.
        if let Some(owner) = self.edge_auth.as_ref().and_then(|a| a.owner_uid) {
            if let Some(base) = self.build_uid_base {
                let end = base.saturating_add(self.build_uid_range);
                if owner >= base && owner < end {
                    problems.push(format!(
                        "NOITE_EDGE_AUTH_OWNER {owner} is inside the build uid range {base}..{end}"
                    ));
                }
            }
            if let Some(base) = self.app_uid_base {
                let end = base.saturating_add(self.app_uid_range);
                if owner >= base && owner < end {
                    problems.push(format!(
                        "NOITE_EDGE_AUTH_OWNER {owner} is inside the app uid range {base}..{end}"
                    ));
                }
            }
            if self.fleet_uid == Some(owner) {
                problems.push(format!(
                    "NOITE_EDGE_AUTH_OWNER {owner} is the shared fleet uid"
                ));
            }
            if owner == crate::config::PLATFORM_UID {
                problems.push(format!(
                    "NOITE_EDGE_AUTH_OWNER {owner} is the platform source node's dedicated uid"
                ));
            }
        }
        // External ingress trusts forwarding headers from the loopback edge:
        // only the co-located authority may dial that edge, and the nft
        // OUTPUT allowlist must be installable. `single` has no uid
        // separation and installs no policy, so it cannot prove the hop.
        if self.external_ingress {
            if self.tenancy == Tenancy::Single {
                problems.push(
                    "NOITE_INGRESS=external needs multi or cloud tenancy: single has no tenant uid separation and installs no egress policy".into(),
                );
            }
            if matches!(self.tenancy, Tenancy::Multi) && self.build_uid_base.is_none() {
                problems.push(
                    "NOITE_INGRESS=external in multi needs RUNNER_BUILD_UID_BASE: without a policed tenant range there is no nft table to hold the edge allowlist".into(),
                );
            }
            if self.external_ingress_uids.is_empty() {
                problems.push(
                    "NOITE_INGRESS=external needs NOITE_EXTERNAL_INGRESS_UID (the co-located authority uid allowed to dial the loopback edge; comma-separate additional trusted uids)".into(),
                );
            }
            let mut seen: Vec<u32> = Vec::new();
            for uid in &self.external_ingress_uids {
                let uid = *uid;
                if seen.contains(&uid) {
                    problems.push(format!("NOITE_EXTERNAL_INGRESS_UID repeats uid {uid}"));
                    continue;
                }
                seen.push(uid);
                if uid == 0 {
                    problems.push(
                        "NOITE_EXTERNAL_INGRESS_UID must be a non-root uid (0 would allow the runner/root to impersonate the authority)".into(),
                    );
                }
                if let Some(base) = self.build_uid_base {
                    let end = base.saturating_add(self.build_uid_range);
                    if uid >= base && uid < end {
                        problems.push(format!(
                            "NOITE_EXTERNAL_INGRESS_UID {uid} is inside the build uid range {base}..{end}"
                        ));
                    }
                }
                if let Some(base) = self.app_uid_base {
                    let end = base.saturating_add(self.app_uid_range);
                    if uid >= base && uid < end {
                        problems.push(format!(
                            "NOITE_EXTERNAL_INGRESS_UID {uid} is inside the app uid range {base}..{end}"
                        ));
                    }
                }
                if self.fleet_uid == Some(uid) {
                    problems.push(format!(
                        "NOITE_EXTERNAL_INGRESS_UID {uid} is the shared fleet uid"
                    ));
                }
                if uid == crate::config::PLATFORM_UID {
                    problems.push(format!(
                        "NOITE_EXTERNAL_INGRESS_UID {uid} is the platform source node's dedicated uid"
                    ));
                }
            }
        } else if !self.external_ingress_uids.is_empty() {
            problems.push(
                "NOITE_EXTERNAL_INGRESS_UID is set but NOITE_INGRESS is not `external`".into(),
            );
        }
        if std::env::var("RAILWAY_DEPLOYMENT_ID").is_ok() {
            if let Ok(grace) = std::env::var("RAILWAY_DEPLOYMENT_DRAINING_SECONDS") {
                if let Ok(g) = grace.parse::<u64>() {
                    if self.stop_budget_ms / 1000 + 5 > g && g != 0 {
                        problems.push(format!("stop budget {}ms exceeds Railway drain {g}s; raise RAILWAY_DEPLOYMENT_DRAINING_SECONDS", self.stop_budget_ms));
                    }
                }
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("config invalid:\n- {}", problems.join("\n- "))
        }
    }
}
