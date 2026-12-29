//! Pull request entity — maps to the `pull_requests` table.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "pull_requests")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// Repository this PR targets
    pub repo_id: i64,
    /// Auto-incremented per-repo PR number
    pub number: i64,
    pub title: String,
    pub body: Option<String>,
    /// open / merging (transient) / closed / merged
    pub state: String,
    /// Whether the PR is still a draft and cannot be merged.
    pub is_draft: bool,
    /// Merge automatically once branch protection requirements are satisfied.
    pub auto_merge_enabled: bool,
    pub auto_merge_strategy: Option<String>,
    pub auto_merge_enabled_by_id: Option<i64>,
    pub auto_merge_enabled_at: Option<DateTimeUtc>,
    /// User who opened the PR
    pub author_id: i64,
    /// Who wrote this on the platform it was imported from — a byline beside
    /// the local author, never in place of it (card_04088376105b). `None` for
    /// everything written here.
    pub original_author: Option<String>,
    /// The source platform's numeric id for [`Self::original_author`], which a
    /// rename cannot reassign.
    pub original_author_id: Option<i64>,
    /// The platform instance that issued [`Self::original_author_id`]: `github`
    /// (github.com), `gitlab` (gitlab.com), or `github:<host>` / `gitlab:<host>`
    /// for any other server, whose ids are never matched to a sign-in.
    pub original_service: Option<String>,
    /// Deprecated legacy column, always `None` (`null` in API responses).
    /// Requested reviewers live in `pr_reviewer_requests`.
    pub reviewer_id: Option<i64>,
    /// The branch containing changes (source)
    pub head_branch: String,
    /// The target branch to merge into
    pub base_branch: String,
    /// Git commit SHA of the head branch at PR creation / latest push
    pub head_sha: Option<String>,
    /// Merge strategy: merge / squash / rebase (null = not yet merged)
    pub merge_strategy: Option<String>,
    /// SHA of the merge commit (null = not yet merged)
    pub merge_commit_sha: Option<String>,
    /// The base commit a pull request that is no longer open is measured from
    /// (card_95b947a371fc): the tip a merge moved, or the base an import's
    /// source recorded. `None` while it is open — its diff reads the branch —
    /// for one closed unmerged here, whose base branch's tip serves, and on rows
    /// from before the column, whose diff falls back to the merge commit's
    /// first parent.
    pub base_sha: Option<String>,
    /// For fork PRs: the repository where head_branch lives (null = same as repo_id)
    pub head_repo_id: Option<i64>,
    /// The head was written in a repository of another server: an imported pull
    /// request from a fork, whose branch the import keeps here. Nobody with
    /// access to this repository has vouched for the code, so its CI waits for
    /// an approval like a fork's (`rg_core::pull_request::external_head`).
    pub head_is_external: bool,
    /// The head commit a maintainer has permitted CI to run for.
    ///
    /// Keyed on the SHA rather than on the PR so that the permission cannot
    /// outlive the code it was given for: once the head moves, this no longer
    /// equals `head_sha` and a fork PR's CI closes again until it is renewed
    /// (card_94834ecee708). `None` on a same-repository PR is not a refusal —
    /// only a fork's head is unreviewed code.
    pub ci_approved_sha: Option<String>,
    /// Who permitted it. Nullable so the record survives that account's
    /// deletion, like every other actor column in this schema.
    pub ci_approved_by: Option<i64>,
    pub ci_approved_at: Option<DateTimeUtc>,
    /// Milestone id (nullable)
    pub milestone_id: Option<i64>,
    /// Retired legacy JSON array column kept for non-destructive rollback
    /// (`m20261228_000075_pull_request_labels`). Production code never reads
    /// or writes it; canonical labels live in `pr_labels` and are serialized
    /// by `PullRequestWithLabels`.
    #[serde(skip)]
    pub labels: Option<String>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    pub closed_at: Option<DateTimeUtc>,
    pub merged_at: Option<DateTimeUtc>,
    /// The numbers of the issues its merge closes, as a JSON array: written when
    /// the merge is claimed, gone once they are closed. One that is opened again
    /// meanwhile is taken off
    /// (`rg_db::ops::merge_completion_ops`).
    #[serde(skip)]
    pub closing_issues: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::repository::Entity",
        from = "Column::RepoId",
        to = "super::repository::Column::Id"
    )]
    Repository,
    #[sea_orm(
        belongs_to = "super::user::Entity",
        from = "Column::AuthorId",
        to = "super::user::Column::Id"
    )]
    Author,
}

impl Related<super::repository::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Repository.def()
    }
}

impl Related<super::user::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Author.def()
    }
}

impl Model {
    /// Whether this was merged, whatever `state` says: up to v0.4.6 a merged pull
    /// request could be opened or closed again. An import may know the time of the
    /// merge without the commit, or the other way round. `base_sha` proves nothing,
    /// a pull request closed without a merge has one too.
    pub fn was_merged(&self) -> bool {
        self.state == "merged"
            || self.merged_at.is_some()
            || self
                .merge_commit_sha
                .as_deref()
                .is_some_and(|sha| !sha.is_empty())
    }
}

impl ActiveModelBehavior for ActiveModel {}
