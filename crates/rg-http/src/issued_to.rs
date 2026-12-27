//! Does what a capability was issued for still stand?
//!
//! A signed LFS address and a container registry token are shown instead of a
//! credential, so [`crate::api::auth::session_standing_middleware`] has nothing
//! to read on the requests that carry them. Both name the credential they were
//! issued for, and this is the one place that asks about it.

use rg_core::auth::issued_to::{IssuedTo, IssuingCredential};

use crate::error::AppError;

/// Whether the account `issued_to` names can act, and the credential it showed
/// has not been revoked.
///
/// Both halves, because the account outliving its session is the *normal* case
/// for the two acts a user performs on purpose: a password reset and a
/// `POST /users/logout` leave `is_usable()` true and bump
/// `users.session_version` instead (card_c742da1794e4).
///
/// Fails closed and keeps the two answers apart: `Ok(false)` for an account
/// that is gone or disabled or a credential that has been revoked, `503` for a
/// database that could not be asked — a client is right to retry the second and
/// wrong to retry the first. The owner is read last and fresh
/// ([`finalize_standing_credential_owner`](rg_db::ops::user_ops::finalize_standing_credential_owner)),
/// after the credential's own check, so a retirement or DELETE committed since
/// the capability was issued is what it sees.
pub(crate) async fn still_stands(
    db: &sea_orm::DatabaseConnection,
    agents_enabled: bool,
    issued_to: IssuedTo,
) -> Result<bool, AppError> {
    match standing(db, agents_enabled, issued_to).await {
        Ok(true) => Ok(true),
        Ok(false) => {
            tracing::warn!(
                ?issued_to,
                "refusing a capability: its account is disabled, retiring or gone, or the \
                 credential it was issued for was revoked"
            );
            Ok(false)
        }
        Err(error) => {
            tracing::error!(
                ?issued_to,
                error = %format!("{error:#}"),
                "could not verify what a capability was issued for"
            );
            Err(AppError::service_unavailable(
                "could not verify account standing",
            ))
        }
    }
}

async fn standing(
    db: &sea_orm::DatabaseConnection,
    agents_enabled: bool,
    issued_to: IssuedTo,
) -> anyhow::Result<bool> {
    let IssuedTo {
        user_id,
        credential,
    } = issued_to;

    // The credential's own question, and only that one. Asking a PAT-issued
    // capability about the owner's session generation revokes it on an event
    // the token is explicitly meant to survive, and leaves it standing through
    // the one event that means the token *was* revoked. An SSH key is the same
    // kind of standing credential as a PAT: deleting it is what revokes it.
    let credential_stands = match credential {
        // Compared below, on the row that decides the account's standing.
        IssuingCredential::Session { .. } => true,
        IssuingCredential::SshKey { id } => rg_db::ops::ssh_key_ops::find_by_id(db, id)
            .await?
            .is_some_and(|key| key.user_id == user_id),
        IssuingCredential::Token { id } => rg_db::ops::token_ops::find_by_id(db, id)
            .await?
            .is_some_and(|token| {
                token.user_id == user_id
                    && token.expires_at.is_none_or(|at| at > chrono::Utc::now())
                    && !rg_core::auth::access_token::is_switched_off(&token, agents_enabled)
            }),
    };
    if !credential_stands {
        return Ok(false);
    }

    let account = rg_db::ops::user_ops::finalize_standing_credential_owner(db, user_id).await?;
    Ok(account.is_some_and(|account| {
        account.is_usable()
            && match credential {
                IssuingCredential::Session { version } => account.session_version == version,
                IssuingCredential::Token { .. } | IssuingCredential::SshKey { .. } => true,
            }
    }))
}
