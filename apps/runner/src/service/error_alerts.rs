//! Project error alert settings (the per-project `alerts` resource).
//!
//! Reads and writes `error_alert_setting` through the host monitor module:
//! recipients default to the linked Noite ID emails of principals holding
//! `instance:admin`, and the setting is disabled with a reason when the
//! operator SMTP relay is not configured.

use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::telemetry::error_alerts::{self, AlertSetting};
use crate::AppState;

/// Why error alerts cannot be sent on this runner.
pub const SMTP_DISABLED_REASON: &str =
    "Email is not configured on this runner. Set NOITE_SMTP_HOST and NOITE_EMAIL_DOMAIN to send alerts.";
/// Why alerts are unavailable when neither the project nor the instance has
/// a recipient address.
pub const NO_RECIPIENTS_REASON: &str =
    "No recipient addresses are available. Add recipients or link an instance admin to Noite ID.";

/// The project's alerts resource as served to the API and console.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AlertsView {
    /// Effective switch: stored enabled, SMTP configured, and at least one
    /// recipient.
    pub enabled: bool,
    /// Effective recipients: the explicit list when set, otherwise the
    /// instance admin defaults.
    pub recipients: Vec<String>,
    /// Recipient addresses resolved from `instance:admin` principals.
    pub default_recipients: Vec<String>,
    /// Whether `recipients` currently comes from the default list.
    pub uses_default_recipients: bool,
    /// Whether the operator SMTP relay and platform sender are configured.
    pub smtp_configured: bool,
    /// Why alerts are disabled, when they are unavailable or switched off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
}

fn internal(error: impl std::fmt::Display) -> ApiError {
    tracing::warn!(error = %error, "error alerts datastore failure");
    ApiError::internal("internal error")
}

/// Validate and normalize the explicit recipient list: valid mailboxes only,
/// lowercased and deduplicated, capped at the operator's recipient limit.
pub fn validate_recipients(raw: &[String]) -> Result<Vec<String>, ApiError> {
    if raw.len() > crate::email::MAX_RECIPIENTS {
        return Err(ApiError::bad(format!(
            "at most {} recipients are allowed",
            crate::email::MAX_RECIPIENTS
        )));
    }
    let mut out: Vec<String> = Vec::with_capacity(raw.len());
    for candidate in raw {
        let Some(address) = crate::email::normalize_address(candidate) else {
            return Err(ApiError::bad(format!(
                "invalid recipient address: {}",
                candidate.trim()
            )));
        };
        if !out.contains(&address) {
            out.push(address);
        }
    }
    Ok(out)
}

fn build_view(
    smtp_configured: bool,
    setting: &AlertSetting,
    default_recipients: Vec<String>,
) -> AlertsView {
    let uses_default_recipients = setting.recipients.is_empty();
    let recipients = if uses_default_recipients {
        default_recipients.clone()
    } else {
        setting.recipients.clone()
    };
    let effective = setting.enabled && smtp_configured && !recipients.is_empty();
    let disabled_reason = if !smtp_configured {
        Some(SMTP_DISABLED_REASON.to_string())
    } else if !setting.enabled {
        None
    } else if recipients.is_empty() {
        Some(NO_RECIPIENTS_REASON.to_string())
    } else {
        None
    };
    AlertsView {
        enabled: effective,
        recipients,
        default_recipients,
        uses_default_recipients,
        smtp_configured,
        disabled_reason,
    }
}

/// Read the project's alerts setting plus the current defaults.
pub async fn view(state: &AppState, app_id: &str) -> Result<AlertsView, ApiError> {
    let setting = error_alerts::load_setting(&state.pool, app_id)
        .await
        .map_err(internal)?;
    let defaults = error_alerts::default_recipients(&state.pool)
        .await
        .map_err(internal)?;
    Ok(build_view(
        error_alerts::smtp_configured(&state.config),
        &setting,
        defaults,
    ))
}

/// Replace the project's alerts setting. Enabling requires the operator SMTP
/// relay; explicit recipients must be verified for the project (members'
/// linked Noite ID emails, instance admins, or verified void/email
/// destinations); an empty list resets the project to the admin defaults.
pub async fn update(
    state: &AppState,
    app_id: &str,
    enabled: bool,
    recipients: &[String],
) -> Result<AlertsView, ApiError> {
    if enabled && !error_alerts::smtp_configured(&state.config) {
        return Err(ApiError::conflict_code(
            "email_not_configured",
            SMTP_DISABLED_REASON,
        ));
    }
    let recipients = validate_recipients(recipients)?;
    if !recipients.is_empty() {
        let allowed = error_alerts::allowed_recipients(&state.pool, app_id)
            .await
            .map_err(internal)?;
        for address in &recipients {
            if !allowed.contains(address) {
                return Err(ApiError::conflict_code(
                    "recipient_not_verified",
                    format!("recipient address is not verified for this project: {address}"),
                ));
            }
        }
    }
    error_alerts::save_setting(
        &state.pool,
        app_id,
        &AlertSetting {
            enabled,
            recipients,
        },
    )
    .await
    .map_err(internal)?;
    view(state, app_id).await
}
