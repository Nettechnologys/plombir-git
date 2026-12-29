//! Database operations for repositories.

use std::collections::HashMap;

use anyhow::{Context, Result};
use chrono::Utc;
use sea_orm::{
    prelude::DateTimeUtc,
    sea_query::{Expr, Func, OnConflict, Query},
    ActiveValue::Set,
    *,
};

use crate::entities::organization_member::{self, Entity as OrgMemberEntity};
use crate::entities::repo_collaborator::{self, Entity as RepoCollaboratorEntity};
use crate::entities::repository::{
    self, ActiveModel as RepoActiveModel, Entity as RepoEntity, Model as Repo,
};
use crate::entities::{
    ci_secret, deploy_key, mirror, mirror_sync_lease, oci_blob, oci_repository, organization,
    package, package_file, package_registry, package_version, repository_transfer_lease, runner,
    user,
};
use crate::namespace_locks::{lock_accounts, lock_organizations};
use crate::ops::runner_ops::{
    begin_reading_committed, runners_go, try_again, until_all_seen, RowGoes, RowsGone, Try,
};

/// Count non-deleted repositories — backs the `plombir_git_repositories` gauge.
pub async fn count_non_deleted(db: &DatabaseConnection) -> Result<u64> {
    RepoEntity::find()
        .filter(repository::Column::DeletedAt.is_null())
        .count(db)
        .await
        .context("db: count non-deleted repositories")
}

/// The repositories that may do something by themselves: run a schedule, follow
/// or feed a mirror, open to a deploy key.
///
/// A personal one stops with the account it belongs to, and goes on when that
/// account does. One of an organization belongs to nobody in particular.
pub(crate) fn acts_by_itself() -> Condition {
    Condition::any()
        .add(repository::Column::OrgId.is_not_null())
        .add(repository::Column::OwnerId.in_subquery(super::user_ops::accounts_that_can_act()))
}

/// [`acts_by_itself`] of one repository.
pub async fn may_act_by_itself(db: &DatabaseConnection, repository: &Repo) -> Result<bool> {
    if repository.org_id.is_some() {
        return Ok(true);
    }
    Ok(
        super::user_ops::finalize_standing_credential_owner(db, repository.owner_id)
            .await?
            .is_some_and(|owner| owner.is_usable()),
    )
}

/// One page of the repositories whose own workflows may be scheduled, in id
/// order, after `after_id`: live ones that are not pull mirrors.
///
/// A pull mirror's branches are its upstream's, and running an upstream's
/// workflows on this instance's runners is a decision nobody took — its
/// mirror pass triggers no `push` pipeline for the same reason
/// (`RefMoveOrigin::MirrorPass`), and a `schedule` would otherwise run them
/// anyway, once a minute.
///
/// The `on: schedule` pass walks every such repository each minute; paging by
/// id keeps one pass from holding the whole table at once, and a repository
/// created or deleted while the walk is under way is simply seen, or not, on
/// the next minute.
pub async fn list_schedulable_after(
    db: &DatabaseConnection,
    after_id: i64,
    limit: u64,
) -> Result<Vec<Repo>> {
    RepoEntity::find()
        .filter(repository::Column::DeletedAt.is_null())
        .filter(
            repository::Column::Id.not_in_subquery(
                Query::select()
                    .column(mirror::Column::RepoId)
                    .from(mirror::Entity)
                    .to_owned(),
            ),
        )
        .filter(acts_by_itself())
        .filter(repository::Column::Id.gt(after_id))
        .order_by_asc(repository::Column::Id)
        .limit(limit)
        .all(db)
        .await
        .context("db: list live repositories")
}

/// The live repositories with an id above `after_id`, mirrors included, in
/// pages of `limit`.
pub async fn list_live_after(
    db: &DatabaseConnection,
    after_id: i64,
    limit: u64,
) -> Result<Vec<Repo>> {
    RepoEntity::find()
        .filter(repository::Column::DeletedAt.is_null())
        .filter(repository::Column::Id.gt(after_id))
        .order_by_asc(repository::Column::Id)
        .limit(limit)
        .all(db)
        .await
        .context("db: list live repositories")
}

/// Find a non-deleted repository by ID.
pub async fn find_by_id(db: &impl ConnectionTrait, id: i64) -> Result<Option<Repo>> {
    RepoEntity::find_by_id(id)
        .filter(repository::Column::DeletedAt.is_null())
        .one(db)
        .await
        .context("db: find repo by id")
}

/// Whether `repo` still has the owner and the name it was read with. Asked with
/// every answer read from a git directory, so it fetches no more than that.
pub async fn is_where_it_was(db: &DatabaseConnection, repo: &Repo) -> Result<bool> {
    let now: Option<(String, i64, Option<i64>)> = RepoEntity::find_by_id(repo.id)
        .filter(repository::Column::DeletedAt.is_null())
        .select_only()
        .column(repository::Column::Name)
        .column(repository::Column::OwnerId)
        .column(repository::Column::OrgId)
        .into_tuple()
        .one(db)
        .await
        .context("db: find where a repo is by its id")?;
    Ok(now.is_some_and(|(name, owner_id, org_id)| {
        (name.as_str(), owner_id, org_id) == (repo.name.as_str(), repo.owner_id, repo.org_id)
    }))
}

/// What a repository that is already deleted was forked from, while its row is
/// still there to say. `None` also when it is not.
pub async fn origin_of_retired(db: &DatabaseConnection, id: i64) -> Result<Option<i64>> {
    Ok(RepoEntity::find_by_id(id)
        .filter(repository::Column::DeletedAt.is_not_null())
        .one(db)
        .await
        .context("db: find the origin of a deleted repo")?
        .and_then(|repo| repo.origin_repo_id))
}

/// The repositories among `ids` that are not deleted and that `viewer_id` may
/// read, in no particular order — for a listing of rows that outlive the
/// reader's access to what they name.
pub async fn find_by_ids_visible_to(
    db: &DatabaseConnection,
    ids: &[i64],
    viewer_id: Option<i64>,
) -> Result<Vec<Repo>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    RepoEntity::find()
        .filter(repository::Column::Id.is_in(ids.iter().copied()))
        .filter(repository::Column::DeletedAt.is_null())
        .filter(visible_to(viewer_id))
        .all(db)
        .await
        .context("db: find visible repos by id")
}

/// Find a repo in a user's **personal** namespace — `owner_id` *and* no
/// organization. Excludes soft-deleted repos.
///
/// The `org_id IS NULL` half is the point. A repository belongs to exactly one
/// namespace, a user account or an organization, but the row hangs off a user
/// either way: an organization's repository carries `owner_id = org.owner_id`
/// (see `rg_core::repo::service::resolve_owner`). So a filter on `owner_id`
/// alone answers "anything in this account *or* in any organization this
/// account owns", which made `/{org}/{repo}` and `/{org-owner}/{repo}` resolve
/// to the same row and made "is this name taken?" reach across the namespace
/// boundary (card_92019cc97dcd).
///
/// For the organization side use [`find_by_org_and_name`]; to resolve an
/// `owner/name` pair where `owner` may be either, use
/// `rg_core::repo::service::find_repo_by_owner_name`.
///
/// The name matches exactly, on every backend — see [`exactly_named`].
pub async fn find_personal_by_owner_and_name(
    db: &DatabaseConnection,
    owner_id: i64,
    name: &str,
) -> Result<Option<Repo>> {
    let candidates = RepoEntity::find()
        .filter(repository::Column::OwnerId.eq(owner_id))
        .filter(repository::Column::OrgId.is_null())
        .filter(repository::Column::Name.eq(name))
        .filter(repository::Column::DeletedAt.is_null())
        .all(db)
        .await
        .context("db: find personal repo by owner and name")?;
    Ok(exactly_named(candidates, name))
}

/// The row among `candidates` whose name is `name` byte for byte.
///
/// `name = ?` compares on the column's collation: exact on SQLite and
/// PostgreSQL, case-insensitive on MySQL's default, where `myrepo` finds
/// `MyRepo` — and where a pair that predates the case rule could even answer
/// with both. A repository address resolves by the spelling its row carries
/// (card_3b3d49c60ab1), so the collation narrows and this decides.
fn exactly_named(candidates: Vec<Repo>, name: &str) -> Option<Repo> {
    candidates.into_iter().find(|repo| repo.name == name)
}

/// Every non-deleted repo whose `owner_id` is this user, in **both** namespaces.
///
/// The deliberate opposite of [`list_personal_by_owner_visible_to`]: this one
/// exists for account deletion, where the question is not "what is in this
/// user's namespace" but "what rows does `users.id` reach".
/// `repositories.owner_id`
/// carries `ON DELETE CASCADE`, so an organization repository that still names
/// this account as its owner is destroyed by a `DELETE FROM users` just like a
/// personal one — filtering it out here would hide exactly the row that must
/// stop the deletion.
pub async fn list_active_by_owner_id(db: &DatabaseConnection, owner_id: i64) -> Result<Vec<Repo>> {
    RepoEntity::find()
        .filter(repository::Column::OwnerId.eq(owner_id))
        .filter(repository::Column::DeletedAt.is_null())
        .order_by_asc(repository::Column::Id)
        .all(db)
        .await
        .context("db: list repos by owner id")
}

/// The repos `viewer_id` (`None` = anonymous) is allowed to see: every public
/// one, plus the private ones they own, collaborate on, or reach through the
/// owning organization.
///
/// This mirrors `rg_core::repo::service::can_read_repo` — the two must stay in
/// step. It lives here rather than in the handler because a listing has to
/// filter *before* LIMIT/OFFSET: dropping invisible rows after the query would
/// hand the caller short pages and a total that counts repos they cannot see.
fn visible_to(viewer_id: Option<i64>) -> Condition {
    let visible = Condition::any().add(repository::Column::IsPrivate.eq(false));

    let Some(viewer) = viewer_id else {
        return visible;
    };

    visible
        // Only a personal repository is the viewer's by `owner_id`. An
        // organization repository carries the organization's owner there too,
        // and a creator removed from the organization must not keep seeing its
        // private repositories through the column (security audit PR #11).
        .add(
            Condition::all()
                .add(repository::Column::OwnerId.eq(viewer))
                .add(repository::Column::OrgId.is_null()),
        )
        .add(
            repository::Column::Id.in_subquery(
                Query::select()
                    .column(repo_collaborator::Column::RepoId)
                    .from(RepoCollaboratorEntity)
                    .and_where(repo_collaborator::Column::UserId.eq(viewer))
                    .to_owned(),
            ),
        )
        .add(
            repository::Column::OrgId.in_subquery(
                Query::select()
                    .column(organization_member::Column::OrgId)
                    .from(OrgMemberEntity)
                    .and_where(organization_member::Column::UserId.eq(viewer))
                    .to_owned(),
            ),
        )
}

/// Paginated list of non-deleted repos in a user's **personal** namespace that
/// `viewer_id` may see.
///
/// `org_id IS NULL` is the namespace half and is separate from `visible_to`:
/// that one answers "may this viewer see the row", this one "does the row
/// belong to the account being listed". An organization's repository hangs off
/// its owner's `owner_id`, so without the filter `GET /repos/{org-owner}`
/// advertised the organization's repositories as the owner's own
/// (card_92019cc97dcd). They are listed by `GET /repos/{org}`, which goes
/// through [`list_by_org_visible_to`].
pub async fn list_personal_by_owner_visible_to(
    db: &DatabaseConnection,
    owner_id: i64,
    viewer_id: Option<i64>,
    offset: u64,
    limit: u64,
) -> Result<(Vec<Repo>, i64)> {
    let base = RepoEntity::find()
        .filter(repository::Column::OwnerId.eq(owner_id))
        .filter(repository::Column::OrgId.is_null())
        .filter(repository::Column::DeletedAt.is_null())
        .filter(visible_to(viewer_id))
        .order_by_asc(repository::Column::Name)
        .order_by_asc(repository::Column::Id);

    let total = base
        .clone()
        .count(db)
        .await
        .context("db: count personal repos by owner")? as i64;
    let repos = base
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
        .context("db: list personal repos by owner (paginated)")?;

    Ok((repos, total))
}

/// Find a repo by (org_id, name), the name matching exactly on every backend
/// (see [`exactly_named`]). Excludes soft-deleted repos.
pub async fn find_by_org_and_name(
    db: &DatabaseConnection,
    org_id: i64,
    name: &str,
) -> Result<Option<Repo>> {
    let candidates = RepoEntity::find()
        .filter(repository::Column::OrgId.eq(org_id))
        .filter(repository::Column::Name.eq(name))
        .filter(repository::Column::DeletedAt.is_null())
        .all(db)
        .await
        .context("db: find repo by org and name")?;
    Ok(exactly_named(candidates, name))
}

/// The live repository `name` of one namespace, as [`find_by_org_and_name`] and
/// [`find_personal_by_owner_and_name`] find it, once every transaction that may
/// be creating it is decided ([`crate::find_decided`]).
pub async fn find_decided_in_namespace(
    db: &DatabaseConnection,
    owner_id: i64,
    org_id: Option<i64>,
    name: &str,
) -> Result<Option<Repo>> {
    let namespace = match org_id {
        Some(org_id) => Condition::all().add(repository::Column::OrgId.eq(org_id)),
        None => Condition::all()
            .add(repository::Column::OwnerId.eq(owner_id))
            .add(repository::Column::OrgId.is_null()),
    };
    // For the wait only. What it finds can be spelled in another case.
    crate::find_decided::<RepoEntity>(
        db,
        namespace
            .add(repository::Column::Name.eq(name))
            .add(repository::Column::DeletedAt.is_null()),
    )
    .await?;
    match org_id {
        Some(org_id) => find_by_org_and_name(db, org_id, name).await,
        None => find_personal_by_owner_and_name(db, owner_id, name).await,
    }
}

/// The live repository of one namespace whose name is `name` in any case —
/// `org_id` for an organization, `owner_id`'s personal account otherwise.
///
/// The question "is this name taken here" has to be asked this way since
/// `m20261014_000004_repositories_name_fold_case`: `Payments` and `payments`
/// are one name to a reader and to a lowercasing client. `LOWER(name)` rather
/// than the stored key, so a twin that predates the rule and holds no key still
/// counts as taken. Repository names are ASCII, so the two folds agree.
pub async fn find_in_namespace_in_any_case(
    db: &DatabaseConnection,
    owner_id: i64,
    org_id: Option<i64>,
    name: &str,
) -> Result<Vec<Repo>> {
    let namespace = match org_id {
        Some(org_id) => Condition::all().add(repository::Column::OrgId.eq(org_id)),
        None => Condition::all()
            .add(repository::Column::OwnerId.eq(owner_id))
            .add(repository::Column::OrgId.is_null()),
    };
    RepoEntity::find()
        .filter(namespace)
        .filter(
            Expr::expr(Func::lower(Expr::col(repository::Column::Name)))
                .eq(name.to_ascii_lowercase()),
        )
        .filter(repository::Column::DeletedAt.is_null())
        .order_by_asc(repository::Column::Id)
        .all(db)
        .await
        .context("db: find repo in namespace in any case")
}

/// The live repository of one namespace that holds the folded key of `name`
/// — the one a lowercasing client means when it names `name` in any case.
///
/// A twin that predates the case rule holds no key, so it is never the answer:
/// the older repository of the pair is (`m20261014_000004`).
pub async fn find_in_namespace_by_name_key(
    db: &DatabaseConnection,
    owner_id: i64,
    org_id: Option<i64>,
    name: &str,
) -> Result<Option<Repo>> {
    let namespace = match org_id {
        Some(org_id) => Condition::all().add(repository::Column::OrgId.eq(org_id)),
        None => Condition::all()
            .add(repository::Column::OwnerId.eq(owner_id))
            .add(repository::Column::OrgId.is_null()),
    };
    RepoEntity::find()
        .filter(namespace)
        .filter(Expr::col(sea_orm::sea_query::Alias::new("name_key")).eq(name.to_ascii_lowercase()))
        .filter(repository::Column::DeletedAt.is_null())
        .one(db)
        .await
        .context("db: find repo by folded name key")
}

/// Every live repository that predates the case rule and shares its folded
/// name with an older repository of its namespace, as `(twin, holder)`.
pub async fn list_names_held_only_in_another_case(
    db: &DatabaseConnection,
) -> Result<Vec<(Repo, Repo)>> {
    let keyless = RepoEntity::find()
        .filter(Expr::col(sea_orm::sea_query::Alias::new("name_key")).is_null())
        .filter(repository::Column::DeletedAt.is_null())
        .order_by_asc(repository::Column::Id)
        .all(db)
        .await
        .context("db: list repos without a folded name key")?;
    let mut pairs = Vec::new();
    for twin in keyless {
        if let Some(holder) =
            find_in_namespace_by_name_key(db, twin.owner_id, twin.org_id, &twin.name).await?
        {
            pairs.push((twin, holder));
        }
    }
    Ok(pairs)
}

/// List all non-deleted repos belonging to an organization.
pub async fn list_by_org(db: &DatabaseConnection, org_id: i64) -> Result<Vec<Repo>> {
    RepoEntity::find()
        .filter(repository::Column::OrgId.eq(org_id))
        .filter(repository::Column::DeletedAt.is_null())
        .order_by_asc(repository::Column::Name)
        .all(db)
        .await
        .context("db: list repos by org")
}

/// Paginated list of non-deleted org repos that `viewer_id` may see.
pub async fn list_by_org_visible_to(
    db: &DatabaseConnection,
    org_id: i64,
    viewer_id: Option<i64>,
    offset: u64,
    limit: u64,
) -> Result<(Vec<Repo>, i64)> {
    let base = RepoEntity::find()
        .filter(repository::Column::OrgId.eq(org_id))
        .filter(repository::Column::DeletedAt.is_null())
        .filter(visible_to(viewer_id))
        .order_by_asc(repository::Column::Name)
        .order_by_asc(repository::Column::Id);

    let total = base
        .clone()
        .count(db)
        .await
        .context("db: count repos by org")? as i64;
    let repos = base
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
        .context("db: list repos by org (paginated)")?;

    Ok((repos, total))
}

/// Paginated list of public, non-deleted repos — ordered by recently updated.
///
/// `updated_at` is the loosest sort key in this file: a bulk import or a
/// migration touches many repositories in the same instant, so the `/explore`
/// feed is exactly where ties cluster. Without the `id` tiebreaker the two
/// halves of a tie are ordered however the engine scans, and paging over that
/// shows one repository on two pages while another appears on none.
pub async fn list_public_paginated(
    db: &DatabaseConnection,
    offset: u64,
    limit: u64,
) -> Result<(Vec<Repo>, i64)> {
    let base = public_page_query();

    let total = base
        .clone()
        .count(db)
        .await
        .context("db: count public repos")? as i64;
    let repos = base
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
        .context("db: list public repos (paginated)")?;

    Ok((repos, total))
}

/// The ordered selection [`list_public_paginated`] cuts a page from, kept
/// apart so `query_plan_tests` explains the statement the server sends. This
/// listing answers anonymous visitors, so a full-table sort here is a cost
/// anyone on the internet can make the server pay.
pub(crate) fn public_page_query() -> sea_orm::Select<RepoEntity> {
    RepoEntity::find()
        .filter(repository::Column::IsPrivate.eq(false))
        .filter(repository::Column::DeletedAt.is_null())
        .order_by_desc(repository::Column::UpdatedAt)
        .order_by_desc(repository::Column::Id)
}

/// Create a new repo.
/// Every live repository whose name the git transport cannot address.
///
/// Two shapes, and both are decided in SQL rather than by walking the table:
/// a name ending in `.git` (whatever the case — both transports strip the
/// suffix, so such a repository is asked for under its neighbour's name), and
/// the two path segments `.` and `..`, which resolve away before a request is
/// ever sent. `LOWER(name)` rather than `LIKE`, because `LIKE` is
/// case-insensitive on SQLite and case-sensitive on Postgres and this must
/// answer the same on both.
///
/// Soft-deleted rows are excluded: a repository nobody can reach is not a
/// clone that will hand over the wrong code.
pub async fn list_names_the_transport_cannot_address(
    db: &DatabaseConnection,
) -> Result<Vec<(String, String)>> {
    let rows = RepoEntity::find()
        .filter(repository::Column::DeletedAt.is_null())
        .filter(
            Condition::any()
                .add(Expr::expr(Func::lower(Expr::col(repository::Column::Name))).like("%.git"))
                .add(repository::Column::Name.eq("."))
                .add(repository::Column::Name.eq("..")),
        )
        .find_also_related(user::Entity)
        .all(db)
        .await
        .context("db: list repositories the git transport cannot address")?;

    Ok(rows
        .into_iter()
        .map(|(repo, owner)| {
            let owner = owner
                .map(|owner| owner.username)
                .unwrap_or_else(|| format!("#{}", repo.owner_id));
            (owner, repo.name)
        })
        .collect())
}

/// Every live repository whose name is not ASCII.
///
/// The sibling of [`list_names_the_transport_cannot_address`], for the other
/// ambiguity a name can carry: `payment` and `раyment` (Cyrillic `р`, `а`) are
/// two repositories that render identically, so a link to one reads as a link
/// to the other. `rg_core::validate_repo_name` refuses new ones; this says who
/// was already there.
///
/// The predicate is applied in Rust rather than in SQL on purpose: "contains a
/// code point above U+007F" has no portable spelling across SQLite, Postgres
/// and MySQL, and a query that answers differently per backend is worse than a
/// scan that runs once at boot. Soft-deleted rows are excluded — a repository
/// nobody can reach cannot be mistaken for another one.
pub async fn list_non_ascii_names(db: &DatabaseConnection) -> Result<Vec<(String, String)>> {
    let rows = RepoEntity::find()
        .filter(repository::Column::DeletedAt.is_null())
        .find_also_related(user::Entity)
        .all(db)
        .await
        .context("db: list repositories whose name is not ASCII")?;

    Ok(rows
        .into_iter()
        .filter(|(repo, _)| !repo.name.is_ascii())
        .map(|(repo, owner)| {
            let owner = owner
                .map(|owner| owner.username)
                .unwrap_or_else(|| format!("#{}", repo.owner_id));
            (owner, repo.name)
        })
        .collect())
}

/// Insert a repository row. A redirect left at the same address by an earlier
/// rename or transfer is released in the same transaction: the new repository
/// owns the address now (card_e83bf21a5e5b).
pub async fn create(db: &DatabaseConnection, model: RepoActiveModel) -> Result<Repo> {
    create_with_lfs_objects(db, None, model, Vec::new()).await
}

/// [`create`] a repository together with the LFS objects it already stores,
/// as `(oid, size)`. Nobody can find the repository without all of them, so
/// nobody can fork it, or pull from it, half filled (card_a4d189b0974c).
///
/// `owner_id` of a repository in an organization is the owner the organization
/// names when the row is written, whatever the caller put there: that account
/// may have left, and its repositories been handed over, since the caller
/// looked (card_8f62efb07651). Whoever goes on with the repository takes the
/// owner from the row that is returned.
///
/// `by` is who asks for it, and must still have the right to create it in that
/// organization: [`super::administration_ops::NotAdministrator`] otherwise. `None` is
/// the server's own word.
///
/// An error that is not [`crate::CommitOutcomeUnknown`] leaves no row.
pub async fn create_with_lfs_objects(
    db: &DatabaseConnection,
    by: Option<i64>,
    model: RepoActiveModel,
    objects: Vec<(String, i64)>,
) -> Result<Repo> {
    let mut refused = None;
    loop {
        let created = crate::contention::retry_transaction("create a repository", || {
            create_once(db, by, model.clone(), objects.clone())
        })
        .await?;
        let number = match created {
            Created::Row(repo) => return Ok(*repo),
            Created::Refused(number) => number,
        };
        // Most databases go on counting from a row that was rolled back, and come to
        // a number that is free. SQLite does not, and gives the same one for as long
        // as it takes to purge it.
        anyhow::ensure!(
            refused != Some(number),
            "the database gives a new repository the number of a deleted one that is still \
             being purged"
        );
        refused = Some(number);
    }
}

enum Created {
    Row(Box<Repo>),
    /// Nothing is written. The new row was given this number of a repository that is
    /// still to be purged: what is in the new one would be deleted with it.
    Refused(i64),
}

async fn create_once(
    db: &DatabaseConnection,
    by: Option<i64>,
    mut model: RepoActiveModel,
    objects: Vec<(String, i64)>,
) -> Result<Created> {
    let address = match (&model.owner_id, &model.org_id, &model.name) {
        (ActiveValue::Set(owner_id), org_id, ActiveValue::Set(name)) => {
            let org_id = match org_id {
                ActiveValue::Set(org_id) | ActiveValue::Unchanged(org_id) => *org_id,
                ActiveValue::NotSet => None,
            };
            Some((
                crate::ops::repo_redirect_ops::Namespace::of(*owner_id, org_id),
                name.clone(),
            ))
        }
        _ => None,
    };
    let transaction = db.begin().await.context("db: begin create repo")?;
    // The organization before the account it names, so that a handover is either
    // over and seen here or finds this row.
    if let ActiveValue::Set(Some(org_id)) = model.org_id {
        super::org_ops::lock_org(&transaction, org_id).await?;
        if let Some(org) = super::org_ops::recorded_owner(&transaction, org_id).await? {
            model.owner_id = Set(org);
        }
        if let (Some(by), Some((namespace, name))) = (by, &address) {
            super::administration_ops::ask_for_address(&transaction, *namespace, name, None, by)
                .await?;
        }
    }
    // The row next: it takes the owner's account through its foreign key, and
    // a transfer to the same address holds that account when it comes for the
    // redirect ([`crate::namespace_locks`]).
    let repo = model
        .insert(&transaction)
        .await
        .context("db: create repo")?;
    if super::repository_purge_ops::is_named(&transaction, repo.id).await? {
        tracing::warn!(
            repo_id = repo.id,
            "a new repository was given the number of a deleted one that is still being purged; \
             taking the next"
        );
        transaction
            .rollback()
            .await
            .context("db: roll back a repository with a number that is taken")?;
        return Ok(Created::Refused(repo.id));
    }
    if let Some((namespace, name)) = address {
        crate::ops::repo_redirect_ops::release(&transaction, namespace, &name).await?;
    }
    if let Some(source_id) = repo.origin_repo_id {
        if RepoEntity::find_by_id(source_id)
            .one(&transaction)
            .await?
            .is_some_and(|source| source.is_private)
        {
            super::security_notification_ops::repo_event(
                &transaction,
                source_id,
                crate::notification::Event::RepositoryAccessChanged,
                "private_repository_forked",
                &[],
            )
            .await?;
        }
    }
    let now = chrono::Utc::now();
    let objects = objects
        .into_iter()
        .map(|(oid, size)| crate::entities::lfs_object::ActiveModel {
            id: ActiveValue::NotSet,
            repo_id: ActiveValue::Set(repo.id),
            oid: ActiveValue::Set(oid),
            size: ActiveValue::Set(size),
            uploaded: ActiveValue::Set(true),
            created_at: ActiveValue::Set(now),
            publisher_token: ActiveValue::Set(None),
            publisher_since: ActiveValue::Set(None),
            last_claimed_at: ActiveValue::Set(None),
        })
        .collect();
    super::lfs_object_ops::insert_many(&transaction, objects).await?;
    crate::commit_transaction(transaction, "db: commit create repo").await?;
    Ok(Created::Row(Box::new(repo)))
}

/// Point `default_branch` at the branch the repository's Git `HEAD` names.
///
/// The column is written once, by `create_repo`, from what the *request* asked
/// for. That holds for every repository whose history this instance produced —
/// but an import replaces the whole repository with a clone of an upstream, and
/// `git clone --bare` brings the upstream's `HEAD` with it. From that moment the
/// column describes a branch that need not exist (`card_0e4d6e7fcdb2`), and the
/// repository page — which resolves `default_branch` as a ref — answers `404`
/// for a repository holding the full history.
///
/// Returns whether a live row was updated: `false` means the repository was
/// deleted underneath the caller, not that the branch was already right.
pub async fn set_default_branch(db: &DatabaseConnection, id: i64, branch: &str) -> Result<bool> {
    let updated = RepoEntity::update_many()
        .col_expr(repository::Column::DefaultBranch, Expr::value(branch))
        .col_expr(repository::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(repository::Column::Id.eq(id))
        .filter(repository::Column::DeletedAt.is_null())
        .exec(db)
        .await
        .context("db: set repository default branch")?;
    Ok(updated.rows_affected == 1)
}

/// What a repository administrator edits. `None` leaves a field as it is.
#[derive(Clone, Debug, Default)]
pub struct SettingsUpdate {
    /// Who asks, to be asked for their right once more by the transaction that writes.
    /// `None` is the server's own word.
    pub by: Option<super::administration_ops::Asker>,
    /// `Some(None)` clears it.
    pub description: Option<Option<String>>,
    pub is_private: Option<bool>,
    /// `HEAD` of the repository has moved there already.
    pub default_branch: Option<String>,
    /// The line of the audit log for a visibility that does change.
    pub visibility_audit: Option<super::audit_log_ops::AuditEntry>,
}

impl SettingsUpdate {
    pub fn is_empty(&self) -> bool {
        self.description.is_none() && self.is_private.is_none() && self.default_branch.is_none()
    }
}

/// Write the settings a repository administrator edits, all of them or none.
/// Returns whether a live row was updated — `false` means the repository was
/// deleted underneath the caller. An error that is not
/// [`crate::CommitOutcomeUnknown`] has written nothing.
pub async fn update_settings(
    db: &DatabaseConnection,
    id: i64,
    settings: &SettingsUpdate,
) -> Result<bool> {
    crate::contention::retry_transaction("change repository settings", || async {
        let by = settings.by.map(super::administration_ops::Asker::user_id);
        let transaction = super::administration_ops::begin_in_repository(db, id, by).await?;
        let updated = write_settings(&transaction, id, settings).await?;
        crate::commit_transaction(transaction, "db: commit repository settings").await?;
        Ok(updated)
    })
    .await
}

/// [`update_settings`] as a part of `transaction`.
async fn write_settings(
    transaction: &DatabaseTransaction,
    id: i64,
    settings: &SettingsUpdate,
) -> Result<bool> {
    let is_private = settings.is_private;
    RepoEntity::update_many()
        .col_expr(
            repository::Column::UpdatedAt,
            Expr::col(repository::Column::UpdatedAt),
        )
        .filter(repository::Column::Id.eq(id))
        .exec(transaction)
        .await?;
    let previous = RepoEntity::find_by_id(id).one(transaction).await?;
    let visibility_changed = previous
        .as_ref()
        .is_some_and(|row| is_private.is_some_and(|value| row.is_private != value));
    let mut update =
        RepoEntity::update_many().col_expr(repository::Column::UpdatedAt, Expr::value(Utc::now()));
    if let Some(description) = &settings.description {
        update = update.col_expr(
            repository::Column::Description,
            Expr::value(description.clone()),
        );
    }
    if let Some(branch) = &settings.default_branch {
        update = update.col_expr(
            repository::Column::DefaultBranch,
            Expr::value(branch.as_str()),
        );
    }
    if let Some(is_private) = is_private {
        update = update.col_expr(repository::Column::IsPrivate, Expr::value(is_private));
    }
    let updated = update
        .filter(repository::Column::Id.eq(id))
        .filter(repository::Column::DeletedAt.is_null())
        .exec(transaction)
        .await
        .context("db: update repository settings")?;
    if updated.rows_affected == 1 && visibility_changed {
        super::security_notification_ops::repo_event(
            transaction,
            id,
            crate::notification::Event::RepositorySecurityChanged,
            if is_private == Some(true) {
                "repository_private"
            } else {
                "repository_public"
            },
            &[],
        )
        .await?;
        super::audit_log_ops::insert_with(transaction, settings.visibility_audit.as_ref()).await?;
    }
    Ok(updated.rows_affected == 1)
}

/// Delete a repo by id.
pub async fn delete_by_id(db: &DatabaseConnection, id: i64) -> Result<()> {
    RepoEntity::delete_by_id(id)
        .exec(db)
        .await
        .context("db: delete repo")?;
    Ok(())
}

/// Take back what [`create_with_lfs_objects`] wrote. No foreign key ties the
/// objects to the repository, so they are named here.
pub async fn delete_with_lfs_objects(db: &DatabaseConnection, id: i64) -> Result<()> {
    use crate::entities::lfs_object;

    let transaction = db.begin().await.context("db: begin undo create repo")?;
    lfs_object::Entity::delete_many()
        .filter(lfs_object::Column::RepoId.eq(id))
        .exec(&transaction)
        .await
        .context("db: delete the LFS objects of a repo")?;
    RepoEntity::delete_by_id(id)
        .exec(&transaction)
        .await
        .context("db: delete repo")?;
    transaction
        .commit()
        .await
        .context("db: commit undo create repo")
}

/// Whether the guarded soft-delete committed, or found a writer whose bytes it
/// would have orphaned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepositoryRetirement {
    /// The row is soft-deleted.
    Deleted,
    /// A mirror pass holds this repository's sync lease; nothing was written.
    MirrorSyncInFlight,
}

/// Soft-delete a repository unless a mirror pass is writing its clone directory.
///
/// `delete_repo`'s quiescence gate already reads the same lease twice — once
/// before it stages anything, once after — but a gate and the write it guards
/// are two statements, and a pass that takes the lease between them would spend
/// the next several minutes re-creating `<repo_root>/<repo_id>.mirror` by
/// absolute path, after the deletion had removed it and answered `200`
/// (`card_a1f2a20281af`). The gate narrows that window; only doing the check and
/// the write under one transaction closes it.
///
/// The UPDATE comes *before* the read deliberately, and this is the half that
/// makes the protocol total. It takes the repository row's exclusive lock — the
/// same row [`crate::ops::mirror_ops::bid_for_sync_lease`] reads under
/// `lock_exclusive` before it admits a pass — so the two transactions are
/// ordered by the database rather than by luck, whichever arrives first:
///
/// * this one first ⇒ the bid waits on the row, then reads a soft-deleted
///   repository and declines;
/// * the bid first ⇒ its lease is committed and visible here, and this
///   transaction rolls back;
/// * the bid first but still open ⇒ its lease is invisible here and this commits,
///   after which the bid's locked read finally returns a soft-deleted repository
///   and declines anyway.
///
/// Writing first is also what makes it work on SQLite, where `lock_exclusive` is
/// a no-op: a transaction that reads and then writes leaves a lock-upgrade
/// window, while one whose first statement is a write takes the single writer
/// slot outright — the ordering [`transfer_owner`] and [`bid_for_transfer_lease`]
/// already rely on.
pub async fn soft_delete_unless_mirror_syncing(
    db: &DatabaseConnection,
    id: i64,
    stale_before: DateTimeUtc,
) -> Result<RepositoryRetirement> {
    until_all_seen("retire a repository", || {
        soft_delete_unless_mirror_syncing_once(db, id, stale_before, None, None)
    })
    .await
}

/// [`soft_delete_unless_mirror_syncing`] together with the line about it in the
/// audit log: both, or neither. A deletion that is refused writes no line. `by` is who
/// asked for it, if it takes a right on the repository that may be gone by now.
pub async fn soft_delete_with_audit(
    db: &DatabaseConnection,
    id: i64,
    stale_before: DateTimeUtc,
    audit: &super::audit_log_ops::AuditEntry,
    by: Option<super::administration_ops::Asker>,
) -> Result<RepositoryRetirement> {
    until_all_seen("retire a repository", || {
        soft_delete_unless_mirror_syncing_once(db, id, stale_before, Some(audit), by)
    })
    .await
}

async fn soft_delete_unless_mirror_syncing_once(
    db: &DatabaseConnection,
    id: i64,
    stale_before: DateTimeUtc,
    audit: Option<&super::audit_log_ops::AuditEntry>,
    by: Option<super::administration_ops::Asker>,
) -> Result<Try<RepositoryRetirement>> {
    let org_id = match by {
        Some(_) => super::administration_ops::organization_of(db, id).await?,
        None => None,
    };
    // Its reads have to see what others committed since it began: a mirror pass
    // it waited for, and a job that a runner of the repository took.
    let transaction = begin_reading_committed(db)
        .await
        .context("db: begin guarded repository soft delete")?;
    if let Some(by) = by {
        if let Some(org_id) = org_id {
            super::org_ops::lock_org(&transaction, org_id).await?;
        }
        super::administration_ops::ask_again(&transaction, id, org_id, by).await?;
    }

    let updated = RepoEntity::update_many()
        .col_expr(repository::Column::DeletedAt, Expr::value(Some(Utc::now())))
        .filter(repository::Column::Id.eq(id))
        .exec(&transaction)
        .await
        .context("db: soft delete repo")?;
    if updated.rows_affected != 1 {
        transaction
            .rollback()
            .await
            .context("db: roll back a soft delete of a repository that is not there")?;
        return Err(anyhow::anyhow!("repository not found"));
    }

    let syncing = crate::ops::mirror_ops::sync_lease_in_flight(&transaction, id, stale_before)
        .await
        .context("db: check for a mirror sync in flight while soft-deleting a repository")?;
    if syncing.is_some() {
        transaction
            .rollback()
            .await
            .context("db: roll back a soft delete a mirror sync is holding")?;
        return Ok(Try::Went(RepositoryRetirement::MirrorSyncInFlight));
    }

    // No route addresses a deleted repository's hooks any more, yet each one
    // keeps its signing secret and its journal keeps every payload it sent.
    // Retire them with the row: a failure here rolls the soft delete back and
    // leaves both for the retry, and a recreated repository under the same
    // name gets a new id and starts without them.
    crate::ops::webhook_ops::delete_owned_hooks(
        &transaction,
        crate::ops::webhook_ops::WebhookOwner::Repository(id),
    )
    .await?;

    // A soft delete does not activate FK cascades. These rows carry a sealed
    // secret or an SSH grant and have no route once the repository is gone.
    ci_secret::Entity::delete_many()
        .filter(ci_secret::Column::RepoId.eq(id))
        .exec(&transaction)
        .await
        .context("db: retire repository CI secrets")?;
    deploy_key::Entity::delete_many()
        .filter(deploy_key::Column::RepoId.eq(id))
        .exec(&transaction)
        .await
        .context("db: retire repository deploy keys")?;
    mirror::Entity::delete_many()
        .filter(mirror::Column::RepoId.eq(id))
        .exec(&transaction)
        .await
        .context("db: retire repository mirror")?;
    mirror_sync_lease::Entity::delete_many()
        .filter(mirror_sync_lease::Column::RepoId.eq(id))
        .exec(&transaction)
        .await
        .context("db: retire repository mirror lease")?;
    // A push mirror holds a sealed credential for another forge and would keep
    // sending a deleted repository's history there.
    crate::entities::push_mirror::Entity::delete_many()
        .filter(crate::entities::push_mirror::Column::RepoId.eq(id))
        .exec(&transaction)
        .await
        .context("db: retire repository push mirrors")?;
    // Who pushed what is asked when a pull request is merged, and nothing is
    // merged into or out of a deleted repository.
    crate::entities::branch_push::Entity::delete_many()
        .filter(crate::entities::branch_push::Column::RepositoryId.eq(id))
        .exec(&transaction)
        .await
        .context("db: retire the record of repository pushes")?;
    // Nothing joins a concurrency group of this repository any more, and it is
    // whoever joins that clears the places of jobs that have ended.
    crate::entities::pipeline_job_turn::Entity::delete_many()
        .filter(crate::entities::pipeline_job_turn::Column::RepoId.eq(id))
        .exec(&transaction)
        .await
        .context("db: retire the places of jobs in concurrency groups")?;

    // A soft delete cannot cascade to runners. Settle any jobs still owned by
    // one before removing its credential; both writes must roll back with the
    // repository if either fails. The normal routed deletion refuses active
    // pipelines, but this also covers direct callers and stale assignments.
    // No runner is added meanwhile: that locks the repository's row first.
    // Nothing follows the end of a job here: its repository is gone.
    let runners: Vec<i64> = runner::Entity::find()
        .filter(runner::Column::RepoId.eq(id))
        .order_by_asc(runner::Column::Id)
        .all(&transaction)
        .await
        .context("db: find repository runners to retire")?
        .iter()
        .map(|runner| runner.id)
        .collect();
    let work = crate::ops::pipeline_ops::work_of_runners(&transaction, &runners).await?;
    crate::ops::pipeline_ops::take_back_runner_jobs(
        &transaction,
        &work,
        crate::ops::pipeline_ops::RunnerGoes::Removed,
    )
    .await?;
    // One that an administrator removed meanwhile left no job behind, but the
    // others have yet to go.
    match runners_go(&transaction, &runners, RowGoes::Deleted, &work).await? {
        RowsGone::Gone => {}
        RowsGone::NoSuchRunner | RowsGone::TookAnother | RowsGone::HeardOf => {
            return try_again(transaction).await
        }
    }

    super::security_notification_ops::repo_event(
        &transaction,
        id,
        crate::notification::Event::RepositorySecurityChanged,
        "repository_deleted",
        &[],
    )
    .await?;
    super::audit_log_ops::insert_with(&transaction, audit).await?;
    transaction
        .commit()
        .await
        .context("db: commit guarded repository soft delete")?;
    Ok(Try::Went(RepositoryRetirement::Deleted))
}

/// How many repository ids one `stars_count` refresh statement may name.
///
/// The bound is on the bind markers, not on the work: SQLite builds before
/// 3.32 accept 999 parameters per statement and nothing in this crate pins a
/// newer one. Each batch is still a single statement, so the aggregate is never
/// read in one statement and written in another.
const STARS_COUNT_REFRESH_BATCH: usize = 500;

/// Update stars_count for a repository based on actual star count (atomic).
pub async fn update_stars_count(db: &DatabaseConnection, id: i64) -> Result<()> {
    refresh_stars_counts(db, std::slice::from_ref(&id)).await
}

/// Refresh `stars_count` for several repositories from the live `repo_stars`
/// rows, reading and writing each counter inside one statement.
///
/// Takes any connection so the caller can run it in the same transaction as the
/// delete that changed the rows it counts — which is what
/// [`crate::ops::user_ops::delete_by_id`] does, since the stars it removes sit
/// on repositories belonging to accounts that are not going anywhere.
///
/// The subquery is correlated rather than parameterised so one statement can
/// cover a whole batch. MySQL rejects a subquery that reads the statement's own
/// target table (error 1093); `repositories` appears here only as a correlated
/// column reference, never in the subquery's `FROM`, so all three backends
/// accept it.
pub async fn refresh_stars_counts(db: &impl ConnectionTrait, ids: &[i64]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let backend = db.get_database_backend();
    for batch in ids.chunks(STARS_COUNT_REFRESH_BATCH) {
        let markers = vec!["?"; batch.len()].join(", ");
        let sql = format!(
            "UPDATE repositories \
             SET stars_count = ( \
                 SELECT COUNT(*) FROM repo_stars WHERE repo_stars.repo_id = repositories.id \
             ) \
             WHERE id IN ({markers})"
        );
        db.execute_raw(Statement::from_sql_and_values(
            backend,
            crate::prepare_sql(backend, &sql),
            batch.iter().map(|id| (*id).into()).collect::<Vec<Value>>(),
        ))
        .await
        .context("db: update stars count")?;
    }
    Ok(())
}

fn forks_count_refresh_sql(backend: DatabaseBackend) -> &'static str {
    match backend {
        // MySQL rejects a single-table UPDATE that reads its target table in a
        // subquery (error 1093). GROUP BY makes this derived table
        // non-mergeable, so the multi-table UPDATE reads a materialized count.
        // LEFT JOIN is deliberate: with no live forks there is no grouped row,
        // and the cached count still has to be reset to zero.
        DatabaseBackend::MySql => {
            "UPDATE repositories AS target \
             LEFT JOIN ( \
                 SELECT origin_repo_id, COUNT(*) AS fork_count \
                 FROM repositories \
                 WHERE origin_repo_id = ? AND deleted_at IS NULL \
                 GROUP BY origin_repo_id \
             ) AS counts ON counts.origin_repo_id = target.id \
             SET target.forks_count = COALESCE(counts.fork_count, 0) \
             WHERE target.id = ?"
        }
        DatabaseBackend::Postgres | DatabaseBackend::Sqlite => {
            "UPDATE repositories \
             SET forks_count = ( \
                 SELECT COUNT(*) \
                 FROM repositories AS forks \
                 WHERE forks.origin_repo_id = ? AND forks.deleted_at IS NULL \
             ) \
             WHERE id = ?"
        }
        _ => unreachable!("no other database is supported"),
    }
}

async fn update_forks_count_after<F>(
    db: &DatabaseConnection,
    id: i64,
    before_statement: F,
) -> Result<()>
where
    F: std::future::Future<Output = ()>,
{
    let backend = db.get_database_backend();
    // Production passes a ready future. The controlled race test stops here:
    // this is the last instant before the statement reads and writes the count.
    before_statement.await;
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        crate::prepare_sql(backend, forks_count_refresh_sql(backend)),
        [id.into(), id.into()],
    ))
    .await
    .context("db: update forks count")?;
    Ok(())
}

/// Refresh `forks_count` from the live fork rows in one database statement.
pub async fn update_forks_count(db: &DatabaseConnection, id: i64) -> Result<()> {
    update_forks_count_after(db, id, std::future::ready(())).await
}

/// Paginated forks of `origin_repo_id` that `viewer_id` may see — filtered
/// before LIMIT/OFFSET by [`visible_to`], for the reason it gives. A fork is a
/// repository of its own: read access to its parent says nothing about it
/// (card_bb2ef2307588).
pub async fn list_forks_visible_to(
    db: &DatabaseConnection,
    origin_repo_id: i64,
    viewer_id: Option<i64>,
    offset: u64,
    limit: u64,
) -> Result<(Vec<Repo>, i64)> {
    let base = RepoEntity::find()
        .filter(repository::Column::OriginRepoId.eq(Some(origin_repo_id)))
        .filter(repository::Column::DeletedAt.is_null())
        .filter(visible_to(viewer_id))
        .order_by_asc(repository::Column::CreatedAt)
        .order_by_asc(repository::Column::Id);
    let total = base.clone().count(db).await.context("db: count forks")? as i64;
    let repos = base
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
        .context("db: list forks")?;
    Ok((repos, total))
}

/// How long a transfer lease may go unreleased before another transfer is
/// allowed to take the repository over.
///
/// A transfer that is still moving bytes has not abandoned anything, so this is
/// not a deadline for the move — it is the point past which a *dead* holder must
/// stop blocking the repository, and above all must stop making the namespace it
/// was moving out of impossible to delete. Generous enough that a large
/// repository on slow storage is never timed out, short enough that a crashed
/// process is not a permanent obstruction.
pub const TRANSFER_LEASE_STALE_AFTER: chrono::Duration = chrono::Duration::hours(6);

/// The answer to "may this transfer start moving this repository's storage?".
#[derive(Clone, Debug, PartialEq)]
pub enum TransferLeaseBid {
    /// The caller's token holds the lease and owns the move.
    Granted,
    /// Taken over from a holder whose lease had gone stale.
    TakenOver,
    /// Another transfer is moving this repository right now.
    Busy,
    /// The source account is being retired; its storage is not the caller's to
    /// move.
    SourceAccountClosed,
    /// Likewise for the source organization.
    SourceOrganizationClosed,
    /// The repository row is gone or already soft-deleted.
    RepositoryGone,
}

/// Take the lease that makes a repository's storage move visible to the
/// deletion of the namespace it is moving out of.
///
/// The window this closes is described in
/// `m20260806_000002_create_repository_transfer_lease`: between the first
/// storage move and the ownership commit, the bytes are at the destination while
/// the row still names the source, and nothing the source's deleter can read
/// distinguishes that from storage which was already gone.
///
/// The source lifecycle is verified under the same transaction that takes the
/// lease, so the two orders are both decided rather than raced: a retirement
/// claim that landed first is seen here and the transfer never moves a byte,
/// while a claim that lands afterwards meets the lease in
/// `delete_repo`'s quiescence gate and backs off retryably.
///
/// On PostgreSQL and MySQL the source is locked first: the lease names the
/// repository, so inserting it locks that row, and a repository comes after its
/// namespace ([`crate::namespace_locks`]).
///
/// On SQLite the insert comes first deliberately. It has no row-level
/// `FOR UPDATE`, so the transaction's first *write* is what acquires its single
/// writer slot — the same ordering [`transfer_owner`] relies on, and for the
/// same reason: a read followed by a write leaves a lock-upgrade window in which
/// a retirement can become the writer and then wait on this transaction's read
/// snapshot.
// Wide by design: the repository, the source lifecycle it verifies, the two
// namespaces recorded for the operator and the staleness horizon are all inputs
// to one decision.
#[allow(clippy::too_many_arguments)]
pub async fn bid_for_transfer_lease(
    db: &DatabaseConnection,
    repo_id: i64,
    source_owner_id: i64,
    source_org_id: Option<i64>,
    source_namespace: &str,
    destination_namespace: &str,
    token: &str,
    stale_before: DateTimeUtc,
) -> Result<TransferLeaseBid> {
    use repository_transfer_lease::Entity as Lease;
    let now = Utc::now();

    let transaction = db
        .begin()
        .await
        .context("db: begin repository transfer lease bid")?;

    let locked_source =
        if ConnectionTrait::get_database_backend(&transaction) == DatabaseBackend::Sqlite {
            None
        } else {
            Some(locked_source_verdict(&transaction, source_owner_id, source_org_id).await?)
        };

    Lease::insert(repository_transfer_lease::ActiveModel {
        id: NotSet,
        repo_id: Set(repo_id),
        token: Set(token.to_string()),
        source_namespace: Set(source_namespace.to_string()),
        destination_namespace: Set(destination_namespace.to_string()),
        since: Set(now),
    })
    .on_conflict(
        OnConflict::column(repository_transfer_lease::Column::RepoId)
            // MySQL has no conflict target and needs a harmless assignment as
            // its DO NOTHING polyfill, exactly as `bid_for_publication_lease`
            // does. PostgreSQL and SQLite emit DO NOTHING for the column above.
            .do_nothing_on([repository_transfer_lease::Column::Id])
            .to_owned(),
    )
    .exec_without_returning(&transaction)
    .await
    .context("db: bid for repository transfer lease")?;

    // Whether that insert landed is not something every backend will say, so ask
    // the row who holds it.
    let held = Lease::find()
        .filter(repository_transfer_lease::Column::RepoId.eq(repo_id))
        .one(&transaction)
        .await
        .context("db: read repository transfer lease holder")?;

    let mut outcome = match held {
        // The holder released between the insert and this read, taking the row
        // with it. The repository is free but this token does not hold it, and
        // saying otherwise would hand out a lease nothing records.
        None => TransferLeaseBid::Busy,
        Some(held) if held.token == token => TransferLeaseBid::Granted,
        Some(held) => {
            // Someone else holds it. Only a stale hold may be taken over, and
            // only from the exact holder this read saw: filtering on the old
            // token is what keeps two waiters from both believing they took over
            // the same lease.
            let taken_over = Lease::update_many()
                .col_expr(repository_transfer_lease::Column::Token, Expr::value(token))
                .col_expr(repository_transfer_lease::Column::Since, Expr::value(now))
                .col_expr(
                    repository_transfer_lease::Column::SourceNamespace,
                    Expr::value(source_namespace),
                )
                .col_expr(
                    repository_transfer_lease::Column::DestinationNamespace,
                    Expr::value(destination_namespace),
                )
                .filter(repository_transfer_lease::Column::RepoId.eq(repo_id))
                .filter(repository_transfer_lease::Column::Token.eq(held.token))
                .filter(repository_transfer_lease::Column::Since.lt(stale_before))
                .exec(&transaction)
                .await
                .context("db: take over a stale repository transfer lease")?;
            if taken_over.rows_affected > 0 {
                TransferLeaseBid::TakenOver
            } else {
                TransferLeaseBid::Busy
            }
        }
    };

    // Holding the lease is only worth anything if the namespace it is moving out
    // of still exists and is not being retired.
    if matches!(
        outcome,
        TransferLeaseBid::Granted | TransferLeaseBid::TakenOver
    ) {
        let source = match locked_source {
            Some(source) => source,
            None => locked_source_verdict(&transaction, source_owner_id, source_org_id).await?,
        };
        match source {
            TransferSource::AccountClosed => outcome = TransferLeaseBid::SourceAccountClosed,
            TransferSource::OrganizationClosed => {
                outcome = TransferLeaseBid::SourceOrganizationClosed
            }
            TransferSource::Open => {}
        }
    }
    // …and only if the row it names is still live. A repository already
    // soft-deleted has nothing left to move.
    if matches!(
        outcome,
        TransferLeaseBid::Granted | TransferLeaseBid::TakenOver
    ) && RepoEntity::find_by_id(repo_id)
        .filter(repository::Column::DeletedAt.is_null())
        .one(&transaction)
        .await
        .context("db: read the repository a transfer lease was taken for")?
        .is_none()
    {
        outcome = TransferLeaseBid::RepositoryGone;
    }

    match outcome {
        // A refusal must not leave the lease this transaction inserted behind:
        // it would block the repository until it went stale, and block the
        // deletion that refused it for just as long.
        TransferLeaseBid::Granted | TransferLeaseBid::TakenOver => transaction
            .commit()
            .await
            .context("db: commit repository transfer lease bid")?,
        _ => transaction
            .rollback()
            .await
            .context("db: roll back a refused repository transfer lease bid")?,
    }
    Ok(outcome)
}

/// Whether the namespace a repository is moving *out of* still admits the move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransferSource {
    Open,
    AccountClosed,
    OrganizationClosed,
}

/// Read the source lifecycle under an exclusive lock.
async fn locked_source_verdict(
    transaction: &DatabaseTransaction,
    owner_id: i64,
    org_id: Option<i64>,
) -> Result<TransferSource> {
    let organizations = lock_organizations(transaction, org_id).await?;
    let accounts = lock_accounts(transaction, source_account(owner_id, org_id)).await?;
    Ok(source_verdict(owner_id, org_id, &organizations, &accounts))
}

/// The account a repository is moving out of, if it is not an organization.
///
/// An organization's repository names an account too, but its namespace is the
/// organization, and no account deletion retires it. That account may have left
/// the organization since the caller read the row, so what became of it says
/// nothing about the move.
fn source_account(owner_id: i64, org_id: Option<i64>) -> Option<i64> {
    org_id.is_none().then_some(owner_id)
}

/// Judge the source by its locked rows.
///
/// Deliberately keyed on `deleted_at` alone and not on `is_active`, unlike the
/// destination: deactivation says nothing about whether the namespace still
/// exists, and the repositories of a merely deactivated account are not storage
/// anybody is retiring. Only the retirement claim means "these bytes are being
/// collected by somebody else".
fn source_verdict(
    owner_id: i64,
    org_id: Option<i64>,
    organizations: &HashMap<i64, organization::Model>,
    accounts: &HashMap<i64, user::Model>,
) -> TransferSource {
    if let Some(org_id) = org_id {
        return match organizations.get(&org_id) {
            Some(org) if org.deleted_at.is_none() => TransferSource::Open,
            _ => TransferSource::OrganizationClosed,
        };
    }
    match accounts.get(&owner_id) {
        Some(owner) if owner.deleted_at.is_none() => TransferSource::Open,
        _ => TransferSource::AccountClosed,
    }
}

/// Release a transfer lease. Returns whether this token still held it — `false`
/// means it had already been taken over, which is exactly the case where the
/// holder must not assume the storage it moved is still its own to move back.
pub async fn release_transfer_lease(
    db: &DatabaseConnection,
    repo_id: i64,
    token: &str,
) -> Result<bool> {
    let released = repository_transfer_lease::Entity::delete_many()
        .filter(repository_transfer_lease::Column::RepoId.eq(repo_id))
        .filter(repository_transfer_lease::Column::Token.eq(token))
        .exec(db)
        .await
        .context("db: release repository transfer lease")?;
    Ok(released.rows_affected > 0)
}

/// The transfer leases there are, whoever holds them.
pub async fn list_transfer_leases(
    db: &DatabaseConnection,
) -> Result<Vec<repository_transfer_lease::Model>> {
    repository_transfer_lease::Entity::find()
        .all(db)
        .await
        .context("db: list repository transfer leases")
}

/// Whether a repository's storage is being moved right now.
///
/// Read by the deletion path, which must not treat a namespace emptied by a
/// transfer in flight as a namespace that was already empty. A lease past
/// `stale_before` is not an answer — its holder is gone, and a dead transfer
/// must never make a namespace undeletable.
pub async fn transfer_lease_in_flight(
    db: &DatabaseConnection,
    repo_id: i64,
    stale_before: DateTimeUtc,
) -> Result<Option<repository_transfer_lease::Model>> {
    repository_transfer_lease::Entity::find()
        .filter(repository_transfer_lease::Column::RepoId.eq(repo_id))
        .filter(repository_transfer_lease::Column::Since.gte(stale_before))
        .one(db)
        .await
        .context("db: read repository transfer lease")
}

/// Whether the guarded ownership transaction committed or found that one of the
/// lifecycles it moves between had already closed.
#[derive(Clone, Debug, PartialEq)]
pub enum TransferOwnerOutcome {
    Transferred(Repo),
    DestinationAccountClosed,
    DestinationOrganizationClosed,
    SourceAccountClosed,
    SourceOrganizationClosed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransferDestination {
    /// Open, and the account its repositories name.
    Open(i64),
    AccountClosed,
    OrganizationClosed,
}

async fn write_repository_owner(
    transaction: &DatabaseTransaction,
    repo_id: i64,
    owner_id: i64,
    org_id: Option<i64>,
    name: &str,
) -> Result<Repo> {
    let updated = RepoEntity::update_many()
        .col_expr(repository::Column::OwnerId, Expr::value(owner_id))
        .col_expr(repository::Column::OrgId, Expr::value(org_id))
        .col_expr(repository::Column::Name, Expr::value(name))
        .col_expr(repository::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(repository::Column::Id.eq(repo_id))
        .exec(transaction)
        .await
        .context("db: update repo owner")?;
    if updated.rows_affected != 1 {
        return Err(anyhow::anyhow!(
            "repo not found while updating transfer owner"
        ));
    }
    RepoEntity::find_by_id(repo_id)
        .one(transaction)
        .await?
        .context("repo not found after updating transfer owner")
}

/// Lock both lifecycle ends of a transfer and report whether each still admits
/// it.
///
/// PostgreSQL/MySQL lock the rows, serializing this with the retirement claims
/// and with every change of an organization's membership, in the order
/// [`crate::namespace_locks`] states. SQLite locks nothing here, so its caller
/// writes first and thereby becomes the database's sole writer before reaching
/// this check.
///
/// `destination_owner_id` is what the caller read. For an organization the
/// account its row names under the lock takes its place: the one that was read
/// may have left since.
async fn lock_transfer_lifecycles(
    transaction: &DatabaseTransaction,
    source_owner_id: i64,
    source_org_id: Option<i64>,
    destination_owner_id: i64,
    destination_org_id: Option<i64>,
) -> Result<(TransferDestination, TransferSource)> {
    let organizations = lock_organizations(
        transaction,
        source_org_id.into_iter().chain(destination_org_id),
    )
    .await?;
    let destination_owner = match destination_org_id {
        None => Some(destination_owner_id),
        Some(org_id) => organizations
            .get(&org_id)
            .filter(|org| org.deleted_at.is_none())
            .map(|org| org.owner_id),
    };
    let accounts = lock_accounts(
        transaction,
        source_account(source_owner_id, source_org_id)
            .into_iter()
            .chain(destination_owner),
    )
    .await?;

    let destination = match destination_owner {
        None => TransferDestination::OrganizationClosed,
        Some(id) => match accounts.get(&id) {
            Some(owner) if owner.is_active && owner.deleted_at.is_none() => {
                TransferDestination::Open(id)
            }
            _ => TransferDestination::AccountClosed,
        },
    };
    let source = source_verdict(source_owner_id, source_org_id, &organizations, &accounts);
    Ok((destination, source))
}

/// Where the keys of one registry's objects begin before and after a move, both
/// ending in `/`.
///
/// Taken from the caller and not built here: a key does not spell every name
/// the way the row does — a leading dot is percent-encoded — and the one place
/// that knows how is the blob storage in `rg-core`, which moves the bytes by the
/// same two prefixes. Built from the names here, they pointed the rows of
/// `.github` at keys that do not exist (F66).
#[derive(Clone, Copy, Debug)]
pub struct MovedKeyPrefix<'a> {
    pub source: &'a str,
    pub destination: &'a str,
}

impl MovedKeyPrefix<'_> {
    /// The key `recorded` becomes, or nothing for a key outside the moved
    /// prefix.
    fn moved(&self, recorded: &str) -> Option<String> {
        let suffix = recorded.strip_prefix(self.source)?;
        Some(format!("{}{suffix}", self.destination))
    }
}

/// What a transfer changes beside the rows that name the new place, in its transaction
/// and only if that is committed.
pub trait WithTransfer: Sync {
    /// `moved` is the repository's row as the transfer has written it. The answer is the
    /// line of the audit log about the whole of it.
    fn write<'a>(
        &'a self,
        transaction: &'a DatabaseTransaction,
        moved: &'a Repo,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<super::audit_log_ops::AuditEntry>> + Send + 'a>,
    >;
}

/// Move a repository row and the namespace-bearing metadata of its registries
/// in one database transaction.
///
/// Package and OCI objects are addressed by `owner/repository` even though the
/// rows that describe them hang off the stable repository id. Their bytes are
/// moved by `rg-core` before this transaction; rewriting only `repositories`
/// would leave the metadata reading the old keys. Conversely, a failed
/// metadata rewrite must roll the repository-row update back so `rg-core` can
/// safely return every storage namespace to its source.
///
/// `settings` are changed with it: what a request asks for together happens
/// together. They also say who asks. So is what `also` writes, whose line of the audit
/// log takes the place of `audit`.
///
/// Both lifecycle ends are locked in the same transaction as the ownership
/// update. That makes transfer and retirement linearisable: whichever lifecycle
/// gets the lock first is the one the other observes.
///
/// The source end matters as much as the destination and for a different reason.
/// The destination check stops a repository landing in a namespace that is being
/// collected; the source check stops this transaction committing a move whose
/// bytes the source's own deleter is entitled to have retired
/// (card_507ff03ec043). It is the second line behind
/// [`bid_for_transfer_lease`], which is what keeps that deleter from starting at
/// all — this one covers the retirement claim that lands after the lease was
/// taken, and turns it into a refusal the service can compensate rather than a
/// commit nobody can undo.
#[allow(clippy::too_many_arguments)]
pub async fn transfer_owner(
    db: &DatabaseConnection,
    repo_id: i64,
    owner_id: i64,
    org_id: Option<i64>,
    source_owner_id: i64,
    source_org_id: Option<i64>,
    source_namespace: &str,
    destination_namespace: &str,
    repo_name: &str,
    destination_repo_name: &str,
    package_keys: MovedKeyPrefix<'_>,
    oci_keys: MovedKeyPrefix<'_>,
    settings: &SettingsUpdate,
    audit: Option<&super::audit_log_ops::AuditEntry>,
    also: Option<&dyn WithTransfer>,
) -> Result<TransferOwnerOutcome> {
    let transaction = db.begin().await.context("db: begin repository transfer")?;

    // On PostgreSQL/MySQL, lock the lifecycle rows before touching the
    // repository. If transfer wins, a concurrent delete waits and its first
    // inventory sees the moved row; if deletion wins, the marker is visible and
    // this transaction changes nothing.
    //
    // SQLite has no row-level `FOR UPDATE`. Its first write is the lock, so
    // write there first, the owner the row already has: the one the caller read
    // may be deleted by now, and a row cannot name an account that is not there,
    // however briefly. A SELECT followed by an UPDATE would leave a window where
    // retirement becomes the writer and then waits for this transaction's read
    // snapshot to close, while this transaction waits for retirement.
    if ConnectionTrait::get_database_backend(&transaction) == DatabaseBackend::Sqlite {
        RepoEntity::update_many()
            .col_expr(
                repository::Column::OwnerId,
                Expr::col(repository::Column::OwnerId),
            )
            .filter(repository::Column::Id.eq(repo_id))
            .exec(&transaction)
            .await
            .context("db: become the writer before a repository transfer")?;
    }
    let (admission, source) = lock_transfer_lifecycles(
        &transaction,
        source_owner_id,
        source_org_id,
        owner_id,
        org_id,
    )
    .await?;
    let admitted = match (admission, source) {
        (TransferDestination::AccountClosed, _) => {
            Err(TransferOwnerOutcome::DestinationAccountClosed)
        }
        (TransferDestination::OrganizationClosed, _) => {
            Err(TransferOwnerOutcome::DestinationOrganizationClosed)
        }
        (TransferDestination::Open(_), TransferSource::AccountClosed) => {
            Err(TransferOwnerOutcome::SourceAccountClosed)
        }
        (TransferDestination::Open(_), TransferSource::OrganizationClosed) => {
            Err(TransferOwnerOutcome::SourceOrganizationClosed)
        }
        (TransferDestination::Open(owner_id), TransferSource::Open) => Ok(owner_id),
    };
    // From here on the owner as the locked rows name it, not as it was read.
    let owner_id = match admitted {
        Ok(owner_id) => owner_id,
        Err(refusal) => {
            transaction
                .rollback()
                .await
                .context("db: roll back repository transfer across a closed namespace")?;
            return Ok(refusal);
        }
    };
    if let Some(by) = settings.by {
        super::administration_ops::ask_again(&transaction, repo_id, source_org_id, by).await?;
        let stays = match org_id {
            Some(_) => org_id == source_org_id,
            None => source_org_id.is_none() && owner_id == source_owner_id,
        };
        let resident = stays.then_some(repo_id);
        // Into an account nobody but its owner lets anything in, and that is not taken
        // away from them.
        if org_id.is_some() || resident.is_some() {
            super::administration_ops::ask_for_address(
                &transaction,
                crate::ops::repo_redirect_ops::Namespace::of(owner_id, org_id),
                destination_repo_name,
                resident,
                by.user_id(),
            )
            .await?;
        }
    }
    let mut moved = write_repository_owner(
        &transaction,
        repo_id,
        owner_id,
        org_id,
        destination_repo_name,
    )
    .await?;
    if !settings.is_empty() {
        write_settings(&transaction, repo_id, settings).await?;
        moved = RepoEntity::find_by_id(repo_id)
            .one(&transaction)
            .await?
            .context("repo not found after updating its settings")?;
    }
    // The address the repository left leads to it from now on, and the one it
    // took is no longer anyone else's redirect — in the transaction that moves
    // it, so the two can never disagree (card_e83bf21a5e5b).
    crate::ops::repo_redirect_ops::record_move(
        &transaction,
        repo_id,
        crate::ops::repo_redirect_ops::Namespace::of(source_owner_id, source_org_id),
        repo_name,
        crate::ops::repo_redirect_ops::Namespace::of(owner_id, org_id),
        destination_repo_name,
    )
    .await?;

    let registries = package_registry::Entity::find()
        .filter(package_registry::Column::RepoId.eq(repo_id))
        .all(&transaction)
        .await?;
    for registry in registries {
        let packages = package::Entity::find()
            .filter(package::Column::PackageRegistryId.eq(registry.id))
            .all(&transaction)
            .await?;
        for package_model in packages {
            let package_id = package_model.id;
            let mut active: package::ActiveModel = package_model.into();
            active.owner_id = Set(owner_id);
            active.update(&transaction).await?;

            let versions = package_version::Entity::find()
                .filter(package_version::Column::PackageId.eq(package_id))
                .all(&transaction)
                .await?;
            for version in versions {
                let files = package_file::Entity::find()
                    .filter(package_file::Column::VersionId.eq(version.id))
                    .all(&transaction)
                    .await?;
                for file in files {
                    let Some(moved_key) = package_keys.moved(&file.storage_path) else {
                        continue;
                    };
                    let mut active: package_file::ActiveModel = file.into();
                    active.storage_path = Set(moved_key);
                    active.update(&transaction).await?;
                }
            }
        }
    }

    if let Some(oci_repo) = oci_repository::Entity::find()
        .filter(oci_repository::Column::RepoId.eq(repo_id))
        .one(&transaction)
        .await?
    {
        let oci_repo_id = oci_repo.id;
        let mut active: oci_repository::ActiveModel = oci_repo.into();
        active.namespace = Set(format!("{destination_namespace}/{destination_repo_name}"));
        active.owner_id = Set(owner_id);
        active.updated_at = Set(Utc::now());
        active.update(&transaction).await?;

        let blobs = oci_blob::Entity::find()
            .filter(oci_blob::Column::OciRepositoryId.eq(oci_repo_id))
            .all(&transaction)
            .await?;
        for blob in blobs {
            let Some(moved_key) = oci_keys.moved(&blob.storage_path) else {
                continue;
            };
            let mut active: oci_blob::ActiveModel = blob.into();
            active.storage_path = Set(moved_key);
            active.update(&transaction).await?;
        }
    }

    if source_owner_id != owner_id || source_org_id != org_id {
        let mut affected = if let Some(org) = source_org_id {
            super::security_notification_ops::org_owners(&transaction, org).await?
        } else {
            vec![source_owner_id]
        };
        affected.extend(
            crate::entities::repo_collaborator::Entity::find()
                .filter(crate::entities::repo_collaborator::Column::RepoId.eq(repo_id))
                .all(&transaction)
                .await?
                .into_iter()
                .map(|row| row.user_id),
        );
        super::security_notification_ops::repo_event_with_history(
            &transaction,
            repo_id,
            crate::notification::Event::RepositorySecurityChanged,
            "repository_transferred",
            &affected,
            Some(&format!("{source_namespace}/{repo_name}")),
        )
        .await?;
    }
    let of_both = match also {
        Some(also) => Some(also.write(&transaction, &moved).await?),
        None => None,
    };
    super::audit_log_ops::insert_with(&transaction, of_both.as_ref().or(audit)).await?;
    transaction
        .commit()
        .await
        .context("db: commit repository transfer")?;
    Ok(TransferOwnerOutcome::Transferred(moved))
}

#[cfg(test)]
mod forks_count_tests {
    use super::*;

    struct TempDb {
        path: std::path::PathBuf,
    }

    impl TempDb {
        fn new() -> Self {
            Self {
                path: std::env::temp_dir().join(format!(
                    "plombir-git-forks-count-race-{}.db",
                    uuid::Uuid::new_v4().simple()
                )),
            }
        }

        fn url(&self) -> String {
            format!("sqlite://{}?mode=rwc", self.path.display())
        }
    }

    impl Drop for TempDb {
        #[allow(
            clippy::let_underscore_must_use,
            reason = "cleanup must not mask the assertion that failed the test"
        )]
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
            }
        }
    }

    async fn setup() -> (DatabaseConnection, TempDb) {
        let temp = TempDb::new();
        let db = crate::connect_with_pool(&temp.url(), crate::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
            .await
            .expect("connect to throwaway database");
        crate::run_migrations(&db).await.expect("run migrations");
        (db, temp)
    }

    fn repo(owner_id: i64, name: &str, origin_repo_id: Option<i64>) -> RepoActiveModel {
        let now = Utc::now();
        RepoActiveModel {
            id: NotSet,
            owner_id: Set(owner_id),
            name: Set(name.to_string()),
            description: Set(None),
            is_private: Set(false),
            default_branch: Set("main".to_string()),
            fork_id: Set(None),
            stars_count: Set(0),
            forks_count: Set(0),
            org_id: Set(None),
            origin_repo_id: Set(origin_repo_id),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refresh_started_first_can_write_last_without_restoring_its_old_snapshot() {
        let (db, _temp) = setup().await;
        let owner = crate::ops::user_ops::create_user(
            &db,
            "fork-owner",
            "fork-owner@example.invalid",
            "",
            "Fork Owner",
        )
        .await
        .expect("create owner");
        let source = create(&db, repo(owner.id, "source", None))
            .await
            .expect("create source repository");
        create(&db, repo(owner.id, "fork-one", Some(source.id)))
            .await
            .expect("create first fork");

        let (at_statement_tx, at_statement_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let first_db = db.clone();
        let source_id = source.id;
        let first = tokio::spawn(async move {
            update_forks_count_after(&first_db, source_id, async move {
                at_statement_tx
                    .send(())
                    .expect("test still waits for the first refresh");
                release_rx.await.expect("release the first refresh");
            })
            .await
        });

        at_statement_rx
            .await
            .expect("the first refresh reached its statement");
        create(&db, repo(owner.id, "fork-two", Some(source.id)))
            .await
            .expect("create second fork while the first refresh waits");
        update_forks_count(&db, source.id)
            .await
            .expect("the newer refresh writes two");

        release_tx.send(()).expect("the first refresh still waits");
        first
            .await
            .expect("first refresh task did not panic")
            .expect("the first refresh writes last");

        let source = find_by_id(&db, source.id)
            .await
            .expect("read source repository")
            .expect("source repository exists");
        let live_forks = RepoEntity::find()
            .filter(repository::Column::OriginRepoId.eq(Some(source.id)))
            .filter(repository::Column::DeletedAt.is_null())
            .count(&db)
            .await
            .expect("count live forks") as i64;
        assert_eq!(live_forks, 2);
        assert_eq!(
            source.forks_count, live_forks,
            "the refresh that started first also writes last; if it holds COUNT(*) \
             in application memory while waiting, it restores 1 over the newer 2"
        );
    }
}
