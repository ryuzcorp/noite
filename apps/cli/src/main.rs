//! `noite` — Operational CLI for self-hosted Noite instances (Void CLI compatible).

mod commands;
mod compose;
mod envfile;

use std::path::PathBuf;
use std::process::ExitCode;

use commands::{
    cmd_compose, cmd_start, cmd_status, cmd_update, run_ops_script, void_redirect, GlobalOpts,
    VERSION,
};

fn next_val<'a>(argv: &'a [String], i: &mut usize, f: &str) -> Result<&'a str, (u8, String)> {
    *i += 1;
    argv.get(*i)
        .map(String::as_str)
        .ok_or_else(|| (2, format!("{f} requires a value")))
}

fn run(argv: &[String]) -> Result<(), (u8, String)> {
    let first = argv.first().map_or("-h", String::as_str);
    if matches!(first, "-h" | "--help" | "help") {
        println!("noite {VERSION} — host ops CLI (start|stop|restart|update|status|doctor|backup|restore|logs|usage|uninstall|version)\napp workflows: `void` (https://void.cloud/reference/cli)");
        return Ok(());
    }
    if matches!(first, "-V" | "--version" | "version") {
        println!(
            "noite {VERSION} ({}-{})",
            std::env::consts::ARCH,
            std::env::consts::OS
        );
        return Ok(());
    }
    let (mut opts, mut pos) = (GlobalOpts::default(), Vec::<&str>::new());
    let (mut domain, mut tenancy, mut version, mut recipient, mut identity, mut tail) =
        (None, None, None, None, None, None);
    let (mut window, mut skip_backup, mut as_json, mut follow, mut yes, mut i) =
        ("600", false, false, false, false, 0);
    while i < argv.len() {
        match argv[i].as_str() {
            "-h" | "--help" => return run(&[]),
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
            s if s.starts_with('-') => return Err((2, format!("unknown flag `{s}`"))),
            s => pos.push(s),
        }
        i += 1;
    }
    let Some(&cmd) = pos.first() else {
        return run(&[]);
    };
    if let Some(msg) = void_redirect(cmd) {
        return Err((2, msg));
    }
    let res = match cmd {
        "start" => cmd_start(&opts, domain, tenancy),
        "stop" | "restart" => cmd_compose(&opts, &[cmd]),
        "update" => cmd_update(&opts, version, skip_backup),
        "status" => cmd_status(&opts, as_json),
        "doctor" => run_ops_script(&opts, "sh", "doctor.sh", &[], &[]),
        "backup" => {
            let mut a: Vec<String> = pos.get(1).map(|d| vec![(*d).into()]).unwrap_or_default();
            if let Some(r) = recipient {
                a.extend(["--recipient".into(), r.into()]);
            }
            run_ops_script(&opts, "sh", "backup.sh", &a, &[])
        }
        "restore" => {
            let mut a = vec![pos
                .get(1)
                .copied()
                .ok_or((2, "usage: noite restore <FROM>".into()))?
                .into()];
            if let Some(id) = identity {
                a.extend(["--identity".into(), id.into()]);
            }
            run_ops_script(&opts, "sh", "restore.sh", &a, &[])
        }
        "logs" => {
            let mut sub = vec!["logs"];
            if follow {
                sub.push("-f");
            }
            if let Some(t) = tail {
                if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
                    return Err((2, format!("invalid --tail `{t}`")));
                }
                sub.extend(["--tail", t]);
            }
            if let Some(&svc) = pos.get(1) {
                sub.push(svc);
            }
            cmd_compose(&opts, &sub)
        }
        "usage" => {
            if window.is_empty() || !window.bytes().all(|b| b.is_ascii_digit()) {
                Err(format!("invalid --window `{window}`"))
            } else {
                run_ops_script(&opts, "sh", "usage.sh", &[window.into()], &[])
            }
        }
        "uninstall" => run_ops_script(
            &opts,
            "bash",
            "uninstall.sh",
            &[],
            if yes { &[("NOITE_CONFIRM", "1")] } else { &[] },
        ),
        other => Err(format!("unknown command `{other}`")),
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
    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).into()).collect()
    }

    #[test]
    fn redirects_void_cli_and_validates_dry_runs() {
        for c in [
            "deploy", "connect", "db", "project", "github", "init", "migrate",
        ] {
            let (code, msg) = run(&s(&[c])).expect_err("must redirect");
            assert_eq!(code, 2);
            assert!(msg.contains("void.cloud/reference/cli") && msg.contains(&format!("void {c}")));
        }
        let d = std::env::temp_dir().to_string_lossy().into_owned();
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
    }
}
