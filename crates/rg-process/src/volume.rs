//! How much room there is where a file is.

use std::io;
use std::path::Path;

/// The size of a volume and what of it this process may still fill, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Space {
    pub total: u64,
    pub free: u64,
}

/// The space of the volume `path` is on, which can take as long as any access to it.
#[cfg(unix)]
pub fn space_of(path: &Path) -> io::Result<Space> {
    let volume = rustix::fs::statvfs(path)?;
    let bytes = |blocks: u64| blocks.saturating_mul(volume.f_frsize);
    Ok(Space {
        total: bytes(volume.f_blocks),
        // Not `f_bfree`, which counts what is kept for root.
        free: bytes(volume.f_bavail),
    })
}

#[cfg(not(unix))]
pub fn space_of(_: &Path) -> io::Result<Space> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn a_volume_has_no_more_free_than_it_has() {
        let directory = tempfile::tempdir().unwrap();
        let space = super::space_of(directory.path()).unwrap();
        assert!(space.total > 0 && space.free <= space.total, "{space:?}");
        assert!(super::space_of(&directory.path().join("missing")).is_err());
    }
}
