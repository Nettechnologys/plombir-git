//! The branches and commits a source names for a pull request, read before any
//! of them is stored.
//!
//! They come out of somebody else's API and end up as arguments of git and in
//! the columns a merge, a diff and a CI approval go by. So a commit is stored
//! only if it is spelled like one, in the one spelling git answers with, and a
//! branch only if git could have it.

use super::github_client::GitHubPR;
use super::gitlab_client::GitLabMR;

/// What an imported pull request is between.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SourceRefs {
    pub(super) base_branch: String,
    pub(super) head_sha: Option<String>,
    /// The commit the source measures it from, where it names one.
    pub(super) base_sha: Option<String>,
    /// The commit a merged pull request became.
    pub(super) merge_commit_sha: Option<String>,
}

/// Why a pull request whose source names something else is not imported.
pub(super) const UNREADABLE: &str =
    "the source names a target branch or a commit for it that git could not have, or a target \
     branch longer than 255 characters";

impl SourceRefs {
    /// `None` when one of them is not what it is called.
    pub(super) fn of_github(pr: &GitHubPR) -> Option<Self> {
        let base = pr
            .merge_base
            .as_deref()
            .filter(|sha| !sha.is_empty())
            .unwrap_or(&pr.base.sha);
        Some(Self {
            base_branch: target_branch(&pr.base.ref_name)?,
            head_sha: commit(Some(&pr.head.sha))?,
            base_sha: commit(Some(base))?,
            merge_commit_sha: commit(pr.merge_commit_sha.as_deref().filter(|_| pr.is_merged()))?,
        })
    }

    /// GitLab names no base for a merge request; a merged one is measured from
    /// its merge or squash commit's first parent (card_95b947a371fc).
    pub(super) fn of_gitlab(mr: &GitLabMR) -> Option<Self> {
        let merged = mr
            .merge_commit_sha
            .as_deref()
            .or(mr.squash_commit_sha.as_deref())
            .filter(|_| mr.merged_at.is_some());
        Some(Self {
            base_branch: target_branch(&mr.target_branch)?,
            head_sha: commit(mr.sha.as_deref())?,
            base_sha: None,
            merge_commit_sha: commit(merged)?,
        })
    }
}

/// `name`, if git could have a branch of that name and a pull request could be
/// saved with it: `base_branch` is a `VARCHAR(255)` on MySQL.
fn target_branch(name: &str) -> Option<String> {
    branch(name).filter(|name| name.chars().count() <= crate::text_limits::MAX_LINE_CHARS)
}

/// `name`, if git could have a branch of that name.
pub(super) fn branch(name: &str) -> Option<String> {
    rg_git::refname::validate_branch_name(name)
        .is_ok()
        .then(|| name.to_owned())
}

/// The commit `sha` names, `Some(None)` if it names none: nothing at all, or
/// the id git uses for that. `None` is something that is no commit id.
fn commit(sha: Option<&str>) -> Option<Option<String>> {
    let Some(sha) = sha.filter(|sha| !sha.bytes().all(|byte| byte == b'0')) else {
        return Some(None);
    };
    let is_id = matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit());
    is_id.then(|| Some(sha.to_ascii_lowercase()))
}

/// The commit `sha` names, if it is spelled like one.
pub(super) fn readable_commit(sha: Option<&str>) -> Option<String> {
    commit(sha).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_commit_is_forty_or_sixty_four_hex_digits() {
        let sha1 = "ABCDEF7890abcdef7890abcdef7890abcdef7890";
        assert_eq!(commit(Some(sha1)), Some(Some(sha1.to_lowercase())));
        assert_eq!(commit(Some(&"1f".repeat(32))), Some(Some("1f".repeat(32))));
        for nothing in [
            None,
            Some(""),
            Some("0000000000000000000000000000000000000000"),
        ] {
            assert_eq!(commit(nothing), Some(None), "{nothing:?}");
        }
        for no_commit in [
            "main",
            "--upload-pack=touch /tmp/x",
            "abcdef7",
            "refs/heads/main",
            &format!("{sha1}^"),
        ] {
            assert_eq!(commit(Some(no_commit)), None, "{no_commit}");
        }
    }

    #[test]
    fn a_branch_is_a_name_git_could_have() {
        assert_eq!(branch("feature/x").as_deref(), Some("feature/x"));
        for name in ["", "-x", "a..b", "a b", "main^", "refs/heads/main"] {
            assert_eq!(branch(name), None, "{name:?}");
        }
    }
}
