//! Which files of a workspace the `path:` lines of a cache or of an artifact
//! name, as `actions/cache` and `actions/upload-artifact` read them.
//!
//! A line is a path or a pattern: `*` and `?` stand for characters of one name,
//! `[…]` for one of them, `**` for any number of directories, `\` takes the next
//! character as it is. A line that begins with `!` leaves out what the lines
//! before it named, one that begins with `#` is a comment, and `~/` is the home
//! of the job, which is its workspace ([`names_home`]). What a line names is
//! named with everything under it, and of two lines the later one decides.
//!
//! Whoever opens a pull request writes the lines and the files, and they are
//! compared by the runner, outside of the job. So a line is matched name by name
//! while the tree is walked, with the places in it that are reached so far in one
//! word, and what one list may cost is counted ([`Selection::enter`]).

use std::path::{Component, Path, PathBuf};

/// The longest pattern.
pub const MAX_PATTERN_BYTES: usize = 1024;
/// The most names in a pattern: one bit of a [`Reached::At`] each, and one for
/// the end.
const MAX_PATTERN_NAMES: usize = 32;
/// The same of a path that patterns are kept or left out beside.
const MAX_NAMES_BESIDE_PATTERNS: usize = 63;
/// How many files and directories the lines may be held against.
const MOST_NAMES: u64 = 1_000_000;
/// How many comparisons that may take, of a character with one in a line or with a
/// range of a class. All of them are some two seconds.
const MOST_COMPARED: u64 = 1 << 28;

const HOME: &str = "~";

/// Whether a line of `paths` is about the home of the job. Such a job has its
/// workspace as `HOME` in a container too: what it writes elsewhere in one is out
/// of the runner's reach.
pub fn names_home<'a>(paths: impl IntoIterator<Item = &'a String>) -> bool {
    paths
        .into_iter()
        .any(|line| of_home(line.strip_prefix('!').unwrap_or(line)).is_some())
}

/// What `line` is under `~`, if it is.
fn of_home(line: &str) -> Option<&str> {
    let rest = line.strip_prefix(HOME)?;
    (rest.is_empty() || rest.starts_with('/')).then_some(rest)
}

/// Why nothing can be kept from `line`; `Ok(false)` when it names nothing itself.
/// Parse with the same home expansion and component rules as the archive selector.
pub(crate) fn canonical_cache_line(raw: &str) -> String {
    let Ok(Some(line)) = Line::read(raw) else {
        return raw.to_owned();
    };
    let path = line.components().collect::<Vec<_>>().join("/");
    let body = if path.is_empty() { "." } else { &path };
    if line.keeps {
        body.to_owned()
    } else {
        format!("!{body}")
    }
}

pub(crate) fn check_line(line: &str) -> Result<bool, String> {
    Ok(Line::read(line)?.is_some_and(|line| line.keeps))
}

/// Why `pattern` cannot be used to filter artifact names in `actions/download-artifact`.
pub fn check_artifact_pattern(pattern: &str) -> Result<(), String> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(format!(
            "pattern must have at most {MAX_PATTERN_BYTES} bytes"
        ));
    }
    if pattern.contains('\0') {
        return Err("pattern must not contain NUL".to_owned());
    }
    Ok(())
}

/// Where each of the `lines` that keep something begins to be looked for: the path it is,
/// or what stands before its first special name.
pub(crate) fn searched(lines: &[String]) -> impl Iterator<Item = PathBuf> + '_ {
    let read = lines.iter().filter_map(|line| Line::read(line).ok()?);
    read.filter(|line| line.keeps).map(|line| {
        let names = line.components().map(std::borrow::Cow::into_owned);
        names
            .take_while(|name| line.is_one_path || !has_pattern(name))
            .collect()
    })
}

/// Whether `pattern` matches the whole artifact `name`.
pub(crate) fn fits_name(pattern: &str, name: &str) -> bool {
    let mut left = 1_000_000_u64;
    match read_name(pattern) {
        Name::Any => true,
        Name::One(tokens) => is_name(&tokens, name, &mut left),
    }
}

/// Whether a directory entry name is hidden (starts with `.`).
pub(crate) fn is_hidden_name(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy().starts_with('.')
}

/// Whether `path` contains any hidden normal component (e.g. `.env` or `.hidden/a`).
pub(crate) fn has_hidden_component(path: &Path) -> bool {
    path.components().any(|part| match part {
        Component::Normal(name) => is_hidden_name(name),
        _ => false,
    })
}

/// One `path:` line.
#[derive(Debug, Clone)]
struct Line {
    /// Not after a `!`.
    keeps: bool,
    /// As it is written, from the workspace on.
    path: PathBuf,
    /// It is that one path, and nothing has to be looked for.
    is_one_path: bool,
    names: Vec<Name>,
}

/// A part of a line between two `/`.
#[derive(Debug, Clone, PartialEq)]
enum Name {
    /// `**`
    Any,
    One(Vec<Token>),
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Char(char),
    /// `?`
    Any,
    /// `*`
    Run,
    /// `[a-z_]`, and `[!a-z_]` when `none`.
    Of {
        none: bool,
        /// In order, and none touches the next.
        ranges: Vec<(char, char)>,
    },
}

impl Token {
    fn fits(&self, c: char) -> bool {
        match self {
            Self::Char(expected) => *expected == c,
            Self::Any => true,
            Self::Run => false,
            Self::Of { none, ranges } => {
                ranges.iter().any(|(from, to)| (*from..=*to).contains(&c)) != *none
            }
        }
    }

    /// How many comparisons [`Self::fits`] is.
    fn cost(&self) -> u64 {
        match self {
            Self::Of { ranges, .. } => ranges.len().max(1) as u64,
            _ => 1,
        }
    }
}

impl Line {
    /// `None` for a comment.
    fn read(line: &str) -> Result<Option<Self>, String> {
        if line.starts_with('#') {
            return Ok(None);
        }
        let (keeps, path) = match line.strip_prefix('!') {
            Some(path) => (false, path),
            None => (true, line),
        };
        let path = match of_home(path) {
            Some(rest) => {
                let rest = rest.trim_start_matches('/');
                // All of the home is all of the workspace on one runner and
                // whatever the image left there on another.
                let first = rest.split('/').next().unwrap_or_default();
                if matches!(first, "" | ".") || has_pattern(first) {
                    return Err(format!(
                        "path must name a file or a directory after `~/`: {line}"
                    ));
                }
                rest
            }
            None => path,
        };
        if path.is_empty() {
            return Err("path must not be empty".to_owned());
        }
        let path = PathBuf::from(path);
        if !stays_inside(&path) {
            return Err(format!("path must stay within the workspace: {line}"));
        }
        let mut read = Self {
            keeps,
            is_one_path: true,
            names: Vec::new(),
            path,
        };
        read.names = read.as_written();
        if read.components().any(|name| has_pattern(&name)) {
            read.is_one_path = false;
            read.names = read.as_pattern();
            if line.len() > MAX_PATTERN_BYTES || read.names.len() > MAX_PATTERN_NAMES {
                return Err(format!(
                    "path must have at most {MAX_PATTERN_BYTES} bytes and {MAX_PATTERN_NAMES} \
                     names when it is a pattern: {line}"
                ));
            }
        }
        Ok(Some(read))
    }

    fn components(&self) -> impl Iterator<Item = std::borrow::Cow<'_, str>> {
        self.path.components().filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_string_lossy()),
            _ => None,
        })
    }

    /// Every character for itself.
    fn as_written(&self) -> Vec<Name> {
        let one = |name: &str| Name::One(name.chars().map(Token::Char).collect());
        self.components().map(|name| one(&name)).collect()
    }

    fn as_pattern(&self) -> Vec<Name> {
        let mut names: Vec<Name> = self.components().map(|name| read_name(&name)).collect();
        // Any number of directories twice is any number of them.
        names.dedup_by(|a, b| *a == Name::Any && *b == Name::Any);
        names
    }

    /// What is reached of the line where nothing of it is left to be named by a
    /// directory: `**` may be none.
    fn settle(&self, mut at: u64) -> Reached {
        for (n, name) in self.names.iter().enumerate() {
            if at & (1 << n) != 0 && *name == Name::Any {
                at |= 1 << (n + 1);
            }
        }
        if at & (1 << self.names.len()) != 0 {
            return Reached::Named;
        }
        Reached::At(at)
    }
}

/// Whether `path` is a relative one that does not go up.
fn stays_inside(path: &Path) -> bool {
    path.components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

fn has_pattern(name: &str) -> bool {
    name.contains(['*', '?', '[', '\\'])
}

fn read_name(name: &str) -> Name {
    if name == "**" {
        return Name::Any;
    }
    let mut tokens = Vec::new();
    let mut left = name;
    while let Some(first) = left.chars().next() {
        left = &left[first.len_utf8()..];
        let token = match first {
            '*' if tokens.last() == Some(&Token::Run) => continue,
            '*' => Token::Run,
            '?' => Token::Any,
            '\\' => match left.chars().next() {
                Some(escaped) => {
                    left = &left[escaped.len_utf8()..];
                    Token::Char(escaped)
                }
                None => Token::Char('\\'),
            },
            '[' => match read_class(left) {
                Some((class, rest)) => {
                    left = rest;
                    class
                }
                // Never closed: a character like others.
                None => Token::Char('['),
            },
            other => Token::Char(other),
        };
        tokens.push(token);
    }
    Name::One(tokens)
}

/// The class that `text` goes on with after its `[`, and what is left after it.
fn read_class(text: &str) -> Option<(Token, &str)> {
    let inside = text.strip_prefix(['!', '^']);
    let (none, inside) = (inside.is_some(), inside.unwrap_or(text));
    // A `]` that comes first is one of the characters.
    let first = inside.chars().next()?.len_utf8();
    let end = first + inside.get(first..)?.find(']')?;
    let chars: Vec<char> = inside[..end].chars().collect();
    let mut ranges = Vec::new();
    let mut at = 0;
    while let Some(&from) = chars.get(at) {
        match (chars.get(at + 1), chars.get(at + 2)) {
            (Some('-'), Some(&to)) => {
                ranges.push((from, to));
                at += 3;
            }
            _ => {
                ranges.push((from, from));
                at += 1;
            }
        }
    }
    let ranges = merged(ranges);
    Some((Token::Of { none, ranges }, &inside[end + 1..]))
}

/// The same characters in as few ranges as they are.
fn merged(mut ranges: Vec<(char, char)>) -> Vec<(char, char)> {
    ranges.retain(|(from, to)| from <= to);
    ranges.sort_unstable();
    ranges.dedup_by(|next, range| {
        let touches = u32::from(next.0) <= u32::from(range.1) + 1;
        if touches {
            range.1 = range.1.max(next.1);
        }
        touches
    });
    ranges
}

/// Take `cost` from what is `left`; whether there was as much.
fn pay(left: &mut u64, cost: u64) -> bool {
    let paid = left.checked_sub(cost);
    *left = paid.unwrap_or(0);
    paid.is_some()
}

/// Whether `tokens` are `name`, and at what cost is taken from `left`. Only the last `*`
/// is ever gone back to: what an earlier one took is as good as anything.
fn is_name(tokens: &[Token], name: &str, left: &mut u64) -> bool {
    let (mut at, mut rest) = (0, name);
    let mut run: Option<(usize, &str)> = None;
    while let Some(c) = rest.chars().next() {
        // One that is out of its allowance answers anything: nobody asks again.
        if !pay(left, tokens.get(at).map_or(1, Token::cost)) {
            return false;
        }
        let after = &rest[c.len_utf8()..];
        match tokens.get(at) {
            Some(Token::Run) => {
                at += 1;
                run = Some((at, rest));
            }
            Some(token) if token.fits(c) => {
                at += 1;
                rest = after;
            }
            _ => {
                let Some((behind, taken)) = run else {
                    return false;
                };
                let mut taken = taken.chars();
                taken.next();
                run = Some((behind, taken.as_str()));
                (at, rest) = (behind, taken.as_str());
            }
        }
    }
    tokens[at..].iter().all(|token| *token == Token::Run)
}

/// How far a line has come at a file or a directory.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reached {
    /// It names this one, or one that it is in.
    Named,
    /// The names of the line that may come next, a bit each: none, and it names
    /// nothing in here.
    At(u64),
}

/// Where every line of a [`Selection`] is at one file or directory.
#[derive(Debug, Clone)]
pub(crate) struct Place(Vec<Reached>);

/// The lines of one cache or artifact, and what may still be spent on them.
#[derive(Debug)]
pub(crate) struct Selection {
    lines: Vec<Line>,
    names_left: u64,
    compared_left: u64,
}

impl Selection {
    /// `exists` tells whether there is something of exactly that path. A pattern
    /// that is one is that path: `app/[slug]` is a directory more often than it is
    /// one of four letters.
    pub(crate) fn read(
        paths: &[String],
        mut exists: impl FnMut(&Path) -> bool,
    ) -> Result<Self, String> {
        let mut lines = Vec::new();
        for path in paths {
            let Some(mut line) = Line::read(path)? else {
                continue;
            };
            if !line.is_one_path && exists(&line.path) {
                line.is_one_path = true;
                line.names = line.as_written();
            }
            lines.push(line);
        }
        let read = Self {
            lines,
            names_left: MOST_NAMES,
            compared_left: MOST_COMPARED,
        };
        let too_deep = |line: &&Line| line.names.len() > MAX_NAMES_BESIDE_PATTERNS;
        if let Some(line) = read.lines.iter().find(too_deep) {
            if read.whole().is_none() {
                return Err(format!(
                    "beside a pattern or a `!`, a path has at most {MAX_NAMES_BESIDE_PATTERNS} \
                     names: {}",
                    line.path.display()
                ));
            }
        }
        Ok(read)
    }

    /// The paths that are kept whole: nothing is to be looked for, and nothing
    /// left out. `None` when there is.
    pub(crate) fn whole(&self) -> Option<Vec<PathBuf>> {
        let whole = |line: &Line| line.keeps && line.is_one_path;
        let all = self.lines.iter().all(whole);
        all.then(|| self.lines.iter().map(|line| line.path.clone()).collect())
    }

    /// The paths among the lines that keep something, each with the place it is.
    pub(crate) fn one_path_each(&mut self) -> Result<Vec<(PathBuf, Place)>, String> {
        let paths: Vec<PathBuf> = self
            .lines
            .iter()
            .filter(|line| line.keeps && line.is_one_path)
            .map(|line| line.path.clone())
            .collect();
        let mut found = Vec::with_capacity(paths.len());
        for path in paths {
            let mut place = self.top();
            for part in path.components() {
                if let Component::Normal(name) = part {
                    place = self.enter(&place, name)?;
                }
            }
            found.push((path, place));
        }
        Ok(found)
    }

    /// The workspace itself.
    pub(crate) fn top(&self) -> Place {
        Place(self.lines.iter().map(|line| line.settle(1)).collect())
    }

    /// `name` in the directory at `place`.
    pub(crate) fn enter(&mut self, place: &Place, name: &std::ffi::OsStr) -> Result<Place, String> {
        let name = name.to_string_lossy();
        let left = &mut self.compared_left;
        let mut inside = Vec::with_capacity(self.lines.len());
        for (line, reached) in self.lines.iter().zip(&place.0) {
            inside.push(match *reached {
                Reached::Named | Reached::At(0) => *reached,
                Reached::At(at) => {
                    let mut next = 0;
                    // Each of its names is looked at, whatever is compared.
                    pay(left, line.names.len() as u64);
                    for (n, wanted) in line.names.iter().enumerate() {
                        if at & (1 << n) == 0 {
                            continue;
                        }
                        match wanted {
                            Name::Any => next |= 1 << n,
                            Name::One(tokens) if is_name(tokens, &name, left) => {
                                next |= 1 << (n + 1)
                            }
                            Name::One(_) => {}
                        }
                    }
                    line.settle(next)
                }
            });
        }
        self.names_left = self.names_left.saturating_sub(1);
        if self.names_left == 0 || self.compared_left == 0 {
            return Err(format!(
                "its patterns were held against {} files and directories, and more would take \
                 too long: name the directory they are in",
                MOST_NAMES - self.names_left
            ));
        }
        Ok(Place(inside))
    }

    /// Whether what is at `place` is kept.
    pub(crate) fn keeps(&self, place: &Place) -> bool {
        let named = |reached: &Reached| *reached == Reached::Named;
        let last = place.0.iter().rposition(named);
        last.is_some_and(|last| self.lines[last].keeps)
    }

    /// Whether what is at `place` was kept with one of
    /// [`Self::one_path_each`], or left out of it.
    pub(crate) fn is_in_one_path(&self, place: &Place) -> bool {
        let mut lines = self.lines.iter().zip(&place.0);
        lines.any(|(line, reached)| line.keeps && line.is_one_path && *reached == Reached::Named)
    }

    /// Whether something in the directory at `place` may be kept when the directory
    /// is not.
    pub(crate) fn leads_on(&self, place: &Place) -> bool {
        let mut lines = self.lines.iter().zip(&place.0);
        lines.any(|(line, reached)| line.keeps && matches!(reached, Reached::At(at) if *at != 0))
    }

    /// Whether everything in the directory at `place` is kept, so that nothing in
    /// it needs to be held against a line.
    pub(crate) fn keeps_all_of(&self, place: &Place) -> bool {
        let ended = |reached: &Reached| matches!(reached, Reached::Named | Reached::At(0));
        self.keeps(place) && place.0.iter().all(ended)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    fn selection(paths: &[&str]) -> Selection {
        Selection::read(&lines(paths), |_| false).unwrap()
    }

    fn at(selection: &mut Selection, path: &str) -> Result<Place, String> {
        let mut place = selection.top();
        for name in path.split('/') {
            place = selection.enter(&place, name.as_ref())?;
        }
        Ok(place)
    }

    fn is_kept(paths: &[&str], path: &str) -> bool {
        let mut selection = selection(paths);
        let place = at(&mut selection, path).unwrap();
        selection.keeps(&place)
    }

    #[test]
    fn a_line_names_what_the_actions_take_it_for() {
        for (line, named, not_named) in [
            ("dist", &["dist", "dist/a/b"][..], &["dists", "a/dist"][..]),
            ("dist/", &["dist/a"], &["dis"]),
            (
                "dist/*.whl",
                &["dist/a.whl", "dist/.whl", "dist/dir.whl/inside"],
                &["dist", "dist/a.whl2", "dist/sub/a.whl", "a.whl"],
            ),
            ("**/*.map", &["a.map", "a/b/c.map"], &["a/b/c.maps"]),
            (
                "a/**/z",
                &["a/z", "a/b/c/z", "a/z/y"],
                &["z", "a/b", "b/a/z"],
            ),
            ("a/**", &["a", "a/b/c"], &["b"]),
            ("**", &["a", "a/b"], &[]),
            ("*", &["a", ".hidden", "a/b"], &[]),
            ("**/a/**/a/**/b", &["a/a/b", "x/a/a/a/y/b"], &["a/b", "a/a"]),
            ("a?c", &["abc", "aжc"], &["ac", "abbc"]),
            ("[a-cx]1", &["b1", "x1"], &["d1", "-1"]),
            ("[!a-c]1", &["d1"], &["b1", "1"]),
            ("[^a]", &["b"], &["a"]),
            ("[]x]", &["]", "x"], &["[]x]"]),
            ("[c-eb-da-ax]", &["a", "b", "e", "x"], &["f", "w"]),
            ("[z-a]", &[], &["a", "m", "z", "-"]),
            ("[a-]", &["a", "-"], &["b"]),
            ("a[b", &["a[b"], &["ab"]),
            (r"a\*b", &["a*b"], &["axb", r"a\*b"]),
            ("a*b*c", &["abc", "a-b-b-c"], &["ab", "acb"]),
            ("~/.npm", &[".npm/x"], &["~/.npm"]),
            ("~/.cache/*", &[".cache/pip"], &[".cache"]),
            ("~x", &["~x"], &["x"]),
            ("./dist/./a", &["dist/a"], &["dist"]),
        ] {
            for path in named {
                assert!(is_kept(&[line], path), "{line} does not name {path}");
            }
            for path in not_named {
                assert!(!is_kept(&[line], path), "{line} names {path}");
            }
        }
    }

    #[test]
    fn the_last_line_that_names_a_file_decides() {
        let paths = ["dist", "!dist/**/*.map", "dist/keep/*.map", "# dist"];
        for (path, kept) in [
            ("dist/a.js", true),
            ("dist/a.map", false),
            ("dist/keep/a.map", true),
            ("dist/keep/sub/a.map", false),
            ("src/a.js", false),
        ] {
            assert_eq!(is_kept(&paths, path), kept, "{path}");
        }
        assert!(is_kept(&["!a", "a"], "a"));
        assert!(!is_kept(&["~/a", "!~/a/b"], "a/b/c"));
    }

    #[test]
    fn a_path_that_is_there_is_taken_as_it_is_written() {
        let paths = lines(&["app/[slug]"]);
        let mut there = Selection::read(&paths, |path| path == Path::new("app/[slug]")).unwrap();
        assert_eq!(there.whole(), Some(vec![PathBuf::from("app/[slug]")]));
        let place = at(&mut there, "app/s").unwrap();
        assert!(!there.keeps(&place));
        assert!(is_kept(&["app/[slug]"], "app/s"));
    }

    #[test]
    fn only_paths_are_kept_whole() {
        let whole = |paths: &[&str]| selection(paths).whole();
        let deep = ["d"; 100].join("/");
        assert_eq!(
            whole(&["a", "~/b", "# c", &deep]),
            Some(vec!["a".into(), "b".into(), PathBuf::from(&deep)])
        );
        assert_eq!(whole(&["a", "b*"]), None);
        assert_eq!(whole(&["a", "!a/b"]), None);
        let error = Selection::read(&lines(&[&deep, "b*"]), |_| false).unwrap_err();
        assert!(error.contains("at most 63 names"), "{error}");
    }

    #[test]
    fn a_line_that_can_name_nothing_in_the_workspace_is_refused() {
        let long = "*".repeat(MAX_PATTERN_BYTES + 1);
        let deep = ["*"; MAX_PATTERN_NAMES + 1].join("/");
        for line in [
            "",
            "!",
            "~",
            "~/",
            "~/.",
            "~/*",
            "~/**/x",
            "!~",
            "/a",
            "../a",
            "a/../b",
            "!../a",
            "~/../a",
            "~//..",
            "*/../../a",
            &long,
            &deep,
        ] {
            assert!(check_line(line).is_err(), "{line:?} was taken");
        }
        for (line, keeps) in [("a", true), ("!a", false), ("# a", false), ("~a", true)] {
            assert_eq!(check_line(line), Ok(keeps), "{line}");
        }
        let long = "a".repeat(MAX_PATTERN_BYTES + 1);
        assert_eq!(check_line(&long), Ok(true), "a path has no such limit");
    }

    #[test]
    fn a_job_that_keeps_of_its_home_is_known() {
        assert!(names_home(&lines(&["a", "~/.npm"])));
        assert!(names_home(&lines(&["a", "!~/.npm"])));
        assert!(!names_home(&lines(&["a", "a/~/b", "~a", "# ~/a"])));
    }

    /// What a class costs is what it is compared with.
    #[test]
    fn a_class_is_as_few_ranges_as_it_can_be() {
        for (class, cost) in [
            ("[c-eb-da-ax]", 2),
            ("[!abc]", 1),
            ("[aceg]", 4),
            ("[a-za-c]", 1),
        ] {
            assert_eq!(read_class(&class[1..]).unwrap().0.cost(), cost, "{class}");
        }
    }

    /// Going back on every `*` would take longer than the job itself.
    #[test]
    fn what_a_pattern_may_cost_is_limited() {
        let name = "a".repeat(255);
        let stars = format!("{}b", "a*".repeat(400));
        assert!(!is_kept(&[&stars], &name));
        let mut any = selection(&["**/a/**/a/**/a/**/a/**/a/**/a/**/x"; 64]);
        assert!(!at(&mut any, &["a"; 200].join("/")).is_ok_and(|place| any.keeps(&place)));

        // Every other letter: no two of them are one range.
        let letters = (0x100..).step_by(2).take(500).filter_map(char::from_u32);
        let class = format!("*[{}]z", letters.collect::<String>());
        // As many names as it takes, or as many comparisons, and what the first of the
        // names costs at the least.
        let cases = [
            (vec!["nowhere/*"], 1),
            (vec![stars.as_str(); 64], 64 * 255),
            (vec![class.as_str(); 64], 64 * 255 * 500),
            (vec!["**/a/**/a/**/a/**/a/**/a/**/a/**/x"; 64], 64 * 13),
        ];
        for (paths, cost) in cases {
            let mut selection = selection(&paths);
            assert_eq!(selection.names_left, MOST_NAMES);
            assert_eq!(selection.compared_left, MOST_COMPARED);
            // A test build takes a minute for all of it.
            const PART: u64 = 100;
            selection.names_left /= PART;
            selection.compared_left /= PART;
            let top = selection.top();
            let mut entered = 0;
            let error = loop {
                match selection.enter(&top, name.as_ref()) {
                    Ok(_) => entered += 1,
                    Err(error) => break error,
                }
            };
            assert!(entered <= MOST_NAMES / PART, "{entered}");
            assert!(entered * cost <= MOST_COMPARED / PART, "{entered}");
            assert!(error.contains("too long"), "{error}");
        }
    }
}
