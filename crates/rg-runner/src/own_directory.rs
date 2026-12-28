//! The directories a runner works in are its own.
//!
//! They are in `TMPDIR`, which the accounts of a machine usually share, under a
//! name all of them know. Whoever may write to one decides what the jobs find
//! there: their sources, their scripts and the tools they run.

use std::path::Path;

use anyhow::Context as _;

/// Make the directories `below` in `root` and see that they are this runner's and
/// that nobody else may write to them. `root` itself, and what is above it, may be
/// anybody's.
///
/// One that is there already may be left as it is by an earlier runner of the
/// same account. Where that let a group write, the group loses the right, unless
/// the operator gives it (`group_may_write`). One that all may write to is refused
/// even so: nobody knows what is in it by now.
pub(crate) fn make_own(root: &Path, below: &[&Path], group_may_write: bool) -> anyhow::Result<()> {
    std::fs::create_dir_all(root).with_context(|| cannot_work_in(root))?;
    for directory in below {
        let directory = root.join(directory);
        let own = work_in(&directory).with_context(|| cannot_work_in(&directory))?;
        system::is_own(&directory, own, group_may_write)?;
    }
    system::warn_of_root(root);
    Ok(())
}

fn cannot_work_in(directory: &Path) -> String {
    format!(
        "this runner cannot work in `{}`. If a runner of another account on this machine made \
         that directory, set TMPDIR to a directory of its own for each of them",
        directory.display()
    )
}

/// Make `directory` unless it is there, and something in it. Whom that belongs to
/// is who this runner is there: a file system of the network may see it as
/// somebody else.
fn work_in(directory: &Path) -> std::io::Result<std::fs::Metadata> {
    match std::fs::create_dir(directory) {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        made => made?,
    }
    let probe = directory.join(format!(".{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&probe)?;
    let own = std::fs::symlink_metadata(&probe);
    std::fs::remove_dir(&probe)?;
    own
}

#[cfg(unix)]
mod system {
    use std::fs::{Metadata, Permissions};
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::path::Path;

    use anyhow::Context as _;

    const GROUP_WRITES: u32 = 0o020;
    const ALL_WRITE: u32 = 0o002;
    const STICKY: u32 = 0o1000;

    pub(super) fn is_own(
        directory: &Path,
        own: Metadata,
        group_may_write: bool,
    ) -> anyhow::Result<()> {
        let shown = directory.display();
        let ask = || format!("look at `{shown}`");
        let named = std::fs::symlink_metadata(directory).with_context(ask)?;
        // An operator may have the directory elsewhere. A link of anybody else
        // leads where they like.
        if named.is_symlink() && ![own.uid(), 0].contains(&named.uid()) {
            anyhow::bail!(
                "this runner does not work in `{shown}`: that is a link of another account (uid \
                 {}). Set TMPDIR to a directory of its own for this runner",
                named.uid()
            );
        }
        let found = std::fs::metadata(directory).with_context(ask)?;
        if found.uid() != own.uid() {
            anyhow::bail!(
                "this runner does not work in `{shown}`: the directory belongs to another account \
                 (uid {}, and the runner is uid {}), which could change what its jobs run. Set \
                 TMPDIR to a directory of its own for this runner",
                found.uid(),
                own.uid()
            );
        }
        let mode = found.mode() & 0o7777;
        if mode & ALL_WRITE != 0 {
            anyhow::bail!(
                "this runner does not work in `{shown}`: every account of this machine may write \
                 there (mode {mode:04o}), and so change what its jobs run. Set TMPDIR to a \
                 directory of its own for this runner, or delete `{shown}` while no runner works \
                 there: it is made again"
            );
        }
        if mode & GROUP_WRITES != 0 && !group_may_write {
            std::fs::set_permissions(directory, Permissions::from_mode(mode & !GROUP_WRITES))
                .with_context(|| format!("take `{shown}` from its group"))?;
            tracing::warn!(
                directory = %shown,
                mode = %format!("{mode:04o}"),
                "the group of this directory could change what the jobs run; it may not write \
                 there any more. To let it, set state_permissions = \"group-writable\""
            );
        }
        Ok(())
    }

    /// Who may rename what is in `root` can put a directory of theirs in the place
    /// of one that was looked at. A container has its whole file system to itself,
    /// so this is no reason not to start.
    pub(super) fn warn_of_root(root: &Path) {
        let Ok(found) = std::fs::metadata(root) else {
            return;
        };
        if found.mode() & ALL_WRITE != 0 && found.mode() & STICKY == 0 {
            tracing::warn!(
                directory = %root.display(),
                mode = %format!("{:04o}", found.mode() & 0o7777),
                "every account of this machine may replace the directories of this runner: set \
                 TMPDIR to a directory of its own, or make this one sticky (chmod +t)"
            );
        }
    }
}

/// Whose a directory is and who may write to it is not asked here.
#[cfg(not(unix))]
mod system {
    use std::path::Path;

    pub(super) fn is_own(_: &Path, _: std::fs::Metadata, _: bool) -> anyhow::Result<()> {
        Ok(())
    }

    pub(super) fn warn_of_root(_: &Path) {}
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::Permissions;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    fn allow(path: &Path, mode: u32) {
        std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().mode() & 0o7777
    }

    const BELOW: [&str; 3] = ["runner", "runner/jobs", "runner/tools"];

    fn make(root: &Path, group_may_write: bool) -> anyhow::Result<()> {
        make_own(root, &BELOW.map(Path::new), group_may_write)
    }

    /// card_1bb5154673ff: in any of the three, others could change what a job runs.
    #[test]
    fn a_directory_all_may_write_to_is_refused() {
        for name in BELOW {
            let root = tempfile::tempdir().unwrap();
            make(root.path(), true).unwrap();
            let open = root.path().join(name);
            for open_to_all in [0o777, 0o1777, 0o702] {
                allow(&open, open_to_all);
                let refused = format!("{:#}", make(root.path(), true).unwrap_err());
                assert!(
                    refused.contains(&format!("`{}`", open.display())),
                    "{refused}"
                );
                assert!(refused.contains("TMPDIR"), "{refused}");
                assert_eq!(mode(&open), open_to_all);
            }
            allow(&open, 0o700);
            make(root.path(), true).unwrap();
        }
    }

    /// `/tmp` belongs to root, and an account may make a directory there as a runner
    /// may in one that another account has opened to it.
    #[test]
    fn a_directory_of_another_account_is_refused() {
        let shared = Path::new("/tmp");
        let root = tempfile::tempdir().unwrap();
        if std::fs::metadata(shared).unwrap().uid() == root.path().metadata().unwrap().uid() {
            eprintln!("skipped: /tmp belongs to this account");
            return;
        }
        std::os::unix::fs::symlink(shared, root.path().join("runner")).unwrap();
        let refused = format!("{:#}", make(root.path(), true).unwrap_err());
        assert!(refused.contains("belongs to another account"), "{refused}");
        assert!(refused.contains("TMPDIR"), "{refused}");
    }

    /// What an earlier version made, whatever it was started with, is no reason not
    /// to start, and nothing in it is lost.
    #[test]
    fn a_runner_goes_on_in_what_it_has_made_itself() {
        for (before, after, shared) in [
            (0o700, 0o700, 0o700),
            (0o755, 0o755, 0o755),
            (0o750, 0o750, 0o750),
            (0o775, 0o755, 0o775),
            (0o770, 0o750, 0o770),
            (0o2770, 0o2750, 0o2770),
        ] {
            for (group_may_write, expected) in [(false, after), (true, shared)] {
                let root = tempfile::tempdir().unwrap();
                std::fs::create_dir_all(root.path().join("runner/jobs/41-kept")).unwrap();
                for name in &BELOW[..2] {
                    allow(&root.path().join(name), before);
                }
                make(root.path(), group_may_write).unwrap();
                for name in &BELOW[..2] {
                    assert_eq!(mode(&root.path().join(name)), expected, "{before:o} {name}");
                }
                let jobs = std::fs::read_dir(root.path().join("runner/jobs")).unwrap();
                assert_eq!(jobs.count(), 1);
            }
        }
    }

    /// An operator who has the directory on another disk led there by a link.
    #[test]
    fn an_own_link_leads_to_where_the_runner_works() {
        let root = tempfile::tempdir().unwrap();
        let disk = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(disk.path(), root.path().join("runner")).unwrap();
        make(root.path(), false).unwrap();
        assert!(disk.path().join("jobs").is_dir());
        allow(disk.path(), 0o777);
        assert!(make(root.path(), false).is_err());
    }
}
