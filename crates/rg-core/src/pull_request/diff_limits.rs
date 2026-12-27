//! How much of a diff one answer carries, and the reader that keeps to it.
//!
//! A diff is as large as whoever pushed the commit made it, and a public
//! repository shows it to anybody. So the limits are on what is read and built,
//! not on the finished answer: file contents past them are not loaded, and the
//! output of git is dropped as it arrives (card_9eb4da06959c). What was left out
//! is said in the answer, by file and as a whole. There is no partial patch.

use std::collections::HashMap;
use std::io::Write;
use std::ops::ControlFlow;

use super::service::{parse_diff_lines, split_unified_diff, DiffStats, FileDiff};

/// Why something is missing from a diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffTruncation {
    /// More files changed than are listed.
    TooManyFiles,
    /// The answer was full before this file.
    DiffTooLarge,
    /// The file or its patch is too large by itself.
    FileTooLarge,
}

/// Whether a diff is all there is to show.
#[derive(Clone, Debug, serde::Serialize)]
pub struct DiffCompleteness {
    /// Something was left out: files, or the patch of a listed one.
    pub truncated: bool,
    /// The most far-reaching reason. Each file has its own in `patch_omitted`.
    pub truncation_reason: Option<DiffTruncation>,
    /// Whether every changed file is listed. `stats.files_changed` counts them
    /// all either way, unless `stats.at_least` says that there are more.
    pub files_complete: bool,
}

impl DiffCompleteness {
    pub(super) fn of(files: &[FileDiff], stats: &DiffStats) -> Self {
        let files_complete = lists_all(files, stats);
        let left_out = |reason| files.iter().any(|file| file.patch_omitted == Some(reason));
        let truncation_reason = if !files_complete {
            Some(DiffTruncation::TooManyFiles)
        } else if left_out(DiffTruncation::DiffTooLarge) {
            Some(DiffTruncation::DiffTooLarge)
        } else if left_out(DiffTruncation::FileTooLarge) {
            Some(DiffTruncation::FileTooLarge)
        } else {
            None
        };
        Self {
            truncated: truncation_reason.is_some(),
            truncation_reason,
            files_complete,
        }
    }
}

fn lists_all(files: &[FileDiff], stats: &DiffStats) -> bool {
    !stats.at_least && files.len() as i64 == stats.files_changed
}

/// The limits of one answer.
#[derive(Clone, Copy, Debug)]
pub(super) struct DiffLimits {
    /// Files listed, the first ones by path.
    pub(super) files: usize,
    /// Size of a file that is still read.
    pub(super) blob_bytes: u64,
    /// Sizes of all files that are read, both sides together.
    pub(super) read_bytes: u64,
    /// Patch of one file.
    pub(super) file_patch_bytes: usize,
    /// All patches together.
    pub(super) patch_bytes: usize,
    /// What git may print until the reading stops, shown or not.
    pub(super) printed_bytes: usize,
    /// The file list as JSON. A line of a patch takes some seventy bytes more
    /// there than in the patch.
    pub(super) json_bytes: usize,
}

const MIB: usize = 1024 * 1024;

/// What a pull request, a comparison and a commit answer with. The JSON is one of
/// 8 MiB with room left for the fields around the files.
pub(super) const DIFF_LIMITS: DiffLimits = DiffLimits {
    files: 1000,
    blob_bytes: 8 * MIB as u64,
    read_bytes: 128 * MIB as u64,
    file_patch_bytes: MIB / 4,
    patch_bytes: 2 * MIB,
    printed_bytes: 128 * MIB,
    json_bytes: 8 * MIB - MIB / 16,
};

/// The length of `value` as JSON, without building it.
pub(super) fn json_len<T: serde::Serialize + ?Sized>(value: &T) -> serde_json::Result<usize> {
    struct Count(usize);
    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value)?;
    Ok(count.0)
}

/// What starts the patch of a file. A line of a file never does: it has one of
/// ` `, `+` and `-` in front.
const FILE_HEADER: &[u8] = b"diff --git ";

/// How many bytes of paths are handed to git as arguments.
const LEFT_OUT_ARGUMENT_BYTES: usize = 64 * 1024;

/// Joins what `git diff` prints to the listed files while it prints it. Holds at
/// most one patch besides those it has accepted.
pub(super) struct PatchReader {
    limits: DiffLimits,
    files: Vec<FileDiff>,
    by_path: HashMap<String, usize>,
    files_complete: bool,
    /// Listed files whose patch is still to come.
    awaited: usize,
    /// Nothing past the awaited files is of interest.
    ends_with_awaited: bool,

    /// The start of a line that is too short yet to tell what it is.
    line_start: Vec<u8>,
    in_line: bool,
    entry: Vec<u8>,
    entry_is_too_long: bool,

    entries: usize,
    patched_without_entry: Vec<String>,
    /// The answer is full: what has no patch by now gets none.
    full: bool,
    stopped: bool,
}

impl PatchReader {
    pub(super) fn new(files: Vec<FileDiff>, stats: &DiffStats, limits: DiffLimits) -> Self {
        let files_complete = lists_all(&files, stats);
        let mut limits = limits;
        for file in &files {
            limits.json_bytes = limits
                .json_bytes
                .saturating_sub(json_len(file).unwrap_or(limits.json_bytes) + 1);
        }
        let by_path: HashMap<String, usize> = files
            .iter()
            .enumerate()
            .map(|(index, file)| (file.path.clone(), index))
            .collect();
        let awaited = by_path
            .values()
            .filter(|&&index| files[index].patch_omitted.is_none())
            .count();
        let ends_with_awaited = !files_complete
            || files
                .iter()
                .any(|file| file.patch_omitted == Some(DiffTruncation::DiffTooLarge));
        Self {
            limits,
            files,
            by_path,
            files_complete,
            awaited,
            ends_with_awaited,
            line_start: Vec::new(),
            in_line: false,
            entry: Vec::new(),
            entry_is_too_long: false,
            entries: 0,
            patched_without_entry: Vec::new(),
            full: false,
            stopped: false,
        }
    }

    /// Pathspecs that keep git from reading the files known to be too large. One
    /// that has to stay for the sake of another file is read over instead.
    pub(super) fn left_out(&self) -> Vec<String> {
        let mut bytes = 0;
        self.files
            .iter()
            .filter(|file| file.patch_omitted == Some(DiffTruncation::FileTooLarge))
            // A file that became a directory: the pathspec is good for both.
            .filter(|file| {
                let below = format!("{}/", file.path);
                !self
                    .files
                    .iter()
                    .any(|other| other.path.starts_with(&below))
            })
            .map(|file| format!(":(exclude,literal){}", file.path))
            .take_while(|pathspec| {
                bytes += pathspec.len();
                bytes <= LEFT_OUT_ARGUMENT_BYTES
            })
            .collect()
    }

    /// Take the next bytes of git's output. `Break` means that no more are needed.
    pub(super) fn read(&mut self, output: &[u8]) -> ControlFlow<()> {
        if self.stopped || (self.awaited == 0 && self.ends_with_awaited) {
            self.stopped = true;
            return ControlFlow::Break(());
        }
        let flow = self.read_lines(output);
        self.stopped = flow.is_break();
        flow
    }

    fn read_lines(&mut self, output: &[u8]) -> ControlFlow<()> {
        match self.limits.printed_bytes.checked_sub(output.len()) {
            Some(left) => self.limits.printed_bytes = left,
            None => {
                self.full = true;
                return ControlFlow::Break(());
            }
        }
        for part in output.split_inclusive(|&byte| byte == b'\n') {
            let ends = part.ends_with(b"\n");
            if self.in_line {
                self.keep(part);
            } else {
                self.line_start.extend_from_slice(part);
                if !ends && self.line_start.len() < FILE_HEADER.len() {
                    continue;
                }
                let line = std::mem::take(&mut self.line_start);
                if line.starts_with(FILE_HEADER) {
                    self.end_entry()?;
                }
                self.keep(&line);
            }
            self.in_line = !ends;
        }
        ControlFlow::Continue(())
    }

    fn keep(&mut self, bytes: &[u8]) {
        // The beginning of a patch that is too long still says whose it is.
        let room = self.limits.file_patch_bytes - self.entry.len();
        self.entry_is_too_long |= bytes.len() > room;
        self.entry
            .extend_from_slice(&bytes[..bytes.len().min(room)]);
    }

    fn end_entry(&mut self) -> ControlFlow<()> {
        let entry = std::mem::take(&mut self.entry);
        let too_long = std::mem::take(&mut self.entry_is_too_long);
        if entry.is_empty() {
            return ControlFlow::Continue(());
        }
        self.entries += 1;
        let entry = String::from_utf8_lossy(&entry);
        let Some((path, patch)) = split_unified_diff(&entry).into_iter().next() else {
            return ControlFlow::Continue(());
        };
        let Some(&index) = self.by_path.get(&path) else {
            if self.files_complete {
                self.patched_without_entry.push(path);
            }
            return ControlFlow::Continue(());
        };
        let file = &mut self.files[index];
        if file.patch.is_some() || file.patch_omitted.is_some() {
            return ControlFlow::Continue(());
        }

        // Bytes that are no UTF-8 take more room as text, so it is measured again.
        if too_long || patch.len() > self.limits.file_patch_bytes {
            file.patch_omitted = Some(DiffTruncation::FileTooLarge);
        } else {
            let lines = parse_diff_lines(&patch);
            let json = json_len(&(&patch, &lines)).unwrap_or(usize::MAX);
            if patch.len() > self.limits.patch_bytes || json > self.limits.json_bytes {
                self.full = true;
                return ControlFlow::Break(());
            }
            self.limits.patch_bytes -= patch.len();
            self.limits.json_bytes -= json;
            file.lines = lines;
            file.patch = Some(patch);
        }
        self.awaited -= 1;
        if self.awaited == 0 && self.ends_with_awaited {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    /// The files with the patches that were read. Call it when git has ended.
    ///
    /// The join of the two halves is by path, and a key that does not match looks
    /// like a file that has nothing to show: both leave `patch: None`. That
    /// near-miss has produced two different defects already, a path spelled
    /// differently (card_c9ecf8644e12) and another rename model
    /// (card_283b386e7091), and both were found by hand. So a mismatch is said out
    /// loud, in both directions. A caller cannot see the second one at all: a
    /// patched entry on nobody's list is not in the answer.
    ///
    /// This is a detector and not a gate: the answer still goes out.
    pub(super) fn finish(mut self) -> Vec<FileDiff> {
        if !self.stopped {
            let line = std::mem::take(&mut self.line_start);
            self.keep(&line);
            // Nothing is read after the last entry, so there is nothing to stop.
            let _stop = self.end_entry();
        }
        let mut listed_without_patch = Vec::new();
        for file in &mut self.files {
            if file.patch.is_none() && file.patch_omitted.is_none() {
                if self.full {
                    file.patch_omitted = Some(DiffTruncation::DiffTooLarge);
                } else {
                    listed_without_patch.push(file.path.clone());
                }
            }
        }
        if !listed_without_patch.is_empty() || !self.patched_without_entry.is_empty() {
            listed_without_patch.sort_unstable();
            self.patched_without_entry.sort_unstable();
            tracing::warn!(
                listed_files = self.files.len(),
                patch_entries = self.entries,
                listed_without_patch = ?listed_without_patch,
                patched_without_entry = ?self.patched_without_entry,
                "the two halves of the pull request diff do not name the same files; \
                 the answer they build together contradicts itself"
            );
        }
        self.files
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOMY: DiffLimits = DiffLimits {
        files: 10,
        blob_bytes: 1000,
        read_bytes: 10_000,
        file_patch_bytes: 400,
        patch_bytes: 10_000,
        printed_bytes: 100_000,
        json_bytes: 100_000,
    };

    fn listed(path: &str) -> FileDiff {
        FileDiff {
            path: path.to_string(),
            status: "added".to_string(),
            additions: 1,
            deletions: 0,
            patch: None,
            patch_omitted: None,
            lines: Vec::new(),
        }
    }

    fn stats(files_changed: i64) -> DiffStats {
        DiffStats {
            total_additions: 0,
            total_deletions: 0,
            files_changed,
            at_least: false,
            attributes_ignored: false,
        }
    }

    fn patch(path: &str, content: &str) -> String {
        format!(
            "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n\
             @@ -0,0 +1 @@\n+{content}\n"
        )
    }

    /// Read `output` in pieces of `piece` bytes.
    fn read(
        files: &[&str],
        changed: i64,
        limits: DiffLimits,
        output: &str,
        piece: usize,
    ) -> Vec<FileDiff> {
        let files = files.iter().map(|path| listed(path)).collect();
        let mut reader = PatchReader::new(files, &stats(changed), limits);
        for bytes in output.as_bytes().chunks(piece) {
            if reader.read(bytes).is_break() {
                break;
            }
        }
        reader.finish()
    }

    fn reasons(files: &[FileDiff]) -> Vec<Option<DiffTruncation>> {
        for file in files {
            assert_eq!(file.patch.is_none(), file.patch_omitted.is_some());
            assert_eq!(file.lines.is_empty(), file.patch_omitted.is_some());
        }
        files.iter().map(|file| file.patch_omitted).collect()
    }

    #[test]
    fn a_patch_is_the_same_however_it_arrives() {
        let (a, b) = (
            patch("a.txt", "diff --git a/b.txt b/b.txt"),
            patch("b.txt", "two"),
        );
        let output = format!("{a}{b}");
        for piece in [1, 7, 11, 12, 64, output.len()] {
            let files = read(&["a.txt", "b.txt"], 2, ROOMY, &output, piece);
            assert_eq!(files[0].patch.as_deref(), Some(a.as_str()), "{piece}");
            assert_eq!(files[1].patch.as_deref(), Some(b.as_str()), "{piece}");
            assert_eq!(files[1].lines, parse_diff_lines(&b), "{piece}");
            let whole = DiffCompleteness::of(&files, &stats(2));
            assert!(!whole.truncated && whole.files_complete, "{whole:?}");
            assert_eq!(whole.truncation_reason, None);
        }
    }

    #[test]
    fn a_long_patch_is_left_out_and_the_next_one_is_not() {
        let output = [
            patch("a.txt", "one"),
            patch("b.txt", &"x".repeat(5000)),
            patch("c.txt", "three"),
        ]
        .concat();
        for piece in [1, 100, output.len()] {
            let files = read(&["a.txt", "b.txt", "c.txt"], 3, ROOMY, &output, piece);
            assert_eq!(
                reasons(&files),
                [None, Some(DiffTruncation::FileTooLarge), None],
                "{piece}"
            );
        }
        let files = read(&["a.txt", "b.txt", "c.txt"], 3, ROOMY, &output, 100);
        let whole = DiffCompleteness::of(&files, &stats(3));
        assert!(whole.truncated && whole.files_complete);
        assert_eq!(whole.truncation_reason, Some(DiffTruncation::FileTooLarge));
    }

    /// Whichever of the three runs out, the files read before have their patch and
    /// the others say why they have none.
    #[test]
    fn a_full_answer_takes_no_more_patches() {
        let one = patch("a.txt", "one");
        let output = [one.clone(), patch("b.txt", "two"), patch("c.txt", "three")].concat();
        let json = json_len(&(&one, parse_diff_lines(&one))).unwrap()
            + 3 * (json_len(&listed("a.txt")).unwrap() + 1);
        for limits in [
            DiffLimits {
                patch_bytes: one.len() + 5,
                ..ROOMY
            },
            DiffLimits {
                json_bytes: json + 5,
                ..ROOMY
            },
            DiffLimits {
                printed_bytes: one.len() + 60,
                ..ROOMY
            },
        ] {
            let files = read(&["a.txt", "b.txt", "c.txt"], 3, limits, &output, 10);
            assert_eq!(
                reasons(&files),
                [
                    None,
                    Some(DiffTruncation::DiffTooLarge),
                    Some(DiffTruncation::DiffTooLarge)
                ],
                "{limits:?}"
            );
            let whole = DiffCompleteness::of(&files, &stats(3));
            assert_eq!(whole.truncation_reason, Some(DiffTruncation::DiffTooLarge));
        }
    }

    #[test]
    fn reading_ends_with_the_last_listed_file() {
        let files = vec![listed("a.txt")];
        let mut reader = PatchReader::new(files, &stats(2), ROOMY);
        assert!(reader.read(patch("a.txt", "one").as_bytes()).is_continue());
        assert!(reader.read(patch("b.txt", "two").as_bytes()).is_break());
        let files = reader.finish();
        assert_eq!(reasons(&files), [None]);
        let whole = DiffCompleteness::of(&files, &stats(2));
        assert!(whole.truncated && !whole.files_complete);
        assert_eq!(whole.truncation_reason, Some(DiffTruncation::TooManyFiles));
    }

    #[test]
    fn git_is_told_to_pass_over_the_files_that_are_too_large() {
        let mut files = vec![
            listed("a [1].bin"),
            listed("dir"),
            listed("dir/x"),
            listed("z"),
        ];
        for file in &mut files[..2] {
            file.patch_omitted = Some(DiffTruncation::FileTooLarge);
        }
        let reader = PatchReader::new(files, &stats(4), ROOMY);
        assert_eq!(reader.left_out(), [":(exclude,literal)a [1].bin"]);
    }

    #[test]
    fn json_is_measured_as_it_is_written() {
        let value = serde_json::json!({"path": "ы\"\u{1}", "n": [1, 2, null]});
        assert_eq!(json_len(&value).unwrap(), value.to_string().len());
    }
}
