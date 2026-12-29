//! Files in a directory a job writes to while its runner does.
//!
//! The runner is on the other side of a container's mount: a name in there may
//! stand for something else than a moment ago, and a link in there is followed
//! on the runner's own machine. So nothing here looks at a path and then uses
//! it. A directory is held open, every name is looked up in the open directory,
//! one at a time and never through a link by the system, and what a file is
//! gets asked of the open file.
//!
//! A link that leads to another place in the same directory is followed, by
//! [`Directory::find`], which reads it and goes where it leads itself.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

#[cfg(not(unix))]
pub(crate) use fallback as system;
#[cfg(unix)]
pub(crate) use unix as system;

pub(crate) use system::Directory;

impl Directory {
    /// The bytes of the regular file `name`, at most `most` of them; `None`
    /// when there is no such name.
    pub(crate) fn read(&self, name: &str, most: u64) -> io::Result<Option<Vec<u8>>> {
        let Some(file) = self.open_file(name)? else {
            return Ok(None);
        };
        let size = file.metadata()?.len();
        let mut bytes = Vec::new();
        if size <= most {
            file.take(most + 1).read_to_end(&mut bytes)?;
        }
        let size = size.max(bytes.len() as u64);
        if size > most {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("it is {size} bytes, more than the {most} it may be"),
            ));
        }
        Ok(Some(bytes))
    }

    /// Make the file `name`, which must not be there, not even as a link.
    pub(crate) fn create(&self, name: &str, contents: &[u8]) -> io::Result<()> {
        self.create_file(name)?.write_all(contents)
    }
}

fn not_regular() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "it is not a regular file")
}

fn is_link() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "it is a link")
}

fn regular(file: File) -> io::Result<File> {
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(not_regular())
    }
}

/// What a runner keeps in a directory beside the workspace of a job: the files
/// of its steps, and an archive while it is unpacked. Each is removed when it
/// has served; what is left when the runner was killed is for whoever removes
/// the workspace.
pub const BESIDE_A_WORKSPACE: [&str; 2] = [STEPS, UNPACKED];

const STEPS: &str = ".steps";
const UNPACKED: &str = ".unpacked";

/// Where the runner keeps the files of the steps of the job in `workspace`.
pub(crate) fn steps_beside(workspace: &Path) -> PathBuf {
    beside(workspace, STEPS)
}

pub(crate) fn unpacked_beside(directory: &Path) -> PathBuf {
    beside(directory, UNPACKED)
}

fn beside(directory: &Path, suffix: &str) -> PathBuf {
    let mut name = directory
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(suffix);
    directory.with_file_name(name)
}

/// Delete what a runner that was killed left beside `workspace`.
pub fn remove_beside(workspace: &Path) -> io::Result<()> {
    // One that stays does not keep the others.
    BESIDE_A_WORKSPACE
        .iter()
        .map(|suffix| remove(&beside(workspace, suffix)))
        .fold(Ok(()), Result::and)
}

/// Delete `path` with all it holds, following no link. Directories to any depth
/// go, and those their owner may not write to, which [`std::fs::remove_dir_all`]
/// leaves. Nothing there is not an error. What cannot be deleted, and what is
/// mounted there, does not keep the rest: the error names the first of it.
pub fn remove(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_dir() => return absent_is_done(std::fs::remove_file(path)),
        Ok(_) => {}
        // Nothing is in what is no directory either.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(())
        }
        Err(error) => return Err(error),
    }
    absent_is_done(system::remove_tree(path))
}

/// What is to be deleted may be gone: somebody else deletes it too.
fn absent_is_done(deleted: io::Result<()>) -> io::Result<()> {
    match deleted {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(unix)]
pub(crate) mod unix {
    use std::collections::VecDeque;
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io;
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd as _;
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    use std::path::{Component, Path, PathBuf};

    use rustix::fs::{AtFlags, FileType, Mode, OFlags, Stat};
    use rustix::io::Errno;

    /// How many links one name may lead through, as many as Linux allows.
    const MOST_LINKS: usize = 40;

    /// How deep a tree may be: a directory is held open for each level.
    pub(crate) const MOST_LEVELS: usize = 256;

    /// How deep any number of trees may be walked at a time.
    const FEW_LEVELS: usize = 32;

    /// Held by the one that walks deeper than [`FEW_LEVELS`].
    static DEEP: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// To be held by a walk while it is on `level` or below, when that is where the
    /// deep part of a tree begins. A process may have a thousand files open, and a
    /// few trees of [`MOST_LEVELS`], which any job may leave, would take them all.
    /// So the deep part is one tree's at a time, and a usual one waits for none.
    pub(crate) fn wait_to_go_deep(level: usize) -> Option<std::sync::MutexGuard<'static, ()>> {
        (level == FEW_LEVELS).then(|| {
            DEEP.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
    }

    /// A directory that is open. What it is called may change; it stays the
    /// same directory.
    pub(crate) struct Directory(File);

    /// What a path leads to.
    pub(crate) enum Found {
        Directory(Directory),
        File(File),
        /// A pipe, a socket or a device.
        Other,
    }

    /// Why a path leads to nothing this may use.
    pub(crate) enum NotFound {
        /// There is nothing by that name.
        Absent,
        /// A link in it leads out of the directory: to this place.
        Outside(PathBuf),
        Error(io::Error),
    }

    impl From<Errno> for NotFound {
        fn from(error: Errno) -> Self {
            match error {
                Errno::NOENT | Errno::NOTDIR => Self::Absent,
                error => Self::Error(error.into()),
            }
        }
    }

    impl From<io::Error> for NotFound {
        fn from(error: io::Error) -> Self {
            match error.kind() {
                io::ErrorKind::NotFound => Self::Absent,
                _ => Self::Error(error),
            }
        }
    }

    impl Directory {
        /// Open the directory at `path`. What leads to it is the runner's own;
        /// the directory itself may not be a link.
        pub(crate) fn open(path: &Path) -> io::Result<Self> {
            open_directory(rustix::fs::CWD, path.as_os_str())
                .map_err(io::Error::from)
                .map(Self)
        }

        /// Open the directory at `path`, raising its owner permissions to `0o700`
        /// first if `open` answers `EACCES` (e.g. a `0o000`/`0o111` directory in
        /// the runner's private `.unpacked` staging area).
        pub(crate) fn open_unpacked(path: &Path) -> io::Result<Self> {
            open_closed(rustix::fs::CWD, path.as_os_str(), |_| Ok(false))
        }

        /// Move `from` (which may be a read-only or `0o000` directory inside the
        /// runner's private staging area) to `to`, restoring its original mode
        /// afterwards.
        pub(crate) fn rename_directory(from: &Path, to: &Path) -> io::Result<()> {
            let original = Mode::from_raw_mode(
                rustix::fs::statat(rustix::fs::CWD, from.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)?
                    .st_mode,
            );
            let (directory, restore) = match Self::open(from) {
                Ok(directory) => {
                    let closed = directory.open_up()?;
                    (directory, closed)
                }
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    let directory = open_closed(rustix::fs::CWD, from.as_os_str(), |_| Ok(false))?;
                    (directory, Some(original))
                }
                Err(error) => return Err(error),
            };
            let moved = std::fs::rename(from, to);
            if let Some(mode) = restore {
                let restored = rustix::fs::fchmod(&directory.0, mode);
                if moved.is_ok() {
                    restored?;
                }
            }
            moved
        }

        pub(super) fn open_file(&self, name: &str) -> io::Result<Option<File>> {
            match self.open_regular(OsStr::new(name)) {
                Err(Errno::NOENT) => Ok(None),
                Err(Errno::LOOP | Errno::MLINK) => Err(super::is_link()),
                // What opening a socket answers.
                Err(Errno::NXIO | Errno::OPNOTSUPP) => Err(super::not_regular()),
                Err(error) => Err(error.into()),
                Ok(file) => super::regular(file).map(Some),
            }
        }

        pub(super) fn create_file(&self, name: &str) -> io::Result<File> {
            rustix::fs::openat(
                &self.0,
                name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o666),
            )
            .map(File::from)
            .map_err(io::Error::from)
        }

        /// Open what may be a regular file. A pipe with nobody at its other end
        /// is opened too, rather than waited for.
        fn open_regular(&self, name: &OsStr) -> Result<File, Errno> {
            rustix::fs::openat(
                &self.0,
                name,
                OFlags::RDONLY
                    | OFlags::NOFOLLOW
                    | OFlags::NONBLOCK
                    | OFlags::NOCTTY
                    | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map(File::from)
        }

        /// The directory `name` in this one, not through a link.
        pub(crate) fn directory(&self, name: &OsStr) -> Result<Self, Errno> {
            open_directory(&self.0, name).map(Self)
        }

        /// The file `name` in this one, not through a link; `None` for what is
        /// not a regular file.
        pub(crate) fn file(&self, name: &OsStr) -> io::Result<Option<File>> {
            match self.open_regular(name) {
                Ok(file) if file.metadata()?.is_file() => Ok(Some(file)),
                Ok(_) | Err(Errno::LOOP | Errno::MLINK | Errno::NXIO | Errno::OPNOTSUPP) => {
                    Ok(None)
                }
                Err(error) => Err(error.into()),
            }
        }

        pub(crate) fn metadata(&self) -> io::Result<std::fs::Metadata> {
            self.0.metadata()
        }

        /// What `name` is, a link itself and not what it leads to.
        pub(crate) fn stat(&self, name: &OsStr) -> Result<Stat, Errno> {
            rustix::fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)
        }

        pub(crate) fn link(&self, name: &OsStr) -> Result<PathBuf, Errno> {
            rustix::fs::readlinkat(&self.0, name, Vec::new())
                .map(|target| PathBuf::from(OsString::from_vec(target.into_bytes())))
        }

        /// What the directory holds.
        pub(crate) fn names(&self) -> io::Result<Vec<OsString>> {
            let mut names = Vec::new();
            for entry in rustix::fs::Dir::read_from(&self.0)? {
                let entry = entry?;
                let name = OsStr::from_bytes(entry.file_name().to_bytes());
                if name != "." && name != ".." {
                    names.push(name.to_os_string());
                }
            }
            Ok(names)
        }

        /// Move the directory `name` to `to` under `new`, where there may be
        /// nothing yet. Should something be put there meanwhile, only an empty
        /// directory gives way to it.
        pub(crate) fn move_to(&self, name: &str, to: &Self, new: &str) -> io::Result<()> {
            match to.stat(OsStr::new(new)) {
                Err(Errno::NOENT) => Ok(self.rename(OsStr::new(name), to, OsStr::new(new))?),
                Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
                Err(error) => Err(error.into()),
            }
        }

        /// Move `name` to `to` under `new`, in the place of a file, a link or an
        /// empty directory that is there.
        fn rename(&self, name: &OsStr, to: &Self, new: &OsStr) -> Result<(), Errno> {
            rustix::fs::renameat(&self.0, name, &to.0, new)
        }

        /// Whether `name` is a directory, and not a link to one.
        fn has_directory(&self, name: &OsStr) -> io::Result<bool> {
            match self.stat(name) {
                Ok(stat) => Ok(FileType::from_raw_mode(stat.st_mode) == FileType::Directory),
                Err(Errno::NOENT) => Ok(false),
                Err(error) => Err(error.into()),
            }
        }

        /// Delete `name`, if it is there still.
        fn unlink(&self, name: &OsStr, flags: AtFlags) -> io::Result<()> {
            super::absent_is_done(rustix::fs::unlinkat(&self.0, name, flags).map_err(Into::into))
        }

        /// Let the owner list, enter and write to the directory. What it allowed
        /// before, when that was less.
        fn open_up(&self) -> io::Result<Option<Mode>> {
            let mode = Mode::from_raw_mode(rustix::fs::fstat(&self.0)?.st_mode);
            if mode.contains(Mode::RWXU) {
                return Ok(None);
            }
            rustix::fs::fchmod(&self.0, mode | Mode::RWXU)?;
            Ok(Some(mode))
        }

        /// Where `path` leads from here, through links too as long as they stay
        /// in the directory. `names` are what the directory is called: a link may
        /// spell one out.
        pub(crate) fn find(&self, path: &Path, names: &[&Path]) -> Result<Found, NotFound> {
            self.resolve(path, names, false)
        }

        fn resolve(&self, path: &Path, names: &[&Path], overlay: bool) -> Result<Found, NotFound> {
            let mut entered: Vec<Self> = Vec::new();
            let mut left: VecDeque<OsString> = VecDeque::new();
            let mut links = 0;
            queue(&mut left, path);
            while let Some(name) = left.pop_front() {
                if name == ".." {
                    if entered.pop().is_none() {
                        return Err(NotFound::Outside(PathBuf::from("..")));
                    }
                    continue;
                }
                // Check after each link expansion, including absolute links and "..".
                if overlay && entered.is_empty() && name.eq_ignore_ascii_case(".git") {
                    return Err(git_destination().into());
                }
                let here = entered.last().unwrap_or(self);
                match here.directory(&name) {
                    Ok(_) if entered.len() == MOST_LEVELS => {
                        return Err(too_deep().into());
                    }
                    Ok(directory) => {
                        entered.push(directory);
                        continue;
                    }
                    Err(Errno::NOTDIR | Errno::LOOP | Errno::MLINK) => {}
                    Err(error) => return Err(error.into()),
                }
                let target = match here.link(&name) {
                    Ok(target) => target,
                    // Not a link, so not a directory either.
                    Err(Errno::INVAL) if left.is_empty() => {
                        return Ok(match here.file(&name)? {
                            Some(file) => Found::File(file),
                            None => Found::Other,
                        })
                    }
                    Err(Errno::INVAL) => return Err(NotFound::Absent),
                    Err(error) => return Err(error.into()),
                };
                links += 1;
                if links > MOST_LINKS {
                    return Err(io::Error::from(Errno::LOOP).into());
                }
                if target.is_absolute() {
                    let Some(inside) = names.iter().find_map(|name| target.strip_prefix(name).ok())
                    else {
                        return Err(NotFound::Outside(target));
                    };
                    entered.clear();
                    queue(&mut left, inside);
                } else {
                    queue(&mut left, &target);
                }
            }
            Ok(Found::Directory(match entered.pop() {
                Some(directory) => directory,
                // Opened anew: a copy of the handle has its position too, though
                // `names` does not go by that.
                None => self.directory(OsStr::new("."))?,
            }))
        }
    }

    /// Put the names of `path` before what is `left`.
    fn queue(left: &mut VecDeque<OsString>, path: &Path) {
        for component in path.components().rev() {
            match component {
                Component::Normal(name) => left.push_front(name.to_os_string()),
                Component::ParentDir => left.push_front("..".into()),
                Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            }
        }
    }

    fn open_directory(at: impl AsFd, name: &OsStr) -> Result<File, Errno> {
        rustix::fs::openat(
            at,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(File::from)
    }

    /// Whether `error` says that there is no directory by a name.
    pub(crate) fn is_no_directory(error: Errno) -> bool {
        matches!(
            error,
            Errno::NOENT | Errno::NOTDIR | Errno::LOOP | Errno::MLINK
        )
    }

    pub(crate) fn too_deep() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("it has more than {MOST_LEVELS} directories in one another"),
        )
    }

    /// Move all that `from` holds, which nobody else works in, to the place in
    /// `root` that `path` leads to.
    ///
    /// A directory that is there already keeps its mode and what it holds beside;
    /// one that is not is moved as it is. `names` as in [`Directory::find`].
    pub(crate) fn lay_over(from: &Directory, root: &Directory, names: &[&Path]) -> io::Result<()> {
        lay_level(from, root, root, names, &mut PathBuf::new(), 0)
    }

    fn lay_level(
        from: &Directory,
        to: &Directory,
        root: &Directory,
        names: &[&Path],
        path: &mut PathBuf,
        level: usize,
    ) -> io::Result<()> {
        if level == MOST_LEVELS {
            return Err(too_deep());
        }
        let _deep = wait_to_go_deep(level);
        from.open_up()?;
        for name in from.names()? {
            path.push(&name);
            lay_one(from, to, root, names, &name, path, level).map_err(|error| at(path, error))?;
            path.pop();
        }
        Ok(())
    }

    fn git_destination() -> io::Error {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot unpack into the workspace .git",
        )
    }

    fn lay_one(
        from: &Directory,
        to: &Directory,
        root: &Directory,
        names: &[&Path],
        name: &OsStr,
        path: &mut PathBuf,
        level: usize,
    ) -> io::Result<()> {
        // A link to "." can bring a nested overlay back to the workspace root.
        if name.eq_ignore_ascii_case(".git") {
            let here = rustix::fs::fstat(&to.0)?;
            let workspace = rustix::fs::fstat(&root.0)?;
            if here.st_dev == workspace.st_dev && here.st_ino == workspace.st_ino {
                return Err(git_destination());
            }
        }
        let kind = FileType::from_raw_mode(from.stat(name)?.st_mode);
        if kind != FileType::Directory {
            return Ok(from.rename(name, to, name)?);
        }
        let original_mode = Mode::from_raw_mode(from.stat(name)?.st_mode);
        let (directory, closed) = match from.directory(name) {
            Ok(directory) => {
                // A directory that changes its parent is written to.
                let closed = directory.open_up()?;
                (directory, closed)
            }
            Err(Errno::ACCESS) => {
                let directory = open_closed(&from.0, name, |_| Ok(false))?;
                (directory, Some(original_mode))
            }
            Err(error) => return Err(error.into()),
        };
        let moved = from.rename(name, to, name);
        if let (Ok(()), Some(mode)) = (moved, closed) {
            rustix::fs::fchmod(&directory.0, mode)?;
        }
        match moved {
            Ok(()) => return Ok(()),
            // There is something: a directory that is not empty, or no
            // directory, which may be a link to one.
            Err(Errno::NOTEMPTY | Errno::EXIST | Errno::NOTDIR) => {}
            Err(error) => return Err(error.into()),
        }
        let there = match to.directory(name) {
            Ok(there) => there,
            Err(Errno::NOTDIR | Errno::LOOP | Errno::MLINK) => {
                match root.resolve(path, names, true) {
                    Ok(Found::Directory(there)) => there,
                    Ok(_) | Err(NotFound::Absent) => {
                        return Err(io::Error::new(
                            io::ErrorKind::NotADirectory,
                            "it is not a directory in the workspace",
                        ))
                    }
                    Err(NotFound::Outside(target)) => {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!(
                                "a link leads it out of the workspace, to `{}`",
                                target.display()
                            ),
                        ))
                    }
                    Err(NotFound::Error(error)) => return Err(error),
                }
            }
            Err(error) => return Err(error.into()),
        };
        lay_level(&directory, &there, root, names, path, level + 1)
    }

    /// `error`, saying at which name; the innermost one that said so is kept.
    fn at(path: &Path, error: io::Error) -> io::Error {
        if error.get_ref().is_some_and(|inner| inner.is::<Named>()) {
            return error;
        }
        io::Error::new(
            error.kind(),
            Named(format!("`{}`: {error}", path.display())),
        )
    }

    #[derive(Debug)]
    struct Named(String);

    impl std::fmt::Display for Named {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl std::error::Error for Named {}

    /// Delete the directory `path` with all it holds.
    ///
    /// The directories in one of its directories are moved up into `path` itself
    /// before that one is deleted. So the depth of the tree is no matter: no more
    /// than three directories are open at a time, and nothing here calls itself.
    ///
    /// Others may be at work in it. What a name stood for when it was looked at
    /// may be something else when it is deleted, and two names that are exchanged
    /// all the time could go on like that for as long as it lasts. So such a name
    /// is taken away from them: under a name of its own it stays what it is.
    pub(super) fn remove_tree(path: &Path) -> io::Result<()> {
        remove_tree_within(path, MOST_TRIES, is_mount_point)
    }

    /// Whether something is mounted on the directory of that name in another one: of
    /// what was opened by the name, where that is given, for the name may stand for
    /// something else by now.
    pub(crate) type IsMountPoint =
        fn(&Directory, &OsStr, Option<BorrowedFd<'_>>) -> io::Result<bool>;

    /// [`remove_tree`], giving up after `most_tries`.
    pub(crate) fn remove_tree_within(
        path: &Path,
        most_tries: usize,
        is_mount_point: IsMountPoint,
    ) -> io::Result<()> {
        // Whatever is mounted on that one: the caller has named it.
        let top = open_closed(rustix::fs::CWD, path.as_os_str(), |_| Ok(false))?;
        let started = in_seconds(std::time::SystemTime::now());
        let mut moved = 0;
        let mut tries = 0;
        loop {
            top.open_up()?;
            let mut before = moved;
            let mut changed = false;
            let mut left = None;
            for name in top.names()? {
                let mut take_apart = |name: &OsStr, moved: &mut u64| {
                    take_apart(&top, name, moved, started, &mut changed, is_mount_point)
                };
                let mut deleted = take_apart(&name, &mut moved);
                if deleted.as_ref().is_err_and(is_something_else) {
                    let was = moved;
                    deleted = match move_up(&top, &name, &top, &mut moved, is_mount_point) {
                        Ok(Some(own)) => {
                            // This is no level of the tree.
                            before += moved - was;
                            take_apart(&own, &mut moved)
                        }
                        Ok(None) => Ok(()),
                        Err(error) => Err(error),
                    };
                }
                match deleted {
                    Ok(()) => {}
                    // The next round sees what there is now.
                    Err(error) if is_something_else(&error) || is_filled(&error) => changed = true,
                    Err(error) => {
                        left.get_or_insert_with(|| at(Path::new(&name), error));
                    }
                }
            }
            match std::fs::remove_dir(path) {
                Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {
                    // However deep a tree is, a round of its own takes a level
                    // off. With nothing moved up, somebody else has put it there,
                    // or it is what cannot be deleted.
                    let is_level_off = moved != before;
                    if changed || !is_level_off {
                        tries += 1;
                    }
                    match left {
                        Some(left) if tries == most_tries || !changed && !is_level_off => {
                            return Err(left)
                        }
                        None if tries == most_tries => return Err(error),
                        _ => {}
                    }
                }
                other => return other,
            }
        }
    }

    /// Whether something is mounted on the directory `name` in `here`: another file
    /// system, or another place of the same one.
    pub(crate) fn is_mount_point(
        here: &Directory,
        name: &OsStr,
        opened: Option<BorrowedFd<'_>>,
    ) -> io::Result<bool> {
        #[cfg(target_os = "linux")]
        if let Some(answer) = is_said_to_be_mounted(here, name, opened) {
            return Ok(answer);
        }
        is_on_another_device(here, name, opened)
    }

    fn is_mounted() -> io::Error {
        io::Error::new(
            io::ErrorKind::CrossesDevices,
            "it is a mount point, and nothing in that is deleted",
        )
    }

    /// What the system itself says, which only it can of a place of the same file
    /// system; `None` before Linux 5.8.
    #[cfg(target_os = "linux")]
    fn is_said_to_be_mounted(
        here: &Directory,
        name: &OsStr,
        opened: Option<BorrowedFd<'_>>,
    ) -> Option<bool> {
        use rustix::fs::{statx, StatxAttributes, StatxFlags};

        let flags = AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT;
        let stat = match opened {
            Some(opened) => statx(opened, "", flags | AtFlags::EMPTY_PATH, StatxFlags::empty()),
            None => statx(&here.0, name, flags, StatxFlags::empty()),
        }
        .ok()?;
        stat.stx_attributes_mask
            .contains(StatxAttributes::MOUNT_ROOT)
            .then(|| stat.stx_attributes.contains(StatxAttributes::MOUNT_ROOT))
    }

    /// Whether `name` in `here` is on another file system than `here`.
    pub(crate) fn is_on_another_device(
        here: &Directory,
        name: &OsStr,
        opened: Option<BorrowedFd<'_>>,
    ) -> io::Result<bool> {
        let stat = match opened {
            Some(opened) => rustix::fs::fstat(opened),
            None => here.stat(name),
        };
        match stat {
            Ok(stat) => Ok(stat.st_dev != rustix::fs::fstat(&here.0)?.st_dev),
            Err(Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Whether this is the answer for a name that stands for something else than a
    /// moment ago.
    fn is_something_else(error: &io::Error) -> bool {
        matches!(
            Errno::from_io_error(error),
            Some(Errno::NOTDIR | Errno::LOOP | Errno::MLINK | Errno::ISDIR)
        )
    }

    /// Whether this is the answer for a directory that has got something new.
    fn is_filled(error: &io::Error) -> bool {
        matches!(
            Errno::from_io_error(error),
            Some(Errno::NOTEMPTY | Errno::EXIST)
        )
    }

    fn in_seconds(time: std::time::SystemTime) -> i64 {
        let since = time
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
    }

    /// How often what others put into a directory is deleted before it is left to
    /// them.
    const MOST_TRIES: usize = 100;

    /// Delete `name` in `top`; when it is a directory, what is no directory in it
    /// too, after moving the others to `top` under names made of `moved`. It is
    /// `changed` when one of those was made or changed since `started`, so by
    /// somebody else. What is mounted there is not entered, and that or whatever
    /// else cannot be deleted does not keep the rest.
    fn take_apart(
        top: &Directory,
        name: &OsStr,
        moved: &mut u64,
        started: i64,
        changed: &mut bool,
        is_mount_point: IsMountPoint,
    ) -> io::Result<()> {
        if !top.has_directory(name)? {
            return top.unlink(name, AtFlags::empty());
        }
        if is_mount_point(top, name, None)? {
            return Err(is_mounted());
        }
        // And what was opened, for it may have been mounted since.
        let opened = open_closed(&top.0, name, |it| is_mount_point(top, name, Some(it)));
        let directory = match opened {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
        directory.open_up()?;
        let names = match directory.names() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
        let mut left = None;
        for inner in names {
            match take_out(
                &directory,
                &inner,
                top,
                moved,
                started,
                changed,
                is_mount_point,
            ) {
                Err(error) if !is_something_else(&error) => {
                    left.get_or_insert_with(|| at(&Path::new(name).join(&inner), error));
                }
                other => other?,
            }
        }
        match left {
            Some(left) => Err(left),
            None => top.unlink(name, AtFlags::REMOVEDIR),
        }
    }

    /// Take `name` out of `from`: a directory to `top`, the rest for good.
    fn take_out(
        from: &Directory,
        name: &OsStr,
        top: &Directory,
        moved: &mut u64,
        started: i64,
        changed: &mut bool,
        is_mount_point: IsMountPoint,
    ) -> io::Result<()> {
        if !from.has_directory(name)? {
            return from.unlink(name, AtFlags::empty());
        }
        if is_mount_point(from, name, None)? {
            return Err(is_mounted());
        }
        // Not the time it was written to, which anybody may set.
        *changed |= from.stat(name).is_ok_and(|stat| stat.st_ctime > started);
        move_up(from, name, top, moved, is_mount_point).map(drop)
    }

    /// Move `name` out of `from` to `top`, under a name made of `moved`: which one,
    /// unless it is gone. `moved` stays what it was when nothing was moved.
    pub(crate) fn move_up(
        from: &Directory,
        name: &OsStr,
        top: &Directory,
        moved: &mut u64,
        is_mount_point: IsMountPoint,
    ) -> io::Result<Option<OsString>> {
        let mut opened = false;
        let mut number = *moved;
        loop {
            number += 1;
            let own = OsString::from(format!(".{number}"));
            // To itself it would not move at all.
            if own == name {
                continue;
            }
            match from.rename(name, top, &own) {
                Ok(()) => {
                    *moved = number;
                    return Ok(Some(own));
                }
                Err(Errno::NOENT) => return Ok(None),
                // Mounted since it was looked at; or that is what has the new name.
                Err(Errno::BUSY) if !is_mount_point(top, &own, None)? => return Err(is_mounted()),
                // Something has that name.
                Err(
                    Errno::BUSY | Errno::NOTEMPTY | Errno::EXIST | Errno::NOTDIR | Errno::ISDIR,
                ) => {}
                // A directory that changes its parent is written to, as both
                // parents are.
                Err(Errno::ACCESS | Errno::PERM) if !opened => {
                    from.open_up()?;
                    top.open_up()?;
                    let it = open_closed(&from.0, name, |it| is_mount_point(from, name, Some(it)));
                    match it.and_then(|it| it.open_up()) {
                        // A file or a link is not written to when it is moved.
                        Err(error)
                            if error.kind() != io::ErrorKind::NotFound
                                && !is_something_else(&error) =>
                        {
                            return Err(error);
                        }
                        _ => {}
                    }
                    opened = true;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Whether anything under `path` was changed, or a file there read, within
    /// `lately`; what cannot be told counts as such. What is deeper than
    /// [`MOST_LEVELS`] is nobody's tool and is left out.
    pub(crate) fn is_used(path: &Path, lately: std::time::Duration) -> io::Result<bool> {
        let directory = Directory::open(path)?;
        if !keeps_when_read(&directory)? {
            return Ok(true);
        }
        let since = std::time::SystemTime::now()
            .checked_sub(lately)
            .map_or(0, in_seconds);
        if rustix::fs::fstat(&directory.0)?.st_mtime > since {
            return Ok(true);
        }
        match is_level_used(&directory, since, 1) {
            // Somebody is at work there.
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            other => other,
        }
    }

    fn is_level_used(directory: &Directory, since: i64, level: usize) -> io::Result<bool> {
        let _deep = wait_to_go_deep(level);
        for name in directory.names()? {
            let stat = directory.stat(&name)?;
            let is_directory = FileType::from_raw_mode(stat.st_mode) == FileType::Directory;
            // Looking into a directory, as this does, counts as reading it.
            if stat.st_mtime > since || !is_directory && stat.st_atime > since {
                return Ok(true);
            }
            if is_directory
                && level < MOST_LEVELS
                && is_level_used(&directory.directory(&name)?, since, level + 1)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The bytes on the disk that are under `path`, a file of several names by
    /// share; `None` when not all of it may be looked into, or it is deeper than
    /// [`MOST_LEVELS`]. What goes meanwhile is not there.
    pub(crate) fn measure(path: &Path) -> io::Result<Option<u64>> {
        let mut bytes = 0;
        let is_whole = add_level(&Directory::open(path)?, &mut bytes, 1)?;
        Ok(is_whole.then_some(bytes))
    }

    fn add_level(directory: &Directory, bytes: &mut u64, level: usize) -> io::Result<bool> {
        let _deep = wait_to_go_deep(level);
        for name in directory.names()? {
            let stat = match directory.stat(&name) {
                Err(Errno::NOENT) => continue,
                Err(Errno::ACCESS) => return Ok(false),
                stat => stat?,
            };
            let is_directory = FileType::from_raw_mode(stat.st_mode) == FileType::Directory;
            // How wide these are depends on the system.
            #[allow(clippy::unnecessary_cast)]
            let (blocks, names) = (stat.st_blocks as u64, stat.st_nlink as u64);
            let share = if is_directory { 1 } else { names.max(1) };
            *bytes = bytes.saturating_add(blocks.saturating_mul(512) / share);
            if !is_directory {
                continue;
            }
            if level == MOST_LEVELS {
                return Ok(false);
            }
            match directory.directory(&name) {
                Ok(below) if add_level(&below, bytes, level + 1)? => {}
                Ok(_) | Err(Errno::ACCESS) => return Ok(false),
                Err(error) if is_no_directory(error) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(true)
    }

    /// Whether the system notes when a file there is read.
    #[cfg(target_os = "linux")]
    fn keeps_when_read(directory: &Directory) -> io::Result<bool> {
        let mounted = rustix::fs::fstatvfs(&directory.0)?.f_flag;
        Ok(!mounted.contains(rustix::fs::StatVfsMountFlags::NOATIME))
    }

    #[cfg(not(target_os = "linux"))]
    fn keeps_when_read(_directory: &Directory) -> io::Result<bool> {
        Ok(false)
    }

    /// Open a directory its owner may not even list. For one that `is_mounted_on`
    /// says is mounted that is the error, and its mode stays as it is.
    fn open_closed(
        at: impl AsFd,
        name: &OsStr,
        is_mounted_on: impl Fn(BorrowedFd<'_>) -> io::Result<bool>,
    ) -> io::Result<Directory> {
        let refuse_mounted = |held: BorrowedFd<'_>| match is_mounted_on(held)? {
            true => Err(is_mounted()),
            false => Ok(()),
        };
        let opened = match open_directory(&at, name) {
            #[cfg(target_os = "linux")]
            Err(Errno::ACCESS) => {
                let held = rustix::fs::openat(
                    &at,
                    name,
                    OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?;
                refuse_mounted(held.as_fd())?;
                // The mode of what is held, not of what has the name by now; and
                // that is what is opened.
                let by_number = format!("/proc/self/fd/{}", held.as_raw_fd());
                std::fs::set_permissions(
                    by_number,
                    std::os::unix::fs::PermissionsExt::from_mode(0o700),
                )?;
                return Ok(Directory(open_directory(&held, OsStr::new("."))?));
            }
            other => other?,
        };
        refuse_mounted(opened.as_fd())?;
        Ok(Directory(opened))
    }
}

/// Where a directory cannot be held open to look names up in it. There is no
/// container on such a system whose job writes beside its runner.
#[cfg(not(unix))]
pub(crate) mod fallback {
    use std::fs::File;
    use std::io;
    use std::path::{Path, PathBuf};

    pub(crate) struct Directory(PathBuf);

    impl Directory {
        pub(crate) fn open(path: &Path) -> io::Result<Self> {
            if std::fs::symlink_metadata(path)?.is_dir() {
                Ok(Self(path.to_path_buf()))
            } else {
                Err(io::ErrorKind::NotADirectory.into())
            }
        }

        pub(super) fn open_file(&self, name: &str) -> io::Result<Option<File>> {
            let path = self.0.join(name);
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_symlink() => Err(super::is_link()),
                Ok(metadata) if !metadata.is_file() => Err(super::not_regular()),
                Ok(_) => super::regular(File::open(path)?).map(Some),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        }

        pub(super) fn create_file(&self, name: &str) -> io::Result<File> {
            File::create_new(self.0.join(name))
        }

        pub(crate) fn move_to(&self, name: &str, to: &Self, new: &str) -> io::Result<()> {
            let new = to.0.join(new);
            match std::fs::symlink_metadata(&new) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    std::fs::rename(self.0.join(name), new)
                }
                Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
                Err(error) => Err(error),
            }
        }
    }

    pub(super) fn remove_tree(path: &Path) -> io::Result<()> {
        std::fs::remove_dir_all(path)
    }

    pub(crate) fn is_used(_path: &Path, _lately: std::time::Duration) -> io::Result<bool> {
        Ok(true)
    }

    /// The bytes of the files under `path`; `None` when not all may be looked into.
    pub(crate) fn measure(path: &Path) -> io::Result<Option<u64>> {
        let mut bytes = 0u64;
        let mut left = vec![path.to_path_buf()];
        while let Some(directory) = left.pop() {
            let entries = match std::fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Ok(None),
                Err(error) => return Err(error),
            };
            for entry in entries {
                let entry = entry?;
                let metadata = match std::fs::symlink_metadata(entry.path()) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                if metadata.is_dir() {
                    left.push(entry.path());
                } else {
                    bytes = bytes.saturating_add(metadata.len());
                }
            }
        }
        Ok(Some(bytes))
    }
}
