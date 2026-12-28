//! A directory that is read while its name may pass to another one.

use std::io;
use std::path::{Path, PathBuf};

/// A directory, held open. [`path`](Self::path) leads to it wherever it is moved
/// meanwhile, for this process and for those it starts, until this is dropped.
///
/// Only Linux has such a path. Elsewhere it is the one that was opened, and so it is
/// where `/proc` cannot be read. The log says so once.
#[derive(Debug)]
pub struct HeldDirectory {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    _held: std::os::fd::OwnedFd,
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
        use rustix::fs::{fstat, open, stat, Mode, OFlags};
        use std::os::fd::AsRawFd as _;

        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let held = open(name, flags, Mode::empty())?;
        // Not `/proc/self`, which is another process for a child.
        let by_number = format!("/proc/{}/fd/{}", std::process::id(), held.as_raw_fd());
        let is_held = |there: rustix::fs::Stat| {
            fstat(&held)
                .is_ok_and(|here| (here.st_dev, here.st_ino) == (there.st_dev, there.st_ino))
        };
        let path = match stat(by_number.as_str()) {
            Ok(there) if is_held(there) => by_number.into(),
            _ => by_name(name),
        };
        Ok(Self { path, _held: held })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn open(name: &Path) -> io::Result<Self> {
        if std::fs::metadata(name)?.is_dir() {
            Ok(Self {
                path: by_name(name),
            })
        } else {
            Err(io::ErrorKind::NotADirectory.into())
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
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
        std::fs::rename(at("ours"), at("gone")).unwrap();
        std::fs::rename(at("theirs"), at("ours")).unwrap();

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
