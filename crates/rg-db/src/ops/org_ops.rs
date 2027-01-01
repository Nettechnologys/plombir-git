//! Database operations for organizations, teams, and org/team membership.

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::{organization, organization_member, team, team_member};
use crate::exact;

// ── Organization ops ──────────────────────────────────────────

/// Bounded startup diagnostics for values written before visibility validation.
pub async fn invalid_visibility_sample(
    db: &DatabaseConnection,
) -> Result<Vec<organization::Model>> {
    // MySQL collation may treat `Public` or `private ` as valid SQL matches.
    // Use the same exact Rust comparison as the access gate, with keyset pages
    // so startup diagnostics never materialize the entire organization table.
    let mut after = None;
    let mut invalid = Vec::new();
    loop {
        let mut query = organization::Entity::find()
            .filter(organization::Column::DeletedAt.is_null())
            .order_by_asc(organization::Column::Id)
            .limit(256);
        if let Some(id) = after {
            query = query.filter(organization::Column::Id.gt(id));
        }
        let page = query
            .all(db)
            .await
            .context("db: sample organizations with invalid visibility")?;
        let complete = page.len() < 256;
        after = page.last().map(|organization| organization.id);
        for organization in page {
            if !matches!(organization.visibility.as_str(), "public" | "private") {
                invalid.push(organization);
                if invalid.len() == 100 {
                    return Ok(invalid);
                }
            }
        }
        if complete {
            return Ok(invalid);
        }
    }
}

/// Create a new organization.
pub async fn create_org(
    db: &DatabaseConnection,
    name: &str,
    display_name: Option<&str>,
    description: Option<&str>,
    owner_id: i64,
    visibility: &str,
) -> Result<organization::Model> {
    let now = chrono::Utc::now();
    let model = organization::ActiveModel {
        name: Set(name.to_string()),
        display_name: Set(display_name.map(|s| s.to_string())),
        description: Set(description.map(|s| s.to_string())),
        owner_id: Set(owner_id),
        visibility: Set(visibility.to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    // Like the creation of an account, which takes a name of the same kind.
    crate::contention::retry_transaction("create an organization", || {
        create_org_once(db, model.clone(), owner_id, now)
    })
    .await
}

async fn create_org_once(
    db: &DatabaseConnection,
    model: organization::ActiveModel,
    owner_id: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<organization::Model> {
    // One transaction: the creator's `owner` membership is the only thing that
    // makes the organization manageable — `organizations.owner_id` grants
    // nothing — so a failure between the two inserts used to leave an
    // organization nobody could administer, delete or hand over.
    let transaction = db.begin().await.context("db: begin org creation")?;
    let result = model.insert(&transaction).await.context("db: create org")?;
    organization_member::ActiveModel {
        org_id: Set(result.id),
        user_id: Set(owner_id),
        role: Set("owner".to_string()),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(&transaction)
    .await
    .context("db: add the creator as the org's owner")?;
    transaction
        .commit()
        .await
        .context("db: commit org creation")?;

    Ok(result)
}

/// Get an organization by ID.
pub async fn get_org(db: &DatabaseConnection, id: i64) -> Result<Option<organization::Model>> {
    organization::Entity::find_by_id(id)
        .one(db)
        .await
        .context("db: get org")
}

/// The organizations among `ids`, in one query.
pub async fn get_orgs_by_ids(
    db: &DatabaseConnection,
    ids: &[i64],
) -> Result<Vec<organization::Model>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    organization::Entity::find()
        .filter(organization::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await
        .context("db: get orgs by id")
}

/// Organization names an account holds too, sorted.
///
/// Owners share the first URL segment, and `resolve_owner` answers a name with
/// the account before the organization — so every name listed here addresses
/// the account, and the organization behind it is unreachable by name
/// (card_4b0594a02218). The doors refuse new collisions; this finds the ones
/// that came through before they did.
pub async fn list_names_held_by_an_account_too(db: &DatabaseConnection) -> Result<Vec<String>> {
    use sea_orm::sea_query::Query;

    let accounts = Query::select()
        .column(crate::entities::user::Column::Username)
        .from(crate::entities::user::Entity)
        .to_owned();
    let mut names: Vec<String> = organization::Entity::find()
        .select_only()
        .column(organization::Column::Name)
        .filter(organization::Column::Name.in_subquery(accounts))
        .into_tuple()
        .all(db)
        .await
        .context("db: list organization names an account holds too")?;
    names.sort();
    Ok(names)
}

/// Get an organization by name.
pub async fn get_org_by_name(
    db: &DatabaseConnection,
    name: &str,
) -> Result<Option<organization::Model>> {
    organization::Entity::find()
        .filter(organization::Column::Name.eq(name))
        .one(db)
        .await
        .context("db: get org by name")
}

/// List all organizations with pagination (admin use).
///
/// `offset` is a row offset, and the slicing is spelled out with
/// `.offset().limit()` — as every neighbour in this module does — rather than
/// through `Paginator::fetch_page`. That is not a style preference: `fetch_page`
/// takes a 0-based *page index* and builds `OFFSET page_size * page` itself, so
/// a parameter named `offset` fed into it silently squared the unit. The admin
/// handler passes `PaginationParams::offset()`, which made the real SQL offset
/// `per_page² × (page − 1)` — at `per_page = 20`, page 2 asked for row 400 and
/// an instance with 100 organizations served nothing past the first page while
/// `total` kept reporting all of them (card_1e3c1cff05b4).
pub async fn list_all_orgs(
    db: &DatabaseConnection,
    offset: u64,
    limit: u64,
) -> Result<(Vec<organization::Model>, i64)> {
    let total = organization::Entity::find()
        .count(db)
        .await
        .context("db: count orgs")?;
    let orgs = organization::Entity::find()
        .order_by_desc(organization::Column::CreatedAt)
        .order_by_desc(organization::Column::Id)
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
        .context("db: list all orgs")?;

    Ok((orgs, total as i64))
}

/// Those of `org_ids` whose `owner` role is held by a person who can sign in.
/// The others nobody can manage: a bot has no session, and neither has a
/// blocked account.
pub async fn with_person_owner(
    db: &DatabaseConnection,
    org_ids: &[i64],
) -> Result<std::collections::HashSet<i64>> {
    use crate::entities::user;

    let people = sea_orm::sea_query::Query::select()
        .column(user::Column::Id)
        .from(user::Entity)
        .and_where(Expr::col(user::Column::BotOwnerId).is_null())
        .and_where(Expr::col(user::Column::DeletedAt).is_null())
        .and_where(Expr::col(user::Column::IsActive).eq(true))
        .to_owned();
    let owned: Vec<i64> = organization_member::Entity::find()
        .select_only()
        .column(organization_member::Column::OrgId)
        .filter(organization_member::Column::OrgId.is_in(org_ids.iter().copied()))
        .filter(organization_member::Column::Role.eq("owner"))
        .filter(organization_member::Column::UserId.in_subquery(people))
        .into_tuple()
        .all(db)
        .await
        .context("db: find the orgs a person owns")?;
    Ok(owned.into_iter().collect())
}

/// The organizations a user is a member of, each with the role they hold in it.
pub async fn list_user_orgs_with_roles(
    db: &DatabaseConnection,
    user_id: i64,
) -> Result<Vec<(organization::Model, String)>> {
    let mut roles: std::collections::HashMap<i64, String> = organization_member::Entity::find()
        .filter(organization_member::Column::UserId.eq(user_id))
        .all(db)
        .await
        .context("db: list user org memberships")?
        .into_iter()
        .map(|member| (member.org_id, member.role))
        .collect();
    if roles.is_empty() {
        return Ok(Vec::new());
    }

    Ok(organization::Entity::find()
        .filter(organization::Column::Id.is_in(roles.keys().copied()))
        .all(db)
        .await
        .context("db: list user orgs")?
        .into_iter()
        .filter_map(|org| roles.remove(&org.id).map(|role| (org, role)))
        .collect())
}

/// List the organizations this user **owns**, as opposed to belongs to.
///
/// [`list_user_orgs_with_roles`] answers membership, which is the wrong question
/// when an account is about to disappear: `organizations.owner_id` carries no
/// foreign key at all, so deleting the owner leaves the organization row alive
/// pointing at a user id nothing resolves. The caller needs the owned set to
/// refuse before that happens.
pub async fn list_orgs_owned_by(
    db: &impl ConnectionTrait,
    user_id: i64,
) -> Result<Vec<organization::Model>> {
    organization::Entity::find()
        .filter(organization::Column::OwnerId.eq(user_id))
        .order_by_asc(organization::Column::Name)
        .all(db)
        .await
        .context("db: list orgs owned by user")
}

/// Update an organization for `by`, [`RoleNeeded`] if they may not: whether its
/// members create repositories is an owner's to say, the rest an admin's as well.
pub async fn update_org(
    db: &DatabaseConnection,
    by: Option<i64>,
    id: i64,
    display_name: Option<&str>,
    description: Option<&str>,
    visibility: Option<&str>,
    members_can_create_repos: Option<bool>,
) -> Result<Option<organization::Model>> {
    let Some(transaction) = begin_in_one(db, id, by, members_can_create_repos.is_some()).await?
    else {
        return Ok(None);
    };
    let previous = organization::Entity::find_by_id(id)
        .one(&transaction)
        .await?;
    let visibility_changed = previous
        .as_ref()
        .is_some_and(|row| visibility.is_some_and(|value| row.visibility != value));
    let mut update = organization::Entity::update_many().col_expr(
        organization::Column::UpdatedAt,
        Expr::value(chrono::Utc::now()),
    );
    if let Some(dn) = display_name {
        update = update.col_expr(
            organization::Column::DisplayName,
            Expr::value(Some(dn.to_string())),
        );
    }
    if let Some(desc) = description {
        update = update.col_expr(
            organization::Column::Description,
            Expr::value(Some(desc.to_string())),
        );
    }
    if let Some(vis) = visibility {
        update = update.col_expr(
            organization::Column::Visibility,
            Expr::value(vis.to_string()),
        );
    }
    if let Some(open) = members_can_create_repos {
        update = update.col_expr(
            organization::Column::MembersCanCreateRepos,
            Expr::value(open),
        );
    }

    let result = update
        .filter(organization::Column::Id.eq(id))
        // A routed DELETE first claims the namespace while it retires storage.
        // Once claimed, this organization is already absent to every new
        // request even though the row deliberately remains until retirement
        // completes.
        .filter(organization::Column::DeletedAt.is_null())
        .exec(&transaction)
        .await
        .context("db: update org")?;
    match result.rows_affected {
        0 | 1 => {}
        count => anyhow::bail!("db: update org affected {count} rows for id {id}"),
    }

    // MySQL may report zero affected rows for a no-op update, so the row count
    // alone cannot distinguish an existing organization from a winning delete.
    // Re-read the same active identity on every backend instead.
    let updated = organization::Entity::find()
        .filter(organization::Column::Id.eq(id))
        .filter(organization::Column::DeletedAt.is_null())
        .one(&transaction)
        .await
        .context("db: find updated org")?;
    if updated.is_some() && visibility_changed {
        super::security_notification_ops::org_event(
            &transaction,
            id,
            crate::notification::Event::OrganizationSecurityChanged,
            "organization_visibility_changed",
            &[],
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(updated)
}

/// Delete an organization, reporting whether this call removed it.
///
/// This used to read the row first and turn a miss into an `anyhow!` — a
/// second statement that bought nothing: the caller has already read the org
/// to check ownership, and between that read and this delete a concurrent
/// request can win. One statement, and the row count is the answer: `false`
/// means somebody else deleted it, and the caller decides what to tell the
/// client.
pub async fn delete_org(db: &DatabaseConnection, id: i64) -> Result<bool> {
    delete_org_row(db, id, None).await
}

/// [`delete_org`] together with the line about it in the audit log: both, or
/// neither. A call that finds no organization writes no line.
pub async fn delete_org_with_audit(
    db: &DatabaseConnection,
    id: i64,
    audit: &super::audit_log_ops::AuditEntry,
) -> Result<bool> {
    delete_org_row(db, id, Some(audit)).await
}

async fn delete_org_row(
    db: &DatabaseConnection,
    id: i64,
    audit: Option<&super::audit_log_ops::AuditEntry>,
) -> Result<bool> {
    crate::contention::retry_transaction("delete an organization", || {
        delete_org_row_once(db, id, audit)
    })
    .await
}

async fn delete_org_row_once(
    db: &DatabaseConnection,
    id: i64,
    audit: Option<&super::audit_log_ops::AuditEntry>,
) -> Result<bool> {
    let transaction = db.begin().await.context("db: begin org delete")?;
    organization::Entity::update_many()
        .col_expr(
            organization::Column::UpdatedAt,
            Expr::col(organization::Column::UpdatedAt),
        )
        .filter(organization::Column::Id.eq(id))
        .exec(&transaction)
        .await?;
    super::security_notification_ops::org_event(
        &transaction,
        id,
        crate::notification::Event::OrganizationSecurityChanged,
        "organization_deleted",
        &[],
    )
    .await?;
    let result = organization::Entity::delete_by_id(id)
        .exec(&transaction)
        .await
        .context("db: delete org")?;
    if result.rows_affected == 0 {
        transaction
            .rollback()
            .await
            .context("db: roll back missing org delete")?;
        return Ok(false);
    }
    // Polymorphic scope_id has no foreign key to organizations. Retire the
    // hooks and their journals in the same transaction as the owner row.
    crate::ops::webhook_ops::delete_owned_hooks(
        &transaction,
        crate::ops::webhook_ops::WebhookOwner::Organization(id),
    )
    .await?;
    super::audit_log_ops::insert_with(&transaction, audit).await?;
    transaction
        .commit()
        .await
        .context("db: commit org delete")?;
    Ok(true)
}

/// Claim an organization for retirement, reporting whether this call claimed it.
///
/// `deleted_at` is the organization's retirement marker: set while its
/// repositories are being retired, and gone together with the row itself once
/// they are. Deleting an organization spans storage that no database
/// transaction can hold, so the row cannot simply disappear at the end of one —
/// something has to say "this namespace is closing" for the whole span, and
/// this is it.
///
/// A conditional statement, and its row count is the answer: `false` means
/// the organization is already being retired by somebody else (or is already
/// gone), so this caller does not own the deletion and must not start retiring
/// storage a concurrent deleter is also retiring. It is made for `by`, an owner, and
/// is [`RoleNeeded`] if they are none; `None` is the server's own word. An
/// administrator of it has [`begin_org_retirement_by_administrator`].
pub async fn begin_org_retirement(
    db: &DatabaseConnection,
    id: i64,
    by: Option<i64>,
) -> Result<bool> {
    crate::contention::retry_transaction("begin org retirement", || async move {
        let Some(transaction) = begin_in_one(db, id, by, true).await? else {
            return Ok(false);
        };
        let claimed = claim_org_retirement(&transaction, id).await?;
        transaction.commit().await?;
        Ok(claimed)
    })
    .await
}

async fn claim_org_retirement(transaction: &DatabaseTransaction, id: i64) -> Result<bool> {
    let now = chrono::Utc::now();
    let result = organization::Entity::update_many()
        .col_expr(organization::Column::DeletedAt, Expr::value(Some(now)))
        .col_expr(organization::Column::UpdatedAt, Expr::value(now))
        .filter(organization::Column::Id.eq(id))
        .filter(organization::Column::DeletedAt.is_null())
        .exec(transaction)
        .await
        .context("db: begin org retirement")?;
    Ok(result.rows_affected > 0)
}

/// [`begin_org_retirement`] for `by`, an administrator of the instance, asked for
/// once more as in [`super::administration_ops::begin_on_instance`]. The organization
/// is written first: it comes before the account in [`crate::namespace_locks`].
pub async fn begin_org_retirement_by_administrator(
    db: &DatabaseConnection,
    by: i64,
    id: i64,
) -> Result<bool> {
    crate::contention::retry_transaction("begin org retirement", || async move {
        let transaction = db.begin().await.context("db: begin org retirement")?;
        let claimed = claim_org_retirement(&transaction, id).await?;
        if let Err(refusal) =
            super::administration_ops::require_instance_administrator(&transaction, Some(by)).await
        {
            return super::administration_ops::refused(transaction, refusal).await;
        }
        transaction
            .commit()
            .await
            .context("db: commit org retirement")?;
        Ok(claimed)
    })
    .await
}

/// Release a retirement claim whose deletion could not finish.
///
/// A deletion that fails half-way leaves the organization and its unretired
/// repositories exactly where they were, so the marker has to come off too —
/// otherwise a retryable failure would leave a namespace nobody can create in
/// and no request can reopen.
pub async fn abort_org_retirement(db: &DatabaseConnection, id: i64) -> Result<()> {
    organization::Entity::update_many()
        .col_expr(
            organization::Column::DeletedAt,
            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
        )
        .filter(organization::Column::Id.eq(id))
        .exec(db)
        .await
        .context("db: abort org retirement")?;
    Ok(())
}

/// The organizations claimed for retirement: the organization's side of
/// [`super::user_ops::list_user_retirements`].
pub async fn list_org_retirements(db: &DatabaseConnection) -> Result<Vec<organization::Model>> {
    organization::Entity::find()
        .filter(organization::Column::DeletedAt.is_not_null())
        .order_by_asc(organization::Column::Id)
        .all(db)
        .await
        .context("db: list org retirements")
}

/// Get an organization by name, ignoring one already claimed for retirement.
///
/// The lookup that decides whether a *new* thing may join the organization's
/// namespace — creating a repository, above all — has to use this one rather
/// than [`get_org_by_name`]: an organization whose storage is being retired is
/// no longer a namespace anything may enter.
pub async fn find_active_org_by_name(
    db: &DatabaseConnection,
    name: &str,
) -> Result<Option<organization::Model>> {
    organization::Entity::find()
        .filter(organization::Column::Name.eq(name))
        .filter(organization::Column::DeletedAt.is_null())
        .one(db)
        .await
        .context("db: get active org by name")
}

/// Whether an organization is still open for new members of its namespace.
///
/// `false` covers both "claimed for retirement" and "already gone": to anything
/// asking whether it may still join this namespace the two are the same answer.
pub async fn org_is_active(db: &DatabaseConnection, id: i64) -> Result<bool> {
    let count = organization::Entity::find()
        .filter(organization::Column::Id.eq(id))
        .filter(organization::Column::DeletedAt.is_null())
        .count(db)
        .await
        .context("db: check org retirement state")?;
    Ok(count > 0)
}

// ── Organization Member ops ──────────────────────────────────

/// Add a member to an organization on the server's own word.
pub async fn add_org_member(
    db: &DatabaseConnection,
    org_id: i64,
    user_id: i64,
    role: &str,
) -> Result<organization_member::Model> {
    add_org_member_for(db, org_id, user_id, role, None).await
}

/// Add a member to an organization for `by`. Giving the owner role is an
/// owner's, the rest an admin's as well; that is decided here, on the role `by`
/// holds when the row is written, as in [`remove_org_member`]. [`RoleNeeded`] if
/// they do not hold it.
pub async fn add_org_member_for(
    db: &DatabaseConnection,
    org_id: i64,
    user_id: i64,
    role: &str,
    by: Option<i64>,
) -> Result<organization_member::Model> {
    crate::contention::retry_transaction("add an organization member", || {
        add_org_member_once(db, org_id, user_id, role, by)
    })
    .await
}

async fn add_org_member_once(
    db: &DatabaseConnection,
    org_id: i64,
    user_id: i64,
    role: &str,
    by: Option<i64>,
) -> Result<organization_member::Model> {
    let model = organization_member::ActiveModel {
        org_id: Set(org_id),
        user_id: Set(user_id),
        role: Set(role.to_string()),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    };
    let transaction = begin_in(db, org_id, by, role == "owner").await?;
    clear_team_memberships(&transaction, org_id, user_id).await?;
    let member = model
        .insert(&transaction)
        .await
        .context("db: add org member")?;
    super::security_notification_ops::org_event(
        &transaction,
        org_id,
        crate::notification::Event::OrganizationAccessChanged,
        "org_member_added",
        &[user_id],
    )
    .await?;
    transaction.commit().await?;
    Ok(member)
}

/// What [`remove_org_member`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveOrgMemberOutcome {
    Removed,
    /// The account holds no membership in the organization.
    NotMember,
    /// The membership is the last `owner` role a person holds and stays: an
    /// organization without one can no longer be deleted or given an owner.
    LastOwner,
    /// Whoever asked does not hold the role this takes.
    NotAllowed(RoleNeeded),
}

/// The role a change of the membership takes and its author does not hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RoleNeeded {
    #[error("the owner role is needed")]
    Owner,
    #[error("the owner or admin role is needed")]
    AdminOrOwner,
}

/// Lock the row of `org_id` until `transaction` ends, reporting whether it is
/// there.
///
/// A write that changes nothing: it holds the row on PostgreSQL and MySQL and
/// takes the single writer slot on SQLite. Every change of the membership
/// starts with it, and so does the end of an account deletion: organizations
/// come before accounts, see [`crate::namespace_locks`] for the whole order.
pub async fn lock_org(transaction: &DatabaseTransaction, org_id: i64) -> Result<bool> {
    let rows = organization::Entity::update_many()
        .col_expr(
            organization::Column::UpdatedAt,
            Expr::col(organization::Column::UpdatedAt),
        )
        .filter(organization::Column::Id.eq(org_id))
        .exec(transaction)
        .await
        .context("db: lock the organization")?;
    Ok(rows.rows_affected > 0)
}

/// The account `organizations.owner_id` names, read inside a transaction that
/// has the organization ([`lock_org`]). `None` when there is no such row.
pub(crate) async fn recorded_owner(
    transaction: &DatabaseTransaction,
    org_id: i64,
) -> Result<Option<i64>> {
    Ok(organization::Entity::find_by_id(org_id)
        .one(transaction)
        .await
        .context("db: read the org's recorded owner")?
        .map(|org| org.owner_id))
}

/// What `by` lacks to remove or change a member, where `an_owners` says
/// whether the owner role is among what is given or taken: that is an owner's
/// to do, the rest an admin's as well.
pub(super) async fn role_lacking(
    transaction: &DatabaseTransaction,
    org_id: i64,
    by: i64,
    an_owners: bool,
) -> Result<Option<RoleNeeded>> {
    let role = find_org_member(transaction, org_id, by)
        .await?
        .map(|member| member.role);
    Ok(match role.as_deref() {
        Some("owner") => None,
        Some("admin") if !an_owners => None,
        Some("admin") => Some(RoleNeeded::Owner),
        _ => Some(RoleNeeded::AdminOrOwner),
    })
}

/// End a transaction with [`RoleNeeded`] if `by` lacks the role, see
/// [`role_lacking`]. `None` is the server's own word.
async fn refuse_without_role(
    transaction: &DatabaseTransaction,
    org_id: i64,
    by: Option<i64>,
    an_owners: bool,
) -> Result<()> {
    let Some(by) = by else { return Ok(()) };
    match role_lacking(transaction, org_id, by, an_owners).await? {
        Some(needed) => Err(needed.into()),
        None => Ok(()),
    }
}

/// Begin a transaction that has the organization ([`lock_org`]) and writes for `by`,
/// see [`refuse_without_role`].
pub async fn begin_in(
    db: &DatabaseConnection,
    org_id: i64,
    by: Option<i64>,
    an_owners: bool,
) -> Result<DatabaseTransaction> {
    let transaction = begin_with_org(db, org_id).await?;
    refuse_without_role(&transaction, org_id, by, an_owners).await?;
    Ok(transaction)
}

/// [`begin_in`], or `None` if there is no such organization any more: with it went
/// everybody's role.
async fn begin_in_one(
    db: &DatabaseConnection,
    org_id: i64,
    by: Option<i64>,
    an_owners: bool,
) -> Result<Option<DatabaseTransaction>> {
    let transaction = begin_with_org(db, org_id).await?;
    if recorded_owner(&transaction, org_id).await?.is_none() {
        transaction.commit().await?;
        return Ok(None);
    }
    refuse_without_role(&transaction, org_id, by, an_owners).await?;
    Ok(Some(transaction))
}

async fn begin_with_org(db: &DatabaseConnection, org_id: i64) -> Result<DatabaseTransaction> {
    let transaction = db
        .begin()
        .await
        .context("db: begin a write to an organization")?;
    lock_org(&transaction, org_id).await?;
    Ok(transaction)
}

/// The other people holding the `owner` role of `org_id`, the longest-standing
/// first.
///
/// A person, because a bot has no session and running an organization asks for
/// one: an `owner` row of a bot, left from before the role was refused to
/// bots, is nobody who could give the role on or delete the organization. And
/// not somebody whose account is being deleted: they will not be there
/// (card_67f40facacf8).
async fn other_owners<C: ConnectionTrait>(db: &C, org_id: i64, user_id: i64) -> Result<Vec<i64>> {
    use crate::entities::user;

    let people = sea_orm::sea_query::Query::select()
        .column(user::Column::Id)
        .from(user::Entity)
        .and_where(Expr::col(user::Column::BotOwnerId).is_null())
        .and_where(Expr::col(user::Column::DeletedAt).is_null())
        .to_owned();
    organization_member::Entity::find()
        .select_only()
        .column(organization_member::Column::UserId)
        .filter(organization_member::Column::OrgId.eq(org_id))
        .filter(organization_member::Column::Role.eq("owner"))
        .filter(organization_member::Column::UserId.ne(user_id))
        .filter(organization_member::Column::UserId.in_subquery(people))
        .order_by_asc(organization_member::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .context("db: find the org's other owners")
}

type Accounts = std::collections::HashMap<i64, crate::entities::user::Model>;

/// The one of `owners`, the other owners of an organization, who comes after an
/// owner that goes: the longest-standing who can sign in, or else the
/// longest-standing who stays.
fn next_owner<'a>(
    owners: &[i64],
    accounts: &'a Accounts,
) -> Option<&'a crate::entities::user::Model> {
    let staying = || {
        owners
            .iter()
            .filter_map(|owner| accounts.get(owner))
            .filter(|account| account.deleted_at.is_none())
    };
    staying()
        .find(|account| account.is_active)
        .or_else(|| staying().next())
}

/// Whether the owner `user_id` may leave the organization to `next`.
///
/// Not when `user_id` can sign in and `next` is blocked: nobody could manage the
/// organization or give the role on. Where `user_id` is blocked too, or a bot,
/// nothing gets worse, and an administrator can take one blocked owner out beside
/// another. The lock after failed logins is not asked about: it passes by itself.
fn may_leave_to(
    next: Option<&crate::entities::user::Model>,
    user_id: i64,
    accounts: &Accounts,
) -> bool {
    let manages = accounts
        .get(&user_id)
        .is_some_and(|account| account.is_active && !account.is_bot());
    next.is_some_and(|next| next.is_active || !manages)
}

/// Who is left to answer for an organization once an account goes.
struct Remaining {
    /// `organizations.owner_id` as it is.
    recorded: i64,
    /// Whether that is somebody else, and an account that stays.
    recorded_stays: bool,
    /// [`next_owner`].
    owner: Option<i64>,
    /// [`may_leave_to`] that owner. Says something of an owner only.
    owner_may_go: bool,
}

/// Read who remains without `user_id`, and keep them from being deleted until
/// `transaction` ends.
///
/// The accounts are locked and read again under the lock. The claim that
/// starts an account deletion writes the same row, so either it is seen here,
/// or it waits for this transaction and its own look at what the account owns
/// finds what was handed over.
///
/// The row of `user_id` is asked for only where they are an owner, who alone may
/// have to stay. A bot goes with its owner, in a transaction that has locked the
/// rows of the owners by then, and its own would be taken out of their order.
async fn lock_remaining(
    transaction: &DatabaseTransaction,
    org_id: i64,
    user_id: i64,
    is_owner: bool,
) -> Result<Remaining> {
    let recorded = recorded_owner(transaction, org_id)
        .await?
        .unwrap_or(user_id);
    let owners = other_owners(transaction, org_id, user_id).await?;
    let accounts = crate::namespace_locks::lock_accounts(
        transaction,
        owners
            .iter()
            .copied()
            .chain([recorded])
            .filter(|account| *account != user_id)
            .chain(is_owner.then_some(user_id)),
    )
    .await?;
    let next = next_owner(&owners, &accounts);
    Ok(Remaining {
        recorded,
        recorded_stays: recorded != user_id
            && accounts
                .get(&recorded)
                .is_some_and(|account| account.deleted_at.is_none()),
        owner: next.map(|owner| owner.id),
        owner_may_go: may_leave_to(next, user_id, &accounts),
    })
}

/// Remove `user_id`'s membership of `org_id`, unless it is the last `owner` who
/// can sign in.
///
/// `by` is who asks. Leaving is everybody's own; taking somebody else out is
/// an admin's, and an owner's when it is an owner who goes. That is decided
/// here, on both roles as the transaction reads them: a role that changed
/// after the request was let in decides, not the one it was let in with
/// (card_67f38287b170).
///
/// One transaction, serialized per organization by [`lock_org`]. Two owners
/// removing each other at once therefore cannot both see the other still there
/// and leave nobody.
///
/// When the account leaving is the one `organizations.owner_id` names, the
/// column moves to a remaining owner in the same transaction, together with
/// every repository of the organization whose `owner_id` names the account:
/// that column carries `ON DELETE CASCADE`, so a row left naming a departed
/// member would stand in the way of that member's account being deleted later.
/// Neither column grants anything; they are kept pointing at someone who still
/// belongs.
pub async fn remove_org_member(
    db: &DatabaseConnection,
    org_id: i64,
    user_id: i64,
    by: i64,
) -> Result<RemoveOrgMemberOutcome> {
    crate::contention::retry_transaction("remove org member", || async move {
        let transaction = db.begin().await.context("db: begin org member removal")?;
        let outcome = remove_org_member_in(&transaction, org_id, user_id, by).await?;
        if outcome == RemoveOrgMemberOutcome::Removed {
            transaction
                .commit()
                .await
                .context("db: commit org member removal")?;
        } else {
            transaction
                .rollback()
                .await
                .context("db: roll back a refused org member removal")?;
        }
        Ok(outcome)
    })
    .await
}

/// [`remove_org_member`] as a step of the caller's transaction. Anything but
/// `Removed` has changed nothing.
pub async fn remove_org_member_in(
    transaction: &DatabaseTransaction,
    org_id: i64,
    user_id: i64,
    by: i64,
) -> Result<RemoveOrgMemberOutcome> {
    if !lock_org(transaction, org_id).await? {
        return Ok(RemoveOrgMemberOutcome::NotMember);
    }
    let member = find_org_member(transaction, org_id, user_id).await?;
    let is_owner = member.as_ref().is_some_and(|member| member.role == "owner");
    if by != user_id {
        if let Some(needed) = role_lacking(transaction, org_id, by, is_owner).await? {
            return Ok(RemoveOrgMemberOutcome::NotAllowed(needed));
        }
    }
    let Some(member) = member else {
        return Ok(RemoveOrgMemberOutcome::NotMember);
    };
    let remaining = lock_remaining(transaction, org_id, user_id, is_owner).await?;
    if is_owner && !remaining.owner_may_go {
        return Ok(RemoveOrgMemberOutcome::LastOwner);
    }

    clear_team_memberships(transaction, org_id, user_id).await?;
    organization_member::Entity::delete_by_id(member.id)
        .exec(transaction)
        .await
        .context("db: remove org member")?;
    hand_over_recorded_ownership(transaction, org_id, user_id, &remaining).await?;
    super::security_notification_ops::org_event(
        transaction,
        org_id,
        crate::notification::Event::OrganizationAccessChanged,
        "org_member_removed",
        &[user_id],
    )
    .await?;
    Ok(RemoveOrgMemberOutcome::Removed)
}

/// Move `organizations.owner_id`, and every repository row of the organization
/// that names `user_id`, to somebody who stays — for an account that is leaving
/// the organization or laying the owner role down.
///
/// Neither column grants anything. An organization with nobody to record keeps
/// them as they are: an account they name cannot be deleted
/// ([`super::user_ops::StillOwns`]), so nothing is lost with it.
async fn hand_over_recorded_ownership<C: ConnectionTrait>(
    db: &C,
    org_id: i64,
    user_id: i64,
    remaining: &Remaining,
) -> Result<()> {
    use crate::entities::repository;

    let Some(next) = remaining
        .recorded_stays
        .then_some(remaining.recorded)
        .or(remaining.owner)
    else {
        return Ok(());
    };
    if next != remaining.recorded {
        organization::Entity::update_many()
            .col_expr(organization::Column::OwnerId, Expr::value(next))
            .filter(organization::Column::Id.eq(org_id))
            .exec(db)
            .await
            .context("db: record the org's new owner")?;
    }
    repository::Entity::update_many()
        .col_expr(repository::Column::OwnerId, Expr::value(next))
        .filter(repository::Column::OrgId.eq(org_id))
        .filter(repository::Column::OwnerId.eq(user_id))
        .exec(db)
        .await
        .context("db: move the org's repository rows off the former owner")?;
    Ok(())
}

/// What [`assign_org_owner`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignOrgOwnerOutcome {
    /// The account holds the `owner` role now, and `was` before: `None` for one
    /// that was no member.
    Assigned {
        was: Option<String>,
    },
    AlreadyOwner,
    /// There is no such organization, or it is being deleted.
    NoOrganization,
    /// There is no such account, or it is being deleted.
    NoAccount,
    /// A bot has no session to manage an organization with.
    Bot,
    /// A blocked account cannot sign in.
    Inactive,
}

/// Give `user_id` the `owner` role in `org_id` on the instance's word and
/// nobody's in the organization (card_2c68bc8dbffa).
///
/// For an organization whose owners are bots or blocked accounts: every change
/// of its membership asks for an owner who is signed in. Whoever held the role
/// keeps it, for the new owner to take away; the owners are told, as of any
/// other change of who has access.
pub async fn assign_org_owner(
    db: &DatabaseConnection,
    org_id: i64,
    user_id: i64,
) -> Result<AssignOrgOwnerOutcome> {
    crate::contention::retry_transaction("assign an org owner", || async move {
        let transaction = db.begin().await.context("db: begin org owner assignment")?;
        let outcome = assign_owner_locked(&transaction, org_id, user_id).await?;
        if matches!(outcome, AssignOrgOwnerOutcome::Assigned { .. }) {
            transaction
                .commit()
                .await
                .context("db: commit org owner assignment")?;
        } else {
            transaction
                .rollback()
                .await
                .context("db: roll back a refused org owner assignment")?;
        }
        Ok(outcome)
    })
    .await
}

async fn assign_owner_locked(
    transaction: &DatabaseTransaction,
    org_id: i64,
    user_id: i64,
) -> Result<AssignOrgOwnerOutcome> {
    if !lock_org(transaction, org_id).await? {
        return Ok(AssignOrgOwnerOutcome::NoOrganization);
    }
    let org = organization::Entity::find_by_id(org_id)
        .one(transaction)
        .await
        .context("db: read the org")?;
    if org.is_none_or(|org| org.deleted_at.is_some()) {
        return Ok(AssignOrgOwnerOutcome::NoOrganization);
    }
    // Under a lock: the claim that starts an account deletion, and blocking the
    // account, write the same row.
    let account = crate::namespace_locks::lock_accounts(transaction, [user_id])
        .await?
        .remove(&user_id);
    let Some(account) = account.filter(|account| account.deleted_at.is_none()) else {
        return Ok(AssignOrgOwnerOutcome::NoAccount);
    };
    if account.is_bot() {
        return Ok(AssignOrgOwnerOutcome::Bot);
    }
    if !account.is_active {
        return Ok(AssignOrgOwnerOutcome::Inactive);
    }

    let was = match find_org_member(transaction, org_id, user_id).await? {
        Some(member) if member.role == "owner" => {
            return Ok(AssignOrgOwnerOutcome::AlreadyOwner);
        }
        Some(member) => {
            let was = member.role.clone();
            let mut change: organization_member::ActiveModel = member.into();
            change.role = Set("owner".to_string());
            change
                .update(transaction)
                .await
                .context("db: make an org member its owner")?;
            Some(was)
        }
        None => {
            clear_team_memberships(transaction, org_id, user_id).await?;
            organization_member::ActiveModel {
                org_id: Set(org_id),
                user_id: Set(user_id),
                role: Set("owner".to_string()),
                created_at: Set(chrono::Utc::now()),
                ..Default::default()
            }
            .insert(transaction)
            .await
            .context("db: add an owner to the org")?;
            None
        }
    };
    let action = if was.is_some() {
        "org_member_role_changed"
    } else {
        "org_member_added"
    };
    super::security_notification_ops::org_event(
        transaction,
        org_id,
        crate::notification::Event::OrganizationAccessChanged,
        action,
        &[user_id],
    )
    .await?;
    Ok(AssignOrgOwnerOutcome::Assigned { was })
}

/// What [`change_org_member_role`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum ChangeOrgMemberRoleOutcome {
    Changed(organization_member::Model),
    /// The account holds no membership in the organization.
    NotMember,
    /// The membership is the last `owner` role a person holds and stays.
    LastOwner,
    /// The role is no longer the one the caller decided about.
    Stale,
    /// Whoever asked does not hold the role this takes.
    NotAllowed(RoleNeeded),
}

/// Change `user_id`'s role in `org_id` from `from` to `to`, unless that takes
/// the last `owner` away.
///
/// `from` is the role the caller saw, and one that changed since is
/// [`Stale`](ChangeOrgMemberRoleOutcome::Stale). `by` is who asks; what they
/// may do is decided inside, as in [`remove_org_member`], and giving or taking
/// `owner` is an owner's. Serialized per organization the same way, so of two
/// owners stepping down at once one stays. The team seats are untouched.
pub async fn change_org_member_role(
    db: &DatabaseConnection,
    org_id: i64,
    user_id: i64,
    from: &str,
    to: &str,
    by: i64,
) -> Result<ChangeOrgMemberRoleOutcome> {
    crate::contention::retry_transaction("change org member role", || async move {
        let transaction = db.begin().await.context("db: begin org role change")?;
        let outcome =
            change_org_member_role_in(&transaction, org_id, user_id, from, to, by).await?;
        if matches!(outcome, ChangeOrgMemberRoleOutcome::Changed(_)) {
            transaction
                .commit()
                .await
                .context("db: commit org role change")?;
        } else {
            transaction
                .rollback()
                .await
                .context("db: roll back a refused org role change")?;
        }
        Ok(outcome)
    })
    .await
}

/// [`change_org_member_role`] as a step of the caller's transaction. Anything but
/// `Changed` has changed nothing.
pub async fn change_org_member_role_in(
    transaction: &DatabaseTransaction,
    org_id: i64,
    user_id: i64,
    from: &str,
    to: &str,
    by: i64,
) -> Result<ChangeOrgMemberRoleOutcome> {
    if !lock_org(transaction, org_id).await? {
        return Ok(ChangeOrgMemberRoleOutcome::NotMember);
    }
    let Some(member) = find_org_member(transaction, org_id, user_id).await? else {
        return Ok(ChangeOrgMemberRoleOutcome::NotMember);
    };
    if member.role != from {
        return Ok(ChangeOrgMemberRoleOutcome::Stale);
    }
    let an_owners = from == "owner" || to == "owner";
    if let Some(needed) = role_lacking(transaction, org_id, by, an_owners).await? {
        return Ok(ChangeOrgMemberRoleOutcome::NotAllowed(needed));
    }
    let remaining = if from == "owner" && to != "owner" {
        let remaining = lock_remaining(transaction, org_id, user_id, true).await?;
        if !remaining.owner_may_go {
            return Ok(ChangeOrgMemberRoleOutcome::LastOwner);
        }
        Some(remaining)
    } else {
        None
    };

    let mut change: organization_member::ActiveModel = member.into();
    change.role = Set(to.to_string());
    let member = change
        .update(transaction)
        .await
        .context("db: change org member role")?;
    if let Some(remaining) = &remaining {
        hand_over_recorded_ownership(transaction, org_id, user_id, remaining).await?;
    }
    super::security_notification_ops::org_event(
        transaction,
        org_id,
        crate::notification::Event::OrganizationAccessChanged,
        "org_member_role_changed",
        &[user_id],
    )
    .await?;
    Ok(ChangeOrgMemberRoleOutcome::Changed(member))
}

/// The organizations whose membership, recorded owner or repositories name
/// `user_id`, in ascending id: what the end of an account deletion locks before
/// the account.
pub(crate) async fn ids_naming_account(
    db: &impl ConnectionTrait,
    user_id: i64,
) -> Result<std::collections::BTreeSet<i64>> {
    use crate::entities::repository;

    let mut ids: std::collections::BTreeSet<i64> = organization_member::Entity::find()
        .select_only()
        .column(organization_member::Column::OrgId)
        .filter(organization_member::Column::UserId.eq(user_id))
        .into_tuple::<i64>()
        .all(db)
        .await
        .context("db: list the orgs the account belongs to")?
        .into_iter()
        .collect();
    ids.extend(
        list_orgs_owned_by(db, user_id)
            .await?
            .into_iter()
            .map(|org| org.id),
    );
    ids.extend(
        repository::Entity::find()
            .select_only()
            .column(repository::Column::OrgId)
            .filter(repository::Column::OwnerId.eq(user_id))
            .filter(repository::Column::OrgId.is_not_null())
            .into_tuple::<i64>()
            .all(db)
            .await
            .context("db: list the orgs whose repositories name the account")?,
    );
    Ok(ids)
}

/// The live organizations in which `user_id` is the only person holding the
/// `owner` role, or the only one of them who can sign in.
///
/// Membership carries `ON DELETE CASCADE`, so deleting this account would
/// remove that last role without anything asking: the last-owner rule
/// [`remove_org_member`] keeps would be bypassed by deleting the account. Of
/// two owners whose accounts are both being deleted neither counts for the
/// other.
pub async fn list_orgs_solely_owned_by(
    db: &impl ConnectionTrait,
    user_id: i64,
) -> Result<Vec<organization::Model>> {
    let held: Vec<i64> = organization_member::Entity::find()
        .select_only()
        .column(organization_member::Column::OrgId)
        .filter(organization_member::Column::UserId.eq(user_id))
        .filter(organization_member::Column::Role.eq("owner"))
        .into_tuple()
        .all(db)
        .await
        .context("db: list orgs the account owns by role")?;
    let mut sole = Vec::new();
    for org_id in held {
        let owners = other_owners(db, org_id, user_id).await?;
        let accounts: Accounts = crate::entities::user::Entity::find()
            .filter(
                crate::entities::user::Column::Id.is_in(owners.iter().copied().chain([user_id])),
            )
            .all(db)
            .await
            .context("db: read the owners of an org")?
            .into_iter()
            .map(|account| (account.id, account))
            .collect();
        if may_leave_to(next_owner(&owners, &accounts), user_id, &accounts) {
            continue;
        }
        sole.extend(
            organization::Entity::find_by_id(org_id)
                .filter(organization::Column::DeletedAt.is_null())
                .one(db)
                .await
                .context("db: read an org the account owns by role")?,
        );
    }
    sole.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(sole)
}

/// List members of an organization.
pub async fn list_org_members(
    db: &DatabaseConnection,
    org_id: i64,
) -> Result<Vec<organization_member::Model>> {
    organization_member::Entity::find()
        .filter(organization_member::Column::OrgId.eq(org_id))
        .all(db)
        .await
        .context("db: list org members")
}

/// Which of `user_ids` are members of `org_id` — the batch form of
/// [`is_org_member`], one statement for a page of people. The caller bounds the
/// page.
pub async fn members_among(
    db: &DatabaseConnection,
    org_id: i64,
    user_ids: &[i64],
) -> Result<Vec<i64>> {
    if user_ids.is_empty() {
        return Ok(Vec::new());
    }
    organization_member::Entity::find()
        .select_only()
        .column(organization_member::Column::UserId)
        .filter(organization_member::Column::OrgId.eq(org_id))
        .filter(organization_member::Column::UserId.is_in(user_ids.iter().copied()))
        .into_tuple()
        .all(db)
        .await
        .context("db: list org members among users")
}

/// Check if a user is a member of an organization.
pub async fn is_org_member(db: &DatabaseConnection, org_id: i64, user_id: i64) -> Result<bool> {
    let member = organization_member::Entity::find()
        .filter(organization_member::Column::OrgId.eq(org_id))
        .filter(organization_member::Column::UserId.eq(user_id))
        .one(db)
        .await
        .context("db: check org membership")?;

    Ok(member.is_some())
}

/// Find a specific org member (returns the membership model).
pub async fn find_org_member(
    db: &impl ConnectionTrait,
    org_id: i64,
    user_id: i64,
) -> Result<Option<organization_member::Model>> {
    organization_member::Entity::find()
        .filter(organization_member::Column::OrgId.eq(org_id))
        .filter(organization_member::Column::UserId.eq(user_id))
        .one(db)
        .await
        .context("db: find org member")
}

// ── Team ops ────────────────────────────────────────────────

/// Create a team within an organization.
pub async fn create_team(
    db: &DatabaseConnection,
    org_id: i64,
    name: &str,
    description: Option<&str>,
    permission: &str,
) -> Result<team::Model> {
    create_team_for(db, None, org_id, name, description, permission).await
}

/// [`create_team`] for `by`, an owner or admin; [`RoleNeeded`] if they are neither. A
/// team is a way into every repository of the organization.
pub async fn create_team_for(
    db: &DatabaseConnection,
    by: Option<i64>,
    org_id: i64,
    name: &str,
    description: Option<&str>,
    permission: &str,
) -> Result<team::Model> {
    let now = chrono::Utc::now();
    let model = team::ActiveModel {
        org_id: Set(org_id),
        name: Set(name.to_string()),
        description: Set(description.map(|s| s.to_string())),
        permission: Set(permission.to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    crate::contention::retry_transaction("create a team", || {
        create_team_once(db, by, model.clone(), org_id)
    })
    .await
}

async fn create_team_once(
    db: &DatabaseConnection,
    by: Option<i64>,
    model: team::ActiveModel,
    org_id: i64,
) -> Result<team::Model> {
    let transaction = begin_in(db, org_id, by, false).await?;
    let team = model
        .insert(&transaction)
        .await
        .context("db: create team")?;
    super::security_notification_ops::org_event(
        &transaction,
        org_id,
        crate::notification::Event::OrganizationAccessChanged,
        "team_created",
        &[],
    )
    .await?;
    transaction.commit().await?;
    Ok(team)
}

/// Get a team by ID.
pub async fn get_team(db: &DatabaseConnection, id: i64) -> Result<Option<team::Model>> {
    team::Entity::find_by_id(id)
        .one(db)
        .await
        .context("db: get team")
}

pub async fn find_team_by_name(
    db: &DatabaseConnection,
    org_id: i64,
    name: &str,
) -> Result<Option<team::Model>> {
    team::Entity::find()
        .filter(team::Column::OrgId.eq(org_id))
        .filter(exact::eq(
            db.get_database_backend(),
            team::Column::Name,
            name,
        ))
        .one(db)
        .await
        .context("db: find team by name")
}

/// List teams for an organization.
pub async fn list_org_teams(db: &DatabaseConnection, org_id: i64) -> Result<Vec<team::Model>> {
    team::Entity::find()
        .filter(team::Column::OrgId.eq(org_id))
        .all(db)
        .await
        .context("db: list org teams")
}

/// Delete a team for `by`, an owner or admin, or [`RoleNeeded`]. Returns whether a team
/// was actually removed.
///
/// "There is no such team" is reported as `Ok(false)`, not as an error: this
/// crate cannot depend on `rg-core` (the dependency runs the other way), so it
/// has no access to `rg_core::error::NotFound`, and an untyped
/// `anyhow!("team … not found")` here is indistinguishable at the HTTP layer
/// from the `.context("db: …")` failures below it — which is exactly how a
/// failed delete came to be answered with `404` (card_a253a34cf2f9). An `Err`
/// from this function that is no [`RoleNeeded`] therefore always means the database
/// itself failed; the absent-row case travels in the value and gets typed one level up.
pub async fn delete_team(db: &DatabaseConnection, by: Option<i64>, id: i64) -> Result<bool> {
    crate::contention::retry_transaction("delete a team", || async move {
        // Only names the lock, see `add_team_member_once`.
        let Some(team) = get_team(db, id).await? else {
            return Ok(false);
        };
        let transaction = begin_in(db, team.org_id, by, false).await?;
        let deleted = delete_team_in(&transaction, id).await?;
        transaction.commit().await?;
        Ok(deleted)
    })
    .await
}

/// [`delete_team`] as a step of a transaction that has the organization
/// ([`lock_org`]).
pub async fn delete_team_in(transaction: &DatabaseTransaction, id: i64) -> Result<bool> {
    // Lock before reading the member set; concurrent grants/deletes serialize.
    team::Entity::update_many()
        .col_expr(team::Column::UpdatedAt, Expr::col(team::Column::UpdatedAt))
        .filter(team::Column::Id.eq(id))
        .exec(transaction)
        .await?;
    let Some(model) = team::Entity::find_by_id(id).one(transaction).await? else {
        return Ok(false);
    };
    let affected: Vec<i64> = team_member::Entity::find()
        .filter(team_member::Column::TeamId.eq(id))
        .all(transaction)
        .await?
        .into_iter()
        .map(|member| member.user_id)
        .collect();
    let org_id = model.org_id;
    model.delete(transaction).await.context("db: delete team")?;
    super::security_notification_ops::org_event(
        transaction,
        org_id,
        crate::notification::Event::OrganizationAccessChanged,
        "team_deleted",
        &affected,
    )
    .await?;
    Ok(true)
}

// ── Team Member ops ──────────────────────────────────────────

/// Add a member to a team for `by`, an owner or admin of the organization when
/// the row is written; [`RoleNeeded`] if they are not. `None` is the server's own
/// word.
pub async fn add_team_member(
    db: &DatabaseConnection,
    team_id: i64,
    user_id: i64,
    role: &str,
    by: Option<i64>,
) -> Result<team_member::Model> {
    crate::contention::retry_transaction("add a team member", || {
        add_team_member_once(db, team_id, user_id, role, by)
    })
    .await
}

async fn add_team_member_once(
    db: &DatabaseConnection,
    team_id: i64,
    user_id: i64,
    role: &str,
    by: Option<i64>,
) -> Result<team_member::Model> {
    let model = team_member::ActiveModel {
        team_id: Set(team_id),
        user_id: Set(user_id),
        role: Set(role.to_string()),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    };
    // Resolve only the lock key outside the transaction: no MySQL consistent
    // snapshot before the organization write lock shared with member removal.
    let org_id = team::Entity::find_by_id(team_id)
        .one(db)
        .await?
        .ok_or(TeamAdmissionError::TeamNotFound)?
        .org_id;
    let transaction = db.begin().await?;
    lock_org(&transaction, org_id).await?;
    refuse_without_role(&transaction, org_id, by, false).await?;
    if !team::Entity::find_by_id(team_id)
        .one(&transaction)
        .await?
        .is_some_and(|team| team.org_id == org_id)
    {
        return Err(TeamAdmissionError::TeamNotFound.into());
    }
    if organization_member::Entity::find()
        .filter(organization_member::Column::OrgId.eq(org_id))
        .filter(organization_member::Column::UserId.eq(user_id))
        .one(&transaction)
        .await?
        .is_none()
    {
        return Err(TeamAdmissionError::OrganizationMembershipRequired.into());
    }
    let member = model
        .insert(&transaction)
        .await
        .context("db: add team member")?;
    if let Some(team) = team::Entity::find_by_id(team_id).one(&transaction).await? {
        super::security_notification_ops::org_event(
            &transaction,
            team.org_id,
            crate::notification::Event::OrganizationAccessChanged,
            "team_member_added",
            &[user_id],
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(member)
}

/// Remove a member from a team for `by`, an owner or admin of the organization, or
/// [`RoleNeeded`]. Returns whether a row was removed.
pub async fn remove_team_member(
    db: &DatabaseConnection,
    by: Option<i64>,
    team_id: i64,
    user_id: i64,
) -> Result<bool> {
    crate::contention::retry_transaction("remove a team member", || async move {
        // Only names the lock, see `add_team_member_once`.
        let Some(team) = get_team(db, team_id).await? else {
            return Ok(false);
        };
        let transaction = begin_in(db, team.org_id, by, false).await?;
        let removed = remove_team_member_in(&transaction, &team, user_id).await?;
        transaction.commit().await?;
        Ok(removed)
    })
    .await
}

/// [`remove_team_member`] as a step of a transaction that has the organization
/// ([`lock_org`]).
pub async fn remove_team_member_in(
    transaction: &DatabaseTransaction,
    team: &team::Model,
    user_id: i64,
) -> Result<bool> {
    let result = team_member::Entity::delete_many()
        .filter(team_member::Column::TeamId.eq(team.id))
        .filter(team_member::Column::UserId.eq(user_id))
        .exec(transaction)
        .await
        .context("db: remove team member")?;
    if result.rows_affected == 0 {
        return Ok(false);
    }
    super::security_notification_ops::org_event(
        transaction,
        team.org_id,
        crate::notification::Event::OrganizationAccessChanged,
        "team_member_removed",
        &[user_id],
    )
    .await?;
    Ok(true)
}

/// List members of a team.
pub async fn list_team_members(
    db: &impl ConnectionTrait,
    team_id: i64,
) -> Result<Vec<team_member::Model>> {
    let members = sea_orm::sea_query::Query::select()
        .column(organization_member::Column::UserId)
        .from(organization_member::Entity)
        .and_where(
            Expr::col(organization_member::Column::OrgId).in_subquery(
                sea_orm::sea_query::Query::select()
                    .column(team::Column::OrgId)
                    .from(team::Entity)
                    .and_where(Expr::col(team::Column::Id).eq(team_id))
                    .to_owned(),
            ),
        )
        .to_owned();
    team_member::Entity::find()
        .filter(team_member::Column::UserId.in_subquery(members))
        .filter(team_member::Column::TeamId.eq(team_id))
        .all(db)
        .await
        .context("db: list team members")
}

/// Decode the single row a `COUNT(*)` aggregate is obliged to return.
///
/// An absent row and a `cnt` that will not decode are *failures of the check*,
/// not a count of zero. The two membership predicates below sit under
/// `can_write_repo` / `can_admin_repo` and serve HTTP, OCI, Git-HTTP and SSH
/// alike, so folding either into `0` is how a schema drift or a backend type
/// mismatch reaches the caller as "access denied" — the check never ran, and
/// the answer says it ran and refused. `0` is a legitimate answer only once it
/// has been decoded as one.
fn decode_count(row: Option<QueryResult>, what: &str) -> Result<i64> {
    let row = row.with_context(|| format!("db: {what}: aggregate returned no row"))?;
    row.try_get::<i64>("", "cnt")
        .with_context(|| format!("db: {what}: decode `cnt`"))
}

/// A membership as a change would leave it. The default is as it is.
#[derive(Clone, Copy, Debug, Default)]
pub struct Assumed<'a> {
    /// With this role instead of the one the member holds.
    pub role: Option<&'a str>,
    /// Without the seat in this team.
    pub without_team: Option<i64>,
}

/// What `user_id` may do in every repository of `org_id` by belonging to it:
/// `admin`, `write` or `read`, and nothing for somebody who is no member.
///
/// A team gives its permission on all of the organization's repositories.
pub async fn level_through_org(
    db: &impl ConnectionTrait,
    org_id: i64,
    user_id: i64,
    assumed: Assumed<'_>,
) -> Result<Option<&'static str>> {
    let Some(member) = find_org_member(db, org_id, user_id).await? else {
        return Ok(None);
    };
    if matches!(assumed.role.unwrap_or(&member.role), "owner" | "admin") {
        return Ok(Some("admin"));
    }
    let seats = sea_orm::sea_query::Query::select()
        .column(team_member::Column::TeamId)
        .from(team_member::Entity)
        .and_where(Expr::col(team_member::Column::UserId).eq(user_id))
        .to_owned();
    let mut teams = team::Entity::find()
        .select_only()
        .column(team::Column::Permission)
        .filter(team::Column::OrgId.eq(org_id))
        .filter(team::Column::Id.in_subquery(seats));
    if let Some(team_id) = assumed.without_team {
        teams = teams.filter(team::Column::Id.ne(team_id));
    }
    let permissions: Vec<String> = teams
        .into_tuple()
        .all(db)
        .await
        .context("db: list what somebody's teams give")?;
    let gives = |level: &str| permissions.iter().any(|permission| permission == level);
    Ok(Some(match () {
        () if gives("admin") => "admin",
        () if gives("write") => "write",
        () => "read",
    }))
}

/// Check if a user is a member of any team with write/admin permission in an org.
/// Single query replacement for the N+1 pattern (list teams + is_team_member per team).
pub async fn is_member_of_write_team(
    db: &impl ConnectionTrait,
    org_id: i64,
    user_id: i64,
) -> Result<bool> {
    let backend = db.get_database_backend();
    let result = db
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            crate::prepare_sql(
                backend,
                r#"SELECT COUNT(*) as cnt
               FROM team_members tm
               JOIN teams t ON t.id = tm.team_id
               WHERE t.org_id = ? AND tm.user_id = ? AND t.permission IN ('write', 'admin')"#,
            ),
            [Value::from(org_id), Value::from(user_id)],
        ))
        .await
        .context("db: check write team membership")?;

    let count = decode_count(result, "check write team membership")?;
    Ok(count > 0)
}

/// Check whether a user belongs to an admin-permission team in an organization.
pub async fn is_member_of_admin_team(
    db: &impl ConnectionTrait,
    org_id: i64,
    user_id: i64,
) -> Result<bool> {
    let backend = db.get_database_backend();
    let result = db
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            crate::prepare_sql(
                backend,
                r#"SELECT COUNT(*) as cnt
               FROM team_members tm
               JOIN teams t ON t.id = tm.team_id
               WHERE t.org_id = ? AND tm.user_id = ? AND t.permission = 'admin'"#,
            ),
            [Value::from(org_id), Value::from(user_id)],
        ))
        .await
        .context("db: check admin team membership")?;

    let count = decode_count(result, "check admin team membership")?;
    Ok(count > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `decode_count` is the whole fix, so test it where a caller cannot: with
    /// an aggregate row that is missing, and with one whose `cnt` is not an
    /// integer — the shapes a schema drift or a backend type mismatch produces.
    async fn memory_db() -> DatabaseConnection {
        Database::connect("sqlite::memory:")
            .await
            .expect("open an in-memory database")
    }

    async fn one_row(db: &DatabaseConnection, sql: &str) -> Option<QueryResult> {
        db.query_one_raw(Statement::from_string(
            db.get_database_backend(),
            sql.to_string(),
        ))
        .await
        .expect("run the aggregate")
    }

    #[tokio::test]
    async fn a_decoded_zero_is_still_an_answer() {
        let db = memory_db().await;
        let row = one_row(&db, "SELECT 0 AS cnt").await;
        assert_eq!(
            decode_count(row, "check write team membership").expect("zero decodes"),
            0,
            "an honest count of zero must stay a count, not become an error"
        );
    }

    #[tokio::test]
    async fn a_positive_count_decodes() {
        let db = memory_db().await;
        let row = one_row(&db, "SELECT 3 AS cnt").await;
        assert_eq!(
            decode_count(row, "check write team membership").expect("three decodes"),
            3
        );
    }

    #[tokio::test]
    async fn an_absent_aggregate_row_is_an_error_not_a_denial() {
        let error = decode_count(None, "check write team membership")
            .expect_err("a COUNT(*) that returned no row did not answer the question");
        assert!(
            format!("{error:#}").contains("aggregate returned no row"),
            "the failure must name itself, got: {error:#}"
        );
    }

    #[tokio::test]
    async fn an_undecodable_count_is_an_error_not_a_denial() {
        let db = memory_db().await;
        let sql = "SELECT 'not a number' AS cnt";

        // The row this test feeds in is exactly the one the old fold could not
        // tell apart from an empty team: assert here that it *is* that row, so
        // the regression is pinned to the input rather than to our wording.
        let old_fold = one_row(&db, sql)
            .await
            .and_then(|row| row.try_get::<i64>("", "cnt").ok())
            .unwrap_or(0);
        assert_eq!(
            old_fold, 0,
            "the pre-fix expression answered `0` here — that is the bug being guarded"
        );

        let error = decode_count(one_row(&db, sql).await, "check admin team membership")
            .expect_err("a `cnt` that will not decode is a failed check, not a count of zero");
        assert!(
            format!("{error:#}").contains("decode `cnt`"),
            "the failure must name itself, got: {error:#}"
        );
    }
}

/// Historical team grants must never revive when a member is invited again.
async fn clear_team_memberships(
    db: &impl ConnectionTrait,
    org_id: i64,
    user_id: i64,
) -> Result<()> {
    let teams = sea_orm::sea_query::Query::select()
        .column(team::Column::Id)
        .from(team::Entity)
        .and_where(Expr::col(team::Column::OrgId).eq(org_id))
        .to_owned();
    team_member::Entity::delete_many()
        .filter(team_member::Column::UserId.eq(user_id))
        .filter(team_member::Column::TeamId.in_subquery(teams))
        .exec(db)
        .await?;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum TeamAdmissionError {
    #[error("team not found")]
    TeamNotFound,
    #[error("add the user to the organization before adding them to a team")]
    OrganizationMembershipRequired,
}
