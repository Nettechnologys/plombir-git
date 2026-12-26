//! The one spelling an account's email address is stored and looked up in.
//!
//! An address identifies an account: it is unique, it signs in, and it is
//! where a password reset goes. It was compared byte for byte, so one mailbox
//! could hold several accounts — `alice@example.com`, `Alice@Example.com`,
//! ` alice@example.com` and `Alice <alice@example.com>` were four addresses to
//! the database and one to the mail server (card_c478c7987695).
//!
//! The part before the `@` is lower-cased too. A mail server may in principle
//! tell `Alice` from `alice`; none in ordinary use does, and treating the two
//! as one person is the safe side of that doubt here.

/// `raw` in the spelling an account may hold: bare, without spaces around it,
/// lower case. `None` when it is not a bare address — a name around it, a
/// comment, several addresses — because a value that has to be interpreted to
/// find the mailbox is not one to keep as a key.
pub fn canonical_email(raw: &str) -> Option<String> {
    let address = raw.trim();
    let (local, domain) = address.split_once('@')?;
    let bare = !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !address
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "<>()[]\\,;:\"".contains(c));
    bare.then(|| address.to_lowercase())
}

/// The key to look `raw` up by, whatever shape it was typed in: the address
/// inside `Name <address>`, or all of it, trimmed and lower-cased.
///
/// It only answers "whose address is this"; [`canonical_email`] decides what
/// may be stored.
pub fn email_lookup_key(raw: &str) -> String {
    let typed = raw.trim();
    let address = typed
        .strip_suffix('>')
        .and_then(|open| open.rfind('<').map(|start| &open[start + 1..]))
        .unwrap_or(typed);
    address.trim().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::{canonical_email, email_lookup_key};

    #[test]
    fn every_spelling_of_a_mailbox_is_looked_up_by_one_key() {
        for spelling in [
            "alice@example.com",
            " alice@example.com\n",
            "Alice@Example.COM",
            "Alice <alice@example.com>",
            "\"Alice <a@b>, Jr.\" < ALICE@example.com >",
        ] {
            assert_eq!(
                email_lookup_key(spelling),
                "alice@example.com",
                "{spelling:?}"
            );
        }
    }

    #[test]
    fn only_a_bare_address_may_be_stored() {
        assert_eq!(
            canonical_email(" Alice+tag@Example.com ").as_deref(),
            Some("alice+tag@example.com")
        );
        for refused in [
            "",
            "alice",
            "@example.com",
            "alice@",
            "a@b@c",
            "alice@example.com, bob@example.com",
            "Alice <alice@example.com>",
            "<alice@example.com>",
            "al ice@example.com",
            "alice@example.com(work)",
        ] {
            assert_eq!(canonical_email(refused), None, "{refused:?}");
        }
    }
}
