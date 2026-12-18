//! `noite` — host operations and API/CI CLI for self-hosted Noite instances.

mod admin;
mod ci;
mod commands;
mod compose;
mod deploy;
mod envfile;
mod gh;
mod git;
mod http;
mod installer;
mod project;
mod replay;
mod sandbox;

use std::process::ExitCode;

use commands::{print_help, run as run_host, void_redirect, VERSION};

fn print_version() {
    println!(
        "noite {VERSION} ({}-{})",
        std::env::consts::ARCH,
        std::env::consts::OS
    );
}

fn doctor_is_remote(args: &[String]) -> bool {
    args.iter().any(|a| {
        a == "--project"
            || a.starts_with("--project=")
            || a == "--runner-url"
            || a.starts_with("--runner-url=")
    })
}

fn run(argv: &[String]) -> Result<(), (u8, String)> {
    if argv.is_empty() {
        print_help();
        return Ok(());
    }

    // Only host global flags may precede the command; subcommand flags are
    // parsed by the owning module/command, never greedily here.
    let mut idx = 0usize;
    let mut prefix: Vec<String> = Vec::new();
    while idx < argv.len() {
        let arg = argv[idx].as_str();
        match arg {
            "-h" | "--help" | "help" => {
                print_help();
                return Ok(());
            }
            "-V" | "--version" | "version" => {
                print_version();
                return Ok(());
            }
            "--dry-run" => {
                prefix.push(arg.to_string());
                idx += 1;
            }
            "--dir" => {
                let value = argv
                    .get(idx + 1)
                    .ok_or_else(|| (2, format!("{arg} requires a value")))?;
                prefix.push(arg.to_string());
                prefix.push(value.clone());
                idx += 2;
            }
            s if s.starts_with("--dir=") => {
                prefix.push(arg.to_string());
                idx += 1;
            }
            s if s.starts_with('-') => {
                return Err((2, format!("unknown flag `{s}`")));
            }
            _ => break,
        }
    }

    let Some(cmd) = argv.get(idx) else {
        print_help();
        return Ok(());
    };
    let after: Vec<String> = prefix
        .into_iter()
        .chain(argv[idx + 1..].iter().cloned())
        .collect();

    if let Some(msg) = void_redirect(cmd) {
        return Err((2, msg));
    }

    match cmd.as_str() {
        "up" | "down" | "start" | "stop" | "restart" | "update" | "status" | "doctor"
        | "backup" | "restore" | "logs" | "usage" | "uninstall" => {
            if cmd == "doctor" && doctor_is_remote(&after) {
                ci::run_doctor(&after)
            } else {
                let host_argv: Vec<String> = std::iter::once(cmd.clone()).chain(after).collect();
                run_host(&host_argv)
            }
        }
        "deploy" => deploy::run(&after),
        "project" => project::run(&after),
        "sandbox" => sandbox::run(&after),
        "replay" => replay::run(&after),
        "fixture" => replay::run_fixture(&after),
        "ci" => ci::run(&after),
        "admin" => admin::run(&after),
        "grant" => admin::run_grant(&after),
        "init" => admin::run_init(&after),
        other => Err((2, format!("unknown command `{other}` (see `noite --help`)"))),
    }
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match run(&argv) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, msg)) => {
            if !msg.is_empty() {
                eprintln!("error: {msg}");
            }
            if code == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(code)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).into()).collect()
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("noite-cli-main-{tag}-{ns}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn help_and_version_and_unknown_commands() {
        assert!(run(&[]).is_ok());
        for arg in ["-h", "--help", "help", "-V", "--version", "version"] {
            assert!(run(&s(&[arg])).is_ok(), "{arg}");
        }
        let (code, msg) = run(&s(&["definitely-not-a-command"])).unwrap_err();
        assert_eq!(code, 2);
        assert!(msg.contains("unknown command"));
    }

    #[test]
    fn redirects_void_cli_but_not_moved_commands() {
        for c in [
            "migrate",
            "info",
            "connect",
            "db",
            "github",
            "secrets",
            "env",
            "prepare",
            "gen",
            "domain",
            "email",
            "platform",
            "cloudflare",
            "auth",
            "account",
            "build",
            "flags",
            "projects",
        ] {
            let (code, msg) = run(&s(&[c])).expect_err("must redirect");
            assert_eq!(code, 2);
            assert!(
                msg.contains("https://void.cloud/reference/cli")
                    && msg.contains(&format!("void {c}")),
                "{c}: {msg}"
            );
        }
        for c in ["init", "deploy", "project"] {
            assert!(void_redirect(c).is_none(), "{c} must not redirect");
        }
    }

    #[test]
    fn dry_runs_and_validation() {
        let dir = temp_dir("dry");
        let d = dir.to_string_lossy().into_owned();
        for ok in [
            &[
                "start",
                "--dir",
                &d,
                "--domain",
                "app.example.com",
                "--dry-run",
            ][..],
            &[
                "update",
                "--dir",
                &d,
                "--version",
                "0.3.0-beta.3",
                "--dry-run",
            ][..],
            &["up", "--dir", &d, "--dry-run"][..],
            &["down", "--dir", &d, "--dry-run"][..],
            &["--dir", &d, "up", "--dry-run"][..],
        ] {
            assert!(run(&s(ok)).is_ok(), "{ok:?}");
        }
        for bad in [
            &["start", "--dir", &d, "--domain", "x.com$(id)", "--dry-run"][..],
            &["update", "--dir", &d, "--version", "../bad", "--dry-run"][..],
            &["start", "--dir", &d, "--project", "-bad", "--dry-run"][..],
        ] {
            assert!(run(&s(bad)).is_err(), "{bad:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_flag_routing() {
        assert!(doctor_is_remote(&s(&["--project", "p1"])));
        assert!(doctor_is_remote(&s(&["--project=p1"])));
        assert!(doctor_is_remote(&s(&["--runner-url", "https://api.x"])));
        assert!(doctor_is_remote(&s(&["--runner-url=https://api.x"])));
        assert!(!doctor_is_remote(&s(&["--dir", "/opt/noite"])));
        assert!(!doctor_is_remote(&s(&["--dry-run"])));
    }
}
