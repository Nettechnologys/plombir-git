//! Shared notification vocabulary and bounded, non-credential event metadata.
use serde::{Deserialize, Serialize};

macro_rules! events {
    ($($variant:ident => $key:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum Event { $($variant),+ }
        impl Event {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];
            pub fn key(self) -> &'static str { match self { $(Self::$variant => $key),+ } }
            pub fn parse(value: &str) -> Option<Self> { match value { $($key => Some(Self::$variant),)+ _ => None } }
        }
    }
}

events! {
    ReviewRequested => "review_requested", Mention => "mention", Assigned => "assigned",
    CiFailed => "ci_failed", Participating => "participating", CiTriggered => "ci_triggered",
    NewDevice => "new_device", TokenCreated => "token_created", TokenRevoked => "token_revoked",
    AgentTokenCreated => "agent_token_created", AgentTokenRevoked => "agent_token_revoked",
    SshKeyAdded => "ssh_key_added", SshKeyRemoved => "ssh_key_removed",
    SigningKeyAdded => "signing_key_added", SigningKeyRemoved => "signing_key_removed",
    DeployKeyAdded => "deploy_key_added", DeployKeyRemoved => "deploy_key_removed",
    PasskeyAdded => "passkey_added", PasskeyRemoved => "passkey_removed",
    MfaEnabled => "mfa_enabled", MfaReplaced => "mfa_replaced", MfaDisabled => "mfa_disabled",
    AccountLocked => "account_locked", BackupCodeUsed => "backup_code_used",
    BackupCodesRegenerated => "backup_codes_regenerated", PasswordChanged => "password_changed",
    PasswordReset => "password_reset", EmailChanged => "email_changed",
    ExternalLoginLinked => "external_login_linked", ExternalLoginUnlinked => "external_login_unlinked",
    AdminPasswordReset => "admin_password_reset", AdminFactorsReset => "admin_factors_reset",
    RunnerTokenCreated => "runner_token_created", RunnerTokenRevoked => "runner_token_revoked",
    NotificationSettingsChanged => "notification_settings_changed",
    RepositoryAccessChanged => "repository_access_changed",
    OrganizationAccessChanged => "organization_access_changed",
    RepositorySecurityChanged => "repository_security_changed",
    OrganizationSecurityChanged => "organization_security_changed",
    WebhookChanged => "webhook_changed",
    MirrorChanged => "mirror_changed",
    CiSecurityChanged => "ci_security_changed",
    AdminSecurityChanged => "admin_security_changed",
    AgentProfileChanged => "agent_profile_changed", BotCreated => "bot_created", BotDeleted => "bot_deleted",
}

/// Delivery classes, see [`Event::priority`].
pub const PRIORITY_ACCOUNT: i16 = 0;
pub const PRIORITY_SHARED: i16 = 1;
pub const PRIORITY_ACTIVITY: i16 = 2;

impl Event {
    pub fn security(self) -> bool {
        !matches!(
            self,
            Self::ReviewRequested
                | Self::Mention
                | Self::Assigned
                | Self::CiFailed
                | Self::Participating
                | Self::CiTriggered
        )
    }

    /// Delivery class, by who can cause the event — not by its name — so a
    /// flood one account can produce never delays a warning another account
    /// depends on. Lower is delivered first; see `notification_delivery_ops::due`.
    ///
    /// The match is exhaustive on purpose: a new event cannot be added without
    /// deciding its class. When in doubt, class [`PRIORITY_SHARED`]: it still
    /// goes ahead of activity, and nobody else can fill
    /// [`PRIORITY_ACCOUNT`] for a victim.
    pub fn priority(self) -> i16 {
        match self {
            // The account's own credentials and factors. Only the holder, or an
            // instance administrator, can cause these.
            Self::NewDevice
            | Self::TokenCreated
            | Self::TokenRevoked
            | Self::SshKeyAdded
            | Self::SshKeyRemoved
            | Self::SigningKeyAdded
            | Self::SigningKeyRemoved
            | Self::PasskeyAdded
            | Self::PasskeyRemoved
            | Self::MfaEnabled
            | Self::MfaReplaced
            | Self::MfaDisabled
            | Self::BackupCodeUsed
            | Self::BackupCodesRegenerated
            | Self::PasswordChanged
            | Self::PasswordReset
            | Self::EmailChanged
            | Self::ExternalLoginLinked
            | Self::ExternalLoginUnlinked
            | Self::AdminPasswordReset
            | Self::AdminFactorsReset
            | Self::NotificationSettingsChanged => PRIORITY_ACCOUNT,
            // Security of shared resources: other members can cause these for
            // the recipient (adding them to an organization, managing a bot,
            // a deploy key or a runner of a repository they share).
            // A failed login can lock another account without its credentials.
            Self::AccountLocked
            | Self::AgentTokenCreated
            | Self::AgentTokenRevoked
            | Self::DeployKeyAdded
            | Self::DeployKeyRemoved
            | Self::RunnerTokenCreated
            | Self::RunnerTokenRevoked
            | Self::RepositoryAccessChanged
            | Self::OrganizationAccessChanged
            | Self::RepositorySecurityChanged
            | Self::OrganizationSecurityChanged
            | Self::WebhookChanged
            | Self::MirrorChanged
            | Self::CiSecurityChanged
            | Self::AdminSecurityChanged
            | Self::AgentProfileChanged
            | Self::BotCreated
            | Self::BotDeleted => PRIORITY_SHARED,
            Self::ReviewRequested
            | Self::Mention
            | Self::Assigned
            | Self::CiFailed
            | Self::Participating
            | Self::CiTriggered => PRIORITY_ACTIVITY,
        }
    }

    pub fn default_email(self) -> bool {
        self != Self::CiTriggered
    }

    pub fn legacy_email(
        self,
        settings: &crate::entities::notification_setting::Model,
    ) -> Option<bool> {
        Some(match self {
            Self::ReviewRequested => settings.email_review_requested,
            Self::Mention => settings.email_mention,
            Self::Assigned => settings.email_assigned,
            Self::CiFailed => settings.email_ci_failed,
            Self::Participating => settings.email_participating,
            Self::CiTriggered => settings.email_ci_triggered,
            _ => return None,
        })
    }

    pub fn set_legacy_email(
        self,
        settings: &mut crate::entities::notification_setting::Model,
        value: bool,
    ) {
        match self {
            Self::ReviewRequested => settings.email_review_requested = value,
            Self::Mention => settings.email_mention = value,
            Self::Assigned => settings.email_assigned = value,
            Self::CiFailed => settings.email_ci_failed = value,
            Self::Participating => settings.email_participating = value,
            Self::CiTriggered => settings.email_ci_triggered = value,
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Locale {
    #[default]
    #[serde(rename = "en")]
    En,
    #[serde(rename = "ru")]
    Ru,
    #[serde(rename = "zh-CN")]
    ZhCn,
}

impl Locale {
    pub fn key(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Ru => "ru",
            Self::ZhCn => "zh-CN",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "en" => Some(Self::En),
            "ru" => Some(Self::Ru),
            "zh-CN" => Some(Self::ZhCn),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channels {
    pub email: bool,
    pub telegram: bool,
}

/// The only payload accepted by the durable queue. Deliberately no arbitrary
/// details/body map: audit metadata may include fields inappropriate for mail.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metadata {
    /// Internal eligibility for an organization-owner copy; never rendered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization_owner_id: Option<i64>,
    pub actor: Option<String>,
    pub name: Option<String>,
    pub fingerprint: Option<String>,
    pub ip: Option<String>,
    pub device: Option<String>,
    pub method: Option<String>,
    pub subject: Option<String>,
    pub link: Option<String>,
    pub changed: Vec<String>,
    /// Security rows to the same recipient that the enqueue bounds dropped
    /// before this one was sent. Set only by the dispatcher, see
    /// `notification_delivery_ops::take_suppressed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suppressed: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_codes: Option<u64>,
}

/// Whether `c` is dropped from the names a notice quotes, which other people
/// type: a control character, a line or paragraph separator, a character that
/// changes the direction of the text around it, or an invisible format one.
/// U+200C and U+200D stay: Persian and joined emoji are spelled with them.
fn is_deceptive(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            // Line and paragraph separators.
            '\u{2028}' | '\u{2029}'
                // Direction marks, embeddings, overrides and isolates.
                | '\u{061C}' | '\u{200E}' | '\u{200F}'
                | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
                // Invisible format characters, the deprecated format controls
                // and the tags that can spell a hidden text.
                | '\u{00AD}' | '\u{180E}' | '\u{200B}' | '\u{2060}'..='\u{2064}'
                | '\u{206A}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
                | '\u{E0001}' | '\u{E0020}'..='\u{E007F}'
        )
}

impl Metadata {
    pub fn bounded(mut self) -> Self {
        for text in [
            &mut self.actor,
            &mut self.name,
            &mut self.fingerprint,
            &mut self.device,
            &mut self.method,
            &mut self.subject,
        ]
        .into_iter()
        .flatten()
        {
            *text = text
                .chars()
                .filter(|c| !is_deceptive(*c))
                .take(256)
                .collect();
        }
        self.ip = self
            .ip
            .and_then(|ip| ip.parse::<std::net::IpAddr>().ok())
            .map(|ip| ip.to_string());
        self.link = self.link.filter(|link| {
            link.starts_with('/')
                && !link.starts_with("//")
                && !link.contains(['\\', '\r', '\n'])
                && link.len() <= 512
        });
        self.changed = self
            .changed
            .into_iter()
            .take(Event::ALL.len() * 2 + 8)
            .map(|value| {
                value
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
                    .take(80)
                    .collect()
            })
            .collect();
        self
    }
}

// Request context is safe metadata only; transport tokens/passwords never
// enter it. Database producers also work without HTTP (CLI/system actions).
tokio::task_local! { static CONTEXT: (Option<i64>, Metadata); }

pub async fn scope<F: std::future::Future>(
    actor_id: Option<i64>,
    metadata: Metadata,
    future: F,
) -> F::Output {
    CONTEXT.scope((actor_id, metadata.bounded()), future).await
}

pub fn current_metadata() -> Metadata {
    CONTEXT
        .try_with(|context| context.1.clone())
        .unwrap_or_default()
}

pub fn current_actor_id() -> Option<i64> {
    CONTEXT.try_with(|context| context.0).ok().flatten()
}

/// Internal error adapter, not a database operation. Preserve DB error identity
/// for transaction retries without rendering arbitrary error data into a string.
pub(crate) fn db_error(error: anyhow::Error) -> sea_orm::DbErr {
    error
        .downcast::<sea_orm::DbErr>()
        .unwrap_or_else(|_| sea_orm::DbErr::Custom("notification enqueue failed".into()))
}

#[cfg(test)]
mod tests {
    use super::Metadata;

    #[test]
    fn a_quoted_name_loses_the_characters_that_disguise_it() {
        let deceptive = [
            '\n'..='\n',
            '\u{00AD}'..='\u{00AD}',
            '\u{061C}'..='\u{061C}',
            '\u{180E}'..='\u{180E}',
            '\u{200B}'..='\u{200B}',
            '\u{200E}'..='\u{200F}',
            '\u{2028}'..='\u{2029}',
            '\u{202A}'..='\u{202E}',
            '\u{2060}'..='\u{2064}',
            '\u{2066}'..='\u{2069}',
            '\u{206A}'..='\u{206F}',
            '\u{FEFF}'..='\u{FEFF}',
            '\u{FFF9}'..='\u{FFFB}',
            '\u{E0001}'..='\u{E0001}',
            '\u{E0020}'..='\u{E007F}',
        ];
        for c in deceptive.into_iter().flatten() {
            let text = Some(format!("deploy{c}key"));
            let bounded = Metadata {
                actor: text.clone(),
                name: text.clone(),
                fingerprint: text.clone(),
                device: text.clone(),
                method: text.clone(),
                subject: text,
                ..Default::default()
            }
            .bounded();
            for field in [
                &bounded.actor,
                &bounded.name,
                &bounded.fingerprint,
                &bounded.device,
                &bounded.method,
                &bounded.subject,
            ] {
                assert_eq!(field.as_deref(), Some("deploykey"), "{c:?} got through");
            }
        }
    }

    #[test]
    fn a_quoted_name_keeps_the_joiners_its_script_needs() {
        let names = ["می\u{200C}خواهم", "👩\u{200D}💻", "שלום", "ключ — 部署"];
        for name in names {
            let bounded = Metadata {
                name: Some(name.into()),
                ..Default::default()
            }
            .bounded();
            assert_eq!(bounded.name.as_deref(), Some(name));
        }
    }
}
