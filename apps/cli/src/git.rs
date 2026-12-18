//! Process, temp-dir and Git smart-HTTP push helpers for the prebuilt-dist
//! deploy pipeline.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;

/// Trimmed output of one child process. `stderr` is read only on failure: it
/// can carry a remote URL's token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcResult {
    pub code: i32,
    pub stderr: String,
    pub stdout: String,
}

/// Run `command` with `args` (no shell, no interpolation), capturing trimmed
/// stdout and stderr. Spawn failures (missing binary) reject; a non-zero exit
/// resolves so callers decide what it means.
pub fn run_proc(
    command: &str,
    args: &[String],
    cwd: Option<&Path>,
    env: Option<&[(String, String)]>,
) -> Result<ProcResult, String> {
    let mut cmd = Command::new(command);
    cmd.args(args);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    if let Some(env) = env {
        for (key, value) in env {
            cmd.env(key, value);
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = cmd
        .output()
        .map_err(|cause| format!("{command} failed: {cause}"))?;

    Ok(ProcResult {
        code: output.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&output.stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    })
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn run_git(
    args: &[String],
    cwd: &Path,
    env: Option<&[(String, String)]>,
) -> Result<String, String> {
    let proc = run_proc("git", args, Some(cwd), env)?;
    if proc.code != 0 {
        let detail = if proc.stderr.is_empty() {
            format!("exit {}", proc.code)
        } else {
            proc.stderr
        };
        return Err(format!(
            "git {} failed: {detail}",
            args.first().map(String::as_str).unwrap_or("")
        ));
    }
    Ok(proc.stdout)
}

/// Which remote shape a push targets: bootstrap creates the ref; fast-forward
/// clones the existing tip and commits on top of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushMode {
    Bootstrap,
    FastForward,
}

/// GitHub-style Basic `git` + profile key, supplied to git through
/// `GIT_CONFIG_*` so it never appears in a remote URL, `.git/config`, or a
/// process argument list. The `http.<url>.extraHeader` key scopes the header
/// to the deploy remote's origin and path, and `GIT_TERMINAL_PROMPT=0` keeps a
/// rejected key from hanging a CI step on a credential prompt.
pub fn git_auth_env(token: &str, remote_url: &str) -> Vec<(String, String)> {
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("git:{token}"));
    vec![
        ("GIT_CONFIG_COUNT".into(), "1".into()),
        (
            "GIT_CONFIG_KEY_0".into(),
            format!("http.{remote_url}.extraHeader"),
        ),
        (
            "GIT_CONFIG_VALUE_0".into(),
            format!("Authorization: Basic {basic}"),
        ),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
    ]
}

/// Strip URL userinfo out of a `.git/config` text (the `url =` line pattern).
pub fn scrub_config_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < bytes.len() {
        if text[i..].starts_with("url = ") {
            let mut j = i + "url = ".len();
            let scheme_start = j;
            while j < bytes.len() && bytes[j].is_ascii_lowercase() {
                j += 1;
            }
            if j > scheme_start && text[j..].starts_with("://") {
                let prefix_end = j + 3;
                let mut k = prefix_end;
                let mut at = None;
                while k < bytes.len() {
                    let byte = bytes[k];
                    if byte == b'/' || byte.is_ascii_whitespace() {
                        break;
                    }
                    if byte == b'@' {
                        if k > prefix_end {
                            at = Some(k);
                        }
                        break;
                    }
                    k += 1;
                }
                if let Some(at) = at {
                    out.push_str(&text[i..prefix_end]);
                    i = at + 1;
                    continue;
                }
            }
        }

        let ch = text[i..].chars().next().unwrap_or('\u{0}');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Strip URL userinfo out of a workdir's `.git/config` before it is kept for
/// inspection. Best effort: a missing or unreadable config is already clean.
pub fn scrub_git_config(dir: &Path) {
    let config = dir.join(".git").join("config");
    let Ok(text) = fs::read_to_string(&config) else {
        return;
    };
    let scrubbed = scrub_config_text(&text);
    if scrubbed != text {
        let _ = fs::write(&config, scrubbed);
    }
}

/// Current `refs/heads/main` tip on the remote, if the ref exists yet.
/// `ls-remote` exits 0 with empty stdout when the ref is missing, so any error
/// here is real (auth/network) and must surface.
pub fn ls_remote_tip(remote_url: &str, token: &str) -> Result<Option<String>, String> {
    let cwd =
        std::env::current_dir().map_err(|e| format!("could not resolve current directory: {e}"))?;
    let env = git_auth_env(token, remote_url);
    let out = run_git(
        &strings(&["ls-remote", remote_url, "refs/heads/main"]),
        &cwd,
        Some(&env),
    )?;
    let sha = out.split('\t').next().unwrap_or("").trim();
    if sha.is_empty() {
        Ok(None)
    } else {
        Ok(Some(sha.to_string()))
    }
}

/// Probe once, decide once: does the push create `main` or fast-forward it?
pub fn remote_state(remote_url: &str, token: &str) -> Result<PushMode, String> {
    Ok(match ls_remote_tip(remote_url, token)? {
        None => PushMode::Bootstrap,
        Some(_) => PushMode::FastForward,
    })
}

fn copy_entry(src: &Path, dest: &Path) -> io::Result<()> {
    let meta = fs::metadata(src)?;
    if meta.is_dir() {
        fs::create_dir_all(dest)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_entry(&entry.path(), &dest.join(entry.file_name()))?;
        }
    } else {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(src, dest)?;
    }
    Ok(())
}

/// Copy every top-level entry of `src` into `dest`. `read_dir` (unlike a `*`
/// glob) sees dotfiles, so `.well-known/` and friends survive the trip.
pub fn copy_tree_entries(src: &Path, dest: &Path) -> Result<(), String> {
    let fail = || format!("copying {} failed", src.display());
    let entries = fs::read_dir(src).map_err(|_| fail())?;
    for entry in entries {
        let entry = entry.map_err(|_| fail())?;
        copy_entry(&entry.path(), &dest.join(entry.file_name())).map_err(|_| fail())?;
    }
    Ok(())
}

/// Empty a fresh clone's workdir, keeping `.git` for ancestry. Dotfiles are
/// removed too — a previous deploy's `.well-known/` must not survive a redeploy
/// that drops it.
pub fn clear_workdir(workdir: &Path) -> Result<(), String> {
    let fail = || "clearing previous dist failed".to_string();
    let entries = fs::read_dir(workdir).map_err(|_| fail())?;
    for entry in entries {
        let entry = entry.map_err(|_| fail())?;
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|_| fail())?;
        if meta.is_dir() {
            fs::remove_dir_all(&path).map_err(|_| fail())?;
        } else {
            fs::remove_file(&path).map_err(|_| fail())?;
        }
    }
    Ok(())
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn create_temp_dir() -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    for _ in 0..1024 {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("noite-{}-{n}", std::process::id()));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err("creating temp dir failed".into()),
        }
    }
    Err("creating temp dir failed".into())
}

/// Run `use_fn` with a fresh empty temp dir, removing it afterwards. A failure
/// keeps the dir (after `on_keep` runs, so a caller can scrub secrets) and
/// warns with its path instead.
pub fn with_temp_dir<T>(
    use_fn: impl FnOnce(&Path) -> Result<T, String>,
    on_keep: Option<&dyn Fn(&Path)>,
) -> Result<T, String> {
    let dir = create_temp_dir()?;
    match use_fn(&dir) {
        Ok(value) => {
            if let Err(err) = fs::remove_dir_all(&dir) {
                if dir.exists() {
                    if let Some(callback) = on_keep {
                        callback(&dir);
                    }
                    eprintln!("warning: removing temp dir {} failed: {err}", dir.display());
                }
            }
            Ok(value)
        }
        Err(err) => {
            if let Some(callback) = on_keep {
                callback(&dir);
            }
            eprintln!("keeping temp dir for inspection: {}", dir.display());
            Err(err)
        }
    }
}

pub struct PushInput<'a> {
    pub message: String,
    pub on_keep: Option<&'a dyn Fn(&Path)>,
    /// Token-free remote URL: the profile key travels in git's environment.
    pub remote_url: String,
    pub token: String,
    /// Assembled tree: dist contents + wrangler.jsonc at root.
    pub tree_dir: PathBuf,
}

/// Push a dist tree as a synthetic commit parented on the remote tip, so the
/// push is always fast-forward (works with the `push` role — never force).
/// First deploy (no remote ref) creates it. Resolves the new sha. The workdir
/// is removed on success; on failure it is kept and warned about, with any URL
/// credentials scrubbed first.
pub fn push_tree(input: &PushInput) -> Result<String, String> {
    let mode = remote_state(&input.remote_url, &input.token)?;
    let env = git_auth_env(&input.token, &input.remote_url);

    let on_keep = |dir: &Path| {
        scrub_git_config(dir);
        if let Some(callback) = input.on_keep {
            callback(dir);
        }
    };

    with_temp_dir(
        |workdir| {
            if mode == PushMode::Bootstrap {
                run_git(&strings(&["init", "-b", "main"]), workdir, Some(&env))?;
                run_git(
                    &strings(&["remote", "add", "origin", &input.remote_url]),
                    workdir,
                    Some(&env),
                )?;
            } else {
                run_git(
                    &strings(&[
                        "clone",
                        "--depth",
                        "1",
                        "--branch",
                        "main",
                        &input.remote_url,
                        ".",
                    ]),
                    workdir,
                    Some(&env),
                )?;
                run_git(
                    &strings(&["rm", "-r", "--cached", "."]),
                    workdir,
                    Some(&env),
                )?;
                clear_workdir(workdir)?;
            }

            copy_tree_entries(&input.tree_dir, workdir)?;
            run_git(&strings(&["add", "-A"]), workdir, Some(&env))?;
            run_git(
                &strings(&[
                    "-c",
                    "user.name=Noite",
                    "-c",
                    "user.email=noite@local",
                    "commit",
                    "-m",
                    &input.message,
                ]),
                workdir,
                Some(&env),
            )?;
            run_git(
                &strings(&["push", "-u", "origin", "main"]),
                workdir,
                Some(&env),
            )?;
            run_git(&strings(&["rev-parse", "HEAD"]), workdir, Some(&env))
        },
        Some(&on_keep),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deploy::remote_url_of;
    use std::cell::RefCell;

    static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn scratch(tag: &str) -> PathBuf {
        let n = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("noite-test-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn env_value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn copy_tree_entries_copies_dotfiles_and_dotdirs() {
        let root = scratch("copy");
        let src = root.join("src");
        let dest = root.join("dest");
        fs::create_dir_all(src.join(".well-known")).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(src.join("visible.js"), "x\n").unwrap();
        fs::write(src.join(".dotfile"), "dot\n").unwrap();
        fs::write(src.join(".well-known").join("x"), "y\n").unwrap();

        copy_tree_entries(&src, &dest).unwrap();

        assert!(dest.join("visible.js").exists());
        assert!(dest.join(".dotfile").exists());
        assert!(dest.join(".well-known").join("x").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clear_workdir_removes_stale_dotfiles_but_keeps_git() {
        let root = scratch("clear");
        let workdir = root.join("work");
        fs::create_dir_all(workdir.join(".git")).unwrap();
        fs::write(workdir.join(".git").join("HEAD"), "ref: main\n").unwrap();
        fs::write(workdir.join("index.html"), "old\n").unwrap();
        fs::write(workdir.join(".dotfile"), "stale\n").unwrap();
        fs::create_dir_all(workdir.join(".well-known")).unwrap();
        fs::write(workdir.join(".well-known").join("old.txt"), "stale\n").unwrap();

        clear_workdir(&workdir).unwrap();

        assert!(workdir.join(".git").join("HEAD").exists());
        assert!(!workdir.join("index.html").exists());
        assert!(!workdir.join(".dotfile").exists());
        assert!(!workdir.join(".well-known").join("old.txt").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn git_auth_env_scopes_basic_key_to_remote_url() {
        let remote_url = remote_url_of("https://git.noite.now", "my-app").unwrap();
        assert_eq!(remote_url, "https://git.noite.now/my-app");
        assert!(!remote_url.contains("secret-key"));

        let env = git_auth_env("secret-key", &remote_url);
        assert_eq!(env_value(&env, "GIT_TERMINAL_PROMPT"), Some("0"));
        assert_eq!(
            env_value(&env, "GIT_CONFIG_KEY_0"),
            Some("http.https://git.noite.now/my-app.extraHeader")
        );

        let header = env_value(&env, "GIT_CONFIG_VALUE_0").unwrap();
        let encoded = header.strip_prefix("Authorization: Basic ").unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), "git:secret-key");
    }

    #[test]
    fn scrub_git_config_strips_url_credentials() {
        let root = scratch("scrub");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(
            root.join(".git").join("config"),
            "[remote \"origin\"]\n\turl = https://git:secret-key@git.noite.now/app\n",
        )
        .unwrap();

        scrub_git_config(&root);

        let text = fs::read_to_string(root.join(".git").join("config")).unwrap();
        assert!(!text.contains("secret-key"));
        assert!(text.contains("url = https://git.noite.now/app"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scrub_git_config_is_best_effort_without_config() {
        let root = scratch("scrub-none");
        scrub_git_config(&root);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn with_temp_dir_removes_on_success_and_keeps_on_failure() {
        let mut seen = PathBuf::new();
        with_temp_dir(
            |dir| -> Result<(), String> {
                seen = dir.to_path_buf();
                fs::write(dir.join("probe.txt"), "x").unwrap();
                Ok(())
            },
            None,
        )
        .unwrap();
        assert!(!seen.exists());

        let mut kept = PathBuf::new();
        let err = with_temp_dir(
            |dir| -> Result<(), String> {
                kept = dir.to_path_buf();
                fs::write(dir.join("probe.txt"), "x").unwrap();
                Err("boom".to_string())
            },
            None,
        )
        .unwrap_err();
        assert_eq!(err, "boom");
        assert!(kept.join("probe.txt").exists());
        let _ = fs::remove_dir_all(&kept);
    }

    #[test]
    fn with_temp_dir_runs_on_keep_before_retaining() {
        use std::cell::RefCell;
        let kept = RefCell::new(Vec::new());
        let err = with_temp_dir(
            |dir| -> Result<(), String> {
                fs::write(dir.join("secret.txt"), "x").unwrap();
                Err("boom".to_string())
            },
            Some(&|dir| kept.borrow_mut().push(dir.to_path_buf())),
        )
        .unwrap_err();
        assert_eq!(err, "boom");
        assert_eq!(kept.borrow().len(), 1);
        let _ = fs::remove_dir_all(&kept.borrow()[0]);
    }

    fn git_ok(args: &[&str], cwd: &Path) {
        let proc = run_proc("git", &strings(args), Some(cwd), None).unwrap();
        if proc.code != 0 {
            panic!(
                "git {} failed: {}",
                args.first().copied().unwrap_or(""),
                proc.stderr
            );
        }
    }

    #[test]
    fn push_tree_bootstraps_then_fast_forwards_and_never_persists_token() {
        let root = scratch("push");
        let bare = root.join("remote.git");
        git_ok(
            &["init", "--bare", "-b", "main", bare.to_str().unwrap()],
            &root,
        );

        let first_tree = root.join("tree-one");
        fs::create_dir_all(&first_tree).unwrap();
        fs::write(first_tree.join("index.html"), "one\n").unwrap();
        let token = "s3cret-token";

        let first = push_tree(&PushInput {
            message: "one".into(),
            on_keep: None,
            remote_url: bare.to_string_lossy().into_owned(),
            token: token.into(),
            tree_dir: first_tree,
        })
        .unwrap();
        assert_eq!(first.len(), 40);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));

        let second_tree = root.join("tree-two");
        fs::create_dir_all(&second_tree).unwrap();
        fs::write(second_tree.join("index.html"), "two\n").unwrap();
        let second = push_tree(&PushInput {
            message: "two".into(),
            on_keep: None,
            remote_url: bare.to_string_lossy().into_owned(),
            token: token.into(),
            tree_dir: second_tree,
        })
        .unwrap();
        assert_ne!(second, first);

        let kept = RefCell::new(PathBuf::new());
        let on_keep = |dir: &Path| {
            kept.replace(dir.to_path_buf());
        };
        let failure = push_tree(&PushInput {
            message: "fail".into(),
            on_keep: Some(&on_keep),
            remote_url: bare.to_string_lossy().into_owned(),
            token: token.into(),
            tree_dir: root.join("missing-tree"),
        })
        .unwrap_err();
        assert!(failure.contains("copying"), "{failure}");
        let kept_dir = kept.replace(PathBuf::new());
        assert!(!kept_dir.as_os_str().is_empty());
        let config = fs::read_to_string(kept_dir.join(".git").join("config")).unwrap();
        assert!(!config.contains(token));
        let _ = fs::remove_dir_all(&kept_dir);
        let _ = fs::remove_dir_all(&root);
    }
}
