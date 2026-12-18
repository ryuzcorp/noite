//! Standalone CI workflow runs, required checks and the outage cutover doctor
//! preflight (grant bearer from NOITE_GRANT).

use std::fs;
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::http::{
    encode_component, parse_args, print_json, v2_connection, v2_get, v2_post, v2_post_ci_json,
    ParsedArgs, V2Connection,
};
use crate::project::{projects_path, sync_status_path};

/// `POST /api/v1/projects/{project_id}/ci/runs`.
pub(crate) fn ci_runs_path(project: &str) -> String {
    format!("/api/v1/projects/{}/ci/runs", encode_component(project))
}

/// `GET /api/v1/projects/{project_id}/ci/runs` with keyset pagination.
#[allow(dead_code)]
pub(crate) fn ci_runs_page_path(
    project: &str,
    cursor: &str,
    limit: &str,
) -> Result<String, String> {
    let mut parts: Vec<(&str, String)> = Vec::new();
    if !cursor.is_empty() {
        parts.push(("cursor", cursor.to_string()));
    }
    if !limit.is_empty() {
        let value: f64 = limit
            .trim()
            .parse()
            .map_err(|_| "--limit must be an integer 1-100".to_string())?;
        if !value.is_finite() || value.fract() != 0.0 || !(1.0..=100.0).contains(&value) {
            return Err("--limit must be an integer 1-100".into());
        }
        parts.push(("limit", (value as i64).to_string()));
    }
    let base = ci_runs_path(project);
    if parts.is_empty() {
        return Ok(base);
    }
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in &parts {
        serializer.append_pair(key, value);
    }
    Ok(format!("{base}?{}", serializer.finish()))
}

/// `GET /api/v1/projects/{project_id}/ci/runs/{run_id}`.
pub(crate) fn ci_run_path(project: &str, run: &str) -> String {
    format!("{}/{}", ci_runs_path(project), encode_component(run))
}

/// `GET .../log`.
pub(crate) fn ci_run_log_path(project: &str, run: &str) -> String {
    format!("{}/log", ci_run_path(project, run))
}

/// `POST .../rerun`.
pub(crate) fn ci_rerun_path(project: &str, run: &str) -> String {
    format!("{}/rerun", ci_run_path(project, run))
}

/// `POST .../cancel`.
#[allow(dead_code)]
pub(crate) fn ci_cancel_path(project: &str, run: &str) -> String {
    format!("{}/cancel", ci_run_path(project, run))
}

/// `GET .../statuses` — derived commit-status payloads for the pinned SHA.
#[allow(dead_code)]
pub(crate) fn ci_run_statuses_path(project: &str, run: &str) -> String {
    format!("{}/statuses", ci_run_path(project, run))
}

/// `GET/POST /api/v1/projects/{project_id}/ci/required-checks`.
pub(crate) fn ci_checks_path(project: &str) -> String {
    format!(
        "/api/v1/projects/{}/ci/required-checks",
        encode_component(project)
    )
}

/// `POST /api/v1/projects/{project_id}/ci/migrate`.
pub(crate) fn ci_migrate_path(project: &str) -> String {
    format!("/api/v1/projects/{}/ci/migrate", encode_component(project))
}

pub struct QueueFlags<'a> {
    pub sha: &'a str,
    pub trigger: &'a str,
    pub pr_number: &'a str,
    pub idempotency_key: &'a str,
}

fn parse_js_number(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(0.0);
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return u128::from_str_radix(hex, 16).ok().map(|n| n as f64);
    }
    trimmed.parse::<f64>().ok()
}

/// Queue body: the SHA is pinned, the trigger names how it was observed.
pub(crate) fn ci_queue_payload(flags: &QueueFlags<'_>) -> Result<Value, String> {
    if flags.sha.is_empty() {
        return Err("sha required: --sha <40-char commit>".into());
    }

    let mut pr_number: Option<f64> = None;
    if !flags.pr_number.is_empty() {
        let value = parse_js_number(flags.pr_number)
            .filter(|n| n.is_finite() && n.fract() == 0.0 && *n >= 1.0)
            .ok_or_else(|| "--pr-number must be a positive integer".to_string())?;
        pr_number = Some(value);
    }

    let mut obj = serde_json::Map::new();
    obj.insert("sha".into(), Value::String(flags.sha.to_string()));
    if !flags.trigger.is_empty() {
        obj.insert("trigger".into(), Value::String(flags.trigger.to_string()));
    }
    if let Some(number) = pr_number {
        let number = if number <= i64::MAX as f64 {
            serde_json::Number::from(number as i64)
        } else {
            serde_json::Number::from_f64(number)
                .ok_or_else(|| "--pr-number must be a positive integer".to_string())?
        };
        obj.insert("prNumber".into(), Value::Number(number));
    }
    if !flags.idempotency_key.is_empty() {
        obj.insert(
            "idempotencyKey".into(),
            Value::String(flags.idempotency_key.to_string()),
        );
    }

    Ok(Value::Object(obj))
}

/// Parse comma-separated check names; empty items parse to `[]`.
#[allow(dead_code)]
pub(crate) fn parse_check_names(csv: &str) -> Vec<String> {
    csv.split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(String::from)
        .collect()
}

fn is_terminal_run(status: &str) -> bool {
    matches!(status, "passed" | "failed" | "cancelled")
}

fn require_project(project: &str) -> Result<String, String> {
    if project.is_empty() {
        Err("project required: --project <id>".into())
    } else {
        Ok(project.to_string())
    }
}

fn connect(parsed: &ParsedArgs) -> Result<V2Connection, (u8, String)> {
    v2_connection(parsed.value("--runner-url")).map_err(|e| (1, e))
}

fn output(result: Result<Value, String>) -> Result<(), (u8, String)> {
    let data = result.map_err(|e| (1, e))?;
    print_json(&data)
}

fn format_js_number(value: f64) -> String {
    if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// One doctor probe result, as the cutover gate reads it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DoctorProbe {
    pub reachable: bool,
    pub blocking_error: Option<String>,
    pub mirror_lag_s: Option<f64>,
    pub pending_deliveries: Option<f64>,
    pub required_checks: Option<i64>,
}

/// The cutover preflight verdict: 0 ready, 1 not-ready (act on `failures`),
/// 2 the probe itself failed (transport/auth, not the cutover).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorVerdict {
    pub code: u8,
    pub failures: Vec<String>,
}

/// Pure cutover evaluation: unreachable runners and GitHub outages fail the
/// preflight with actionable lines; a clean sync passes.
pub(crate) fn evaluate_doctor(probe: &DoctorProbe) -> DoctorVerdict {
    if !probe.reachable {
        return DoctorVerdict {
            code: 2,
            failures: vec!["runner unreachable: check --runner-url and NOITE_GRANT".into()],
        };
    }

    let mut failures = Vec::new();

    if let Some(error) = &probe.blocking_error {
        if !error.is_empty() {
            failures.push(format!("github sync blocked: {error}"));
        }
    }

    let pending = probe.pending_deliveries.unwrap_or(0.0);
    if pending > 0.0 {
        failures.push(format!(
            "{} deliveries still owed reconciliation",
            format_js_number(pending)
        ));
    }

    let lag = probe.mirror_lag_s.unwrap_or(0.0);
    if lag > 300.0 {
        failures.push(format!(
            "mirror lag {}s exceeds 300s",
            format_js_number(lag)
        ));
    }

    if failures.is_empty() {
        DoctorVerdict { code: 0, failures }
    } else {
        DoctorVerdict { code: 1, failures }
    }
}

fn number_field(object: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    match object.get(key) {
        Some(Value::Number(number)) => number.as_f64(),
        _ => None,
    }
}

fn probe_doctor(connection: &V2Connection, project: &str) -> Result<DoctorProbe, String> {
    let projects = projects_path("", "1")?;
    v2_get(connection, &projects)?;

    let mut probe = DoctorProbe {
        reachable: true,
        ..DoctorProbe::default()
    };

    if !project.is_empty() {
        let sync = v2_get(connection, &sync_status_path(project))?;
        let checks = v2_get(connection, &ci_checks_path(project))?;

        let sync_obj = sync
            .as_object()
            .ok_or_else(|| "sync status was not an object".to_string())?;

        let blocking_error = match sync_obj.get("blockingError") {
            Some(Value::String(text)) => Some(text.clone()),
            Some(Value::Null) | None => None,
            Some(other) => Some(other.to_string()),
        };

        let checks_array = checks
            .get("checks")
            .and_then(Value::as_array)
            .ok_or_else(|| "required checks response was malformed".to_string())?;

        probe = DoctorProbe {
            reachable: true,
            blocking_error,
            mirror_lag_s: number_field(sync_obj, "mirrorLagS"),
            pending_deliveries: number_field(sync_obj, "pendingDeliveries"),
            required_checks: Some(checks_array.len() as i64),
        };
    }

    Ok(probe)
}

fn ci_usage() -> String {
    "Usage: noite ci <run|watch|logs|rerun|migrate> [options]".into()
}

pub fn run(args: &[String]) -> Result<(), (u8, String)> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err((2, ci_usage()));
    };
    if matches!(sub, "-h" | "--help" | "help") {
        println!("{}", ci_usage());
        return Ok(());
    }
    let rest = &args[1..];

    match sub {
        "run" => {
            let parsed = parse_args(
                rest,
                &[
                    "--project",
                    "--sha",
                    "--trigger",
                    "--pr-number",
                    "--idempotency-key",
                    "--runner-url",
                ],
                &[],
            )?;
            if parsed.help {
                println!("{}", ci_usage());
                return Ok(());
            }
            parsed.expect_positionals(&[])?;
            let conn = connect(&parsed)?;
            let payload = ci_queue_payload(&QueueFlags {
                sha: parsed.value("--sha"),
                trigger: parsed.value("--trigger"),
                pr_number: parsed.value("--pr-number"),
                idempotency_key: parsed.value("--idempotency-key"),
            })
            .map_err(|e| (1, e))?;
            let project = require_project(parsed.value("--project")).map_err(|e| (1, e))?;
            output(v2_post_ci_json(&conn, &ci_runs_path(&project), &payload))
        }
        "watch" => {
            let parsed = parse_args(rest, &["--project", "--runner-url"], &[])?;
            if parsed.help {
                println!("{}", ci_usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["run"])?;
            let conn = connect(&parsed)?;
            let project = require_project(parsed.value("--project")).map_err(|e| (1, e))?;
            let path = ci_run_path(&project, &pos[0]);

            for _ in 0..150 {
                let data = v2_get(&conn, &path).map_err(|e| (1, e))?;
                let status = data.get("status").and_then(Value::as_str).unwrap_or("");
                if is_terminal_run(status) {
                    print_json(&data)?;
                    if status != "passed" {
                        return Err((1, format!("run {status}: see logs for details")));
                    }
                    return Ok(());
                }
                thread::sleep(Duration::from_secs(2));
            }

            Err((1, "timed out waiting for the run (5 minutes)".into()))
        }
        "logs" => {
            let parsed = parse_args(rest, &["--project", "--runner-url"], &[])?;
            if parsed.help {
                println!("{}", ci_usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["run"])?;
            let conn = connect(&parsed)?;
            let project = require_project(parsed.value("--project")).map_err(|e| (1, e))?;
            output(v2_get(&conn, &ci_run_log_path(&project, &pos[0])))
        }
        "rerun" => {
            let parsed = parse_args(rest, &["--project", "--runner-url"], &[])?;
            if parsed.help {
                println!("{}", ci_usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["run"])?;
            let conn = connect(&parsed)?;
            let project = require_project(parsed.value("--project")).map_err(|e| (1, e))?;
            output(v2_post_ci_json(
                &conn,
                &ci_rerun_path(&project, &pos[0]),
                &Value::Object(Default::default()),
            ))
        }
        "migrate" => {
            let parsed = parse_args(rest, &["--project", "--file", "--runner-url"], &[])?;
            if parsed.help {
                println!("{}", ci_usage());
                return Ok(());
            }
            parsed.expect_positionals(&[])?;
            let conn = connect(&parsed)?;

            let file = parsed.value("--file");
            if file.is_empty() {
                return Err((1, "file required: --file <workflow.yml>".into()));
            }
            let bytes =
                fs::read(file).map_err(|cause| (1, format!("could not read {file}: {cause}")))?;
            let workflow = String::from_utf8_lossy(&bytes).into_owned();
            let payload = serde_json::json!({ "workflow": workflow });
            let project = require_project(parsed.value("--project")).map_err(|e| (1, e))?;
            output(v2_post(&conn, &ci_migrate_path(&project), &payload))
        }
        other => Err((2, format!("unknown ci command `{other}`\n{}", ci_usage()))),
    }
}

pub fn run_doctor(args: &[String]) -> Result<(), (u8, String)> {
    let parsed = parse_args(args, &["--project", "--runner-url"], &[])?;
    if parsed.help {
        println!("Usage: noite doctor [--project <id>] [--runner-url <url>]");
        return Ok(());
    }
    parsed.expect_positionals(&[])?;

    // Security validation and connection resolution happen before probing, so
    // a missing/invalid runner URL or grant is a normal command error.
    let conn = v2_connection(parsed.value("--runner-url")).map_err(|e| (1, e))?;
    let project = parsed.value("--project");

    let probe = probe_doctor(&conn, project).unwrap_or_default();
    let verdict = evaluate_doctor(&probe);

    for line in &verdict.failures {
        println!("{line}");
    }

    if verdict.code == 0 {
        let suffix = match probe.required_checks {
            Some(count) => format!(" ({count} required checks)"),
            None => String::new(),
        };
        println!("ready{suffix}");
        Ok(())
    } else {
        Err((verdict.code, String::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ci_paths_escape_ids_and_nest_resources() {
        assert_eq!(ci_runs_path("p1"), "/api/v1/projects/p1/ci/runs");
        assert_eq!(
            ci_run_path("p/1", "r/1"),
            "/api/v1/projects/p%2F1/ci/runs/r%2F1"
        );
        assert_eq!(
            ci_run_log_path("p/1", "r/1"),
            "/api/v1/projects/p%2F1/ci/runs/r%2F1/log"
        );
        assert_eq!(
            ci_rerun_path("p/1", "r/1"),
            "/api/v1/projects/p%2F1/ci/runs/r%2F1/rerun"
        );
        assert_eq!(
            ci_cancel_path("p/1", "r/1"),
            "/api/v1/projects/p%2F1/ci/runs/r%2F1/cancel"
        );
        assert_eq!(
            ci_run_statuses_path("p/1", "r/1"),
            "/api/v1/projects/p%2F1/ci/runs/r%2F1/statuses"
        );
        assert_eq!(
            ci_checks_path("p1"),
            "/api/v1/projects/p1/ci/required-checks"
        );
        assert_eq!(ci_migrate_path("p1"), "/api/v1/projects/p1/ci/migrate");
    }

    #[test]
    fn ci_runs_page_path_paginates_with_cursor_and_clamped_limit() {
        assert_eq!(
            ci_runs_page_path("p1", "", "").unwrap(),
            "/api/v1/projects/p1/ci/runs"
        );
        assert_eq!(
            ci_runs_page_path("p1", "c", "5").unwrap(),
            "/api/v1/projects/p1/ci/runs?cursor=c&limit=5"
        );
        assert_eq!(
            ci_runs_page_path("p1", "", "0").unwrap_err(),
            "--limit must be an integer 1-100"
        );
        assert_eq!(
            ci_runs_page_path("p1", "", "101").unwrap_err(),
            "--limit must be an integer 1-100"
        );
    }

    #[test]
    fn ci_queue_payload_requires_sha_and_shapes_optional_fields() {
        assert_eq!(
            ci_queue_payload(&QueueFlags {
                sha: "",
                trigger: "",
                pr_number: "",
                idempotency_key: "",
            })
            .unwrap_err(),
            "sha required: --sha <40-char commit>"
        );

        let sha = "a".repeat(40);
        let payload = ci_queue_payload(&QueueFlags {
            sha: &sha,
            trigger: "pull_request",
            pr_number: "42",
            idempotency_key: "k",
        })
        .unwrap();
        assert_eq!(
            payload,
            json!({
                "sha": sha,
                "trigger": "pull_request",
                "prNumber": 42,
                "idempotencyKey": "k"
            })
        );

        assert_eq!(
            ci_queue_payload(&QueueFlags {
                sha: &sha,
                trigger: "",
                pr_number: "0",
                idempotency_key: "",
            })
            .unwrap_err(),
            "--pr-number must be a positive integer"
        );
        assert_eq!(
            ci_queue_payload(&QueueFlags {
                sha: &sha,
                trigger: "",
                pr_number: "-1",
                idempotency_key: "",
            })
            .unwrap_err(),
            "--pr-number must be a positive integer"
        );
    }

    #[test]
    fn parse_check_names_splits_and_drops_empties() {
        assert_eq!(parse_check_names("lint, test,, "), vec!["lint", "test"]);
        assert!(parse_check_names("").is_empty());
    }

    #[test]
    fn evaluate_doctor_reports_unreachable_clean_and_blocked() {
        assert_eq!(
            evaluate_doctor(&DoctorProbe {
                reachable: false,
                ..DoctorProbe::default()
            }),
            DoctorVerdict {
                code: 2,
                failures: vec!["runner unreachable: check --runner-url and NOITE_GRANT".into()],
            }
        );

        assert_eq!(
            evaluate_doctor(&DoctorProbe {
                reachable: true,
                blocking_error: Some(String::new()),
                mirror_lag_s: Some(12.0),
                pending_deliveries: Some(0.0),
                required_checks: Some(2),
            }),
            DoctorVerdict {
                code: 0,
                failures: vec![],
            }
        );

        assert_eq!(
            evaluate_doctor(&DoctorProbe {
                reachable: true,
                blocking_error: Some("connection refused".into()),
                mirror_lag_s: Some(400.0),
                pending_deliveries: Some(3.0),
                required_checks: None,
            }),
            DoctorVerdict {
                code: 1,
                failures: vec![
                    "github sync blocked: connection refused".into(),
                    "3 deliveries still owed reconciliation".into(),
                    "mirror lag 400s exceeds 300s".into(),
                ],
            }
        );
    }
}
