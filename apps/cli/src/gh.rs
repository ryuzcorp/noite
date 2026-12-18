//! GitHub Actions context, `$GITHUB_OUTPUT` writes and PR deploy comments.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::Value;

use crate::git::{run_proc, ProcResult};

/// What kind of run this is: outside Actions there is no repo/sha/output file;
/// inside Actions the event payload decides between a PR, a branch push and a
/// payload the CLI cannot read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiTarget {
    Branch { name: Option<String> },
    PullRequest { number: i64 },
    Unknown { reason: String },
}

/// The Actions context, as one closed type. Only Actions can expose a repo,
/// sha or output file; the PR/branch distinction lives in `target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionContext {
    Actions {
        output_file: Option<String>,
        repo: Option<String>,
        sha: Option<String>,
        target: CiTarget,
    },
    Local,
}

/// PR comment rows as the gh API returns them.
#[derive(Debug, Deserialize)]
struct GhComment {
    id: i64,
    body: String,
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.is_empty())
}

fn env_snapshot() -> impl Fn(&str) -> Option<String> {
    |key: &str| std::env::var(key).ok()
}

/// Parse an event payload for the PR number. A missing `pull_request` is a
/// branch push; a malformed shape is an error.
fn parse_event_number(event_text: &str) -> Result<Option<i64>, ()> {
    let value: Value = serde_json::from_str(event_text).map_err(|_| ())?;
    let object = value.as_object().ok_or(())?;
    match object.get("pull_request") {
        None => Ok(None),
        Some(Value::Object(pull_request)) => match pull_request.get("number") {
            Some(Value::Number(number)) => {
                if let Some(integer) = number.as_i64() {
                    Ok(Some(integer))
                } else if let Some(float) = number.as_f64() {
                    if float.fract() == 0.0 {
                        Ok(Some(float as i64))
                    } else {
                        Err(())
                    }
                } else {
                    Err(())
                }
            }
            _ => Err(()),
        },
        Some(_) => Err(()),
    }
}

/// Classify one event payload, once. A missing/unreadable/malformed payload is
/// `Unknown`; a readable payload without a PR is a branch push.
fn target_of(
    event_path: Option<&str>,
    event_text: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> CiTarget {
    let Some(path) = event_path else {
        return CiTarget::Unknown {
            reason: "GITHUB_EVENT_PATH is not set".into(),
        };
    };
    let Some(text) = event_text else {
        return CiTarget::Unknown {
            reason: format!("cannot read {path}"),
        };
    };
    match parse_event_number(text) {
        Ok(Some(number)) => CiTarget::PullRequest { number },
        Ok(None) => CiTarget::Branch {
            name: non_empty(env("GITHUB_REF_NAME")),
        },
        Err(()) => CiTarget::Unknown {
            reason: format!("cannot parse {path}"),
        },
    }
}

pub fn read_action_context() -> ActionContext {
    read_action_context_with(&env_snapshot())
}

pub fn read_action_context_with(env: &dyn Fn(&str) -> Option<String>) -> ActionContext {
    if env("GITHUB_ACTIONS").as_deref() != Some("true") {
        return ActionContext::Local;
    }

    let event_path = non_empty(env("GITHUB_EVENT_PATH"));
    let event_text = event_path
        .as_ref()
        .and_then(|path| fs::read_to_string(path).ok());

    ActionContext::Actions {
        output_file: non_empty(env("GITHUB_OUTPUT")),
        repo: non_empty(env("GITHUB_REPOSITORY")),
        sha: non_empty(env("GITHUB_SHA")),
        target: target_of(event_path.as_deref(), event_text.as_deref(), env),
    }
}

/// Append `url=` + `sha=` for downstream steps. No-op outside Actions.
/// Soft-fails: the push already landed (a live deploy cannot be undone), so a
/// disk-full or malformed `$GITHUB_OUTPUT` warns instead of failing the step.
pub fn write_outputs(output_file: Option<&str>, sha: &str, url: &str) {
    let Some(path) = output_file else {
        return;
    };
    let result = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(PathBuf::from(path))
        .and_then(|mut file| file.write_all(format!("url={url}\nsha={sha}\n").as_bytes()));
    if let Err(cause) = result {
        eprintln!("warning: writing $GITHUB_OUTPUT failed: {cause} (deploy is live)");
    }
}

pub const COMMENT_MARKER: &str = "<!-- noite-deploy -->";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentMode {
    Update,
    Create,
    Off,
}

pub fn parse_comment_mode(raw: &str) -> Option<CommentMode> {
    match raw {
        "update" => Some(CommentMode::Update),
        "create" => Some(CommentMode::Create),
        "off" => Some(CommentMode::Off),
        _ => None,
    }
}

/// What happened to the deploy comment. `Failed` still lets the deploy pass;
/// the warning names the failing `gh` exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommentOutcome {
    Failed { reason: String },
    Off,
    Posted,
    Skipped { why: String },
    Updated { id: i64 },
}

pub struct CommentArgs<'a> {
    pub body: &'a str,
    pub mode: CommentMode,
    pub pr_number: Option<i64>,
    pub repo: Option<&'a str>,
}

pub type RunFn<'a> = dyn Fn(&str, &[String]) -> Result<ProcResult, String> + 'a;

fn gh_exit(what: &str, proc: &ProcResult) -> String {
    let mut message = format!("gh {what} exited {}", proc.code);
    if !proc.stderr.is_empty() {
        message.push_str(&format!(": {}", proc.stderr));
    }
    message
}

/// Post (or update, via marker) the deploy PR comment. Soft-fails: a missing
/// `gh`, missing token, non-zero exit or no PR number only warns — the deploy
/// already succeeded. Every branch is reported through `CommentOutcome`.
pub fn comment_pr(args: CommentArgs<'_>) -> CommentOutcome {
    comment_pr_with(args, &|command, command_args| {
        run_proc(command, command_args, None, None)
    })
}

pub fn comment_pr_with(args: CommentArgs<'_>, run: &RunFn<'_>) -> CommentOutcome {
    if args.mode == CommentMode::Off {
        return CommentOutcome::Off;
    }

    let Some(repo) = args.repo else {
        return CommentOutcome::Skipped {
            why: "no-repo".into(),
        };
    };

    let Some(pr_number) = args.pr_number else {
        return CommentOutcome::Skipped {
            why: "no-pr".into(),
        };
    };

    let full_body = format!("{}\n\n{}", args.body, COMMENT_MARKER);
    let comment_args = vec![
        "pr".to_string(),
        "comment".to_string(),
        pr_number.to_string(),
        "--repo".to_string(),
        repo.to_string(),
        "--body".to_string(),
        full_body.clone(),
    ];

    let post = || -> Result<CommentOutcome, String> {
        if args.mode == CommentMode::Create {
            let written = run("gh", &comment_args)?;
            if written.code != 0 {
                return Err(gh_exit("comment create", &written));
            }
            return Ok(CommentOutcome::Posted);
        }

        let listed = run(
            "gh",
            &[
                "api".to_string(),
                format!("repos/{repo}/issues/{pr_number}/comments"),
                "--paginate".to_string(),
            ],
        )?;
        if listed.code != 0 {
            return Err(gh_exit("listing PR comments", &listed));
        }

        let comments: Vec<GhComment> = serde_json::from_str(&listed.stdout)
            .map_err(|_| "listing PR comments returned invalid JSON".to_string())?;

        let existing = comments
            .iter()
            .find(|comment| comment.body.contains(COMMENT_MARKER));

        let written = match existing {
            None => run("gh", &comment_args)?,
            Some(comment) => run(
                "gh",
                &[
                    "api".to_string(),
                    format!("repos/{repo}/issues/comments/{}", comment.id),
                    "-X".to_string(),
                    "PATCH".to_string(),
                    "-f".to_string(),
                    format!("body={full_body}"),
                ],
            )?,
        };

        if written.code != 0 {
            let what = match existing {
                None => "comment create".to_string(),
                Some(comment) => format!("comment {} update", comment.id),
            };
            return Err(gh_exit(&what, &written));
        }

        Ok(match existing {
            None => CommentOutcome::Posted,
            Some(comment) => CommentOutcome::Updated { id: comment.id },
        })
    };

    match post() {
        Ok(outcome) => outcome,
        Err(reason) => {
            eprintln!("warning: pr comment failed: {reason} (deploy unaffected)");
            CommentOutcome::Failed { reason }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn scratch(tag: &str) -> PathBuf {
        let n = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("noite-gh-test-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn map_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |key: &str| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    fn proc(code: i32, stdout: &str, stderr: &str) -> ProcResult {
        ProcResult {
            code,
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    fn queue(results: Vec<ProcResult>) -> impl Fn(&str, &[String]) -> Result<ProcResult, String> {
        let index = Cell::new(0usize);
        move |_, _| {
            let i = index.get();
            index.set(i + 1);
            results
                .get(i)
                .cloned()
                .ok_or_else(|| "unexpected gh call".into())
        }
    }

    fn never(_: &str, _: &[String]) -> Result<ProcResult, String> {
        Err("unexpected gh call".into())
    }

    fn comment_args(mode: CommentMode) -> CommentArgs<'static> {
        CommentArgs {
            body: "🚀 Deploy `abc123` live",
            mode,
            pr_number: Some(7),
            repo: Some("owner/repo"),
        }
    }

    #[test]
    fn read_action_context_is_local_outside_actions() {
        assert_eq!(
            read_action_context_with(&map_env(&[])),
            ActionContext::Local
        );
    }

    #[test]
    fn read_action_context_reads_pr_target_from_payload() {
        let dir = scratch("ctx-pr");
        let event_path = dir.join("event.json");
        fs::write(&event_path, "{\"pull_request\":{\"number\":7}}").unwrap();
        let event = event_path.to_string_lossy().into_owned();
        let env = map_env(&[
            ("GITHUB_ACTIONS", "true"),
            ("GITHUB_EVENT_PATH", event.as_str()),
            ("GITHUB_REPOSITORY", "owner/repo"),
            ("GITHUB_SHA", "abc123"),
        ]);

        assert_eq!(
            read_action_context_with(&env),
            ActionContext::Actions {
                output_file: None,
                repo: Some("owner/repo".into()),
                sha: Some("abc123".into()),
                target: CiTarget::PullRequest { number: 7 },
            }
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_action_context_treats_readable_payload_without_pr_as_branch() {
        let dir = scratch("ctx-branch");
        let event_path = dir.join("event.json");
        fs::write(&event_path, "{}").unwrap();
        let event = event_path.to_string_lossy().into_owned();
        let env = map_env(&[
            ("GITHUB_ACTIONS", "true"),
            ("GITHUB_EVENT_PATH", event.as_str()),
            ("GITHUB_REF_NAME", "main"),
        ]);

        match read_action_context_with(&env) {
            ActionContext::Actions { target, .. } => {
                assert_eq!(
                    target,
                    CiTarget::Branch {
                        name: Some("main".into())
                    }
                );
            }
            ActionContext::Local => panic!("expected Actions context"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_action_context_marks_malformed_payload_unknown() {
        let dir = scratch("ctx-bad");
        let event_path = dir.join("event.json");
        fs::write(&event_path, "not json").unwrap();
        let event = event_path.to_string_lossy().into_owned();
        let env = map_env(&[
            ("GITHUB_ACTIONS", "true"),
            ("GITHUB_EVENT_PATH", event.as_str()),
        ]);

        match read_action_context_with(&env) {
            ActionContext::Actions { target, .. } => {
                assert!(matches!(target, CiTarget::Unknown { .. }));
            }
            ActionContext::Local => panic!("expected Actions context"),
        }

        let missing = map_env(&[("GITHUB_ACTIONS", "true")]);
        match read_action_context_with(&missing) {
            ActionContext::Actions { target, .. } => assert_eq!(
                target,
                CiTarget::Unknown {
                    reason: "GITHUB_EVENT_PATH is not set".into()
                }
            ),
            ActionContext::Local => panic!("expected Actions context"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_outputs_appends_url_and_sha_and_never_fails_on_directory() {
        write_outputs(None, "abc", "https://x");

        let dir = scratch("outputs");
        let file = dir.join("github-output");
        write_outputs(
            Some(file.to_str().unwrap()),
            "abc123",
            "https://app.example",
        );
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "url=https://app.example\nsha=abc123\n"
        );

        // A directory cannot be appended to: soft-fail must not panic.
        write_outputs(Some(dir.to_str().unwrap()), "abc", "https://x");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn comment_pr_reports_off_and_skipped_modes_without_calling_gh() {
        assert_eq!(
            comment_pr_with(comment_args(CommentMode::Off), &never),
            CommentOutcome::Off
        );
        let mut no_repo = comment_args(CommentMode::Create);
        no_repo.repo = None;
        assert_eq!(
            comment_pr_with(no_repo, &never),
            CommentOutcome::Skipped {
                why: "no-repo".into()
            }
        );
        let mut no_pr = comment_args(CommentMode::Create);
        no_pr.pr_number = None;
        assert_eq!(
            comment_pr_with(no_pr, &never),
            CommentOutcome::Skipped {
                why: "no-pr".into()
            }
        );
    }

    #[test]
    fn comment_pr_posts_new_comment_and_fails_soft_on_nonzero_exit() {
        let calls = RefCell::new(Vec::<Vec<String>>::new());
        let record = |_: &str, args: &[String]| -> Result<ProcResult, String> {
            calls.borrow_mut().push(args.to_vec());
            Ok(proc(0, "", ""))
        };
        let outcome = comment_pr_with(comment_args(CommentMode::Create), &record);
        assert_eq!(outcome, CommentOutcome::Posted);
        let recorded = calls.borrow();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0][0], "pr");
        assert_eq!(recorded[0][1], "comment");
        assert_eq!(recorded[0][2], "7");
        assert!(recorded[0].last().unwrap().contains(COMMENT_MARKER));

        let failed = comment_pr_with(
            comment_args(CommentMode::Create),
            &queue(vec![proc(1, "", "HTTP 403")]),
        );
        match failed {
            CommentOutcome::Failed { reason } => {
                assert!(reason.contains("gh comment create exited 1"));
                assert!(reason.contains("HTTP 403"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn comment_pr_updates_marked_comment_or_creates_when_absent() {
        let listed = format!("[{{\"body\":\"old\\n\\n{}\",\"id\":42}}]", COMMENT_MARKER);
        let outcome = comment_pr_with(
            comment_args(CommentMode::Update),
            &queue(vec![proc(0, &listed, ""), proc(0, "", "")]),
        );
        assert_eq!(outcome, CommentOutcome::Updated { id: 42 });

        let outcome = comment_pr_with(
            comment_args(CommentMode::Update),
            &queue(vec![proc(0, "[]", ""), proc(0, "", "")]),
        );
        assert_eq!(outcome, CommentOutcome::Posted);
    }

    #[test]
    fn comment_pr_reports_failed_patch_and_failed_list_and_invalid_json() {
        let listed = format!("[{{\"body\":\"old\\n\\n{}\",\"id\":42}}]", COMMENT_MARKER);
        match comment_pr_with(
            comment_args(CommentMode::Update),
            &queue(vec![proc(0, &listed, ""), proc(1, "", "HTTP 404")]),
        ) {
            CommentOutcome::Failed { reason } => {
                assert!(reason.contains("gh comment 42 update exited 1"), "{reason}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        match comment_pr_with(
            comment_args(CommentMode::Update),
            &queue(vec![proc(1, "", "auth required")]),
        ) {
            CommentOutcome::Failed { reason } => {
                assert!(
                    reason.contains("gh listing PR comments exited 1"),
                    "{reason}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        match comment_pr_with(
            comment_args(CommentMode::Update),
            &queue(vec![proc(0, "not json", "")]),
        ) {
            CommentOutcome::Failed { reason } => {
                assert_eq!(reason, "listing PR comments returned invalid JSON");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }
}
