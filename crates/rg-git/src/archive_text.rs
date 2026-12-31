//! How much text `git archive` makes of the placeholders in a commit.
//!
//! In a file that `.gitattributes` marks `export-subst`, git replaces every
//! `$Format:…$` by what it says about the commit, and puts the file together in
//! memory. `%B` is the whole message and `%w(80,16000,16000)` indents each line of
//! it, so a few kilobytes of a push are gigabytes in an archive
//! (card_74f1177fd892). It is estimated here from above, before the archive is
//! begun, and nothing of it is made.
//!
//! Which files are marked git says itself. Its patterns have corners that no other
//! reading of them has, and that differ by its version: `/e**` is also `e/v` to
//! some, and `e**` to none.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use gix::bstr::ByteSlice;
use gix::ObjectId;

/// The text of all placeholders of one archive together, as it is estimated.
const MAX_TEXT: u64 = 64 * 1024 * 1024;

/// A file git would fill in is not read past this.
const MAX_READ: u64 = 64 * 1024 * 1024;

/// What one value of a fixed form takes at most: an object name, a date.
const SHORT: u64 = 128;

/// What `%G?` and its like count for: each has git start a program that checks
/// the signature.
const SIGNATURE: u64 = 1024 * 1024;

/// The name of a tag that `%(describe)` finds.
const TAG: u64 = 64 * 1024;

/// The placeholders of one archive, counted file by file.
pub(crate) struct ArchiveText<'a> {
    repo: &'a gix::Repository,
    commit: gix::Commit<'a>,
    /// The text made of each marked file, by object.
    files: HashMap<ObjectId, u64>,
    refs: Option<u64>,
    mailmap: Option<u64>,
    left: Option<u64>,
}

/// The files of a tree.
#[derive(Default)]
pub(crate) struct Files {
    /// Each followed by a zero byte.
    paths: Vec<u8>,
    ids: Vec<ObjectId>,
}

impl Files {
    pub(crate) fn push(&mut self, path: &[u8], id: ObjectId) {
        self.paths.extend_from_slice(path);
        self.paths.push(0);
        self.ids.push(id);
    }
}

/// A file that git fills in.
pub(crate) struct Marked {
    /// Its place among the [`Files`].
    at: usize,
    /// Git converts it before.
    is_converted: bool,
}

/// Whether one of the `.gitattributes` files `ids`, or the attributes the host has
/// given the repository, says anything of `export-subst`. Without the word no file is
/// marked, by a macro neither.
pub(crate) fn may_mark(repo: &gix::Repository, ids: &HashSet<ObjectId>) -> Result<bool> {
    let of_the_host = std::fs::read(repo.git_dir().join("info/attributes"));
    if of_the_host.is_ok_and(|attributes| attributes.contains_str("export-subst")) {
        return Ok(true);
    }
    for id in ids {
        let header = repo.find_header(*id).context("failed to read attributes")?;
        if header.size() > MAX_READ {
            return Ok(true);
        }
        let blob = repo.find_object(*id).context("failed to read attributes")?;
        if blob.data.contains_str("export-subst") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Ask git which of `files` it fills in for an archive of `commit`. It goes by an
/// index of the commit then, and does so here. It is stopped at `until`.
pub(crate) fn marked(
    repo: &gix::Repository,
    commit: ObjectId,
    files: &Files,
    until: Instant,
) -> Result<Vec<Marked>> {
    let scratch = tempfile::tempdir().context("failed to make a directory for an index")?;
    let index = scratch.path().join("index");
    let env = [(
        "GIT_INDEX_FILE",
        index.to_str().context("not a UTF-8 path")?,
    )];
    let gateway = crate::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let ask = |args: &[&str], input: &[u8], sink| {
        let left = until.saturating_duration_since(Instant::now());
        gateway
            .run_with_input_into(args, Some(repo.git_dir()), &env, input, Some(left), sink)?
            .context("git was stopped")?
            .ensure_success()
    };
    let commit = commit.to_string();
    ask(
        &["-c", "index.version=4", "read-tree", &commit],
        &[],
        Box::new(|_| ControlFlow::Continue(())),
    )
    .context("git could not read the tree of an archive")?;

    // For each file and attribute the path, the attribute and the value.
    let found = Arc::new(Mutex::new((0, Vec::new())));
    let sink = {
        let found = Arc::clone(&found);
        let (mut value, mut is_filled) = (Vec::new(), false);
        move |bytes: &[u8]| {
            let mut found = found.lock().unwrap_or_else(PoisonError::into_inner);
            let (fields, marked) = &mut *found;
            for byte in bytes {
                if *byte != 0 {
                    if *fields % 3 == 2 {
                        value.push(*byte);
                    }
                    continue;
                }
                match *fields % 6 {
                    2 => is_filled = value == b"set",
                    5 if is_filled => marked.push(Marked {
                        at: *fields / 6,
                        // Otherwise it has the name of an encoding.
                        is_converted: ![&b"unspecified"[..], b"unset", b"set"]
                            .contains(&value.as_slice()),
                    }),
                    _ => {}
                }
                value.clear();
                *fields += 1;
            }
            ControlFlow::Continue(())
        }
    };
    ask(
        &[
            "check-attr",
            "--cached",
            "-z",
            "--stdin",
            "export-subst",
            "working-tree-encoding",
        ],
        &files.paths,
        Box::new(sink),
    )
    .context("git could not read the attributes of an archive")?;
    let found = std::mem::take(&mut *found.lock().unwrap_or_else(PoisonError::into_inner));
    let (fields, marked) = found;
    if fields != files.ids.len() * 6 {
        bail!("git did not answer for every file of an archive");
    }
    Ok(marked)
}

impl<'a> ArchiveText<'a> {
    /// `None` when `id` is no commit: then git fills nothing in.
    pub(crate) fn of(repo: &'a gix::Repository, id: ObjectId) -> Result<Option<Self>> {
        let object = repo.find_object(id).context("failed to read a commit")?;
        let Ok(commit) = object.peel_to_commit() else {
            return Ok(None);
        };
        Ok(Some(Self {
            repo,
            commit,
            files: HashMap::new(),
            refs: None,
            mailmap: None,
            left: Some(MAX_TEXT),
        }))
    }

    /// Whether what was counted so far is few enough.
    pub(crate) fn is_within(&self) -> bool {
        self.left.is_some()
    }

    /// Count one of `files`.
    pub(crate) fn count(&mut self, files: &Files, marked: &Marked) -> Result<()> {
        if marked.is_converted {
            // The placeholders may only be there once git has converted the file.
            self.left = None;
            return Ok(());
        }
        let id = files.ids[marked.at];
        let text = match self.files.get(&id) {
            Some(text) => *text,
            None => {
                let Some(content) = self.read(id)? else {
                    return Ok(());
                };
                let text = self.text_of(&content)?;
                self.files.insert(id, text);
                text
            }
        };
        self.left = self.left.and_then(|left| left.checked_sub(text));
        Ok(())
    }

    /// The content of the file `id`. `None`, and no archive, when it is too large.
    fn read(&mut self, id: ObjectId) -> Result<Option<Vec<u8>>> {
        let header = self.repo.find_header(id).context("failed to read a file")?;
        if header.size() > MAX_READ {
            self.left = None;
            return Ok(None);
        }
        let mut blob = self.repo.find_object(id).context("failed to read a file")?;
        Ok(Some(std::mem::take(&mut blob.data)))
    }

    /// The text of all placeholders in `content`.
    fn text_of(&mut self, content: &[u8]) -> Result<u64> {
        const START: &[u8] = b"$Format:";
        let mut text = 0_u64;
        let mut rest = content;
        while let Some(at) = rest.find(START) {
            rest = &rest[at + START.len()..];
            let Some(end) = rest.find_byte(b'$') else {
                break;
            };
            text = text.saturating_add(self.text_of_format(&rest[..end])?);
            if text > MAX_TEXT {
                break;
            }
            rest = &rest[end + 1..];
        }
        Ok(text)
    }

    fn text_of_format(&mut self, format: &[u8]) -> Result<u64> {
        let mut text = format.len() as u64;
        let mut rest = format;
        while let Some(at) = rest.find_byte(b'%') {
            rest = &rest[at + 1..];
            if let Some(b'+' | b'-' | b' ') = rest.first() {
                rest = &rest[1..];
            }
            text = text.saturating_add(self.text_of_placeholder(rest)?);
            // `%%` is one character, and does not begin another placeholder.
            rest = rest.get(1..).unwrap_or_default();
        }
        // `%w`, `%<` and `%>` put as many blanks before a line or beside a value as
        // they say. Any number in the format is taken for one of theirs.
        let pads = format.contains(&b'<') || format.contains(&b'>') || format.contains_str("w(");
        if pads {
            let widest = format
                .split(|byte| !byte.is_ascii_digit())
                .filter(|digits| !digits.is_empty())
                .map(|digits| digits.to_str_lossy().parse().unwrap_or(u64::MAX))
                .max()
                .unwrap_or(0);
            text = text.saturating_mul(widest.saturating_add(1));
        }
        Ok(text)
    }

    /// The text of the placeholder that `rest` begins with, after its `%`.
    fn text_of_placeholder(&mut self, rest: &[u8]) -> Result<u64> {
        // The message may be converted to another encoding, and grow by it.
        let whole = (self.commit.data.len() as u64)
            .saturating_mul(4)
            .saturating_add(SHORT);
        Ok(match rest {
            [] | [b'H' | b'h' | b'T' | b't' | b'n' | b'x' | b'm' | b'%', ..] => SHORT,
            [b'a' | b'c', b'd' | b'D' | b'r' | b't' | b'i' | b'I' | b's' | b'h', ..] => SHORT,
            [b'a' | b'c', b'N' | b'E' | b'L', ..] => whole.saturating_add(self.mailmap_len()?),
            [b'G', ..] => whole.saturating_add(SIGNATURE),
            [b'd' | b'D', ..] => whole.saturating_add(self.refs_len()?),
            // Git does this once in an archive, and leaves the others as they are.
            [b'(', b'd', b'e', b's', ..] => TAG,
            [b'(', ..] => {
                // What stands between two trailers or refs is given here.
                let given = rest.find_byte(b')').unwrap_or(rest.len()) as u64;
                let values = if rest.starts_with(b"(decorate") {
                    whole.saturating_add(self.refs_len()?)
                } else {
                    whole
                };
                values.saturating_mul(given)
            }
            _ => whole,
        })
    }

    /// The names of the refs at the commit, as `%D` lists them.
    fn refs_len(&mut self) -> Result<u64> {
        if let Some(len) = self.refs {
            return Ok(len);
        }
        let mut len = SHORT;
        let refs = self.repo.references().context("failed to read the refs")?;
        for reference in refs.all().context("failed to read the refs")? {
            // Git passes over a ref it cannot read.
            let Ok(mut reference) = reference else {
                continue;
            };
            let name = reference.name().as_bstr().len() as u64;
            if reference.peel_to_id().is_ok_and(|id| id == self.commit.id) {
                len = len.saturating_add(name).saturating_add(SHORT);
            }
        }
        self.refs = Some(len);
        Ok(len)
    }

    /// The size of the file that gives `%aN` its names.
    fn mailmap_len(&mut self) -> Result<u64> {
        if let Some(len) = self.mailmap {
            return Ok(len);
        }
        // Of the default branch, whatever is archived. None is no error.
        let len = match self.repo.rev_parse_single("HEAD:.mailmap") {
            Ok(id) => id.header().context("failed to read .mailmap")?.size(),
            Err(_) => 0,
        };
        self.mailmap = Some(len);
        Ok(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_walk::{files_of, judge_archive, ArchiveRefusal, ArchiveVerdict, WalkBudget};
    use gix::objs::tree::{Entry, EntryKind};
    use gix::objs::Write as _;
    use std::collections::BTreeMap;

    fn archive_refusal(repo: &gix::Repository, id: ObjectId) -> Result<Option<ArchiveRefusal>> {
        Ok(match judge_archive(repo, id, usize::MAX)? {
            ArchiveVerdict::Refused(refusal) => Some(refusal),
            ArchiveVerdict::AsCommitted | ArchiveVerdict::FilledIn => None,
        })
    }

    /// The directory of `files`.
    fn tree(repo: &gix::Repository, files: &[(&str, &str)]) -> ObjectId {
        let mut entries: Vec<Entry> = Vec::new();
        let mut inside: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
        let entry = |name: &str, kind: EntryKind, oid| Entry {
            mode: kind.into(),
            filename: name.into(),
            oid,
        };
        for (path, content) in files {
            match path.split_once('/') {
                Some((dir, path)) => inside.entry(dir).or_default().push((path, *content)),
                None => {
                    let blob = repo.write_blob(content).unwrap().detach();
                    entries.push(entry(path, EntryKind::Blob, blob));
                }
            }
        }
        for (name, files) in inside {
            entries.push(entry(name, EntryKind::Tree, tree(repo, &files)));
        }
        entries.sort();
        repo.write_object(gix::objs::Tree { entries })
            .unwrap()
            .detach()
    }

    /// A commit of `files`, whose message is `message`.
    fn commit(repo: &gix::Repository, files: &[(&str, &str)], message: &str) -> ObjectId {
        let tree = tree(repo, files);
        let raw = format!(
            "tree {tree}\nauthor A <a@example.invalid> 1 +0000\n\
             committer A <a@example.invalid> 1 +0000\n\n{message}"
        );
        repo.write_buf(gix::objs::Kind::Commit, raw.as_bytes())
            .unwrap()
    }

    fn repository() -> (tempfile::TempDir, gix::Repository) {
        let dir = tempfile::tempdir().unwrap();
        gix::init_bare(dir.path()).unwrap();
        let repo = crate::repository::open(dir.path()).unwrap();
        (dir, repo)
    }

    /// What git made of `file`.
    fn filled_in(repo: &gix::Repository, commit: ObjectId, file: &str) -> String {
        let output = crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(
                &["archive", "--format=tar", &commit.to_string(), file],
                Some(repo.git_dir()),
            )
            .unwrap();
        output.ensure_success().unwrap();
        output.stdout_str()
    }

    /// Every way to mark a file that git goes by, asked of git itself: a mark that
    /// is overlooked here is an archive without a limit.
    #[test]
    fn a_file_is_marked_here_wherever_git_marks_it() {
        let stars = format!("{}v export-subst\n", "*a".repeat(70));
        let long = format!("{}v", "a".repeat(80));
        // The bytes of `$Format:%B$` and two more in UTF-16, read as UTF-8.
        let utf16: Vec<u16> = b"$Format:%B$ "
            .chunks(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let encoded = String::from_utf16(&utf16).unwrap();
        let cases: &[(&str, &str, Option<bool>)] = &[
            ("v export-subst\n", "v", Some(true)),
            ("  *\t-diff export-subst\r\n", "v", Some(true)),
            ("[attr]b a\n[attr]a export-subst\nv b\n", "v", Some(true)),
            ("[attr]a -export-subst\nv a\n", "v", Some(false)),
            // Git goes into a macro that is set, and into no other.
            ("[attr]a -export-subst\nv -a\n", "v", Some(false)),
            ("[attr]a -export-subst\n[attr]b -a\nv b\n", "v", Some(false)),
            ("[attr]a export-subst\nv -a\n", "v", Some(false)),
            ("\"\\166\" export-subst\n", "v", Some(true)),
            ("/d/v export-subst\n", "d/v", Some(true)),
            ("d/** export-subst\n", "d/v", Some(true)),
            ("d export-subst\n", "d/v", Some(false)),
            ("!v export-subst\n", "v", Some(false)),
            ("[!v] export-subst\n", "V", Some(true)),
            // What this one is depends on the version of git.
            ("/d** export-subst\n", "d/v", None),
            ("/**d** export-subst\n", "d/v", Some(false)),
            ("v export-subst=yes\n", "v", Some(false)),
            ("# v export-subst\n", "v", Some(false)),
            (&stars, &long, Some(true)),
        ];
        for (attributes, file, marked) in cases {
            let (_dir, repo) = repository();
            let files = [(".gitattributes", *attributes), (*file, "$Format:%B$")];
            let id = commit(&repo, &files, "<the message>");
            let by_git = filled_in(&repo, id, file).contains("<the message>");
            if let Some(marked) = marked {
                assert_eq!(by_git, *marked, "git on {attributes:?}");
            }
            let many = "$Format:%B$".repeat(80);
            let files = [(".gitattributes", *attributes), (*file, many.as_str())];
            let id = commit(&repo, &files, &"x".repeat(1024 * 1024));
            let expected = by_git.then_some(ArchiveRefusal::TooMuchText);
            assert_eq!(
                archive_refusal(&repo, id).unwrap(),
                expected,
                "{attributes:?}"
            );
        }

        // A file that is given its placeholders by a conversion.
        let (_dir, repo) = repository();
        let attributes = "[attr]wide working-tree-encoding=UTF-16LE\nv export-subst wide\n";
        let files = [(".gitattributes", attributes), ("v", encoded.as_str())];
        let id = commit(&repo, &files, "<the message>");
        assert!(filled_in(&repo, id, "v").contains("<the message>"));
        assert_eq!(
            archive_refusal(&repo, id).unwrap(),
            Some(ArchiveRefusal::TooMuchText)
        );
        // Only the name of an encoding is one.
        for encoding in ["-working-tree-encoding", "working-tree-encoding=set"] {
            let attributes = format!("v export-subst {encoding}\n");
            let files = [
                (".gitattributes", attributes.as_str()),
                ("v", "$Format:%B$"),
            ];
            let id = commit(&repo, &files, "<the message>");
            assert!(filled_in(&repo, id, "v").contains("<the message>"));
            assert_eq!(archive_refusal(&repo, id).unwrap(), None, "{encoding}");
        }
        // The host may mark a file too.
        let many = "$Format:%B$".repeat(80);
        let id = commit(&repo, &[("v", many.as_str())], &"x".repeat(1024 * 1024));
        assert_eq!(
            judge_archive(&repo, id, usize::MAX).unwrap(),
            ArchiveVerdict::AsCommitted
        );
        std::fs::create_dir_all(repo.git_dir().join("info")).unwrap();
        std::fs::write(repo.git_dir().join("info/attributes"), "v export-subst\n").unwrap();
        assert_eq!(
            judge_archive(&repo, id, usize::MAX).unwrap(),
            ArchiveVerdict::Refused(ArchiveRefusal::TooMuchText)
        );
        // For a tree there is no commit to tell of.
        let tree = repo.find_commit(id).unwrap().tree_id().unwrap().detach();
        assert_eq!(archive_refusal(&repo, tree).unwrap(), None);
    }

    /// A placeholder ends at the next `$`, on whatever line that is: one that is
    /// not closed on its own line takes the `$` of the next one with it.
    #[test]
    fn a_format_goes_on_past_the_end_of_its_line() {
        // How often git puts the message into the content.
        let cases = [
            ("$Format:\n$Format:%B$\n", 0),
            ("$Format:x\ny$Format:%B$\n", 0),
            ("$Format:\n$Format:%B$\n$Format:%B$\n", 1),
            ("$Format:%B\n%B$\n", 2),
            ("$Format:\n\n%B$ $Format:%B", 1),
        ];
        let message = "<the message>";
        for (content, times) in cases {
            let (_dir, repo) = repository();
            let marked = (".gitattributes", "v export-subst\n");
            let id = commit(&repo, &[marked, ("v", content)], message);
            let by_git = filled_in(&repo, id, "v").matches(message).count();
            assert_eq!(by_git, times, "git on {content:?}");
            let mut text = ArchiveText::of(&repo, id).unwrap().unwrap();
            let counted = text.text_of(content.as_bytes()).unwrap();
            assert!(counted >= (times * message.len()) as u64, "{content:?}");

            let many = content.repeat(80);
            let id = commit(&repo, &[marked, ("v", &many)], &"x".repeat(1024 * 1024));
            let expected = (times > 0).then_some(ArchiveRefusal::TooMuchText);
            assert_eq!(archive_refusal(&repo, id).unwrap(), expected, "{content:?}");
        }
    }

    /// The same numbers on every run, whatever the machine.
    struct Random(u64);

    impl Random {
        fn below(&mut self, end: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 16) as usize % end
        }

        fn one<'a>(&mut self, of: &[&'a str]) -> &'a str {
            of[self.below(of.len())]
        }

        /// One to `most` of them in a row.
        fn some(&mut self, of: &[&str], most: usize) -> String {
            (0..=self.below(most)).map(|_| self.one(of)).collect()
        }

        fn attributes(&mut self) -> String {
            const PIECES: &[&str] = &[
                "*",
                "**",
                "?",
                "/",
                "v",
                "V",
                "d",
                "e",
                ".",
                "x",
                "[a-z]",
                "[!v]",
                "[^a-z]",
                "[]v]",
                "[a-",
                "[\\v]",
                "[",
                "]",
                "\\",
                "\"",
                "!",
                "#",
                "[[:alpha:]]",
                "\\166",
                "é",
            ];
            // What is about a file that is there more often.
            const USUAL: &[&str] = &[
                "*", "*", "v", "/v", "*.x", "[[]v]", "d/*", "d/**", "**/v", "é", "e/*", "x?y",
                "[!v]*",
            ];
            const NAMES: &[&str] = &["one", "two", "three"];
            const WORDS: &[&str] = &[
                "export-subst",
                "export-subst",
                "-export-subst",
                "!export-subst",
                "export-subst=x",
                "one",
                "-one",
                "!one",
                "two",
                "-two",
                "three",
                "three=x",
                "ident",
                "text",
                "eol=crlf",
                "binary",
            ];
            let mut content = String::new();
            for _ in 0..=self.below(4) {
                content += self.one(&["", "", "", " ", "\t", "\u{feff}"]);
                match self.below(8) {
                    0 | 1 => content += &format!("[attr]{}", self.one(NAMES)),
                    2 => content += self.one(FILES),
                    3..=5 => content += self.one(USUAL),
                    6 => content += &format!("\"{}\"", self.some(PIECES, 3)),
                    _ => content += &self.some(PIECES, 4),
                }
                for _ in 0..=self.below(3) {
                    content += self.one(&[" ", " ", "\t", "  "]);
                    content += self.one(WORDS);
                }
                content += self.one(&["\n", "\n", "\n", "\r\n", " \n", ""]);
            }
            content
        }

        fn content(&mut self) -> String {
            const PIECES: &[&str] = &[
                "$Format:",
                "$Format:",
                "$Format:\n",
                "$Format:x\n",
                "$Format:%s\n",
                "$Format:%B$",
                "$Format:%s$",
                "$Format:%+B%n%s$",
                "$Format:%w(0,2000,2000)%B$",
                "Format:",
                "$",
                "$",
                "\n",
                "\r\n",
                "%B",
                "%b",
                "%+s",
                "%%",
                "%",
                "%n",
                "%w(0,2000,2000)",
                "%<(3000)",
                "%>>(9,trunc)",
                "%(trailers)",
                "%H",
                "$Id$",
                "$Id: x$",
                "$Id:",
                " ",
                "\0",
            ];
            self.some(PIECES, 12)
        }
    }

    const FILES: &[&str] = &["v", "V.x", "[v]", "d/v", "d/x y", "d/e/v", "d/e/é"];

    /// The files of an archive, as git writes them.
    fn archived(repo: &gix::Repository, commit: ObjectId) -> Option<HashMap<String, Vec<u8>>> {
        let output = crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(
                &["archive", "--format=tar", &commit.to_string()],
                Some(repo.git_dir()),
            )
            .unwrap();
        // Git falls over a few of these, and makes no archive then.
        if !output.success() {
            return None;
        }
        let text = |field: &[u8]| {
            let end = field.find_byte(0).unwrap_or(field.len());
            String::from_utf8(field[..end].to_vec()).unwrap()
        };
        let mut files = HashMap::new();
        let mut rest = output.stdout.as_slice();
        while rest.len() >= 512 && rest[0] != 0 {
            let (header, after) = rest.split_at(512);
            let size = usize::from_str_radix(text(&header[124..136]).trim(), 8).unwrap();
            if header[156] == b'0' {
                files.insert(text(&header[..100]), after[..size].to_vec());
            }
            rest = &after[size.next_multiple_of(512)..];
        }
        Some(files)
    }

    /// What is counted for the file at `path` of `commit` alone. `None` is more
    /// than an archive may have.
    fn counted(
        repo: &gix::Repository,
        commit: ObjectId,
        files: &Files,
        marked: &[Marked],
        path: &str,
    ) -> Option<u64> {
        let mut text = ArchiveText::of(repo, commit).unwrap().unwrap();
        let mut paths = files.paths.split(|byte| *byte == 0);
        let at = paths.position(|each| each == path.as_bytes()).unwrap();
        for marked in marked.iter().filter(|marked| marked.at == at) {
            text.count(files, marked).unwrap();
        }
        text.left.map(|left| MAX_TEXT - left)
    }

    /// Attributes and contents put together at random, and filled in by git itself:
    /// it never makes more text of a file than is counted for it.
    #[test]
    fn git_makes_no_more_text_than_is_counted() {
        const VARIANTS: usize = 400;
        let (_dir, repo) = repository();
        // Nothing else has an `M` in it.
        let message = format!("{}\n\n{}", "M".repeat(1_000), "M\n".repeat(20));
        let mut random = Random(0x74f1_177f_d892);
        let mut filled = 0;
        for _ in 0..VARIANTS {
            let attributes = [(); 3].map(|()| random.attributes());
            let contents = [(); FILES.len()].map(|()| random.content());
            let mut files: Vec<_> = FILES
                .iter()
                .zip(&contents)
                .map(|(path, content)| (*path, content.as_str()))
                .collect();
            files.push((".gitattributes", &attributes[0]));
            for (path, content) in [
                ("d/.gitattributes", &attributes[1]),
                ("d/e/.gitattributes", &attributes[2]),
            ] {
                if random.below(2) == 0 {
                    files.push((path, content));
                }
            }
            let id = commit(&repo, &files, &message);
            let Some(archived) = archived(&repo, id) else {
                continue;
            };
            let tree = repo.find_commit(id).unwrap().tree_id().unwrap().detach();
            let all = files_of(&repo, tree, WalkBudget::new(100))
                .unwrap()
                .unwrap();
            let until = Instant::now() + std::time::Duration::from_secs(30);
            let marked = marked(&repo, id, &all, until).unwrap();
            for (path, content) in &files[..FILES.len()] {
                let made = &archived[*path];
                let of_message = made.iter().filter(|byte| **byte == b'M').count() as u64;
                filled += usize::from(of_message > 0);
                let Some(counted) = counted(&repo, id, &all, &marked, path) else {
                    continue;
                };
                // `$Id$` becomes twelve times as long, and is no placeholder.
                let grown = made.len().saturating_sub(content.len() * 16) as u64;
                assert!(
                    of_message.max(grown) <= counted,
                    "{path}: {of_message} of the message, {grown} more, {counted} counted: {files:?}"
                );
            }
        }
        assert!(filled > VARIANTS / 10, "git filled in {filled} files");
    }

    /// The estimate against what git writes.
    #[test]
    fn no_format_makes_more_text_than_is_counted() {
        let (_dir, repo) = repository();
        let mailmap = format!("{} <a@example.invalid>\n", "Long ".repeat(200));
        let formats = [
            "%H %h %T %t %P %p%n%x41%%%m",
            "%an <%ae> %al %ad %aD %ar %at %ai %aI %as %cn %cd %cs",
            "%aN %aN %cN %aE %cL",
            "%s%n%f%n%b%+B%-B% B%N",
            "%d %D %D",
            "%w(1,300,300)%B",
            "%<(500)%s%>(500)%h%>>(70)%an",
            "%(trailers)%(trailers:key=A,separator=------------------------------)",
            "%(describe:tags=true) %(describe) %(describe)",
        ];
        let message = format!(
            "subject\n\n{}\n{}",
            "word \n".repeat(300),
            "A: b\n".repeat(300)
        );
        for format in formats {
            let content = format!("$Format:{format}$");
            let files = [
                (".gitattributes", "v export-subst\n"),
                (".mailmap", mailmap.as_str()),
                ("v", content.as_str()),
            ];
            let id = commit(&repo, &files, &message);
            for name in ["heads/main", "heads/another/branch", "tags/one"] {
                let args = ["update-ref", &format!("refs/{name}"), &id.to_string()];
                let git = crate::cli_gateway::global_gateway().as_ref().unwrap();
                git.run_or_bail(&args, Some(repo.git_dir())).unwrap();
            }
            let tar = filled_in(&repo, id, "v");
            let made = tar[1024 + 512..].trim_end_matches('\0').len() as u64;
            let mut text = ArchiveText::of(&repo, id).unwrap().unwrap();
            let counted = text.text_of(content.as_bytes()).unwrap();
            assert!(made <= counted, "{format}: {made} bytes, {counted} counted");
            assert!(made > 20, "{format}: {made} bytes");
            assert!(counted < MAX_TEXT, "{format}: {counted} counted");
        }
    }
}
