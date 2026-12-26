//! What is wrong with a TOML config file, said without quoting it.
//!
//! The parser's own message shows the whole line, and names a value of the
//! wrong type in full. The lines most often mistyped in these files are
//! passwords and keys, and the message goes to the terminal, to `docker logs`
//! and to whatever collects them (W7C-R1).

use std::ops::Range;

/// The parser's `message` about the bytes `span` of `content`, as the number of
/// the line and what is wrong there.
pub fn describe_config_error(content: &str, span: Option<Range<usize>>, message: &str) -> String {
    let message = without_value(message.trim()).replace('\n', ", ");
    match span.and_then(|span| content.as_bytes().get(..span.start)) {
        Some(before) => {
            let line = 1 + before.iter().filter(|byte| **byte == b'\n').count();
            format!("line {line}: {message}")
        }
        None => message,
    }
}

/// `message` without the value it found: "invalid type: integer `1234`,
/// expected a string" keeps the kind of the value only.
fn without_value(message: &str) -> String {
    for problem in ["invalid type: ", "invalid value: "] {
        let Some((found, expected)) = message
            .strip_prefix(problem)
            .and_then(|rest| rest.rsplit_once(", expected "))
        else {
            continue;
        };
        let kind = found.split(['`', '"']).next().unwrap_or_default().trim();
        return format!("{problem}{kind}, expected {expected}");
    }
    message.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_problem_is_named_by_its_line_and_not_by_the_value() {
        let content = "[auth]\njwt_secret = 1234\n";
        for (span, message, told) in [
            (
                Some(20..24),
                "invalid type: integer `1234`, expected a string",
                "line 2: invalid type: integer, expected a string",
            ),
            (
                Some(0..6),
                "invalid value: string \"a, expected `b`\", expected `c` or `d`",
                "line 1: invalid value: string, expected `c` or `d`",
            ),
            (
                None,
                "invalid string\nexpected `\"`\n",
                "invalid string, expected `\"`",
            ),
            (
                Some(90..95),
                "unknown field `sever`, expected `server`",
                "unknown field `sever`, expected `server`",
            ),
        ] {
            assert_eq!(describe_config_error(content, span, message), told);
        }
    }
}
