//! A job may leave directories in one another to any depth, and take away the
//! right to enter them. What deletes them neither holds one open for each level
//! nor calls itself for it. In a process of its own, whose limits it lowers.
#![cfg(unix)]

use std::path::Path;

use rustix::fs::{fchmod, mkdirat, openat, Mode, OFlags, RawMode};

/// `depth` directories in one another with a file in each, closed where `mode`
/// says so.
fn make(root: &Path, depth: usize, mode: impl Fn(usize) -> Option<RawMode>) {
    std::fs::create_dir(root).unwrap();
    let mut here = std::fs::File::open(root).unwrap();
    for level in 1..=depth {
        let new = OFlags::CREATE | OFlags::WRONLY | OFlags::CLOEXEC;
        drop(openat(&here, "file", new, Mode::RUSR).unwrap());
        mkdirat(&here, "d", Mode::RWXU).unwrap();
        let flags = OFlags::DIRECTORY | OFlags::CLOEXEC;
        let inner = std::fs::File::from(openat(&here, "d", flags, Mode::empty()).unwrap());
        // Once what is in it is open, it may be closed.
        if let Some(mode) = mode(level - 1) {
            fchmod(&here, Mode::from_raw_mode(mode)).unwrap();
        }
        here = inner;
    }
    if let Some(mode) = mode(depth) {
        fchmod(&here, Mode::from_raw_mode(mode)).unwrap();
    }
}

#[test]
fn a_tree_of_any_depth_is_deleted() {
    let limit = libc::rlimit {
        rlim_cur: 64,
        rlim_max: 64,
    };
    // SAFETY: `limit` lives as long as the call.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let temp = tempfile::tempdir().unwrap();
    let kept = temp.path().join("kept");
    std::fs::write(&kept, "kept").unwrap();

    let few = |level: usize| -> Option<RawMode> {
        match level {
            1 => Some(0o555),
            200 => Some(0),
            270 => Some(0o111),
            _ => None,
        }
    };
    let every = |level: usize| -> Option<RawMode> { Some([0, 0o555, 0o111, 0o300][level % 4]) };
    let deep = temp.path().join("deep");
    for (depth, mode) in [
        (270, &few as &dyn Fn(usize) -> Option<RawMode>),
        (20_000, &|_| None),
        (20_000, &every),
    ] {
        make(&deep, depth, mode);
        std::os::unix::fs::symlink(&kept, temp.path().join("link")).unwrap();
        let path = deep.clone();
        let removed = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || rg_process::job_directory::remove(&path))
            .unwrap()
            .join()
            .unwrap();
        assert!(removed.is_ok(), "{depth}: {removed:?}");
        assert!(!deep.exists(), "{depth}");
        std::fs::remove_file(temp.path().join("link")).unwrap();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "kept");
    }
}
