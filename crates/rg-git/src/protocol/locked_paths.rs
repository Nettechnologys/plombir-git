//! Which locked paths the new commits of a push or a merge change.
//!
//! Git can name every path a commit changes, but a few objects make a tree of
//! millions of paths, and git holds the whole list before it says the first one
//! (card_a4db13fd644c). So git is asked only for the commits, and each of them is
//! compared here with its parents along the locked paths and nowhere else.
//! A pathspec would not do: a lock may have the name of a directory, and git
//! would list everything in it.

use std::borrow::Cow;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use gix::objs::tree::EntryKind;
use gix::objs::{commit::ref_iter::Token, CommitRefIter, Find, Kind, TreeRefIter};
use gix::{oid, ObjectId};
use rg_process::work_lock::run_blocking;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use super::receive_pack::ForeignLock;

/// The most time the locks of one push or merge are looked for. A push has
/// `timeouts.git_stream_secs` for everything, and is to hear why it was refused.
pub(super) const MOST_TIME: Duration = Duration::from_secs(120);

/// Commits compared in one go on a thread that may block.
const COMMITS_AT_ONCE: usize = 256;

/// Tree entries between two looks at the clock.
const ENTRIES_BETWEEN_CLOCKS: usize = 4096;

/// Memory for the objects others are stored as a difference to, while new
/// objects are read from the pack that brought them.
const PACK_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// The new commits were not all compared in the time there is, so nobody knows
/// whether they change a locked path. The text is for the person who is refused.
#[derive(Debug, thiserror::Error)]
#[error(
    "the new commits could not be checked against the LFS locks of other people \
     in the time allowed; bring fewer of them at once"
)]
pub struct LockCheckTooLong;

/// Locks in the order of their paths, name by name, so that those in one
/// directory stand together.
#[derive(Clone)]
pub(super) struct LockedPaths(Arc<[ForeignLock]>);

impl LockedPaths {
    pub(super) fn new(locks: &[ForeignLock]) -> Self {
        let mut locks = locks.to_vec();
        locks.sort_by(|one, other| one.path.split('/').cmp(other.path.split('/')));
        Self(locks.into())
    }
}

/// The first of `locks` whose path is changed by a commit that is reachable from
/// `tips` and from no branch or tag.
///
/// Every commit counts by itself, so an edit that a later commit takes back is
/// found. `env` is where the objects of a push are before it is accepted.
pub(super) async fn first_changed(
    repo_path: &Path,
    tips: &[String],
    locks: &LockedPaths,
    env: &[(&str, &str)],
    until: Instant,
) -> Result<Option<ForeignLock>> {
    let (path, quarantine) = (repo_path.to_path_buf(), quarantine_of(env));
    let mut trees = run_blocking(move || Trees::open(&path, quarantine.as_deref(), until))
        .await
        .context("the LFS lock check did not complete")??;

    let mut child = crate::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{}", e))?
        .spawn_async_with_env(
            &[
                "rev-list",
                "--parents",
                "--stdin",
                "--not",
                "--branches",
                "--tags",
            ],
            Some(repo_path),
            env,
        )
        .await
        .context("failed to spawn git rev-list for the LFS lock check")?;
    // Git reads the whole list before it says anything. One that ended early
    // tells why in its exit status, which is looked at below.
    let mut stdin = child.stdin.take().context("git rev-list has no stdin")?;
    let list = tips.join("\n") + "\n";
    let written = tokio::time::timeout_at(until.into(), stdin.write_all(list.as_bytes()));
    if let Err(error) = written.await.map_err(|_| LockCheckTooLong)? {
        tracing::debug!(%error, "git rev-list did not read all it was asked about");
    }
    drop(stdin);

    let stdout = child.stdout.take().context("git rev-list has no stdout")?;
    let mut lines = BufReader::new(stdout).lines();
    loop {
        let batch = tokio::time::timeout_at(until.into(), next_commits(&mut lines))
            .await
            .map_err(|_| LockCheckTooLong)??;
        if batch.is_empty() {
            break;
        }
        let locks = locks.clone();
        let found;
        // Leaving early drops the child, which `spawn_async` kills.
        (trees, found) = run_blocking(move || {
            let found = trees.first_changed_by(&batch, &locks);
            (trees, found)
        })
        .await
        .context("the LFS lock check did not complete")?;
        if let Some(lock) = found? {
            return Ok(Some(lock));
        }
    }

    let status = tokio::time::timeout_at(until.into(), child.wait())
        .await
        .map_err(|_| LockCheckTooLong)?
        .context("failed to wait for git rev-list")?;
    if !status.success() {
        let mut stderr = Vec::new();
        if let Some(mut pipe) = child.stderr.take() {
            pipe.read_to_end(&mut stderr).await?;
        }
        bail!(
            "git rev-list for the LFS lock check failed ({status}): {}",
            String::from_utf8_lossy(&stderr).trim()
        );
    }
    Ok(None)
}

/// The first of `locks` whose path the one commit `commit` changes.
pub(super) fn changed_by(
    repo_path: &Path,
    commit: &str,
    locks: &LockedPaths,
    until: Instant,
) -> Result<Option<ForeignLock>> {
    let mut trees = Trees::open(repo_path, None, until)?;
    let id = ObjectId::from_hex(commit.as_bytes())
        .with_context(|| format!("'{commit}' is not a commit id"))?;
    let (_, parents) = trees.commit(&id)?;
    trees.first_changed_by(&[NewCommit { id, parents }], locks)
}

/// The object directory a push is unpacked to, when `env` names one.
fn quarantine_of(env: &[(&str, &str)]) -> Option<std::path::PathBuf> {
    env.iter()
        .find(|(name, _)| *name == "GIT_OBJECT_DIRECTORY")
        .map(|(_, directory)| directory.into())
}

struct NewCommit {
    id: ObjectId,
    parents: Vec<ObjectId>,
}

/// The next commits of `git rev-list --parents`; none at its end.
async fn next_commits(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
) -> Result<Vec<NewCommit>> {
    let mut commits = Vec::new();
    while commits.len() < COMMITS_AT_ONCE {
        let Some(line) = lines
            .next_line()
            .await
            .context("failed to read git rev-list output for the LFS lock check")?
        else {
            break;
        };
        let mut ids = line
            .split(' ')
            .map(|id| ObjectId::from_hex(id.as_bytes()))
            .collect::<Result<Vec<_>, _>>()
            .context("git rev-list named something that is not a commit")?
            .into_iter();
        let id = ids.next().context("git rev-list wrote an empty line")?;
        commits.push(NewCommit {
            id,
            parents: ids.collect(),
        });
    }
    Ok(commits)
}

/// What a name stands for in one tree.
type Entry = Option<(EntryKind, ObjectId)>;

/// The file, link or submodule `entry` is, if it is one.
fn file(entry: Entry) -> Entry {
    entry.filter(|(kind, _)| *kind != EntryKind::Tree)
}

/// The directory `entry` is, if it is one.
fn directory(entry: Entry) -> Option<ObjectId> {
    entry
        .filter(|(kind, _)| *kind == EntryKind::Tree)
        .map(|(_, id)| id)
}

/// A directory with locked paths in it that is not the same in two trees.
struct Differing {
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    /// The locks in it.
    locks: Range<usize>,
    /// Where in their paths the names in this directory begin.
    at: usize,
}

/// One name in a [`Differing`] directory that locks go through or end at.
struct Name<'l> {
    name: &'l [u8],
    locks: Range<usize>,
    old: Entry,
    new: Entry,
}

/// The names `locks[range]` have at `at`, in order.
fn names_at<'l>(locks: &[&'l ForeignLock], range: Range<usize>, at: usize) -> Vec<Name<'l>> {
    let mut names: Vec<Name<'l>> = Vec::new();
    for index in range {
        let rest = &locks[index].path.as_bytes()[at..];
        let end = rest.iter().position(|byte| *byte == b'/');
        let name = &rest[..end.unwrap_or(rest.len())];
        match names.last_mut() {
            Some(last) if last.name == name => last.locks.end = index + 1,
            _ => names.push(Name {
                name,
                locks: index..index + 1,
                old: None,
                new: None,
            }),
        }
    }
    names
}

/// The objects of a repository, and of a push into it that is not accepted yet.
struct Trees {
    /// Looked in one after the other. Replacements are not applied: what is
    /// checked is what the branch will hold (card_03ed757463d4).
    stores: Vec<Box<dyn Find + Send>>,
    buffer: Vec<u8>,
    until: Instant,
}

impl Trees {
    fn open(repo_path: &Path, quarantine: Option<&Path>, until: Instant) -> Result<Self> {
        let repo = crate::repository::open(repo_path).context("failed to open repository")?;
        let mut stores: Vec<Box<dyn Find + Send>> = Vec::new();
        if let Some(directory) = quarantine {
            let mut pushed = gix::odb::at(directory, repo.object_hash())
                .context("failed to open the objects of the push")?
                .with_pack_cache(|| {
                    Box::new(gix::odb::pack::cache::lru::MemoryCappedHashmap::new(
                        PACK_CACHE_BYTES,
                    ))
                });
            // All of the push is there by now. What it does not have is in the
            // repository, and that is no reason to list the directory again.
            pushed.refresh_never();
            stores.push(Box::new(pushed));
        }
        stores.push(Box::new(repo.objects));
        Ok(Self {
            stores,
            buffer: Vec::new(),
            until,
        })
    }

    fn check_time(&self) -> Result<()> {
        ensure!(Instant::now() < self.until, LockCheckTooLong);
        Ok(())
    }

    /// Hand the object `id`, which has to be a `kind`, to `read`.
    fn with_object<T>(
        &mut self,
        id: &oid,
        kind: Kind,
        read: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<T> {
        self.check_time()?;
        for store in &self.stores {
            let found = store
                .try_find(id, &mut self.buffer)
                .map_err(anyhow::Error::from)
                .with_context(|| format!("failed to read {id}"))?;
            if let Some(object) = found {
                ensure!(
                    object.kind == kind,
                    "{id} is a {}, not a {kind}",
                    object.kind
                );
                return read(object.data);
            }
        }
        bail!("{id} is not in the repository")
    }

    /// The tree and the parents of the commit `id`.
    fn commit(&mut self, id: &oid) -> Result<(ObjectId, Vec<ObjectId>)> {
        self.with_object(id, Kind::Commit, |data| {
            let (mut tree, mut parents) = (None, Vec::new());
            for token in CommitRefIter::from_bytes(data, id.kind()) {
                match token
                    .map_err(anyhow::Error::from)
                    .with_context(|| format!("failed to decode the commit {id}"))?
                {
                    Token::Tree { id } => tree = Some(id),
                    Token::Parent { id } => parents.push(id),
                    _ => break,
                }
            }
            Ok((tree.context("a commit without a tree")?, parents))
        })
    }

    /// The first of `locks` whose path one of `commits` changes.
    ///
    /// A merge changes a path when the result is what no parent has there: an
    /// edit made in the merge itself. What it takes from one of them is a commit
    /// of its own, looked at if it is new.
    fn first_changed_by(
        &mut self,
        commits: &[NewCommit],
        locks: &LockedPaths,
    ) -> Result<Option<ForeignLock>> {
        let all: Vec<&ForeignLock> = locks.0.iter().collect();
        for commit in commits {
            let (tree, _) = self.commit(&commit.id)?;
            let mut changed = Cow::Borrowed(all.as_slice());
            if commit.parents.is_empty() {
                changed = self.changed_between(None, tree, &changed)?.into();
            }
            for parent in &commit.parents {
                let (old, _) = self.commit(parent)?;
                changed = self.changed_between(Some(old), tree, &changed)?.into();
                if changed.is_empty() {
                    break;
                }
            }
            if let Some(lock) = changed.first() {
                return Ok(Some((*lock).clone()));
            }
        }
        Ok(None)
    }

    /// Those of `locks`, in the same order, at whose path the two trees do not
    /// have the same file. A directory is no file, as it is none for git.
    fn changed_between<'l>(
        &mut self,
        old: Option<ObjectId>,
        new: ObjectId,
        locks: &[&'l ForeignLock],
    ) -> Result<Vec<&'l ForeignLock>> {
        let mut changed = Vec::new();
        let mut left = vec![Differing {
            old,
            new: Some(new),
            locks: 0..locks.len(),
            at: 0,
        }];
        while let Some(here) = left.pop() {
            if here.old == here.new {
                continue;
            }
            let mut names = names_at(locks, here.locks, here.at);
            self.look_up(here.old, &mut names, |name| &mut name.old)?;
            self.look_up(here.new, &mut names, |name| &mut name.new)?;
            for name in names {
                let end = here.at + name.name.len();
                // A path comes before those that go on from it.
                let ending = locks[name.locks.clone()].partition_point(|l| l.path.len() == end);
                let deeper = name.locks.start + ending..name.locks.end;
                if file(name.old) != file(name.new) {
                    changed.extend(name.locks.start..deeper.start);
                }
                if !deeper.is_empty() {
                    left.push(Differing {
                        old: directory(name.old),
                        new: directory(name.new),
                        locks: deeper,
                        at: end + 1,
                    });
                }
            }
        }
        changed.sort_unstable();
        Ok(changed.into_iter().map(|index| locks[index]).collect())
    }

    /// Find `names` in the tree `id` and write what they are to `side`.
    fn look_up<'l>(
        &mut self,
        id: Option<ObjectId>,
        names: &mut [Name<'l>],
        side: impl for<'n> Fn(&'n mut Name<'l>) -> &'n mut Entry,
    ) -> Result<()> {
        // Git knows the empty tree without having it.
        let Some(id) = id.filter(|id| *id != ObjectId::empty_tree(id.kind())) else {
            return Ok(());
        };
        let until = self.until;
        self.with_object(&id, Kind::Tree, |data| {
            for (count, entry) in TreeRefIter::from_bytes(data, id.kind()).enumerate() {
                if count % ENTRIES_BETWEEN_CLOCKS == 0 {
                    ensure!(Instant::now() < until, LockCheckTooLong);
                }
                let entry = entry
                    .map_err(anyhow::Error::from)
                    .with_context(|| format!("failed to decode the tree {id}"))?;
                // Neither is a tree git makes, and what a checkout would do with
                // it is not for this check to guess.
                ensure!(
                    !entry.filename.contains(&b'/'),
                    "the tree {id} has a path for a name"
                );
                let Ok(at) = names.binary_search_by(|name| name.name.cmp(entry.filename)) else {
                    continue;
                };
                let slot = side(&mut names[at]);
                ensure!(slot.is_none(), "the tree {id} has a name twice");
                *slot = Some((entry.mode.kind(), entry.oid.to_owned()));
            }
            Ok(())
        })
    }
}
