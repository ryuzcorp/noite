//! Host operational command handlers for the `noite` CLI.
//!
//! Install directory resolution is explicit `--dir`, then `NOITE_DIR`, then
//! `/opt/noite`; `--project` overrides the Compose project (default `PROJECT`
//! env or `noite`). `--dry-run` validates and prints planned commands without
//! writing or spawning side effects.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::compose::{
    self, compose_argv, compose_dir, default_project, engine_for, is_installed,
    resolve_install_dir, resolve_tenancy, validate_project_name, validate_version_tag, Engine,
    Tenancy,
};
use crate::envfile::{read_env_file, upsert_env_file, validate_domain};
use crate::installer::{self, RootOutcome};

pub const VERSION: &str = match option_env!("NOITE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// App-workflow commands owned by the stock Void CLI
/// (`https://void.cloud/reference/cli`). `init`, `deploy` and `project` moved
/// into this CLI.
pub const VOID_CLI_COMMANDS: &[&str] = &[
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
];

#[derive(Debug, Clone)]
pub struct GlobalOpts {
    pub dir: PathBuf,
    pub project: String,
    pub dry_run: bool,
}

pub fn void_redirect(cmd: &str) -> Option<String> {
    VOID_CLI_COMMANDS.contains(&cmd).then(|| {
        format!(
            "`noite` owns host and API operations; use `void {cmd}`: https://void.cloud/reference/cli"
        )
    })
}

pub fn print_help() {
    println!(
        "noite {VERSION} — Noite host and API CLI

Host operations:
  noite up [--domain <domain>] [--tenancy <single|multi|hosted>] [--version <tag>|--pre] [--yes] [--dir <dir>] [--project <name>] [--dry-run]
  noite down
  noite start [--domain <domain>] [--tenancy <mode>]
  noite stop | restart
  noite update [--version <tag>|--pre] [--yes] [--skip-backup] [--dir <dir>] [--project <name>] [--dry-run]
  noite status [--json]
  noite doctor                      install health checks (ops/doctor.sh)
  noite backup [DEST] [--recipient <key>]
  noite restore <FROM> [--identity <file>]
  noite logs [-f] [--tail <n>] [service]
  noite usage [--window <seconds>]
  noite uninstall [--yes]
  noite version

API / CI:
  noite deploy ...                  deploy a prebuilt dist over Git smart-HTTP
  noite project <subcommand> ...    runner /api/v1 project commands
  noite sandbox <subcommand> ...    sandbox workspace commands
  noite replay <run|status|diff|display> ...
  noite fixture dump-schema ...
  noite ci <run|watch|logs|rerun|migrate> ...
  noite doctor --project <id> [--runner-url <url>]   cutover preflight
  noite init [--display <name>]     bootstrap the instance over the local admin socket
  noite admin <recover|principal create|reissue> ...
  noite grant <create|list|revoke> ...

Host flags: --dir <dir> (default NOITE_DIR or /opt/noite), --project <name>, --dry-run.

Void app workflows (connect, db, github, secrets, env, domains, email, platform,
Cloudflare, auth, account, build, flags) belong to the stock `void` CLI:
https://void.cloud/reference/cli"
    );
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

#[derive(Default)]
struct GlobalFlags {
    dir: Option<PathBuf>,
    project: Option<String>,
    dry_run: bool,
}

fn take_global(
    args: &[String],
    i: &mut usize,
    flag: &str,
    inline: Option<&str>,
    globals: &mut GlobalFlags,
) -> Result<bool, (u8, String)> {
    match flag {
        "--dir" => {
            globals.dir = Some(PathBuf::from(flag_value(args, i, inline, "--dir")?));
            Ok(true)
        }
        "--project" => {
            globals.project = Some(flag_value(args, i, inline, "--project")?);
            Ok(true)
        }
        "--dry-run" => {
            if inline.is_some() {
                return Err((2, "--dry-run does not take a value".into()));
            }
            globals.dry_run = true;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn into_opts(globals: GlobalFlags) -> GlobalOpts {
    GlobalOpts {
        dir: resolve_install_dir(globals.dir),
        project: globals.project.unwrap_or_else(default_project),
        dry_run: globals.dry_run,
    }
}

fn usage_unexpected(arg: &str) -> (u8, String) {
    if arg.starts_with('-') && arg != "-" {
        (2, format!("unknown flag `{arg}`"))
    } else {
        (2, format!("unexpected argument `{arg}`"))
    }
}

fn bad(flag: &str) -> (u8, String) {
    (2, format!("{flag} does not take a value"))
}

fn no_value_flag(inline: Option<&str>, flag: &str) -> Result<(), (u8, String)> {
    if inline.is_some() {
        Err(bad(flag))
    } else {
        Ok(())
    }
}

fn exec_checked(
    bin: &str,
    dir: &Path,
    args: &[String],
    env: &[(&str, &str)],
    dry_run: bool,
) -> Result<(), String> {
    if dry_run {
        println!("[dry-run] (cd {}) {bin} {}", dir.display(), args.join(" "));
        return Ok(());
    }
    let status = Command::new(bin)
        .current_dir(dir)
        .args(args)
        .envs(env.iter().copied())
        .status()
        .map_err(|e| format!("failed to run {bin}: {e}"))?;
    status
        .success()
        .then_some(())
        .ok_or_else(|| format!("{bin} exited with {status}"))
}

fn run_compose(opts: &GlobalOpts, tenancy: Tenancy, sub: &[&str]) -> Result<(), String> {
    let args = compose_argv(&opts.dir, &opts.project, tenancy, sub)?;
    exec_checked(
        engine_for(opts.dry_run)?.bin(),
        &opts.dir,
        &args,
        &[],
        opts.dry_run,
    )
}

pub fn run_ops_script(
    opts: &GlobalOpts,
    shell: &str,
    name: &str,
    args: &[String],
    extra_env: &[(&str, &str)],
) -> Result<(), String> {
    let mut script = ["ops", "docker"]
        .iter()
        .map(|d| opts.dir.join(d).join(name))
        .find(|p| p.exists());
    if script.is_none() {
        installer::ensure_ops_scripts(&opts.dir, opts.dry_run)?;
        let candidate = opts.dir.join("ops").join(name);
        if candidate.exists() || opts.dry_run {
            script = Some(candidate);
        }
    }
    let script = script.ok_or_else(|| format!("script not found (ops/{name} or docker/{name})"))?;
    let mut full = vec![script.to_string_lossy().into_owned()];
    full.extend_from_slice(args);
    let dir_string = opts.dir.to_string_lossy().into_owned();
    let mut env: Vec<(&str, &str)> = vec![
        ("PROJECT", opts.project.as_str()),
        ("NOITE_DIR", dir_string.as_str()),
    ];
    env.extend_from_slice(extra_env);
    exec_checked(shell, &opts.dir, &full, &env, opts.dry_run)
}

fn apply_start_updates(
    opts: &GlobalOpts,
    domain: Option<&str>,
    tenancy_flag: Option<&str>,
) -> Result<Tenancy, String> {
    validate_project_name(&opts.project)?;
    let env_path = opts.dir.join(".env");
    let mut env_map = read_env_file(&env_path)?;
    let mut updates: Vec<(&str, String)> = Vec::new();
    if let Some(d) = domain {
        let clean = validate_domain(d)?;
        updates.push(("BASE_DOMAIN", clean.clone()));
        env_map.insert("BASE_DOMAIN".into(), clean);
    } else if !env_map.contains_key("BASE_DOMAIN") {
        updates.push(("BASE_DOMAIN", "localhost".into()));
        env_map.insert("BASE_DOMAIN".into(), "localhost".into());
    }
    let tenancy = resolve_tenancy(tenancy_flag, &env_map)?;
    if tenancy_flag.is_some() {
        updates.push(("NOITE_TENANCY", tenancy.as_str().into()));
    }
    if !updates.is_empty() && !opts.dry_run {
        let pairs: Vec<(&str, &str)> = updates.iter().map(|(k, v)| (*k, v.as_str())).collect();
        upsert_env_file(&env_path, &pairs)?;
    }
    Ok(tenancy)
}

pub fn cmd_compose(opts: &GlobalOpts, sub: &[&str]) -> Result<(), String> {
    let env_map = read_env_file(&opts.dir.join(".env"))?;
    run_compose(opts, resolve_tenancy(None, &env_map)?, sub)
}

fn backup_recipient_set(dir: &Path) -> bool {
    if std::env::var("NOITE_BACKUP_RECIPIENT")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
    {
        return true;
    }
    read_env_file(&dir.join(".env"))
        .ok()
        .and_then(|m| m.get("NOITE_BACKUP_RECIPIENT").cloned())
        .is_some_and(|v| !v.trim().is_empty())
}

fn install_overrides(
    dir: &Path,
    project: &str,
    version: Option<&str>,
    pre: bool,
    domain: Option<&str>,
) -> Result<Vec<(String, String)>, (u8, String)> {
    let mut overrides = installer::resolve_installer_env(version, pre).map_err(|e| (1, e))?;
    overrides.push(("NOITE_DIR".into(), dir.to_string_lossy().into_owned()));
    overrides.push(("PROJECT".into(), project.to_string()));
    overrides.push(("COMPOSE_PROJECT_NAME".into(), project.to_string()));
    if let Some(domain) = domain {
        overrides.push(("NOITE_DOMAIN".into(), domain.to_string()));
    }
    Ok(overrides)
}

fn cmd_up(original: &[String], args: &[String]) -> Result<(), (u8, String)> {
    let mut globals = GlobalFlags::default();
    let (mut domain, mut tenancy, mut version, mut pre, mut yes) = (None, None, None, false, false);
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        if take_global(args, &mut i, flag, inline, &mut globals)? {
            i += 1;
            continue;
        }
        match flag {
            "--domain" => domain = Some(flag_value(args, &mut i, inline, "--domain")?),
            "--tenancy" => tenancy = Some(flag_value(args, &mut i, inline, "--tenancy")?),
            "--version" => version = Some(flag_value(args, &mut i, inline, "--version")?),
            "--pre" => {
                no_value_flag(inline, "--pre")?;
                pre = true;
            }
            "-y" | "--yes" => {
                no_value_flag(inline, flag)?;
                yes = true;
            }
            _ => return Err(usage_unexpected(arg)),
        }
        i += 1;
    }
    let opts = into_opts(globals);
    validate_project_name(&opts.project).map_err(|e| (1, e))?;
    let clean_domain = match domain.as_deref() {
        Some(d) => Some(validate_domain(d).map_err(|e| (1, e))?),
        None => None,
    };
    let tenancy_input = match tenancy.as_deref() {
        Some(mode) => Some(mode.to_string()),
        None => std::env::var("NOITE_TENANCY")
            .ok()
            .filter(|v| !v.trim().is_empty()),
    };
    let clean_tenancy = match tenancy_input.as_deref() {
        Some(mode) => Some(resolve_tenancy(Some(mode), &BTreeMap::new()).map_err(|e| (1, e))?),
        None => None,
    };
    if let Some(v) = version.as_deref() {
        validate_version_tag(v).map_err(|e| (1, e))?;
    }

    if is_installed(&opts.dir) {
        installer::ensure_ops_scripts(&opts.dir, opts.dry_run).map_err(|e| (1, e))?;
        let tenancy = apply_start_updates(
            &opts,
            clean_domain.as_deref(),
            clean_tenancy.map(Tenancy::as_str),
        )
        .map_err(|e| (1, e))?;
        run_compose(
            &opts,
            tenancy,
            &[
                "up",
                "-d",
                "--wait",
                "--remove-orphans",
                "--wait-timeout",
                "600",
            ],
        )
        .map_err(|e| (1, e))?;
        if !opts.dry_run {
            println!(
                "noite: started (project={}, tenancy={})",
                opts.project,
                tenancy.as_str()
            );
        }
        return Ok(());
    }

    let overrides = install_overrides(
        &opts.dir,
        &opts.project,
        version.as_deref(),
        pre,
        clean_domain.as_deref(),
    )?;
    if opts.dry_run {
        installer::print_dry_run_installer(&opts.dir, &overrides, yes);
        return Ok(());
    }
    if std::env::consts::OS != "linux" {
        return Err((1, "Noite installs on Linux only".into()));
    }
    if installer::ensure_root(&opts.dir, &overrides, original)? == RootOutcome::Replaced {
        return Ok(());
    }
    installer::run_embedded_installer(&opts.dir, &overrides, yes)?;
    installer::ensure_ops_scripts(&opts.dir, false).map_err(|e| (1, e))?;
    let mut tenancy_out = clean_tenancy;
    if let Some(tenancy) = clean_tenancy {
        let env_path = opts.dir.join(".env");
        upsert_env_file(&env_path, &[("NOITE_TENANCY", tenancy.as_str())]).map_err(|e| (1, e))?;
        run_compose(
            &opts,
            tenancy,
            &[
                "up",
                "-d",
                "--wait",
                "--remove-orphans",
                "--wait-timeout",
                "600",
            ],
        )
        .map_err(|e| (1, e))?;
    }
    if tenancy_out.is_none() {
        let env_map = read_env_file(&opts.dir.join(".env")).map_err(|e| (1, e))?;
        tenancy_out = Some(resolve_tenancy(None, &env_map).map_err(|e| (1, e))?);
    }
    let tenancy = tenancy_out.unwrap_or(Tenancy::Single);
    if !opts.dry_run {
        println!(
            "noite: started (project={}, tenancy={})",
            opts.project,
            tenancy.as_str()
        );
    }
    Ok(())
}

fn cmd_update(original: &[String], args: &[String]) -> Result<(), (u8, String)> {
    let mut globals = GlobalFlags::default();
    let (mut version, mut pre, mut yes, mut skip_backup) = (None, false, false, false);
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        if take_global(args, &mut i, flag, inline, &mut globals)? {
            i += 1;
            continue;
        }
        match flag {
            "--version" => version = Some(flag_value(args, &mut i, inline, "--version")?),
            "--pre" => {
                no_value_flag(inline, "--pre")?;
                pre = true;
            }
            "-y" | "--yes" => {
                no_value_flag(inline, flag)?;
                yes = true;
            }
            "--skip-backup" => {
                no_value_flag(inline, "--skip-backup")?;
                skip_backup = true;
            }
            _ => return Err(usage_unexpected(arg)),
        }
        i += 1;
    }
    let opts = into_opts(globals);
    validate_project_name(&opts.project).map_err(|e| (1, e))?;
    if let Some(v) = version.as_deref() {
        validate_version_tag(v).map_err(|e| (1, e))?;
    }
    let overrides = install_overrides(&opts.dir, &opts.project, version.as_deref(), pre, None)?;

    if !opts.dry_run {
        if std::env::consts::OS != "linux" {
            return Err((1, "Noite installs on Linux only".into()));
        }
        if installer::ensure_root(&opts.dir, &overrides, original)? == RootOutcome::Replaced {
            return Ok(());
        }
    }

    let backup = !skip_backup && backup_recipient_set(&opts.dir);
    if opts.dry_run {
        if backup {
            run_ops_script(&opts, "sh", "backup.sh", &[], &[]).map_err(|e| (1, e))?;
        }
        installer::print_dry_run_installer(&opts.dir, &overrides, yes);
        return Ok(());
    }
    if backup {
        run_ops_script(&opts, "sh", "backup.sh", &[], &[]).map_err(|e| (1, e))?;
    }
    installer::run_embedded_installer(&opts.dir, &overrides, yes)?;
    installer::ensure_ops_scripts(&opts.dir, false).map_err(|e| (1, e))?;
    run_ops_script(&opts, "sh", "doctor.sh", &[], &[]).map_err(|e| (1, e))?;
    println!("noite: update complete (project={})", opts.project);
    Ok(())
}

fn cmd_down(args: &[String]) -> Result<(), (u8, String)> {
    let mut globals = GlobalFlags::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        if take_global(args, &mut i, flag, inline, &mut globals)? {
            i += 1;
            continue;
        }
        return Err(usage_unexpected(arg));
    }
    let opts = into_opts(globals);
    validate_project_name(&opts.project).map_err(|e| (1, e))?;
    cmd_compose(&opts, &["down", "--remove-orphans"]).map_err(|e| (1, e))
}

fn cmd_stop_restart(cmd: &str, args: &[String]) -> Result<(), (u8, String)> {
    let mut globals = GlobalFlags::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        if take_global(args, &mut i, flag, inline, &mut globals)? {
            i += 1;
            continue;
        }
        return Err(usage_unexpected(arg));
    }
    let opts = into_opts(globals);
    validate_project_name(&opts.project).map_err(|e| (1, e))?;
    cmd_compose(&opts, &[cmd]).map_err(|e| (1, e))
}

fn cmd_start(args: &[String]) -> Result<(), (u8, String)> {
    let mut globals = GlobalFlags::default();
    let (mut domain, mut tenancy) = (None, None);
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        if take_global(args, &mut i, flag, inline, &mut globals)? {
            i += 1;
            continue;
        }
        match flag {
            "--domain" => domain = Some(flag_value(args, &mut i, inline, "--domain")?),
            "--tenancy" => tenancy = Some(flag_value(args, &mut i, inline, "--tenancy")?),
            _ => return Err(usage_unexpected(arg)),
        }
        i += 1;
    }
    let opts = into_opts(globals);
    let tenancy =
        apply_start_updates(&opts, domain.as_deref(), tenancy.as_deref()).map_err(|e| (1, e))?;
    run_compose(&opts, tenancy, &["up", "-d"]).map_err(|e| (1, e))?;
    if !opts.dry_run {
        println!(
            "noite: started (project={}, tenancy={})",
            opts.project,
            tenancy.as_str()
        );
    }
    Ok(())
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn cmd_status(args: &[String]) -> Result<(), (u8, String)> {
    let mut globals = GlobalFlags::default();
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        if take_global(args, &mut i, flag, inline, &mut globals)? {
            i += 1;
            continue;
        }
        match flag {
            "--json" => {
                no_value_flag(inline, "--json")?;
                as_json = true;
            }
            _ => return Err(usage_unexpected(arg)),
        }
        i += 1;
    }
    let opts = into_opts(globals);
    validate_project_name(&opts.project).map_err(|e| (1, e))?;
    let env_map = read_env_file(&opts.dir.join(".env")).map_err(|e| (1, e))?;
    let tenancy = resolve_tenancy(None, &env_map).map_err(|e| (1, e))?;
    let domain = env_map
        .get("BASE_DOMAIN")
        .map_or("localhost", String::as_str);
    let image = env_map
        .get("NOITE_IMAGE")
        .map_or("(compose default)", String::as_str);
    let engine = compose::detect_engine().ok();
    let engine_s = engine.map_or("none", Engine::bin);
    if as_json {
        println!(
            "{{\"cli_version\":\"{}\",\"project\":\"{}\",\"engine\":\"{engine_s}\",\"tenancy\":\"{}\",\"base_domain\":\"{}\",\"image\":\"{}\"}}",
            json_escape(VERSION),
            json_escape(&opts.project),
            tenancy.as_str(),
            json_escape(domain),
            json_escape(image),
        );
    } else {
        println!(
            "Noite CLI v{VERSION} (project={}, engine={engine_s}, tenancy={}, domain={domain}, image={image})",
            opts.project,
            tenancy.as_str()
        );
        if let Some(engine) =
            engine.filter(|_| compose_dir(&opts.dir).join("compose.yaml").exists())
        {
            let argv =
                compose_argv(&opts.dir, &opts.project, tenancy, &["ps"]).map_err(|e| (1, e))?;
            let _ = exec_checked(engine.bin(), &opts.dir, &argv, &[], opts.dry_run);
        }
    }
    Ok(())
}

fn cmd_doctor(args: &[String]) -> Result<(), (u8, String)> {
    let mut globals = GlobalFlags::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        if take_global(args, &mut i, flag, inline, &mut globals)? {
            i += 1;
            continue;
        }
        return Err(usage_unexpected(arg));
    }
    let opts = into_opts(globals);
    validate_project_name(&opts.project).map_err(|e| (1, e))?;
    run_ops_script(&opts, "sh", "doctor.sh", &[], &[]).map_err(|e| (1, e))
}

fn cmd_backup(args: &[String]) -> Result<(), (u8, String)> {
    let mut globals = GlobalFlags::default();
    let mut recipient = None;
    let mut positionals = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        if take_global(args, &mut i, flag, inline, &mut globals)? {
            i += 1;
            continue;
        }
        match flag {
            "--recipient" => {
                recipient = Some(flag_value(args, &mut i, inline, "--recipient")?);
            }
            _ if arg.starts_with('-') && arg != "-" => return Err(usage_unexpected(arg)),
            _ => positionals.push(arg.clone()),
        }
        i += 1;
    }
    if positionals.len() > 1 {
        return Err((2, format!("unexpected argument `{}`", positionals[1])));
    }
    let opts = into_opts(globals);
    validate_project_name(&opts.project).map_err(|e| (1, e))?;
    let mut script_args: Vec<String> = Vec::new();
    if let Some(dest) = positionals.first() {
        script_args.push(dest.clone());
    }
    if let Some(recipient) = recipient {
        script_args.push("--recipient".into());
        script_args.push(recipient);
    }
    run_ops_script(&opts, "sh", "backup.sh", &script_args, &[]).map_err(|e| (1, e))
}

fn cmd_restore(args: &[String]) -> Result<(), (u8, String)> {
    let mut globals = GlobalFlags::default();
    let mut identity = None;
    let mut positionals = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        if take_global(args, &mut i, flag, inline, &mut globals)? {
            i += 1;
            continue;
        }
        match flag {
            "--identity" => {
                identity = Some(flag_value(args, &mut i, inline, "--identity")?);
            }
            _ if arg.starts_with('-') && arg != "-" => return Err(usage_unexpected(arg)),
            _ => positionals.push(arg.clone()),
        }
        i += 1;
    }
    let Some(from) = positionals.first() else {
        return Err((2, "usage: noite restore <FROM>".into()));
    };
    if positionals.len() > 1 {
        return Err((2, format!("unexpected argument `{}`", positionals[1])));
    }
    let opts = into_opts(globals);
    validate_project_name(&opts.project).map_err(|e| (1, e))?;
    let mut script_args = vec![from.clone()];
    if let Some(identity) = identity {
        script_args.push("--identity".into());
        script_args.push(identity);
    }
    run_ops_script(&opts, "sh", "restore.sh", &script_args, &[]).map_err(|e| (1, e))
}

fn cmd_logs(args: &[String]) -> Result<(), (u8, String)> {
    let mut globals = GlobalFlags::default();
    let (mut follow, mut tail) = (false, None);
    let mut positionals = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        if take_global(args, &mut i, flag, inline, &mut globals)? {
            i += 1;
            continue;
        }
        match flag {
            "-f" | "--follow" => {
                no_value_flag(inline, flag)?;
                follow = true;
            }
            "--tail" => {
                tail = Some(flag_value(args, &mut i, inline, "--tail")?);
            }
            _ if arg.starts_with('-') && arg != "-" => return Err(usage_unexpected(arg)),
            _ => positionals.push(arg.clone()),
        }
        i += 1;
    }
    if positionals.len() > 1 {
        return Err((2, format!("unexpected argument `{}`", positionals[1])));
    }
    let opts = into_opts(globals);
    validate_project_name(&opts.project).map_err(|e| (1, e))?;
    let mut sub = vec!["logs".to_string()];
    if follow {
        sub.push("-f".into());
    }
    if let Some(t) = tail {
        if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
            return Err((2, format!("invalid --tail `{t}`")));
        }
        sub.push("--tail".into());
        sub.push(t);
    }
    if let Some(service) = positionals.first() {
        sub.push(service.clone());
    }
    let refs: Vec<&str> = sub.iter().map(String::as_str).collect();
    cmd_compose(&opts, &refs).map_err(|e| (1, e))
}

fn cmd_usage(args: &[String]) -> Result<(), (u8, String)> {
    let mut globals = GlobalFlags::default();
    let mut window = "600".to_string();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        if take_global(args, &mut i, flag, inline, &mut globals)? {
            i += 1;
            continue;
        }
        match flag {
            "--window" => {
                window = flag_value(args, &mut i, inline, "--window")?;
            }
            _ => return Err(usage_unexpected(arg)),
        }
        i += 1;
    }
    let opts = into_opts(globals);
    validate_project_name(&opts.project).map_err(|e| (1, e))?;
    if window.is_empty() || !window.bytes().all(|b| b.is_ascii_digit()) {
        return Err((2, format!("invalid --window `{window}`")));
    }
    run_ops_script(&opts, "sh", "usage.sh", &[window], &[]).map_err(|e| (1, e))
}

fn cmd_uninstall(args: &[String]) -> Result<(), (u8, String)> {
    let mut globals = GlobalFlags::default();
    let mut yes = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = split_flag(arg);
        if take_global(args, &mut i, flag, inline, &mut globals)? {
            i += 1;
            continue;
        }
        match flag {
            "-y" | "--yes" => {
                no_value_flag(inline, flag)?;
                yes = true;
            }
            _ => return Err(usage_unexpected(arg)),
        }
        i += 1;
    }
    let opts = into_opts(globals);
    validate_project_name(&opts.project).map_err(|e| (1, e))?;
    let confirm = [("NOITE_CONFIRM", "1")];
    let extra: &[(&str, &str)] = if yes { &confirm } else { &[] };
    run_ops_script(&opts, "bash", "uninstall.sh", &[], extra).map_err(|e| (1, e))
}

/// Entry point for host commands. `argv[0]` is the command name; the rest are
/// its flags/arguments (including any host global flags the top-level parser
/// preserved).
pub fn run(argv: &[String]) -> Result<(), (u8, String)> {
    let Some(cmd) = argv.first() else {
        print_help();
        return Ok(());
    };
    let args = &argv[1..];
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return Ok(());
    }
    match cmd.as_str() {
        "up" => cmd_up(argv, args),
        "down" => cmd_down(args),
        "start" => cmd_start(args),
        "stop" | "restart" => cmd_stop_restart(cmd, args),
        "update" => cmd_update(argv, args),
        "status" => cmd_status(args),
        "doctor" => cmd_doctor(args),
        "backup" => cmd_backup(args),
        "restore" => cmd_restore(args),
        "logs" => cmd_logs(args),
        "usage" => cmd_usage(args),
        "uninstall" => cmd_uninstall(args),
        other => Err((2, format!("unknown command `{other}`"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("noite-cli-cmd-{tag}-{ns}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).into()).collect()
    }

    #[test]
    fn down_never_passes_volumes_flag() {
        let dir = temp_dir("down");
        let out = run(&s(&["down", "--dir", dir.to_str().unwrap(), "--dry-run"]));
        assert!(out.is_ok(), "{out:?}");
        let argv = compose_argv(
            &dir,
            "noite",
            Tenancy::Single,
            &["down", "--remove-orphans"],
        )
        .unwrap();
        assert!(argv.iter().any(|a| a == "down"));
        assert!(argv.iter().any(|a| a == "--remove-orphans"));
        assert!(!argv.iter().any(|a| a == "-v" || a == "--volumes"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_and_up_validate_and_dry_run() {
        let dir = temp_dir("start");
        let d = dir.to_string_lossy().into_owned();
        assert!(run(&s(&[
            "start",
            "--dir",
            &d,
            "--domain",
            "app.example.com",
            "--dry-run"
        ]))
        .is_ok());
        assert!(run(&s(&[
            "start",
            "--dir",
            &d,
            "--domain",
            "x.com$(id)",
            "--dry-run"
        ]))
        .is_err());
        assert!(run(&s(&[
            "start",
            "--dir",
            &d,
            "--project",
            "-bad",
            "--dry-run"
        ]))
        .is_err());

        // Fresh (no .env / compose.yaml): up dry-run prints the installer plan.
        assert!(run(&s(&["up", "--dir", &d, "--dry-run"])).is_ok());
        assert!(run(&s(&[
            "up",
            "--dir",
            &d,
            "--domain",
            "app.example.com",
            "--tenancy",
            "multi",
            "--dry-run"
        ]))
        .is_ok());
        assert!(run(&s(&["up", "--dir", &d, "--tenancy", "bogus", "--dry-run"])).is_err());

        // Existing install: up dry-run uses compose up --wait.
        fs::write(dir.join(".env"), "BASE_DOMAIN=app.example.com\n").unwrap();
        fs::write(dir.join("compose.yaml"), "services: {}\n").unwrap();
        assert!(run(&s(&["up", "--dir", &d, "--dry-run"])).is_ok());
        assert!(
            !dir.join("ops").exists(),
            "dry-run must not write ops scripts"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_dry_run_validation() {
        let dir = temp_dir("update");
        let d = dir.to_string_lossy().into_owned();
        assert!(run(&s(&[
            "update",
            "--dir",
            &d,
            "--version",
            "0.3.0-beta.3",
            "--dry-run"
        ]))
        .is_ok());
        assert!(run(&s(&[
            "update",
            "--dir",
            &d,
            "--version",
            "../bad",
            "--dry-run"
        ]))
        .is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ops_scripts_materialize_for_host_commands() {
        let dir = temp_dir("ops");
        let d = dir.to_string_lossy().into_owned();
        // doctor dry-run works without pre-existing ops scripts.
        assert!(run(&s(&["doctor", "--dir", &d, "--dry-run"])).is_ok());
        assert!(!dir.join("ops").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn void_redirects_and_moved_commands() {
        for cmd in [
            "migrate",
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
            "info",
            "projects",
        ] {
            let msg = void_redirect(cmd).expect(cmd);
            assert!(msg.contains(&format!("void {cmd}")));
            assert!(msg.contains("https://void.cloud/reference/cli"));
        }
        for cmd in ["init", "deploy", "project"] {
            assert!(void_redirect(cmd).is_none(), "{cmd} no longer redirects");
        }
    }
}
