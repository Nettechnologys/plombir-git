//! The one way a CI job's workspace becomes an archive, and an archive becomes
//! a workspace.
//!
//! A CI workspace is written by whoever can push: the checked-out tree carries
//! committed symlinks, and a containerised job can create more at run time.
//! The process that packs the declared artifact and cache paths is not inside
//! that container, though — it is the server (embedded runner) or the runner
//! host, and it can read far more than the job could. `tar::Builder` follows
//! symlinks by default, so a committed `leak -> /srv/plombir-git/<repo>.git`
//! or `leak -> ../../../plombir-git.db` declared as an artifact used to be
//! packed *as the target's bytes* into a downloadable archive.
//!
//! [`WorkspaceArchive`] closes that by construction rather than by a flag each
//! packer has to remember:
//!
//! - the builder never follows a link; a symlink met while walking a declared
//!   directory is stored as a symlink entry, never as what it points at;
//! - a declared path is resolved with every symlink in it, and refused when the
//!   resolution leaves the workspace — `out -> /etc` declared as `out` or as
//!   `out/passwd` is an error naming the path, not an archive of `/etc`;
//! - what was resolved is what is packed: the walk goes from open directory to
//!   open directory ([`crate::job_directory`]), so it does not matter what a
//!   name in the workspace stands for a moment later. A cache is packed and
//!   restored between two steps, with whatever the job left running beside;
//! - a file with several names is packed once, and is a link under the others:
//!   the store of a package manager is made of such files, and a few bytes on
//!   the disk of the job would be any number of them in an archive.
//!
//! [`unpack_into`] is the restore half, the one call every restore in both
//! runners goes through. The archive is unpacked beside the workspace, where no
//! job writes, and laid over it from there. `tar::Entry::unpack_in` refuses
//! entries that escape the destination (`..` components, writes through a
//! symlink unpacked earlier), a hard link is made only to a file that the same
//! archive has put there ([`unpacked_file`]), and the second half follows only the
//! links that stay in the workspace.

use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashSet};
use std::hash::BuildHasher as _;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use crate::job_directory::unix as held;
#[cfg(unix)]
use crate::kept_paths::Place;
use crate::kept_paths::Selection;
use crate::packing::{Stop, Stoppable};

/// What of the declared paths is in an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// Nothing is at any of them.
    Nothing,
    /// Directories, and no file in them.
    NoFile,
    /// Existing files or directories matched, but all were hidden (starting
    /// with `.`) and skipped because `include-hidden-files` is `false`.
    SkippedHidden,
    Files,
}

impl Kept {
    /// Why an archive of `paths` is no artifact, if it is none: whoever unpacks one
    /// with nothing in it would be the first to learn that the build made no such
    /// file.
    pub fn is_no_artifact(self, paths: &[String]) -> Option<String> {
        let paths = paths.join(", ");
        match self {
            Self::Nothing => Some(format!(
                "none of the declared artifact paths exist in the workspace: {paths}"
            )),
            Self::NoFile => Some(format!(
                "there is no file in the declared artifact paths: {paths}"
            )),
            Self::SkippedHidden => Some(format!(
                "only hidden files or directories matched the declared artifact paths \
                 (set `include-hidden-files: true` to include them): {paths}"
            )),
            Self::Files => None,
        }
    }

    /// Why an archive of `paths` is no cache, if it is none: the next job would be
    /// told that its cache was there, and leave out what makes the files. A directory
    /// that is empty is one, as for `actions/cache`.
    pub fn is_no_cache(self, paths: &[String]) -> Option<String> {
        let paths = paths.join(", ");
        (self == Self::Nothing).then(|| format!("there is nothing at its paths: {paths}"))
    }
}

/// Shared by the cache workers of one job. A warning belongs to the job log,
/// even if multiple archives skip the directory or packing later fails.
#[derive(Clone, Default)]
pub struct CacheNotice(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl CacheNotice {
    fn skipped_git(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn warning(&self) -> Option<&'static str> {
        self.0.load(std::sync::atomic::Ordering::Relaxed).then_some(
            "WARNING: CI cache excludes the workspace .git directory on save and restore.",
        )
    }
}

/// A `tar` writer whose entries can only come from inside one workspace.
pub struct WorkspaceArchive<W: Write> {
    cache: Option<CacheNotice>,
    builder: tar::Builder<Stoppable<W>>,
    /// The workspace with every symlink resolved — the prefix a declared
    /// path's own resolution has to stay under.
    workspace: PathBuf,
    #[cfg(unix)]
    root: held::Directory,
    /// The files in the archive that have several names, by device and inode: the
    /// name that has the contents, and all the names they have in it.
    #[cfg(unix)]
    linked: std::collections::HashMap<(u64, u64), (PathBuf, std::collections::HashSet<PathBuf>)>,
    /// The symlinks in the archive. No link is made to a file through one of them.
    #[cfg(unix)]
    symlinks: std::collections::HashSet<PathBuf>,
    /// The paths that are declared as such, and whether each is in the archive. One in
    /// another is added with it or by itself, whichever comes first.
    #[cfg(unix)]
    declared: std::collections::HashMap<PathBuf, bool>,
    include_hidden: bool,
    has_files: bool,
    skipped_hidden: bool,
    #[cfg(unix)]
    warned_fifo: bool,
}

impl<W: Write> WorkspaceArchive<W> {
    /// Start an archive of paths inside `workspace`, written to `writer`.
    pub fn new(workspace: &Path, writer: W) -> io::Result<Self> {
        let resolved = |error: io::Error| {
            io::Error::new(
                error.kind(),
                format!(
                    "failed to resolve the CI workspace `{}`: {error}",
                    workspace.display()
                ),
            )
        };
        let workspace = workspace.canonicalize().map_err(resolved)?;
        #[cfg(unix)]
        let root = held::Directory::open(&workspace).map_err(resolved)?;
        let stop = Stop::default();
        let mut builder = tar::Builder::new(Stoppable { writer, stop });
        builder.follow_symlinks(false);
        Ok(Self {
            builder,
            workspace,
            #[cfg(unix)]
            root,
            #[cfg(unix)]
            linked: std::collections::HashMap::new(),
            #[cfg(unix)]
            symlinks: std::collections::HashSet::new(),
            #[cfg(unix)]
            declared: std::collections::HashMap::new(),
            cache: None,
            include_hidden: true,
            has_files: false,
            skipped_hidden: false,
            #[cfg(unix)]
            warned_fifo: false,
        })
    }

    /// Omit the workspace .git and report exclusions to this job.
    pub fn for_cache(mut self, notice: &CacheNotice) -> Self {
        self.cache = Some(notice.clone());
        self
    }

    /// Give up, with an error, once `stop` says so.
    pub fn stopped_by(mut self, stop: &Stop) -> Self {
        self.builder.get_mut().stop = stop.clone();
        self
    }

    /// Whether files and directories whose names start with `.` are packed.
    /// Defaults to `true` (matching Plombir Git's existing behavior).
    pub fn include_hidden_files(mut self, include: bool) -> Self {
        self.include_hidden = include;
        self
    }

    /// Have the archive say where the declared `paths` of an artifact begin
    /// ([`crate::artifact_files`]). Must be called before anything else is added.
    pub fn of_an_artifact(mut self, paths: &[String]) -> io::Result<Self> {
        let workspace = self.workspace.clone();
        #[cfg(unix)]
        let is_file = |path: &Path| {
            matches!(
                self.root.find(path, &names_of(&workspace)),
                Ok(held::Found::File(_))
            )
        };
        #[cfg(not(unix))]
        let is_file = |path: &Path| {
            workspace
                .join(path)
                .canonicalize()
                .ok()
                .filter(|resolved| resolved.starts_with(&workspace))
                .is_some_and(|resolved| resolved.is_file())
        };
        crate::artifact_files::write_root(&mut self.builder, paths, is_file)?;
        Ok(self)
    }

    /// Add what the declared `paths` name ([`crate::kept_paths`]), each under its
    /// own name in the workspace.
    ///
    /// A path that is not there (the job never produced it, or it is a link to
    /// nothing in the workspace), or that is neither a file nor a directory, is left
    /// out: callers have always treated it so. A path that a link takes out of the
    /// workspace is an error, whatever is there. A pattern is not looked for through
    /// links, and a link it names is stored as one, like those of a directory.
    pub fn append_declared(&mut self, paths: &[String]) -> io::Result<Kept> {
        let selection = self.select(paths).map_err(refused)?;
        let mut found = false;
        if let Some(whole) = selection.whole() {
            #[cfg(unix)]
            self.declare(&whole);
            for path in whole {
                found |= self.append_found(&path)?;
            }
        } else {
            found = self.append_selected(selection)?;
        }
        Ok(match (found, self.has_files, self.skipped_hidden) {
            (_, true, _) => Kept::Files,
            (_, false, true) => Kept::SkippedHidden,
            (true, false, false) => Kept::NoFile,
            (false, false, false) => Kept::Nothing,
        })
    }

    #[cfg(unix)]
    fn select(&self, paths: &[String]) -> Result<Selection, String> {
        let names = names_of(&self.workspace);
        Selection::read(paths, |path| self.root.find(path, &names).is_ok())
    }

    #[cfg(not(unix))]
    fn select(&self, paths: &[String]) -> Result<Selection, String> {
        Selection::read(paths, |path| self.workspace.join(path).exists())
    }

    #[cfg(unix)]
    fn append_found(&mut self, relative: &Path) -> io::Result<bool> {
        self.append_one_path(relative, None)
    }

    #[cfg(unix)]
    fn append_selected(&mut self, mut selection: Selection) -> io::Result<bool> {
        let mut found = false;
        let each = selection.one_path_each().map_err(io::Error::other)?;
        self.declare(each.iter().map(|(path, _)| path));
        for (path, place) in each {
            let sifting = Sifting {
                selection: &mut selection,
                place: &place,
                is_search: false,
            };
            found |= self.append_one_path(&path, Some(sifting))?;
        }
        let top = selection.top();
        if selection.keeps(&top) || selection.leads_on(&top) {
            let sifting = Sifting {
                selection: &mut selection,
                place: &top,
                is_search: true,
            };
            let root = self.root.directory(".".as_ref())?;
            found |= self.append_directory(Path::new(""), &root, 0, Some(sifting))?;
        }
        Ok(found)
    }

    #[cfg(unix)]
    fn declare<'a>(&mut self, paths: impl IntoIterator<Item = &'a PathBuf>) {
        let paths = paths.into_iter().map(|path| (plain(path), false));
        self.declared = paths.collect();
    }

    /// Whether `path` is a declared one that is in the archive. It is from now on.
    #[cfg(unix)]
    fn is_added(&mut self, path: &Path) -> bool {
        let added = self.declared.get_mut(&plain(path));
        added.is_some_and(|added| std::mem::replace(added, true))
    }

    /// Add what is at `relative`, and of a directory there what `sifting` keeps.
    #[cfg(unix)]
    fn append_one_path(
        &mut self,
        relative: &Path,
        sifting: Option<Sifting<'_>>,
    ) -> io::Result<bool> {
        if let Some(notice) = self.cache.as_ref().filter(|_| root_git(relative)) {
            if self.root.find(relative, &names_of(&self.workspace)).is_ok() {
                notice.skipped_git();
            }
            return Ok(false);
        }
        if !self.include_hidden && crate::kept_paths::has_hidden_component(relative) {
            match self.root.find(relative, &names_of(&self.workspace)) {
                Ok(held::Found::Directory(_) | held::Found::File(_)) => {
                    self.skipped_hidden = true;
                    return Ok(false);
                }
                Ok(held::Found::Other) | Err(held::NotFound::Absent) => return Ok(false),
                Err(held::NotFound::Outside(target)) => {
                    return Err(escapes_workspace(
                        relative,
                        &format!("a symlink resolves it to `{}`", target.display()),
                    ));
                }
                Err(held::NotFound::Error(error)) => {
                    return Err(io::Error::new(
                        error.kind(),
                        format!(
                            "failed to resolve the declared path `{}`: {error}",
                            relative.display()
                        ),
                    ));
                }
            }
        }
        if self.is_added(relative) {
            return Ok(false);
        }
        match self.root.find(relative, &names_of(&self.workspace)) {
            Ok(held::Found::Directory(directory)) => {
                self.append_directory(relative, &directory, 0, sifting)
            }
            Ok(held::Found::File(mut file)) => {
                if sifting.is_some_and(|sifting| !sifting.selection.keeps(sifting.place)) {
                    return Ok(false);
                }
                self.append_file(relative, &mut file)?;
                Ok(true)
            }
            Ok(held::Found::Other) | Err(held::NotFound::Absent) => Ok(false),
            // Whether there is anything is not looked at, nor told.
            Err(held::NotFound::Outside(target)) => Err(escapes_workspace(
                relative,
                &format!("a symlink resolves it to `{}`", target.display()),
            )),
            Err(held::NotFound::Error(error)) => Err(io::Error::new(
                error.kind(),
                format!(
                    "failed to resolve the declared path `{}`: {error}",
                    relative.display()
                ),
            )),
        }
    }

    /// Add `file` under `path`: a link when it is in the archive under another
    /// name, and nothing when it is there under this one.
    #[cfg(unix)]
    fn append_file(&mut self, path: &Path, file: &mut std::fs::File) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt as _;

        self.has_files = true;
        let metadata = file.metadata()?;
        if metadata.nlink() < 2 {
            return self.builder.append_file(path, file);
        }
        let path = plain(path);
        let inode = (metadata.dev(), metadata.ino());
        match self.linked.get_mut(&inode) {
            None => {
                self.builder.append_file(&path, file)?;
                // Declared by a path that a symlink in the archive is part of: the
                // next name has the contents once more, and the others are links to it.
                let mut above = path.ancestors().skip(1);
                if above.any(|directory| self.symlinks.contains(directory)) {
                    return Ok(());
                }
                let names = std::iter::once(path.clone()).collect();
                self.linked.insert(inode, (path, names));
            }
            Some((first, names)) => {
                if !names.insert(path.clone()) {
                    return Ok(());
                }
                let mut header = tar::Header::new_gnu();
                header.set_metadata(&metadata);
                header.set_entry_type(tar::EntryType::Link);
                header.set_size(0);
                self.builder.append_link(&mut header, &path, first)?;
            }
        }
        Ok(())
    }

    /// Add what `directory` holds under `path`, all of it or what `sifting` keeps;
    /// whether that is anything. What is gone, or has become something else, by the
    /// time it is opened is left out; so are sockets and devices.
    #[cfg(unix)]
    fn append_directory(
        &mut self,
        path: &Path,
        directory: &held::Directory,
        level: usize,
        mut sifting: Option<Sifting<'_>>,
    ) -> io::Result<bool> {
        use rustix::fs::FileType;

        let failed = |path: &Path, error: io::Error| {
            io::Error::new(error.kind(), format!("`{}`: {error}", path.display()))
        };
        if level == held::MOST_LEVELS {
            return Err(failed(path, held::too_deep()));
        }
        let _deep = held::wait_to_go_deep(level);
        let mut found = sifting
            .as_ref()
            .is_none_or(|sifting| sifting.selection.keeps(sifting.place));
        if found && path != Path::new("") {
            let mut header = tar::Header::new_gnu();
            header.set_metadata(&directory.metadata()?);
            self.builder.append_data(&mut header, path, io::empty())?;
        }
        for name in directory.names().map_err(|error| failed(path, error))? {
            self.builder.get_ref().stop.check()?;
            let place = match &mut sifting {
                None => None,
                Some(sifting) => {
                    let place = sifting.selection.enter(sifting.place, &name);
                    let place = place.map_err(io::Error::other)?;
                    // Added already, by its path.
                    if sifting.is_search && sifting.selection.is_in_one_path(&place) {
                        continue;
                    }
                    Some(place)
                }
            };
            let sifted = sifting.as_ref().zip(place.as_ref());
            let is_kept = sifted.is_none_or(|(by, place)| by.selection.keeps(place));
            if !is_kept && sifted.is_some_and(|(by, place)| !by.selection.leads_on(place)) {
                continue;
            }
            if !self.include_hidden && crate::kept_paths::is_hidden_name(&name) {
                self.skipped_hidden = true;
                continue;
            }
            let path = path.join(&name);
            if let Some(notice) = self.cache.as_ref().filter(|_| root_git(&path)) {
                if is_kept {
                    notice.skipped_git();
                }
                continue;
            }
            let Ok(stat) = directory.stat(&name) else {
                continue;
            };
            let kind = FileType::from_raw_mode(stat.st_mode);
            // A link is one here, and what it leads to where it is declared.
            let is_one = matches!(kind, FileType::Directory | FileType::RegularFile);
            if is_one && self.declared.len() > 1 && self.is_added(&path) {
                continue;
            }
            match kind {
                FileType::Directory => match directory.directory(&name) {
                    Ok(inner) => {
                        let sifting = sifting.as_mut().zip(place.as_ref());
                        let sifting = sifting
                            .filter(|(by, place)| !by.selection.keeps_all_of(place))
                            .map(|(by, place)| Sifting {
                                selection: &mut *by.selection,
                                place,
                                is_search: by.is_search,
                            });
                        found |= self.append_directory(&path, &inner, level + 1, sifting)?;
                    }
                    Err(error) if held::is_no_directory(error) => {}
                    Err(error) => return Err(failed(&path, error.into())),
                },
                _ if !is_kept => {}
                FileType::Symlink => {
                    let Ok(target) = directory.link(&name) else {
                        continue;
                    };
                    let mut header = nameless_header(&stat, tar::EntryType::Symlink);
                    header.set_mode(0o777);
                    self.builder.append_link(&mut header, &path, &target)?;
                    self.symlinks.insert(plain(&path));
                    self.has_files = true;
                    found = true;
                }
                // Named, never opened: that waits for whoever writes to it.
                FileType::Fifo if self.cache.is_some() => {
                    if !self.warned_fifo {
                        tracing::warn!("skipping FIFOs in CI cache archive");
                        self.warned_fifo = true;
                    }
                }
                FileType::Fifo => {
                    let mut header = nameless_header(&stat, tar::EntryType::Fifo);
                    self.builder.append_data(&mut header, &path, io::empty())?;
                    found = true;
                }
                FileType::RegularFile => match directory.file(&name) {
                    Ok(Some(mut file)) => {
                        self.append_file(&path, &mut file)?;
                        found = true;
                    }
                    Ok(None) => {}
                    Err(error) if is_absent(&error) => {}
                    Err(error) => return Err(failed(&path, error)),
                },
                _ => {}
            }
        }
        Ok(found)
    }

    #[cfg(not(unix))]
    fn append_selected(&mut self, _selection: Selection) -> io::Result<bool> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a runner on this system takes paths only, without patterns",
        ))
    }

    #[cfg(not(unix))]
    fn append_found(&mut self, relative: &Path) -> io::Result<bool> {
        let declared = relative.display();
        let source = match self.workspace.join(relative).canonicalize() {
            Ok(source) => source,
            Err(error) if is_absent(&error) => return Ok(false),
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("failed to resolve the declared path `{declared}`: {error}"),
                ))
            }
        };
        if !source.starts_with(&self.workspace) {
            return Err(escapes_workspace(
                relative,
                &format!("a symlink resolves it to `{}`", source.display()),
            ));
        }
        if let Some(notice) = self.cache.as_ref().filter(|_| root_git(relative)) {
            notice.skipped_git();
            return Ok(false);
        }
        if !self.include_hidden && crate::kept_paths::has_hidden_component(relative) {
            self.skipped_hidden = true;
            return Ok(false);
        }
        let metadata = std::fs::metadata(&source)?;
        if metadata.is_dir() {
            if self.include_hidden && self.cache.is_none() {
                self.builder.append_dir_all(relative, &source)?;
                self.has_files = true;
            } else {
                self.append_dir_filtered(relative, &source)?;
            }
        } else if metadata.is_file() {
            self.builder.append_path_with_name(&source, relative)?;
            self.has_files = true;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    #[cfg(not(unix))]
    fn append_dir_filtered(&mut self, relative: &Path, source: &Path) -> io::Result<()> {
        if relative != Path::new("") && relative != Path::new(".") {
            self.builder.append_dir(relative, source)?;
        }
        for entry in std::fs::read_dir(source)? {
            self.builder.get_ref().stop.check()?;
            let entry = entry?;
            let name = entry.file_name();
            if let Some(notice) = self
                .cache
                .as_ref()
                .filter(|_| root_git(&relative.join(&name)))
            {
                notice.skipped_git();
                continue;
            }
            if !self.include_hidden && crate::kept_paths::is_hidden_name(&name) {
                self.skipped_hidden = true;
                continue;
            }
            let child_src = entry.path();
            let child_rel = relative.join(&name);
            let kind = entry.file_type()?;
            if kind.is_dir() {
                self.append_dir_filtered(&child_rel, &child_src)?;
            } else if kind.is_file() || kind.is_symlink() {
                self.builder.append_path_with_name(&child_src, &child_rel)?;
                self.has_files = true;
            }
        }
        Ok(())
    }

    /// Write the archive trailer and hand the writer back.
    pub fn finish(self) -> io::Result<W> {
        Ok(self.builder.into_inner()?.writer)
    }
}

/// What of a directory is added, and where in the lines the directory is.
#[cfg(unix)]
struct Sifting<'a> {
    selection: &'a mut Selection,
    place: &'a Place,
    /// It is looked for by pattern: what is in one of the paths beside the patterns
    /// was added with that.
    is_search: bool,
}

/// The header of an entry without contents, all but its name.
#[cfg(unix)]
fn nameless_header(stat: &rustix::fs::Stat, kind: tar::EntryType) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(kind);
    header.set_size(0);
    header.set_mode((u64::from(stat.st_mode) & 0o7777) as u32);
    header.set_uid(u64::from(stat.st_uid));
    header.set_gid(u64::from(stat.st_gid));
    header.set_mtime(u64::try_from(stat.st_mtime).unwrap_or(0));
    header
}

/// What an absolute link in a workspace may start with and stay in it: the
/// workspace here, and in the job's container.
#[cfg(unix)]
fn names_of(workspace: &Path) -> [&Path; 2] {
    [workspace, Path::new(crate::ci_steps::CONTAINER_WORKSPACE)]
}

/// Unpack a workspace or cache archive into `destination`, which is made when
/// it is not there. Files and links that are there are replaced, directories
/// are kept with what else they hold.
///
/// Entries that would land outside `destination` — through `..`, through a
/// symlink the same archive (or the workspace) already holds, or as a hard
/// link to a file outside it — are refused, and
/// `tests::hostile_archives_never_write_outside_the_destination` keeps it that
/// way.
#[cfg(unix)]
pub fn unpack_into<R: Read>(reader: R, destination: &Path) -> io::Result<()> {
    std::fs::create_dir_all(destination)?;
    let destination = destination.canonicalize()?;
    let unpacked = crate::job_directory::unpacked_beside(&destination);
    crate::job_directory::remove(&unpacked)?;
    std::fs::create_dir(&unpacked)?;
    let laid = unpack_tar(reader, &unpacked, MOST_CLOSED).and_then(|()| {
        held::lay_over(
            &held::Directory::open(&unpacked)?,
            &held::Directory::open(&destination)?,
            &names_of(&destination),
        )
    });
    if let Err(error) = crate::job_directory::remove(&unpacked) {
        tracing::warn!(path = %unpacked.display(), %error, "failed to remove what was unpacked");
    }
    laid
}

#[cfg(not(unix))]
pub fn unpack_into<R: Read>(reader: R, destination: &Path) -> io::Result<()> {
    std::fs::create_dir_all(destination)?;
    unpack_tar(reader, &destination.canonicalize()?, MOST_CLOSED)
}

/// Unpack what is in the directory `root` of a downloaded artifact archive into
/// `into` inside `workspace`. Check paths and symlink targets relative to the
/// archive root before overlaying the files on the workspace.
pub(crate) fn unpack_artifact_part<R: Read>(
    reader: R,
    root: &Path,
    workspace: &Path,
    into: &Path,
    budget: &mut crate::artifact_files::UnpackBudget,
    stop: &Stop,
) -> io::Result<()> {
    unpack_part(reader, root, workspace, into, budget, stop, None)
}

pub fn unpack_cache<R: Read>(
    notice: &CacheNotice,
    reader: R,
    workspace: &Path,
    budget: &mut crate::artifact_files::UnpackBudget,
    stop: &Stop,
) -> io::Result<()> {
    std::fs::create_dir_all(workspace)?;
    unpack_part(
        reader,
        Path::new(""),
        workspace,
        Path::new(""),
        budget,
        stop,
        Some(notice),
    )
}

fn root_git(path: &Path) -> bool {
    path.components()
        .find_map(|part| match part {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .is_some_and(|name| name.eq_ignore_ascii_case(".git"))
}

#[cfg(unix)]
fn unpack_part<R: Read>(
    reader: R,
    root: &Path,
    workspace: &Path,
    into: &Path,
    budget: &mut crate::artifact_files::UnpackBudget,
    stop: &Stop,
    cache: Option<&CacheNotice>,
) -> io::Result<()> {
    let workspace = workspace.canonicalize()?;
    let beside = crate::job_directory::unpacked_beside(&workspace);
    crate::job_directory::remove(&beside)?;
    std::fs::create_dir(&beside)?;
    let lay = || {
        // The files come under their new path before they meet the workspace, so that
        // one way of laying them over it is enough.
        let (unpacked, moved) = (beside.join("unpacked"), beside.join("moved"));
        std::fs::create_dir(&unpacked)?;
        std::fs::create_dir(&moved)?;
        let from = unpack_tar_artifact(reader, &unpacked, root, MOST_CLOSED, budget, stop, cache)?;
        stop.check()?;
        let laid = if into.as_os_str().is_empty() {
            from
        } else {
            let to = moved.join(into);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            held::Directory::rename_directory(&from, &to)?;
            moved
        };
        held::lay_over(
            &held::Directory::open_unpacked(&laid)?,
            &held::Directory::open(&workspace)?,
            &names_of(&workspace),
        )
    };
    let laid = lay();
    if let Err(error) = crate::job_directory::remove(&beside) {
        tracing::warn!(path = %beside.display(), %error, "failed to remove what was unpacked");
    }
    laid
}

#[cfg(not(unix))]
fn unpack_part<R: Read>(
    reader: R,
    root: &Path,
    workspace: &Path,
    into: &Path,
    budget: &mut crate::artifact_files::UnpackBudget,
    stop: &Stop,
    cache: Option<&CacheNotice>,
) -> io::Result<()> {
    unpack_portable(reader, root, workspace, into, budget, stop, cache)
}

#[cfg(all(unix, test))]
pub(crate) fn unpack_artifact_part_portable<R: Read>(
    reader: R,
    root: &Path,
    workspace: &Path,
    into: &Path,
    budget: &mut crate::artifact_files::UnpackBudget,
    stop: &Stop,
) -> io::Result<()> {
    unpack_portable(reader, root, workspace, into, budget, stop, None)
}

/// Platform-independent artifact unpacker used on non-Unix platforms (and
/// directly exercised by Linux unit tests).
///
/// Unpacks into `<workspace>.unpacked` (recognised by `BESIDE_A_WORKSPACE` so
/// runner startup cleanup sweeps leftovers after an abrupt kill) and moves
/// entries straight into `workspace/into` without re-packing via `tar::Builder`,
/// preserving hard links and enforcing `budget` and `stop` on every entry.
#[cfg(any(not(unix), test))]
fn unpack_portable<R: Read>(
    reader: R,
    root: &Path,
    workspace: &Path,
    into: &Path,
    budget: &mut crate::artifact_files::UnpackBudget,
    stop: &Stop,
    cache: Option<&CacheNotice>,
) -> io::Result<()> {
    let workspace = workspace.canonicalize()?;
    let beside = crate::job_directory::unpacked_beside(&workspace);
    crate::job_directory::remove(&beside)?;
    std::fs::create_dir(&beside)?;
    let lay = || {
        let unpacked = beside.join("unpacked");
        std::fs::create_dir(&unpacked)?;
        let from = unpack_tar_artifact(reader, &unpacked, root, MOST_CLOSED, budget, stop, cache)?;
        stop.check()?;
        let (target_dir, created_leaf) = ensure_portable_target_dir(&workspace, into)?;
        let saved_root_perms = if created_leaf && !into.as_os_str().is_empty() {
            temporarily_open_dir(&from)?
        } else {
            let _ = temporarily_open_dir(&from)?;
            None
        };
        lay_over_portable(&from, &target_dir, &workspace, budget, stop, 0)?;
        if let Some(perms) = saved_root_perms {
            std::fs::set_permissions(&target_dir, perms)?;
        }
        Ok(())
    };
    let laid = lay();
    if let Err(error) = crate::job_directory::remove(&beside) {
        tracing::warn!(path = %beside.display(), %error, "failed to remove what was unpacked");
    }
    laid
}

fn portable_link(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

#[cfg(any(not(unix), test))]
fn check_portable_destination(workspace: &Path, destination: &Path) -> io::Result<()> {
    if destination.strip_prefix(workspace).is_ok_and(root_git) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot unpack into the workspace .git",
        ));
    }
    Ok(())
}

#[cfg(any(not(unix), test))]
fn ensure_portable_target_dir(workspace: &Path, into: &Path) -> io::Result<(PathBuf, bool)> {
    let mut cur = workspace.to_path_buf();
    let mut created_leaf = false;
    for component in into.components() {
        let Component::Normal(part) = component else {
            continue;
        };
        cur.push(part);
        check_portable_destination(workspace, &cur)?;
        created_leaf = false;
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if portable_link(&meta) => {
                let resolved = match cur.canonicalize() {
                    Ok(resolved) => resolved,
                    Err(error) if is_absent(&error) => {
                        return Err(io::Error::new(
                            io::ErrorKind::NotADirectory,
                            "it is not a directory in the workspace",
                        ));
                    }
                    Err(error) => return Err(error),
                };
                check_portable_destination(workspace, &resolved)?;
                if !resolved.starts_with(workspace) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "a link leads it out of the workspace, to `{}`",
                            resolved.display()
                        ),
                    ));
                }
                if !resolved.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        "it is not a directory in the workspace",
                    ));
                }
                cur = resolved;
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "it is not a directory in the workspace",
                ));
            }
            Err(error) if is_absent(&error) => {
                std::fs::create_dir(&cur)?;
                created_leaf = true;
            }
            Err(error) => return Err(error),
        }
    }
    Ok((cur, created_leaf))
}

#[cfg(all(unix, test))]
fn temporarily_open_dir(path: &Path) -> io::Result<Option<std::fs::Permissions>> {
    use std::os::unix::fs::PermissionsExt as _;

    let perms = std::fs::symlink_metadata(path)?.permissions();
    let mode = perms.mode();
    if mode & 0o700 == 0o700 {
        return Ok(None);
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o700))?;
    Ok(Some(perms))
}

#[cfg(not(unix))]
fn temporarily_open_dir(path: &Path) -> io::Result<Option<std::fs::Permissions>> {
    let perms = std::fs::symlink_metadata(path)?.permissions();
    if !perms.readonly() {
        return Ok(None);
    }
    let mut writable = perms.clone();
    writable.set_readonly(false);
    std::fs::set_permissions(path, writable)?;
    Ok(Some(perms))
}

#[cfg(any(not(unix), test))]
fn lay_over_portable(
    from_dir: &Path,
    to_dir: &Path,
    workspace: &Path,
    budget: &mut crate::artifact_files::UnpackBudget,
    stop: &Stop,
    level: usize,
) -> io::Result<()> {
    stop.check()?;
    if level > 256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unpacked directory tree is too deep",
        ));
    }
    let _ = temporarily_open_dir(from_dir)?;
    for entry in std::fs::read_dir(from_dir)? {
        stop.check()?;
        let entry = entry?;
        let name = entry.file_name();
        let src = from_dir.join(&name);
        let dst = to_dir.join(&name);
        check_portable_destination(workspace, &dst)?;
        let src_meta = std::fs::symlink_metadata(&src)?;
        if src_meta.is_dir() {
            match std::fs::symlink_metadata(&dst) {
                Err(error) if is_absent(&error) => {
                    let saved = temporarily_open_dir(&src)?;
                    match std::fs::rename(&src, &dst) {
                        Ok(()) => {
                            if let Some(perms) = saved {
                                std::fs::set_permissions(&dst, perms)?;
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                            std::fs::create_dir(&dst)?;
                            lay_over_portable(&src, &dst, workspace, budget, stop, level + 1)?;
                            if let Some(perms) = saved {
                                std::fs::set_permissions(&dst, perms)?;
                            }
                        }
                        Err(error) => {
                            if let Some(perms) = saved {
                                std::fs::set_permissions(&src, perms).ok();
                            }
                            return Err(error);
                        }
                    }
                }
                Ok(dst_meta) if dst_meta.is_dir() && !portable_link(&dst_meta) => {
                    lay_over_portable(&src, &dst, workspace, budget, stop, level + 1)?;
                }
                Ok(dst_meta) if portable_link(&dst_meta) => {
                    let resolved = match dst.canonicalize() {
                        Ok(resolved) => resolved,
                        Err(error) if is_absent(&error) => {
                            return Err(io::Error::new(
                                io::ErrorKind::NotADirectory,
                                "it is not a directory in the workspace",
                            ));
                        }
                        Err(error) => return Err(error),
                    };
                    check_portable_destination(workspace, &resolved)?;
                    if !resolved.starts_with(workspace) {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!(
                                "a link leads it out of the workspace, to `{}`",
                                resolved.display()
                            ),
                        ));
                    }
                    if !resolved.is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::NotADirectory,
                            "it is not a directory in the workspace",
                        ));
                    }
                    lay_over_portable(&src, &resolved, workspace, budget, stop, level + 1)?;
                }
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        "it is not a directory in the workspace",
                    ));
                }
                Err(error) => return Err(error),
            }
        } else {
            // File or symlink (including hard-linked files): remove an existing
            // non-directory destination first so we never write through a symlink
            // and Windows rename does not fail on an existing read-only target.
            match std::fs::symlink_metadata(&dst) {
                Ok(dst_meta) if dst_meta.is_dir() => {
                    return Err(io::Error::new(
                        io::ErrorKind::IsADirectory,
                        format!("cannot replace directory `{}` with file", dst.display()),
                    ));
                }
                Ok(dst_meta) => {
                    #[cfg(not(unix))]
                    {
                        if dst_meta.file_type().is_symlink() {
                            // On Windows a directory symlink / NTFS junction must be
                            // removed with `remove_dir` while a file symlink uses
                            // `remove_file`.
                            std::fs::remove_file(&dst).or_else(|_| std::fs::remove_dir(&dst))?;
                        } else {
                            if dst_meta.permissions().readonly() {
                                let mut perms = dst_meta.permissions();
                                perms.set_readonly(false);
                                std::fs::set_permissions(&dst, perms).ok();
                            }
                            std::fs::remove_file(&dst)?;
                        }
                    }
                    #[cfg(unix)]
                    {
                        let _ = dst_meta;
                        std::fs::remove_file(&dst)?;
                    }
                }
                Err(error) if is_absent(&error) => {}
                Err(error) => return Err(error),
            }
            match std::fs::rename(&src, &dst) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                    copy_entry_within_budget(&src, &dst, &src_meta, budget, stop)?;
                }
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

#[cfg(any(not(unix), test))]
fn copy_entry_within_budget(
    src: &Path,
    dst: &Path,
    src_meta: &std::fs::Metadata,
    budget: &mut crate::artifact_files::UnpackBudget,
    stop: &Stop,
) -> io::Result<()> {
    if src_meta.file_type().is_symlink() {
        let target = std::fs::read_link(src)?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, dst)?;
        }
        #[cfg(windows)]
        {
            let _ = std::os::windows::fs::symlink_file(&target, dst)
                .or_else(|_| std::os::windows::fs::symlink_dir(&target, dst))?;
        }
        return Ok(());
    }
    let mut reader = std::fs::File::open(src)?;
    let mut writer = std::fs::File::create(dst)?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        stop.check()?;
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let chunk = n as u64;
        if chunk > budget.bytes_left {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "file `{}` unpacked past the {}-byte unpacked size limit",
                    dst.display(),
                    budget.max_bytes
                ),
            ));
        }
        budget.bytes_left -= chunk;
        writer.write_all(&buf[..n])?;
    }
    Ok(())
}

/// The directory `root` of what was unpacked into `unpacked`, which no symlink leads to.
fn part_of(unpacked: &Path, root: &Path) -> io::Result<PathBuf> {
    let mut part = unpacked.to_path_buf();
    for name in root.components() {
        part.push(name);
        if !std::fs::symlink_metadata(&part)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the archive has no directory `{}`", root.display()),
            ));
        }
    }
    Ok(part)
}

/// A reader that stops as soon as [`Stop`] is set.
struct StoppableReader<R> {
    inner: R,
    stop: Stop,
}

impl<R: Read> Read for StoppableReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stop.check()?;
        self.inner.read(buf)
    }
}

/// Create `destination/rel` one component at a time without ever following a
/// symlink, refusing any path that encounters a symlink or non-directory.
fn ensure_dir_without_symlinks(destination: &Path, rel: &Path) -> io::Result<()> {
    let mut cur = destination.to_path_buf();
    for component in rel.components() {
        let Component::Normal(part) = component else {
            continue;
        };
        cur.push(part);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if portable_link(&meta) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "archive directory `{}` traverses symlink `{}`",
                        rel.display(),
                        part.to_string_lossy()
                    ),
                ));
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!(
                        "archive directory `{}` collides with non-directory `{}`",
                        rel.display(),
                        part.to_string_lossy()
                    ),
                ));
            }
            Err(error) if is_absent(&error) => {
                std::fs::create_dir(&cur)?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Only the leaf may be replaced. Resolving the parent with canonicalize
/// would let an earlier link redirect the removal to another directory.
fn replace_directory_link(destination: &Path, path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if !path
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "invalid archive directory path",
        ));
    }
    ensure_dir_without_symlinks(destination, parent)?;
    let leaf = destination.join(path);
    let meta = match std::fs::symlink_metadata(&leaf) {
        Ok(meta) => meta,
        Err(error) if is_absent(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    if !portable_link(&meta) {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        if meta.file_type().is_symlink_dir() || meta.is_dir() {
            return std::fs::remove_dir(leaf);
        }
    }
    std::fs::remove_file(leaf)
}

/// Unpack cache or artifact entries subject to the download budget. Only
/// artifacts constrain link targets relative to the selected archive root.
fn unpack_tar_artifact(
    reader: impl Read,
    destination: &Path,
    root: &Path,
    most_closed: usize,
    budget: &mut crate::artifact_files::UnpackBudget,
    stop: &Stop,
    cache: Option<&CacheNotice>,
) -> io::Result<PathBuf> {
    let (kind, operation) = if cache.is_some() {
        ("cache", "cache restore")
    } else {
        ("artifact", "download-artifact step")
    };
    const OPEN: u32 = 0o700;
    let reader = StoppableReader {
        inner: reader,
        stop: stop.clone(),
    };
    let (reader, headers) = crate::tar_headers::limited(reader, MOST_HEADERS, u64::MAX);
    let mut archive = tar::Archive::new(reader);
    let mut closed = BTreeMap::new();
    let mut held = 0;
    let mut brought = Brought::default();
    let mut archive_entries = 0_u64;
    for entry in archive.entries()? {
        stop.check()?;
        let mut entry = entry?;
        let said = headers.allow(&mut entry)?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_pax_global_extensions() {
            continue;
        }
        archive_entries += 1;
        if archive_entries > crate::artifact_files::MAX_ARCHIVE_ENTRIES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{kind} archive exceeds the limit of {} entries",
                    crate::artifact_files::MAX_ARCHIVE_ENTRIES
                ),
            ));
        }
        if budget.entries_left == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{operation} exceeds the limit of {} unpacked entries",
                    crate::artifact_files::MAX_DOWNLOAD_STEP_ENTRIES
                ),
            ));
        }
        budget.entries_left -= 1;

        let raw_path = entry.path()?.into_owned();
        if raw_path.as_os_str().to_string_lossy().contains('\0')
            || !raw_path
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{kind} entry `{}` escapes the destination directory",
                    raw_path.display()
                ),
            ));
        }
        let path = plain(&raw_path);
        let Ok(relative) = path.strip_prefix(root) else {
            // Some packers include directory headers for the ancestors of the
            // selected root. Do not unpack those directories or apply their modes.
            if entry_type.is_dir() && root.starts_with(&path) {
                continue;
            }
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "artifact entry `{}` is outside archive root `{}`",
                    path.display(),
                    root.display()
                ),
            ));
        };
        if let Some(notice) = cache.filter(|_| root_git(&path)) {
            notice.skipped_git();
            continue;
        }
        #[cfg(windows)]
        for part in path.components() {
            if let Component::Normal(name) = part {
                if let Some(name) = name.to_str() {
                    crate::kept_files::check_windows_artifact_dir_name(name)
                        .map_err(|why| io::Error::new(io::ErrorKind::InvalidData, why))?;
                }
            }
        }

        if entry_type.is_hard_link() {
            unpack_hard_link(&mut entry, destination, &mut brought)?;
            continue;
        }
        if entry_type.is_symlink() {
            if cache.is_none() {
                let target = entry.link_name()?.unwrap_or_default();
                check_symlink_target(&path, &target, relative)?;
            }
            if entry.unpack_in(destination)? {
                brought.note(destination, &path);
            }
            continue;
        }
        if entry_type.is_file() || entry_type.is_gnu_sparse() {
            let declared = entry.size();
            if declared > budget.bytes_left {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{kind} `{}` would unpack past the {}-byte unpacked size limit",
                        path.display(),
                        budget.max_bytes
                    ),
                ));
            }
            if entry.unpack_in(destination)? {
                let actual = place_of(destination, &path)
                    .and_then(|place| std::fs::symlink_metadata(place).ok())
                    .map(|meta| meta.len())
                    .unwrap_or(declared);
                let charged = declared.max(actual);
                if charged > budget.bytes_left {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "{kind} `{}` unpacked past the {}-byte unpacked size limit",
                            path.display(),
                            budget.max_bytes
                        ),
                    ));
                }
                budget.bytes_left -= charged;
                brought.note(destination, &path);
            }
            continue;
        }
        if !entry_type.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{kind} entry `{}` has unsupported file type {:?}",
                    path.display(),
                    entry_type
                ),
            ));
        }

        let waits = entry.header().mode().is_ok_and(|mode| mode & OPEN != OPEN);
        replace_directory_link(destination, &path)?;
        if let Some((_, size)) = closed.remove(&path) {
            held -= size;
        }
        if !waits {
            entry.unpack_in(destination)?;
            continue;
        }
        let size = size_of_val(&entry) + path.as_os_str().len() + said as usize;
        held += size;
        if held > most_closed {
            return Err(io::Error::other(format!(
                "the archive has too many directories that nobody may write to: they take \
                 more than {most_closed} bytes of memory"
            )));
        }
        closed.insert(path, (entry, size));
    }
    // Recheck the parents after processing all entries, before applying modes.
    for path in closed.keys() {
        stop.check()?;
        ensure_dir_without_symlinks(destination, path)?;
    }
    let from = part_of(destination, root)?;
    for (mut directory, _) in closed.into_values().rev() {
        stop.check()?;
        directory.unpack_in(destination)?;
    }
    Ok(from)
}

/// Check a single artifact link at its archive-relative path. This does not
/// resolve links already in the workspace or guarantee isolation within `into`.
fn check_symlink_target(entry_path: &Path, target: &Path, relative: &Path) -> io::Result<()> {
    let target_str = target.to_string_lossy();
    if target.as_os_str().is_empty() || target_str.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "symlink `{}` has an empty or NUL target",
                entry_path.display()
            ),
        ));
    }
    let depth = relative.components().count().saturating_sub(1);
    let mut leading_parents = 0usize;
    let mut seen_normal = false;
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => {
                seen_normal = true;
            }
            Component::ParentDir => {
                if seen_normal {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "symlink `{}` points to `{}`, which uses `..` after a path segment \
                             (only leading `..` components are permitted)",
                            entry_path.display(),
                            target.display()
                        ),
                    ));
                }
                leading_parents += 1;
                if leading_parents > depth {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "symlink `{}` points to `{}`, which leaves the destination directory",
                            entry_path.display(),
                            target.display()
                        ),
                    ));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "symlink `{}` points to absolute path `{}`, which leaves the destination \
                         directory",
                        entry_path.display(),
                        target.display()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// The most an archive may say about a file before its content. A path has some
/// four kilobytes and an extended attribute up to 64, but a file with holes also
/// comes with a list of its parts, 24 bytes for each: that of the largest cache,
/// a gigabyte in pieces of a block, takes over six megabytes.
const MOST_HEADERS: u64 = 8 * 1024 * 1024;

/// The most memory for the directories that wait to be closed. There is room for
/// a hundred thousand of them, more than the module cache of a large Go project
/// has, which is made of directories nobody may write to.
const MOST_CLOSED: usize = 256 * 1024 * 1024;

/// [`tar::Archive::unpack`] within the memory it is given: that one keeps what
/// the archive says about each directory until the end, and any length of it.
///
/// Only a directory its owner may not write to has to wait, for what is to be
/// put into it. `destination` is there, and is its own canonical path.
fn unpack_tar(reader: impl Read, destination: &Path, most_closed: usize) -> io::Result<()> {
    const OPEN: u32 = 0o700;
    let (reader, headers) = crate::tar_headers::limited(reader, MOST_HEADERS, u64::MAX);
    let mut archive = tar::Archive::new(reader);
    // By their paths, so that the inner ones come after the outer.
    let mut closed = BTreeMap::new();
    let mut held = 0;
    let mut brought = Brought::default();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let said = headers.allow(&mut entry)?;
        let header = entry.header();
        if header.entry_type().is_hard_link() {
            unpack_hard_link(&mut entry, destination, &mut brought)?;
            continue;
        }
        let path = plain(&entry.path()?);
        if !header.entry_type().is_dir() {
            if entry.unpack_in(destination)? {
                brought.note(destination, &path);
            }
            continue;
        }
        let waits = header.mode().is_ok_and(|mode| mode & OPEN != OPEN);
        // Declared by a path through a symlink that is in the archive too: the directory
        // takes its place, as it does for `tar`.
        replace_directory_link(destination, &path)?;
        // Of two entries for one directory the later one holds.
        if let Some((_, size)) = closed.remove(&path) {
            held -= size;
        }
        if !waits {
            entry.unpack_in(destination)?;
            continue;
        }
        let size = size_of_val(&entry) + path.as_os_str().len() + said as usize;
        held += size;
        if held > most_closed {
            return Err(io::Error::other(format!(
                "the archive has too many directories that nobody may write to: they take \
                 more than {most_closed} bytes of memory"
            )));
        }
        closed.insert(path, (entry, size));
    }
    // The inner ones first: they cannot be made in a closed one either.
    for (mut directory, _) in closed.into_values().rev() {
        directory.unpack_in(destination)?;
    }
    Ok(())
}

/// The files that an archive has put into its destination so far. There may be
/// others: where the archive is unpacked right into a workspace, those of the job.
///
/// Kept by the hashes of their places, with a key of their own: an archive may have
/// millions of files, whose paths would take as much memory as they are long.
#[derive(Default)]
struct Brought {
    key: RandomState,
    places: HashSet<u64>,
}

impl Brought {
    /// The entry `name` was unpacked: see whether that is a file now.
    fn note(&mut self, destination: &Path, name: &Path) {
        let Some(place) = place_of(destination, name) else {
            return;
        };
        let hash = self.key.hash_one(&place);
        if std::fs::symlink_metadata(&place).is_ok_and(|metadata| metadata.is_file()) {
            self.places.insert(hash);
        } else {
            self.places.remove(&hash);
        }
    }

    fn has(&self, destination: &Path, name: &Path) -> bool {
        place_of(destination, name)
            .is_some_and(|place| self.places.contains(&self.key.hash_one(&place)))
    }
}

/// Unpack a hard link. A file that is there under its name gives way, as it does to
/// any other entry, unless a symlink leads to it. It may also be the one the link is
/// to: by a path with a symlink, or where names that differ in case are the same.
fn unpack_hard_link(
    entry: &mut tar::Entry<'_, impl Read>,
    destination: &Path,
    brought: &mut Brought,
) -> io::Result<()> {
    let name = plain(&entry.path()?);
    let target = entry.link_name()?.unwrap_or_default().into_owned();
    let refused = |error: io::Error| {
        let (name, target) = (name.display(), target.display());
        let why = format!("`{name}` is a hard link to `{target}`: {error}");
        io::Error::new(error.kind(), why)
    };
    let file = unpacked_file(destination, &target, brought).map_err(refused)?;
    if let Some(there) = place_of(destination, &name) {
        if std::fs::symlink_metadata(&there).is_ok_and(|metadata| !metadata.is_dir()) {
            if !there.is_symlink() && is_the_same_file(&there, &file)? {
                brought.note(destination, &name);
                return Ok(());
            }
            let mut directories = name.ancestors().skip(1);
            if directories.any(|directory| destination.join(directory).is_symlink()) {
                return Err(refused(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "another file is there already, and a symlink leads to it",
                )));
            }
            std::fs::remove_file(&there)?;
        }
    }
    if entry.unpack_in(destination)? {
        brought.note(destination, &name);
    }
    Ok(())
}

/// Whether two paths, neither of them a symlink, are names of one file.
#[cfg(unix)]
fn is_the_same_file(one: &Path, other: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;

    let identity = |path: &Path| {
        std::fs::symlink_metadata(path).map(|metadata| (metadata.dev(), metadata.ino()))
    };
    Ok(identity(one)? == identity(other)?)
}

#[cfg(not(unix))]
fn is_the_same_file(one: &Path, other: &Path) -> io::Result<bool> {
    same_file::is_same_file(one, other)
}

/// Where in `destination` the entry `name` goes, whatever is there. `None` when the
/// directory it goes into is not there yet, or the name leads out of `destination`:
/// `unpack_in` makes the one and refuses the other.
fn place_of(destination: &Path, name: &Path) -> Option<PathBuf> {
    let mut parts = name.components();
    if !parts.all(|part| matches!(part, Component::Normal(_))) {
        return None;
    }
    let last = name.file_name()?;
    let directory = destination.join(name).parent()?.canonicalize().ok()?;
    directory
        .starts_with(destination)
        .then(|| directory.join(last))
}

/// The file of the archive that a hard link to `target` is to. The archive has to
/// have put it into `destination` by now, by a path that no symlink is part of.
fn unpacked_file(destination: &Path, target: &Path, brought: &Brought) -> io::Result<PathBuf> {
    let refused = |why: &str| Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
    let mut file = destination.to_path_buf();
    let mut kind = None;
    for part in target.components() {
        match part {
            Component::CurDir => continue,
            Component::Normal(name) => file.push(name),
            _ => return refused("it is not a path inside the archive"),
        }
        kind = Some(match std::fs::symlink_metadata(&file) {
            Ok(metadata) => metadata.file_type(),
            Err(error) if is_absent(&error) => {
                return refused("the archive has no such file before it")
            }
            Err(error) => return Err(error),
        });
        if kind.is_some_and(|kind| kind.is_symlink()) {
            return refused("a symlink is part of that path");
        }
    }
    match kind {
        Some(kind) if kind.is_file() && brought.has(destination, &plain(target)) => Ok(file),
        Some(kind) if kind.is_file() => refused("the archive has no such file before it"),
        _ => refused("it is no file"),
    }
}

/// `path` without what does not say where it leads.
fn plain(path: &Path) -> PathBuf {
    path.components()
        .filter(|part| !matches!(part, Component::CurDir | Component::RootDir))
        .collect()
}

fn is_absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn escapes_workspace(declared: &Path, why: &str) -> io::Error {
    let declared = declared.display();
    refused(format!(
        "declared path `{declared}` leaves the CI workspace: {why}"
    ))
}

fn refused(why: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, why)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const SECRET: &[u8] = b"server-only-secret-bytes";

    /// A workspace plus a sibling directory holding a file the job must never
    /// be able to read — the shape `_ci_workspaces/<repo>/<pipeline>` next to
    /// the repositories it is not allowed to see.
    struct Fixture {
        _root: tempfile::TempDir,
        workspace: PathBuf,
        outside: PathBuf,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("ws");
        let outside = root.path().join("victim");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("private"), SECRET).unwrap();
        Fixture {
            _root: root,
            workspace,
            outside,
        }
    }

    fn lines(declared: &[&str]) -> Vec<String> {
        declared.iter().map(|line| (*line).to_owned()).collect()
    }

    fn pack(workspace: &Path, declared: &[&str]) -> io::Result<Vec<u8>> {
        let mut archive = WorkspaceArchive::new(workspace, Vec::new())?;
        archive.append_declared(&lines(declared))?;
        archive.finish()
    }

    /// Every entry as (path, type, link target, contents).
    fn entries(bytes: &[u8]) -> Vec<(String, tar::EntryType, Option<String>, Vec<u8>)> {
        let mut archive = tar::Archive::new(bytes);
        archive
            .entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let path = entry.path().unwrap().display().to_string();
                let kind = entry.header().entry_type();
                let link = entry
                    .link_name()
                    .unwrap()
                    .map(|link| link.display().to_string());
                let mut contents = Vec::new();
                entry.read_to_end(&mut contents).unwrap();
                (path, kind, link, contents)
            })
            .collect()
    }

    fn assert_no_secret(bytes: &[u8]) {
        assert!(
            !bytes.windows(SECRET.len()).any(|window| window == SECRET),
            "the archive carries the bytes of a file outside the workspace"
        );
    }

    #[test]
    fn links_inside_a_declared_directory_are_stored_as_links() {
        let fixture = fixture();
        let dist = fixture.workspace.join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(dist.join("app.bin"), b"built").unwrap();
        let absolute = fixture.outside.join("private");
        symlink(&absolute, dist.join("absolute")).unwrap();
        symlink("../../victim/private", dist.join("relative")).unwrap();

        let bytes = pack(&fixture.workspace, &["dist"]).expect("dist packs");

        assert_no_secret(&bytes);
        let entries = entries(&bytes);
        let link = |name: &str| {
            entries
                .iter()
                .find(|(path, ..)| path == name)
                .unwrap_or_else(|| panic!("{name} missing from {entries:?}"))
        };
        let absolute_entry = link("dist/absolute");
        assert_eq!(absolute_entry.1, tar::EntryType::Symlink);
        assert_eq!(
            absolute_entry.2.as_deref(),
            Some(absolute.to_str().unwrap())
        );
        let relative_entry = link("dist/relative");
        assert_eq!(relative_entry.1, tar::EntryType::Symlink);
        assert_eq!(relative_entry.2.as_deref(), Some("../../victim/private"));
        assert_eq!(link("dist/app.bin").3, b"built");
    }

    #[test]
    fn a_declared_path_that_resolves_outside_is_refused() {
        let fixture = fixture();
        symlink(
            fixture.outside.join("private"),
            fixture.workspace.join("abs-file"),
        )
        .unwrap();
        symlink("../victim/private", fixture.workspace.join("rel-file")).unwrap();
        symlink(&fixture.outside, fixture.workspace.join("abs-dir")).unwrap();
        symlink("../victim", fixture.workspace.join("rel-dir")).unwrap();

        for declared in [
            "abs-file",
            "rel-file",
            "abs-dir",
            "rel-dir",
            "abs-dir/private",
            "rel-dir/private",
            "./rel-dir/",
        ] {
            let error = pack(&fixture.workspace, &[declared])
                .expect_err("a path resolving outside the workspace must not pack");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{declared}");
            assert!(
                error.to_string().contains("leaves the CI workspace"),
                "{declared}: {error}"
            );
        }
        for declared in ["../victim/private", "/etc/passwd"] {
            let error = pack(&fixture.workspace, &[declared])
                .expect_err("a lexically escaping path must not pack");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{declared}");
        }
    }

    /// The names in the archive of what `declared` keeps, and what that comes to.
    fn packed(workspace: &Path, declared: &[&str]) -> io::Result<(Vec<String>, Kept)> {
        let mut archive = WorkspaceArchive::new(workspace, Vec::new())?;
        let kept = archive.append_declared(&lines(declared))?;
        let entries = entries(&archive.finish()?);
        // A directory is there with a slash behind its name or without one.
        let names = entries.into_iter().map(|entry| entry.0);
        let names = names.map(|name| name.trim_end_matches('/').to_owned());
        let mut names: Vec<String> = names.collect();
        names.sort_unstable();
        Ok((names, kept))
    }

    fn write_all(workspace: &Path, files: &[&str]) {
        for file in files {
            let file = workspace.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"built").unwrap();
        }
    }

    /// A path in another one is in the archive once, whichever of them is first and
    /// though a `!` between them leaves its directory out.
    #[test]
    fn a_path_in_another_one_is_packed_once() {
        let fixture = fixture();
        let workspace = &fixture.workspace;
        write_all(workspace, &["dist/a", "dist/tmp/keep", "dist/tmp/x"]);
        let all = ["dist", "dist/a", "dist/tmp", "dist/tmp/keep", "dist/tmp/x"];
        let kept = ["dist", "dist/a", "dist/tmp/keep"];
        for (declared, names) in [
            (&["dist", "!dist/tmp", "dist/tmp/keep"][..], &kept[..]),
            (&["dist", "!dist/tmp", "./dist/tmp/keep"], &kept),
            (&["dist", "dist/tmp"], &all),
            (&["dist/tmp", "dist"], &all),
            (&["dist/tmp/keep", "dist", "dist/"], &all),
        ] {
            let (packed, kept) = packed(workspace, declared).unwrap();
            assert_eq!(packed, names, "{declared:?}");
            assert_eq!(kept, Kept::Files, "{declared:?}");
        }
    }

    /// Whoever packs may be where nothing is written, or where nothing but one file is.
    #[test]
    fn a_packing_that_is_to_stop_goes_on_with_no_name_and_no_byte() {
        let fixture = fixture();
        write_all(&fixture.workspace, &["dist/a"]);
        let packing = crate::packing::StopOnDrop::default();
        let archive = || {
            let archive = WorkspaceArchive::new(&fixture.workspace, Vec::new()).unwrap();
            archive.stopped_by(&packing.stop())
        };
        let declared = [lines(&["**/nothing"]), lines(&["dist/a"])];
        for paths in &declared {
            archive().append_declared(paths).unwrap();
        }
        let mut archives = declared.each_ref().map(|paths| (paths, archive()));
        drop(packing);
        for (paths, archive) in &mut archives {
            let error = archive.append_declared(paths).unwrap_err().to_string();
            assert!(error.contains("was stopped"), "{paths:?}: {error}");
        }
    }

    /// card_b9abee3bf0a9: a pattern was looked for as a file of that very name, and
    /// a `~` as a directory.
    #[test]
    fn patterns_and_the_home_are_read_as_the_actions_read_them() {
        let fixture = fixture();
        let workspace = &fixture.workspace;
        write_all(
            workspace,
            &[
                "dist/a.whl",
                "dist/a.map",
                "dist/sub/b.map",
                "dist/sub/b.js",
                "app/[slug]/page",
                "app/s/page",
                ".npm/x",
                "z/dist/c.whl",
            ],
        );
        std::fs::create_dir_all(workspace.join("empty/dir")).unwrap();
        for (declared, names) in [
            (&["dist/*.whl"][..], &["dist/a.whl"][..]),
            (&["**/*.whl"], &["dist/a.whl", "z/dist/c.whl"]),
            (&["~/.npm"], &[".npm", ".npm/x"]),
            (&["~/.npm/[w-y]"], &[".npm/x"]),
            (&["app/[slug]"], &["app/[slug]", "app/[slug]/page"]),
            (&["app/[r-t]"], &["app/s", "app/s/page"]),
            (
                &["dist", "!**/*.map"],
                &["dist", "dist/a.whl", "dist/sub", "dist/sub/b.js"],
            ),
            (
                &["dist/s*", "dist/a.map", "!dist/sub/*.js"],
                &["dist/a.map", "dist/sub", "dist/sub/b.map"],
            ),
            // Once, though two lines name it.
            (&["dist/a.whl", "dist/*.whl"], &["dist/a.whl"]),
        ] {
            let (packed, kept) = packed(workspace, declared).unwrap();
            assert_eq!(packed, names, "{declared:?}");
            assert_eq!(kept, Kept::Files, "{declared:?}");
        }
        for (declared, expected) in [
            (&["*.whl"][..], Kept::Nothing),
            (&["dist/a.whl", "!dist"], Kept::Nothing),
            (&["empty"], Kept::NoFile),
            (&["emp*"], Kept::NoFile),
        ] {
            let kept = packed(workspace, declared).unwrap().1;
            assert_eq!(kept, expected, "{declared:?}");
        }
    }

    /// Of a directory that a pattern is looked for in, the job may have made a link.
    #[test]
    fn a_pattern_is_not_looked_for_through_links() {
        let fixture = fixture();
        let workspace = &fixture.workspace;
        write_all(workspace, &["real/private"]);
        symlink(&fixture.outside, workspace.join("out")).unwrap();
        symlink("real", workspace.join("in")).unwrap();
        symlink("in", workspace.join("round")).unwrap();
        symlink(".", workspace.join("real/loop")).unwrap();

        let (names, _) = packed(workspace, &["*/private"]).unwrap();
        assert_eq!(names, ["real/private"]);
        let (names, _) = packed(workspace, &["**/private"]).unwrap();
        assert_eq!(names, ["real/private"]);
        // The link itself is what `out*` names, as one in a directory is.
        let bytes = pack(workspace, &["o*t", "out*"]).unwrap();
        assert!(!bytes.windows(SECRET.len()).any(|window| window == SECRET));
        let entries = entries(&bytes);
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].1, tar::EntryType::Symlink);
        // A path beside a pattern is refused as it is alone.
        let error = pack(workspace, &["out/private", "r*"]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    }

    /// The author of a pull request writes the pattern and the tree.
    #[test]
    fn a_pattern_over_a_large_tree_ends() {
        let fixture = fixture();
        let mut path = fixture.workspace.clone();
        for _ in 0..100 {
            path.push("a");
            std::fs::create_dir(&path).unwrap();
            for name in 0..50 {
                std::fs::write(path.join(format!("{}{name}", "a".repeat(200))), b"").unwrap();
            }
        }
        let begun = std::time::Instant::now();
        let stars = format!("**/{}b", "*a".repeat(300));
        let all = vec![stars.as_str(); 64];
        for declared in [&["**/**/**/x"][..], &["**/a/**/a/**/a/**/a/**/x"], &all] {
            match packed(&fixture.workspace, declared) {
                Ok((names, kept)) => {
                    assert_eq!((names, kept), (vec![], Kept::Nothing), "{declared:?}");
                }
                Err(error) => assert!(error.to_string().contains("too long"), "{error}"),
            }
        }
        let took = begun.elapsed();
        assert!(took < std::time::Duration::from_secs(60), "{took:?}");
    }

    /// A file that is mostly a hole takes no more room in an archive, nor when it is
    /// restored.
    #[test]
    fn a_hole_in_a_file_stays_one() {
        let fixture = fixture();
        let hole = std::fs::File::create(fixture.workspace.join("hole")).unwrap();
        hole.set_len(100 << 30).unwrap();
        let bytes = pack(&fixture.workspace, &["hole"]).unwrap();
        assert!(bytes.len() < 1 << 20, "{}", bytes.len());
        let restored = tempfile::tempdir().unwrap();
        unpack_into(bytes.as_slice(), restored.path()).unwrap();
        let hole = std::fs::metadata(restored.path().join("hole")).unwrap();
        assert_eq!(hole.len(), 100 << 30);
        assert_eq!(std::os::unix::fs::MetadataExt::blocks(&hole), 0);
    }

    /// What a link out of the workspace leads to is not looked at: the answer is
    /// the same whether there is something or not.
    #[test]
    fn a_link_out_of_the_workspace_is_refused_whatever_it_leads_to() {
        let fixture = fixture();
        let outside = fixture.workspace.parent().unwrap().join("beside");
        std::fs::write(&outside, b"there").unwrap();
        let answers = ["beside", "none", "none/deeper", "beside/deeper"].map(|name| {
            let target = outside.with_file_name(name);
            let link = fixture.workspace.join("probe");
            symlink(&target, &link).unwrap();
            let refused = pack(&fixture.workspace, &["probe"]).map(|_| ());
            std::fs::remove_file(&link).unwrap();
            let error = refused.expect_err(name);
            assert_eq!(
                error.kind(),
                io::ErrorKind::PermissionDenied,
                "{name}: {error}"
            );
            error
                .to_string()
                .replace(target.to_str().unwrap(), "TARGET")
        });
        assert!(
            answers.iter().all(|answer| *answer == answers[0]),
            "{answers:?}"
        );

        // A link to nothing in the workspace says nothing of the machine.
        symlink("none", fixture.workspace.join("dangling")).unwrap();
        pack(&fixture.workspace, &["dangling"]).unwrap();
    }

    #[test]
    fn links_that_stay_inside_and_missing_paths_keep_working() {
        let fixture = fixture();
        let build = fixture.workspace.join("build/v1");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::write(build.join("report.txt"), b"report").unwrap();
        symlink("build/v1", fixture.workspace.join("latest")).unwrap();
        std::fs::write(fixture.workspace.join("plain.txt"), b"plain").unwrap();

        let mut archive = WorkspaceArchive::new(&fixture.workspace, Vec::new()).unwrap();
        let nothing = lines(&["never-built", "plain.txt/child"]);
        assert_eq!(archive.append_declared(&nothing).unwrap(), Kept::Nothing);
        for there in ["latest", "plain.txt"] {
            let kept = archive.append_declared(&lines(&[there])).unwrap();
            assert_eq!(kept, Kept::Files, "{there}");
        }
        let bytes = archive.finish().unwrap();

        let entries = entries(&bytes);
        let contents = |name: &str| {
            entries
                .iter()
                .find(|(path, ..)| path == name)
                .map(|entry| entry.3.clone())
                .unwrap_or_else(|| panic!("{name} missing from {entries:?}"))
        };
        assert_eq!(contents("latest/report.txt"), b"report");
        assert_eq!(contents("plain.txt"), b"plain");
    }

    /// The store of a package manager is made of hard links. Packed as so many
    /// files, a small workspace was an archive of any size (card_278a118aff5a).
    #[test]
    fn a_file_with_several_names_is_packed_once() {
        use std::os::unix::fs::MetadataExt as _;

        let fixture = fixture();
        let store = fixture.workspace.join("store");
        let modules = fixture.workspace.join("modules/deep");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(&modules).unwrap();
        let size = 256 * 1024;
        std::fs::write(store.join("tool"), vec![7; size]).unwrap();
        for number in 0..20 {
            std::fs::hard_link(store.join("tool"), modules.join(format!("tool-{number}"))).unwrap();
        }

        // Declared twice over, as a directory and by the names in it.
        let declared = [
            "store",
            "./store/tool",
            "modules",
            "modules/deep/tool-3",
            "modules/deep",
        ];
        let bytes = pack(&fixture.workspace, &declared).unwrap();
        assert!(bytes.len() < 2 * size, "{} bytes", bytes.len());

        for over in [false, true] {
            let restored = fixture.outside.join(format!("restored-{over}"));
            if over {
                std::fs::create_dir_all(restored.join("modules/deep")).unwrap();
                std::fs::write(restored.join("modules/deep/tool-3"), "old").unwrap();
            }
            unpack_into(&bytes[..], &restored).unwrap();
            let inode = std::fs::metadata(restored.join("store/tool"))
                .unwrap()
                .ino();
            for number in 0..20 {
                let tool = restored.join(format!("modules/deep/tool-{number}"));
                assert_eq!(std::fs::read(&tool).unwrap(), vec![7; size]);
                assert_eq!(std::fs::metadata(&tool).unwrap().ino(), inode);
            }
        }
    }

    fn hostile(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        build(&mut builder);
        builder.into_inner().unwrap()
    }

    fn link_entry(
        builder: &mut tar::Builder<Vec<u8>>,
        kind: tar::EntryType,
        path: &str,
        target: &Path,
    ) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(0);
        header.set_mode(0o644);
        builder
            .append_link(&mut header, path, target)
            .expect("link entry");
    }

    fn file_entry(builder: &mut tar::Builder<Vec<u8>>, path: &str, contents: &[u8]) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(contents.len() as u64);
        header.set_mode(0o644);
        // `append_data` refuses `..`; a hostile archive is not written by us.
        let name = header.as_old_mut();
        name.name[..path.len()].copy_from_slice(path.as_bytes());
        header.set_cksum();
        builder.append(&header, contents).expect("file entry");
    }

    #[test]
    fn hostile_archives_never_write_outside_the_destination() {
        let fixture = fixture();
        let target = fixture.outside.join("private");

        // A link out, then a file written through it.
        let through_link = hostile(|builder| {
            link_entry(builder, tar::EntryType::Symlink, "out", &fixture.outside);
            file_entry(builder, "out/private", b"overwritten");
        });
        // A hard link to an outside file, then a write into that name.
        let hard_link = hostile(|builder| {
            link_entry(builder, tar::EntryType::Link, "hard", &target);
            file_entry(builder, "hard", b"overwritten");
        });
        // A plain `..` entry.
        let parent = hostile(|builder| file_entry(builder, "../victim/private", b"overwritten"));

        for (what, bytes) in [
            ("through a symlink", through_link),
            ("through a hard link", hard_link),
            ("through `..`", parent),
        ] {
            let destination = fixture.workspace.join("restore");
            std::fs::create_dir_all(&destination).unwrap();
            let outcome = unpack_into(bytes.as_slice(), &destination);
            assert_eq!(
                std::fs::read(&target).unwrap(),
                SECRET,
                "an archive wrote outside its destination {what} (unpack: {outcome:?})"
            );
            std::fs::remove_dir_all(&destination).unwrap();
        }

        // A link the workspace already holds is not a way out either.
        let destination = fixture.workspace.join("restore");
        std::fs::create_dir_all(&destination).unwrap();
        symlink(&fixture.outside, destination.join("cache")).unwrap();
        let through_existing =
            hostile(|builder| file_entry(builder, "cache/private", b"overwritten"));
        let outcome = unpack_into(through_existing.as_slice(), &destination);
        assert_eq!(
            std::fs::read(&target).unwrap(),
            SECRET,
            "an archive wrote through a link the destination already held (unpack: {outcome:?})"
        );
    }

    /// A hard link is made to a file that the archive has already put into the
    /// destination, and to nothing else.
    #[test]
    fn a_hard_link_is_made_only_to_a_file_the_archive_brought() {
        type Build = fn(&mut tar::Builder<Vec<u8>>);
        let link = |builder: &mut tar::Builder<Vec<u8>>, path: &str, target: &str| {
            link_entry(builder, tar::EntryType::Link, path, Path::new(target));
        };
        let refused: [(&str, &str, Build); 7] = [
            ("a name to come", "no such file before it", |builder| {
                link_entry(builder, tar::EntryType::Link, "second", Path::new("tool"));
                file_entry(builder, "tool", b"tool");
            }),
            (
                "a file of the workspace",
                "no such file before it",
                |builder| {
                    link_entry(builder, tar::EntryType::Link, "second", Path::new("own"));
                },
            ),
            ("itself", "no such file before it", |builder| {
                link_entry(builder, tar::EntryType::Link, "tool", Path::new("tool"));
            }),
            ("a directory", "it is no file", |builder| {
                directory_entry(builder, "store", 0o755);
                link_entry(builder, tar::EntryType::Link, "second", Path::new("store"));
            }),
            ("a symlink", "a symlink is part", |builder| {
                file_entry(builder, "tool", b"tool");
                link_entry(builder, tar::EntryType::Symlink, "way", Path::new("tool"));
                link_entry(builder, tar::EntryType::Link, "second", Path::new("way"));
            }),
            ("a file in a symlink", "a symlink is part", |builder| {
                directory_entry(builder, "store", 0o755);
                file_entry(builder, "store/tool", b"tool");
                link_entry(builder, tar::EntryType::Symlink, "way", Path::new("store"));
                link_entry(
                    builder,
                    tar::EntryType::Link,
                    "second",
                    Path::new("way/tool"),
                );
            }),
            ("a way up", "not a path inside", |builder| {
                file_entry(builder, "tool", b"tool");
                link_entry(
                    builder,
                    tar::EntryType::Link,
                    "second",
                    Path::new("../tool"),
                );
            }),
        ];
        let fixture = fixture();
        std::fs::write(fixture.workspace.join("own"), "own").unwrap();
        for (what, why, build) in refused {
            let error = unpack_into(&hostile(build)[..], &fixture.workspace).expect_err(what);
            let error = error.to_string();
            assert!(error.contains(why), "{what}: {error}");
            assert!(!fixture.workspace.join("second").exists(), "{what}");
        }
        let absolute = fixture.workspace.join("own");
        let bytes = hostile(|builder| link(builder, "second", absolute.to_str().unwrap()));
        let error = unpack_into(&bytes[..], &fixture.workspace).expect_err("an absolute path");
        assert!(error.to_string().contains("not a path inside"), "{error}");

        // The last entry of a name holds, whatever was there, and one that leads out
        // through a symlink deletes nothing there.
        let bytes = hostile(|builder| {
            file_entry(builder, "tool", b"tool");
            file_entry(builder, "second", b"old");
            link(builder, "second", "./tool");
            link(builder, "tool", "tool");
        });
        let restored = fixture.outside.join("restored");
        unpack_into(&bytes[..], &restored).unwrap();
        assert_eq!(std::fs::read(restored.join("second")).unwrap(), b"tool");
        let bytes = hostile(|builder| {
            file_entry(builder, "tool", b"tool");
            link_entry(builder, tar::EntryType::Symlink, "out", &fixture.outside);
            link(builder, "out/private", "tool");
        });
        unpack_into(&bytes[..], &restored).expect_err("a name outside");
        let private = std::fs::read(fixture.outside.join("private")).unwrap();
        assert_eq!(private, SECRET);
    }

    /// Where nothing can be laid over the workspace, the archive is unpacked right into
    /// it. The files that are there are not the archive's: no hard link is made to them,
    /// and none is replaced through a symlink.
    #[test]
    fn a_hard_link_leaves_the_files_of_the_destination_alone() {
        use std::os::unix::fs::MetadataExt as _;

        let fixture = fixture();
        let destination = fixture.workspace.canonicalize().unwrap();
        std::fs::create_dir(destination.join("real")).unwrap();
        for name in ["own", "tool", "real/own"] {
            std::fs::write(destination.join(name), "of the job").unwrap();
        }
        let link = |builder: &mut tar::Builder<Vec<u8>>, path: &str, target: &str| {
            link_entry(builder, tar::EntryType::Link, path, Path::new(target));
        };
        let unpack = |bytes: Vec<u8>| unpack_tar(&bytes[..], &destination, MOST_CLOSED);

        for target in ["own", "real/own"] {
            let error = unpack(hostile(|builder| link(builder, "second", target)))
                .expect_err(target)
                .to_string();
            assert!(error.contains("no such file before it"), "{error}");
            let own = std::fs::metadata(destination.join(target)).unwrap();
            assert_eq!(own.nlink(), 1, "{target}");
        }

        let error = unpack(hostile(|builder| {
            file_entry(builder, "tool", b"tool");
            link_entry(builder, tar::EntryType::Symlink, "way", Path::new("real"));
            link(builder, "way/own", "tool");
        }))
        .expect_err("a name through a symlink")
        .to_string();
        assert!(error.contains("a symlink leads to it"), "{error}");
        let own = std::fs::read(destination.join("real/own")).unwrap();
        assert_eq!(own, b"of the job");

        // One that the archive has replaced is its own, and so is a link to it.
        unpack(hostile(|builder| {
            file_entry(builder, "tool", b"tool");
            link(builder, "second", "tool");
            link(builder, "own", "second");
        }))
        .unwrap();
        for name in ["tool", "second", "own"] {
            let read = std::fs::read(destination.join(name)).unwrap();
            assert_eq!(read, b"tool", "{name}");
        }
        let file = destination.join("tool");
        assert!(is_the_same_file(&destination.join("own"), &file).unwrap());
        assert!(!is_the_same_file(&destination.join("real/own"), &file).unwrap());
    }

    /// Paths that a symlink is part of may be declared as well as the symlink. No link
    /// in the archive is to a file through it, and one whose own name leads to the file
    /// it is to is that file already.
    #[test]
    fn a_file_declared_through_a_symlink_comes_back() {
        use std::os::unix::fs::MetadataExt as _;

        let fixture = fixture();
        for directory in ["app", "store", "other"] {
            std::fs::create_dir_all(fixture.workspace.join(directory)).unwrap();
        }
        let store = fixture.workspace.join("store");
        std::fs::write(store.join("first"), "of its own").unwrap();
        std::fs::write(store.join("tool"), "tool").unwrap();
        for name in ["other/one", "other/two"] {
            std::fs::hard_link(store.join("tool"), fixture.workspace.join(name)).unwrap();
        }
        symlink("../store", fixture.workspace.join("app/way")).unwrap();
        for (case, declared) in [
            &["app", "store/first", "app/way/tool", "other"][..],
            &["app", "store", "app/way/tool", "other"],
            &["store", "app", "app/way", "other"],
            &["other", "app", "store", "app/way/tool"],
        ]
        .iter()
        .enumerate()
        {
            let bytes = pack(&fixture.workspace, declared).unwrap();
            let restored = fixture.outside.join(format!("restored-{case}"));
            unpack_into(&bytes[..], &restored).unwrap_or_else(|error| panic!("{case}: {error}"));
            for name in ["app/way/tool", "store/tool", "other/one", "other/two"] {
                let read = std::fs::read(restored.join(name)).unwrap();
                assert_eq!(read, b"tool", "{case}: {name}");
            }
            let inode = |name: &str| std::fs::metadata(restored.join(name)).unwrap().ino();
            assert_eq!(inode("other/one"), inode("other/two"), "{case}");
        }
    }

    /// Whoever downloads an artifact unpacks it with the tar of their system, and a
    /// runner of v0.4.6 with the one of the crate, right into the workspace. An archive
    /// of such a runner has every name as a file.
    #[test]
    fn others_unpack_a_linked_file_and_theirs_is_unpacked_here() {
        use std::os::unix::fs::MetadataExt as _;

        let fixture = fixture();
        let size = 200 * 1024;
        std::fs::write(fixture.workspace.join("tool-0"), vec![7; size]).unwrap();
        for number in 1..=10 {
            let name = fixture.workspace.join(format!("tool-{number}"));
            std::fs::hard_link(fixture.workspace.join("tool-0"), name).unwrap();
        }
        let bytes = pack(&fixture.workspace, &["."]).unwrap();
        assert!(bytes.len() < 512 * 1024, "{} bytes", bytes.len());

        let unpacked = |name: &str| {
            let directory = fixture.outside.join(name);
            std::fs::create_dir(&directory).unwrap();
            directory
        };
        let (of_tar, of_the_crate) = (unpacked("tar"), unpacked("crate"));
        let archive = fixture.outside.join("artifact.tar");
        std::fs::write(&archive, &bytes).unwrap();
        let ran = std::process::Command::new("tar")
            .arg("-xf")
            .arg(&archive)
            .arg("-C")
            .arg(&of_tar)
            .output()
            .unwrap();
        assert!(ran.status.success(), "{ran:?}");
        std::fs::write(of_the_crate.join("own"), "of the workspace").unwrap();
        tar::Archive::new(&bytes[..]).unpack(&of_the_crate).unwrap();
        let of_this = fixture.outside.join("this");
        unpack_into(&bytes[..], &of_this).unwrap();
        for directory in [&of_tar, &of_the_crate, &of_this] {
            let names = (0..=10).map(|number| directory.join(format!("tool-{number}")));
            let inodes = names.map(|name| {
                assert_eq!(std::fs::read(&name).unwrap(), vec![7; size]);
                std::fs::metadata(&name).unwrap().ino()
            });
            let inodes = inodes.collect::<std::collections::HashSet<_>>();
            assert_eq!(inodes.len(), 1, "{directory:?}");
        }

        let old = hostile(|builder| {
            builder.follow_symlinks(false);
            builder.append_dir_all(".", &fixture.workspace).unwrap();
        });
        assert!(old.len() > 11 * size);
        let restored = fixture.outside.join("of-old");
        unpack_into(&old[..], &restored).unwrap();
        assert_eq!(std::fs::read(restored.join("tool-10")).unwrap().len(), size);
    }

    /// What an archive says about the next member under one of the headers made
    /// for it: `length` bytes of the letter `a`, none of them held here.
    fn said(kind: tar::EntryType, length: u64) -> impl Read {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(length);
        header.set_cksum();
        io::Cursor::new(header.as_bytes().to_vec()).chain(io::repeat(b'a').take(length))
    }

    /// `outcome` of an archive of which `left` was not read: refused, and early.
    fn assert_refused_early(what: &str, outcome: io::Result<()>, left: u64) {
        const MOST: u64 = 16 * 1024 * 1024;
        let error = outcome.expect_err(what).to_string();
        assert!(LONG - left < MOST, "{what}: read {} bytes", LONG - left);
        assert!(error.contains("before its content"), "{what}: {error}");
    }

    const LONG: u64 = 256 * 1024 * 1024;

    fn directory_entry(builder: &mut tar::Builder<Vec<u8>>, path: &str, mode: u32) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(mode);
        builder.append_data(&mut header, path, io::empty()).unwrap();
    }

    const BLOCK: u64 = 512;

    /// A file of so many blocks with a hole after each, as GNU tar stores it: the
    /// list of the pieces goes on after the header.
    fn in_pieces(path: &str, count: u64) -> Vec<u8> {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::GNUSparse);
        header.set_path(path).unwrap();
        header.set_mode(0o644);
        header.set_size(count * BLOCK);
        let mut pieces = (0..count).map(|nth| nth * 2 * BLOCK).peekable();
        let gnu = header.as_gnu_mut().unwrap();
        gnu.set_real_size((count * 2 - 1) * BLOCK);
        for (place, at) in gnu.sparse.iter_mut().zip(pieces.by_ref()) {
            place.set_offset(at);
            place.set_length(BLOCK);
        }
        gnu.set_is_extended(true);
        header.set_cksum();
        let mut file = header.as_bytes().to_vec();
        while pieces.peek().is_some() {
            let mut list = tar::GnuExtSparseHeader::new();
            for place in &mut list.sparse {
                let Some(at) = pieces.next() else { break };
                place.set_offset(at);
                place.set_length(BLOCK);
            }
            list.set_is_extended(pieces.peek().is_some());
            file.extend(list.as_bytes());
        }
        file.resize(file.len() + (count * BLOCK) as usize, b'p');
        file
    }

    /// Each file has the whole of what may be said about one, whatever was said
    /// about the file before.
    #[test]
    fn a_long_list_of_pieces_is_not_held_against_the_next_file() {
        // Some six megabytes of list, and some three.
        let files = [("first", 250_000), ("second", 130_000)];
        let mut archive = Vec::new();
        for (path, count) in files {
            archive.extend(in_pieces(path, count));
        }
        archive.extend(hostile(|builder| file_entry(builder, "last", b"last")));
        let restored = tempfile::tempdir().unwrap();
        unpack_into(archive.as_slice(), restored.path()).unwrap();
        for (path, count) in files {
            let length = std::fs::metadata(restored.path().join(path)).unwrap().len();
            assert_eq!(length, (count * 2 - 1) * BLOCK, "{path}");
        }
        assert_eq!(
            std::fs::read(restored.path().join("last")).unwrap(),
            b"last"
        );
    }

    /// Of two entries for one directory the later one holds.
    #[test]
    fn artifact_entries_must_match_the_declared_root_exactly() {
        use crate::artifact_files::{read_root, write_root, UnpackBudget};
        for name in [
            "other/file",
            "A/B/C/file",
            "A/B/C/closed",
            "a/b/C/link",
            "a/bc/file",
            "A/B",
        ] {
            let bytes = hostile(|builder| {
                write_root(builder, &["a/b/c".into()], |_| false).unwrap();
                directory_entry(builder, "a/b/c", 0o755);
                file_entry(builder, "a/b/c/keep", b"data");
                match name {
                    "A/B/C/closed" | "A/B" => directory_entry(builder, name, 0o555),
                    "a/b/C/link" => link_entry(
                        builder,
                        tar::EntryType::Symlink,
                        name,
                        Path::new("../../.."),
                    ),
                    _ => file_entry(builder, name, b"ignored"),
                }
            });
            let root = read_root(bytes.as_slice()).unwrap();
            assert_eq!(root, Path::new("a/b/c"));
            for portable in [false, true] {
                let dst = tempfile::tempdir().unwrap();
                let result = unpack_part_for_test(
                    portable,
                    &bytes,
                    &root,
                    dst.path(),
                    &mut UnpackBudget::for_step(None),
                );
                let error = result.expect_err(name);
                assert_eq!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied,
                    "{name}: {error}"
                );
                assert!(error.to_string().contains(name), "{error}");
                assert!(!dst.path().join("keep").exists());
            }
        }
    }

    fn unpack_part_for_test(
        portable: bool,
        bytes: &[u8],
        root: &Path,
        workspace: &Path,
        budget: &mut crate::artifact_files::UnpackBudget,
    ) -> io::Result<()> {
        let stop = &Stop::default();
        if portable {
            unpack_artifact_part_portable(bytes, root, workspace, Path::new(""), budget, stop)
        } else {
            unpack_artifact_part(bytes, root, workspace, Path::new(""), budget, stop)
        }
    }

    #[test]
    fn directory_replacement_never_removes_a_link_through_a_parent_link() {
        for mode in [0o755, 0o555] {
            let bytes = hostile(|builder| {
                link_entry(
                    builder,
                    tar::EntryType::Symlink,
                    "a/b/up",
                    Path::new("../.."),
                );
                link_entry(builder, tar::EntryType::Symlink, "x", Path::new("target"));
                directory_entry(builder, "a/b/up/x", mode);
            });
            for artifact in [false, true] {
                let dst = tempfile::tempdir().unwrap();
                let destination = dst.path().canonicalize().unwrap();
                let result = if artifact {
                    unpack_tar_artifact(
                        bytes.as_slice(),
                        &destination,
                        Path::new(""),
                        MOST_CLOSED,
                        &mut crate::artifact_files::UnpackBudget::for_step(None),
                        &Stop::default(),
                        None,
                    )
                    .map(|_| ())
                } else {
                    unpack_tar(bytes.as_slice(), &destination, MOST_CLOSED)
                };
                assert_eq!(
                    std::fs::read_link(destination.join("x")).unwrap(),
                    Path::new("target")
                );
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
            }
        }
    }

    #[test]
    fn directory_replacement_still_replaces_the_leaf_link() {
        let bytes = hostile(|builder| {
            link_entry(builder, tar::EntryType::Symlink, "a/x", Path::new("target"));
            directory_entry(builder, "a/x", 0o755);
            file_entry(builder, "a/x/file", b"ok");
        });
        for artifact in [false, true] {
            let dst = tempfile::tempdir().unwrap();
            if artifact {
                unpack_artifact_part(
                    bytes.as_slice(),
                    Path::new(""),
                    dst.path(),
                    Path::new(""),
                    &mut crate::artifact_files::UnpackBudget::for_step(None),
                    &Stop::default(),
                )
                .unwrap();
            } else {
                unpack_into(bytes.as_slice(), dst.path()).unwrap();
            }
            assert_eq!(std::fs::read(dst.path().join("a/x/file")).unwrap(), b"ok");
            assert!(!dst.path().join("a/target").exists());
        }
    }

    #[test]
    fn a_directory_named_again_is_as_it_was_said_last() {
        use std::os::unix::fs::PermissionsExt as _;
        for (modes, last) in [
            ([0o555, 0o755], 0o755),
            ([0o755, 0o555], 0o555),
            ([0o500, 0o555], 0o555),
        ] {
            let archive = hostile(|builder| {
                directory_entry(builder, "twice/", modes[0]);
                file_entry(builder, "twice/file", b"within");
                directory_entry(builder, "./twice", modes[1]);
            });
            let restored = tempfile::tempdir().unwrap();
            unpack_into(archive.as_slice(), restored.path()).unwrap();
            let path = restored.path().join("twice");
            let is = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(is, last, "{modes:?}");
            assert_eq!(std::fs::read(path.join("file")).unwrap(), b"within");
        }
    }

    /// What honest archives say: paths as long as a system takes, attributes of
    /// tens of kilobytes, and a file in more pieces than a short list has.
    #[test]
    fn an_archive_may_say_what_a_real_one_does() {
        use std::os::unix::fs::PermissionsExt as _;
        const PIECES: u64 = 60_000;
        let long = vec!["d".repeat(200); 15].join("/");
        let mut archive = hostile(|builder| {
            directory_entry(builder, "closed", 0o555);
            directory_entry(builder, "closed/inner", 0o500);
            builder
                .append_pax_extensions([(
                    "SCHILY.xattr.user.note",
                    vec![b'a'; 64 * 1024].as_slice(),
                )])
                .unwrap();
            file_entry(builder, "closed/inner/file", b"within");
            for nth in 0..3 {
                let mut header = tar::Header::new_gnu();
                header.set_size(4);
                header.set_mode(0o644);
                let path = format!("{long}/file-{nth}");
                builder
                    .append_data(&mut header, path, &b"long"[..])
                    .unwrap();
            }
        });
        archive.truncate(archive.len() - 1024);
        archive.extend(in_pieces("pieces", PIECES));
        let last = hostile(|builder| file_entry(builder, "last", b"last"));
        archive.extend(last);

        let restored = tempfile::tempdir().unwrap();
        unpack_into(archive.as_slice(), restored.path()).unwrap();
        let read = |path: &str| std::fs::read(restored.path().join(path)).unwrap();
        assert_eq!(read(&format!("{long}/file-2")), b"long");
        assert_eq!(read("last"), b"last");
        let pieces = read("pieces");
        assert_eq!(pieces.len() as u64, (PIECES * 2 - 1) * BLOCK);
        assert!(pieces.ends_with(&[b'p'; BLOCK as usize]));
        assert_eq!(
            pieces.iter().filter(|byte| **byte == b'p').count() as u64,
            PIECES * BLOCK
        );
        assert_eq!(read("closed/inner/file"), b"within");
        for (path, mode) in [("closed", 0o555), ("closed/inner", 0o500)] {
            let path = restored.path().join(path);
            let is = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(is & 0o777, mode, "{}", path.display());
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// A directory nobody may write to waits in memory until everything is in it.
    /// Any other is made at once.
    #[test]
    fn only_so_many_directories_wait_to_be_closed() {
        const ROOM: usize = 256 * 1024;
        let unpacked = |mode, directories: usize, note: usize| {
            let archive = hostile(|builder| {
                for nth in 0..directories {
                    let note = vec![b'a'; note];
                    builder
                        .append_pax_extensions([("comment", note.as_slice())])
                        .unwrap();
                    directory_entry(builder, &format!("directory-{nth}"), mode);
                }
            });
            let restored = tempfile::tempdir().unwrap();
            unpack_tar(archive.as_slice(), restored.path(), ROOM)?;
            io::Result::Ok(std::fs::read_dir(restored.path())?.count())
        };
        assert_eq!(unpacked(0o755, 1000, 1).unwrap(), 1000);
        assert_eq!(unpacked(0o755, 10, 64 * 1024).unwrap(), 10);
        assert_eq!(unpacked(0o555, 10, 1).unwrap(), 10);
        for (directories, note) in [(1000, 1), (10, 64 * 1024)] {
            let error = unpacked(0o555, directories, note).unwrap_err().to_string();
            assert!(error.contains("too many directories"), "{error}");
        }
    }

    /// A long name, a long link and the extended attributes are held in memory
    /// before anything can be made of them.
    #[test]
    fn an_archive_says_only_so_much_about_a_file() {
        for kind in [
            tar::EntryType::GNULongName,
            tar::EntryType::GNULongLink,
            tar::EntryType::XHeader,
        ] {
            let restored = tempfile::tempdir().unwrap();
            let mut archive = said(kind, LONG).take(LONG);
            let outcome = unpack_into(&mut archive, restored.path());
            assert_refused_early(&format!("{kind:?}"), outcome, archive.limit());
        }
    }

    /// Reading a FIFO waits for whoever writes to it, and nobody does: the
    /// archive names it and never opens it.
    #[test]
    fn a_fifo_in_the_workspace_is_never_opened() {
        let fixture = fixture();
        let dist = fixture.workspace.join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(dist.join("app.bin"), b"built").unwrap();
        for fifo in [dist.join("pipe"), fixture.workspace.join("pipe")] {
            let made = std::process::Command::new("mkfifo").arg(fifo).status();
            assert!(made.unwrap().success());
        }
        let workspace = fixture.workspace.clone();
        let (done, packed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut archive = WorkspaceArchive::new(&workspace, Vec::new()).unwrap();
            let alone = archive.append_declared(&lines(&["pipe"])).unwrap();
            let within = archive.append_declared(&lines(&["dist"])).unwrap();
            let size = crate::directory_size(&workspace);
            let _gone = done.send((alone, within, size, archive.finish().unwrap()));
        });
        let (alone, within, size, bytes) = packed
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the walk waits for a FIFO");

        assert_eq!(alone, Kept::Nothing, "a FIFO is not something to hand over");
        assert_eq!(within, Kept::Files);
        assert_eq!(size, Some(5));
        let kinds: Vec<_> = entries(&bytes)
            .into_iter()
            .map(|(path, kind, ..)| (path, kind))
            .collect();
        assert!(
            kinds.contains(&("dist/pipe".into(), tar::EntryType::Fifo)),
            "{kinds:?}"
        );
        assert!(
            kinds.contains(&("dist/app.bin".into(), tar::EntryType::Regular)),
            "{kinds:?}"
        );
    }

    /// A tar has no way to say "socket". A daemon that left one in a cached
    /// directory does not cost the job the files beside it.
    #[test]
    fn a_socket_in_the_workspace_is_left_out() {
        let fixture = fixture();
        let dist = fixture.workspace.join("dist");
        std::fs::create_dir_all(dist.join("inner")).unwrap();
        std::fs::write(dist.join("app.bin"), b"built").unwrap();
        std::fs::write(dist.join("inner/z.txt"), b"beside it").unwrap();
        for socket in ["daemon.sock", "inner/daemon.sock"] {
            std::os::unix::net::UnixListener::bind(dist.join(socket)).unwrap();
        }

        let bytes = pack(&fixture.workspace, &["dist"]).expect("a socket fails the archive");
        let mut files: Vec<_> = entries(&bytes)
            .into_iter()
            .filter(|(_, kind, ..)| *kind != tar::EntryType::Directory)
            .map(|(path, _, _, contents)| (path, contents))
            .collect();
        files.sort();
        assert_eq!(
            files,
            [
                ("dist/app.bin".to_string(), b"built".to_vec()),
                ("dist/inner/z.txt".to_string(), b"beside it".to_vec()),
            ]
        );
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use crate::artifact_files::UnpackBudget;

    #[cfg(windows)]
    #[test]
    fn directory_replacement_removes_a_junction_without_touching_its_target() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("target")).unwrap();
        std::fs::write(dir.path().join("target/keep"), b"keep").unwrap();
        assert!(std::process::Command::new("cmd")
            .current_dir(dir.path())
            .args(["/d", "/c", "mklink", "/J", "alias", "target"])
            .status()
            .unwrap()
            .success());
        let mut builder = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_size(0);
        builder.append_data(&mut h, "alias", io::empty()).unwrap();
        unpack_into(builder.into_inner().unwrap().as_slice(), dir.path()).unwrap();
        let meta = std::fs::symlink_metadata(dir.path().join("alias")).unwrap();
        assert!(meta.is_dir() && !portable_link(&meta));
        assert_eq!(
            std::fs::read(dir.path().join("target/keep")).unwrap(),
            b"keep"
        );
    }

    #[cfg(unix)]
    fn restore(
        portable: bool,
        workspace: &Path,
        link: Option<&Path>,
        child: bool,
    ) -> io::Result<()> {
        let links = link.map(|target| ("alias", target));
        restore_links(portable, workspace, links.as_slice(), child)
    }

    #[cfg(unix)]
    fn restore_links(
        portable: bool,
        workspace: &Path,
        links: &[(&str, &Path)],
        child: bool,
    ) -> io::Result<()> {
        let mut archive = tar::Builder::new(Vec::new());
        for &(name, target) in links {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_mode(0o777);
            h.set_size(0);
            archive.append_link(&mut h, name, target).unwrap();
        }
        if child {
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o644);
            h.set_size(1);
            archive
                .append_data(&mut h, "alias/config", &b"x"[..])
                .unwrap();
        }
        let bytes = archive.into_inner().unwrap();
        let budget = &mut UnpackBudget::for_step(None);
        let stop = &Stop::default();
        if portable {
            unpack_portable(
                &bytes[..],
                Path::new(""),
                workspace,
                Path::new(""),
                budget,
                stop,
                Some(&Default::default()),
            )
        } else {
            unpack_cache(&Default::default(), &bytes[..], workspace, budget, stop)
        }
    }

    #[cfg(unix)]
    #[test]
    fn cache_links_keep_external_targets_but_never_write_through_them() {
        for portable in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let workspace = dir.path().join("job");
            let outside = dir.path().join("outside");
            std::fs::create_dir(&workspace).unwrap();
            std::fs::create_dir(&outside).unwrap();
            for target in [
                Path::new("/usr/bin/python3"),
                Path::new("../outside"),
                outside.as_path(),
            ] {
                restore(portable, &workspace, Some(target), false).unwrap();
                assert_eq!(std::fs::read_link(workspace.join("alias")).unwrap(), target);
                assert!(restore(portable, &workspace, None, true).is_err());
                assert!(!outside.join("config").exists());
                std::fs::remove_file(workspace.join("alias")).unwrap();
            }
            assert!(restore(portable, &workspace, Some(&outside), true).is_err());
            assert!(!outside.join("config").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn cache_keeps_links_but_does_not_overlay_git_through_them() {
        for portable in [false, true] {
            let workspace = tempfile::tempdir().unwrap();
            let workspace = workspace.path().canonicalize().unwrap();
            let git = workspace.join(".git");
            std::fs::create_dir(&git).unwrap();
            std::fs::write(git.join("config"), b"original").unwrap();
            for links in [
                &[("inner", Path::new(".git")), ("alias", Path::new("inner"))][..],
                &[("alias", Path::new("inner")), ("inner", Path::new(".git"))],
                &[("alias", git.as_path())],
                &[("alias", Path::new("/workspace/.git"))],
            ] {
                restore_links(portable, &workspace, links, false).unwrap();
                for &(name, target) in links {
                    assert_eq!(std::fs::read_link(workspace.join(name)).unwrap(), target);
                }
                let result = restore(portable, &workspace, None, true);
                assert_eq!(std::fs::read(git.join("config")).unwrap(), b"original");
                assert!(result.is_err(), "portable={portable}: {links:?}");
                for &(name, _) in links {
                    std::fs::remove_file(workspace.join(name)).unwrap();
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn cache_overlay_never_writes_through_an_existing_git_alias() {
        for portable in [false, true] {
            let workspace = tempfile::tempdir().unwrap();
            let git = workspace.path().join(".git");
            std::fs::create_dir(&git).unwrap();
            std::os::unix::fs::symlink(".git", workspace.path().join("inner")).unwrap();
            std::os::unix::fs::symlink("inner", workspace.path().join("alias")).unwrap();
            let result = restore(portable, workspace.path(), None, true);
            assert!(!git.join("config").exists(), "portable={portable}");
            assert!(result.is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn cache_skips_fifos_and_still_restores_the_directory() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("data"), b"file").unwrap();
        for name in ["pipe1", "pipe2"] {
            assert!(std::process::Command::new("mkfifo")
                .arg(src.path().join(name))
                .status()
                .unwrap()
                .success());
        }
        let mut archive = WorkspaceArchive::new(src.path(), Vec::new())
            .unwrap()
            .for_cache(&Default::default());
        archive.append_declared(&[".".into()]).unwrap();
        let bytes = archive.finish().unwrap();
        unpack_cache(
            &Default::default(),
            &bytes[..],
            dst.path(),
            &mut UnpackBudget::for_step(None),
            &Stop::default(),
        )
        .unwrap();
        assert_eq!(std::fs::read(dst.path().join("data")).unwrap(), b"file");
        assert!(!dst.path().join("pipe1").exists());
        assert!(!dst.path().join("pipe2").exists());
    }

    #[test]
    fn cache_does_not_transfer_git_or_exceed_the_download_budget() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        for (dir, bytes) in [(&src, "before"), (&dst, "after")] {
            std::fs::create_dir(dir.path().join(".git")).unwrap();
            std::fs::write(dir.path().join(".git/config"), bytes).unwrap();
        }
        std::fs::write(src.path().join(".lock"), b"1234").unwrap();
        let archive = |cache: bool| {
            let mut out = WorkspaceArchive::new(src.path(), Vec::new()).unwrap();
            if cache {
                out = out.for_cache(&Default::default());
            }
            out.append_declared(&[".".into()]).unwrap();
            out.finish().unwrap()
        };
        let packed = archive(true);
        assert!(tar::Archive::new(&packed[..])
            .entries()
            .unwrap()
            .all(|e| !root_git(&e.unwrap().path().unwrap())));
        let stop = Stop::default();
        for (bytes, skipped) in [(&packed, false), (&archive(false), true)] {
            let notice = super::CacheNotice::default();
            unpack_cache(
                &notice,
                &bytes[..],
                dst.path(),
                &mut UnpackBudget::for_step(None),
                &stop,
            )
            .unwrap();
            assert_eq!(notice.warning().is_some(), skipped);
            assert_eq!(
                std::fs::read(dst.path().join(".git/config")).unwrap(),
                b"after"
            );
            assert_eq!(std::fs::read(dst.path().join(".lock")).unwrap(), b"1234");
        }
        let mut budget = UnpackBudget::for_step(Some(3));
        assert!(unpack_cache(
            &Default::default(),
            &packed[..],
            dst.path(),
            &mut budget,
            &stop
        )
        .unwrap_err()
        .to_string()
        .contains("size limit"));
        let mut budget = UnpackBudget::for_step(None);
        budget.entries_left = 0;
        assert!(unpack_cache(
            &Default::default(),
            &packed[..],
            dst.path(),
            &mut budget,
            &stop
        )
        .unwrap_err()
        .to_string()
        .contains("entries"));
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(0);
        header.set_entry_type(tar::EntryType::Fifo);
        tar.append_data(&mut header, "pipe", io::empty()).unwrap();
        let archive = tar.into_inner().unwrap();
        let error = unpack_cache(
            &Default::default(),
            &archive[..],
            dst.path(),
            &mut UnpackBudget::for_step(None),
            &stop,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("cache entry") && error.contains("unsupported"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn cache_cleanup_waits_for_canceled_unpack() {
        let workspace = tempfile::tempdir().unwrap();
        let target = workspace.path().to_owned();
        let work = crate::work_lock::WorkLock::new(None, ());
        let (entered, started) = tokio::sync::oneshot::channel();
        let (resume, go) = std::sync::mpsc::channel();
        let caller = tokio::spawn(work.clone().scope(async move {
            let stopping = crate::packing::StopOnDrop::default();
            let stop = stopping.stop();
            crate::work_lock::run_blocking(move || {
                let mut tar = tar::Builder::new(Vec::new());
                let mut header = tar::Header::new_gnu();
                header.set_mode(0o644);
                header.set_size(65536);
                tar.append_data(&mut header, "payload", io::repeat(1).take(65536))
                    .unwrap();
                let mut bytes = io::Cursor::new(tar.into_inner().unwrap());
                let mut entered = Some(entered);
                let read = move |buf: &mut [u8]| {
                    if bytes.position() >= 512 {
                        if let Some(entered) = entered.take() {
                            entered.send(()).unwrap();
                            go.recv().unwrap();
                        }
                    }
                    bytes.read(buf)
                };
                struct Reader<F>(F);
                impl<F: FnMut(&mut [u8]) -> io::Result<usize>> Read for Reader<F> {
                    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                        (self.0)(buf)
                    }
                }
                unpack_cache(
                    &Default::default(),
                    Reader(read),
                    &target,
                    &mut UnpackBudget::for_step(None),
                    &stop,
                )
            })
            .await
        }));
        started.await.unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), work.drain())
                .await
                .is_err()
        );
        resume.send(()).unwrap();
        work.drain().await;
        assert!(!workspace.path().join("payload").exists());
    }
}
