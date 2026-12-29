//! Linear-time GitHub Actions filter pattern parser and matcher.
//!
//! Implements the GitHub Actions Filter Pattern Cheat Sheet dialect used by
//! `branches`, `branches-ignore`, `tags`, `tags-ignore`, `paths`, and
//! `paths-ignore`:
//!
//! - `*` — zero or more characters except `/`
//! - `**` — zero or more characters including `/` (`**/` swallows an optional
//!   separator so `**/x.rs` also matches top-level `x.rs`)
//! - `?` — zero or one of the preceding character or `[…]` class
//! - `+` — one or more of the preceding character or `[…]` class
//! - `[…]` — one non-`/` character from the listed characters or inclusive
//!   ranges (`[0-9]`, `[a-z]`, `[A-Z]`, `[a-z0-9_-]`)
//! - `\` — escapes the next character as a literal (`\*`, `\+`, `\?`, `\[`,
//!   `\!`, `\\`)
//!
//! Matching runs as a non-recursive Thompson NFA over live token positions,
//! advancing one input character at a time. The worst-case time is strictly
//! `O(len(input) * len(tokens))` with zero backtracking and zero recursion,
//! bounded in practice by `MAX_FILTER_PATTERN_BYTES` (256 bytes).

/// A single character class `[…]`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CharClass {
    singles: Vec<char>,
    ranges: Vec<(char, char)>,
}

impl CharClass {
    fn matches(&self, ch: char) -> bool {
        if ch == '/' {
            return false;
        }
        self.singles.contains(&ch) || self.ranges.iter().any(|&(lo, hi)| ch >= lo && ch <= hi)
    }
}

/// One matchable single-character unit of a filter pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Atom {
    Char(char),
    Class(CharClass),
}

impl Atom {
    fn matches(&self, ch: char) -> bool {
        match self {
            Self::Char(expected) => *expected == ch,
            Self::Class(class) => class.matches(ch),
        }
    }
}

/// One NFA state token compiled from a filter pattern.
///
/// `a+` is compiled into `[Once(a), ZeroOrMore(a)]`, so every token has at most
/// one epsilon transition (skipping to `pos + 1`) and one consuming transition.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    /// Must match `atom` once.
    Once(Atom),
    /// Matches `atom` zero or one time (`a?`, `[0-9]?`).
    ZeroOrOne(Atom),
    /// Matches `atom` zero or more times (second half of `a+`, `[0-9]+`).
    ZeroOrMore(Atom),
    /// `*` — zero or more characters except `/`.
    Star,
    /// `**` — zero or more characters including `/`.
    DoubleStar,
    /// Invalid pattern fragment: never matches any input.
    Dead,
}

/// Parse a filter pattern body (after any leading `!` list negation has been
/// stripped) into NFA tokens, or return a human-readable refusal naming the
/// malformed construct.
fn parse_tokens(pattern: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::with_capacity(chars.len());
    let mut at = 0;

    while let Some(&ch) = chars.get(at) {
        match ch {
            '*' if chars.get(at + 1) == Some(&'*') => {
                tokens.push(Token::DoubleStar);
                at += 2;
                // `**` spans separators. Swallowing an optional `/` right after
                // it makes `**/x.rs` match top-level `x.rs`, as GitHub documents.
                if chars.get(at) == Some(&'/') {
                    at += 1;
                }
            }
            '*' => {
                tokens.push(Token::Star);
                at += 1;
            }
            '\\' => match chars.get(at + 1) {
                Some(&literal) => {
                    tokens.push(Token::Once(Atom::Char(literal)));
                    at += 2;
                }
                None => {
                    return Err(format!(
                        "`{pattern}` ends in a lone `\\`, which escapes nothing and matches nothing"
                    ));
                }
            },
            '?' => {
                match tokens.pop() {
                    Some(Token::Once(atom)) => tokens.push(Token::ZeroOrOne(atom)),
                    _ => {
                        return Err(format!(
                            "`{pattern}` uses `?` without a preceding character or `[…]` class to \
                             quantify — in GitHub's filter dialect `?` means \"zero or one of the \
                             preceding character\". Write `\\?` if a literal `?` was meant"
                        ));
                    }
                }
                at += 1;
            }
            '+' => {
                match tokens.last() {
                    Some(Token::Once(atom)) => {
                        let repeat = atom.clone();
                        tokens.push(Token::ZeroOrMore(repeat));
                    }
                    _ => {
                        return Err(format!(
                            "`{pattern}` uses `+` without a preceding character or `[…]` class to \
                             quantify — in GitHub's filter dialect `+` means \"one or more of the \
                             preceding character\". Write `\\+` if a literal `+` was meant"
                        ));
                    }
                }
                at += 1;
            }
            '[' => {
                let (class, next_at) = parse_char_class(pattern, &chars, at)?;
                tokens.push(Token::Once(Atom::Class(class)));
                at = next_at;
            }
            literal => {
                tokens.push(Token::Once(Atom::Char(literal)));
                at += 1;
            }
        }
    }

    Ok(tokens)
}

/// Parse `[…]` starting at `open` (`chars[open] == '['`), returning the class
/// and the index immediately after the closing `]`.
fn parse_char_class(
    pattern: &str,
    chars: &[char],
    open: usize,
) -> Result<(CharClass, usize), String> {
    let mut at = open + 1;
    let Some(&first) = chars.get(at) else {
        return Err(format!(
            "`{pattern}` has an unclosed `[`; close it with `]` or write `\\[` for a literal bracket"
        ));
    };
    if first == ']' {
        return Err(format!(
            "`{pattern}` has an empty character class `[]`, which matches nothing; write `\\[` if a \
             literal bracket was meant"
        ));
    }
    if matches!(first, '^' | '!') {
        return Err(format!(
            "`{pattern}` uses `{first}` to negate a character class `[…]`, which is not part of \
             GitHub's filter pattern dialect; use a leading `!` pattern in the list to exclude, or \
             write `\\{first}` for a literal character"
        ));
    }

    let mut singles = Vec::new();
    let mut ranges = Vec::new();

    while let Some(&ch) = chars.get(at) {
        if ch == ']' {
            return Ok((CharClass { singles, ranges }, at + 1));
        }

        let (lo, after_lo) = read_class_char(pattern, chars, at)?;
        if lo == '/' {
            return Err(format!(
                "`{pattern}` includes `/` inside `[…]`; character classes match within a single \
                 path segment"
            ));
        }

        // Check for a range `lo-hi`, unless `-` is the final character before `]`.
        if chars.get(after_lo) == Some(&'-')
            && chars.get(after_lo + 1).is_some_and(|&next| next != ']')
        {
            let (hi, after_hi) = read_class_char(pattern, chars, after_lo + 1)?;
            if hi == '/' {
                return Err(format!(
                    "`{pattern}` includes `/` inside `[…]`; character classes match within a \
                     single path segment"
                ));
            }
            if lo > hi {
                return Err(format!(
                    "`{pattern}` has a reversed character range `{lo}-{hi}` inside `[…]`"
                ));
            }
            ranges.push((lo, hi));
            at = after_hi;
        } else {
            singles.push(lo);
            at = after_lo;
        }
    }

    Err(format!(
        "`{pattern}` has an unclosed `[`; close it with `]` or write `\\[` for a literal bracket"
    ))
}

fn read_class_char(pattern: &str, chars: &[char], at: usize) -> Result<(char, usize), String> {
    match chars.get(at) {
        Some(&'\\') => match chars.get(at + 1) {
            Some(&escaped) => Ok((escaped, at + 2)),
            None => Err(format!(
                "`{pattern}` ends in a lone `\\`, which escapes nothing and matches nothing"
            )),
        },
        Some(&ch) => Ok((ch, at + 1)),
        None => Err(format!(
            "`{pattern}` has an unclosed `[`; close it with `]` or write `\\[` for a literal bracket"
        )),
    }
}

/// Validate a filter pattern body (without leading `!`).
pub(crate) fn validate_pattern(pattern: &str) -> Result<(), String> {
    parse_tokens(pattern).map(|_| ())
}

/// Match `input` against a single filter pattern body (without leading `!`).
///
/// A malformed pattern that somehow bypassed [`validate_pattern`] evaluates to
/// `false` without panicking.
pub(crate) fn matches(input: &str, pattern: &str) -> bool {
    let tokens = match parse_tokens(pattern) {
        Ok(tokens) => tokens,
        Err(_) => vec![Token::Dead],
    };
    run_nfa(input, &tokens)
}

/// Match one repository-relative path against one path filter pattern.
///
/// In addition to the base glob/filter rules, a pattern ending in an unescaped
/// `/` or `/**` covers the directory itself as well as everything beneath it
/// (`docs/` and `docs/**` both match `docs` and `docs/a/b.md`).
pub(crate) fn match_path_pattern(path: &str, pattern: &str) -> bool {
    if let Some(dir) = strip_unescaped_suffix(pattern, "/**") {
        if !dir.is_empty() && matches(path, dir) {
            return true;
        }
    } else if let Some(dir) = strip_unescaped_suffix(pattern, "/") {
        if !dir.is_empty() {
            if matches(path, dir) {
                return true;
            }
            let under = format!("{pattern}**");
            if matches(path, &under) {
                return true;
            }
        }
    }
    matches(path, pattern)
}

/// Strip `suffix` from `pattern` only when the first byte of `suffix` is not
/// preceded by an odd number of `\` escape characters.
fn strip_unescaped_suffix<'a>(pattern: &'a str, suffix: &str) -> Option<&'a str> {
    let prefix = pattern.strip_suffix(suffix)?;
    let trailing_backslashes = prefix
        .bytes()
        .rev()
        .take_while(|&byte| byte == b'\\')
        .count();
    (trailing_backslashes % 2 == 0).then_some(prefix)
}

/// Run the linear-time Thompson NFA over `input`.
fn run_nfa(input: &str, tokens: &[Token]) -> bool {
    let accept = tokens.len();
    let mut live = States::new(accept);
    let mut next = States::new(accept);
    live.insert(tokens, 0);

    for ch in input.chars() {
        next.clear();
        for &pos in &live.positions {
            match tokens.get(pos) {
                Some(Token::Once(atom) | Token::ZeroOrOne(atom)) if atom.matches(ch) => {
                    next.insert(tokens, pos + 1);
                }
                Some(Token::ZeroOrMore(atom)) if atom.matches(ch) => {
                    next.insert(tokens, pos);
                }
                Some(Token::Star) if ch != '/' => next.insert(tokens, pos),
                Some(Token::DoubleStar) => next.insert(tokens, pos),
                _ => {}
            }
        }
        if next.positions.is_empty() {
            return false;
        }
        std::mem::swap(&mut live, &mut next);
    }

    live.contains(accept)
}

/// Deduplicated active NFA state set.
struct States {
    positions: Vec<usize>,
    present: Vec<bool>,
}

impl States {
    fn new(accept: usize) -> Self {
        Self {
            positions: Vec::new(),
            present: vec![false; accept + 1],
        }
    }

    fn contains(&self, position: usize) -> bool {
        self.present[position]
    }

    /// Add `position` and every position reachable via zero-width (epsilon)
    /// skips (`ZeroOrOne`, `ZeroOrMore`, `Star`, `DoubleStar`).
    fn insert(&mut self, tokens: &[Token], mut position: usize) {
        while !self.present[position] {
            self.present[position] = true;
            self.positions.push(position);
            match tokens.get(position) {
                Some(
                    Token::ZeroOrOne(_) | Token::ZeroOrMore(_) | Token::Star | Token::DoubleStar,
                ) => position += 1,
                _ => return,
            }
        }
    }

    fn clear(&mut self) {
        for position in self.positions.drain(..) {
            self.present[position] = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_tag_pattern_matches_release_and_rejects_rc() {
        let pattern = "v[0-9]+.[0-9]+.[0-9]+";
        validate_pattern(pattern).unwrap();
        assert!(matches("v1.2.3", pattern));
        assert!(matches("v10.20.300", pattern));
        assert!(!matches("v1.2.3-rc1", pattern));
        assert!(!matches("v1.2", pattern));
        assert!(!matches("v.2.3", pattern));
        // `.` is literal, not a regex wildcard.
        assert!(!matches("v1a2b3", pattern));
    }

    #[test]
    fn question_mark_follows_github_dialect_zero_or_one_of_preceding() {
        validate_pattern("v1.?").unwrap();
        assert!(matches("v1", "v1.?"));
        assert!(matches("v1.", "v1.?"));
        assert!(!matches("v1.0", "v1.?"));
        assert!(!matches("v1x", "v1.?"));

        validate_pattern("releases?/**").unwrap();
        assert!(match_path_pattern("release/deploy.sh", "releases?/**"));
        assert!(match_path_pattern("releases/deploy.sh", "releases?/**"));
        assert!(!match_path_pattern("releaseX/deploy.sh", "releases?/**"));

        validate_pattern("releases?/").unwrap();
        assert!(match_path_pattern("release/deploy.sh", "releases?/"));
        assert!(match_path_pattern("releases/deploy.sh", "releases?/"));
        assert!(!match_path_pattern("releaseX/deploy.sh", "releases?/"));
    }

    #[test]
    fn plus_quantifier_matches_one_or_more_of_preceding_atom() {
        validate_pattern("release+").unwrap();
        assert!(matches("release", "release+"));
        assert!(matches("releasee", "release+"));
        assert!(matches("releaseeee", "release+"));
        assert!(!matches("releas", "release+"));

        validate_pattern("v[0-9]+").unwrap();
        assert!(matches("v0", "v[0-9]+"));
        assert!(matches("v42", "v[0-9]+"));
        assert!(!matches("v", "v[0-9]+"));
        assert!(!matches("va", "v[0-9]+"));
    }

    #[test]
    fn char_class_supports_ranges_singles_and_escapes_and_never_crosses_slash() {
        validate_pattern("releases/mona-[0-9a-z]").unwrap();
        assert!(matches("releases/mona-a", "releases/mona-[0-9a-z]"));
        assert!(matches("releases/mona-7", "releases/mona-[0-9a-z]"));
        assert!(!matches("releases/mona-A", "releases/mona-[0-9a-z]"));
        assert!(!matches("releases/mona-/", "releases/mona-[0-9a-z]"));

        // Leading / trailing dash inside class is literal.
        validate_pattern("a[-z]").unwrap();
        assert!(matches("a-", "a[-z]"));
        assert!(matches("az", "a[-z]"));
        assert!(!matches("ab", "a[-z]"));

        validate_pattern("a[z-]").unwrap();
        assert!(matches("a-", "a[z-]"));
        assert!(matches("az", "a[z-]"));

        // Escaped `]` inside class.
        validate_pattern(r"a[\]x]").unwrap();
        assert!(matches("a]", r"a[\]x]"));
        assert!(matches("ax", r"a[\]x]"));

        // Range spanning `/` in ASCII (`.` = 46, `/` = 47, `0` = 48) still never matches `/`.
        validate_pattern("[.-0]").unwrap();
        assert!(matches(".", "[.-0]"));
        assert!(matches("0", "[.-0]"));
        assert!(!matches("/", "[.-0]"));
    }

    #[test]
    fn escaped_metacharacters_match_literals() {
        assert!(match_path_pattern("c++/main.cc", r"c\+\+/**"));
        assert!(!match_path_pattern("cc/main.cc", r"c\+\+/**"));
        assert!(match_path_pattern("src/[gen]/a.rs", r"src/\[gen]/**"));
        assert!(!match_path_pattern("src/g/a.rs", r"src/\[gen]/**"));
        assert!(match_path_pattern("docs/faq?.md", r"docs/faq\?.md"));
        assert!(!match_path_pattern("docs/faqx.md", r"docs/faq\?.md"));
        assert!(!match_path_pattern("docs/faq.md", r"docs/faq\?.md"));
    }

    #[test]
    fn malformed_patterns_are_refused_by_name() {
        for (pattern, expected) in [
            ("v1.[0-9", "unclosed `[`"),
            ("v1.[]", "empty character class"),
            ("v1.[9-0]", "reversed character range"),
            ("v1.[z-a]", "reversed character range"),
            ("v1.[^0-9]", "negate a character class"),
            ("v1.[!0-9]", "negate a character class"),
            ("v1.[a/b]", "includes `/`"),
            ("+foo", "without a preceding"),
            ("?foo", "without a preceding"),
            ("a++", "without a preceding"),
            ("a??", "without a preceding"),
            ("a+?", "without a preceding"),
            ("a?+", "without a preceding"),
            ("*+foo", "without a preceding"),
            ("**?foo", "without a preceding"),
            ("docs\\", "lone `\\`"),
        ] {
            let err = validate_pattern(pattern)
                .expect_err(&format!("pattern {pattern:?} must be refused"));
            assert!(
                err.contains(expected),
                "pattern {pattern:?}: expected {expected:?} in {err:?}"
            );
            assert!(
                !matches("anything", pattern),
                "malformed pattern {pattern:?} must not match"
            );
        }
    }

    #[test]
    fn pathological_quantifier_patterns_run_in_linear_time() {
        let input = "a".repeat(250);
        let pattern = format!("{}b", "[a-z]+".repeat(25));
        validate_pattern(&pattern).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let hit_no = matches(&input, &pattern);
            let pattern_yes = format!("{}a+", "[a-z]+".repeat(25));
            let hit_yes = matches(&input, &pattern_yes);
            tx.send((hit_no, hit_yes, started.elapsed())).unwrap();
        });
        let (hit_no, hit_yes, elapsed) = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("quantifier-heavy pattern must not backtrack");
        assert!(!hit_no);
        assert!(hit_yes);
        assert!(
            elapsed < std::time::Duration::from_millis(100),
            "took {elapsed:?}"
        );
    }
}
