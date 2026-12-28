//! What an account can do about itself, and what an administrator can do to
//! hand one over.
//!
//! Before this module a signed-in user could change nothing about their own
//! account: not the password (so a compromised one stayed compromised, and on
//! an instance without SMTP a forgotten one took a database edit), not the
//! profile, not the address, not the picture, and an account could only be
//! removed by an administrator (card_ca894e30ac80). And an instance with
//! registration closed and no identity provider had no way at all to add a
//! colleague: administrators could edit accounts but not create one
//! (card_9f18b657580b).
//!
//! Every password written here goes through the same compare-and-swap: it
//! revokes the account's sessions and reset links in the commit that replaces
//! it, and a password an administrator chose carries
//! `password_change_required`, which every password door refuses until its
//! holder has picked their own (see [`crate::auth::lockout::PasswordAttempt`]).

use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use sea_orm::{DatabaseConnection, Set};

use rg_db::email_address::email_lookup_key;
use rg_db::entities::user::Model as User;
use rg_db::ops::user_ops;

use super::service::{bare_email, ldap_directory_holds, validate_username, LdapDirectories};
use crate::auth::password;

/// Longest `display_name` an account may set for itself.
pub const MAX_DISPLAY_NAME_CHARS: usize = 255;
/// Longest `bio` an account may set for itself.
pub const MAX_BIO_CHARS: usize = 2000;

/// How long a link proving an address stays usable.
pub const EMAIL_CONFIRMATION_LIFETIME: Duration = Duration::hours(24);

/// At most one mail per address in this window, whatever triggers it.
///
/// Registration and the address change are endpoints that mail an address the
/// requester typed; the rate limiter in front of them counts *clients*, so
/// without this a handful of clients could fill one stranger's inbox.
pub const EMAIL_COOLDOWN: Duration = Duration::minutes(5);

// ── Passwords ────────────────────────────────────────────────────────────

/// Check `new_password` against the rules every password here follows.
pub fn validate_new_password(new_password: &str, username: &str) -> Result<()> {
    password::PasswordValidator::standard()
        .validate_with_username(new_password, username)
        .map_err(|error| crate::error::invalid_request(error.to_string()))
}

/// Replace `user`'s password with `new_password`, after the caller has proved
/// the current one against `user.password_hash`.
///
/// Returns the account as committed — with the `session_version` the caller's
/// fresh session has to carry, since every older one was just revoked.
pub async fn change_password(
    db: &DatabaseConnection,
    user: &User,
    new_password: &str,
) -> Result<User> {
    if user.auth_provider != "local" {
        return Err(crate::error::invalid_request(format!(
            "this account signs in through {}, which holds its password",
            user.auth_provider
        )));
    }
    validate_new_password(new_password, &user.username)?;
    if password::verify_password(new_password, &user.password_hash)
        .await
        .with_context(|| format!("cannot verify the password of user {}", user.id))?
    {
        return Err(crate::error::invalid_request(
            "the new password must differ from the current one",
        ));
    }
    let new_hash = password::hash_password(new_password)
        .await
        .context("failed to hash the new password")?;
    user_ops::change_password(db, user.id, &user.password_hash, &new_hash)
        .await?
        .ok_or_else(|| {
            // The stored hash is no longer the one the current password was
            // proved against — a reset or an administrator got there first — or
            // the account closed meanwhile. Either way this request proved a
            // password that is gone.
            crate::error::conflict(
                "the password changed while this request was in flight; sign in again",
            )
        })
}

/// A password an administrator hands over, shown once.
///
/// 20 symbols from 58 (`a-z`, `A-Z` and `2-9` without the look-alikes
/// `l`/`I`/`O`/`0`/`1`) is about 117 bits — read off a screen and typed once,
/// then replaced. A `-` every five symbols keeps it legible and satisfies the
/// special-character rule the validator applies to every password.
pub fn generate_temporary_password() -> String {
    use rand::RngCore;
    const ALPHABET: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::rngs::OsRng;
    loop {
        let mut raw = [0u8; 20];
        rng.fill_bytes(&mut raw);
        let symbols: Vec<char> = raw
            .iter()
            // Rejection would be exact; 256 % 58 = 24 leaves a bias of under
            // one part in ten on a few symbols, which costs ~0.1 bit in 117.
            .map(|byte| ALPHABET[*byte as usize % ALPHABET.len()] as char)
            .collect();
        let candidate = symbols
            .chunks(5)
            .map(|chunk| chunk.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("-");
        // Every class the validator demands, by construction of the loop.
        if password::PasswordValidator::standard()
            .validate(&candidate)
            .is_ok()
        {
            return candidate;
        }
    }
}

/// A new local account with a password its holder must replace on first use.
pub struct ProvisionedAccount {
    pub user: User,
    pub temporary_password: String,
}

/// Create a local account for someone, as an instance administrator.
///
/// The same rules as self-registration: a name no account, organization or
/// page holds, an address no account holds, nothing an enabled directory
/// already owns. The password is generated, shown once to the administrator,
/// and opens nothing until its holder has chosen their own.
pub async fn create_account(
    db: &DatabaseConnection,
    by: Option<i64>,
    directories: LdapDirectories<'_>,
    username: &str,
    email: &str,
    display_name: Option<&str>,
    is_admin: bool,
) -> Result<ProvisionedAccount> {
    let display_name = normalize_text("display_name", display_name, MAX_DISPLAY_NAME_CHARS)?;
    let email = &ensure_new_identity(db, username, email).await?;
    if ldap_directory_holds(db, directories, username, Some(email)).await? {
        return Err(crate::error::conflict(format!(
            "username '{username}' or email '{email}' belongs to a directory account; \
             it is created when that person first signs in"
        )));
    }

    let temporary_password = generate_temporary_password();
    let password_hash = password::hash_password(&temporary_password)
        .await
        .context("failed to hash the temporary password")?;
    let now = Utc::now();
    let user = user_ops::create_for(
        db,
        by,
        rg_db::entities::user::ActiveModel {
            username: Set(username.to_string()),
            email: Set(email.to_string()),
            password_hash: Set(password_hash),
            display_name: Set(display_name),
            is_admin: Set(is_admin),
            is_active: Set(true),
            password_change_required: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            ..Default::default()
        },
    )
    .await
    .map_err(|error| {
        if rg_db::is_unique_violation_anyhow(&error) {
            crate::error::conflict("username or email is already registered")
        } else {
            error
        }
    })?;
    Ok(ProvisionedAccount {
        user,
        temporary_password,
    })
}

/// A name and an address a new local account may take: well-formed, not a
/// page of this application, and held by no account or organization. Returns
/// the address in the spelling it is stored in.
async fn ensure_new_identity(
    db: &DatabaseConnection,
    username: &str,
    email: &str,
) -> Result<String> {
    validate_username(username)?;
    if crate::namespace::owner_name_is_taken(db, username).await? {
        return Err(crate::error::conflict(format!(
            "username '{username}' is already taken"
        )));
    }
    if user_ops::mailbox_is_taken(db, email, None).await? {
        return Err(crate::error::conflict(format!(
            "email '{email}' is already registered"
        )));
    }
    // After the lookup, which reads the address out of `Name <address>`: that a
    // taken one is taken is the more useful answer of the two.
    bare_email(email)
}

// ── Administrators from the host ─────────────────────────────────────────

/// What `plombir-git create-admin` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminBootstrap {
    /// A new account was created with the instance-admin flag.
    Created,
    /// The named account existed and was promoted.
    Promoted,
    /// The named account was an instance admin already; nothing changed.
    AlreadyAdmin,
}

/// Create an instance administrator from the host.
///
/// The host-side door to the account the one-time setup token guards over
/// HTTP: whoever runs this holds the database, which is the position of trust
/// the token stands in for. Same rules as [`create_account`] for the name and
/// the address, and the rule every password here follows. Not routed through
/// `service::register`, which hands the admin flag to the first row only: a
/// second administrator added from the shell is asked for on purpose.
///
/// The directory check [`create_account`] makes is not made here: it needs
/// the at-rest key and the transport policy of a running server, and the
/// operator at the shell already decides who the account belongs to.
pub async fn create_admin_account(
    db: &DatabaseConnection,
    username: &str,
    email: &str,
    plaintext_password: &str,
) -> Result<User> {
    let email = &ensure_new_identity(db, username, email).await?;
    validate_new_password(plaintext_password, username)?;

    let password_hash = password::hash_password(plaintext_password)
        .await
        .context("failed to hash password")?;
    let now = Utc::now();
    user_ops::create(
        db,
        rg_db::entities::user::ActiveModel {
            username: Set(username.to_string()),
            email: Set(email.to_string()),
            password_hash: Set(password_hash),
            is_admin: Set(true),
            is_active: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            ..Default::default()
        },
    )
    .await
    .map_err(|error| {
        if rg_db::is_unique_violation_anyhow(&error) {
            crate::error::conflict("username or email is already registered")
        } else {
            error
        }
    })
}

/// Give an existing account the instance-admin flag, from the host.
///
/// Only an account a person signs in with: a deleted account keeps its row as
/// a tombstone, a deactivated one was switched off by an administrator, and a
/// bot acts for its owner — none of them is the person the operator means, and
/// promoting one would hand the flag to whoever brings it back. The same three
/// conditions guard the write itself, so an account deactivated between the
/// lookup and the update is not promoted either.
///
/// `expected_email`, when given, must be the account's own address, so a typo
/// in the name cannot promote a stranger.
pub async fn promote_to_admin(
    db: &DatabaseConnection,
    user: User,
    expected_email: Option<&str>,
) -> Result<AdminBootstrap> {
    use rg_db::entities::user::{Column, Entity};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, TransactionTrait};

    if user.deleted_at.is_some() {
        return Err(crate::error::conflict(format!(
            "the account '{}' was deleted; a deleted account cannot become an administrator",
            user.username
        )));
    }
    if !user.is_active {
        return Err(crate::error::conflict(format!(
            "the account '{}' is deactivated; reactivate it before promoting it",
            user.username
        )));
    }
    if user.bot_owner_id.is_some() {
        return Err(crate::error::conflict(format!(
            "'{}' is a bot account; a bot cannot be an instance administrator",
            user.username
        )));
    }
    if let Some(expected) = expected_email {
        if email_lookup_key(expected) != email_lookup_key(&user.email) {
            return Err(crate::error::conflict(format!(
                "the account '{}' is registered with a different email address; \
                 check the name, or leave --email out to promote it as it is",
                user.username
            )));
        }
    }
    if user.is_admin {
        return Ok(AdminBootstrap::AlreadyAdmin);
    }

    // The promotion and the notice to the other administrators commit
    // together: a new administrator made from the host must not be silent
    // (L25), and a failed notice must not leave a silent administrator.
    //
    // Begun again when the database ends it: telling the administrators locks
    // their accounts after this one, and a demotion on a running server locks
    // them before it.
    let user = &user;
    rg_db::contention::retry_transaction("promote an account", || async move {
        let txn = db.begin().await.context("begin the promotion")?;
        let promoted = Entity::update_many()
            .col_expr(Column::IsAdmin, sea_orm::sea_query::Expr::value(true))
            .col_expr(
                Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(Column::Id.eq(user.id))
            .filter(Column::DeletedAt.is_null())
            .filter(Column::IsActive.eq(true))
            .filter(Column::BotOwnerId.is_null())
            .exec(&txn)
            .await
            .context("promote the account to instance admin")?;
        if promoted.rows_affected == 0 {
            txn.rollback().await.ok();
            return Err(crate::error::conflict(format!(
                "the account '{}' changed while it was being promoted; look at it and run again",
                user.username
            )));
        }
        rg_db::ops::security_notification_ops::system_event(
            &txn,
            "account_authority_changed",
            Some(user.id),
        )
        .await?;
        txn.commit().await.context("commit the promotion")?;
        Ok(AdminBootstrap::Promoted)
    })
    .await
}

/// Give `target_user_id` a new password chosen by an administrator, which its
/// holder must replace on first use. Every session and reset link the account
/// had is revoked in the same commit. `by` is that administrator, asked for once
/// more by the write ([`rg_db::ops::administration_ops::begin_on_instance`]).
pub async fn reset_password(
    db: &DatabaseConnection,
    by: Option<i64>,
    target_user_id: i64,
) -> Result<ProvisionedAccount> {
    let target = user_ops::find_by_id(db, target_user_id)
        .await?
        .ok_or_else(|| crate::error::not_found("user"))?;
    if target.auth_provider != "local" {
        return Err(crate::error::invalid_request(format!(
            "this account signs in through {}, which holds its password",
            target.auth_provider
        )));
    }
    let temporary_password = generate_temporary_password();
    let password_hash = password::hash_password(&temporary_password)
        .await
        .context("failed to hash the temporary password")?;
    let user = user_ops::set_password_by_administrator(db, by, target.id, &password_hash)
        .await?
        .ok_or_else(|| crate::error::not_found("user"))?;
    Ok(ProvisionedAccount {
        user,
        temporary_password,
    })
}

/// What [`reset_mfa`] took off an account.
#[derive(Debug)]
pub struct SecondFactorReset {
    pub user: User,
    /// Whether a TOTP factor (and with it every unused backup code) was on.
    pub totp_removed: bool,
    pub passkeys_removed: u64,
}

/// Take every second factor off `target_user_id`'s account, as an operator.
///
/// The way back in for an owner whose authenticator is gone, and the only one
/// once a stolen session armed a factor the owner never held: a password
/// reset of an MFA account ends at the second factor. Shared by
/// `POST /admin/users/{id}/mfa/reset` and `plombir-git reset-mfa` so the two
/// doors cannot drift.
///
/// Sessions, TOTP with its pending enrolment and unused backup codes, passkeys,
/// and pending address changes are revoked atomically. Failure rolls all of
/// them back, including durable notification rows. An account with no
/// second factor is refused rather than quietly "reset": its problem is
/// elsewhere, and its sessions need not be revoked for it.
///
/// `by` as in [`reset_password`]; whoever runs the command on the host is `None`.
pub async fn reset_mfa(
    db: &DatabaseConnection,
    by: Option<i64>,
    target_user_id: i64,
) -> Result<SecondFactorReset> {
    match user_ops::reset_factors_by_administrator(db, by, target_user_id).await? {
        user_ops::OperatorFactorReset::Missing => Err(crate::error::not_found("user")),
        user_ops::OperatorFactorReset::NoFactors => Err(crate::error::conflict(
            "this account has no second factor to reset",
        )),
        user_ops::OperatorFactorReset::Completed {
            user,
            totp_removed,
            passkeys_removed,
        } => Ok(SecondFactorReset {
            user: *user,
            totp_removed,
            passkeys_removed,
        }),
    }
}

// ── Profile ──────────────────────────────────────────────────────────────

/// Trim a free-text profile field; blank is "unset", over `max` is refused.
fn normalize_text(field: &str, value: Option<&str>, max: usize) -> Result<Option<String>> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if value.chars().count() > max {
        return Err(crate::error::invalid_request(format!(
            "{field} must be at most {max} characters"
        )));
    }
    Ok(Some(value.to_string()))
}

/// Update the profile fields an account owns. `None` leaves a field alone,
/// `Some(None)` — or a blank string — clears it.
pub async fn update_profile(
    db: &DatabaseConnection,
    user_id: i64,
    display_name: Option<Option<String>>,
    bio: Option<Option<String>>,
) -> Result<super::service::UserInfo> {
    let display_name = display_name
        .map(|value| normalize_text("display_name", value.as_deref(), MAX_DISPLAY_NAME_CHARS))
        .transpose()?;
    let bio = bio
        .map(|value| normalize_text("bio", value.as_deref(), MAX_BIO_CHARS))
        .transpose()?;
    let updated = user_ops::update_by_id(db, user_id, display_name, bio, None, None)
        .await?
        .ok_or_else(|| crate::error::not_found("user"))?;
    Ok(updated.into())
}

// ── Avatar ───────────────────────────────────────────────────────────────

/// Largest picture an account may upload.
pub const MAX_AVATAR_BYTES: usize = 512 * 1024;

/// The image type `bytes` actually are, judged by their signature alone.
///
/// The client's `Content-Type` is not consulted: it is a claim, and the bytes
/// are served back to every visitor under the type decided here. SVG is not
/// on the list — it is a document that can carry script, not a picture.
pub fn sniff_avatar(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// The URL `users.avatar_url` carries for an uploaded picture. The digest is
/// the cache key: a new picture is a new URL, so the old one can be cached
/// for as long as anybody likes.
pub fn avatar_url(username: &str, sha256: &str) -> String {
    format!(
        "/api/v1/avatars/{username}?v={}",
        &sha256[..sha256.len().min(16)]
    )
}

/// Store `bytes` as `user`'s picture.
pub async fn set_avatar(db: &DatabaseConnection, user: &User, bytes: Vec<u8>) -> Result<String> {
    use sha2::Digest;

    if bytes.len() > MAX_AVATAR_BYTES {
        return Err(crate::error::invalid_request(format!(
            "an avatar is at most {} KiB",
            MAX_AVATAR_BYTES / 1024
        )));
    }
    let Some(content_type) = sniff_avatar(&bytes) else {
        return Err(crate::error::invalid_request(
            "an avatar must be a PNG, JPEG, GIF or WebP image",
        ));
    };
    let sha256 = hex::encode(sha2::Sha256::digest(&bytes));
    let url = avatar_url(&user.username, &sha256);
    if !rg_db::ops::user_avatar_ops::replace(db, user.id, content_type, &sha256, bytes, &url)
        .await?
    {
        return Err(crate::error::not_found("user"));
    }
    Ok(url)
}

/// Remove `user_id`'s uploaded picture.
pub async fn remove_avatar(db: &DatabaseConnection, user_id: i64) -> Result<()> {
    if !rg_db::ops::user_avatar_ops::remove(db, user_id).await? {
        return Err(crate::error::not_found("user"));
    }
    Ok(())
}

// ── Proving an address ───────────────────────────────────────────────────

/// Where a confirmation link points, and how it leaves.
#[derive(Clone, Copy)]
pub struct Mailer<'a> {
    pub smtp: &'a crate::email::SmtpConfig,
    /// The configured public URL — never one derived from the request, or the
    /// requester would choose where the token is sent.
    pub base_url: &'a str,
}

/// A fresh link token and the hash that is stored for it.
fn new_link_token() -> (String, String) {
    use rand::RngCore;
    let mut raw = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut raw);
    let token = hex::encode(raw);
    let hash = rg_db::token_digest(&token);
    (token, hash)
}

/// Send one mail off the request path, through the tracker graceful shutdown
/// drains. The address is never logged: two of the three callers are
/// anonymous, and a log line per request would be a list of addresses tried.
fn send_detached(
    mailer: Mailer<'_>,
    to: &str,
    subject: &'static str,
    message: String,
    link: Option<String>,
) {
    let smtp = mailer.smtp.clone();
    let to = to.to_string();
    crate::task_tracker::delivery_tracker().spawn(async move {
        if let Err(error) =
            crate::email::send_html_notification(&smtp, &to, subject, &message, link.as_deref())
                .await
        {
            tracing::warn!(
                subject,
                error = %format!("{error:#}"),
                "an address-confirmation mail was not delivered"
            );
        }
    });
}

/// Whether `email` was mailed recently, so the next mail is skipped; and, when
/// it was not, the marker for this one is recorded by the caller's write.
async fn in_cooldown(db: &DatabaseConnection, email: &str) -> Result<bool> {
    rg_db::ops::email_confirmation_ops::mailed_since(db, email, Utc::now() - EMAIL_COOLDOWN).await
}

/// Self-registration on an instance whose mode is
/// [`super::registration::RegistrationMode::VerifyEmail`].
///
/// Nothing is created yet. The name, the address and the password's hash wait
/// in `email_confirmations` until the link mailed to the address is followed,
/// and only then does [`confirm`] create the account — so an address nobody
/// proved holds no account and no session (card_45f98ab2fe1a).
///
/// The name is checked here and refused out loud, as on every other door: a
/// username is public. The address is not. A taken address and a free one get
/// the same answer from the caller — `Ok(())` — after the same work: the
/// password is hashed either way, and the mail that goes out is the link to a
/// free address or, to a taken one, a note to its owner that somebody tried.
pub async fn register_pending(
    db: &DatabaseConnection,
    directories: LdapDirectories<'_>,
    mailer: Mailer<'_>,
    username: &str,
    email: &str,
    plaintext_password: &str,
) -> Result<()> {
    validate_username(username)?;
    crate::text_limits::check("email", email, crate::text_limits::MAX_LINE_CHARS)?;
    let email = &bare_email(email)?;
    validate_new_password(plaintext_password, username)?;
    if crate::namespace::owner_name_is_taken(db, username).await?
        || ldap_directory_holds(db, directories, username, None).await?
    {
        return Err(crate::error::conflict(format!(
            "username '{username}' is already taken"
        )));
    }

    // From here on, both answers cost the same and say the same.
    let password_hash = password::hash_password(plaintext_password)
        .await
        .context("failed to hash password")?;
    let address_taken = user_ops::mailbox_is_taken(db, email, None).await?
        || ldap_directory_holds(db, directories, username, Some(email)).await?;

    // Old rows are swept whenever one is written, so the table stays as large
    // as the last day's traffic.
    rg_db::ops::email_confirmation_ops::purge_expired(db, Utc::now() - Duration::days(1)).await?;
    // Inside the cooldown nothing is written either: replacing the pending
    // row would kill the link already in the inbox and send no new one. A
    // second attempt within the window therefore confirms what the first
    // one asked for.
    if in_cooldown(db, email).await? {
        return Ok(());
    }

    if address_taken {
        let (_, marker) = new_link_token();
        rg_db::ops::email_confirmation_ops::record_notice(db, email, &marker).await?;
        send_detached(
            mailer,
            email,
            "Someone tried to register with your address",
            "Someone just tried to create a new account with this email address, which \
             already belongs to an account here. If it was you, sign in instead — or reset \
             your password if you no longer know it. If it was not you, nothing has changed \
             and you can ignore this message."
                .to_string(),
            Some(format!("{}/login", mailer.base_url.trim_end_matches('/'))),
        );
        return Ok(());
    }

    let (token, token_hash) = new_link_token();
    rg_db::ops::email_confirmation_ops::replace_pending_registration(
        db,
        email,
        username,
        &password_hash,
        &token_hash,
        Utc::now() + EMAIL_CONFIRMATION_LIFETIME,
    )
    .await?;
    send_detached(
        mailer,
        email,
        "Confirm your email address",
        format!(
            "Follow the link below to confirm this address and create the account \
             {username}. The link works once, for 24 hours. If you did not register, ignore \
             this message and no account will be created."
        ),
        Some(confirmation_link(mailer, &token)),
    );
    Ok(())
}

fn confirmation_link(mailer: Mailer<'_>, token: &str) -> String {
    format!(
        "{}/verify-email?token={token}",
        mailer.base_url.trim_end_matches('/')
    )
}

/// Ask to move `user` to `new_email`. The address changes only when the link
/// mailed to it is followed (see [`confirm`]).
///
/// An address another account holds gets the same answer as a free one; its
/// owner is told somebody tried. Only local accounts carry an address of their
/// own — a directory's or an identity provider's comes from there.
/// `false` means the proved account changed before link issuance; no link or
/// mail is created, and the authenticated caller must prove its identity again.
pub async fn request_email_change(
    db: &DatabaseConnection,
    mailer: Mailer<'_>,
    user: &User,
    new_email: &str,
) -> Result<bool> {
    if user.auth_provider != "local" {
        return Err(crate::error::invalid_request(format!(
            "this account's address comes from {}",
            user.auth_provider
        )));
    }
    crate::text_limits::check("email", new_email, crate::text_limits::MAX_LINE_CHARS)?;
    let new_email = &bare_email(new_email)?;
    if *new_email == user.email {
        return Err(crate::error::invalid_request(
            "this is already the account's address",
        ));
    }
    if in_cooldown(db, new_email).await? {
        return Ok(true);
    }
    if user_ops::mailbox_is_taken(db, new_email, Some(user.id)).await? {
        let (_, marker) = new_link_token();
        rg_db::ops::email_confirmation_ops::record_notice(db, new_email, &marker).await?;
        send_detached(
            mailer,
            new_email,
            "Someone tried to use your address",
            "Another account just asked to move to this email address, which already belongs \
             to an account here. Nothing has changed, and you can ignore this message."
                .to_string(),
            None,
        );
        return Ok(true);
    }
    let (token, token_hash) = new_link_token();
    if !rg_db::ops::email_confirmation_ops::replace_pending_email_change(
        db,
        user,
        new_email,
        &token_hash,
        Utc::now() + EMAIL_CONFIRMATION_LIFETIME,
    )
    .await?
    {
        return Ok(false);
    }
    send_detached(
        mailer,
        new_email,
        "Confirm your new email address",
        format!(
            "The account {} asked to use this address from now on. Follow the link below to \
             confirm it; it works once, for 24 hours. If you did not ask for this, ignore this \
             message and nothing will change.",
            user.username
        ),
        Some(confirmation_link(mailer, &token)),
    );
    Ok(true)
}

/// Mail `user` a link that proves it receives mail at the address it already
/// has (card_2296f052332b). For an account registered on an open instance, by
/// an administrator, or before addresses were proved at all.
///
/// An address already proved is refused rather than mailed again. Inside the
/// per-address cooldown nothing is written or sent, as for every other link:
/// the one already in the inbox stays the live one.
pub async fn request_email_verification(
    db: &DatabaseConnection,
    mailer: Mailer<'_>,
    user: &User,
) -> Result<()> {
    if user.email_verified_at.is_some() {
        return Err(crate::error::invalid_request(
            "this account's address is already confirmed",
        ));
    }
    if user.email.trim().is_empty() {
        return Err(crate::error::invalid_request(
            "this account has no address to confirm",
        ));
    }
    if in_cooldown(db, &user.email).await? {
        return Ok(());
    }
    let (token, token_hash) = new_link_token();
    rg_db::ops::email_confirmation_ops::replace_pending_email_verification(
        db,
        user.id,
        &user.email,
        &token_hash,
        Utc::now() + EMAIL_CONFIRMATION_LIFETIME,
    )
    .await?;
    send_detached(
        mailer,
        &user.email,
        "Confirm your email address",
        format!(
            "Follow the link below to confirm that this address belongs to the account {}. \
             The link works once, for 24 hours. If you did not ask for this, ignore this \
             message.",
            user.username
        ),
        Some(confirmation_link(mailer, &token)),
    );
    Ok(())
}

/// What following a confirmation link did.
pub enum Confirmed {
    /// A pending registration became an account — `user` is the new row.
    Registered(User),
    /// An account moved to a new address; `previous_email` is the one it left.
    EmailChanged { user: User, previous_email: String },
    /// An account proved the address it already had.
    EmailVerified(User),
}

/// Follow the link `token` names: create the account a registration was
/// waiting for, or move an account to the address it asked for.
///
/// Address changes spend their link in the same transaction as the change;
/// rejected writes leave it available until expiry or credential revocation.
/// Other links are spent before their follow-up work. What was checked when
/// it was issued is checked again, because a day may have passed: the name and
/// the address may have been taken meanwhile, and registration may have been
/// closed — `permit` is decided by the caller, now, not when the mail went out
/// (`None` when registration is closed; an address change does not use it).
pub async fn confirm(
    db: &DatabaseConnection,
    directories: LdapDirectories<'_>,
    permit: Option<super::registration::RegistrationPermit>,
    token: &str,
) -> Result<Confirmed> {
    use rg_db::entities::email_confirmation::{
        PURPOSE_EMAIL_CHANGE, PURPOSE_EMAIL_VERIFY, PURPOSE_REGISTRATION,
    };

    let token_hash = rg_db::token_digest(token);
    let invalid_link = || {
        crate::error::invalid_request("this confirmation link is invalid, already used, or expired")
    };
    let Some(row) = rg_db::ops::email_confirmation_ops::find_live(db, &token_hash).await? else {
        return Err(invalid_link());
    };
    if row.purpose == PURPOSE_EMAIL_CHANGE {
        let taken = || {
            crate::error::conflict(
                "this address belongs to another account now; nothing was changed",
            )
        };
        // The unique index sees one spelling of an address only.
        if user_ops::mailbox_is_taken(db, &row.email, row.user_id).await? {
            return Err(taken());
        }
        let (user, previous_email) = user_ops::complete_email_change(db, &row)
            .await
            .map_err(|error| {
                if rg_db::is_unique_violation_anyhow(&error) {
                    taken()
                } else {
                    error
                }
            })?
            .ok_or_else(invalid_link)?;
        return Ok(Confirmed::EmailChanged {
            user,
            previous_email,
        });
    }
    let Some(row) = rg_db::ops::email_confirmation_ops::take_live(db, &token_hash).await? else {
        return Err(invalid_link());
    };
    match row.purpose.as_str() {
        PURPOSE_REGISTRATION => {
            let (Some(username), Some(password_hash)) = (row.username, row.password_hash) else {
                anyhow::bail!(
                    "pending registration {} has no username or password",
                    row.id
                );
            };
            let Some(permit) = permit else {
                return Err(crate::error::forbidden(
                    "self-service registration was closed after this link was sent",
                ));
            };
            if crate::namespace::owner_name_is_taken(db, &username).await?
                || ldap_directory_holds(db, directories, &username, None).await?
            {
                return Err(crate::error::conflict(format!(
                    "username '{username}' was taken before this address was confirmed; \
                     register again with another name"
                )));
            }
            if user_ops::mailbox_is_taken(db, &row.email, None).await? {
                return Err(crate::error::conflict(
                    "this address belongs to an account now; sign in instead",
                ));
            }
            let user = super::service::create_registered_account(
                db,
                permit,
                &username,
                &row.email,
                password_hash,
                true,
            )
            .await?;
            Ok(Confirmed::Registered(user))
        }
        PURPOSE_EMAIL_VERIFY => {
            let user_id = row
                .user_id
                .with_context(|| format!("email verification {} names no account", row.id))?;
            // Conditional on the address being the one the link was mailed
            // to: a change made after the mail went out is not proved by it.
            let user = user_ops::mark_email_verified(db, user_id, &row.email)
                .await?
                .ok_or_else(|| {
                    crate::error::conflict(
                        "the account's address changed after this link was sent; request a \
                         new one",
                    )
                })?;
            Ok(Confirmed::EmailVerified(user))
        }
        other => anyhow::bail!(
            "email confirmation {} has unknown purpose {other:?}",
            row.id
        ),
    }
}

/// Tell `previous_email` that its account moved away from it — the one signal
/// the owner gets if somebody else with a session made the change.
pub fn notify_previous_address(mailer: Mailer<'_>, previous_email: &str, username: &str) {
    send_detached(
        mailer,
        previous_email,
        "Your account's email address was changed",
        format!(
            "The account {username} no longer uses this email address. If you made this \
             change, there is nothing to do. If you did not, sign in, change your password, \
             and contact an administrator."
        ),
        None,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A local account with a password, as registration creates one.
    async fn local_account(db: &DatabaseConnection, name: &str) -> User {
        let now = Utc::now();
        user_ops::create(
            db,
            rg_db::entities::user::ActiveModel {
                username: Set(name.to_string()),
                email: Set(format!("{name}@example.invalid")),
                password_hash: Set(password::hash_password("Old$pass1").await.unwrap()),
                is_active: Set(true),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    }

    /// The token a confirmation mail carries (`new_link_token`) is the one
    /// [`confirm`] spends, and a token next to it is not (card_1274e045904e):
    /// each side hashes on its own.
    #[tokio::test]
    async fn an_issued_confirmation_token_is_the_one_confirm_accepts() {
        static POLICY: std::sync::OnceLock<crate::auth::ldap::LdapTransportPolicy> =
            std::sync::OnceLock::new();
        let directories = LdapDirectories {
            encryption_key: "test-encryption-key",
            transport_policy: POLICY.get_or_init(Default::default),
        };
        let db = rg_db::connect_with_pool(
            "sqlite::memory:",
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            1,
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let user = local_account(&db, "confirm-owner").await;
        let (token, token_hash) = new_link_token();
        rg_db::ops::email_confirmation_ops::replace_pending_email_verification(
            &db,
            user.id,
            &user.email,
            &token_hash,
            Utc::now() + EMAIL_CONFIRMATION_LIFETIME,
        )
        .await
        .unwrap();

        let mut altered = token.clone();
        let last = altered.pop().expect("a non-empty token");
        altered.push(if last == '0' { '1' } else { '0' });
        assert!(
            confirm(&db, directories, None, &altered).await.is_err(),
            "a token that was never issued confirms nothing"
        );

        match confirm(&db, directories, None, &token)
            .await
            .expect("the issued token confirms the address")
        {
            Confirmed::EmailVerified(verified) => assert_eq!(verified.id, user.id),
            _ => panic!("an address verification link verified something else"),
        }
    }

    /// A generated password has to clear the rule every password here follows,
    /// or an administrator would hand over one its holder cannot even log in
    /// with to replace.
    #[test]
    fn a_temporary_password_passes_the_password_rules() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let generated = generate_temporary_password();
            assert_eq!(generated.len(), 23, "{generated}");
            password::PasswordValidator::standard()
                .validate(&generated)
                .unwrap_or_else(|error| panic!("{generated}: {error}"));
            assert!(seen.insert(generated), "a temporary password repeated");
        }
    }

    #[test]
    fn an_avatar_is_judged_by_its_bytes() {
        assert_eq!(sniff_avatar(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff_avatar(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff_avatar(b"GIF89a...."), Some("image/gif"));
        assert_eq!(sniff_avatar(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        for refused in [
            b"<svg xmlns='http://www.w3.org/2000/svg'/>".as_slice(),
            b"<html><script>",
            b"RIFF\0\0\0\0WAVE",
            b"",
        ] {
            assert_eq!(sniff_avatar(refused), None, "{refused:?}");
        }
    }

    /// card_9f18b657580b: the right password on an account that owes a change
    /// opens nothing at any password door — it is reported as owed, ahead of
    /// a second factor, and the row is left as it was.
    #[tokio::test]
    async fn the_right_administrator_password_is_owed_a_change_at_every_door() {
        use crate::auth::lockout::{settle_password_attempt, AttemptOrigin, PasswordAttempt};

        let db = crate::test_support::migrated_memory_database().await;
        let user = local_account(&db, "carol").await;
        let reset = reset_password(&db, None, user.id).await.unwrap();
        assert!(reset.user.password_change_required);

        let attempt = settle_password_attempt(
            &db,
            Some(&reset.user),
            true,
            AttemptOrigin {
                login: "carol",
                channel: "ssh",
                ip_address: None,
                user_agent: None,
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(attempt, PasswordAttempt::PasswordChangeRequired),
            "{attempt:?}"
        );

        // The holder's own change clears it, and the next attempt is accepted.
        let changed = change_password(&db, &reset.user, "Car0l$own")
            .await
            .unwrap();
        assert!(!changed.password_change_required);
        let attempt = settle_password_attempt(
            &db,
            Some(&changed),
            true,
            AttemptOrigin {
                login: "carol",
                channel: "ssh",
                ip_address: None,
                user_agent: None,
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(attempt, PasswordAttempt::Accepted(_)),
            "{attempt:?}"
        );
    }

    /// A change proved against a password that a reset has since replaced
    /// must not overwrite the reset.
    #[tokio::test]
    async fn a_change_loses_to_a_reset_that_landed_first() {
        let db = crate::test_support::migrated_memory_database().await;
        let user = local_account(&db, "dora").await;
        let stale = reset_password(&db, None, user.id).await.unwrap().user;
        let reset_again = reset_password(&db, None, user.id).await.unwrap();
        let error = change_password(&db, &stale, "D0ra$own").await.unwrap_err();
        assert!(format!("{error:#}").contains("changed while"), "{error:#}");
        let now = user_ops::find_by_id(&db, user.id).await.unwrap().unwrap();
        assert_eq!(now.password_hash, reset_again.user.password_hash);
    }
}
