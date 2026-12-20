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
    body::Body,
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

/// Forward one smart-HTTP request to the platform node and stream its answer
/// back. Thin wrapper over [`forward_raw`] for the pure pass-through paths
/// (advertisement, fetch).
pub async fn forward(
    method: reqwest::Method,
    url: &str,
    token: &str,
    content_type: Option<&str>,
    policy: Option<PushPolicy>,
    body: Vec<u8>,
) -> Response {
    match forward_raw(method, url, token, content_type, policy, body).await {
        Ok(answer) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, answer.content_type)],
            Body::from(answer.body),
        )
            .into_response(),
        Err(response) => response,
    }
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
