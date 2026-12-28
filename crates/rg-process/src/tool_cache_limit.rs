//! How much room the tool caches of a runner may take, all of them together
//! ([`crate::tool_cache`]).
//!
//! Looking through a tree of a hundred thousand files takes seconds, and a runner
//! has many. So the size of a cache is noted in it, with the time it was taken at,
//! and is taken again only after a job was there: at once when a tool has come or
//! gone, which the directories above the tools say, and otherwise once an hour at
//! most. A tool that grows in its place is so seen an hour late.
//!
//! In the directory of a ref:
//!
//! ```text
//! size   the bytes on the disk, or `unknown`; dated by when they were counted
//! ```

use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::tool_cache::{
    default_entries, delete_set_aside, is_locked, is_own, last_used, names, open_lock, set_aside,
    LOCK, REF, TOOLS,
};

/// What the tool caches of one runner may take together until the operator says
/// otherwise, in MiB: ten times what a new ref may begin with.
pub const DEFAULT_MAX_MB: u64 = 20_480;

const SIZE: &str = "size";
const UNKNOWN: &str = "unknown";

/// How often the same cache is looked through while jobs use it.
const COUNTED_EVERY: Duration = Duration::from_secs(60 * 60);

/// How much earlier than now a count is dated: file systems keep time in steps.
const STEP: Duration = Duration::from_secs(1);

/// The directory of a ref.
struct Cache {
    root: PathBuf,
    path: PathBuf,
    used: SystemTime,
    is_at_work: bool,
    is_of_default: bool,
    /// `None` when not all of it could be looked through.
    bytes: Option<u64>,
}

/// Delete caches in `roots` until all that are left take `most` bytes: first the
/// one that was not used for longest, and those of default branches only when no
/// other is left. One that a job works with stays, so they may take more for as
/// long as it does.
///
/// A cache that cannot be looked through, because a job closed a directory in it
/// or nested them deeper than any tool does, goes in any case: there is no telling
/// how much it takes. How many went. This blocks.
pub fn keep_within(roots: &[PathBuf], most: u64) -> io::Result<usize> {
    let mut removed = 0;
    for root in make_room(roots, most) {
        removed += delete_set_aside(&root)?;
    }
    Ok(removed)
}

/// Take away from the jobs what [`keep_within`] deletes, and leave the deleting,
/// which takes long, to [`crate::tool_cache::delete_in_background`]: in which of
/// `roots` there is something to delete. This blocks.
pub fn make_room(roots: &[PathBuf], most: u64) -> Vec<PathBuf> {
    let mut caches = Vec::new();
    for root in roots {
        if let Err(error) = look_into(root, &mut caches) {
            tracing::warn!(root = %root.display(), %error, "tool caches could not be counted");
        }
    }
    let mut held = caches
        .iter()
        .filter_map(|cache| cache.bytes)
        .fold(0, u64::saturating_add);
    caches.retain(|cache| !cache.is_at_work);
    caches.sort_by_key(|cache| (cache.bytes.is_some(), cache.is_of_default, cache.used));
    let mut touched: Vec<PathBuf> = Vec::new();
    let mut taken = 0;
    for cache in &caches {
        if cache.bytes.is_some() && held <= most {
            break;
        }
        match take_away(cache) {
            Ok(false) => {}
            Ok(true) => {
                held = held.saturating_sub(cache.bytes.unwrap_or(0));
                taken += 1;
                if !touched.contains(&cache.root) {
                    touched.push(cache.root.clone());
                }
            }
            Err(error) => tracing::warn!(
                path = %cache.path.display(),
                %error,
                "a tool cache could not be taken away"
            ),
        }
    }
    if taken > 0 {
        tracing::info!(
            taken,
            held,
            most,
            "took tool caches away: together they took more than allowed"
        );
    }
    if held > most {
        tracing::debug!(held, most, "the tool caches in use take more than all may");
    }
    touched
}

/// Add the caches in `root`.
fn look_into(root: &Path, caches: &mut Vec<Cache>) -> io::Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    let first = caches.len();
    {
        // Two that ask at once whether a job is at work would take each other for
        // one.
        let making = open_lock(&root.join(LOCK))?;
        making.lock()?;
        let defaults = default_entries(root)?;
        for name in names(root)? {
            if is_own(&name) {
                continue;
            }
            let path = root.join(&name);
            let is_of_default = defaults.contains(&name);
            match state(&path) {
                Ok(None) => {}
                Ok(Some((used, is_at_work))) => caches.push(Cache {
                    root: root.to_path_buf(),
                    path,
                    used,
                    is_at_work,
                    is_of_default,
                    bytes: Some(0),
                }),
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "a tool cache is not counted")
                }
            }
        }
    }
    // This may take long, and no job waits for it.
    for cache in &mut caches[first..] {
        match bytes_of(cache) {
            Ok(bytes) => cache.bytes = bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %cache.path.display(), %error, "a tool cache is not counted")
            }
        }
    }
    Ok(())
}

/// When a job last used the cache at `path`, and whether one does now. `None` for
/// what is none.
fn state(path: &Path) -> io::Result<Option<(SystemTime, bool)>> {
    let file = match File::options().read(true).write(true).open(path.join(REF)) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None)
        }
        file => file?,
    };
    let is_at_work = !is_locked(file.try_lock())?;
    Ok(Some((last_used(path, &file)?, is_at_work)))
}

/// Take `cache` away, unless a job has used it meanwhile. Whether it is gone,
/// which may be another's doing.
fn take_away(cache: &Cache) -> io::Result<bool> {
    let gone = (|| {
        let making = open_lock(&cache.root.join(LOCK))?;
        making.lock()?;
        match state(&cache.path)? {
            None => Ok(true),
            Some((used, is_at_work)) if is_at_work || used != cache.used => Ok(false),
            Some(_) => set_aside(&cache.path, &cache.root).map(|()| true),
        }
    })();
    match gone {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        gone => gone,
    }
}

/// What `cache` takes: what is noted there, or else what is counted now.
fn bytes_of(cache: &Cache) -> io::Result<Option<u64>> {
    let place = cache.path.join(SIZE);
    if let Some((bytes, counted)) = noted(&place) {
        let is_used_since = cache.is_at_work || cache.used > counted;
        if !is_used_since || !is_due(counted) && !has_new_tools(&cache.path, counted) {
            return Ok(bytes);
        }
    }
    let begun = SystemTime::now();
    let bytes = crate::job_directory::system::measure(&cache.path)?;
    let mut note = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&place)?;
    let text = bytes.map_or_else(|| UNKNOWN.to_string(), |bytes| bytes.to_string());
    note.write_all(format!("{text}\n").as_bytes())?;
    note.set_modified(begun - STEP)?;
    Ok(bytes)
}

/// The size that is noted at `place`, and when it was counted; `None` when there is
/// none, or one that is being written.
fn noted(place: &Path) -> Option<(Option<u64>, SystemTime)> {
    let text = std::fs::read_to_string(place).ok()?;
    let counted = std::fs::metadata(place).ok()?.modified().ok()?;
    let bytes = match text.lines().next()? {
        UNKNOWN => None,
        bytes => Some(bytes.parse().ok()?),
    };
    Some((bytes, counted))
}

/// Whether so much time is gone since `counted`, or it is no time of the past.
fn is_due(counted: SystemTime) -> bool {
    counted.elapsed().map_or(true, |ago| ago >= COUNTED_EVERY)
}

/// Whether a tool has come to the cache at `path`, or gone, after `counted`: a tool
/// is `<tool>/<version>/<arch>`. What is dated later than now is no sign of it: a
/// job may date its files as it likes.
fn has_new_tools(path: &Path, counted: SystemTime) -> bool {
    let now = SystemTime::now();
    let mut level = vec![path.join(TOOLS)];
    for _ in 0..3 {
        let mut below = Vec::new();
        for directory in level {
            let Ok(metadata) = std::fs::symlink_metadata(&directory) else {
                continue;
            };
            if !metadata.is_dir() {
                continue;
            }
            if metadata
                .modified()
                .is_ok_and(|changed| changed > counted && changed <= now)
            {
                return true;
            }
            let names = names(&directory).unwrap_or_default();
            below.extend(names.into_iter().map(|name| directory.join(name)));
        }
        level = below;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_cache::ToolCache;

    const MIB: usize = 1024 * 1024;

    fn install(cache: &ToolCache, tool: &str, bytes: usize) -> PathBuf {
        let place = cache.path().join(tool);
        std::fs::create_dir_all(&place).unwrap();
        // Something no file system makes smaller.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let noise: Vec<u8> = std::iter::repeat_with(|| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()
        })
        .take(bytes / 8)
        .flatten()
        .collect();
        std::fs::write(place.join("program"), noise).unwrap();
        place
    }

    /// The cache of `reference` in `root` with a tool of one MiB, last used `ago`.
    fn left(root: &Path, repository: &str, reference: &str, ago: u64) -> PathBuf {
        let cache = ToolCache::of(root, repository, reference, Some("refs/heads/main")).unwrap();
        let tools = cache.path().to_path_buf();
        install(&cache, "node/22/x64", MIB);
        drop(cache);
        used(&tools, Duration::from_secs(ago));
        tools
    }

    fn used(tools: &Path, ago: Duration) {
        for name in [REF, crate::tool_cache::ENDED] {
            let file = File::options()
                .write(true)
                .open(tools.with_file_name(name))
                .unwrap();
            file.set_modified(SystemTime::now() - ago).unwrap();
        }
    }

    fn there(paths: &[&PathBuf]) -> Vec<bool> {
        paths.iter().map(|path| path.is_dir()).collect()
    }

    /// Two MiB and a half have room for two of these.
    const TWO: u64 = 5 * MIB as u64 / 2;

    /// card_5e618eeab68f: the one of longest ago goes first, and that of a default
    /// branch last, though nobody has used it for longer still.
    #[test]
    fn the_cache_unused_for_longest_goes_and_the_default_branch_last() {
        let root = tempfile::tempdir().unwrap();
        let left = |reference, ago| left(root.path(), "1", reference, ago);
        let main = left("refs/heads/main", 900);
        let newest = left("refs/heads/newest", 100);
        let oldest = left("refs/heads/oldest", 800);
        let older = left("refs/pull/3/head", 700);
        let all = [&main, &oldest, &older, &newest];
        let roots = [root.path().to_path_buf()];

        assert_eq!(keep_within(&roots, 5 * MIB as u64).unwrap(), 0);
        assert_eq!(there(&all), [true; 4]);
        assert_eq!(keep_within(&roots, TWO).unwrap(), 2);
        assert_eq!(there(&all), [true, false, false, true]);
        assert_eq!(keep_within(&roots, 3 * MIB as u64 / 2).unwrap(), 1);
        assert_eq!(there(&all), [true, false, false, false]);
        assert_eq!(keep_within(&roots, 0).unwrap(), 1);
        assert_eq!(there(&all), [false; 4]);
    }

    /// Deleting takes as long as it takes, and no job is to wait for it. Whoever was
    /// to do it may be stopped before the end; the next does it.
    #[test]
    fn what_goes_is_out_of_the_way_before_it_is_deleted() {
        let root = tempfile::tempdir().unwrap();
        let feature = left(root.path(), "1", "refs/heads/feature", 100);
        let roots = [root.path().to_path_buf()];
        let waiting = || {
            let names = names(root.path()).unwrap();
            let set_aside =
                |name: &&std::ffi::OsString| name.to_string_lossy().ends_with(".removed");
            names.iter().filter(set_aside).count()
        };
        assert_eq!(make_room(&roots, 0), roots);
        assert_eq!((there(&[&feature]), waiting()), (vec![false], 1));

        // Nothing is over the limit any more, and it still goes.
        assert_eq!(make_room(&roots, TWO), Vec::<PathBuf>::new());
        crate::tool_cache::delete_in_background(roots.to_vec());
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while waiting() > 0 {
            assert!(std::time::Instant::now() < deadline, "it was not deleted");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The runner of a server has a root for each repository, and one limit.
    #[test]
    fn the_limit_is_one_for_all_roots() {
        let temp = tempfile::tempdir().unwrap();
        let roots = ["1", "2", "3"].map(|name| temp.path().join(name));
        let feature = "refs/heads/feature";
        let first = left(&roots[0], "", feature, 300);
        let second = left(&roots[1], "", "refs/heads/main", 900);
        let third = left(&roots[2], "", feature, 200);
        assert_eq!(keep_within(&roots, TWO).unwrap(), 1);
        assert_eq!(there(&[&first, &second, &third]), [false, true, true]);
        // Neither one that is not there, nor what is no cache.
        std::fs::write(temp.path().join("file"), "").unwrap();
        let none = ["none", "file"].map(|name| temp.path().join(name));
        assert_eq!(keep_within(&none, 0).unwrap(), 0);
        assert!(!none[0].exists());
    }

    /// Whatever it takes, and however long ago its job began.
    #[test]
    fn a_cache_a_job_works_with_stays() {
        let root = tempfile::tempdir().unwrap();
        let feature = "refs/heads/feature";
        let at_work = ToolCache::of(root.path(), "1", feature, None).unwrap();
        install(&at_work, "node/22/x64", 4 * MIB);
        let own = at_work.path().to_path_buf();
        let other = left(root.path(), "1", "refs/heads/other", 100);
        used(&other, Duration::ZERO);
        File::create(own.with_file_name(crate::tool_cache::ENDED)).unwrap();
        used(&own, Duration::from_secs(900));
        let roots = [root.path().to_path_buf()];
        assert_eq!(keep_within(&roots, TWO).unwrap(), 1);
        assert_eq!(there(&[&own, &other]), [true, false]);
        drop(at_work);
        assert_eq!(keep_within(&roots, TWO).unwrap(), 1);
        assert_eq!(there(&[&own]), [false]);
    }

    /// The default branch is what the last job was told.
    #[test]
    fn a_branch_that_is_no_longer_the_default_one_is_as_any_other() {
        let root = tempfile::tempdir().unwrap();
        let old = left(root.path(), "1", "refs/heads/main", 900);
        let new = left(root.path(), "1", "refs/heads/trunk", 800);
        let feature = left(root.path(), "1", "refs/heads/feature", 100);
        let trunk = Some("refs/heads/trunk");
        drop(ToolCache::of(root.path(), "1", "refs/heads/feature", trunk).unwrap());
        let roots = [root.path().to_path_buf()];
        assert_eq!(keep_within(&roots, TWO).unwrap(), 1);
        assert_eq!(there(&[&old, &new, &feature]), [false, true, true]);
        assert_eq!(keep_within(&roots, 3 * MIB as u64 / 2).unwrap(), 1);
        assert_eq!(there(&[&new, &feature]), [true, false]);
    }

    /// A pass does not look through the trees again: what a file inside a tool
    /// takes since is not seen before the hour is over. A new tool is, at once.
    #[test]
    fn a_cache_is_counted_again_only_when_that_may_say_something_new() {
        let root = tempfile::tempdir().unwrap();
        let feature = "refs/heads/feature";
        let cache = ToolCache::of(root.path(), "1", feature, None).unwrap();
        let tool = install(&cache, "node/22/x64", MIB);
        let entry = cache.path().parent().unwrap().to_path_buf();
        let long_ago = SystemTime::now() - Duration::from_secs(60);
        for directory in ["tools", "tools/node", "tools/node/22"] {
            let directory = File::open(entry.join(directory)).unwrap();
            directory.set_modified(long_ago).unwrap();
        }
        let count = || {
            let mut caches = Vec::new();
            look_into(root.path(), &mut caches).unwrap();
            let bytes = caches[0].bytes.unwrap();
            usize::try_from(bytes).unwrap() / MIB
        };
        assert_eq!(count(), 1);
        std::fs::write(tool.join("cache"), vec![1_u8; 2 * MIB]).unwrap();
        assert_eq!(count(), 1, "the tree was looked through again");

        let size = File::options().write(true).open(entry.join(SIZE)).unwrap();
        size.set_modified(SystemTime::now() - COUNTED_EVERY)
            .unwrap();
        assert_eq!(count(), 3, "it was not looked through after an hour");

        install(&cache, "go/1.24/x64", MIB);
        assert_eq!(count(), 4, "a new tool was not seen");

        // Nobody was there since, so there is nothing to look for.
        drop(cache);
        assert_eq!(count(), 4);
        let size = File::options().write(true).open(entry.join(SIZE)).unwrap();
        size.set_modified(SystemTime::now() + STEP).unwrap();
        std::fs::remove_dir_all(entry.join(TOOLS).join("go")).unwrap();
        assert_eq!(count(), 4);
    }

    /// What a job hides from the count does not get it more room.
    #[cfg(unix)]
    #[test]
    fn a_cache_that_cannot_be_counted_goes() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let closed = left(root.path(), "1", "refs/heads/closed", 100);
        let open = left(root.path(), "1", "refs/heads/open", 900);
        let hidden = closed.join("node/22/x64");
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&hidden).is_ok() {
            eprintln!("skipped: this account may read anywhere");
            return;
        }
        let roots = [root.path().to_path_buf()];
        assert_eq!(keep_within(&roots, 5 * MIB as u64).unwrap(), 1);
        assert_eq!(there(&[&closed, &open]), [false, true]);
    }
}
