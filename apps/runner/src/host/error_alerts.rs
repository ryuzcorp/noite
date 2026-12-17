//! Error spike email alerts (port of Void's `error-alert-monitor.ts`).
//!
//! The monitor turns production error occurrences into one email per burst:
//! occurrences accumulate per project, a burst of [`COUNT_CAP`] fires as soon
//! as the next tick runs, a smaller burst fires after [`DEBOUNCE_MS`] of
//! quiet, and one project never emails twice inside [`COOLDOWN_MS`]. The
//! window bounds are kept in Unix milliseconds so the digest reports the real
//! first and last error times, and an out-of-order batch only widens them.
//!
//! State lives in the main SQLite (`error_alert_state`), settings in
//! `error_alert_setting`; the runner scheduler ticks [`process_due_at`], which
//! sends through the operator SMTP relay from `noreply@<email domain>`.
//! Without SMTP configured the setting is disabled and nothing is sent: the
//! window resets instead of accumulating stale counts.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;

use crate::authority::{parse_scopes, Scope};
use crate::config::Config;
use crate::email::{self, EmailError};
use crate::models::now_iso;

/// Quiet period after the latest error before a sub-threshold burst fires.
pub const DEBOUNCE_MS: i64 = 120_000;
/// Immediate-fire threshold: a burst reaching this many occurrences alerts on
/// the next tick without waiting out the debounce.
pub const COUNT_CAP: i64 = 100;
/// Minimum time between two alert emails for one project.
pub const COOLDOWN_MS: i64 = 86_400_000;

/// How often the runner job looks for due alerts.
const TICK_INTERVAL: Duration = Duration::from_secs(15);

/// One project's alert settings. An absent row means the defaults: enabled,
/// with recipients resolved from the instance admins linked to Noite ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertSetting {
    pub enabled: bool,
    pub recipients: Vec<String>,
}

impl Default for AlertSetting {
    fn default() -> Self {
        Self {
            enabled: true,
            recipients: Vec::new(),
        }
    }
}

/// One project's accumulated alert window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AlertState {
    pub count: i64,
    pub first_error_ms: Option<i64>,
    pub last_error_ms: Option<i64>,
    pub last_alert_ms: Option<i64>,
    pub due_at_ms: Option<i64>,
}

/// The mail body of one error alert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundAlert {
    pub from: String,
    pub to: String,
    pub subject: String,
    pub text: String,
}

/// Delivery seam for the alert job: production sends through the operator
/// SMTP relay ([`SmtpMailer`]); tests record the exact message instead.
#[async_trait::async_trait]
pub trait AlertMailer: Send + Sync {
    async fn send(&self, mail: &OutboundAlert) -> Result<(), EmailError>;
}

/// The operator SMTP relay sender (`noreply@<NOITE_EMAIL_DOMAIN>`).
pub struct SmtpMailer<'a>(pub &'a Config);

#[async_trait::async_trait]
impl AlertMailer for SmtpMailer<'_> {
    async fn send(&self, mail: &OutboundAlert) -> Result<(), EmailError> {
        email::send_text(self.0, &mail.from, &mail.to, &mail.subject, &mail.text).await
    }
}

/// Whether the operator SMTP relay and its `noreply` platform sender are
/// configured. Alerts are disabled (and say why) without this.
pub fn smtp_configured(config: &Config) -> bool {
    if email::smtp_params(config).is_none() {
        return false;
    }
    let from = email::platform_from(config);
    let Some((local, domain)) = from.split_once('@') else {
        return false;
    };
    !local.is_empty() && !domain.is_empty() && email::local_part_reserved(local)
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The project's stored alert settings (absent row = defaults).
pub async fn load_setting(pool: &SqlitePool, app_id: &str) -> sqlx::Result<AlertSetting> {
    let row: Option<(i64, String)> =
        sqlx::query_as("SELECT enabled, recipients_json FROM error_alert_setting WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(pool)
            .await?;
    Ok(match row {
        Some((enabled, recipients_json)) => AlertSetting {
            enabled: enabled != 0,
            recipients: serde_json::from_str(&recipients_json).unwrap_or_default(),
        },
        None => AlertSetting::default(),
    })
}

pub async fn save_setting(
    pool: &SqlitePool,
    app_id: &str,
    setting: &AlertSetting,
) -> sqlx::Result<()> {
    let recipients_json =
        serde_json::to_string(&setting.recipients).unwrap_or_else(|_| "[]".to_string());
    sqlx::query(
        "INSERT INTO error_alert_setting (app_id, enabled, recipients_json, updated_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT(app_id) DO UPDATE SET \
           enabled = excluded.enabled, \
           recipients_json = excluded.recipients_json, \
           updated_at = excluded.updated_at",
    )
    .bind(app_id)
    .bind(i64::from(setting.enabled))
    .bind(&recipients_json)
    .bind(now_iso())
    .execute(pool)
    .await?;
    Ok(())
}

/// The default recipients: the linked Noite ID emails of live operator
/// principals holding `instance:admin` on an instance-scoped entitlement or
/// live, unexpired grant.
pub async fn default_recipients(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
    let now = now_iso();
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT g.resource_type, g.scopes, u.email FROM grant g \
         JOIN principal p ON p.id = g.principal_id \
         JOIN principal_identity pi ON pi.principal_id = p.id \
         JOIN identity_user u ON u.id = pi.identity_user_id \
         WHERE g.revoked_at IS NULL AND (g.expires_at IS NULL OR g.expires_at > ?) \
           AND p.disabled_at IS NULL AND u.disabled_at IS NULL AND u.email <> '' \
         UNION ALL \
         SELECT e.resource_type, e.scopes, u.email FROM entitlement e \
         JOIN principal p ON p.id = e.principal_id \
         JOIN principal_identity pi ON pi.principal_id = p.id \
         JOIN identity_user u ON u.id = pi.identity_user_id \
         WHERE e.revoked_at IS NULL \
           AND p.disabled_at IS NULL AND u.disabled_at IS NULL AND u.email <> ''",
    )
    .bind(&now)
    .fetch_all(pool)
    .await?;
    let mut emails = BTreeSet::new();
    for (resource_type, scopes_json, email) in rows {
        if resource_type != "instance" {
            continue;
        }
        let holds_admin = parse_scopes(&scopes_json).contains(&Scope::InstanceAdmin);
        if !holds_admin {
            continue;
        }
        let Some(address) = email::normalize_address(&email) else {
            continue;
        };
        emails.insert(address);
    }
    Ok(emails.into_iter().collect())
}

type StateRow = (i64, Option<i64>, Option<i64>, Option<i64>, Option<i64>);

async fn load_state(pool: &SqlitePool, app_id: &str) -> sqlx::Result<AlertState> {
    let row: Option<StateRow> = sqlx::query_as(
        "SELECT count, first_error_ms, last_error_ms, last_alert_ms, due_at_ms \
         FROM error_alert_state WHERE app_id = ?",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    Ok(row
        .map(
            |(count, first_error_ms, last_error_ms, last_alert_ms, due_at_ms)| AlertState {
                count,
                first_error_ms,
                last_error_ms,
                last_alert_ms,
                due_at_ms,
            },
        )
        .unwrap_or_default())
}

async fn save_state(pool: &SqlitePool, app_id: &str, state: &AlertState) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO error_alert_state \
           (app_id, count, first_error_ms, last_error_ms, last_alert_ms, due_at_ms, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(app_id) DO UPDATE SET \
           count = excluded.count, \
           first_error_ms = excluded.first_error_ms, \
           last_error_ms = excluded.last_error_ms, \
           last_alert_ms = excluded.last_alert_ms, \
           due_at_ms = excluded.due_at_ms, \
           updated_at = excluded.updated_at",
    )
    .bind(app_id)
    .bind(state.count)
    .bind(state.first_error_ms)
    .bind(state.last_error_ms)
    .bind(state.last_alert_ms)
    .bind(state.due_at_ms)
    .bind(now_iso())
    .execute(pool)
    .await?;
    Ok(())
}

fn reset_window(state: &mut AlertState) {
    state.count = 0;
    state.first_error_ms = None;
    state.last_error_ms = None;
    state.due_at_ms = None;
}

/// Record `count` production error occurrences for one project. `first_ms`
/// and `last_ms` are the batch's error times in Unix milliseconds (the job
/// widens the stored window with min/max, so out-of-order batches stay
/// truthful). Mirrors Void's monitor: a burst inside the cooldown accumulates
/// without scheduling, reaching [`COUNT_CAP`] schedules now, otherwise the
/// debounce timer resets to `now_ms + DEBOUNCE_MS`.
pub async fn record_occurrences(
    pool: &SqlitePool,
    app_id: &str,
    count: i64,
    first_ms: i64,
    last_ms: i64,
    now_ms: i64,
) -> sqlx::Result<()> {
    if count <= 0 {
        return Ok(());
    }
    let setting = load_setting(pool, app_id).await?;
    let mut state = load_state(pool, app_id).await?;
    if !setting.enabled {
        if state.count != 0 || state.due_at_ms.is_some() {
            reset_window(&mut state);
            save_state(pool, app_id, &state).await?;
        }
        return Ok(());
    }
    let (first, last) = if first_ms <= last_ms {
        (first_ms, last_ms)
    } else {
        (last_ms, first_ms)
    };
    if state.count == 0 {
        state.first_error_ms = Some(first);
        state.last_error_ms = Some(last);
    } else {
        state.first_error_ms = Some(
            state
                .first_error_ms
                .map_or(first, |stored| stored.min(first)),
        );
        state.last_error_ms = Some(state.last_error_ms.map_or(last, |stored| stored.max(last)));
    }
    state.count = state.count.saturating_add(count);
    if state
        .last_alert_ms
        .is_some_and(|last_alert| now_ms - last_alert < COOLDOWN_MS)
    {
        // Inside the cooldown: keep accumulating, never schedule.
        state.due_at_ms = None;
    } else if state.count >= COUNT_CAP {
        state.due_at_ms = Some(now_ms);
    } else {
        state.due_at_ms = Some(now_ms + DEBOUNCE_MS);
    }
    save_state(pool, app_id, &state).await
}

/// Format an epoch-ms instant as `YYYY-MM-DD HH:MM UTC` (Void's digest stamp).
pub fn utc_stamp(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|stamp| stamp.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "an unknown time".to_string())
}

/// Thousands-separated count, e.g. `1252` -> `1,252`.
pub fn format_count(count: i64) -> String {
    let digits = count.abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if count < 0 {
        out.push('-');
    }
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn digest_subject(slug: &str) -> String {
    format!("Error alert: {slug}")
}

/// Plain-text digest content ported from Void's `sendErrorAlertEmail`: the
/// concrete UTC window (or "recently" when no window is known), the count
/// with thousands separators, where to inspect the grouped errors, and the
/// 24-hour cooldown notice.
pub fn digest_text(slug: &str, platform: &str, count: i64, window: Option<(i64, i64)>) -> String {
    let when = match window {
        Some((start, end)) => format!("between {} and {}", utc_stamp(start), utc_stamp(end)),
        None => "recently".to_string(),
    };
    format!(
        "Error alert: {slug}\n\n\
         Your project {slug} on {platform} recorded {} error occurrences {when}.\n\n\
         Open the project's Errors page in the console to review the grouped issues.\n\n\
         You will not receive another alert for this project for 24 hours. \
         You received this email because error alerts are configured for it on {platform}.",
        format_count(count)
    )
}

fn platform_name(config: &Config) -> &str {
    let base = config.base_domain.trim();
    if base.is_empty() {
        "Noite"
    } else {
        base
    }
}

/// Fire every alert whose `due_at_ms` has arrived. Returns how many project
/// alerts were sent.
pub async fn process_due_at(
    pool: &SqlitePool,
    config: &Config,
    now_ms: i64,
    mailer: &dyn AlertMailer,
) -> anyhow::Result<usize> {
    let due: Vec<String> = sqlx::query_scalar(
        "SELECT app_id FROM error_alert_state \
         WHERE due_at_ms IS NOT NULL AND due_at_ms <= ? ORDER BY app_id",
    )
    .bind(now_ms)
    .fetch_all(pool)
    .await?;
    let mut sent = 0usize;
    for app_id in due {
        match fire_one(pool, config, &app_id, now_ms, mailer).await {
            Ok(true) => sent += 1,
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(error = %err, app = %app_id, "error alert delivery failed");
            }
        }
    }
    Ok(sent)
}

async fn fire_one(
    pool: &SqlitePool,
    config: &Config,
    app_id: &str,
    now_ms: i64,
    mailer: &dyn AlertMailer,
) -> anyhow::Result<bool> {
    let mut state = load_state(pool, app_id).await?;
    if state.due_at_ms.is_none_or(|due| due > now_ms) {
        return Ok(false);
    }
    if state.count <= 0 {
        reset_window(&mut state);
        save_state(pool, app_id, &state).await?;
        return Ok(false);
    }
    if state
        .last_alert_ms
        .is_some_and(|last_alert| now_ms - last_alert < COOLDOWN_MS)
    {
        reset_window(&mut state);
        save_state(pool, app_id, &state).await?;
        return Ok(false);
    }
    if !smtp_configured(config) {
        // Without a transport the alert cannot be delivered: drop the window
        // instead of accumulating stale counts (Void's `if (!env.EMAIL)`).
        reset_window(&mut state);
        save_state(pool, app_id, &state).await?;
        return Ok(false);
    }
    let setting = load_setting(pool, app_id).await?;
    if !setting.enabled {
        reset_window(&mut state);
        save_state(pool, app_id, &state).await?;
        return Ok(false);
    }
    let slug: Option<String> = sqlx::query_scalar("SELECT slug FROM app WHERE id = ?")
        .bind(app_id)
        .fetch_optional(pool)
        .await?;
    let Some(slug) = slug else {
        sqlx::query("DELETE FROM error_alert_state WHERE app_id = ?")
            .bind(app_id)
            .execute(pool)
            .await?;
        return Ok(false);
    };
    let recipients = if setting.recipients.is_empty() {
        default_recipients(pool).await?
    } else {
        setting.recipients
    };
    if recipients.is_empty() {
        // No address on record: not a transient failure, do not retry.
        reset_window(&mut state);
        save_state(pool, app_id, &state).await?;
        return Ok(false);
    }
    let window = match (state.first_error_ms, state.last_error_ms) {
        (Some(start), Some(end)) => Some((start, end)),
        _ => None,
    };
    let from = email::platform_from(config);
    let subject = digest_subject(&slug);
    let text = digest_text(&slug, platform_name(config), state.count, window);
    for to in &recipients {
        let mail = OutboundAlert {
            from: from.clone(),
            to: to.clone(),
            subject: subject.clone(),
            text: text.clone(),
        };
        if let Err(err) = mailer.send(&mail).await {
            tracing::warn!(
                error = %err,
                app = %app_id,
                recipient = %to,
                "error alert email failed; scheduling a retry"
            );
            state.due_at_ms = Some(now_ms + DEBOUNCE_MS);
            save_state(pool, app_id, &state).await?;
            return Ok(false);
        }
    }
    state.last_alert_ms = Some(now_ms);
    reset_window(&mut state);
    save_state(pool, app_id, &state).await?;
    Ok(true)
}

/// Runner job: every tick, fire due error alerts through the operator SMTP
/// relay. Runs for the process lifetime (spawned at boot).
pub async fn run_scheduler(pool: SqlitePool, config: Arc<Config>) {
    let mut ticker = tokio::time::interval(TICK_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        let mailer = SmtpMailer(&config);
        match process_due_at(&pool, &config, now_ms(), &mailer).await {
            Ok(0) => {}
            Ok(sent) => tracing::info!(sent, "sent error alert emails"),
            Err(err) => tracing::warn!(error = %err, "error alert job tick failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::SmtpSecurity;
    use crate::testutil::TempDir;

    struct RecordingMailer {
        sent: std::sync::Mutex<Vec<OutboundAlert>>,
        fail: bool,
    }

    impl RecordingMailer {
        fn new() -> Self {
            Self {
                sent: std::sync::Mutex::new(Vec::new()),
                fail: false,
            }
        }

        fn failing() -> Self {
            Self {
                sent: std::sync::Mutex::new(Vec::new()),
                fail: true,
            }
        }

        fn sent(&self) -> Vec<OutboundAlert> {
            self.sent.lock().expect("mailer lock").clone()
        }
    }

    #[async_trait::async_trait]
    impl AlertMailer for RecordingMailer {
        async fn send(&self, mail: &OutboundAlert) -> Result<(), EmailError> {
            if self.fail {
                return Err(EmailError::Smtp("relay refused".into()));
            }
            self.sent.lock().expect("mailer lock").push(mail.clone());
            Ok(())
        }
    }

    fn smtp_config() -> Config {
        let mut config = crate::config::config_for_tests();
        config.base_domain = "noite.example".into();
        config.void_proxy.smtp_host = "127.0.0.1".into();
        config.void_proxy.smtp_security = SmtpSecurity::None;
        config.void_proxy.email_domain = "mail.noite.example".into();
        config
    }

    async fn alert_pool(name: &str) -> (SqlitePool, TempDir) {
        let guard = TempDir::new(name);
        let url = format!(
            "sqlite:{}?mode=rwc",
            guard.path().join("noite.sqlite").display()
        );
        let pool = crate::db::connect(&url).await.expect("connect db");
        (pool, guard)
    }

    async fn seed_app(pool: &SqlitePool, slug: &str) -> String {
        let config = crate::config::config_for_tests();
        let app = crate::db::create_app(
            pool,
            &config,
            crate::db::NewApp {
                name: slug,
                slug,
                user_id: "local",
                subdomain: &format!("{slug}.localhost"),
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app");
        app.id
    }

    async fn seed_alert_recipient(pool: &SqlitePool, app_id: &str, recipients: &[&str]) {
        save_setting(
            pool,
            app_id,
            &AlertSetting {
                enabled: true,
                recipients: recipients.iter().map(|r| (*r).to_string()).collect(),
            },
        )
        .await
        .expect("save setting");
    }

    #[tokio::test]
    async fn threshold_fires_immediately_at_count_cap() {
        let (pool, _guard) = alert_pool("noite-alert-threshold").await;
        let app_id = seed_app(&pool, "spike").await;
        seed_alert_recipient(&pool, &app_id, &["ops@example.com"]).await;
        let config = smtp_config();
        let mailer = RecordingMailer::new();
        let start = 1_700_000_000_000i64;
        let first = start - 5_000;

        record_occurrences(&pool, &app_id, 40, first, start, start)
            .await
            .expect("record below cap");
        let state = load_state(&pool, &app_id).await.expect("state");
        assert_eq!(state.count, 40);
        assert_eq!(state.due_at_ms, Some(start + DEBOUNCE_MS));
        assert_eq!(
            process_due_at(&pool, &config, start + DEBOUNCE_MS - 1, &mailer)
                .await
                .expect("process"),
            0
        );

        record_occurrences(
            &pool,
            &app_id,
            60,
            start + 1_000,
            start + 1_000,
            start + 1_000,
        )
        .await
        .expect("record reaching cap");
        let state = load_state(&pool, &app_id).await.expect("state");
        assert_eq!(state.count, 100);
        assert_eq!(state.due_at_ms, Some(start + 1_000));

        assert_eq!(
            process_due_at(&pool, &config, start + 1_000, &mailer)
                .await
                .expect("process"),
            1
        );
        let sent = mailer.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].from, "noreply@mail.noite.example");
        assert_eq!(sent[0].to, "ops@example.com");
        assert_eq!(sent[0].subject, "Error alert: spike");
        assert!(
            sent[0].text.contains("recorded 100 error occurrences"),
            "{}",
            sent[0].text
        );
        assert!(sent[0].text.contains(&utc_stamp(first)), "{}", sent[0].text);
        assert!(
            sent[0].text.contains(&utc_stamp(start + 1_000)),
            "{}",
            sent[0].text
        );

        let state = load_state(&pool, &app_id).await.expect("state");
        assert_eq!(state.count, 0);
        assert_eq!(state.first_error_ms, None);
        assert_eq!(state.last_error_ms, None);
        assert_eq!(state.due_at_ms, None);
        assert_eq!(state.last_alert_ms, Some(start + 1_000));
    }

    #[tokio::test]
    async fn debounce_resets_on_each_record_and_fires_after_quiet() {
        let (pool, _guard) = alert_pool("noite-alert-debounce").await;
        let app_id = seed_app(&pool, "debounce").await;
        seed_alert_recipient(&pool, &app_id, &["ops@example.com"]).await;
        let config = smtp_config();
        let mailer = RecordingMailer::new();
        let start = 1_700_000_000_000i64;

        record_occurrences(&pool, &app_id, 5, start - 1_000, start, start)
            .await
            .expect("first record");
        record_occurrences(
            &pool,
            &app_id,
            3,
            start + 59_000,
            start + 60_000,
            start + 60_000,
        )
        .await
        .expect("second record");

        let state = load_state(&pool, &app_id).await.expect("state");
        assert_eq!(state.count, 8);
        assert_eq!(state.due_at_ms, Some(start + 60_000 + DEBOUNCE_MS));
        assert_eq!(
            process_due_at(&pool, &config, start + DEBOUNCE_MS, &mailer)
                .await
                .expect("process"),
            0,
            "the second record moved the debounce deadline"
        );
        assert_eq!(
            process_due_at(&pool, &config, start + 60_000 + DEBOUNCE_MS, &mailer)
                .await
                .expect("process"),
            1
        );
        let sent = mailer.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].text.contains("recorded 8 error occurrences"));
        assert!(sent[0].text.contains(&utc_stamp(start - 1_000)));
        assert!(sent[0].text.contains(&utc_stamp(start + 60_000)));
    }

    #[tokio::test]
    async fn out_of_order_batch_widens_the_window() {
        let (pool, _guard) = alert_pool("noite-alert-window").await;
        let app_id = seed_app(&pool, "window").await;
        seed_alert_recipient(&pool, &app_id, &["ops@example.com"]).await;
        let start = 1_700_000_000_000i64;

        record_occurrences(&pool, &app_id, 1, start + 10_000, start + 20_000, start)
            .await
            .expect("later batch");
        record_occurrences(&pool, &app_id, 1, start, start + 30_000, start + 1_000)
            .await
            .expect("earlier batch");

        let state = load_state(&pool, &app_id).await.expect("state");
        assert_eq!(state.count, 2);
        assert_eq!(state.first_error_ms, Some(start));
        assert_eq!(state.last_error_ms, Some(start + 30_000));
    }

    #[tokio::test]
    async fn cooldown_suppresses_alerts_for_24_hours_then_resumes_with_window() {
        let (pool, _guard) = alert_pool("noite-alert-cooldown").await;
        let app_id = seed_app(&pool, "cooldown").await;
        seed_alert_recipient(&pool, &app_id, &["ops@example.com"]).await;
        let config = smtp_config();
        let mailer = RecordingMailer::new();
        let start = 1_700_000_000_000i64;
        let burst_start = start - 60_000;

        record_occurrences(&pool, &app_id, 100, burst_start, start, start)
            .await
            .expect("fire burst");
        assert_eq!(
            process_due_at(&pool, &config, start, &mailer)
                .await
                .expect("process"),
            1
        );
        assert_eq!(mailer.sent().len(), 1);

        // Tail of the burst inside the cooldown accumulates without a due time.
        let inside = start + 60_000;
        record_occurrences(&pool, &app_id, 10, inside, inside, inside)
            .await
            .expect("cooldown record");
        let state = load_state(&pool, &app_id).await.expect("state");
        assert_eq!(state.count, 10);
        assert_eq!(state.due_at_ms, None);
        assert_eq!(
            process_due_at(&pool, &config, inside + 1_000, &mailer)
                .await
                .expect("process"),
            0
        );
        // Even at the cap inside the cooldown it does not schedule.
        record_occurrences(
            &pool,
            &app_id,
            90,
            inside + 5_000,
            inside + 5_000,
            inside + 5_000,
        )
        .await
        .expect("cap inside cooldown");
        let state = load_state(&pool, &app_id).await.expect("state");
        assert_eq!(state.count, 100);
        assert_eq!(state.due_at_ms, None);

        // After 24 hours the next error schedules and the digest keeps the
        // accumulated count and original window start.
        let after = start + COOLDOWN_MS + 1_000;
        record_occurrences(&pool, &app_id, 4, after, after, after)
            .await
            .expect("post-cooldown record");
        let state = load_state(&pool, &app_id).await.expect("state");
        assert_eq!(state.count, 104);
        // The accumulated count already cleared the immediate threshold.
        assert_eq!(state.due_at_ms, Some(after));
        assert_eq!(
            process_due_at(&pool, &config, after, &mailer)
                .await
                .expect("process"),
            1
        );
        let sent = mailer.sent();
        assert_eq!(sent.len(), 2);
        assert!(sent[1].text.contains("recorded 104 error occurrences"));
        assert!(sent[1].text.contains(&utc_stamp(inside)));
        assert!(sent[1].text.contains(&utc_stamp(after)));
    }

    #[tokio::test]
    async fn due_tick_inside_cooldown_resets_instead_of_sending() {
        let (pool, _guard) = alert_pool("noite-alert-cooldown-tick").await;
        let app_id = seed_app(&pool, "cooldown-tick").await;
        seed_alert_recipient(&pool, &app_id, &["ops@example.com"]).await;
        let config = smtp_config();
        let mailer = RecordingMailer::new();
        let start = 1_700_000_000_000i64;
        // State with a due alarm that somehow landed inside the cooldown.
        save_state(
            &pool,
            &app_id,
            &AlertState {
                count: 12,
                first_error_ms: Some(start),
                last_error_ms: Some(start + 1_000),
                last_alert_ms: Some(start),
                due_at_ms: Some(start + 500),
            },
        )
        .await
        .expect("save state");

        assert_eq!(
            process_due_at(&pool, &config, start + 500, &mailer)
                .await
                .expect("process"),
            0
        );
        assert!(mailer.sent().is_empty());
        let state = load_state(&pool, &app_id).await.expect("state");
        assert_eq!(state.count, 0);
        assert_eq!(state.due_at_ms, None);
    }

    #[tokio::test]
    async fn disabled_without_smtp_drops_the_window_and_sends_nothing() {
        let (pool, _guard) = alert_pool("noite-alert-no-smtp").await;
        let app_id = seed_app(&pool, "no-smtp").await;
        seed_alert_recipient(&pool, &app_id, &["ops@example.com"]).await;
        let config = crate::config::config_for_tests();
        assert!(!smtp_configured(&config));
        assert!(smtp_configured(&smtp_config()));
        let mailer = RecordingMailer::new();
        let start = 1_700_000_000_000i64;

        record_occurrences(&pool, &app_id, 100, start, start, start)
            .await
            .expect("record");
        assert_eq!(
            process_due_at(&pool, &config, start, &mailer)
                .await
                .expect("process"),
            0
        );
        assert!(mailer.sent().is_empty());
        let state = load_state(&pool, &app_id).await.expect("state");
        assert_eq!(state.count, 0);
        assert_eq!(state.due_at_ms, None);
    }

    #[tokio::test]
    async fn disabled_setting_does_not_accumulate() {
        let (pool, _guard) = alert_pool("noite-alert-disabled").await;
        let app_id = seed_app(&pool, "alerts-off").await;
        save_setting(
            &pool,
            &app_id,
            &AlertSetting {
                enabled: false,
                recipients: vec!["ops@example.com".into()],
            },
        )
        .await
        .expect("disable");
        let start = 1_700_000_000_000i64;
        record_occurrences(&pool, &app_id, 100, start, start, start)
            .await
            .expect("record");
        let state = load_state(&pool, &app_id).await.expect("state");
        assert_eq!(state.count, 0);
        assert_eq!(state.due_at_ms, None);
    }

    #[tokio::test]
    async fn send_failure_keeps_the_count_and_retries_after_debounce() {
        let (pool, _guard) = alert_pool("noite-alert-retry").await;
        let app_id = seed_app(&pool, "retry").await;
        seed_alert_recipient(&pool, &app_id, &["ops@example.com"]).await;
        let config = smtp_config();
        let failing = RecordingMailer::failing();
        let start = 1_700_000_000_000i64;

        record_occurrences(&pool, &app_id, 100, start - 1_000, start, start)
            .await
            .expect("record");
        assert_eq!(
            process_due_at(&pool, &config, start, &failing)
                .await
                .expect("process"),
            0
        );
        let state = load_state(&pool, &app_id).await.expect("state");
        assert_eq!(state.count, 100);
        assert_eq!(state.due_at_ms, Some(start + DEBOUNCE_MS));
        assert_eq!(state.last_alert_ms, None);

        let ok = RecordingMailer::new();
        assert_eq!(
            process_due_at(&pool, &config, start + DEBOUNCE_MS, &ok)
                .await
                .expect("process retry"),
            1
        );
        let sent = ok.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].text.contains("recorded 100 error occurrences"));
        let state = load_state(&pool, &app_id).await.expect("state");
        assert_eq!(state.count, 0);
        assert_eq!(state.last_alert_ms, Some(start + DEBOUNCE_MS));
    }

    #[tokio::test]
    async fn default_recipients_are_linked_instance_admins() {
        let (pool, _guard) = alert_pool("noite-alert-defaults").await;
        let now = now_iso();

        // Admin via entitlement (standing), linked to Noite ID.
        sqlx::query("INSERT INTO principal (id, kind, display, created_at) VALUES ('p-admin', 'operator', 'Admin', ?)")
            .bind(&now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO identity_user (id, email, created_at, updated_at) VALUES ('u-admin', 'Admin@Example.com', ?, ?)")
            .bind(&now).bind(&now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO principal_identity (principal_id, identity_user_id, created_at) VALUES ('p-admin', 'u-admin', ?)")
            .bind(&now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO entitlement (id, principal_id, scopes, resource_type, created_at) VALUES ('e-admin', 'p-admin', '[\"instance:admin\"]', 'instance', ?)")
            .bind(&now).execute(&pool).await.unwrap();

        // Admin via a live instance-scoped grant.
        sqlx::query("INSERT INTO principal (id, kind, display, created_at) VALUES ('p-grant', 'operator', 'Grant', ?)")
            .bind(&now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO identity_user (id, email, created_at, updated_at) VALUES ('u-grant', 'grant@example.com', ?, ?)")
            .bind(&now).bind(&now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO principal_identity (principal_id, identity_user_id, created_at) VALUES ('p-grant', 'u-grant', ?)")
            .bind(&now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, created_at) VALUES ('g-admin', 'p-grant', 'digest-grant', '[\"instance:admin\"]', 'instance', ?)")
            .bind(&now).execute(&pool).await.unwrap();

        // Non-admin, project-scoped admin, expired admin, revoked admin,
        // disabled user and disabled principal must all stay out.
        for (pid, uid, email) in [
            ("p-read", "u-read", "read@example.com"),
            ("p-proj", "u-proj", "proj@example.com"),
            ("p-expired", "u-expired", "expired@example.com"),
            ("p-revoked", "u-revoked", "revoked@example.com"),
            ("p-disabled-user", "u-disabled", "disabled-user@example.com"),
            (
                "p-disabled",
                "u-disabled-p",
                "disabled-principal@example.com",
            ),
        ] {
            sqlx::query("INSERT INTO principal (id, kind, display, created_at, disabled_at) VALUES (?, 'operator', ?, ?, ?)")
                .bind(pid)
                .bind(pid)
                .bind(&now)
                .bind((pid == "p-disabled").then_some(now.as_str()))
                .execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO identity_user (id, email, created_at, updated_at, disabled_at) VALUES (?, ?, ?, ?, ?)")
                .bind(uid)
                .bind(email)
                .bind(&now)
                .bind(&now)
                .bind((pid == "p-disabled-user").then_some(now.as_str()))
                .execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO principal_identity (principal_id, identity_user_id, created_at) VALUES (?, ?, ?)")
                .bind(pid).bind(uid).bind(&now).execute(&pool).await.unwrap();
        }
        sqlx::query("INSERT INTO entitlement (id, principal_id, scopes, resource_type, created_at) VALUES ('e-read', 'p-read', '[\"project:read\"]', 'instance', ?)")
            .bind(&now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO entitlement (id, principal_id, scopes, resource_type, project_id, created_at) VALUES ('e-proj', 'p-proj', '[\"instance:admin\"]', 'project', 'app-1', ?)")
            .bind(&now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, expires_at, created_at) VALUES ('g-expired', 'p-expired', 'digest-expired', '[\"instance:admin\"]', 'instance', '2000-01-01T00:00:00.000Z', ?)")
            .bind(&now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, revoked_at, created_at) VALUES ('g-revoked', 'p-revoked', 'digest-revoked', '[\"instance:admin\"]', 'instance', ?, ?)")
            .bind(&now).bind(&now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO entitlement (id, principal_id, scopes, resource_type, created_at) VALUES ('e-disabled-user', 'p-disabled-user', '[\"instance:admin\"]', 'instance', ?)")
            .bind(&now).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO entitlement (id, principal_id, scopes, resource_type, created_at) VALUES ('e-disabled', 'p-disabled', '[\"instance:admin\"]', 'instance', ?)")
            .bind(&now).execute(&pool).await.unwrap();

        let recipients = default_recipients(&pool).await.expect("recipients");
        assert_eq!(recipients, vec!["admin@example.com", "grant@example.com"]);

        // The default path also delivers the alert when no setting row exists.
        let app_id = seed_app(&pool, "defaults").await;
        let config = smtp_config();
        let mailer = RecordingMailer::new();
        let start = 1_700_000_000_000i64;
        record_occurrences(&pool, &app_id, 100, start, start, start)
            .await
            .expect("record");
        assert_eq!(
            process_due_at(&pool, &config, start, &mailer)
                .await
                .expect("process"),
            1
        );
        let sent = mailer.sent();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].to, "admin@example.com");
        assert_eq!(sent[1].to, "grant@example.com");
    }

    #[tokio::test]
    async fn digest_content_stamps_the_window_and_formats_counts() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(1252), "1,252");
        assert_eq!(format_count(1_000_000), "1,000,000");
        assert_eq!(utc_stamp(1_784_220_600_000), "2026-07-16 16:50 UTC");

        let start = 1_784_219_400_000; // 2026-07-16 16:30 UTC
        let end = 1_784_223_000_000; // 2026-07-16 17:30 UTC
        let text = digest_text("recappi", "noite.example", 1252, Some((start, end)));
        assert!(text.contains("2026-07-16 16:30 UTC"), "{text}");
        assert!(text.contains("2026-07-16 17:30 UTC"), "{text}");
        assert!(text.contains("1,252"), "{text}");
        assert!(!text.contains("recently"), "{text}");
        assert!(text.contains("24 hours"), "{text}");
        assert!(!text.contains("—"), "no em dashes: {text}");

        let fallback = digest_text("recappi", "noite.example", 5, None);
        assert!(fallback.contains("recently"), "{fallback}");
        assert_eq!(digest_subject("recappi"), "Error alert: recappi");
    }
}
