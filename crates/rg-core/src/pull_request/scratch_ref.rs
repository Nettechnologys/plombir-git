//! The ref a fork's head is fetched to while one operation reads it:
//! `refs/forks/<unix time>-<uuid>`.
//!
//! One per operation, not `refs/forks/<namespace>/<branch>` per pull request. The
//! shared name lived on in the base repository after every diff, went out in every
//! advertisement with the fork's branch name in it, and let two operations on the
//! same pull request fetch over, and delete, each other's ref.
//!
//! No client is shown such a ref, but it holds the commits of the fork, so none
//! may be left behind (card_0840d1882993). [`ScratchRef`] removes its own when it
//! goes, also when nobody waits for the operation any more; what a process that
//! died has left, [`sweep`] removes, and the time in the name is how it can tell.

use std::path::{Path, PathBuf};

use anyhow::Result;
use rg_git::kept_refs;

const NAMESPACE: &str = "refs/forks/";

/// Longer than any diff or merge takes.
const LEFT_BEHIND_AFTER_SECONDS: i64 = 24 * 60 * 60;

/// The name of a scratch ref, and the ref once something was fetched to it.
///
/// It stays on the thread that fetches to it. That thread puts the commit on a ref
/// that keeps it, if it is to be kept, before this goes, and has the lock of the
/// operation until this is gone. A future would drop it wherever its caller went
/// away: before the one, or after the other.
pub(super) struct ScratchRef {
    repo_path: PathBuf,
    name: String,
}

impl ScratchRef {
    pub(super) fn new(repo_path: &Path) -> Self {
        Self {
            repo_path: repo_path.to_path_buf(),
            name: format!(
                "{NAMESPACE}{}-{}",
                chrono::Utc::now().timestamp(),
                uuid::Uuid::new_v4().simple()
            ),
        }
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for ScratchRef {
    /// Logs and does not fail: the outcome has been decided by the time this runs,
    /// and [`sweep`] comes by.
    fn drop(&mut self) {
        let name = std::slice::from_ref(&self.name);
        if let Err(error) = kept_refs::release_blocking(&self.repo_path, name) {
            tracing::warn!(
                ref_name = self.name,
                error = %format!("{error:#}"),
                "failed to clean up a pull request's scratch fork ref"
            );
        }
    }
}

/// Remove the scratch refs that no operation can be reading any more.
pub(super) async fn sweep(repo_path: &Path) -> Result<()> {
    let now = chrono::Utc::now().timestamp();
    let left: Vec<String> = kept_refs::under(repo_path, NAMESPACE)
        .await?
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| is_left_behind(name, now))
        .collect();
    if left.is_empty() {
        return Ok(());
    }
    tracing::info!(
        repository = %repo_path.display(),
        refs = left.len(),
        "removing scratch fork refs that a process has left behind"
    );
    let repo_path = repo_path.to_path_buf();
    crate::blocking::change_repository("removing left scratch fork refs", move || {
        kept_refs::release_blocking(&repo_path, &left)
    })
    .await
}

/// A name without a time is one an earlier version gave, whose process is gone. A
/// name of any other form is not a scratch ref of an operation, and stays.
fn is_left_behind(name: &str, now: i64) -> bool {
    let Some(name) = name.strip_prefix(NAMESPACE) else {
        return false;
    };
    let (made_at, id) = match name.split_once('-') {
        Some((made_at, id)) => match made_at.parse::<i64>() {
            Ok(made_at) => (made_at, id),
            Err(_) => return false,
        },
        None => (0, name),
    };
    id.len() == 32
        && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        && made_at < now - LEFT_BEHIND_AFTER_SECONDS
}
