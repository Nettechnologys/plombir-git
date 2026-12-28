//! The one place an `audit_log` row is built.
//!
//! This module is deliberately the only writer in the workspace, and
//! `audit_writer_guard` in `rg-http` is what keeps it that way. The reason is
//! not tidiness. There used to be four byte-identical copies of `record_audit`
//! in `crates/rg-http/src/api/{admin,orgs,users,repos}.rs`, and they did not
//! drift in *mechanics* — they drifted in *meaning*. The actor column ended up
//! holding four different kinds of value: a real username, the numeric
//! `claims.sub`, an empty string, and — in `orgs.rs`, with a comment saying so —
//! the name of the **organization being acted on**. `/admin/audit` renders that
//! column as `{username} (#{user_id})`, so one list showed `alice (#7)`,
//! `7 (#7)`, a blank actor, and `acme-corp (#3)`, where `acme-corp` is not who
//! did anything (card_fcc07f8d1505, card_51f6f3a99003).
//!
//! ## Why the actor is a type
//!
//! Collapsing the copies alone would not have fixed that: a single writer taking
//! `username: &str` accepts an org name just as happily as four writers did. So
//! the actor is [`AuditActor`], it has no constructor that takes a name, and the
//! only way to get one carrying a name is to look the account up by id. A caller
//! *cannot* put an organization, an id, or an empty string in the actor column;
//! the mistake is no longer available.
//!
//! ## Why the name comes from the row and not the session
//!
//! A session minted before a rename still carries the old spelling in its
//! claims, and this column is what a human reads months later. `create_repo`
//! already resolved the actor from the account row and said so in a comment;
//! that rule is now the only one there is.
//!
//! ## Failure is never an empty string
//!
//! A lookup that failed is not "there is no actor". The two resolvers below
//! differ only in what they do about that, and the choice is a real one — see
//! [`AuditActor::resolve`] versus [`AuditActor::resolve_after_the_fact`].

use sea_orm::{DatabaseConnection, EntityTrait, NotSet, Set};

use rg_db::entities::audit_log;
use rg_db::ops::audit_log_ops::AuditEntry;

/// Who performed an audited action.
///
/// Holds an account id and, when it could be read, that account's name. There is
/// no constructor taking a name: the name is always read from the account row,
/// which is what makes "the actor column contains the actor" a property of the
/// type rather than a convention four modules each had to remember.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditActor {
    id: Option<i64>,
    name: Option<String>,
}

impl AuditActor {
    /// The name this actor will be written under, when it has one.
    ///
    /// For the call sites where the actor *is* the resource — an account adding
    /// a token or an SSH key to itself — so that the resource name comes from
    /// the same lookup the actor column does instead of a second query that
    /// could disagree with it. There is deliberately no setter: the value can
    /// only ever have come from [`AuditActor::resolve`].
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// An action no account performed — a scheduler pass, a system sweep.
    ///
    /// Both columns stay `NULL`, which is the honest encoding and the one the
    /// API renders as `null`. An empty string would render as a blank actor and
    /// be indistinguishable from a name that failed to load.
    pub fn none() -> Self {
        Self::default()
    }

    /// Resolve the acting account's name, refusing to guess.
    ///
    /// For the call sites that name the actor **before** performing the
    /// mutation. A `Err` here is a database failure, not an absent actor, and it
    /// propagates so the handler can answer `5xx` without having acted:
    /// `admin.unlock_user` used to write `.ok().flatten().unwrap_or_default()`,
    /// which folded "the query failed" and "no such user" into `""` and then
    /// went on to reset the target's login failures anyway — leaving the one
    /// record of who unlocked an account with a blank author, looking entirely
    /// routine (card_86f40189bc71, card_e2bd7026c87d).
    ///
    /// A missing row is an error here too, and for a different reason: the id
    /// comes from a gate that already resolved it against something this account
    /// owns, so the account has to exist. That is the server's inconsistency,
    /// not the caller's mistake — which is what `repo.delete` and
    /// `repo.transfer` already answered `500` for, and this keeps that.
    pub async fn resolve(db: &DatabaseConnection, user_id: i64) -> anyhow::Result<Self> {
        let name = rg_db::ops::user_ops::find_by_id(db, user_id)
            .await?
            .map(|user| user.username)
            .ok_or_else(|| anyhow::anyhow!("authenticated actor {user_id} has no account row"))?;
        Ok(Self {
            id: Some(user_id),
            name: Some(name),
        })
    }

    /// Resolve the actor for an action that has **already happened**.
    ///
    /// The mutation is done and its result is owed to the caller, so neither a
    /// failed name lookup nor a vanished row may turn a completed login or
    /// registration into a `5xx`. What they must also not do is invent a name:
    /// the row is written with the id and no name, and the reason goes to the
    /// log — the one place it can still be recovered from.
    pub async fn resolve_after_the_fact(db: &DatabaseConnection, user_id: i64) -> Self {
        match Self::resolve(db, user_id).await {
            Ok(actor) => actor,
            Err(error) => {
                tracing::warn!(
                    user_id,
                    error = %format!("{error:#}"),
                    "the actor's name could not be read for an action that already happened; the \
                     audit row keeps the id and records no name rather than a blank one"
                );
                Self {
                    id: Some(user_id),
                    name: None,
                }
            }
        }
    }

    /// The account id, for callers that need to record it elsewhere too.
    pub fn id(&self) -> Option<i64> {
        self.id
    }
}

/// Width of `audit_log.resource_name`, in characters.
const RESOURCE_NAME_MAX_CHARS: usize = 255;

/// Most bytes one row's details may take. MySQL's `TEXT` holds 65,535 and
/// refuses the insert past that, so the ceiling stays well below it.
const DETAILS_MAX_BYTES: usize = 32 * 1024;

/// What a text inside oversized details is cut to.
const DETAILS_TEXT_MAX_CHARS: usize = 512;

/// `text` as an audit column takes it: at most `max_chars` characters, ending
/// in `…` when it was cut, and no NUL, which PostgreSQL refuses in any text.
///
/// Much of what an audit row names is the caller's own words — a path, a tool,
/// a repository that does not exist. The insert is fire-and-forget, so a text
/// its column refuses loses the record of an action that did happen
/// (card_e574bdc1b5c0).
pub fn clipped(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars().map(|c| if c == '\0' { '\u{fffd}' } else { c });
    let mut kept: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        kept.pop();
        kept.push('…');
    }
    kept
}

/// `details` within [`DETAILS_MAX_BYTES`], still an object a reader can parse.
///
/// Details that fit are stored as they are. Others lose the length of their
/// texts first; if the sheer number of entries is what makes them large, the
/// short top-level fields stay — they say what the row is about — and the rest
/// goes. `truncated` marks both.
fn bounded_details(details: serde_json::Value) -> serde_json::Value {
    if details.to_string().len() <= DETAILS_MAX_BYTES {
        return details;
    }
    let mut object = match with_clipped_texts(details) {
        serde_json::Value::Object(object) => object,
        other => serde_json::Map::from_iter([("value".to_string(), other)]),
    };
    object.insert("truncated".to_string(), true.into());
    let whole = serde_json::Value::Object(object);
    if whole.to_string().len() <= DETAILS_MAX_BYTES {
        return whole;
    }
    let mut kept = serde_json::Map::from_iter([("truncated".to_string(), true.into())]);
    let mut size = 0;
    for (key, value) in whole.as_object().into_iter().flatten() {
        if value.is_object() || value.is_array() {
            continue;
        }
        size += key.len() + value.to_string().len() + 8;
        if size > DETAILS_MAX_BYTES / 2 {
            break;
        }
        kept.insert(key.clone(), value.clone());
    }
    serde_json::Value::Object(kept)
}

fn with_clipped_texts(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::String(text) => Value::String(clipped(&text, DETAILS_TEXT_MAX_CHARS)),
        Value::Array(items) => Value::Array(items.into_iter().map(with_clipped_texts).collect()),
        Value::Object(entries) => Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| (key, with_clipped_texts(value)))
                .collect(),
        ),
        other => other,
    }
}

/// The field of the details with the credential a request came through.
const CREDENTIAL: &str = "credential";
/// The field that marks what a start of the server finished.
const AFTER_RESTART: &str = "finished_after_restart";

/// One line of the audit log before it is written: who does what, from where,
/// and with which credential.
///
/// For a change that writes its own line in its own transaction, and that may be
/// finished by another process than the one that was asked for it. It is
/// therefore complete once it is built, in the request, and it can be stored.
///
/// What it says is cut to what the columns hold ([`clipped`]), here and not at the
/// call sites, so no caller can lose its row to a long name.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AuditEvent {
    user_id: Option<i64>,
    username: Option<String>,
    action: String,
    resource_type: Option<String>,
    resource_id: Option<i64>,
    resource_name: Option<String>,
    ip_address: Option<String>,
    user_agent: Option<String>,
    details: Option<serde_json::Value>,
}

impl AuditEvent {
    /// The account whose doing it is.
    pub(crate) fn actor_id(&self) -> Option<i64> {
        self.user_id
    }

    pub fn new(
        actor: &AuditActor,
        action: &str,
        resource_type: Option<&str>,
        resource_id: Option<i64>,
        resource_name: Option<&str>,
        headers: Option<&http::HeaderMap>,
        details: Option<serde_json::Value>,
    ) -> Self {
        let (ip_address, user_agent) = headers.map(extract_ip_and_ua).unwrap_or((None, None));
        Self {
            user_id: actor.id,
            username: actor.name.clone(),
            action: action.to_string(),
            resource_type: resource_type.map(str::to_string),
            resource_id,
            resource_name: resource_name.map(|name| clipped(name, RESOURCE_NAME_MAX_CHARS)),
            ip_address,
            user_agent,
            details: with_credential(
                details.map(bounded_details),
                crate::auth::credential_context::current(),
            ),
        }
    }

    /// The same event about the row `id`, which only the change itself has found.
    pub(crate) fn about(&self, id: i64) -> Self {
        Self {
            resource_id: Some(id),
            ..self.clone()
        }
    }

    /// The same event with details that only the change itself knows. They are
    /// cut to size with those it has, and the credential is kept whatever goes.
    pub(crate) fn with_details<const N: usize>(
        &self,
        more: [(&str, serde_json::Value); N],
    ) -> Self {
        let mut details = self.details.clone();
        for (name, value) in more {
            details = Some(with_field(details, name, value));
        }
        let credential = details
            .as_mut()
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|details| details.remove(CREDENTIAL));
        let mut details = details.map(bounded_details);
        if let Some(credential) = credential {
            details = Some(with_field(details, CREDENTIAL, credential));
        }
        Self {
            details,
            ..self.clone()
        }
    }

    /// For a test of a deletion that is not about its line.
    #[cfg(test)]
    pub(crate) fn of_a_test() -> Self {
        Self::new(&AuditActor::none(), "test", None, None, None, None, None)
    }

    /// The same event, brought about by a start of the server after the process
    /// that was asked for it had died.
    pub(crate) fn finished_after_restart(mut self) -> Self {
        self.details = Some(with_field(self.details, AFTER_RESTART, true.into()));
        self
    }

    /// The deletion of repository `owner/name` as a part of this event, which is
    /// the deletion of the account or organization it belonged to. It says so, and
    /// is otherwise the doing of the same person in the same way.
    ///
    /// This event may never be written: a deletion that is refused at a later
    /// repository leaves the account, and the repositories before it are gone.
    pub(crate) fn deleting_repository(&self, repo_id: i64, owner: &str, name: &str) -> Self {
        let mut details = serde_json::json!({
            "owner": owner,
            "name": name,
            "deleted_with": {
                "action": self.action,
                "type": self.resource_type,
                "id": self.resource_id,
                "name": self.resource_name,
            },
        });
        for how in [CREDENTIAL, AFTER_RESTART] {
            if let Some(how_it_was_done) = self.details.as_ref().and_then(|whole| whole.get(how)) {
                details[how] = how_it_was_done.clone();
            }
        }
        Self {
            action: "repo.delete".to_string(),
            resource_type: Some("repo".to_string()),
            resource_id: Some(repo_id),
            resource_name: Some(clipped(&format!("{owner}/{name}"), RESOURCE_NAME_MAX_CHARS)),
            details: Some(details),
            ..self.clone()
        }
    }

    /// The line as of now, for a transaction to write.
    pub fn entry(&self) -> AuditEntry {
        AuditEntry::new(self.row())
    }

    /// Every line is made here, and so is the check that it will be written: a
    /// client that hangs up between an action and its line would leave the one
    /// without the other. Built with debug assertions, as the tests are, the
    /// server refuses to.
    fn row(&self) -> audit_log::ActiveModel {
        debug_assert!(
            crate::task_tracker::may_be_dropped().is_none(),
            "the line about `{}` is lost if the client hangs up now: do the action and \
             write its line in one task (`AppState::tracked_ref_operation`, or a route \
             of a table with `carried_out_on`)",
            self.action
        );
        audit_log::ActiveModel {
            id: NotSet,
            user_id: Set(self.user_id),
            username: Set(self.username.clone()),
            action: Set(self.action.clone()),
            resource_type: Set(self.resource_type.clone()),
            resource_id: Set(self.resource_id),
            resource_name: Set(self.resource_name.clone()),
            ip_address: Set(self.ip_address.clone()),
            user_agent: Set(self.user_agent.clone()),
            details: Set(self.details.as_ref().map(ToString::to_string)),
            created_at: Set(chrono::Utc::now()),
        }
    }
}

/// Record an audit event. Never fails the caller.
///
/// What the row says is cut to what its columns hold ([`clipped`]), here and
/// not at the call sites, so no caller can lose its row to a long name.
///
/// Fire-and-forget by design — an audit write that could fail a request would
/// make the journal a liability rather than a record. The warning below is
/// therefore the *only* trace such an event leaves, so it names what the event
/// was about rather than merely that a write failed.
///
/// What moves or deletes stored bytes does not go through here: see
/// [`AuditEvent`].
#[tracing::instrument(skip(db, headers, details, resource_name), fields(action = %action))]
#[allow(clippy::too_many_arguments)]
pub async fn record(
    db: &DatabaseConnection,
    actor: &AuditActor,
    action: &str,
    resource_type: Option<&str>,
    resource_id: Option<i64>,
    resource_name: Option<&str>,
    headers: Option<&http::HeaderMap>,
    details: Option<serde_json::Value>,
) {
    let event = AuditEvent::new(
        actor,
        action,
        resource_type,
        resource_id,
        resource_name,
        headers,
        details,
    );
    record_event(db, &event).await;
}

/// [`record`] for an event that is put together already.
pub async fn record_event(db: &DatabaseConnection, event: &AuditEvent) {
    if let Err(error) = audit_log::Entity::insert(event.row()).exec(db).await {
        tracing::warn!(
            action = %event.action,
            user_id = ?event.user_id,
            resource_type = ?event.resource_type,
            resource_id = ?event.resource_id,
            resource_name = ?event.resource_name,
            error = %format!("{error:#}"),
            "audit event not written — this action leaves no trace in the audit log"
        );
    }
}

/// Stamp the credential the request came through onto an audit row's details.
///
/// An action an agent took through a Personal Access Token — and, on this
/// instance's MCP endpoint, through which tool — is otherwise indistinguishable
/// from the same action taken in the browser: the actor column names the
/// account and nothing else. The stamp lives under one key, `credential`, so it
/// can never overwrite a field the caller wrote.
fn with_credential(
    details: Option<serde_json::Value>,
    credential: Option<crate::auth::credential_context::CredentialContext>,
) -> Option<serde_json::Value> {
    let Some(credential) = credential.filter(|c| c.token_id.is_some() || c.mcp_tool.is_some())
    else {
        return details;
    };
    let mut stamp = serde_json::Map::new();
    if let Some(token_id) = credential.token_id {
        stamp.insert("token_id".to_string(), token_id.into());
    }
    if let Some(tool) = credential.mcp_tool {
        stamp.insert("mcp_tool".to_string(), tool.into());
    }
    Some(with_field(
        details,
        CREDENTIAL,
        serde_json::Value::Object(stamp),
    ))
}

/// `details` with one more field.
fn with_field(
    details: Option<serde_json::Value>,
    name: &str,
    value: serde_json::Value,
) -> serde_json::Value {
    let mut object = match details {
        Some(serde_json::Value::Object(object)) => object,
        None => serde_json::Map::new(),
        Some(other) => {
            let mut object = serde_json::Map::new();
            object.insert("value".to_string(), other);
            object
        }
    };
    object.insert(name.to_string(), value);
    serde_json::Value::Object(object)
}

/// The request header under which the HTTP server hands the resolved client
/// address down to code that sees only a `HeaderMap`.
///
/// `rg-http` strips it from every incoming request and writes it back with the
/// address it resolved against `[rate_limit].trusted_proxies` — the right-most
/// untrusted hop of `X-Forwarded-For`, or the TCP peer. A value under this
/// name is therefore always the server's, never the client's, which is the
/// whole point: `X-Forwarded-For` itself is whatever the client chose to write
/// (card_5d48237b16b0).
pub const CLIENT_IP_HEADER: &str = "x-plombir-git-client-ip";

/// Client IP and User-Agent, as far as either can be trusted.
///
/// The address is the one the server resolved ([`CLIENT_IP_HEADER`]); none is
/// recorded when there is none, rather than one the client wrote. It is parsed
/// as an `IpAddr` rather than copied through, so a column an operator reads as
/// an address only ever holds one. The User-Agent is cut at 512 characters — it
/// is a header, and its length is the client's choice.
pub fn extract_ip_and_ua(headers: &http::HeaderMap) -> (Option<String>, Option<String>) {
    let ip_address = headers
        .get(CLIENT_IP_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<std::net::IpAddr>().ok())
        .map(|address| address.to_string());

    let user_agent = headers
        .get(http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.chars().take(512).collect());

    (ip_address, user_agent)
}

#[cfg(test)]
mod bounds_tests {
    use super::*;

    #[test]
    fn a_text_is_cut_on_a_character_and_says_so() {
        assert_eq!(clipped("alice/app", 255), "alice/app");
        assert_eq!(clipped("ёжик", 4), "ёжик");
        assert_eq!(clipped("ёжики", 4), "ёжи…");
        assert_eq!(clipped("a\0b", 255), "a\u{fffd}b");
    }

    #[test]
    fn details_that_fit_are_stored_as_they_are() {
        let details = serde_json::json!({ "path": "x".repeat(20_000), "n": 1 });
        assert_eq!(bounded_details(details.clone()), details);
    }

    #[test]
    fn oversized_details_keep_what_the_row_is_about() {
        let long_text = bounded_details(serde_json::json!({
            "tool": "read_file",
            "nested": { "path": "\0".repeat(100_000) },
        }));
        assert!(long_text.to_string().len() <= DETAILS_MAX_BYTES);
        assert_eq!(long_text["tool"], "read_file");
        assert_eq!(long_text["truncated"], true);
        assert!(long_text["nested"]["path"].is_string());

        let many = bounded_details(serde_json::json!({
            "tool": "read_file",
            "entries": vec!["entry"; 50_000],
        }));
        assert!(many.to_string().len() <= DETAILS_MAX_BYTES);
        assert_eq!(many["tool"], "read_file");
        assert_eq!(many["truncated"], true);
        assert!(many.get("entries").is_none());

        let bare = bounded_details(serde_json::json!("x".repeat(100_000)));
        assert!(bare["value"].is_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectOptions, Database};

    /// A database with every table, and one with none — the second is how a
    /// failing lookup is produced without a mock backend: `users` simply is not
    /// there, so `find_by_id` returns a real `DbErr` rather than `Ok(None)`.
    async fn db(migrated: bool) -> DatabaseConnection {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options)
            .await
            .expect("connect in-memory database");
        if migrated {
            rg_db::run_migrations(&db).await.expect("run migrations");
        }
        db
    }

    /// The distinction card_86f40189bc71 and card_e2bd7026c87d are both about:
    /// a lookup that *failed* is not an actor that is *absent*, and neither of
    /// them is an empty name.
    ///
    /// `admin.unlock_user` used to collapse all three into `""` with
    /// `.ok().flatten().unwrap_or_default()` and then reset the target's login
    /// failures anyway — so the only record of who unlocked an account carried a
    /// blank author and looked entirely routine.
    #[tokio::test]
    async fn a_failed_lookup_is_refused_and_never_becomes_a_blank_name() {
        let broken = db(false).await;

        let refused = AuditActor::resolve(&broken, 7)
            .await
            .expect_err("a database failure must not pass for an actor");
        assert!(
            format!("{refused:#}").to_lowercase().contains("users"),
            "the refusal has to name what could not be read: {refused:#}"
        );

        // The after-the-fact resolver cannot refuse — the action already
        // happened — but it must degrade to "id, no name", never to a name.
        let degraded = AuditActor::resolve_after_the_fact(&broken, 7).await;
        assert_eq!(degraded.id(), Some(7), "the identity is not lost");
        assert_eq!(
            degraded.name, None,
            "a failed lookup invented a name instead of recording none"
        );
        assert_ne!(
            degraded.name.as_deref(),
            Some(""),
            "an empty name is what the journal cannot tell from a missing one"
        );
    }

    /// An actor id with no row is the server's inconsistency, not an anonymous
    /// action: every caller of `resolve` got that id from a gate that had
    /// already resolved it against something the account owns.
    #[tokio::test]
    async fn an_actor_id_with_no_account_row_is_refused_rather_than_left_nameless() {
        let empty = db(true).await;
        let refused = AuditActor::resolve(&empty, 7)
            .await
            .expect_err("an id with no account row must not pass for an actor");
        assert!(
            format!("{refused:#}").contains("no account row"),
            "{refused:#}"
        );
    }

    /// The encoding the whole phase turns on: no actor is `NULL`, not `""`.
    /// `/admin/audit` renders a blank string as a blank actor, which reads like
    /// a name that failed to load rather than an action nobody performed.
    #[test]
    fn an_action_with_no_account_carries_no_name_rather_than_an_empty_one() {
        let actor = AuditActor::none();
        assert_eq!(actor.id(), None);
        assert_eq!(
            actor.name, None,
            "an absent actor must not be an empty name"
        );
    }

    /// Only the address the server resolved is recorded — never one the client
    /// wrote into a forwarding header (card_5d48237b16b0).
    #[test]
    fn only_the_server_resolved_address_is_recorded() {
        let mut headers = http::HeaderMap::new();
        headers.insert("X-Forwarded-For", "203.0.113.7".parse().unwrap());
        headers.insert("X-Real-IP", "203.0.113.8".parse().unwrap());
        assert_eq!(extract_ip_and_ua(&headers).0, None);

        headers.insert(CLIENT_IP_HEADER, "198.51.100.9".parse().unwrap());
        assert_eq!(
            extract_ip_and_ua(&headers).0.as_deref(),
            Some("198.51.100.9")
        );

        headers.insert(CLIENT_IP_HEADER, "not-an-ip".parse().unwrap());
        assert_eq!(extract_ip_and_ua(&headers).0, None);
    }

    /// A row written while a token is the request's credential says which one,
    /// and through which MCP tool — under its own key, never over a caller's.
    #[test]
    fn the_credential_is_stamped_under_its_own_key() {
        use crate::auth::credential_context::CredentialContext;
        let credential = CredentialContext {
            user_id: 7,
            token_id: Some(11),
            mcp_tool: Some("create_pr".to_string()),
            deny_protected_writes: false,
            write_ref_prefix: None,
            agent_run_attempt_id: None,
        };

        let stamped = with_credential(
            Some(serde_json::json!({"number": 3, "credential": "caller's"})),
            Some(credential.clone()),
        )
        .unwrap();
        assert_eq!(stamped["number"], 3);
        assert_eq!(stamped["credential"]["token_id"], 11);
        assert_eq!(stamped["credential"]["mcp_tool"], "create_pr");

        let wrapped = with_credential(Some(serde_json::json!("text")), Some(credential)).unwrap();
        assert_eq!(wrapped["value"], "text");
        assert_eq!(wrapped["credential"]["token_id"], 11);

        // A browser session publishes no token: the row stays as written.
        let session = CredentialContext {
            user_id: 7,
            ..Default::default()
        };
        assert_eq!(with_credential(None, Some(session)), None);
        assert_eq!(with_credential(None, None), None);
    }

    /// The User-Agent's length is the client's choice, so the column's is ours.
    #[test]
    fn an_unbounded_user_agent_is_cut_to_a_bounded_one() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::USER_AGENT,
            "a".repeat(4096).parse().expect("a long header value"),
        );
        assert_eq!(extract_ip_and_ua(&headers).1.map(|ua| ua.len()), Some(512));
    }
}
