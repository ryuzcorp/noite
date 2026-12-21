//! Runner-side SMTP and email primitives.
//!
//! The runner owns the operator SMTP relay (credentials never enter a tenant
//! fleet) and exposes one shared sender for platform mail (destination
//! verification, identity login codes via `crate::email::send_text`, and the
//! Void platform `/email/send` engine). The SMTP client speaks STARTTLS,
//! implicit TLS or loopback-cleartext (`none`), with AUTH PLAIN/LOGIN, and
//! maps every per-recipient failure to the Void runtime's error codes.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::config::{Config, SmtpSecurity};

pub const MAX_MIME_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_CUSTOM_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_RECIPIENTS: usize = 50;
pub const MAX_ADDRESS_LEN: usize = 320;

const SMTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SMTP_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const SMTP_TLS_TIMEOUT: Duration = Duration::from_secs(15);
pub const SMTP_TOTAL_DEADLINE: Duration = Duration::from_secs(30);
const SMTP_MAX_LINE_BYTES: usize = 8192;
const SMTP_MAX_REPLY_LINES: usize = 128;
const SMTP_MESSAGE_ID_MAX_CHARS: usize = 128;
const SMTP_REPLY_TEXT_MAX_CHARS: usize = 200;

/// Local parts reserved for platform mail and domain operations. Project
/// slugs and aliases share this one namespace so no tenant can impersonate
/// the platform's verification sender.
pub const RESERVED_LOCAL_PARTS: &[&str] = &[
    "abuse",
    "admin",
    "hostmaster",
    "mailer-daemon",
    "no-reply",
    "noreply",
    "postmaster",
    "root",
    "webmaster",
];

pub fn local_part_reserved(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    RESERVED_LOCAL_PARTS.contains(&lower.as_str())
}

/// Whether an alias/project local part still conflicts with another
/// project's permanent email alias.
pub async fn alias_taken(
    pool: &sqlx::SqlitePool,
    name: &str,
    exclude_app_id: Option<&str>,
) -> sqlx::Result<bool> {
    let found: Option<String> = match exclude_app_id {
        Some(exclude) => {
            sqlx::query_scalar(
                "SELECT project_id FROM email_project_settings WHERE alias = ? AND project_id != ? LIMIT 1",
            )
            .bind(name)
            .bind(exclude)
            .fetch_optional(pool)
            .await?
        }
        None => {
            sqlx::query_scalar(
                "SELECT project_id FROM email_project_settings WHERE alias = ? LIMIT 1",
            )
            .bind(name)
            .fetch_optional(pool)
            .await?
        }
    };
    Ok(found.is_some())
}

/// Shared email helper failures. Per-recipient SMTP outcomes are carried by
/// [`RecipientOutcome`]; this type is for configuration/MIME/transport setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmailError {
    NotConfigured,
    Invalid(String),
    Tls(String),
    Smtp(String),
}

impl std::fmt::Display for EmailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EmailError::NotConfigured => f.write_str("email is not configured"),
            EmailError::Invalid(message) => write!(f, "{message}"),
            EmailError::Tls(message) => write!(f, "smtp TLS error: {message}"),
            EmailError::Smtp(message) => write!(f, "smtp error: {message}"),
        }
    }
}

impl std::error::Error for EmailError {}

/// One recipient's SMTP outcome (the runtime's delivery vocabulary).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecipientOutcome {
    pub recipient: String,
    pub ok: bool,
    #[serde(rename = "messageId", skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// One parsed strict mailbox (lowercase address plus local/domain parts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mailbox {
    pub address: String,
    pub local: String,
    pub domain: String,
}

/// Conservative RFC 5321 mailbox grammar (dot-atom local, no quoted strings
/// or domain literals): every recipient and destination must parse as one
/// `local@domain` before admission or SMTP submission.
pub fn parse_mailbox(address: &str) -> Option<Mailbox> {
    if address.is_empty() || address.len() > MAX_ADDRESS_LEN {
        return None;
    }
    let lower = address.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.len() > MAX_ADDRESS_LEN || !lower.is_ascii() {
        return None;
    }
    let at = lower.find('@')?;
    if at == 0 || at != lower.rfind('@')? || at == lower.len() - 1 {
        return None;
    }
    let local = lower[..at].to_string();
    let domain = lower[at + 1..].to_string();
    if local.len() > 64 || domain.len() > 255 {
        return None;
    }
    let local_ok = local.split('.').all(|atom| {
        !atom.is_empty()
            && atom.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#'
                            | b'$'
                            | b'%'
                            | b'&'
                            | b'\''
                            | b'*'
                            | b'+'
                            | b'-'
                            | b'/'
                            | b'='
                            | b'?'
                            | b'^'
                            | b'_'
                            | b'`'
                            | b'{'
                            | b'|'
                            | b'}'
                            | b'~'
                    )
            })
    });
    let domain_ok = domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    });
    if !local_ok || !domain_ok {
        return None;
    }
    Some(Mailbox {
        address: lower,
        local,
        domain,
    })
}

/// Whether `raw` is a normalized valid address; returns its lowercase form.
pub fn normalize_address(raw: &str) -> Option<String> {
    parse_mailbox(raw).map(|m| m.address)
}

/// MIME validation failure kinds mapped by the send engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MimeRefusal {
    TooLargeEncoded,
    InvalidBase64,
    TooLargeDecoded,
    HeadersTooLarge,
    BareLineEnding,
    HeaderControl,
}

/// Decode and bound a base64 MIME payload (5 MiB decoded, 16 KiB custom
/// headers), mirroring Void's proxy validation.
pub fn validate_mime(mime_base64: &str) -> Result<Vec<u8>, MimeRefusal> {
    let max_encoded = (MAX_MIME_BYTES * 4).div_ceil(3) + 4;
    if mime_base64.len() > max_encoded {
        return Err(MimeRefusal::TooLargeEncoded);
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(mime_base64)
        .map_err(|_| MimeRefusal::InvalidBase64)?;
    if raw.len() > MAX_MIME_BYTES {
        return Err(MimeRefusal::TooLargeDecoded);
    }
    if !custom_headers_within_limit(&raw) {
        return Err(MimeRefusal::HeadersTooLarge);
    }
    validate_mime_safety(&raw)?;
    Ok(raw)
}

/// Reject bare CR/LF (SMTP smuggling via `<CR>.<CR>`) and raw control
/// characters in the top-level header block.
pub fn validate_mime_safety(raw: &[u8]) -> Result<(), MimeRefusal> {
    let mut index = 0;
    while index < raw.len() {
        if raw[index] == b'\r' {
            if raw.get(index + 1) != Some(&b'\n') {
                return Err(MimeRefusal::BareLineEnding);
            }
            index += 2;
            continue;
        }
        if raw[index] == b'\n' {
            return Err(MimeRefusal::BareLineEnding);
        }
        index += 1;
    }
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or(raw.len());
    for &byte in &raw[..header_end] {
        let allowed =
            byte == b'\r' || byte == b'\n' || byte == b'\t' || (0x20..=0x7e).contains(&byte);
        if !allowed {
            return Err(MimeRefusal::HeaderControl);
        }
    }
    Ok(())
}

fn custom_headers_within_limit(raw: &[u8]) -> bool {
    const BUILTIN: &[&str] = &[
        "from",
        "to",
        "cc",
        "bcc",
        "subject",
        "reply-to",
        "date",
        "message-id",
        "in-reply-to",
        "references",
        "mime-version",
        "content-type",
        "content-transfer-encoding",
        "content-disposition",
    ];
    let mut used = 0usize;
    let mut custom = false;
    let mut start = 0usize;
    while start < raw.len() {
        let mut end = start;
        while end < raw.len() && raw[end] != b'\n' {
            end += 1;
        }
        let line_end = if end > start && raw[end - 1] == b'\r' {
            end - 1
        } else {
            end
        };
        if line_end == start {
            return true;
        }
        if raw[start] != b' ' && raw[start] != b'\t' {
            let mut colon = start;
            while colon < line_end && raw[colon] != b':' {
                colon += 1;
            }
            let name = String::from_utf8_lossy(&raw[start..colon]).to_ascii_lowercase();
            custom = colon < line_end && !BUILTIN.contains(&name.as_str());
        }
        if custom {
            used += line_end - start + 2;
            if used > MAX_CUSTOM_HEADER_BYTES {
                return false;
            }
        }
        start = end + 1;
    }
    true
}

/// The detail when a message's MIME `From:` header is not the envelope
/// sender, or `None` when it matches. Exactly one `From:` header holding one
/// mailbox is required.
pub fn mime_from_mismatch(raw: &[u8], envelope_from: &str) -> Option<String> {
    if validate_mime_safety(raw).is_err() {
        return Some("MIME contains unsafe line endings or header control characters".into());
    }
    let mut from_values: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    let in_headers = true;
    let mut line_start = 0usize;
    while line_start < raw.len() && in_headers {
        let mut end = line_start;
        while end < raw.len() && raw[end] != b'\n' {
            end += 1;
        }
        let line_end = if end > line_start && raw[end - 1] == b'\r' {
            end - 1
        } else {
            end
        };
        if line_end == line_start {
            break;
        }
        if raw[line_start] == b' ' || raw[line_start] == b'\t' {
            if let Some(value) = current.as_mut() {
                value.push(' ');
                value.push_str(&String::from_utf8_lossy(&raw[line_start..line_end]));
            }
        } else {
            if let Some(value) = current.take() {
                from_values.push(value);
            }
            let line = &raw[line_start..line_end];
            let colon = line.iter().position(|&b| b == b':');
            if let Some(colon) = colon {
                let name = String::from_utf8_lossy(&line[..colon])
                    .trim()
                    .to_ascii_lowercase();
                if name == "from" {
                    current = Some(
                        String::from_utf8_lossy(&line[colon + 1..])
                            .trim()
                            .to_string(),
                    );
                }
            }
        }
        line_start = if end < raw.len() { end + 1 } else { raw.len() };
    }
    if let Some(value) = current.take() {
        from_values.push(value);
    }
    let detail = match from_values.len() {
        0 => "the message has no From header",
        1 => match single_mailbox_addr_spec(&from_values[0]) {
            Some(addr) if addr.eq_ignore_ascii_case(envelope_from) => return None,
            Some(_) => "the From header address does not match the envelope sender",
            None => "the From header must hold a single mailbox",
        },
        _ => "the message has more than one From header",
    };
    Some(format!(
        "mime From must be the envelope sender {envelope_from}: {detail}"
    ))
}

fn single_mailbox_addr_spec(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Quoted display names are allowed only before `<addr>`.
    let mut in_quotes = false;
    let mut escaped = false;
    let mut lt = None;
    let mut gt = None;
    let mut first_at = None;
    for (i, ch) in trimmed.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        match ch {
            '"' => {
                if lt.is_some() {
                    return None;
                }
                in_quotes = true;
            }
            '<' => {
                if lt.is_some() {
                    return None;
                }
                lt = Some(i);
            }
            '>' => {
                if lt.is_none() || gt.is_some() {
                    return None;
                }
                gt = Some(i);
            }
            '@' => {
                if first_at.is_none() {
                    first_at = Some(i);
                }
            }
            ',' | ';' | ':' | '(' | ')' | '[' | ']' | '\\' => return None,
            _ => {}
        }
    }
    if in_quotes {
        return None;
    }
    let spec = match (lt, gt) {
        (Some(lt), Some(gt)) => {
            if gt < lt || !trimmed[gt + 1..].trim().is_empty() {
                return None;
            }
            // A phrase that itself reads as an address is ambiguous: reject
            // `<envelope>` preceded by `someone@else`, matching Void's
            // single-mailbox check.
            if first_at.is_some_and(|at| at < lt) {
                return None;
            }
            &trimmed[lt + 1..gt]
        }
        (Some(_), None) | (None, Some(_)) => return None,
        (None, None) => {
            if trimmed.contains('<') || trimmed.contains('>') || trimmed.contains('"') {
                return None;
            }
            trimmed
        }
    };
    if spec.is_empty() || !spec.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return None;
    }
    Some(spec.to_string())
}

/// Resolved SMTP connection settings for the operator relay.
#[derive(Debug, Clone, Copy)]
pub struct SmtpParams<'a> {
    pub host: &'a str,
    pub port: u16,
    pub security: SmtpSecurity,
    pub username: Option<&'a str>,
    pub password: &'a str,
    pub ehlo_name: &'a str,
}

pub fn smtp_params(cfg: &Config) -> Option<SmtpParams<'_>> {
    let proxy = &cfg.void_proxy;
    if !proxy.email_enabled() {
        return None;
    }
    Some(SmtpParams {
        host: &proxy.smtp_host,
        port: proxy.effective_smtp_port(),
        security: proxy.smtp_security,
        username: proxy.smtp_username.as_deref(),
        password: proxy.smtp_password.as_deref().unwrap_or(""),
        ehlo_name: &proxy.email_domain,
    })
}

/// Relay settings for the instance-mail route. Same relay as
/// [`smtp_params`], but gated on
/// [`VoidProxyConfig::instance_email_enabled`](crate::config::VoidProxyConfig::instance_email_enabled)
/// instead of project mail: with an empty shared domain the EHLO name is
/// the first allowlisted instance domain. `None` exactly when the instance
/// route must answer `mail_not_configured`.
pub fn instance_smtp_params(cfg: &Config) -> Option<SmtpParams<'_>> {
    let proxy = &cfg.void_proxy;
    if !proxy.instance_email_enabled() {
        return None;
    }
    let ehlo_name = if proxy.email_domain.is_empty() {
        proxy
            .instance_email_from_domains
            .first()
            .map(String::as_str)
            .unwrap_or("localhost")
    } else {
        &proxy.email_domain
    };
    Some(SmtpParams {
        host: &proxy.smtp_host,
        port: proxy.effective_smtp_port(),
        security: proxy.smtp_security,
        username: proxy.smtp_username.as_deref(),
        password: proxy.smtp_password.as_deref().unwrap_or(""),
        ehlo_name,
    })
}

/// The platform's default sender on the shared mail domain
/// (`noreply@<mail domain>`), used for verification mail and other platform
/// notifications.
pub fn platform_from(cfg: &Config) -> String {
    let domain = cfg.void_proxy.email_domain.trim();
    if domain.is_empty() {
        String::new()
    } else {
        format!("noreply@{domain}")
    }
}

/// Send one plain-text MIME message (helper for platform code such as
/// identity login codes and destination verification).
pub async fn send_text(
    cfg: &Config,
    from: &str,
    to: &str,
    subject: &str,
    text: &str,
) -> Result<(), EmailError> {
    let raw = build_text_mime(from, to, subject, text)?;
    let outcomes = send_mime(cfg, from, &[to.to_string()], &raw).await?;
    match outcomes.into_iter().find(|o| !o.ok) {
        None => Ok(()),
        Some(failed) => {
            Err(EmailError::Smtp(failed.message.unwrap_or_else(|| {
                "email delivery was refused".to_string()
            })))
        }
    }
}

/// Build a simple RFC 5322 text/plain message. ASCII bodies stay 7bit so the
/// body (and verification links) remain visible in relay logs/tests.
pub fn build_text_mime(
    from: &str,
    to: &str,
    subject: &str,
    text: &str,
) -> Result<Vec<u8>, EmailError> {
    if from.contains(['\r', '\n']) || to.contains(['\r', '\n']) {
        return Err(EmailError::Invalid("address contains a line break".into()));
    }
    if !from.contains('@') || !to.contains('@') {
        return Err(EmailError::Invalid(
            "from and to must be email addresses".into(),
        ));
    }
    let subject_clean = subject.replace(['\r', '\n'], " ");
    let subject_header = if subject_clean.is_ascii() && !subject_clean.is_empty() {
        subject_clean
    } else {
        format!(
            "=?UTF-8?B?{}?=",
            base64::engine::general_purpose::STANDARD.encode(subject_clean.as_bytes())
        )
    };
    let domain = from.rsplit_once('@').map(|(_, d)| d).unwrap_or("localhost");
    let message_id = format!("<{}@{}>", uuid::Uuid::new_v4(), domain);
    let (encoding, body) = if text.is_ascii() {
        ("7bit", text.replace("\r\n", "\n").replace('\n', "\r\n"))
    } else {
        let wrapped =
            wrap_base64(&base64::engine::general_purpose::STANDARD.encode(text.as_bytes()));
        ("base64", wrapped)
    };
    let mut raw = String::new();
    raw.push_str(&format!("From: {from}\r\n"));
    raw.push_str(&format!("To: {to}\r\n"));
    raw.push_str(&format!("Subject: {subject_header}\r\n"));
    raw.push_str(&format!("Date: {}\r\n", chrono::Utc::now().to_rfc2822()));
    raw.push_str(&format!("Message-ID: {message_id}\r\n"));
    raw.push_str("MIME-Version: 1.0\r\n");
    raw.push_str("Content-Type: text/plain; charset=utf-8\r\n");
    raw.push_str(&format!("Content-Transfer-Encoding: {encoding}\r\n\r\n"));
    raw.push_str(&body);
    if !raw.ends_with("\r\n") {
        raw.push_str("\r\n");
    }
    Ok(raw.into_bytes())
}

fn wrap_base64(encoded: &str) -> String {
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 38);
    for chunk in encoded.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push_str("\r\n");
    }
    out
}

/// Submit one raw MIME message to the configured operator SMTP relay,
/// returning a per-recipient outcome for every requested address.
pub async fn send_mime(
    cfg: &Config,
    from: &str,
    recipients: &[String],
    raw: &[u8],
) -> Result<Vec<RecipientOutcome>, EmailError> {
    let params = smtp_params(cfg).ok_or(EmailError::NotConfigured)?;
    Ok(smtp_submit(&params, from, recipients, raw).await)
}

struct SmtpReply {
    code: u16,
    extensions: Vec<String>,
    text: String,
}

struct SmtpFail {
    reply: Option<SmtpReply>,
    message: String,
}

impl SmtpFail {
    fn transport(message: impl Into<String>) -> Self {
        Self {
            reply: None,
            message: message.into(),
        }
    }
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    Closed,
}

fn closed_stream_error() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "smtp connection closed")
}

impl Stream {
    async fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        match self {
            Stream::Plain(stream) => stream.write_all(data).await,
            Stream::Tls(stream) => stream.write_all(data).await,
            Stream::Closed => Err(closed_stream_error()),
        }
    }

    async fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(stream) => stream.flush().await,
            Stream::Tls(stream) => stream.flush().await,
            Stream::Closed => Err(closed_stream_error()),
        }
    }

    async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(stream) => stream.read(buf).await,
            Stream::Tls(stream) => stream.read(buf).await,
            Stream::Closed => Err(closed_stream_error()),
        }
    }

    async fn shutdown(&mut self) {
        match self {
            Stream::Plain(stream) => {
                let _ = stream.shutdown().await;
            }
            Stream::Tls(stream) => {
                let _ = stream.shutdown().await;
            }
            Stream::Closed => {}
        }
    }
}

struct SmtpConn {
    stream: Stream,
    buffer: Vec<u8>,
}

impl SmtpConn {
    fn new(stream: Stream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
        }
    }

    async fn read_line(&mut self) -> Result<String, SmtpFail> {
        loop {
            if let Some(index) = self.buffer.windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8_lossy(&self.buffer[..index]).to_string();
                self.buffer.drain(..index + 2);
                return Ok(line);
            }
            if self.buffer.len() > SMTP_MAX_LINE_BYTES {
                return Err(SmtpFail::transport("smtp reply line too long"));
            }
            let mut chunk = [0u8; 2048];
            let read = self
                .stream
                .read(&mut chunk)
                .await
                .map_err(|e| SmtpFail::transport(format!("smtp read failed: {e}")))?;
            if read == 0 {
                return Err(SmtpFail::transport("smtp connection closed by the server"));
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    async fn read_reply(&mut self) -> Result<SmtpReply, SmtpFail> {
        let mut lines = Vec::new();
        for _ in 0..SMTP_MAX_REPLY_LINES {
            let line = self.read_line().await?;
            lines.push(line.clone());
            let bytes = line.as_bytes();
            if bytes.len() < 4
                || !bytes[0].is_ascii_digit()
                || !bytes[1].is_ascii_digit()
                || !bytes[2].is_ascii_digit()
                || (bytes[3] != b' ' && bytes[3] != b'-')
            {
                return Err(SmtpFail::transport(format!(
                    "malformed smtp reply: {}",
                    sanitize_for_log(&line, 80)
                )));
            }
            if bytes[3] == b' ' {
                let code = ((bytes[0] - b'0') as u16) * 100
                    + ((bytes[1] - b'0') as u16) * 10
                    + (bytes[2] - b'0') as u16;
                let extensions = lines
                    .iter()
                    .skip(1)
                    .map(|l| l.get(4..).unwrap_or("").trim().to_ascii_uppercase())
                    .collect();
                return Ok(SmtpReply {
                    code,
                    extensions,
                    text: lines.join("\n"),
                });
            }
        }
        Err(SmtpFail::transport("smtp reply has too many lines"))
    }

    async fn command(
        &mut self,
        line: Option<&str>,
        expect: impl Fn(u16) -> bool,
    ) -> Result<SmtpReply, SmtpFail> {
        let mut payload = Vec::new();
        if let Some(line) = line {
            if line.contains(['\r', '\n']) {
                return Err(SmtpFail::transport(
                    "smtp command argument contains a line break",
                ));
            }
            payload.extend_from_slice(line.as_bytes());
            payload.extend_from_slice(b"\r\n");
        }
        let reply = tokio::time::timeout(SMTP_COMMAND_TIMEOUT, async {
            if !payload.is_empty() {
                self.stream
                    .write_all(&payload)
                    .await
                    .map_err(|e| SmtpFail::transport(format!("smtp write failed: {e}")))?;
                self.stream
                    .flush()
                    .await
                    .map_err(|e| SmtpFail::transport(format!("smtp flush failed: {e}")))?;
            }
            self.read_reply().await
        })
        .await
        .map_err(|_| SmtpFail::transport("smtp command timed out"))??;
        if !expect(reply.code) {
            return Err(SmtpFail {
                message: format!(
                    "smtp command failed: {}",
                    sanitize_for_log(&reply.text, 120)
                ),
                reply: Some(reply),
            });
        }
        Ok(reply)
    }
}

fn tls_config() -> Result<Arc<ClientConfig>, EmailError> {
    let loaded = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    for cert in loaded.certs {
        let _ = roots.add(cert);
    }
    if roots.is_empty() {
        return Err(EmailError::Tls(
            "no system root certificates are available".into(),
        ));
    }
    Ok(Arc::new(
        ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

async fn tls_upgrade(
    tcp: TcpStream,
    host: &str,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    let config = tls_config().map_err(|e| e.to_string())?;
    let server_name = ServerName::try_from(host.to_string())
        .map_err(|e| format!("invalid TLS server name: {e}"))?;
    let connector = TlsConnector::from(config);
    tokio::time::timeout(SMTP_TLS_TIMEOUT, connector.connect(server_name, tcp))
        .await
        .map_err(|_| "smtp TLS handshake timed out".to_string())?
        .map_err(|e| e.to_string())
}

async fn connect_smtp(params: &SmtpParams<'_>) -> Result<SmtpConn, String> {
    let tcp = tokio::time::timeout(
        SMTP_CONNECT_TIMEOUT,
        TcpStream::connect((params.host, params.port)),
    )
    .await
    .map_err(|_| "smtp connect timed out".to_string())?
    .map_err(|e| format!("smtp connect failed: {e}"))?;
    let stream = match params.security {
        SmtpSecurity::None => Stream::Plain(tcp),
        SmtpSecurity::Tls => Stream::Tls(Box::new(tls_upgrade(tcp, params.host).await?)),
        SmtpSecurity::Starttls => Stream::Plain(tcp),
    };
    Ok(SmtpConn::new(stream))
}

fn dot_stuff(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() * 2 + 2);
    let mut line_start = true;
    let mut index = 0;
    while index < raw.len() {
        let byte = raw[index];
        if byte == b'\r' && raw.get(index + 1) == Some(&b'\n') {
            index += 1;
            continue;
        }
        if byte == b'\n' {
            out.push(b'\r');
            out.push(b'\n');
            line_start = true;
            index += 1;
            continue;
        }
        if line_start && byte == b'.' {
            out.push(b'.');
        }
        out.push(byte);
        line_start = false;
        index += 1;
    }
    if !line_start || out.is_empty() {
        out.push(b'\r');
        out.push(b'\n');
    }
    out
}

fn sanitize_for_log(value: &str, max_chars: usize) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned.trim().chars().take(max_chars).collect()
}

fn smtp_failure_text(fail: &SmtpFail) -> String {
    if let Some(reply) = &fail.reply {
        return sanitize_for_log(&reply.text, SMTP_REPLY_TEXT_MAX_CHARS);
    }
    sanitize_for_log(&fail.message, SMTP_REPLY_TEXT_MAX_CHARS)
}

fn auth_offered(extensions: &[String], mechanism: &str) -> bool {
    let mut saw_auth = false;
    for line in extensions {
        if line == "AUTH" || line.starts_with("AUTH ") {
            saw_auth = true;
            let rest = line.get(4..).unwrap_or("").trim();
            let mechanisms: Vec<&str> = rest.split_whitespace().collect();
            if mechanisms.is_empty() || mechanisms.contains(&mechanism) {
                return true;
            }
        }
    }
    !saw_auth
}

async fn authenticate(
    conn: &mut SmtpConn,
    extensions: &[String],
    username: &str,
    password: &str,
) -> bool {
    if auth_offered(extensions, "PLAIN") {
        let initial = base64::engine::general_purpose::STANDARD
            .encode(format!("\0{username}\0{password}").as_bytes());
        match conn
            .command(Some(&format!("AUTH PLAIN {initial}")), |c| c == 235)
            .await
        {
            Ok(_) => return true,
            Err(fail) if fail.reply.as_ref().map(|r| r.code) == Some(334) => {
                if conn.command(Some(&initial), |c| c == 235).await.is_ok() {
                    return true;
                }
            }
            Err(_) => {}
        }
    }
    if auth_offered(extensions, "LOGIN") {
        if conn
            .command(Some("AUTH LOGIN"), |c| c == 334)
            .await
            .is_err()
        {
            return false;
        }
        let user = base64::engine::general_purpose::STANDARD.encode(username.as_bytes());
        if conn.command(Some(&user), |c| c == 334).await.is_err() {
            return false;
        }
        let pass = base64::engine::general_purpose::STANDARD.encode(password.as_bytes());
        return conn.command(Some(&pass), |c| c == 235).await.is_ok();
    }
    false
}

/// One SMTP transaction returning one outcome per requested recipient, in
/// requested order. Transport failures before DATA mark recipients `failed`;
/// a timeout/close after DATA bytes left marks accepted recipients
/// `outcome_unknown`.
pub async fn smtp_submit(
    params: &SmtpParams<'_>,
    from: &str,
    recipients: &[String],
    raw: &[u8],
) -> Vec<RecipientOutcome> {
    let mut outcomes: std::collections::HashMap<String, RecipientOutcome> =
        std::collections::HashMap::new();

    let fail_all = |outcomes: &mut std::collections::HashMap<String, RecipientOutcome>,
                    state: &str,
                    code: &str,
                    message: &str| {
        for recipient in recipients {
            outcomes
                .entry(recipient.clone())
                .or_insert_with(|| RecipientOutcome {
                    recipient: recipient.clone(),
                    ok: false,
                    message_id: None,
                    state: Some(state.to_string()),
                    code: Some(code.to_string()),
                    message: Some(message.to_string()),
                });
        }
    };

    let mut conn = match connect_smtp(params).await {
        Ok(conn) => conn,
        Err(error) => {
            fail_all(
                &mut outcomes,
                "failed",
                "UPSTREAM_ERROR",
                &sanitize_for_log(&error, SMTP_REPLY_TEXT_MAX_CHARS),
            );
            return ordered_outcomes(recipients, outcomes);
        }
    };

    let result: Result<(), (String, Option<SmtpReply>)> = async {
        conn.command(None, |c| c == 220)
            .await
            .map_err(|f| (smtp_failure_text(&f), f.reply))?;
        let mut ehlo = conn
            .command(Some(&format!("EHLO {}", params.ehlo_name)), |c| c == 250)
            .await
            .map_err(|f| (smtp_failure_text(&f), f.reply))?;
        if params.security == SmtpSecurity::Starttls {
            let offered = ehlo
                .extensions
                .iter()
                .any(|e| e == "STARTTLS" || e.starts_with("STARTTLS "));
            if !offered {
                return Err(("smtp server does not offer STARTTLS".to_string(), None));
            }
            conn.command(Some("STARTTLS"), |c| c == 220)
                .await
                .map_err(|f| (smtp_failure_text(&f), f.reply))?;
            // Drop any plaintext bytes left buffered before the TLS upgrade
            // (response-injection defence, CVE-2011-0411 class).
            conn.buffer.clear();
            let stream = std::mem::replace(&mut conn.stream, Stream::Closed);
            let tcp = match stream {
                Stream::Plain(tcp) => tcp,
                _ => return Err(("smtp connection closed".to_string(), None)),
            };
            let tls = tls_upgrade(tcp, params.host).await.map_err(|e| (e, None))?;
            conn.stream = Stream::Tls(Box::new(tls));
            ehlo = conn
                .command(Some(&format!("EHLO {}", params.ehlo_name)), |c| c == 250)
                .await
                .map_err(|f| (smtp_failure_text(&f), f.reply))?;
        }
        if let Some(username) = params.username {
            if !authenticate(&mut conn, &ehlo.extensions, username, params.password).await {
                return Err(("smtp authentication failed".to_string(), None));
            }
        }
        conn.command(Some(&format!("MAIL FROM:<{from}>")), |c| c == 250)
            .await
            .map_err(|f| (smtp_failure_text(&f), f.reply))?;

        let mut accepted = Vec::new();
        for recipient in recipients {
            match conn
                .command(Some(&format!("RCPT TO:<{recipient}>")), |c| {
                    c == 250 || c == 251
                })
                .await
            {
                Ok(_) => accepted.push(recipient.clone()),
                Err(fail) => {
                    // A permanent 5xx on RCPT is a different fact from a
                    // transient refusal: the instance send route reports it
                    // as `recipient_rejected` so callers can drop the address
                    // instead of retrying it.
                    let permanent = fail.reply.as_ref().map(|r| r.code >= 500).unwrap_or(true);
                    outcomes.insert(
                        recipient.clone(),
                        RecipientOutcome {
                            recipient: recipient.clone(),
                            ok: false,
                            message_id: None,
                            state: Some("failed".to_string()),
                            code: Some(if permanent {
                                "RECIPIENT_REJECTED".to_string()
                            } else {
                                "UPSTREAM_ERROR".to_string()
                            }),
                            message: Some(smtp_failure_text(&fail)),
                        },
                    );
                }
            }
        }
        if accepted.is_empty() {
            return Ok(());
        }
        conn.command(Some("DATA"), |c| c == 354)
            .await
            .map_err(|f| {
                (
                    format!("smtp DATA rejected: {}", smtp_failure_text(&f)),
                    f.reply,
                )
            })?;
        let body = dot_stuff(raw);
        let end_reply = tokio::time::timeout(SMTP_COMMAND_TIMEOUT, async {
            conn.stream
                .write_all(&body)
                .await
                .map_err(|e| SmtpFail::transport(format!("smtp write failed: {e}")))?;
            conn.stream
                .write_all(b".\r\n")
                .await
                .map_err(|e| SmtpFail::transport(format!("smtp write failed: {e}")))?;
            conn.stream
                .flush()
                .await
                .map_err(|e| SmtpFail::transport(format!("smtp flush failed: {e}")))?;
            conn.read_reply().await
        })
        .await;
        match end_reply {
            Ok(Ok(reply)) if reply.code == 250 => {
                let message_id = sanitize_for_log(&reply.text, SMTP_MESSAGE_ID_MAX_CHARS);
                for recipient in accepted {
                    outcomes.insert(
                        recipient.clone(),
                        RecipientOutcome {
                            recipient,
                            ok: true,
                            message_id: Some(message_id.clone()),
                            state: Some("provider_accepted".to_string()),
                            code: None,
                            message: None,
                        },
                    );
                }
            }
            Ok(Ok(reply)) => {
                let message = format!(
                    "smtp DATA refused: {}",
                    sanitize_for_log(&reply.text, SMTP_REPLY_TEXT_MAX_CHARS)
                );
                for recipient in accepted {
                    outcomes.insert(
                        recipient.clone(),
                        RecipientOutcome {
                            recipient,
                            ok: false,
                            message_id: None,
                            state: Some("failed".to_string()),
                            code: Some("UPSTREAM_ERROR".to_string()),
                            message: Some(message.clone()),
                        },
                    );
                }
            }
            Ok(Err(_)) | Err(_) => {
                for recipient in accepted {
                    outcomes.insert(
                        recipient.clone(),
                        RecipientOutcome {
                            recipient,
                            ok: false,
                            message_id: None,
                            state: Some("outcome_unknown".to_string()),
                            code: Some("OUTCOME_UNKNOWN".to_string()),
                            message: Some(
                                "provider outcome unknown; inspect email logs before retrying"
                                    .to_string(),
                            ),
                        },
                    );
                }
            }
        }
        Ok(())
    }
    .await;

    if let Err((message, _reply)) = result {
        fail_all(
            &mut outcomes,
            "failed",
            "UPSTREAM_ERROR",
            &sanitize_for_log(&message, SMTP_REPLY_TEXT_MAX_CHARS),
        );
    }

    // Best-effort QUIT before closing.
    if conn.command(Some("QUIT"), |c| c == 221).await.is_err() {
        // ignored
    }
    conn.stream.shutdown().await;
    ordered_outcomes(recipients, outcomes)
}

fn ordered_outcomes(
    recipients: &[String],
    mut outcomes: std::collections::HashMap<String, RecipientOutcome>,
) -> Vec<RecipientOutcome> {
    recipients
        .iter()
        .map(|recipient| {
            outcomes
                .remove(recipient)
                .unwrap_or_else(|| RecipientOutcome {
                    recipient: recipient.clone(),
                    ok: false,
                    message_id: None,
                    state: Some("outcome_unknown".to_string()),
                    code: Some("OUTCOME_UNKNOWN".to_string()),
                    message: Some(
                        "provider outcome unknown; inspect email logs before retrying".to_string(),
                    ),
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_grammar_is_strict() {
        assert!(parse_mailbox("user@example.com").is_some());
        assert!(parse_mailbox("User.Name+tag@Sub.Example.COM").is_some());
        assert!(parse_mailbox("not-an-email").is_none());
        assert!(parse_mailbox("a@b@c").is_none());
        assert!(parse_mailbox("a@example..com").is_none());
        assert!(parse_mailbox("a@-example.com").is_none());
        assert!(parse_mailbox("a b@example.com").is_none());
    }

    #[test]
    fn mime_from_header_matches_envelope_sender() {
        let raw = b"From: Acme <Acme@Example.com>\r\nTo: a@example.com\r\n\r\nbody\r\n";
        assert!(mime_from_mismatch(raw, "acme@example.com").is_none());
        let mismatch = mime_from_mismatch(raw, "other@example.com").unwrap();
        assert!(mismatch.contains("does not match"), "{mismatch}");
        let missing = mime_from_mismatch(b"To: a@example.com\r\n\r\nbody\r\n", "a@example.com");
        assert!(missing.unwrap().contains("no From header"));
    }

    /// The MIME From pin must refuse an ambiguous phrase that itself reads as
    /// an address, plus the smuggling shapes Void's proxy refuses: duplicate
    /// From headers (including `From :`), a bare CR and header control
    /// bytes. A From inside a MIME part is body, never the message sender.
    #[test]
    fn mime_from_refuses_ambiguous_phrase_and_smuggling_shapes() {
        let envelope = "acme@mail.example.test";
        let ambiguous =
            b"From: victim@example.com <acme@mail.example.test>\r\nSubject: x\r\n\r\nbody\r\n";
        let detail = mime_from_mismatch(ambiguous, envelope).expect("ambiguous phrase refused");
        assert!(detail.contains("single mailbox"), "{detail}");

        let quoted_ok =
            b"From: \"victim@example.com\" <acme@mail.example.test>\r\nSubject: x\r\n\r\nbody\r\n";
        assert!(
            mime_from_mismatch(quoted_ok, envelope).is_none(),
            "a quoted display naming another address is only a phrase"
        );

        for raw in [
            b"From: acme@mail.example.test\r\nFrom: victim@example.com\r\n\r\nbody\r\n".as_slice(),
            b"From: acme@mail.example.test\r\nFrom : victim@example.com\r\n\r\nbody\r\n".as_slice(),
            b"From: acme@mail.example.test\rFrom: victim@example.com\r\n\r\nbody\r\n".as_slice(),
            b"From: acme@mail.example.test\r\nX-Bad: a\x01b\r\n\r\nbody\r\n".as_slice(),
        ] {
            assert!(
                mime_from_mismatch(raw, envelope).is_some(),
                "must refuse {:?}",
                String::from_utf8_lossy(raw)
            );
        }
        assert!(mime_from_mismatch(
            b"From: acme@mail.example.test\r\nFrom: victim@example.com\r\n\r\nbody\r\n",
            envelope
        )
        .unwrap()
        .contains("more than one From header"));
        // The scan stops at the first empty line: a MIME part's own From is
        // body, never the message sender.
        let part_only = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nFrom: victim@example.com\r\n\r\nbody\r\n";
        assert!(mime_from_mismatch(part_only, envelope)
            .expect("no top-level From")
            .contains("no From header"));
        let with_part =
            b"From: acme@mail.example.test\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nFrom: victim@example.com\r\n\r\nbody\r\n";
        assert!(mime_from_mismatch(with_part, envelope).is_none());
    }

    /// Custom headers share one 16 KiB cap, folded continuations included;
    /// built-in headers are outside that cap.
    #[test]
    fn custom_mime_headers_are_bounded_by_bytes() {
        let mut ok = b"From: a@example.com\r\nSubject: ".to_vec();
        ok.extend(std::iter::repeat_n(b'x', 32 * 1024));
        ok.extend_from_slice(b"\r\n\r\nbody\r\n");
        assert!(validate_mime_safety(&ok).is_ok());
        assert!(custom_headers_within_limit(&ok));
        let mut raw = b"From: a@example.com\r\nX-Custom: ".to_vec();
        raw.extend(std::iter::repeat_n(b'a', 16 * 1024 + 1));
        raw.extend_from_slice(b"\r\n\r\nbody\r\n");
        assert!(!custom_headers_within_limit(&raw));
        let mut folded = b"From: a@example.com\r\nX-Fold: a\r\n ".to_vec();
        folded.extend(std::iter::repeat_n(b'b', 16 * 1024));
        folded.extend_from_slice(b"\r\n\r\nbody\r\n");
        assert!(!custom_headers_within_limit(&folded));
    }

    #[test]
    fn text_mime_carries_headers_and_body() {
        let raw = build_text_mime(
            "noreply@mail.example.com",
            "user@example.com",
            "Login code",
            "Your code is 123456\nhttps://api.example.com/email/verify/tok",
        )
        .unwrap();
        let text = String::from_utf8(raw).unwrap();
        assert!(text.contains("From: noreply@mail.example.com\r\n"));
        assert!(text.contains("Subject: Login code\r\n"));
        assert!(text.contains("https://api.example.com/email/verify/tok"));
    }
}
