//! Durable post-commit delivery. Every attempt rechecks the authoritative
//! account, destination and repository permissions; transport errors are finite
//! codes only. A remote accept followed by a crash can still duplicate delivery.
use super::{settings, telegram, template};
use anyhow::Result;
use rg_db::{
    entities::{notification_delivery, user},
    notification::{Event, Locale, Metadata},
    ops::{notification_delivery_ops as queue, retired_notification_warning_ops as retired},
};
use sea_orm::{DatabaseConnection, EntityTrait};
use std::{future::Future, pin::Pin, time::Duration};

pub enum Target {
    Email(String),
    Telegram(telegram::Destination),
}

#[derive(Clone, Copy)]
pub struct Failure {
    pub code: &'static str,
    pub retry_after: Option<Duration>,
}

impl From<telegram::Error> for Failure {
    fn from(error: telegram::Error) -> Self {
        Self {
            code: error.code(),
            retry_after: error.retry_after(),
        }
    }
}

pub trait Sender: Send + Sync {
    fn send<'a>(
        &'a self,
        target: &'a Target,
        message: &'a template::Message,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<(), Failure>> + Send + 'a>>;
}

pub struct Transport {
    telegram: telegram::Client,
    smtp: Option<crate::email::SmtpConfig>,
}

impl Transport {
    pub fn new(smtp: Option<crate::email::SmtpConfig>) -> Result<Self, telegram::Error> {
        Ok(Self {
            telegram: telegram::Client::new()?,
            smtp,
        })
    }
}

impl Sender for Transport {
    fn send<'a>(
        &'a self,
        target: &'a Target,
        message: &'a template::Message,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<(), Failure>> + Send + 'a>> {
        Box::pin(async move {
            match target {
                Target::Telegram(destination) => self
                    .telegram
                    .send(destination, &message.text)
                    .await
                    .map_err(Failure::from),
                Target::Email(address) => {
                    let Some(smtp) = &self.smtp else {
                        return Err(Failure {
                            code: "smtp_unavailable",
                            retry_after: None,
                        });
                    };
                    match tokio::time::timeout(
                        Duration::from_secs(10),
                        crate::email::send_notification_email(
                            smtp,
                            address,
                            &message.subject,
                            &message.html,
                        ),
                    )
                    .await
                    {
                        Ok(Ok(())) => Ok(()),
                        // Never retain or print lettre's error: it can include
                        // an address/server reply. Bound all SMTP retries too.
                        _ => Err(Failure {
                            code: "smtp_delivery_failed",
                            retry_after: Some(Duration::from_secs(30)),
                        }),
                    }
                }
            }
        })
    }
}

pub struct Config<'a> {
    pub encryption_key: &'a str,
    pub base_url: Option<&'a str>,
    pub smtp_available: bool,
}

enum Prepared {
    Send(Target, template::Message),
    Stop(&'static str, &'static str),
    /// Preparation is temporarily blocked. Keep the payload and return the attempt.
    Release,
}

fn decrypt(value: Option<&str>, key: &[u8; 32]) -> Option<String> {
    value.and_then(|value| crate::auth::encryption::decrypt(value, key).ok())
}

enum TargetError {
    Unavailable(&'static str),
    Failed(&'static str),
    Retry,
}

impl From<TargetError> for Prepared {
    fn from(error: TargetError) -> Self {
        match error {
            TargetError::Unavailable(code) => Self::Stop("unavailable", code),
            TargetError::Failed(code) => Self::Stop("failed", code),
            TargetError::Retry => Self::Release,
        }
    }
}

fn retry_decryption() -> TargetError {
    tracing::warn!(
        code = "encryption_unavailable",
        "could not decrypt a previous notification destination or its saved token"
    );
    TargetError::Retry
}

fn open_previous(
    snapshot: &str,
    key: &[u8; 32],
) -> Result<settings::PreviousDestination, TargetError> {
    let json = crate::auth::encryption::decrypt(snapshot, key).map_err(|_| retry_decryption())?;
    serde_json::from_str(&json).map_err(|_| TargetError::Failed("invalid_destination"))
}

fn target(
    channel: &str,
    destination: settings::PreviousDestination,
    encrypted_token: Option<&str>,
    key: &[u8; 32],
    prior: bool,
    smtp: bool,
) -> Result<Target, TargetError> {
    match channel {
        "email" => {
            if !smtp {
                return Err(TargetError::Unavailable("smtp_unavailable"));
            }
            destination
                .email
                .filter(|email| !email.trim().is_empty())
                .map(Target::Email)
                .ok_or(TargetError::Unavailable("email_unavailable"))
        }
        "telegram" => {
            let chat = destination
                .chat_id
                .ok_or(TargetError::Unavailable("telegram_not_configured"))?;
            let token = decrypt(encrypted_token, key).ok_or_else(|| {
                if prior && encrypted_token.is_some() {
                    retry_decryption()
                } else {
                    TargetError::Failed("encryption_unavailable")
                }
            })?;
            telegram::Destination::new(token, chat, destination.message_thread_id)
                .map(Target::Telegram)
                .map_err(|error| TargetError::Failed(error.code()))
        }
        _ => Err(TargetError::Unavailable("channel_unavailable")),
    }
}

async fn prepare(
    db: &DatabaseConnection,
    held: &notification_delivery::Model,
    config: &Config<'_>,
) -> Result<Prepared> {
    // A deletion that committed after the claim moved a mandatory warning
    // with its lease. Release it there for delivery without the account.
    let Some(user) = user::Entity::find_by_id(held.user_id).one(db).await? else {
        if held.previous_destination_encrypted.is_some() {
            return Ok(Prepared::Release);
        }
        return Ok(Prepared::Stop("cancelled", "account_unavailable"));
    };
    if user.is_bot() {
        return Ok(Prepared::Stop("cancelled", "account_unavailable"));
    }
    if user.deleted_at.is_some() {
        return Ok(Prepared::Release);
    }
    if !user.is_active {
        return Ok(Prepared::Stop("cancelled", "account_unavailable"));
    }
    let Some(event) = Event::parse(&held.event_key) else {
        return Ok(Prepared::Stop("failed", "unknown_event"));
    };
    let prior = held.previous_destination_encrypted.is_some();
    if prior
        && (event != Event::NotificationSettingsChanged || held.is_test || held.repo_id.is_some())
    {
        return Ok(Prepared::Stop("failed", "invalid_prior_notice"));
    }
    if let Some(source) = held.event_id.strip_prefix("thread:") {
        let id = source
            .split(':')
            .next()
            .and_then(|id| id.parse::<i64>().ok());
        let note = if let Some(id) = id {
            rg_db::entities::notification::Entity::find_by_id(id)
                .one(db)
                .await?
        } else {
            None
        };
        if !note.is_some_and(|note| {
            note.user_id == held.user_id && queue::thread_event_id(&note) == held.event_id
        }) {
            return Ok(Prepared::Stop("cancelled", "thread_removed_or_superseded"));
        }
    }
    if let Some(source) = held.event_id.strip_prefix("pipeline:") {
        let id = source
            .split(':')
            .next()
            .and_then(|id| id.parse::<i64>().ok());
        let pipeline = if let Some(id) = id {
            rg_db::ops::pipeline_ops::get_pipeline(db, id).await?
        } else {
            None
        };
        // What it says is that the pipeline has started. One that was canceled meanwhile
        // or has nothing to run does not.
        if !pipeline.is_some_and(|pipeline| {
            Some(pipeline.repo_id) == held.repo_id
                && !matches!(pipeline.status.as_str(), "canceled" | "skipped")
        }) {
            return Ok(Prepared::Stop("cancelled", "pipeline_unavailable"));
        }
    }
    if let Some(repo_id) = held.repo_id {
        let Some(repo) = rg_db::ops::repo_ops::find_by_id(db, repo_id).await? else {
            return Ok(Prepared::Stop("cancelled", "repository_unavailable"));
        };
        // readers_among bypasses the normal permission cache deliberately.
        let allowed = if held.admin_only {
            crate::repo::service::can_admin_repo(db, &repo, Some(user.id)).await?
        } else {
            crate::repo::service::readers_among(db, &repo, &[user.id])
                .await?
                .contains(&user.id)
        };
        if !allowed {
            return Ok(Prepared::Stop("cancelled", "repository_access_removed"));
        }
    } else if held.admin_only && !user.is_admin {
        return Ok(Prepared::Stop("cancelled", "administrator_access_removed"));
    }
    let current = settings::get(db, user.id).await?;
    let channels = current.events[&event];
    if !prior {
        if (held.channel == "email" && !channels.email)
            || (held.channel == "telegram" && !channels.telegram)
        {
            return Ok(Prepared::Stop("cancelled", "channel_disabled"));
        }
        if held.channel == "email" && held.destination_hash != rg_db::token_digest(&user.email) {
            return Ok(Prepared::Stop("cancelled", "destination_changed"));
        }
        if held.channel == "telegram" && held.generation != current.profile.generation {
            return Ok(Prepared::Stop("cancelled", "destination_changed"));
        }
    }
    let key = crate::auth::encryption::derive_key(config.encryption_key);
    let destination = if let Some(snapshot) = held.previous_destination_encrypted.as_deref() {
        match open_previous(snapshot, &key) {
            Ok(previous) => previous,
            Err(error) => return Ok(error.into()),
        }
    } else {
        settings::PreviousDestination {
            email: Some(user.email.clone()),
            chat_id: current.profile.chat_id,
            message_thread_id: current.profile.message_thread_id,
        }
    };
    let token = if prior {
        held.previous_token_encrypted.as_deref()
    } else {
        current.profile.telegram_token_encrypted.as_deref()
    };
    let target = match target(
        &held.channel,
        destination,
        token,
        &key,
        prior,
        config.smtp_available,
    ) {
        Ok(target) => target,
        Err(error) => return Ok(error.into()),
    };
    let mut metadata: Metadata = match serde_json::from_str(&held.metadata) {
        Ok(metadata) => metadata,
        Err(_) => return Ok(Prepared::Stop("failed", "invalid_event")),
    };
    metadata = metadata.bounded();
    if let Some(org_id) = metadata.organization_owner_id {
        let member = rg_db::ops::org_ops::find_org_member(db, org_id, user.id).await?;
        let active = rg_db::ops::org_ops::get_org(db, org_id)
            .await?
            .is_some_and(|org| org.deleted_at.is_none());
        if !active || !member.is_some_and(|member| member.role == "owner") {
            return Ok(Prepared::Stop("cancelled", "organization_access_removed"));
        }
    }
    if prior && held.channel == "telegram" {
        // Enforce minimization again at send, including imported/corrupt jobs.
        metadata = Metadata {
            changed: metadata.changed,
            ..Default::default()
        };
    }
    // Only to the account itself: a previous destination may no longer be its.
    if !prior && event.priority() <= rg_db::notification::PRIORITY_SHARED {
        metadata.suppressed = queue::take_suppressed(db, held).await?;
    }
    let locale = Locale::parse(if prior {
        held.prior_locale.as_deref().unwrap_or("en")
    } else {
        &current.profile.locale
    })
    .unwrap_or_default();
    Ok(Prepared::Send(
        target,
        template::render(
            event,
            locale,
            &metadata,
            held.created_at,
            held.is_test,
            prior,
            config.base_url,
        ),
    ))
}

fn retry_at(
    attempts: i32,
    expires_at: chrono::DateTime<chrono::Utc>,
    error: Failure,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let transport = error.retry_after?;
    if attempts >= 6 {
        return None;
    }
    let backoff = Duration::from_secs(30 * (1_u64 << attempts.clamp(0, 5) as u32));
    let delay = transport.max(backoff);
    let remaining = (expires_at - now).to_std().ok()?;
    // Do not shorten Telegram's retry_after or extend the fixed job lifetime.
    // Compare Duration first, before any conversion/addition which could overflow.
    if delay >= remaining {
        return None;
    }
    let next = now.checked_add_signed(chrono::Duration::from_std(delay).ok()?)?;
    // Round upward for second-precision SQL backends: never retry earlier than
    // Telegram asked, and never push a retry beyond the fixed expiry.
    let seconds = next
        .timestamp()
        .checked_add(i64::from(next.timestamp_subsec_nanos() != 0))?;
    let next = chrono::DateTime::from_timestamp(seconds, 0)?;
    (next < expires_at).then_some(next)
}

/// Deliver one row if it can still be claimed. `Ok(false)` means another
/// worker holds it or it stopped being due; `Ok(true)` that this call settled
/// it (sent, scheduled for retry, or stopped).
pub async fn deliver_one(
    db: &DatabaseConnection,
    id: i64,
    config: &Config<'_>,
    sender: &dyn Sender,
) -> Result<bool> {
    let Some(held) = queue::claim(db, id).await? else {
        return Ok(false);
    };
    settle(db, held, config, sender).await
}

/// Prepare, send and record one row this worker holds the lease of.
async fn settle(
    db: &DatabaseConnection,
    held: notification_delivery::Model,
    config: &Config<'_>,
    sender: &dyn Sender,
) -> Result<bool> {
    match prepare(db, &held, config).await? {
        Prepared::Release => {
            queue::release(
                db,
                &held,
                chrono::Utc::now() + chrono::Duration::seconds(60),
            )
            .await?
        }
        Prepared::Stop(status, code) => queue::finish(db, &held, status, Some(code), None).await?,
        Prepared::Send(target, message) => match sender.send(&target, &message).await {
            Ok(()) => {
                if held.channel == "telegram" && held.previous_destination_encrypted.is_none() {
                    queue::confirm_telegram(db, held.user_id, held.generation).await?;
                }
                queue::finish(db, &held, "sent", None, None).await?;
            }
            Err(error) => {
                let retry = retry_at(held.attempts, held.expires_at, error, chrono::Utc::now());
                queue::finish(
                    db,
                    &held,
                    if retry.is_some() { "queued" } else { "failed" },
                    Some(error.code),
                    retry,
                )
                .await?;
            }
        },
    }
    Ok(true)
}

async fn deliver_retired(
    db: &DatabaseConnection,
    id: i64,
    config: &Config<'_>,
    sender: &dyn Sender,
) -> Result<bool> {
    let Some(held) = retired::claim(db, id).await? else {
        return Ok(false);
    };
    let lease = held
        .lease_token
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("missing retired warning lease"))?;
    let key = crate::auth::encryption::derive_key(config.encryption_key);
    let target = open_previous(&held.destination_encrypted, &key).and_then(|dest| {
        target(
            &held.channel,
            dest,
            held.token_encrypted.as_deref(),
            &key,
            true,
            config.smtp_available,
        )
    });
    let (retry, return_attempt) = match target {
        Ok(target) => {
            let changed: Vec<String> = serde_json::from_str(&held.changed)?;
            let message = template::render(
                Event::NotificationSettingsChanged,
                Locale::parse(&held.locale).unwrap_or_default(),
                &Metadata {
                    changed,
                    ..Default::default()
                }
                .bounded(),
                held.created_at,
                false,
                true,
                config.base_url,
            );
            let retry = sender
                .send(&target, &message)
                .await
                .err()
                .and_then(|error| {
                    retry_at(held.attempts, held.expires_at, error, chrono::Utc::now())
                });
            (retry, false)
        }
        Err(TargetError::Retry) => (
            Some(chrono::Utc::now() + chrono::Duration::seconds(60)),
            true,
        ),
        Err(TargetError::Unavailable(_) | TargetError::Failed(_)) => (None, false),
    };
    retired::settle(db, id, lease, retry, return_attempt).await?;
    Ok(true)
}

/// One page of deliveries, with the cleanup. Returns how many rows this pass
/// settled. The dispatcher itself runs [`drain`]; this one-page form is what
/// the tests step the queue with.
#[cfg(test)]
pub(crate) async fn pass(
    db: &DatabaseConnection,
    config: &Config<'_>,
    sender: &dyn Sender,
) -> Result<usize> {
    queue::cleanup(db).await?;
    pass_until(db, config, sender, &|| false).await
}

/// One page without the cleanup, checking `stop` between rows so a shutdown
/// does not wait for the rest of the page.
pub async fn pass_until(
    db: &DatabaseConnection,
    config: &Config<'_>,
    sender: &dyn Sender,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<usize> {
    let mut settled = 0;
    let warnings = retired::due(db, queue::PER_RECIPIENT).await?;
    let ordinary_limit = 50 - warnings.len() as u64;
    for id in warnings {
        if stop() {
            return Ok(settled);
        }
        match deliver_retired(db, id, config, sender).await {
            Ok(true) => settled += 1,
            Ok(false) => {}
            Err(_) => tracing::warn!(
                delivery_id = id,
                "retired notification warning database operation failed"
            ),
        }
    }
    for id in queue::due(db, ordinary_limit).await? {
        if stop() {
            break;
        }
        match deliver_one(db, id, config, sender).await {
            Ok(true) => settled += 1,
            Ok(false) => {}
            // The lease recovers on the next pass. Never log a payload/recipient
            // or database bind arguments through an arbitrary error source.
            Err(_) => tracing::warn!(
                delivery_id = id,
                "notification delivery database operation failed"
            ),
        }
    }
    Ok(settled)
}

/// Pass after pass while passes settle rows — what the dispatcher does between
/// its idle sleeps. A row that fails is rescheduled at least 30 seconds out and
/// a database error leaves its lease to expire, so this always ends.
pub async fn drain(
    db: &DatabaseConnection,
    config: &Config<'_>,
    sender: &dyn Sender,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<usize> {
    // Once per drain, not per page: under a backlog the pages follow one
    // another, and cleanup is the second most expensive statement of a pass.
    queue::cleanup(db).await?;
    let mut settled = 0;
    loop {
        let page = pass_until(db, config, sender, stop).await?;
        settled += page;
        if page == 0 || stop() {
            return Ok(settled);
        }
        tokio::task::yield_now().await;
    }
}

pub fn spawn_dispatcher(
    db: DatabaseConnection,
    key: String,
    smtp: Option<crate::email::SmtpConfig>,
    base_url: Option<String>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<tokio::task::JoinHandle<()>> {
    let smtp_available = smtp.is_some();
    let sender = Transport::new(smtp)?;
    Ok(tokio::spawn(async move {
        let config = Config {
            encryption_key: &key,
            base_url: base_url.as_deref(),
            smtp_available,
        };
        loop {
            if *shutdown.borrow() {
                break;
            }
            // Sleep only once a pass finds nothing to settle: a fixed pause
            // after every page capped delivery at ten rows a second, below
            // what one account can enqueue.
            let drained = {
                let stop = || *shutdown.borrow();
                drain(&db, &config, &sender, &stop).await
            };
            if drained.is_err() {
                tracing::warn!("notification delivery queue pass failed");
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                changed = shutdown.changed() => { if changed.is_err() || *shutdown.borrow() { break; } },
            }
        }
    }))
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
