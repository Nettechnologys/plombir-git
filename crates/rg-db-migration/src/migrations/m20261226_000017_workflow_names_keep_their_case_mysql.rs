//! Four names `m20261226_000003_identifiers_keep_their_case_mysql` left in the
//! collation that folds the case (W12C-R1): an environment a job deploys to, the
//! matrix job a variant belongs to, a team `CODEOWNERS` names, and the branch a
//! push was recorded for.
//!
//! On MySQL a job that named `Production` got the secrets and the approvals of
//! `production`, a failed variant of `Build` canceled those of `build`, and the
//! members of `security` owned what `CODEOWNERS` gave to `Security`. SQLite and
//! PostgreSQL tell all of these apart, and need nothing here.
//!
//! As there, it separates names and joins none, so no unique index has a reason
//! to refuse the rebuild, and a table already rebuilt is not rebuilt again.

use sea_orm_migration::prelude::*;

use super::m20261226_000003_identifiers_keep_their_case_mysql::keep_the_case_of;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        keep_the_case_of(
            manager,
            &[
                ("branch_pushes", &["ref_name"]),
                ("ci_environments", &["name"]),
                ("pipeline_jobs", &["matrix_group"]),
                ("teams", &["name"]),
            ],
        )
        .await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        // Going back to a folding collation would refuse the names this one
        // lets live side by side.
        Ok(())
    }
}
