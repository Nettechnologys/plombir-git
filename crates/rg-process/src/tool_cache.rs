//! `RUNNER_TOOL_CACHE` of a ref: the directory its jobs keep toolchains in from
//! one run to the next.
//!
//! A ref has a directory of its own, as it has caches of its own: what a job
//! leaves there is run by the jobs of the same ref. A new ref begins with a copy
//! of the tools of the default branch ([`crate::tool_cache_seed`]), so its first
//! job need not download them, and nothing it does to them reaches the jobs of
//! that branch. A job whose ref keeps nothing gets an empty directory that goes
//! with the job ([`crate::ci_steps::JobSupport::tool_cache`]).
//!
//! In a root, which is all this module's:
//!
//! ```text
//! lock                  held while an entry is made or taken away
//! removing              held by the one who deletes
//! <digest>/ref          the ref; dated by its last job, locked by each at work
//! <digest>/tools        what the jobs see
//! <digest>/alone        when a job last began with no other of the ref at work
//! <digest>/begun        a copy that is being made of the default branch's tools
//! <digest>/ended        dated by the end of its last job
//! <digest>/size         what it takes ([`crate::tool_cache_limit`])
//! <digest>.<n>.removed  what is to be deleted
//! <digest>.default      which entry is that of the default branch of a repository
//! <digest>.<n>.noting   one of those that is being written
//! <name>.seen           since when a directory of an earlier version is watched
//! ```
//!
//! An earlier version had one directory for all refs, which its jobs wrote to
//! directly. So a root is never one of those: nothing in it is a job's but what is
//! in `tools`.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{File, TryLockError};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha2::Digest as _;

/// How long a ref keeps its directory after its last job.
pub const KEPT_FOR: Duration = Duration::from_secs(14 * 24 * 60 * 60);

pub(crate) const LOCK: &str = "lock";
const REMOVING: &str = "removing";
pub(crate) const REF: &str = "ref";
pub(crate) const TOOLS: &str = "tools";
pub(crate) const ENDED: &str = "ended";
#[cfg(unix)]
const ALONE: &str = "alone";
#[cfg(unix)]
const BEGUN: &str = "begun";
const REMOVED: &str = ".removed";
const SEEN: &str = ".seen";
const DEFAULT: &str = ".default";
const NOTING: &str = ".noting";

/// The directory of a ref while a job works with it: it is not deleted before
/// this is dropped.
pub struct ToolCache {
    tools: PathBuf,
    _at_work: File,
}

impl Drop for ToolCache {
    /// The job may have been at it for hours since it began.
    fn drop(&mut self) {
        let ended = open_lock(&self.tools.with_file_name(ENDED))
            .and_then(|ended| ended.set_modified(SystemTime::now()));
        if let Err(error) = ended {
            tracing::debug!(%error, "the end of a job is not noted in its tool cache");
        }
    }
}

/// How often it is looked whether another job has made the directory of the ref
/// ready.
const ASKED_EVERY: Duration = Duration::from_millis(100);

impl ToolCache {
    /// The directory of `reference` in `root`. When it is not there it is made, and
    /// begins with the tools of `default`, the ref of the default branch. Two
    /// repositories that share a root are told apart by `repository`. This blocks,
    /// for as long as copying the tools takes.
    pub fn of(
        root: &Path,
        repository: &str,
        reference: &str,
        default: Option<&str>,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(root)?;
        let making = open_lock(&root.join(LOCK))?;
        let entry = root.join(digest(repository, reference));
        let tools = entry.join(TOOLS);
        loop {
            // Keeps `sweep` out, which is not to wait for a copy.
            making.lock_shared()?;
            std::fs::create_dir_all(&tools)?;
            let mut at_work = open_lock(&entry.join(REF))?;
            let is_alone = is_locked(at_work.try_lock())?;
            if !is_alone && !is_locked(at_work.try_lock_shared())? {
                // Somebody makes it ready, or is about to share the lock.
                making.unlock()?;
                std::thread::sleep(ASKED_EVERY);
                continue;
            }
            let mut written = String::new();
            at_work.read_to_string(&mut written)?;
            if written != reference {
                // Whoever else makes it writes the same.
                at_work.rewind()?;
                at_work.write_all(reference.as_bytes())?;
            }
            at_work.set_modified(SystemTime::now())?;
            if let Some(default) = default {
                note_default(root, repository, default)?;
            }
            if is_alone {
                begin(
                    &making,
                    root,
                    &entry,
                    repository,
                    default.filter(|it| *it != reference),
                );
                making.lock_shared()?;
                // For a moment it is not locked at all. Another job of the ref may
                // come in between, and finds that there is nothing left to make.
                at_work.lock_shared()?;
            }
            return Ok(Self {
                tools,
                _at_work: at_work,
            });
        }
    }

    /// Where the jobs of the ref keep their tools.
    pub fn path(&self) -> &Path {
        &self.tools
    }
}

/// Note in `root` which entry is that of the default branch of `repository`: it is
/// the last to go when there is no room for all. The caller holds the [`LOCK`], and
/// so may others who note the same or, when the branch has just changed, another
/// one: each finds a whole note.
fn note_default(root: &Path, repository: &str, default: &str) -> io::Result<()> {
    // No ref is called that.
    let name = digest(repository, "");
    let mark = root.join(format!("{name}{DEFAULT}"));
    let entry = digest(repository, default);
    if std::fs::read_to_string(&mark).is_ok_and(|noted| noted == entry) {
        return Ok(());
    }
    let mut number = 0u64;
    let (draft, mut file) = loop {
        let draft = root.join(format!("{name}.{number}{NOTING}"));
        match File::create_new(&draft) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => number += 1,
            file => break (draft, file?),
        }
    };
    let noted = file
        .write_all(entry.as_bytes())
        .and_then(|()| std::fs::rename(&draft, &mark));
    if noted.is_err() {
        drop(std::fs::remove_file(&draft));
    }
    noted
}

/// The entries of default branches in `root`, whose [`LOCK`] the caller holds.
pub(crate) fn default_entries(root: &Path) -> io::Result<BTreeSet<OsString>> {
    let mut entries = BTreeSet::new();
    for name in names(root)? {
        if ends_with(&name, DEFAULT) {
            entries.insert(std::fs::read_to_string(root.join(name))?.into());
        }
    }
    Ok(entries)
}

/// When a job last used the entry at `path`, whose [`REF`] is `reference`.
pub(crate) fn last_used(path: &Path, reference: &File) -> io::Result<SystemTime> {
    let begun = reference.metadata()?.modified()?;
    match std::fs::metadata(path.join(ENDED)) {
        Ok(ended) => Ok(begun.max(ended.modified()?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(begun),
        Err(error) => Err(error),
    }
}

/// Whether a lock was given, or somebody else holds it.
pub(crate) fn is_locked(tried: Result<(), TryLockError>) -> io::Result<bool> {
    match tried {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// What the first job in `entry` does before any other may begin there: note that
/// it is the first, and copy the tools of `default` when the ref has none. A ref
/// that cannot have them begins with nothing, as one did before there was a copy.
///
/// `making` is held, and let go of before anything is copied.
#[cfg(unix)]
fn begin(making: &File, root: &Path, entry: &Path, repository: &str, default: Option<&str>) {
    let copied = (|| {
        note_alone(entry)?;
        let source = match default {
            Some(default) if names(&entry.join(TOOLS))?.is_empty() => {
                Source::open(root, digest(repository, default))?
            }
            _ => None,
        };
        making.unlock()?;
        let Some(source) = source else {
            return Ok(None);
        };
        let begun = entry.join(BEGUN);
        // One whose maker was killed.
        crate::job_directory::remove(&begun)?;
        let own = entry.file_name().unwrap_or_default().to_string_lossy();
        let copied = crate::tool_cache_seed::copy_tools(
            &source.tools,
            &begun,
            source.settled,
            (&source.digest, &own),
            crate::tool_cache_seed::MOST_BYTES,
        );
        if copied.as_ref().is_ok_and(|copied| copied.tools > 0) {
            // In the place of the empty one, all at once.
            std::fs::rename(&begun, entry.join(TOOLS))?;
        } else {
            crate::job_directory::remove(&begun)?;
        }
        copied.map(Some)
    })();
    match copied {
        Ok(None) => {}
        Ok(Some(copied)) => tracing::info!(
            tools = copied.tools,
            left_out = copied.left_out,
            "a new ref begins with the tools of the default branch"
        ),
        Err(error) => {
            tracing::warn!(%error, "a new ref begins without the tools of the default branch")
        }
    }
}

/// Without the time a file system notes for every change there is no telling
/// whether a tool is whole.
#[cfg(not(unix))]
fn begin(_: &File, _: &Path, _: &Path, _: &str, _: Option<&str>) {}

/// Note that no job of `entry` is at work but the one that begins now.
#[cfg(unix)]
fn note_alone(entry: &Path) -> io::Result<()> {
    open_lock(&entry.join(ALONE))?.write_all(b"\n")
}

/// The tools of the default branch, which are not deleted before this is dropped.
#[cfg(unix)]
struct Source {
    tools: PathBuf,
    /// Every job at work there began after that.
    settled: crate::tool_cache_seed::Moment,
    digest: String,
    _at_work: File,
}

#[cfg(unix)]
impl Source {
    /// Those in `digest`; `None` when no job was there yet, or none of this version.
    /// The caller holds the [`LOCK`] of `root`.
    fn open(root: &Path, digest: String) -> io::Result<Option<Self>> {
        let entry = root.join(&digest);
        let opened = File::options().read(true).write(true).open(entry.join(REF));
        let at_work = match opened {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            opened => opened?,
        };
        if is_locked(at_work.try_lock())? {
            note_alone(&entry)?;
        }
        // Another ref that begins may hold it for itself, just as shortly. One that
        // is made ready itself is not waited for: it may wait for this one.
        let mut tries = 0;
        while !is_locked(at_work.try_lock_shared())? {
            tries += 1;
            if tries == 100 {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let alone = match File::open(entry.join(ALONE)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            alone => alone?,
        };
        Ok(Some(Self {
            tools: entry.join(TOOLS),
            settled: crate::tool_cache_seed::Moment::of(&alone)?,
            digest,
            _at_work: at_work,
        }))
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

pub(crate) fn open_lock(path: &Path) -> io::Result<File> {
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
    set_aside_unused(root, gone)?;
    delete_set_aside(root)
}

/// Take away from the jobs what [`sweep`] deletes, and leave the deleting, which
/// takes long, to [`delete_in_background`].
pub fn set_aside_unused(root: &Path, gone: impl Fn(&str) -> bool) -> io::Result<()> {
    if !root.is_dir() {
        return Ok(());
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
    forget_defaults(root)
}

/// Take away the notes of [`note_default`] whose entry is gone, and those whose
/// writer was killed: the caller holds the [`LOCK`] alone, so nobody writes one.
fn forget_defaults(root: &Path) -> io::Result<()> {
    for name in names(root)? {
        if ends_with(&name, NOTING) {
            std::fs::remove_file(root.join(&name))?;
        }
        if !ends_with(&name, DEFAULT) {
            continue;
        }
        let mark = root.join(name);
        if !root.join(std::fs::read_to_string(&mark)?).is_dir() {
            std::fs::remove_file(&mark)?;
        }
    }
    Ok(())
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
    let is_gone = set_aside_shared(directory, root)?;
    if is_gone {
        delete_set_aside(root)?;
    }
    Ok(is_gone)
}

/// [`sweep_shared`], but for the deleting, as [`set_aside_unused`] is.
pub fn set_aside_shared(directory: &Path, root: &Path) -> io::Result<bool> {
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
    Ok(true)
}

pub(crate) fn names(root: &Path) -> io::Result<Vec<OsString>> {
    std::fs::read_dir(root)?
        .map(|entry| Ok(entry?.file_name()))
        .collect()
}

/// Whether `name` in a root is not the directory of a ref.
pub(crate) fn is_own(name: &OsStr) -> bool {
    name == LOCK
        || name == REMOVING
        || [SEEN, REMOVED, DEFAULT, NOTING]
            .iter()
            .any(|suffix| ends_with(name, suffix))
}

fn ends_with(name: &OsStr, suffix: &str) -> bool {
    name.to_string_lossy().ends_with(suffix)
}

/// Take `path` away from the jobs, to a name of its own in `root`, whose
/// [`LOCK`] the caller holds.
pub(crate) fn set_aside(path: &Path, root: &Path) -> io::Result<()> {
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

/// Delete what was set aside in each of `roots`, while the caller goes on. A process
/// that ends does not wait for it: what is left then has its name still, and goes
/// with the next job there or the next [`sweep`].
pub fn delete_in_background(roots: Vec<PathBuf>) {
    let delete = move || {
        for root in roots.iter().filter(|root| root.is_dir()) {
            match delete_set_aside(root) {
                Ok(0) => {}
                Ok(removed) => tracing::info!(removed, "deleted tool caches"),
                Err(error) => {
                    tracing::warn!(root = %root.display(), %error, "failed to delete tool caches")
                }
            }
        }
    };
    // Not a task of the runtime, which waits for those that block before it ends.
    let started = std::thread::Builder::new()
        .name("tool-caches".to_string())
        .spawn(delete);
    if let Err(error) = started {
        tracing::warn!(%error, "tool caches are deleted later: no thread for it");
    }
}

/// Delete what was set aside in `root`, by whomever, and what is while this goes on.
/// One at a time does; one that cannot be deleted does not keep the others, and is
/// tried again by the next.
pub(crate) fn delete_set_aside(root: &Path) -> io::Result<usize> {
    let removing = open_lock(&root.join(REMOVING))?;
    match removing.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(0),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let mut count = 0;
    let mut stay = BTreeSet::new();
    loop {
        let mut left = names(root)?;
        left.retain(|name| ends_with(name, REMOVED) && !stay.contains(name));
        if left.is_empty() {
            return Ok(count);
        }
        for name in left {
            let path = root.join(&name);
            match crate::job_directory::remove(&path) {
                Ok(()) => count += 1,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "a tool cache could not be deleted");
                    stay.insert(name);
                }
            }
        }
    }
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
        let first = ToolCache::of(root.path(), "acme/app", FEATURE, None).unwrap();
        std::fs::write(first.path().join("tool"), "feature").unwrap();
        let again = ToolCache::of(root.path(), "acme/app", FEATURE, None).unwrap();
        assert!(again.path().join("tool").is_file());
        for (repository, reference) in [
            ("acme/app", MAIN),
            ("acme/other", FEATURE),
            ("acme/app", "refs/heads/Feature"),
        ] {
            let other = ToolCache::of(root.path(), repository, reference, None).unwrap();
            let held = std::fs::read_dir(other.path()).unwrap().count();
            assert_eq!(held, 0, "{repository} {reference}");
        }
    }

    /// What `setup-*` leaves of a tool in `cache`, with a program that names the
    /// place it is installed in.
    #[cfg(unix)]
    fn install(cache: &ToolCache, tool: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let whole = cache.path().join(tool);
        let bin = whole.join("lib/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let program = bin.join("pip");
        let script = format!("#!{}/bin/python\n", whole.display());
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o555)).unwrap();
        std::os::unix::fs::symlink("lib/bin", whole.join("bin")).unwrap();
        std::os::unix::fs::symlink(&program, whole.join("pip")).unwrap();
        std::fs::write(cache.path().join(format!("{tool}.complete")), "").unwrap();
        whole
    }

    #[cfg(unix)]
    fn feature_after_main(root: &Path) -> ToolCache {
        ToolCache::of(root, "", FEATURE, Some(MAIN)).unwrap()
    }

    /// A time the file system tells from the one before.
    #[cfg(unix)]
    fn a_moment_later() {
        std::thread::sleep(Duration::from_millis(30));
    }

    /// card_19199d89beca: the copy is the ref's own, down to the paths in it.
    #[cfg(unix)]
    #[test]
    fn a_new_ref_begins_with_the_tools_of_the_default_branch() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let main = ToolCache::of(root.path(), "", MAIN, Some(MAIN)).unwrap();
        let installed = install(&main, "Python/3.12.1/x64");
        let before = std::fs::read(installed.join("bin/pip")).unwrap();
        // Not marked as whole, and no tool.
        std::fs::create_dir_all(main.path().join("node/20.0.0/x64")).unwrap();
        std::fs::write(main.path().join("notes"), "").unwrap();
        drop(main);

        let feature = feature_after_main(root.path());
        let copy = feature.path().join("Python/3.12.1/x64");
        assert!(feature.path().join("Python/3.12.1/x64.complete").is_file());
        assert!(!feature.path().join("node").exists());
        assert!(!feature.path().join("notes").exists());
        let program = copy.join("bin/pip");
        assert_eq!(
            std::fs::read_to_string(&program).unwrap(),
            format!("#!{}/bin/python\n", copy.display())
        );
        assert_eq!(
            std::fs::read_link(copy.join("pip")).unwrap(),
            copy.join("lib/bin/pip")
        );
        let (from, to) = (installed.join("lib/bin/pip"), copy.join("lib/bin/pip"));
        let [from, to] = [from, to].map(|path| std::fs::metadata(path).unwrap());
        assert_eq!(to.permissions().mode() & 0o777, 0o555);
        assert_eq!(from.modified().unwrap(), to.modified().unwrap());

        std::fs::remove_dir_all(&copy).unwrap();
        install(&feature, "node/22.0.0/x64");
        drop(feature);
        // It has begun, and is not given again what it threw away.
        let feature = feature_after_main(root.path());
        assert!(!feature.path().join("Python/3.12.1/x64").exists());
        let main = ToolCache::of(root.path(), "", MAIN, Some(MAIN)).unwrap();
        assert!(!main.path().join("node/22.0.0").exists());
        assert_eq!(std::fs::read(installed.join("bin/pip")).unwrap(), before);
    }

    /// A job of the default branch installs packages into Python while a new ref
    /// begins: half of them would be worse than none.
    #[cfg(unix)]
    #[test]
    fn a_tool_that_a_job_at_work_has_changed_is_not_copied() {
        let root = tempfile::tempdir().unwrap();
        let main = || ToolCache::of(root.path(), "", MAIN, None).unwrap();
        let first = main();
        for tool in ["Python/3.12.1/x64", "Ruby/3.3.0/x64", "node/20.0.0/x64"] {
            install(&first, tool);
        }
        drop(first);
        a_moment_later();
        let (at_work, another) = (main(), main());
        a_moment_later();
        let changed = at_work.path().join("Python/3.12.1/x64/lib/package");
        std::fs::write(changed, "half").unwrap();
        std::fs::remove_file(at_work.path().join("Ruby/3.3.0/x64/pip")).unwrap();
        install(&another, "go/1.22.0/x64");

        let feature = feature_after_main(root.path());
        let mut found = names(feature.path()).unwrap();
        found.sort();
        let with = |tool: &str| feature.path().join(format!("{tool}.complete")).exists();
        assert!(with("node/20.0.0/x64"), "{found:?}");
        for tool in ["Python/3.12.1/x64", "Ruby/3.3.0/x64", "go/1.22.0/x64"] {
            assert!(!with(tool), "{tool}");
            assert!(!feature.path().join(tool).exists(), "{tool}");
        }

        // Once those have ended, what they left is whole.
        drop((at_work, another));
        let next = ToolCache::of(root.path(), "", "refs/heads/next", Some(MAIN)).unwrap();
        assert!(next.path().join("Python/3.12.1/x64/lib/package").exists());
        assert!(next.path().join("go/1.22.0/x64.complete").exists());
    }

    /// What a job made is read as it is, and leads nowhere else.
    #[cfg(unix)]
    #[test]
    fn a_tool_is_copied_through_no_link_and_without_its_pipes() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "of the machine").unwrap();
        std::fs::create_dir(outside.path().join("x64")).unwrap();
        std::fs::write(outside.path().join("x64/secret"), "of the machine").unwrap();
        std::fs::write(outside.path().join("x64.complete"), "").unwrap();
        let main = ToolCache::of(root.path(), "", MAIN, None).unwrap();
        let whole = install(&main, "node/20.0.0/x64");
        std::os::unix::fs::symlink(outside.path(), whole.join("out")).unwrap();
        std::os::unix::fs::symlink(outside.path(), main.path().join("node/21.0.0")).unwrap();
        let piped = install(&main, "node/22.0.0/x64").join("pipe");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &piped,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RWXU,
            0,
        )
        .unwrap();
        drop(main);

        let feature = feature_after_main(root.path());
        let node = feature.path().join("node");
        assert_eq!(
            std::fs::read_link(node.join("20.0.0/x64/out")).unwrap(),
            outside.path()
        );
        assert!(!node.join("21.0.0").exists());
        assert!(!node.join("22.0.0/x64").exists());
    }

    /// The tools that were installed last are copied, as far as there is room.
    #[cfg(unix)]
    #[test]
    fn a_new_ref_begins_with_so_much_and_no_more() {
        let root = tempfile::tempdir().unwrap();
        let main = ToolCache::of(root.path(), "", MAIN, None).unwrap();
        for version in ["20.0.0", "21.0.0", "22.0.0"] {
            let whole = install(&main, &format!("node/{version}/x64"));
            std::fs::write(whole.join("node"), vec![b'n'; 100_000]).unwrap();
            a_moment_later();
        }
        let entry = main.path().parent().unwrap().to_path_buf();
        let name = entry.file_name().unwrap().to_str().unwrap();
        let settled = open_lock(&entry.join("later")).unwrap();
        settled.set_modified(SystemTime::now()).unwrap();
        let to = root.path().join("copy");
        let copied = crate::tool_cache_seed::copy_tools(
            main.path(),
            &to,
            crate::tool_cache_seed::Moment::of(&settled).unwrap(),
            (name, name),
            260_000,
        )
        .unwrap();
        assert_eq!((copied.tools, copied.left_out), (2, 1));
        let there = ["20.0.0", "21.0.0", "22.0.0"].map(|version| {
            let place = to.join("node").join(version);
            (
                place.join("x64").exists(),
                place.join("x64.complete").exists(),
            )
        });
        assert_eq!(there, [(false, false), (true, true), (true, true)]);
    }

    /// The jobs of a new ref begin at the same time, after one was killed in the
    /// middle: all of them have the tools, whole.
    #[cfg(unix)]
    #[test]
    fn all_first_jobs_of_a_ref_have_the_tools() {
        let root = tempfile::tempdir().unwrap();
        let main = ToolCache::of(root.path(), "", MAIN, None).unwrap();
        let whole = install(&main, "node/20.0.0/x64");
        for number in 0..2000 {
            std::fs::write(whole.join(format!("module-{number}")), "x").unwrap();
        }
        drop(main);
        let killed = root.path().join(digest("", FEATURE)).join(BEGUN);
        std::fs::create_dir_all(killed.join("node/20.0.0/x64")).unwrap();
        std::thread::scope(|scope| {
            let jobs = [(); 6].map(|()| {
                scope.spawn(|| {
                    let feature = feature_after_main(root.path());
                    let held = names(&feature.path().join("node/20.0.0/x64")).unwrap();
                    assert_eq!(held.len(), 2003);
                    // The next one may find it alone again.
                    drop(feature);
                })
            });
            for job in jobs {
                job.join().unwrap();
            }
        });
        assert!(!killed.exists());
    }

    /// Between two versions of the server a branch may be the default one of the
    /// other: neither waits for the other.
    #[cfg(unix)]
    #[test]
    fn two_refs_that_begin_with_each_other_do_not_wait_for_ever() {
        let root = tempfile::tempdir().unwrap();
        for _ in 0..3 {
            std::thread::scope(|scope| {
                scope.spawn(|| ToolCache::of(root.path(), "", MAIN, Some(FEATURE)).unwrap());
                scope.spawn(|| ToolCache::of(root.path(), "", FEATURE, Some(MAIN)).unwrap());
            });
            sweep(root.path(), |_| true).unwrap();
        }
    }

    #[test]
    fn the_tools_of_a_ref_go_when_it_does_or_has_no_jobs() {
        let root = tempfile::tempdir().unwrap();
        let tools = |reference| ToolCache::of(root.path(), "", reference, None).unwrap();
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
        let cache = ToolCache::of(root.path(), "", FEATURE, None).unwrap();
        let entry = cache.path().parent().unwrap().to_path_buf();
        drop(cache);
        let mut before = entry.clone().into_os_string();
        before.push(REMOVED);
        std::fs::create_dir_all(PathBuf::from(&before).join("tools/node")).unwrap();
        assert_eq!(sweep(root.path(), |_| true).unwrap(), 2);
        assert!(!entry.exists() && !Path::new(&before).exists());
    }

    /// One that cannot be judged stays, and the others are not kept by it.
    /// Jobs that begin at once may not agree which branch is the default one, when
    /// that has just changed. Whoever reads the note meanwhile finds one of the two.
    #[test]
    fn a_note_of_the_default_branch_is_never_half_written() {
        let root = tempfile::tempdir().unwrap();
        let branches = ["refs/heads/main", "refs/heads/trunk"];
        note_default(root.path(), "1", branches[0]).unwrap();
        let mark = root.path().join(format!("{}{DEFAULT}", digest("1", "")));
        let whole = branches.map(|branch| digest("1", branch));
        std::thread::scope(|scope| {
            let writers = branches.map(|branch| {
                scope.spawn(|| {
                    for _ in 0..2_000 {
                        note_default(root.path(), "1", branch).unwrap();
                    }
                })
            });
            while !writers.iter().all(|writer| writer.is_finished()) {
                let noted = std::fs::read_to_string(&mark).unwrap();
                assert!(whole.contains(&noted), "half a note: {noted:?}");
            }
        });
        // Nothing is left of the writing but what one that was killed leaves.
        assert_eq!(names(root.path()).unwrap().len(), 1);
        std::fs::create_dir_all(root.path().join(&whole[0])).unwrap();
        note_default(root.path(), "1", branches[0]).unwrap();
        std::fs::write(root.path().join(format!("1.0{NOTING}")), "").unwrap();
        sweep(root.path(), |_| false).unwrap();
        let left: Vec<_> = names(root.path())
            .unwrap()
            .into_iter()
            .filter(|name| ends_with(name, NOTING))
            .collect();
        assert_eq!(left, Vec::<OsString>::new());
        assert!(mark.is_file());
    }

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
            ToolCache::of(root.path(), "", name, None)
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
                let cache = ToolCache::of(root.path(), "", &name, None).unwrap();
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
