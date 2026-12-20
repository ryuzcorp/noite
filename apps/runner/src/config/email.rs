//! Platform mail relay vocabulary.

/// SMTP transport security for the platform mail relay (`NOITE_SMTP_SECURITY`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SmtpSecurity {
    #[default]
    Starttls,
    Tls,
    None,
}

impl SmtpSecurity {
    pub fn as_str(&self) -> &'static str {
        match self {
            SmtpSecurity::Starttls => "starttls",
            SmtpSecurity::Tls => "tls",
            SmtpSecurity::None => "none",
        }
    }

    pub fn default_port(&self) -> u16 {
        match self {
            SmtpSecurity::Starttls => 587,
            SmtpSecurity::Tls => 465,
            SmtpSecurity::None => 25,
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "starttls" => Some(SmtpSecurity::Starttls),
            "tls" => Some(SmtpSecurity::Tls),
            "none" => Some(SmtpSecurity::None),
            _ => None,
        }
    }
}

/// Who may receive a project's outbound mail (`NOITE_EMAIL_RECIPIENTS`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EmailRecipientsPolicy {
    #[default]
    Verified,
    Any,
}

impl EmailRecipientsPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            EmailRecipientsPolicy::Verified => "verified",
            EmailRecipientsPolicy::Any => "any",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "verified" => Some(EmailRecipientsPolicy::Verified),
            "any" => Some(EmailRecipientsPolicy::Any),
            _ => None,
        }
    }
}
