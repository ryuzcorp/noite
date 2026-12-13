//! `noite` — Operational CLI for self-hosted Noite instances.
//!
//! Owns host operations only (`start`, `stop`, `restart`, `update`, `status`,
//! `doctor`, `backup`, `restore`, `logs`, `usage`, `uninstall`, `version`).
//! App workflows belong to the Void CLI (`https://void.cloud/reference/cli`).

mod commands;
mod compose;
mod envfile;

use std::path::PathBuf;
use std::process::ExitCode;

use commands::{
    cmd_compose, cmd_logs, cmd_start, cmd_status, cmd_update, run_ops_script, void_redirect,
    GlobalOpts, VERSION,
};

fn print_help() {
    println!(
        "noite {VERSION} — operational CLI for self-hosted Noite instances
USAGE: noite <start|stop|restart|update|status|doctor|backup|restore|logs|usage|uninstall|version> [options]
OPTIONS: --dir <path>, --project <name>, --dry-run, -h/--help
APP WORKFLOWS: use `void` (deploy, connect, db, project, github): https://void.cloud/reference/cli"
    );
}

fn next_val<'a>(argv: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, (u8, String)> {
    *i += 1;
    argv.get(*i)
        .map(String::as_str)
        .ok_or_else(|| (2, format!("{flag} requires a value")))
}

fn run(argv: &[String]) -> Result<(), (u8, String)> {
    if argv.is_empty() || matches!(argv[0].as_str(), "-h" | "--help" | "help") {
        print_help();
        return Ok(());
    }
    if matches!(argv[0].as_str(), "-V" | "--version" | "version") {
        println!(
            "noite {VERSION} ({}-{})",
            std::env::consts::ARCH,
            std::env::consts::OS
        );
        return Ok(());
    }

    let mut opts = GlobalOpts::default();
    let mut pos: Vec<&str> = Vec::new();
    let (mut domain, mut tenancy, mut version) = (None, None, None);
    let (mut recipient, mut identity, mut tail, mut window) = (None, None, None, "600");
    let (mut skip_backup, mut as_json, mut follow, mut yes) = (false, false, false, false);

    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(());
            }
            "--dir" => opts.dir = PathBuf::from(next_val(argv, &mut i, "--dir")?),
            "--project" => opts.project = next_val(argv, &mut i, "--project")?.into(),
            "--dry-run" => opts.dry_run = true,
            "--domain" => domain = Some(next_val(argv, &mut i, "--domain")?),
            "--tenancy" => tenancy = Some(next_val(argv, &mut i, "--tenancy")?),
            "--version" => version = Some(next_val(argv, &mut i, "--version")?),
            "--skip-backup" => skip_backup = true,
            "--json" => as_json = true,
            "--recipient" => recipient = Some(next_val(argv, &mut i, "--recipient")?),
            "--identity" => identity = Some(next_val(argv, &mut i, "--identity")?),
            "-f" | "--follow" => follow = true,
            "--tail" => tail = Some(next_val(argv, &mut i, "--tail")?),
            "--window" => window = next_val(argv, &mut i, "--window")?,
            "-y" | "--yes" => yes = true,
            other if other.starts_with('-') => return Err((2, format!("unknown flag `{other}`"))),
            other => pos.push(other),
        }
        i += 1;
    }

    let Some(&cmd) = pos.first() else {
        print_help();
        return Ok(());
    };
    if let Some(msg) = void_redirect(cmd) {
        return Err((2, msg));
    }

    let res = match cmd {
        "start" => cmd_start(&opts, domain, tenancy),
        "stop" => cmd_compose(&opts, &["stop"]),
        "restart" => cmd_compose(&opts, &["restart"]),
        "update" => cmd_update(&opts, version, skip_backup),
        "status" => cmd_status(&opts, as_json),
        "doctor" => run_ops_script(&opts, "sh", ["docker/doctor.sh", "ops/doctor.sh"], &[], &[]),
        "backup" => {
            let mut a: Vec<String> = pos.get(1).map(|d| vec![(*d).into()]).unwrap_or_default();
            if let Some(r) = recipient {
                a.extend(["--recipient".into(), r.into()]);
            }
            run_ops_script(&opts, "sh", ["ops/backup.sh", "docker/backup.sh"], &a, &[])
        }
        "restore" => {
            let from = pos
                .get(1)
                .copied()
                .ok_or((2, "usage: noite restore <FROM> [--identity <key>]".into()))?;
            let mut a = vec![from.into()];
            if let Some(id) = identity {
                a.extend(["--identity".into(), id.into()]);
            }
            run_ops_script(
                &opts,
                "sh",
                ["ops/restore.sh", "docker/restore.sh"],
                &a,
                &[],
            )
        }
        "logs" => cmd_logs(&opts, pos.get(1).copied(), follow, tail),
        "usage" => {
            if window.is_empty() || !window.bytes().all(|b| b.is_ascii_digit()) {
                Err(format!("invalid --window `{window}`"))
            } else {
                run_ops_script(
                    &opts,
                    "sh",
                    ["ops/usage.sh", "docker/usage.sh"],
                    &[window.into()],
                    &[],
                )
            }
        }
        "uninstall" => run_ops_script(
            &opts,
            "bash",
            ["ops/uninstall.sh", "docker/uninstall.sh"],
            &[],
            if yes { &[("NOITE_CONFIRM", "1")] } else { &[] },
        ),
        other => Err(format!("unknown command `{other}` (run `noite --help`)")),
    };
    res.map_err(|e| (1, e))
}

fn main() -> ExitCode {
    match run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, msg)) => {
            eprintln!("error: {msg}");
            ExitCode::from(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn redirects_void_cli_commands_and_handles_dry_runs() {
        for cmd in [
            "deploy", "connect", "db", "project", "github", "init", "migrate",
        ] {
            let (code, msg) = run(&s(&[cmd])).expect_err("must redirect void command");
            assert_eq!(code, 2);
            assert!(msg.contains("void.cloud/reference/cli"));
            assert!(msg.contains(&format!("void {cmd}")));
        }

        let dir = std::env::temp_dir().to_string_lossy().into_owned();
        assert!(run(&s(&[
            "start",
            "--dir",
            &dir,
            "--domain",
            "app.example.com",
            "--dry-run"
        ]))
        .is_ok());
        assert!(run(&s(&["stop", "--dir", &dir, "--dry-run"])).is_ok());
        assert!(run(&s(&["restart", "--dir", &dir, "--dry-run"])).is_ok());
        assert!(run(&s(&[
            "update",
            "--dir",
            &dir,
            "--version",
            "0.3.0-beta.3",
            "--dry-run"
        ]))
        .is_ok());
        assert!(run(&s(&[
            "update",
            "--dir",
            &dir,
            "--version",
            "../bad",
            "--dry-run"
        ]))
        .is_err());
        assert!(run(&s(&[
            "start",
            "--dir",
            &dir,
            "--project",
            "-bad",
            "--dry-run"
        ]))
        .is_err());
    }
}
