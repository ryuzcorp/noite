//! Shared runner HTTP client, URL validation, argument parsing and release
//! lookup helpers for the app-workflow commands.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde_json::Value;
use url::Url;

/// The runner bounds request handling at 15 s, so an API read fails well before
/// a CI step's own patience runs out.
pub const V2_TIMEOUT: Duration = Duration::from_secs(30);

/// One resolved API connection: the runner origin plus the grant bearer. The
/// bearer only ever leaves this shape into the `Authorization` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2Connection {
    pub runner_url: String,
    pub grant: String,
}

fn env_lookup(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// `--runner-url`, then `NOITE_RUNNER_URL`. Trailing slashes are stripped so
/// path joins stay stable.
pub fn resolve_runner_url_with(flag: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let raw = if flag.is_empty() {
        env("NOITE_RUNNER_URL").unwrap_or_default()
    } else {
        flag.to_string()
    };
    raw.trim_end_matches('/').to_string()
}

/// The grant bearer: `NOITE_GRANT` only, with no legacy aliases.
pub fn resolve_grant_with(env: &dyn Fn(&str) -> Option<String>) -> String {
    env("NOITE_GRANT").unwrap_or_default()
}

/// Hosts plain `http` is allowed on: the exact loopback names. IPv6 hosts are
/// accepted with or without brackets because `url` strips the brackets.
fn is_loopback_host(host: &str) -> bool {
    matches!(host, "::1" | "[::1]" | "127.0.0.1" | "localhost")
}

/// Why a runner URL is unusable, or `None` when it may carry a bearer.
pub fn runner_url_error(runner_url: &str) -> Option<String> {
    let url = match Url::parse(runner_url) {
        Ok(url) => url,
        Err(_) => return Some(format!("runner URL is malformed: {runner_url}")),
    };

    if !url.username().is_empty() || url.password().is_some() {
        return Some("runner URL must not contain credentials".into());
    }

    let has_query = url.query().is_some_and(|q| !q.is_empty());
    let has_fragment = url.fragment().is_some_and(|f| !f.is_empty());
    if has_query || has_fragment {
        return Some("runner URL must not contain a query or fragment".into());
    }

    let scheme = url.scheme();
    let host = url.host_str().unwrap_or("");
    let loopback = scheme == "http" && is_loopback_host(host);

    if scheme != "https" && !loopback {
        return Some("runner URL must be https (plain http is loopback-only)".into());
    }

    None
}

/// Resolve `--runner-url`/`NOITE_RUNNER_URL` plus the grant bearer, or fail
/// with the message the user needs.
pub fn v2_connection(flag_runner_url: &str) -> Result<V2Connection, String> {
    v2_connection_with(flag_runner_url, &env_lookup)
}

pub fn v2_connection_with(
    flag_runner_url: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<V2Connection, String> {
    let runner_url = resolve_runner_url_with(flag_runner_url, env);

    if runner_url.is_empty() {
        return Err("runner URL required: --runner-url or NOITE_RUNNER_URL".into());
    }

    if let Some(invalid) = runner_url_error(&runner_url) {
        return Err(invalid);
    }

    let grant = resolve_grant_with(env);
    if grant.is_empty() {
        return Err("grant required: NOITE_GRANT (never as a flag)".into());
    }

    Ok(V2Connection { runner_url, grant })
}

/// Percent-encode one path segment the way `encodeURIComponent` does.
pub fn encode_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(b as char),
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
    }
    out
}

/// The first `limit` characters of `text` (safe stand-in for JS `.slice`).
pub fn slice_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn build_agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(timeout))
        .build()
        .into()
}

/// The anonymous GitHub release lookup has no bearer to protect, so it may
/// follow redirects like the installer script's `curl -L`.
fn build_github_agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .build()
        .into()
}

pub struct RawResponse {
    pub status: u16,
    pub body: String,
}

/// One bounded request that never follows redirects. The bearer only travels
/// in the `Authorization` header, never in the URL.
pub fn raw_request(
    connection: &V2Connection,
    method: &str,
    path: &str,
    body: Option<&str>,
    json: bool,
) -> Result<RawResponse, String> {
    let url = format!("{}{}", connection.runner_url, path);
    let authorization = format!("Bearer {}", connection.grant);
    let agent = build_agent(V2_TIMEOUT);

    let result = match method {
        "GET" => agent
            .get(&url)
            .header("authorization", &authorization)
            .call(),
        "DELETE" => agent
            .delete(&url)
            .header("authorization", &authorization)
            .call(),
        "POST" => {
            let mut builder = agent.post(&url).header("authorization", &authorization);
            if json {
                builder = builder.header("content-type", "application/json");
            }
            builder.send(body.unwrap_or(""))
        }
        other => return Err(format!("unsupported HTTP method {other}")),
    };

    let mut response =
        result.map_err(|e| format!("request to {} failed: {e}", connection.runner_url))?;
    let status = response.status().as_u16();
    let bytes = response
        .body_mut()
        .read_to_vec()
        .map_err(|e| format!("request to {} failed: {e}", connection.runner_url))?;
    Ok(RawResponse {
        status,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

fn v2_finish(
    connection: &V2Connection,
    path: &str,
    response: RawResponse,
) -> Result<Value, String> {
    let _ = connection;
    if (300..400).contains(&response.status) {
        return Err(format!(
            "runner redirected ({}): refusing to follow a redirect with a bearer",
            response.status
        ));
    }

    if !(200..300).contains(&response.status) {
        let mut reason = slice_chars(&response.body, 200);
        if let Ok(parsed) = serde_json::from_str::<Value>(&response.body) {
            if parsed.is_object() {
                if let Some(message) = parsed.get("message").and_then(Value::as_str) {
                    if !message.is_empty() {
                        reason = message.to_string();
                    }
                }
            }
        }

        if response.status == 401 {
            return Err(format!("grant refused by the runner (401): {reason}"));
        }

        if response.status == 404 {
            return Err(format!("not found: {reason}"));
        }

        return Err(format!("runner answered {}: {reason}", response.status));
    }

    serde_json::from_str(&response.body).map_err(|_| format!("runner answered non-JSON on {path}"))
}

/// One bounded API GET as the grant bearer.
pub fn v2_get(connection: &V2Connection, path: &str) -> Result<Value, String> {
    let response = raw_request(connection, "GET", path, None, false)?;
    v2_finish(connection, path, response)
}

/// One bounded API DELETE as the grant bearer.
pub fn v2_delete(connection: &V2Connection, path: &str) -> Result<Value, String> {
    let response = raw_request(connection, "DELETE", path, None, false)?;
    if (300..400).contains(&response.status) {
        return Err(format!(
            "runner redirected ({}): refusing to follow a redirect with a bearer",
            response.status
        ));
    }
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "runner answered {}: {}",
            response.status,
            slice_chars(&response.body, 200)
        ));
    }
    serde_json::from_str(&response.body).map_err(|_| format!("runner answered non-JSON on {path}"))
}

/// One bounded API POST with a JSON body as the grant bearer.
pub fn v2_post(connection: &V2Connection, path: &str, payload: &Value) -> Result<Value, String> {
    let body = serde_json::to_string(payload)
        .map_err(|e| format!("could not serialize request body: {e}"))?;
    let response = raw_request(connection, "POST", path, Some(&body), true)?;
    v2_finish(connection, path, response)
}

/// One bounded API POST with a JSON body using the CI workflow error mapping.
pub fn v2_post_ci_json(
    connection: &V2Connection,
    path: &str,
    payload: &Value,
) -> Result<Value, String> {
    let body = serde_json::to_string(payload)
        .map_err(|e| format!("could not serialize request body: {e}"))?;
    let response = raw_request(connection, "POST", path, Some(&body), true)?;

    if (300..400).contains(&response.status) {
        return Err(format!(
            "runner redirected ({}): refusing to follow a redirect with a bearer",
            response.status
        ));
    }

    if response.status == 401 {
        return Err("runner refused the grant (401): check NOITE_GRANT".into());
    }

    if !(200..300).contains(&response.status) {
        return Err(format!(
            "runner answered {}: {}",
            response.status,
            slice_chars(&response.body, 300)
        ));
    }

    serde_json::from_str(&response.body)
        .map_err(|e| format!("runner answered unreadable JSON: {e}"))
}

/// Print a JSON value pretty-printed to stdout (the command's primary output).
pub fn print_json(value: &Value) -> Result<(), (u8, String)> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| (1, format!("could not serialize response: {e}")))?;
    println!("{text}");
    Ok(())
}

/// Parsed command arguments: positional values plus string and boolean flags.
#[derive(Debug, Default)]
pub struct ParsedArgs {
    pub positionals: Vec<String>,
    pub help: bool,
    values: HashMap<String, String>,
    bools: HashSet<String>,
}

impl ParsedArgs {
    /// A string flag's value, or `""` when omitted.
    pub fn value(&self, name: &str) -> &str {
        self.values.get(name).map_or("", String::as_str)
    }

    /// A string flag's value, falling back to `default` only when omitted.
    pub fn value_or<'a>(&'a self, name: &str, default: &'a str) -> &'a str {
        self.values.get(name).map_or(default, String::as_str)
    }

    /// Whether a boolean flag was set.
    pub fn flag(&self, name: &str) -> bool {
        self.bools.contains(name)
    }

    /// Return the positionals when they match the exact expected arity.
    pub fn expect_positionals(&self, names: &[&str]) -> Result<Vec<String>, (u8, String)> {
        if self.positionals.len() < names.len() {
            let missing = names[self.positionals.len()];
            return Err((2, format!("missing argument <{missing}>")));
        }
        if self.positionals.len() > names.len() {
            return Err((
                2,
                format!("unexpected argument `{}`", self.positionals[names.len()]),
            ));
        }
        Ok(self.positionals.clone())
    }
}

/// Parse `--flag value` / `--flag=value` value flags, boolean `--flag` flags,
/// and positionals. `-h`/`--help` sets `help`; unknown flags are usage errors.
pub fn parse_args(
    args: &[String],
    value_flags: &[&str],
    bool_flags: &[&str],
) -> Result<ParsedArgs, (u8, String)> {
    let mut parsed = ParsedArgs::default();
    let mut positional_only = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];

        if !positional_only && arg == "--" {
            positional_only = true;
            i += 1;
            continue;
        }

        if !positional_only && (arg == "-h" || arg == "--help") {
            parsed.help = true;
            i += 1;
            continue;
        }

        if !positional_only && arg.starts_with("--") && arg.len() > 2 {
            let (name, inline) = match arg[2..].split_once('=') {
                Some((n, v)) => (format!("--{n}"), Some(v.to_string())),
                None => (arg.clone(), None),
            };

            if value_flags.contains(&name.as_str()) {
                let value = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        if i >= args.len() {
                            return Err((2, format!("{name} requires a value")));
                        }
                        args[i].clone()
                    }
                };
                parsed.values.insert(name, value);
            } else if bool_flags.contains(&name.as_str()) {
                let on = match inline.as_deref() {
                    None | Some("true") => true,
                    Some("false") => false,
                    Some(other) => {
                        return Err((
                            2,
                            format!("invalid value `{other}` for boolean flag `{name}`"),
                        ))
                    }
                };
                if on {
                    parsed.bools.insert(name);
                } else {
                    parsed.bools.remove(&name);
                }
            } else {
                return Err((2, format!("unknown flag `{name}`")));
            }
        } else if !positional_only && arg.starts_with('-') && arg != "-" {
            return Err((2, format!("unknown flag `{arg}`")));
        } else {
            parsed.positionals.push(arg.clone());
        }

        i += 1;
    }

    Ok(parsed)
}

/// Select the newest published release (pre-releases included) from a GitHub
/// releases JSON list, skipping drafts. Returns the tag with a leading `v`.
pub fn select_latest_release(body: &str) -> Result<String, String> {
    let parsed: Value =
        serde_json::from_str(body).map_err(|e| format!("unreadable GitHub release list: {e}"))?;
    let releases = parsed
        .as_array()
        .ok_or_else(|| "GitHub release list was not an array".to_string())?;

    let mut best: Option<(String, String)> = None;
    for release in releases {
        if !release.is_object() {
            continue;
        }
        if release
            .get("draft")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let tag = match release.get("tag_name").and_then(Value::as_str) {
            Some(tag) if !tag.is_empty() => tag,
            _ => continue,
        };
        let published = match release.get("published_at").and_then(Value::as_str) {
            Some(published) if !published.is_empty() => published,
            _ => continue,
        };
        if best
            .as_ref()
            .is_none_or(|(best_published, _)| published > best_published.as_str())
        {
            best = Some((published.to_string(), tag.to_string()));
        }
    }

    let (_, tag) =
        best.ok_or_else(|| "could not find a published Noite release on GitHub".to_string())?;
    if tag.starts_with('v') {
        Ok(tag)
    } else {
        Ok(format!("v{tag}"))
    }
}

/// The newest published release tag (with leading `v`) from GitHub. Drafts are
/// skipped; pre-releases are included and sorted by `published_at`.
pub fn latest_release_tag(repo: &str) -> Result<String, String> {
    let repo = repo.trim_matches('/');
    if repo.is_empty() {
        return Err("repository required for release lookup".into());
    }
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=30");
    let agent = build_github_agent(V2_TIMEOUT);

    let mut response = agent
        .get(&url)
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "noite-cli")
        .call()
        .map_err(|e| format!("could not fetch the Noite release list from GitHub: {e}"))?;
    let status = response.status().as_u16();
    let bytes = response
        .body_mut()
        .read_to_vec()
        .map_err(|e| format!("could not read the Noite release list from GitHub: {e}"))?;
    let body = String::from_utf8_lossy(&bytes);

    if !(200..300).contains(&status) {
        return Err(format!(
            "GitHub API answered {status}: {}",
            slice_chars(&body, 200)
        ));
    }

    select_latest_release(&body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    struct Captured {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: String,
    }

    impl Captured {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).map(String::as_str)
        }
    }

    fn reason(status: u16) -> &'static str {
        match status {
            200 => "OK",
            302 => "Found",
            307 => "Temporary Redirect",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            _ => "Internal Server Error",
        }
    }

    fn serve_once(status: u16, body: &'static str) -> (String, std::thread::JoinHandle<Captured>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut headers = HashMap::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
                }
            }
            let content_length: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let mut body_bytes = vec![0u8; content_length];
            if content_length > 0 {
                reader.read_exact(&mut body_bytes).unwrap();
            }
            let parts: Vec<&str> = request_line.split_whitespace().collect();
            let method = parts.first().copied().unwrap_or("").to_string();
            let path = parts.get(1).copied().unwrap_or("").to_string();
            let response_body = body.as_bytes();
            write!(
                writer,
                "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                reason(status),
                response_body.len()
            )
            .unwrap();
            writer.write_all(response_body).unwrap();
            writer.flush().unwrap();
            Captured {
                method,
                path,
                headers,
                body: String::from_utf8_lossy(&body_bytes).into_owned(),
            }
        });
        (format!("http://127.0.0.1:{port}"), handle)
    }

    fn connection(url: String) -> V2Connection {
        V2Connection {
            runner_url: url,
            grant: "grant-secret".into(),
        }
    }

    fn map_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |key: &str| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn resolve_runner_url_flag_wins_and_trailing_slashes_are_stripped() {
        let env = map_env(&[("NOITE_RUNNER_URL", "https://env.example")]);
        assert_eq!(
            resolve_runner_url_with("https://r.example///", &env),
            "https://r.example"
        );
        assert_eq!(resolve_runner_url_with("", &env), "https://env.example");
        assert_eq!(resolve_runner_url_with("", &map_env(&[])), "");
    }

    #[test]
    fn resolve_grant_reads_only_noite_grant() {
        let env = map_env(&[("NOITE_GRANT", "grant-secret"), ("NOITE_API_KEY", "legacy")]);
        assert_eq!(resolve_grant_with(&env), "grant-secret");
        let env = map_env(&[("NOITE_API_KEY", "legacy")]);
        assert_eq!(resolve_grant_with(&env), "");
    }

    #[test]
    fn runner_url_error_accepts_https_and_exact_loopback_http() {
        assert_eq!(runner_url_error("https://runner.example"), None);
        assert_eq!(runner_url_error("http://localhost:8080"), None);
        assert_eq!(runner_url_error("http://127.0.0.1:8080"), None);
        assert_eq!(runner_url_error("http://[::1]:8080"), None);
    }

    #[test]
    fn runner_url_error_rejects_plain_http_credentials_query_fragment_and_garbage() {
        assert_eq!(
            runner_url_error("http://runner.example").as_deref(),
            Some("runner URL must be https (plain http is loopback-only)")
        );
        assert_eq!(
            runner_url_error("https://user:pass@runner.example").as_deref(),
            Some("runner URL must not contain credentials")
        );
        assert_eq!(
            runner_url_error("https://runner.example/?next=1").as_deref(),
            Some("runner URL must not contain a query or fragment")
        );
        assert_eq!(
            runner_url_error("https://runner.example/#frag").as_deref(),
            Some("runner URL must not contain a query or fragment")
        );
        assert_eq!(
            runner_url_error("not a url").as_deref(),
            Some("runner URL is malformed: not a url")
        );
    }

    #[test]
    fn v2_connection_needs_url_safe_scheme_and_grant() {
        assert_eq!(
            v2_connection_with("", &map_env(&[])).unwrap_err(),
            "runner URL required: --runner-url or NOITE_RUNNER_URL"
        );
        assert_eq!(
            v2_connection_with("http://runner.example", &map_env(&[])).unwrap_err(),
            "runner URL must be https (plain http is loopback-only)"
        );

        let env = map_env(&[("NOITE_GRANT", "grant-secret")]);
        let ok = v2_connection_with("https://runner.example/", &env).unwrap();
        assert_eq!(
            ok,
            V2Connection {
                grant: "grant-secret".into(),
                runner_url: "https://runner.example".into(),
            }
        );

        assert_eq!(
            v2_connection_with("https://runner.example", &map_env(&[])).unwrap_err(),
            "grant required: NOITE_GRANT (never as a flag)"
        );
    }

    #[test]
    fn encode_component_escapes_ids_like_encode_uri_component() {
        assert_eq!(encode_component("a/b"), "a%2Fb");
        assert_eq!(encode_component("p 1"), "p%201");
        assert_eq!(encode_component("a-b_c.d!~*'()"), "a-b_c.d!~*'()");
    }

    #[test]
    fn select_latest_release_sorts_by_published_at_skips_drafts_includes_prereleases() {
        let body = json!([
            {
                "tag_name": "v0.3.0",
                "draft": false,
                "prerelease": false,
                "published_at": "2026-12-01T00:00:00Z"
            },
            {
                "tag_name": "v0.3.0-beta.14",
                "draft": false,
                "prerelease": true,
                "published_at": "2026-12-10T00:00:00Z"
            },
            {
                "tag_name": "v9.9.9",
                "draft": true,
                "prerelease": false,
                "published_at": "2026-12-18T00:00:00Z"
            }
        ])
        .to_string();

        assert_eq!(select_latest_release(&body).unwrap(), "v0.3.0-beta.14");
    }

    #[test]
    fn select_latest_release_adds_v_prefix_and_refuses_empty_list() {
        let body = json!([{
            "tag_name": "0.3.0-beta.13",
            "draft": false,
            "published_at": "2026-12-18T10:00:00Z"
        }])
        .to_string();
        assert_eq!(select_latest_release(&body).unwrap(), "v0.3.0-beta.13");

        assert!(select_latest_release("[]").is_err());
        assert!(select_latest_release(
            "[{\"tag_name\":\"v1\",\"draft\":true,\"published_at\":null}]"
        )
        .is_err());
    }

    #[test]
    fn parse_args_handles_value_flags_inline_and_positionals() {
        let args: Vec<String> = [
            "deploy",
            "--runner-url",
            "https://r.example",
            "--inline=yes",
            "pos2",
            "--bool",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let parsed = parse_args(&args, &["--runner-url", "--inline"], &["--bool"]).unwrap();
        assert_eq!(parsed.value("--runner-url"), "https://r.example");
        assert_eq!(parsed.value("--inline"), "yes");
        assert!(parsed.flag("--bool"));
        assert!(!parsed.flag("--other"));
        assert_eq!(parsed.positionals, vec!["deploy", "pos2"]);
    }

    #[test]
    fn parse_args_refuses_missing_values_and_unknown_flags() {
        let args: Vec<String> = ["--runner-url"].iter().map(|s| (*s).to_string()).collect();
        assert_eq!(
            parse_args(&args, &["--runner-url"], &[]).unwrap_err(),
            (2, "--runner-url requires a value".to_string())
        );

        let args: Vec<String> = ["--nope"].iter().map(|s| (*s).to_string()).collect();
        let (code, message) = parse_args(&args, &[], &[]).unwrap_err();
        assert_eq!(code, 2);
        assert!(message.contains("unknown flag"));
    }

    #[test]
    fn v2_get_sends_bearer_in_header_never_url_and_parses_json() {
        let (url, handle) = serve_once(200, r#"{"id":"p1"}"#);
        let data = v2_get(&connection(url.clone()), "/api/v1/projects/p1").unwrap();
        let sent = handle.join().unwrap();

        assert_eq!(data, json!({"id": "p1"}));
        assert_eq!(sent.method, "GET");
        assert_eq!(sent.path, "/api/v1/projects/p1");
        assert_eq!(sent.header("authorization"), Some("Bearer grant-secret"));
        assert!(!sent.path.contains("grant-secret"));
    }

    #[test]
    fn v2_get_refuses_redirects_and_maps_runner_errors_without_leaking_bearer() {
        let (url, handle) = serve_once(307, "redirect");
        let failure = v2_get(&connection(url), "/api/v1/projects").unwrap_err();
        let sent = handle.join().unwrap();
        assert_eq!(
            failure,
            "runner redirected (307): refusing to follow a redirect with a bearer"
        );
        assert_eq!(sent.header("authorization"), Some("Bearer grant-secret"));

        let (url, handle) = serve_once(
            401,
            r#"{"code":"unauthorized","message":"Valid runner grant required"}"#,
        );
        let failure = v2_get(&connection(url), "/api/v1/projects").unwrap_err();
        handle.join().unwrap();
        assert_eq!(
            failure,
            "grant refused by the runner (401): Valid runner grant required"
        );
        assert!(!failure.contains("grant-secret"));

        let (url, handle) = serve_once(404, r#"{"message":"project not found"}"#);
        let failure = v2_get(&connection(url), "/api/v1/projects/nope").unwrap_err();
        handle.join().unwrap();
        assert_eq!(failure, "not found: project not found");
        assert!(!failure.contains("grant-secret"));

        let (url, handle) = serve_once(500, "boom");
        let failure = v2_get(&connection(url), "/api/v1/projects").unwrap_err();
        handle.join().unwrap();
        assert_eq!(failure, "runner answered 500: boom");
        assert!(!failure.contains("grant-secret"));
    }

    #[test]
    fn v2_get_non_json_success_and_transport_failures_are_explicit() {
        let (url, handle) = serve_once(200, "not json{{");
        let failure = v2_get(&connection(url), "/api/v1/projects").unwrap_err();
        handle.join().unwrap();
        assert_eq!(failure, "runner answered non-JSON on /api/v1/projects");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            drop(stream);
        });
        let url = format!("http://127.0.0.1:{port}");
        let failure = v2_get(&connection(url.clone()), "/api/v1/projects").unwrap_err();
        handle.join().unwrap();
        assert!(failure.contains(&url), "{failure}");
        assert!(!failure.contains("grant-secret"));
    }

    #[test]
    fn v2_post_sends_json_with_bearer_and_content_type() {
        let (url, handle) = serve_once(200, r#"{"replayId":"r1"}"#);
        let payload = json!({"projectId": "p1"});
        let data = v2_post(&connection(url), "/api/v1/replays", &payload).unwrap();
        let sent = handle.join().unwrap();

        assert_eq!(data, json!({"replayId": "r1"}));
        assert_eq!(sent.method, "POST");
        assert_eq!(sent.path, "/api/v1/replays");
        assert_eq!(sent.header("authorization"), Some("Bearer grant-secret"));
        assert_eq!(sent.header("content-type"), Some("application/json"));
        assert_eq!(serde_json::from_str::<Value>(&sent.body).unwrap(), payload);
    }

    #[test]
    fn v2_delete_uses_bearer_maps_errors_and_refuses_redirects() {
        let (url, handle) = serve_once(200, r#"{"ok":true}"#);
        let data = v2_delete(
            &connection(url),
            "/api/v1/projects/p1/sandboxes/s1/ports/3000",
        )
        .unwrap();
        let sent = handle.join().unwrap();
        assert_eq!(data, json!({"ok": true}));
        assert_eq!(sent.method, "DELETE");
        assert_eq!(sent.path, "/api/v1/projects/p1/sandboxes/s1/ports/3000");
        assert_eq!(sent.header("authorization"), Some("Bearer grant-secret"));

        let (url, handle) = serve_once(403, "forbidden");
        let failure = v2_delete(&connection(url), "/api/v1/projects/p/sandboxes").unwrap_err();
        handle.join().unwrap();
        assert_eq!(failure, "runner answered 403: forbidden");

        let (url, handle) = serve_once(302, "");
        let failure = v2_delete(&connection(url), "/api/v1/projects/p/sandboxes").unwrap_err();
        handle.join().unwrap();
        assert!(failure.contains("refusing to follow a redirect"));
    }

    #[test]
    fn v2_post_ci_json_maps_401_and_other_errors_and_bad_json() {
        let (url, handle) = serve_once(401, "");
        let failure = v2_post_ci_json(&connection(url), "/api/v1/projects/p/ci/runs", &json!({}))
            .unwrap_err();
        handle.join().unwrap();
        assert_eq!(failure, "runner refused the grant (401): check NOITE_GRANT");

        let (url, handle) = serve_once(500, "boom");
        let failure = v2_post_ci_json(&connection(url), "/api/v1/projects/p/ci/runs", &json!({}))
            .unwrap_err();
        handle.join().unwrap();
        assert_eq!(failure, "runner answered 500: boom");

        let (url, handle) = serve_once(200, "not json");
        let failure = v2_post_ci_json(&connection(url), "/api/v1/projects/p/ci/runs", &json!({}))
            .unwrap_err();
        handle.join().unwrap();
        assert!(failure.starts_with("runner answered unreadable JSON:"));

        let (url, handle) = serve_once(200, r#"{"id":"r1"}"#);
        let data = v2_post_ci_json(
            &connection(url),
            "/api/v1/projects/p/ci/runs",
            &json!({"sha":"abc"}),
        )
        .unwrap();
        let sent = handle.join().unwrap();
        assert_eq!(data, json!({"id": "r1"}));
        assert_eq!(sent.header("content-type"), Some("application/json"));
        assert_eq!(sent.header("authorization"), Some("Bearer grant-secret"));
    }
}
