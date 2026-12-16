//! SMTP delivery for Noite ID email login/recovery codes, reading the
//! operator email settings from the contract's `NOITE_SMTP_*` /
//! `NOITE_EMAIL_DOMAIN` env vars. `none` security is accepted only for a
//! loopback relay. The sender is self-contained in the identity module so
//! the identity slice does not depend on the Void email proxy.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmtpSecurity {
    Starttls,
    Tls,
    None,
}

#[cfg(test)]
thread_local! {
    static TEST_SMTP: std::cell::RefCell<Option<SmtpSettings>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_smtp(settings: Option<SmtpSettings>) {
    TEST_SMTP.with(|slot| *slot.borrow_mut() = settings);
}

#[derive(Debug, Clone)]
pub struct SmtpSettings {
    pub host: String,
    pub port: u16,
    pub security: SmtpSecurity,
    pub username: Option<String>,
    pub password: Option<String>,
    pub from: String,
}

#[derive(Debug, thiserror::Error)]
pub enum EmailError {
    #[error("email sending is not configured")]
    NotConfigured,
    #[error("email settings are invalid: {0}")]
    InvalidSettings(&'static str),
    #[error("smtp io: {0}")]
    Io(#[from] std::io::Error),
    #[error("smtp tls: {0}")]
    Tls(String),
    #[error("smtp rejected: {0}")]
    Rejected(String),
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// Read the operator email configuration from the process env. `None` when
/// SMTP is not enabled (host empty) or configuration is incomplete/invalid
/// (callers show email login unavailable rather than failing sign-in).
pub fn settings_from_env() -> Result<SmtpSettings, EmailError> {
    #[cfg(test)]
    if let Some(settings) = TEST_SMTP.with(|slot| slot.borrow().clone()) {
        return Ok(settings);
    }
    let host = std::env::var("NOITE_SMTP_HOST")
        .unwrap_or_default()
        .trim()
        .to_string();
    if host.is_empty() {
        return Err(EmailError::NotConfigured);
    }
    let security = match std::env::var("NOITE_SMTP_SECURITY")
        .unwrap_or_else(|_| "starttls".to_string())
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "starttls" => SmtpSecurity::Starttls,
        "tls" => SmtpSecurity::Tls,
        "none" => SmtpSecurity::None,
        _ => {
            return Err(EmailError::InvalidSettings(
                "NOITE_SMTP_SECURITY must be starttls, tls, or none",
            ))
        }
    };
    if security == SmtpSecurity::None && !is_loopback_host(&host) {
        return Err(EmailError::InvalidSettings(
            "plaintext SMTP is allowed only for loopback hosts",
        ));
    }
    let default_port = match security {
        SmtpSecurity::Tls => 465,
        SmtpSecurity::Starttls => 587,
        SmtpSecurity::None => 25,
    };
    let port = match std::env::var("NOITE_SMTP_PORT") {
        Ok(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse::<u16>()
            .map_err(|_| EmailError::InvalidSettings("NOITE_SMTP_PORT must be a port number"))?,
        _ => default_port,
    };
    let domain = std::env::var("NOITE_EMAIL_DOMAIN")
        .unwrap_or_default()
        .trim()
        .to_string();
    if domain.is_empty() || domain.contains([' ', '/', '@']) {
        return Err(EmailError::InvalidSettings(
            "NOITE_EMAIL_DOMAIN must be set to the shared mail domain",
        ));
    }
    let username = std::env::var("NOITE_SMTP_USERNAME")
        .ok()
        .filter(|v| !v.is_empty());
    let password = std::env::var("NOITE_SMTP_PASSWORD")
        .ok()
        .filter(|v| !v.is_empty());
    if username.is_some() != password.is_some() {
        return Err(EmailError::InvalidSettings(
            "NOITE_SMTP_USERNAME and NOITE_SMTP_PASSWORD must be set together",
        ));
    }
    Ok(SmtpSettings {
        host,
        port,
        security,
        username,
        password,
        from: format!("noreply@{domain}"),
    })
}

pub fn email_login_enabled() -> bool {
    settings_from_env().is_ok()
}

#[allow(clippy::large_enum_variant)]
enum Stream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_flush(cx),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

async fn read_line(stream: &mut Stream) -> Result<String, EmailError> {
    let mut line = Vec::new();
    loop {
        let mut b = [0u8; 1];
        let n = stream.read(&mut b).await?;
        if n == 0 {
            return Err(EmailError::Rejected(
                "connection closed by SMTP server".into(),
            ));
        }
        if b[0] == b'\n' {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(String::from_utf8_lossy(&line).into_owned());
        }
        line.push(b[0]);
        if line.len() > 16 * 1024 {
            return Err(EmailError::Rejected("SMTP response too long".into()));
        }
    }
}

async fn read_response(stream: &mut Stream) -> Result<(u16, String), EmailError> {
    let mut text = String::new();
    loop {
        let line = read_line(stream).await?;
        let code = line
            .get(0..3)
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or_else(|| EmailError::Rejected(format!("malformed SMTP response: {line}")))?;
        let cont = line.as_bytes().get(3) == Some(&b'-');
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&line);
        if !cont {
            return Ok((code, text));
        }
    }
}

async fn command(stream: &mut Stream, line: &str, expected: u16) -> Result<(), EmailError> {
    stream.write_all(line.as_bytes()).await?;
    stream.write_all(b"\r\n").await?;
    stream.flush().await?;
    let (code, text) = read_response(stream).await?;
    if code != expected {
        return Err(EmailError::Rejected(format!("{line}: {text}")));
    }
    Ok(())
}

fn tls_connector() -> Result<tokio_rustls::TlsConnector, EmailError> {
    let mut roots = rustls::RootCertStore::empty();
    let loaded = rustls_native_certs::load_native_certs();
    for cert in loaded.certs {
        let _ = roots.add(cert);
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(tokio_rustls::TlsConnector::from(std::sync::Arc::new(
        config,
    )))
}

async fn upgrade_tls(tcp: TcpStream, host: &str) -> Result<Stream, EmailError> {
    let connector = tls_connector()?;
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| EmailError::Tls(e.to_string()))?;
    let tls = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| EmailError::Tls(e.to_string()))?;
    Ok(Stream::Tls(Box::new(tls)))
}

fn check_header_value(value: &str, what: &'static str) -> Result<(), EmailError> {
    if value.contains(['\r', '\n']) || value.len() > 998 {
        return Err(EmailError::InvalidSettings(what));
    }
    Ok(())
}

/// Deliver one plain-text email through the configured SMTP relay.
pub async fn send_text(to: &str, subject: &str, text: &str) -> Result<(), EmailError> {
    let settings = settings_from_env()?;
    if to.is_empty() || !to.contains('@') || to.contains(['\r', '\n', '<', '>']) {
        return Err(EmailError::InvalidSettings(
            "recipient address is malformed",
        ));
    }
    check_header_value(&settings.from, "sender address is malformed")?;
    check_header_value(subject, "subject is malformed")?;

    let tcp = tokio::time::timeout(
        Duration::from_secs(15),
        TcpStream::connect((settings.host.as_str(), settings.port)),
    )
    .await
    .map_err(|_| {
        EmailError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "connect timeout",
        ))
    })??;
    let mut stream = match settings.security {
        SmtpSecurity::Tls => upgrade_tls(tcp, &settings.host).await?,
        SmtpSecurity::Starttls | SmtpSecurity::None => Stream::Plain(tcp),
    };
    let (code, text_resp) = read_response(&mut stream).await?;
    if code != 220 {
        return Err(EmailError::Rejected(format!("greeting: {text_resp}")));
    }
    command(&mut stream, &format!("EHLO {}", smtp_helo()), 250).await?;
    if settings.security == SmtpSecurity::Starttls {
        command(&mut stream, "STARTTLS", 220).await?;
        let Stream::Plain(tcp) = stream else {
            return Err(EmailError::Tls("STARTTLS on a TLS stream".into()));
        };
        stream = upgrade_tls(tcp, &settings.host).await?;
        command(&mut stream, &format!("EHLO {}", smtp_helo()), 250).await?;
    }
    if let (Some(user), Some(pass)) = (&settings.username, &settings.password) {
        let token = STANDARD.encode(format!("\0{user}\0{pass}"));
        command(&mut stream, &format!("AUTH PLAIN {token}"), 235).await?;
    }
    command(&mut stream, &format!("MAIL FROM:<{}>", settings.from), 250).await?;
    command(&mut stream, &format!("RCPT TO:<{to}>"), 250).await?;
    command(&mut stream, "DATA", 354).await?;
    let mut message = String::new();
    message.push_str(&format!("From: {}\r\n", settings.from));
    message.push_str(&format!("To: {to}\r\n"));
    message.push_str(&format!("Subject: {subject}\r\n"));
    message.push_str("MIME-Version: 1.0\r\n");
    message.push_str("Content-Type: text/plain; charset=utf-8\r\n");
    message.push_str("Content-Transfer-Encoding: 8bit\r\n\r\n");
    for line in text.lines() {
        if line.starts_with('.') {
            message.push('.');
        }
        message.push_str(line);
        message.push_str("\r\n");
    }
    message.push_str(".\r\n");
    stream.write_all(message.as_bytes()).await?;
    stream.flush().await?;
    let (code, text_resp) = read_response(&mut stream).await?;
    if code != 250 {
        return Err(EmailError::Rejected(format!("DATA: {text_resp}")));
    }
    let _ = command(&mut stream, "QUIT", 221).await;
    Ok(())
}

fn smtp_helo() -> String {
    let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".to_string());
    if host.is_empty() || host.contains(['\r', '\n', ' ']) {
        "localhost".to_string()
    } else {
        host
    }
}

pub async fn send_login_code(to: &str, code: &str) -> Result<(), EmailError> {
    let text = format!(
        "Your Noite ID sign-in code is {code}.\n\nIt expires in 10 minutes. If you did not request it, you can ignore this email.\n"
    );
    send_text(to, "Your Noite ID sign-in code", &text).await
}
