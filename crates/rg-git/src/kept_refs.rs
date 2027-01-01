//! Refs of the server's own that keep commits no branch or tag may hold.
//!
//! Nothing this server runs deletes an unreachable object: the git gateway
//! starts every command with `gc.pruneExpire=never`. These refs are what a
//! repository can be collected by — on this server once there is a lock that
//! keeps a collection and a writer apart, or by whoever runs `git gc` in a copy
//! of it — without losing what its pull requests need. Until then a ref written
//! while a collection runs needs no more care than any other.
//!
//! What does need care is a ref at a commit with a hole in its history: every
//! later command that walks all refs fails on it, `git gc` first. So
//! [`keep_all_blocking`] walks a commit's history before it writes the ref.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::ref_transaction::{change_refs, RefChange, Was};

/// How long the server waits for whoever has the lock file of a ref, or of all the
/// packed ones. Moving a ref takes a moment and packing them not much longer, so a
/// lock that is there for longer was left behind. Git by itself gives up on a ref
/// after a tenth of a second.
pub const REF_LOCK_WAIT: Duration = Duration::from_secs(5);

/// For a `git rev-list … --not --all` of a repository whose refs others delete: one
/// that is gone between being listed and being read is broken to git, which then
/// refuses to walk at all. Left out, it only makes the walk longer. The side that
/// receives a push does such a walk, too. Not for a walk that finds something by the
/// refs it reads, let alone deletes what they do not reach.
pub const SKIP_GONE_REFS: (&str, &str) = ("GIT_REF_PARANOIA", "0");

/// Point every `(refname, commit)` of `refs` at its commit, all or none.
///
/// Refused when an object the commits reach is missing here, and for a name
/// outside the server's own namespaces.
///
/// Blocking, and so is every `_blocking` function here: the thread they run on goes
/// on when its caller is gone, and has to keep the right to write to the repository
/// for that long. Only the caller has that right to give.
///
/// Whatever the refs held before is let go of. Where somebody else may write one of
/// them at the same time that is their commit: [`keep_new_blocking`] and
/// [`replace_blocking`] are for those.
pub fn keep_all_blocking(repo_path: &Path, refs: &[(String, String)]) -> Result<()> {
    keep_if_blocking(repo_path, refs, Was::Anything)
}

/// [`keep_all_blocking`], refused if one of the refs is at another commit already.
pub fn keep_new_blocking(repo_path: &Path, refs: &[(String, String)]) -> Result<()> {
    let missing = |refs: &[(String, String)]| -> Result<Vec<(String, String)>> {
        let repo = open(repo_path)?;
        let mut missing = Vec::new();
        for (name, commit) in refs {
            if at(&repo, name)?.as_ref() != Some(commit) {
                missing.push((name.clone(), commit.clone()));
            }
        }
        Ok(missing)
    };
    let mut left = missing(refs)?;
    while let Err(error) = keep_if_blocking(repo_path, &left, Was::Missing) {
        // Somebody may have kept some of the same meanwhile.
        let still = missing(&left)?;
        if still.len() == left.len() {
            return Err(error);
        }
        left = still;
    }
    Ok(())
}

/// Point `refname` at `commit`, provided that it is still at `was`, or still
/// missing for `None`. `false` if it is not: somebody else has written it since, and
/// what they wrote stands.
pub fn replace_blocking(
    repo_path: &Path,
    refname: &str,
    commit: &str,
    was: Option<&str>,
) -> Result<bool> {
    let expected = was.map_or(Was::Missing, Was::At);
    let refs = [(refname.to_string(), commit.to_string())];
    let Err(error) = keep_if_blocking(repo_path, &refs, expected) else {
        return Ok(true);
    };
    // Asked of the ref and not of the error: whoever is writing it may as well have
    // been in the way of its lock.
    let now = at(&open(repo_path)?, refname)?;
    if now.as_deref() == was {
        Err(error)
    } else {
        // Kept at this very commit by somebody else, it is kept.
        Ok(was.is_none() && now.as_deref() == Some(commit))
    }
}

/// The object `refname` is at, if it is there.
fn at(repo: &gix::Repository, refname: &str) -> Result<Option<String>> {
    Ok(repo
        .try_find_reference(refname)
        .with_context(|| format!("failed to read {refname}"))?
        .and_then(|reference| reference.target().try_id().map(|id| id.to_string())))
}

fn object_id(commit: &str) -> Result<gix::ObjectId> {
    gix::ObjectId::from_hex(commit.as_bytes())
        .with_context(|| format!("{commit} is not an object id"))
}

fn keep_if_blocking(repo_path: &Path, refs: &[(String, String)], was: Was<'_>) -> Result<()> {
    if refs.is_empty() {
        return Ok(());
    }
    for (_, commit) in refs {
        object_id(commit)?;
    }
    let mut args = vec!["rev-list", "--objects", "--quiet"];
    args.extend(refs.iter().map(|(_, commit)| commit.as_str()));
    // What another ref reaches is whole already.
    args.push("--not");
    args.extend(crate::ref_advertisement::EVERY_REF);
    crate::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .run_with_env(&args, Some(repo_path), &[SKIP_GONE_REFS])?
        .ensure_success()
        .context("a commit to keep is not here with its whole history")?;
    let refs = refs.iter().map(|(name, commit)| (&**name, Some(&**commit)));
    write_refs(repo_path, refs, was)
}

/// [`under_blocking`] on a thread of its own.
pub async fn under(repo_path: &Path, prefix: &str) -> Result<Vec<(String, String)>> {
    let (repo_path, prefix) = (repo_path.to_path_buf(), prefix.to_string());
    crate::ref_advertisement::run_blocking_ref_read(move || under_blocking(&repo_path, &prefix))
        .await
}

/// Every ref under `prefix` with the object it names.
pub fn under_blocking(repo_path: &Path, prefix: &str) -> Result<Vec<(String, String)>> {
    let repo = open(repo_path)?;
    let references = repo.references().context("failed to list the refs")?;
    let mut found = Vec::new();
    for reference in references
        .prefixed(prefix)
        .with_context(|| format!("failed to list {prefix}"))?
    {
        let reference =
            reference.map_err(|error| anyhow::anyhow!("failed to read a ref: {error}"))?;
        if let Some(id) = reference.target().try_id() {
            found.push((reference.name().as_bstr().to_string(), id.to_string()));
        }
    }
    Ok(found)
}

/// Delete refs written by [`keep_all_blocking`]. One that is already gone is no
/// error.
pub fn release_blocking(repo_path: &Path, refnames: &[String]) -> Result<()> {
    if refnames.is_empty() {
        return Ok(());
    }
    let refs = refnames.iter().map(|name| (&**name, None));
    write_refs(repo_path, refs, Was::Anything)
}

/// Which of `commits` this repository holds as commits.
pub fn present_blocking(
    repo_path: &Path,
    commits: Vec<String>,
) -> Result<std::collections::HashSet<String>> {
    let repo = open(repo_path)?;
    let mut present = std::collections::HashSet::new();
    for commit in commits {
        let Ok(id) = gix::ObjectId::from_hex(commit.as_bytes()) else {
            continue;
        };
        let header = repo
            .try_find_header(id)
            .with_context(|| format!("failed to look up commit {commit}"))?;
        if header.is_some_and(|header| header.kind() == gix::object::Kind::Commit) {
            present.insert(commit);
        }
    }
    Ok(present)
}

/// [`present_blocking`] on a thread of its own.
pub async fn present(
    repo_path: &Path,
    commits: Vec<String>,
) -> Result<std::collections::HashSet<String>> {
    let repo_path = repo_path.to_path_buf();
    crate::ref_advertisement::run_blocking_ref_read(move || present_blocking(&repo_path, commits))
        .await
}

/// Whether `ancestor` is reachable from `descendant`; both are full commit ids
/// the repository holds.
pub async fn is_ancestor(repo_path: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let (repo_path, ancestor, descendant) = (
        repo_path.to_path_buf(),
        ancestor.to_string(),
        descendant.to_string(),
    );
    crate::ref_advertisement::run_blocking_ref_read(move || {
        is_ancestor_blocking(&repo_path, &ancestor, &descendant)
    })
    .await
}

/// [`is_ancestor`] on this thread.
pub fn is_ancestor_blocking(repo_path: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    crate::protocol::receive_pack::is_ancestor(repo_path, ancestor, descendant, &[])
}

/// Whether one of the refs that `patterns` match, as `git for-each-ref` reads
/// them, reaches `commit`, which the repository must hold.
pub async fn any_contains(repo_path: &Path, patterns: Vec<String>, commit: &str) -> Result<bool> {
    let (repo_path, contains) = (repo_path.to_path_buf(), format!("--contains={commit}"));
    crate::ref_advertisement::run_blocking_ref_read(move || {
        let mut args = vec![
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            &contains,
        ];
        args.extend(patterns.iter().map(String::as_str));
        let output = crate::cli_gateway::global_gateway()
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .run(&args, Some(&repo_path))?;
        output
            .ensure_success()
            .context("failed to look a commit up in the server's own refs")?;
        Ok(!output.stdout_str().trim().is_empty())
    })
    .await
}

fn open(repo_path: &Path) -> Result<gix::Repository> {
    crate::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {}", repo_path.display()))
}

/// Point each ref at its commit, or delete it for `None`: all of them if every one is
/// as `was` says, or none.
fn write_refs<'a>(
    repo_path: &Path,
    refs: impl Iterator<Item = (&'a str, Option<&'a str>)>,
    was: Was<'a>,
) -> Result<()> {
    let changes = refs
        .map(|(name, to)| {
            anyhow::ensure!(
                crate::ref_advertisement::is_server_private(name),
                "{name} is not a ref of the server's own"
            );
            Ok(RefChange { name, to, was })
        })
        .collect::<Result<Vec<_>>>()?;
    change_refs(repo_path, &changes, "kept by the server", None)
        .context("failed to write the server's own refs")
}

#[cfg(test)]
mod tests {
    use super::*;

    const REF: &str = "refs/plombir/pr/1/head";

    fn git(bare: &Path, args: &[&str]) -> String {
        let output = crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(args, Some(bare))
            .unwrap();
        output.ensure_success().unwrap();
        output.stdout_str().trim().to_string()
    }

    fn commit(bare: &Path, parent: Option<&str>, message: &str) -> String {
        let tree = git(bare, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
        let mut args = vec![
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit-tree",
            &tree,
            "-m",
            message,
        ];
        args.extend(parent.iter().flat_map(|parent| ["-p", *parent]));
        git(bare, &args)
    }

    /// A bare repository with one commit on `main` and one on no ref.
    fn repository(root: &Path) -> (std::path::PathBuf, String) {
        let bare = root.join("repo.git");
        git(root, &["init", "--bare", "-q", bare.to_str().unwrap()]);
        let main = commit(&bare, None, "on main");
        git(&bare, &["update-ref", "refs/heads/main", &main]);
        let unreached = commit(&bare, None, "head of a closed pull request");
        (bare, unreached)
    }

    /// card_589d9c711863: a ref another operation deletes meanwhile is listed and then
    /// not there to be read, which to git is the same as this one.
    #[test]
    fn a_ref_that_cannot_be_read_is_not_a_hole_in_the_history() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, commit) = repository(temp.path());
        let gone = bare.join("refs/plombir/pr/2/publishing");
        std::fs::create_dir_all(gone.parent().unwrap()).unwrap();
        std::fs::write(gone, "").unwrap();

        keep_all_blocking(&bare, &[(REF.to_string(), commit)]).unwrap();
    }

    /// A job of CI starts with a working tree whose `HEAD` names no commit yet.
    #[test]
    fn a_commit_is_kept_while_a_job_of_ci_starts() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, head) = repository(temp.path());
        let parent = commit(&bare, None, "goes");
        let incomplete = commit(&bare, Some(&parent), "its parent goes");
        let (fanout, rest) = parent.split_at(2);
        std::fs::remove_file(bare.join("objects").join(fanout).join(rest)).unwrap();
        crate::test_support::starting_working_tree(&bare, temp.path());

        keep_all_blocking(&bare, &[(REF.to_string(), head.clone())]).unwrap();
        keep_all_blocking(&bare, &[(REF.to_string(), incomplete)])
            .expect_err("the commit has no parent here");
        let held = under_blocking(&bare, REF).unwrap();
        assert_eq!(held, [(REF.to_string(), head)]);
    }

    /// card_589d9c711863: git packs refs in the background, and has this lock for as
    /// long as that takes.
    #[test]
    fn a_ref_is_written_and_deleted_once_the_lock_is_free() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, commit) = repository(temp.path());
        git(&bare, &["pack-refs", "--all"]);
        let while_locked = |lock: &str, work: &dyn Fn() -> Result<()>| {
            let lock = bare.join(lock);
            std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
            std::fs::write(&lock, "").unwrap();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(1500));
                    std::fs::remove_file(&lock).expect("the lock was not respected");
                });
                work().unwrap();
            });
        };
        for lock in ["packed-refs.lock".to_string(), format!("{REF}.lock")] {
            while_locked(&lock, &|| {
                keep_all_blocking(&bare, &[(REF.to_string(), commit.clone())])
            });
            assert_eq!(under_blocking(&bare, REF).unwrap().len(), 1, "{lock}");
            while_locked(&lock, &|| release_blocking(&bare, &[REF.to_string()]));
            assert_eq!(under_blocking(&bare, REF).unwrap(), [], "{lock}");
        }
    }

    /// Written only where it was read: another commit there, a ref that has gone and
    /// one that has come stay as they are. A ref that nobody has changed and that
    /// still cannot be written is a failure, and not somebody else's turn.
    #[test]
    fn a_ref_is_replaced_only_where_it_was_read() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, first) = repository(temp.path());
        let [second, third] = ["second", "third"].map(|message| commit(&bare, None, message));
        let (first, second, third) = (first.as_str(), second.as_str(), third.as_str());
        let held = || {
            let refs = under_blocking(&bare, REF).unwrap();
            refs.into_iter().next().map(|(_, commit)| commit)
        };
        let replace = |commit, was| replace_blocking(&bare, REF, commit, was);

        assert!(!replace(second, Some(first)).unwrap(), "there was no ref");
        assert_eq!(held(), None);
        assert!(replace(first, None).unwrap());
        assert!(!replace(second, None).unwrap(), "there was one");
        assert!(replace(second, Some(first)).unwrap());
        assert!(!replace(third, Some(first)).unwrap(), "it was at another");
        assert!(replace(second, Some(second)).unwrap());
        assert_eq!(held().as_deref(), Some(second));

        git(&bare, &["pack-refs", "--all"]);
        assert!(!replace(third, Some(first)).unwrap());
        assert!(!replace(third, None).unwrap(), "a packed ref is one too");

        let lock = bare.join(format!("{REF}.lock"));
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "").unwrap();
        assert!(replace(third, Some(second)).is_err());
        assert!(!replace(third, Some(first)).unwrap());
        assert!(keep_new_blocking(&bare, &[(REF.to_string(), third.to_string())]).is_err());
        assert_eq!(held().as_deref(), Some(second));
    }

    #[tokio::test]
    async fn a_kept_commit_outlives_a_collection_until_it_is_released() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, commit) = repository(temp.path());

        keep_all_blocking(&bare, &[(REF.to_string(), commit.clone())]).unwrap();
        git(&bare, &["gc", "-q", "--prune=now"]);
        let held = present(&bare, vec![commit.clone()]).await.unwrap();
        assert!(held.contains(&commit));

        release_blocking(&bare, &[REF.to_string()]).unwrap();
        git(&bare, &["gc", "-q", "--prune=now"]);
        let held = present(&bare, vec![commit.clone()]).await.unwrap();
        assert!(held.is_empty(), "the control: nothing else kept it");
    }

    #[tokio::test]
    async fn an_incomplete_commit_changes_no_ref() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, parent) = repository(temp.path());
        let incomplete = commit(&bare, Some(&parent), "its parent goes");
        let (fanout, rest) = parent.split_at(2);
        std::fs::remove_file(bare.join("objects").join(fanout).join(rest)).unwrap();
        let main = git(&bare, &["rev-parse", "refs/heads/main"]);

        keep_all_blocking(
            &bare,
            &[
                (REF.to_string(), main),
                ("refs/plombir/pr/1/base".to_string(), incomplete),
            ],
        )
        .expect_err("one of the commits has no parent here");

        assert!(under(&bare, "refs/plombir/").await.unwrap().is_empty());
    }

    #[test]
    fn only_the_servers_own_refs_are_written() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, commit) = repository(temp.path());
        keep_all_blocking(&bare, &[("refs/heads/kept".to_string(), commit)])
            .expect_err("a branch is the user's");
    }
}
