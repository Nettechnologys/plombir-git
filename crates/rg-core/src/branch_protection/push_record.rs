//! Writing down who is about to leave a branch at a commit (`branch_pushes`,
//! card_1b189c69b5ec): what [`super::authorship`] knows a pull request's
//! authors by.
//!
//! The record comes before the ref. Every door a person or a bot moves a branch
//! through writes it once its checks have passed and before the branch moves,
//! and a record that cannot be written refuses the push:
//!
//! - `git push` over HTTP and SSH, and a branch made through the API: in
//!   receive-pack, as [`PushPolicy::before_publish`] of the policy
//!   [`super::push_rules::load_receive_pack_policy`] loads for all three;
//! - the contents editor and an applied suggestion: in
//!   [`super::server_side::ServerSideCommitPolicy::record_publication`].
//!
//! So a branch never stands at a commit nobody is written down for, and a
//! restart between the two loses nothing. What is left the other way round is a
//! row for a push that failed after it: "tried to publish this commit". It is
//! harmless. The row speaks only of whoever does hold the commit, and only once
//! somebody brings that same commit into the repository.
//!
//! Left out on purpose, because nobody's own work arrives by them:
//!
//! - a merge, by the button, auto-merge or the queue. Whoever merged wrote
//!   nothing: the commits of the pull request were recorded when they were
//!   pushed, and [`super::authorship`] knows what the merge accepted;
//! - the pass of a pull mirror, an import, a fork and the first commit of a new
//!   repository. No account of this server pushed those.
//!
//! The same step is the last look at a branch that is to be deleted: one that
//! open pull requests go into stays (card_5364c569f431). The look and the
//! deletion are under one lock, [`Subject::Bases`], which whoever opens a pull
//! request takes to look at the branch.
//!
//! What has no row, a push made before the table was there among it, is judged
//! by the e-mails in its commits.
//!
//! [`PushPolicy::before_publish`]: rg_git::protocol::receive_pack::PushPolicy::before_publish

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use anyhow::{Context, Result};
use sea_orm::DatabaseConnection;

use rg_db::ops::{branch_push_ops, deploy_key_ops, pull_request_ops, user_ops};
use rg_git::protocol::receive_pack::{BeforePublish, HeldWhilePublishing, RefUpdate};

use crate::db::DbPools;
use crate::operation_lock::{self, OperationLock, Subject};

/// Who one push is made by, read when the push is admitted.
#[derive(Clone, Debug)]
pub(super) struct PushRecord {
    db: DatabaseConnection,
    repo_id: i64,
    pusher_id: Option<i64>,
    /// Whose bot the pusher is, or who added the deploy key. Read here and not when
    /// the row is written: either can be deleted while the push is still being
    /// received.
    pusher_owner_id: Option<i64>,
    agent_run_attempt_id: Option<i64>,
}

impl PushRecord {
    /// `pusher_id` is `None` for a push with `deploy_key_id`, which is no account's.
    pub(super) async fn load(
        db: &impl DbPools,
        repo_id: i64,
        pusher_id: Option<i64>,
        deploy_key_id: Option<i64>,
        agent_run_attempt_id: Option<i64>,
    ) -> Result<Self> {
        let pusher_owner_id = match (pusher_id, deploy_key_id) {
            (Some(id), _) => {
                user_ops::find_by_id(db.read(), id)
                    .await?
                    // An account deleted since it signed in: its owner, if it
                    // was a bot, can no longer be told.
                    .with_context(|| format!("account {id}, which is pushing, is gone"))?
                    .bot_owner_id
            }
            // `None` once that account has been deleted.
            (None, Some(id)) => {
                deploy_key_ops::find_by_id(db.read(), id)
                    .await?
                    .with_context(|| format!("deploy key {id}, which is pushing, is gone"))?
                    .created_by_id
            }
            (None, None) => None,
        };
        Ok(Self {
            db: db.write().clone(),
            repo_id,
            pusher_id,
            pusher_owner_id,
            agent_run_attempt_id,
        })
    }

    /// Record that the branch `ref_name` is about to be left at `new_sha`.
    pub(super) async fn write(&self, ref_name: &str, new_sha: &str) -> Result<()> {
        branch_push_ops::record(
            &self.db,
            self.repo_id,
            ref_name,
            new_sha,
            self.pusher_id,
            self.pusher_owner_id,
            self.agent_run_attempt_id,
        )
        .await
        .with_context(|| format!("record who pushes {new_sha} to {ref_name}"))?;
        Ok(())
    }

    /// Refuse the deletion of every branch an open pull request of this
    /// repository goes into: without it the pull request can be neither shown
    /// nor merged. No pull request is opened into the others until the lock
    /// that comes back is dropped; `None` when no branch is to be deleted.
    async fn keep_bases(
        &self,
        repo_path: &Path,
        updates: &mut [RefUpdate],
    ) -> Result<Option<OperationLock>> {
        let mut deletions: Vec<_> = updates
            .iter_mut()
            .filter(|update| update.status == "ok" && is_null(&update.new_sha))
            .filter_map(|update| {
                let branch = update.refname.strip_prefix("refs/heads/")?.to_owned();
                Some((branch, update))
            })
            .collect();
        if deletions.is_empty() {
            return Ok(None);
        }
        // `<root>/<namespace>/<name>.git`.
        let repo_root = repo_path
            .parent()
            .and_then(Path::parent)
            .context("the repository is under no repository root")?;
        let lock = operation_lock::wait(repo_root, Subject::Bases(self.repo_id)).await?;
        for (branch, update) in &mut deletions {
            let open =
                pull_request_ops::count_open_with_base(&self.db, self.repo_id, branch).await?;
            if open > 0 {
                update.status = "error".to_string();
                update.message =
                    format!("branch '{branch}' is the base of {open} open pull request(s)");
            }
        }
        Ok(Some(lock))
    }

    /// A record of nobody's push, for a policy a test makes by hand.
    #[cfg(test)]
    pub(super) fn disconnected() -> Self {
        Self {
            db: DatabaseConnection::default(),
            repo_id: 0,
            pusher_id: None,
            pusher_owner_id: None,
            agent_run_attempt_id: None,
        }
    }
}

fn is_null(sha: &str) -> bool {
    sha.chars().all(|digit| digit == '0')
}

impl BeforePublish for PushRecord {
    /// One row for every branch the push is about to leave at a commit. A
    /// refused update moves nothing, a deletion leaves no commit, and a tag
    /// brings a pull request nothing. Then the last word on the branches it
    /// deletes, under a lock that is held until they are gone.
    fn before_publish<'a>(
        &'a self,
        repo_path: &'a Path,
        updates: &'a mut [RefUpdate],
    ) -> Pin<Box<dyn Future<Output = Result<HeldWhilePublishing>> + Send + 'a>> {
        Box::pin(async move {
            for update in updates.iter() {
                let leaves_a_branch = update.status == "ok"
                    && update.refname.starts_with("refs/heads/")
                    && !is_null(&update.new_sha);
                if leaves_a_branch {
                    self.write(&update.refname, &update.new_sha).await?;
                }
            }
            let lock = self.keep_bases(repo_path, updates).await?;
            Ok(lock.map(|lock| Box::new(lock) as Box<dyn Send>))
        })
    }
}
