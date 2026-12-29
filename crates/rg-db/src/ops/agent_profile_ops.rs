//! Database operations for bot agent profiles (ADR-0001, card_d4d689acfa70).

use anyhow::{Context, Result};
use sea_orm::*;

use crate::entities::agent_profile::{self, Entity as ProfileEntity, Model as AgentProfile};
use crate::entities::agent_profile_repository;

/// The profile of bot `bot_id`, if it has one.
pub async fn find_by_bot(db: &impl ConnectionTrait, bot_id: i64) -> Result<Option<AgentProfile>> {
    ProfileEntity::find()
        .filter(agent_profile::Column::BotId.eq(bot_id))
        .one(db)
        .await
        .context("db: find agent profile by bot")
}

/// Lock and read the profile of bot `bot_id` inside `txn`.
///
/// Must be taken before organization/repository locks (same order as
/// [`hold_for_launch`] and profile saves). Uses `FOR UPDATE` on server
/// backends so MySQL/MariaDB REPEATABLE READ sees the latest committed profile.
pub async fn lock_by_bot(txn: &DatabaseTransaction, bot_id: i64) -> Result<Option<AgentProfile>> {
    let mut query = ProfileEntity::find().filter(agent_profile::Column::BotId.eq(bot_id));
    if ConnectionTrait::get_database_backend(txn) != DbBackend::Sqlite {
        query = query.lock_exclusive();
    }
    query
        .one(txn)
        .await
        .context("db: lock agent profile by bot")
}

/// Whether `profile_id` allows `repository_id`, read with a locking read so
/// MySQL/MariaDB REPEATABLE READ always observes the latest committed grant.
/// Call only after locking the profile via [`lock_by_bot`].
pub async fn profile_allows_repository_locked(
    txn: &DatabaseTransaction,
    profile_id: i64,
    repository_id: i64,
) -> Result<bool> {
    let mut query = agent_profile_repository::Entity::find()
        .select_only()
        .column(agent_profile_repository::Column::ProfileId)
        .filter(agent_profile_repository::Column::ProfileId.eq(profile_id))
        .filter(agent_profile_repository::Column::RepositoryId.eq(repository_id));
    if ConnectionTrait::get_database_backend(txn) != DbBackend::Sqlite {
        query = query.lock_exclusive();
    }
    Ok(query
        .into_tuple::<i64>()
        .one(txn)
        .await
        .context("db: check locked agent profile repository grant")?
        .is_some())
}

/// Prevent a concurrent profile save or removal until a run is reserved.
/// Profile saves update this row before referencing repositories. Use that
/// order here too. SQLite takes its writer slot at the repository update.
pub async fn hold_for_launch(txn: &DatabaseTransaction, bot_id: i64) -> Result<()> {
    if ConnectionTrait::get_database_backend(txn) != DbBackend::Sqlite {
        ProfileEntity::find()
            .select_only()
            .column(agent_profile::Column::Id)
            .filter(agent_profile::Column::BotId.eq(bot_id))
            .lock_exclusive()
            .into_tuple::<i64>()
            .one(txn)
            .await
            .context("db: hold agent profile for launch")?;
    }
    Ok(())
}

/// Read the switch and the grant in a single snapshot, even at READ COMMITTED.
/// The job claim already holds the run. Do not take a profile lock after it.
pub async fn allows_repository(
    db: &impl ConnectionTrait,
    bot_id: i64,
    repository_id: i64,
) -> Result<bool> {
    use agent_profile_repository as grant;
    let profiles = grant::Entity::find()
        .select_only()
        .column(grant::Column::ProfileId)
        .filter(grant::Column::RepositoryId.eq(repository_id))
        .into_query();
    Ok(ProfileEntity::find()
        .select_only()
        .column(agent_profile::Column::Id)
        .filter(agent_profile::Column::BotId.eq(bot_id))
        .filter(agent_profile::Column::Enabled.eq(true))
        .filter(agent_profile::Column::Id.in_subquery(profiles))
        .into_tuple::<i64>()
        .one(db)
        .await
        .context("db: check the repository of an agent job")?
        .is_some())
}

/// The repositories profile `profile_id` may work in, ascending.
pub async fn repository_ids(db: &impl ConnectionTrait, profile_id: i64) -> Result<Vec<i64>> {
    Ok(agent_profile_repository::Entity::find()
        .filter(agent_profile_repository::Column::ProfileId.eq(profile_id))
        .order_by_asc(agent_profile_repository::Column::RepositoryId)
        .all(db)
        .await
        .context("db: list agent profile repositories")?
        .into_iter()
        .map(|row| row.repository_id)
        .collect())
}

/// Write the profile of `model.bot_id` and replace its repository list, in
/// one transaction.
///
/// `model` is the complete row; its `id` is ignored, the bot's existing row
/// (if any) is the one updated. The list is replaced rather than merged, and
/// it lands with the row or not at all, so a failure cannot leave a profile
/// that reaches a repository its owner just took off the list.
pub async fn upsert(
    db: &DatabaseConnection,
    model: AgentProfile,
    repository_ids: &[i64],
) -> Result<AgentProfile> {
    // The write reads the stored profile first, so on SQLite its transaction
    // upgrades from a read snapshot to a write lock, and loses with
    // `SQLITE_BUSY_SNAPSHOT` (517) to any writer that committed in between —
    // a notification delivery, the bot's own token use. That is contention,
    // not a failed save, so the whole transaction runs again on a fresh
    // snapshot rather than answering 500.
    crate::contention::retry_transaction("write an agent profile", || {
        upsert_once(db, model.clone(), repository_ids)
    })
    .await
}

async fn upsert_once(
    db: &DatabaseConnection,
    model: AgentProfile,
    repository_ids: &[i64],
) -> Result<AgentProfile> {
    let transaction = db.begin().await.context("db: begin agent profile write")?;
    let existing = ProfileEntity::find()
        .filter(agent_profile::Column::BotId.eq(model.bot_id))
        .one(&transaction)
        .await
        .context("db: read agent profile before write")?;
    let mut before_repos = if let Some(old) = &existing {
        agent_profile_repository::Entity::find()
            .filter(agent_profile_repository::Column::ProfileId.eq(old.id))
            .all(&transaction)
            .await?
            .into_iter()
            .map(|row| row.repository_id)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    before_repos.sort_unstable();
    let mut new_repos = repository_ids.to_vec();
    new_repos.sort_unstable();
    new_repos.dedup();
    let mut changed = Vec::new();
    macro_rules! changed_field { ($($field:ident),+)=>{$(if existing.as_ref().is_none_or(|old|old.$field!=model.$field) { changed.push(stringify!($field).to_owned()); })+}; }
    changed_field!(
        enabled,
        preset,
        image,
        command,
        runner_tags,
        model_key_encrypted,
        timeout_secs,
        max_runs_per_day,
        max_iterations,
        can_create_issues,
        max_issues_per_run,
        egress_allow
    );
    if before_repos != new_repos {
        changed.push("repositories".into());
    }
    let active = active_for_write(model, existing.as_ref());
    let profile = if existing.is_some() {
        active
            .update(&transaction)
            .await
            .context("db: update agent profile")?
    } else {
        active
            .insert(&transaction)
            .await
            .context("db: insert agent profile")?
    };
    agent_profile_repository::Entity::delete_many()
        .filter(agent_profile_repository::Column::ProfileId.eq(profile.id))
        .exec(&transaction)
        .await
        .context("db: clear agent profile repositories")?;
    let mut unique = repository_ids.to_vec();
    unique.sort_unstable();
    unique.dedup();
    if !unique.is_empty() {
        agent_profile_repository::Entity::insert_many(unique.into_iter().map(|repository_id| {
            agent_profile_repository::ActiveModel {
                profile_id: Set(profile.id),
                repository_id: Set(repository_id),
            }
        }))
        .exec(&transaction)
        .await
        .context("db: record agent profile repositories")?;
    }
    if !changed.is_empty() {
        if let Some(bot) = crate::entities::user::Entity::find_by_id(profile.bot_id)
            .one(&transaction)
            .await?
        {
            if let Some(owner) = bot.bot_owner_id {
                let mut event = super::notification_delivery_ops::QueueEvent::security(
                    owner,
                    crate::notification::Event::AgentProfileChanged,
                    Some(bot.username),
                );
                event.metadata.changed = changed;
                super::notification_delivery_ops::enqueue(&transaction, &event).await?;
            }
        }
    }
    transaction
        .commit()
        .await
        .context("db: commit agent profile write")?;
    Ok(profile)
}

/// Every column set from `active`, with the key column pointing at the
/// existing row on an update and left to the database on an insert.
fn active_for_write(
    model: AgentProfile,
    existing: Option<&AgentProfile>,
) -> agent_profile::ActiveModel {
    let mut active = agent_profile::ActiveModel::from(model).reset_all();
    active.id = match existing {
        Some(row) => Unchanged(row.id),
        None => NotSet,
    };
    active
}

/// Delete bot `bot_id`'s profile and, through the cascade, its repository list.
/// `false` when there was none.
pub async fn delete_by_bot(db: &DatabaseConnection, bot_id: i64) -> Result<bool> {
    let txn = db.begin().await?;
    let result = ProfileEntity::delete_many()
        .filter(agent_profile::Column::BotId.eq(bot_id))
        .exec(&txn)
        .await
        .context("db: delete agent profile")?;
    if result.rows_affected > 0 {
        if let Some(bot) = crate::entities::user::Entity::find_by_id(bot_id)
            .one(&txn)
            .await?
        {
            if let Some(owner) = bot.bot_owner_id {
                let mut event = super::notification_delivery_ops::QueueEvent::security(
                    owner,
                    crate::notification::Event::AgentProfileChanged,
                    Some(bot.username),
                );
                event.metadata.changed = vec!["profile_removed".into()];
                super::notification_delivery_ops::enqueue(&txn, &event).await?;
            }
        }
    }
    txn.commit().await?;
    Ok(result.rows_affected > 0)
}
