//! What `git rebase` does to the commits of a pull request, without a worktree.
//!
//! Git lays the whole tree of the head out on the disk first, and a few objects
//! are any number of files (card_4f3cc56605bf). Here each commit is merged as
//! trees are, by the engine and within the limits of an ordinary merge, and only
//! what is new gets written.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gix::bstr::{BStr, ByteSlice};
use gix::ObjectId;
use rg_git::merge_walk;

use super::service::{merge_signature_time, plombir_git_merge_trees, GitPerson, TreeMerge};

/// How long the commits of one pull request may take together.
const MOST_TIME: Duration = Duration::from_secs(120);

/// Trees that several commits have in common are read once.
const OBJECT_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// How the commits came out.
pub(super) enum Replayed {
    /// The last one, on top of the others.
    At(ObjectId),
    /// One of them needs a person. The text is for the log.
    Conflicted(String),
    /// See [`super::service::MERGE_TOO_LARGE`].
    TooLarge,
}

/// A commit to replay.
struct Pick {
    id: ObjectId,
    /// The upstream has a commit with the same patch.
    is_known: bool,
}

/// Replay the commits that `head` has and `upstream` has not, on top of `upstream`,
/// into the repository `clone`. No ref moves. This blocks.
pub(super) fn replay_commits(
    git: &rg_git::invocation::LocalGitInvocation<'_>,
    clone: &Path,
    upstream: ObjectId,
    head: ObjectId,
    committer: &GitPerson,
) -> Result<Replayed> {
    let mut repo = rg_git::repository::open(clone).context("failed to open the replay clone")?;
    repo.object_cache_size_if_unset(OBJECT_CACHE_BYTES);
    let until = Instant::now() + MOST_TIME;

    // What a merge of the two would be refused for, a rebase is as well.
    if merge_walk::attributes_within_limits(&repo, upstream, head)?.is_none() {
        return Ok(Replayed::TooLarge);
    }
    let Some(picks) = commits_to_pick(git, &repo, clone, upstream, head, until)? else {
        return Ok(Replayed::TooLarge);
    };

    let mut tip = upstream;
    let mut tip_tree = tree_of(&repo, upstream)?;
    for Pick { id, is_known } in picks {
        if Instant::now() > until {
            return Ok(Replayed::TooLarge);
        }
        let object = repo.find_commit(id).context("failed to read a commit")?;
        let commit = object.decode().context("failed to decode a commit")?;
        let tree = commit.tree();
        let parent = commit.parents().next();
        let before = parent.map(|parent| tree_of(&repo, parent)).transpose()?;
        // Git leaves out what comes to nothing, but not what was nothing already.
        let was_empty = before.unwrap_or_else(|| empty_tree(&repo)) == tree;
        if is_known && !was_empty {
            continue;
        }
        if parent == Some(tip) {
            (tip, tip_tree) = (id, tree);
            continue;
        }
        let merged = if was_empty {
            tip_tree
        } else if before == Some(tip_tree) {
            tree
        } else {
            let Some(attributes) =
                merge_walk::attributes_of_trees(&repo, before, tip_tree, tree, tip_tree)?
            else {
                return Ok(Replayed::TooLarge);
            };
            let base = before.unwrap_or_else(|| empty_tree(&repo));
            match plombir_git_merge_trees(&repo, base, tip_tree, tree, attributes)? {
                TreeMerge::Clean(tree) => tree,
                TreeMerge::Conflicted(count) => {
                    return Ok(Replayed::Conflicted(format!(
                        "{count} unresolved conflicts at commit {id}"
                    )));
                }
            }
        };
        if merged == tip_tree && !was_empty {
            continue;
        }
        tip = write_copy(&repo, &commit, merged, tip, committer)
            .with_context(|| format!("failed to write the copy of commit {id}"))?;
        tip_tree = merged;
    }
    Ok(Replayed::At(tip))
}

/// The commits that `git rebase` would go through, in its order: no merges, and
/// each one that the upstream has a copy of marked. `None` when one of them
/// changes too many paths.
fn commits_to_pick(
    git: &rg_git::invocation::LocalGitInvocation<'_>,
    repo: &gix::Repository,
    clone: &Path,
    upstream: ObjectId,
    head: ObjectId,
    until: Instant,
) -> Result<Option<Vec<Pick>>> {
    let range = format!("{upstream}...{head}");
    let list = |options: &[&str]| -> Result<Vec<(char, ObjectId)>> {
        let mut args = vec!["rev-list", "--no-merges"];
        args.extend(options);
        args.push(&range);
        let output = git.run(&args, Some(clone))?;
        output
            .ensure_success()
            .context("failed to list the commits to replay")?;
        let listed = output.stdout_str();
        listed
            .lines()
            .map(|line| {
                let mark = line.chars().next().context("an empty line")?;
                let id = ObjectId::from_hex(&line.as_bytes()[mark.len_utf8()..])?;
                Ok((mark, id))
            })
            .collect::<Result<_>>()
            .context("git rev-list listed something else than commits")
    };

    // To tell copies apart git holds every path that a commit changes.
    let mut can_compare = true;
    for (side, id) in list(&["--left-right"])? {
        let is_ours = side == '>';
        if !can_compare && !is_ours {
            continue;
        }
        let parent = repo
            .find_commit(id)
            .context("failed to read a commit")?
            .parent_ids()
            .next()
            .map(|parent| tree_of(repo, parent.detach()))
            .transpose()?;
        let is_within = Instant::now() < until
            && merge_walk::is_change_within_limits(repo, parent, tree_of(repo, id)?)?;
        if !is_within && is_ours {
            return Ok(None);
        }
        can_compare &= is_within;
    }

    // Uncompared, a copy comes to nothing when it is merged, unless what it did
    // was changed again.
    let marks = if can_compare {
        "--cherry-mark"
    } else {
        "--left-right"
    };
    let picks = list(&["--reverse", "--topo-order", "--right-only", marks])?
        .into_iter()
        .map(|(mark, id)| Pick {
            id,
            is_known: mark == '=',
        })
        .collect();
    Ok(Some(picks))
}

fn tree_of(repo: &gix::Repository, commit: ObjectId) -> Result<ObjectId> {
    let commit = repo
        .find_commit(commit)
        .context("failed to read a commit")?;
    Ok(commit
        .tree_id()
        .context("failed to read a commit")?
        .detach())
}

fn empty_tree(repo: &gix::Repository) -> ObjectId {
    ObjectId::empty_tree(repo.object_hash())
}

/// Write `commit` with another tree and parent. Its author, message and their
/// encoding stay as they are, byte for byte; a signature would no longer be right.
fn write_copy(
    repo: &gix::Repository,
    commit: &gix::objs::CommitRef<'_>,
    tree: ObjectId,
    parent: ObjectId,
    committer: &GitPerson,
) -> Result<ObjectId> {
    let mut signature = Vec::new();
    committer
        .signature(&merge_signature_time())
        .write_to(&mut signature)?;
    let (tree, parent) = (tree.to_string(), parent.to_string());
    let copy = gix::objs::CommitRef {
        tree: tree.as_str().into(),
        parents: [parent.as_str().into()].into_iter().collect(),
        author: commit.author,
        committer: signature.as_bstr(),
        encoding: commit.encoding,
        message: without_blank_lines_ahead(commit.message),
        extra_headers: Vec::new(),
    };
    Ok(repo.write_object(copy)?.detach())
}

/// Git begins the message of a commit it picks with the subject.
fn without_blank_lines_ahead(message: &BStr) -> &BStr {
    let mut rest: &[u8] = message;
    while let Some(end) = rest.find_byte(b'\n') {
        if !rest[..end].trim_ascii().is_empty() {
            break;
        }
        rest = &rest[end + 1..];
    }
    rest.as_bstr()
}
