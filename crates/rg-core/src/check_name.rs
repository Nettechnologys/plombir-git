//! The name of a check: what a commit status reports on, and what a branch
//! protection rule waits for.
//!
//! A commit has one status of a name, and it is the database that says whether
//! two names are one. A MySQL collation takes no notice of an invisible
//! character, of how an accent is composed, or (MariaDB) of a space at the end,
//! so a report on such a double would take the row of the check it looks like.
//! Rather than guess what a collation equates, a name that has a double of this
//! kind is refused where it comes in ([`validate`]), and where names are
//! compared, doubles are one check ([`canonical`]).

use anyhow::Result;
use unicode_normalization::UnicodeNormalization;

/// Whether a reader does not see `c`: a control or format character, or one
/// that shows nothing.
fn is_invisible(c: char) -> bool {
    c.is_control()
        || crate::agent::trust::is_hidden(c)
        || matches!(
            c,
            // The other format characters (`Cf`), and the line and paragraph
            // separators.
            '\u{0600}'..='\u{0605}' | '\u{06DD}' | '\u{070F}' | '\u{0890}' | '\u{0891}'
            | '\u{08E2}' | '\u{2028}' | '\u{2029}' | '\u{2065}' | '\u{110BD}' | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}' | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
        )
}

/// Refuse `name`, given in `field`, when it reads like another name: it holds an
/// invisible character, begins or ends with a space, or composes a letter in
/// another way than Unicode's NFC.
///
/// The variation selector and the joiner an emoji is written with are let
/// through: `⚙️ Build` is what a job is called.
pub fn validate(field: &str, name: &str) -> Result<()> {
    let mut before = None;
    let mut rest = name.chars().peekable();
    while let Some(c) = rest.next() {
        let of_an_emoji = matches!(c, '\u{FE0F}' | '\u{200D}')
            && (before.is_some_and(|before: char| !before.is_ascii())
                || rest.peek() == Some(&'\u{20E3}'));
        if is_invisible(c) && !of_an_emoji {
            return Err(crate::error::invalid_request(format!(
                "{field} must not contain the invisible character U+{:04X}",
                u32::from(c)
            )));
        }
        before = Some(c);
    }
    if name.trim() != name {
        return Err(crate::error::invalid_request(format!(
            "{field} must not begin or end with a space"
        )));
    }
    if !unicode_normalization::is_nfc(name) {
        return Err(crate::error::invalid_request(format!(
            "{field} must be in Unicode normalization form C"
        )));
    }
    Ok(())
}

/// What `name` is compared by: the same for every name that reads like it.
pub fn canonical(name: &str) -> String {
    let visible: String = name.chars().filter(|c| !is_invisible(*c)).collect();
    visible.trim().nfc().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_that_reads_like_another_is_refused_and_compared_as_that_one() {
        for (double, name) in [
            ("ci/build\u{200B}", "ci/build"),
            ("\u{FEFF}ci/build", "ci/build"),
            ("ci/\u{AD}build", "ci/build"),
            ("ci/build\n", "ci/build"),
            ("ci/bu\u{0}ild", "ci/build"),
            ("ci/build\u{FE0F}", "ci/build"),
            ("ci/build\u{1D173}", "ci/build"),
            (" ci/build", "ci/build"),
            ("ci/build ", "ci/build"),
            ("cafe\u{301}", "caf\u{E9}"),
            ("cafe\u{200B}\u{301}", "caf\u{E9}"),
        ] {
            let refused = validate("context", double).expect_err(double);
            assert!(refused
                .downcast_ref::<crate::error::InvalidRequest>()
                .is_some());
            validate("context", name).expect("the plain name is one");
            assert_eq!(canonical(double), name, "{double:?}");
        }
    }

    #[test]
    fn an_ordinary_name_is_accepted_and_keeps_its_letters() {
        for name in [
            "",
            "build (ubuntu-latest, 3.12)",
            "CI/Build",
            "\u{421}\u{431}\u{43E}\u{440}\u{43A}\u{430}",
            "\u{69CB}\u{7BC9}",
        ] {
            validate("context", name).expect(name);
            assert_eq!(canonical(name), name);
        }
        for (emoji, plain) in [
            ("\u{2699}\u{FE0F} Build", "\u{2699} Build"),
            ("1\u{FE0F}\u{20E3} Lint", "1\u{20E3} Lint"),
            ("\u{1F468}\u{200D}\u{1F4BB} Dev", "\u{1F468}\u{1F4BB} Dev"),
        ] {
            validate("context", emoji).expect(emoji);
            assert_eq!(canonical(emoji), plain);
        }
        assert_ne!(canonical("ci/build"), canonical("CI/Build"));
    }
}
