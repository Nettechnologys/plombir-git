//! The directories a runner works in are its own.
//!
//! They are in `TMPDIR`, which the accounts of a machine usually share, under a
//! name all of them know. Whoever may write to one decides what the jobs find
//! there: their sources, their scripts and the tools they run.

use std::path::Path;

use anyhow::Context as _;

/// Make the directory `own` in `root`, and those called `inside` in that, and see
/// that they are this runner's and that nobody else may write to them. `root`
/// itself, and what is above it, may be anybody's.
///
/// One that is there already may be left as it is by an earlier runner of the
/// same account. Where that let a group write, the group loses the right, unless
/// the operator gives it (`group_may_write`). One that all may write to is refused
/// even so: nobody knows what is in it by now.
pub(crate) fn make_own(
    root: &Path,
    own: &str,
    inside: &[&str],
    group_may_write: bool,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(root).with_context(|| cannot_work_in(root))?;
    system::make_own(root, own, inside, group_may_write)
}

fn cannot_work_in(directory: &Path) -> String {
    format!(
        "this runner cannot work in `{}`. If a runner of another account on this machine made \
         that directory, set TMPDIR to a directory of its own for each of them",
        directory.display()
    )
}

/// A name nothing in a directory has yet.
fn unused_name() -> String {
    format!(".{}", uuid::Uuid::new_v4())
}

/// Each directory is held open from before it is looked at, and what is asked of it
/// or done in it goes to what is held: its name may stand for something else by
/// then. Nothing is written to one before it is known to be the runner's own.
#[cfg(unix)]
mod system {
    use std::fs::{File, Metadata, Permissions};
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::path::Path;

    use anyhow::Context as _;
    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use rustix::io::Errno;

    use super::cannot_work_in;

    const GROUP_WRITES: u32 = 0o020;
    const ALL_WRITE: u32 = 0o002;
    const STICKY: u32 = 0o1000;

    pub(super) fn make_own(
        root: &Path,
        own: &str,
        inside: &[&str],
        group_may_write: bool,
    ) -> anyhow::Result<()> {
        Runner {
            uid: rustix::process::geteuid().as_raw(),
            group_may_write,
            probe_made: &|_, _| {},
        }
        .make_own(root, own, inside)
    }

    pub(super) struct Runner<'a> {
        pub(super) uid: u32,
        pub(super) group_may_write: bool,
        /// Called when a probe was made, with its directory and its name: what
        /// another account may do at that moment, a test does here.
        pub(super) probe_made: &'a dyn Fn(&Path, &str),
    }

    impl Runner<'_> {
        pub(super) fn make_own(
            &self,
            root: &Path,
            own: &str,
            inside: &[&str],
        ) -> anyhow::Result<()> {
            // Nobody has to be allowed to list what is in it.
            #[cfg(target_os = "linux")]
            let flags = OFlags::PATH;
            #[cfg(not(target_os = "linux"))]
            let flags = OFlags::RDONLY;
            let flags = flags | OFlags::DIRECTORY | OFlags::CLOEXEC;
            let above = rustix::fs::open(root, flags, Mode::empty())
                .map(File::from)
                .with_context(|| cannot_work_in(root))?;
            let directory = self.enter(&above, root, own)?;
            for name in inside {
                self.enter(&directory, &root.join(own), name)?;
            }
            warn_of_root(root, &above);
            Ok(())
        }

        /// Make `name` in `above`, which is at `path`, unless it is there, and open
        /// it if it is this runner's.
        fn enter(&self, above: &File, path: &Path, name: &str) -> anyhow::Result<File> {
            let shown = path.join(name);
            let cannot = || cannot_work_in(&shown);
            match rustix::fs::mkdirat(above, name, Mode::from_raw_mode(0o777)) {
                Err(Errno::EXIST) => {}
                made => made.with_context(cannot)?,
            }
            let named =
                rustix::fs::statat(above, name, AtFlags::SYMLINK_NOFOLLOW).with_context(cannot)?;
            let is_link = FileType::from_raw_mode(named.st_mode) == FileType::Symlink;
            let shown = shown.display();
            // An operator may have the directory elsewhere. A link of anybody else
            // leads where they like.
            if is_link && ![self.uid, 0].contains(&named.st_uid) {
                anyhow::bail!(
                    "this runner does not work in `{shown}`: that is a link of another account \
                     (uid {}). Set TMPDIR to a directory of its own for this runner",
                    named.st_uid
                );
            }
            let mut flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
            if !is_link {
                flags |= OFlags::NOFOLLOW;
            }
            let directory = rustix::fs::openat(above, name, flags, Mode::empty())
                .map(File::from)
                .with_context(cannot)?;
            let found = directory
                .metadata()
                .with_context(|| format!("look at `{shown}`"))?;
            if !self.owns(&found, above, path) {
                anyhow::bail!(
                    "this runner does not work in `{shown}`: the directory belongs to another \
                     account (uid {}, and the runner is uid {}), which could change what its \
                     jobs run. Set TMPDIR to a directory of its own for this runner",
                    found.uid(),
                    self.uid
                );
            }
            let mode = found.mode() & 0o7777;
            if mode & ALL_WRITE != 0 {
                anyhow::bail!(
                    "this runner does not work in `{shown}`: every account of this machine may \
                     write there (mode {mode:04o}), and so change what its jobs run. Set TMPDIR \
                     to a directory of its own for this runner, or delete `{shown}` while no \
                     runner works there: it is made again"
                );
            }
            if mode & GROUP_WRITES != 0 && !self.group_may_write {
                directory
                    .set_permissions(Permissions::from_mode(mode & !GROUP_WRITES))
                    .with_context(|| format!("take `{shown}` from its group"))?;
                tracing::warn!(
                    directory = %shown,
                    mode = %format!("{mode:04o}"),
                    "the group of this directory could change what the jobs run; it may not write \
                     there any more. To let it, set state_permissions = \"group-writable\""
                );
            }
            self.probe(&directory, &path.join(name))
                .with_context(cannot)?;
            Ok(directory)
        }

        /// Whether what was `found` in `above` is this runner's. A file system of the
        /// network may see the runner as somebody else: whom that is, a file it
        /// makes in `above` says.
        fn owns(&self, found: &Metadata, above: &File, path: &Path) -> bool {
            found.uid() == self.uid
                || self
                    .probe(above, path)
                    .is_ok_and(|probe| (probe.uid(), probe.dev()) == (found.uid(), found.dev()))
        }

        /// Make a file in `directory`, which is at `path`, and delete it: what it
        /// was. That is asked of the file itself, whatever has its name by then.
        pub(super) fn probe(&self, directory: &File, path: &Path) -> std::io::Result<Metadata> {
            let name = super::unused_name();
            let flags =
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let probe = File::from(rustix::fs::openat(
                directory,
                &name,
                flags,
                Mode::from_raw_mode(0o600),
            )?);
            (self.probe_made)(path, &name);
            match rustix::fs::unlinkat(directory, &name, AtFlags::empty()) {
                Err(Errno::NOENT) => {}
                deleted => deleted?,
            }
            probe.metadata()
        }
    }

    /// Who may rename what is in `root` can put a directory of theirs in the place
    /// of one that was looked at. A container has its whole file system to itself,
    /// so this is no reason not to start.
    fn warn_of_root(root: &Path, held: &File) {
        let Ok(found) = held.metadata() else {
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

    use anyhow::Context as _;

    use super::cannot_work_in;

    pub(super) fn make_own(
        root: &Path,
        own: &str,
        inside: &[&str],
        _group_may_write: bool,
    ) -> anyhow::Result<()> {
        let own = root.join(own);
        for directory in std::iter::once(own.clone()).chain(inside.iter().map(|it| own.join(it))) {
            work_in(&directory).with_context(|| cannot_work_in(&directory))?;
        }
        Ok(())
    }

    fn work_in(directory: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(directory)?;
        let probe = directory.join(super::unused_name());
        std::fs::create_dir(&probe)?;
        std::fs::remove_dir(&probe)
    }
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
        make_own(root, "runner", &["jobs", "tools"], group_may_write)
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

    /// Neither before it is refused nor after: whoever made the link chose where it
    /// leads.
    #[test]
    fn nothing_is_written_where_a_link_of_another_account_leads() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join("runner")).unwrap();
        let owner = elsewhere.path().metadata().unwrap().uid();
        if owner == 0 {
            eprintln!("skipped: a link of root is followed");
            return;
        }
        let before = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let held = std::fs::File::open(elsewhere.path()).unwrap();
        held.set_modified(before).unwrap();
        // The link is of this account, so the runner is of another one.
        let runner = system::Runner {
            uid: owner + 1,
            group_may_write: true,
            probe_made: &|directory, _| panic!("wrote to {}", directory.display()),
        };
        let refused = runner.make_own(root.path(), "runner", &["jobs"]);
        let refused = format!("{:#}", refused.unwrap_err());
        assert!(refused.contains("a link of another account"), "{refused}");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        assert_eq!(held.metadata().unwrap().modified().unwrap(), before);
    }

    /// Whoever may write beside the probe may put something of theirs in its place.
    /// It is still the runner's own file that says who the runner is.
    #[test]
    fn what_takes_the_place_of_the_probe_says_nothing_of_the_runner() {
        // Of root, like everything a link in the place of the probe leads to.
        let foreign = Path::new("/usr");
        let root = tempfile::tempdir().unwrap();
        let own = root.path().metadata().unwrap().uid();
        if foreign.metadata().unwrap().uid() == own {
            eprintln!("skipped: {} belongs to this account", foreign.display());
            return;
        }
        std::os::unix::fs::symlink(foreign, root.path().join("runner")).unwrap();
        let replaced = std::cell::Cell::new(0);
        let runner = system::Runner {
            uid: own,
            group_may_write: true,
            probe_made: &|directory, name| {
                let probe = directory.join(name);
                std::fs::rename(&probe, directory.join("aside")).unwrap();
                std::os::unix::fs::symlink(foreign, &probe).unwrap();
                replaced.set(replaced.get() + 1);
            },
        };
        let refused = runner.make_own(root.path(), "runner", &["jobs"]);
        let refused = format!("{:#}", refused.unwrap_err());
        assert!(refused.contains("belongs to another account"), "{refused}");
        assert_eq!(replaced.get(), 1);

        let held = std::fs::File::open(root.path()).unwrap();
        let said = runner.probe(&held, root.path()).unwrap();
        let made = std::fs::symlink_metadata(root.path().join("aside")).unwrap();
        assert_eq!((said.ino(), said.uid()), (made.ino(), own));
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
