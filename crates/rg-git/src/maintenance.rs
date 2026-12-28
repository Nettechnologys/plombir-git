//! Bounded maintenance of server-owned bare repositories.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};

const PUSH_QUIET: Duration = Duration::from_secs(60);
const STALE_QUARANTINE: Duration = Duration::from_secs(12 * 60 * 60);
static PENDING: OnceLock<Mutex<HashMap<PathBuf, Instant>>> = OnceLock::new();

/// Debounce auto-GC per repository. A failed run is logged; the next push or
/// nightly pass retries it. Git's own gc.pid coordinates separate processes.
pub fn after_push(repo_path: &Path) {
    let pending = PENDING.get_or_init(|| Mutex::new(HashMap::new()));
    let mut pending = pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = repo_path.to_owned();
    let first = pending.insert(path.clone(), Instant::now()).is_none();
    drop(pending);
    if !first {
        return;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(PUSH_QUIET).await;
            let ready = {
                let mut pending = PENDING
                    .get()
                    .expect("pending map initialized")
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(last_push) = pending.get(&path).copied() else {
                    return;
                };
                if last_push.elapsed() >= PUSH_QUIET {
                    pending.remove(&path);
                    true
                } else {
                    false
                }
            };
            if !ready {
                continue;
            }
            match tokio::task::spawn_blocking(move || run_auto(&path)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(%error, "git auto-GC failed"),
                Err(error) => tracing::warn!(%error, "git auto-GC task did not complete"),
            }
            return;
        }
    });
}

/// Git decides whether the loose-object or pack threshold warrants work.
/// Lowering its stock 50-pack threshold prevents a busy repository from
/// spending most of its time opening dozens of tiny packs.
pub fn run_auto(repo_path: &Path) -> Result<()> {
    run_gc(repo_path, true)
}

/// Once per day, repack in full and clear quarantines nobody owns any more.
///
/// Unreachable objects are kept. The head of a closed, squashed, rebased or
/// force-pushed pull request is one of them, and its page still reads it; the
/// gateway states that expiry for every git command it starts.
pub fn run_full(repo_path: &Path) -> Result<()> {
    if let Err(error) = sweep_stale_quarantine(repo_path) {
        tracing::warn!(repo = %repo_path.display(), error = %format!("{error:#}"),
            "stale quarantine sweep failed; proceeding with git GC");
    }
    run_gc(repo_path, false)
}

fn run_gc(repo_path: &Path, automatic: bool) -> Result<()> {
    let gateway = crate::cli_gateway::GitCommandGateway::with_timeout(Duration::from_secs(3600))?;
    let mut args = vec!["-c", "gc.autoDetach=false"];
    if automatic {
        args.extend(["-c", "gc.autoPackLimit=20"]);
    }
    args.push("gc");
    if automatic {
        args.push("--auto");
    }
    gateway
        .run(&args, Some(repo_path))?
        .ensure_success()
        .with_context(|| format!("git gc failed for {}", repo_path.display()))
}

/// List only the server's `{namespace}/{name}.git` layout. No symlink or
/// arbitrary directory below repo_root is treated as a repository.
pub fn repositories_under(repo_root: &Path) -> Result<Vec<PathBuf>> {
    let mut repos = Vec::new();
    for namespace in std::fs::read_dir(repo_root)? {
        let namespace = match namespace {
            Ok(namespace) => namespace,
            Err(error) => {
                tracing::warn!(%error, "could not inspect a git namespace directory");
                continue;
            }
        };
        let kind = match namespace.file_type() {
            Ok(kind) => kind,
            Err(error) => {
                tracing::warn!(namespace = %namespace.path().display(), %error,
                    "could not inspect a git namespace for maintenance");
                continue;
            }
        };
        if !kind.is_dir() {
            continue;
        }
        let entries = match std::fs::read_dir(namespace.path()) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(namespace = %namespace.path().display(), %error,
                    "could not list a git namespace for maintenance");
                continue;
            }
        };
        for candidate in entries {
            let candidate = match candidate {
                Ok(candidate) => candidate,
                Err(error) => {
                    tracing::warn!(namespace = %namespace.path().display(), %error,
                        "could not inspect a repository entry for maintenance");
                    continue;
                }
            };
            let kind = match candidate.file_type() {
                Ok(kind) => kind,
                Err(error) => {
                    tracing::warn!(repo = %candidate.path().display(), %error,
                        "could not inspect a repository for maintenance");
                    continue;
                }
            };
            if !kind.is_dir() || !candidate.file_name().to_string_lossy().ends_with(".git") {
                continue;
            }
            let path = candidate.path();
            if path.join("HEAD").is_file() && path.join("objects").is_dir() {
                repos.push(path);
            }
        }
    }
    Ok(repos)
}

/// Sweep every repository once a day, including repositories that no longer
/// receive pushes. The blocking pass is serialized so it cannot launch a GC
/// storm on a large instance. Shutdown stops future passes.
///
/// `before_pass` runs before each: what is due once a day too and takes locks this
/// crate does not know.
pub fn spawn_daily<F: Future<Output = ()> + Send>(
    repo_root: PathBuf,
    before_pass: impl Fn() -> F + Send + 'static,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let first = tokio::time::Instant::now() + Duration::from_secs(60 * 60);
        let mut interval = tokio::time::interval_at(first, Duration::from_secs(24 * 60 * 60));
        loop {
            tokio::select! {
                _ = interval.tick() => {},
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() { return; }
                    continue;
                }
            }
            before_pass().await;
            let root = repo_root.clone();
            match tokio::task::spawn_blocking(move || {
                let repos = repositories_under(&root)?;
                for repo in repos {
                    if let Err(error) = run_full(&repo) {
                        tracing::warn!(repo = %repo.display(), error = %format!("{error:#}"),
                            "scheduled git GC failed; the next pass retries");
                    }
                }
                Ok::<(), anyhow::Error>(())
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(error = %format!("{error:#}"), "git GC scan failed")
                }
                Err(error) => tracing::warn!(%error, "git GC scan task did not complete"),
            }
        }
    })
}

/// A process killed mid-push cannot drop its TempDir. The age bound leaves a
/// grace window; the file lock protects a live push on a shared repository
/// root even when its configured wall-clock budget is unusually long.
fn sweep_stale_quarantine(repo_path: &Path) -> Result<()> {
    let objects = repo_path.join("objects");
    for candidate in std::fs::read_dir(objects)? {
        let candidate = candidate?;
        if !candidate.file_type()?.is_dir()
            || !candidate
                .file_name()
                .to_string_lossy()
                .starts_with(".receive-quarantine-")
        {
            continue;
        }
        // A timestamp ahead of this host's clock is young, not a reason to
        // stop maintaining the whole repository.
        let age = SystemTime::now()
            .duration_since(candidate.metadata()?.modified()?)
            .unwrap_or_default();
        if age >= STALE_QUARANTINE {
            let lock_path = candidate.path().join("active.lock");
            let _lock = if lock_path.is_file() {
                let lock = std::fs::File::open(lock_path)?;
                match lock.try_lock() {
                    Ok(()) => Some(lock),
                    Err(std::fs::TryLockError::WouldBlock) => {
                        // Another process still owns this request.
                        continue;
                    }
                    Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
                }
            } else {
                None
            };
            std::fs::remove_dir_all(candidate.path())?;
        }
    }
    Ok(())
}

/// What a git that is over began to write among the objects of the repository at
/// `repo_path` and nobody has touched for `older_than`: files `tmp_*` beside the
/// loose objects and the packs, and directories `objects/tmp_objdir-*`. It is what
/// `git prune` takes for its own, and that never runs here. A fetch or a push
/// leaves its pack so if it is killed, and a big one has gigabytes of it. What a
/// `git repack` leaves is among them where nobody needs it ([`left_by_a_repack`]).
///
/// Links are not followed and not among them: git makes none of these. What cannot
/// be read is logged and left out.
pub fn unfinished_objects(repo_path: &Path, older_than: Duration) -> Vec<PathBuf> {
    let objects = repo_path.join("objects");
    if [repo_path, &objects].iter().any(|directory| {
        !std::fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.is_dir())
    }) {
        return Vec::new();
    }
    let mut unfinished = Vec::new();
    for (path, name, kind) in entries_of(&objects) {
        if kind.is_dir() && (name == "pack" || name.len() == 2) {
            let inside = entries_of(&path);
            if name == "pack" {
                unfinished.extend(left_by_a_repack(&inside, older_than));
            }
            let inside = inside.into_iter();
            unfinished.extend(inside.filter_map(|(path, name, kind)| {
                (kind.is_file() && name.starts_with("tmp_")).then_some(path)
            }));
        } else if (kind.is_file() && name.starts_with("tmp_"))
            || (kind.is_dir() && name.starts_with("tmp_objdir-"))
        {
            unfinished.push(path);
        }
    }
    unfinished.retain(|path| untouched_for(path) >= Some(older_than));
    unfinished
}

/// The files `.tmp-<pid>-pack-<hash>.*` in `pack`, a directory of packs, that a
/// `git repack` left there and nobody needs.
///
/// Such a pack is finished before it gets its last name, and git reads it by this one
/// as soon as it has an index. A later repack may then leave out what is in it, and
/// delete the loose objects it has: from then on it is the only one that has them. So
/// two kinds are left behind for good, and the rest is git's to pack again:
///
/// - without its index or without its pack, which git does not read;
/// - with a pack of the same hash under its last name, which has the same objects. Not
///   beside a multi-pack index: that may have named this one for them.
///
/// A repack somebody runs by hand holds no lock of ours, and the packs it has finished
/// lie still while it writes the next one. All of them have an index, so the first kind
/// has none of them. And nothing is taken while a file of the same process, or a
/// `tmp_*` that it might be writing, is younger than `older_than`. The number of the
/// process says nothing: it may run in another container.
fn left_by_a_repack(
    pack: &[(PathBuf, String, std::fs::FileType)],
    older_than: Duration,
) -> Vec<PathBuf> {
    let still = |path: &Path| untouched_for(path) >= Some(older_than);
    let mut writing = pack.iter().filter(|(_, name, _)| name.starts_with("tmp_"));
    if !writing.all(|(path, ..)| still(path)) {
        return Vec::new();
    }
    let size_of = |wanted: &str| {
        let mut files = pack.iter().filter(|(_, name, _)| name == wanted);
        let found = files.next().filter(|(.., kind)| kind.is_file())?;
        Some(std::fs::metadata(&found.0).ok()?.len())
    };
    // The files of each process, by the hash of the pack.
    let mut left = BTreeMap::<&str, BTreeMap<&str, Vec<_>>>::new();
    for entry in pack {
        if let Some((process, hash)) = repack_of(&entry.1) {
            let packs = left.entry(process).or_default();
            packs.entry(hash).or_default().push(entry);
        }
    }
    left.retain(|_, packs| packs.values().flatten().all(|(path, ..)| still(path)));
    let has_common_index = pack
        .iter()
        .any(|(_, name, _)| name.starts_with("multi-pack-index"));
    let mut unneeded = Vec::new();
    for (process, packs) in left {
        for (hash, files) in packs {
            // By the name alone: git follows a link.
            let has = |kind: &str| {
                let wanted = format!(".tmp-{process}-pack-{hash}.{kind}");
                files.iter().any(|(_, name, _)| *name == wanted)
            };
            let is_read = has("idx") && has("pack");
            let last = |kind: &str| size_of(&format!("pack-{hash}.{kind}"));
            let of_this = size_of(&format!(".tmp-{process}-pack-{hash}.pack"));
            let is_there_again = !has_common_index && of_this.is_some() && last("pack") == of_this;
            if is_read && !(is_there_again && last("idx").is_some()) {
                continue;
            }
            if files.iter().all(|(.., kind)| kind.is_file()) {
                unneeded.extend(files.iter().map(|(path, ..)| path.clone()));
            }
        }
    }
    unneeded
}

/// The process and the hash in `.tmp-<pid>-pack-<hash>.<kind>`.
fn repack_of(name: &str) -> Option<(&str, &str)> {
    let (process, pack) = name.strip_prefix(".tmp-")?.split_once("-pack-")?;
    let (hash, _) = pack.split_once('.')?;
    let is_process = !process.is_empty() && process.bytes().all(|byte| byte.is_ascii_digit());
    let is_hash =
        matches!(hash.len(), 40 | 64) && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
    (is_process && is_hash).then_some((process, hash))
}

/// Remove [`unfinished_objects`], and say how many there were. The caller makes
/// sure that no git is still writing them. A failure is logged only: the next
/// caller finds them again.
pub fn discard_unfinished_objects(repo_path: &Path, older_than: Duration) -> usize {
    let mut removed = 0;
    for path in unfinished_objects(repo_path, older_than) {
        let gone = match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(&path),
            Ok(_) => std::fs::remove_file(&path),
            Err(error) => Err(error),
        };
        match gone {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                path = %path.display(),
                %error,
                "could not remove what a git that broke off left among the objects of a repository"
            ),
        }
    }
    removed
}

/// How long ago anything was written at `path` or below it: a directory does not
/// tell when a file in it grows. Nothing when that cannot be found out.
fn untouched_for(path: &Path) -> Option<Duration> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    // A time ahead of this host's clock is young.
    let mut age = metadata.modified().ok()?.elapsed().unwrap_or_default();
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path).ok()? {
            age = age.min(untouched_for(&entry.ok()?.path())?);
        }
    }
    Some(age)
}

/// What is in `directory`, each with its name and what it is itself, not what a
/// link leads to.
fn entries_of(directory: &Path) -> Vec<(PathBuf, String, std::fs::FileType)> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(path = %directory.display(), %error,
                "could not look for unfinished objects in a directory of a repository");
            return Vec::new();
        }
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            Some((entry.path(), name, entry.file_type().ok()?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_ignores_non_repositories() {
        let temp = tempfile::tempdir().unwrap();
        let owner = temp.path().join("owner");
        let bare = owner.join("repo.git");
        std::fs::create_dir_all(bare.join("objects")).unwrap();
        std::fs::write(bare.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(owner.join("lookalike.git")).unwrap();
        assert_eq!(repositories_under(temp.path()).unwrap(), vec![bare]);
    }

    /// A bare repository with one commit on `main` and one on no ref, every
    /// object of both old enough for git's default expiry to delete it.
    fn repository_with_an_old_unreachable_commit(root: &Path) -> (PathBuf, String) {
        let git = crate::cli_gateway::global_gateway().as_ref().unwrap();
        let bare = root.join("repo.git");
        git.run_or_bail(&["init", "--bare", "-q", bare.to_str().unwrap()], None)
            .unwrap();
        let read = |args: &[&str]| {
            let output = git.run(args, Some(&bare)).unwrap();
            output.ensure_success().unwrap();
            output.stdout_str().trim().to_string()
        };
        let tree = read(&["hash-object", "-w", "-t", "tree", "/dev/null"]);
        let commit = |message: &str| {
            read(&[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit-tree",
                &tree,
                "-m",
                message,
            ])
        };
        let main = commit("on main");
        let pull_head = commit("head of a closed pull request");
        read(&["update-ref", "refs/heads/main", &main]);

        let old = SystemTime::now() - Duration::from_secs(60 * 24 * 60 * 60);
        for fanout in std::fs::read_dir(bare.join("objects")).unwrap() {
            let fanout = fanout.unwrap().path();
            if fanout.file_name().is_none_or(|name| name.len() != 2) {
                continue;
            }
            for object in std::fs::read_dir(fanout).unwrap() {
                // Objects are written read-only; their owner may still open
                // one for reading, which is all `futimens` asks for.
                std::fs::File::open(object.unwrap().path())
                    .unwrap()
                    .set_times(std::fs::FileTimes::new().set_modified(old))
                    .unwrap();
            }
        }
        (bare, pull_head)
    }

    fn holds(bare: &Path, object: &str) -> bool {
        crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(&["cat-file", "-e", object], Some(bare))
            .unwrap()
            .success()
    }

    /// What a `git repack` that was killed leaves is deleted where git does not read it
    /// or has the same pack under its last name, and only when it has been still for
    /// long. Anything else may be the only place an object is in.
    #[test]
    fn what_a_killed_repack_left_goes_when_nothing_needs_it() {
        const DAY: Duration = Duration::from_secs(24 * 60 * 60);
        let temp = tempfile::tempdir().unwrap();
        let (bare, unreachable) = repository_with_an_old_unreachable_commit(temp.path());
        let git = crate::cli_gateway::global_gateway().as_ref().unwrap();
        let run = |args: &[&str]| {
            let output = git.run(args, Some(&bare)).unwrap();
            output.ensure_success().unwrap();
            output.stdout_str().trim().to_owned()
        };
        let pack = bare.join("objects/pack");
        let main = run(&["rev-parse", "main"]);
        let files = |start: &str| {
            let names = std::fs::read_dir(&pack).unwrap();
            let names = names.map(|entry| entry.unwrap().file_name().into_string().unwrap());
            let mut names = names
                .filter(|name| name.starts_with(start))
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        let still_for = |name: &str, age: Duration| {
            let file = std::fs::File::open(pack.join(name)).unwrap();
            let times = std::fs::FileTimes::new().set_modified(SystemTime::now() - age);
            file.set_times(times).unwrap();
        };
        let two_days = |start: &str| {
            for name in files(start) {
                still_for(&name, 2 * DAY);
            }
        };

        // One pack that has got its last name, and copies of it under the first one.
        run(&["repack", "-d", "-q"]);
        let last = files("pack-");
        let hash = last.iter().find_map(|name| name.strip_suffix(".idx"));
        let hash = hash.unwrap().strip_prefix("pack-").unwrap().to_owned();
        let copy = |process: &str, kinds: &[&str]| {
            for kind in kinds {
                let name = format!(".tmp-{process}-pack-{hash}.{kind}");
                std::fs::copy(pack.join(format!("pack-{hash}.{kind}")), pack.join(name)).unwrap();
            }
            two_days(&format!(".tmp-{process}-"));
        };
        copy("11", &["pack", "idx"]);
        copy("12", &["pack"]);
        copy("13", &["idx"]);
        // The first of two packs is done, and the second just begun or not yet named.
        copy("14", &["pack"]);
        let other = "0".repeat(hash.len());
        let fresh = format!(".tmp-14-pack-{other}.pack");
        std::fs::write(pack.join(&fresh), "half a pack").unwrap();
        // The only pack that has the other commit: its loose object is gone.
        run(&["update-ref", "refs/heads/other", &unreachable]);
        let only = pack.join(".tmp-15-pack");
        let only = only.to_str().unwrap();
        run(&["pack-objects", "-q", "--all", "--incremental", only]);
        run(&["update-ref", "-d", "refs/heads/other"]);
        run(&["prune-packed"]);
        two_days(".tmp-15-");
        let of_the_only = files(".tmp-15-");
        assert!(of_the_only.len() >= 2 && holds(&bare, &unreachable));

        let writing = pack.join("tmp_pack_a1B2c3");
        std::fs::write(&writing, "half a pack").unwrap();
        assert_eq!(unfinished_objects(&bare, DAY), Vec::<PathBuf>::new());
        std::fs::remove_file(&writing).unwrap();

        let index = pack.join("multi-pack-index");
        std::fs::write(&index, "").unwrap();
        let mut found = unfinished_objects(&bare, DAY);
        found.sort();
        let unread = [("12", "pack"), ("13", "idx")]
            .map(|(process, kind)| pack.join(format!(".tmp-{process}-pack-{hash}.{kind}")));
        assert_eq!(found, unread);
        std::fs::remove_file(&index).unwrap();

        assert_eq!(discard_unfinished_objects(&bare, DAY), 4);
        for process in ["11", "12", "13"] {
            assert_eq!(files(&format!(".tmp-{process}-")), Vec::<String>::new());
        }
        assert_eq!(files(".tmp-14-").len(), 2);
        assert_eq!(files(".tmp-15-"), of_the_only);
        assert_eq!(files("pack-"), last);
        assert!(holds(&bare, &main) && holds(&bare, &unreachable));

        // Whoever has the repository alone need not wait. The one that is read stays all
        // the same, until git has packed what is in it once more.
        assert_eq!(discard_unfinished_objects(&bare, Duration::ZERO), 2);
        assert_eq!(files(".tmp-"), of_the_only);
        assert!(holds(&bare, &unreachable));
        run_full(&bare).unwrap();
        discard_unfinished_objects(&bare, DAY);
        assert_eq!(files(".tmp-"), Vec::<String>::new());
        assert!(holds(&bare, &main) && holds(&bare, &unreachable));
    }

    /// The daily pass used to delete the head commit of every pull request
    /// whose branch was gone, two weeks after it went.
    #[test]
    fn the_daily_pass_keeps_commits_no_ref_holds() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, pull_head) = repository_with_an_old_unreachable_commit(temp.path());

        run_full(&bare).unwrap();
        run_full(&bare).unwrap();

        assert!(holds(&bare, &pull_head), "git gc deleted a pull head");
        let loose = std::fs::read_dir(bare.join("objects"))
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().file_name().len() == 2)
            .count();
        assert_eq!(loose, 0, "kept objects must be packed, not left loose");
    }

    /// A pass takes no lock: it replaces the packs under whoever is reading, and
    /// a reader that finds one gone looks for its objects in the new one. Both
    /// readers here have read from the old pack, and then need an object they
    /// have not touched yet.
    #[tokio::test]
    async fn who_began_to_read_before_a_pass_reads_on_after_it() {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};

        let temp = tempfile::tempdir().unwrap();
        let (bare, unreachable) = repository_with_an_old_unreachable_commit(temp.path());
        let git = crate::cli_gateway::global_gateway().as_ref().unwrap();
        run_full(&bare).unwrap();
        let packs = || -> std::collections::BTreeSet<PathBuf> {
            let entries = std::fs::read_dir(bare.join("objects/pack")).unwrap();
            let paths = entries.map(|entry| entry.unwrap().path());
            paths
                .filter(|path| path.extension().is_some_and(|kind| kind == "pack"))
                .collect()
        };
        let before = packs();

        let main = git.run(&["rev-parse", "refs/heads/main"], Some(&bare));
        let main = main.unwrap().stdout_str().trim().to_string();
        let id = |hex: &str| gix::ObjectId::from_hex(hex.as_bytes()).unwrap();
        let repo = crate::repository::open(&bare).unwrap();
        repo.find_object(id(&main)).unwrap();
        let mut reader = git
            .spawn_async(&["cat-file", "--batch"], Some(&bare))
            .await
            .unwrap();
        let mut ask = reader.stdin.take().unwrap();
        let mut answers = tokio::io::BufReader::new(reader.stdout.take().unwrap());
        let mut read = async |object: &str| {
            ask.write_all(format!("{object}\n").as_bytes())
                .await
                .unwrap();
            let mut head = String::new();
            answers.read_line(&mut head).await.unwrap();
            let size = head.trim().rsplit(' ').next().unwrap().parse::<usize>();
            let size = size.unwrap_or_else(|_| panic!("{head}"));
            answers.read_exact(&mut vec![0; size + 1]).await.unwrap();
        };
        read(&main).await;

        // On a ref, the other commit moves to the pack of `main`: neither of the
        // packs the readers know is there any more.
        git.run_or_bail(
            &["update-ref", "refs/heads/back", &unreachable],
            Some(&bare),
        )
        .unwrap();
        run_full(&bare).unwrap();
        assert!(packs().is_disjoint(&before));

        repo.find_object(id(&unreachable)).unwrap();
        read(&unreachable).await;
        reader.kill().await.unwrap();
    }

    /// `git fetch`, `commit` and `rebase` collect on their own when a
    /// repository passes git's thresholds, so the expiry has to hold for a
    /// command that says nothing about it — and against the repository's own
    /// configuration.
    #[test]
    fn maintenance_a_git_command_starts_itself_keeps_them_too() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, pull_head) = repository_with_an_old_unreachable_commit(temp.path());
        let git = crate::cli_gateway::global_gateway().as_ref().unwrap();
        for (key, value) in [("gc.pruneExpire", "2.weeks.ago"), ("gc.auto", "1")] {
            git.run_or_bail(&["config", key, value], Some(&bare))
                .unwrap();
        }

        git.run_or_bail(&["-c", "gc.autoDetach=false", "gc"], Some(&bare))
            .unwrap();

        assert!(holds(&bare, &pull_head), "git gc deleted a pull head");
    }

    /// `git fetch`, `merge`, `rebase` and `commit` end in maintenance of their own.
    /// Left to run behind them, it keeps the locks of the operation that started
    /// the command; waited for, it makes a request wait for a whole `gc`. The
    /// server collects by itself, after a push and once a day.
    #[test]
    fn a_git_command_starts_no_maintenance_of_its_own() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, unreachable) = repository_with_an_old_unreachable_commit(temp.path());
        let git = crate::cli_gateway::global_gateway().as_ref().unwrap();
        let packs = || {
            let entries = std::fs::read_dir(bare.join("objects/pack")).unwrap();
            entries
                .filter(|entry| {
                    let name = entry.as_ref().unwrap().file_name();
                    name.to_string_lossy().ends_with(".pack")
                })
                .count()
        };
        git.run_or_bail(
            &["update-ref", "refs/heads/kept", &unreachable],
            Some(&bare),
        )
        .unwrap();
        // Two packs, one more than the repository says it wants, and maintenance
        // that would be over by the time the command is.
        let tree = "refs/heads/main^{tree}";
        for branch in ["one", "two"] {
            let who = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
            let args = [&who[..], &["commit-tree", tree, "-m", branch]].concat();
            let commit = git.run(&args, Some(&bare)).unwrap();
            commit.ensure_success().unwrap();
            let name = format!("refs/heads/{branch}");
            for args in [
                &["update-ref", &name, commit.stdout_str().trim()][..],
                &["repack", "-d", "-q"],
            ] {
                git.run_or_bail(args, Some(&bare)).unwrap();
            }
        }
        for (key, value) in [("gc.autoPackLimit", "1"), ("gc.autoDetach", "false")] {
            git.run_or_bail(&["config", key, value], Some(&bare))
                .unwrap();
        }
        assert_eq!(packs(), 2);

        git.run_or_bail(&["fetch", "-q", ".", "refs/heads/main"], Some(&bare))
            .unwrap();
        assert_eq!(packs(), 2, "a fetch collected the repository");

        git.run_or_bail(&["gc", "--auto", "-q"], Some(&bare))
            .unwrap();
        assert_eq!(packs(), 1, "the maintenance of the server does nothing");
    }

    #[test]
    fn fresh_quarantine_is_retained() {
        let temp = tempfile::tempdir().unwrap();
        let objects = temp.path().join("objects");
        std::fs::create_dir(&objects).unwrap();
        let live = objects.join(".receive-quarantine-live");
        std::fs::create_dir(&live).unwrap();
        sweep_stale_quarantine(temp.path()).unwrap();
        assert!(live.is_dir());
    }

    #[test]
    fn stale_quarantine_waits_for_its_owner_lock() {
        let temp = tempfile::tempdir().unwrap();
        let objects = temp.path().join("objects");
        std::fs::create_dir(&objects).unwrap();
        let stale = objects.join(".receive-quarantine-stale");
        std::fs::create_dir(&stale).unwrap();
        let active = std::fs::File::create(stale.join("active.lock")).unwrap();
        active.lock().unwrap();
        let old = SystemTime::now() - STALE_QUARANTINE - Duration::from_secs(60);
        std::fs::File::open(&stale)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();

        sweep_stale_quarantine(temp.path()).unwrap();
        assert!(stale.is_dir(), "active quarantine was removed");
        drop(active);
        sweep_stale_quarantine(temp.path()).unwrap();
        assert!(!stale.exists(), "orphaned quarantine was retained");
    }
}
