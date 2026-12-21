//! Typed client for the platform node's Artifacts host control API.
//!
//! The node serves `/_cello/artifacts/v1` on its **internal** listener only,
//! authed by `Bearer <CELLO_OPERATOR_TOKEN>` on every request. Error bodies
//! are always `{"error":{"code","message","numericCode"}}`; this client maps
//! them onto [`ArtifactsError`] so callers branch on `is_not_found()` instead
//! of string-matching bodies.

// Contract surface, consumed slice by slice: repo lifecycle plus refs land in
// this slice; tokens, log/commits/tree/blobs/file, fork and import-bundle
// arrive with the forge-read, token-broker and legacy-importer slices.
#![allow(dead_code)]

use serde::{Deserialize, Serialize};

use super::identity::NAMESPACE;

/// The host control surface one platform node answers. Every method takes the
/// namespace explicitly; the runner always passes [`NAMESPACE`].
///
/// `Debug` is redacted by hand: the operator token must never land in a log
/// line, a panic, or an error chain that formats the client.
#[derive(Clone)]
pub struct ArtifactsHost {
    client: reqwest::Client,
    base: String,
    token: String,
}

impl std::fmt::Debug for ArtifactsHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArtifactsHost")
            .field("base", &self.base)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl ArtifactsHost {
    /// `base` is the node's internal origin (`http://127.0.0.1:<port>`, no
    /// trailing slash); `token` is the runner-generated operator token.
    pub fn new(base: &str, token: &str) -> Self {
        Self {
            client: reqwest::Client::builder()
                .build()
                .expect("artifacts host reqwest client"),
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
        }
    }

    /// `true` when the node answers the control API (the readiness probe and
    /// the real-node gate use this; unit tests never call it).
    pub async fn reachable(&self) -> bool {
        self.list_repos(NAMESPACE, 1, None).await.is_ok()
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn authed(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.bearer_auth(&self.token)
    }

    async fn read<T: serde::de::DeserializeOwned>(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<T, ArtifactsError> {
        let res = self
            .authed(req)
            .send()
            .await
            .map_err(|e| ArtifactsError::transport(format!("{e:#}")))?;
        let status = res.status();
        if status.is_success() {
            res.json::<T>()
                .await
                .map_err(|e| ArtifactsError::transport(format!("decode: {e:#}")))
        } else {
            Err(decode_error(status, res.bytes().await.unwrap_or_default()).await)
        }
    }

    fn repos_path(ns: &str, name: &str) -> String {
        format!("/_cello/artifacts/v1/namespaces/{ns}/repos/{name}")
    }

    /// Create the project's repo (idempotent by name: an existing repo reads
    /// as `ALREADY_EXISTS`, which the caller treats as success — a retried
    /// create after a crash must converge, never fork a second incarnation).
    pub async fn create_repo(
        &self,
        ns: &str,
        name: &str,
        default_branch: &str,
    ) -> Result<RepoCreated, ArtifactsError> {
        let body = serde_json::json!({
            "name": name,
            "defaultBranch": default_branch,
        });
        self.read(self.client.post(self.url(&Self::repos(ns))).json(&body))
            .await
    }

    fn repos(ns: &str) -> String {
        format!("/_cello/artifacts/v1/namespaces/{ns}/repos")
    }

    pub async fn list_repos(
        &self,
        ns: &str,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<RepoList, ArtifactsError> {
        let mut url = format!("{}?limit={limit}", self.url(&Self::repos(ns)));
        if let Some(cursor) = cursor {
            url.push_str("&cursor=");
            url.push_str(&encode_query(cursor));
        }
        self.read(self.client.get(url)).await
    }

    pub async fn repo_info(&self, ns: &str, name: &str) -> Result<RepoInfo, ArtifactsError> {
        self.read(self.client.get(self.url(&Self::repos_path(ns, name))))
            .await
    }

    /// Delete the project's repo. `true` = deleted, `false` = already absent
    /// (the node answers both as 200); both converge a purge retry.
    pub async fn delete_repo(&self, ns: &str, name: &str) -> Result<bool, ArtifactsError> {
        self.read::<serde_json::Value>(self.client.delete(self.url(&Self::repos_path(ns, name))))
            .await
            .map(|v| v.as_bool().unwrap_or(true))
    }

    /// Fork one repo into another (branch-seed and rename flows use this;
    /// plain creates do not).
    pub async fn fork_repo(
        &self,
        ns: &str,
        name: &str,
        target: &str,
    ) -> Result<RepoCreated, ArtifactsError> {
        let body = serde_json::json!({ "target": target });
        self.read(
            self.client
                .post(self.url(&format!("{}/fork", Self::repos_path(ns, name))))
                .json(&body),
        )
        .await
    }

    /// Stream a full-history bundle into an empty repo (`201` created /
    /// `200` filled / `409 ALREADY_EXISTS` when the repo has commits). The
    /// legacy importer (a later slice) owns this; it lives here so the
    /// transport stays in one place.
    pub async fn import_bundle(
        &self,
        ns: &str,
        name: &str,
        bundle: Vec<u8>,
    ) -> Result<serde_json::Value, ArtifactsError> {
        self.read(
            self.client
                .post(self.url(&format!("{}/import-bundle", Self::repos_path(ns, name))))
                .header("content-type", "application/octet-stream")
                .body(bundle),
        )
        .await
    }

    /// Mint a short-lived repo token (per-operation mints; the host never
    /// needs a long-lived secret).
    pub async fn create_token(
        &self,
        ns: &str,
        name: &str,
        scope: &str,
        ttl_secs: u64,
    ) -> Result<RepoToken, ArtifactsError> {
        let body = serde_json::json!({ "scope": scope, "ttl": ttl_secs });
        self.read(
            self.client
                .post(self.url(&format!("{}/tokens", Self::repos_path(ns, name))))
                .json(&body),
        )
        .await
    }

    pub async fn list_refs(
        &self,
        ns: &str,
        name: &str,
        prefix: Option<&str>,
    ) -> Result<RefList, ArtifactsError> {
        self.list_refs_cursor(ns, name, prefix, None).await
    }

    /// One refs page, following `cursor` for projects with more refs than
    /// one page holds (the importer walks every page; single-page callers
    /// keep using [`list_refs`]).
    pub async fn list_refs_cursor(
        &self,
        ns: &str,
        name: &str,
        prefix: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<RefList, ArtifactsError> {
        let mut url = self.url(&format!("{}/refs", Self::repos_path(ns, name)));
        let mut separator = "?";
        if let Some(prefix) = prefix {
            url.push_str(separator);
            url.push_str("prefix=");
            url.push_str(&encode_query(prefix));
            separator = "&";
        }
        if let Some(cursor) = cursor {
            url.push_str(separator);
            url.push_str("cursor=");
            url.push_str(&encode_query(cursor));
        }
        self.read(self.client.get(url)).await
    }

    /// Newest-first first-parent log for one ref. The node answers a bare
    /// JSON array of commit metadata (never an enveloped object).
    pub async fn log(
        &self,
        ns: &str,
        name: &str,
        git_ref: &str,
        limit: usize,
    ) -> Result<Vec<CommitEntry>, ArtifactsError> {
        let url = format!(
            "{}/log?ref={}&limit={limit}",
            self.url(&Self::repos_path(ns, name)),
            encode_query(git_ref),
        );
        self.read(self.client.get(url)).await
    }

    pub async fn commit(
        &self,
        ns: &str,
        name: &str,
        sha: &str,
    ) -> Result<CommitDetail, ArtifactsError> {
        self.read(
            self.client
                .get(self.url(&format!("{}/commits/{sha}", Self::repos_path(ns, name)))),
        )
        .await
    }

    /// Smart-HTTP remote for one repo, for `git fetch`/`push` over the
    /// node's public listener: `{public}/git/{ns}/{name}.git`. The runner
    /// passes the operator token as a Bearer extra header, never in the URL.
    pub fn git_remote(public_base: &str, ns: &str, name: &str) -> String {
        format!("{}/git/{ns}/{name}.git", public_base.trim_end_matches('/'))
    }
}

/// What the node answers with: `{"error":{"code","message","numericCode"}}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactsError {
    /// HTTP status of the answer.
    pub status: u16,
    /// Machine code (`NOT_FOUND`, `ALREADY_EXISTS`, `INVALID_INPUT`, …).
    pub code: String,
    /// Human message.
    pub message: String,
}

impl ArtifactsError {
    pub fn transport(message: String) -> Self {
        Self {
            status: 0,
            code: "TRANSPORT".to_string(),
            message,
        }
    }

    /// `true` for a transport failure or a 5xx: the caller retries.
    pub fn retryable(&self) -> bool {
        self.status == 0 || self.status >= 500
    }

    /// `true` for 404 `NOT_FOUND`: the repo/ref/sha is absent.
    pub fn is_not_found(&self) -> bool {
        self.status == 404
    }

    /// `true` for 409: the repo already exists (or has commits).
    pub fn is_conflict(&self) -> bool {
        self.status == 409
    }
}

impl std::fmt::Display for ArtifactsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "artifacts {} {}: {}",
            self.status, self.code, self.message
        )
    }
}

impl std::error::Error for ArtifactsError {}

async fn decode_error(status: reqwest::StatusCode, body: bytes::Bytes) -> ArtifactsError {
    let parsed: Option<ErrorBody> = serde_json::from_slice(&body).ok();
    match parsed {
        Some(parsed) => ArtifactsError {
            status: status.as_u16(),
            code: parsed.error.code,
            message: parsed.error.message,
        },
        None => ArtifactsError {
            status: status.as_u16(),
            code: "UNPARSEABLE".to_string(),
            message: String::from_utf8_lossy(&body).into_owned(),
        },
    }
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Debug, Deserialize)]
struct ErrorDetail {
    code: String,
    message: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepoCreated {
    pub id: String,
    pub name: String,
    pub remote: String,
    #[serde(default)]
    pub token: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepoInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename = "defaultBranch")]
    pub default_branch: Option<String>,
    #[serde(default, rename = "lastPushAt")]
    pub last_push_at: Option<String>,
    #[serde(default)]
    pub remote: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepoList {
    #[serde(default)]
    pub repos: Vec<RepoInfo>,
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepoToken {
    pub id: String,
    /// The secret is in `plaintext`, not `token`.
    pub plaintext: String,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default, rename = "expiresAt")]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitRef {
    pub name: String,
    #[serde(default, rename = "shortName")]
    pub short_name: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    pub hash: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RefList {
    #[serde(default)]
    pub refs: Vec<GitRef>,
    #[serde(default)]
    pub cursor: Option<String>,
}

/// One commit the node's `log` answers: the binding's `CommitMetadata`
/// (camelCase), every field but the hash optional so a newer node shape
/// still decodes.
#[derive(Debug, Clone, Deserialize)]
pub struct CommitIdentity {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub email: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommitEntry {
    pub hash: String,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default, rename = "treeHash")]
    pub tree_hash: Option<String>,
    #[serde(default)]
    pub author: Option<CommitIdentity>,
    #[serde(default)]
    pub committer: Option<CommitIdentity>,
    #[serde(default)]
    pub parents: Vec<String>,
    #[serde(default, rename = "authoredAt")]
    pub authored_at: Option<i64>,
    #[serde(default, rename = "committedAt")]
    pub committed_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommitDetail {
    pub hash: String,
    #[serde(default, rename = "treeHash")]
    pub tree_hash: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

/// Minimal query-value encoding for the control API: refs carry `/` (legal
/// raw in a query) while cursors are opaque; anything outside the unreserved
/// set plus `/` encodes, so a value can never split the query.
fn encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct PushEventInput {
    pub namespace: String,
    pub repo: String,
    #[serde(rename = "repoId")]
    pub repo_id: String,
    #[serde(rename = "ref")]
    pub ref_name: String,
    #[serde(rename = "newSha")]
    pub new_sha: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_paths_match_the_contract() {
        assert_eq!(
            ArtifactsHost::repos("noite"),
            "/_cello/artifacts/v1/namespaces/noite/repos"
        );
        assert_eq!(
            ArtifactsHost::repos_path("noite", "p-abc"),
            "/_cello/artifacts/v1/namespaces/noite/repos/p-abc"
        );
        assert_eq!(
            ArtifactsHost::git_remote("http://127.0.0.1:18901", "noite", "p-abc"),
            "http://127.0.0.1:18901/git/noite/p-abc.git"
        );
    }

    #[test]
    fn error_predicates_branch_retries() {
        let not_found = ArtifactsError {
            status: 404,
            code: "NOT_FOUND".to_string(),
            message: "nope".to_string(),
        };
        assert!(not_found.is_not_found());
        assert!(!not_found.is_conflict());
        assert!(!not_found.retryable());
        let transport = ArtifactsError::transport("down".to_string());
        assert!(transport.retryable());
        let busy = ArtifactsError {
            status: 503,
            code: "INTERNAL_ERROR".to_string(),
            message: "x".to_string(),
        };
        assert!(busy.retryable());
    }

    #[tokio::test]
    async fn error_body_decodes_the_contract_shape() {
        let err = decode_error(
            reqwest::StatusCode::NOT_FOUND,
            bytes::Bytes::from(
                r#"{"error":{"code":"NOT_FOUND","message":"unknown repo","numericCode":10404}}"#,
            ),
        )
        .await;
        assert!(err.is_not_found());
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "unknown repo");
    }
}
