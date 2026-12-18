//! Prebuilt dist deploy over Git smart-HTTP: connection resolution, URL
//! derivation, staging, the deploy phase machine and the `noite deploy`
//! pipeline.

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use url::Url;

use crate::gh::{
    comment_pr, parse_comment_mode, read_action_context, write_outputs, ActionContext, CiTarget,
    CommentArgs, CommentOutcome,
};
use crate::git::{copy_tree_entries, push_tree, with_temp_dir, PushInput};
use crate::http::parse_args;

fn env_snapshot() -> impl Fn(&str) -> Option<String> {
    |key: &str| std::env::var(key).ok()
}

/// Lowercase slug-safe. Mirrors the server's naming rule loosely; the runner
/// is the final arbiter (unknown slugs 404 at auth).
pub fn sanitize_slug(raw: &str) -> String {
    let lower = raw.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut in_invalid = false;
    for ch in lower.chars() {
        if matches!(ch, 'a'..='z' | '0'..='9' | '-') {
            out.push(ch);
            in_invalid = false;
        } else if !in_invalid {
            out.push('-');
            in_invalid = true;
        }
    }
    out.trim_matches('-').chars().take(63).collect()
}

/// The app slug: `--slug`, then `NOITE_SLUG`, then the Actions repo name.
pub fn resolve_slug(
    flag: &str,
    repo: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> String {
    let source = if flag.is_empty() {
        env("NOITE_SLUG").unwrap_or_default()
    } else {
        flag.to_string()
    };
    let direct = sanitize_slug(&source);
    if !direct.is_empty() {
        return direct;
    }
    let Some(repo) = repo else {
        return String::new();
    };
    sanitize_slug(repo.split('/').nth(1).unwrap_or(""))
}

/// Everything the git-push deploy needs, resolved and validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    pub git_base: String,
    pub slug: String,
    pub token: String,
}

/// Why a connection could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionError {
    MalformedBase(String),
    MissingKey,
    MissingSlug,
}

impl ConnectionError {
    /// Exactly one message per refusal: the user-facing string every command
    /// has always printed.
    pub fn message(&self) -> String {
        match self {
            ConnectionError::MalformedBase(git_base) => {
                format!("git base URL is malformed: {git_base}")
            }
            ConnectionError::MissingKey => {
                "grant required: --token, NOITE_API_KEY or NOITE_GIT_TOKEN (a grant carrying project:deploy)".into()
            }
            ConnectionError::MissingSlug => {
                "slug required: --slug, NOITE_SLUG, or GITHUB_REPOSITORY".into()
            }
        }
    }
}

pub struct ConnectionFlags<'a> {
    pub slug: &'a str,
    pub token: &'a str,
    pub url: &'a str,
}

/// Resolve every flag in one place: slug, then token, then the git base.
pub fn resolve_connection(
    flags: &ConnectionFlags<'_>,
    repo: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Connection, ConnectionError> {
    let slug = resolve_slug(flags.slug, repo, env);
    if slug.is_empty() {
        return Err(ConnectionError::MissingSlug);
    }

    let token = if flags.token.is_empty() {
        env("NOITE_API_KEY")
            .or_else(|| env("NOITE_GIT_TOKEN"))
            .unwrap_or_default()
    } else {
        flags.token.to_string()
    };
    if token.is_empty() {
        return Err(ConnectionError::MissingKey);
    }

    let raw_git_base = if flags.url.is_empty() {
        env("GIT_PUBLIC_BASE")
            .or_else(|| env("NOITE_BASE"))
            .unwrap_or_else(|| "http://git.noite.localhost:9080".into())
    } else {
        flags.url.to_string()
    };
    let git_base = raw_git_base.trim_end_matches('/').to_string();

    if Url::parse(&git_base).is_err() {
        return Err(ConnectionError::MalformedBase(git_base));
    }

    Ok(Connection {
        git_base,
        slug,
        token,
    })
}

/// Resolve the connection flags, or fail with the message the user needs.
pub fn connection(flags: &ConnectionFlags<'_>, repo: Option<&str>) -> Result<Connection, String> {
    let env = env_snapshot();
    resolve_connection(flags, repo, &env).map_err(|error| error.message())
}

/// Default deploy message from the action sha or a timestamp.
fn default_message(sha: Option<&str>) -> String {
    match sha {
        Some(sha) => format!("deploy {}", sha.chars().take(12).collect::<String>()),
        None => format!("deploy {}", iso8601_now()),
    }
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

fn iso8601_now() -> String {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = duration.as_secs() as i64;
    let millis = duration.subsec_millis();
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// The app's public URL, derived from the git base the same way the edge
/// routes it: tenants serve at `{slug}.{base}`. Scheme and port come from the
/// git base itself. `None` when the git base is not a URL.
pub fn deploy_url_of(git_base: &str, slug: &str) -> Option<String> {
    let url = Url::parse(git_base).ok()?;
    let hostname = url.host_str()?;
    let bare = hostname.strip_prefix("git.").unwrap_or(hostname);
    let base = bare.trim_end_matches('.');
    if base.is_empty() {
        return None;
    }
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    Some(format!("{}://{slug}.{base}{port}", url.scheme()))
}

/// Stock remote URL for `slug`: the runner serves smart-HTTP at
/// `{GIT_PUBLIC_BASE}/{slug}`, so a base with a path keeps it. Deliberately
/// token-free: the profile key travels in `gitAuthEnv`.
pub fn remote_url_of(git_base: &str, slug: &str) -> Option<String> {
    let url = Url::parse(git_base).ok()?;
    let host = url.host_str()?;
    let host = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let base = url.path().trim_end_matches('/');
    Some(format!("{}://{host}{base}/{slug}", url.scheme()))
}

/// Assemble the deploy tree in `staging`: every top-level entry of the dist
/// dir (dotfiles included) plus the wrangler config at the root.
pub fn stage_dist(dist_dir: &str, staging: &Path, wrangler: &str) -> Result<(), String> {
    let message = || format!("assembling dist tree from {dist_dir} failed (built yet?)");
    copy_tree_entries(Path::new(dist_dir), staging).map_err(|_| message())?;
    fs::copy(wrangler, staging.join("wrangler.jsonc")).map_err(|_| message())?;
    Ok(())
}

/// The deploy pipeline's phases, in order. The `Pushed -> Recorded` edge is
/// the `$GITHUB_OUTPUT` write, and it is the only way to reach `Reported`, so
/// a live deploy records its result before the log line and before the
/// soft-failing PR comment.
#[derive(Debug, Clone, PartialEq)]
pub enum DeployPhase {
    Prepared,
    Staged,
    Pushed,
    Recorded,
    Reported(CommentOutcome),
}

impl DeployPhase {
    fn tag(&self) -> &'static str {
        match self {
            DeployPhase::Prepared => "Prepared",
            DeployPhase::Staged => "Staged",
            DeployPhase::Pushed => "Pushed",
            DeployPhase::Recorded => "Recorded",
            DeployPhase::Reported(_) => "Reported",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DeployEvent {
    Staged,
    Pushed,
    Recorded,
    Reported(CommentOutcome),
}

impl DeployEvent {
    fn tag(&self) -> &'static str {
        match self {
            DeployEvent::Staged => "Staged",
            DeployEvent::Pushed => "Pushed",
            DeployEvent::Recorded => "Recorded",
            DeployEvent::Reported(_) => "Reported",
        }
    }
}

/// The one legal-transition function. Anything else is a programming error,
/// not a runtime condition, so it panics instead of silently skipping a step.
pub fn advance_deploy(phase: &DeployPhase, event: DeployEvent) -> DeployPhase {
    let phase_tag = phase.tag();
    let event_tag = event.tag();
    match (phase, event) {
        (DeployPhase::Prepared, DeployEvent::Staged) => DeployPhase::Staged,
        (DeployPhase::Staged, DeployEvent::Pushed) => DeployPhase::Pushed,
        (DeployPhase::Pushed, DeployEvent::Recorded) => DeployPhase::Recorded,
        (DeployPhase::Recorded, DeployEvent::Reported(comment)) => DeployPhase::Reported(comment),
        _ => panic!("illegal deploy transition: {phase_tag} + {event_tag}"),
    }
}

pub fn run(args: &[String]) -> Result<(), (u8, String)> {
    let parsed = parse_args(
        args,
        &[
            "--comment",
            "--dist",
            "--message",
            "--slug",
            "--token",
            "--url",
            "--wrangler",
        ],
        &[],
    )?;
    if parsed.help {
        println!(
            "Usage: noite deploy [--comment update|create|off] [--dist dist] [--message msg] [--slug slug] [--token grant] [--url git-base] [--wrangler wrangler.jsonc]"
        );
        return Ok(());
    }
    parsed.expect_positionals(&[])?;

    let comment_raw = parsed.value_or("--comment", "update");
    let Some(comment_mode) = parse_comment_mode(comment_raw) else {
        return Err((1, "--comment must be update, create, or off".into()));
    };

    let context = read_action_context();
    let (repo, sha, output_file, pr_number) = match &context {
        ActionContext::Actions {
            repo,
            sha,
            output_file,
            target,
        } => {
            let pr_number = match target {
                CiTarget::PullRequest { number } => Some(*number),
                _ => None,
            };
            (repo.clone(), sha.clone(), output_file.clone(), pr_number)
        }
        ActionContext::Local => (None, None, None, None),
    };

    let conn = connection(
        &ConnectionFlags {
            slug: parsed.value("--slug"),
            token: parsed.value("--token"),
            url: parsed.value("--url"),
        },
        repo.as_deref(),
    )
    .map_err(|e| (1, e))?;

    let resolved_slug = conn.slug.clone();
    if matches!(resolved_slug.as_str(), "app" | "api" | "git") {
        return Err((1, format!("slug {resolved_slug} is reserved (app/api/git)")));
    }

    let git_base = conn.git_base.clone();
    let token = conn.token.clone();
    let Some(remote_url) = remote_url_of(&git_base, &resolved_slug) else {
        return Err((1, format!("git base URL is malformed: {git_base}")));
    };
    let Some(url) = deploy_url_of(&git_base, &resolved_slug) else {
        return Err((1, format!("git base URL is malformed: {git_base}")));
    };

    let wrangler = parsed.value_or("--wrangler", "wrangler.jsonc");
    if !Path::new(wrangler).exists() {
        return Err((1, format!("wrangler config not found: {wrangler}")));
    }

    let dist_dir = parsed.value_or("--dist", "dist").trim_end_matches('/');
    let message_raw = parsed.value("--message");
    let message = if message_raw.is_empty() {
        default_message(sha.as_deref())
    } else {
        message_raw.to_string()
    };

    let mut phase = DeployPhase::Prepared;
    let pushed_sha = with_temp_dir(
        |staging| {
            stage_dist(dist_dir, staging, wrangler)?;
            phase = advance_deploy(&phase, DeployEvent::Staged);
            push_tree(&PushInput {
                message: message.clone(),
                on_keep: None,
                remote_url: remote_url.clone(),
                token: token.clone(),
                tree_dir: staging.to_path_buf(),
            })
        },
        None,
    )
    .map_err(|e| (1, e))?;

    phase = advance_deploy(&phase, DeployEvent::Pushed);

    // The push is irreversible: record its result first, so nothing after a
    // live deploy can leave a later step reporting it as failed.
    write_outputs(output_file.as_deref(), &pushed_sha, &url);
    phase = advance_deploy(&phase, DeployEvent::Recorded);

    let short_sha: String = pushed_sha.chars().take(12).collect();
    eprintln!("deployed {resolved_slug}@{short_sha} → {url}");

    let comment_body = format!("🚀 Deploy `{short_sha}` live → {url}");
    let comment = comment_pr(CommentArgs {
        body: &comment_body,
        mode: comment_mode,
        pr_number,
        repo: repo.as_deref(),
    });
    let _final_phase = advance_deploy(&phase, DeployEvent::Reported(comment));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn map_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |key: &str| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn scratch(tag: &str) -> PathBuf {
        let n = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "noite-deploy-test-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sanitize_slug_lowercases_and_collapses_separators() {
        assert_eq!(sanitize_slug("My_App.v2"), "my-app-v2");
        assert_eq!(sanitize_slug("--Hello--World--"), "hello--world");
        assert_eq!(sanitize_slug("a- b"), "a--b");
        assert_eq!(sanitize_slug("a".repeat(70).as_str()).len(), 63);
    }

    #[test]
    fn resolve_slug_prefers_flag_then_env_then_repo_name() {
        let empty = map_env(&[]);
        assert_eq!(
            resolve_slug("from-flag", Some("owner/from-repo"), &empty),
            "from-flag"
        );
        assert_eq!(
            resolve_slug("", Some("owner/from-repo"), &empty),
            "from-repo"
        );
        let with_env = map_env(&[("NOITE_SLUG", "From_Env")]);
        assert_eq!(
            resolve_slug("", Some("owner/from-repo"), &with_env),
            "from-env"
        );
        assert_eq!(resolve_slug("", None, &with_env), "from-env");
        assert_eq!(resolve_slug("", None, &empty), "");
    }

    #[test]
    fn resolve_connection_resolves_slug_token_and_git_base() {
        let env = map_env(&[]);
        let resolved = resolve_connection(
            &ConnectionFlags {
                slug: "",
                token: "k",
                url: "https://git.noite.now/",
            },
            Some("owner/my-app"),
            &env,
        )
        .unwrap();
        assert_eq!(
            resolved,
            Connection {
                git_base: "https://git.noite.now".into(),
                slug: "my-app".into(),
                token: "k".into(),
            }
        );
    }

    #[test]
    fn resolve_connection_falls_back_to_env_key_and_dev_git_base() {
        let env = map_env(&[("NOITE_API_KEY", "env-key")]);
        let resolved = resolve_connection(
            &ConnectionFlags {
                slug: "",
                token: "",
                url: "",
            },
            Some("o/app"),
            &env,
        )
        .unwrap();
        assert_eq!(resolved.token, "env-key");
        assert_eq!(resolved.git_base, "http://git.noite.localhost:9080");

        let env = map_env(&[("NOITE_GIT_TOKEN", "git-key")]);
        let resolved = resolve_connection(
            &ConnectionFlags {
                slug: "",
                token: "",
                url: "",
            },
            Some("o/app"),
            &env,
        )
        .unwrap();
        assert_eq!(resolved.token, "git-key");
    }

    #[test]
    fn resolve_connection_prefers_git_public_base_then_noite_base() {
        let env = map_env(&[
            ("NOITE_API_KEY", "env-key"),
            ("GIT_PUBLIC_BASE", "https://git.public.example///"),
            ("NOITE_BASE", "https://base.example"),
        ]);
        let resolved = resolve_connection(
            &ConnectionFlags {
                slug: "",
                token: "",
                url: "",
            },
            Some("o/app"),
            &env,
        )
        .unwrap();
        assert_eq!(resolved.git_base, "https://git.public.example");

        let env = map_env(&[
            ("NOITE_API_KEY", "env-key"),
            ("NOITE_BASE", "https://base.example/"),
        ]);
        let resolved = resolve_connection(
            &ConnectionFlags {
                slug: "",
                token: "",
                url: "",
            },
            Some("o/app"),
            &env,
        )
        .unwrap();
        assert_eq!(resolved.git_base, "https://base.example");
    }

    #[test]
    fn resolve_connection_refuses_missing_slug_key_and_malformed_base() {
        let env = map_env(&[]);
        assert_eq!(
            resolve_connection(
                &ConnectionFlags {
                    slug: "",
                    token: "k",
                    url: "",
                },
                None,
                &env,
            )
            .unwrap_err(),
            ConnectionError::MissingSlug
        );
        assert_eq!(
            resolve_connection(
                &ConnectionFlags {
                    slug: "",
                    token: "",
                    url: "not a url",
                },
                Some("o/app"),
                &env,
            )
            .unwrap_err(),
            ConnectionError::MissingKey
        );
        assert_eq!(
            resolve_connection(
                &ConnectionFlags {
                    slug: "",
                    token: "k",
                    url: "not a url",
                },
                Some("o/app"),
                &env,
            )
            .unwrap_err(),
            ConnectionError::MalformedBase("not a url".into())
        );
        assert_eq!(
            ConnectionError::MissingSlug.message(),
            "slug required: --slug, NOITE_SLUG, or GITHUB_REPOSITORY"
        );
        assert_eq!(
            ConnectionError::MissingKey.message(),
            "grant required: --token, NOITE_API_KEY or NOITE_GIT_TOKEN (a grant carrying project:deploy)"
        );
        assert_eq!(
            ConnectionError::MalformedBase("not a url".into()).message(),
            "git base URL is malformed: not a url"
        );
    }

    #[test]
    fn deploy_url_of_derives_tenant_host_scheme_and_port() {
        assert_eq!(
            deploy_url_of("https://git.noite.now", "my-app").as_deref(),
            Some("https://my-app.noite.now")
        );
        assert_eq!(
            deploy_url_of("http://git.noite.localhost:9080", "my-app").as_deref(),
            Some("http://my-app.noite.localhost:9080")
        );
        assert_eq!(
            deploy_url_of("https://git.example.com:8443", "shop").as_deref(),
            Some("https://shop.example.com:8443")
        );
        assert_eq!(
            deploy_url_of("https://example.com", "shop").as_deref(),
            Some("https://shop.example.com")
        );
        assert_eq!(
            deploy_url_of("https://git.example.com/", "shop").as_deref(),
            Some("https://shop.example.com")
        );
        assert_eq!(
            deploy_url_of("https://git.example.com.", "shop").as_deref(),
            Some("https://shop.example.com")
        );
        assert_eq!(deploy_url_of("not a url", "shop"), None);
    }

    #[test]
    fn remote_url_of_is_token_free_and_keeps_base_path() {
        assert_eq!(
            remote_url_of("https://git.noite.now", "my-app").as_deref(),
            Some("https://git.noite.now/my-app")
        );
        assert_eq!(
            remote_url_of("http://localhost:8080/v1/git", "my-app").as_deref(),
            Some("http://localhost:8080/v1/git/my-app")
        );
        assert_eq!(
            remote_url_of("http://localhost:8080/v1/git/", "my-app").as_deref(),
            Some("http://localhost:8080/v1/git/my-app")
        );
        assert_eq!(remote_url_of("not a url", "shop"), None);
    }

    #[test]
    fn stage_dist_copies_dotfiles_and_wrangler_to_root() {
        let root = scratch("stage");
        let dist = root.join("dist");
        let staging = root.join("staging");
        fs::create_dir_all(dist.join(".well-known")).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(dist.join("visible.js"), "console.log(1);\n").unwrap();
        fs::write(dist.join(".dotfile"), "dot\n").unwrap();
        fs::write(dist.join(".well-known").join("security.txt"), "x\n").unwrap();
        let wrangler = root.join("wrangler.jsonc");
        fs::write(&wrangler, "{}\n").unwrap();

        stage_dist(dist.to_str().unwrap(), &staging, wrangler.to_str().unwrap()).unwrap();

        assert!(staging.join("visible.js").exists());
        assert!(staging.join(".dotfile").exists());
        assert!(staging.join(".well-known").join("security.txt").exists());
        assert!(staging.join("wrangler.jsonc").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn advance_deploy_walks_documented_phase_order() {
        let phase = DeployPhase::Prepared;
        let phase = advance_deploy(&phase, DeployEvent::Staged);
        assert_eq!(phase, DeployPhase::Staged);
        let phase = advance_deploy(&phase, DeployEvent::Pushed);
        assert_eq!(phase, DeployPhase::Pushed);
        let phase = advance_deploy(&phase, DeployEvent::Recorded);
        assert_eq!(phase, DeployPhase::Recorded);
        let phase = advance_deploy(&phase, DeployEvent::Reported(CommentOutcome::Off));
        assert_eq!(phase, DeployPhase::Reported(CommentOutcome::Off));
    }

    #[test]
    #[should_panic(expected = "illegal deploy transition: Pushed + Reported")]
    fn advance_deploy_refuses_report_before_recorded() {
        advance_deploy(
            &DeployPhase::Pushed,
            DeployEvent::Reported(CommentOutcome::Off),
        );
    }

    #[test]
    #[should_panic(expected = "illegal deploy transition: Staged + Staged")]
    fn advance_deploy_refuses_repeating_a_phase() {
        advance_deploy(&DeployPhase::Staged, DeployEvent::Staged);
    }

    #[test]
    fn default_message_uses_short_sha_or_timestamp() {
        assert_eq!(
            default_message(Some("abcdef1234567890")),
            "deploy abcdef123456"
        );
        let dynamic = default_message(None);
        assert!(dynamic.starts_with("deploy 20"), "{dynamic}");
        assert!(dynamic.ends_with('Z'), "{dynamic}");
    }
}
