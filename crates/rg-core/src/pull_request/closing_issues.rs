//! Which issues the description of a pull request asks its merge to close:
//! `Closes #12`, `fixes: #12`.
//!
//! Only what the page shows as prose counts. Code, raw HTML with its comments,
//! links and images do not, and nor do a word and a number with one of them or the
//! end of a paragraph in between. The text of a link is left out because the link
//! says which issue it means, maybe one of another repository.

use std::sync::LazyLock;

use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use regex::Regex;

/// The most issues one merge closes: the first ones named.
const MOST: usize = 50;

/// Each number needs a word of its own.
static CLOSING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)(?::\s*|\s+)#([1-9][0-9]*)")
        .expect("a valid pattern")
});

/// The numbers of the issues `description` names after a closing word, in the
/// order it names them, each once.
pub(super) fn named(description: &str) -> Vec<i64> {
    let mut numbers = Vec::new();
    let mut prose = String::new();
    // Links and images the current event is in.
    let mut inside = 0_usize;
    for (event, range) in Parser::new(description).into_offset_iter() {
        match event {
            Event::Start(Tag::Link { .. } | Tag::Image { .. }) => {
                inside += 1;
                find(&mut prose, &mut numbers);
            }
            Event::End(TagEnd::Link | TagEnd::Image) => inside = inside.saturating_sub(1),
            // How a word looks does not matter.
            Event::Start(Tag::Emphasis | Tag::Strong)
            | Event::End(TagEnd::Emphasis | TagEnd::Strong) => {}
            Event::Start(Tag::CodeBlock(_)) => {
                find(&mut prose, &mut numbers);
                inside += 1;
            }
            Event::End(TagEnd::CodeBlock) => inside = inside.saturating_sub(1),
            Event::Text(_) if inside > 0 => {}
            Event::Text(text) => {
                // `\#12` is there to be no reference.
                if text.starts_with('#') && description[..range.start].ends_with('\\') {
                    find(&mut prose, &mut numbers);
                }
                prose.push_str(&text);
            }
            Event::SoftBreak | Event::HardBreak => prose.push('\n'),
            _ => find(&mut prose, &mut numbers),
        }
    }
    find(&mut prose, &mut numbers);
    numbers
}

/// Add the numbers `prose` names to `numbers`, and begin it anew.
fn find(prose: &mut String, numbers: &mut Vec<i64>) {
    for found in CLOSING.captures_iter(prose) {
        let (Some(all), Some(number)) = (found.get(0), found.get(1)) else {
            continue;
        };
        // `bug-fix #12` and `#12-draft` are other words, `#12th` is no number.
        let after = &prose[all.end()..];
        let longer = after.starts_with(is_word)
            || after
                .strip_prefix('-')
                .is_some_and(|rest| rest.starts_with(is_word));
        if longer || prose[..all.start()].ends_with('-') {
            continue;
        }
        // One too long for a number is no issue's.
        let Ok(number) = number.as_str().parse() else {
            continue;
        };
        if numbers.len() < MOST && !numbers.contains(&number) {
            numbers.push(number);
        }
    }
    prose.clear();
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closing_word_and_a_number_name_an_issue() {
        for (description, expected) in [
            ("Closes #12", vec![12]),
            (
                "close #1, closed #2, fix #3, fixes #4, fixed #5",
                vec![1, 2, 3, 4, 5],
            ),
            ("RESOLVE #1. Resolves: #2; (resolved #3)", vec![1, 2, 3]),
            ("Fixes:#7", vec![7]),
            ("Fixes\n#7", vec![7]),
            ("**Fixes** _#7_", vec![7]),
            ("- fixes #7\n- fixes #8\n", vec![7, 8]),
            ("> fixes #7", vec![7]),
            ("fixes #7, fixes #7", vec![7]),
            ("Исправление: fixes #7.", vec![7]),
            // One word, one number.
            ("Closes #1, #2 and #3", vec![1]),
            ("Fixes: #1, #2", vec![1]),
            // What stands around it is not understood.
            ("not fixes #3", vec![3]),
            ("~~fixes #4~~", vec![4]),
            ("- [ ] fixes #5\n- [x] fixes #6\n", vec![5, 6]),
            (
                "| what | issue |\n|---|---|\n| crash | fixes #7 |\n",
                vec![7],
            ),
            ("<details>\n\nCloses #4\n\n</details>", vec![4]),
        ] {
            assert_eq!(named(description), expected, "{description:?}");
        }
    }

    #[test]
    fn nothing_else_names_one() {
        for description in [
            "",
            "#12",
            "see #12",
            "Closes#12",
            "Closes 12",
            "Closes #",
            "Closes #0",
            "Closes #012",
            "Closes #12th",
            "Closes #12_a",
            "Closes #12-draft",
            "Closes #99999999999999999999",
            "Closes owner/repo#12",
            "discloses #12",
            "hotfix #12",
            "bug-fix #12",
            "closing #12",
            "fixing #12",
            "`Closes #12`",
            "Closes `#12`",
            "Closes `now` #12",
            "```\nCloses #12\n```",
            "    Closes #12",
            "<!-- Closes #12 -->",
            "a <!-- Closes #12 --> b",
            "<!--\nCloses #12\n\nCloses #13\n-->",
            "Closes <!-- which? --> #12",
            "Closes\n\n#12",
            "- Closes\n- #12",
            "| fixes | #12 |\n|---|---|\n",
            "Closes [#12](https://example.com/other/repo/issues/12)",
            "[Closes #12](https://example.com)",
            "![Closes #12](picture.png)",
            r"Closes \#12",
        ] {
            assert_eq!(named(description), Vec::<i64>::new(), "{description:?}");
        }
    }

    #[test]
    fn only_so_many_are_closed() {
        let description: String = (1..=80).map(|n| format!("fixes #{n}\n")).collect();

        assert_eq!(named(&description), (1..=50).collect::<Vec<_>>());
    }
}
