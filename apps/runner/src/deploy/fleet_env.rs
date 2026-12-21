//! Explicit environment for fleet Cello processes (SPEC, Tenant isolation).
//!
//! Every fleet spawn — tenant fleets in `crate::fleet::supervisor`, the control
//! fleet in `crate::fleet::control` — starts from `env_clear()` plus exactly the
//! entries built here. The runner's own environment (`RUNNER_TOKEN`, cloud
//! and store credentials, operator-global `CELLO_*`/`CELLD_*`) never reaches
//! a fleet: each spawn passes only what Cello and the fleet need, so the old
//! `env_remove` denylists are gone.
//!
//! What Cello reads (ryuzcorp/cello 0.2.0, `docs/` env table and
//! `crates/cello`): the `CELLO_*` knobs below plus `CELLO_OPERATOR_TOKEN`,
//! the store credentials (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
//! `AWS_REGION`/`AWS_DEFAULT_REGION`, `S3_ENDPOINT`; the SDK-standard
//! `AWS_ENDPOINT_URL`/`AWS_ENDPOINT` fallback stays unset because the
//! runner always passes `--endpoint`), `RUST_LOG`, `DOCKER_HOST` (the
//! fleet's own proxy socket; unset means Cello falls back to discovering a
//! daemon socket), `PATH` (the `esbuild`/`docker`/`hostname` lookups),
//! `HOME` (the Python runtime cache and docker-socket fallbacks) and
//! `TMPDIR` (the `temp_dir()` default; the hot paths use explicit
//! `CELLO_*` dirs).
//! `NOITE_FLEET_INSTALL` names this install (the store-derived install tag)
//! for the boot orphan sweep (`crate::fleet::fleet_orphans`); Cello ignores it.
//!
//! The only runner-env values a fleet inherits are [`INHERITED`]: TLS
//! trust (`SSL_CERT_FILE`/`SSL_CERT_DIR`, so a BYO store behind a private
//! CA keeps working) and the operator's proxy settings (`HTTP(S)_PROXY`,
//! `ALL_PROXY`, `NO_PROXY`, both cases), which Cello's store, peer and
//! control-plane clients honor, as they did when fleets inherited the whole
//! runner env. Neither is a secret the fleet may not hold, and tenants
//! cannot set either (`db::env_reserved`). In `multi` the policed
//! Worker-fetch path bypasses proxies inside Cello, so the operator's
//! proxy never carries tenant Worker traffic there. Cello pins its Worker
//! TLS roots (webpki), so nothing else is passed.
//!
//! Tenant vars (`db::tenant_env`, already denylisted by
//! `db::env_reserved`) are applied first, so every platform knob wins over
//! them by construction — including `PATH`, `HOME` and `RUST_LOG`, which
//! previously kept a tenant-supplied value.

use std::path::{Path, PathBuf};

use crate::config::Config;

/// `PATH` for fleet processes: the toolchain lookups (`esbuild`,
/// `docker`, `hostname`) resolve from the image, never from the runner.
pub const FLEET_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// Name of the fleet's private scratch directory under its state dir.
pub const FLEET_TMP_SUBDIR: &str = "tmp";

/// `TMPDIR` for a fleet: its own `{state_dir}/tmp`, never the shared container
/// `/tmp` where one tenant's files (or symlinks) would be visible to every
/// other fleet.
pub fn tmp_dir(home: &str) -> PathBuf {
    Path::new(home).join(FLEET_TMP_SUBDIR)
}

#[cfg(unix)]
fn open_parent_dir(home: &Path) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;

    let path = CString::new(home.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "fleet state dir contains NUL",
        )
    })?;
    // SAFETY: `path` is a valid NUL-terminated C string; the returned fd is
    // owned by the File below and closed on drop.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh, owned descriptor.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn open_tmp_dir_at(parent: &std::fs::File, home: &Path) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};

    // SAFETY: `parent` holds an open directory descriptor and the name is a
    // valid NUL-terminated C string.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            c"tmp".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "fleet tmp path {} is not a directory",
                    home.join(FLEET_TMP_SUBDIR).display()
                ),
            ));
        }
        return Err(err);
    }
    // SAFETY: `fd` is a fresh, owned descriptor.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn create_tmp_dir_at(parent: &std::fs::File, allow_existing: bool) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    // SAFETY: `parent` holds an open directory descriptor and the name is a
    // valid NUL-terminated C string.
    let rc = unsafe { libc::mkdirat(parent.as_raw_fd(), c"tmp".as_ptr(), 0o700) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if allow_existing && err.raw_os_error() == Some(libc::EEXIST) {
        return Ok(());
    }
    Err(err)
}

#[cfg(unix)]
fn set_tmp_dir_mode_and_owner(
    tmp: &std::fs::File,
    uid: Option<u32>,
    gid: Option<u32>,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    // SAFETY: `tmp` is an open directory descriptor, so fchmod/fchown act on
    // the directory itself and never follow a swapped-in symlink.
    if unsafe { libc::fchmod(tmp.as_raw_fd(), 0o700) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if (uid.is_some() || gid.is_some())
        && unsafe {
            libc::fchown(
                tmp.as_raw_fd(),
                uid.unwrap_or(u32::MAX),
                gid.unwrap_or(u32::MAX),
            )
        } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Create the fleet's private scratch dir (`{home}/tmp`, mode `0700`, owned by
/// the fleet uid/gid) before Cello spawns. The state dir and `tmp` are opened
/// with `O_NOFOLLOW` relative to the parent fd, and the mode/owner are applied
/// with `fchmod`/`fchown` on the opened descriptor, so a symlink planted at
/// either path is refused rather than followed.
pub async fn prepare_tmp_dir(
    home: &Path,
    uid: Option<u32>,
    gid: Option<u32>,
) -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    {
        let parent = open_parent_dir(home)?;
        create_tmp_dir_at(&parent, true)?;
        let tmp = open_tmp_dir_at(&parent, home)?;
        set_tmp_dir_mode_and_owner(&tmp, uid, gid)?;
        Ok(home.join(FLEET_TMP_SUBDIR))
    }
    #[cfg(not(unix))]
    {
        let tmp = home.join(FLEET_TMP_SUBDIR);
        tokio::fs::create_dir_all(&tmp).await?;
        Ok(tmp)
    }
}

/// Best-effort version for spawn paths outside `crate::fleet::supervisor` (replay
/// sides, D1 verification) that only build this env: when the state dir
/// exists, create `{state_dir}/tmp` 0700 owned like its parent. The
/// supervised tenant spawn calls [`prepare_tmp_dir`] and fails on a bad dir;
/// this keeps the other Cello spawns on the same private TMPDIR.
fn ensure_tmp_dir_best_effort(home: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let parent_path = Path::new(home);
        let Ok(parent) = open_parent_dir(parent_path) else {
            return;
        };
        let Ok(meta) = parent.metadata() else {
            return;
        };
        if create_tmp_dir_at(&parent, true).is_err() {
            return;
        }
        let Ok(tmp) = open_tmp_dir_at(&parent, parent_path) else {
            return;
        };
        let _ = set_tmp_dir_mode_and_owner(&tmp, Some(meta.uid()), Some(meta.gid()));
    }
}

/// `DOCKER_HOST` for a fleet with no engine socket: a `unix://` value that
/// answers nothing, so Cello never falls back to probing well-known daemon
/// paths. Nothing ever listens here — no fleet, sandbox or test binds it.
pub const DEAD_ENGINE_SOCKET: &str = "unix:///nonexistent/noite-no-engine.sock";

/// Install identity every fleet process carries: the store-derived install
/// tag (`crate::fleet::fleet_orphans::install_tag_for`), so the boot sweep can tell
/// this install's previous-run fleets from any other install's live ones.
/// Tenant rows can never set it (`db::env_reserved` refuses every `NOITE_`
/// name), and the builders apply it after the tenant vars, so the platform
/// wins by construction even so.
pub const FLEET_INSTALL_ENV: &str = "NOITE_FLEET_INSTALL";

/// The only runner-env names a fleet inherits (see the module docs): TLS
/// trust for a BYO store, and the operator's proxy settings. Each is passed
/// only when set and non-empty.
pub const INHERITED: &[&str] = &[
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

/// The [`INHERITED`] entries `lookup` holds, set and non-empty, in
/// [`INHERITED`] order. Callers pass [`runner_inherited`]; tests pass
/// their own lookup, so no test mutates the process env.
pub fn inherited(lookup: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    INHERITED
        .iter()
        .filter_map(|key| {
            let value = lookup(key)?;
            (!value.trim().is_empty()).then(|| (key.to_string(), value))
        })
        .collect()
}

/// [`inherited`] over the runner's own process env.
pub fn runner_inherited() -> Vec<(String, String)> {
    inherited(|key| std::env::var(key).ok())
}

/// Base every fleet needs: `PATH`, a writable `HOME`, a private `TMPDIR`
/// (`{home}/tmp`), and the [`INHERITED`] values. Tenant fleets pass their
/// state dir as `HOME` (owned by the fleet uid) and the supervisor creates the
/// scratch dir owned by the fleet; other Cello spawns get it best-effort.
pub fn base_env(home: &str, inherited: &[(String, String)]) -> Vec<(String, String)> {
    ensure_tmp_dir_best_effort(home);
    let mut env = vec![
        ("PATH".to_string(), FLEET_PATH.to_string()),
        ("HOME".to_string(), home.to_string()),
        (
            "TMPDIR".to_string(),
            tmp_dir(home).to_string_lossy().into_owned(),
        ),
    ];
    env.extend(inherited.iter().cloned());
    env
}

/// Store credentials Cello opens its bucket with: explicit values only, so
/// a fleet never falls back to an ambient credential chain. The endpoint
/// carries no userinfo: `Config::from_env` strips it once for every
/// consumer.
pub fn store_env(
    access_key: &str,
    secret_key: &str,
    session_token: Option<&str>,
    region: &str,
    endpoint: &str,
) -> Vec<(String, String)> {
    let mut env = vec![
        ("AWS_ACCESS_KEY_ID".to_string(), access_key.to_string()),
        ("AWS_SECRET_ACCESS_KEY".to_string(), secret_key.to_string()),
        ("AWS_REGION".to_string(), region.to_string()),
        ("AWS_EC2_METADATA_DISABLED".to_string(), "true".to_string()),
        ("S3_ENDPOINT".to_string(), endpoint.to_string()),
    ];
    // R2 temporary credentials are unusable without their session token;
    // long-lived IAM keys carry none and the var stays absent.
    if let Some(token) = session_token {
        env.push(("AWS_SESSION_TOKEN".to_string(), token.to_string()));
    }
    env
}

/// The `CELLO_EGRESS_ALLOW` entry a fleet needs: its object store as
/// `host:port`, so Worker fetches keep reaching the store (which answers
/// 401/403 without keys). A hostname entry re-resolves on every check, so
/// a moved store stays allowed without a respawn. `None` when the endpoint
/// is not a URL with a host — the fleet then runs with no exception rather
/// than refusing to boot on an invalid entry (Cello rejects a malformed
/// allowlist at startup).
pub fn egress_allow(s3_endpoint: &str) -> Option<String> {
    let url = reqwest::Url::parse(s3_endpoint).ok()?;
    // `host_str` keeps an IPv6 literal's brackets, which is exactly the
    // `host:port` spelling Cello parses — and it excludes userinfo, so
    // credentials in the endpoint cannot leak into the allowlist.
    let host = url.host_str()?;
    let port = url.port_or_known_default()?;
    // Port 0 is not a dialable exception: Cello refuses to boot on it, so
    // a nonsense endpoint yields no entry instead. A comma would split into
    // two entries in Cello's comma-separated list (`1.2.3.4,x` allows the
    // whole of 1.2.3.4 on any port), so it yields no entry either.
    if port == 0 || host.contains(',') {
        return None;
    }
    Some(format!("{host}:{port}"))
}

/// Inputs for one tenant fleet's environment: the platform config plus the
/// per-spawn values `ensure_spawned` already resolves (scoped credentials,
/// the ensured operator token, the cgroup leaf, the engine socket) and the
/// [`runner_inherited`] values.
pub struct TenantFleetEnv<'a> {
    pub cfg: &'a Config,
    pub state_dir: &'a str,
    pub access_key: &'a str,
    pub secret_key: &'a str,
    /// R2 temporary credentials only (`None` for IAM keys and root).
    pub session_token: Option<&'a str>,
    pub operator_token: &'a str,
    pub tenant_env: &'a [(String, String)],
    pub has_cgroup_leaf: bool,
    pub engine_socket: Option<&'a str>,
    /// This install's tag (`crate::fleet::fleet_orphans::install_tag_for`): the boot
    /// sweep's identity for this fleet.
    pub install_tag: &'a str,
    pub inherited: &'a [(String, String)],
    /// The fleet's public project origin (`https://<slug>.<base>`, or the
    /// environment host for a preview fleet): Cello publishes the account
    /// OIDC issuer under it (`CELLO_PUBLIC_URL` → `<origin>/_cello/oidc/…`),
    /// so the fleet's workload-identity endpoints are reachable on the
    /// project's own host. `None` for fleets with no public host (replay
    /// sides): no knob is set and the issuer falls back to the loopback
    /// listen address. Runner-owned like every other `CELLO_*` knob —
    /// tenant env can never override it.
    pub public_origin: Option<&'a str>,
    /// The fleet's Cello OIDC account id, assigned by the runner
    /// ([`crate::deploy::oidc_identity::account_id_for_app`] /
    /// `account_id_for_env`): Cello uses it verbatim instead of hashing
    /// the bucket identity, so the runner knows the account by
    /// construction and the identity survives bucket moves. `None` for
    /// fleets that never record identity (replay sides): nothing is set.
    /// `db::env_reserved` refuses every `CELLO_*` tenant row one layer up,
    /// so a tenant can never override it — same posture as
    /// `CELLO_PUBLIC_URL`.
    pub oidc_account_id: Option<&'a str>,
}

/// Full environment for one tenant fleet spawn, in apply order: tenant
/// vars first, then every platform entry, so the platform wins each key it
/// sets. Knobs the fleet does not configure are simply absent — with
/// `env_clear()` there is nothing to remove.
pub fn tenant_fleet_env(input: &TenantFleetEnv<'_>) -> Vec<(String, String)> {
    let cfg = input.cfg;
    let mut env: Vec<(String, String)> = Vec::new();
    // Belt and braces over `db::env_reserved` at write time: a reserved name
    // smuggled into the spawn input (a row written before the filter, a
    // caller bypass) never reaches the child — the platform entries below
    // would win the keys they set, but nothing would stop `PORT`, a
    // `RUNNER_*` secret or a `NOITE_*` knob the platform never sets.
    for (key, value) in input.tenant_env {
        if crate::db::env_reserved(key) {
            continue;
        }
        env.push((key.clone(), value.clone()));
    }
    env.extend(base_env(input.state_dir, input.inherited));
    env.extend(store_env(
        input.access_key,
        input.secret_key,
        input.session_token,
        &cfg.aws_region,
        &cfg.s3_endpoint,
    ));
    let mut put = |key: &str, value: String| env.push((key.to_string(), value));
    put("CELLO_WATCH", input.state_dir.to_string());
    put("CELLO_DURABILITY", "bucket".to_string());
    // Every app is a one-node fleet: there is no fleet capacity to wait for.
    // Cello's default first-readiness gate (120 s) withholds the health 200
    // until this node's own published capacity shows memory headroom, which
    // for a tight per-fleet cap it never does: the gate measures RSS against
    // the low watermark of 95% of `memory.max` (80% of that), and a booted
    // node's RSS (mostly mapped isolate/allocator pages, not the cgroup
    // charge) already sits above it for a 256 MiB cap. The deploy then times
    // out at its 120 s health gate while the fleet actually serves. Outer
    // disables the same gate for the same one-node-per-app shape.
    put("CELLO_READY_FLEET_GATE_MS", "0".to_string());
    // Inside the runner's stop budget, so Cello seals its node log before
    // the runner's own SIGKILL fallback (SPEC, Shutdown).
    put(
        "CELLO_SHUTDOWN_TOTAL_MS",
        cfg.fleet_shutdown_ms().to_string(),
    );
    // Bounds: idle eviction returns memory when an app goes quiet; the
    // shedding threshold (set below only when configured) is container-wide.
    // Cello's own logs are what an app owner reads when a deploy serves but
    // misbehaves; the runner's own filter must never suppress them.
    put("RUST_LOG", cfg.fleet_log.clone());
    put("CELLO_IDLE_EVICT_S", cfg.fleet_idle_evict_s.to_string());
    // See `Config::fleet_lease_ttl_ms`: a short store stall must not
    // self-fence every fleet at once.
    put("CELLO_TTL_MS", cfg.fleet_lease_ttl_ms.to_string());
    // T1.5: the runner POSTs /reload after every deploy path (push,
    // rollback, web commit, rename), so the fleet's own poll only covers a
    // missed reload — every 300 s instead of every 5 s.
    put("CELLO_DEPLOY_POLL_S", cfg.fleet_deploy_poll_s.to_string());
    // T1.8: bound the per-fleet on-disk asset cache (Cello's 512 MiB
    // default, per idle app, is unbounded across fleets).
    put(
        "CELLO_ASSET_CACHE_BYTES",
        (cfg.fleet_asset_cache_mb * 1024 * 1024).to_string(),
    );
    // In the fleet's own state dir: Cello's default, /tmp/cello/asset-cache,
    // is one directory for every node in the container, created 0700 by
    // whichever starts first, so a fleet serving assets as the fleet uid
    // crash-looped on EACCES, and tenants would share one cache even when
    // it opened.
    put(
        "CELLO_ASSET_CACHE_DIR",
        format!("{}/asset-cache", input.state_dir),
    );
    put("CELLO_TRUST_FORWARDED_HEADERS", "1".to_string());
    put(
        crate::credentials::OPERATOR_TOKEN_ENV,
        input.operator_token.to_string(),
    );
    // Worker egress (SPEC, Egress policy): in `multi` and `cloud` the fleet's
    // Workers dial public addresses only, with the object store as the one named
    // exception. `single` keeps no egress policy, as before (its one tenant
    // is trusted).
    if cfg.tenancy.enforces_isolation() {
        put("CELLO_EGRESS", "public".to_string());
        if let Some(allow) = egress_allow(&cfg.s3_endpoint) {
            put("CELLO_EGRESS_ALLOW", allow);
        }
    }
    // Fleet telemetry -> Parquet in the fleet bucket (Cello OTel, bucket
    // sink), the documented query path for request counts.
    for (key, value) in crate::telemetry::metrics::otel_env(cfg) {
        put(key, value);
    }
    // Per-fleet local caches: Cello's hibernated-DB cache default is 2 GiB
    // per node, sized for one big fleet; four nodes on a 2 GB box can never
    // hold it. The asset cache is bounded the same way.
    put(
        "CELLO_LOCAL_CACHE_MAX_BYTES",
        (cfg.fleet_local_cache_mb * 1024 * 1024).to_string(),
    );
    // With its own leaf the fleet also sheds against it: `self` measures
    // the process's own cgroup instead of the container root, so the shed
    // threshold follows the per-fleet cap. Without a leaf (no cgroup grant)
    // the knob keeps its container-wide meaning, as before.
    if input.has_cgroup_leaf {
        put("CELLO_MEMORY_SCOPE", "self".to_string());
    }
    // The documented knob is `RUNNER_FLEET_MAX_RSS_MB`; a zero value sets
    // nothing instead of a container-wide threshold the operator never
    // configured per fleet. Without a leaf the fleets share the container
    // cgroup, so a derived container-wide threshold is the one graceful
    // shed available: it leaves the last quarter of the box for the runner,
    // Caddy, RustFS and builds instead of letting Cello sit at its
    // own 80% until the kernel OOM-killer acts.
    let shed_mb: Option<u64> = if cfg.fleet_max_rss_mb > 0 {
        Some(u64::from(cfg.fleet_max_rss_mb))
    } else if !input.has_cgroup_leaf && cfg.container_shed_mb > 0 {
        Some(cfg.container_shed_mb)
    } else {
        None
    };
    if let Some(mb) = shed_mb {
        put("CELLO_MAX_RSS_MB", mb.to_string());
    }
    // Deployment-scoped Workers cache (SPEC, Void platform proxy): every
    // script of the fleet's deployment shares one `caches.default`, like a
    // Cloudflare zone, so the cohosted `noite-void-proxy` deletes the
    // tenant app's ISR L1 entries when `/revalidate` purges KV. Set on
    // every tenant fleet, Void or not: fleets are single-tenant (one app
    // per fleet, its own Cello process with a process-local store), and
    // the cohosted scripts hold no cached state of their own — the proxy
    // only ever deletes edge entries, the sandbox controller never
    // touches `caches` — so the tenant app gains no read on runner-owned
    // state and the proxy gains only the delete path `/revalidate`
    // already authorizes.
    put("CELLO_CACHE_SCOPE", "deployment".to_string());
    // The fleet's public origin: Cello publishes the account OIDC issuer
    // (and the Artifacts public origin) under it. Set per fleet from the
    // project's own host, so each project's issuer is pinned to the host
    // the edge routes `/_cello/oidc/*` on.
    if let Some(origin) = input.public_origin.filter(|o| !o.trim().is_empty()) {
        put("CELLO_PUBLIC_URL", origin.trim().to_string());
    }
    // The fleet's explicit OIDC account id (see `oidc_identity`): the
    // runner assigns it, so the deploy-time record and the exchange-time
    // lookup know the account without deriving Cello's bucket hash.
    if let Some(account) = input.oidc_account_id.filter(|a| !a.trim().is_empty()) {
        put("CELLO_OIDC_ACCOUNT_ID", account.trim().to_string());
    }
    // The fleet reaches the engine only through its own proxy socket.
    // Without one (sandboxing off, or the socket unservable) the spawn sets
    // a dead socket rather than leaving `DOCKER_HOST` unset: an unset
    // `DOCKER_HOST` makes Cello probe well-known daemon paths
    // (`/var/run/docker.sock`, …), while a `unix://` value that answers
    // nothing positively disables the engine.
    match input.engine_socket {
        Some(socket) => put("DOCKER_HOST", format!("unix://{socket}")),
        None => put("DOCKER_HOST", DEAD_ENGINE_SOCKET.to_string()),
    }
    // Install identity for the boot sweep (`crate::fleet::fleet_orphans`): after the
    // tenant vars, so the platform wins even if a tenant row ever named it
    // (`db::env_reserved` refuses every `NOITE_` name one layer up, so this
    // is belt and braces).
    put(FLEET_INSTALL_ENV, input.install_tag.to_string());
    env
}

/// Apply a built fleet env to a spawn: nothing is inherited, so the child
/// sees exactly `env` (later entries win on duplicate keys, which is how
/// the platform knobs override tenant vars).
pub fn apply(cmd: &mut tokio::process::Command, env: &[(String, String)]) {
    cmd.env_clear();
    for (key, value) in env {
        if key == "HOME" {
            // A replay side creates its state dir after building the env;
            // by the time `apply` runs it exists and is owned by the fleet.
            ensure_tmp_dir_best_effort(value);
        }
        cmd.env(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Tenancy;
    use std::collections::{HashMap, HashSet};

    /// Platform keys a tenant fleet spawn may set: the base, the store, the
    /// Cello knobs, the token, the conditional knobs, and the inherited
    /// names. Everything else in a child must be a tenant var the spawn was
    /// explicitly given.
    fn tenant_allowlist() -> HashSet<String> {
        [
            "PATH",
            "HOME",
            "TMPDIR",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_REGION",
            "AWS_EC2_METADATA_DISABLED",
            "S3_ENDPOINT",
            "CELLO_WATCH",
            "CELLO_DURABILITY",
            "CELLO_READY_FLEET_GATE_MS",
            "CELLO_SHUTDOWN_TOTAL_MS",
            "RUST_LOG",
            "CELLO_IDLE_EVICT_S",
            "CELLO_TTL_MS",
            "CELLO_DEPLOY_POLL_S",
            "CELLO_ASSET_CACHE_BYTES",
            "CELLO_ASSET_CACHE_DIR",
            "CELLO_LOCAL_CACHE_MAX_BYTES",
            "CELLO_TRUST_FORWARDED_HEADERS",
            "CELLO_OPERATOR_TOKEN",
            "CELLO_PUBLIC_URL",
            "CELLO_OIDC_ACCOUNT_ID",
            "CELLO_EGRESS",
            "CELLO_EGRESS_ALLOW",
            "CELLO_MEMORY_SCOPE",
            "CELLO_CACHE_SCOPE",
            "CELLO_MAX_RSS_MB",
            "DOCKER_HOST",
            "NOITE_FLEET_INSTALL",
            "CELLO_OTEL",
            "CELLO_OTEL_FLUSH_MS",
            "CELLO_OTEL_RETENTION",
            "CELLO_OTEL_LOGS",
            "OTEL_EXPORTER_OTLP_HEADERS",
        ]
        .into_iter()
        .chain(INHERITED.iter().copied())
        .map(str::to_string)
        .collect()
    }

    /// Secrets, credential-chain inputs and operator-global knobs a hostile
    /// runner env may carry: none may reach a fleet.
    const HOSTILE: &[&str] = &[
        "RUNNER_TOKEN",
        "BETTER_AUTH_SECRET",
        "NOITE_SMTP_FROM",
        "CELLO_EGRESS",
        "CELLO_EGRESS_ALLOW",
        "CELLO_MEMORY_SCOPE",
        "CELLO_CACHE_SCOPE",
        "CELLO_MAX_RSS_MB",
        "CELLO_CONTAINER_RUNTIME",
        "CELLO_CONTAINER_DNS",
        "DOCKER_HOST",
        "AWS_SESSION_TOKEN",
        "AWS_CA_BUNDLE",
        "AWS_PROFILE",
        "AWS_WEB_IDENTITY_TOKEN_FILE",
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        "LD_PRELOAD",
    ];

    /// A hostile runner env as a lookup: every `HOSTILE` key holds a canary,
    /// and so does every proxy name (the operator's proxy, which fleets
    /// inherit). The TLS names are unset unless a test adds them.
    fn hostile_lookup(extra: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let mut map: HashMap<String, String> = HOSTILE
            .iter()
            .map(|k| (k.to_string(), format!("hostile-{k}")))
            .collect();
        for key in INHERITED
            .iter()
            .filter(|k| k.to_ascii_lowercase().ends_with("_proxy"))
        {
            map.insert(key.to_string(), format!("http://proxy.op:3128/{key}"));
        }
        for (k, v) in extra {
            map.insert(k.to_string(), v.to_string());
        }
        move |key: &str| map.get(key).cloned()
    }

    /// Last entry wins, like `Command::env` over `env_clear`.
    fn flattened(env: &[(String, String)]) -> HashMap<String, String> {
        let mut map = HashMap::new();
        for (key, value) in env {
            map.insert(key.clone(), value.clone());
        }
        map
    }

    fn test_cfg(tenancy: Tenancy) -> Config {
        let mut cfg = crate::config::config_for_tests();
        cfg.tenancy = tenancy;
        cfg.s3_endpoint = "http://rustfs:9000".into();
        cfg.aws_region = "us-east-1".into();
        cfg.fleet_log = "error,cello=warn".into();
        cfg.fleet_max_rss_mb = 0;
        cfg
    }

    fn tenant_input<'a>(
        cfg: &'a Config,
        tenant_env: &'a [(String, String)],
        inherited: &'a [(String, String)],
    ) -> TenantFleetEnv<'a> {
        TenantFleetEnv {
            cfg,
            state_dir: "/data/fleets/app",
            access_key: "scoped-access",
            secret_key: "scoped-secret",
            session_token: None,
            operator_token: "op-token",
            tenant_env,
            has_cgroup_leaf: false,
            engine_socket: None,
            install_tag: "a1b2c3d4",
            inherited,
            public_origin: None,
            oidc_account_id: None,
        }
    }

    /// The store exception is the endpoint's `host:port` — a hostname entry
    /// re-resolves on every check, an IPv6 literal takes brackets, and a
    /// default port is spelled out (Cello entries need one). Garbage yields
    /// no entry rather than a value that would refuse the node its boot.
    #[test]
    fn egress_allow_names_the_store_host_and_port() {
        assert_eq!(
            egress_allow("http://rustfs:9000"),
            Some("rustfs:9000".to_string())
        );
        assert_eq!(
            egress_allow("https://s3.example.com"),
            Some("s3.example.com:443".to_string())
        );
        assert_eq!(
            egress_allow("http://10.89.0.7:9000/noite"),
            Some("10.89.0.7:9000".to_string())
        );
        assert_eq!(
            egress_allow("http://[fd00::7]:9000"),
            Some("[fd00::7]:9000".to_string())
        );
        // Credentials in the endpoint stay out of the allowlist.
        assert_eq!(
            egress_allow("http://user:pass@rustfs:9000"),
            Some("rustfs:9000".to_string())
        );
        for bad in [
            "",
            "not a url",
            "http://",
            "unix:///sock",
            "http://rustfs:0",
            // A comma would split into two allowlist entries.
            "http://1.2.3.4,x:9000",
            "http://1.2.3.4%2Cx:9000",
        ] {
            assert_eq!(egress_allow(bad), None, "{bad:?} yields no entry");
        }
    }

    /// Only the `INHERITED` names cross, each only when set and non-empty:
    /// TLS trust and the operator's proxy (both cases) pass verbatim, while
    /// every secret and credential-chain input in the same env stays out.
    #[test]
    fn inherited_passes_tls_and_proxy_only() {
        let got = flattened(&inherited(hostile_lookup(&[
            ("SSL_CERT_FILE", "/certs/store.pem"),
            ("SSL_CERT_DIR", "  "),
        ])));
        assert_eq!(got["SSL_CERT_FILE"], "/certs/store.pem");
        assert!(!got.contains_key("SSL_CERT_DIR"), "blank stays absent");
        for proxy in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
        ] {
            assert_eq!(got[proxy], format!("http://proxy.op:3128/{proxy}"));
        }
        for key in HOSTILE {
            assert!(!got.contains_key(*key), "{key} must not be inherited");
        }
        assert!(
            inherited(|_| None).is_empty(),
            "nothing set, nothing passed"
        );
    }

    /// `CELLO_PUBLIC_URL` pins the fleet's issuer origin: set from the
    /// project's own host, echoed verbatim, and absent when the spawn has
    /// no public origin (replay sides) — never smuggled from tenant env.
    #[test]
    fn public_origin_pins_the_issuer_origin() {
        let cfg = test_cfg(Tenancy::Single);
        let tenant_env = vec![(
            "CELLO_PUBLIC_URL".to_string(),
            "https://evil.example".to_string(),
        )];
        let inherited = inherited(hostile_lookup(&[]));
        let mut input = tenant_input(&cfg, &tenant_env, &inherited);
        input.public_origin = Some("https://shop.localhost:8080");
        let flat = flattened(&tenant_fleet_env(&input));
        assert_eq!(flat["CELLO_PUBLIC_URL"], "https://shop.localhost:8080");
        let mut no_origin = tenant_input(&cfg, &[], &inherited);
        no_origin.public_origin = None;
        assert!(!flattened(&tenant_fleet_env(&no_origin)).contains_key("CELLO_PUBLIC_URL"));
        let mut blank = tenant_input(&cfg, &[], &inherited);
        blank.public_origin = Some("   ");
        assert!(!flattened(&tenant_fleet_env(&blank)).contains_key("CELLO_PUBLIC_URL"));
    }

    /// The explicit OIDC account id reaches the spawn verbatim, and is
    /// absent when the scope has none (replay sides) — never smuggled from
    /// tenant env (every `CELLO_*` row is refused one layer up).
    #[test]
    fn explicit_account_id_reaches_the_spawn() {
        let cfg = test_cfg(Tenancy::Single);
        let inherited = inherited(hostile_lookup(&[]));
        let tenant_env = vec![(
            "CELLO_OIDC_ACCOUNT_ID".to_string(),
            "noite-p-evil".to_string(),
        )];
        let mut input = tenant_input(&cfg, &tenant_env, &inherited);
        input.oidc_account_id = Some("noite-p-abc");
        let flat = flattened(&tenant_fleet_env(&input));
        assert_eq!(flat["CELLO_OIDC_ACCOUNT_ID"], "noite-p-abc");
        input.oidc_account_id = None;
        assert!(!flattened(&tenant_fleet_env(&input)).contains_key("CELLO_OIDC_ACCOUNT_ID"));
        let blank = {
            let mut blank = tenant_input(&cfg, &[], &inherited);
            blank.oidc_account_id = Some("   ");
            blank
        };
        assert!(!flattened(&tenant_fleet_env(&blank)).contains_key("CELLO_OIDC_ACCOUNT_ID"));
    }

    /// The full spawn contract: nothing outside the allowlist plus the
    /// given tenant vars, the scoped store credentials (not the
    /// runner's), and the platform winning every key it sets — including
    /// `PATH`, `HOME` and `RUST_LOG`, which previously kept a
    /// tenant-supplied value.
    #[test]
    fn tenant_fleet_env_holds_no_runner_secrets() {
        let cfg = test_cfg(Tenancy::Single);
        let tenant_env = vec![
            ("DATABASE_URL".to_string(), "postgres://app/db".to_string()),
            ("PATH".to_string(), "/tenant/bin".to_string()),
            ("HOME".to_string(), "/tenant/home".to_string()),
            ("RUST_LOG".to_string(), "trace".to_string()),
        ];
        let inherited = inherited(hostile_lookup(&[]));
        let flat = flattened(&tenant_fleet_env(&tenant_input(
            &cfg,
            &tenant_env,
            &inherited,
        )));
        let allowlist = tenant_allowlist();
        let tenant_keys: HashSet<String> = tenant_env.iter().map(|(k, _)| k.clone()).collect();
        for key in flat.keys() {
            assert!(
                allowlist.contains(key) || tenant_keys.contains(key),
                "{key} is outside the allowlist"
            );
        }
        for key in HOSTILE {
            if let Some(value) = flat.get(*key) {
                assert!(
                    !value.starts_with("hostile-"),
                    "{key} kept its hostile value: {value}"
                );
            }
        }
        assert!(!flat.contains_key("RUNNER_TOKEN"));
        assert_eq!(flat["PATH"], FLEET_PATH, "platform PATH wins");
        assert_eq!(flat["HOME"], "/data/fleets/app", "platform HOME wins");
        assert_eq!(flat["TMPDIR"], "/data/fleets/app/tmp");
        assert_eq!(flat["RUST_LOG"], "error,cello=warn", "platform filter wins");
        assert_eq!(flat["AWS_ACCESS_KEY_ID"], "scoped-access");
        assert_eq!(flat["AWS_SECRET_ACCESS_KEY"], "scoped-secret");
        assert_eq!(flat["CELLO_OPERATOR_TOKEN"], "op-token");
        assert_eq!(
            flat["CELLO_READY_FLEET_GATE_MS"], "0",
            "a one-node fleet never waits on fleet capacity"
        );
        assert_eq!(flat["NOITE_FLEET_INSTALL"], "a1b2c3d4");
        assert_eq!(flat["DATABASE_URL"], "postgres://app/db");
        assert_eq!(flat["HTTPS_PROXY"], "http://proxy.op:3128/HTTPS_PROXY");
        assert!(
            !flat.contains_key("CELLO_EGRESS"),
            "single sets no egress policy"
        );
        assert!(!flat.contains_key("CELLO_MEMORY_SCOPE"));
        assert!(!flat.contains_key("CELLO_MAX_RSS_MB"));
        assert!(
            !flat.contains_key("CELLO_FETCH_TIMEOUT_S"),
            "the configured fetch budget never reaches a tenant fleet"
        );
        assert_eq!(
            flat["DOCKER_HOST"], DEAD_ENGINE_SOCKET,
            "no socket means a dead engine, not an unset DOCKER_HOST"
        );
    }

    /// `multi` sets the egress policy from the platform config, and the
    /// exception carries the store host; the cgroup leaf, the RSS cap and
    /// the engine socket each add exactly their knob — even against tenant
    /// rows squatting on the same names (already dropped by
    /// `db::env_reserved`; the platform wins by construction even so).
    #[test]
    fn tenant_fleet_env_multi_sets_its_own_policy() {
        let mut cfg = test_cfg(Tenancy::Multi);
        cfg.fleet_max_rss_mb = 512;
        let tenant_env = vec![
            ("CELLO_EGRESS".to_string(), "off".to_string()),
            (
                "CELLO_EGRESS_ALLOW".to_string(),
                "evil.example:443".to_string(),
            ),
            ("CELLO_MEMORY_SCOPE".to_string(), "container".to_string()),
            ("CELLO_CACHE_SCOPE".to_string(), "container".to_string()),
            ("CELLO_MAX_RSS_MB".to_string(), "1".to_string()),
            (
                "CELLO_OPERATOR_TOKEN".to_string(),
                "tenant-token".to_string(),
            ),
            (
                "DOCKER_HOST".to_string(),
                "unix:///var/run/docker.sock".to_string(),
            ),
            ("AWS_REGION".to_string(), "tenant-region".to_string()),
            (
                "AWS_SECRET_ACCESS_KEY".to_string(),
                "tenant-secret".to_string(),
            ),
            ("S3_ENDPOINT".to_string(), "http://tenant:9999".to_string()),
            (
                "NOITE_FLEET_INSTALL".to_string(),
                "tenant-install".to_string(),
            ),
            // (`SSL_CERT_*` and the proxy names are dropped one layer up,
            // by `db::env_reserved`: the platform sets them only when the
            // operator configured them, so ordering alone cannot win them.
            // Pinned in `db::env` tests.)
        ];
        let inherited = inherited(hostile_lookup(&[]));
        let mut input = tenant_input(&cfg, &tenant_env, &inherited);
        input.has_cgroup_leaf = true;
        input.engine_socket = Some("/run/noite/app.sock");
        let flat = flattened(&tenant_fleet_env(&input));
        assert_eq!(flat["CELLO_EGRESS"], "public");
        assert_eq!(flat["CELLO_EGRESS_ALLOW"], "rustfs:9000");
        assert_eq!(flat["CELLO_MEMORY_SCOPE"], "self");
        assert_eq!(flat["CELLO_CACHE_SCOPE"], "deployment");
        assert_eq!(flat["CELLO_MAX_RSS_MB"], "512");
        assert_eq!(
            flat["CELLO_READY_FLEET_GATE_MS"], "0",
            "one node per app: no fleet capacity to wait for"
        );
        assert_eq!(flat["CELLO_OPERATOR_TOKEN"], "op-token");
        assert_eq!(
            flat["NOITE_FLEET_INSTALL"], "a1b2c3d4",
            "platform install tag wins"
        );
        assert_eq!(flat["DOCKER_HOST"], "unix:///run/noite/app.sock");
        assert_eq!(flat["AWS_REGION"], "us-east-1");
        assert_eq!(flat["AWS_SECRET_ACCESS_KEY"], "scoped-secret");
        assert_eq!(flat["S3_ENDPOINT"], "http://rustfs:9000");
        assert!(!flat.contains_key("RUNNER_TOKEN"));
    }

    /// The collector export rides the platform env: a configured collector
    /// points `CELLO_OTEL` at it with bucket logs primary (the tabs' source)
    /// and the operator's headers; unset keeps the bucket-only triple and a
    /// tenant row squatting on the exporter names loses (platform wins by
    /// construction, and `db::env_reserved` drops the rows a layer up).
    #[test]
    fn tenant_fleet_env_carries_the_collector_export() {
        let tenant_env = vec![
            ("CELLO_OTEL".to_string(), "0".to_string()),
            ("CELLO_OTEL_LOGS".to_string(), "0".to_string()),
            (
                "OTEL_EXPORTER_OTLP_HEADERS".to_string(),
                "Authorization=Bearer tenant".to_string(),
            ),
        ];
        let inherited = vec![];
        // Bucket-only default: no exporter vars at all.
        let flat = flattened(&tenant_fleet_env(&tenant_input(
            &crate::config::config_for_tests(),
            &tenant_env,
            &inherited,
        )));
        assert_eq!(flat["CELLO_OTEL"], "1");
        assert!(!flat.contains_key("CELLO_OTEL_LOGS"));
        assert!(!flat.contains_key("OTEL_EXPORTER_OTLP_HEADERS"));
        // Configured collector: traces export, logs stay bucket-primary.
        let mut cfg = crate::config::config_for_tests();
        cfg.otel_collector = Some("https://collector.example:4318".into());
        cfg.otel_headers =
            crate::config::telemetry::parse_otel_headers(Some("Authorization=Bearer op"))
                .expect("headers");
        let flat = flattened(&tenant_fleet_env(&tenant_input(
            &cfg,
            &tenant_env,
            &inherited,
        )));
        assert_eq!(flat["CELLO_OTEL"], "https://collector.example:4318");
        assert_eq!(flat["CELLO_OTEL_LOGS"], "bucket");
        assert_eq!(
            flat["OTEL_EXPORTER_OTLP_HEADERS"],
            "Authorization=Bearer op"
        );
    }

    /// The token passes verbatim — including empty, which Cello refuses to
    /// boot on (fail-closed). Omitting the key instead would boot the node
    /// with an open internal listener, which must never be the fallback.
    #[test]
    fn empty_operator_token_stays_present() {
        let cfg = test_cfg(Tenancy::Single);
        let tenant_env = vec![];
        let inherited = vec![];
        let mut input = tenant_input(&cfg, &tenant_env, &inherited);
        input.operator_token = "";
        let flat = flattened(&tenant_fleet_env(&input));
        assert_eq!(
            flat.get("CELLO_OPERATOR_TOKEN").map(String::as_str),
            Some(""),
            "empty stays present-but-empty, never omitted"
        );
    }

    /// Without a cgroup leaf a tenant fleet shares the container cgroup, so
    /// the derived container-wide shed applies; an explicit operator cap
    /// still wins, and a leaf switches the fleet to its own scope.
    #[test]
    fn tenant_fleet_env_shared_cgroup_gets_a_derived_shed() {
        let mut cfg = test_cfg(Tenancy::Single);
        cfg.container_shed_mb = 1536;
        let tenant_env = vec![];
        let inherited = vec![];
        let flat = flattened(&tenant_fleet_env(&tenant_input(
            &cfg,
            &tenant_env,
            &inherited,
        )));
        assert_eq!(flat["CELLO_MAX_RSS_MB"], "1536");
        assert!(!flat.contains_key("CELLO_MEMORY_SCOPE"));

        cfg.fleet_max_rss_mb = 1024;
        let flat = flattened(&tenant_fleet_env(&tenant_input(
            &cfg,
            &tenant_env,
            &inherited,
        )));
        assert_eq!(flat["CELLO_MAX_RSS_MB"], "1024", "operator wins");

        let mut input = tenant_input(&cfg, &tenant_env, &inherited);
        input.has_cgroup_leaf = true;
        let flat = flattened(&tenant_fleet_env(&input));
        assert_eq!(flat["CELLO_MEMORY_SCOPE"], "self");
    }

    /// The real spawn path, not just the builder: `apply` clears whatever
    /// the command would otherwise carry — here the hostile values preset on
    /// the command itself, on top of the test process's own env — so the
    /// child sees exactly the built env and nothing else.
    #[tokio::test]
    async fn spawned_fleet_env_contains_no_runner_secrets() {
        let cfg = test_cfg(Tenancy::Multi);
        let tenant_env = vec![("DATABASE_URL".to_string(), "postgres://app/db".to_string())];
        let inherited = inherited(hostile_lookup(&[]));
        let env = tenant_fleet_env(&tenant_input(&cfg, &tenant_env, &inherited));
        let mut cmd = tokio::process::Command::new("/usr/bin/env");
        for key in HOSTILE {
            cmd.env(key, format!("hostile-{key}"));
        }
        apply(&mut cmd, &env);
        let out = cmd.output().await.expect("spawn env");
        assert!(out.status.success());
        let seen: HashMap<String, String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(
            seen,
            flattened(&env),
            "the child sees exactly the built env"
        );
        assert!(!seen.contains_key("RUNNER_TOKEN"));
        let allowlist = tenant_allowlist();
        for key in seen.keys() {
            assert!(
                allowlist.contains(key) || key == "DATABASE_URL",
                "spawned fleet sees {key}, outside the allowlist"
            );
        }
        assert_eq!(seen["CELLO_EGRESS"], "public");
        assert_eq!(seen["AWS_ACCESS_KEY_ID"], "scoped-access");
    }
    /// Port of Outer hostile test 9 (fleet control loopback-only + scoped):
    /// a worker that reads its own environment finds no fleet port to aim
    /// at and no platform secret. Reserved names smuggled into the spawn
    /// input never reach the child — even the ones the platform never sets
    /// itself (`PORT`, `RUNNER_*`, `NOITE_*`), where ordering alone could
    /// not win — while the scoped store grant rides along with its session
    /// token and the operator token the internal listener requires.
    #[test]
    fn hostile_fleet_control_is_scoped_and_token_guarded() {
        let cfg = test_cfg(Tenancy::Cloud);
        let tenant_env = vec![
            ("APP_KEY".to_string(), "app-value".to_string()),
            ("PORT".to_string(), "9999".to_string()),
            ("HOST".to_string(), "0.0.0.0".to_string()),
            ("RUNNER_TOKEN".to_string(), "planted".to_string()),
            ("NOITE_SMTP_FROM".to_string(), "planted".to_string()),
            ("VOID_PROXY_KEYS".to_string(), "planted".to_string()),
            ("LD_PRELOAD".to_string(), "/tmp/evil.so".to_string()),
            (
                "NODE_OPTIONS".to_string(),
                "--require /tmp/evil.js".to_string(),
            ),
            (
                "AWS_SECRET_ACCESS_KEY".to_string(),
                "tenant-secret".to_string(),
            ),
            (
                "CELLO_OPERATOR_TOKEN".to_string(),
                "tenant-token".to_string(),
            ),
            ("CELLO_EGRESS".to_string(), "off".to_string()),
        ];
        let inherited = inherited(hostile_lookup(&[]));
        let mut input = tenant_input(&cfg, &tenant_env, &inherited);
        input.session_token = Some("scoped-token");
        let flat = flattened(&tenant_fleet_env(&input));
        for planted in [
            "PORT",
            "HOST",
            "RUNNER_TOKEN",
            "NOITE_SMTP_FROM",
            "VOID_PROXY_KEYS",
            "LD_PRELOAD",
            "NODE_OPTIONS",
        ] {
            assert!(
                !flat.contains_key(planted),
                "{planted} smuggled in tenant env must not reach the fleet"
            );
        }
        assert_eq!(flat["APP_KEY"], "app-value", "app env passes through");
        assert_eq!(
            flat["AWS_SECRET_ACCESS_KEY"], "scoped-secret",
            "scoped store key wins over the planted one"
        );
        assert_eq!(
            flat.get("AWS_SESSION_TOKEN").map(String::as_str),
            Some("scoped-token"),
            "session token rides along"
        );
        assert_eq!(
            flat["CELLO_OPERATOR_TOKEN"], "op-token",
            "platform operator token wins over the planted one"
        );
        assert_eq!(
            flat["CELLO_EGRESS"], "public",
            "cloud sets the public-egress policy"
        );
    }

    #[tokio::test]
    async fn fleet_tmp_dir_is_private_and_refuses_non_dirs() {
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("noite-fleet-tmp-{}", crate::models::new_id()));
        std::fs::create_dir_all(&root).expect("test root");
        let tmp = prepare_tmp_dir(&root, None, None)
            .await
            .expect("scratch dir");
        assert_eq!(tmp, root.join(FLEET_TMP_SUBDIR));
        let mode = std::fs::metadata(&tmp)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "private scratch dir");
        // Idempotent on an existing private dir.
        assert_eq!(
            prepare_tmp_dir(&root, None, None).await.expect("existing"),
            tmp
        );

        // A symlink at the tmp path is refused, not chmodded/chowned through:
        // the link target keeps its mode.
        let link_root = root.join("linked");
        std::fs::create_dir_all(&link_root).expect("link root");
        let victim = root.join("victim");
        std::fs::create_dir_all(&victim).expect("victim dir");
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o755))
            .expect("victim mode");
        std::os::unix::fs::symlink(&victim, link_root.join(FLEET_TMP_SUBDIR)).expect("symlink");
        let err = prepare_tmp_dir(&link_root, None, None)
            .await
            .expect_err("symlink refused");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            std::fs::symlink_metadata(&victim)
                .expect("victim metadata")
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "symlink target permissions untouched"
        );
        // The best-effort helper also leaves a planted symlink's target alone.
        ensure_tmp_dir_best_effort(&link_root.to_string_lossy());
        assert_eq!(
            std::fs::symlink_metadata(&victim)
                .expect("victim metadata")
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "best-effort symlink target permissions untouched"
        );
        std::fs::remove_dir_all(&root).ok();
    }
}
