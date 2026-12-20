//! App lifecycle constants and pure helpers shared by API, reconcile, and deploy.

use crate::config::Config;

/// Default install/build step bound is 300s (`RUNNER_BUILD_TIMEOUT_S`). The
/// reconcile sweep skips apps whose deploy is claimed in this process, so a
/// raised bound never fails a working deploy; the boot sweep only finds rows
/// a previous process abandoned.
pub const DEPLOY_STUCK_MS: i64 = 360_000;

/// Tip-poll / DB in-flight window: skip spawning another deploy while a recent
/// building|deploying row exists (Deploying lock is the hard gate).
pub const DEPLOY_IN_FLIGHT_MS: i64 = 360_000;

/// The last `max` bytes of `s`, cut forward to a char boundary: build output
/// is full of multi-byte glyphs (`✓`, box drawing), and slicing through one
/// panics.
pub fn tail_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// Tool output without ANSI escape sequences (colors, cursor moves), for the
/// plain-text deploy log.
pub fn strip_ansi(s: &str) -> std::borrow::Cow<'_, str> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // Static invariant: a compile-time literal, so construction never fails.
    let re = RE.get_or_init(|| regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("ansi re"));
    re.replace_all(s, "")
}

/// True when two git SHAs name the same object (exact match only — prefix
/// equality silently skipped real tip changes when bundle names were short).
pub fn sha_same(a: &str, b: &str) -> bool {
    let a = a.trim().to_ascii_lowercase();
    let b = b.trim().to_ascii_lowercase();
    !a.is_empty() && a == b
}

/// Slug rules for create, rename and import: lowercase letters, digits and
/// hyphens, and never a label the edge routes as a platform host. The
/// reserved labels are derived from the edge table's own
/// [`crate::edge::edge_table::platform_routes`], so they reserve exactly
/// what the edge serves — the two cannot drift.
pub fn slug_ok(cfg: &Config, slug: &str) -> bool {
    if crate::email::local_part_reserved(slug) {
        return false;
    }
    // `_control` is the control plane's telemetry/cgroup key, not a host:
    // no app may take it even if a future slug grammar would allow it.
    if slug == crate::fleet::control::SLUG {
        return false;
    }
    // The retired pod-origin namespace (`pod-<uuid>`): browsers may still hold
    // a certificate and origin storage for the host whose app had that id, so
    // no tenant may claim it. Other `pod-` names were never pod hosts.
    if crate::edge::edge::retired_pod_label(slug) {
        return false;
    }
    // Flat preview hostnames (`<prefix>-p-<hash8>`, stack spec §5.3) resolve by
    // exact lookup in the edge table: a tenant slug of that shape would let
    // its app take over another project's preview host whenever the 32-bit
    // hash collides (brute-forced offline). The shape stays claimable by
    // nothing — previews address it, tenants never do.
    if is_flat_preview_slug(slug) {
        return false;
    }
    let platform: std::collections::HashSet<String> = crate::edge::edge_table::platform_routes(cfg)
        .into_iter()
        .map(|(host, _)| host)
        .collect();
    if cfg
        .tenant_bases()
        .iter()
        .any(|base| platform.contains(&format!("{slug}.{base}").to_lowercase()))
    {
        return false;
    }
    crate::api::void_platform::projects::valid_slug(slug) && slug_grammar_ok(slug)
}

/// The slug *grammar* alone (`^[a-z0-9]([a-z0-9-]{0,46}[a-z0-9])?$`): shape
/// and path safety, with no live-config reservations. Persisted state (a
/// rename marker) is validated with this one: whether a slug is a configured
/// control host today says nothing about a marker written before that config,
/// and dropping the marker would release the target and the build uid it
/// guards.
pub fn slug_grammar_ok(slug: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        // Static invariant: a compile-time literal, so construction never fails.
        regex::Regex::new(r"^[a-z0-9]([a-z0-9\-]{0,46}[a-z0-9])?$").expect("slug re")
    });
    re.is_match(slug)
}
/// Whether `slug` has the flat preview hostname shape (`<prefix>-p-<hash8>`):
/// a `-p-` seam followed by exactly 8 lowercase hex chars. Grammar-checked
/// slugs are lowercase already; the check lowercases anyway so mixed-case
/// input cannot slip the reservation.
pub fn is_flat_preview_slug(slug: &str) -> bool {
    let lower = slug.to_ascii_lowercase();
    if !lower.is_ascii() || lower.len() < 12 {
        // Shortest shape: one stem char, `-p-`, 8 hash chars.
        return false;
    }
    let (stem, hash) = lower.split_at(lower.len() - 8);
    if !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let Some(stem) = stem.strip_suffix("-p-") else {
        return false;
    };
    !stem.is_empty() && stem.len() <= crate::edge::preview_auth::MAX_SLUG_PREFIX
}

/// A hostname an app may serve on. Lowercase DNS shape only: at least two
/// labels, letters/digits/hyphens, no leading or trailing hyphen, no wildcard,
/// no scheme, no port, no path, and never an IP literal. Platform-owned hosts
/// (the base domain, api./git./control) are rejected by the API handler, which
/// is the only place that knows the configured domain.
pub fn hostname_ok(name: &str) -> bool {
    if name.is_empty() || name.len() > 253 || !name.is_ascii() {
        return false;
    }
    if name.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    if !name.contains('.') {
        return false;
    }
    name.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::config_for_tests;

    #[test]
    fn tail_utf8_never_splits_a_char() {
        // `✓` is 3 bytes; a 4-byte tail starts inside the first one.
        assert_eq!(tail_utf8("✓✓", 4), "✓");
        assert_eq!(tail_utf8("abc", 10), "abc");
        assert_eq!(tail_utf8("abcdef", 3), "def");
    }

    #[test]
    fn only_the_retired_pod_host_shape_is_unclaimable() {
        // `pod-<uuid>` served a pod origin: a stale tab or bookmark there
        // still loads whatever owns the name, so it stays reserved.
        assert!(!slug_ok(
            &config_for_tests(),
            "pod-0f4b0f6e-5a8e-4a0e-9c3f-2b1d0c9e8f7a"
        ));
        // Every other `pod-` name was never a pod host and stays available.
        for ok in ["pod", "podcast", "pod-staging", "pod-123", "mypod-x"] {
            assert!(slug_ok(&config_for_tests(), ok), "should accept {ok}");
        }
    }

    #[test]
    fn flat_preview_host_slugs_are_unclaimable() {
        // `<prefix>-p-<8hex>` is the flat preview hostname shape: a tenant
        // slug of that shape would take over another project's preview host
        // on a 32-bit hash collision, so create and rename refuse it while
        // the shape stays servable by previews.
        for bad in [
            "myapp-p-1a2b3c4d",
            "a-p-12345678",
            "a-very-long-prefix-p-abcdef01",
        ] {
            assert!(is_flat_preview_slug(bad), "shape {bad}");
            assert!(!slug_ok(&config_for_tests(), bad), "should refuse {bad}");
        }
        // Near-misses stay claimable (and the shape check is not the
        // grammar): a short tail, a 9-hex tail, no `-p-` seam, or an empty
        // stem are ordinary slugs.
        for ok in ["myapp-p-123", "myapp-x-1a2b3c4d", "p-1a2b3c4d", "myapp"] {
            assert!(!is_flat_preview_slug(ok), "not a shape {ok}");
            assert!(slug_ok(&config_for_tests(), ok), "should accept {ok}");
        }
        // Nine hex chars: the last eight are hex, but the stem keeps a
        // trailing digit past the seam, so the shape does not match.
        assert!(!is_flat_preview_slug("myapp-p-123456789"));
        // Over-long prefixes cannot be flat hosts (48 chars max), so they
        // stay claimable as tenant slugs.
        let long = format!("{}-p-1a2b3c4d", "a".repeat(49));
        assert!(!is_flat_preview_slug(&long));
    }
    #[test]
    fn strip_ansi_removes_colors() {
        assert_eq!(
            strip_ansi("\x1b[32m✓\x1b[39m built in \x1b[1m34ms\x1b[22m"),
            "✓ built in 34ms"
        );
    }

    #[test]
    fn custom_hostname_shape() {
        for ok in [
            "app.example.com",
            "a-b.example.dev",
            "deep.sub.domain.co.uk",
            "x1.example.io",
        ] {
            assert!(hostname_ok(ok), "should accept {ok}");
        }
        for bad in [
            "example.com.",   // trailing dot is not a label
            "-a.example.com", // leading hyphen
            "a-.example.com", // trailing hyphen
            "a..example.com", // empty label
            "example",        // single label
            "Example.com",    // uppercase (the API lowercases first)
            "*.example.com",  // wildcard
            "a_b.example.com",
            "192.168.1.1",       // IP literal
            "a.example.com:443", // port
            "a.example.com/path",
            "",
        ] {
            assert!(!hostname_ok(bad), "should reject {bad}");
        }
    }

    #[test]
    fn sha_same_exact_only() {
        assert!(sha_same("abc", "abc"));
        assert!(sha_same("ABC", "abc"));
        assert!(!sha_same("abcdef0", "abcdef01"));
        assert!(!sha_same("abcdef01", "abcdef0"));
        assert!(!sha_same("", ""));
    }

    #[test]
    fn slug_rules() {
        let cfg = config_for_tests();
        assert!(slug_ok(&cfg, "test"));
        assert!(slug_ok(&cfg, "a"));
        assert!(slug_ok(&cfg, "my-app"));
        assert!(slug_ok(&cfg, "my-app-1"));
        assert!(slug_ok(&cfg, "app2"));
        assert!(slug_ok(&cfg, "2fast"));
        assert!(!slug_ok(&cfg, "_control"));
        // The API and Git hosts exist under every tenant base.
        assert!(!slug_ok(&cfg, "api"));
        assert!(!slug_ok(&cfg, "git"));
        assert!(!slug_ok(&cfg, "id"));
        // No control host is served (prod subdomains like `app` were never
        // platform hosts), so `app` is a free tenant label.
        assert!(slug_ok(&cfg, "app"));
        assert!(!slug_ok(&cfg, "-bad"));
        assert!(!slug_ok(&cfg, "bad-"));
        assert!(!slug_ok(&cfg, "under_score"));
        assert!(!slug_ok(&cfg, "Bad"));
        assert!(!slug_ok(&cfg, ""));
        // UUID-shaped slugs are rejected so a slug can never shadow an id.
        assert!(!slug_ok(&cfg, "550e8400-e29b-41d4-a716-446655440000"));
        assert!(!slug_ok(&cfg, "550e8400e29b41d4a716446655440000"));
        assert!(slug_ok(&cfg, "my-app-550e8400-e29b-41d4-a716-446655440000"));
    }

    /// The slug gate reads the live config: API/Git hosts stay reserved under
    /// every tenant base, while retired control-subdomain labels are free —
    /// Farol serves no local control UI, so the edge table reserves no
    /// control host for them to collide with.
    #[test]
    fn retired_control_labels_are_free_for_tenants() {
        let mut cfg = config_for_tests();
        assert!(slug_ok(&cfg, "console"));
        assert!(slug_ok(&cfg, "console"));
        assert!(slug_ok(&cfg, "console2"));
        // An extra host under a tenant base adds API/Git bases but reserves
        // no control label, even when the operator wrote it dotted or
        // uppercase.
        cfg.control_extra_hosts = vec!["Panel.Localhost.".into()];
        assert!(slug_ok(&cfg, "panel"));
        // Tenant bases still carry API and Git hosts.
        assert!(!slug_ok(&cfg, "git"));
        assert!(!slug_ok(&cfg, "api"));
        assert!(!slug_ok(&cfg, "id"));
        // A dotted base domain is canonicalized before both sides compare.
        let mut dotted = config_for_tests();
        dotted.base_domain = "example.com.".into();
        assert!(slug_ok(&dotted, "console"));
    }
}
