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
//! [`keep_all`] walks a commit's history before it writes the ref.

use std::path::Path;

use anyhow::{Context, Result};

/// [`keep_all`] for one ref.
pub async fn keep(repo_path: &Path, refname: &str, commit: &str) -> Result<()> {
    keep_all(repo_path, vec![(refname.to_string(), commit.to_string())]).await
}

/// Point every `(refname, commit)` of `refs` at its commit, all or none.
///
/// Refused when an object the commits reach is missing here, and for a name
/// outside the server's own namespaces.
pub async fn keep_all(repo_path: &Path, refs: Vec<(String, String)>) -> Result<()> {
    let repo_path = repo_path.to_path_buf();
    crate::ref_advertisement::run_blocking_ref_read(move || keep_all_blocking(&repo_path, &refs))
        .await
}

/// [`keep_all`] for a caller that is already off the async workers.
pub fn keep_all_blocking(repo_path: &Path, refs: &[(String, String)]) -> Result<()> {
    if refs.is_empty() {
        return Ok(());
    }
    for (_, commit) in refs {
        gix::ObjectId::from_hex(commit.as_bytes())
            .with_context(|| format!("{commit} is not an object id"))?;
    }
    let mut args = vec!["rev-list", "--objects", "--quiet"];
    args.extend(refs.iter().map(|(_, commit)| commit.as_str()));
    // What another ref reaches is whole already.
    args.extend(["--not", "--all"]);
    crate::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .run(&args, Some(repo_path))?
        .ensure_success()
        .context("a commit to keep is not here with its whole history")?;
    let repo = open(repo_path)?;
    write_refs(
        &repo,
        refs.iter()
            .map(|(name, commit)| (name.as_str(), Some(commit.as_str()))),
    )
}

/// Every ref under `prefix` with the object it names.
pub async fn under(repo_path: &Path, prefix: &str) -> Result<Vec<(String, String)>> {
    let prefix = prefix.to_string();
    in_repository(repo_path, move |repo| {
        let references = repo.references().context("failed to list the refs")?;
        let mut found = Vec::new();
        for reference in references
            .prefixed(prefix.as_str())
            .with_context(|| format!("failed to list {prefix}"))?
        {
            let reference =
                reference.map_err(|error| anyhow::anyhow!("failed to read a ref: {error}"))?;
            if let Some(id) = reference.target().try_id() {
                found.push((reference.name().as_bstr().to_string(), id.to_string()));
            }
        }
        Ok(found)
    })
    .await
}

/// Delete refs written by [`keep_all`]. One that is already gone is no error.
pub async fn release(repo_path: &Path, refnames: Vec<String>) -> Result<()> {
    let repo_path = repo_path.to_path_buf();
    crate::ref_advertisement::run_blocking_ref_read(move || release_blocking(&repo_path, &refnames))
        .await
}

/// [`release`] for a caller that is already off the async workers.
pub fn release_blocking(repo_path: &Path, refnames: &[String]) -> Result<()> {
    if refnames.is_empty() {
        return Ok(());
    }
    write_refs(
        &open(repo_path)?,
        refnames.iter().map(|name| (name.as_str(), None)),
    )
}

/// Which of `commits` this repository holds as commits.
pub async fn present(
    repo_path: &Path,
    commits: Vec<String>,
) -> Result<std::collections::HashSet<String>> {
    in_repository(repo_path, move |repo| {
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
    })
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
        crate::protocol::receive_pack::is_ancestor(&repo_path, &ancestor, &descendant, &[])
    })
    .await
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

async fn in_repository<T, F>(repo_path: &Path, work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&gix::Repository) -> Result<T> + Send + 'static,
{
    let repo_path = repo_path.to_path_buf();
    crate::ref_advertisement::run_blocking_ref_read(move || work(&open(&repo_path)?)).await
}

fn open(repo_path: &Path) -> Result<gix::Repository> {
    crate::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {}", repo_path.display()))
}

/// Set each ref to its object, or delete it for `None`, in one transaction.
fn write_refs<'a>(
    repo: &gix::Repository,
    refs: impl Iterator<Item = (&'a str, Option<&'a str>)>,
) -> Result<()> {
    use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

    let edits = refs
        .map(|(name, object)| {
            anyhow::ensure!(
                crate::ref_advertisement::is_server_private(name),
                "{name} is not a ref of the server's own"
            );
            let change = match object {
                Some(object) => Change::Update {
                    log: LogChange::default(),
                    expected: PreviousValue::Any,
                    new: gix::refs::Target::Object(
                        gix::ObjectId::from_hex(object.as_bytes())
                            .with_context(|| format!("{object} is not an object id"))?,
                    ),
                },
                None => Change::Delete {
                    expected: PreviousValue::Any,
                    log: RefLog::AndReference,
                },
            };
            Ok(RefEdit {
                change,
                name: name
                    .try_into()
                    .map_err(|error| anyhow::anyhow!("invalid refname {name}: {error}"))?,
                deref: false,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    repo.edit_references(edits)
        .map_err(|error| anyhow::anyhow!("failed to write the server's own refs: {error}"))?;
    Ok(())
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

    #[tokio::test]
    async fn a_kept_commit_outlives_a_collection_until_it_is_released() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, commit) = repository(temp.path());

        keep(&bare, REF, &commit).await.unwrap();
        git(&bare, &["gc", "-q", "--prune=now"]);
        let held = present(&bare, vec![commit.clone()]).await.unwrap();
        assert!(held.contains(&commit));

        release(&bare, vec![REF.to_string()]).await.unwrap();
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

        keep_all(
            &bare,
            vec![
                (REF.to_string(), main),
                ("refs/plombir/pr/1/base".to_string(), incomplete),
            ],
        )
        .await
        .expect_err("one of the commits has no parent here");

        assert!(under(&bare, "refs/plombir/").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_the_servers_own_refs_are_written() {
        let temp = tempfile::tempdir().unwrap();
        let (bare, commit) = repository(temp.path());
        keep(&bare, "refs/heads/kept", &commit)
            .await
            .expect_err("a branch is the user's");
    }
}
