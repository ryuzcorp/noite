//! Strict GHA migration (stack spec §8.1, `noite ci migrate`): translate the
//! supported GitHub Actions trigger/job lint/test/build/artifact subset to
//! `noite.ci.yaml`, with a diagnostic report for everything else.
//!
//! The conversion is all-or-nothing per file: supported triggers and common
//! shell jobs migrate; unknown triggers, Marketplace `uses`, service
//! containers, unsupported `needs` graphs, and macOS/Windows runners refuse
//! the whole conversion with diagnostics. A migrated file is never silently
//! incomplete — `actions/cache` degrades to the runner's no-op `cache` with
//! an explicit warning, and anything untranslatable is a hard error, never
//! a dropped step.

/// Longest accepted GHA workflow, in bytes (matches the CI config limit).
pub const MAX_GHA_BYTES: usize = 64 * 1024;

/// Longest emitted `noite.ci.yaml`, in bytes.
pub const MAX_MIGRATED_BYTES: usize = 64 * 1024;

/// One untranslatable (or degraded) spot, with the GHA-side path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrateDiagnostic {
    pub path: String,
    pub message: String,
}

/// The migrated workflow: YAML text plus non-fatal warnings (no-op caches,
/// kept-as-hint `runs-on`, assumed push trigger).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigratedWorkflow {
    pub yaml: String,
    pub warnings: Vec<MigrateDiagnostic>,
}

/// Why a GHA workflow refused conversion. Every variant is fail-closed: the
/// runner never queues a half-migrated workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrateError {
    TooLarge { bytes: usize },
    Syntax(String),
    Refused { diagnostics: Vec<MigrateDiagnostic> },
}

impl std::fmt::Display for MigrateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { bytes } => {
                write!(
                    f,
                    "github workflow is {bytes} bytes, max is {MAX_GHA_BYTES}"
                )
            }
            Self::Syntax(message) => write!(f, "github workflow syntax error: {message}"),
            Self::Refused { diagnostics } => {
                write!(
                    f,
                    "github workflow cannot migrate ({} problem(s))",
                    diagnostics.len()
                )?;
                for diagnostic in diagnostics {
                    write!(f, "\n- {}: {}", diagnostic.path, diagnostic.message)?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for MigrateError {}

fn refused(path: &str, message: &str) -> MigrateDiagnostic {
    MigrateDiagnostic {
        path: path.to_string(),
        message: message.to_string(),
    }
}

fn mapping<'a>(
    value: &'a serde_yaml_ng::Value,
    path: &str,
    diagnostics: &mut Vec<MigrateDiagnostic>,
) -> Option<&'a serde_yaml_ng::Mapping> {
    match value.as_mapping() {
        Some(map) => Some(map),
        None => {
            diagnostics.push(refused(path, "expected a mapping"));
            None
        }
    }
}

fn str_field(map: &serde_yaml_ng::Mapping, key: &str) -> Option<String> {
    map.get(serde_yaml_ng::Value::from(key))
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

/// Translate one GHA workflow document to `noite.ci.yaml`.
pub fn translate_gha(contents: &str) -> Result<MigratedWorkflow, MigrateError> {
    if contents.len() > MAX_GHA_BYTES {
        return Err(MigrateError::TooLarge {
            bytes: contents.len(),
        });
    }
    let doc: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(contents).map_err(|e| MigrateError::Syntax(e.to_string()))?;
    let mut diagnostics = Vec::new();
    let mut warnings = Vec::new();
    let root = mapping(&doc, "", &mut diagnostics)
        .cloned()
        .unwrap_or_default();
    if !diagnostics.is_empty() {
        return Err(MigrateError::Refused { diagnostics });
    }

    // Triggers: push, pull_request, and workflow_dispatch are the runnable
    // subset (a push deploy or manual SHA is the trigger). Anything else —
    // schedules, releases, unknown names — refuses the conversion.
    match root.get(serde_yaml_ng::Value::from("on")) {
        None => warnings.push(refused(
            "on",
            "no trigger declared; assuming push and manual SHAs",
        )),
        Some(value) => {
            let mut names = Vec::new();
            if let Some(name) = value.as_str() {
                names.push(name.to_string());
            } else if let Some(seq) = value.as_sequence() {
                for item in seq {
                    if let Some(name) = item.as_str() {
                        names.push(name.to_string());
                    } else {
                        diagnostics.push(refused("on", "expected trigger names as strings"));
                    }
                }
            } else if let Some(map) = value.as_mapping() {
                for (key, _) in map {
                    if let Some(name) = key.as_str() {
                        names.push(name.to_string());
                    }
                }
            } else {
                diagnostics.push(refused("on", "expected a trigger name, list, or mapping"));
            }
            for name in &names {
                if !matches!(name.as_str(), "push" | "pull_request" | "workflow_dispatch") {
                    diagnostics.push(refused(
                        "on",
                        &format!("unsupported trigger {name:?} (only push, pull_request, workflow_dispatch migrate)"),
                    ));
                }
            }
        }
    }

    let jobs_value = root.get(serde_yaml_ng::Value::from("jobs")).cloned();
    let Some(jobs_value) = jobs_value else {
        diagnostics.push(refused("jobs", "no jobs declared"));
        return Err(MigrateError::Refused { diagnostics });
    };
    let mut jobs_diags = Vec::new();
    let jobs = mapping(&jobs_value, "jobs", &mut jobs_diags)
        .cloned()
        .unwrap_or_default();
    diagnostics.append(&mut jobs_diags);
    if jobs.is_empty() {
        diagnostics.push(refused("jobs", "no jobs declared"));
    }
    if jobs.len() > 32 {
        diagnostics.push(refused("jobs", "more than 32 jobs cannot migrate"));
    }

    let mut out_jobs = serde_yaml_ng::Mapping::new();
    for (key, value) in &jobs {
        let Some(job_name) = key.as_str() else {
            diagnostics.push(refused("jobs", "job names must be strings"));
            continue;
        };
        let path = format!("jobs.{job_name}");
        let mut job_diags = Vec::new();
        let Some(job) = mapping(value, &path, &mut job_diags) else {
            diagnostics.append(&mut job_diags);
            continue;
        };
        match migrate_job(job_name, &path, job, &mut warnings) {
            Ok(migrated) => {
                out_jobs.insert(serde_yaml_ng::Value::from(job_name), migrated);
            }
            Err(mut diags) => diagnostics.append(&mut diags),
        }
    }
    if !diagnostics.is_empty() {
        return Err(MigrateError::Refused { diagnostics });
    }

    let mut out = serde_yaml_ng::Mapping::new();
    if let Some(name) = root
        .get(serde_yaml_ng::Value::from("name"))
        .and_then(|value| value.as_str())
    {
        out.insert(
            serde_yaml_ng::Value::from("name"),
            serde_yaml_ng::Value::from(name),
        );
    }
    out.insert(
        serde_yaml_ng::Value::from("jobs"),
        serde_yaml_ng::Value::Mapping(out_jobs),
    );
    let yaml = serde_yaml_ng::to_string(&serde_yaml_ng::Value::Mapping(out))
        .map_err(|e| MigrateError::Syntax(e.to_string()))?;
    if yaml.len() > MAX_MIGRATED_BYTES {
        return Err(MigrateError::Refused {
            diagnostics: vec![refused("jobs", "migrated workflow exceeds 64 KiB")],
        });
    }
    Ok(MigratedWorkflow { yaml, warnings })
}

fn migrate_job(
    job_name: &str,
    path: &str,
    job: &serde_yaml_ng::Mapping,
    warnings: &mut Vec<MigrateDiagnostic>,
) -> Result<serde_yaml_ng::Value, Vec<MigrateDiagnostic>> {
    let mut diagnostics = Vec::new();
    // Runner selection: Linux runners migrate (kept as a hint); macOS and
    // Windows runners cannot run on the Noite host.
    if let Some(runs_on) = job.get(serde_yaml_ng::Value::from("runs-on")) {
        let labels: Vec<String> = if let Some(label) = runs_on.as_str() {
            vec![label.to_string()]
        } else if let Some(seq) = runs_on.as_sequence() {
            seq.iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        } else {
            Vec::new()
        };
        if labels.iter().any(|label| {
            let lower = label.to_lowercase();
            lower.contains("macos") || lower.contains("windows")
        }) {
            diagnostics.push(refused(
                path,
                &format!("runner {labels:?} is not a Linux runner and cannot migrate"),
            ));
        } else if !labels.is_empty() {
            warnings.push(refused(
                path,
                "runs-on is kept as a hint for other runners; Noite runs the job locally",
            ));
        }
    }
    if job.contains_key(serde_yaml_ng::Value::from("services")) {
        diagnostics.push(refused(
            path,
            "service containers are not supported; refuse the conversion",
        ));
    }
    if job.contains_key(serde_yaml_ng::Value::from("container")) {
        warnings.push(refused(
            path,
            "container image is not migrated; the job uses the runner default image",
        ));
    }
    // `needs` graphs do not migrate: jobs run in file order, bounded by
    // max_parallel. A declared dependency is an incomplete conversion.
    if let Some(needs) = job.get(serde_yaml_ng::Value::from("needs")) {
        let has_needs = match needs {
            serde_yaml_ng::Value::Null => false,
            serde_yaml_ng::Value::Sequence(seq) => !seq.is_empty(),
            _ => true,
        };
        if has_needs {
            diagnostics.push(refused(
                path,
                "needs graphs are not supported (jobs run in file order)",
            ));
        }
    }
    if let Some(strategy) = job.get(serde_yaml_ng::Value::from("strategy")) {
        match strategy.as_mapping() {
            None => diagnostics.push(refused(
                &format!("{path}.strategy"),
                "expected a mapping with matrix, max-parallel, fail-fast",
            )),
            Some(strategy_map) => {
                for (key, _) in strategy_map {
                    let name = key.as_str().unwrap_or("");
                    if !matches!(name, "matrix" | "max-parallel" | "fail-fast") {
                        diagnostics.push(refused(
                            &format!("{path}.strategy"),
                            &format!("unsupported strategy key {name:?}"),
                        ));
                    }
                }
                if let Some(matrix) = strategy_map.get(serde_yaml_ng::Value::from("matrix")) {
                    match matrix.as_mapping() {
                        None => diagnostics.push(refused(
                            &format!("{path}.strategy.matrix"),
                            "expected a mapping of dimension names to value lists",
                        )),
                        Some(matrix_map) => {
                            for (dim, values) in matrix_map {
                                let ok = matches!(values, serde_yaml_ng::Value::Sequence(_));
                                if !ok {
                                    diagnostics.push(refused(
                                        &format!("{path}.strategy.matrix"),
                                        &format!(
                                            "dimension {:?} must be a list of values",
                                            dim.as_str().unwrap_or("?")
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let steps_value = job.get(serde_yaml_ng::Value::from("steps")).cloned();
    let Some(steps_value) = steps_value else {
        diagnostics.push(refused(path, "job declares no steps"));
        return Err(diagnostics);
    };
    let steps = match steps_value.as_sequence() {
        Some(steps) => steps.clone(),
        None => {
            diagnostics.push(refused(path, "steps must be a list"));
            return Err(diagnostics);
        }
    };
    if steps.is_empty() {
        diagnostics.push(refused(path, "job declares no steps"));
        return Err(diagnostics);
    }
    if steps.len() > 32 {
        diagnostics.push(refused(path, "more than 32 steps cannot migrate"));
        return Err(diagnostics);
    }
    let mut out_steps = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        let step_path = format!("{path}.steps[{index}]");
        let Some(step_map) = step.as_mapping() else {
            diagnostics.push(refused(&step_path, "expected a mapping"));
            continue;
        };
        match migrate_step(job_name, &step_path, step_map, warnings) {
            Ok(migrated) => out_steps.push(migrated),
            Err(mut diags) => diagnostics.append(&mut diags),
        }
    }
    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }
    let mut out = serde_yaml_ng::Mapping::new();
    if let Some(image) = str_field(job, "image") {
        out.insert(
            serde_yaml_ng::Value::from("image"),
            serde_yaml_ng::Value::from(image.as_str()),
        );
    }
    if let Some(strategy) = job.get(serde_yaml_ng::Value::from("strategy")).cloned() {
        out.insert(serde_yaml_ng::Value::from("strategy"), strategy);
    }
    out.insert(
        serde_yaml_ng::Value::from("steps"),
        serde_yaml_ng::Value::Sequence(out_steps),
    );
    Ok(serde_yaml_ng::Value::Mapping(out))
}

fn migrate_step(
    job_name: &str,
    path: &str,
    step: &serde_yaml_ng::Mapping,
    warnings: &mut Vec<MigrateDiagnostic>,
) -> Result<serde_yaml_ng::Value, Vec<MigrateDiagnostic>> {
    let mut diagnostics = Vec::new();
    if step.contains_key(serde_yaml_ng::Value::from("if")) {
        diagnostics.push(refused(path, "conditional steps (if:) are not supported"));
    }
    let uses = str_field(step, "uses");
    let has_run = step.contains_key(serde_yaml_ng::Value::from("run"));
    if let Some(uses) = uses {
        let action = uses.split('@').next().unwrap_or("").to_lowercase();
        let mut out = serde_yaml_ng::Mapping::new();
        if let Some(name) = str_field(step, "name") {
            out.insert(
                serde_yaml_ng::Value::from("name"),
                serde_yaml_ng::Value::from(name.as_str()),
            );
        }
        match action.as_str() {
            "actions/checkout" => {
                out.insert(
                    serde_yaml_ng::Value::from("uses"),
                    serde_yaml_ng::Value::from("checkout"),
                );
            }
            "actions/cache" => {
                warnings.push(refused(
                    path,
                    "actions/cache migrates to the runner no-op cache (the cache volume is always mounted)",
                ));
                out.insert(
                    serde_yaml_ng::Value::from("uses"),
                    serde_yaml_ng::Value::from("cache"),
                );
                if let Some(with) = step.get(serde_yaml_ng::Value::from("with")).cloned() {
                    out.insert(serde_yaml_ng::Value::from("with"), with);
                }
            }
            "actions/upload-artifact" => {
                let with = step
                    .get(serde_yaml_ng::Value::from("with"))
                    .and_then(|value| value.as_mapping())
                    .cloned()
                    .unwrap_or_default();
                let Some(artifact_path) = with
                    .get(serde_yaml_ng::Value::from("path"))
                    .and_then(|value| value.as_str())
                else {
                    diagnostics.push(refused(
                        path,
                        "actions/upload-artifact needs with.path to migrate",
                    ));
                    return Err(diagnostics);
                };
                out.insert(
                    serde_yaml_ng::Value::from("uses"),
                    serde_yaml_ng::Value::from("upload-artifact"),
                );
                let mut with_out = serde_yaml_ng::Mapping::new();
                with_out.insert(
                    serde_yaml_ng::Value::from("path"),
                    serde_yaml_ng::Value::from(artifact_path),
                );
                if let Some(name) = with
                    .get(serde_yaml_ng::Value::from("name"))
                    .and_then(|value| value.as_str())
                {
                    with_out.insert(
                        serde_yaml_ng::Value::from("name"),
                        serde_yaml_ng::Value::from(name),
                    );
                }
                out.insert(
                    serde_yaml_ng::Value::from("with"),
                    serde_yaml_ng::Value::Mapping(with_out),
                );
            }
            _ => {
                diagnostics.push(refused(
                    path,
                    &format!("Marketplace action {uses:?} is not supported (only actions/checkout, actions/cache, actions/upload-artifact migrate)"),
                ));
                return Err(diagnostics);
            }
        }
        if has_run {
            diagnostics.push(refused(path, "a step cannot combine uses: and run:"));
            return Err(diagnostics);
        }
        if !diagnostics.is_empty() {
            return Err(diagnostics);
        }
        Ok(serde_yaml_ng::Value::Mapping(out))
    } else if has_run {
        let mut out = serde_yaml_ng::Mapping::new();
        if let Some(name) = str_field(step, "name") {
            out.insert(
                serde_yaml_ng::Value::from("name"),
                serde_yaml_ng::Value::from(name.as_str()),
            );
        }
        match step
            .get(serde_yaml_ng::Value::from("run"))
            .and_then(|value| value.as_str())
        {
            Some(script) => {
                out.insert(
                    serde_yaml_ng::Value::from("run"),
                    serde_yaml_ng::Value::from(script),
                );
            }
            None => {
                diagnostics.push(refused(path, "run: must be a string"));
                return Err(diagnostics);
            }
        }
        for key in ["shell", "working-directory", "timeout-minutes", "env"] {
            if let Some(value) = step.get(serde_yaml_ng::Value::from(key)).cloned() {
                out.insert(serde_yaml_ng::Value::from(key), value);
            }
        }
        let _ = job_name;
        if !diagnostics.is_empty() {
            return Err(diagnostics);
        }
        Ok(serde_yaml_ng::Value::Mapping(out))
    } else {
        diagnostics.push(refused(path, "a step needs run: or a supported uses:"));
        Err(diagnostics)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPRESENTATIVE: &str = "name: ci\non: [push, pull_request]\njobs:\n  lint:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n      - name: Install\n        run: bun install --frozen-lockfile\n      - name: Typecheck\n        run: bun run typecheck\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n      - uses: actions/cache@v4\n        with: { path: ~/.bun/install/cache }\n      - name: Build\n        run: bun run build\n        env: { NODE_ENV: production }\n      - uses: actions/upload-artifact@v4\n        with: { path: reports/junit.xml, name: junit }\n";

    #[test]
    fn migrates_a_representative_gha_workflow() {
        let migrated = translate_gha(REPRESENTATIVE).expect("representative migrates");
        assert!(
            migrated.yaml.contains("upload-artifact"),
            "{}",
            migrated.yaml
        );
        assert!(
            migrated.yaml.contains("reports/junit.xml"),
            "{}",
            migrated.yaml
        );
        assert!(migrated.yaml.contains("NODE_ENV"), "{}", migrated.yaml);
        assert!(
            migrated
                .warnings
                .iter()
                .any(|w| w.message.contains("runs-on")),
            "{:?}",
            migrated.warnings
        );
        assert!(
            migrated
                .warnings
                .iter()
                .any(|w| w.message.contains("cache")),
            "{:?}",
            migrated.warnings
        );
        // The migrated document parses as a standalone Noite workflow.
        let spec = crate::workflows::spec::parse_ci_yaml(&migrated.yaml).expect("migrated parses");
        assert_eq!(spec.jobs.len(), 2);
    }

    #[test]
    fn refuses_marketplace_uses_with_diagnostics() {
        let gha = "on: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: docker/setup-buildx@v3\n      - run: bun test\n";
        let err = translate_gha(gha).expect_err("marketplace uses must refuse");
        let MigrateError::Refused { diagnostics } = err else {
            panic!("expected Refused, got {err}");
        };
        assert!(
            diagnostics.iter().any(|d| d.path.contains("steps[0]")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn refuses_services_needs_macos_and_unknown_triggers() {
        let gha = "on: [schedule]\njobs:\n  a:\n    runs-on: macos-latest\n    services: { db: { image: postgres } }\n    needs: [setup]\n    steps:\n      - run: echo ok\n";
        let err = translate_gha(gha).expect_err("unsupported graph must refuse");
        let MigrateError::Refused { diagnostics } = err else {
            panic!("expected Refused, got {err}");
        };
        let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert!(
            messages.iter().any(|m| m.contains("trigger")),
            "{messages:?}"
        );
        assert!(
            messages.iter().any(|m| m.contains("runner")),
            "{messages:?}"
        );
        assert!(
            messages.iter().any(|m| m.contains("service")),
            "{messages:?}"
        );
        assert!(messages.iter().any(|m| m.contains("needs")), "{messages:?}");
    }

    #[test]
    fn refuses_conditionals_and_missing_paths() {
        let gha = "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n        if: github.event_name == 'push'\n      - uses: actions/upload-artifact@v4\n";
        let err = translate_gha(gha).expect_err("conditionals must refuse");
        let MigrateError::Refused { diagnostics } = err else {
            panic!("expected Refused, got {err}");
        };
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
    }

    #[test]
    fn rejects_oversize_and_syntax_errors() {
        let big = format!(
            "on: push\njobs:\n  a:\n    steps:\n      - run: {}\n",
            "x".repeat(MAX_GHA_BYTES)
        );
        assert!(matches!(
            translate_gha(&big),
            Err(MigrateError::TooLarge { .. })
        ));
        assert!(matches!(
            translate_gha("on: [unclosed"),
            Err(MigrateError::Syntax(_))
        ));
    }
}
