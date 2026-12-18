//! Runner v2 project commands: project/deployment reads plus production
//! deploy, rollback and sync-status (grant bearer from NOITE_GRANT).

use serde_json::Value;

use crate::http::{
    encode_component, parse_args, print_json, v2_connection, v2_get, v2_post, ParsedArgs,
};

/// `GET /api/v1/projects` with keyset pagination. `limit` is the raw flag:
/// empty omits it, otherwise it must be an integer 1-100.
pub(crate) fn projects_path(cursor: &str, limit: &str) -> Result<String, String> {
    let mut parts: Vec<(&str, String)> = Vec::new();
    if !cursor.is_empty() {
        parts.push(("cursor", cursor.to_string()));
    }
    if !limit.is_empty() {
        let n = parse_limit(limit)?;
        parts.push(("limit", n.to_string()));
    }
    if parts.is_empty() {
        return Ok("/api/v1/projects".into());
    }
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in &parts {
        serializer.append_pair(key, value);
    }
    Ok(format!("/api/v1/projects?{}", serializer.finish()))
}

fn parse_limit(raw: &str) -> Result<i64, String> {
    let value: f64 = raw
        .trim()
        .parse()
        .map_err(|_| "--limit must be an integer 1-100".to_string())?;
    if !value.is_finite() || value.fract() != 0.0 || !(1.0..=100.0).contains(&value) {
        return Err("--limit must be an integer 1-100".into());
    }
    Ok(value as i64)
}

/// `GET /api/v1/projects/{project_id}`.
pub(crate) fn project_path(id: &str) -> String {
    format!("/api/v1/projects/{}", encode_component(id))
}

/// `GET /api/v1/projects/{project_id}/deployments/{deployment_id}`.
pub(crate) fn deployment_path(project: &str, deployment: &str) -> String {
    format!(
        "{}/deployments/{}",
        project_path(project),
        encode_component(deployment)
    )
}

/// `GET .../deployments/{deployment_id}/log`.
pub(crate) fn deployment_log_path(project: &str, deployment: &str) -> String {
    format!("{}/log", deployment_path(project, deployment))
}

/// `POST /api/v1/projects/{project_id}/deployments`.
pub(crate) fn deploy_trigger_path(project: &str) -> String {
    format!("{}/deployments", project_path(project))
}

/// `POST /api/v1/projects/{project_id}/rollback`.
pub(crate) fn rollback_path(project: &str) -> String {
    format!("{}/rollback", project_path(project))
}

/// `GET /api/v1/projects/{project_id}/sync-status`.
pub(crate) fn sync_status_path(project: &str) -> String {
    format!("{}/sync-status", project_path(project))
}

fn require_project(project: &str) -> Result<String, String> {
    if project.is_empty() {
        Err("project required: positional <project>".into())
    } else {
        Ok(project.to_string())
    }
}

fn deploy_payload(project: &str, sha: &str, idempotency_key: &str) -> Result<Value, String> {
    require_project(project)?;
    let sha = sha.trim();
    if sha.is_empty() {
        return Err("sha required: positional <sha>".into());
    }
    let mut obj = serde_json::Map::new();
    obj.insert("sha".into(), Value::String(sha.to_string()));
    if !idempotency_key.is_empty() {
        obj.insert(
            "idempotencyKey".into(),
            Value::String(idempotency_key.to_string()),
        );
    }
    Ok(Value::Object(obj))
}

fn rollback_payload(project: &str, sha: &str) -> Result<Value, String> {
    require_project(project)?;
    let sha = sha.trim();
    if sha.is_empty() {
        return Err("sha required: positional <sha>".into());
    }
    let mut obj = serde_json::Map::new();
    obj.insert("sha".into(), Value::String(sha.to_string()));
    Ok(Value::Object(obj))
}

fn connect(parsed: &ParsedArgs) -> Result<crate::http::V2Connection, (u8, String)> {
    v2_connection(parsed.value("--runner-url")).map_err(|e| (1, e))
}

fn usage() -> String {
    "Usage: noite project <list|get|deploy-status|deploy-log|deploy|rollback|sync-status> [options]"
        .into()
}

pub fn run(args: &[String]) -> Result<(), (u8, String)> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err((2, usage()));
    };
    if matches!(sub, "-h" | "--help" | "help") {
        println!("{}", usage());
        return Ok(());
    }
    let rest = &args[1..];

    match sub {
        "list" => {
            let parsed = parse_args(rest, &["--cursor", "--limit", "--runner-url"], &[])?;
            if parsed.help {
                println!("{}", usage());
                return Ok(());
            }
            parsed.expect_positionals(&[])?;
            let conn = connect(&parsed)?;
            let path = projects_path(parsed.value("--cursor"), parsed.value("--limit"))
                .map_err(|e| (1, e))?;
            let data = v2_get(&conn, &path).map_err(|e| (1, e))?;
            print_json(&data)
        }
        "get" => {
            let parsed = parse_args(rest, &["--runner-url"], &[])?;
            if parsed.help {
                println!("{}", usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["project"])?;
            let conn = connect(&parsed)?;
            let data = v2_get(&conn, &project_path(&pos[0])).map_err(|e| (1, e))?;
            print_json(&data)
        }
        "deploy-status" => {
            let parsed = parse_args(rest, &["--runner-url"], &[])?;
            if parsed.help {
                println!("{}", usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["deployment", "project"])?;
            let conn = connect(&parsed)?;
            let data = v2_get(&conn, &deployment_path(&pos[1], &pos[0])).map_err(|e| (1, e))?;
            print_json(&data)
        }
        "deploy-log" => {
            let parsed = parse_args(rest, &["--runner-url"], &[])?;
            if parsed.help {
                println!("{}", usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["deployment", "project"])?;
            let conn = connect(&parsed)?;
            let data = v2_get(&conn, &deployment_log_path(&pos[1], &pos[0])).map_err(|e| (1, e))?;
            print_json(&data)
        }
        "deploy" => {
            let parsed = parse_args(rest, &["--idempotency-key", "--runner-url"], &[])?;
            if parsed.help {
                println!("{}", usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["sha", "project"])?;
            let conn = connect(&parsed)?;
            let path = deploy_trigger_path(&pos[1]);
            let payload = deploy_payload(&pos[1], &pos[0], parsed.value("--idempotency-key"))
                .map_err(|e| (1, e))?;
            let data = v2_post(&conn, &path, &payload).map_err(|e| (1, e))?;
            print_json(&data)
        }
        "rollback" => {
            let parsed = parse_args(rest, &["--runner-url"], &[])?;
            if parsed.help {
                println!("{}", usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["sha", "project"])?;
            let conn = connect(&parsed)?;
            let path = rollback_path(&pos[1]);
            let payload = rollback_payload(&pos[1], &pos[0]).map_err(|e| (1, e))?;
            let data = v2_post(&conn, &path, &payload).map_err(|e| (1, e))?;
            print_json(&data)
        }
        "sync-status" => {
            let parsed = parse_args(rest, &["--runner-url"], &[])?;
            if parsed.help {
                println!("{}", usage());
                return Ok(());
            }
            let pos = parsed.expect_positionals(&["project"])?;
            let conn = connect(&parsed)?;
            let data = v2_get(&conn, &sync_status_path(&pos[0])).map_err(|e| (1, e))?;
            print_json(&data)
        }
        other => Err((2, format!("unknown project command `{other}`\n{}", usage()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn projects_path_omits_empty_params_and_validates_limit() {
        assert_eq!(projects_path("", "").unwrap(), "/api/v1/projects");
        assert_eq!(
            projects_path("b", "10").unwrap(),
            "/api/v1/projects?cursor=b&limit=10"
        );
        assert_eq!(
            projects_path("", "0").unwrap_err(),
            "--limit must be an integer 1-100"
        );
        assert_eq!(
            projects_path("", "101").unwrap_err(),
            "--limit must be an integer 1-100"
        );
        assert_eq!(
            projects_path("", "many").unwrap_err(),
            "--limit must be an integer 1-100"
        );
    }

    #[test]
    fn ids_are_url_encoded() {
        assert_eq!(project_path("a/b"), "/api/v1/projects/a%2Fb");
        assert_eq!(
            deployment_path("p", "d/x"),
            "/api/v1/projects/p/deployments/d%2Fx"
        );
        assert_eq!(
            deployment_log_path("p", "d"),
            "/api/v1/projects/p/deployments/d/log"
        );
    }

    #[test]
    fn deploy_rollback_and_sync_status_route_names() {
        assert_eq!(deploy_trigger_path("p1"), "/api/v1/projects/p1/deployments");
        assert_eq!(
            deploy_trigger_path("a/b"),
            "/api/v1/projects/a%2Fb/deployments"
        );
        assert_eq!(rollback_path("p1"), "/api/v1/projects/p1/rollback");
        assert_eq!(sync_status_path("p1"), "/api/v1/projects/p1/sync-status");
    }

    #[test]
    fn status_and_log_address_attempt_ids_opaquely() {
        let attempt = "9f3a2c1e-0000-4000-8000-000000000000";
        assert_eq!(
            deployment_path("p1", attempt),
            format!("/api/v1/projects/p1/deployments/{attempt}")
        );
        assert_eq!(
            deployment_log_path("p1", attempt),
            format!("/api/v1/projects/p1/deployments/{attempt}/log")
        );
    }

    #[test]
    fn deploy_payload_trims_sha_and_adds_idempotency_key_only_when_set() {
        assert_eq!(
            deploy_payload("p1", "  abc123  ", "").unwrap(),
            json!({"sha": "abc123"})
        );
        assert_eq!(
            deploy_payload("p1", "abc123", "key-1").unwrap(),
            json!({"sha": "abc123", "idempotencyKey": "key-1"})
        );
        assert_eq!(
            deploy_payload("", "abc123", "").unwrap_err(),
            "project required: positional <project>"
        );
        assert_eq!(
            deploy_payload("p1", "  ", "").unwrap_err(),
            "sha required: positional <sha>"
        );
    }

    #[test]
    fn rollback_payload_requires_project_and_sha() {
        assert_eq!(
            rollback_payload("p1", "abc123").unwrap(),
            json!({"sha": "abc123"})
        );
        assert_eq!(
            rollback_payload("p1", "").unwrap_err(),
            "sha required: positional <sha>"
        );
    }
}
