//! Webhook entity — maps to the `webhooks` table.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "webhooks")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// Repository this webhook belongs to
    pub repo_id: i64,
    /// `repo`, `org`, or `system`; org/system rows use repo_id=0.
    pub scope_kind: String,
    /// Repository, organization or system identifier (0 for system).
    pub scope_id: i64,
    /// Webhook URL (target to POST to)
    pub url: String,
    /// Content type: json / form
    pub content_type: String,
    /// HMAC-SHA256 signing secret, AES-256-GCM ciphertext under the instance's
    /// at-rest key — see `rg_core::webhook::service`. The dispatcher opens it
    /// on every delivery, so unlike a runner token it cannot be a digest.
    pub secret_encrypted: Option<String>,
    /// Whether the webhook is active
    pub active: bool,
    /// Events that trigger this webhook (comma-separated: push,issues,pull_request,etc.)
    pub events: String,
    /// Who configured it; `NULL` for a row older than the column and once that
    /// account is gone.
    pub created_by_id: Option<i64>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::repository::Entity",
        from = "Column::RepoId",
        to = "super::repository::Column::Id"
    )]
    Repository,
}

impl Related<super::repository::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Repository.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
