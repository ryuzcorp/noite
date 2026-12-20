//! Edge protection: auth hook, trusted proxies, limits, publish gate, TLS.
use std::env;

use super::common::*;
/// `NOITE_CF_FALLBACK_HOST`: the configured fallback-origin hostname custom
/// hostnames CNAME to. Normalizes like every configured host; a settled
/// value that is not a DNS hostname is a boot problem, never a guess the
/// domain rows could serve as a target.
pub(crate) fn parse_cf_fallback_host(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let host = normalize_host(raw);
    if host.is_empty() {
        return Ok(None);
    }
    if !crate::deploy::lifecycle::hostname_ok(&host) {
        return Err(format!(
            "NOITE_CF_FALLBACK_HOST={raw:?} must be a DNS hostname (e.g. fallback.example.com)"
        ));
    }
    Ok(Some(host))
}
pub(crate) fn parse_auto_https(raw: Option<&str>, base_domain: &str) -> bool {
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
pub(crate) fn valid_edge_auth_cookie_name(name: &str) -> bool {
    name.strip_prefix("__Host-")
        .is_some_and(|rest| !rest.is_empty())
        && name
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b';' | b',' | b'=' | b' ' | b'"' | b'\\'))
}

/// The trusted owner policy shared with the Go edge: root, the runner's
/// effective uid, or the operator-pinned authority uid.
#[cfg(unix)]
pub(crate) fn trusted_socket_owner(owner: u32, euid: u32, configured: Option<u32>) -> bool {
    owner == 0 || owner == euid || configured == Some(owner)
}

/// Whether `path` is one canonical ASCII path under `prefix`, shared by the
/// hook-owned challenge and report paths. `strict` requires a real subpath
/// (so the prefix root itself never becomes a report path). No `%`, `//`,
/// dot segments, query or fragment: the edge compares the escaped path
/// byte for byte.
pub(crate) fn canonical_edge_auth_path(path: &str, prefix: &str, strict: bool) -> bool {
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
pub(crate) fn parse_edge_auth(
    state_path_prefix: &str,
    problems: &mut Vec<String>,
) -> Option<EdgeAuthConfig> {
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
pub(crate) fn proxy_range_covers(range: &str, peer: std::net::IpAddr) -> bool {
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
pub(crate) fn cidr_ok(raw: &str) -> bool {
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
pub(crate) fn parse_trusted_proxies(raw: &str) -> (TrustedProxies, Vec<String>) {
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
    pub(crate) fn from_env(problems: &mut Vec<String>) -> anyhow::Result<Self> {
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

pub(crate) fn parse_fleet_ports(problems: &mut Vec<String>) -> (u16, u16) {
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

#[cfg(test)]
mod tests {
    use super::super::common::with_env;
    use super::super::fleet::{APP_UID_BASE, BUILD_UID_BASE};
    use super::super::tenancy::Tenancy;
    use super::*;
    use crate::config::{config_for_tests, Config};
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
}
