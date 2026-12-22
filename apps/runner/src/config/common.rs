//! Shared env/host parsing primitives for runner configuration.
use std::env;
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
pub(crate) fn parse_host_list(raw: &str) -> Vec<String> {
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
pub(crate) fn bare_host_ok(host: &str) -> bool {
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
pub(crate) fn env_or(keys: &[&str], default: &str) -> String {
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
/// Parse one numeric env var: unset or blank means the default (compose
/// renders an unset var as an empty string, so blank counts as unset — never
/// as a value). A set-but-malformed value records a boot problem naming the
/// var, its value and the expected form, and yields the default so `from_env`
/// still builds a `Config` for `validate` to refuse all at once.
pub(crate) fn env_num<T>(key: &str, default: T, expected: &str, problems: &mut Vec<String>) -> T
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
pub(crate) fn env_opt_uid(key: &str, default: u32, problems: &mut Vec<String>) -> Option<u32> {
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
pub(crate) fn env_external_ingress_uids(problems: &mut Vec<String>) -> Vec<u32> {
    match parse_external_ingress_uid_list(env::var("NOITE_EXTERNAL_INGRESS_UID").ok().as_deref()) {
        Ok(uids) => uids,
        Err(e) => {
            problems.push(e);
            Vec::new()
        }
    }
}
/// Strict opt-in flag (`NOITE_VOID_SMTP_ALLOW_PLAINTEXT`):
/// unset or blank is off, `1`/`true`/`on` (case-insensitive) is on,
/// `0`/`false`/`off` is explicitly off, and anything else records a boot
/// problem naming the var — a typo'd `yes` must fail loudly, never arm a
/// capability (or silently leave one off).
pub(crate) fn env_flag(key: &str, problems: &mut Vec<String>) -> bool {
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
pub(crate) fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_matches('.');
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    is_localhost_domain(host)
}

/// Whether an IPv4 literal sits in carrier-grade NAT space
/// (`100.64.0.0/10`, RFC 6598): no `is_*` API covers it, so match the
/// prefix (`100.64`–`100.127` in the second octet).
pub(crate) fn is_cgnat_v4(ip: &std::net::Ipv4Addr) -> bool {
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
pub(crate) fn proxy_egress_refusal(host: &str) -> Option<&'static str> {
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

/// A positive `u64` knob with a hard ceiling. An unset/blank value is the
/// default; a malformed, zero or over-ceiling value is a boot problem (the
/// boot is refused with every problem at once), so a mis-typed bound can
/// never weaken a safety limit.
pub(crate) fn env_u64_bounded(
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

/// Every numeric env var `from_env` parses strictly. Kept next to the
/// parse sites so a new knob must add its name here too.
#[cfg(test)]
pub(crate) const STRICT_NUMERIC_VARS: &[&str] = &[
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
    "NOITE_SOURCE_LISTEN_PORT",
    "NOITE_SOURCE_INTERNAL_PORT",
    "NOITE_SOURCE_MAX_PUSH_BYTES",
    "NOITE_EMAIL_MONTHLY_LIMIT",
    "NOITE_EMAIL_MINUTE_LIMIT",
];

/// Run `f` with a hermetic env: every strictly-parsed numeric var
/// cleared, `BASE_DOMAIN` pinned to the dev base, `NOITE_TENANCY`
/// cleared (a test-set tenancy must not leak into later tests, and a
/// caller-shell value must not leak in), then `set` applied.
/// Holds `ENV_LOCK` throughout and restores everything after, so a
/// parallel `from_env` elsewhere never observes the mutation.
#[cfg(test)]
pub(crate) fn with_env(set: &[(&str, &str)], f: impl FnOnce()) {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    with_env_locked(set, f);
}

/// [`with_env`]'s body for a caller that already holds [`ENV_LOCK`]: a
/// test that has to read, mutate and restore the same variable across
/// several `with_env` calls keeps the lock for its whole run instead of
/// handing another test the window between them.
#[cfg(test)]
pub(crate) fn with_env_locked(set: &[(&str, &str)], f: impl FnOnce()) {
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
            "NOITE_INSTANCE_EMAIL_FROM_DOMAINS",
            "NOITE_INSTANCE_EMAIL_MONTHLY_LIMIT",
            "NOITE_INSTANCE_EMAIL_MINUTE_LIMIT",
            "NOITE_AI_BASE_URL",
            "NOITE_AI_API_KEY",
            "NOITE_AI_MODELS",
            "NOITE_VOID_SANDBOX_MAX_CONCURRENT",
            "VOID_SANDBOX_BUNDLE_DIR",
            "NOITE_FAROL_SANDBOX_ENABLE",
            "NOITE_FAROL_SANDBOX_IMAGES",
            "NOITE_FAROL_SANDBOX_MAX_PER_PROJECT",
            "NOITE_FAROL_SANDBOX_MAX_TOTAL",
            "NOITE_FAROL_SANDBOX_IDLE_S",
            "NOITE_FAROL_SANDBOX_TTL_S",
            "NOITE_FAROL_SANDBOX_MAX_LIFETIME_S",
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
            "NOITE_COOKIE_PREFIX",
            "NOITE_STATE_PATH_PREFIX",
            "NOITE_EDGE_AUTH_SOCKET",
            "NOITE_EDGE_AUTH_SECRET",
            "NOITE_EDGE_AUTH_TIMEOUT_MS",
            "NOITE_SOURCE_LISTEN_PORT",
            "NOITE_SOURCE_INTERNAL_PORT",
            "NOITE_SOURCE_MAX_PUSH_BYTES",
            "NOITE_INGRESS",
            "NOITE_TUNNEL_BIN",
            "NOITE_TUNNEL_EDGE_UPSTREAM",
            "NOITE_TUNNEL_PUBLIC_API",
            "NOITE_TUNNEL_ID",
            "NOITE_TUNNEL_TOKEN_FILE",
            "NOITE_TUNNEL_CREDENTIALS_FILE",
            "NOITE_TUNNEL_CONFIG_DIR",
            "NOITE_TUNNEL_METRICS",
            "NOITE_FLEET_PORTS",
            "RUNNER_FLEET_GID",
            "NOITE_EDGE_AUTH_COOKIES",
            "NOITE_EDGE_AUTH_CHALLENGE_PATH",
            "NOITE_EDGE_AUTH_REPORT_PATH",
            "NOITE_EDGE_AUTH_OWNER",
            "NOITE_EXTERNAL_INGRESS_UID",
            // The canary probe path reads a plain string var; a test-set
            // value must not leak into a parallel `from_env` either.
            "RUNNER_DEPLOY_PROBE_PATH",
            "RUNNER_OTEL_COLLECTOR",
            "RUNNER_OTEL_HEADERS",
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

#[cfg(test)]
mod tests {
    use super::super::edge::parse_auto_https;
    use super::super::storage::{DEV_S3_ACCESS_KEY, DEV_S3_SECRET_KEY};
    use super::*;
    use crate::config::config_for_tests;
    /// A copied `.env.example` must trip the dev-key boot guard on a public
    /// domain: its store keys are the placeholders `validate` knows (audit
    /// N-5, it once shipped different ones that passed the guard).
    #[test]
    fn env_example_store_keys_are_the_guarded_dev_defaults() {
        let example = include_str!("../../../../.env.example");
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
}
