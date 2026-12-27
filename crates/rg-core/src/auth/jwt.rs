//! JWT token generation and validation.
//!
//! Tokens are HS256-signed JWTs with a configurable expiry (default 7 days).

use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use hmac::{Hmac, Mac};
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// JWT claims payload.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    /// Subject — user id as string.
    pub sub: String,
    /// Username (convenience field, not authoritative).
    pub username: String,
    /// Monotonic user-side generation. A mismatch revokes this bearer session.
    ///
    /// Old tokens decode as generation zero during a rolling upgrade; they are
    /// then invalidated by the next password reset or logout.
    #[serde(default)]
    pub session_version: i64,
    /// `access_tokens.id` when this is the synthetic token minted for a
    /// presented personal access token, `None` for a real session.
    ///
    /// A PAT reaches the API by being translated into one of these
    /// (`rg_http::pat_auth::pat_to_bearer_jwt`), which makes every handler
    /// downstream unable to tell the two apart. That is what the translation is
    /// for — but a handler minting a capability that *outlives the request*
    /// needs the difference, because the two credentials are revoked by
    /// different acts: a session by its generation moving on, a PAT by its row
    /// going away. Without this claim a presigned LFS URL obtained with a PAT
    /// was bound to a session generation the token has nothing to do with
    /// (card_e4e177acd095).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pat_id: Option<i64>,
    /// Until when (Unix seconds) this session counts as freshly
    /// authenticated — "sudo mode". `None` for a session whose holder has not
    /// proved anything since it was minted.
    ///
    /// Seven days is the right length for reading and writing code and the
    /// wrong one for minting a credential that outlives the session: a stolen
    /// session that can add an SSH key, a token or a passkey is permanent
    /// access, not seven days of it. Those routes demand this window, and it
    /// travels in the token so a logout or a password change, which move
    /// `session_version` on, revoke it together with the session. A token
    /// minted before the claim existed decodes as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sudo_exp: Option<i64>,
    /// Proof is bound to the enrolled factor. Password-only sudo issued before
    /// enrolment, and proof of a retired factor, cannot manage credentials.
    /// Legacy sessions remain usable but must step up again when MFA is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sudo_mfa: Option<String>,
    /// Browser persistence selected at login. Absent on legacy and API sessions.
    /// `false` means a session cookie; `true` allows thirty-day idle renewal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remember_me: Option<bool>,
    /// Issued-at (Unix timestamp seconds).
    pub iat: i64,
    /// Expiry (Unix timestamp seconds).
    pub exp: i64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MfaChallengeClaims {
    pub sub: String,
    pub username: String,
    /// The account's session generation when the first factor was proved. What
    /// ends its sessions since, ends this sign-in too.
    pub session_version: i64,
    pub auth_provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remember_me: Option<bool>,
    /// Server-signed ceremony purpose. A provider step-up is not a new login.
    #[serde(default)]
    pub reauthentication: bool,
    pub iat: i64,
    pub exp: i64,
}

/// How long a fresh authentication keeps a session in sudo mode.
///
/// Long enough to add a key, mint a token and register a passkey in one
/// sitting; short enough that a session stolen afterwards is an ordinary one
/// again before it is likely to be used. Counted from the proof, never
/// extended by use.
pub const SUDO_TTL: Duration = Duration::minutes(10);

/// A remembered browser may remain idle for thirty days.
pub const REMEMBERED_SESSION_TTL: Duration = Duration::days(30);
/// Require fresh proof at least every ninety days, even with daily activity.
pub const REMEMBERED_SESSION_MAX: Duration = Duration::days(90);
/// Avoid issuing a new cookie for every navigation within the same visit.
pub const SESSION_RENEW_INTERVAL: Duration = Duration::minutes(5);

impl Claims {
    /// Whether this session is in sudo mode at `now` (Unix seconds).
    pub fn sudo_active_at(&self, now: i64) -> bool {
        self.sudo_exp.is_some_and(|until| until > now)
    }

    pub fn sudo_covers_mfa(&self, encrypted_factor: Option<&str>, secret: &str) -> bool {
        encrypted_factor.is_some_and(|factor| {
            self.sudo_mfa.as_deref() == Some(mfa_proof_binding(factor, secret).as_str())
        })
    }
}

fn mfa_proof_binding(encrypted_factor: &str, secret: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .expect("HMAC accepts a key of any length");
    mac.update(b"plombir-git:sudo-mfa:");
    mac.update(encrypted_factor.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn mfa_challenge_key(secret: &str) -> String {
    format!("plombir-git:mfa-challenge:{secret}")
}

/// Generate a signed JWT for a user and its current session generation.
pub fn generate_token(
    user_id: i64,
    username: &str,
    session_version: i64,
    secret: &str,
    ttl_days: i64,
) -> Result<String> {
    encode_claims(
        user_id,
        username,
        session_version,
        None,
        false,
        secret,
        ttl_days,
    )
}

/// The session a login answers when the holder has just proved a secret here
/// — the password, the directory password, a passkey, a second factor — or
/// re-authenticated through their provider on purpose: it starts in sudo mode
/// for [`SUDO_TTL`], so the credential they came to create does not ask for
/// the same proof twice.
pub fn generate_authenticated_token(
    user_id: i64,
    username: &str,
    session_version: i64,
    secret: &str,
    ttl_days: i64,
) -> Result<String> {
    encode_claims(
        user_id,
        username,
        session_version,
        None,
        true,
        secret,
        ttl_days,
    )
}

/// Issue sudo after a complete authentication, binding it to the MFA factor
/// that was proved (or to the current factor after a verified passkey).
pub fn generate_authenticated_token_with_mfa(
    user_id: i64,
    username: &str,
    session_version: i64,
    encrypted_factor: Option<&str>,
    secret: &str,
    ttl_days: i64,
) -> Result<String> {
    let token = generate_authenticated_token(user_id, username, session_version, secret, ttl_days)?;
    let claims = validate_token(&token, secret).context("invalid new session")?;
    reissue_with_sudo(&claims, encrypted_factor, secret)
}

/// Generate the synthetic session a presented personal access token is
/// translated into, tagged with the token it came from.
///
/// Separate from [`generate_token`] so the tag cannot be forgotten at the one
/// call site that must set it, and so no real login can accidentally set it.
pub fn generate_token_for_pat(
    user_id: i64,
    username: &str,
    session_version: i64,
    pat_id: i64,
    secret: &str,
    ttl_days: i64,
) -> Result<String> {
    encode_claims(
        user_id,
        username,
        session_version,
        Some(pat_id),
        false,
        secret,
        ttl_days,
    )
}

fn encode_claims(
    user_id: i64,
    username: &str,
    session_version: i64,
    pat_id: Option<i64>,
    sudo: bool,
    secret: &str,
    ttl_days: i64,
) -> Result<String> {
    let now = Utc::now();
    let exp = now + Duration::days(ttl_days);
    let claims = Claims {
        sub: user_id.to_string(),
        username: username.to_string(),
        session_version,
        pat_id,
        sudo_exp: sudo.then(|| (now + SUDO_TTL).timestamp().min(exp.timestamp())),
        sudo_mfa: None,
        remember_me: None,
        iat: now.timestamp(),
        exp: exp.timestamp(),
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .context("jwt encode failed")
}

/// Re-issue a session in sudo mode: the same subject, generation and expiry,
/// with the window starting now.
///
/// The expiry is kept on purpose: proving the password again is not a new
/// login, and a session that was going to end tomorrow still does. The window
/// is clamped to it, and a PAT's synthetic session is refused — the step-up
/// exists to tell a person at the keyboard from a delegated token.
pub fn reissue_with_sudo(
    claims: &Claims,
    encrypted_factor: Option<&str>,
    secret: &str,
) -> Result<String> {
    if claims.pat_id.is_some() {
        anyhow::bail!("a personal access token cannot enter sudo mode");
    }
    let now = Utc::now();
    let reissued = Claims {
        sub: claims.sub.clone(),
        username: claims.username.clone(),
        session_version: claims.session_version,
        pat_id: None,
        sudo_exp: Some((now + SUDO_TTL).timestamp().min(claims.exp)),
        sudo_mfa: encrypted_factor.map(|factor| mfa_proof_binding(factor, secret)),
        remember_me: claims.remember_me,
        iat: claims.iat,
        exp: claims.exp,
    };
    encode(
        &Header::default(),
        &reissued,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .context("sudo jwt encode failed")
}

/// Apply an explicit browser choice immediately after successful authentication.
/// Callers must not use this to promote an existing session without a new proof.
/// Omitted choices preserve the behavior of older API clients.
pub fn with_browser_session(
    token: &str,
    remember_me: Option<bool>,
    secret: &str,
) -> Result<String> {
    let Some(remember_me) = remember_me else {
        return Ok(token.to_owned());
    };
    let mut claims = validate_token(token, secret).context("invalid login session")?;
    let now = Utc::now();
    anyhow::ensure!(
        claims.pat_id.is_none() && claims.exp > now.timestamp(),
        "invalid login session"
    );
    claims.remember_me = Some(remember_me);
    claims.exp = (now
        + if remember_me {
            REMEMBERED_SESSION_TTL
        } else {
            Duration::days(7)
        })
    .timestamp();
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .context("browser session encode failed")
}

/// Extend only the idle deadline of a remembered session. Account standing is
/// checked by the HTTP caller; browsing never extends sudo or changes identity.
pub fn renew_remembered_session(claims: &Claims, secret: &str) -> Result<Option<String>> {
    let now = Utc::now().timestamp();
    anyhow::ensure!(
        claims.pat_id.is_none() && claims.exp > now,
        "invalid browser session"
    );
    anyhow::ensure!(
        claims.remember_me == Some(true),
        "session is not remembered"
    );
    let absolute_exp = claims
        .iat
        .saturating_add(REMEMBERED_SESSION_MAX.num_seconds());
    anyhow::ensure!(absolute_exp > now, "browser session requires a new login");
    if claims.exp - now >= (REMEMBERED_SESSION_TTL - SESSION_RENEW_INTERVAL).num_seconds() {
        return Ok(None);
    }
    let mut renewed = claims.clone();
    renewed.exp = (now + REMEMBERED_SESSION_TTL.num_seconds()).min(absolute_exp);
    if renewed.exp == claims.exp {
        return Ok(None);
    }
    encode(
        &Header::default(),
        &renewed,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map(Some)
    .context("browser session renewal failed")
}

/// Validate and decode a JWT. Returns `None` if invalid/expired.
pub fn validate_token(token: &str, secret: &str) -> Option<Claims> {
    decode::<Claims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &Validation::default(),
    )
    .ok()
    .map(|d| d.claims)
}

/// Whether `token` is a session token this server signed whose only fault is
/// that it has expired — a credential the client clearly meant to present,
/// as opposed to one shaped for another door (a CI job or registry token is
/// signed with its own key or shape and does not decode here).
///
/// A request presenting one is refused `401`, not served as anonymous: a
/// script whose token ran out must learn that, not see a private repository
/// "disappear" (card_a4af86811bd9).
pub fn is_expired_session_token(token: &str, secret: &str) -> bool {
    if validate_token(token, secret).is_some() {
        return false;
    }
    let mut ignoring_expiry = Validation::default();
    ignoring_expiry.validate_exp = false;
    decode::<Claims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &ignoring_expiry,
    )
    .is_ok()
}

/// Generate a five-minute token proving that the primary login factor passed.
/// A domain-separated signing key prevents this token from being accepted as a
/// normal user session JWT.
pub fn generate_mfa_challenge(
    user_id: i64,
    username: &str,
    session_version: i64,
    auth_provider: &str,
    secret: &str,
) -> Result<String> {
    generate_mfa_challenge_with_remember(
        user_id,
        username,
        session_version,
        auth_provider,
        secret,
        None,
    )
}

/// Carry the login's persistence choice through the signed second-factor proof.
pub fn generate_mfa_challenge_with_remember(
    user_id: i64,
    username: &str,
    session_version: i64,
    auth_provider: &str,
    secret: &str,
    remember_me: Option<bool>,
) -> Result<String> {
    mfa_challenge_with_purpose(
        user_id,
        username,
        session_version,
        auth_provider,
        secret,
        remember_me,
        false,
    )
}

/// Same second-factor challenge/proof policy, with an explicit step-up purpose
/// chosen only after the HTTP layer verifies the existing provider session.
pub fn generate_mfa_reauthentication_challenge(
    user_id: i64,
    username: &str,
    session_version: i64,
    auth_provider: &str,
    secret: &str,
    remember_me: Option<bool>,
) -> Result<String> {
    mfa_challenge_with_purpose(
        user_id,
        username,
        session_version,
        auth_provider,
        secret,
        remember_me,
        true,
    )
}

fn mfa_challenge_with_purpose(
    user_id: i64,
    username: &str,
    session_version: i64,
    auth_provider: &str,
    secret: &str,
    remember_me: Option<bool>,
    reauthentication: bool,
) -> Result<String> {
    let now = Utc::now();
    let claims = MfaChallengeClaims {
        sub: user_id.to_string(),
        username: username.to_string(),
        session_version,
        auth_provider: auth_provider.to_string(),
        remember_me,
        reauthentication,
        iat: now.timestamp(),
        exp: (now + Duration::minutes(5)).timestamp(),
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(mfa_challenge_key(secret).as_bytes()),
    )
    .context("MFA challenge encode failed")
}

pub fn validate_mfa_challenge(token: &str, secret: &str) -> Option<MfaChallengeClaims> {
    decode::<MfaChallengeClaims>(
        token,
        &DecodingKey::from_secret(mfa_challenge_key(secret).as_bytes()),
        &Validation::default(),
    )
    .ok()
    .map(|decoded| decoded.claims)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_and_validate() {
        let secret = "test_secret_key";
        let token = generate_token(42, "alice", 3, secret, 1).unwrap();
        let claims = validate_token(&token, secret).unwrap();
        assert_eq!(claims.sub, "42");
        assert_eq!(claims.username, "alice");
        assert_eq!(claims.session_version, 3);
    }

    #[test]
    fn test_invalid_token() {
        assert!(validate_token("not.a.token", "secret").is_none());
    }

    #[test]
    fn test_wrong_secret_fails() {
        let token = generate_token(1, "bob", 0, "secret_a", 7).unwrap();
        assert!(validate_token(&token, "secret_b").is_none());
    }

    #[test]
    fn test_expired_token_fails() {
        let token = generate_token(1, "charlie", 0, "secret", -1).unwrap(); // already expired
        assert!(validate_token(&token, "secret").is_none());
    }

    #[test]
    fn test_token_claims_fields() {
        let token = generate_token(99, "testuser", 7, "mykey", 30).unwrap();
        let claims = validate_token(&token, "mykey").unwrap();
        assert_eq!(claims.sub, "99");
        assert_eq!(claims.username, "testuser");
        assert!(claims.iat > 0);
        assert!(claims.exp > claims.iat);
    }

    #[test]
    fn test_different_user_ids() {
        let secret = "key";
        let t1 = generate_token(0, "user0", 0, secret, 7).unwrap();
        let t2 = generate_token(i64::MAX, "usermax", 0, secret, 7).unwrap();

        let c1 = validate_token(&t1, secret).unwrap();
        assert_eq!(c1.sub, "0");

        let c2 = validate_token(&t2, secret).unwrap();
        assert_eq!(c2.sub, i64::MAX.to_string());
    }

    #[test]
    fn test_empty_token_fails() {
        assert!(validate_token("", "secret").is_none());
    }

    #[test]
    fn test_malformed_token_fails() {
        assert!(validate_token("aaa.bbb", "secret").is_none());
        assert!(validate_token("aaa.bbb.ccc.ddd", "secret").is_none());
    }

    /// A plain session carries no window, an authenticated login a bounded
    /// one, and a re-issue moves nothing but the window.
    #[test]
    fn sudo_windows_are_bounded_and_reissue_keeps_the_session() {
        let secret = "sudo-secret";
        let plain =
            validate_token(&generate_token(42, "alice", 3, secret, 7).unwrap(), secret).unwrap();
        assert_eq!(plain.sudo_exp, None);
        assert!(!plain.sudo_active_at(Utc::now().timestamp()));

        let fresh = validate_token(
            &generate_authenticated_token(42, "alice", 3, secret, 7).unwrap(),
            secret,
        )
        .unwrap();
        let now = Utc::now().timestamp();
        assert!(fresh.sudo_active_at(now));
        assert!(fresh.sudo_exp.unwrap() <= now + SUDO_TTL.num_seconds());

        let elevated =
            validate_token(&reissue_with_sudo(&plain, None, secret).unwrap(), secret).unwrap();
        assert_eq!(
            (
                elevated.sub.as_str(),
                elevated.session_version,
                elevated.exp
            ),
            ("42", 3, plain.exp),
            "stepping up is not a new login"
        );
        let until = elevated.sudo_exp.unwrap();
        assert!(elevated.sudo_active_at(until - 1));
        assert!(!elevated.sudo_active_at(until), "the window is half-open");
    }

    /// The window never outlives the session, and a PAT cannot step up.
    #[test]
    fn sudo_is_clamped_to_the_session_and_refused_to_a_pat() {
        let secret = "sudo-secret";
        let short = Claims {
            sub: "1".into(),
            username: "short".into(),
            session_version: 0,
            pat_id: None,
            sudo_exp: None,
            sudo_mfa: None,
            remember_me: None,
            iat: Utc::now().timestamp(),
            exp: Utc::now().timestamp() + 60,
        };
        let elevated =
            validate_token(&reissue_with_sudo(&short, None, secret).unwrap(), secret).unwrap();
        assert_eq!(elevated.sudo_exp, Some(short.exp));

        let pat = validate_token(
            &generate_token_for_pat(7, "bot", 0, 99, secret, 1).unwrap(),
            secret,
        )
        .unwrap();
        assert!(reissue_with_sudo(&pat, None, secret).is_err());
        assert_eq!(pat.sudo_exp, None);
    }

    #[test]
    fn sudo_proof_is_bound_to_the_factor_and_renewal_never_creates_it() {
        let secret = "proof-test";
        let password = generate_authenticated_token(7, "alice", 3, secret, 7).unwrap();
        let password_claims = validate_token(&password, secret).unwrap();
        assert!(!password_claims.sudo_covers_mfa(Some("factor-a"), secret));
        let token =
            generate_authenticated_token_with_mfa(7, "alice", 3, Some("factor-a"), secret, 7)
                .unwrap();
        let remembered = with_browser_session(&token, Some(true), secret).unwrap();
        let mut claims = validate_token(&remembered, secret).unwrap();
        assert!(claims.sudo_covers_mfa(Some("factor-a"), secret));
        assert!(!claims.sudo_covers_mfa(Some("factor-b"), secret));
        assert!(!claims.sudo_covers_mfa(None, secret));
        assert!(!claims.sudo_covers_mfa(Some("factor-a"), "another-signing-key"));
        claims.exp -= SESSION_RENEW_INTERVAL.num_seconds() + 1;
        let renewed = renew_remembered_session(&claims, secret).unwrap().unwrap();
        let renewed = validate_token(&renewed, secret).unwrap();
        assert_eq!(renewed.sudo_mfa, claims.sudo_mfa);
        assert_eq!(renewed.sudo_exp, claims.sudo_exp);
        let stepped = reissue_with_sudo(&renewed, Some("factor-b"), secret).unwrap();
        let stepped = validate_token(&stepped, secret).unwrap();
        assert!(stepped.sudo_covers_mfa(Some("factor-b"), secret));
        assert!(!stepped.sudo_covers_mfa(Some("factor-a"), secret));
        let password_only = reissue_with_sudo(&stepped, None, secret).unwrap();
        assert!(validate_token(&password_only, secret)
            .unwrap()
            .sudo_mfa
            .is_none());
    }

    #[test]
    fn remembered_session_renewal_cannot_upgrade_or_extend_privilege() {
        let secret = "remember-test";
        let token = generate_authenticated_token(7, "alice", 3, secret, 7).unwrap();
        let legacy = validate_token(&token, secret).unwrap();
        assert!(renew_remembered_session(&legacy, secret).is_err());
        let browser = with_browser_session(&token, Some(false), secret).unwrap();
        assert!(
            renew_remembered_session(&validate_token(&browser, secret).unwrap(), secret).is_err()
        );
        let remembered = with_browser_session(&token, Some(true), secret).unwrap();
        let mut claims = validate_token(&remembered, secret).unwrap();
        assert!(renew_remembered_session(&claims, secret).unwrap().is_none());
        claims.iat -= Duration::days(2).num_seconds();
        claims.exp -= Duration::days(2).num_seconds();
        claims.sudo_exp = Some(Utc::now().timestamp() - 1);
        let renewed = validate_token(
            &renew_remembered_session(&claims, secret).unwrap().unwrap(),
            secret,
        )
        .unwrap();
        assert_eq!(renewed.iat, claims.iat);
        assert_eq!(renewed.sudo_exp, claims.sudo_exp);
        assert_eq!(renewed.session_version, claims.session_version);
        assert!(!renewed.sudo_active_at(Utc::now().timestamp()));
        let elevated =
            validate_token(&reissue_with_sudo(&renewed, None, secret).unwrap(), secret).unwrap();
        assert_eq!(elevated.remember_me, Some(true));
        assert_eq!(elevated.iat, claims.iat);
        assert_eq!(elevated.exp, renewed.exp);
        let pat = generate_token_for_pat(7, "alice", 3, 99, secret, 7).unwrap();
        assert!(with_browser_session(&pat, Some(true), secret).is_err());
        assert!(renew_remembered_session(&validate_token(&pat, secret).unwrap(), secret).is_err());
    }

    #[test]
    fn mfa_challenge_is_short_lived_and_cannot_be_used_as_a_session() {
        let challenge = generate_mfa_challenge(42, "alice", 3, "ldap", "secret").unwrap();
        assert!(validate_token(&challenge, "secret").is_none());
        let claims = validate_mfa_challenge(&challenge, "secret").unwrap();
        assert_eq!(claims.sub, "42");
        assert_eq!(claims.username, "alice");
        assert_eq!(claims.session_version, 3);
        assert_eq!(claims.auth_provider, "ldap");
        assert!(claims.exp - claims.iat <= 300);

        let session = generate_token(42, "alice", 0, "secret", 7).unwrap();
        assert!(validate_mfa_challenge(&session, "secret").is_none());
    }
}
