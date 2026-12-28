//! What an account set up in a repository or an organization that goes on
//! working without the account: keys, webhooks, mirrors and bots
//! (card_1a06eda8bb7e).

use anyhow::{Context, Result};
use sea_orm::sea_query::{Expr, Query, SelectStatement};
use sea_orm::*;

use crate::entities::{
    deploy_key, mirror, organization_member, push_mirror, repo_collaborator, repository, user,
    webhook,
};

/// Where to look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Repository(i64),
    /// The organization itself and every repository of it.
    Organization(i64),
}

/// What one author configured in a [`Place`].
#[derive(Debug, Default)]
pub struct Configured {
    pub deploy_keys: Vec<deploy_key::Model>,
    pub webhooks: Vec<webhook::Model>,
    pub push_mirrors: Vec<push_mirror::Model>,
    /// Only those that are switched on: an owner who takes a mirror over keeps
    /// its row, and a switched-off one brings nothing in.
    pub pull_mirrors: Vec<mirror::Model>,
}

/// The live repositories of `place`.
fn repositories(place: Place) -> SelectStatement {
    let within = match place {
        Place::Repository(id) => Expr::col(repository::Column::Id).eq(id),
        Place::Organization(id) => Expr::col(repository::Column::OrgId).eq(id),
    };
    Query::select()
        .column(repository::Column::Id)
        .from(repository::Entity)
        .and_where(within)
        .and_where(Expr::col(repository::Column::DeletedAt).is_null())
        .to_owned()
}

fn bots_of(user_id: i64) -> SelectStatement {
    Query::select()
        .column(user::Column::Id)
        .from(user::Entity)
        .and_where(Expr::col(user::Column::BotOwnerId).eq(user_id))
        .to_owned()
}

/// Rows whose `column` names `author` or a bot of theirs; with no author, rows
/// that name nobody.
fn by(column: impl ColumnTrait, author: Option<i64>) -> Condition {
    match author {
        Some(user_id) => Condition::any()
            .add(column.eq(user_id))
            .add(column.in_subquery(bots_of(user_id))),
        None => Condition::all().add(column.is_null()),
    }
}

/// What `author` and their bots configured in `place`, or, with `None`, what is
/// there without anybody's name on it.
pub async fn configured_by(
    db: &impl ConnectionTrait,
    place: Place,
    author: Option<i64>,
) -> Result<Configured> {
    let deploy_keys = deploy_key::Entity::find()
        .filter(deploy_key::Column::RepoId.in_subquery(repositories(place)))
        .filter(by(deploy_key::Column::CreatedById, author))
        .order_by_asc(deploy_key::Column::Id)
        .all(db)
        .await
        .context("db: list the deploy keys somebody left")?;
    let mut scopes = Condition::any().add(
        Condition::all()
            .add(webhook::Column::ScopeKind.eq("repo"))
            .add(webhook::Column::RepoId.in_subquery(repositories(place))),
    );
    if let Place::Organization(org_id) = place {
        scopes = scopes.add(
            Condition::all()
                .add(webhook::Column::ScopeKind.eq("org"))
                .add(webhook::Column::ScopeId.eq(org_id)),
        );
    }
    let webhooks = webhook::Entity::find()
        .filter(scopes)
        .filter(by(webhook::Column::CreatedById, author))
        .order_by_asc(webhook::Column::Id)
        .all(db)
        .await
        .context("db: list the webhooks somebody left")?;
    let push_mirrors = push_mirror::Entity::find()
        .filter(push_mirror::Column::RepoId.in_subquery(repositories(place)))
        .filter(by(push_mirror::Column::CreatedById, author))
        .order_by_asc(push_mirror::Column::Id)
        .all(db)
        .await
        .context("db: list the push mirrors somebody left")?;
    let pull_mirrors = mirror::Entity::find()
        .filter(mirror::Column::RepoId.in_subquery(repositories(place)))
        .filter(mirror::Column::Status.ne(mirror::STATUS_INACTIVE))
        .filter(by(mirror::Column::CreatedById, author))
        .order_by_asc(mirror::Column::Id)
        .all(db)
        .await
        .context("db: list the pull mirrors somebody left")?;
    Ok(Configured {
        deploy_keys,
        webhooks,
        push_mirrors,
        pull_mirrors,
    })
}

/// Everybody who configured something in the repository or has a bot among its
/// collaborators, each with their bots that did so, by account id.
pub async fn authors(
    db: &impl ConnectionTrait,
    repo_id: i64,
) -> Result<std::collections::BTreeMap<i64, Vec<i64>>> {
    fn named_by(column: impl ColumnTrait, repo: impl ColumnTrait, repo_id: i64) -> SelectStatement {
        Query::select()
            .column(column)
            .from(column.entity_name())
            .and_where(repo.eq(repo_id))
            .and_where(column.is_not_null())
            .to_owned()
    }
    let id = user::Column::Id;
    let configured = Condition::any()
        .add(id.in_subquery(named_by(
            deploy_key::Column::CreatedById,
            deploy_key::Column::RepoId,
            repo_id,
        )))
        .add(
            id.in_subquery(
                named_by(
                    webhook::Column::CreatedById,
                    webhook::Column::RepoId,
                    repo_id,
                )
                .and_where(webhook::Column::ScopeKind.eq("repo"))
                .to_owned(),
            ),
        )
        .add(id.in_subquery(named_by(
            push_mirror::Column::CreatedById,
            push_mirror::Column::RepoId,
            repo_id,
        )))
        .add(id.in_subquery(named_by(
            mirror::Column::CreatedById,
            mirror::Column::RepoId,
            repo_id,
        )))
        .add(
            Condition::all()
                .add(user::Column::BotOwnerId.is_not_null())
                .add(id.in_subquery(named_by(
                    repo_collaborator::Column::UserId,
                    repo_collaborator::Column::RepoId,
                    repo_id,
                ))),
        );
    let rows: Vec<(i64, Option<i64>)> = user::Entity::find()
        .select_only()
        .column(user::Column::Id)
        .column(user::Column::BotOwnerId)
        .filter(configured)
        .into_tuple()
        .all(db)
        .await
        .context("db: list who configured a repository")?;
    let mut authors = std::collections::BTreeMap::<i64, Vec<i64>>::new();
    for (account, owner) in rows {
        let bots = authors.entry(owner.unwrap_or(account)).or_default();
        if owner.is_some() {
            bots.push(account);
        }
    }
    Ok(authors)
}

/// The collaborator grants `user_id` holds in `place`.
pub async fn own_grants(
    db: &impl ConnectionTrait,
    place: Place,
    user_id: i64,
) -> Result<Vec<repo_collaborator::Model>> {
    repo_collaborator::Entity::find()
        .filter(repo_collaborator::Column::RepoId.in_subquery(repositories(place)))
        .filter(repo_collaborator::Column::UserId.eq(user_id))
        .order_by_asc(repo_collaborator::Column::Id)
        .all(db)
        .await
        .context("db: list somebody's grants")
}

/// The collaborator grants the bots of `user_id` hold in `place`.
pub async fn bot_grants(
    db: &impl ConnectionTrait,
    place: Place,
    user_id: i64,
) -> Result<Vec<repo_collaborator::Model>> {
    repo_collaborator::Entity::find()
        .filter(repo_collaborator::Column::RepoId.in_subquery(repositories(place)))
        .filter(repo_collaborator::Column::UserId.in_subquery(bots_of(user_id)))
        .order_by_asc(repo_collaborator::Column::Id)
        .all(db)
        .await
        .context("db: list the grants of somebody's bots")
}

/// The memberships the bots of `user_id` hold in the organization.
pub async fn bot_memberships(
    db: &impl ConnectionTrait,
    org_id: i64,
    user_id: i64,
) -> Result<Vec<organization_member::Model>> {
    organization_member::Entity::find()
        .filter(organization_member::Column::OrgId.eq(org_id))
        .filter(organization_member::Column::UserId.in_subquery(bots_of(user_id)))
        .order_by_asc(organization_member::Column::Id)
        .all(db)
        .await
        .context("db: list the memberships of somebody's bots")
}

/// The name of each account in `ids`.
pub async fn usernames(
    db: &impl ConnectionTrait,
    ids: &[i64],
) -> Result<std::collections::HashMap<i64, String>> {
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let rows: Vec<(i64, String)> = user::Entity::find()
        .select_only()
        .column(user::Column::Id)
        .column(user::Column::Username)
        .filter(user::Column::Id.is_in(ids.iter().copied()))
        .into_tuple()
        .all(db)
        .await
        .context("db: name the accounts left behind")?;
    Ok(rows.into_iter().collect())
}

/// The name of each live repository of `place`.
pub async fn repository_names(
    db: &impl ConnectionTrait,
    place: Place,
) -> Result<std::collections::HashMap<i64, String>> {
    let rows: Vec<(i64, String)> = repository::Entity::find()
        .select_only()
        .column(repository::Column::Id)
        .column(repository::Column::Name)
        .filter(repository::Column::Id.in_subquery(repositories(place)))
        .into_tuple()
        .all(db)
        .await
        .context("db: name the repositories something was left in")?;
    Ok(rows.into_iter().collect())
}
