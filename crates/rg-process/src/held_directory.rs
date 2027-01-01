//! A directory that is read while its name may pass to another one.

use std::io;
use std::path::{Path, PathBuf};

/// A directory, held open. [`path`](Self::path) leads to it wherever it is moved
/// meanwhile, for this process and for those it starts, until this is dropped.
///
/// Only Linux has such a path. Elsewhere it is the one that was opened, and so it is
/// where `/proc` cannot be read. The log says so once. What is read there is of whatever
/// has the name by then: see [`is_by_name`](Self::is_by_name).
#[derive(Debug)]
pub struct HeldDirectory {
    path: PathBuf,
    is_by_name: bool,
    #[cfg(target_os = "linux")]
    held: std::os::fd::OwnedFd,
}

fn by_name(name: &Path) -> PathBuf {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::warn!(
            "this process has no path of its own to a directory it holds open (Linux with a \
             readable /proc has one), so repositories are read by their name: what is read \
             while one is renamed can be of the repository that gets the name next"
        );
    });
    name.to_path_buf()
}

impl HeldDirectory {
    #[cfg(target_os = "linux")]
    pub fn open(name: &Path) -> io::Result<Self> {
        use rustix::fs::{open, Mode, OFlags};
        use std::os::fd::AsRawFd as _;

        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let held = open(name, flags, Mode::empty())?;
        // Not `/proc/self`, which is another process for a child.
        let by_number = format!("/proc/{}/fd/{}", std::process::id(), held.as_raw_fd());
        let mut opened = Self {
            path: name.to_path_buf(),
            is_by_name: false,
            held,
        };
        if opened.is_at(Path::new(&by_number)) {
            opened.path = by_number.into();
        } else {
            opened.path = by_name(name);
            opened.is_by_name = true;
        }
        Ok(opened)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn open(name: &Path) -> io::Result<Self> {
        if std::fs::metadata(name)?.is_dir() {
            Ok(Self {
                path: by_name(name),
                is_by_name: true,
            })
        } else {
            Err(io::ErrorKind::NotADirectory.into())
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether [`path`](Self::path) is the name the directory was opened by. Whoever reads
    /// a repository has `rg_core::repo::reading::is_still_its_own` to ask for its address
    /// again, once everything is read.
    pub fn is_by_name(&self) -> bool {
        self.is_by_name
    }

    /// Whether `name` leads to this directory now, and not to another one that has
    /// taken its place. Only Linux can tell; elsewhere it is taken to.
    #[cfg(target_os = "linux")]
    pub fn is_at(&self, name: &Path) -> bool {
        use rustix::fs::{fstat, stat};

        let (Ok(here), Ok(there)) = (fstat(&self.held), stat(name)) else {
            return false;
        };
        (here.st_dev, here.st_ino) == (there.st_dev, there.st_ino)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn is_at(&self, _name: &Path) -> bool {
        true
    }
}

impl AsRef<Path> for HeldDirectory {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::HeldDirectory;

    #[test]
    fn a_held_directory_is_read_wherever_it_is_by_then() {
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        for name in ["ours", "theirs"] {
            std::fs::create_dir(at(name)).unwrap();
            std::fs::write(at(name).join("whose"), name).unwrap();
        }
        let held = HeldDirectory::open(&at("ours")).unwrap();
        assert!(held.is_at(&at("ours")) && !held.is_by_name());
        std::fs::rename(at("ours"), at("gone")).unwrap();
        assert!(!held.is_at(&at("ours")));
        std::fs::rename(at("theirs"), at("ours")).unwrap();
        assert!(held.is_at(&at("gone")) && !held.is_at(&at("ours")));

        let whose = held.path().join("whose");
        assert_eq!(std::fs::read_to_string(&whose).unwrap(), "ours");
        let child = std::process::Command::new("cat").arg(&whose).output();
        assert_eq!(child.unwrap().stdout, b"ours");
        drop(held);
        assert!(!whose.exists());

        assert!(HeldDirectory::open(&at("theirs")).is_err());
        assert!(HeldDirectory::open(&at("ours").join("whose")).is_err());
    }
}
