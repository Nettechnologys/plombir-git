//! Names of the source that are longer than the column they go to.
//!
//! A title, a label and a milestone are `VARCHAR(255)` on MySQL, and nobody can
//! write a longer one here on any database. A source can have one all the same.
//! Its object is imported with the name cut, and `ImportStats::shortened` says
//! so. A title is kept whole in the text below it. A label or a milestone is
//! told by its name alone, so one that would become the name of another is not
//! imported.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};

use crate::text_limits::{MAX_BODY_CHARS, MAX_LINE_CHARS};

pub(super) const NAME_CUT: &str = "its name is longer than 255 characters and was shortened";
pub(super) const DESCRIPTION_CUT: &str =
    "its description is longer than 255 characters and was shortened";
pub(super) const NAME_TAKEN: &str =
    "its name is longer than 255 characters, and shortened it would be the name of another one; \
     what had it at the source is imported without it";
const TITLE_CUT: &str =
    "its title is longer than 255 characters and was shortened; its text begins with the whole \
     title";
const TITLE_LOST: &str =
    "its title is longer than 255 characters and was shortened; its text leaves no room for the \
     whole title";

/// `text`, cut to what a one-line column holds and marked with `…`.
pub(super) fn cut(text: &str) -> Cow<'_, str> {
    if text.len() <= MAX_LINE_CHARS || text.chars().count() <= MAX_LINE_CHARS {
        return Cow::Borrowed(text);
    }
    let mut short: String = text.chars().take(MAX_LINE_CHARS - 1).collect();
    short.push('…');
    Cow::Owned(short)
}

/// What a label or a milestone called `name` at the source is called here, or
/// `None` when another one of the `listed` would have the same name.
pub(super) fn kept<'a>(name: &'a str, listed: &[String]) -> Option<Cow<'a, str>> {
    let short = cut(name);
    let taken = matches!(short, Cow::Owned(_))
        && listed
            .iter()
            .any(|other| other != name && cut(other) == short);
    (!taken).then_some(short)
}

/// The id `ids` has for what the source calls `name`. A repository imported
/// before names were cut has it under the whole name.
pub(super) fn id_of(ids: &HashMap<String, i64>, name: &str, listed: &[String]) -> Option<i64> {
    ids.get(name)
        .or_else(|| ids.get(&*kept(name, listed)?))
        .copied()
}

/// The names of `listed` as they are looked for among those that are `here`.
pub(super) fn as_kept(listed: &[String], here: &BTreeSet<String>) -> Vec<String> {
    listed
        .iter()
        .map(|name| match kept(name, listed) {
            Some(short) if !here.contains(name) => short.into_owned(),
            _ => name.clone(),
        })
        .collect()
}

/// A title and the text below it.
pub(super) struct Titled {
    pub(super) title: String,
    pub(super) text: Option<String>,
    /// What became of a title that is too long.
    pub(super) shortened: Option<&'static str>,
}

impl Titled {
    /// An issue or a pull request. The text of an imported one has no ceiling.
    pub(super) fn new(title: &str, text: Option<&str>) -> Self {
        Self::within(title, text, usize::MAX)
    }

    /// A release, whose notes are refused when they are too long.
    pub(super) fn release(title: &str, notes: Option<&str>) -> Self {
        Self::within(title, notes, MAX_BODY_CHARS)
    }

    fn within(title: &str, text: Option<&str>, max_chars: usize) -> Self {
        let short = cut(title);
        let mut titled = Self {
            title: short.to_string(),
            text: text.map(str::to_string),
            shortened: None,
        };
        if matches!(short, Cow::Owned(_)) {
            let whole = match text.filter(|text| !text.trim().is_empty()) {
                Some(text) => format!("{title}\n\n{text}"),
                None => title.to_string(),
            };
            titled.shortened = Some(if whole.chars().count() <= max_chars {
                titled.text = Some(whole);
                TITLE_CUT
            } else {
                TITLE_LOST
            });
        }
        titled
    }
}
