//! The one reading of an on/off environment variable, for every binary.
//!
//! A value that is neither is refused with the variable's name. Read as "off",
//! `…=enabled` or a line left blank in an `.env` file switches off what
//! somebody meant to switch on, and nothing says so (card_0c4e460b081b). The
//! value is not in the refusal: a slip in that file can put a password there.

use std::env::VarError;

/// An on/off variable holds something else.
#[derive(Debug, PartialEq, Eq)]
pub struct UnreadableFlag {
    name: String,
}

impl std::fmt::Display for UnreadableFlag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "environment variable {} is neither on nor off; set it to `true` or `false` (`1`/`0`, \
             `yes`/`no` and `on`/`off` work too), or remove it to use the default",
            self.name
        )
    }
}

impl std::error::Error for UnreadableFlag {}

/// What the environment says about `name`; `None` when it is not set.
pub fn env_flag(name: &str) -> Result<Option<bool>, UnreadableFlag> {
    match std::env::var(name) {
        Ok(value) => parse_flag(name, &value).map(Some),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => Err(UnreadableFlag {
            name: name.to_owned(),
        }),
    }
}

/// `value` as the on/off setting of the variable `name`.
pub fn parse_flag(name: &str, value: &str) -> Result<bool, UnreadableFlag> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(UnreadableFlag {
            name: name.to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_answers_are_read_in_any_case() {
        for on in ["1", "true", "TRUE", "Yes", " on "] {
            assert_eq!(parse_flag("X", on), Ok(true), "{on:?}");
        }
        for off in ["0", "false", "False", "NO", "off\n"] {
            assert_eq!(parse_flag("X", off), Ok(false), "{off:?}");
        }
    }

    #[test]
    fn anything_else_is_refused_by_name() {
        for value in ["", "  ", "2", "enabled", "tru", "s3cr3t"] {
            let refusal = parse_flag("PLOMBIR_GIT_SWITCH", value)
                .unwrap_err()
                .to_string();
            assert!(refusal.contains("PLOMBIR_GIT_SWITCH"), "{refusal}");
            assert!(!refusal.contains("s3cr3t"), "{refusal}");
        }
    }

    #[test]
    fn a_variable_that_is_not_set_says_nothing() {
        assert_eq!(env_flag("PLOMBIR_GIT_NO_TEST_SETS_THIS"), Ok(None));
    }
}
