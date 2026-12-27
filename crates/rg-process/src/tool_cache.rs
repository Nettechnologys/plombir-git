//! `RUNNER_TOOL_CACHE` of a ref: the directory its jobs keep toolchains in from
//! one run to the next.
//!
//! A ref has a directory of its own, as it has caches of its own: what a job
//! leaves there is run by the jobs of the same ref and by no other. A job whose
//! ref keeps nothing gets an empty directory that goes with the job
//! ([`crate::ci_steps::JobSupport::tool_cache`]).
//!
//! In a root, which is all this module's:
//!
//! ```text
//! lock                  held while an entry is made or taken away
//! removing              held by the one who deletes
//! <digest>/ref          the ref; dated by its last job, locked by each at work
//! <digest>/tools        what the jobs see
//! <digest>.<n>.removed  what is to be deleted
//! <name>.seen           since when a directory of an earlier version is watched
//! ```
//!
//! An earlier version had one directory for all refs, which its jobs wrote to
//! directly. So a root is never one of those: nothing in it is a job's but what is
//! in `tools`.

use std::ffi::{OsStr, OsString};
use std::fs::{File, TryLockError};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha2::Digest as _;

/// How long a ref keeps its directory after its last job.
pub const KEPT_FOR: Duration = Duration::from_secs(14 * 24 * 60 * 60);

const LOCK: &str = "lock";
const REMOVING: &str = "removing";
const REF: &str = "ref";
const TOOLS: &str = "tools";
const REMOVED: &str = ".removed";
const SEEN: &str = ".seen";

/// The directory of a ref while a job works with it: it is not deleted before
/// this is dropped.
pub struct ToolCache {
    tools: PathBuf,
    _at_work: File,
}

impl ToolCache {
    /// The directory of `reference` in `root`, made when it is not there. Two
    /// repositories that share a root are told apart by `repository`. This
    /// blocks.
    pub fn of(root: &Path, repository: &str, reference: &str) -> io::Result<Self> {
        std::fs::create_dir_all(root)?;
        let making = open_lock(&root.join(LOCK))?;
        making.lock_shared()?;
        let entry = root.join(digest(repository, reference));
        let tools = entry.join(TOOLS);
        std::fs::create_dir_all(&tools)?;
        let mut at_work = open_lock(&entry.join(REF))?;
        // Nobody but `sweep` locks it for itself, and `sweep` is kept out.
        at_work.lock_shared()?;
        let mut written = String::new();
        at_work.read_to_string(&mut written)?;
        if written != reference {
            // Whoever else makes it writes the same.
            at_work.rewind()?;
            at_work.write_all(reference.as_bytes())?;
        }
        at_work.set_modified(SystemTime::now())?;
        Ok(Self {
            tools,
            _at_work: at_work,
        })
    }

    /// Where the jobs of the ref keep their tools.
    pub fn path(&self) -> &Path {
        &self.tools
    }
}

/// The whole name of a ref a pipeline is for. A bare one is read as a branch, the
/// way a manual run spells it.
pub fn qualified_ref(name: &str) -> String {
    if name.starts_with("refs/") {
        name.to_string()
    } else {
        format!("refs/heads/{name}")
    }
}

fn digest(repository: &str, reference: &str) -> String {
    let mut digest = sha2::Sha256::new();
    digest.update(repository.as_bytes());
    digest.update([0]);
    digest.update(reference.as_bytes());
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn open_lock(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// Delete from `root` the directories of the refs that are `gone` or had no job
/// for [`KEPT_FOR`]. One that a job works with stays, and so does one that cannot
/// be judged. How many went; none when somebody else is deleting there, who takes
/// these too or leaves them to the next. This blocks.
pub fn sweep(root: &Path, gone: impl Fn(&str) -> bool) -> io::Result<usize> {
    if !root.is_dir() {
        return Ok(0);
    }
    let making = open_lock(&root.join(LOCK))?;
    making.lock()?;
    for name in names(root)? {
        if is_own(&name) {
            continue;
        }
        let path = root.join(&name);
        let aside = is_kept(&path, &gone).and_then(|kept| match kept {
            true => Ok(()),
            false => set_aside(&path, root),
        });
        if let Err(error) = aside {
            tracing::warn!(path = %path.display(), %error, "a tool cache could not be taken away");
        }
    }
    // Deleting takes long, and no job looks for these any more.
    drop(making);
    delete_set_aside(root)
}

/// [`sweep`] for a repository that is gone: `root` itself goes too, unless a job
/// is at work there still.
pub fn sweep_all(root: &Path) -> io::Result<usize> {
    let removed = sweep(root, |_| true)?;
    if !root.is_dir() {
        return Ok(removed);
    }
    let making = open_lock(&root.join(LOCK))?;
    making.lock()?;
    let left = names(root)?;
    let is_empty = left
        .iter()
        .all(|name| is_own(name) && !ends_with(name, REMOVED));
    if is_empty {
        for name in left {
            crate::job_directory::remove(&root.join(name))?;
        }
        std::fs::remove_dir(root)?;
    }
    Ok(removed)
}

/// Delete `directory`, which an earlier version kept for all refs, once it was
/// watched for [`KEPT_FOR`] and nothing in it was used for as long: that version
/// may be at work beside this one, and says nothing of it. Whether it went. This
/// blocks.
pub fn sweep_shared(directory: &Path, root: &Path) -> io::Result<bool> {
    let is_directory = std::fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.is_dir());
    let Some(name) = directory.file_name().filter(|_| is_directory) else {
        return Ok(false);
    };
    std::fs::create_dir_all(root)?;
    let making = open_lock(&root.join(LOCK))?;
    making.lock()?;
    let mut seen = name.to_os_string();
    seen.push(SEEN);
    let seen = root.join(seen);
    let watched = match std::fs::metadata(&seen) {
        Ok(metadata) => metadata.modified()?.elapsed().unwrap_or_default(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            File::create(&seen)?;
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    if watched < KEPT_FOR {
        return Ok(false);
    }
    if crate::job_directory::system::is_used(directory, KEPT_FOR)? {
        // Looked through again when that may have changed.
        open_lock(&seen)?.set_modified(SystemTime::now())?;
        return Ok(false);
    }
    set_aside(directory, root)?;
    std::fs::remove_file(&seen)?;
    drop(making);
    delete_set_aside(root)?;
    Ok(true)
}

fn names(root: &Path) -> io::Result<Vec<OsString>> {
    std::fs::read_dir(root)?
        .map(|entry| Ok(entry?.file_name()))
        .collect()
}

/// Whether `name` in a root is not the directory of a ref.
fn is_own(name: &OsStr) -> bool {
    name == LOCK || name == REMOVING || ends_with(name, SEEN) || ends_with(name, REMOVED)
}

fn ends_with(name: &OsStr, suffix: &str) -> bool {
    name.to_string_lossy().ends_with(suffix)
}

/// Take `path` away from the jobs, to a name of its own in `root`, whose
/// [`LOCK`] the caller holds.
fn set_aside(path: &Path, root: &Path) -> io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut number = 0u64;
    let aside = loop {
        let aside = root.join(format!("{name}.{number}{REMOVED}"));
        match std::fs::symlink_metadata(&aside) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => break aside,
            Err(error) => return Err(error),
            Ok(_) => number += 1,
        }
    };
    std::fs::rename(path, aside)
}

/// Delete what was set aside in `root`, by whomever. One at a time does; one that
/// cannot be deleted does not keep the others, and is tried again by the next.
fn delete_set_aside(root: &Path) -> io::Result<usize> {
    let removing = open_lock(&root.join(REMOVING))?;
    match removing.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(0),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let mut count = 0;
    for name in names(root)? {
        if !ends_with(&name, REMOVED) {
            continue;
        }
        let path = root.join(name);
        match crate::job_directory::remove(&path) {
            Ok(()) => count += 1,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "a tool cache could not be deleted")
            }
        }
    }
    Ok(count)
}

fn is_kept(entry: &Path, gone: impl Fn(&str) -> bool) -> io::Result<bool> {
    let mut file = match File::options().read(true).write(true).open(entry.join(REF)) {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false)
        }
        Err(error) => return Err(error),
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(true),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let idle = file.metadata()?.modified()?.elapsed().unwrap_or_default();
    if idle >= KEPT_FOR {
        return Ok(false);
    }
    let mut reference = String::new();
    file.read_to_string(&mut reference)?;
    Ok(!gone(&reference))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: &str = "refs/heads/main";
    const FEATURE: &str = "refs/heads/feature";

    fn dated(cache: &ToolCache, ago: Duration) {
        let file = cache.tools.with_file_name(REF);
        let file = File::options().write(true).open(file).unwrap();
        file.set_modified(SystemTime::now() - ago).unwrap();
    }

    #[test]
    fn a_ref_finds_its_own_tools_and_no_others() {
        let root = tempfile::tempdir().unwrap();
        let first = ToolCache::of(root.path(), "acme/app", FEATURE).unwrap();
        std::fs::write(first.path().join("tool"), "feature").unwrap();
        let again = ToolCache::of(root.path(), "acme/app", FEATURE).unwrap();
        assert!(again.path().join("tool").is_file());
        for (repository, reference) in [
            ("acme/app", MAIN),
            ("acme/other", FEATURE),
            ("acme/app", "refs/heads/Feature"),
        ] {
            let other = ToolCache::of(root.path(), repository, reference).unwrap();
            let held = std::fs::read_dir(other.path()).unwrap().count();
            assert_eq!(held, 0, "{repository} {reference}");
        }
    }

    #[test]
    fn the_tools_of_a_ref_go_when_it_does_or_has_no_jobs() {
        let root = tempfile::tempdir().unwrap();
        let tools = |reference| ToolCache::of(root.path(), "", reference).unwrap();
        let (main, feature, idle) = (tools(MAIN), tools(FEATURE), tools("refs/pull/7/head"));
        // From before each ref had its own.
        std::fs::create_dir_all(root.path().join("node/20.0.0")).unwrap();
        dated(&main, KEPT_FOR - Duration::from_secs(60));
        dated(&idle, KEPT_FOR + Duration::from_secs(60));
        let gone = |reference: &str| reference == FEATURE;

        // A job at work keeps its own, whatever became of its ref.
        assert_eq!(sweep(root.path(), gone).unwrap(), 1);
        assert!(!root.path().join("node").exists());
        let paths = [&main, &feature, &idle].map(|cache| cache.path().to_path_buf());
        assert!(paths.iter().all(|path| path.is_dir()));

        drop((main, feature, idle));
        assert_eq!(sweep(root.path(), gone).unwrap(), 2);
        assert_eq!(paths.map(|path| path.is_dir()), [true, false, false]);
        assert_eq!(sweep(root.path(), gone).unwrap(), 0);
    }

    /// What an earlier pass did not finish deleting is no obstacle to the next.
    #[test]
    fn what_was_not_deleted_before_goes_with_the_rest() {
        let root = tempfile::tempdir().unwrap();
        let cache = ToolCache::of(root.path(), "", FEATURE).unwrap();
        let entry = cache.path().parent().unwrap().to_path_buf();
        drop(cache);
        let mut before = entry.clone().into_os_string();
        before.push(REMOVED);
        std::fs::create_dir_all(PathBuf::from(&before).join("tools/node")).unwrap();
        assert_eq!(sweep(root.path(), |_| true).unwrap(), 2);
        assert!(!entry.exists() && !Path::new(&before).exists());
    }

    /// One that cannot be judged stays, and the others are not kept by it.
    #[test]
    fn one_that_fails_does_not_keep_the_others() {
        let root = tempfile::tempdir().unwrap();
        let paths = [
            "refs/heads/a",
            "refs/heads/b",
            "refs/heads/c",
            "refs/heads/d",
        ]
        .map(|name| {
            ToolCache::of(root.path(), "", name)
                .unwrap()
                .path()
                .to_path_buf()
        });
        let reference = paths[0].with_file_name(REF);
        std::fs::remove_file(&reference).unwrap();
        std::fs::create_dir(&reference).unwrap();
        assert_eq!(sweep(root.path(), |_| true).unwrap(), 3);
        assert_eq!(paths.map(|path| path.is_dir()), [true, false, false, false]);
    }

    /// Runners on one machine sweep the same root at the same time.
    #[cfg(unix)]
    #[test]
    fn two_may_sweep_at_once() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        for _ in 0..10 {
            for number in 0..10 {
                let name = format!("refs/heads/{number}");
                let cache = ToolCache::of(root.path(), "", &name).unwrap();
                for module in 0..10 {
                    let module = cache.path().join(format!("go/{module}/pkg"));
                    std::fs::create_dir_all(&module).unwrap();
                    std::fs::write(module.join("file"), "").unwrap();
                    let closed = std::fs::Permissions::from_mode(0o555);
                    std::fs::set_permissions(&module, closed).unwrap();
                }
            }
            std::thread::scope(|scope| {
                let sweeps = [(); 4].map(|()| scope.spawn(|| sweep(root.path(), |_| true)));
                for swept in sweeps {
                    swept.join().unwrap().unwrap();
                }
            });
            sweep(root.path(), |_| true).unwrap();
            let left = std::fs::read_dir(root.path()).unwrap();
            let left: Vec<_> = left
                .map(|entry| entry.unwrap())
                .filter(|entry| entry.path().is_dir())
                .collect();
            assert!(left.is_empty(), "{left:?}");
        }
    }

    #[test]
    fn there_is_nothing_to_sweep_where_nothing_was_kept() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(sweep(&root.path().join("none"), |_| true).unwrap(), 0);
        assert!(!root.path().join("none").exists());
    }
}
