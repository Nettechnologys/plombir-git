//! Issues and pull requests forget the milestones that were deleted
//! (card_b4d057ac5a87).
//!
//! Deleting a milestone took its row and nothing else, and neither column has
//! a foreign key: what was planned in it went on naming a milestone that is
//! not there. The delete clears both columns now, by `milestone_id`, which
//! `issues` had no index of.
//!
//! Running it again changes nothing, so an interrupted start simply repeats it.

use sea_orm_migration::prelude::*;

use super::resumable::create_index_if_absent;

const ISSUE_INDEX: &str = "idx_issues_milestone_id";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in ["issues", "pull_requests"] {
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    "UPDATE {table} SET milestone_id = NULL WHERE milestone_id IS NOT NULL \
                     AND NOT EXISTS (SELECT 1 FROM milestones \
                     WHERE milestones.id = {table}.milestone_id)"
                ))
                .await?;
        }
        create_index_if_absent(
            manager,
            Issues::Table,
            ISSUE_INDEX,
            Index::create().col(Issues::MilestoneId).to_owned(),
        )
        .await
    }

    /// The milestones the rows named are gone, and so is which ones they were.
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.has_index("issues", ISSUE_INDEX).await? {
            manager
                .drop_index(
                    Index::drop()
                        .name(ISSUE_INDEX)
                        .table(Issues::Table)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}

#[derive(DeriveIden)]
enum Issues {
    Table,
    MilestoneId,
}
