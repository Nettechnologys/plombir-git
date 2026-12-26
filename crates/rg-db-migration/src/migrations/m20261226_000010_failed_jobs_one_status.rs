//! A job that failed is `failed`, whichever runner executed it
//! (card_787f94d4f679).
//!
//! An external runner reports `failure`, and servers before this version stored
//! the word as it came. The pipeline page has no such status for a job, and a
//! finish repeated after the upgrade was refused as a report about a job that
//! had ended some other way.
//!
//! Only jobs: `failure` is the word for a *step* that failed
//! (`pipeline_job_steps`), and stays it. Running it again changes nothing, so
//! an interrupted start simply repeats it.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "UPDATE pipeline_jobs SET status = 'failed' WHERE status = 'failure'",
            )
            .await?;
        Ok(())
    }

    /// Which rows were spelled the other way is not kept, and an older server
    /// reads both.
    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}
