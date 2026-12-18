use std::env;

use crate::host::credentials::{
    r2_jurisdiction, Credentials, ProviderSetting, R2TempConfig, R2TempMinter, StoreAccess,
    R2_DEFAULT_API_BASE,
};
use crate::host::master_key::MasterKey;

/// Process-wide lock serializing tests that mutate process env (and every
/// other test that reads the whole env through `Config::from_env`): tests run
/// in threads, so an uncleared `RUNNER_POLL_MS=abc` would otherwise fail a
/// parallel `from_env().expect(...)` elsewhere.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Caddy `auto_https`: explicit off wins (behind-proxy deployments like
/// Coolify, where Traefik TCP-forwards SNI and our Caddy terminates per-host
/// TLS itself via on-demand certs); otherwise on except the `localhost`
/// family (a `*.localhost` dev base serves plain http too).
/// Comma-separated hostname list (`CONTROL_EXTRA_HOSTS`).
fn parse_host_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

/// A hostname in the one shape the edge matches: no surrounding whitespace,
/// no trailing dot, lowercase. The Go table normalizes `Host` headers this
/// way, so every configured host and every comparison must agree — a dotted
/// or uppercase `BASE_DOMAIN`/`CONTROL_EXTRA_HOSTS` value would otherwise leave keys
/// the edge can never match (and a tenant could take the reachable form).
pub(crate) fn normalize_host(raw: &str) -> String {
    raw.trim().trim_matches('.').to_lowercase()
}

/// Whether a configured control host is a bare DNS name or IP literal — the
/// only shapes a `Host` header can carry. A scheme, port or path would leave
/// a table key the edge can never match while the short host stays claimable.
fn bare_host_ok(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    })
}

/// `NOITE_CF_FALLBACK_HOST`: the configured fallback-origin hostname custom
/// hostnames CNAME to. Normalizes like every configured host; a settled
/// value that is not a DNS hostname is a boot problem, never a guess the
/// domain rows could serve as a target.
fn parse_cf_fallback_host(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let host = normalize_host(raw);
    if host.is_empty() {
        return Ok(None);
    }
    if !crate::lifecycle::hostname_ok(&host) {
        return Err(format!(
            "NOITE_CF_FALLBACK_HOST={raw:?} must be a DNS hostname (e.g. fallback.example.com)"
        ));
    }
    Ok(Some(host))
}

fn parse_auto_https(raw: Option<&str>, base_domain: &str) -> bool {
    // An empty value means "not configured" (compose renders
    // `CADDY_AUTO_HTTPS: ""` when the operator leaves it unset), so trim and
    // treat it as absent rather than as an explicit on.
    let raw = raw.map(str::trim).filter(|value| !value.is_empty());
    match raw {
        Some("off") | Some("0") | Some("false") => false,
        Some(_) => true,
        None => !is_localhost_domain(base_domain),
    }
}

fn env_or(keys: &[&str], default: &str) -> String {
    for key in keys {
        if let Ok(v) = env::var(key) {
            if !v.is_empty() {
                return v;
            }
        }
    }
    default.to_string()
}

/// `S3_ENDPOINT` without userinfo. Every store client here and in Cello
/// signs with the access keys (SigV4), so URL credentials never
/// authenticated anything, but the endpoint travels on: fleet argv and env,
/// Cello CLI env, release-command env, the control Worker. Stripping once
/// at load keeps credentials out of all of them; `main` warns when it did.
/// An unparseable endpoint passes through verbatim so it fails loudly where
/// it is used instead of as a rewritten URL. Apart from the userinfo the
/// value stays byte-identical.
pub fn strip_endpoint_userinfo(endpoint: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(endpoint) else {
        return endpoint.to_string();
    };
    if url.username().is_empty() && url.password().is_none() {
        return endpoint.to_string();
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let mut out = url.to_string();
    // Serializing adds a `/` to a bare host: drop it again.
    if url.path() == "/" && !endpoint.ends_with('/') {
        out.truncate(out.len().saturating_sub(1));
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tenancy {
    Single,
    Multi,
    /// Full managed-cloud platform profile (stack spec §4.4): every multi
    /// check plus one uid per project for fleets and builds, per-project
    /// cgroup caps, a per-project egress fence, scoped R2 credentials and
    /// fail-closed `/ready`, with every Noite platform surface enabled.
    /// Explicit opt-in only, never the default.
    Cloud,
}

impl Tenancy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Tenancy::Single => "single",
            Tenancy::Multi => "multi",
            Tenancy::Cloud => "cloud",
        }
    }

    /// Whether this mode enforces tenant isolation at all: multi and
    /// cloud fail closed on missing containment, single only warns.
    pub fn enforces_isolation(&self) -> bool {
        !matches!(self, Tenancy::Single)
    }

    pub fn is_cloud(&self) -> bool {
        matches!(self, Tenancy::Cloud)
    }

    pub fn is_single(&self) -> bool {
        matches!(self, Tenancy::Single)
    }
}

/// Default instance accepted wrangler config keys (stack spec §4.6): the
/// ported Outer `ACCEPTED_CONFIG_KEYS` vocabulary
/// (`crates/outer/src/deploy/pipeline.rs`). `release`/`build` are not
/// listed: the runner consumes and strips them before the check runs.
pub const DEFAULT_ACCEPTED_CONFIG_KEYS: &[&str] = &[
    "$schema",
    "name",
    "main",
    "no_bundle",
    "compatibility_date",
    "compatibility_flags",
    "durable_objects",
    "migrations",
    "assets",
    "services",
    "triggers",
    "vars",
    "ai",
    "send_email",
    "version_metadata",
    "limits",
    "placement",
    "d1_databases",
    "kv_namespaces",
    "queues",
    "workflows",
    "r2_buckets",
    "worker_loaders",
    "containers",
    "define",
    "rules",
];
/// What a publish-gate transport/parse failure does (stack spec §4.6):
/// fail the deploy (`Deny`, the default) or let it through (`Allow`, an
/// explicit operator choice for a gate that must never block shipping).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishGateOnError {
    Deny,
    Allow,
}

/// External edge-authorization hook (stack spec §4.5/§4.4, cloud tenancy):
/// the operator-configured Unix socket the edge consults before any wake or
/// fleet forwarding. It carries its own secret, so the hook can
/// prove the request came from this edge; the edge table carries it to the
/// Caddy module (never tenant env, never a log line).
#[derive(Clone, PartialEq, Eq)]
pub struct EdgeAuthConfig {
    /// Absolute path to the operator's Unix socket (fixed resource
    /// `/v1/edge-auth`). Never a TCP endpoint.
    pub socket: String,
    /// HMAC-SHA256 secret, separate from the publish gate and every
    /// platform token.
    pub secret: String,
    /// Hook HTTP timeout; bounded so a hung hook cannot hold a request.
    pub timeout_ms: u64,
    /// Reserved auth cookie names: only these leave the edge for the hook,
    /// and the app never sees them in either direction.
    pub cookies: Vec<String>,
    /// Canonical hook-owned challenge path under the state prefix.
    pub challenge_path: String,
    /// Optional canonical report path under the state prefix (strict
    /// subpath, distinct from the challenge). Empty disables report routing
    /// and leaves the generated table unchanged.
    pub report_path: String,
    /// Operator-pinned owner uid of the socket parent (the authority's
    /// user), when it is not root or the runner.
    pub owner_uid: Option<u32>,
}

impl std::fmt::Debug for EdgeAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeAuthConfig")
            .field("socket", &"<redacted>")
            .field("secret", &"<redacted>")
            .field("timeout_ms", &self.timeout_ms)
            .field("cookies", &self.cookies)
            .field("challenge_path", &self.challenge_path)
            .field("report_path", &self.report_path)
            .field("owner_uid", &self.owner_uid)
            .finish()
    }
}

/// Whether one reserved auth cookie name is acceptable: host-locked
/// (`__Host-`) and a single valid cookie token, so it can never be
/// Domain-scoped by the hook or shadowed by app cookie syntax.
fn valid_edge_auth_cookie_name(name: &str) -> bool {
    name.strip_prefix("__Host-")
        .is_some_and(|rest| !rest.is_empty())
        && name
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b';' | b',' | b'=' | b' ' | b'"' | b'\\'))
}

/// The trusted owner policy shared with the Go edge: root, the runner's
/// effective uid, or the operator-pinned authority uid.
#[cfg(unix)]
fn trusted_socket_owner(owner: u32, euid: u32, configured: Option<u32>) -> bool {
    owner == 0 || owner == euid || configured == Some(owner)
}

/// Whether `path` is one canonical ASCII path under `prefix`, shared by the
/// hook-owned challenge and report paths. `strict` requires a real subpath
/// (so the prefix root itself never becomes a report path). No `%`, `//`,
/// dot segments, query or fragment: the edge compares the escaped path
/// byte for byte.
fn canonical_edge_auth_path(path: &str, prefix: &str, strict: bool) -> bool {
    let prefix = prefix.trim_end_matches('/');
    let inside = if strict {
        path.strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
    } else {
        path == prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    inside
        && path.starts_with('/')
        && path != "/"
        && !path.contains("//")
        && !path.split('/').any(|seg| seg == "." || seg == "..")
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._~!$&'()*+,;=:@/".contains(c))
}

/// Parse `NOITE_EDGE_AUTH_*`. The socket and the secret are a pair; the
/// socket must be an absolute, clean path, so a config typo can never send
/// signed identities — or a challenge form body — anywhere but the mounted
/// Unix socket. The edge enforces the protected parent at runtime.
fn parse_edge_auth(state_path_prefix: &str, problems: &mut Vec<String>) -> Option<EdgeAuthConfig> {
    let socket = env::var("NOITE_EDGE_AUTH_SOCKET")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let secret = env::var("NOITE_EDGE_AUTH_SECRET")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let cookies: Vec<String> = env::var("NOITE_EDGE_AUTH_COOKIES")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut owner_uid: Option<u32> = None;
    match env::var("NOITE_EDGE_AUTH_OWNER") {
        Ok(raw) if !raw.trim().is_empty() => match raw.trim().parse::<u32>() {
            Ok(uid) => owner_uid = Some(uid),
            Err(_) => problems.push("NOITE_EDGE_AUTH_OWNER must be a numeric uid".into()),
        },
        _ => {}
    }
    let challenge_raw = env::var("NOITE_EDGE_AUTH_CHALLENGE_PATH")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let report_raw = env::var("NOITE_EDGE_AUTH_REPORT_PATH")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    match (socket, secret) {
        (None, None) => {
            if !cookies.is_empty()
                || challenge_raw.is_some()
                || report_raw.is_some()
                || owner_uid.is_some()
            {
                problems.push(
                    "NOITE_EDGE_AUTH_COOKIES / NOITE_EDGE_AUTH_CHALLENGE_PATH / NOITE_EDGE_AUTH_REPORT_PATH / NOITE_EDGE_AUTH_OWNER need NOITE_EDGE_AUTH_SOCKET and NOITE_EDGE_AUTH_SECRET (the hook is inert without its endpoint)".into(),
                );
            }
            None
        }
        (Some(_), None) => {
            problems.push(
                "NOITE_EDGE_AUTH_SOCKET needs NOITE_EDGE_AUTH_SECRET (unsigned hook requests are refused)"
                    .into(),
            );
            None
        }
        (None, Some(_)) => {
            problems.push(
                "NOITE_EDGE_AUTH_SECRET needs NOITE_EDGE_AUTH_SOCKET (the hook has no endpoint)"
                    .into(),
            );
            None
        }
        (Some(socket), Some(secret)) => {
            let path = std::path::Path::new(&socket);
            let normalized: std::path::PathBuf = path.components().collect();
            let clean = path.is_absolute()
                && !socket.contains('\0')
                && path.components().all(|c| {
                    !matches!(
                        c,
                        std::path::Component::ParentDir | std::path::Component::CurDir
                    )
                })
                && normalized.to_str().is_some_and(|n| n == socket);
            if !clean {
                problems.push(
                    "NOITE_EDGE_AUTH_SOCKET must be an absolute, clean Unix-socket path (no `..` or `.` components)".into(),
                );
                return None;
            }
            // When the mount already exists, refuse an insecure one at boot;
            // a missing parent is allowed (the authority may create it) and
            // every request then fails closed until it is present.
            #[cfg(unix)]
            if let Some(parent) = path.parent() {
                use std::os::unix::fs::PermissionsExt;
                match std::fs::symlink_metadata(parent) {
                    Ok(md) => {
                        use std::os::unix::fs::MetadataExt;
                        let euid = unsafe { libc::geteuid() };
                        if !md.is_dir()
                            || md.file_type().is_symlink()
                            || md.permissions().mode() & 0o077 != 0
                        {
                            problems.push(
                                "NOITE_EDGE_AUTH_SOCKET parent must be a real directory with no group/other permission bits".into(),
                            );
                        } else if !trusted_socket_owner(md.uid(), euid, owner_uid) {
                            problems.push(
                                "NOITE_EDGE_AUTH_SOCKET parent owner is not trusted; set NOITE_EDGE_AUTH_OWNER to the authority's uid".into(),
                            );
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => problems.push(format!(
                        "NOITE_EDGE_AUTH_SOCKET parent cannot be inspected: {e}"
                    )),
                }
            }
            for name in &cookies {
                if !valid_edge_auth_cookie_name(name) {
                    problems.push(format!(
                        "NOITE_EDGE_AUTH_COOKIES entry {name:?} must be a `__Host-` cookie token"
                    ));
                }
            }
            let mut seen = std::collections::BTreeSet::new();
            for name in &cookies {
                if !seen.insert(name.clone()) {
                    problems.push(format!("NOITE_EDGE_AUTH_COOKIES lists {name:?} twice"));
                }
            }
            let timeout_ms = match env::var("NOITE_EDGE_AUTH_TIMEOUT_MS") {
                Ok(raw) if !raw.trim().is_empty() => match raw.trim().parse::<u64>() {
                    Ok(ms) if (100..=10_000).contains(&ms) => ms,
                    _ => {
                        problems.push(
                            "NOITE_EDGE_AUTH_TIMEOUT_MS must be 100-10000 (milliseconds)".into(),
                        );
                        2_000
                    }
                },
                _ => 2_000,
            };
            let prefix = state_path_prefix.trim_end_matches('/');
            let challenge_path = challenge_raw.unwrap_or_else(|| format!("{prefix}/auth"));
            if !canonical_edge_auth_path(&challenge_path, prefix, false) {
                problems.push(
                    "NOITE_EDGE_AUTH_CHALLENGE_PATH must be a canonical ASCII path under NOITE_STATE_PATH_PREFIX (no `%`, `//`, dot segments, query or fragment)".into(),
                );
            }
            let report_path = report_raw.unwrap_or_default();
            if !report_path.is_empty() {
                if !canonical_edge_auth_path(&report_path, prefix, true) {
                    problems.push(
                        "NOITE_EDGE_AUTH_REPORT_PATH must be a canonical ASCII subpath under NOITE_STATE_PATH_PREFIX (no `%`, `//`, dot segments, query or fragment)".into(),
                    );
                }
                if report_path == challenge_path {
                    problems.push(
                        "NOITE_EDGE_AUTH_REPORT_PATH must differ from NOITE_EDGE_AUTH_CHALLENGE_PATH".into(),
                    );
                }
            }
            Some(EdgeAuthConfig {
                socket,
                secret,
                timeout_ms,
                cookies,
                challenge_path,
                report_path,
                owner_uid,
            })
        }
    }
}

fn parse_tenancy(raw: Option<&str>, base_domain: &str) -> Result<Tenancy, String> {
    let raw = raw
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| v.to_ascii_lowercase());
    match raw.as_deref() {
        Some("single") => Ok(Tenancy::Single),
        Some("multi") => Ok(Tenancy::Multi),
        Some("cloud") => Ok(Tenancy::Cloud),
        Some(other) => Err(format!(
            "NOITE_TENANCY={other:?} is not a valid tenancy (expected `single`, `multi` or `cloud`)"
        )),
        None => Ok(if is_localhost_domain(base_domain) {
            Tenancy::Single
        } else {
            Tenancy::Multi
        }),
    }
}

/// Scale-to-zero's derived idle threshold in seconds: a small box cannot
/// afford resident fleets — a measured tenant fleet is ~40-50 MB, so a dozen
/// idle apps take a gigabyte of a 2 GiB host, and a cold wake costs ~1.33 s —
/// so <= 2 GiB sleeps after 15 min. Bigger hosts keep the previous tiers: a
/// 4 GiB box can hold the fleet of a small install, and 24 h is the least
/// surprising default where memory is not the constraint. Only an unset
/// threshold derives — an explicit `RUNNER_SLEEP_AFTER_MIN` or
/// `RUNNER_SLEEP_AFTER_H` (including 0, which disables) always wins.
fn sleep_after_default_s(total_bytes: Option<u64>) -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    match total_bytes {
        Some(total) if total <= 2 * GIB => 15 * 60,
        Some(total) if total <= 4 * GIB => 6 * 3600,
        _ => 24 * 3600,
    }
}

/// How often the sleep sweep runs by default (`RUNNER_SLEEP_SWEEP_S`): a
/// quarter of the threshold, so an idle app parks within a quarter of its
/// window of the threshold rather than up to an hour late (an hourly sweep
/// over 15 min would park between 15 and 75 min), floored at five minutes so
/// a tiny threshold does not turn the tick into a hot loop, and capped at the
/// previous hour for the long tiers.
fn sleep_sweep_default_s(sleep_after_s: u64) -> u64 {
    (sleep_after_s / 4).clamp(5 * 60, 3600)
}

/// The longest configurable idle threshold: 30 days, matching the per-app
/// override's ceiling. The sweep turns a threshold into a `chrono::Duration`
/// from an `i64` cast, so an unbounded env value would wrap negative (park
/// immediately) or panic (and leave the sweep latched off); `0` means never.
/// A larger install-wide value is clamped at boot, never refused: an operator
/// who wrote `8760` (`1` year, meaning "never") must not lose the install on
/// upgrade.
pub(crate) const MAX_SLEEP_AFTER_S: i64 = 2_592_000;

/// The operator's idle threshold in seconds: `RUNNER_SLEEP_AFTER_MIN` (minutes)
/// if set, else `RUNNER_SLEEP_AFTER_H` (hours), else the derived default.
/// Minutes are the finer knob the 15-minute default needs, so they win when
/// both are set (compose installs may carry an hours value from an older
/// install); either knob set to `0` disables sleeping install-wide. Blank
/// counts as unset.
fn sleep_after_setting_s(default_s: u64, problems: &mut Vec<String>) -> u64 {
    let set = |key: &str| env::var(key).map(|v| !v.trim().is_empty()).unwrap_or(false);
    // Both knobs are parsed when set (a malformed one is a boot problem even
    // if the other wins), and `0` on either is the install-wide master off —
    // the operator who disables sleeping must not be overruled by the other
    // knob.
    let minutes = set("RUNNER_SLEEP_AFTER_MIN").then(|| {
        env_num(
            "RUNNER_SLEEP_AFTER_MIN",
            default_s / 60,
            "a non-negative integer",
            problems,
        )
    });
    let hours = set("RUNNER_SLEEP_AFTER_H").then(|| {
        env_num(
            "RUNNER_SLEEP_AFTER_H",
            default_s / 3600,
            "a non-negative integer",
            problems,
        )
    });
    if minutes == Some(0) || hours == Some(0) {
        return 0;
    }
    let (var, value, seconds) = match (minutes, hours) {
        (Some(minutes), _) => (
            "RUNNER_SLEEP_AFTER_MIN",
            minutes,
            minutes.saturating_mul(60),
        ),
        (None, Some(hours)) => ("RUNNER_SLEEP_AFTER_H", hours, hours.saturating_mul(3600)),
        (None, None) => return default_s,
    };
    if seconds <= MAX_SLEEP_AFTER_S as u64 {
        return seconds;
    }
    // One warning, then the clamp: a value past the ceiling must not refuse
    // boot (an upgrade would strand an install that wrote `8760`), and it
    // must not reach the sweep's `i64` cast either.
    tracing::warn!(
        "{var}={value} is past the 30-day sleep ceiling; clamping the idle threshold to {MAX_SLEEP_AFTER_S} s"
    );
    MAX_SLEEP_AFTER_S as u64
}

/// A per-fleet local cache's derived cap: a sixteenth of the detected memory,
/// clamped 64..512 MiB (128 when unreadable). Cello's 2 GiB default is sized
/// for one big node; four fleets sharing a 2 GB box are not.
fn fleet_local_cache_default_mb(total_bytes: Option<u64>) -> u64 {
    let Some(total) = total_bytes else {
        return 128;
    };
    (total / 16 / (1024 * 1024)).clamp(64, 512)
}

/// The container-wide Cello shed threshold for installs whose fleets share
/// one cgroup: 75% of the detected memory, clamped 256..8192 MiB, 0 (Cello's
/// own default) when memory is unreadable. Leaving the last quarter for the
/// runner, Caddy, RustFS and the deploying app is what keeps the
/// kernel OOM-killer out of it; over the threshold Cello answers 503 instead.
fn container_shed_default_mb(total_bytes: Option<u64>) -> u64 {
    let Some(total) = total_bytes else {
        return 0;
    };
    (total * 3 / 4 / (1024 * 1024)).clamp(256, 8192)
}

/// Fleets started per reconcile pass: one on a small box, two otherwise.
fn fleet_spawn_batch_default(cores: usize) -> u32 {
    if cores <= 2 {
        1
    } else {
        2
    }
}

/// Concurrent tenant deploys: one on a small box, two otherwise.
fn build_concurrency_default(cores: usize) -> u32 {
    if cores <= 2 {
        1
    } else {
        2
    }
}

/// A tenant build's (install, build, release) derived memory cap: half the
/// detected memory, clamped 512..4096 MiB (1024 when unreadable). A Vite /
/// Rolldown build of a Void app peaks around 1.3 GiB; on a 2 GB box the
/// other half is already the runner, Caddy, RustFS and the fleets, so the
/// build is OOM-killed inside its own leaf — failably, with the rest of the
/// install still serving — rather than thrashing the host. Operators with a
/// bigger box raise `RUNNER_BUILD_MEMORY_MB`, or deploy a prebuilt dist from
/// CI so the host only unzips it.
fn build_memory_default_mb(total_bytes: Option<u64>, concurrency: u32) -> u64 {
    let Some(total) = total_bytes else {
        return 1024;
    };
    let total_mb = total / (1024 * 1024);
    let builds = u64::from(concurrency.max(1));
    // Leave a real resident floor: the runner, Caddy, the bundled RustFS
    // (measured ~525 MB after a restart) and the fleets live outside the
    // build's leaf. Half the box ignored them: on a 2 GB install the build
    // could hold ~1 GiB while RustFS and the fleets already held ~1 GB, and
    // the box thrashed until SSH stopped answering. A quarter (at least
    // 1 GiB) stays resident; a 2 GB box then gives one build ~933 MiB.
    // A 1.6 GiB box gets 613 MiB, below the measured ~1.3-1.5 GiB a Vite 8 /
    // Rolldown Void build needs: that is what the leaf's swap allowance
    // (`build_swap_default_mb`) is for, not a reason to lower the floor.
    let reserve = (total_mb / 4).max(1024);
    (total_mb.saturating_sub(reserve) / builds).clamp(512, 4096)
}

/// A build leaf's swap allowance in MiB (`RUNNER_BUILD_SWAP_MB`): the host's
/// swap split across the build slots, `0` when the box has none. The RAM cap
/// stays the guard for the resident services; the overflow swaps (bounded by
/// the leaf's `memory.swap.max`) so a build larger than the box's free RAM
/// can finish instead of thrashing at the cap until the step timeout. A leaf
/// that exhausts RAM and swap is still failed by the exec watchdog. Fleets
/// keep zero swap: a tenant must never push its working set into host swap.
fn build_swap_default_mb(swap_bytes: Option<u64>, concurrency: u32) -> u64 {
    let Some(swap) = swap_bytes else {
        return 0;
    };
    let swap_mb = swap / (1024 * 1024);
    (swap_mb / u64::from(concurrency.max(1))).min(4096)
}

/// Parse one numeric env var: unset or blank means the default (compose
/// renders an unset var as an empty string, so blank counts as unset — never
/// as a value). A set-but-malformed value records a boot problem naming the
/// var, its value and the expected form, and yields the default so `from_env`
/// still builds a `Config` for `validate` to refuse all at once.
fn env_num<T>(key: &str, default: T, expected: &str, problems: &mut Vec<String>) -> T
where
    T: std::str::FromStr + Copy,
{
    let raw = match env::var(key) {
        Err(_) => return default,
        Ok(v) if v.trim().is_empty() => return default,
        Ok(v) => v,
    };
    match raw.trim().parse() {
        Ok(v) => v,
        Err(_) => {
            problems.push(format!("{key} must be {expected}, got {:?}", raw.trim()));
            default
        }
    }
}

/// Strict `Option<u32>` env var (`RUNNER_BUILD_UID_BASE`, `RUNNER_FLEET_UID`,
/// `RUNNER_FLEET_GID`): unset/blank is the default, `none`/`disabled`/`-1`
/// unsets it, anything else must be a user id.
fn env_opt_uid(key: &str, default: u32, problems: &mut Vec<String>) -> Option<u32> {
    let raw = match env::var(key) {
        Err(_) => return Some(default),
        Ok(v) if v.trim().is_empty() => return Some(default),
        Ok(v) => v,
    };
    match raw.trim() {
        "none" | "disabled" | "-1" => None,
        v => match v.parse() {
            Ok(n) => Some(n),
            Err(_) => {
                problems.push(format!(
                    "{key} must be a user id, `none`, `disabled` or `-1`, got {v:?}"
                ));
                Some(default)
            }
        },
    }
}

/// Parse `NOITE_EXTERNAL_INGRESS_UID`: one uid, or a comma-separated list
/// (`1001,999`) in trust order — the first entry is the primary authority
/// uid `/ready` still reports as `trusted_uid`. Unset/blank/`none`/
/// `disabled`/`-1` mean no trusted uid. Entries are trimmed; an empty
/// entry, a non-uid entry or a repeat is an error (the caller keeps an
/// empty list). Range/fleet collisions are `validate`'s job, which needs
/// the configured ranges.
pub(crate) fn parse_external_ingress_uid_list(raw: Option<&str>) -> Result<Vec<u32>, String> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let raw = raw.trim();
    if raw.is_empty() || matches!(raw, "none" | "disabled" | "-1") {
        return Ok(Vec::new());
    }
    let mut uids = Vec::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            return Err(format!(
                "NOITE_EXTERNAL_INGRESS_UID has an empty entry in {raw:?}; expected a comma-separated uid list like `1001,999`"
            ));
        }
        let uid: u32 = entry
            .parse()
            .map_err(|_| format!("NOITE_EXTERNAL_INGRESS_UID entry {entry:?} is not a user id"))?;
        if uids.contains(&uid) {
            return Err(format!("NOITE_EXTERNAL_INGRESS_UID repeats uid {uid}"));
        }
        uids.push(uid);
    }
    Ok(uids)
}

/// `NOITE_EXTERNAL_INGRESS_UID` from the environment: a malformed list
/// records a boot problem and yields no trusted uids, so `validate`
/// refuses external ingress instead of trusting a partial list.
fn env_external_ingress_uids(problems: &mut Vec<String>) -> Vec<u32> {
    match parse_external_ingress_uid_list(env::var("NOITE_EXTERNAL_INGRESS_UID").ok().as_deref()) {
        Ok(uids) => uids,
        Err(e) => {
            problems.push(e);
            Vec::new()
        }
    }
}

/// `NOITE_TELEMETRY` kill switch: `0`/`false`/`off` (case-insensitive) lock the
/// instance heartbeat off. Anything else — including unset — leaves it on
/// (opt-out).
pub fn parse_telemetry_disabled(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0") | Some("false") | Some("off")
    )
}
/// `NOITE_UPDATE_CHECK` force-off: `0`/`false`/`off` (case-insensitive) lock
/// the opt-out update check off. Anything else — including unset — leaves the
/// stored preference (on unless the admin disables it) in charge.
pub fn parse_update_check_disabled(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0") | Some("false") | Some("off")
    )
}

/// `NOITE_SANDBOX` force-off: `0`/`false`/`off` (case-insensitive) disables
/// Sandbox containers for the whole install (no engine proxy, no relay, and
/// fleets get no `DOCKER_HOST`); deploys declaring `containers` are refused.
/// Anything else, including unset, leaves them on when an engine answers.
pub fn parse_sandbox_disabled(raw: Option<&str>) -> bool {
    parse_update_check_disabled(raw)
}

/// The container engine behind the sandbox plane (stack spec §14): Docker or
/// rootful Podman. Selected by `NOITE_ENGINE` (`docker`/`podman`,
/// case-insensitive); unset or blank stays Docker. Anything else records a
/// boot problem naming the var instead of guessing — the socket path and
/// `/ready` both follow this value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContainerEngine {
    #[default]
    Docker,
    Podman,
}

impl ContainerEngine {
    /// Render for `/ready` (`sandbox.engineName`) and logs: lowercase.
    pub fn as_str(self) -> &'static str {
        match self {
            ContainerEngine::Docker => "docker",
            ContainerEngine::Podman => "podman",
        }
    }

    /// Parse `NOITE_ENGINE`: `Ok` for unset/blank/`docker`/`podman`,
    /// `Err` naming the var otherwise.
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).map(|v| v.to_ascii_lowercase()) {
            None => Ok(ContainerEngine::Docker),
            Some(v) if v.is_empty() || v == "docker" => Ok(ContainerEngine::Docker),
            Some(v) if v == "podman" => Ok(ContainerEngine::Podman),
            Some(v) => Err(format!(
                "NOITE_ENGINE={v:?}: want `docker` or `podman` (unset stays docker)"
            )),
        }
    }
}

/// `DO_NOT_TRACK` (https://donottrack.sh): any non-empty value other than `0`
/// is a global opt-out and locks telemetry off.
pub fn parse_do_not_track(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|v| !v.is_empty() && v != "0")
}

/// Strict opt-in flag (`NOITE_VOID_SMTP_ALLOW_PLAINTEXT`):
/// unset or blank is off, `1`/`true`/`on` (case-insensitive) is on,
/// `0`/`false`/`off` is explicitly off, and anything else records a boot
/// problem naming the var — a typo'd `yes` must fail loudly, never arm a
/// capability (or silently leave one off).
fn env_flag(key: &str, problems: &mut Vec<String>) -> bool {
    let raw = match env::var(key) {
        Err(_) => return false,
        Ok(v) if v.trim().is_empty() => return false,
        Ok(v) => v,
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" => true,
        "0" | "false" | "off" => false,
        _ => {
            problems.push(format!(
                "{} must be `1`, `true` or `on` (or unset), got {:?}",
                key,
                raw.trim()
            ));
            false
        }
    }
}

/// Noite CI's kill switch: unset or blank is on (the config file is opt-in),
/// `0`/`false`/`off` is off, `1`/`true`/`on` is on, and anything else is a
/// boot problem (same strictness as `env_flag`, different default).
fn ci_enabled_from_env(problems: &mut Vec<String>) -> bool {
    let raw = match env::var("RUNNER_CI") {
        Err(_) => return true,
        Ok(v) if v.trim().is_empty() => return true,
        Ok(v) => v,
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" => true,
        "0" | "false" | "off" => false,
        _ => {
            problems.push(format!(
                "RUNNER_CI must be `1`, `true`, `on`, `0`, `false` or `off` (or unset), got {:?}",
                raw.trim()
            ));
            true
        }
    }
}

/// SMTP transport security for the platform mail relay (`NOITE_SMTP_SECURITY`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SmtpSecurity {
    #[default]
    Starttls,
    Tls,
    None,
}

impl SmtpSecurity {
    pub fn as_str(&self) -> &'static str {
        match self {
            SmtpSecurity::Starttls => "starttls",
            SmtpSecurity::Tls => "tls",
            SmtpSecurity::None => "none",
        }
    }

    pub fn default_port(&self) -> u16 {
        match self {
            SmtpSecurity::Starttls => 587,
            SmtpSecurity::Tls => 465,
            SmtpSecurity::None => 25,
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "starttls" => Some(SmtpSecurity::Starttls),
            "tls" => Some(SmtpSecurity::Tls),
            "none" => Some(SmtpSecurity::None),
            _ => None,
        }
    }
}

/// Who may receive a project's outbound mail (`NOITE_EMAIL_RECIPIENTS`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EmailRecipientsPolicy {
    #[default]
    Verified,
    Any,
}

impl EmailRecipientsPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            EmailRecipientsPolicy::Verified => "verified",
            EmailRecipientsPolicy::Any => "any",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "verified" => Some(EmailRecipientsPolicy::Verified),
            "any" => Some(EmailRecipientsPolicy::Any),
            _ => None,
        }
    }
}

/// Operator config for Noite's Void platform email and AI features (SPEC,
/// Void platform proxy). Email is off unless configured here, and AI is
/// enabled by `NOITE_AI_BASE_URL`. SMTP credentials stay in the runner
/// process; the AI base URL/key/alias map render into the proxy's own vars
/// only, never into app Worker vars.
#[derive(Clone, PartialEq, Eq)]
pub struct VoidProxyConfig {
    // Debug below redacts the SMTP password and AI upstream key.
    /// Sender domain every shared-domain `from` address is pinned to
    /// (`NOITE_EMAIL_DOMAIN` → `__VOID_EMAIL_DOMAIN`, proxy and app).
    pub email_domain: String,
    /// SMTP relay host (`NOITE_SMTP_HOST`); email is enabled iff set.
    pub smtp_host: String,
    /// Explicit relay port (`NOITE_SMTP_PORT`); unset leaves the security
    /// mode's default (587/465/25).
    pub smtp_port: Option<u16>,
    /// Relay transport security (`NOITE_SMTP_SECURITY`).
    pub smtp_security: SmtpSecurity,
    /// Relay username (`NOITE_SMTP_USERNAME`); absent disables AUTH.
    pub smtp_username: Option<String>,
    /// Relay password (`NOITE_SMTP_PASSWORD`).
    pub smtp_password: Option<String>,
    /// Recipient admission policy (`NOITE_EMAIL_RECIPIENTS`).
    pub email_recipients: EmailRecipientsPolicy,
    /// Monthly recipient-attempt allowance (`NOITE_EMAIL_MONTHLY_LIMIT`,
    /// default 200).
    pub email_monthly_limit: u32,
    /// Rolling 60-second recipient-attempt allowance
    /// (`NOITE_EMAIL_MINUTE_LIMIT`, default 10).
    pub email_minute_limit: u32,
    /// OpenAI-compatible upstream base URL (`NOITE_AI_BASE_URL`). Setting
    /// it enables AI for every app on this install; empty disables it.
    pub ai_base_url: String,
    /// Optional upstream bearer key (`NOITE_AI_API_KEY`). Rendered only into
    /// each fleet's proxy vars, never into app Worker vars.
    pub ai_api_key: String,
    /// Optional JSON alias map (`NOITE_AI_MODELS`): Void model name ->
    /// upstream model. Unmapped names pass through unchanged.
    pub ai_models: String,
}

impl std::fmt::Debug for VoidProxyConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VoidProxyConfig")
            .field("email_domain", &self.email_domain)
            .field("smtp_host", &self.smtp_host)
            .field("smtp_port", &self.smtp_port)
            .field("smtp_security", &self.smtp_security)
            .field("smtp_username", &self.smtp_username)
            .field(
                "smtp_password",
                &self.smtp_password.as_ref().map(|_| "<redacted>"),
            )
            .field("email_recipients", &self.email_recipients)
            .field("email_monthly_limit", &self.email_monthly_limit)
            .field("email_minute_limit", &self.email_minute_limit)
            .field("ai_base_url", &self.ai_base_url)
            .field(
                "ai_api_key",
                &(!self.ai_api_key.is_empty()).then_some("<redacted>"),
            )
            .field("ai_models", &self.ai_models)
            .finish()
    }
}

impl Default for VoidProxyConfig {
    fn default() -> Self {
        Self {
            email_domain: String::new(),
            smtp_host: String::new(),
            smtp_port: None,
            smtp_security: SmtpSecurity::Starttls,
            smtp_username: None,
            smtp_password: None,
            email_recipients: EmailRecipientsPolicy::Verified,
            email_monthly_limit: 200,
            email_minute_limit: 10,
            ai_base_url: String::new(),
            ai_api_key: String::new(),
            ai_models: String::new(),
        }
    }
}

impl VoidProxyConfig {
    /// Email is enabled when the SMTP relay host is configured (boot
    /// validation guarantees the shared sender domain is present too).
    pub fn email_enabled(&self) -> bool {
        !self.smtp_host.is_empty() && !self.email_domain.is_empty()
    }

    /// The effective SMTP port: explicit override or the security default.
    pub fn effective_smtp_port(&self) -> u16 {
        self.smtp_port
            .unwrap_or_else(|| self.smtp_security.default_port())
    }

    fn from_env(problems: &mut Vec<String>) -> Self {
        let smtp_security = match env::var("NOITE_SMTP_SECURITY") {
            Err(_) => SmtpSecurity::Starttls,
            Ok(v) if v.trim().is_empty() => SmtpSecurity::Starttls,
            Ok(v) => match SmtpSecurity::parse(&v) {
                Some(mode) => mode,
                None => {
                    problems.push(format!(
                        "NOITE_SMTP_SECURITY must be `starttls`, `tls` or `none`, got {:?}",
                        v.trim()
                    ));
                    SmtpSecurity::Starttls
                }
            },
        };
        let smtp_port = match env::var("NOITE_SMTP_PORT") {
            Err(_) => None,
            Ok(v) if v.trim().is_empty() => None,
            Ok(v) => match v.trim().parse::<u16>() {
                Ok(0) | Err(_) => {
                    problems.push(format!(
                        "NOITE_SMTP_PORT must be a port number (1-65535), got {:?}",
                        v.trim()
                    ));
                    None
                }
                Ok(port) => Some(port),
            },
        };
        let count = |var: &str, default: u32, problems: &mut Vec<String>| -> u32 {
            match env::var(var) {
                Err(_) => default,
                Ok(v) if v.trim().is_empty() => default,
                Ok(v) => match v.trim().parse::<u32>() {
                    Ok(n) => n,
                    Err(_) => {
                        problems.push(format!(
                            "{var} must be a non-negative whole number, got {:?}",
                            v.trim()
                        ));
                        default
                    }
                },
            }
        };
        let email_recipients = match env::var("NOITE_EMAIL_RECIPIENTS") {
            Err(_) => EmailRecipientsPolicy::Verified,
            Ok(v) if v.trim().is_empty() => EmailRecipientsPolicy::Verified,
            Ok(v) => match EmailRecipientsPolicy::parse(&v) {
                Some(policy) => policy,
                None => {
                    problems.push(format!(
                        "NOITE_EMAIL_RECIPIENTS must be `verified` or `any`, got {:?}",
                        v.trim()
                    ));
                    EmailRecipientsPolicy::Verified
                }
            },
        };
        let optional = |var: &str| -> Option<String> {
            env::var(var)
                .ok()
                .map(|v| {
                    if var == "NOITE_SMTP_PASSWORD" {
                        v
                    } else {
                        v.trim().to_string()
                    }
                })
                .filter(|v| !v.is_empty())
        };
        Self {
            email_domain: env::var("NOITE_EMAIL_DOMAIN")
                .map(|v| v.trim().to_string())
                .unwrap_or_default(),
            smtp_host: env::var("NOITE_SMTP_HOST")
                .map(|v| v.trim().to_string())
                .unwrap_or_default(),
            smtp_port,
            smtp_security,
            smtp_username: optional("NOITE_SMTP_USERNAME"),
            smtp_password: optional("NOITE_SMTP_PASSWORD"),
            email_recipients,
            email_monthly_limit: count("NOITE_EMAIL_MONTHLY_LIMIT", 200, problems),
            email_minute_limit: count("NOITE_EMAIL_MINUTE_LIMIT", 10, problems),
            ai_base_url: env::var("NOITE_AI_BASE_URL")
                .map(|v| v.trim().to_string())
                .unwrap_or_default(),
            ai_api_key: env::var("NOITE_AI_API_KEY")
                .map(|v| v.trim().to_string())
                .unwrap_or_default(),
            ai_models: env::var("NOITE_AI_MODELS")
                .map(|v| v.trim().to_string())
                .unwrap_or_default(),
        }
    }

    /// Whether AI is configured for this install (the base URL is set).
    pub fn ai_enabled(&self) -> bool {
        !self.ai_base_url.is_empty()
    }

    /// Boot validation for the proxy section, appended to `validate`'s
    /// problems: shapes first, then the cross-field rules that would
    /// otherwise fail only at send time. The runner itself sends mail, so a
    /// loopback SMTP sink with `none` security works in every tenancy; any
    /// remote relay in multi/cloud tenancy must still be publicly
    /// reachable (the previous SSRF/private-address policy).
    fn validate(&self, tenancy: Tenancy, problems: &mut Vec<String>) {
        if !self.email_domain.is_empty()
            && (self
                .email_domain
                .contains([' ', '\t', '\n', '\r', '@', '/'])
                || !self.email_domain.contains('.'))
        {
            problems.push(format!(
                "NOITE_EMAIL_DOMAIN must be a bare domain (e.g. `mail.example.com`), got {:?}",
                self.email_domain
            ));
        }
        if self.smtp_host.contains([' ', '\t', '\n', '\r', '/']) {
            problems.push(format!(
                "NOITE_SMTP_HOST must be a hostname or IP, got {:?}",
                self.smtp_host
            ));
        }
        for (var, value) in [
            ("NOITE_SMTP_USERNAME", self.smtp_username.as_deref()),
            ("NOITE_SMTP_PASSWORD", self.smtp_password.as_deref()),
        ] {
            if let Some(value) = value {
                if value.contains(['\r', '\n', '\0']) || value.len() > 512 {
                    problems.push(format!(
                        "{var} must be at most 512 characters with no control line breaks"
                    ));
                }
            }
        }
        if self.smtp_security == SmtpSecurity::None
            && !self.smtp_host.is_empty()
            && !is_loopback_host(&self.smtp_host)
        {
            problems.push(format!(
                "NOITE_SMTP_SECURITY=none is allowed only for loopback hosts (got {:?}); use `starttls` or `tls` for a remote relay",
                self.smtp_host
            ));
        }
        if !self.smtp_host.is_empty() && self.email_domain.is_empty() {
            problems.push(
                "NOITE_SMTP_HOST is set but NOITE_EMAIL_DOMAIN is empty (the platform sends from <slug>@<domain>)"
                    .into(),
            );
        }
        let smtp_refusal = if tenancy.enforces_isolation() && !self.smtp_host.is_empty() {
            if self.smtp_security == SmtpSecurity::None && is_loopback_host(&self.smtp_host) {
                None
            } else {
                proxy_egress_refusal(&self.smtp_host)
            }
        } else {
            None
        };
        if let Some(reason) = smtp_refusal {
            problems.push(format!(
                "NOITE_SMTP_HOST {:?} is unreachable in multi/cloud tenancy ({}; use a publicly reachable relay)",
                self.smtp_host, reason
            ));
        }
        if !self.ai_base_url.is_empty() {
            match reqwest::Url::parse(&self.ai_base_url) {
                Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => {
                    let host = url.host_str().unwrap_or("");
                    if url.scheme() == "http" && !is_loopback_host(host) {
                        problems.push(format!(
                            "NOITE_AI_BASE_URL uses a plaintext http endpoint; http is allowed only for loopback hosts (got {:?})",
                            self.ai_base_url
                        ));
                    }
                    let egress_refusal = if tenancy.enforces_isolation() {
                        proxy_egress_refusal(host).map(|reason| (host, reason))
                    } else {
                        None
                    };
                    if let Some((host, reason)) = egress_refusal {
                        problems.push(format!(
                            "NOITE_AI_BASE_URL host {:?} is unreachable from tenant fleets in multi/cloud tenancy ({}; fleet egress rejects loopback and private destinations, so use a publicly reachable endpoint)",
                            host, reason
                        ));
                    }
                }
                _ => problems.push(format!(
                    "NOITE_AI_BASE_URL must be an http(s) URL, got {:?}",
                    self.ai_base_url
                )),
            }
        }
        if !self.ai_models.is_empty() {
            match serde_json::from_str::<serde_json::Value>(&self.ai_models) {
                Ok(serde_json::Value::Object(map)) => {
                    for (model, target) in &map {
                        if target
                            .as_str()
                            .is_none_or(|upstream| upstream.trim().is_empty())
                        {
                            problems.push(format!(
                                "NOITE_AI_MODELS[{:?}] must map to a non-empty upstream model string",
                                model
                            ));
                        }
                    }
                }
                _ => problems.push(
                    "NOITE_AI_MODELS must be a JSON object mapping Void model names to upstream model names, e.g. `{\"@cf/meta/llama-3.3-70b-instruct-fp8-fast\":\"gpt-4o-mini\"}`"
                        .into(),
                ),
            }
        }
    }
}

/// Whether a base domain is the `localhost` family: bare `localhost` or any
/// `*.localhost` name. Browsers resolve every `*.localhost` host to loopback
/// and treat it as a secure context, so the dev stack runs on
/// `noite.localhost` (same registrable domain for the control UI and every
/// app/preview host — privacy browsers refuse a cross-site frame's IndexedDB
/// and service workers). Every dev-only shortcut keys on this, never on the
/// literal `localhost`, or a `*.localhost` dev install would be treated as a
/// real domain (TLS on the plaintext dev edge, refused dev secrets, multi
/// tenancy).
pub fn is_localhost_domain(domain: &str) -> bool {
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    domain == "localhost" || domain.ends_with(".localhost")
}

/// Whether a base domain is local/dev-only: the `localhost` family (see
/// [`is_localhost_domain`]), `*.local`, `*.test`, `*.internal`, or an IP
/// literal. Such an install never reports (a dev box, the e2e lane, or a LAN
/// name); an sslip.io install resolves to an IP but is a real public host, so
/// it does report.
/// Whether a URL host is loopback: an IP literal in `127/8` or `::1`, or
/// the `localhost` family. Plaintext AI endpoints are only ever allowed
/// here — a LAN name still crosses the wire in cleartext.
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_matches('.');
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    is_localhost_domain(host)
}

/// Whether an IPv4 literal sits in carrier-grade NAT space
/// (`100.64.0.0/10`, RFC 6598): no `is_*` API covers it, so match the
/// prefix (`100.64`–`100.127` in the second octet).
fn is_cgnat_v4(ip: &std::net::Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (octets[1] & 0xc0) == 0x40
}

/// Why a Void proxy upstream host (`NOITE_SMTP_HOST`, a `NOITE_AI_BASE_URL`
/// endpoint) can never answer from a tenant fleet
/// in multi tenancy: the fleet egress policy rejects fleet→loopback/private
/// destinations, so the boot refuses it instead of 502ing at send time.
/// Literal IPs classify by range (loopback, private including ULA,
/// link-local, CGNAT); names classify by obviously-local form only — boot
/// resolves nothing, so a name that merely points inside still fails at
/// send time.
fn proxy_egress_refusal(host: &str) -> Option<&'static str> {
    let host = host.trim().trim_matches('.');
    // A `:port` suffix is not part of the contract (the relay port is its
    // own var; endpoint URLs lose theirs in `url_host`), but classify the
    // host part anyway so `127.0.0.1:2525` still refuses. Only a single
    // colon strips, so IPv6 literals pass through untouched.
    let host = match host.split_once(':') {
        Some((bare, port))
            if !port.contains(':')
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            bare
        }
        _ => host,
    };
    let bare = host.trim_matches(['[', ']']);
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        return match ip {
            ip if ip.is_unspecified() => Some("unspecified address"),
            std::net::IpAddr::V4(v4) if v4.is_loopback() => Some("loopback address"),
            std::net::IpAddr::V4(v4) if v4.is_private() => Some("private address"),
            std::net::IpAddr::V4(v4) if v4.is_link_local() => Some("link-local address"),
            std::net::IpAddr::V4(v4) if is_cgnat_v4(&v4) => Some("CGNAT address"),
            std::net::IpAddr::V6(v6) if v6.is_loopback() => Some("loopback address"),
            std::net::IpAddr::V6(v6) if v6.is_unique_local() => Some("private ULA address"),
            std::net::IpAddr::V6(v6) if v6.is_unicast_link_local() => Some("link-local address"),
            std::net::IpAddr::V6(v6)
                if v6.to_ipv4_mapped().is_some_and(|m| {
                    m.is_loopback() || m.is_private() || m.is_link_local() || is_cgnat_v4(&m)
                }) =>
            {
                Some("private IPv4-mapped address")
            }
            _ => None,
        };
    }
    let lower = host.to_ascii_lowercase();
    if is_localhost_domain(&lower) {
        Some("loopback name")
    } else if lower.ends_with(".local") || lower.ends_with(".internal") {
        Some("local-only DNS name")
    } else if !lower.contains('.') {
        Some("single-label name")
    } else {
        None
    }
}

pub fn is_local_domain(domain: &str) -> bool {
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if domain.is_empty() {
        return false;
    }
    if domain.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    is_localhost_domain(&domain)
        || domain.ends_with(".local")
        || domain.ends_with(".test")
        || domain.ends_with(".internal")
}

/// First uid of the reserved per-app build range. The range must not overlap
/// the fleet uid (10020) or a system user, and is baked into the image's
/// `/etc/passwd` (docker/Dockerfile) because Node's `os.userInfo()` throws
/// for a uid with no passwd entry.
pub const BUILD_UID_BASE: u32 = 10030;
/// First uid of the reserved per-project range for cloud tenancy (stack
/// spec §4.4). One uid per project covers its fleets AND its builds — the
/// shared fleet uid plus cgroup attribution is not enough against hostile
/// tenants. Must not overlap the build range or a system user; unlike the
/// baked build range it is operator-configured, so `host::cloud_uids`
/// materializes it into `/etc/passwd`/`/etc/group` at boot (Node's
/// `os.userInfo()` throws for a uid with no passwd entry).
pub const APP_UID_BASE: u32 = 200_000;
/// Projects covered by the cloud uid range (one uid per project).
pub const APP_UID_RANGE: u32 = 1024;
/// Lowest cloud project uid: system and container users live below.
pub const APP_UID_MIN: u32 = 100_000;
/// Cloud project uids stay below this: container runtimes hand out subuids
/// from 600000 up. Boot also refuses to materialize an end past it.
pub const APP_UID_MAX_END: u32 = 600_000;
/// Apps covered by the build uid range (one uid per app).
pub const BUILD_UID_RANGE: u32 = 1024;

/// The runner's own API, as Caddy reaches it for `api.` and `git.`.
pub const API_UPSTREAM: &str = "127.0.0.1:8080";
/// The bundled RustFS store's dev credentials (`docker/compose.yaml`,
/// `.env.example`). `validate` refuses them on a non-localhost domain.
const DEV_S3_ACCESS_KEY: &str = "noiteaccess";
const DEV_S3_SECRET_KEY: &str = "noitesecretnoitesecretnoite12";

/// Cloudflare's published edge ranges (cloudflare.com/ips-v4 and ips-v6),
/// what `NOITE_TRUSTED_PROXIES=cloudflare` expands to. They change rarely;
/// an out-of-date list only means a request from a new range is keyed on the
/// proxy's address instead of the visitor's.
pub const CLOUDFLARE_RANGES: &[&str] = &[
    "173.245.48.0/20",
    "103.21.244.0/22",
    "103.22.200.0/22",
    "103.31.4.0/22",
    "141.101.64.0/18",
    "108.162.192.0/18",
    "190.93.240.0/20",
    "188.114.96.0/20",
    "197.234.240.0/22",
    "198.41.128.0/17",
    "162.158.0.0/15",
    "104.16.0.0/13",
    "104.24.0.0/14",
    "172.64.0.0/13",
    "131.0.72.0/22",
    "2400:cb00::/32",
    "2606:4700::/32",
    "2803:f800::/32",
    "2405:b500::/32",
    "2405:8100::/32",
    "2a06:98c0::/29",
    "2c0f:f248::/32",
];

/// Proxies in front of the edge whose forwarded client address Caddy
/// believes (`NOITE_TRUSTED_PROXIES`): `cloudflare`, Caddy's
/// `private_ranges`, or IPs/CIDRs, separated by commas or spaces.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustedProxies {
    /// Cloudflare's ranges are in `ranges`; the client address then comes
    /// from `CF-Connecting-IP` first.
    pub cloudflare: bool,
    /// Caddy `trusted_proxies static` arguments (CIDRs, IPs, `private_ranges`).
    pub ranges: Vec<String>,
}

impl TrustedProxies {
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Whether the direct peer is a proxy whose forwarded client address the
    /// edge believes: an exact entry, a CIDR containing it, or
    /// `private_ranges` covering a private/loopback/link-local peer. The
    /// runner only believes `X-Forwarded-For` (and `CF-Connecting-IP` when
    /// the `cloudflare` preset is on) from such a peer; anyone else is keyed
    /// by the peer address itself, so a spoofed header cannot pose as
    /// another client.
    pub fn trusts(&self, peer: std::net::IpAddr) -> bool {
        self.ranges
            .iter()
            .any(|range| proxy_range_covers(range, peer))
    }
}

/// One `NOITE_TRUSTED_PROXIES` entry against a peer address. No `ipnet`
/// dependency: exact matches compare directly, CIDRs mask the address bits
/// by hand, and `private_ranges` mirrors Caddy's own set.
fn proxy_range_covers(range: &str, peer: std::net::IpAddr) -> bool {
    if range == "private_ranges" {
        return match peer {
            std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local()
            }
        };
    }
    let (net, prefix) = match range.split_once('/') {
        Some((net, prefix)) => (net, prefix.parse::<u32>().ok()),
        None => (range, None),
    };
    let Ok(net) = net.parse::<std::net::IpAddr>() else {
        return false;
    };
    let Some(prefix) = prefix else {
        return net == peer;
    };
    fn bits(ip: &std::net::IpAddr) -> Option<(u128, u32)> {
        match ip {
            std::net::IpAddr::V4(v4) => Some((u128::from(u32::from(*v4)), 32)),
            std::net::IpAddr::V6(v6) => Some((u128::from_be_bytes(v6.octets()), 128)),
        }
    }
    let (net_bits, max) = match bits(&net) {
        Some(b) => b,
        None => return false,
    };
    let (peer_bits, peer_max) = match bits(&peer) {
        Some(b) => b,
        None => return false,
    };
    if max != peer_max || prefix > max {
        return false;
    }
    let shift = max - prefix;
    (net_bits >> shift) == (peer_bits >> shift)
}

/// An IP or CIDR as Caddy's `trusted_proxies static` accepts it.
fn cidr_ok(raw: &str) -> bool {
    let (ip, prefix) = match raw.split_once('/') {
        Some((ip, prefix)) => (ip, Some(prefix)),
        None => (raw, None),
    };
    let Ok(ip) = ip.parse::<std::net::IpAddr>() else {
        return false;
    };
    let max = if ip.is_ipv4() { 32 } else { 128 };
    prefix.is_none_or(|p| p.parse::<u8>().is_ok_and(|p| p <= max))
}

/// Parse `NOITE_TRUSTED_PROXIES`; unknown tokens come back as errors.
fn parse_trusted_proxies(raw: &str) -> (TrustedProxies, Vec<String>) {
    let mut out = TrustedProxies::default();
    let mut bad = Vec::new();
    for token in raw
        .split([',', ' ', '\t', '\n'])
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        match token.to_ascii_lowercase().as_str() {
            "cloudflare" => {
                if !out.cloudflare {
                    out.cloudflare = true;
                    out.ranges
                        .extend(CLOUDFLARE_RANGES.iter().map(|r| (*r).to_string()));
                }
            }
            "private_ranges" => out.ranges.push("private_ranges".into()),
            _ if cidr_ok(token) => out.ranges.push(token.to_string()),
            _ => bad.push(token.to_string()),
        }
    }
    out.ranges.dedup();
    (out, bad)
}

/// Edge protection (SPEC, Edge limits): Caddy's per-client and per-app
/// request limits, the proxies whose client address the edge believes, and
/// the host-wide bound on apps cold-starting at once. Every rate is requests per minute; 0 turns
/// that limit off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeLimits {
    /// Per client IP, per site: control, API, the fallback page, and each app
    /// (all of an app's hostnames share one budget). `NOITE_EDGE_RPM`.
    pub client_rpm: u32,
    /// Per client IP on `git.` (`NOITE_EDGE_GIT_RPM`): a clone or push is a
    /// handful of requests, so this is far tighter than `client_rpm`.
    pub git_rpm: u32,
    /// Per client IP on the API host's deploy upload path
    /// (`NOITE_EDGE_UPLOAD_RPM`): PUT `/void-upload/*` requests spend this
    /// deploy-sized budget instead of `client_rpm`, so a deploy's asset
    /// burst never exhausts the API's own per-client budget.
    pub upload_rpm: u32,
    /// Per app, across every client (`NOITE_EDGE_APP_RPM`): the ceiling that
    /// stops a flood from many addresses taking the host's CPU from the other
    /// apps. Off by default; an app can set its own in Settings.
    pub app_rpm: u32,
    pub trusted_proxies: TrustedProxies,
    /// Apps allowed to cold-start at once when requests wake them
    /// (`RUNNER_WAKE_CONCURRENCY`); later wakes queue inside the wake budget.
    pub wake_concurrency: u32,
}

impl Default for EdgeLimits {
    fn default() -> Self {
        Self {
            client_rpm: 1800,
            git_rpm: 120,
            upload_rpm: 12000,
            app_rpm: 0,
            trusted_proxies: TrustedProxies::default(),
            wake_concurrency: 4,
        }
    }
}

impl EdgeLimits {
    fn from_env(problems: &mut Vec<String>) -> anyhow::Result<Self> {
        let d = Self::default();
        let (trusted_proxies, bad) =
            parse_trusted_proxies(&env::var("NOITE_TRUSTED_PROXIES").unwrap_or_default());
        if !bad.is_empty() {
            anyhow::bail!(
                "NOITE_TRUSTED_PROXIES: {} not an IP, a CIDR, `cloudflare` or `private_ranges`",
                bad.join(", ")
            );
        }
        Ok(Self {
            client_rpm: env_num(
                "NOITE_EDGE_RPM",
                d.client_rpm,
                "a non-negative integer",
                problems,
            ),
            git_rpm: env_num(
                "NOITE_EDGE_GIT_RPM",
                d.git_rpm,
                "a non-negative integer",
                problems,
            ),
            upload_rpm: env_num(
                "NOITE_EDGE_UPLOAD_RPM",
                d.upload_rpm,
                "a non-negative integer",
                problems,
            ),
            app_rpm: env_num(
                "NOITE_EDGE_APP_RPM",
                d.app_rpm,
                "a non-negative integer",
                problems,
            ),
            trusted_proxies,
            wake_concurrency: env_num(
                "RUNNER_WAKE_CONCURRENCY",
                d.wake_concurrency,
                "a non-negative integer",
                problems,
            )
            .max(1),
        })
    }
}

fn parse_fleet_ports(problems: &mut Vec<String>) -> (u16, u16) {
    const DEFAULT: (u16, u16) = (20000, 29999);
    let raw = match env::var("NOITE_FLEET_PORTS") {
        Err(_) => return DEFAULT,
        Ok(v) if v.trim().is_empty() => return DEFAULT,
        Ok(v) => v,
    };
    let trimmed = raw.trim();
    let parsed = trimmed.split_once('-').and_then(|(a, b)| {
        let (Ok(lo), Ok(hi)) = (a.trim().parse::<u16>(), b.trim().parse::<u16>()) else {
            return None;
        };
        (lo != 0 && hi > lo).then_some((lo, hi))
    });
    match parsed {
        Some(ports) => ports,
        None => {
            problems.push(format!(
                "NOITE_FLEET_PORTS must be `<min>-<max>` (e.g. `20000-29999`), got {trimmed:?}"
            ));
            DEFAULT
        }
    }
}

/// Default per-fleet `cpu.max` (`quota period`): half a core, the Outer
/// `OUTER_FLEET_CPU_MAX` default.
pub const FLEET_CPU_MAX_DEFAULT: &str = "50000 100000";

/// Split a validated `cpu.max` value (`<quota> <period>` or `max <period>`).
/// `None` on anything else (only a hand-built Config can hold that).
fn cpu_max_parts(raw: &str) -> Option<(Option<u64>, u64)> {
    match raw.split_whitespace().collect::<Vec<_>>().as_slice() {
        [quota, period] => {
            let period = period.parse::<u64>().ok().filter(|p| *p > 0)?;
            if *quota == "max" {
                Some((None, period))
            } else {
                let quota = quota.parse::<u64>().ok().filter(|q| *q > 0)?;
                Some((Some(quota), period))
            }
        }
        _ => None,
    }
}

/// Parse a cgroup v2 `"quota period"` CPU ceiling (`RUNNER_FLEET_CPU_MAX`):
/// two positive integers, or `max <period>` for uncapped quota. Unset or
/// blank is the default; a malformed value is a boot problem yielding the
/// default, so one bad knob cannot uncap every fleet silently.
fn parse_cpu_max(key: &str, default: &str, problems: &mut Vec<String>) -> String {
    let raw = match env::var(key) {
        Err(_) => return default.to_string(),
        Ok(v) if v.trim().is_empty() => return default.to_string(),
        Ok(v) => v,
    };
    let valid = match raw.split_whitespace().collect::<Vec<_>>().as_slice() {
        [quota, period] => {
            (quota == &"max" || quota.parse::<u64>().is_ok_and(|q| q > 0))
                && period.parse::<u64>().is_ok_and(|p| p > 0)
        }
        _ => false,
    };
    if !valid {
        problems.push(format!(
            "{key} must be `<quota> <period>` (cgroup v2 cpu.max, e.g. `50000 100000`), got {:?}",
            raw.trim()
        ));
        return default.to_string();
    }
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Canonical origin of the operator transfer destination endpoint.
///
/// The endpoint is an identity, not a base path: S3 keys already carry the
/// bucket and the operator prefix, so a non-root path (or a query,
/// fragment or userinfo) would make the request spelling and the stored
/// identity disagree. Scheme/host case and a trailing slash are cosmetic and
/// normalize away. The returned string is the only endpoint used for I/O,
/// destination locks, receipts and the idempotency hash.
pub(crate) fn canonical_transfer_endpoint(raw: &str) -> Result<String, &'static str> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| "is not a URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("must be http(s)");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "must not carry userinfo; use NOITE_TRANSFER_DEST_ACCESS_KEY_ID/SECRET_ACCESS_KEY",
        );
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err("must be an origin (no path, query or fragment)");
    }
    let host = url.host_str().ok_or("must name a host")?;
    let mut endpoint = format!("{}://{}", url.scheme(), host.to_ascii_lowercase());
    if let Some(port) = url.port() {
        endpoint.push(':');
        endpoint.push_str(&port.to_string());
    }
    Ok(endpoint)
}

/// Operator transfer destination (`NOITE_TRANSFER_DEST_*`, stack spec §7):
/// `Some` only when endpoint and both key halves are set, with the endpoint
/// canonicalized to an origin. Blank disables export; a partial set refuses
/// the boot rather than half-configuring a write path with credentials.
fn parse_transfer_destination(problems: &mut Vec<String>) -> Option<TransferDestination> {
    let present = |key: &str| env::var(key).ok().filter(|v| !v.trim().is_empty());
    let endpoint = present("NOITE_TRANSFER_DEST_ENDPOINT");
    let access_key_id = present("NOITE_TRANSFER_DEST_ACCESS_KEY_ID");
    let secret_access_key = present("NOITE_TRANSFER_DEST_SECRET_ACCESS_KEY");
    let session_token = present("NOITE_TRANSFER_DEST_SESSION_TOKEN");
    match (&endpoint, &access_key_id, &secret_access_key) {
        (None, None, None) => {
            if session_token.is_some() {
                problems.push(
                    "NOITE_TRANSFER_DEST_SESSION_TOKEN is set but \
                     NOITE_TRANSFER_DEST_ENDPOINT/ACCESS_KEY_ID/SECRET_ACCESS_KEY are not"
                        .into(),
                );
            }
            None
        }
        (Some(endpoint), Some(access_key_id), Some(secret_access_key)) => {
            let endpoint = match canonical_transfer_endpoint(endpoint) {
                Ok(endpoint) => endpoint,
                Err(detail) => {
                    problems.push(format!("NOITE_TRANSFER_DEST_ENDPOINT {detail}"));
                    return None;
                }
            };
            let region = present("NOITE_TRANSFER_DEST_REGION")
                .or_else(|| env::var("AWS_REGION").ok().filter(|v| !v.trim().is_empty()))
                .unwrap_or_else(|| "us-east-1".into());
            Some(TransferDestination {
                endpoint,
                access_key_id: access_key_id.clone(),
                secret_access_key: secret_access_key.clone(),
                session_token,
                region,
            })
        }
        _ => {
            problems.push(
                "NOITE_TRANSFER_DEST_ENDPOINT, NOITE_TRANSFER_DEST_ACCESS_KEY_ID and \
                 NOITE_TRANSFER_DEST_SECRET_ACCESS_KEY must all be set or all be empty"
                    .into(),
            );
            None
        }
    }
}

/// Dedicated D1 verification scratch store (`NOITE_TRANSFER_SCRATCH_*`).
/// Endpoint, bucket, prefix and both key halves must be set together; a
/// partial set refuses the boot. The credential must not be the runner's
/// fleet root key, and the store must be a dedicated bucket when it shares
/// the fleet endpoint (the verifier deletes its own prefix and must never
/// share the fleet bucket).
fn parse_transfer_scratch(problems: &mut Vec<String>) -> Option<TransferScratch> {
    let present = |key: &str| env::var(key).ok().filter(|v| !v.trim().is_empty());
    let endpoint = present("NOITE_TRANSFER_SCRATCH_ENDPOINT");
    let bucket = present("NOITE_TRANSFER_SCRATCH_BUCKET");
    let prefix = present("NOITE_TRANSFER_SCRATCH_PREFIX");
    let any = endpoint.is_some() || bucket.is_some() || prefix.is_some();
    if !any {
        return None;
    }
    let (Some(endpoint), Some(bucket), Some(prefix)) = (endpoint, bucket, prefix) else {
        problems.push(
            "NOITE_TRANSFER_SCRATCH_ENDPOINT, _BUCKET and _PREFIX must all be set or all be empty"
                .into(),
        );
        return None;
    };
    let endpoint = match canonical_transfer_endpoint(&endpoint) {
        Ok(endpoint) => endpoint,
        Err(detail) => {
            problems.push(format!("NOITE_TRANSFER_SCRATCH_ENDPOINT {detail}"));
            return None;
        }
    };
    let bucket = bucket.trim().to_string();
    if bucket.is_empty()
        || bucket.len() > 255
        || bucket.contains('/')
        || bucket.chars().any(char::is_control)
    {
        problems.push(
            "NOITE_TRANSFER_SCRATCH_BUCKET must be a bounded bucket name (no `/` or controls)"
                .into(),
        );
        return None;
    }
    let prefix = prefix.trim().trim_end_matches('/').to_string();
    let prefix_ok = !prefix.is_empty()
        && prefix.len() <= 512
        && !prefix.starts_with('/')
        && !prefix.contains("//")
        && !prefix
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\' || c == '?' || c == '#')
        && prefix
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..");
    if !prefix_ok {
        problems
            .push("NOITE_TRANSFER_SCRATCH_PREFIX must be a non-empty, path-safe key prefix".into());
        return None;
    }
    let region = present("NOITE_TRANSFER_SCRATCH_REGION")
        .or_else(|| env::var("AWS_REGION").ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "us-east-1".into());
    Some(TransferScratch {
        endpoint,
        bucket,
        prefix,
        region,
    })
}

/// Parse one `NOITE_TRANSFER_SOURCE_HOSTS` entry (`host` or `host:port`).
/// A URL, userinfo, path, query or fragment is refused: this list names a
/// destination, not a request spelling.
pub(crate) fn parse_transfer_source_host(raw: &str) -> Result<TransferSourceHost, &'static str> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("is empty");
    }
    if raw.contains("://") {
        return Err("must be `host[:port]`, not a URL");
    }
    let url = reqwest::Url::parse(&format!("http://{raw}")).map_err(|_| "is not `host[:port]`")?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("must be `host[:port]` with no userinfo, path, query or fragment");
    }
    let host = url.host_str().ok_or("names no host")?;
    Ok(TransferSourceHost {
        host: host.to_ascii_lowercase(),
        port: url.port(),
    })
}

/// Extra allowlisted import source hosts (`NOITE_TRANSFER_SOURCE_HOSTS`,
/// comma/whitespace separated). A malformed entry is a boot problem: an
/// allowlist the operator mis-typed must not silently mean something else.
fn parse_transfer_source_hosts(problems: &mut Vec<String>) -> Vec<TransferSourceHost> {
    let Ok(raw) = env::var("NOITE_TRANSFER_SOURCE_HOSTS") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in raw
        .split(|character: char| character == ',' || character.is_whitespace())
        .filter(|entry| !entry.is_empty())
    {
        match parse_transfer_source_host(entry) {
            Ok(host) => {
                if !out.contains(&host) {
                    out.push(host);
                }
            }
            Err(detail) => problems.push(format!(
                "NOITE_TRANSFER_SOURCE_HOSTS entry {entry:?} {detail}"
            )),
        }
    }
    out
}

/// A positive `u64` knob with a hard ceiling. An unset/blank value is the
/// default; a malformed, zero or over-ceiling value is a boot problem (the
/// boot is refused with every problem at once), so a mis-typed bound can
/// never weaken a safety limit.
fn env_u64_bounded(
    key: &str,
    default: u64,
    max: u64,
    what: &str,
    problems: &mut Vec<String>,
) -> u64 {
    let raw = match env::var(key) {
        Err(_) => return default,
        Ok(value) if value.trim().is_empty() => return default,
        Ok(value) => value,
    };
    match raw.trim().parse::<u64>() {
        Ok(value) if value > 0 && value <= max => value,
        Ok(value) if value > max => {
            problems.push(format!("{key}={value} exceeds {what} ({max})"));
            default
        }
        _ => {
            problems.push(format!(
                "{key}={raw:?} must be a positive integer ({what}); using {default}"
            ));
            default
        }
    }
}

fn parse_transfer_import_limits(problems: &mut Vec<String>) -> TransferImportLimits {
    TransferImportLimits {
        max_objects: env_u64_bounded(
            "NOITE_TRANSFER_IMPORT_MAX_OBJECTS",
            TRANSFER_IMPORT_MAX_OBJECTS_DEFAULT,
            TRANSFER_IMPORT_MAX_OBJECTS_CEILING,
            "the artifact verifier's object ceiling",
            problems,
        ),
        max_bytes: env_u64_bounded(
            "NOITE_TRANSFER_IMPORT_MAX_BYTES",
            TRANSFER_IMPORT_MAX_BYTES_DEFAULT,
            TRANSFER_IMPORT_MAX_BYTES_CEILING,
            "the artifact verifier's byte ceiling",
            problems,
        ),
        deadline_secs: env_u64_bounded(
            "NOITE_TRANSFER_IMPORT_DEADLINE_SECS",
            TRANSFER_IMPORT_DEADLINE_SECS_DEFAULT,
            TRANSFER_IMPORT_DEADLINE_SECS_MAX,
            "the stale-claim lease (3300 s)",
            problems,
        ),
    }
}

/// Origin host and effective port of an http(s) endpoint, lowercased. Used by
/// the import allowlist and its DNS pinning.
pub(crate) fn endpoint_host_port(endpoint: &str) -> Option<(String, u16)> {
    let url = reqwest::Url::parse(endpoint.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    Some((
        url.host_str()?.to_ascii_lowercase(),
        url.port_or_known_default()?,
    ))
}

/// Whether an import may dial `host:port`. The runner's own configured store
/// endpoints are always allowed (prod's source is its rustfs); the operator
/// allowlist adds more. A bare `host` entry allows any port.
pub(crate) fn transfer_source_host_allowed(config: &Config, host: &str, port: u16) -> bool {
    let host = host.to_ascii_lowercase();
    let entry_matches = |entry: &TransferSourceHost| {
        entry.host.eq_ignore_ascii_case(&host) && entry.port.is_none_or(|allowed| allowed == port)
    };
    if config.transfer_source_hosts.iter().any(entry_matches) {
        return true;
    }
    let mut configured: Vec<&str> = vec![
        config.s3_endpoint.as_str(),
        config.s3_endpoint_as_configured.as_str(),
        config.s3_public_endpoint.as_str(),
    ];
    if let Some(destination) = &config.transfer_destination {
        configured.push(destination.endpoint.as_str());
    }
    configured
        .into_iter()
        .any(|endpoint| endpoint_host_port(endpoint).is_some_and(|(h, p)| h == host && p == port))
}

/// Whether `host:port` is one of the runner's own configured store
/// endpoints. Those may resolve to loopback/private/link-local addresses
/// (the bundled rustfs does); an allowlisted hostname elsewhere may not
/// resolve to loopback/link-local/metadata unless it is an IP literal.
pub(crate) fn transfer_source_is_configured(config: &Config, host: &str, port: u16) -> bool {
    let host = host.to_ascii_lowercase();
    let mut configured: Vec<&str> = vec![
        config.s3_endpoint.as_str(),
        config.s3_endpoint_as_configured.as_str(),
        config.s3_public_endpoint.as_str(),
    ];
    if let Some(destination) = &config.transfer_destination {
        configured.push(destination.endpoint.as_str());
    }
    configured
        .into_iter()
        .any(|endpoint| endpoint_host_port(endpoint).is_some_and(|(h, p)| h == host && p == port))
}

/// Cloudflare R2 temporary-credentials inputs (`NOITE_R2_*`): `Some` only
/// when the account id and API token are both set (the parent key defaults
/// to the runner's own S3 access key). One-sided configuration is a boot
/// problem, not a silent half: a fleet must never run on a grant minted by
/// a key the operator did not mean. Mirrors Outer's `OUTER_R2_*` bounds
/// (TTL 3600..=604800, refresh at TTL minus a day, at least half the TTL).
fn parse_r2_temp_config(
    setting: ProviderSetting,
    s3_endpoint: &str,
    s3_bucket: &str,
    problems: &mut Vec<String>,
) -> Option<R2TempConfig> {
    let present = |key: &str| env::var(key).ok().filter(|v| !v.trim().is_empty());
    let account_id = present("NOITE_R2_ACCOUNT_ID");
    let api_token = present("NOITE_R2_API_TOKEN");
    match (setting, account_id, api_token) {
        (ProviderSetting::R2, None, _) | (ProviderSetting::R2, _, None) => {
            problems.push(
                "NOITE_CREDENTIAL_PROVIDER=r2 needs NOITE_R2_ACCOUNT_ID and \
                NOITE_R2_API_TOKEN both set (got one of two)"
                    .to_string(),
            );
            None
        }
        (_, None, None) => None,
        (_, None, _) | (_, _, None) => {
            problems.push(
                "NOITE_R2_ACCOUNT_ID and NOITE_R2_API_TOKEN must both be set or \
                both be empty (got one of two)"
                    .to_string(),
            );
            None
        }
        (_, Some(account_id), Some(api_token)) => {
            let ttl_secs: u64 = env_num("NOITE_R2_CREDENTIAL_TTL_S", 604_800, "seconds", problems);
            if !(3600..=604_800).contains(&ttl_secs) {
                problems.push(format!(
                    "NOITE_R2_CREDENTIAL_TTL_S={ttl_secs} must be between 3600 and 604800 \
                    (Cloudflare caps temporary-credential TTL at 7 days)"
                ));
            }
            let ttl = std::time::Duration::from_secs(ttl_secs.clamp(3600, 604_800));
            Some(R2TempConfig {
                api_base: env_or(&["NOITE_R2_API_BASE"], R2_DEFAULT_API_BASE),
                account_id,
                api_token,
                bucket: s3_bucket.to_string(),
                jurisdiction: r2_jurisdiction(s3_endpoint),
                parent_access_key_id: present("NOITE_R2_PARENT_ACCESS_KEY_ID").unwrap_or_else(
                    || {
                        env::var("AWS_ACCESS_KEY_ID")
                            .or_else(|_| env::var("RUSTFS_ACCESS_KEY"))
                            .unwrap_or_else(|_| DEV_S3_ACCESS_KEY.into())
                    },
                ),
                ttl,
                refresh_after: R2TempMinter::refresh_after(ttl),
            })
        }
    }
}

/// Instance policy for Farol project sandboxes (stack spec §8.2): quotas and
/// reclamation for the opt-in container workspaces in `host::sandbox_mgr`.
/// Disabled by default (`NOITE_FAROL_SANDBOX_ENABLE`): opening a workspace
/// additionally needs the project's opt-in row and an explicit
/// `project:sandbox` grant. Unrelated to the Void in-fleet `getSandbox()`
/// plane (`void_sandbox_*` on [`Config`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FarolSandboxPolicy {
    /// Instance kill-switch. `false` (the default) refuses every open, exec,
    /// port grant, and file operation even for opted-in projects.
    pub enabled: bool,
    /// Live sandboxes one project may hold at once.
    pub max_per_project: u32,
    /// Live sandboxes the whole install may hold at once.
    pub max_total: u32,
    /// Seconds without exec/port/file activity before a live sandbox is
    /// reclaimed.
    pub idle_timeout_s: u64,
    /// Default lifetime of one sandbox since open; the open call may ask
    /// for less, never more than `max_lifetime_s`.
    pub ttl_s: u64,
    /// Absolute ceiling for any sandbox lifetime since open.
    pub max_lifetime_s: u64,
    /// Digest-pinned images a sandbox may start from
    /// (`name@sha256:<64 hex>`). Empty allows nothing: fail-closed.
    pub allowed_images: Vec<String>,
}

impl Default for FarolSandboxPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            max_per_project: 2,
            max_total: 4,
            idle_timeout_s: 1800,
            ttl_s: 86_400,
            max_lifetime_s: 604_800,
            allowed_images: Vec::new(),
        }
    }
}

impl FarolSandboxPolicy {
    /// `true` when `image` is digest-pinned (`name@sha256:<64 hex>`) and on
    /// the allowlist. An empty allowlist allows nothing.
    pub fn image_allowed(&self, image: &str) -> bool {
        let image = image.trim();
        match image.split_once("@sha256:") {
            Some((_, digest)) => {
                digest.len() == 64
                    && digest.bytes().all(|b| b.is_ascii_hexdigit())
                    && self.allowed_images.iter().any(|a| a.trim() == image)
            }
            None => false,
        }
    }

    fn from_env(problems: &mut Vec<String>) -> Self {
        let mut policy = Self::default();
        policy.enabled = env_flag("NOITE_FAROL_SANDBOX_ENABLE", problems);
        policy.max_per_project = env_num(
            "NOITE_FAROL_SANDBOX_MAX_PER_PROJECT",
            policy.max_per_project,
            "a non-negative integer",
            problems,
        );
        policy.max_total = env_num(
            "NOITE_FAROL_SANDBOX_MAX_TOTAL",
            policy.max_total,
            "a non-negative integer",
            problems,
        );
        policy.idle_timeout_s = env_num(
            "NOITE_FAROL_SANDBOX_IDLE_S",
            policy.idle_timeout_s,
            "a non-negative integer",
            problems,
        );
        policy.ttl_s = env_num(
            "NOITE_FAROL_SANDBOX_TTL_S",
            policy.ttl_s,
            "a non-negative integer",
            problems,
        );
        policy.max_lifetime_s = env_num(
            "NOITE_FAROL_SANDBOX_MAX_LIFETIME_S",
            policy.max_lifetime_s,
            "a non-negative integer",
            problems,
        );
        let raw = env::var("NOITE_FAROL_SANDBOX_IMAGES").unwrap_or_default();
        for image in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            match image.split_once("@sha256:") {
                Some((_, digest))
                    if digest.len() == 64
                        && digest.bytes().all(|b| b.is_ascii_hexdigit()) =>
                {
                    policy.allowed_images.push(image.to_string());
                }
                _ => problems.push(format!(
                    "NOITE_FAROL_SANDBOX_IMAGES entries must be `name@sha256:<64 hex>`, got {image:?}"
                )),
            }
        }
        policy
    }
}

/// Out-of-band credentials for the operator transfer destination (stack
/// spec §7). The destination endpoint, bucket, and prefix travel in the
/// request, but the endpoint is bound to this configured origin: a caller
/// can never point the runner's store credentials at a host the operator
/// did not configure. Keys never appear in the request, the manifest, the
/// audit trail, or a `Debug` rendering.
#[derive(Clone)]
pub struct TransferDestination {
    /// Normalized endpoint origin (no userinfo, no trailing slash).
    pub endpoint: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    pub region: String,
}

impl std::fmt::Debug for TransferDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferDestination")
            .field("endpoint", &self.endpoint)
            .field("access_key_id", &"[redacted]")
            .field("secret_access_key", &"[redacted]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[redacted]"),
            )
            .field("region", &self.region)
            .finish()
    }
}

/// Dedicated object-store grant for detached D1 verification during an
/// operator import (`NOITE_TRANSFER_SCRATCH_*`). Kept wholly out of the
/// import request and manifest: the operator names the bucket, base prefix
/// and a prefix-scoped credential, and the runner proves the bucket has no
/// version history before writing anything. `None` means an import of a
/// materialized D1 database refuses; a declared-but-never-materialized
/// database needs no scratch store at all.
#[derive(Clone)]
pub struct TransferScratch {
    /// Normalized endpoint origin (no userinfo, no trailing slash). Must be
    /// the configured scoped provider's endpoint; the runner's control keys
    /// sign the versioning probe and mint the child key there.
    pub endpoint: String,
    pub bucket: String,
    /// Base prefix the verifier appends `d1-verify/<operation-id>` to.
    pub prefix: String,
    pub region: String,
}

impl std::fmt::Debug for TransferScratch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferScratch")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("region", &self.region)
            .finish()
    }
}

/// One operator-supplied import source host (`NOITE_TRANSFER_SOURCE_HOSTS`):
/// a bare `host` (any port) or `host:port`. The runner's own configured store
/// endpoints are always allowed; this list adds more, e.g. the source
/// runner's artifact store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferSourceHost {
    pub host: String,
    /// `None` allows any port for this host.
    pub port: Option<u16>,
}

/// Bounds for one operator transfer import. The defaults are conservative
/// (one project move, not an unbounded mirror): 100k objects, 100 GiB and
/// 30 minutes. The deadline is capped below the one-hour stale-claim lease so
/// a live import is never reclaimed by a retry.
#[derive(Clone, Copy, Debug)]
pub struct TransferImportLimits {
    pub max_objects: u64,
    pub max_bytes: u64,
    pub deadline_secs: u64,
}

impl Default for TransferImportLimits {
    fn default() -> Self {
        Self {
            max_objects: TRANSFER_IMPORT_MAX_OBJECTS_DEFAULT,
            max_bytes: TRANSFER_IMPORT_MAX_BYTES_DEFAULT,
            deadline_secs: TRANSFER_IMPORT_DEADLINE_SECS_DEFAULT,
        }
    }
}

pub const TRANSFER_IMPORT_MAX_OBJECTS_DEFAULT: u64 = 100_000;
pub const TRANSFER_IMPORT_MAX_BYTES_DEFAULT: u64 = 100 * 1024 * 1024 * 1024;
pub const TRANSFER_IMPORT_DEADLINE_SECS_DEFAULT: u64 = 1_800;
/// Hard ceiling for the configured deadline: the stale-claim lease is one
/// hour, so a longer deadline could be reclaimed while still running.
pub const TRANSFER_IMPORT_DEADLINE_SECS_MAX: u64 = 3_300;
/// Mirrors the artifact verifier's hard inventory ceilings; a configured
/// value above these would make every import refuse.
const TRANSFER_IMPORT_MAX_OBJECTS_CEILING: u64 = 1_000_000;
const TRANSFER_IMPORT_MAX_BYTES_CEILING: u64 = 100 * 1024 * 1024 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Config {
    pub bind: String,
    pub runner_token: String,
    pub(crate) dashboard_origins: crate::api::farol::DashboardOrigins,
    /// Instance KEK root for sealed rows (stack spec §2, §4.2). `None` until
    /// boot loads it (`master_key::load_or_init`, then set here before any
    /// bucket mutation). [`MasterKey`]'s `Debug` redacts, so this field never
    /// leaks key material through the derived `Debug`.
    pub master_key: Option<MasterKey>,
    /// GitHub REST API base for the reconcile loop (stack spec §6.1). Tests
    /// point it at a fake; production is `https://api.github.com`.
    pub github_api_base: String,
    pub database_url: String,
    pub s3_endpoint: String,
    /// `S3_ENDPOINT` exactly as configured, userinfo included. Only the
    /// store identity reads it (the scoped-credential install tag and store
    /// id), so stripping userinfo for use never re-tags an install or
    /// strands its keys; it never reaches a process or a request.
    pub s3_endpoint_as_configured: String,
    pub s3_public_endpoint: String,
    /// Single rustfs bucket; git + fleets are prefixes under it.
    pub s3_bucket: String,
    /// Operator transfer destination credentials (stack spec §7). `None`
    /// means the transfer export API refuses with a configuration error;
    /// nothing falls back to the source store.
    pub transfer_destination: Option<TransferDestination>,
    /// Dedicated D1 verification scratch store (`NOITE_TRANSFER_SCRATCH_*`).
    /// `None` refuses an import whose artifact has a materialized D1
    /// database; a never-materialized declaration needs no scratch store.
    pub transfer_scratch: Option<TransferScratch>,
    /// Extra hosts an operator transfer import may read its artifact from
    /// (`NOITE_TRANSFER_SOURCE_HOSTS`). The runner's own configured store
    /// endpoints are always allowed; an empty list adds no others.
    pub transfer_source_hosts: Vec<TransferSourceHost>,
    /// Bounds for one operator transfer import (`NOITE_TRANSFER_IMPORT_*`).
    pub transfer_import: TransferImportLimits,
    pub aws_region: String,
    pub aws_access_key_id: String,
    pub aws_secret_access_key: String,
    pub base_domain: String,
    /// Extra DNS bases tenant sites serve under (comma-separated
    /// `CONTROL_EXTRA_HOSTS`) — e.g. a LAN name or Coolify's generated
    /// domain. Every DNS entry joins `tenant_bases`; bare IPs never parent
    /// subdomains, so they stay unroutable for tenants.
    pub control_extra_hosts: Vec<String>,
    pub work_dir: String,
    pub caddyfile_path: String,
    /// Pushed route-table file the edge module loads in Provision and the
    /// runner re-pushes live on every lifecycle event (`CADDY_ROUTES_PATH`).
    pub routes_path: String,
    pub cello_bin: String,
    /// Largest R2 object the data upload route spools to disk before
    /// `cello r2 put` (`RUNNER_FAROL_R2_UPLOAD_CAP`, 100 MiB). The body
    /// streams chunk by chunk into a spool file, so the runner never holds
    /// the whole object in memory; past the cap the upload is refused with
    /// 413 and the partial spool deleted.
    pub farol_r2_upload_cap: usize,
    /// Fleet port range (SPEC, Ports): two ports per app.
    pub fleet_port_min: u16,
    pub fleet_port_max: u16,
    pub poll_ms: u64,
    /// Fallback S3 tip sweep interval (T2.2): pushes notify the reconcile
    /// loop over an in-process channel, and this only covers bundles written
    /// behind the runner's back (another runner, a manual bucket write).
    pub tip_sweep_s: u64,
    pub caddy_upstream_host: String,
    /// Host HTTP port the edge is published on (`HTTP_PORT`, 9080; 80 in
    /// prod): what a plaintext tenant URL carries after the host.
    pub http_port: u16,
    /// Host HTTPS port the edge is published on (`HTTPS_PORT`, 9443; 443 in
    /// prod): carried only when non-default, like a browser would show.
    pub https_port: u16,
    /// Caddy `auto_https`: unset = on except `localhost`; explicit
    /// `off` for behind-proxy deployments (our Caddy still terminates
    /// per-host TLS itself via on-demand certs).
    pub auto_https: bool,
    pub caddy_api_upstream: String,
    /// Caddy admin endpoint (the child's 127.0.0.1:2019). The generator
    /// stays; the writer POSTs to /load instead of the shared volume.
    pub caddy_admin_url: String,
    /// Public base for Git smart-HTTP remotes (no trailing slash).
    pub git_public_base: String,
    /// Per-account app quota. Every app is its own Cello fleet, so this is the
    /// knob that bounds how much of the host one account can claim.
    pub max_apps_per_user: u32,
    /// Preview environments one app may have at once
    /// (`RUNNER_MAX_ENVIRONMENTS_PER_APP`, 5 — ROADMAP). Each environment is
    /// its own Cello process against the container-wide memory budget.
    pub max_environments_per_app: u32,
    /// Preview environments the whole install may have at once
    /// (`RUNNER_MAX_ENVIRONMENTS`, 25). The per-app cap bounds one busy app;
    /// this bounds the host, which is what keeps a crowd of previews from
    /// shedding production (SPEC, Limits).
    pub max_environments: u32,
    /// Cello's shedding threshold in MiB (`CELLO_MAX_RSS_MB`); 0 leaves
    /// Cello's default. Fleets in their own cgroup leaf measure the leaf
    /// (`CELLO_MEMORY_SCOPE=self`), so the default is 80% of the fleet's own
    /// `memory.max` and an explicit value is a per-fleet-leaf threshold
    /// (SPEC, Tenant isolation). Without a leaf (no cgroup grant) the knob
    /// keeps its container-wide meaning: Cello compares it with the greater
    /// of its own RSS and the container working set.
    pub fleet_max_rss_mb: u32,
    /// Per-fleet memory cap in MiB (`RUNNER_FLEET_MEMORY_MB`, 512): each
    /// tenant fleet runs in its own cgroup v2 child with this `memory.max`,
    /// so one fleet's growth is OOM-killed inside its own group — contained,
    /// and the supervisor restarts it — instead of pushing every fleet toward
    /// the shared shed threshold (SPEC, Tenant isolation). An app's
    /// `app_limit.memory_mb` overrides it. The shed threshold measures this
    /// leaf too (`CELLO_MEMORY_SCOPE=self`), so an unset threshold sheds
    /// gracefully at 80% of it before the kernel OOM-kills the fleet.
    pub fleet_memory_mb: u32,
    /// Per-fleet CPU ceiling as cgroup v2 `"quota period"`
    /// (`RUNNER_FLEET_CPU_MAX`, `50000 100000` = half a core: the Outer
    /// `OUTER_FLEET_CPU_MAX` default): every fleet leaf carries it as
    /// `cpu.max`, so a spinner burns its own quota instead of starving its
    /// neighbours (SPEC, Cloud tenancy). Platform-wide — the per-project
    /// `PUT …/limits` knob is memory; CPU needs no per-app override because
    /// the quota already shares the box fairly.
    pub fleet_cpu_max: String,
    /// Ceiling for a tenant's per-app memory override in MiB
    /// (`RUNNER_FLEET_MEMORY_MAX_MB`, default = the effective default cap):
    /// in `multi` a tenant can only lower its cap, never raise it past this.
    /// Single-tenant installs ignore it (the operator is the only admin).
    pub fleet_memory_max_mb: u32,
    /// Cgroup v2 mount the runner manages fleet groups under
    /// (`RUNNER_CGROUP_ROOT`, `/sys/fs/cgroup`). Tests point it at a tempdir
    /// fake; operators leave it alone unless the container mounts cgroupfs
    /// elsewhere.
    pub cgroup_root: std::path::PathBuf,
    /// Cello's own log filter for tenant fleets (`RUNNER_FLEET_LOG`). The
    /// runner's RUST_LOG describes the runner's modules, so inheriting it left
    /// a fleet's runtime logs out of the per-app log view entirely.
    pub fleet_log: String,
    /// Idle seconds after which a fleet's cells hibernate
    /// (`CELLO_IDLE_EVICT_S`). The docs' default evicts only under memory
    /// pressure, which keeps idle fleets resident forever.
    pub fleet_idle_evict_s: u32,
    /// Node lease lifetime for every Cello node this runner starts, control
    /// included (`CELLO_TTL_MS`). Cello renews at a third of it and halts
    /// (exit 3, "SELF-FENCE") once it passes, so a store or disk stall longer
    /// than two thirds of it restarts every fleet at once and Cello reaps
    /// each fleet's Sandbox containers on start. Cello's 10 s default suits
    /// a multi-node fleet that hands cells over fast; Noite runs one node
    /// per app, so there is no peer to hand to, and 60 s rides out the
    /// stalls a small host shows when a container starts. The cost: a fleet
    /// that dies without a clean handoff (SIGKILL, OOM) may wait up to this
    /// long to own its cells again.
    pub fleet_lease_ttl_ms: u64,
    /// Seconds between a fleet's own polls for new deployments
    /// (`CELLO_DEPLOY_POLL_S`). The runner POSTs /reload after every deploy,
    pub fleet_deploy_poll_s: u64,
    /// Scale to zero: park an app after this many seconds without a request
    /// (`RUNNER_SLEEP_AFTER_MIN` minutes or `RUNNER_SLEEP_AFTER_H` hours;
    /// `0` disables). Unset derives from detected memory (<= 2 GiB: 15 min,
    /// <= 4 GiB: 6 h, else 24 h); minutes win over hours. SPEC, Scale to zero.
    pub sleep_after_s: u64,
    /// How often the sleep sweep runs (`RUNNER_SLEEP_SWEEP_S`). Derived when
    /// unset: a quarter of the idle threshold, clamped 300..3600 s.
    pub sleep_sweep_s: u64,
    /// Upper bound a woken request waits for the fleet's health gate
    /// (`RUNNER_WAKE_TIMEOUT_S`, 120: covers Cello's ready gate).
    pub wake_timeout_s: u64,
    /// Per-fleet on-disk asset cache in MiB (`CELLO_ASSET_CACHE_BYTES`),
    /// bounding the 512 MiB Cello default per idle app.
    pub fleet_asset_cache_mb: u64,
    /// Per-fleet Cello hibernated-DB/SQLite cache in MiB
    /// (`CELLO_LOCAL_CACHE_MAX_BYTES`). Derived when unset: a sixteenth of
    /// the detected memory, clamped 64..512; Cello's own default is 2 GiB per
    /// node, which four nodes on a 2 GB box can never hold.
    pub fleet_local_cache_mb: u64,
    /// Container-wide Cello shed threshold in MiB for fleets without their
    /// own cgroup leaf, applied as `CELLO_MAX_RSS_MB` when the operator has
    /// not set `RUNNER_FLEET_MAX_RSS_MB`: 75% of the detected memory, clamped
    /// 256..8192; 0 leaves Cello's own default. Internal, no env var.
    pub container_shed_mb: u64,
    /// Tenant fleets started per reconcile pass (`RUNNER_FLEET_SPAWN_BATCH`).
    /// Derived when unset: 1 on a box of two cores or fewer, else 2, so a
    /// cold boot spreads its starts across ticks instead of stacking every
    /// Cello node at once.
    pub fleet_spawn_batch: u32,
    /// Concurrent tenant deploys (`RUNNER_BUILD_CONCURRENCY`). Derived when
    /// unset: 1 on two cores or fewer, else 2. Install, build and release
    /// steps are the largest unbounded memory use left after the fleets.
    pub build_concurrency: u32,
    /// Tenant build/release memory cap in MiB (`RUNNER_BUILD_MEMORY_MB`),
    /// enforced by a dedicated cgroup leaf so a build that outgrows the box
    /// dies alone instead of pushing fleets into the kernel OOM-killer.
    /// Derived when unset: the detected memory minus a 1.5 GiB resident
    /// floor (a quarter of bigger boxes), split across the build slots,
    /// clamped 512..4096. `0` leaves builds uncapped (old behavior).
    pub build_memory_mb: u64,
    /// Swap a build leaf may use past its memory cap, in MiB
    /// (`RUNNER_BUILD_SWAP_MB`). The host's swap split across the build
    /// slots, `0` when the box has none. A Vite/Rolldown build of a Void app
    /// peaks around 1.3-1.5 GiB; on a box that cannot spare that in RAM the
    /// leaf keeps its RAM cap and the overflow swaps (bounded) instead of
    /// thrashing at the cap until the step timeout. Fleets keep zero swap.
    pub build_swap_mb: u64,
    /// Container memory percentage at which the pressure sweep parks idle
    /// apps (`RUNNER_PRESSURE_PCT`, 85; 0 disables). The sweep is the last
    /// line before the kernel OOM-killer: it parks a fleet rather than
    /// letting the box die.
    pub pressure_pct: u32,
    /// An app must have been idle this long before pressure may park it
    /// (`RUNNER_PRESSURE_IDLE_S`, 300), so a busy app is never the victim.
    pub pressure_idle_s: u64,
    /// How often the pressure check runs (`RUNNER_PRESSURE_SWEEP_S`, 30).
    pub pressure_sweep_s: u64,
    /// How often the Void CAS garbage-collection pass runs
    /// (`RUNNER_VOID_CAS_GC_S`, 3600; 0 disables). Each pass is bounded
    /// (listing pages and deletions per tick) so a large backlog makes
    /// progress without stalling the runner.
    pub void_cas_gc_s: u64,
    /// Unreferenced Void CAS blobs must be at least this old before the GC
    /// may delete them (`RUNNER_VOID_CAS_RETENTION_S`, 7 days). Rollback
    /// candidates stay referenced by `target_deployment` rows regardless of
    /// age; this margin covers staged-upload TTLs (30 min), clock skew and
    /// upload/deploy races.
    pub void_cas_retention_s: u64,
    /// Maximum Void CAS blobs deleted in one GC tick
    /// (`RUNNER_VOID_CAS_GC_BATCH`, 250). Listing is bounded separately by
    /// the GC's per-tick LIST page cap.
    pub void_cas_gc_batch: usize,
    /// How many previous deployments of a target may serve old hashed
    /// assets after a cutover (`RUNNER_VOID_ASSET_FALLBACK_DEPLOYS`, 3;
    /// 0 disables the fallback).
    pub void_asset_fallback_deploys: usize,
    /// How long after a previous deployment stopped serving its hashed
    /// assets stay eligible for fallback
    /// (`RUNNER_VOID_ASSET_FALLBACK_WINDOW_S`, 7 days).
    pub void_asset_fallback_window_s: u64,
    /// Caddy JSON access log the device/path/ref tick tails. The Caddy `log`
    /// block is path-fixed at the volume root; the Caddyfile itself may live
    /// in a subpath (dev `dynamic/`).
    pub caddy_access_log: String,
    /// Tenancy mode (SPEC). Default multi off localhost.
    pub tenancy: Tenancy,
    /// Where tenant fleet keys come from (SPEC, Scoped credentials):
    /// `NOITE_CREDENTIAL_PROVIDER` resolved at boot (`auto` probes an
    /// unknown store once the bucket answers). `Detect` before that.
    pub credentials: Credentials,
    /// Graceful-stop budget in ms (SPEC, Shutdown). Fleets get
    /// budget - 3000 as CELLO_SHUTDOWN_TOTAL_MS.
    pub stop_budget_ms: u64,
    /// Max worktree bytes before a build is refused (RUNNER_BUILD_MAX_MB).
    pub build_max_mb: u64,
    /// Cap per app on the persistent bun cache (RUNNER_BUILD_CACHE_MB).
    /// Pruned oldest-first after each deploy; 0 disables persistence. 1 GiB
    /// covers the ~872 MB a cold `bun install` of the Void/Ilha template
    /// writes, so a deploy no longer prunes the cache it just used and the
    /// next one re-downloads it.
    pub build_cache_mb: u64,
    /// Bound on each tenant install and build step (RUNNER_BUILD_TIMEOUT_S).
    pub build_timeout_s: u64,
    /// Run a repo's `noite.ci.yaml` in containers instead of the built-in
    /// install/build (`RUNNER_CI`; unset = on, explicit 0/false/off disables).
    pub ci_enabled: bool,
    /// Image for a CI job that names none (`RUNNER_CI_IMAGE`).
    pub ci_default_image: String,
    /// Exact images a CI job may name (`RUNNER_CI_IMAGES`, comma-separated);
    /// the default image is always allowed.
    pub ci_allowed_images: Vec<String>,
    /// Docker network for CI containers (`RUNNER_CI_NETWORK`: `bridge` for
    /// installs/tests, `none` for offline jobs).
    pub ci_network: String,
    /// Docker CLI binary (`RUNNER_CI_DOCKER_BIN`, default `docker`); a test
    /// seam and a podman escape hatch.
    pub ci_docker_bin: String,
    /// Days of telemetry kept everywhere (RUNNER_TELEMETRY_RETENTION_DAYS):
    /// Cello's bucket prune, the metric table prune and the glob floor.
    pub telemetry_retention_days: i64,
    /// Largest D1 snapshot dump kept or restored, in bytes
    /// (`NOITE_SNAPSHOT_MAX_BYTES`, default 32 MiB like Outer's `MAX_DUMP_BYTES`):
    /// dumps are files on disk (never buffered whole in memory), and past this
    /// cap create refuses instead of storing a dump the restore could not replay.
    pub snapshot_max_bytes: u64,
    /// Cello OTel bucket-flush interval in ms (`CELLO_OTEL_FLUSH_MS`), and the
    /// ingest tick cadence (spec T3.4). 30 s means ~6x fewer Parquet PUTs and
    /// files than the old 5 s; dashboards lag live traffic by up to ~40 s.
    pub otel_flush_ms: u64,
    /// The per-app build uid range: `[base, base + range)`, allocated
    /// one-to-one to apps (`db::ensure_app_build_uid`). Every app's builds
    /// and release commands run as their own uid in this range, so two
    /// concurrent builds cannot read each other's worktree or cache.
    /// `base: None` = no uid drop (dev only, single-tenant).
    pub build_uid_base: Option<u32>,
    pub build_uid_range: u32,
    /// The per-project uid range for cloud tenancy: `[base, base + range)`,
    /// allocated one-to-one to projects (`db::alloc::ensure_app_uid`). A
    /// cloud project's fleets AND builds share its uid, and no two projects
    /// share one (stack spec §4.4). `base: None` disables the range; cloud
    /// refuses to boot without it.
    pub app_uid_base: Option<u32>,
    pub app_uid_range: u32,
    /// Tenant fleet uid (10020). None = current user (dev only, single-tenant).
    pub fleet_uid: Option<u32>,
    pub fleet_gid: Option<u32>,
    /// Cloudflare Tunnel ingress (`NOITE_INGRESS=tunnel`): `cloudflared`
    /// reaches the loopback edge from 127/8 or ::1 carrying Cloudflare's
    /// `CF-Connecting-IP`. The Caddy render trusts that hop and reads the
    /// header even with no `NOITE_TRUSTED_PROXIES`, and the edge counts as
    /// seeing clients.
    pub tunnel_ingress: bool,
    /// Loopback edge Caddy binds for the tunnel (and any loopback sidecar),
    /// from `NOITE_TUNNEL_EDGE_UPSTREAM` (default `127.0.0.1:8091`). The one
    /// value the Caddy listener (`servers` block, site `bind`) and the
    /// cloudflared target (`TunnelConfig::edge_upstream`) share: the render
    /// cannot bind one address while the tunnel forwards to another. Checked
    /// even when the tunnel is off (a typo'd value must fail loudly, never
    /// arm a wider bind on a later enable).
    pub tunnel_edge_bind: String,
    /// How much runner API the public-facing loopback edge may carry, from
    /// `NOITE_TUNNEL_PUBLIC_API` (`tailscale-only` default, `grants`).
    /// Rendered for both `tunnel` and `external` ingress: `tailscale-only`
    /// 404s the `api`/`git`/`id` routes there, `grants` serves them too
    /// (every route still enforces its own grant).
    pub tunnel_public_api: crate::host::tunnel::PublicApiMode,
    /// External ingress (stack spec §4.1, `NOITE_INGRESS=external`): the edge
    /// serves the loopback bind only, no `cloudflared` is supervised, and no
    /// public site is rendered — the co-located product reaches the edge on
    /// loopback, and `tunnel_public_api=grants` exposes the platform hosts
    /// through that same loopback edge.
    pub external_ingress: bool,
    /// The uids allowed to dial the external-ingress loopback edge
    /// (`NOITE_EXTERNAL_INGRESS_UID`, comma-separated, order preserved —
    /// the first is the primary): the co-located authorities' uids. The
    /// nft OUTPUT allowlist rejects every other local uid on the edge
    /// ip:port, so a tenant/build/fleet uid cannot set forwarding headers.
    /// Required with `external_ingress`; every entry validated outside
    /// every tenant range.
    pub external_ingress_uids: Vec<u32>,
    /// Reserved path prefix the edge itself answers (stack spec §4.5,
    /// `NOITE_STATE_PATH_PREFIX`, default `/.noite`): state pages live
    /// under it and an app can never serve it. Must start with `/` and
    /// carry more than the slash, so `/` itself can never reserve the
    /// whole site.
    pub state_path_prefix: String,
    /// External edge-authorization hook (stack spec §4.5): when configured,
    /// the edge consults this Unix socket before any wake or fleet
    /// forwarding and fails closed on any non-allow decision. Absent (the
    /// default) leaves native Noite routing untouched.
    pub edge_auth: Option<EdgeAuthConfig>,
    /// Boot-random shared secret for edge-to-runner control calls
    /// (`/v1/edge/asset-fallback`, `/v1/edge/beacon`). Carried in the edge
    /// table and sent by the edge; never accepted from a client.
    pub edge_internal_secret: String,
    /// Cookie isolation on shared base domains (stack spec §4.5,
    /// `NOITE_COOKIE_ISOLATION=1`): app cookies are rewritten to
    /// [`cookie_prefix`] `__Host-` names on the way out and mapped back on
    /// the way in, with the `document.cookie` shim. Never applies to
    /// custom domains. On by default in every multi-tenant mode (`multi`
    /// and `cloud`; explicit opt-out warns at boot and reads on `/ready`);
    /// opt-in in single.
    pub cookie_isolation: bool,
    /// Isolation cookie prefix (`NOITE_COOKIE_PREFIX`, default `__Host-n.`):
    /// an app cookie `foo` travels as `__Host-n.foo`. Must start with
    /// `__Host-`, so a tossed `Domain=` cookie can never forge one.
    pub cookie_prefix: String,
    /// Cloudflare cache-purge credentials (stack spec §4.5): when both are
    /// set, a project state change purges the project's hosts by hostname.
    /// Absent (the default) means no purge is attempted.
    pub cf_api_token: Option<String>,
    pub cf_zone_id: Option<String>,
    /// Cloudflare API base (`NOITE_CF_API_BASE`, default
    /// `https://api.cloudflare.com`): a test seam, never operator config.
    pub cf_api_base: String,
    /// Cloudflare for SaaS fallback origin hostname
    /// (`NOITE_CF_FALLBACK_HOST`, absent = unset): the DNS name custom
    /// hostnames CNAME to. Served on domain rows as `cnameTarget` only
    /// when configured — never fabricated from another setting.
    pub cf_fallback_host: Option<String>,
    /// Instance accepted wrangler config keys (stack spec §4.6,
    /// `NOITE_ACCEPTED_CONFIG_KEYS`, comma-separated): a deploy whose
    /// wrangler config uses a key outside this list fails before staging.
    /// Defaults to the ported Outer `ACCEPTED_CONFIG_KEYS` vocabulary.
    /// Empty after parsing refuses the boot (fail closed: an allowlist that
    /// admits nothing admits nothing loudly, not silently).
    pub accepted_config_keys: Vec<String>,
    /// Publish-gate hook (stack spec §4.6, `NOITE_PUBLISH_GATE_URL`): the
    /// instance-configured HTTP callback consulted synchronously after a
    /// build and before activation. Absent (the default) disables the gate.
    pub publish_gate_url: Option<String>,
    /// HMAC-SHA256 secret signing gate requests (`NOITE_PUBLISH_GATE_SECRET`,
    /// required with the URL; a URL without it refuses the boot).
    pub publish_gate_secret: Option<String>,
    /// Gate HTTP timeout in seconds (`NOITE_PUBLISH_GATE_TIMEOUT_SECS`, 10).
    pub publish_gate_timeout_secs: u64,
    /// What a gate transport/parse failure does
    /// (`NOITE_PUBLISH_GATE_ON_ERROR`, `deny` or `allow`, default `deny`).
    pub publish_gate_on_error: PublishGateOnError,
    /// Edge rate limits, request bounds and trusted proxies.
    pub edge: EdgeLimits,
    /// Operator config for Noite's Void platform proxy: email relay and AI
    /// endpoint rendered into every Void fleet's `noite-void-proxy`.
    pub void_proxy: VoidProxyConfig,
    /// Max concurrent live sandboxes per fleet
    /// (`NOITE_VOID_SANDBOX_MAX_CONCURRENT`, default 4): rendered into
    /// every sandbox controller as `__VOID_SANDBOX_MAX_CONCURRENT` and as
    /// the moved entry's `max_instances` backstop. `0` admits nothing.
    pub void_sandbox_max_concurrent: u32,
    /// Fixed sandbox controller bundle (`worker.js` + `meta.json`)
    /// deployed as `noite-void-sandbox`. The image ships it; the dev stack
    /// (`docker/dev-sandbox.sh`) compiles it into this same path at container
    /// start and after every `apps/void-sandbox` change.
    pub void_sandbox_bundle_dir: String,
    /// Opt-out instance heartbeat (SPEC, telemetry): `NOITE_TELEMETRY`
    /// (`0`/`false`/`off`) locks it off.
    pub telemetry_disabled: bool,
    /// `DO_NOT_TRACK` set to anything but `0`/empty locks it off.
    pub do_not_track: bool,
    /// Opt-out update check (SPEC, update check): `NOITE_UPDATE_CHECK`
    /// (`0`/`false`/`off`) locks it off.
    pub update_check_disabled: bool,
    /// Sandbox containers off for the install (`NOITE_SANDBOX=off`): see
    /// `parse_sandbox_disabled` and `host::sandbox`.
    pub sandbox_disabled: bool,
    /// Container engine for the sandbox plane (`NOITE_ENGINE`, `docker` by
    /// default): which socket the installer mounted and what `/ready`
    /// reports. See `ContainerEngine::parse`.
    pub sandbox_engine: ContainerEngine,
    /// Farol project sandboxes (stack spec §8.2): instance policy for the
    /// opt-in container workspaces in `host::sandbox_mgr`. Disabled by
    /// default; opening one additionally needs the project's opt-in row and
    /// an explicit `project:sandbox` grant. This is unrelated to the Void
    /// in-fleet `getSandbox()` plane (`void_sandbox_*` above).
    pub farol_sandbox: FarolSandboxPolicy,
    /// Pre-activation canary probe path (`RUNNER_DEPLOY_PROBE_PATH`, `/`):
    /// after staging, the deploy asks the staged generation for
    /// `HEAD <path>` through `cello invoke` before the one activate serves
    /// it. Empty disables the probe.
    pub deploy_probe_path: String,
    /// Pre-activation canary probe timeout in seconds
    /// (`RUNNER_DEPLOY_PROBE_TIMEOUT_S`, 30).
    pub deploy_probe_timeout_s: u64,
    /// How long a queued deploy or resume waits for its tip bundle before
    /// the driver closes it as failed (`RUNNER_MISSING_BUNDLE_GRACE_S`,
    /// 900): reconcile and trigger paths queue the row before the mirror
    /// push lays the bundle, so a missing bundle on a healthy listing only
    /// fails the attempt once the row is older than this grace. An unreadable
    /// listing is a store outage: the row stays queued until the listing
    /// succeeds again, but wall-clock age keeps accruing, so a row older
    /// than the grace closes on the first healthy tick. Rollbacks skip the
    /// grace (their SHA is historical and the bundle can never land). Zero
    /// closes on the first tick past queueing.
    pub missing_bundle_grace_s: u64,
    /// Per-key per-minute budget on `/auth/*` ceremony endpoints
    /// (`NOITE_AUTH_RATE_PER_MIN`, 60): per-IP on options endpoints, per-IP
    /// plus per-principal on complete endpoints.
    pub auth_rate_per_min: u32,
    /// Malformed numeric env values seen by `from_env` (var, value and
    /// expected form per entry). `validate` refuses the boot with all of
    /// them at once; empty for configs built any other way.
    pub env_problems: Vec<String>,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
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
        let total_memory = crate::host::memory::total_bytes();
        let cores = crate::host::memory::cores();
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
            build_swap_default_mb(crate::host::memory::swap_total_bytes(), build_concurrency);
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
            crate::host::tunnel::ingress_enabled(std::env::var("NOITE_INGRESS").ok().as_deref())
                .unwrap_or(false);
        // The one tunnel edge address (see `tunnel_edge_bind`): parsed here
        // for the Caddy listener and by `TunnelConfig::from_map` for the
        // cloudflared target, from the same env var through the same parse.
        // Recorded as an env problem (never a silent default) so `validate`
        // refuses the boot naming the var.
        let tunnel_edge_bind = match crate::host::tunnel::parse_edge_bind(
            std::env::var("NOITE_TUNNEL_EDGE_UPSTREAM").ok().as_deref(),
        ) {
            Ok(bind) => bind.authority(),
            Err(e) => {
                env_problems.push(e);
                crate::host::tunnel::TUNNEL_EDGE_BIND.to_string()
            }
        };
        // Unknown values refuse the boot (fail closed); the default keeps
        // the API off the public tunnel. `TunnelConfig::from_map` parses
        // the same var for the child, so the two cannot disagree.
        let tunnel_public_api = match std::env::var("NOITE_TUNNEL_PUBLIC_API") {
            Err(_) => crate::host::tunnel::PublicApiMode::TailscaleOnly,
            Ok(raw) if raw.trim().is_empty() => crate::host::tunnel::PublicApiMode::TailscaleOnly,
            Ok(raw) => match crate::host::tunnel::PublicApiMode::parse(&raw) {
                Ok(mode) => mode,
                Err(e) => {
                    env_problems.push(e);
                    crate::host::tunnel::PublicApiMode::TailscaleOnly
                }
            },
        };
        let external_ingress =
            crate::host::tunnel::external_ingress(std::env::var("NOITE_INGRESS").ok().as_deref())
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
        let cookie_prefix = env::var("NOITE_COOKIE_PREFIX").unwrap_or_else(|_| "__Host-n.".into());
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
        let cfg = Self {
            bind: env_or(&["RUNNER_BIND"], "0.0.0.0:8080"),
            runner_token,
            dashboard_origins: crate::api::farol::DashboardOrigins::parse(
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
            farol_r2_upload_cap: env_num(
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
                // `host::credentials::install_tag`); read the same var as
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
            farol_sandbox: FarolSandboxPolicy::from_env(&mut env_problems),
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
            self.credentials = crate::host::credentials::detect(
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
        if self.farol_sandbox.ttl_s > self.farol_sandbox.max_lifetime_s {
            problems.push(format!(
                "NOITE_FAROL_SANDBOX_TTL_S ({}) must not exceed NOITE_FAROL_SANDBOX_MAX_LIFETIME_S ({})",
                self.farol_sandbox.ttl_s, self.farol_sandbox.max_lifetime_s
            ));
        }
        if self.farol_sandbox.enabled {
            if self.farol_sandbox.allowed_images.is_empty() {
                problems.push(
                    "NOITE_FAROL_SANDBOX_ENABLE needs NOITE_FAROL_SANDBOX_IMAGES (empty allows nothing)".into(),
                );
            }
            if self.farol_sandbox.max_per_project == 0 || self.farol_sandbox.max_total == 0 {
                problems.push(
                    "NOITE_FAROL_SANDBOX_MAX_PER_PROJECT and NOITE_FAROL_SANDBOX_MAX_TOTAL must be >= 1 when enabled"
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

    /// Why the instance heartbeat is locked off, if it is: the env kill
    /// switches first (`NOITE_TELEMETRY` wins over `DO_NOT_TRACK`), then a
    /// local base domain. `None` means the stored preference decides.
    pub fn telemetry_lock_reason(&self) -> Option<&'static str> {
        if self.telemetry_disabled {
            return Some("NOITE_TELEMETRY=0");
        }
        if self.do_not_track {
            return Some("DO_NOT_TRACK");
        }
        if is_local_domain(&self.base_domain) {
            return Some("local domain");
        }
        None
    }
    /// Why the update check is locked off, if it is: only the
    /// `NOITE_UPDATE_CHECK=0` force-off locks it. Unlike the heartbeat, a
    /// local domain does not lock it — the e2e lane runs on `localhost` and
    /// still exercises the toggle. `None` means the stored preference (off
    /// unless the admin disables it) decides.
    pub fn update_check_lock_reason(&self) -> Option<&'static str> {
        if self.update_check_disabled {
            return Some("NOITE_UPDATE_CHECK=off");
        }
        None
    }

    /// Whether the edge can tell visitors apart, which per-client limits need.
    /// Behind a terminating proxy (`CADDY_AUTO_HTTPS=off` on a real domain:
    /// Coolify, Railway) every request arrives from the proxy, and without
    /// `NOITE_TRUSTED_PROXIES` a per-client limit would throttle the whole
    /// install as one client. A tunnel install sees clients: the render
    /// trusts the loopback `cloudflared` hop and reads `CF-Connecting-IP`,
    /// so no `NOITE_TRUSTED_PROXIES` is needed for the tunnel path. An
    /// external-ingress install (stack spec §4.1) sees clients the same
    /// way: the edge binds loopback only and trusts the co-located
    /// product's forwarded headers on that bind — no other peer can reach
    /// it, so a spoofed header from off-loopback is impossible.
    pub fn edge_sees_clients(&self) -> bool {
        is_localhost_domain(&self.base_domain)
            || self.auto_https
            || self.tunnel_ingress
            || self.external_ingress
            || !self.edge.trusted_proxies.is_empty()
    }

    /// The install's fleet CPU ceiling as `(quota, period)` from
    /// `RUNNER_FLEET_CPU_MAX`; `None` quota means uncapped (`max <period>`).
    /// The parser only ever stores a valid pair, so a malformed boot value
    /// is already replaced by the default.
    pub fn fleet_cpu_quota(&self) -> Option<(Option<u64>, u64)> {
        cpu_max_parts(&self.fleet_cpu_max)
    }

    /// The install CPU ceiling in percent of one core (the default a
    /// project overrides). `None` when the install is uncapped.
    pub fn fleet_cpu_percent(&self) -> Option<u32> {
        let (quota, period) = self.fleet_cpu_quota()?;
        let quota = quota?;
        u32::try_from((u128::from(quota) * 100 / u128::from(period)).min(u128::from(u32::MAX))).ok()
    }

    /// Render a project's CPU percent into a cgroup v2 `"quota period"`
    /// string on the install's period. The quota floors at the kernel's
    /// 1000 us minimum and never exceeds the install quota: a floor that
    /// would cross the install ceiling falls back to the install string.
    pub fn fleet_cpu_max_for_percent(&self, percent: u32) -> String {
        let period = self.fleet_cpu_quota().map(|(_, p)| p).unwrap_or(100_000);
        let mut quota = (u128::from(percent) * u128::from(period) / 100)
            .max(1_000)
            .min(u128::from(u64::MAX));
        if let Some((Some(install_quota), install_period)) = self.fleet_cpu_quota() {
            if install_period == period {
                if u128::from(install_quota) < 1_000 {
                    return self.fleet_cpu_max.clone();
                }
                quota = quota.min(u128::from(install_quota));
            }
        }
        format!("{quota} {period}")
    }

    /// Fleet shutdown bound for one Cello node (budget minus drain margin).
    pub fn fleet_shutdown_ms(&self) -> u64 {
        self.stop_budget_ms.saturating_sub(3000)
    }

    /// Object-key prefix for tip bundles: `git/{slug}/`.
    pub fn git_prefix(slug: &str) -> String {
        format!("git/{slug}/")
    }

    /// Internal S3 layout URL (debug / tip poll); clients use `git_http_url`.
    pub fn s3_git_remote(&self, slug: &str) -> String {
        format!("s3://{}/git/{slug}", self.s3_bucket)
    }

    /// Stock Git remote URL (no embedded credentials — use Profile API key).
    pub fn git_http_url(&self, slug: &str) -> String {
        format!("{}/{slug}", self.git_public_base.trim_end_matches('/'))
    }

    /// Browser URL of an app from its stored subdomain (`{slug}.{base}`).
    /// The edge serves tenants there, so the scheme and port follow the edge
    /// — never the git remote (the runner API's raw port is not reachable
    /// from a browser). Mirrors the control UI's `appUrl` and the CLI's
    /// `deployUrlOf`: dev carries the public HTTP port over http, prod links
    /// plain https (a non-default HTTPS port is carried), and
    /// `CADDY_AUTO_HTTPS=off` answers plaintext http behind the proxy.
    pub fn public_app_url(&self, subdomain: &str) -> String {
        let host = subdomain.trim().trim_end_matches('.');
        if is_localhost_domain(&self.base_domain) || !self.auto_https {
            if self.http_port == 80 {
                format!("http://{}", host)
            } else {
                format!("http://{}:{}", host, self.http_port)
            }
        } else if self.https_port == 443 {
            format!("https://{}", host)
        } else {
            format!("https://{}:{}", host, self.https_port)
        }
    }

    /// The origin that serves the API under every tenant base
    /// (`api.<base>`, routed by [`crate::host::edge_table::platform_routes`]):
    /// what discovery advertises as `apiUrl`/`proxyUrl` and what upload-URL
    /// minting and the login page build on. The API never serves on the bare
    /// base or an extra host (those fall through to the fallback page), so
    /// the origin names `api.<base>` explicitly instead of echoing the request.
    /// Plain `http` only for a localhost base (dev talks straight at the
    /// runner's own port); otherwise always `https` — the edge terminates
    /// TLS itself or sits behind a proxy that does.
    pub fn public_api_origin(&self) -> String {
        let base = self
            .tenant_bases()
            .into_iter()
            .next()
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| self.base_domain.clone());
        let host = format!("api.{base}").to_lowercase();
        if is_localhost_domain(&self.base_domain) {
            if self.http_port == 80 {
                format!("http://{host}")
            } else {
                format!("http://{host}:{}", self.http_port)
            }
        } else if self.https_port == 443 {
            format!("https://{host}")
        } else {
            format!("https://{host}:{}", self.https_port)
        }
    }

    /// The origin Noite ID is served on (`https://id.<base>`, or plain http
    /// for a localhost base with the dev port): OIDC issuer, passkey origin,
    /// and the identity host routed by the edge table.
    pub fn public_identity_origin(&self) -> String {
        let base = self
            .tenant_bases()
            .into_iter()
            .next()
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| self.base_domain.clone());
        let host = format!("id.{base}").to_lowercase();
        if is_localhost_domain(&self.base_domain) {
            if self.http_port == 80 {
                format!("http://{host}")
            } else {
                format!("http://{host}:{}", self.http_port)
            }
        } else if self.https_port == 443 {
            format!("https://{host}")
        } else {
            format!("https://{host}:{}", self.https_port)
        }
    }

    /// Every hostname Noite ID is served on (one `id.<base>` per tenant
    /// base, lowercase, no port).
    pub fn identity_hosts(&self) -> Vec<String> {
        self.tenant_bases()
            .into_iter()
            .filter(|b| !b.is_empty())
            .map(|b| format!("id.{b}").to_lowercase())
            .collect()
    }

    /// Whether the runner's public API origin is loopback: the local dev
    /// stack on the `localhost` family. Dev-only credentials (the pre-known
    /// `http://localhost` OAuth client's refresh tokens) gate on this.
    pub fn public_api_origin_is_loopback(&self) -> bool {
        reqwest::Url::parse(&self.public_api_origin())
            .ok()
            .and_then(|url| url.host_str().map(is_loopback_host))
            .unwrap_or(false)
    }

    /// Cello fleet bucket URI: `s3://{bucket}/fleets/{slug}`.
    pub fn fleets_uri(&self, slug: &str) -> String {
        format!("s3://{}/fleets/{slug}", self.s3_bucket)
    }

    /// Cello bucket URI of one preview environment:
    /// `s3://{bucket}/envs/{slug}/{label}` (ROADMAP: a sibling prefix, never
    /// `fleets/{slug}--{label}` — a slug may itself contain `--`).
    pub fn envs_uri(&self, slug: &str, label: &str) -> String {
        format!("s3://{}/envs/{slug}/{label}", self.s3_bucket)
    }

    /// Every environment of one app, as an S3 prefix (`envs/{slug}/`): what
    /// delete, purge and rename walk.
    pub fn envs_prefix(&self, slug: &str) -> String {
        format!("envs/{slug}/")
    }

    /// DNS bases tenants are served under: the configured domain first, then
    /// every extra control hostname that is a DNS name (dev-host LAN name,
    /// Coolify domain). Bare IPs can't parent subdomains (`*.1.2.3.4` never
    /// matches) so they're control-only; entries with ports/paths are
    /// operator error — skipped rather than rendered half-working.
    pub fn tenant_bases(&self) -> Vec<String> {
        let base = normalize_host(&self.base_domain);
        let mut bases = if base.is_empty() {
            Vec::new()
        } else {
            vec![base]
        };
        for raw in &self.control_extra_hosts {
            let host = normalize_host(raw);
            if host.is_empty()
                || host.parse::<std::net::IpAddr>().is_ok()
                || host.contains(':')
                || host.contains('/')
            {
                continue;
            }
            if !bases.iter().any(|b| b == &host) {
                bases.push(host);
            }
        }
        bases
    }

    /// S3 URI for a key already under the shared bucket (e.g. tip bundle key).
    pub fn s3_uri(&self, key: &str) -> String {
        let key = key.trim_start_matches('/');
        format!("s3://{}/{key}", self.s3_bucket)
    }
}

/// Minimal literal `Config` for tests outside this module (no env, no S3, no
/// control hosts): callers clone it and mutate the few fields they exercise.
#[cfg(test)]
pub(crate) fn config_for_tests() -> Config {
    Config {
        bind: "127.0.0.1:0".into(),
        runner_token: "test-token".into(),
        dashboard_origins: crate::api::farol::DashboardOrigins::default(),
        master_key: Some(crate::host::master_key::test_key()),
        github_api_base: "https://api.github.com".into(),
        database_url: "sqlite::memory:".into(),
        s3_endpoint: "http://rustfs:9000".into(),
        s3_endpoint_as_configured: "http://rustfs:9000".into(),
        s3_public_endpoint: "http://rustfs:9000".into(),
        s3_bucket: "noite".into(),
        transfer_destination: None,
        transfer_scratch: None,
        transfer_source_hosts: Vec::new(),
        transfer_import: TransferImportLimits::default(),
        aws_region: "us-east-1".into(),
        aws_access_key_id: "key".into(),
        aws_secret_access_key: "secret".into(),
        base_domain: "localhost".into(),
        control_extra_hosts: Vec::new(),
        work_dir: "/tmp/noite-test".into(),
        caddyfile_path: "/tmp/noite-test-bases".into(),
        routes_path: "/tmp/noite-test-routes.json".into(),
        cello_bin: "cello".into(),
        farol_r2_upload_cap: 104_857_600,
        fleet_port_min: 20000,
        fleet_port_max: 29999,
        poll_ms: 5000,
        tip_sweep_s: 60,
        caddy_upstream_host: "127.0.0.1".into(),
        http_port: 9080,
        https_port: 9443,
        auto_https: false,
        fleet_log: "error,cello=warn".into(),
        max_apps_per_user: 10,
        max_environments_per_app: 5,
        max_environments: 25,
        fleet_max_rss_mb: 0,
        fleet_memory_mb: 512,
        fleet_cpu_max: FLEET_CPU_MAX_DEFAULT.to_string(),
        fleet_memory_max_mb: 512,
        cgroup_root: std::path::PathBuf::from("/sys/fs/cgroup"),
        fleet_idle_evict_s: 120,
        fleet_lease_ttl_ms: 60_000,
        fleet_deploy_poll_s: 300,
        sleep_after_s: 24 * 3600,
        sleep_sweep_s: 3600,
        wake_timeout_s: 120,
        fleet_asset_cache_mb: 64,
        fleet_local_cache_mb: 128,
        container_shed_mb: 0,
        fleet_spawn_batch: 1,
        build_concurrency: 1,
        build_memory_mb: 1024,
        build_swap_mb: 0,
        pressure_pct: 85,
        pressure_idle_s: 300,
        pressure_sweep_s: 30,
        void_cas_gc_s: 3600,
        void_cas_retention_s: 7 * 24 * 3600,
        void_cas_gc_batch: 250,
        void_asset_fallback_deploys: 3,
        void_asset_fallback_window_s: 7 * 24 * 3600,
        caddy_api_upstream: API_UPSTREAM.into(),
        caddy_admin_url: "http://127.0.0.1:2019".into(),
        git_public_base: "https://git.localhost".into(),
        caddy_access_log: "/caddy/access.log".into(),
        tenancy: Tenancy::Single,
        credentials: Credentials::Detect,
        stop_budget_ms: 25000,
        build_max_mb: 2048,
        build_cache_mb: 512,
        build_timeout_s: 1800,
        ci_enabled: true,
        ci_default_image: "oven/bun:1.4.4".into(),
        ci_allowed_images: vec!["oven/bun:1.4.4".into()],
        ci_network: "bridge".into(),
        // A delete's wipe removes the CI cache volumes through this binary;
        // tests must not reach a real daemon (the removal is a no-op when the
        // binary is absent, like an install that never enabled CI).
        ci_docker_bin: "noite-test-no-container-cli".into(),
        telemetry_retention_days: 30,
        otel_flush_ms: 30000,
        snapshot_max_bytes: 32 * 1024 * 1024,
        build_uid_base: None,
        build_uid_range: BUILD_UID_RANGE,
        app_uid_base: None,
        app_uid_range: APP_UID_RANGE,
        fleet_uid: None,
        fleet_gid: None,
        tunnel_ingress: false,
        tunnel_edge_bind: crate::host::tunnel::TUNNEL_EDGE_BIND.to_string(),
        tunnel_public_api: crate::host::tunnel::PublicApiMode::TailscaleOnly,
        external_ingress: false,
        external_ingress_uids: Vec::new(),
        state_path_prefix: "/.noite".into(),
        edge_auth: None,
        edge_internal_secret: "test-edge-internal-secret".into(),
        cookie_isolation: false,
        cookie_prefix: "__Host-n.".into(),
        cf_api_token: None,
        cf_zone_id: None,
        cf_api_base: "https://api.cloudflare.com".into(),
        cf_fallback_host: None,
        accepted_config_keys: DEFAULT_ACCEPTED_CONFIG_KEYS
            .iter()
            .map(|k| k.to_string())
            .collect(),
        publish_gate_url: None,
        publish_gate_secret: None,
        publish_gate_timeout_secs: 10,
        publish_gate_on_error: PublishGateOnError::Deny,
        edge: EdgeLimits::default(),
        void_proxy: VoidProxyConfig::default(),
        void_sandbox_max_concurrent: 4,
        void_sandbox_bundle_dir: "/opt/noite/void-sandbox".into(),
        telemetry_disabled: false,
        do_not_track: false,
        update_check_disabled: false,
        sandbox_disabled: false,
        sandbox_engine: ContainerEngine::Docker,
        farol_sandbox: FarolSandboxPolicy::default(),
        deploy_probe_path: "/".into(),
        deploy_probe_timeout_s: 30,
        missing_bundle_grace_s: 900,
        auth_rate_per_min: 10_000,
        env_problems: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copied `.env.example` must trip the dev-key boot guard on a public
    /// domain: its store keys are the placeholders `validate` knows (audit
    /// N-5, it once shipped different ones that passed the guard).
    #[test]
    fn env_example_store_keys_are_the_guarded_dev_defaults() {
        let example = include_str!("../../../.env.example");
        let value = |key: &str| {
            example
                .lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
                .unwrap_or_else(|| panic!("{key} missing from .env.example"))
        };
        assert_eq!(value("RUSTFS_ACCESS_KEY"), DEV_S3_ACCESS_KEY);
        assert_eq!(value("RUSTFS_SECRET_KEY"), DEV_S3_SECRET_KEY);
    }

    /// The endpoint keeps its shape apart from userinfo: a plain endpoint
    /// passes through byte-identical, credentials are dropped (keeping a
    /// configured trailing slash or path), and garbage passes through to
    /// fail loudly where it is used.
    #[test]
    fn endpoint_userinfo_is_stripped_nothing_else() {
        assert_eq!(
            strip_endpoint_userinfo("http://rustfs:9000"),
            "http://rustfs:9000"
        );
        assert_eq!(
            strip_endpoint_userinfo("http://user:pass@rustfs:9000"),
            "http://rustfs:9000"
        );
        assert_eq!(
            strip_endpoint_userinfo("https://user@store.example:9443/prefix/"),
            "https://store.example:9443/prefix/"
        );
        assert_eq!(strip_endpoint_userinfo("not a url"), "not a url");
    }

    #[test]
    fn auto_https_explicit_off_wins() {
        for raw in ["off", "0", "false"] {
            assert!(!parse_auto_https(Some(raw), "noite.now"));
        }
    }

    #[test]
    fn auto_https_explicit_on_wins() {
        assert!(parse_auto_https(Some("on"), "localhost"));
    }

    #[test]
    fn auto_https_empty_value_is_unset() {
        // Compose renders `CADDY_AUTO_HTTPS: ""` when the operator leaves it
        // unset, which must fall back to the domain default — not force on.
        assert!(!parse_auto_https(Some(""), "localhost"));
        assert!(parse_auto_https(Some(""), "noite.now"));
        assert!(!parse_auto_https(Some("  "), "localhost"));
    }

    #[test]
    fn edge_auth_requires_an_absolute_socket_and_secret() {
        with_env(&[], || {
            let mut problems = Vec::new();
            assert!(parse_edge_auth("/.noite", &mut problems).is_none());
            assert!(problems.is_empty(), "unset hook is not a problem");
        });
        with_env(
            &[("NOITE_EDGE_AUTH_SOCKET", "/run/noite-auth/edge.sock")],
            || {
                let mut problems = Vec::new();
                assert!(parse_edge_auth("/.noite", &mut problems).is_none());
                assert!(
                    problems
                        .iter()
                        .any(|p| p.contains("NOITE_EDGE_AUTH_SECRET")),
                    "{problems:?}"
                );
            },
        );
        with_env(&[("NOITE_EDGE_AUTH_SECRET", "s")], || {
            let mut problems = Vec::new();
            assert!(parse_edge_auth("/.noite", &mut problems).is_none());
            assert!(
                problems
                    .iter()
                    .any(|p| p.contains("NOITE_EDGE_AUTH_SOCKET")),
                "{problems:?}"
            );
        });
        with_env(
            &[
                ("NOITE_EDGE_AUTH_SOCKET", "/run/noite-auth/edge.sock"),
                ("NOITE_EDGE_AUTH_SECRET", "hook-secret"),
            ],
            || {
                let mut problems = Vec::new();
                let cfg = parse_edge_auth("/.noite", &mut problems).expect("hook config");
                assert!(problems.is_empty(), "{problems:?}");
                assert_eq!(cfg.socket, "/run/noite-auth/edge.sock");
                assert_eq!(cfg.timeout_ms, 2_000);
                assert_eq!(cfg.challenge_path, "/.noite/auth");
                assert!(cfg.report_path.is_empty());
                assert!(cfg.cookies.is_empty());
                // Debug never renders the secret or the socket path.
                let debug = format!("{cfg:?}");
                assert!(!debug.contains("hook-secret"), "{debug}");
                assert!(!debug.contains("edge.sock"), "{debug}");
            },
        );
        for (name, socket) in [
            ("relative", "run/edge.sock"),
            ("parent", "/run/../edge.sock"),
            ("dot", "/run/./edge.sock"),
            ("empty", ""),
        ] {
            with_env(
                &[
                    ("NOITE_EDGE_AUTH_SOCKET", socket),
                    ("NOITE_EDGE_AUTH_SECRET", "hook-secret"),
                ],
                || {
                    let mut problems = Vec::new();
                    assert!(
                        parse_edge_auth("/.noite", &mut problems).is_none(),
                        "{name} accepted"
                    );
                    assert!(
                        problems
                            .iter()
                            .any(|p| p.contains("NOITE_EDGE_AUTH_SOCKET")),
                        "{name}: {problems:?}"
                    );
                },
            );
        }
    }

    #[test]
    fn cf_fallback_host_parses_as_a_dns_hostname() {
        assert_eq!(parse_cf_fallback_host(None).unwrap(), None);
        assert_eq!(parse_cf_fallback_host(Some("")).unwrap(), None);
        assert_eq!(parse_cf_fallback_host(Some("  ")).unwrap(), None);
        assert_eq!(
            parse_cf_fallback_host(Some(" Fallback.Example.COM. ")).unwrap(),
            Some("fallback.example.com".to_string())
        );
        for bad in [
            "not a host",
            "https://fallback.example.com",
            "fallback.example.com:443",
            "-bad.example.com",
            "192.0.2.1",
            "localhost",
        ] {
            assert!(
                parse_cf_fallback_host(Some(bad)).is_err(),
                "{bad:?} must refuse"
            );
        }
    }

    #[test]
    fn edge_auth_report_path_is_an_optional_canonical_subpath() {
        let base = [
            ("NOITE_EDGE_AUTH_SOCKET", "/run/noite-auth/edge.sock"),
            ("NOITE_EDGE_AUTH_SECRET", "hook-secret"),
        ];
        with_env(
            &[
                base[0],
                base[1],
                ("NOITE_EDGE_AUTH_REPORT_PATH", "/.noite/report"),
            ],
            || {
                let mut problems = Vec::new();
                let cfg = parse_edge_auth("/.noite", &mut problems).expect("hook config");
                assert!(problems.is_empty(), "{problems:?}");
                assert_eq!(cfg.report_path, "/.noite/report");
                assert_eq!(cfg.challenge_path, "/.noite/auth");
            },
        );
        for (name, path) in [
            ("outside prefix", "/report"),
            ("prefix root", "/.noite"),
            ("parent", "/.noite/../report"),
            ("encoded", "/.noite/%72eport"),
            ("double slash", "/.noite//report"),
            ("query", "/.noite/report?x=1"),
            ("dot", "/.noite/./report"),
            ("space", "/.noite/a b"),
        ] {
            with_env(
                &[base[0], base[1], ("NOITE_EDGE_AUTH_REPORT_PATH", path)],
                || {
                    let mut problems = Vec::new();
                    let _ = parse_edge_auth("/.noite", &mut problems);
                    assert!(
                        problems
                            .iter()
                            .any(|p| p.contains("NOITE_EDGE_AUTH_REPORT_PATH")),
                        "{name}: {problems:?}"
                    );
                },
            );
        }
        with_env(
            &[
                base[0],
                base[1],
                ("NOITE_EDGE_AUTH_CHALLENGE_PATH", "/.noite/auth"),
                ("NOITE_EDGE_AUTH_REPORT_PATH", "/.noite/auth"),
            ],
            || {
                let mut problems = Vec::new();
                let _ = parse_edge_auth("/.noite", &mut problems);
                assert!(
                    problems.iter().any(|p| p.contains("must differ")),
                    "{problems:?}"
                );
            },
        );
        // Inert without the socket/secret pair, and never silently dropped.
        with_env(&[("NOITE_EDGE_AUTH_REPORT_PATH", "/.noite/report")], || {
            let mut problems = Vec::new();
            assert!(parse_edge_auth("/.noite", &mut problems).is_none());
            assert!(
                problems
                    .iter()
                    .any(|p| p.contains("NOITE_EDGE_AUTH_REPORT_PATH")),
                "{problems:?}"
            );
        });
    }

    #[test]
    fn edge_auth_refuses_an_insecure_socket_parent() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("noite-edge-auth-parent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        let socket = dir.join("edge.sock").to_string_lossy().into_owned();
        with_env(
            &[
                ("NOITE_EDGE_AUTH_SOCKET", &socket),
                ("NOITE_EDGE_AUTH_SECRET", "hook-secret"),
            ],
            || {
                let mut problems = Vec::new();
                let _ = parse_edge_auth("/.noite", &mut problems);
                assert!(
                    problems.iter().any(|p| p.contains("parent")),
                    "{problems:?}"
                );
            },
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edge_auth_owner_policy_and_parse() {
        assert!(trusted_socket_owner(0, 1000, None));
        assert!(trusted_socket_owner(1000, 1000, None));
        assert!(!trusted_socket_owner(10020, 0, None));
        assert!(trusted_socket_owner(10020, 0, Some(10020)));
        with_env(
            &[
                ("NOITE_EDGE_AUTH_SOCKET", "/run/noite-auth/edge.sock"),
                ("NOITE_EDGE_AUTH_SECRET", "hook-secret"),
                ("NOITE_EDGE_AUTH_OWNER", "1001"),
            ],
            || {
                let mut problems = Vec::new();
                let cfg = parse_edge_auth("/.noite", &mut problems).expect("hook config");
                assert!(problems.is_empty(), "{problems:?}");
                assert_eq!(cfg.owner_uid, Some(1001));
            },
        );
        with_env(&[("NOITE_EDGE_AUTH_OWNER", "1001")], || {
            let mut problems = Vec::new();
            assert!(parse_edge_auth("/.noite", &mut problems).is_none());
            assert!(!problems.is_empty());
        });
    }

    #[test]
    fn edge_auth_owner_cannot_name_a_tenant_uid() {
        let auth = |owner: u32| EdgeAuthConfig {
            socket: "/run/noite-auth/edge.sock".into(),
            secret: "s".into(),
            timeout_ms: 2000,
            cookies: Vec::new(),
            challenge_path: "/.noite/auth".into(),
            report_path: String::new(),
            owner_uid: Some(owner),
        };
        let mut cfg = config_for_tests();
        cfg.build_uid_base = Some(10030);
        cfg.build_uid_range = 1024;
        cfg.fleet_uid = Some(10020);
        assert!(cfg.validate().is_ok(), "baseline");
        cfg.edge_auth = Some(auth(10030));
        assert!(cfg.validate().is_err(), "owner inside the build range");
        cfg.edge_auth = Some(auth(10020));
        assert!(cfg.validate().is_err(), "owner is the fleet uid");
        cfg.tenancy = Tenancy::Cloud;
        cfg.app_uid_base = Some(APP_UID_BASE);
        cfg.edge_auth = Some(auth(APP_UID_BASE + 1));
        assert!(cfg.validate().is_err(), "owner inside the app range");
        cfg.edge_auth = Some(auth(20000));
        assert!(cfg.validate().is_ok(), "owner outside every tenant range");
    }

    #[test]
    fn edge_auth_reserves_host_locked_cookies_and_a_bounded_challenge() {
        with_env(
            &[
                ("NOITE_EDGE_AUTH_SOCKET", "/run/noite-auth/edge.sock"),
                ("NOITE_EDGE_AUTH_SECRET", "hook-secret"),
                (
                    "NOITE_EDGE_AUTH_COOKIES",
                    "__Host-outer-access, __Host-outer-age",
                ),
                ("NOITE_EDGE_AUTH_CHALLENGE_PATH", "/.noite/auth"),
                ("NOITE_EDGE_AUTH_TIMEOUT_MS", "1500"),
            ],
            || {
                let mut problems = Vec::new();
                let cfg = parse_edge_auth("/.noite", &mut problems).expect("hook config");
                assert!(problems.is_empty(), "{problems:?}");
                assert_eq!(cfg.cookies.len(), 2);
                assert_eq!(cfg.timeout_ms, 1500);
                assert_eq!(cfg.challenge_path, "/.noite/auth");
            },
        );
        for (name, cookies, challenge, timeout) in [
            ("non-host cookie", "session", "/.noite/auth", "2000"),
            (
                "duplicate cookie",
                "__Host-a,__Host-a",
                "/.noite/auth",
                "2000",
            ),
            ("outside prefix", "__Host-a", "/auth", "2000"),
            ("traversal", "__Host-a", "/.noite/../auth", "2000"),
            ("encoded", "__Host-a", "/.noite/%2f/auth", "2000"),
            ("space", "__Host-a", "/.noite/a b", "2000"),
            ("control", "__Host-a", "/.noite/a\tb", "2000"),
            ("empty challenge", "__Host-a", "/", "2000"),
            ("short timeout", "__Host-a", "/.noite/auth", "10"),
            ("long timeout", "__Host-a", "/.noite/auth", "20000"),
        ] {
            with_env(
                &[
                    ("NOITE_EDGE_AUTH_SOCKET", "/run/noite-auth/edge.sock"),
                    ("NOITE_EDGE_AUTH_SECRET", "hook-secret"),
                    ("NOITE_EDGE_AUTH_COOKIES", cookies),
                    ("NOITE_EDGE_AUTH_CHALLENGE_PATH", challenge),
                    ("NOITE_EDGE_AUTH_TIMEOUT_MS", timeout),
                ],
                || {
                    let mut problems = Vec::new();
                    parse_edge_auth("/.noite", &mut problems);
                    assert!(!problems.is_empty(), "{name} accepted");
                },
            );
        }
    }

    #[test]
    fn extra_hosts_split_and_trim() {
        assert!(parse_host_list("").is_empty());
        assert_eq!(
            parse_host_list("a.example.com, b.example.com,,"),
            vec!["a.example.com", "b.example.com"]
        );
    }

    #[test]
    fn auto_https_defaults_by_domain() {
        assert!(!parse_auto_https(None, "localhost"));
        // The dev stack's `*.localhost` base is a loopback, plain-http install
        // exactly like bare `localhost`.
        assert!(!parse_auto_https(None, "noite.localhost"));
        assert!(parse_auto_https(None, "noite.now"));
    }

    #[test]
    fn localhost_family_is_detected() {
        for domain in [
            "localhost",
            "LOCALHOST",
            "localhost.",
            "noite.localhost",
            " app.noite.localhost ",
        ] {
            assert!(
                is_localhost_domain(domain),
                "{domain:?} is the localhost family"
            );
        }
        for domain in [
            "noite.now",
            "noite.local",
            "notlocalhost",
            "localhost.noite.now",
            "noite.now.local",
            "",
        ] {
            assert!(
                !is_localhost_domain(domain),
                "{domain:?} is not the localhost family"
            );
        }
    }

    #[test]
    fn tenancy_defaults_single_on_the_localhost_family() {
        assert_eq!(parse_tenancy(None, "localhost"), Ok(Tenancy::Single));
        assert_eq!(parse_tenancy(None, "noite.localhost"), Ok(Tenancy::Single));
        assert_eq!(parse_tenancy(None, "noite.now"), Ok(Tenancy::Multi));
        assert_eq!(
            parse_tenancy(Some("multi"), "noite.localhost"),
            Ok(Tenancy::Multi)
        );
        assert_eq!(
            parse_tenancy(Some("single"), "noite.now"),
            Ok(Tenancy::Single)
        );
    }

    #[test]
    fn tenancy_cloud_is_explicit_opt_in() {
        // Cloud is never the default: strangers need an explicit decision.
        assert_eq!(parse_tenancy(None, "noite.now"), Ok(Tenancy::Multi));
        assert_eq!(
            parse_tenancy(Some("cloud"), "noite.now"),
            Ok(Tenancy::Cloud)
        );
        assert_eq!(
            parse_tenancy(Some("cloud"), "noite.localhost"),
            Ok(Tenancy::Cloud)
        );
        assert_eq!(
            parse_tenancy(Some(" CLOUD "), "noite.now"),
            Ok(Tenancy::Cloud)
        );
        // Retired profile names are rejected, never aliased.
        for invalid in ["hosted", " HOSTED ", "cloudy"] {
            assert!(
                parse_tenancy(Some(invalid), "noite.now").is_err(),
                "{invalid}"
            );
        }
        assert!(Tenancy::Cloud.enforces_isolation());
        assert!(Tenancy::Cloud.is_cloud());
        assert!(Tenancy::Multi.enforces_isolation());
        assert!(!Tenancy::Multi.is_cloud());
        assert!(!Tenancy::Single.enforces_isolation());
    }

    #[test]
    fn invalid_tenancy_refuses_boot() {
        for value in ["hosted", "bogus"] {
            with_env(&[("NOITE_TENANCY", value)], || {
                let error = Config::from_env().expect_err("unknown tenancy must refuse boot");
                assert!(
                    format!("{error:#}").contains("NOITE_TENANCY"),
                    "the refusal names the variable: {error:#}"
                );
            });
        }
    }

    #[test]
    fn cloud_tenancy_validates_its_uid_range() {
        let mut cfg = config_for_tests();
        cfg.tenancy = Tenancy::Cloud;
        // The test cfg carries no app range: cloud refuses without one.
        assert!(cfg.validate().is_err(), "cloud without an app range");
        cfg.app_uid_base = Some(APP_UID_BASE);
        assert!(cfg.validate().is_ok(), "cloud with the default range");
        // The per-project range must not take another range's uids.
        cfg.app_uid_base = Some(10030);
        cfg.app_uid_range = 1024;
        assert!(cfg.validate().is_err(), "app range over build range");
        cfg.app_uid_base = Some(10020);
        cfg.app_uid_range = 1;
        assert!(cfg.validate().is_err(), "app range over fleet uid");
        // System users stay out of the tenant range.
        cfg.app_uid_base = Some(999);
        assert!(cfg.validate().is_err(), "app range under 100000");
        cfg.app_uid_base = Some(APP_UID_BASE);
        cfg.app_uid_range = 1_000_000;
        assert!(cfg.validate().is_err(), "app range past 600000");
        // Zero range refuses in every mode.
        cfg.app_uid_range = 0;
        assert!(cfg.validate().is_err(), "empty app range");
    }

    #[test]
    fn cloud_tenancy_refuses_root_bucket_credentials() {
        let store = StoreAccess {
            endpoint: "http://rustfs:9000".into(),
            identity_endpoint: "http://rustfs:9000".into(),
            region: "us-east-1".into(),
            access_key: "key".into(),
            secret_key: "secret".into(),
        };
        let mut cfg = config_for_tests();
        cfg.tenancy = Tenancy::Cloud;
        cfg.app_uid_base = Some(APP_UID_BASE);
        // `auto` against an unidentified store is undecided here: the boot
        // probe decides, and main.rs re-checks with the same helper.
        assert!(cfg.validate().is_ok(), "undecided auto still validates");
        assert!(
            cfg.cloud_credentials_refusal().is_some(),
            "the unresolved case refuses once the probe has run"
        );
        cfg.credentials = Credentials::configure(ProviderSetting::Rustfs, &store, "noite");
        assert!(cfg.validate().is_ok(), "scoped credentials boot");
        assert!(cfg.cloud_credentials_refusal().is_none());
        // Explicit root, and R2 with no temporary-credentials inputs, both
        // resolve to root and refuse instead of booting with warnings.
        for root in [
            Credentials::Root {
                reason: "NOITE_CREDENTIAL_PROVIDER=root".into(),
            },
            Credentials::configure(ProviderSetting::R2, &store, "noite"),
        ] {
            cfg.credentials = root;
            let error = cfg.validate().expect_err("cloud refuses root keys");
            let message = format!("{error:#}");
            assert!(
                message.contains("NOITE_TENANCY=cloud requires prefix-scoped bucket credentials"),
                "{message}"
            );
            assert!(
                message.contains("NOITE_R2_API_TOKEN"),
                "the refusal names the R2 fix: {message}"
            );
            assert!(cfg.cloud_credentials_refusal().is_some());
        }
        // Outside cloud the same provider is the explicit, warned mode.
        for tenancy in [Tenancy::Multi, Tenancy::Single] {
            cfg.tenancy = tenancy;
            assert!(
                cfg.validate().is_ok(),
                "{} keeps the root mode",
                tenancy.as_str()
            );
            assert!(cfg.cloud_credentials_refusal().is_none());
        }
    }

    #[test]
    fn state_prefix_trailing_slash_is_normalized() {
        with_env(&[("NOITE_STATE_PATH_PREFIX", "/.outer/")], || {
            let cfg = Config::from_env().expect("state prefix");
            assert_eq!(cfg.state_path_prefix, "/.outer");
        });
        with_env(&[("NOITE_STATE_PATH_PREFIX", "/")], || {
            assert!(Config::from_env().is_err(), "the whole site is reserved");
        });
    }

    #[test]
    fn transfer_destination_is_blank_or_a_complete_origin() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("blank transfer destination boots");
            assert!(cfg.transfer_destination.is_none());
        });
        with_env(
            &[
                (
                    "NOITE_TRANSFER_DEST_ENDPOINT",
                    "HTTPS://S3.Example.COM:443/",
                ),
                ("NOITE_TRANSFER_DEST_ACCESS_KEY_ID", "id"),
                ("NOITE_TRANSFER_DEST_SECRET_ACCESS_KEY", "secret"),
                ("NOITE_TRANSFER_DEST_REGION", "eu-west-1"),
            ],
            || {
                let cfg = Config::from_env().expect("complete destination boots");
                let destination = cfg.transfer_destination.expect("configured");
                assert_eq!(destination.endpoint, "https://s3.example.com");
                assert_eq!(destination.region, "eu-west-1");
            },
        );

        with_env(
            &[("NOITE_TRANSFER_DEST_ENDPOINT", "https://s3.example.com")],
            || {
                let error = Config::from_env().expect_err("a partial set fails closed");
                assert!(
                    format!("{error:#}").contains("must all be set"),
                    "{error:#}"
                );
            },
        );
        with_env(&[("NOITE_TRANSFER_DEST_SESSION_TOKEN", "token")], || {
            let error = Config::from_env().expect_err("a lone token fails closed");
            assert!(
                format!("{error:#}").contains("NOITE_TRANSFER_DEST_SESSION_TOKEN"),
                "{error:#}"
            );
        });

        for endpoint in [
            "https://s3.example.com/bucket",
            "https://s3.example.com?query=1",
            "https://s3.example.com#fragment",
            "https://user:pass@s3.example.com",
            "ftp://s3.example.com",
        ] {
            with_env(
                &[
                    ("NOITE_TRANSFER_DEST_ENDPOINT", endpoint),
                    ("NOITE_TRANSFER_DEST_ACCESS_KEY_ID", "id"),
                    ("NOITE_TRANSFER_DEST_SECRET_ACCESS_KEY", "secret"),
                ],
                || {
                    let error = Config::from_env().expect_err("not an endpoint origin");
                    assert!(
                        format!("{error:#}").contains("NOITE_TRANSFER_DEST_ENDPOINT"),
                        "names the var for {endpoint:?}: {error:#}"
                    );
                },
            );
        }
    }

    #[test]
    fn transfer_scratch_is_blank_or_a_complete_dedicated_grant() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("blank scratch boots");
            assert!(cfg.transfer_scratch.is_none());
        });
        with_env(
            &[
                ("NOITE_TRANSFER_SCRATCH_ENDPOINT", "HTTP://RUSTFS:9000/"),
                ("NOITE_TRANSFER_SCRATCH_BUCKET", "scratch"),
                ("NOITE_TRANSFER_SCRATCH_PREFIX", "d1/"),
                ("NOITE_TRANSFER_SCRATCH_REGION", "eu-west-1"),
            ],
            || {
                let cfg = Config::from_env().expect("complete scratch boots");
                let scratch = cfg.transfer_scratch.expect("configured");
                assert_eq!(scratch.endpoint, "http://rustfs:9000");
                assert_eq!(scratch.bucket, "scratch");
                assert_eq!(scratch.prefix, "d1");
                assert_eq!(scratch.region, "eu-west-1");
            },
        );
        with_env(
            &[("NOITE_TRANSFER_SCRATCH_ENDPOINT", "https://s3.example.com")],
            || {
                let error = Config::from_env().expect_err("a partial set fails closed");
                assert!(
                    format!("{error:#}").contains("NOITE_TRANSFER_SCRATCH_ENDPOINT"),
                    "{error:#}"
                );
            },
        );
        for prefix in ["/absolute", "a//b", "a/../b", "a b", "d1\\"] {
            with_env(
                &[
                    ("NOITE_TRANSFER_SCRATCH_ENDPOINT", "https://s3.example.com"),
                    ("NOITE_TRANSFER_SCRATCH_BUCKET", "scratch"),
                    ("NOITE_TRANSFER_SCRATCH_PREFIX", prefix),
                ],
                || {
                    let error = Config::from_env().expect_err("not a path-safe prefix");
                    assert!(
                        format!("{error:#}").contains("NOITE_TRANSFER_SCRATCH_PREFIX"),
                        "{prefix:?}: {error:#}"
                    );
                },
            );
        }
        // The runner's fleet bucket and root-key topology are refused: a
        // one-operation child key must be minted by a scoped provider.
        let mut cfg = config_for_tests();
        cfg.transfer_scratch = Some(TransferScratch {
            endpoint: cfg.s3_endpoint.clone(),
            bucket: cfg.s3_bucket.clone(),
            prefix: "d1".into(),
            region: "us-east-1".into(),
        });
        cfg.credentials = Credentials::Root {
            reason: "test".into(),
        };
        let error = cfg
            .validate()
            .expect_err("root keys and the fleet bucket are refused");
        let message = format!("{error:#}");
        assert!(
            message.contains("dedicated bucket") && message.contains("scoped credential provider"),
            "{message}"
        );

        let mut cfg = config_for_tests();
        cfg.transfer_scratch = Some(TransferScratch {
            endpoint: "https://elsewhere.example".into(),
            bucket: "scratch".into(),
            prefix: "d1".into(),
            region: "us-east-1".into(),
        });
        let error = cfg
            .validate()
            .expect_err("a different store endpoint is refused");
        assert!(
            format!("{error:#}").contains("provider's endpoint"),
            "{error:#}"
        );
    }

    #[test]
    fn transfer_source_hosts_parse_and_default_to_configured_endpoints() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("defaults boot");
            assert!(cfg.transfer_source_hosts.is_empty());
            assert!(transfer_source_host_allowed(&cfg, "rustfs", 9000));
            assert!(!transfer_source_host_allowed(&cfg, "evil.example", 80));
        });
        with_env(
            &[(
                "NOITE_TRANSFER_SOURCE_HOSTS",
                "Artifact.Example:9443, host-second, [::1]:9000",
            )],
            || {
                let cfg = Config::from_env().expect("allowlist boots");
                assert_eq!(
                    cfg.transfer_source_hosts,
                    vec![
                        TransferSourceHost {
                            host: "artifact.example".into(),
                            port: Some(9443),
                        },
                        TransferSourceHost {
                            host: "host-second".into(),
                            port: None,
                        },
                        TransferSourceHost {
                            host: "[::1]".into(),
                            port: Some(9000),
                        },
                    ]
                );
                assert!(transfer_source_host_allowed(&cfg, "artifact.example", 9443));
                assert!(!transfer_source_host_allowed(
                    &cfg,
                    "artifact.example",
                    9000
                ));
                // A bare host allows any port.
                assert!(transfer_source_host_allowed(&cfg, "host-second", 8090));
            },
        );
        with_env(
            &[("NOITE_TRANSFER_SOURCE_HOSTS", "https://evil.example")],
            || {
                let error = Config::from_env().expect_err("a URL is not a host");
                assert!(
                    format!("{error:#}").contains("NOITE_TRANSFER_SOURCE_HOSTS"),
                    "{error:#}"
                );
            },
        );
    }

    #[test]
    fn transfer_import_limits_are_bounded_and_conservative() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("defaults boot");
            assert_eq!(cfg.transfer_import.max_objects, 100_000);
            assert_eq!(cfg.transfer_import.max_bytes, 100 * 1024 * 1024 * 1024);
            assert_eq!(cfg.transfer_import.deadline_secs, 1_800);
        });
        with_env(
            &[
                ("NOITE_TRANSFER_IMPORT_MAX_OBJECTS", "1234"),
                ("NOITE_TRANSFER_IMPORT_MAX_BYTES", "4096"),
                ("NOITE_TRANSFER_IMPORT_DEADLINE_SECS", "900"),
            ],
            || {
                let cfg = Config::from_env().expect("explicit bounds boot");
                assert_eq!(cfg.transfer_import.max_objects, 1234);
                assert_eq!(cfg.transfer_import.max_bytes, 4096);
                assert_eq!(cfg.transfer_import.deadline_secs, 900);
            },
        );
        // A deadline past the stale-claim lease refuses the boot: a live
        // import must not outlive the reclaim window.
        with_env(&[("NOITE_TRANSFER_IMPORT_DEADLINE_SECS", "7200")], || {
            let error = Config::from_env().expect_err("an out-of-lease deadline refuses");
            assert!(
                format!("{error:#}").contains("NOITE_TRANSFER_IMPORT_DEADLINE_SECS"),
                "{error:#}"
            );
        });
        with_env(&[("NOITE_TRANSFER_IMPORT_MAX_OBJECTS", "0")], || {
            let error = Config::from_env().expect_err("zero objects is a boot problem");
            assert!(
                format!("{error:#}").contains("NOITE_TRANSFER_IMPORT_MAX_OBJECTS"),
                "{error:#}"
            );
        });
    }

    #[test]
    fn caddy_admin_url_must_stay_loopback() {
        let mut cfg = config_for_tests();
        assert!(cfg.validate().is_ok(), "default loopback admin URL");
        for bad in [
            "http://caddy.example:2019",
            "https://127.0.0.1:2019",
            "http://user:pass@127.0.0.1:2019",
            "unix//run/caddy/admin.sock",
            "not a url",
        ] {
            cfg.caddy_admin_url = bad.into();
            assert!(cfg.validate().is_err(), "accepted {bad:?}");
        }
        cfg.caddy_admin_url = "http://[::1]:2019".into();
        assert!(cfg.validate().is_ok(), "IPv6 loopback admin URL");
    }

    #[test]
    fn external_ingress_requires_a_trusted_uid_outside_tenant_ranges() {
        let mut cfg = config_for_tests();
        cfg.external_ingress = true;
        // Single has no uid separation and installs no egress table.
        assert!(cfg.validate().is_err(), "external ingress in single");
        cfg.tenancy = Tenancy::Multi;
        assert!(cfg.validate().is_err(), "multis without a build range");
        cfg.build_uid_base = Some(BUILD_UID_BASE);
        cfg.fleet_uid = Some(10020);
        assert!(cfg.validate().is_err(), "missing trusted uid");
        cfg.external_ingress_uids = vec![0];
        assert!(cfg.validate().is_err(), "root trusted uid");
        cfg.external_ingress_uids = vec![BUILD_UID_BASE + 1];
        assert!(
            cfg.validate().is_err(),
            "trusted uid inside the build range"
        );
        cfg.external_ingress_uids = vec![cfg.fleet_uid.unwrap()];
        assert!(cfg.validate().is_err(), "trusted uid is the fleet uid");
        cfg.external_ingress_uids = vec![20000];
        assert!(cfg.validate().is_ok(), "trusted uid outside tenant ranges");
        cfg.external_ingress_uids = vec![20000, 20001];
        assert!(
            cfg.validate().is_ok(),
            "trusted uid list outside tenant ranges"
        );
        cfg.external_ingress_uids = vec![20000, BUILD_UID_BASE + 1];
        assert!(
            cfg.validate().is_err(),
            "second trusted uid inside the build range"
        );
        cfg.external_ingress_uids = vec![20000, 20000];
        assert!(cfg.validate().is_err(), "repeated trusted uid");
        cfg.external_ingress_uids = vec![20000, 0];
        assert!(cfg.validate().is_err(), "root among the trusted uids");

        let mut cloud = config_for_tests();
        cloud.tenancy = Tenancy::Cloud;
        cloud.app_uid_base = Some(APP_UID_BASE);
        cloud.external_ingress = true;
        cloud.external_ingress_uids = vec![APP_UID_BASE + 7];
        assert!(
            cloud.validate().is_err(),
            "trusted uid inside the app range"
        );
        cloud.external_ingress_uids = vec![20000];
        assert!(cloud.validate().is_ok(), "trusted uid outside every range");

        let mut stray = config_for_tests();
        stray.external_ingress_uids = vec![20000];
        assert!(
            stray.validate().is_err(),
            "uid set without external ingress"
        );
    }

    #[test]
    fn external_ingress_uid_list_parses_in_order_and_rejects_repeats() {
        assert_eq!(
            parse_external_ingress_uid_list(None).unwrap(),
            Vec::<u32>::new()
        );
        assert_eq!(
            parse_external_ingress_uid_list(Some("")).unwrap(),
            Vec::<u32>::new()
        );
        assert_eq!(
            parse_external_ingress_uid_list(Some("none")).unwrap(),
            Vec::<u32>::new()
        );
        // The pre-list shape: one uid parses exactly as before.
        assert_eq!(
            parse_external_ingress_uid_list(Some("1001")).unwrap(),
            vec![1001]
        );
        // Order preserved: the first entry stays the primary uid.
        assert_eq!(
            parse_external_ingress_uid_list(Some("1001,999")).unwrap(),
            vec![1001, 999]
        );
        assert_eq!(
            parse_external_ingress_uid_list(Some(" 1001 , 999 ")).unwrap(),
            vec![1001, 999]
        );
        for bad in [
            "1001,1001",
            "1001,,999",
            "1001,",
            ",1001",
            "1001,abc",
            "-1,999",
        ] {
            assert!(
                parse_external_ingress_uid_list(Some(bad)).is_err(),
                "accepted {bad:?}"
            );
        }
    }

    #[test]
    fn cookie_isolation_defaults_on_for_multi_and_cloud() {
        // Hostile strangers share base domains in every multi-tenant mode:
        // multi and cloud boot isolated unless the operator opts out.
        with_env(&[("NOITE_TENANCY", "cloud")], || {
            let cfg = Config::from_env().expect("cloud boots");
            assert!(cfg.cookie_isolation, "cloud defaults to isolation on");
        });
        with_env(&[("NOITE_TENANCY", "multi")], || {
            let cfg = Config::from_env().expect("multi boots");
            assert!(cfg.cookie_isolation, "multi defaults to isolation on");
        });
        // Single is one operator's own apps: opt-in only, as before.
        with_env(&[], || {
            let cfg = Config::from_env().expect("defaults boot");
            assert!(!cfg.cookie_isolation, "single stays opt-in");
        });
        // Explicit opt-out boots in either multi-tenant mode (the boot log
        // warns, `/ready` reports); explicit opt-in works in single; garbage
        // refuses the boot.
        with_env(
            &[("NOITE_TENANCY", "cloud"), ("NOITE_COOKIE_ISOLATION", "0")],
            || {
                let cfg = Config::from_env().expect("explicit opt-out boots");
                assert!(!cfg.cookie_isolation);
            },
        );
        with_env(
            &[
                ("NOITE_TENANCY", "multi"),
                ("NOITE_COOKIE_ISOLATION", "off"),
            ],
            || {
                let cfg = Config::from_env().expect("explicit multi opt-out boots");
                assert!(!cfg.cookie_isolation);
            },
        );
        with_env(&[("NOITE_COOKIE_ISOLATION", "yes")], || {
            let cfg = Config::from_env().expect("explicit single opt-in boots");
            assert!(cfg.cookie_isolation);
        });
        with_env(
            &[
                ("NOITE_TENANCY", "cloud"),
                ("NOITE_COOKIE_ISOLATION", "bogus"),
            ],
            || {
                let error = Config::from_env().expect_err("garbage must not boot");
                assert!(
                    format!("{error:#}").contains("NOITE_COOKIE_ISOLATION"),
                    "the refusal names the flag: {error:#}"
                );
            },
        );
    }

    #[test]
    fn the_edge_sees_clients_on_a_dev_base() {
        let mut cfg = config_for_tests();
        assert!(cfg.edge_sees_clients(), "bare localhost dev");
        cfg.base_domain = "noite.localhost".into();
        assert!(cfg.edge_sees_clients(), "a *.localhost dev base");
        cfg.base_domain = "noite.now".into();
        cfg.auto_https = true;
        assert!(cfg.edge_sees_clients(), "TLS terminated here");
        cfg.auto_https = false;
        assert!(!cfg.edge_sees_clients(), "behind a proxy, no trusted list");
        cfg.tunnel_ingress = true;
        assert!(
            cfg.edge_sees_clients(),
            "tunnel install: the render trusts the loopback hop and reads CF-Connecting-IP"
        );
        cfg.tunnel_ingress = false;
        cfg.external_ingress = true;
        assert!(
            cfg.edge_sees_clients(),
            "external ingress: the loopback edge trusts the co-located product's X-Forwarded-For"
        );
    }

    /// Every numeric env var `from_env` parses strictly. Kept next to the
    /// parse sites so a new knob must add its name here too.
    const STRICT_NUMERIC_VARS: &[&str] = &[
        "HTTP_PORT",
        "HTTPS_PORT",
        "RUNNER_POLL_MS",
        "RUNNER_MAX_APPS_PER_USER",
        "RUNNER_MAX_ENVIRONMENTS_PER_APP",
        "RUNNER_MAX_ENVIRONMENTS",
        "RUNNER_FLEET_MAX_RSS_MB",
        "RUNNER_FLEET_MEMORY_MB",
        "RUNNER_FLEET_MEMORY_MAX_MB",
        "RUNNER_FLEET_IDLE_EVICT_S",
        "RUNNER_FLEET_LEASE_TTL_MS",
        "RUNNER_FLEET_DEPLOY_POLL_S",
        "RUNNER_SLEEP_AFTER_H",
        "RUNNER_SLEEP_AFTER_MIN",
        "RUNNER_SLEEP_SWEEP_S",
        "RUNNER_WAKE_TIMEOUT_S",
        "RUNNER_FLEET_ASSET_CACHE_MB",
        "RUNNER_FLEET_LOCAL_CACHE_MB",
        "RUNNER_FLEET_SPAWN_BATCH",
        "RUNNER_BUILD_CONCURRENCY",
        "RUNNER_BUILD_MEMORY_MB",
        "RUNNER_BUILD_SWAP_MB",
        "RUNNER_PRESSURE_PCT",
        "RUNNER_PRESSURE_IDLE_S",
        "RUNNER_PRESSURE_SWEEP_S",
        "RUNNER_VOID_CAS_GC_S",
        "RUNNER_VOID_CAS_RETENTION_S",
        "RUNNER_VOID_CAS_GC_BATCH",
        "RUNNER_VOID_ASSET_FALLBACK_DEPLOYS",
        "RUNNER_VOID_ASSET_FALLBACK_WINDOW_S",
        "NOITE_STOP_BUDGET_MS",
        "RUNNER_BUILD_MAX_MB",
        "RUNNER_BUILD_CACHE_MB",
        "RUNNER_BUILD_TIMEOUT_S",
        "RUNNER_TELEMETRY_RETENTION_DAYS",
        "RUNNER_OTEL_FLUSH_MS",
        "RUNNER_BUILD_UID_RANGE",
        "RUNNER_BUILD_UID_BASE",
        "RUNNER_FLEET_UID",
        "RUNNER_FLEET_GID",
        "NOITE_FLEET_PORTS",
        "NOITE_EDGE_RPM",
        "NOITE_EDGE_GIT_RPM",
        "NOITE_EDGE_UPLOAD_RPM",
        "NOITE_EDGE_APP_RPM",
        "RUNNER_WAKE_CONCURRENCY",
        "RUNNER_DEPLOY_PROBE_TIMEOUT_S",
        "NOITE_EDGE_AUTH_TIMEOUT_MS",
        "NOITE_EMAIL_MONTHLY_LIMIT",
        "NOITE_EMAIL_MINUTE_LIMIT",
    ];

    /// Run `f` with a hermetic env: every strictly-parsed numeric var
    /// cleared, `BASE_DOMAIN` pinned to the dev base, `NOITE_TENANCY`
    /// cleared (a test-set tenancy must not leak into later tests, and a
    /// caller-shell value must not leak in), then `set` applied.
    /// Holds `ENV_LOCK` throughout and restores everything after, so a
    /// parallel `from_env` elsewhere never observes the mutation.
    fn with_env(set: &[(&str, &str)], f: impl FnOnce()) {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        with_env_locked(set, f);
    }

    /// [`with_env`]'s body for a caller that already holds [`ENV_LOCK`]: a
    /// test that has to read, mutate and restore the same variable across
    /// several `with_env` calls keeps the lock for its whole run instead of
    /// handing another test the window between them.
    fn with_env_locked(set: &[(&str, &str)], f: impl FnOnce()) {
        let mut saved: Vec<(&str, Option<String>)> = Vec::new();
        for key in STRICT_NUMERIC_VARS
            .iter()
            .copied()
            .chain(["BASE_DOMAIN", "NOITE_TENANCY"])
            // The Void proxy/sandbox sections read these; a test-set value
            // must not leak into a parallel `from_env`.
            .chain([
                "NOITE_SMTP_HOST",
                "NOITE_SMTP_PORT",
                "NOITE_SMTP_SECURITY",
                "NOITE_SMTP_USERNAME",
                "NOITE_SMTP_PASSWORD",
                "NOITE_EMAIL_DOMAIN",
                "NOITE_EMAIL_RECIPIENTS",
                "NOITE_AI_BASE_URL",
                "NOITE_AI_API_KEY",
                "NOITE_AI_MODELS",
                "NOITE_VOID_SANDBOX_MAX_CONCURRENT",
                "VOID_SANDBOX_BUNDLE_DIR",
                "RUNNER_CI",
                "RUNNER_CI_IMAGE",
                "RUNNER_CI_IMAGES",
                "RUNNER_CI_NETWORK",
                "RUNNER_CI_DOCKER_BIN",
                "RUNNER_FLEET_CPU_MAX",
                "NOITE_CREDENTIAL_PROVIDER",
                "NOITE_R2_ACCOUNT_ID",
                "NOITE_R2_API_TOKEN",
                "NOITE_R2_API_BASE",
                "NOITE_R2_CREDENTIAL_TTL_S",
                "NOITE_R2_PARENT_ACCESS_KEY_ID",
                "NOITE_TRANSFER_DEST_ENDPOINT",
                "NOITE_TRANSFER_DEST_ACCESS_KEY_ID",
                "NOITE_TRANSFER_DEST_SECRET_ACCESS_KEY",
                "NOITE_TRANSFER_DEST_REGION",
                "NOITE_TRANSFER_DEST_SESSION_TOKEN",
                "NOITE_TRANSFER_SCRATCH_ENDPOINT",
                "NOITE_TRANSFER_SCRATCH_BUCKET",
                "NOITE_TRANSFER_SCRATCH_PREFIX",
                "NOITE_TRANSFER_SCRATCH_REGION",
                "NOITE_TRANSFER_SOURCE_HOSTS",
                "NOITE_TRANSFER_IMPORT_MAX_OBJECTS",
                "NOITE_TRANSFER_IMPORT_MAX_BYTES",
                "NOITE_TRANSFER_IMPORT_DEADLINE_SECS",
                "NOITE_COOKIE_ISOLATION",
                "NOITE_STATE_PATH_PREFIX",
                "NOITE_EDGE_AUTH_SOCKET",
                "NOITE_EDGE_AUTH_SECRET",
                "NOITE_EDGE_AUTH_TIMEOUT_MS",
                "NOITE_EDGE_AUTH_COOKIES",
                "NOITE_EDGE_AUTH_CHALLENGE_PATH",
                "NOITE_EDGE_AUTH_REPORT_PATH",
                "NOITE_EDGE_AUTH_OWNER",
                "NOITE_EXTERNAL_INGRESS_UID",
                // The canary probe path reads a plain string var; a test-set
                // value must not leak into a parallel `from_env` either.
                "RUNNER_DEPLOY_PROBE_PATH",
            ])
        {
            saved.push((key, env::var(key).ok()));
            env::remove_var(key);
        }
        env::set_var("BASE_DOMAIN", "noite.localhost");
        // Cello refuses any `CELLD_*` setting: a test-set one must not leak
        // into a parallel `from_env`, so snapshot and clear the whole family
        // here (owned keys — the fixed chain above is `&'static str`).
        let stale: Vec<(String, Option<String>)> = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("CELLD_"))
            .map(|key| {
                let old = env::var(&key).ok();
                env::remove_var(&key);
                (key, old)
            })
            .collect();
        for (key, value) in set {
            env::set_var(key, value);
        }
        f();
        for (key, old) in saved {
            match old {
                Some(v) => env::set_var(key, v),
                None => env::remove_var(key),
            }
        }
        for (key, old) in stale {
            match old {
                Some(v) => env::set_var(&key, v),
                None => env::remove_var(&key),
            }
        }
    }

    #[test]
    fn ci_defaults_and_overrides() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("defaults boot");
            assert!(cfg.ci_enabled);
            assert_eq!(cfg.ci_default_image, "oven/bun:1.4.4");
            assert!(cfg
                .ci_allowed_images
                .iter()
                .any(|image| image == "oven/bun:1.4.4"));
            assert_eq!(cfg.ci_network, "bridge");
            assert_eq!(cfg.ci_docker_bin, "docker");
        });
        with_env(
            &[
                ("RUNNER_CI", "0"),
                ("RUNNER_CI_IMAGE", "node:24-bookworm-slim"),
                ("RUNNER_CI_IMAGES", "other:1"),
                ("RUNNER_CI_NETWORK", "none"),
                ("RUNNER_CI_DOCKER_BIN", "podman"),
            ],
            || {
                let cfg = Config::from_env().expect("overrides boot");
                assert!(!cfg.ci_enabled);
                assert_eq!(cfg.ci_default_image, "node:24-bookworm-slim");
                // The default image is always allowed, plus the explicit one.
                assert!(cfg
                    .ci_allowed_images
                    .iter()
                    .any(|image| image == "node:24-bookworm-slim"));
                assert!(cfg.ci_allowed_images.iter().any(|image| image == "other:1"));
                assert_eq!(cfg.ci_network, "none");
                assert_eq!(cfg.ci_docker_bin, "podman");
            },
        );
    }

    #[test]
    fn ci_bad_network_and_flag_are_boot_problems() {
        with_env(&[("RUNNER_CI_NETWORK", "host")], || {
            let error = Config::from_env().expect_err("a bad CI network must not boot");
            assert!(format!("{error:#}").contains("RUNNER_CI_NETWORK"));
        });
        with_env(&[("RUNNER_CI", "yes")], || {
            let error = Config::from_env().expect_err("a bad CI flag must not boot");
            assert!(format!("{error:#}").contains("RUNNER_CI"));
        });
    }

    #[test]
    fn with_env_seals_noite_tenancy_both_ways() {
        // A caller-shell value must not leak in, and a test-set value must
        // not leak out (NOITE_TENANCY sits outside STRICT_NUMERIC_VARS). The
        // whole test — the value it reads first, every `with_env` call, and
        // the restore — is one critical section: saving the initial value
        // outside `ENV_LOCK` let a parallel test's restore delete the value
        // this test had just set (`left: Err(NotPresent)` on a good day, a
        // tenancy leak into another test's `from_env` on a bad one).
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let initial = env::var("NOITE_TENANCY").ok();
        env::set_var("NOITE_TENANCY", "single");
        with_env_locked(&[], || {
            assert!(env::var("NOITE_TENANCY").is_err());
        });
        assert_eq!(env::var("NOITE_TENANCY").as_deref(), Ok("single"));
        with_env_locked(&[("NOITE_TENANCY", "multi")], || {
            assert_eq!(env::var("NOITE_TENANCY").as_deref(), Ok("multi"));
        });
        assert_eq!(env::var("NOITE_TENANCY").as_deref(), Ok("single"));
        match initial {
            Some(v) => env::set_var("NOITE_TENANCY", v),
            None => env::remove_var("NOITE_TENANCY"),
        }
    }

    #[test]
    fn malformed_numeric_refuses_boot_naming_the_var() {
        with_env(&[("RUNNER_POLL_MS", "abc")], || {
            let err = Config::from_env().expect_err("malformed RUNNER_POLL_MS must fail boot");
            let msg = format!("{err:#}");
            assert!(msg.contains("RUNNER_POLL_MS"), "names the var: {msg}");
            assert!(msg.contains("abc"), "names the bad value: {msg}");
        });
    }

    #[test]
    fn fleet_memory_floor_matches_the_per_app_override() {
        with_env(&[("RUNNER_FLEET_MEMORY_MB", "16")], || {
            let err = Config::from_env().expect_err("16 MiB must fail boot");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("RUNNER_FLEET_MEMORY_MB"),
                "names the var: {msg}"
            );
        });
        for ok in ["0", "64"] {
            with_env(&[("RUNNER_FLEET_MEMORY_MB", ok)], || {
                let cfg = Config::from_env().expect("floor value must boot");
                assert_eq!(cfg.fleet_memory_mb.to_string(), ok);
            });
        }
    }

    #[test]
    fn multi_rejects_an_uncapped_default_but_single_keeps_it() {
        with_env(
            &[("NOITE_TENANCY", "multi"), ("RUNNER_FLEET_MEMORY_MB", "0")],
            || {
                let err = Config::from_env().expect_err("multi+0 must fail boot");
                assert!(
                    format!("{err:#}").contains("multi"),
                    "names the reason: {err:#}"
                );
            },
        );
        with_env(
            &[("NOITE_TENANCY", "single"), ("RUNNER_FLEET_MEMORY_MB", "0")],
            || {
                Config::from_env().expect("single keeps 0 as no cap");
            },
        );
    }
    #[test]
    fn fleet_memory_ceiling_needs_a_floor_and_must_cover_the_default() {
        for bad in ["0", "16"] {
            with_env(&[("RUNNER_FLEET_MEMORY_MAX_MB", bad)], || {
                let err = Config::from_env().expect_err("a floor-less ceiling must fail boot");
                assert!(
                    format!("{err:#}").contains("RUNNER_FLEET_MEMORY_MAX_MB"),
                    "names the var: {err:#}"
                );
            });
        }
        with_env(&[("RUNNER_FLEET_MEMORY_MAX_MB", "256")], || {
            let err = Config::from_env().expect_err("a ceiling below the default must fail boot");
            assert!(
                format!("{err:#}").contains("must cover"),
                "says the ceiling must cover the default: {err:#}"
            );
        });
        for ok in ["512", "1024"] {
            with_env(&[("RUNNER_FLEET_MEMORY_MAX_MB", ok)], || {
                let cfg = Config::from_env().expect("a covering ceiling must boot");
                assert_eq!(cfg.fleet_memory_max_mb.to_string(), ok);
            });
        }
    }

    #[test]
    fn every_malformed_numeric_is_listed_at_once() {
        with_env(
            &[
                ("HTTP_PORT", "eighty"),
                ("RUNNER_POLL_MS", "abc"),
                ("RUNNER_MAX_APPS_PER_USER", "ten"),
                ("RUNNER_TELEMETRY_RETENTION_DAYS", "thirty"),
                ("NOITE_FLEET_PORTS", "banana"),
                ("NOITE_EDGE_RPM", "lots"),
                ("NOITE_EDGE_UPLOAD_RPM", "lots"),
                ("RUNNER_BUILD_UID_BASE", "nope"),
                ("RUNNER_WAKE_CONCURRENCY", "4.5"),
                ("RUNNER_FLEET_MEMORY_MAX_MB", "lots"),
            ],
            || {
                let err = Config::from_env().expect_err("malformed values must fail boot");
                let msg = format!("{err:#}");
                for (key, value) in [
                    ("HTTP_PORT", "eighty"),
                    ("RUNNER_POLL_MS", "abc"),
                    ("RUNNER_MAX_APPS_PER_USER", "ten"),
                    ("RUNNER_TELEMETRY_RETENTION_DAYS", "thirty"),
                    ("NOITE_FLEET_PORTS", "banana"),
                    ("NOITE_EDGE_RPM", "lots"),
                    ("NOITE_EDGE_UPLOAD_RPM", "lots"),
                    ("RUNNER_BUILD_UID_BASE", "nope"),
                    ("RUNNER_WAKE_CONCURRENCY", "4.5"),
                    ("RUNNER_FLEET_MEMORY_MAX_MB", "lots"),
                ] {
                    assert!(msg.contains(key), "lists {key}: {msg}");
                    assert!(msg.contains(value), "lists the bad {value}: {msg}");
                }
            },
        );
    }

    #[test]
    fn unset_numerics_mean_defaults() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("unset numerics must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.http_port, 9080);
            assert_eq!(cfg.https_port, 9443);
            assert_eq!(cfg.poll_ms, 5000);
            assert_eq!(cfg.tip_sweep_s, 60);
            assert_eq!(cfg.max_apps_per_user, 10);
            assert_eq!(cfg.max_environments_per_app, 5);
            assert_eq!(cfg.max_environments, 25);
            assert_eq!(cfg.fleet_max_rss_mb, 0);
            assert_eq!(cfg.fleet_idle_evict_s, 120);
            assert_eq!(cfg.fleet_lease_ttl_ms, 60_000);
            assert_eq!(cfg.fleet_deploy_poll_s, 300);
            // Derived from detected memory, like the other machine-sized knobs.
            assert_eq!(
                cfg.sleep_after_s,
                sleep_after_default_s(crate::host::memory::total_bytes())
            );
            assert_eq!(cfg.sleep_sweep_s, sleep_sweep_default_s(cfg.sleep_after_s));
            assert_eq!(cfg.wake_timeout_s, 120);
            assert_eq!(cfg.deploy_probe_path, "/");
            assert_eq!(cfg.deploy_probe_timeout_s, 30);
            assert_eq!(cfg.missing_bundle_grace_s, 900);
            // Derived from the machine, so assert the bands.
            assert!((64..=512).contains(&cfg.fleet_local_cache_mb));
            assert!(cfg.container_shed_mb == 0 || (256..=8192).contains(&cfg.container_shed_mb));
            assert!((1..=2).contains(&cfg.fleet_spawn_batch));
            assert!((1..=2).contains(&cfg.build_concurrency));
            assert_eq!(
                (cfg.pressure_pct, cfg.pressure_idle_s, cfg.pressure_sweep_s),
                (85, 300, 30)
            );
            assert_eq!(cfg.stop_budget_ms, 25000);
            assert_eq!(cfg.build_max_mb, 2048);
            assert_eq!(cfg.build_cache_mb, 1024);
            assert_eq!(cfg.build_timeout_s, 1800);
            assert_eq!(cfg.telemetry_retention_days, 30);
            assert_eq!(cfg.otel_flush_ms, 30000);
            assert_eq!(cfg.build_uid_range, BUILD_UID_RANGE);
            assert_eq!((cfg.fleet_port_min, cfg.fleet_port_max), (20000, 29999));
            assert_eq!(cfg.build_uid_base, Some(BUILD_UID_BASE));
            assert_eq!(cfg.fleet_uid, Some(10020));
            assert_eq!(cfg.fleet_gid, Some(10020));
            assert_eq!(cfg.edge.client_rpm, 1800);
            assert_eq!(cfg.edge.git_rpm, 120);
            assert_eq!(cfg.edge.upload_rpm, 12000);
            assert_eq!(cfg.edge.app_rpm, 0);
            assert_eq!(cfg.edge.wake_concurrency, 4);
        });
    }

    #[test]
    fn edge_upload_rpm_defaults_overrides_and_zero_disables() {
        with_env(&[("NOITE_EDGE_UPLOAD_RPM", "24000")], || {
            let cfg = Config::from_env().expect("a valid upload rpm must boot");
            assert_eq!(cfg.edge.upload_rpm, 24000);
        });
        with_env(&[("NOITE_EDGE_UPLOAD_RPM", "0")], || {
            let cfg = Config::from_env().expect("zero must turn the upload limit off");
            assert_eq!(cfg.edge.upload_rpm, 0);
        });
        for bad in ["lots", "-1"] {
            with_env(&[("NOITE_EDGE_UPLOAD_RPM", bad)], || {
                let err = Config::from_env().expect_err("a malformed upload rpm must fail boot");
                assert!(
                    format!("{err:#}").contains("NOITE_EDGE_UPLOAD_RPM"),
                    "names the var: {err:#}"
                );
            });
        }
    }

    #[test]
    fn blank_numerics_mean_defaults() {
        // Compose renders an unset var as an empty string: still the default,
        // never a boot failure.
        with_env(
            &[("RUNNER_POLL_MS", ""), ("NOITE_FLEET_PORTS", "  ")],
            || {
                let cfg = Config::from_env().expect("blank numerics must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(cfg.poll_ms, 5000);
                assert_eq!((cfg.fleet_port_min, cfg.fleet_port_max), (20000, 29999));
            },
        );
    }

    #[test]
    fn valid_numerics_parse() {
        with_env(
            &[
                ("RUNNER_POLL_MS", "1000"),
                ("RUNNER_MAX_APPS_PER_USER", "3"),
                ("RUNNER_TELEMETRY_RETENTION_DAYS", " 7 "),
                ("NOITE_FLEET_PORTS", "21000-21999"),
                ("NOITE_EDGE_RPM", "60"),
                ("NOITE_EDGE_UPLOAD_RPM", "24000"),
                ("RUNNER_WAKE_CONCURRENCY", "2"),
                ("RUNNER_BUILD_UID_BASE", "20000"),
                ("RUNNER_FLEET_UID", "10020"),
                ("RUNNER_SLEEP_AFTER_H", "0"),
                ("RUNNER_DEPLOY_PROBE_TIMEOUT_S", "5"),
            ],
            || {
                let cfg = Config::from_env().expect("valid numerics must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(cfg.poll_ms, 1000);
                assert_eq!(cfg.max_apps_per_user, 3);
                assert_eq!(cfg.telemetry_retention_days, 7);
                assert_eq!((cfg.fleet_port_min, cfg.fleet_port_max), (21000, 21999));
                assert_eq!(cfg.edge.client_rpm, 60);
                assert_eq!(cfg.edge.upload_rpm, 24000);
                assert_eq!(cfg.edge.wake_concurrency, 2);
                assert_eq!(cfg.build_uid_base, Some(20000));
                assert_eq!(cfg.fleet_uid, Some(10020));
                assert_eq!(cfg.sleep_after_s, 0);
                assert_eq!(cfg.deploy_probe_timeout_s, 5);
            },
        );
    }

    /// The canary probe path: unset means `/`, an explicit empty disables
    /// the probe — empties must survive, unlike every `env_or` knob.
    #[test]
    fn deploy_probe_path_default_override_and_disable() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("unset probe path must boot");
            assert_eq!(cfg.deploy_probe_path, "/");
        });
        with_env(&[("RUNNER_DEPLOY_PROBE_PATH", "/healthz")], || {
            let cfg = Config::from_env().expect("set probe path must boot");
            assert_eq!(cfg.deploy_probe_path, "/healthz");
        });
        with_env(&[("RUNNER_DEPLOY_PROBE_PATH", "")], || {
            let cfg = Config::from_env().expect("empty probe path must boot");
            assert!(cfg.deploy_probe_path.is_empty());
        });
    }

    #[test]
    fn sleep_default_derives_from_detected_memory() {
        const GIB: u64 = 1024 * 1024 * 1024;
        // A small host cannot afford resident fleets: a quarter hour, not an
        // hour. Bigger hosts keep the old tiers.
        assert_eq!(sleep_after_default_s(Some(2 * GIB)), 15 * 60);
        assert_eq!(sleep_after_default_s(Some(GIB)), 15 * 60);
        assert_eq!(sleep_after_default_s(Some(3 * GIB)), 6 * 3600);
        assert_eq!(sleep_after_default_s(Some(4 * GIB)), 6 * 3600);
        assert_eq!(sleep_after_default_s(Some(8 * GIB)), 24 * 3600);
        assert_eq!(sleep_after_default_s(None), 24 * 3600);
    }

    #[test]
    fn sleep_sweep_follows_the_threshold() {
        // An hourly sweep over a 15-minute threshold parks up to 75 minutes
        // late, so the cadence follows the threshold, floored at five minutes.
        assert_eq!(sleep_sweep_default_s(15 * 60), 300);
        assert_eq!(sleep_sweep_default_s(3600), 900);
        assert_eq!(sleep_sweep_default_s(6 * 3600), 3600);
        assert_eq!(sleep_sweep_default_s(24 * 3600), 3600);
    }

    /// Port of the Outer hostile-3/4 gate config half: `RUNNER_FLEET_CPU_MAX`
    /// parses as cgroup v2 `quota period` and a malformed value is a boot
    /// problem that keeps the default — a bad knob never uncaps every fleet.
    #[test]
    fn fleet_cpu_max_parses_quota_period() {
        with_env(&[("RUNNER_FLEET_CPU_MAX", "25000 100000")], || {
            let cfg = Config::from_env().expect("valid cpu.max must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.fleet_cpu_max, "25000 100000");
        });
        with_env(&[("RUNNER_FLEET_CPU_MAX", "max 100000")], || {
            let cfg = Config::from_env().expect("max quota must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.fleet_cpu_max, "max 100000");
        });
        for bad in ["half", "50000", "50000 0", "0 100000", "a b c"] {
            with_env(&[("RUNNER_FLEET_CPU_MAX", bad)], || {
                let err = Config::from_env().expect_err("malformed cpu.max must fail boot");
                let msg = format!("{err:#}");
                assert!(msg.contains("RUNNER_FLEET_CPU_MAX"), "names the var: {msg}");
                assert!(msg.contains(bad), "names the bad value: {msg}");
            });
        }
        // Blank is unset: the default boots clean.
        with_env(&[("RUNNER_FLEET_CPU_MAX", "")], || {
            let cfg = Config::from_env().expect("blank cpu.max must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.fleet_cpu_max, FLEET_CPU_MAX_DEFAULT);
        });
        with_env(&[], || {
            let cfg = Config::from_env().expect("unset cpu.max must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.fleet_cpu_max, FLEET_CPU_MAX_DEFAULT);
        });
    }

    /// The `NOITE_R2_*` inputs resolve exactly when the account id and API
    /// token are both set; one-sided configuration is a boot problem, and
    /// `r2` without inputs is a boot problem too — a fleet must never run
    /// on a grant minted by a key the operator did not mean.
    #[test]
    fn r2_temp_config_resolves_only_when_complete() {
        with_env(
            &[
                ("NOITE_R2_ACCOUNT_ID", "acct"),
                ("NOITE_R2_API_TOKEN", "tok"),
            ],
            || {
                let mut problems = Vec::new();
                let cfg = parse_r2_temp_config(
                    ProviderSetting::R2,
                    "https://abc.eu.r2.cloudflarestorage.com",
                    "noite",
                    &mut problems,
                )
                .expect("complete inputs resolve");
                assert!(problems.is_empty());
                assert_eq!(cfg.jurisdiction.as_deref(), Some("eu"));
                assert_eq!(cfg.refresh_after, R2TempMinter::refresh_after(cfg.ttl));
            },
        );
        with_env(&[("NOITE_R2_ACCOUNT_ID", "acct")], || {
            let mut problems = Vec::new();
            assert!(parse_r2_temp_config(
                ProviderSetting::Auto,
                "https://abc.r2.cloudflarestorage.com",
                "noite",
                &mut problems
            )
            .is_none());
            assert!(
                problems.iter().any(|p| p.contains("NOITE_R2_ACCOUNT_ID")),
                "one-sided R2 inputs are a boot problem"
            );
        });
        with_env(&[], || {
            let mut problems = Vec::new();
            assert!(parse_r2_temp_config(
                ProviderSetting::R2,
                "https://abc.r2.cloudflarestorage.com",
                "noite",
                &mut problems
            )
            .is_none());
            assert!(
                problems
                    .iter()
                    .any(|p| p.contains("NOITE_CREDENTIAL_PROVIDER=r2")),
                "explicit r2 without inputs is a boot problem"
            );
        });
        with_env(&[], || {
            let mut problems = Vec::new();
            assert!(parse_r2_temp_config(
                ProviderSetting::Auto,
                "http://rustfs:9000",
                "noite",
                &mut problems
            )
            .is_none());
            assert!(problems.is_empty());
        });
    }

    #[test]
    fn sleep_after_settings_beat_the_derived_default() {
        let derived = sleep_after_default_s(crate::host::memory::total_bytes());
        with_env(&[("RUNNER_SLEEP_AFTER_H", "0")], || {
            let cfg = Config::from_env().expect("explicit zero must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.sleep_after_s, 0);
        });
        with_env(&[("RUNNER_SLEEP_AFTER_H", "48")], || {
            let cfg = Config::from_env().expect("explicit hours must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.sleep_after_s, 48 * 3600);
        });
        // Minutes express what hours cannot, and win when both are set:
        // compose passes an hours value down by default, so the precise knob
        // must not lose to it.
        with_env(&[("RUNNER_SLEEP_AFTER_MIN", "15")], || {
            let cfg = Config::from_env().expect("explicit minutes must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.sleep_after_s, 15 * 60);
        });
        with_env(
            &[
                ("RUNNER_SLEEP_AFTER_H", "6"),
                ("RUNNER_SLEEP_AFTER_MIN", "20"),
            ],
            || {
                let cfg = Config::from_env().expect("both knobs must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(cfg.sleep_after_s, 20 * 60);
            },
        );
        // `0` on either knob is still the install-wide master off — the
        // finer knob must not overrule a disable.
        with_env(
            &[
                ("RUNNER_SLEEP_AFTER_MIN", "0"),
                ("RUNNER_SLEEP_AFTER_H", "48"),
            ],
            || {
                let cfg = Config::from_env().expect("zero minutes must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(cfg.sleep_after_s, 0);
            },
        );
        with_env(
            &[
                ("RUNNER_SLEEP_AFTER_MIN", "15"),
                ("RUNNER_SLEEP_AFTER_H", "0"),
            ],
            || {
                let cfg = Config::from_env().expect("zero hours must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(cfg.sleep_after_s, 0);
            },
        );
        // The longest window is 30 days; past it the threshold clamps (with a
        // boot warning) instead of failing: `8760` hours was a common way to
        // say "never", and an upgrade must not refuse to boot an install that
        // carries it. The clamp also keeps the sweep's `i64` cast in range.
        with_env(&[("RUNNER_SLEEP_AFTER_H", "8760")], || {
            let cfg = Config::from_env().expect("an over-ceiling threshold must still boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.sleep_after_s, MAX_SLEEP_AFTER_S as u64);
            assert_eq!(cfg.sleep_sweep_s, 3600);
        });
        with_env(&[("RUNNER_SLEEP_AFTER_MIN", "43201")], || {
            let cfg = Config::from_env().expect("an over-ceiling threshold must still boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.sleep_after_s, MAX_SLEEP_AFTER_S as u64);
        });
        with_env(&[("RUNNER_SLEEP_AFTER_H", "720")], || {
            let cfg = Config::from_env().expect("30 days is the ceiling");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.sleep_after_s, MAX_SLEEP_AFTER_S as u64);
        });
        // Blank counts as unset (compose renders an unset var empty), so the
        // other knob still applies.
        with_env(
            &[
                ("RUNNER_SLEEP_AFTER_MIN", ""),
                ("RUNNER_SLEEP_AFTER_H", "6"),
            ],
            || {
                let cfg = Config::from_env().expect("blank minutes must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(cfg.sleep_after_s, 6 * 3600);
            },
        );
        // Nothing set derives, and the sweep cadence follows it.
        with_env(&[], || {
            let cfg = Config::from_env().expect("unset must boot");
            assert_eq!(cfg.sleep_after_s, derived);
            assert_eq!(cfg.sleep_sweep_s, sleep_sweep_default_s(derived));
        });
        // An explicit sweep cadence still wins.
        with_env(&[("RUNNER_SLEEP_SWEEP_S", "60")], || {
            let cfg = Config::from_env().expect("explicit sweep must boot");
            assert_eq!(cfg.sleep_sweep_s, 60);
        });
        // A malformed value is a boot problem naming the var, never silent.
        with_env(&[("RUNNER_SLEEP_AFTER_MIN", "soon")], || {
            let err = Config::from_env().expect_err("malformed minutes must fail boot");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("RUNNER_SLEEP_AFTER_MIN"),
                "names the knob: {msg}"
            );
        });
    }

    #[test]
    fn containment_defaults_follow_the_machine() {
        let gb = 1024 * 1024 * 1024;
        // 2 GB box: a sixteenth (128) for the fleet cache, 75% (1536) shed.
        assert_eq!(fleet_local_cache_default_mb(Some(2 * gb)), 128);
        assert_eq!(container_shed_default_mb(Some(2 * gb)), 1536);
        // A 2 GB box leaves 1 GiB resident (RustFS, runner, Caddy, fleets)
        // and gives one build 1024 MiB.
        assert_eq!(build_memory_default_mb(Some(2 * gb), 1), 1024);
        assert_eq!(build_memory_default_mb(Some(256 * 1024 * 1024), 1), 512);
        assert_eq!(build_memory_default_mb(Some(256 * gb), 2), 4096);
        assert_eq!(build_memory_default_mb(None, 1), 1024);
        // A 4 GB box leaves 1 GiB and splits the rest across two slots.
        assert_eq!(build_memory_default_mb(Some(4 * gb), 2), 1536);
        // A 1.6 GiB box (the measured prod install) gets 613 MiB of RAM,
        // below what a Vite 8/Rolldown build needs; swap carries the rest.
        assert_eq!(build_memory_default_mb(Some(1717481472), 1), 613);
        assert_eq!(build_swap_default_mb(Some(gb), 1), 1024);
        assert_eq!(build_swap_default_mb(Some(2 * gb), 2), 1024);
        assert_eq!(build_swap_default_mb(Some(256 * gb), 1), 4096);
        assert_eq!(build_swap_default_mb(None, 1), 0);
        assert_eq!(build_swap_default_mb(Some(0), 1), 0);
        // Clamps keep a tiny and a huge box inside what one process may hold.
        assert_eq!(fleet_local_cache_default_mb(Some(256 * 1024 * 1024)), 64);
        assert_eq!(fleet_local_cache_default_mb(Some(256 * gb)), 512);
        assert_eq!(container_shed_default_mb(Some(256 * 1024 * 1024)), 256);
        assert_eq!(container_shed_default_mb(Some(256 * gb)), 8192);
        // Unreadable memory: no container-wide threshold, Cello's default.
        assert_eq!(fleet_local_cache_default_mb(None), 128);
        assert_eq!(container_shed_default_mb(None), 0);
        // Two cores start one fleet and one build at a time.
        assert_eq!(fleet_spawn_batch_default(1), 1);
        assert_eq!(fleet_spawn_batch_default(2), 1);
        assert_eq!(fleet_spawn_batch_default(8), 2);
        assert_eq!(build_concurrency_default(2), 1);
        assert_eq!(build_concurrency_default(8), 2);
    }

    #[test]
    fn containment_knobs_override_and_validate() {
        with_env(
            &[
                ("RUNNER_FLEET_LOCAL_CACHE_MB", "96"),
                ("RUNNER_FLEET_SPAWN_BATCH", "3"),
                ("RUNNER_BUILD_CONCURRENCY", "2"),
                ("RUNNER_BUILD_MEMORY_MB", "1536"),
                ("RUNNER_BUILD_SWAP_MB", "768"),
            ],
            || {
                let cfg = Config::from_env().expect("valid numerics must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(
                    (
                        cfg.fleet_local_cache_mb,
                        cfg.fleet_spawn_batch,
                        cfg.build_concurrency,
                        cfg.build_memory_mb,
                        cfg.build_swap_mb
                    ),
                    (96, 3, 2, 1536, 768)
                );
            },
        );
        with_env(&[("RUNNER_BUILD_SWAP_MB", "0")], || {
            let cfg = Config::from_env().expect("zero swap is valid");
            assert_eq!(cfg.build_swap_mb, 0, "0 turns the allowance off");
        });
        with_env(
            &[
                ("RUNNER_FLEET_LOCAL_CACHE_MB", "8"),
                ("RUNNER_FLEET_SPAWN_BATCH", "0"),
                ("RUNNER_BUILD_CONCURRENCY", "0"),
                ("RUNNER_BUILD_MEMORY_MB", "128"),
            ],
            || {
                let error = Config::from_env().expect_err("validate refuses");
                let message = format!("{error:#}");
                for name in [
                    "RUNNER_FLEET_LOCAL_CACHE_MB",
                    "RUNNER_FLEET_SPAWN_BATCH",
                    "RUNNER_BUILD_CONCURRENCY",
                    "RUNNER_BUILD_MEMORY_MB",
                ] {
                    assert!(message.contains(name), "{name} missing from {message}");
                }
            },
        );
    }

    #[test]
    fn pressure_knobs_override_and_validate() {
        with_env(
            &[
                ("RUNNER_PRESSURE_PCT", "70"),
                ("RUNNER_PRESSURE_IDLE_S", "60"),
                ("RUNNER_PRESSURE_SWEEP_S", "20"),
            ],
            || {
                let cfg = Config::from_env().expect("valid numerics must boot");
                assert!(cfg.env_problems.is_empty());
                assert_eq!(
                    (cfg.pressure_pct, cfg.pressure_idle_s, cfg.pressure_sweep_s),
                    (70, 60, 20)
                );
            },
        );
        with_env(
            &[
                ("RUNNER_PRESSURE_PCT", "101"),
                ("RUNNER_PRESSURE_SWEEP_S", "5"),
            ],
            || {
                let error = Config::from_env().expect_err("validate refuses");
                let message = format!("{error:#}");
                assert!(message.contains("RUNNER_PRESSURE_PCT"), "{message}");
                assert!(message.contains("RUNNER_PRESSURE_SWEEP_S"), "{message}");
            },
        );
    }

    #[test]
    fn uid_sentinels_unset_the_id() {
        with_env(&[("RUNNER_BUILD_UID_BASE", "none")], || {
            let cfg = Config::from_env().expect("`none` must boot");
            assert!(cfg.env_problems.is_empty());
            assert_eq!(cfg.build_uid_base, None);
        });
    }

    #[test]
    fn telemetry_kill_switches_parse() {
        for raw in ["0", "false", "off", " OFF ", "False"] {
            assert!(
                parse_telemetry_disabled(Some(raw)),
                "{raw:?} disables telemetry"
            );
        }
        for raw in ["1", "true", "on", "", "yes"] {
            assert!(
                !parse_telemetry_disabled(Some(raw)),
                "{raw:?} does not disable telemetry"
            );
        }
        assert!(!parse_telemetry_disabled(None), "unset leaves it enabled");

        for raw in ["1", "true", "yes", "false", " 1 "] {
            assert!(parse_do_not_track(Some(raw)), "{raw:?} opts out");
        }
        for raw in ["0", "", "  "] {
            assert!(!parse_do_not_track(Some(raw)), "{raw:?} does not opt out");
        }
        assert!(!parse_do_not_track(None), "unset does not opt out");
    }

    #[test]
    fn local_domains_are_detected() {
        for domain in [
            "localhost",
            "LOCALHOST",
            "localhost.",
            "dev.localhost",
            "noite.local",
            "app.test",
            "box.internal",
            "127.0.0.1",
            "10.0.0.5",
            "::1",
        ] {
            assert!(is_local_domain(domain), "{domain:?} is local");
        }
        for domain in [
            "noite.now",
            "app.noite.now",
            "127.0.0.1.sslip.io",
            "10-0-0-5.nip.io",
            "local",
            "test",
            "internal",
            "notlocalhost",
            "",
        ] {
            assert!(!is_local_domain(domain), "{domain:?} is public");
        }
    }

    #[test]
    fn telemetry_lock_precedence() {
        let mut cfg = config_for_tests();
        // localhost (the test default) is a local domain.
        assert_eq!(cfg.telemetry_lock_reason(), Some("local domain"));

        cfg.base_domain = "noite.now".into();
        assert_eq!(cfg.telemetry_lock_reason(), None, "a public domain is open");

        cfg.do_not_track = true;
        assert_eq!(cfg.telemetry_lock_reason(), Some("DO_NOT_TRACK"));

        // NOITE_TELEMETRY=0 is listed first and wins over DO_NOT_TRACK.
        cfg.telemetry_disabled = true;
        assert_eq!(cfg.telemetry_lock_reason(), Some("NOITE_TELEMETRY=0"));

        // A lock from env holds even on a public domain.
        cfg.do_not_track = false;
        assert_eq!(cfg.telemetry_lock_reason(), Some("NOITE_TELEMETRY=0"));
    }

    #[test]
    fn tenant_bases_skips_ips_ports_and_dupes() {
        let mut cfg = config_for_tests();
        cfg.control_extra_hosts = vec![
            "noite.local".into(),
            "192.168.10.62".into(),
            "noite.local".into(),
            "weird:9080".into(),
            "".into(),
        ];
        assert_eq!(cfg.tenant_bases(), vec!["localhost", "noite.local"]);
    }

    #[test]
    fn configured_hosts_are_canonical() {
        let mut cfg = config_for_tests();
        cfg.base_domain = "Example.COM.".into();
        cfg.control_extra_hosts = vec!["Panel.Example.COM.".into(), "".into()];
        assert_eq!(cfg.tenant_bases(), vec!["example.com", "panel.example.com"]);
        // A scheme/port/path is not a Host header: refuse it at boot instead
        // of keying a route the edge never matches.
        let mut bad = config_for_tests();
        bad.control_extra_hosts = vec!["panel.localhost:443".into()];
        assert!(bad.validate().is_err(), "port in CONTROL_EXTRA_HOSTS");
        bad.control_extra_hosts = vec!["192.168.10.62".into()];
        assert!(
            bad.validate().is_ok(),
            "an IP literal validates, never a tenant base"
        );
        bad.base_domain = "https://example.com".into();
        assert!(bad.validate().is_err(), "scheme in BASE_DOMAIN");
        bad.base_domain = "example.com:443".into();
        assert!(bad.validate().is_err(), "port in BASE_DOMAIN");
        bad.base_domain = "example.com".into();
        assert!(bad.validate().is_ok(), "a bare base validates");
    }

    #[test]
    fn extra_hosts_cannot_claim_an_api_or_git_route() {
        let mut cfg = config_for_tests();
        for host in ["api.localhost", "git.localhost"] {
            cfg.control_extra_hosts = vec![host.into()];
            assert!(cfg.validate().is_err(), "CONTROL_EXTRA_HOSTS={host}");
        }
        cfg.control_extra_hosts = vec!["panel.localhost".into()];
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn trusted_proxies_expand_presets_and_reject_junk() {
        let (tp, bad) = parse_trusted_proxies("cloudflare, 10.0.0.0/8 private_ranges 2001:db8::1");
        assert!(tp.cloudflare);
        assert!(tp.ranges.contains(&"173.245.48.0/20".to_string()));
        assert!(tp.ranges.contains(&"10.0.0.0/8".to_string()));
        assert!(tp.ranges.contains(&"private_ranges".to_string()));
        assert!(tp.ranges.contains(&"2001:db8::1".to_string()));
        assert!(bad.is_empty());
        let (tp, bad) = parse_trusted_proxies("10.0.0.0/33, example.com, 1.2.3");
        assert!(tp.is_empty());
        assert_eq!(bad, vec!["10.0.0.0/33", "example.com", "1.2.3"]);
        assert!(parse_trusted_proxies("").0.is_empty());
    }

    #[test]
    fn public_app_url_follows_the_edge_not_the_git_remote() {
        // Dev: http with the public (non-default) port, whatever the git
        // remote's port says — the runner API's raw port is unreachable.
        let mut cfg = config_for_tests();
        cfg.base_domain = "noite.localhost".into();
        cfg.git_public_base = "http://localhost:8080/v1/git".into();
        assert_eq!(
            cfg.public_app_url("blog.noite.localhost"),
            "http://blog.noite.localhost:9080"
        );
        // Prod: plain https, the default port omitted.
        cfg.base_domain = "noite.now".into();
        cfg.auto_https = true;
        cfg.https_port = 443;
        assert_eq!(
            cfg.public_app_url("blog.noite.now"),
            "https://blog.noite.now"
        );
        // A non-default HTTPS port is carried, like a browser would show.
        cfg.https_port = 9443;
        assert_eq!(
            cfg.public_app_url("blog.noite.now"),
            "https://blog.noite.now:9443"
        );
        // Behind a terminating proxy (`CADDY_AUTO_HTTPS=off`) the edge
        // answers plaintext http on the public HTTP port.
        cfg.auto_https = false;
        cfg.http_port = 80;
        assert_eq!(
            cfg.public_app_url("blog.noite.now"),
            "http://blog.noite.now"
        );
    }

    /// Unset proxy section: email and AI off, the boot passes — the proxy
    /// still deploys (revalidate needs no operator config).
    #[test]
    fn void_proxy_defaults_to_disabled() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("unset proxy section must boot");
            let proxy = &cfg.void_proxy;
            assert_eq!(*proxy, VoidProxyConfig::default());
            assert!(proxy.email_domain.is_empty());
            assert!(proxy.smtp_host.is_empty());
            assert_eq!(proxy.smtp_port, None);
            assert_eq!(proxy.smtp_security, SmtpSecurity::Starttls);
            assert_eq!(proxy.smtp_username, None);
            assert_eq!(proxy.smtp_password, None);
            assert_eq!(proxy.email_recipients, EmailRecipientsPolicy::Verified);
            assert_eq!(proxy.email_monthly_limit, 200);
            assert_eq!(proxy.email_minute_limit, 10);
            assert!(!proxy.email_enabled());
            assert!(!proxy.ai_enabled());
            assert!(proxy.ai_base_url.is_empty());
            assert!(proxy.ai_api_key.is_empty());
            assert!(proxy.ai_models.is_empty());
        });
    }

    /// The sandbox section defaults: cap 4, the image bundle path — and a
    /// configured cap parses, `0` included (admits nothing). Malformed
    /// refuses the boot naming the var.
    #[test]
    fn void_sandbox_config_defaults_and_validates() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("unset sandbox section must boot");
            assert_eq!(cfg.void_sandbox_max_concurrent, 4);
            assert_eq!(cfg.void_sandbox_bundle_dir, "/opt/noite/void-sandbox");
        });
        with_env(
            &[
                ("NOITE_VOID_SANDBOX_MAX_CONCURRENT", "8"),
                ("VOID_SANDBOX_BUNDLE_DIR", "/tmp/sb-dist"),
            ],
            || {
                let cfg = Config::from_env().expect("set sandbox section must boot");
                assert_eq!(cfg.void_sandbox_max_concurrent, 8);
                assert_eq!(cfg.void_sandbox_bundle_dir, "/tmp/sb-dist");
            },
        );
        with_env(&[("NOITE_VOID_SANDBOX_MAX_CONCURRENT", "0")], || {
            let cfg = Config::from_env().expect("zero cap must boot");
            assert_eq!(cfg.void_sandbox_max_concurrent, 0);
        });
        with_env(&[("NOITE_VOID_SANDBOX_MAX_CONCURRENT", "  ")], || {
            let cfg = Config::from_env().expect("blank cap must boot");
            assert_eq!(cfg.void_sandbox_max_concurrent, 4);
        });
        for bad in ["four", "-1", "4x"] {
            with_env(&[("NOITE_VOID_SANDBOX_MAX_CONCURRENT", bad)], || {
                let err = format!("{:#}", Config::from_env().unwrap_err());
                assert!(
                    err.contains("NOITE_VOID_SANDBOX_MAX_CONCURRENT"),
                    "{}: {}",
                    bad,
                    err
                );
            });
        }
    }

    /// A fully configured section parses: SMTP relay fields, recipient
    /// policy, quotas and the operator AI settings pass through verbatim.
    #[test]
    fn void_proxy_full_config_parses() {
        with_env(
            &[
                ("NOITE_SMTP_HOST", "smtp.example.com"),
                ("NOITE_SMTP_PORT", "2525"),
                ("NOITE_SMTP_SECURITY", "tls"),
                ("NOITE_SMTP_USERNAME", " relay-user "),
                ("NOITE_SMTP_PASSWORD", " relay-pass "),
                ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                ("NOITE_EMAIL_RECIPIENTS", "any"),
                ("NOITE_EMAIL_MONTHLY_LIMIT", "500"),
                ("NOITE_EMAIL_MINUTE_LIMIT", "25"),
                ("NOITE_AI_BASE_URL", "https://ai.example.com/v1"),
                ("NOITE_AI_API_KEY", "operator-key"),
                ("NOITE_AI_MODELS", r#"{"@cf/meta/llama":"gpt-4o-mini"}"#),
            ],
            || {
                let cfg = Config::from_env().expect("full proxy config must boot");
                let proxy = &cfg.void_proxy;
                assert_eq!(proxy.email_domain, "mail.example.com");
                assert_eq!(proxy.smtp_host, "smtp.example.com");
                assert_eq!(proxy.smtp_port, Some(2525));
                assert_eq!(proxy.smtp_security, SmtpSecurity::Tls);
                assert_eq!(proxy.smtp_username.as_deref(), Some("relay-user"));
                assert_eq!(proxy.smtp_password.as_deref(), Some(" relay-pass "));
                assert_eq!(proxy.email_recipients, EmailRecipientsPolicy::Any);
                assert_eq!(proxy.email_monthly_limit, 500);
                assert_eq!(proxy.email_minute_limit, 25);
                assert!(proxy.email_enabled());
                assert!(proxy.ai_enabled());
                assert_eq!(proxy.ai_base_url, "https://ai.example.com/v1");
                assert_eq!(proxy.ai_api_key, "operator-key");
                assert_eq!(proxy.ai_models, r#"{"@cf/meta/llama":"gpt-4o-mini"}"#);
            },
        );
    }

    /// Every malformed proxy value refuses the boot naming the var: modes,
    /// ports, flags, domain/host shapes, allowlist entries and the AI base
    /// URL/alias map — plus the cross-field rules (host without domain,
    /// plain without the allowance, non-loopback plaintext AI URLs).
    #[test]
    fn void_proxy_misconfiguration_fails_boot_naming_the_var() {
        let cases: &[(&[(&str, &str)], &str)] = &[
            (&[("NOITE_SMTP_SECURITY", "ssl")], "NOITE_SMTP_SECURITY"),
            (&[("NOITE_SMTP_PORT", "smtp")], "NOITE_SMTP_PORT"),
            (&[("NOITE_SMTP_PORT", "0")], "NOITE_SMTP_PORT"),
            (
                &[
                    ("NOITE_SMTP_HOST", "smtp.example.com"),
                    ("NOITE_SMTP_SECURITY", "none"),
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                ],
                "NOITE_SMTP_SECURITY",
            ),
            (
                &[("NOITE_EMAIL_DOMAIN", "not a domain")],
                "NOITE_EMAIL_DOMAIN",
            ),
            (
                &[("NOITE_EMAIL_DOMAIN", "user@example.com")],
                "NOITE_EMAIL_DOMAIN",
            ),
            // A CR would inject an SMTP line through `EHLO ${domain}`.
            // (Interior: the parse trims the value's edges first.)
            (
                &[("NOITE_EMAIL_DOMAIN", "mail.exam\rple.com")],
                "NOITE_EMAIL_DOMAIN",
            ),
            (
                &[
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                    ("NOITE_SMTP_HOST", "smtp example.com"),
                ],
                "NOITE_SMTP_HOST",
            ),
            (
                &[
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                    ("NOITE_SMTP_HOST", "smtp.exam\rple.com"),
                ],
                "NOITE_SMTP_HOST",
            ),
            (
                &[("NOITE_SMTP_HOST", "smtp.example.com")],
                "NOITE_EMAIL_DOMAIN",
            ),
            (
                &[
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                    ("NOITE_SMTP_HOST", "smtp.example.com"),
                    ("NOITE_SMTP_USERNAME", "user\rname"),
                ],
                "NOITE_SMTP_USERNAME",
            ),
            (
                &[
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                    ("NOITE_SMTP_HOST", "smtp.example.com"),
                    ("NOITE_SMTP_PASSWORD", "pass\nword"),
                ],
                "NOITE_SMTP_PASSWORD",
            ),
            (
                &[("NOITE_EMAIL_RECIPIENTS", "everyone")],
                "NOITE_EMAIL_RECIPIENTS",
            ),
            (
                &[("NOITE_EMAIL_MONTHLY_LIMIT", "many")],
                "NOITE_EMAIL_MONTHLY_LIMIT",
            ),
            (
                &[("NOITE_EMAIL_MINUTE_LIMIT", "-1")],
                "NOITE_EMAIL_MINUTE_LIMIT",
            ),
            (&[("NOITE_AI_BASE_URL", "not-a-url")], "NOITE_AI_BASE_URL"),
            (
                &[("NOITE_AI_BASE_URL", "ftp://ai.example.com/v1")],
                "NOITE_AI_BASE_URL",
            ),
            (
                &[("NOITE_AI_BASE_URL", "http://ai.example.com/v1")],
                "NOITE_AI_BASE_URL",
            ),
            (
                &[("NOITE_AI_BASE_URL", "http://nas.local:8080/v1")],
                "NOITE_AI_BASE_URL",
            ),
            (&[("NOITE_AI_MODELS", "not json")], "NOITE_AI_MODELS"),
            (&[("NOITE_AI_MODELS", "[1]")], "NOITE_AI_MODELS"),
            (
                &[("NOITE_AI_MODELS", r#"{"m":{"upstream":1}}"#)],
                "NOITE_AI_MODELS",
            ),
            (&[("NOITE_AI_MODELS", r#"{"m":""}"#)], "NOITE_AI_MODELS"),
        ];
        for (vars, var) in cases {
            with_env(vars, || {
                let err = Config::from_env().expect_err("proxy misconfig must fail boot");
                let msg = format!("{:#}", err);
                assert!(msg.contains(var), "names {}: {}", var, msg);
            });
        }
        // The security parse is case-insensitive; `none` boots for a
        // loopback sink; blank optional fields stay absent.
        with_env(
            &[
                ("NOITE_SMTP_HOST", "127.0.0.1"),
                ("NOITE_SMTP_SECURITY", "NONE"),
                ("NOITE_SMTP_PORT", "2525"),
                ("NOITE_SMTP_USERNAME", " "),
                ("NOITE_SMTP_PASSWORD", ""),
                ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                ("NOITE_EMAIL_RECIPIENTS", "ANY"),
                ("NOITE_EMAIL_MONTHLY_LIMIT", "0"),
                ("NOITE_EMAIL_MINUTE_LIMIT", "0"),
            ],
            || {
                let cfg = Config::from_env().expect("loopback none must boot");
                let proxy = &cfg.void_proxy;
                assert_eq!(proxy.smtp_security, SmtpSecurity::None);
                assert_eq!(proxy.effective_smtp_port(), 2525);
                assert_eq!(proxy.smtp_username, None);
                assert_eq!(proxy.smtp_password, None);
                assert_eq!(proxy.email_recipients, EmailRecipientsPolicy::Any);
                assert_eq!(proxy.email_monthly_limit, 0);
                assert_eq!(proxy.email_minute_limit, 0);
                assert!(proxy.email_enabled());
                assert!(!proxy.ai_enabled());
            },
        );
        // Security defaults: unset port follows the transport.
        let mut proxy = VoidProxyConfig {
            smtp_host: "smtp.example.com".into(),
            email_domain: "mail.example.com".into(),
            ..VoidProxyConfig::default()
        };
        assert_eq!(proxy.effective_smtp_port(), 587);
        proxy.smtp_security = SmtpSecurity::Tls;
        assert_eq!(proxy.effective_smtp_port(), 465);
        proxy.smtp_security = SmtpSecurity::None;
        assert_eq!(proxy.effective_smtp_port(), 25);
        // Plaintext `http` AI base URLs boot for loopback hosts without any
        // extra allowance flag.
        with_env(
            &[
                ("NOITE_AI_BASE_URL", "http://127.0.0.1:8080/v1"),
                ("NOITE_AI_API_KEY", "local-key"),
                ("NOITE_AI_MODELS", r#"{"@cf/m":"local-model"}"#),
            ],
            || {
                let cfg = Config::from_env().expect("http loopback base must boot");
                assert!(cfg.void_proxy.ai_enabled());
                assert_eq!(cfg.void_proxy.ai_api_key, "local-key");
            },
        );
    }

    /// In multi tenancy the proxy's upstreams must be publicly reachable:
    /// the proxy runs in the tenant fleet, whose egress policy rejects
    /// loopback/private destinations. Every refused form — loopback,
    /// private (v4 + ULA), link-local and CGNAT literals, `localhost`,
    /// `*.local`, `*.internal` and single-label names — fails the boot
    /// naming the var; the same values boot in single tenancy.
    #[test]
    fn void_proxy_multi_refuses_fleet_unreachable_upstreams() {
        // SMTP relay spellings: bare hosts plus the operator-written
        // `:port` and bracketed forms, which classify by their host part.
        let refused_relays = [
            "127.0.0.1",
            "127.0.0.2",
            "::1",
            "[::1]",
            "127.0.0.1:2525",
            "10.0.0.5",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "::ffff:10.0.0.1",
            "169.254.169.254",
            "fe80::1",
            "100.64.0.1",
            "0.0.0.0",
            "[::]",
            "100.127.255.255",
            "fc00::1",
            "fd12:3456::1",
            "localhost",
            "app.localhost",
            "smtp.local",
            "smtp.internal",
            "smtp",
        ];
        for host in refused_relays {
            with_env(
                &[
                    ("NOITE_TENANCY", "multi"),
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                    ("NOITE_SMTP_HOST", host),
                ],
                || {
                    let err = Config::from_env().expect_err("multi must refuse the relay");
                    let msg = format!("{err:#}");
                    assert!(
                        msg.contains("NOITE_SMTP_HOST"),
                        "names the var for {host:?}: {msg}"
                    );
                },
            );
            with_env(
                &[
                    ("NOITE_TENANCY", "single"),
                    ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                    ("NOITE_SMTP_HOST", host),
                ],
                || {
                    Config::from_env().expect("single keeps the relay it always allowed");
                },
            );
        }
        // AI base URLs on the same forms: both https private/loopback hosts
        // and http loopback hosts boot in single tenancy and fail in multi
        // because the tenant fleet egress policy cannot reach them.
        let refused_endpoints = [
            "https://127.0.0.1/v1",
            "https://[::1]/v1",
            "https://10.0.0.5/v1",
            "https://172.16.0.1/v1",
            "https://192.168.1.1/v1",
            "https://[::ffff:10.0.0.1]/v1",
            "https://169.254.169.254/v1",
            "https://[fe80::1]/v1",
            "https://100.64.0.1/v1",
            "https://[fd00::1]/v1",
            "https://localhost:11434/v1",
            "https://app.localhost/v1",
            "https://ai.local/v1",
            "https://ai.internal/v1",
            "https://modelserver/v1",
            "http://127.0.0.1:8080/v1",
            "http://localhost:11434/v1",
        ];
        for endpoint in refused_endpoints {
            with_env(
                &[("NOITE_TENANCY", "multi"), ("NOITE_AI_BASE_URL", endpoint)],
                || {
                    let err = Config::from_env().expect_err("multi must refuse the endpoint");
                    let msg = format!("{err:#}");
                    assert!(
                        msg.contains("NOITE_AI_BASE_URL"),
                        "names the var for {endpoint:?}: {msg}"
                    );
                },
            );
            with_env(
                &[("NOITE_TENANCY", "single"), ("NOITE_AI_BASE_URL", endpoint)],
                || {
                    Config::from_env().expect("single keeps the endpoint it always allowed");
                },
            );
        }
    }

    /// Public upstreams boot in both tenancies: names, public literals,
    /// and the addresses just outside each refused range. The bracketed
    /// public IPv6 endpoint pins that `url_host` yields the literal, not
    /// `[` (which would refuse as a single-label name).
    #[test]
    fn void_proxy_public_upstreams_boot_in_both_tenancies() {
        let relays = [
            "smtp.example.com",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.0.1",
            "172.32.0.1",
            "192.167.0.1",
            "169.253.0.1",
            "2606:4700:4700::1111",
        ];
        let endpoints = [
            "https://ai.example.com/v1",
            "https://8.8.8.8/v1",
            "https://100.128.0.1/v1",
            "https://[2606:4700:4700::1111]/v1",
        ];
        for tenancy in ["single", "multi"] {
            for host in relays {
                with_env(
                    &[
                        ("NOITE_TENANCY", tenancy),
                        ("NOITE_EMAIL_DOMAIN", "mail.example.com"),
                        ("NOITE_SMTP_HOST", host),
                    ],
                    || {
                        Config::from_env().expect("public relay must boot");
                    },
                );
            }
            for endpoint in endpoints {
                with_env(
                    &[("NOITE_TENANCY", tenancy), ("NOITE_AI_BASE_URL", endpoint)],
                    || {
                        Config::from_env().expect("public endpoint must boot");
                    },
                );
            }
        }
    }
}
