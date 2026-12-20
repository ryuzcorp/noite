//! Test-only helpers shared by the runner's integration-style tests.
//!
//! The S3 stand-in answers every LIST with an empty `ListObjectsV2` page, so
//! the S3 side of purge/rename/environment teardown is a no-op instead of a
//! dial to RustFS. Object bodies and deletes are never reached by the tests
//! that use it (an empty listing short-circuits both).

/// An endpoint that is bound but never answers, like a daemon that is
/// booting or restarting: the socket stays held for the rest of the test and
/// each connection is closed before a response. Returns its URL.
///
/// A released ephemeral port is *not* a dead endpoint: the kernel hands it
/// to this process's next `bind("127.0.0.1:0")`, so a stand-in server
/// another test spawns in parallel can be born on the very address that was
/// meant to refuse. That is exactly how the edge-table push tests flaked:
/// a "nothing listens here" push landed in a parallel test's fake Caddy
/// admin, which accepted the table and counted it. Hold the port instead.
pub async fn spawn_unresponsive_endpoint() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind unresponsive endpoint");
    let addr = listener.local_addr().expect("unresponsive addr");
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            // Close unanswered: the client sees an unreachable daemon.
            drop(socket);
        }
    });
    format!("http://{addr}")
}

/// A scratch directory that removes itself on drop — including on a
/// failing assert (test threads unwind), so a failing run never piles
/// leaked fixtures into `/tmp` for the next run to trip over. Every test
/// helper that builds a temp dir returns this instead of a bare path.
pub struct TempDir {
    path: std::path::PathBuf,
}

impl TempDir {
    /// Create a fresh unique directory under the system temp dir. `prefix`
    /// names the owning test area (`noite-void-migrate-cap-total`, ...).
    pub fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            crate::models::new_id()
        ));
        std::fs::create_dir_all(&path).expect("test scratch dir");
        Self { path }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Spawn the in-process S3 stub and return its endpoint URL.
///
/// LIST answers an empty `ListObjectsV2` page; object GET/HEAD answer 404
/// `NoSuchKey` (callers read "nothing there" instead of dialing RustFS), and
/// object PUT/DELETE succeed into the void. Bodies and listings therefore
/// never reach a real store, while missing-vs-unreachable keeps working:
/// only a transport failure (not this stub) is an outage.
pub async fn spawn_s3_stub() -> String {
    spawn_s3_stub_recording().await.0
}

/// Whether the request line carries a `?versions` (ListObjectVersions)
/// operation: test stubs answer it with an empty `ListVersionsResult`, like
/// a store with no versions under the prefix — never with a key listing.
pub(crate) fn stub_query_has_versions(request_line: &str) -> bool {
    let Some(query) = request_line
        .split_whitespace()
        .nth(1)
        .and_then(|target| target.split_once('?').map(|(_, query)| query))
    else {
        return false;
    };
    query
        .split('&')
        .any(|pair| pair.split_once('=').map(|(k, _)| k).unwrap_or(pair) == "versions")
}
/// [`spawn_s3_stub`] plus the request lines it saw (`GET /noite?list-type=2…`),
/// so a test can prove which prefix a purge walked.
pub async fn spawn_s3_stub_recording() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    fn is_object_op(request: &[u8]) -> Option<bool> {
        let line = request
            .split(|byte| *byte == b'\n')
            .next()
            .and_then(|line| std::str::from_utf8(line).ok())?;
        let target = line.split_whitespace().nth(1)?;
        let mut halves = target.splitn(2, '?');
        let path = halves.next().unwrap_or("");
        let query = halves.next().unwrap_or("");
        // Bucket actions (LIST, batch delete) sign with or without a
        // trailing slash; only a `list-type` query makes one a listing.
        if query.contains("list-type") {
            return Some(false);
        }
        Some(path.trim_start_matches('/').contains('/'))
    }

    fn is_read(request: &[u8]) -> bool {
        request.starts_with(b"GET ") || request.starts_with(b"HEAD ")
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind s3 stub");
    let addr = listener.local_addr().expect("stub addr");
    let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = std::sync::Arc::default();
    let record = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let record = record.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 8192];
                let read = sock.read(&mut buf).await.unwrap_or(0);
                let request_line = String::from_utf8_lossy(&buf[..read])
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string();
                if !request_line.is_empty() {
                    record
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(request_line.clone());
                }
                let body = if stub_query_has_versions(&request_line) {
                    concat!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                        "<ListVersionsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
                        "<Name>noite</Name><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>",
                        "</ListVersionsResult>"
                    )
                } else if is_object_op(&buf).unwrap_or(false) {
                    if is_read(&buf) {
                        concat!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                            "<Error><Code>NoSuchKey</Code>",
                            "<Message>missing</Message></Error>",
                        )
                    } else {
                        ""
                    }
                } else {
                    concat!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                        "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
                        "<Name>noite</Name><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>",
                        "</ListBucketResult>"
                    )
                };
                let status = if is_object_op(&buf).unwrap_or(false) && is_read(&buf) {
                    "404 Not Found"
                } else {
                    "200 OK"
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), seen)
}

/// A tiny stateful S3 stand-in for tests that must observe real objects:
/// LIST returns every stored key under the requested prefix, GET returns the
/// body (`404 NoSuchKey` when missing), PUT stores the body, DELETE removes the
/// key and HEAD answers `200`/`404`. Only the operations rename/purge use are
/// covered; the map is keyed by object key and shared with the test.
pub async fn spawn_stateful_s3_stub() -> (
    String,
    std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
) {
    use std::collections::BTreeMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Companion-key prefix: stored headers live in the same map under a key
    /// no listing or object read can confuse with a real S3 key.
    const META_PREFIX: &str = "\u{0}meta\u{0}";
    /// Companion-key prefix overriding one object's LIST `LastModified`.
    const MTIME_PREFIX: &str = "\u{0}mtime\u{0}";
    /// Binary bodies (git bundles, packs) cannot live in the map's `String`
    /// values verbatim. They are stored as this marker plus lower-case hex;
    /// LIST/GET still see one object, and GET decodes it back to raw bytes.
    const BINARY_PREFIX: &str = "\u{0}hex\u{0}";

    fn hex_encode(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }

    fn hex_decode(text: &str) -> Option<Vec<u8>> {
        if !text.len().is_multiple_of(2) {
            return None;
        }
        let mut out = Vec::with_capacity(text.len() / 2);
        let bytes = text.as_bytes();
        for pair in bytes.chunks(2) {
            let hi = (pair[0] as char).to_digit(16)?;
            let lo = (pair[1] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
        }
        Some(out)
    }

    fn encode_body(bytes: &[u8]) -> String {
        match std::str::from_utf8(bytes) {
            Ok(text) if !text.starts_with(BINARY_PREFIX) => text.to_string(),
            _ => format!("{BINARY_PREFIX}{}", hex_encode(bytes)),
        }
    }

    fn decode_body(value: &str) -> Option<Vec<u8>> {
        value.strip_prefix(BINARY_PREFIX).and_then(hex_decode)
    }

    fn percent_decode(value: &str) -> String {
        let bytes = value.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'%' if index + 2 < bytes.len() => {
                    let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                    if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                        out.push(byte);
                        index += 3;
                        continue;
                    }
                    out.push(bytes[index]);
                    index += 1;
                }
                byte => {
                    out.push(byte);
                    index += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn query_param(query: &str, name: &str) -> Option<String> {
        query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == name).then(|| percent_decode(value))
        })
    }

    async fn read_request(sock: &mut tokio::net::TcpStream) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let read = sock.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                return buf;
            }
            buf.extend_from_slice(&chunk[..read]);
            let Some(head) = buf.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let header_end = head + 4;
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= header_end + length {
                return buf;
            }
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stateful s3 stub");
    let addr = listener.local_addr().expect("stub addr");
    let objects: std::sync::Arc<std::sync::Mutex<BTreeMap<String, String>>> =
        std::sync::Arc::default();
    let store = objects.clone();
    // A fresh map may reuse a dropped stub's address; start its counts at 0.
    stub_op_counts()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retain(|(map, _), _| *map != stub_map_id(&objects));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let store = store.clone();
            tokio::spawn(async move {
                let request = read_request(&mut sock).await;
                let text = String::from_utf8_lossy(&request);
                let mut lines = text.split("\r\n");
                let Some(first) = lines.next() else {
                    return;
                };
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or_default();
                let target = parts.next().unwrap_or_default();
                let (path, query) = target.split_once('?').unwrap_or((target, ""));
                let path = percent_decode(path.trim_start_matches('/'));
                let (_, key) = path.split_once('/').unwrap_or((path.as_str(), ""));
                let body_start = request
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|pos| pos + 4)
                    .unwrap_or(request.len());
                let raw_body = &request[body_start.min(request.len())..];
                let body = text.get(body_start..).unwrap_or("").to_string();
                // Headers the transfer copy carries: exactly the set
                // `crate::transfer::transfer::keeps_header` preserves — content type, the
                // standard content headers, and every `x-amz-meta-*`. The stub
                // keeps them beside the body under a reserved companion key,
                // invisible to LIST, so a test can prove a copy preserved every
                // header its manifest claims.
                let mut headers = std::collections::BTreeMap::new();
                for line in text.get(..body_start).unwrap_or("").split("\r\n").skip(1) {
                    let Some((name, value)) = line.split_once(':') else {
                        continue;
                    };
                    let name = name.trim().to_ascii_lowercase();
                    if crate::transfer::transfer::keeps_header(&name) {
                        headers.insert(name, value.trim().to_string());
                    }
                }
                let meta_key = format!("{META_PREFIX}{key}");
                let stored_meta: Option<serde_json::Value> = store
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&meta_key)
                    .and_then(|json| serde_json::from_str(json).ok());
                let is_list = query_param(query, "list-type").as_deref() == Some("2");
                let is_versions = query
                    .split('&')
                    .any(|pair| pair.split_once('=').map(|(k, _)| k).unwrap_or(pair) == "versions");
                let is_versioning = query.split('&').any(|pair| {
                    pair.split_once('=').map(|(k, _)| k).unwrap_or(pair) == "versioning"
                });
                if method == "HEAD" || is_list {
                    let op = if is_list { "LIST" } else { "HEAD" };
                    *stub_op_counts()
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .entry((stub_map_id(&store), op))
                        .or_default() += 1;
                }
                let (status, body) = if is_versioning {
                    // The transfer D1 gate proves a scratch bucket has no
                    // version history; the `versioned-scratch` bucket models
                    // the refused shape.
                    let bucket = path.split('/').next().unwrap_or_default();
                    if bucket == "versioned-scratch" {
                        (
                            "200 OK",
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                             <VersioningConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01\">\
                             <Status>Enabled</Status></VersioningConfiguration>"
                                .to_string(),
                        )
                    } else {
                        (
                            "200 OK",
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                             <VersioningConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01\"/>"
                                .to_string(),
                        )
                    }
                } else if is_versions {
                    (
                        "200 OK",
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                         <ListVersionsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                         <Name>noite</Name><MaxKeys>1000</MaxKeys>\
                         <IsTruncated>false</IsTruncated></ListVersionsResult>"
                            .to_string(),
                    )
                } else if is_list {
                    let prefix = query_param(query, "prefix").unwrap_or_default();
                    let max_keys = query_param(query, "max-keys")
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(1000)
                        .clamp(1, 1000);
                    let start = query_param(query, "continuation-token")
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(0);
                    let mut contents = String::new();
                    let mut count = 0_usize;
                    let map = store.lock().unwrap_or_else(|p| p.into_inner());
                    let entries: Vec<(&String, &String)> = map
                        .iter()
                        .filter(|(key, _)| {
                            !key.starts_with(META_PREFIX)
                                && !key.starts_with(MTIME_PREFIX)
                                && key.starts_with(&prefix)
                        })
                        .collect();
                    let total = entries.len();
                    let end = start.saturating_add(max_keys).min(total);
                    for (key, value) in entries.get(start.min(total)..end).unwrap_or(&[]) {
                        count += 1;
                        let mtime = map
                            .get(&format!("{MTIME_PREFIX}{key}"))
                            .cloned()
                            .unwrap_or_else(|| "2026-01-01T00:00:00.000Z".to_string());
                        contents.push_str(&format!(
                            "<Contents><Key>{key}</Key>\
                             <LastModified>{mtime}</LastModified>\
                             <ETag>\"etag\"</ETag><Size>{}</Size>\
                             <StorageClass>STANDARD</StorageClass></Contents>",
                            value.len()
                        ));
                    }
                    let truncated = if end < total {
                        format!("<IsTruncated>true</IsTruncated><NextContinuationToken>{end}</NextContinuationToken>")
                    } else {
                        "<IsTruncated>false</IsTruncated>".to_string()
                    };
                    (
                        "200 OK",
                        format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                             <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                             <Name>noite</Name><Prefix>{prefix}</Prefix>\
                             <KeyCount>{count}</KeyCount><MaxKeys>{max_keys}</MaxKeys>\
                             {truncated}{contents}</ListBucketResult>"
                        ),
                    )
                } else {
                    match method {
                        "PUT" => {
                            let meta = serde_json::json!({ "headers": headers });
                            let mut map = store.lock().unwrap_or_else(|p| p.into_inner());
                            map.insert(key.to_string(), encode_body(raw_body));
                            map.insert(meta_key.clone(), meta.to_string());
                            ("200 OK", String::new())
                        }
                        "GET" => {
                            let value = store
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .get(key)
                                .cloned();
                            match value {
                                Some(value) => ("200 OK", value),
                                None => (
                                    "404 Not Found",
                                    "<?xml version=\"1.0\"?><Error><Code>NoSuchKey</Code>\
                                     <Message>missing</Message></Error>"
                                        .to_string(),
                                ),
                            }
                        }
                        "HEAD" => {
                            let exists = store
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .contains_key(key);
                            if exists {
                                ("200 OK", String::new())
                            } else {
                                ("404 Not Found", String::new())
                            }
                        }
                        "DELETE" => {
                            let mut map = store.lock().unwrap_or_else(|p| p.into_inner());
                            // A test can hold the sentinel to force scratch
                            // cleanup to fail without changing the harness.
                            if key.starts_with("d1/") && map.contains_key("\u{0}fail-delete") {
                                ("500 Internal Server Error", String::new())
                            } else {
                                map.remove(key);
                                map.remove(&meta_key);
                                map.remove(&format!("{MTIME_PREFIX}{key}"));
                                ("204 No Content", String::new())
                            }
                        }
                        // Batch delete (`DeleteObjects ?delete`, what the
                        // prefix wipes use): every `<Key>` in the body is
                        // removed and echoed in the `DeleteResult` the S3
                        // client parses.
                        "POST" if query.contains("delete") => {
                            let mut store = store.lock().unwrap_or_else(|p| p.into_inner());
                            let mut deleted = String::new();
                            let mut rest = body.as_str();
                            while let Some(start) = rest.find("<Key>") {
                                let after = &rest[start + "<Key>".len()..];
                                let Some(end) = after.find("</Key>") else {
                                    break;
                                };
                                let key = &after[..end];
                                store.remove(key);
                                store.remove(&format!("{META_PREFIX}{key}"));
                                deleted.push_str(&format!("<Deleted><Key>{key}</Key></Deleted>"));
                                rest = &after[end + "</Key>".len()..];
                            }
                            (
                                "200 OK",
                                format!(
                                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                                     <DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                                     {deleted}</DeleteResult>"
                                ),
                            )
                        }
                        _ => ("400 Bad Request", String::new()),
                    }
                };
                let mut response_headers = String::new();
                let mut has_content_type = false;
                // A real store returns an object's stored metadata verbatim: an
                // object PUT without a content-type is read back without one.
                // The XML default below belongs only to list/error bodies.
                let object_get = method == "GET"
                    && !is_list
                    && !is_versions
                    && !is_versioning
                    && status == "200 OK";
                if method == "GET" && status == "200 OK" {
                    if let Some(meta) = &stored_meta {
                        if let Some(headers) = meta.get("headers").and_then(|v| v.as_object()) {
                            for (name, value) in headers {
                                if let Some(value) = value.as_str() {
                                    response_headers.push_str(&format!("{name}: {value}\r\n"));
                                    has_content_type |= name.eq_ignore_ascii_case("content-type");
                                }
                            }
                        }
                    }
                }
                if !has_content_type && !object_get {
                    response_headers.push_str("Content-Type: application/xml\r\n");
                }
                let body_bytes = if method == "GET" && status == "200 OK" {
                    decode_body(&body).unwrap_or_else(|| body.clone().into_bytes())
                } else {
                    body.into_bytes()
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\n{response_headers}\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body_bytes.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body_bytes).await;
            });
        }
    });
    (format!("http://{addr}"), objects)
}
/// One stored object's raw bytes, decoding the stateful stub's binary-body
/// marker. Tests that hand a stored git bundle or pack to git must use this
/// instead of the map value: a binary body is hex-encoded there so the map
/// stays `String`.
pub fn stub_object_bytes(
    objects: &std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
    key: &str,
) -> Option<Vec<u8>> {
    const BINARY_PREFIX: &str = "\u{0}hex\u{0}";
    let value = objects
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(key)?
        .clone();
    let Some(hex) = value.strip_prefix(BINARY_PREFIX) else {
        return Some(value.into_bytes());
    };
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

type StubObjectMap = std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>;

/// Request counts of the stateful S3 stubs, keyed by the stub's object map.
/// They live outside the map so tests that assert "nothing was written" see
/// only objects.
static STUB_OP_COUNTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(usize, &'static str), u64>>,
> = std::sync::LazyLock::new(Default::default);

fn stub_op_counts(
) -> &'static std::sync::Mutex<std::collections::HashMap<(usize, &'static str), u64>> {
    &STUB_OP_COUNTS
}

fn stub_map_id(objects: &StubObjectMap) -> usize {
    std::sync::Arc::as_ptr(objects) as usize
}

/// Number of requests the stateful S3 stub saw for one operation label
/// (`HEAD` or `LIST`).
pub fn stub_s3_op_count(objects: &StubObjectMap, op: &str) -> u64 {
    stub_op_counts()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&(stub_map_id(objects), op))
        .copied()
        .unwrap_or(0)
}

/// Override the `LastModified` timestamp the stateful S3 stub reports for one
/// object (the default is a fixed old date).
pub fn seed_s3_object_mtime(
    objects: &std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
    key: &str,
    mtime: &str,
) {
    objects
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(format!("\u{0}mtime\u{0}{key}"), mtime.to_string());
}

/// Seed one object with the exact headers a transfer copy must preserve. The
/// names are lower-cased into the same map the stub echoes back on GET.
pub fn seed_s3_object_with_headers(
    objects: &std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
    key: &str,
    body: &str,
    headers: &[(&str, &str)],
) {
    seed_s3_object_bytes_with_headers(objects, key, body.as_bytes(), headers);
}

/// Binary-body variant for git bundles/packs. The body is stored hex-encoded
/// under a reserved marker and decoded on GET, so a copy that streams it back
/// sees the exact bytes.
pub fn seed_s3_object_bytes_with_headers(
    objects: &std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
    key: &str,
    body: &[u8],
    headers: &[(&str, &str)],
) {
    let mut map = objects.lock().unwrap_or_else(|p| p.into_inner());
    let encoded = match std::str::from_utf8(body) {
        Ok(text) if !text.starts_with("\u{0}hex\u{0}") => text.to_string(),
        _ => {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let mut hex = String::with_capacity(body.len() * 2);
            for byte in body {
                hex.push(HEX[(byte >> 4) as usize] as char);
                hex.push(HEX[(byte & 0x0f) as usize] as char);
            }
            format!("\u{0}hex\u{0}{hex}")
        }
    };
    map.insert(key.to_string(), encoded);
    let headers: std::collections::BTreeMap<String, String> = headers
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.to_string()))
        .collect();
    map.insert(
        format!("\u{0}meta\u{0}{key}"),
        serde_json::json!({ "headers": headers }).to_string(),
    );
}

/// Seed one object plus the content type and `x-amz-meta-*` headers a
/// transfer copy must preserve. The stateful stub stores headers beside the
/// body under a reserved companion key, invisible to listings.
pub fn seed_s3_object(
    objects: &std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
    key: &str,
    body: &str,
    content_type: Option<&str>,
    metadata: &[(&str, &str)],
) {
    let mut headers: Vec<(&str, &str)> = metadata.to_vec();
    if let Some(content_type) = content_type {
        headers.push(("content-type", content_type));
    }
    seed_s3_object_with_headers(objects, key, body, &headers);
}

/// Read back every header the stub stored for one object, in the same
/// lower-case shape the transfer copy keeps.
pub fn s3_object_headers(
    objects: &std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
    key: &str,
) -> Option<std::collections::BTreeMap<String, String>> {
    let map = objects.lock().unwrap_or_else(|p| p.into_inner());
    let value: serde_json::Value =
        serde_json::from_str(map.get(&format!("\u{0}meta\u{0}{key}"))?).ok()?;
    let headers = value.get("headers")?.as_object()?;
    Some(
        headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .as_str()
                    .map(|value| (name.clone(), value.to_string()))
            })
            .collect(),
    )
}

/// Read back a stub object's stored headers: content type plus the
/// `x-amz-meta-*` map.
pub fn s3_object_meta(
    objects: &std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
    key: &str,
) -> Option<(Option<String>, std::collections::BTreeMap<String, String>)> {
    let headers = s3_object_headers(objects, key)?;
    let content_type = headers.get("content-type").cloned();
    let metadata = headers
        .into_iter()
        .filter(|(name, _)| name.starts_with("x-amz-meta-"))
        .collect();
    Some((content_type, metadata))
}

/// A stateful S3 stand-in with the bundled store's delete-marker semantics:
/// an unversioned delete hides the key (LIST/GET miss from then on) but
/// keeps a null delete marker, and only a versioned delete (`VersionId`)
/// removes the marker itself. `?versions` lists both live versions and
/// markers, so a test can prove a wipe cleared the prefix all the way down
/// instead of only past the key list. Returns the endpoint plus the live
/// objects and the markers; both maps are keyed by object key.
///
/// The fourth map models noncurrent versions on a versioning-enabled bucket
/// (keyed by object key, valued by the real non-null version id): invisible
/// to the key listing, visible to `?versions`. The wipe must never touch
/// them — history survives while the null-id residue is cleared.
pub async fn spawn_versioned_s3_stub() -> (
    String,
    std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
    std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
    std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
) {
    use std::collections::{BTreeMap, BTreeSet};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn query_has(query: &str, name: &str) -> bool {
        query
            .split('&')
            .any(|pair| pair.split_once('=').map(|(k, _)| k).unwrap_or(pair) == name)
    }

    fn percent_decode(value: &str) -> String {
        let bytes = value.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'%' if index + 2 < bytes.len() => {
                    let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                    if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                        out.push(byte);
                        index += 3;
                        continue;
                    }
                    out.push(bytes[index]);
                    index += 1;
                }
                byte => {
                    out.push(byte);
                    index += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn query_param(query: &str, name: &str) -> Option<String> {
        query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == name).then(|| percent_decode(value))
        })
    }

    /// Every `<Key>`/`<VersionId>` pair of a `?delete=` body, in order.
    fn delete_pairs(body: &str) -> Vec<(String, Option<String>)> {
        let mut out = Vec::new();
        for object in body.split("<Object>").skip(1) {
            let chunk = object.split("</Object>").next().unwrap_or("");
            let key = chunk
                .split("<Key>")
                .nth(1)
                .and_then(|rest| rest.split("</Key>").next())
                .unwrap_or("")
                .to_string();
            let version = chunk
                .split("<VersionId>")
                .nth(1)
                .and_then(|rest| rest.split("</VersionId>").next())
                .map(str::to_string);
            if !key.is_empty() {
                out.push((key, version));
            }
        }
        out
    }

    async fn read_request(sock: &mut tokio::net::TcpStream) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let read = sock.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                return buf;
            }
            buf.extend_from_slice(&chunk[..read]);
            let Some(head) = buf.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let header_end = head + 4;
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= header_end + length {
                return buf;
            }
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind versioned s3 stub");
    let addr = listener.local_addr().expect("stub addr");
    let objects: std::sync::Arc<std::sync::Mutex<BTreeMap<String, String>>> =
        std::sync::Arc::default();
    let markers: std::sync::Arc<std::sync::Mutex<BTreeSet<String>>> = std::sync::Arc::default();
    let history: std::sync::Arc<std::sync::Mutex<BTreeMap<String, String>>> =
        std::sync::Arc::default();
    let live = objects.clone();
    let dead = markers.clone();
    let past = history.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let live = live.clone();
            let dead = dead.clone();
            let past = past.clone();
            tokio::spawn(async move {
                let request = read_request(&mut sock).await;
                let text = String::from_utf8_lossy(&request);
                let mut lines = text.split("\r\n");
                let first = lines.next().unwrap_or_default();
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or_default();
                let target = parts.next().unwrap_or_default();
                let (path, query) = target.split_once('?').unwrap_or((target, ""));
                let path = percent_decode(path.trim_start_matches('/'));
                let (_, key) = path.split_once('/').unwrap_or((path.as_str(), ""));
                let body_start = request
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|pos| pos + 4)
                    .unwrap_or(request.len());
                let body = text.get(body_start..).unwrap_or("").to_string();
                let (status, body) = {
                    let mut live = live.lock().unwrap_or_else(|p| p.into_inner());
                    let mut dead = dead.lock().unwrap_or_else(|p| p.into_inner());
                    let mut past = past.lock().unwrap_or_else(|p| p.into_inner());
                    if query_has(query, "versions") {
                        let prefix = query_param(query, "prefix").unwrap_or_default();
                        let mut contents = String::new();
                        for key in live.keys().filter(|k| k.starts_with(&prefix)) {
                            contents.push_str(&format!(
                                "<Version><Key>{key}</Key><VersionId>null</VersionId>\
                                 <IsLatest>true</IsLatest></Version>"
                            ));
                        }
                        for key in dead.iter().filter(|k| k.starts_with(&prefix)) {
                            contents.push_str(&format!(
                                "<DeleteMarker><Key>{key}</Key><VersionId>null</VersionId>\
                                 <IsLatest>true</IsLatest></DeleteMarker>"
                            ));
                        }
                        for (key, version_id) in past.iter().filter(|(k, _)| k.starts_with(&prefix))
                        {
                            contents.push_str(&format!(
                                "<Version><Key>{key}</Key><VersionId>{version_id}</VersionId>\
                                 <IsLatest>false</IsLatest></Version>"
                            ));
                        }
                        (
                            "200 OK",
                            format!(
                                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                                 <ListVersionsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                                 <Name>noite</Name><Prefix>{prefix}</Prefix>\
                                 <IsTruncated>false</IsTruncated>{contents}</ListVersionsResult>"
                            ),
                        )
                    } else if query_param(query, "list-type").as_deref() == Some("2") {
                        let prefix = query_param(query, "prefix").unwrap_or_default();
                        // Pages like S3: at most `max-keys` (≤1000) per
                        // response, so a >1000-key wipe takes several passes.
                        let max_keys = query_param(query, "max-keys")
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(1000)
                            .clamp(1, 1000);
                        let matching: Vec<(&String, &String)> = live
                            .iter()
                            .filter(|(key, _)| key.starts_with(&prefix))
                            .collect();
                        let truncated = matching.len() > max_keys;
                        let mut contents = String::new();
                        let mut count = 0_usize;
                        for (key, value) in matching.into_iter().take(max_keys) {
                            count += 1;
                            contents.push_str(&format!(
                                "<Contents><Key>{key}</Key>\
                                 <LastModified>2026-01-01T00:00:00.000Z</LastModified>\
                                 <ETag>\"etag\"</ETag><Size>{}</Size>\
                                 <StorageClass>STANDARD</StorageClass></Contents>",
                                value.len()
                            ));
                        }
                        // The wipe re-lists from the start each pass; the
                        // token only has to be present on a truncated page.
                        let next = if truncated {
                            "<NextContinuationToken>more</NextContinuationToken>"
                        } else {
                            ""
                        };
                        (
                            "200 OK",
                            format!(
                                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                                 <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                                 <Name>noite</Name><Prefix>{prefix}</Prefix>\
                                 <KeyCount>{count}</KeyCount><MaxKeys>{max_keys}</MaxKeys>\
                                 <IsTruncated>{truncated}</IsTruncated>{next}{contents}</ListBucketResult>"
                            ),
                        )
                    } else if method == "POST" && query_has(query, "delete") {
                        let mut deleted = String::new();
                        for (key, version) in delete_pairs(&body) {
                            match version {
                                // Keys under a `locked/` segment refuse
                                // versioned deletes (Object Lock, or creds
                                // without `DeleteObjectVersion`); the rest of
                                // the batch still lands, as on S3.
                                Some(version) if key.contains("/locked/") => {
                                    deleted.push_str(&format!(
                                        "<Error><Key>{key}</Key><VersionId>{version}</VersionId>\
                                         <Code>AccessDenied</Code><Message>locked</Message></Error>"
                                    ));
                                }
                                Some(version) => {
                                    // A versioned delete names its version:
                                    // `null` clears the live null version and
                                    // its marker, a real id clears only the
                                    // matching noncurrent version. A wrong id
                                    // removes nothing (the regression test
                                    // stays red while markers don't parse).
                                    if version == "null" {
                                        live.remove(&key);
                                        dead.remove(&key);
                                    } else if past.get(&key).is_some_and(|v| *v == version) {
                                        past.remove(&key);
                                    }
                                    deleted.push_str(&format!(
                                        "<Deleted><Key>{key}</Key><VersionId>{version}</VersionId></Deleted>"
                                    ));
                                }
                                None => {
                                    if live.remove(&key).is_some() {
                                        dead.insert(key.clone());
                                    }
                                    deleted
                                        .push_str(&format!("<Deleted><Key>{key}</Key></Deleted>"));
                                }
                            }
                        }
                        (
                            "200 OK",
                            format!(
                                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                                 <DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                                 {deleted}</DeleteResult>"
                            ),
                        )
                    } else {
                        match method {
                            "PUT" => {
                                live.insert(key.to_string(), body);
                                dead.remove(key);
                                ("200 OK", String::new())
                            }
                            "GET" => match live.get(key).cloned() {
                                Some(value) => ("200 OK", value),
                                None => (
                                    "404 Not Found",
                                    "<?xml version=\"1.0\"?><Error><Code>NoSuchKey</Code>\
                                     <Message>missing</Message></Error>"
                                        .to_string(),
                                ),
                            },
                            "DELETE" => {
                                if live.remove(key).is_some() {
                                    dead.insert(key.to_string());
                                }
                                ("204 No Content", String::new())
                            }
                            _ => ("400 Bad Request", String::new()),
                        }
                    }
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(response.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), objects, markers, history)
}

/// A minimal S3 stand-in whose `?versions` answers every call with `status`
/// and `body`, while the key listing stays empty: proves what a wipe does
/// when the versions list is refused (403) or unimplemented (501). Returns
/// the endpoint plus a counter of `?versions` calls received, so a test can
/// prove the unsupported answer is cached per process instead of re-fetched
/// on every pass.
pub async fn spawn_versions_status_stub(
    status: &'static str,
    body: &'static str,
) -> (String, std::sync::Arc<std::sync::Mutex<usize>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind versions status stub");
    let addr = listener.local_addr().expect("stub addr");
    let calls: std::sync::Arc<std::sync::Mutex<usize>> = std::sync::Arc::default();
    let seen = calls.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let read = sock.read(&mut buf).await.unwrap_or(0);
                let request_line = String::from_utf8_lossy(&buf[..read])
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string();
                let is_versions = stub_query_has_versions(&request_line);
                if is_versions {
                    *seen.lock().unwrap_or_else(|p| p.into_inner()) += 1;
                }
                let (status, body) = if is_versions {
                    (status, body.to_string())
                } else {
                    (
                        "200 OK",
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                         <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                         <Name>noite</Name><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>\
                         </ListBucketResult>"
                            .to_string(),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(response.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), calls)
}

/// [`spawn_s3_stub_recording`] where a read whose target mentions `fragment`
/// answers `200` with garbage instead of `404` (a corrupt durable manifest),
/// so one app's boot-time reader fails without the stub changing for others.
pub async fn spawn_s3_stub_recording_corrupt(
    fragment: String,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    fn is_object_op(request: &[u8]) -> Option<bool> {
        let line = request
            .split(|byte| *byte == b'\n')
            .next()
            .and_then(|line| std::str::from_utf8(line).ok())?;
        let target = line.split_whitespace().nth(1)?;
        let mut halves = target.splitn(2, '?');
        let path = halves.next().unwrap_or("");
        let query = halves.next().unwrap_or("");
        if query.contains("list-type") {
            return Some(false);
        }
        Some(path.trim_start_matches('/').contains('/'))
    }

    fn is_read(request: &[u8]) -> bool {
        request.starts_with(b"GET ") || request.starts_with(b"HEAD ")
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind s3 stub");
    let addr = listener.local_addr().expect("stub addr");
    let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = std::sync::Arc::default();
    let record = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let record = record.clone();
            let fragment = fragment.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 8192];
                let read = sock.read(&mut buf).await.unwrap_or(0);
                let line = String::from_utf8_lossy(&buf[..read])
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string();
                if !line.is_empty() {
                    record
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(line.clone());
                }
                let corrupt = is_object_op(&buf).unwrap_or(false)
                    && is_read(&buf)
                    && line.contains(&fragment);
                let body = if stub_query_has_versions(&line) {
                    concat!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                        "<ListVersionsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
                        "<Name>noite</Name><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>",
                        "</ListVersionsResult>"
                    )
                } else if corrupt {
                    "{\"version\":\"garbage\""
                } else if is_object_op(&buf).unwrap_or(false) && is_read(&buf) {
                    concat!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                        "<Error><Code>NoSuchKey</Code>",
                        "<Message>missing</Message></Error>",
                    )
                } else {
                    concat!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                        "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
                        "<Name>noite</Name><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>",
                        "</ListBucketResult>"
                    )
                };
                let status = if corrupt {
                    "200 OK"
                } else if is_object_op(&buf).unwrap_or(false) && is_read(&buf) {
                    "404 Not Found"
                } else {
                    "200 OK"
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), seen)
}

/// Whether any live process still carries `marker` in its command line.
/// Process-group kill tests use it to prove no grandchild survived: a
/// lingering zombie's cmdline reads empty, so only a truly live process
/// matches.
pub fn live_cmdline_has(marker: &str) -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return false;
    };
    dir.flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .chars()
                .all(|c| c.is_ascii_digit())
        })
        .filter_map(|entry| std::fs::read(entry.path().join("cmdline")).ok())
        .any(|raw| String::from_utf8_lossy(&raw).contains(marker))
}

/// Poll until no live process carries `marker`, up to `timeout`. A single
/// /proc scan right after a group SIGKILL races the kernel: the killed
/// grandchild keeps its cmdline until its exit finishes tearing down its
/// address space, so an immediate scan can still see it. Between scans the
/// loop only yields to the scheduler — never sleeps — so the reaping task
/// and the kernel get a chance to run while the wait stays purely
/// condition-driven. Returns true once the marker is gone.
pub async fn wait_for_cmdline_gone(marker: &str, timeout: std::time::Duration) -> bool {
    let start = std::time::Instant::now();
    loop {
        if !live_cmdline_has(marker) {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        tokio::task::yield_now().await;
    }
}

/// SIGKILL every live process whose command line contains `marker`, except
/// this test binary itself. Best-effort: a pid that exits mid-scan is
/// already gone, which is the goal. Group-kill tests pair this with a
/// pid-unique marker so the sweep can only ever hit their own sleepers —
/// never a concurrently running test binary's.
pub fn kill_cmdline(marker: &str) {
    #[cfg(unix)]
    {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return;
        };
        let self_pid = std::process::id().to_string();
        for entry in dir.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == self_pid || !name.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let Ok(raw) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            if !String::from_utf8_lossy(&raw).contains(marker) {
                continue;
            }
            if let Ok(pid) = name.parse::<i32>() {
                // SAFETY: SIGKILL to a scanned pid; ESRCH on a pid that just
                // exited is fine.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = marker;
    }
}

/// Kills the marker's processes when dropped: group-kill tests hold one so
/// their sleepers die on every exit path — pass, fail or panic — instead of
/// lingering as year-long orphans that poison later runs' /proc scans.
pub struct KillMarkerOnDrop {
    marker: String,
}

impl KillMarkerOnDrop {
    pub fn new(marker: &str) -> Self {
        Self {
            marker: marker.to_string(),
        }
    }
}

impl Drop for KillMarkerOnDrop {
    fn drop(&mut self) {
        kill_cmdline(&self.marker);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_dir_removes_itself_on_drop() {
        let path = {
            let guard = TempDir::new("noite-tempdir-drop");
            let path = guard.path().to_path_buf();
            assert!(path.is_dir(), "guard creates the dir");
            std::fs::write(path.join("file.txt"), "x").unwrap();
            path
        };
        assert!(!path.exists(), "drop removes the dir and its files");
    }

    /// The marker sweep kills a live sleeper carrying the marker: the
    /// mechanism the group-kill guards rely on.
    #[test]
    fn kill_cmdline_kills_its_marker() {
        let marker = format!("31339{}", std::process::id());
        let _cleanup = KillMarkerOnDrop::new(&marker);
        let mut child = std::process::Command::new("sleep")
            .arg(&marker)
            .spawn()
            .expect("spawn sleeper");
        // `spawn` returns once the kernel releases the vfork parent, and that
        // happens when the child switches to its new address space, before
        // `execve` writes the argument bounds (`create_elf_tables`). Until then
        // `/proc/<pid>/cmdline` reads empty, so a single scan right after
        // `spawn` can miss the marker: CI run 43858637029 failed here. Wait for
        // it the way the group-kill tests do: yield between scans, and only
        // the deadline fails.
        let spawned = std::time::Instant::now();
        while !live_cmdline_has(&marker) {
            assert!(
                spawned.elapsed() < std::time::Duration::from_secs(5),
                "sleeper never became visible"
            );
            std::thread::yield_now();
        }
        kill_cmdline(&marker);
        let start = std::time::Instant::now();
        while live_cmdline_has(&marker) {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(5),
                "sleeper survived the sweep"
            );
            std::thread::yield_now();
        }
        let _ = child.try_wait();
    }

    /// A failing assert unwinds the test thread: the guard must still clean
    /// up, or every failing run piles fixtures into `/tmp` for the next run.
    #[test]
    fn temp_dir_removes_itself_on_panic() {
        let slot: std::rc::Rc<std::cell::RefCell<Option<std::path::PathBuf>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let guard = TempDir::new("noite-tempdir-panic");
            *slot.borrow_mut() = Some(guard.path().to_path_buf());
            panic!("boom");
        }));
        assert!(caught.is_err(), "the panic happened");
        let path = slot.borrow().clone().expect("path recorded");
        assert!(!path.exists(), "unwind still removes the dir");
    }
}
