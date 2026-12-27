//! What the tool cache of a new ref begins with: a copy of the tools of the
//! default branch.
//!
//! A tool is what the `setup-*` actions keep: `<tool>/<version>/<arch>`, with a
//! file `<arch>.complete` beside it once it is whole. Nothing else is copied.
//!
//! The jobs of the default branch may be at work meanwhile, and a tool changes
//! after it is whole too: `pip install` writes into Python itself. So a tool is
//! copied only if nothing in it has changed since the first of those jobs began,
//! which the time says that the system notes for every change and nobody sets.
//!
//! A job on the host finds its cache under a path of the ref, and an installer
//! writes that path into what it installs, as `pip` does into its scripts. The
//! part of the path that tells the refs apart is as long for all of them, so in
//! the copy it is put in place of the other. Otherwise a script of the new ref
//! would run, and write to, what is the default branch's.
//!
//! What is copied was written by jobs, and those may write to it still. So it is
//! read from open directory to open directory, through no link
//! ([`crate::job_directory`]).

use std::ffi::{OsStr, OsString};
use std::fs::{File, Permissions};
use std::io::{self, Seek as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{FileExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use aho_corasick::AhoCorasick;
use rustix::fs::{FileType, Stat};

use crate::job_directory::unix::{too_deep, Directory, MOST_LEVELS};

const COMPLETE: &str = ".complete";

/// The most a ref begins with. The tools that were installed last come first.
pub(super) const MOST_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// What a name costs at least, for tools of very many small files.
const NAME_BYTES: u64 = 4096;

/// A moment, by the clock of the file system.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Moment(i64, i64);

impl Moment {
    /// When `file` last changed in any way.
    pub(super) fn of(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        Ok(Self(metadata.ctime(), metadata.ctime_nsec()))
    }

    fn of_stat(stat: &Stat) -> Self {
        // How wide these are depends on the system.
        #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
        Self(stat.st_ctime as i64, stat.st_ctime_nsec as i64)
    }
}

/// What became of the tools there were.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Copied {
    pub(super) tools: usize,
    /// Changed lately, unreadable, or more than may be copied.
    pub(super) left_out: usize,
}

/// Copy the tools in `from` to `to`, which is made, as far as nothing in them has
/// changed after `settled` and all of them come to `most` bytes. `names` are what
/// tells the path of the one from that of the other. An error is one of `to`: then
/// no tool may be copied at all.
pub(super) fn copy_tools(
    from: &Path,
    to: &Path,
    settled: Moment,
    names: (&str, &str),
    most: u64,
) -> io::Result<Copied> {
    assert_eq!(names.0.len(), names.1.len(), "a path keeps its length");
    std::fs::create_dir(to)?;
    let mut copy = Copy {
        settled,
        finder: AhoCorasick::new([names.0]).map_err(io::Error::other)?,
        own: names.1.as_bytes(),
        left: most,
    };
    let mut copied = Copied::default();
    for tool in tools_in(&Directory::open(from)?)? {
        let place = to.join(&tool.name).join(&tool.version);
        std::fs::create_dir_all(&place)?;
        let whole = place.join(&tool.arch);
        match copy.tool(&tool, &whole) {
            Ok(()) => {
                File::create_new(place.join(&tool.mark))?;
                copied.tools += 1;
            }
            Err(error) if is_full(&error) => return Err(error),
            Err(error) => {
                tracing::debug!(tool = %whole.display(), %error, "a tool is not copied to a new ref");
                crate::job_directory::remove(&whole)?;
                copied.left_out += 1;
            }
        }
    }
    Ok(copied)
}

/// Whether there is no room for the next tool either.
fn is_full(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

/// A tool that is marked as whole.
struct Tool {
    name: OsString,
    version: OsString,
    arch: OsString,
    mark: OsString,
    marked: Moment,
    directory: Directory,
}

/// The tools in `root`, the one that was installed last first.
fn tools_in(root: &Directory) -> io::Result<Vec<Tool>> {
    let mut tools = Vec::new();
    for name in root.names()? {
        let Ok(versions) = root.directory(&name) else {
            continue;
        };
        for version in versions.names()? {
            let Ok(place) = versions.directory(&version) else {
                continue;
            };
            for mark in place.names()? {
                let Some(arch) = mark.as_bytes().strip_suffix(COMPLETE.as_bytes()) else {
                    continue;
                };
                let arch = OsStr::from_bytes(arch).to_os_string();
                let (Ok(stat), Ok(directory)) = (place.stat(&mark), place.directory(&arch)) else {
                    continue;
                };
                if kind(&stat) != FileType::RegularFile {
                    continue;
                }
                tools.push(Tool {
                    name: name.clone(),
                    version: version.clone(),
                    arch,
                    mark,
                    marked: Moment::of_stat(&stat),
                    directory,
                });
            }
        }
    }
    tools.sort_by_key(|tool| std::cmp::Reverse(tool.marked));
    Ok(tools)
}

fn kind(stat: &Stat) -> FileType {
    FileType::from_raw_mode(stat.st_mode)
}

struct Copy<'a> {
    settled: Moment,
    finder: AhoCorasick,
    own: &'a [u8],
    left: u64,
}

impl Copy<'_> {
    fn tool(&mut self, tool: &Tool, to: &Path) -> io::Result<()> {
        self.is_settled(tool.marked)?;
        let before = self.left;
        let copied = self.directory(&tool.directory, to, 0);
        if copied.is_err() {
            // It is deleted again.
            self.left = before;
        }
        copied
    }

    fn is_settled(&self, changed: Moment) -> io::Result<()> {
        if changed <= self.settled {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            "it has changed since a job that is at work began",
        ))
    }

    fn take(&mut self, bytes: u64) -> io::Result<()> {
        self.left = self
            .left
            .checked_sub(bytes.max(NAME_BYTES))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    "the tools of the default branch are more than a new ref begins with",
                )
            })?;
        Ok(())
    }

    fn directory(&mut self, from: &Directory, to: &Path, level: usize) -> io::Result<()> {
        if level == MOST_LEVELS {
            return Err(too_deep());
        }
        self.take(0)?;
        std::fs::create_dir(to)?;
        for name in from.names()? {
            let to = to.join(&name);
            match kind(&from.stat(&name)?) {
                FileType::Directory => self.directory(&from.directory(&name)?, &to, level + 1)?,
                FileType::Symlink => {
                    self.take(0)?;
                    std::os::unix::fs::symlink(self.link(from.link(&name)?), to)?;
                }
                _ => {
                    let file = from.file(&name)?.ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "it holds no regular file")
                    })?;
                    self.file(file, &to)?;
                }
            }
        }
        // Asked once all of it is copied: what was put there, taken away or
        // exchanged until now has changed the directory.
        let metadata = from.metadata()?;
        self.is_settled(Moment(metadata.ctime(), metadata.ctime_nsec()))?;
        std::fs::set_permissions(to, mode_of(&metadata))
    }

    fn link(&self, target: PathBuf) -> PathBuf {
        let mut target = target.into_os_string().into_vec();
        let places: Vec<usize> = self
            .finder
            .find_iter(&target)
            .map(|at| at.start())
            .collect();
        for place in places {
            target[place..place + self.own.len()].copy_from_slice(self.own);
        }
        OsString::from_vec(target).into()
    }

    fn file(&mut self, mut from: File, to: &Path) -> io::Result<()> {
        let metadata = from.metadata()?;
        self.take(metadata.len())?;
        let mut places = Vec::new();
        for found in self.finder.stream_find_iter(&from) {
            places.push(found?.start() as u64);
        }
        from.rewind()?;
        let mut copy = File::create_new(to)?;
        // The system shares the blocks of the two where the file system can.
        let length = io::copy(&mut io::Read::take(&from, metadata.len()), &mut copy)?;
        self.is_settled(Moment::of(&from)?)?;
        if length != metadata.len() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        for place in places {
            copy.write_all_at(self.own, place)?;
        }
        // Python compares this time with the one in what it has compiled.
        copy.set_modified(metadata.modified()?)?;
        copy.set_permissions(mode_of(&metadata))
    }
}

fn mode_of(metadata: &std::fs::Metadata) -> Permissions {
    Permissions::from_mode(metadata.mode() & 0o777)
}
