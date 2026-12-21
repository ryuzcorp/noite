//! Instance-originated mail: `POST /api/v1/email/send`.
//!
//! Operator principals (service principals such as Outer's) send one message
//! through the operator SMTP relay. Unlike project mail this is not tied to
//! a project: the sender domain is pinned to an operator allowlist
//! (`NOITE_INSTANCE_EMAIL_FROM_DOMAINS`, defaulting to `NOITE_EMAIL_DOMAIN`)
//! and the send counts against a per-instance monthly + per-minute budget
//! that is separate from every project's quota. Each send is audit-logged
//! without the subject or body.

use std::collections::HashMap;

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use base64::Engine as _;
use chrono::{Datelike, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::v1::V1RouteExt;
use crate::authority::{self, Access, Resource, Scope};
use crate::{email, AppState};

/// The canonical wire casing for one allowlisted extra header, keyed by its
/// lowercase form. The body is a JSON object, so `X-Outer-App` next to
/// `x-outer-app` would otherwise both be emitted; names are matched
/// case-insensitively, case-variant duplicates are refused, and the
/// canonical form is what goes on the wire. Covers what Outer sends today:
/// one-click unsubscribes on alert mail, and the per-app tag on notify mail.
fn canonical_header_name(lower: &str) -> Option<&'static str> {
    match lower {
        "list-unsubscribe" => Some("List-Unsubscribe"),
        "list-unsubscribe-post" => Some("List-Unsubscribe-Post"),
        "reply-to" => Some("Reply-To"),
        "x-outer-app" => Some("X-Outer-App"),
        _ => None,
    }
}

const LOG_RETENTION_DAYS: i64 = 30;
const MAX_NAME_CHARS: usize = 200;
const MAX_SUBJECT_BYTES: usize = 998;
const MAX_TEXT_BYTES: usize = 1024 * 1024;
const MAX_HTML_BYTES: usize = 4 * 1024 * 1024;
const MAX_HEADER_VALUE_CHARS: usize = 2000;

/// Route table for this module. The parent merges it into the combined
/// `/api/v1` router; it carries no auth of its own — the runner's scoped-grant
/// middleware places [`Access`] in `Extension` before these run.
pub fn router() -> Router<AppState> {
    Router::new().v1_route("/email/send", post(instance_send_handler))
}

/// OpenAPI surface of this module: the REST path plus the schemas it serves.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(instance_send_handler),
    components(schemas(InstanceEmailFrom, InstanceEmailBody, InstanceEmailSent, ErrorBody))
)]
pub(super) struct InstanceEmailApi;

/// The sender identity: a display name plus an allowlisted-domain address.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct InstanceEmailFrom {
    /// Display name, e.g. `Outer`.
    pub name: String,
    /// Sender address; its domain must be allowlisted.
    pub address: String,
}

/// `POST /api/v1/email/send` JSON body.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct InstanceEmailBody {
    /// Sender identity (name + address).
    pub from: InstanceEmailFrom,
    /// The single recipient.
    pub to: String,
    /// Subject line.
    pub subject: String,
    /// Plain-text body.
    pub text: String,
    /// Optional HTML alternative.
    #[serde(default)]
    pub html: Option<String>,
    /// Optional extra headers (allowlisted names only).
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

/// `200` body for an accepted send.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct InstanceEmailSent {
    pub ok: bool,
    #[serde(rename = "messageId")]
    pub message_id: String,
}

/// The `{code, message}` shape every refusal on this route renders (which
/// the transport edge passes through untouched).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

/// One typed refusal: `{code, message}` JSON, which the transport edge
/// passes through untouched.
fn refusal(status: StatusCode, code: &str, message: String) -> Response {
    (
        status,
        Json(serde_json::json!({ "code": code, "message": message })),
    )
        .into_response()
}

fn has_line_break(value: &str) -> bool {
    value.contains(['\r', '\n'])
}

/// The fixed first line of every audit outcome: never the subject or body.
async fn audit_send(state: &AppState, access: &Access, outcome: &str) {
    if let Err(e) = authority::write_audit(
        &state.pool,
        &authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "email.instance.send".to_string(),
            project_id: None,
            target_id: None,
            sha: None,
            scopes: vec![Scope::InstanceEmail],
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(error = %e, "instance email audit write failed");
    }
}

/// RFC 2047-encode a header word when it is not plain ASCII.
fn header_word(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| (0x20..0x7f).contains(&b) && b != b'?' && b != b'=' && b != b'_')
    {
        value.to_string()
    } else {
        format!(
            "=?UTF-8?B?{}?=",
            base64::engine::general_purpose::STANDARD.encode(value.as_bytes())
        )
    }
}

/// Format a display name for a `From:` header: plain names pass through
/// (quoted when they carry ASCII specials), anything else becomes one bare
/// RFC 2047 encoded-word. An encoded-word must never be quoted — MUAs
/// render the quotes literally. The caller already refused line breaks, so
/// quoting cannot smuggle a header.
fn format_display_name(name: &str) -> String {
    if name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b' ' || b == b'-' || b == b'.')
    {
        name.to_string()
    } else if name.is_ascii() {
        format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        header_word(name)
    }
}

fn encode_body(text: &str) -> (&'static str, String) {
    if text.is_ascii() {
        ("7bit", text.replace("\r\n", "\n").replace('\n', "\r\n"))
    } else {
        let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        let mut out = String::with_capacity(encoded.len() + encoded.len() / 38);
        for chunk in encoded.as_bytes().chunks(76) {
            out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
            out.push_str("\r\n");
        }
        ("base64", out)
    }
}

/// The validated inputs to one instance message.
struct MimeInput<'a> {
    from_name: &'a str,
    from_address: &'a str,
    to: &'a str,
    subject: &'a str,
    text: &'a str,
    html: Option<&'a str>,
    headers: &'a [(String, String)],
    operation_id: &'a str,
}

/// Build the RFC 5322 message: text-only is a single `text/plain` part, an
/// `html` body becomes `multipart/alternative`. Every header value was
/// validated line-break-free before this runs.
fn build_mime(input: &MimeInput<'_>) -> Vec<u8> {
    let from_domain = input
        .from_address
        .rsplit_once('@')
        .map(|(_, domain)| domain)
        .unwrap_or("localhost");
    let mut raw = String::new();
    raw.push_str(&format!(
        "From: {} <{}>\r\n",
        format_display_name(input.from_name),
        input.from_address
    ));
    raw.push_str(&format!("To: {}\r\n", input.to));
    raw.push_str(&format!("Subject: {}\r\n", header_word(input.subject)));
    raw.push_str(&format!("Date: {}\r\n", Utc::now().to_rfc2822()));
    raw.push_str(&format!(
        "Message-ID: <instance-{}@{from_domain}>\r\n",
        input.operation_id
    ));
    raw.push_str("MIME-Version: 1.0\r\n");
    for (name, value) in input.headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    match input.html {
        None => {
            let (encoding, body) = encode_body(input.text);
            raw.push_str("Content-Type: text/plain; charset=utf-8\r\n");
            raw.push_str(&format!("Content-Transfer-Encoding: {encoding}\r\n\r\n"));
            raw.push_str(&body);
        }
        Some(html) => {
            let boundary = format!("noite-instance-{}", input.operation_id);
            raw.push_str(&format!(
                "Content-Type: multipart/alternative; boundary=\"{boundary}\"\r\n\r\n"
            ));
            let (text_encoding, text_body) = encode_body(input.text);
            raw.push_str(&format!("--{boundary}\r\n"));
            raw.push_str("Content-Type: text/plain; charset=utf-8\r\n");
            raw.push_str(&format!(
                "Content-Transfer-Encoding: {text_encoding}\r\n\r\n"
            ));
            raw.push_str(&text_body);
            raw.push_str(&format!("\r\n--{boundary}\r\n"));
            let (html_encoding, html_body) = encode_body(html);
            raw.push_str("Content-Type: text/html; charset=utf-8\r\n");
            raw.push_str(&format!(
                "Content-Transfer-Encoding: {html_encoding}\r\n\r\n"
            ));
            raw.push_str(&html_body);
            raw.push_str(&format!("\r\n--{boundary}--\r\n"));
        }
    }
    if !raw.ends_with("\r\n") {
        raw.push_str("\r\n");
    }
    raw.into_bytes()
}

/// Seconds until the next UTC month: a spent monthly budget lifts on the
/// first of the month, not at midnight.
fn secs_until_next_month_utc(now: chrono::DateTime<Utc>) -> u64 {
    let first_next = if now.month() == 12 {
        chrono::NaiveDate::from_ymd_opt(now.year() + 1, 1, 1)
    } else {
        chrono::NaiveDate::from_ymd_opt(now.year(), now.month() + 1, 1)
    };
    first_next
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc())
        .map(|midnight| (midnight - now).num_seconds().max(1) as u64)
        .unwrap_or(60)
}

#[utoipa::path(
    post,
    path = "/api/v1/email/send",
    request_body = InstanceEmailBody,
    responses(
        (status = 200, description = "Message accepted by the relay", body = InstanceEmailSent),
        (status = 400, description = "Invalid argument", body = ErrorBody),
        (status = 401, description = "Missing or unknown bearer"),
        (status = 403, description = "Grant does not hold instance:email"),
        (status = 422, description = "Recipient permanently rejected", body = ErrorBody),
        (status = 429, description = "Instance budget spent; Retry-After carries the wait", body = ErrorBody),
        (status = 502, description = "Relay submission failed", body = ErrorBody),
        (status = 503, description = "Email is not configured", body = ErrorBody),
    ),
    security(("grant" = []))
)]
async fn instance_send_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    body: Bytes,
) -> Response {
    if !matches!(access.resource, Resource::Instance)
        || !access.allows(Scope::InstanceEmail, None, None)
    {
        audit_send(&state, &access, "denied").await;
        return refusal(
            StatusCode::FORBIDDEN,
            "forbidden",
            "sending instance mail requires the instance:email scope".to_string(),
        );
    }
    if !state.config.void_proxy.instance_email_enabled() {
        return refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "mail_not_configured",
            "email sending is not configured".to_string(),
        );
    }
    let Some(params) = email::instance_smtp_params(&state.config) else {
        return refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "mail_not_configured",
            "email sending is not configured".to_string(),
        );
    };
    let parsed: InstanceEmailBody = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return refusal(
                StatusCode::BAD_REQUEST,
                "invalid_argument",
                "body must be JSON with from {name, address}, to, subject and text".to_string(),
            );
        }
    };
    let Some(to_box) = email::parse_mailbox(&parsed.to) else {
        return refusal(
            StatusCode::BAD_REQUEST,
            "invalid_argument",
            "to is not an email address".to_string(),
        );
    };
    let to = to_box.address;
    let Some(from_box) = email::parse_mailbox(&parsed.from.address) else {
        return refusal(
            StatusCode::BAD_REQUEST,
            "invalid_argument",
            "from.address is not an email address".to_string(),
        );
    };
    let from_address = from_box.address;
    let from_domain = from_box.domain;
    if !state
        .config
        .void_proxy
        .effective_instance_email_from_domains()
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&from_domain))
    {
        return refusal(
            StatusCode::BAD_REQUEST,
            "invalid_argument",
            "from.address is not on an allowlisted sending domain".to_string(),
        );
    }
    let from_name = parsed.from.name.trim().to_string();
    if from_name.is_empty()
        || from_name.chars().count() > MAX_NAME_CHARS
        || has_line_break(&from_name)
    {
        return refusal(
            StatusCode::BAD_REQUEST,
            "invalid_argument",
            "from.name must be 1-200 characters with no line breaks".to_string(),
        );
    }
    if parsed.subject.is_empty()
        || parsed.subject.len() > MAX_SUBJECT_BYTES
        || has_line_break(&parsed.subject)
    {
        return refusal(
            StatusCode::BAD_REQUEST,
            "invalid_argument",
            "subject must be 1-998 bytes with no line breaks".to_string(),
        );
    }
    if parsed.text.is_empty() || parsed.text.len() > MAX_TEXT_BYTES {
        return refusal(
            StatusCode::BAD_REQUEST,
            "invalid_argument",
            "text must be 1 byte to 1 MiB".to_string(),
        );
    }
    if let Some(html) = parsed.html.as_deref() {
        if html.is_empty() || html.len() > MAX_HTML_BYTES {
            return refusal(
                StatusCode::BAD_REQUEST,
                "invalid_argument",
                "html must be 1 byte to 4 MiB".to_string(),
            );
        }
    }
    let mut extra: Vec<(String, String)> = Vec::with_capacity(parsed.headers.len());
    let mut seen: Vec<String> = Vec::with_capacity(parsed.headers.len());
    for (name, value) in &parsed.headers {
        let lower = name.to_ascii_lowercase();
        let Some(canonical) = canonical_header_name(&lower) else {
            return refusal(
                StatusCode::BAD_REQUEST,
                "invalid_argument",
                format!("header {name:?} is not allowlisted"),
            );
        };
        if seen.contains(&lower) {
            return refusal(
                StatusCode::BAD_REQUEST,
                "invalid_argument",
                format!("header {name:?} duplicates another header"),
            );
        }
        seen.push(lower);
        if value.chars().count() > MAX_HEADER_VALUE_CHARS || has_line_break(value) {
            return refusal(
                StatusCode::BAD_REQUEST,
                "invalid_argument",
                format!("header {name:?} must be at most 2000 characters with no line breaks"),
            );
        }
        extra.push((canonical.to_string(), value.clone()));
    }
    let raw = build_mime(&MimeInput {
        from_name: &from_name,
        from_address: &from_address,
        to: &to,
        subject: &parsed.subject,
        text: &parsed.text,
        html: parsed.html.as_deref(),
        headers: &extra,
        operation_id: &crate::models::new_id(),
    });
    if raw.len() > email::MAX_MIME_BYTES {
        return refusal(
            StatusCode::BAD_REQUEST,
            "invalid_argument",
            "message exceeds the 5 MiB limit".to_string(),
        );
    }
    if email::validate_mime_safety(&raw).is_err() {
        return refusal(
            StatusCode::BAD_REQUEST,
            "invalid_argument",
            "message failed MIME safety checks".to_string(),
        );
    }

    let operation_id = crate::models::new_id();
    let now = Utc::now();
    let now_iso = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    // Reservation under one write lock: the budget read and the attempt row
    // land atomically, so concurrent sends cannot both slip under the cap.
    let mut tx = match authority::begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error = %e, "instance email transaction failed");
            return refusal(
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                "email store unavailable".to_string(),
            );
        }
    };
    let month_start = Utc
        .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .unwrap_or(now)
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let minute_cutoff =
        (now - chrono::Duration::seconds(60)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let month_attempts: i64 =
        match sqlx::query_scalar("SELECT COUNT(*) FROM instance_email_log WHERE timestamp >= ?")
            .bind(&month_start)
            .fetch_one(&mut *tx)
            .await
        {
            Ok(count) => count,
            Err(e) => {
                tracing::error!(error = %e, "instance email quota read failed");
                return refusal(
                    StatusCode::BAD_GATEWAY,
                    "upstream_error",
                    "email store unavailable".to_string(),
                );
            }
        };
    let minute_attempts: i64 =
        match sqlx::query_scalar("SELECT COUNT(*) FROM instance_email_log WHERE timestamp >= ?")
            .bind(&minute_cutoff)
            .fetch_one(&mut *tx)
            .await
        {
            Ok(count) => count,
            Err(e) => {
                tracing::error!(error = %e, "instance email quota read failed");
                return refusal(
                    StatusCode::BAD_GATEWAY,
                    "upstream_error",
                    "email store unavailable".to_string(),
                );
            }
        };
    let monthly_limit = i64::from(state.config.void_proxy.instance_email_monthly_limit);
    let minute_limit = i64::from(state.config.void_proxy.instance_email_minute_limit);
    if month_attempts + 1 > monthly_limit {
        let retry_after = secs_until_next_month_utc(now);
        drop(tx);
        audit_send(&state, &access, "rate_limited").await;
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(
                axum::http::header::RETRY_AFTER,
                HeaderValue::from_str(&retry_after.max(1).to_string())
                    .unwrap_or(HeaderValue::from_static("60")),
            )],
            Json(serde_json::json!({
                "code": "rate_limited",
                "message": "instance email monthly budget is spent",
            })),
        )
            .into_response();
    }
    if minute_attempts + 1 > minute_limit {
        drop(tx);
        audit_send(&state, &access, "rate_limited").await;
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(
                axum::http::header::RETRY_AFTER,
                HeaderValue::from_static("60"),
            )],
            Json(serde_json::json!({
                "code": "rate_limited",
                "message": "instance email rate limit exceeded; retry shortly",
            })),
        )
            .into_response();
    }
    let cutoff = (now - chrono::Duration::days(LOG_RETENTION_DAYS))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let _ = sqlx::query("DELETE FROM instance_email_log WHERE timestamp < ?")
        .bind(&cutoff)
        .execute(&mut *tx)
        .await;
    // Reserve one pending attempt row under the same write lock: the budget
    // read above and this row land atomically, so concurrent sends serialize
    // on BEGIN IMMEDIATE and each sees the earlier sends' pending rows —
    // exactly the budget fits, never more. The row is updated to its final
    // state after the relay answers, the way the verification-mail reserve
    // does.
    if let Err(e) = sqlx::query(
        "INSERT INTO instance_email_log \
         (operation_id, timestamp, recipient, status, error_code) \
         VALUES (?, ?, ?, 'attempt_started', NULL)",
    )
    .bind(&operation_id)
    .bind(&now_iso)
    .bind(&to)
    .execute(&mut *tx)
    .await
    {
        tracing::error!(error = %e, "instance email attempt reserve failed");
        return refusal(
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            "email store unavailable".to_string(),
        );
    }
    if let Err(e) = tx.commit().await {
        tracing::error!(error = %e, "instance email reservation commit failed");
        return refusal(
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            "email store unavailable".to_string(),
        );
    }

    let outcomes = tokio::time::timeout(
        email::SMTP_TOTAL_DEADLINE,
        email::smtp_submit(&params, &from_address, std::slice::from_ref(&to), &raw),
    )
    .await;
    let outcome = outcomes.ok().and_then(|mut list| list.pop());
    let (status_text, error_code, http): (&str, Option<&str>, Response) = match outcome.as_ref() {
        Some(outcome) if outcome.ok => {
            let body = InstanceEmailSent {
                ok: true,
                message_id: outcome.message_id.clone().unwrap_or_default(),
            };
            ("sent", None, (StatusCode::OK, Json(body)).into_response())
        }
        Some(outcome) if outcome.code.as_deref() == Some("RECIPIENT_REJECTED") => (
            "rejected",
            Some("RECIPIENT_REJECTED"),
            refusal(
                StatusCode::UNPROCESSABLE_ENTITY,
                "recipient_rejected",
                "the recipient address was permanently rejected".to_string(),
            ),
        ),
        _ => {
            tracing::warn!("instance email submission failed");
            (
                "failed",
                Some("UPSTREAM_ERROR"),
                refusal(
                    StatusCode::BAD_GATEWAY,
                    "upstream_error",
                    "email submission failed; retry shortly".to_string(),
                ),
            )
        }
    };
    if let Err(e) = sqlx::query(
        "UPDATE instance_email_log SET status = ?, error_code = ? WHERE operation_id = ?",
    )
    .bind(status_text)
    .bind(error_code)
    .bind(&operation_id)
    .execute(&state.pool)
    .await
    {
        tracing::warn!(error = %e, "instance email log write failed");
    }
    audit_send(
        &state,
        &access,
        if status_text == "sent" {
            "ok"
        } else {
            status_text
        },
    )
    .await;
    http
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::models::new_id;
    use axum::http::HeaderMap;
    use serde_json::Value;

    /// A fake SMTP sink whose RCPT reply the test chooses: 250 accepts,
    /// 550 exercises the permanent-rejection path.
    struct Sink {
        port: u16,
        data: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        mail_from: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        rcpt: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    async fn start_sink(rcpt_reply: &'static str) -> Sink {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind sink");
        let port = listener.local_addr().expect("sink addr").port();
        let data = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mail_from = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let rcpt = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (d, f, r) = (data.clone(), mail_from.clone(), rcpt.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (d, f, r) = (d.clone(), f.clone(), r.clone());
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut reader = BufReader::new(read);
                    if write.write_all(b"220 sink ESMTP\r\n").await.is_err() {
                        return;
                    }
                    let mut line = String::new();
                    let mut in_data = false;
                    let mut message = String::new();
                    loop {
                        line.clear();
                        let Ok(read) = reader.read_line(&mut line).await else {
                            break;
                        };
                        if read == 0 {
                            break;
                        }
                        if in_data {
                            if line == ".\r\n" || line == ".\n" {
                                in_data = false;
                                d.lock().expect("sink data").push(message.clone());
                                message.clear();
                                let _ = write.write_all(b"250 2.0.0 queued\r\n").await;
                            } else {
                                message.push_str(&line);
                            }
                            continue;
                        }
                        let upper = line.trim_end().to_ascii_uppercase();
                        if upper.starts_with("EHLO") {
                            let _ = write.write_all(b"250-sink\r\n250 OK\r\n").await;
                        } else if upper.starts_with("MAIL FROM") {
                            f.lock().expect("sink from").push(line.trim().to_string());
                            let _ = write.write_all(b"250 2.1.0 ok\r\n").await;
                        } else if upper.starts_with("RCPT TO") {
                            r.lock().expect("sink rcpt").push(line.trim().to_string());
                            let _ = write
                                .write_all(format!("{rcpt_reply}\r\n").as_bytes())
                                .await;
                        } else if upper == "DATA" {
                            in_data = true;
                            let _ = write.write_all(b"354 end with .\r\n").await;
                        } else if upper == "QUIT" {
                            let _ = write.write_all(b"221 bye\r\n").await;
                            let _ = write.flush().await;
                            break;
                        } else {
                            let _ = write.write_all(b"250 ok\r\n").await;
                        }
                        if write.flush().await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        Sink {
            port,
            data,
            mail_from,
            rcpt,
        }
    }

    /// A harness pointed at the sink, with the void schema and an
    /// `instance:email` instance grant bearer.
    async fn mail_harness(rcpt_reply: &'static str, minute_limit: u32) -> (Harness, Sink, String) {
        mail_harness_with_domains(rcpt_reply, minute_limit, "mail.example.test", Vec::new()).await
    }

    /// [`mail_harness`] with an explicit shared domain and instance
    /// allowlist: empty shared domain plus an allowlist is instance-only
    /// mode (project mail off, instance mail on).
    async fn mail_harness_with_domains(
        rcpt_reply: &'static str,
        minute_limit: u32,
        email_domain: &str,
        instance_domains: Vec<String>,
    ) -> (Harness, Sink, String) {
        let sink = start_sink(rcpt_reply).await;
        let port = sink.port;
        let harness = Harness::with_config(|cfg| {
            cfg.void_proxy.email_domain = email_domain.into();
            cfg.void_proxy.smtp_host = "127.0.0.1".into();
            cfg.void_proxy.smtp_port = Some(port);
            cfg.void_proxy.smtp_security = crate::config::SmtpSecurity::None;
            cfg.void_proxy.instance_email_minute_limit = minute_limit;
            cfg.void_proxy.instance_email_from_domains = instance_domains;
        })
        .await;
        let principal = new_id();
        authority::create_principal(&harness.state.pool, &principal, "service", "outer")
            .await
            .expect("seed service principal");
        let (_, bearer) = authority::grants::create_grant(
            &harness.state.pool,
            &authority::grants::NewGrant {
                principal_id: principal,
                label: "test-mail".into(),
                scopes: vec![Scope::InstanceEmail],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint instance mail grant");
        (harness, sink, bearer)
    }

    fn send_body(to: &str) -> serde_json::Value {
        serde_json::json!({
            "from": {"name": "Outer", "address": "hello@mail.example.test"},
            "to": to,
            "subject": "Your sign-in code is 123456",
            "text": "Your Outer sign-in code is 123456. It expires in 10 minutes.",
            "headers": {"X-Outer-App": "shop"},
        })
    }

    async fn post(
        harness: &Harness,
        bearer: Option<&str>,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value, HeaderMap) {
        use tower::ServiceExt;
        let mut req = axum::http::Request::post("/api/v1/email/send");
        if let Some(bearer) = bearer {
            req = req.header("authorization", format!("Bearer {bearer}"));
        }
        let res = harness
            .router
            .clone()
            .oneshot(
                req.header("content-type", "application/json")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json, headers)
    }

    #[tokio::test]
    async fn send_accepts_and_audits_without_the_body() {
        let (harness, sink, bearer) = mail_harness("250 2.1.5 ok", 60).await;
        let (status, body, _) = post(&harness, Some(&bearer), send_body("ana@example.com")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], true);
        assert!(!body["messageId"].as_str().unwrap_or_default().is_empty());
        assert_eq!(
            sink.mail_from.lock().unwrap().as_slice(),
            ["MAIL FROM:<hello@mail.example.test>"]
        );
        assert_eq!(
            sink.rcpt.lock().unwrap().as_slice(),
            ["RCPT TO:<ana@example.com>"]
        );
        let stored = sink.data.lock().unwrap().join("\n");
        assert!(stored.contains("To: ana@example.com"), "{stored}");
        assert!(stored.contains("Your sign-in code is 123456"), "{stored}");
        assert!(stored.contains("X-Outer-App: shop"), "{stored}");
        let rows: Vec<(String, String, Option<String>)> =
            sqlx::query_as("SELECT recipient, status, error_code FROM instance_email_log")
                .fetch_all(&harness.state.pool)
                .await
                .expect("log rows");
        assert_eq!(
            rows,
            vec![("ana@example.com".to_string(), "sent".to_string(), None)]
        );
        let audits: Vec<(String, String)> = sqlx::query_as(
            "SELECT action, outcome FROM audit_log WHERE action = 'email.instance.send'",
        )
        .fetch_all(&harness.state.pool)
        .await
        .expect("audit rows");
        assert_eq!(
            audits,
            vec![("email.instance.send".to_string(), "ok".to_string())]
        );
        // The audit row carries no subject or body.
        let blob: String =
            sqlx::query_scalar("SELECT group_concat(action || outcome) FROM audit_log")
                .fetch_one(&harness.state.pool)
                .await
                .expect("audit blob");
        assert!(!blob.contains("123456"), "{blob}");
        harness.finish().await;
    }

    #[tokio::test]
    async fn permanent_rcpt_rejection_answers_recipient_rejected() {
        let (harness, _sink, bearer) = mail_harness("550 5.1.1 user unknown", 60).await;
        let (status, body, _) = post(&harness, Some(&bearer), send_body("gone@example.com")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["code"], "recipient_rejected");
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT recipient, status FROM instance_email_log")
                .fetch_all(&harness.state.pool)
                .await
                .expect("log rows");
        assert_eq!(
            rows,
            vec![("gone@example.com".to_string(), "rejected".to_string())]
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn minute_budget_refuses_with_retry_after() {
        let (harness, _sink, bearer) = mail_harness("250 2.1.5 ok", 1).await;
        let (first, _, _) = post(&harness, Some(&bearer), send_body("a@example.com")).await;
        assert_eq!(first, StatusCode::OK);
        let (status, body, headers) =
            post(&harness, Some(&bearer), send_body("b@example.com")).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(body["code"], "rate_limited");
        assert!(headers.contains_key("retry-after"), "{headers:?}");
        harness.finish().await;
    }

    #[tokio::test]
    async fn scope_and_sender_and_shape_are_refused() {
        let (harness, _sink, _bearer) = mail_harness("250 2.1.5 ok", 60).await;
        // No bearer: the grant layer answers 401 before the handler runs.
        let (status, _, _) = post(&harness, None, send_body("a@example.com")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // A grant without instance:email gets 403 and the denial is audited.
        let principal = new_id();
        authority::create_principal(&harness.state.pool, &principal, "service", "outer")
            .await
            .expect("seed principal");
        let (_, other) = authority::grants::create_grant(
            &harness.state.pool,
            &authority::grants::NewGrant {
                principal_id: principal.clone(),
                label: "test-other".into(),
                scopes: vec![Scope::InstanceUsage],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint other grant");
        let (status, body, _) = post(&harness, Some(&other), send_body("a@example.com")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "forbidden");
        // A project-scoped instance:email grant authorizes nothing: the row
        // is refused at mint time, so the bearer never exists.
        let project_scoped = authority::grants::create_grant(
            &harness.state.pool,
            &authority::grants::NewGrant {
                principal_id: principal,
                label: "test-project".into(),
                scopes: vec![Scope::InstanceEmail],
                resource: Resource::Project {
                    project_id: "p1".into(),
                },
                expires_at: None,
            },
        )
        .await;
        assert!(
            project_scoped.is_err(),
            "project-scoped instance:email is refused"
        );
        // Off-allowlist sender domain.
        let mut off = send_body("a@example.com");
        off["from"] = serde_json::json!({"name": "Outer", "address": "hello@evil.example"});
        let (status, body, _) = post(&harness, Some(&other), off).await;
        // Still 403: scope is checked before the body is vetted.
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        // Line breaks and unknown headers.
        let mut evil = send_body("a@example.com");
        evil["subject"] = serde_json::json!("hi\r\nBcc: x@y.z");
        let (status, body, _) = post(&harness, Some(&other), evil).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        harness.finish().await;
    }

    /// Concurrent sends serialize on the reservation lock: with a budget of
    /// 3, four simultaneous sends admit exactly three and refuse the fourth,
    /// because each admitted send's pending row is visible to the next.
    #[tokio::test]
    async fn concurrent_sends_fit_exactly_the_budget() {
        let (harness, _sink, bearer) = mail_harness("250 2.1.5 ok", 3).await;
        let f0 = post(&harness, Some(&bearer), send_body("user0@example.com"));
        let f1 = post(&harness, Some(&bearer), send_body("user1@example.com"));
        let f2 = post(&harness, Some(&bearer), send_body("user2@example.com"));
        let f3 = post(&harness, Some(&bearer), send_body("user3@example.com"));
        let (a, b, c, d) = tokio::join!(f0, f1, f2, f3);
        let mut oks = 0;
        let mut limited = 0;
        for (status, body, _) in [a, b, c, d] {
            match status {
                StatusCode::OK => oks += 1,
                StatusCode::TOO_MANY_REQUESTS => {
                    limited += 1;
                    assert_eq!(body["code"], "rate_limited", "{body}");
                }
                other => panic!("unexpected status {other}: {body}"),
            }
        }
        assert_eq!((oks, limited), (3, 1));
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM instance_email_log")
            .fetch_one(&harness.state.pool)
            .await
            .expect("log count");
        assert_eq!(count, 3);
        harness.finish().await;
    }

    #[tokio::test]
    async fn case_variant_duplicate_headers_are_refused() {
        let (harness, _sink, bearer) = mail_harness("250 2.1.5 ok", 60).await;
        let body: Value = serde_json::from_str(
            r#"{
                "from": {"name": "Outer", "address": "hello@mail.example.test"},
                "to": "a@example.com",
                "subject": "s",
                "text": "t",
                "headers": {"X-Outer-App": "shop", "x-outer-app": "shop"}
            }"#,
        )
        .expect("body");
        let (status, refused, _) = post(&harness, Some(&bearer), body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert_eq!(refused["code"], "invalid_argument", "{refused}");
        // One canonical emission for a lone mixed-case name.
        let lone: Value = serde_json::from_str(
            r#"{
                "from": {"name": "Outer", "address": "hello@mail.example.test"},
                "to": "b@example.com",
                "subject": "s",
                "text": "t",
                "headers": {"x-outer-app": "shop"}
            }"#,
        )
        .expect("body");
        let (status, _, _) = post(&harness, Some(&bearer), lone).await;
        assert_eq!(status, StatusCode::OK);
        harness.finish().await;
    }

    #[test]
    fn display_names_quote_ascii_only_and_encode_the_rest_bare() {
        assert_eq!(format_display_name("Outer"), "Outer");
        assert_eq!(format_display_name("O'Brien"), "\"O'Brien\"");
        let encoded = format_display_name("Jürgen Müller");
        assert!(
            encoded.starts_with("=?UTF-8?B?") && encoded.ends_with("?="),
            "{encoded}"
        );
        assert!(
            !encoded.contains('"'),
            "an encoded-word must never be quoted: {encoded}"
        );
        let mime = build_mime(&MimeInput {
            from_name: "Jürgen Müller",
            from_address: "hello@mail.example.test",
            to: "a@example.com",
            subject: "s",
            text: "t",
            html: None,
            headers: &[],
            operation_id: "op-1",
        });
        let text = String::from_utf8(mime).expect("mime is text");
        let from_line = text
            .lines()
            .find(|line| line.starts_with("From: "))
            .expect("From line");
        assert!(
            from_line.starts_with("From: =?UTF-8?B?")
                && from_line.ends_with("<hello@mail.example.test>"),
            "{from_line}"
        );
    }

    #[tokio::test]
    async fn invalid_argument_covers_shape_and_header_refusals() {
        let (harness, _sink, bearer) = mail_harness("250 2.1.5 ok", 60).await;
        for body in [
            serde_json::json!({"to": "a@example.com"}),
            send_body("not-an-address"),
            serde_json::json!({
                "from": {"name": "Outer", "address": "hello@mail.example.test"},
                "to": "a@example.com", "subject": "s", "text": "t",
                "headers": {"X-Evil": "1"},
            }),
            serde_json::json!({
                "from": {"name": "Outer", "address": "hello@mail.example.test"},
                "to": "a@example.com", "subject": "ok\nevil", "text": "t",
            }),
        ] {
            let (status, refused, _) = post(&harness, Some(&bearer), body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
            assert_eq!(refused["code"], "invalid_argument", "{refused}");
        }
        harness.finish().await;
    }

    /// Instance-only mode (no shared domain, allowlisted sender domains):
    /// the instance route sends through the relay while project mail stays
    /// off (covered on the project path in `void_platform::email`).
    #[tokio::test]
    async fn instance_only_mode_sends_without_shared_domain() {
        let (harness, sink, bearer) = mail_harness_with_domains(
            "250 2.1.5 ok",
            60,
            "",
            vec!["mail.example.test".to_string()],
        )
        .await;
        assert!(!harness.state.config.void_proxy.email_enabled());
        assert!(harness.state.config.void_proxy.instance_email_enabled());
        let (status, body, _) = post(&harness, Some(&bearer), send_body("ana@example.com")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], true);
        let stored = sink.data.lock().unwrap().join("\n");
        assert!(stored.contains("To: ana@example.com"), "{stored}");
        assert!(stored.contains("Your sign-in code is 123456"), "{stored}");
        harness.finish().await;
    }

    #[tokio::test]
    async fn unconfigured_relay_answers_mail_not_configured() {
        let harness = Harness::new().await;
        let principal = new_id();
        authority::create_principal(&harness.state.pool, &principal, "service", "outer")
            .await
            .expect("seed principal");
        let (_, bearer) = authority::grants::create_grant(
            &harness.state.pool,
            &authority::grants::NewGrant {
                principal_id: principal,
                label: "test-mail".into(),
                scopes: vec![Scope::InstanceEmail],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint instance mail grant");
        let (status, body, _) = post(&harness, Some(&bearer), send_body("a@example.com")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["code"], "mail_not_configured");
        harness.finish().await;
    }

    /// Boot applies the whole post-`schema.sql` shape exactly once, so no
    /// route creates tables lazily: a database the boot function prepared
    /// (re-applied twice over rows, the way an upgraded install reheals)
    /// serves the instance email send and the zero-trust read as its very
    /// first requests. Fails the way beta.25 failed in prod (missing
    /// `instance_email_log` on the first send).
    #[tokio::test]
    async fn boot_schema_serves_first_requests_without_lazy_ensures() {
        let (harness, _sink, mail_bearer) = mail_harness("250 2.1.5 ok", 60).await;
        let app = harness.seed_app("boot-probe").await;
        // Rows predate the re-applies: an upgraded install already carries
        // them when the new boot runs.
        sqlx::query(
            "INSERT INTO instance_email_log (operation_id, timestamp, recipient, status, error_code) \
             VALUES ('op-boot-1', '2026-12-21T00:00:00.000Z', 'old@example.com', 'sent', NULL)",
        )
        .execute(&harness.state.pool)
        .await
        .expect("seed ledger row");
        sqlx::query(
            "INSERT INTO void_project (app_id, created_at) VALUES (?, '2026-12-21T00:00:00.000Z')",
        )
        .bind(&app.id)
        .execute(&harness.state.pool)
        .await
        .expect("seed void marker");
        // Twice, over the rows: both runs are no-ops and keep them.
        crate::db::ensure_boot_schema(&harness.state.pool)
            .await
            .expect("boot schema rerun");
        crate::db::ensure_boot_schema(&harness.state.pool)
            .await
            .expect("boot schema rerun");
        let kept: Vec<String> = sqlx::query_scalar("SELECT operation_id FROM instance_email_log")
            .fetch_all(&harness.state.pool)
            .await
            .expect("ledger rows");
        assert!(kept.contains(&"op-boot-1".to_string()), "{kept:?}");
        // First request one: the instance email send that failed in beta.25.
        let (status, body, _) =
            post(&harness, Some(&mail_bearer), send_body("ana@example.com")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], true);
        // First request two: another formerly lazy route, the zero-trust
        // read, on a project-read grant.
        let principal = new_id();
        authority::create_principal(&harness.state.pool, &principal, "service", "outer")
            .await
            .expect("seed reader principal");
        let (_, reader) = authority::grants::create_grant(
            &harness.state.pool,
            &authority::grants::NewGrant {
                principal_id: principal,
                label: "test-read".into(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint project read grant");
        use tower::ServiceExt as _;
        let res = harness
            .router
            .clone()
            .oneshot(
                axum::http::Request::get(format!("/projects/{}/zero-trust", app.id))
                    .header("authorization", format!("Bearer {reader}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["available"], true);
        harness.finish().await;
    }
}
