//! What a short-lived capability — a signed LFS address, a container registry
//! token — was issued for, and therefore what has to still stand when it is
//! used.

use serde::{Deserialize, Serialize};

/// The credential a capability was issued against.
///
/// Which question to ask depends on what was presented, because the credentials
/// are revoked by different acts and neither act touches the other:
///
/// * a **session** is revoked by a password reset or a `POST /users/logout`,
///   both of which leave `is_usable()` true and bump `users.session_version`;
/// * a **personal access token** is revoked by deleting its row (or by its
///   `expires_at` passing), and deliberately survives a password change — which
///   is the instance's recorded policy for PATs.
///
/// Folding the session generation into *every* capability got both halves
/// wrong for a PAT-issued one: `pat_to_bearer_jwt` mints a synthetic JWT
/// carrying the owner's current generation, so a CI upload URL obtained with a
/// PAT died the moment a human logged out of a laptop — an event with no
/// bearing on the token — while deleting the PAT itself, the one act that means
/// "this credential is revoked", left the URL good for the rest of its six
/// hours (card_e4e177acd095).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssuingCredential {
    /// A browser or API session, or the account's password shown directly:
    /// revoked by the generation of the account's sessions moving on.
    Session {
        /// The `users.session_version` the credential was accepted under.
        version: i64,
    },
    /// A personal access token, revoked by the row going away.
    Token {
        /// `access_tokens.id` of the token the request presented.
        id: i64,
    },
    /// The SSH key an account authenticated with on the SSH port, revoked by
    /// deleting the key. Like a PAT it is a standing credential and survives a
    /// password change; it is what `git-lfs-authenticate` speaks for when the
    /// clone came from the SSH address.
    SshKey {
        /// `ssh_keys.id` of the key the SSH session authenticated with.
        id: i64,
    },
}

/// The account a capability speaks for, together with the credential that got
/// it: the id alone can only ask whether the account stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedTo {
    pub user_id: i64,
    pub credential: IssuingCredential,
}
