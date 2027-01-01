//! Password-door policy: the brute-force lockout, and the second factor.
//!
//! `login_attempts` / `locked_until` on the user row are the forge's only brake
//! on password guessing, and until this module existed that brake lived inline
//! in `POST /users/login`. The two other doors that accept a password — SSH on
//! port 22 and `docker login` against the registry — verified the Argon2 hash
//! and nothing else: no lock was honoured, no strike was recorded, and no row
//! reached `login_log`. A threshold of five on one door is worth nothing while
//! two others beside it count to infinity in silence, and the silence is the
//! worse half: an attacker walking the SSH port left no trace in the audit log
//! and none on the admin's view of the account.
//!
//! Both call sites now finish their attempt through [`settle_password_attempt`],
//! *after* the Argon2 verification. That order is load-bearing. Reading
//! `locked_until` before the hash would answer "is this account locked?" — and
//! therefore "does it exist?" — through the response time, which is exactly the
//! oracle `card_b2fa2c6311a7` closed with [`crate::auth::password::verify_password_or_dummy`].
//!
//! Only *failures* are written to `login_log` from here. `POST /users/login`
//! also logs its successes, but that is one row per human sign-in; the registry
//! token endpoint is hit with Basic credentials on every `docker pull`, so
//! logging its successes would bury the brute-force signal these rows exist to
//! carry under a per-request access log.
//!
//! # The second factor lives here for the same reason
//!
//! `mfa_enabled` used to be read by the web login and by the SSO callback, and
//! by nobody else. The two doors that end their attempt here read it nowhere:
//! a correct password was a full session over SSH and a full-scope registry
//! token, on an account whose owner had switched MFA on and whose browser was
//! being asked for a TOTP code for the same password. The second factor was a
//! convention of one door rather than a property of the credential.
//!
//! So the decision is taken in the same call that already applies the lock, and
//! it is reported as [`PasswordAttempt::SecondFactorRequired`] — a variant, not
//! a bool, so a future password door cannot compile without answering it. The
//! policy is the one GitHub and Gitea settle on: a password is not enough on a
//! non-interactive channel that has nowhere to prompt for a code, and the
//! account authenticates there with a credential that is already a standing
//! second factor — an SSH key, or a personal access token.
//!
//! Exemptions exist and must stay *explicit*, the way the passkey door
//! (`rg-http/src/api/passkeys.rs::login_finish`) is exempt: a passkey assertion
//! is itself phishing-resistant strong authentication, and its doc comment says
//! so. What this module rules out is the silent exemption — the door that never
//! asked.

use chrono::Utc;
use rg_db::entities::user::Model as User;
use rg_db::ops::{login_log_ops, user_ops};
use sea_orm::DatabaseConnection;

use crate::user::service::{AdministratorsOnly, SignInAudience};

/// Failed password attempts tolerated before an account locks for 15 minutes.
///
/// Shared by every password door on purpose: a threshold that is written out
/// per call site is the same hole this module closes, one refactor later.
pub const MAX_FAILED_PASSWORD_ATTEMPTS: i32 = 5;

/// Verdict of one password attempt, once the lockout policy has been applied.
#[derive(Debug, Clone, PartialEq)]
pub enum PasswordAttempt {
    /// The password matched an account that is allowed to authenticate.
    ///
    /// Carries the fresh row from the lifecycle finalizer, which has the
    /// password and the `session_version` of the row the password was checked
    /// against: a change of either in between is a rejection.
    Accepted(Box<User>),
    /// The password was right, and it is not enough: the account carries a
    /// second factor this door has no way to ask for.
    ///
    /// Kept apart from `Rejected` on purpose. It is only ever reached by a
    /// caller who already presented the correct password, so naming the reason
    /// out loud discloses nothing a guesser could use, and the account's owner
    /// otherwise has no way to learn why the password that works in the browser
    /// stopped working here.
    SecondFactorRequired,
    /// The password was right, and it is one an administrator chose: a new
    /// account, or a reset handed over by hand. It opens nothing until its
    /// holder has replaced it with one only they know — through the web login,
    /// which is the one door that can ask for the new one (card_9f18b657580b).
    ///
    /// Named out loud for the same reason as [`Self::SecondFactorRequired`]:
    /// only the holder of the right password ever reaches it.
    PasswordChangeRequired,
    /// Refused. `locked` says the brute-force lock was the reason (or has just
    /// become one); it is for the server's log only — a client that could tell
    /// the two rejections apart would be told which usernames are real.
    Rejected { locked: bool },
}

/// A correct password refused because the account is inside its brute-force
/// lock, from a door that reads `locked_until` itself rather than through
/// [`settle_password_attempt`] — the web login, whose providers verify the
/// password in several branches.
///
/// It must be read *after* the verification that returns it: read before,
/// five requests against a candidate name answered "this account exists, and
/// it is locked" without a password. Its [`Display`](std::fmt::Display) is the
/// uniform rejection on purpose, so no caller can word the lock apart from a
/// wrong password; `locked_until` is for the server's own log.
#[derive(Debug, thiserror::Error)]
#[error("invalid credentials")]
pub struct AccountLocked {
    /// When the lock lifts.
    pub locked_until: chrono::DateTime<Utc>,
}

/// Where an attempt came from, for the login log.
#[derive(Debug, Clone, Copy)]
pub struct AttemptOrigin<'a> {
    /// The login exactly as the client presented it — recorded even, and
    /// especially, when it matches no account, unless it is a token.
    pub login: &'a str,
    /// The door the password arrived at: `"ssh"`, `"registry"`. Stored in
    /// `login_log.auth_provider` (truncated at 20 chars by the op), so that a
    /// run of failures can be attributed to a port instead of appearing as an
    /// unexplained series of web logins.
    pub channel: &'a str,
    pub ip_address: Option<&'a str>,
    pub user_agent: Option<&'a str>,
}

/// Settle one password attempt: apply the lockout, require the second factor,
/// advance the brute-force counter, and file the attempt in the login log.
///
/// Call it *after* the Argon2 verification, with `user` set to the row the
/// login resolved to (`None` when there is no such account) and `password_ok`
/// carrying the verifier's verdict.
///
/// A rejected password always produces a verdict: a database that cannot record
/// its strike must not turn it into an accepted one, so that best-effort write
/// is logged and the rejection stands. A *correct* password is different. It
/// is accepted only after a conditional lifecycle finalizer confirms the
/// account is still open and has the password it was checked against; an
/// unavailable finalizer is an error, and an account that vanished or changed
/// its password is a rejection.
///
/// An account with no password here is never struck: this door could not have
/// opened it with any password, so a wrong one is no guess at it — and counting
/// it let a stranger who knew the name lock its owner out of the identity
/// provider's door as well (card_c478c7987695).
pub async fn settle_password_attempt(
    db: &DatabaseConnection,
    user: Option<&User>,
    password_ok: bool,
    origin: AttemptOrigin<'_>,
) -> anyhow::Result<PasswordAttempt> {
    let guessable = user.is_some_and(User::has_local_password);
    settle(
        db,
        user,
        password_ok,
        guessable,
        origin,
        SignInAudience::Everyone,
    )
    .await
}

/// [`settle_password_attempt`] for a password the account's *directory* has
/// just judged. The account has none here, and a wrong one is still a guess at
/// the one it has there.
pub async fn settle_directory_attempt(
    db: &DatabaseConnection,
    user: &User,
    password_ok: bool,
    origin: AttemptOrigin<'_>,
) -> anyhow::Result<PasswordAttempt> {
    settle(
        db,
        Some(user),
        password_ok,
        true,
        origin,
        SignInAudience::Everyone,
    )
    .await
}

/// [`settle_password_attempt`] for a door that signs people in, and so may be
/// closed to some of them: a right password of an account outside `audience` is
/// an [`AdministratorsOnly`] error, filed in the login log and nowhere else.
///
/// The door does not ask first. Whether the audience matters depends on the
/// lock, the lock on the clock, and a door that read the clock before this
/// function did could find the account locked and leave the audience unasked,
/// while the lock ran out before it was read here.
pub async fn settle_sign_in(
    db: &DatabaseConnection,
    user: Option<&User>,
    password_ok: bool,
    origin: AttemptOrigin<'_>,
    audience: SignInAudience,
) -> anyhow::Result<PasswordAttempt> {
    let guessable = user.is_some_and(User::has_local_password);
    settle(db, user, password_ok, guessable, origin, audience).await
}

/// Whether some password typed into the web login form could open this account:
/// its own, or the one its directory checks. Only then is a wrong one a strike.
pub fn login_form_can_open(user: &User) -> bool {
    match user.auth_provider.as_str() {
        "local" => user.has_local_password(),
        "ldap" => true,
        _ => false,
    }
}

async fn settle(
    db: &DatabaseConnection,
    user: Option<&User>,
    password_ok: bool,
    guessable: bool,
    origin: AttemptOrigin<'_>,
    audience: SignInAudience,
) -> anyhow::Result<PasswordAttempt> {
    let now = Utc::now();
    let mut locked = user.is_some_and(|user| {
        user.locked_until
            .is_some_and(|locked_until| locked_until > now)
    });
    let mut second_factor_required = false;
    let mut password_change_required = false;
    let mut outside_the_audience = false;

    // A locked account is refused even when the password is right — that is the
    // entire point of the lock — and a deactivated one is refused for the
    // reason `is_usable` exists.
    if let Some(user) = user {
        if password_ok && !locked && user.is_usable() && !audience.admits(user) {
            // Before the finalizer below, which clears the strikes.
            outside_the_audience = true;
        } else if password_ok && !locked && user.is_usable() {
            // This write is the linearization point between credential proof
            // and authentication publication. It runs even when the counters
            // are already zero: skipping the no-op case would leave the common
            // SSH/registry path with no check after password verification, so a
            // retirement which won in that gap could still be answered Accept.
            match user_ops::reset_login_failures_if_open(db, user).await? {
                // Ahead of the second factor: a password nobody but an
                // administrator knows yet must not get as far as a session.
                Some(finalized) if finalized.password_change_required => {
                    password_change_required = true;
                }
                Some(finalized) if !finalized.mfa_enabled => {
                    return Ok(PasswordAttempt::Accepted(Box::new(finalized)));
                }
                Some(_) => {
                    second_factor_required = true;
                }
                None => {
                    tracing::warn!(
                        user_id = user.id,
                        channel = origin.channel,
                        "password verified, but the account began retirement, was disabled or locked, or changed its password or sessions meanwhile; refusing authentication"
                    );
                }
            }
            // Password and second-factor failures share a counter. A correct
            // password clears it only when MFA is off: otherwise a registry or
            // SSH retry could erase the failures of an ongoing MFA challenge.
            // A correct password is still not a new failure — the client may
            // be retrying the password it has
            // always used, and five of those would close the web login too.
        }

        // Only a wrong password advances the counter, exactly as on
        // `POST /users/login`: refusing a deactivated or already-locked account
        // says nothing about whether anybody is guessing, and counting those
        // would keep an account locked forever on its owner's own retries.
        if !password_ok && !locked && guessable {
            locked = match user_ops::record_failed_login(db, user.id, MAX_FAILED_PASSWORD_ATTEMPTS)
                .await
            {
                Ok(locked) => locked,
                Err(error) => {
                    // `false` is also what a successful write reports for
                    // "not locked yet", so without this line a broken write
                    // degrades the lockout into a no-op that looks fine.
                    tracing::warn!(
                        user_id = user.id,
                        error = %format!("{error:#}"),
                        "failed to record a failed password attempt, brute-force counter did not advance"
                    );
                    false
                }
            };
        }
    }

    if let Err(error) = login_log_ops::log_attempt(
        db,
        user.map(|user| user.id),
        super::access_token::name_to_log(origin.login),
        origin.channel,
        origin.ip_address,
        origin.user_agent,
        false,
        Some(if outside_the_audience {
            "maintenance"
        } else if password_change_required {
            "password_change_required"
        } else if second_factor_required {
            "mfa_required"
        } else if locked {
            "account_locked"
        } else {
            "invalid_credentials"
        }),
    )
    .await
    {
        tracing::warn!(
            user_id = ?user.map(|user| user.id),
            channel = origin.channel,
            error = %format!("{error:#}"),
            "failed to record a rejected password attempt in the login log"
        );
    }

    if outside_the_audience {
        Err(AdministratorsOnly.into())
    } else if password_change_required {
        Ok(PasswordAttempt::PasswordChangeRequired)
    } else if second_factor_required {
        Ok(PasswordAttempt::SecondFactorRequired)
    } else {
        Ok(PasswordAttempt::Rejected { locked })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};

    fn origin() -> AttemptOrigin<'static> {
        AttemptOrigin {
            login: "member",
            channel: "test",
            ip_address: None,
            user_agent: None,
        }
    }

    /// A directory account has no password at the SSH and registry doors, and
    /// one its directory checks at the web login and in the sudo dialog. A
    /// wrong password is a guess only where a right one exists.
    #[tokio::test]
    async fn a_directory_account_is_struck_only_where_its_directory_is_asked() {
        let db = crate::test_support::migrated_memory_database().await;
        let member =
            user_ops::create_ldap_user(&db, 1, "member", "member@example.com", None, Some("m"))
                .await
                .unwrap();
        assert!(login_form_can_open(&member));

        for _ in 0..MAX_FAILED_PASSWORD_ATTEMPTS {
            assert_eq!(
                settle_password_attempt(&db, Some(&member), false, origin())
                    .await
                    .unwrap(),
                PasswordAttempt::Rejected { locked: false }
            );
        }
        let untouched = user_ops::find_by_id(&db, member.id).await.unwrap().unwrap();
        assert_eq!(
            (untouched.login_attempts, untouched.locked_until),
            (0, None)
        );

        for strike in 1..=MAX_FAILED_PASSWORD_ATTEMPTS {
            assert_eq!(
                settle_directory_attempt(&db, &member, false, origin())
                    .await
                    .unwrap(),
                PasswordAttempt::Rejected {
                    locked: strike == MAX_FAILED_PASSWORD_ATTEMPTS
                }
            );
        }
    }

    async fn account(db: &DatabaseConnection, name: &str, is_admin: bool) -> User {
        let now = Utc::now();
        user_ops::create(
            db,
            rg_db::entities::user::ActiveModel {
                username: Set(name.to_string()),
                email: Set(format!("{name}@example.invalid")),
                password_hash: Set("unused".to_string()),
                is_active: Set(true),
                is_admin: Set(is_admin),
                login_attempts: Set(2),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    }

    async fn sign_in(
        db: &DatabaseConnection,
        user: &User,
        password_ok: bool,
    ) -> anyhow::Result<PasswordAttempt> {
        settle_sign_in(
            db,
            Some(user),
            password_ok,
            AttemptOrigin {
                login: &user.username,
                channel: "test",
                ip_address: None,
                user_agent: None,
            },
            SignInAudience::Administrators,
        )
        .await
    }

    async fn strikes(db: &DatabaseConnection, user: &User) -> i32 {
        user_ops::find_by_id(db, user.id)
            .await
            .unwrap()
            .unwrap()
            .login_attempts
    }

    async fn reasons(db: &DatabaseConnection, user: &User) -> Vec<Option<String>> {
        login_log_ops::list_paginated(db, 0, 20, Some(&user.username), None, None, None, None)
            .await
            .unwrap()
            .0
            .into_iter()
            .map(|line| line.failure_reason)
            .collect()
    }

    /// W6B-R3: with the instance closed to all but administrators, the right
    /// password of anybody else is refused by the one decision that also reads
    /// the lock, and clears no strikes on the way.
    #[tokio::test]
    async fn a_right_password_outside_the_audience_settles_nothing() {
        let db = crate::test_support::migrated_memory_database().await;
        let member = account(&db, "member", false).await;

        let refusal = sign_in(&db, &member, true).await.unwrap_err();
        assert!(refusal.is::<AdministratorsOnly>(), "{refusal:#}");
        assert_eq!(strikes(&db, &member).await, 2);
        assert_eq!(
            reasons(&db, &member).await,
            [Some("maintenance".to_string())]
        );

        // A lock that has just run out is no way around it.
        let mut freed = member.clone().into_active_model();
        freed.locked_until = Set(Some(Utc::now()));
        let freed = freed.update(&db).await.unwrap();
        let refusal = sign_in(&db, &freed, true).await.unwrap_err();
        assert!(refusal.is::<AdministratorsOnly>(), "{refusal:#}");
        assert_eq!(strikes(&db, &freed).await, 2);
    }

    /// The lock and a wrong password come first: neither is answered by the
    /// audience, and a wrong password still counts.
    #[tokio::test]
    async fn the_audience_is_asked_after_the_lock_and_the_password() {
        let db = crate::test_support::migrated_memory_database().await;
        let member = account(&db, "member", false).await;
        assert_eq!(
            sign_in(&db, &member, false).await.unwrap(),
            PasswordAttempt::Rejected { locked: false }
        );
        assert_eq!(strikes(&db, &member).await, 3);

        for name in ["locked", "locked_admin"] {
            let user = account(&db, name, name == "locked_admin").await;
            let mut locked = user.into_active_model();
            locked.locked_until = Set(Some(Utc::now() + chrono::Duration::minutes(5)));
            let locked = locked.update(&db).await.unwrap();
            assert_eq!(
                sign_in(&db, &locked, true).await.unwrap(),
                PasswordAttempt::Rejected { locked: true },
                "{name}"
            );
            assert_eq!(strikes(&db, &locked).await, 2, "{name}");
            assert_eq!(
                reasons(&db, &locked).await,
                [Some("account_locked".to_string())]
            );
        }
    }

    #[tokio::test]
    async fn the_login_form_opens_no_provider_account_and_no_bot() {
        let db = crate::test_support::migrated_memory_database().await;
        let sso = user_ops::create_user(&db, "sso", "sso@example.com", "", "")
            .await
            .unwrap();
        let bot = user_ops::create_bot(&db, sso.id, "bot", "bot@bots.invalid", None)
            .await
            .unwrap();
        assert!(!login_form_can_open(&sso));
        assert!(!login_form_can_open(&bot));
    }

    #[tokio::test]
    async fn an_administrator_is_inside_every_audience() {
        let db = crate::test_support::migrated_memory_database().await;
        let admin = account(&db, "root", true).await;
        assert!(matches!(
            sign_in(&db, &admin, true).await.unwrap(),
            PasswordAttempt::Accepted(_)
        ));
        assert_eq!(strikes(&db, &admin).await, 0);
    }
}
