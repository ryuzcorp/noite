//! Operational command handlers for the `noite` host CLI.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::compose::{
    compose_argv, detect_engine, resolve_tenancy, validate_project_name, validate_version_tag,
    Engine,
};
use crate::envfile::{generate_master_key_hex, read_env_file, upsert_env_file};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// App-workflow commands owned by the Void CLI (`https://void.cloud/reference/cli`).
pub const VOID_CLI_COMMANDS: &[&str] = &[
    "init", "migrate", "info", "deploy", "connect", "db", "project", "projects", "github",
    "secrets", "env",
];

#[derive(Debug, Clone)]
pub struct GlobalOpts {
    pub dir: PathBuf,
    pub project: String,
    pub dry_run: bool,
}

impl Default for GlobalOpts {
    fn default() -> Self {
        Self {
            dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            project: std::env::var("PROJECT").unwrap_or_else(|_| "noite".into()),
            dry_run: false,
        }
    }
}

pub fn void_redirect(cmd: &str) -> Option<String> {
    VOID_CLI_COMMANDS.contains(&cmd).then(|| {
        format!(
            "`noite` owns host operations only; use `void {cmd}` for app workflows: https://void.cloud/reference/cli"
        )
    })
}

fn engine_for(dry_run: bool) -> Result<Engine, String> {
    if dry_run {
        Ok(detect_engine().unwrap_or(Engine::Docker))
    } else {
        detect_engine()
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
    let mut cmd = Command::new(bin);
    cmd.current_dir(dir).args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("failed to run {bin}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{bin} exited with {status}"))
    }
}

pub fn run_ops_script(
    opts: &GlobalOpts,
    shell: &str,
    paths: [&str; 2],
    args: &[String],
    extra_env: &[(&str, &str)],
) -> Result<(), String> {
    let script = paths
        .iter()
        .map(|rel| opts.dir.join(rel))
        .find(|p| p.exists())
        .ok_or_else(|| format!("script not found ({} or {})", paths[0], paths[1]))?;
    let mut full = vec![script.to_string_lossy().into_owned()];
    full.extend_from_slice(args);
    let mut env = vec![("PROJECT", opts.project.as_str())];
    env.extend_from_slice(extra_env);
    exec_checked(shell, &opts.dir, &full, &env, opts.dry_run)
}

pub fn cmd_start(
    opts: &GlobalOpts,
    domain: Option<&str>,
    tenancy_flag: Option<&str>,
) -> Result<(), String> {
    validate_project_name(&opts.project)?;
    let env_path = opts.dir.join(".env");
    let mut env_map = read_env_file(&env_path)?;
    let mut updates: Vec<(&str, String)> = Vec::new();
    let eff_domain = domain
        .or_else(|| env_map.get("BASE_DOMAIN").map(String::as_str))
        .unwrap_or("localhost")
        .to_string();
    if domain.is_some() || !env_map.contains_key("BASE_DOMAIN") {
        updates.push(("BASE_DOMAIN", eff_domain.clone()));
        env_map.insert("BASE_DOMAIN".into(), eff_domain);
    }
    if let Some(t) = tenancy_flag {
        updates.push(("NOITE_TENANCY", t.into()));
    }
    if !env_map.contains_key("NOITE_MASTER_KEY") {
        updates.push(("NOITE_MASTER_KEY", generate_master_key_hex()?));
    }
    let tenancy = resolve_tenancy(tenancy_flag, &env_map)?;
    if !updates.is_empty() && !opts.dry_run {
        let pairs: Vec<(&str, &str)> = updates.iter().map(|(k, v)| (*k, v.as_str())).collect();
        upsert_env_file(&env_path, &pairs)?;
    }
    let args = compose_argv(&opts.dir, &opts.project, tenancy, &["up", "-d"])?;
    exec_checked(
        engine_for(opts.dry_run)?.bin(),
        &opts.dir,
        &args,
        &[],
        opts.dry_run,
    )?;
    println!(
        "noite: started (project={}, tenancy={})",
        opts.project,
        tenancy.as_str()
    );
    Ok(())
}

pub fn cmd_compose(opts: &GlobalOpts, sub: &[&str]) -> Result<(), String> {
    let env_map = read_env_file(&opts.dir.join(".env"))?;
    let tenancy = resolve_tenancy(None, &env_map)?;
    let args = compose_argv(&opts.dir, &opts.project, tenancy, sub)?;
    exec_checked(
        engine_for(opts.dry_run)?.bin(),
        &opts.dir,
        &args,
        &[],
        opts.dry_run,
    )
}

pub fn cmd_update(
    opts: &GlobalOpts,
    version: Option<&str>,
    skip_backup: bool,
) -> Result<(), String> {
    if let Some(v) = version {
        validate_version_tag(v)?;
    }
    let env_path = opts.dir.join(".env");
    let env_map = read_env_file(&env_path)?;
    let tenancy = resolve_tenancy(None, &env_map)?;
    let engine = engine_for(opts.dry_run)?;
    if !skip_backup && env_map.contains_key("NOITE_BACKUP_RECIPIENT") {
        run_ops_script(opts, "sh", ["ops/backup.sh", "docker/backup.sh"], &[], &[])?;
    }
    if let Some(v) = version {
        let image = format!("ghcr.io/ryuzcorp/noite:{v}");
        if opts.dry_run {
            println!("[dry-run] set NOITE_IMAGE={image}");
        } else {
            upsert_env_file(&env_path, &[("NOITE_IMAGE", &image)])?;
        }
    }
    for sub in [&["pull"][..], &["up", "-d"][..]] {
        let args = compose_argv(&opts.dir, &opts.project, tenancy, sub)?;
        exec_checked(engine.bin(), &opts.dir, &args, &[], opts.dry_run)?;
    }
    if opts.dir.join("docker/doctor.sh").exists() {
        run_ops_script(opts, "sh", ["docker/doctor.sh", "ops/doctor.sh"], &[], &[])?;
    }
    println!("noite: update complete (project={})", opts.project);
    Ok(())
}

pub fn cmd_status(opts: &GlobalOpts, as_json: bool) -> Result<(), String> {
    let env_map = read_env_file(&opts.dir.join(".env"))?;
    let tenancy = resolve_tenancy(None, &env_map)?;
    let domain = env_map
        .get("BASE_DOMAIN")
        .map(String::as_str)
        .unwrap_or("localhost");
    let image = env_map
        .get("NOITE_IMAGE")
        .map(String::as_str)
        .unwrap_or("(compose default)");
    let engine = detect_engine().ok();
    if as_json {
        println!(
            "{{\"cli_version\":\"{VERSION}\",\"project\":\"{}\",\"engine\":\"{}\",\"tenancy\":\"{}\",\"base_domain\":\"{domain}\",\"image\":\"{image}\"}}",
            opts.project, engine.map(Engine::bin).unwrap_or("none"), tenancy.as_str()
        );
        return Ok(());
    }
    println!(
        "Noite CLI v{VERSION} (project={}, engine={}, tenancy={}, domain={domain}, image={image})",
        opts.project,
        engine.map(Engine::bin).unwrap_or("none"),
        tenancy.as_str()
    );
    if let Some(eng) = engine {
        if opts.dir.join("docker/compose.yaml").exists() {
            let args = compose_argv(&opts.dir, &opts.project, tenancy, &["ps"])?;
            let _ = exec_checked(eng.bin(), &opts.dir, &args, &[], opts.dry_run);
        }
    }
    Ok(())
}

pub fn cmd_logs(
    opts: &GlobalOpts,
    service: Option<&str>,
    follow: bool,
    tail: Option<&str>,
) -> Result<(), String> {
    let mut sub = vec!["logs"];
    if follow {
        sub.push("-f");
    }
    if let Some(t) = tail {
        if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("invalid --tail `{t}`"));
        }
        sub.extend(["--tail", t]);
    }
    if let Some(svc) = service {
        sub.push(svc);
    }
    cmd_compose(opts, &sub)
}
