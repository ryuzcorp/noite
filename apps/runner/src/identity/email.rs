//! Identity-specific email messages (login/verification codes and admin
//! invitations) sent through the runner's shared SMTP transport
//! (`crate::email`). The sender is always the platform's reserved local part
//! (`noreply`, in `crate::email::RESERVED_LOCAL_PARTS`), never a project
//! sender, and these platform mails bypass the project send engine and its
//! quotas.

use crate::config::Config;
use crate::email::{self, EmailError};

/// The platform sender for Noite ID mail, or `None` when no reserved platform
/// local part is configured.
fn platform_sender(cfg: &Config) -> Option<String> {
    let from = email::platform_from(cfg);
    let local = from.split_once('@').map(|(l, _)| l).unwrap_or_default();
    if from.is_empty() || !email::local_part_reserved(local) {
        return None;
    }
    Some(from)
}

pub fn email_login_enabled(cfg: &Config) -> bool {
    email::smtp_params(cfg).is_some() && platform_sender(cfg).is_some()
}

async fn send_identity(
    cfg: &Config,
    to: &str,
    subject: &str,
    text: &str,
) -> Result<(), EmailError> {
    let from = platform_sender(cfg).ok_or(EmailError::NotConfigured)?;
    email::send_text(cfg, &from, to, subject, text).await
}

/// Deliver a Noite ID sign-in/verification code.
pub async fn send_login_code(cfg: &Config, to: &str, code: &str) -> Result<(), EmailError> {
    let text = format!(
        "Your Noite ID sign-in code is {code}.\n\nIt expires in 10 minutes. If you did not request it, you can ignore this email.\n"
    );
    send_identity(cfg, to, "Your Noite ID sign-in code", &text).await
}

/// Deliver an admin invitation link.
pub async fn send_invitation(cfg: &Config, to: &str, invite_url: &str) -> Result<(), EmailError> {
    let text = format!(
        "You have been invited to Noite ID.\n\nAccept your invitation (create your passkey):\n{invite_url}\n\nThis link expires in 7 days.\n"
    );
    send_identity(cfg, to, "Your Noite ID invitation", &text).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_sender_is_reserved_and_identity_disabled_without_smtp_domain() {
        let cfg = crate::config::config_for_tests();
        assert!(!email_login_enabled(&cfg));

        let mut enabled = cfg.clone();
        enabled.void_proxy.email_domain = "mail.example.com".into();
        enabled.void_proxy.smtp_host = "127.0.0.1".into();
        enabled.void_proxy.smtp_security = crate::config::SmtpSecurity::None;
        let from = platform_sender(&enabled).expect("platform sender");
        assert_eq!(from, "noreply@mail.example.com");
        let local = from.split_once('@').unwrap().0;
        assert!(email::local_part_reserved(local));
        assert!(email_login_enabled(&enabled));
    }
}
