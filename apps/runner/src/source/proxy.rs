//! Authenticated streaming smart-HTTP reverse proxy.
//!
//! `git.<base>/<slug>` keeps its public shape and its auth: Basic `git` +
//! profile API key, collaborator gating, `ProjectRead` for fetch /
//! `ProjectDeploy` for push, per-project `push` (create + fast-forward) vs
//! `admin` (anything) policy, audit rows. What moves is the transport behind
//! it: instead of serving the bucket WAL, the runner authenticates, then
//! reverse-proxies smart-HTTP (streamed, both directions) to the platform
//! node's `/git/...` with the operator token.
//!
//! Push policy has no node-side engine on this Cello branch (no
/// `X-Artifacts-Push-Policy` header exists there), so the runner enforces it
/// pre-proxy exactly like it did pre-mutation: structural policy plus the
/// quarantine fast-forward probe against the synced push mirror. An
/// unparseable head refuses before anything is forwarded.
use axum::{
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};

use super::identity::{self};

/// Upstream smart-HTTP path for one repo operation.
pub fn git_path(ns: &str, name: &str, rest: &str) -> String {
    format!(
        "/git/{ns}/{name}.git/{rest}",
        rest = rest.trim_start_matches('/')
    )
}

/// Full upstream URL for one smart-HTTP operation.
pub fn upstream_url(public_base: &str, ns: &str, name: &str, rest: &str) -> String {
    format!(
        "{}{}",
        public_base.trim_end_matches('/'),
        git_path(ns, name, rest)
    )
}

/// Per-request push policy header the platform node enforces (contract §6).
/// Noite's own authz decides the caller's role first (plain `ProjectDeploy`
/// vs instance admin); the header carries that decision to the node, which
/// is the single enforcer of fast-forward/delete rules.
pub const PUSH_POLICY_HEADER: &str = "X-Artifacts-Push-Policy";

/// Push policy for one proxied receive-pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushPolicy {
    /// Create plus fast-forward-only updates; no deletes. The default the
    /// node applies when the header is absent.
    FastForward,
    /// Admin semantics: force updates and branch/tag deletions allowed.
    Any,
}

impl PushPolicy {
    pub fn header_value(self) -> &'static str {
        match self {
            PushPolicy::FastForward => "fast-forward",
            PushPolicy::Any => "any",
        }
    }
}

/// Which policy one proxied push carries: plain `ProjectDeploy` stays
/// fast-forward-only, instance admin gets full semantics. Noite's authz
/// decides the role; the platform node enforces it.
pub fn policy_for_role(is_admin: bool) -> PushPolicy {
    if is_admin {
        PushPolicy::Any
    } else {
        PushPolicy::FastForward
    }
}
/// Repo name for one project id on the proxy path (same identity the create
/// path mints, so a push can only ever address its own project's repo).
pub fn repo_for(app_id: &str) -> String {
    identity::repo_name(app_id)
}

/// Parse one receive-pack status report into `(ok refnames, ng messages)`.
/// The report is pkt-line framed (`<len>ok <ref>\n`, `<len>ng <ref> <why>\n`,
/// `unpack ok`); unparseable lines are ignored, never trusted as ok.
pub fn parse_receive_report(body: &[u8]) -> (Vec<String>, Vec<String>) {
    let mut ok = Vec::new();
    let mut ng = Vec::new();
    let mut i = 0;
    while i + 4 <= body.len() {
        let Ok(len_hex) = std::str::from_utf8(&body[i..i + 4]) else {
            break;
        };
        let Ok(len) = usize::from_str_radix(len_hex.trim(), 16) else {
            break;
        };
        if len == 0 {
            break;
        }
        if len < 4 || i + len > body.len() {
            break;
        }
        let payload = &body[i + 4..i + len];
        i += len;
        let line = std::str::from_utf8(payload)
            .unwrap_or("")
            .trim_end_matches('\n');
        if let Some(refname) = line.strip_prefix("ok ") {
            ok.push(refname.to_string());
        } else if let Some(rest) = line.strip_prefix("ng ") {
            ng.push(rest.to_string());
        }
    }
    (ok, ng)
}

/// One upstream answer, before HTTP mapping: the receive-pack path parses
/// the report out of the body before answering the client.
pub struct UpstreamAnswer {
    pub content_type: String,
    pub body: Vec<u8>,
}

/// Strip hidden refs from a smart-HTTP advertisement (`info/refs`, either
/// service): ref lines naming `refs/noite/*`, `refs/drafts/*` or the
/// retired `refs/previews/*` namespace never reach the client, so a
/// ProjectRead bearer can neither discover nor (via `upload-pack`)
/// negotiate them. Non-ref lines (service header, version/capability
/// lines, flushes) pass through untouched; when the dropped line carried
/// the `\0capabilities` suffix it is re-attached to the next surviving
/// ref line, exactly as git expects the first ref line to carry them.
pub fn filter_advertisement(body: &[u8]) -> Vec<u8> {
    // Split into pkt-lines, keeping the framing.
    let mut lines: Vec<(bool, Vec<u8>)> = Vec::new();
    let mut i = 0;
    while i + 4 <= body.len() {
        let Some(len_hex) = std::str::from_utf8(&body[i..i + 4]).ok() else {
            break;
        };
        let Ok(len) = usize::from_str_radix(len_hex.trim(), 16) else {
            break;
        };
        if len == 0 {
            lines.push((true, b"0000".to_vec()));
            i += 4;
            continue;
        }
        if len < 4 || i + len > body.len() {
            break;
        }
        lines.push((false, body[i..i + len].to_vec()));
        i += len;
    }
    let trailing = &body[i..];
    // Classify: a ref line is `<sha> <ref>[NUL caps]LF`.
    struct RefLine {
        index: usize,
        name: Vec<u8>,
        caps: Option<Vec<u8>>,
    }
    let mut refs: Vec<RefLine> = Vec::new();
    for (index, (flush, raw)) in lines.iter().enumerate() {
        if *flush || raw.len() < 4 {
            continue;
        }
        let payload = &raw[4..];
        let Some(space) = payload.iter().position(|b| *b == b' ') else {
            continue;
        };
        let (sha, rest) = (&payload[..space], &payload[space + 1..]);
        if sha.len() != 40 || !sha.iter().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let rest = rest.strip_suffix(b"\n").unwrap_or(rest);
        let (name, caps) = match rest.iter().position(|b| *b == 0) {
            Some(nul) => (&rest[..nul], Some(rest[nul + 1..].to_vec())),
            None => (rest, None),
        };
        if name.is_empty() || name.contains(&b' ') {
            continue;
        }
        refs.push(RefLine {
            index,
            name: name.to_vec(),
            caps,
        });
    }
    if refs.is_empty() {
        return body.to_vec();
    }
    let mut drop = vec![false; lines.len()];
    let mut carried_caps: Option<Vec<u8>> = None;
    for r in &refs {
        let hidden = std::str::from_utf8(&r.name).is_ok_and(crate::git::git_http::is_hidden_ref);
        if !hidden {
            continue;
        }
        drop[r.index] = true;
        if carried_caps.is_none() {
            carried_caps = r.caps.clone();
        }
    }
    if drop.iter().all(|d| !d) {
        return body.to_vec();
    }
    // Re-emit, moving dropped capabilities onto the first surviving ref.
    let mut out = Vec::with_capacity(body.len());
    let mut caps_moved = carried_caps.is_none();
    for (index, (flush, raw)) in lines.iter().enumerate() {
        if drop[index] {
            continue;
        }
        if !caps_moved && !flush {
            let payload = &raw[4..];
            let is_ref = payload
                .iter()
                .position(|b| *b == b' ')
                .is_some_and(|space| {
                    let sha = &payload[..space];
                    sha.len() == 40 && sha.iter().all(|b| b.is_ascii_hexdigit())
                });
            if is_ref {
                if let Some(caps) = carried_caps.take() {
                    let stripped = raw.strip_suffix(b"\n").unwrap_or(raw);
                    let mut rebuilt = stripped.to_vec();
                    rebuilt.push(0);
                    rebuilt.extend_from_slice(&caps);
                    rebuilt.push(b'\n');
                    let len = rebuilt.len() + 4;
                    out.extend_from_slice(format!("{len:04x}").as_bytes());
                    out.extend_from_slice(&rebuilt);
                    caps_moved = true;
                    continue;
                }
            }
        }
        out.extend_from_slice(raw);
    }
    out.extend_from_slice(trailing);
    out
}

/// The process-wide proxy client (connection pool shared by every proxied
/// call; loopback only, so no per-request construction).
static SHARED_CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder()
        .build()
        .expect("source proxy reqwest client")
});

/// Forward one smart-HTTP request to the platform node. The operator token
/// rides a Bearer header (loopback only, never a URL); the client's auth
/// headers are never forwarded. `Err` is already the mapped failure
/// response (unreachable, unreadable, or a refused platform answer).
#[allow(clippy::result_large_err)] // `Response` erases the error type by construction.
pub async fn forward_raw(
    method: reqwest::Method,
    url: &str,
    token: &str,
    content_type: Option<&str>,
    policy: Option<PushPolicy>,
    body: Vec<u8>,
) -> Result<UpstreamAnswer, Response> {
    let mut headers = upstream_headers(token, content_type);
    headers.insert(
        header::USER_AGENT,
        "noite-runner-source-proxy".parse().expect("user agent"),
    );
    let mut req = SHARED_CLIENT.request(method, url).headers(headers);
    if let Some(policy) = policy {
        req = req.header(PUSH_POLICY_HEADER, policy.header_value());
    }
    // The push body is bounded by the platform cap at admission, so one
    // buffered forward holds no more than the node itself would stream.
    req = req.body(body);
    let res = match req.send().await {
        Ok(res) => res,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "source proxy: platform unreachable");
            return Err((
                StatusCode::BAD_GATEWAY,
                "noite: source backend unreachable; retry",
            )
                .into_response());
        }
    };
    let status = res.status();
    let ok = status.is_success();
    // Upstream answers a smart-HTTP content type the client parses; anything
    // else (a node error page) must never reach git as a pack.
    let ct = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = match res.bytes().await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "source proxy: platform body unreadable");
            return Err((
                StatusCode::BAD_GATEWAY,
                "noite: source backend answer unreadable; retry",
            )
                .into_response());
        }
    };
    if !(ok && is_smart_http_content_type(&ct)) {
        return Err(map_upstream_failure(status, &ct, &bytes));
    }
    Ok(UpstreamAnswer {
        content_type: ct,
        body: bytes.to_vec(),
    })
}

fn is_smart_http_content_type(ct: &str) -> bool {
    ct.starts_with("application/x-git-upload-pack-advertisement")
        || ct.starts_with("application/x-git-receive-pack-advertisement")
        || ct.starts_with("application/x-git-upload-pack-result")
        || ct.starts_with("application/x-git-receive-pack-result")
}

/// The client's bearer is already authorized; an upstream refusal is an
/// operator-side failure. 413 (over the node's push cap) passes through —
/// the client must split the push — everything else fails closed with a
/// stable message (the cause stays in the log).
pub fn map_upstream_failure(
    status: reqwest::StatusCode,
    content_type: &str,
    body: &[u8],
) -> Response {
    if status == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "noite: push exceeds the source limit; push in smaller batches",
        )
            .into_response();
    }
    tracing::warn!(status = %status, content_type = %content_type, body = %String::from_utf8_lossy(&body[..body.len().min(300)]), "source proxy: platform refused");
    (
        StatusCode::BAD_GATEWAY,
        "noite: source backend refused the request; retry, and contact the operator if it persists",
    )
        .into_response()
}

/// Build the upstream request headers for one proxied call: Bearer operator
/// token plus the smart-HTTP method's content type (absent on bodiless
/// reads). Pure so tests pin it without a node.
pub fn upstream_headers(token: &str, content_type: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().expect("bearer header"),
    );
    if let Some(content_type) = content_type {
        headers.insert(
            header::CONTENT_TYPE,
            content_type.parse().expect("content type"),
        );
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(payload: &[u8]) -> Vec<u8> {
        let mut out = format!("{:04x}", payload.len() + 4).into_bytes();
        out.extend_from_slice(payload);
        out
    }

    fn advertisement(refnames: &[&str]) -> Vec<u8> {
        let mut body = pkt(b"# service=git-upload-pack\n");
        body.extend_from_slice(b"0000");
        for (i, name) in refnames.iter().enumerate() {
            let mut line = format!("{} {}", "a".repeat(40), name).into_bytes();
            if i == 0 {
                line.extend_from_slice(
                    b"\0report-status side-band-64k symref=HEAD:refs/heads/main",
                );
            }
            line.push(b'\n');
            body.extend_from_slice(&pkt(&line));
        }
        body.extend_from_slice(b"0000");
        body
    }

    fn advertised_refs(body: &[u8]) -> Vec<String> {
        let mut refs = Vec::new();
        let mut i = 0;
        while i + 4 <= body.len() {
            let len = usize::from_str_radix(
                std::str::from_utf8(&body[i..i + 4]).unwrap_or("0").trim(),
                16,
            )
            .unwrap_or(0);
            if len == 0 {
                i += 4;
                continue;
            }
            if len < 4 || i + len > body.len() {
                break;
            }
            let payload = &body[i + 4..i + len];
            i += len;
            let line = std::str::from_utf8(payload).unwrap_or("");
            if let Some((_, rest)) = line.split_once(' ') {
                let name = rest.split('\0').next().unwrap_or("").trim_end_matches('\n');
                if name.starts_with("refs/") {
                    refs.push(name.to_string());
                }
            }
        }
        refs
    }

    #[test]
    fn advertisement_drops_hidden_refs_and_keeps_caps() {
        let body = advertisement(&[
            "refs/heads/main",
            "refs/noite/builds/pin-1",
            "refs/drafts/d1",
            "refs/previews/user/wip",
            "refs/heads/feature",
            "refs/tags/v1",
        ]);
        let filtered = filter_advertisement(&body);
        assert_eq!(
            advertised_refs(&filtered),
            vec!["refs/heads/main", "refs/heads/feature", "refs/tags/v1"]
        );
        // Capabilities survived on the first surviving ref line.
        let text = String::from_utf8_lossy(&filtered);
        assert!(text.contains("symref=HEAD:refs/heads/main"), "{text}");
        assert!(text.contains("# service=git-upload-pack"), "{text}");
    }

    #[test]
    fn advertisement_moves_caps_off_a_dropped_first_line() {
        // The hidden ref carries the capabilities (as if the node listed it
        // first): they must move to the next surviving ref, not vanish.
        let mut body = pkt(b"# service=git-upload-pack\n");
        body.extend_from_slice(b"0000");
        let mut hidden = format!("{} refs/noite/builds/pin-9", "b".repeat(40)).into_bytes();
        hidden.extend_from_slice(b"\0report-status side-band-64k\n");
        body.extend_from_slice(&pkt(&hidden));
        let visible = format!("{} refs/heads/main\n", "a".repeat(40)).into_bytes();
        body.extend_from_slice(&pkt(&visible));
        body.extend_from_slice(b"0000");
        let filtered = filter_advertisement(&body);
        assert_eq!(advertised_refs(&filtered), vec!["refs/heads/main"]);
        let text = String::from_utf8_lossy(&filtered);
        assert!(text.contains("report-status"), "{text}");
    }

    #[test]
    fn advertisement_without_hidden_refs_passes_through() {
        let body = advertisement(&["refs/heads/main"]);
        assert_eq!(filter_advertisement(&body), body);
    }

    #[test]
    fn git_paths_shape_like_the_node_serves() {
        assert_eq!(
            git_path("noite", "p-abc", "info/refs"),
            "/git/noite/p-abc.git/info/refs"
        );
        assert_eq!(
            upstream_url(
                "http://127.0.0.1:18901",
                "noite",
                "p-abc",
                "git-receive-pack"
            ),
            "http://127.0.0.1:18901/git/noite/p-abc.git/git-receive-pack"
        );
    }

    #[test]
    fn bearer_headers_carry_no_client_credentials() {
        let headers = upstream_headers("op-token", Some("application/x-git-receive-pack-request"));
        assert_eq!(headers[header::AUTHORIZATION], "Bearer op-token");
    }
    #[test]
    fn push_policy_header_values_match_the_node_contract() {
        assert_eq!(PushPolicy::FastForward.header_value(), "fast-forward");
        assert_eq!(PushPolicy::Any.header_value(), "any");
        assert_eq!(super::PUSH_POLICY_HEADER, "X-Artifacts-Push-Policy");
    }

    #[test]
    fn receive_report_parses_ok_and_ng_lines() {
        let mut body = Vec::new();
        for line in [
            "ok refs/heads/main\n",
            "ng refs/heads/x denied\n",
            "unpack ok\n",
        ] {
            let total = line.len() + 4;
            body.extend_from_slice(format!("{total:04x}").as_bytes());
            body.extend_from_slice(line.as_bytes());
        }
        body.extend_from_slice(b"0000");
        let (ok, ng) = parse_receive_report(&body);
        assert_eq!(ok, vec!["refs/heads/main"]);
        assert_eq!(ng.len(), 1);
        assert!(ng[0].starts_with("refs/heads/x"));
    }

    #[test]
    fn garbage_report_is_empty_never_ok() {
        let (ok, _) = parse_receive_report(b"not a report");
        assert!(ok.is_empty());
    }
}
