//! Standalone-run spec parsing (stack spec §8.1): one validated view over the
//! repo's `noite.ci.yaml`, parsed by the same [`ryuz_workflow`] crate the
//! deploy pipeline runs, so a standalone run and a deploy-time workflow can
//! never disagree about what the file means.
//!
//! Standalone checks require no `dist/`: unlike the deploy lane (which fails
//! a workflow that produces no `dist/`), a check run passes when every job
//! is green, and each green job records a required-check pass under its own
//! name for the run's exact SHA.

/// Longest accepted `noite.ci.yaml`, in bytes (matches the deploy lane).
pub const MAX_CI_YAML_BYTES: usize = 64 * 1024;

/// One job as the runner will execute it: name plus step count. Matrix
/// members expand in place (file order kept), so each member is its own
/// required-check identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSpec {
    pub name: String,
    pub steps: usize,
}

/// The validated standalone view: workflow display name plus jobs in file
/// order. Construct only via [`parse_ci_yaml`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandaloneSpec {
    pub workflow_name: Option<String>,
    pub jobs: Vec<JobSpec>,
}

/// Parse and validate a `noite.ci.yaml` document for a standalone run.
/// Unknown keys, `${{ … }}` expressions, and oversize documents are
/// fail-closed errors naming the offending path — the same errors a deploy
/// would hit, surfaced before anything is queued.
pub fn parse_ci_yaml(contents: &str) -> Result<StandaloneSpec, String> {
    if contents.len() > MAX_CI_YAML_BYTES {
        return Err(format!(
            "noite.ci.yaml is {} bytes, max is {MAX_CI_YAML_BYTES}",
            contents.len()
        ));
    }
    let workflow = ryuz_workflow::parse(contents).map_err(|e| {
        format!(
            "noite.ci.yaml is invalid: {}",
            bounded_error(&e.to_string())
        )
    })?;
    if workflow.jobs.is_empty() {
        return Err("noite.ci.yaml declares no jobs".to_string());
    }
    Ok(StandaloneSpec {
        workflow_name: workflow.name,
        jobs: workflow
            .jobs
            .iter()
            .map(|job| JobSpec {
                name: job.name.clone(),
                steps: job.steps.len(),
            })
            .collect(),
    })
}

/// Parse errors name the offending path, but a hostile document can make the
/// echoed key arbitrarily long: bound what travels into run rows and logs.
pub(crate) fn bounded_error(raw: &str) -> String {
    const MAX_PARSE_ERROR_CHARS: usize = 500;
    let flat: String = raw
        .chars()
        .map(|c| match c {
            '\r' | '\n' | '\u{0b}' | '\u{0c}' | '\u{85}' | '\u{2028}' | '\u{2029}' => ' ',
            other => other,
        })
        .collect();
    if flat.chars().count() > MAX_PARSE_ERROR_CHARS {
        let cut: String = flat.chars().take(MAX_PARSE_ERROR_CHARS).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE: &str = "jobs:\n  lint:\n    steps:\n      - run: bun run lint\n  test:\n    steps:\n      - run: bun test\n      - run: bun run build\n";

    #[test]
    fn parses_jobs_in_file_order() {
        let spec = parse_ci_yaml(SIMPLE).expect("valid yaml parses");
        assert_eq!(spec.workflow_name, None);
        assert_eq!(
            spec.jobs,
            vec![
                JobSpec {
                    name: "lint".to_string(),
                    steps: 1,
                },
                JobSpec {
                    name: "test".to_string(),
                    steps: 2,
                },
            ]
        );
    }

    #[test]
    fn keeps_the_workflow_display_name() {
        let spec = parse_ci_yaml("name: nightly\njobs:\n  a:\n    steps:\n      - run: bun test\n")
            .expect("named workflow parses");
        assert_eq!(spec.workflow_name.as_deref(), Some("nightly"));
    }

    #[test]
    fn rejects_unknown_keys_with_their_path() {
        let err =
            parse_ci_yaml("jobs:\n  a:\n    steps:\n      - run: bun test\n        if: false\n")
                .expect_err("unknown step key must fail");
        assert!(err.contains("jobs.a.steps[0]"), "{err}");
    }

    #[test]
    fn rejects_an_empty_job_map() {
        let err = parse_ci_yaml("jobs: {}\n").expect_err("no jobs must fail");
        assert!(err.contains("no jobs"), "{err}");
    }

    #[test]
    fn rejects_oversize_documents() {
        let big = format!(
            "jobs:\n  a:\n    steps:\n      - run: {}\n",
            "x".repeat(MAX_CI_YAML_BYTES)
        );
        let err = parse_ci_yaml(&big).expect_err("oversize must fail");
        assert!(err.contains("max is"), "{err}");
    }

    #[test]
    fn triggers_round_trip_through_the_run_type() {
        use crate::workflows::run::WorkflowTrigger;
        for trigger in [
            WorkflowTrigger::Push,
            WorkflowTrigger::LocalBranch,
            WorkflowTrigger::Manual,
            WorkflowTrigger::PullRequest,
        ] {
            assert_eq!(WorkflowTrigger::parse(trigger.as_str()), Some(trigger));
        }
        assert_eq!(WorkflowTrigger::parse("cron"), None);
    }
}

#[cfg(test)]
mod bounded_error_tests {
    use super::*;

    /// A hostile unknown key is bounded: the path survives for diagnosis,
    /// the megabytes of key do not travel into run rows or logs, and no
    /// raw line break forges extra log lines.
    #[test]
    fn unknown_key_echo_is_bounded_and_single_line() {
        // Long enough to exceed the bound, short enough to stay a valid
        // YAML key (a 10 KiB key breaks the YAML scan itself).
        let big_key = "k".repeat(600);
        let err = parse_ci_yaml(&format!(
            "jobs:\n  a:\n    steps:\n      - run: x\n    {big_key}: 1\n"
        ))
        .unwrap_err();
        assert!(err.contains("unknown key"), "{err}");
        assert!(err.len() < 700, "len {}", err.len());
        assert!(!err.contains(&big_key), "key echoed");
        assert!(!err.contains('\n'), "multiline");
    }

    /// A short error passes through intact.
    #[test]
    fn short_errors_pass_through() {
        assert_eq!(
            bounded_error("noite.ci.yaml declares no jobs"),
            "noite.ci.yaml declares no jobs"
        );
    }
}
