//! `noite init`, `noite admin ...` and `noite grant ...`: the local runner
//! administration front door (ported from the former Node CLI's `farol-admin.ts`).
//!
//! Every op shells out to `noite-runner admin ...` without a shell, talking to
//! the local Unix admin socket (`NOITE_ADMIN_DIR`, default `/data/run`). On a
//! managed install (`compose.yaml` + `.env` in the resolved install dir) the
//! runner is reached through `compose exec -T noite noite-runner admin ...`
//! unless `--runner-bin` / `NOITE_RUNNER_BIN` selects a local binary.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::compose::{
    compose_argv, default_project, engine_for, is_installed, resolve_install_dir, resolve_tenancy,
};
use crate::envfile::read_env_file;

pub const DEFAULT_ADMIN_DIR: &str = "/data/run";
pub const DEFAULT_RUNNER_BIN: &str = "noite-runner";

/// The runner's closed scope vocabulary. The runner stays the final arbiter;
/// this only rejects typos before a socket round-trip.
pub const GRANT_SCOPES: &[&str] = &[
    "project:read",
    "project:preview",
    "project:replay",
    "project:deploy",
    "project:data:read",
    "project:data:write",
    "project:sandbox",
    "instance:admin",
    "instance:projects",
    "instance:limits",
    "instance:state",
    "instance:domains",
    "instance:usage",
    "instance:grants",
    "instance:audit",
    "instance:email",
];

const INIT_USAGE: &str = "noite init [--display <name>] [--admin-dir <dir>] [--runner-bin <bin>] [--dir <dir>] [--dry-run]";
const ADMIN_USAGE: &str =
    "noite admin <recover|principal create|reissue|source status|source purge-legacy> [flags]";
const GRANT_USAGE: &str = "noite grant <create|list|revoke> [flags]";

#[derive(Debug, Default, Clone)]
struct LocalFlags {
    admin_dir: String,
    runner_bin: String,
    dir: Option<PathBuf>,
    dry_run: bool,
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--") {
        if let Some((flag, value)) = arg.split_once('=') {
            return (flag, Some(value));
        }
    }
    (arg, None)
}

fn flag_value(
    args: &[String],
    i: &mut usize,
    inline: Option<&str>,
    flag: &str,
) -> Result<String, (u8, String)> {
    if let Some(value) = inline {
        return Ok(value.to_string());
    }
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| (2, format!("{flag} requires a value")))
}

fn take_local(
    args: &[String],
    i: &mut usize,
    flag: &str,
    inline: Option<&str>,
    local: &mut LocalFlags,
) -> Result<bool, (u8, String)> {
    match flag {
        "--admin-dir" => {
            local.admin_dir = flag_value(args, i, inline, "--admin-dir")?;
            Ok(true)
        }
        "--runner-bin" => {
            local.runner_bin = flag_value(args, i, inline, "--runner-bin")?;
            Ok(true)
        }
        "--dir" => {
            local.dir = Some(PathBuf::from(flag_value(args, i, inline, "--dir")?));
            Ok(true)
        }
        "--dry-run" => {
            if inline.is_some() {
                return Err((2, "--dry-run does not take a value".into()));
            }
            local.dry_run = true;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Pull the shared local-execution flags out of any position in argv.
fn extract_local(args: &[String]) -> Result<(LocalFlags, Vec<String>), (u8, String)> {
    let mut local = LocalFlags::default();
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "-h" || arg == "--help" {
            rest.push(arg.clone());
            i += 1;
            continue;
        }
        let (flag, inline) = split_flag(arg);
        if take_local(args, &mut i, flag, inline, &mut local)? {
            i += 1;
            continue;
        }
        rest.push(arg.clone());
        i += 1;
    }
    Ok((local, rest))
}

fn has_help(rest: &[String]) -> bool {
    rest.iter().any(|a| a == "-h" || a == "--help")
}

fn unexpected(rest: &[String]) -> Result<(), (u8, String)> {
    if let Some(arg) = rest.first() {
        if arg.starts_with('-') && arg != "-" {
            return Err((2, format!("unknown flag `{arg}`")));
        }
        return Err((2, format!("unexpected argument `{arg}`")));
    }
    Ok(())
}

pub fn resolve_admin_dir(flag: &str) -> String {
    if !flag.is_empty() {
        return flag.to_string();
    }
    std::env::var("NOITE_ADMIN_DIR")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_ADMIN_DIR.to_string())
}

fn configured_runner_bin(flag: &str) -> Option<String> {
    if !flag.is_empty() {
        return Some(flag.to_string());
    }
    std::env::var("NOITE_RUNNER_BIN")
        .ok()
        .filter(|v| !v.is_empty())
}

pub fn parse_scope_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn check_scopes(scopes: &[String]) -> Result<(), (u8, String)> {
    let all = GRANT_SCOPES.join(", ");
    if scopes.is_empty() {
        return Err((
            2,
            format!("at least one --scope is required (one of: {all})"),
        ));
    }
    for scope in scopes {
        if !GRANT_SCOPES.contains(&scope.as_str()) {
            return Err((2, format!("unknown scope `{scope}` (one of: {all})")));
        }
    }
    Ok(())
}

fn init_op_args(display: &str) -> Vec<String> {
    let mut args = vec!["init".to_string()];
    if !display.is_empty() {
        args.push("--display".into());
        args.push(display.into());
    }
    args
}

fn principal_create_op_args(display: &str, kind: &str) -> Result<Vec<String>, (u8, String)> {
    if !kind.is_empty() && !["operator", "ci", "agent", "service"].contains(&kind) {
        return Err((2, "--kind is one of operator|ci|agent|service".into()));
    }
    let mut args = vec!["principal".to_string(), "create".to_string()];
    if !kind.is_empty() {
        args.push("--kind".into());
        args.push(kind.into());
    }
    if !display.is_empty() {
        args.push("--display".into());
        args.push(display.into());
    }
    Ok(args)
}

fn recover_op_args(display: &str, principal: &str) -> Vec<String> {
    let mut args = vec!["recover".to_string()];
    if !principal.is_empty() {
        args.push("--principal".into());
        args.push(principal.into());
    }
    if !display.is_empty() {
        args.push("--display".into());
        args.push(display.into());
    }
    args
}

fn reissue_op_args() -> Vec<String> {
    vec!["reissue".into()]
}

fn source_op_args(sub: &str) -> Result<Vec<String>, (u8, String)> {
    match sub {
        "status" | "purge-legacy" => Ok(vec!["source".into(), sub.into()]),
        _ => Err((
            2,
            format!("unknown source subcommand `{sub}` (usage: source <status|purge-legacy>)"),
        )),
    }
}

fn grant_create_op_args(
    instance: bool,
    label: &str,
    principal: &str,
    project: &str,
    scope: &str,
    target: &str,
    ttl_secs: &str,
) -> Result<Vec<String>, (u8, String)> {
    if principal.is_empty() {
        return Err((2, "grant create needs --principal".into()));
    }
    let scopes = parse_scope_list(scope);
    check_scopes(&scopes)?;
    let has_project = !project.is_empty();
    if instance && has_project {
        return Err((2, "--instance and --project are mutually exclusive".into()));
    }
    if !has_project && !target.is_empty() {
        return Err((2, "--target needs --project".into()));
    }
    if !instance && !has_project {
        return Err((2, "grant create needs --instance or --project <id>".into()));
    }
    let ttl = if ttl_secs.is_empty() {
        None
    } else {
        let parsed = ttl_secs
            .trim()
            .parse::<u64>()
            .map_err(|_| (2, "--ttl-secs must be positive".into()))?;
        if parsed == 0 {
            return Err((2, "--ttl-secs must be positive".into()));
        }
        Some(parsed)
    };
    let mut args = vec![
        "grant".to_string(),
        "create".to_string(),
        "--principal".into(),
        principal.into(),
    ];
    for scope in scopes {
        args.push("--scope".into());
        args.push(scope);
    }
    if instance {
        args.push("--instance".into());
    }
    if has_project {
        args.push("--project".into());
        args.push(project.into());
    }
    if !target.is_empty() {
        args.push("--target".into());
        args.push(target.into());
    }
    if let Some(ttl) = ttl {
        args.push("--ttl-secs".into());
        args.push(ttl.to_string());
    }
    if !label.is_empty() {
        args.push("--label".into());
        args.push(label.into());
    }
    Ok(args)
}

fn grant_list_op_args(principal: &str) -> Vec<String> {
    let mut args = vec!["grant".to_string(), "list".to_string()];
    if !principal.is_empty() {
        args.push("--principal".into());
        args.push(principal.into());
    }
    args
}

fn grant_revoke_op_args(id: &str) -> Result<Vec<String>, (u8, String)> {
    if id.is_empty() {
        return Err((2, "grant revoke needs a grant id".into()));
    }
    Ok(vec!["grant".into(), "revoke".into(), id.into()])
}

fn finish_admin_output(output: std::process::Output, label: &str) -> Result<(), (u8, String)> {
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let trimmed = stdout.trim();
        if !trimmed.is_empty() {
            println!("{trimmed}");
        }
        return Ok(());
    }
    let code = output.status.code().unwrap_or(1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let trimmed = stderr.trim();
    let message = if trimmed.is_empty() {
        format!("{label} admin failed (exit {code})")
    } else {
        trimmed.to_string()
    };
    Err((1, message))
}

fn exec_admin(local: &LocalFlags, op_args: &[String]) -> Result<(), (u8, String)> {
    let admin_dir = resolve_admin_dir(&local.admin_dir);
    let configured_bin = configured_runner_bin(&local.runner_bin);
    let install_dir = resolve_install_dir(local.dir.clone());

    if configured_bin.is_none() && is_installed(&install_dir) {
        let env_map = read_env_file(&install_dir.join(".env")).map_err(|e| (1, e))?;
        let tenancy = resolve_tenancy(None, &env_map).map_err(|e| (1, e))?;
        let project = default_project();
        let mut sub = vec![
            "exec".to_string(),
            "-T".to_string(),
            "-e".to_string(),
            format!("NOITE_ADMIN_DIR={admin_dir}"),
            "noite".to_string(),
            "noite-runner".to_string(),
            "admin".to_string(),
        ];
        sub.extend(op_args.iter().cloned());
        let sub_refs: Vec<&str> = sub.iter().map(String::as_str).collect();
        let argv = compose_argv(&install_dir, &project, tenancy, &sub_refs).map_err(|e| (1, e))?;
        let engine = engine_for(local.dry_run).map_err(|e| (1, e))?;
        if local.dry_run {
            println!(
                "[dry-run] (cd {}) {} {}",
                install_dir.display(),
                engine.bin(),
                argv.join(" ")
            );
            return Ok(());
        }
        let output = Command::new(engine.bin())
            .current_dir(&install_dir)
            .args(&argv)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| (1, format!("failed to run {}: {e}", engine.bin())))?;
        return finish_admin_output(output, "noite-runner");
    }

    let runner_bin = configured_bin.unwrap_or_else(|| DEFAULT_RUNNER_BIN.to_string());
    if local.dry_run {
        println!(
            "[dry-run] NOITE_ADMIN_DIR={} {} admin {}",
            admin_dir,
            runner_bin,
            op_args.join(" ")
        );
        return Ok(());
    }
    let output = Command::new(&runner_bin)
        .env("NOITE_ADMIN_DIR", &admin_dir)
        .arg("admin")
        .args(op_args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| (1, format!("failed to run {runner_bin}: {e}")))?;
    finish_admin_output(output, &runner_bin)
}

/// `noite admin <recover|principal create|reissue>`.
pub fn run(args: &[String]) -> Result<(), (u8, String)> {
    let (local, rest) = extract_local(args)?;
    if has_help(&rest) {
        println!("{ADMIN_USAGE}");
        return Ok(());
    }
    let Some(sub) = rest.first() else {
        return Err((2, format!("usage: {ADMIN_USAGE}")));
    };
    if sub.starts_with('-') {
        return Err((2, format!("unknown flag `{sub}`")));
    }
    let tail = &rest[1..];
    match sub.as_str() {
        "recover" => {
            let (display, principal) = parse_recover(tail)?;
            exec_admin(&local, &recover_op_args(&display, &principal))
        }
        "principal" => {
            let Some(create) = tail.first() else {
                return Err((
                    2,
                    "usage: noite admin principal create [--kind <kind>] [--display <name>]".into(),
                ));
            };
            if create.starts_with('-') {
                return Err((2, format!("unknown flag `{create}`")));
            }
            if create != "create" {
                return Err((
                    2,
                    format!("unknown principal subcommand `{create}` (usage: principal create)"),
                ));
            }
            let (display, kind) = parse_principal_create(&tail[1..])?;
            exec_admin(&local, &principal_create_op_args(&display, &kind)?)
        }
        "reissue" => {
            unexpected(tail)?;
            exec_admin(&local, &reissue_op_args())
        }
        "source" => {
            let Some(sub) = tail.first() else {
                return Err((2, "usage: noite admin source <status|purge-legacy>".into()));
            };
            if sub.starts_with('-') {
                return Err((2, format!("unknown flag `{sub}`")));
            }
            if tail.len() > 1 {
                return Err((2, format!("unexpected argument `{}`", tail[1])));
            }
            exec_admin(&local, &source_op_args(sub)?)
        }
        other => Err((
            2,
            format!("unknown admin subcommand `{other}` (usage: {ADMIN_USAGE})"),
        )),
    }
}

fn parse_recover(args: &[String]) -> Result<(String, String), (u8, String)> {
    let (mut display, mut principal) = (String::new(), String::new());
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        match flag {
            "--principal" => {
                principal = flag_value(args, &mut i, inline, "--principal")?;
            }
            "--display" => {
                display = flag_value(args, &mut i, inline, "--display")?;
            }
            _ if arg.starts_with('-') && arg != "-" => {
                return Err((2, format!("unknown flag `{arg}`")));
            }
            _ => return Err((2, format!("unexpected argument `{arg}`"))),
        }
        i += 1;
    }
    Ok((display, principal))
}

fn parse_principal_create(args: &[String]) -> Result<(String, String), (u8, String)> {
    let (mut display, mut kind) = (String::new(), String::new());
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        match flag {
            "--kind" => {
                kind = flag_value(args, &mut i, inline, "--kind")?;
            }
            "--display" => {
                display = flag_value(args, &mut i, inline, "--display")?;
            }
            _ if arg.starts_with('-') && arg != "-" => {
                return Err((2, format!("unknown flag `{arg}`")));
            }
            _ => return Err((2, format!("unexpected argument `{arg}`"))),
        }
        i += 1;
    }
    Ok((display, kind))
}

/// `noite grant <create|list|revoke>`.
pub fn run_grant(args: &[String]) -> Result<(), (u8, String)> {
    let (local, rest) = extract_local(args)?;
    if has_help(&rest) {
        println!("{GRANT_USAGE}");
        return Ok(());
    }
    let Some(sub) = rest.first() else {
        return Err((2, format!("usage: {GRANT_USAGE}")));
    };
    if sub.starts_with('-') {
        return Err((2, format!("unknown flag `{sub}`")));
    }
    let tail = &rest[1..];
    match sub.as_str() {
        "create" => {
            let mut instance = false;
            let mut label = String::new();
            let mut principal = String::new();
            let mut project = String::new();
            let mut scopes: Vec<String> = Vec::new();
            let mut target = String::new();
            let mut ttl_secs = String::new();
            let mut i = 0;
            while i < tail.len() {
                let arg = &tail[i];
                let (flag, inline) = split_flag(arg);
                match flag {
                    "--instance" => {
                        if inline.is_some() {
                            return Err((2, "--instance does not take a value".into()));
                        }
                        instance = true;
                    }
                    "--label" => {
                        label = flag_value(tail, &mut i, inline, "--label")?;
                    }
                    "--principal" => {
                        principal = flag_value(tail, &mut i, inline, "--principal")?;
                    }
                    "--project" => {
                        project = flag_value(tail, &mut i, inline, "--project")?;
                    }
                    "--scope" => {
                        scopes.push(flag_value(tail, &mut i, inline, "--scope")?);
                    }
                    "--target" => {
                        target = flag_value(tail, &mut i, inline, "--target")?;
                    }
                    "--ttl-secs" => {
                        ttl_secs = flag_value(tail, &mut i, inline, "--ttl-secs")?;
                    }
                    _ if arg.starts_with('-') && arg != "-" => {
                        return Err((2, format!("unknown flag `{arg}`")));
                    }
                    _ => return Err((2, format!("unexpected argument `{arg}`"))),
                }
                i += 1;
            }
            let scope = scopes.join(",");
            let op_args = grant_create_op_args(
                instance, &label, &principal, &project, &scope, &target, &ttl_secs,
            )?;
            exec_admin(&local, &op_args)
        }
        "list" => {
            let mut principal = String::new();
            let mut i = 0;
            while i < tail.len() {
                let arg = &tail[i];
                let (flag, inline) = split_flag(arg);
                match flag {
                    "--principal" => {
                        principal = flag_value(tail, &mut i, inline, "--principal")?;
                    }
                    _ if arg.starts_with('-') && arg != "-" => {
                        return Err((2, format!("unknown flag `{arg}`")));
                    }
                    _ => return Err((2, format!("unexpected argument `{arg}`"))),
                }
                i += 1;
            }
            exec_admin(&local, &grant_list_op_args(&principal))
        }
        "revoke" => {
            let mut id = String::new();
            let mut positionals = Vec::new();
            for arg in tail {
                if arg.starts_with('-') && arg != "-" {
                    return Err((2, format!("unknown flag `{arg}`")));
                }
                positionals.push(arg.clone());
            }
            if let Some(first) = positionals.first() {
                id = first.clone();
            }
            if positionals.len() > 1 {
                return Err((2, format!("unexpected argument `{}`", positionals[1])));
            }
            let op_args = grant_revoke_op_args(&id)?;
            exec_admin(&local, &op_args)
        }
        other => Err((
            2,
            format!("unknown grant subcommand `{other}` (usage: {GRANT_USAGE})"),
        )),
    }
}

/// `noite init [--display <name>]`: bootstrap the instance over the admin socket.
pub fn run_init(args: &[String]) -> Result<(), (u8, String)> {
    let (local, rest) = extract_local(args)?;
    if has_help(&rest) {
        println!("{INIT_USAGE}");
        return Ok(());
    }
    let mut display = String::new();
    let mut i = 0;
    while i < rest.len() {
        let arg = &rest[i];
        let (flag, inline) = split_flag(arg);
        match flag {
            "--display" => {
                display = flag_value(&rest, &mut i, inline, "--display")?;
            }
            _ if arg.starts_with('-') && arg != "-" => {
                return Err((2, format!("unknown flag `{arg}`")));
            }
            _ => return Err((2, format!("unexpected argument `{arg}`"))),
        }
        i += 1;
    }
    exec_admin(&local, &init_op_args(&display))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).into()).collect()
    }

    #[test]
    fn admin_op_args_match_node_cli() {
        assert_eq!(init_op_args(""), v(&["init"]));
        assert_eq!(init_op_args("ops"), v(&["init", "--display", "ops"]));

        assert_eq!(
            principal_create_op_args("", "").unwrap(),
            v(&["principal", "create"])
        );
        assert_eq!(
            principal_create_op_args("bot", "agent").unwrap(),
            v(&["principal", "create", "--kind", "agent", "--display", "bot"])
        );
        assert_eq!(
            principal_create_op_args("outer", "service").unwrap(),
            v(&[
                "principal",
                "create",
                "--kind",
                "service",
                "--display",
                "outer"
            ])
        );
        let (code, msg) = principal_create_op_args("", "root").unwrap_err();
        assert_eq!(code, 2);
        assert_eq!(msg, "--kind is one of operator|ci|agent|service");

        assert_eq!(recover_op_args("", ""), v(&["recover"]));
        assert_eq!(
            recover_op_args("ops", "p1"),
            v(&["recover", "--principal", "p1", "--display", "ops"])
        );
        assert_eq!(reissue_op_args(), v(&["reissue"]));

        assert_eq!(source_op_args("status").unwrap(), v(&["source", "status"]));
        assert_eq!(
            source_op_args("purge-legacy").unwrap(),
            v(&["source", "purge-legacy"])
        );
        let (code, _) = source_op_args("wipe").unwrap_err();
        assert_eq!(code, 2);
    }

    #[test]
    fn grant_op_args_match_node_cli() {
        assert_eq!(
            parse_scope_list("project:read, project:deploy ,,"),
            v(&["project:read", "project:deploy"])
        );

        assert_eq!(
            grant_create_op_args(true, "", "p1", "", "instance:admin", "", "").unwrap(),
            v(&[
                "grant",
                "create",
                "--principal",
                "p1",
                "--scope",
                "instance:admin",
                "--instance"
            ])
        );
        assert_eq!(
            grant_create_op_args(
                true,
                "outer",
                "svc",
                "",
                "instance:projects,instance:limits,instance:state,instance:domains,instance:usage,instance:grants,instance:audit",
                "",
                ""
            )
            .unwrap(),
            v(&[
                "grant",
                "create",
                "--principal",
                "svc",
                "--scope",
                "instance:projects",
                "--scope",
                "instance:limits",
                "--scope",
                "instance:state",
                "--scope",
                "instance:domains",
                "--scope",
                "instance:usage",
                "--scope",
                "instance:grants",
                "--scope",
                "instance:audit",
                "--instance",
                "--label",
                "outer"
            ])
        );
        assert_eq!(
            grant_create_op_args(
                false,
                "ci",
                "p1",
                "proj",
                "project:read,project:preview",
                "t1",
                "3600"
            )
            .unwrap(),
            v(&[
                "grant",
                "create",
                "--principal",
                "p1",
                "--scope",
                "project:read",
                "--scope",
                "project:preview",
                "--project",
                "proj",
                "--target",
                "t1",
                "--ttl-secs",
                "3600",
                "--label",
                "ci"
            ])
        );

        for (args, message) in [
            (
                (true, "", "", "", "project:read", "", ""),
                "grant create needs --principal",
            ),
            (
                (false, "", "p1", "proj", "", "", ""),
                "at least one --scope is required",
            ),
            (
                (false, "", "p1", "proj", "bogus", "", ""),
                "unknown scope `bogus`",
            ),
            (
                (false, "", "p1", "proj", "project:read,bogus", "", ""),
                "unknown scope `bogus`",
            ),
            (
                (false, "", "p1", "", "project:read", "t1", ""),
                "--target needs --project",
            ),
            (
                (false, "", "p1", "proj", "project:read", "", "0"),
                "--ttl-secs must be positive",
            ),
            (
                (false, "", "p1", "proj", "project:read", "", "soon"),
                "--ttl-secs must be positive",
            ),
            (
                (false, "", "p1", "", "project:read", "", ""),
                "grant create needs --instance or --project <id>",
            ),
            (
                (true, "", "p1", "proj", "project:read", "", ""),
                "--instance and --project are mutually exclusive",
            ),
            (
                (true, "", "p1", "", "project:read", "t1", ""),
                "--target needs --project",
            ),
        ] {
            let (instance, label, principal, project, scope, target, ttl) = args;
            let (code, msg) =
                grant_create_op_args(instance, label, principal, project, scope, target, ttl)
                    .unwrap_err();
            assert_eq!(code, 2);
            assert!(msg.contains(message), "{msg}");
        }

        assert_eq!(grant_list_op_args(""), v(&["grant", "list"]));
        assert_eq!(
            grant_list_op_args("p1"),
            v(&["grant", "list", "--principal", "p1"])
        );
        assert_eq!(
            grant_revoke_op_args("g1").unwrap(),
            v(&["grant", "revoke", "g1"])
        );
        assert_eq!(
            grant_revoke_op_args("").unwrap_err().1,
            "grant revoke needs a grant id"
        );
    }

    #[test]
    fn local_flags_are_extracted_from_anywhere() {
        let args = v(&[
            "--admin-dir",
            "/tmp/run",
            "recover",
            "--principal",
            "p1",
            "--dry-run",
            "--runner-bin",
            "/opt/noite-runner",
            "--dir=/tmp/noite",
            "--display=ops",
        ]);
        let (local, rest) = extract_local(&args).unwrap();
        assert_eq!(local.admin_dir, "/tmp/run");
        assert_eq!(local.runner_bin, "/opt/noite-runner");
        assert_eq!(local.dir, Some(PathBuf::from("/tmp/noite")));
        assert!(local.dry_run);
        assert_eq!(rest, v(&["recover", "--principal", "p1", "--display=ops"]));
    }

    #[test]
    fn resolve_admin_dir_prefers_flag() {
        assert_eq!(resolve_admin_dir("/tmp/run"), "/tmp/run");
    }
}
