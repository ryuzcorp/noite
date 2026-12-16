//! Pocket ID redirect-URI wildcard matching, safe against parser differentials.
//!
//! Candidate redirect URIs are parsed with the standard `url::Url` parser —
//! the same parser that later builds the actual `Location` header — after
//! refusing raw backslashes, userinfo, fragments, control characters and
//! percent-encoded separators (`%2F`, `%5C`, `%40`). Matching then compares
//! the parsed components, never the hand-split raw string, so a URL the
//! matcher accepted cannot be re-interpreted as a different host when the
//! redirect is built.
//!
//! `*` and `**` behave per Pocket ID's callback documentation:
//! - scheme/authority: `*` matches any characters (dots included); `**` is
//!   refused. `*://…` matches any scheme, never `javascript:` or `data:`.
//!   `:*` also matches a URL with no explicit port.
//! - path: `*` matches one segment (or part of one, at least one char);
//!   `**` matches any number of segments.
//! - query: `*` matches any characters except `/`; `**` is refused. When a
//!   pattern has a query, the candidate must carry exactly the same parameter
//!   names, no more and no fewer, in any order.
//! Host names compare case-insensitively and default ports (`https` 443,
//! `http` 80) are normalized away.

const MAX_PATTERN_LEN: usize = 2048;

/// Raw input that is never accepted for a candidate or a stored pattern:
/// whitespace/control characters, backslashes (browsers treat `\` as `/` in
/// special URLs), fragments, and percent-encoded separators that a later
/// parser could decode into host/path/userinfo boundaries.
fn raw_url_safe(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > MAX_PATTERN_LEN {
        return false;
    }
    if raw
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return false;
    }
    if raw.contains('#') {
        return false;
    }
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'%' {
            let hex = [bytes[i + 1], bytes[i + 2]];
            let is_sep = matches!(
                (hex[0].to_ascii_lowercase(), hex[1].to_ascii_lowercase()),
                (b'2', b'f') | (b'5', b'c') | (b'4', b'0')
            );
            if is_sep {
                return false;
            }
        }
        i += 1;
    }
    true
}

fn loopback_host(host: &str) -> bool {
    let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

struct PatternParts<'a> {
    scheme: String,
    host: String,
    port: Option<String>,
    path: String,
    query: Option<&'a str>,
}

/// Split a stored pattern into components. Patterns may contain wildcards,
/// so they cannot be handed to `url::Url`; they are validated tightly first.
fn parse_pattern(pattern: &str) -> Option<PatternParts<'_>> {
    if !pattern_valid(pattern) {
        return None;
    }
    let (scheme, rest) = pattern.split_once("://")?;
    let (authority_path, query) = match rest.split_once('?') {
        Some((left, q)) => (left, Some(q)),
        None => (rest, None),
    };
    let (authority, path) = match authority_path.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (authority_path, "/".to_string()),
    };
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = tail.strip_prefix(':').map(str::to_string);
        (host.to_string(), port)
    } else if let Some((host, port)) = authority.split_once(':') {
        (host.to_string(), Some(port.to_string()))
    } else {
        (authority.to_string(), None)
    };
    Some(PatternParts {
        scheme: scheme.to_ascii_lowercase(),
        host: host.to_ascii_lowercase(),
        port,
        path,
        query,
    })
}

/// Parse a redirect candidate with the real URL parser and enforce every
/// shape the matcher/redirect builder relies on.
fn parse_candidate(raw: &str) -> Option<reqwest::Url> {
    if !raw_url_safe(raw) {
        return None;
    }
    let url = reqwest::Url::parse(raw).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.fragment().is_some() {
        return None;
    }
    let scheme = url.scheme();
    if scheme == "javascript" || scheme == "data" {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    // Plain http is refused for every non-loopback callback host, even if
    // the client's pattern allows it (Pocket ID's insecure-callback rule).
    if scheme == "http" && !loopback_host(&host) {
        return None;
    }
    Some(url)
}

/// Whether a pattern may be stored on a client (Pocket ID refuses patterns
/// without a scheme, `javascript:`/`data:`, userinfo, backslashes,
/// percent-encoded separators, invalid-URL shapes, and `**` in
/// scheme/authority/query).
pub fn pattern_valid(pattern: &str) -> bool {
    if !raw_url_safe(pattern) {
        return false;
    }
    let Some((scheme, _)) = pattern.split_once("://") else {
        return false;
    };
    if scheme.is_empty() || scheme.contains("**") {
        return false;
    }
    let lower_scheme = scheme.to_ascii_lowercase();
    if lower_scheme == "javascript" || lower_scheme == "data" {
        return false;
    }
    if pattern.contains('[') && !pattern.contains(']') {
        return false;
    }
    let rest = &pattern[scheme.len() + 3..];
    let (authority_path, query) = match rest.split_once('?') {
        Some((left, q)) => (left, Some(q)),
        None => (rest, None),
    };
    let (authority, _path) = match authority_path.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (authority_path, String::new()),
    };
    if authority.is_empty() || authority.contains("**") || authority.contains('@') {
        return false;
    }
    if let Some(query) = query {
        if query.contains("**") {
            return false;
        }
        for seg in query.split('&') {
            let name = seg.split_once('=').map(|(n, _)| n).unwrap_or(seg);
            if name.is_empty() || name.contains('*') {
                return false;
            }
        }
    }
    let authority_no_user = authority;
    if authority_no_user.is_empty() {
        return false;
    }
    true
}

fn regex_escape(c: char) -> String {
    match c {
        '.' | '+' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|' | '\\' | '?' | '*' => {
            format!("\\{c}")
        }
        other => other.to_string(),
    }
}

/// Scheme/authority wildcard: `*` is one or more chars (dots included), no
/// `**`.
fn authority_regex(pattern: &str) -> String {
    let mut out = String::new();
    for ch in pattern.chars() {
        if ch == '*' {
            out.push_str("[^/:]+");
        } else {
            out.push_str(&regex_escape(ch));
        }
    }
    out
}

fn path_regex(pattern: &str) -> String {
    let mut out = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' => {
                if chars.peek() == Some(&'*') {
                    chars.next();
                    out.push_str(".*");
                } else {
                    out.push_str("[^/]+");
                }
            }
            other => out.push_str(&regex_escape(other)),
        }
    }
    out
}

fn value_regex(pattern: &str) -> String {
    let mut out = String::new();
    for ch in pattern.chars() {
        if ch == '*' {
            out.push_str("[^/]*");
        } else {
            out.push_str(&regex_escape(ch));
        }
    }
    out
}

fn query_matches(pattern_query: &str, candidate_query: Option<&str>) -> bool {
    let Some(candidate_query) = candidate_query else {
        return false;
    };
    let pattern_params: Vec<(&str, Option<&str>)> = pattern_query
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|seg| match seg.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (seg, None),
        })
        .collect();
    let candidate_params: Vec<(&str, Option<&str>)> = candidate_query
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|seg| match seg.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (seg, None),
        })
        .collect();
    if pattern_params.len() != candidate_params.len() {
        return false;
    }
    let mut used = vec![false; candidate_params.len()];
    for (pname, pval) in &pattern_params {
        let mut matched = false;
        for (idx, (cname, cval)) in candidate_params.iter().enumerate() {
            if used[idx] || cname != pname {
                continue;
            }
            let ok = match (pval, cval) {
                (None, None) => true,
                (Some(p), Some(c)) => {
                    if p.contains('*') {
                        let re = format!("^{}$", value_regex(p));
                        regex::Regex::new(&re).is_ok_and(|r| r.is_match(c))
                    } else {
                        p == c
                    }
                }
                (Some(p), None) => p.is_empty(),
                (None, Some(c)) => c.is_empty(),
            };
            if ok {
                used[idx] = true;
                matched = true;
                break;
            }
        }
        if !matched {
            return false;
        }
    }
    true
}

/// Whether `candidate` matches one client pattern. The candidate is parsed
/// with `url::Url`; the redirect builder later parses the same string with
/// the same parser, so accepted and redirected hosts are identical.
pub fn matches_pattern(pattern: &str, candidate: &str) -> bool {
    let Some(pat) = parse_pattern(pattern) else {
        return false;
    };
    let Some(cand) = parse_candidate(candidate) else {
        return false;
    };
    let cand_scheme = cand.scheme().to_ascii_lowercase();
    let cand_host = cand.host_str().unwrap_or_default().to_ascii_lowercase();
    // `url::Url::port` already drops the scheme's default port, but be
    // explicit so a future parser change cannot widen a pattern.
    let cand_port = cand.port().and_then(|p| {
        if (cand_scheme == "https" && p == 443) || (cand_scheme == "http" && p == 80) {
            None
        } else {
            Some(p.to_string())
        }
    });
    let cand_path = cand.path().to_string();
    let cand_query = cand.query();

    // Scheme
    let scheme_ok = if pat.scheme.contains('*') {
        let re = format!("^{}$", authority_regex(&pat.scheme));
        regex::Regex::new(&re).is_ok_and(|r| r.is_match(&cand_scheme))
    } else {
        pat.scheme == cand_scheme
    };
    if !scheme_ok {
        return false;
    }
    // Host (case-insensitive)
    let host_ok = if pat.host.contains('*') {
        let re = format!("^{}$", authority_regex(&pat.host));
        regex::Regex::new(&re).is_ok_and(|r| r.is_match(&cand_host))
    } else {
        pat.host == cand_host
    };
    if !host_ok {
        return false;
    }
    // Port: `:*` matches an explicit port or no port; otherwise exact.
    let port_ok = match (&pat.port, &cand_port) {
        (Some(p), _) if p == "*" => true,
        (Some(p), Some(c)) => {
            if p.contains('*') {
                let re = format!("^{}$", authority_regex(p));
                regex::Regex::new(&re).is_ok_and(|r| r.is_match(c))
            } else {
                p == c
            }
        }
        (Some(_), None) => false,
        (None, None) => true,
        (None, Some(_)) => false,
    };
    if !port_ok {
        return false;
    }
    // Path
    let path_pat = if pat.path.is_empty() {
        "/".to_string()
    } else {
        pat.path.clone()
    };
    let path_re = format!("^{}$", path_regex(&path_pat));
    let Ok(path_re) = regex::Regex::new(&path_re) else {
        return false;
    };
    if !path_re.is_match(&cand_path) {
        return false;
    }
    // Query
    match pat.query {
        None => cand_query.is_none(),
        Some(pq) => query_matches(pq, cand_query),
    }
}

/// Whether `candidate` matches any registered pattern.
pub fn matches_any(patterns: &[String], candidate: &str) -> bool {
    patterns.iter().any(|p| matches_pattern(p, candidate))
}

/// Validate a candidate once before building the redirect target (defense
/// in depth for callers that appended query parameters).
#[cfg(test)]
pub fn candidate_valid(candidate: &str) -> bool {
    parse_candidate(candidate).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_urls_normalize_host_and_default_port() {
        let p = "https://Photos.Example.com/callback";
        assert!(pattern_valid(p));
        assert!(matches_pattern(p, "https://photos.example.com/callback"));
        assert!(matches_pattern(
            p,
            "https://photos.example.com:443/callback"
        ));
        assert!(!matches_pattern(p, "http://photos.example.com/callback"));
        assert!(!matches_pattern(p, "https://photos.example.com/callback/"));
        assert!(!matches_pattern(
            p,
            "https://photos.example.com/callback?lang=en"
        ));
    }

    #[test]
    fn wildcards_follow_pocket_id_rules() {
        assert!(matches_pattern(
            "https://*.example.com/callback",
            "https://a.b.example.com/callback"
        ));
        assert!(!matches_pattern(
            "https://*.example.com/callback",
            "https://example.com/callback"
        ));
        assert!(matches_pattern(
            "https://photos.example.com/*",
            "https://photos.example.com/callback"
        ));
        assert!(!matches_pattern(
            "https://photos.example.com/*",
            "https://photos.example.com/auth/callback"
        ));
        assert!(matches_pattern(
            "https://photos.example.com/**",
            "https://photos.example.com/auth/callback"
        ));
        assert!(matches_pattern(
            "https://photos.example.com/**",
            "https://photos.example.com/"
        ));
        assert!(matches_pattern(
            "https://photos.example.com/**/callback",
            "https://photos.example.com/auth/oidc/callback"
        ));
        assert!(matches_pattern(
            "https://photos.example.com/api/*/callback",
            "https://photos.example.com/api/v1/callback"
        ));
        assert!(!matches_pattern(
            "https://photos.example.com/api/*/callback",
            "https://photos.example.com/api/v1/x/callback"
        ));
        assert!(matches_pattern(
            "https://photos.example.com/cb*",
            "https://photos.example.com/cb-1"
        ));
        assert!(!matches_pattern(
            "https://photos.example.com/cb*",
            "https://photos.example.com/cb"
        ));
        assert!(matches_pattern(
            "https://photos.example.com:*/callback",
            "https://photos.example.com/callback"
        ));
        assert!(matches_pattern(
            "https://photos.example.com:*/callback",
            "https://photos.example.com:8443/callback"
        ));
        assert!(
            matches_pattern(
                "*://photos.example.com/callback",
                "http://localhost/callback"
            ) == false
        );
        assert!(matches_pattern(
            "https://photos.example.com/callback?tenant=*",
            "https://photos.example.com/callback?tenant=family"
        ));
        assert!(!matches_pattern(
            "https://photos.example.com/callback?tenant=*",
            "https://photos.example.com/callback?tenant=a/b"
        ));
        assert!(!matches_pattern(
            "https://photos.example.com/callback?tenant=*",
            "https://photos.example.com/callback?tenant=family&lang=en"
        ));
        assert!(!matches_pattern(
            "https://photos.example.com/callback?tenant=*",
            "https://photos.example.com/callback?other=x&tenant=y"
        ));
    }

    #[test]
    fn backslash_userinfo_and_encoded_separators_never_match() {
        for (pattern, candidate) in [
            (
                "https://photos.example.com/callback",
                r"https://evil.example%5C@photos.example.com/callback",
            ),
            (
                "https://*.example.com/cb",
                r"https://evil.example\.example.com/cb",
            ),
            (
                "https://photos.example.com/callback",
                "https://user@photos.example.com/callback",
            ),
            (
                "https://photos.example.com/callback",
                "https://evil.example%2F@photos.example.com/callback",
            ),
            (
                "https://photos.example.com/callback",
                "https://user:pass@photos.example.com/callback",
            ),
            (
                "https://photos.example.com/callback",
                r"https://photos.example.com\evil/callback",
            ),
        ] {
            assert!(
                !matches_pattern(pattern, candidate),
                "{candidate} must not match {pattern}"
            );
            assert!(
                !candidate_valid(candidate),
                "{candidate} must be refused as a candidate"
            );
        }
        // Patterns with userinfo/backslashes are refused too.
        for bad in [
            "https://user@photos.example.com/callback",
            r"https://photos.example.com\callback",
            "https://photos.example.com/%2F/callback",
        ] {
            assert!(!pattern_valid(bad), "pattern {bad} must be refused");
        }
    }

    #[test]
    fn invalid_patterns_are_rejected() {
        for bad in [
            "/callback",
            "*.example.com/callback",
            "javascript:alert(1)",
            "data:text/html,x",
            "https://exa[mple.com/callback",
            "https://example.com/**/x?a=**",
        ] {
            assert!(!pattern_valid(bad), "pattern {bad} must be refused");
        }
        assert!(pattern_valid("https://example.com:8443/x"));
        assert!(!matches_pattern("*://*/**", "javascript:alert(1)"));
        assert!(!matches_pattern("*://*/**", "data:text/html,x"));
    }
}
