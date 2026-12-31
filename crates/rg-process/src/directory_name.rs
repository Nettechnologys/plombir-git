//! The name of a directory, which more than one operation may be after at once.

use std::io;
use std::path::Path;

/// Which directory it is, whatever its name is by now.
#[derive(Debug, Clone, PartialEq)]
pub struct DirectoryId(Id);

#[cfg(unix)]
type Id = (u64, u64);
#[cfg(not(unix))]
type Id = std::sync::Arc<same_file::Handle>;

impl DirectoryId {
    /// What is at `path` now. A symbolic link is itself, not what it leads to.
    #[cfg(unix)]
    pub fn of(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt as _;

        let there = std::fs::symlink_metadata(path)?;
        Ok(Self((there.dev(), there.ino())))
    }

    /// What is at `path` now.
    #[cfg(not(unix))]
    pub fn of(path: &Path) -> io::Result<Self> {
        Ok(Self(same_file::Handle::from_path(path)?.into()))
    }
}

/// Create the directory `path`, which must not be there yet.
pub fn create(path: &Path) -> io::Result<DirectoryId> {
    std::fs::create_dir(path)?;
    DirectoryId::of(path).inspect_err(|_| {
        // Not known again later, so it goes now. Nothing is in it yet.
        let _ = std::fs::remove_dir(path);
    })
}

/// Rename the directory `from` to `to`, unless something is there already: that is
/// [`AlreadyExists`](io::ErrorKind::AlreadyExists), and nothing has moved.
/// `std::fs::rename` takes the place of a directory that is empty.
///
/// `to` may be another spelling of `from` where the file system does not tell the case
/// of letters apart.
pub fn rename_to_free_name(from: &Path, to: &Path) -> io::Result<()> {
    match rename_no_replace(from, to) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if DirectoryId::of(from)? == DirectoryId::of(to)? {
                std::fs::rename(from, to)
            } else {
                Err(error)
            }
        }
        done => done,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    use rustix::io::Errno;

    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        // Not every file system can. Two of these are one number on Linux.
        Err(error)
            if [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP].contains(&error) =>
        {
            look_and_rename(from, to)
        }
        done => done.map_err(io::Error::from),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    look_and_rename(from, to)
}

fn look_and_rename(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(to) {
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => std::fs::rename(from, to),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::{create, look_and_rename, rename_to_free_name, DirectoryId};
    use std::io::ErrorKind;

    #[test]
    fn a_directory_does_not_take_the_place_of_an_empty_one() {
        for rename in [rename_to_free_name, look_and_rename] {
            let root = tempfile::tempdir().unwrap();
            let at = |name: &str| root.path().join(name);
            let ours = create(&at("ours")).unwrap();
            std::fs::write(at("ours").join("whose"), "ours").unwrap();
            let theirs = create(&at("theirs")).unwrap();

            let refused = rename(&at("ours"), &at("theirs")).unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::AlreadyExists);
            assert!(at("ours").join("whose").exists());
            assert_eq!(DirectoryId::of(&at("theirs")).unwrap(), theirs);

            rename(&at("ours"), &at("free")).unwrap();
            assert!(!at("ours").exists());
            assert_eq!(DirectoryId::of(&at("free")).unwrap(), ours);
        }
    }

    #[test]
    fn the_case_of_a_name_can_change() {
        let root = tempfile::tempdir().unwrap();
        let made = create(&root.path().join("app.git")).unwrap();
        rename_to_free_name(&root.path().join("app.git"), &root.path().join("App.git")).unwrap();
        let names: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["App.git"]);
        assert_eq!(DirectoryId::of(&root.path().join("App.git")).unwrap(), made);
    }

    #[test]
    fn a_name_that_is_taken_is_not_created_again() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("app.git");
        let first = create(&path).unwrap();
        assert_eq!(create(&path).unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(DirectoryId::of(&path).unwrap(), first);
    }
}
