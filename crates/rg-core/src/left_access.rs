//! What somebody who is removed from a repository or an organization leaves
//! behind, and taking it back together with the removal (card_1a06eda8bb7e).
//!
//! An administrator can add a deploy key, a webhook, a mirror or a bot of
//! theirs. Each keeps opening the repository, or keeps sending it somewhere,
//! on its own: none of them asks whether the person is still welcome. So a
//! removal says what there is, and takes it away in the same transaction when
//! it is asked to.
//!
//! **What stays.** An item is taken only if the person no longer holds, some
//! other way, what the item gives. Somebody who loses a collaborator grant but
//! administers the repository through a team could add the key again a moment
//! later. That anybody may read a public repository does not count: it is not
//! theirs to pass on.
//!
//! **What carries no name.** Webhooks and mirrors older than their
//! `created_by_id` column, and the items of deleted accounts, belong to nobody
//! that can be told. They are listed apart and never taken.

use anyhow::Result;
use rg_db::ops::left_access_ops::{self, Configured};
use rg_db::ops::org_ops::{self, RemoveOrgMemberOutcome};
use rg_db::ops::{deploy_key_ops, mirror_ops, push_mirror_ops, repo_collaborator_ops, webhook_ops};
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, TransactionTrait};
use serde::Serialize;

use crate::repo::service::held_without_a_grant;

/// Where somebody is removed from.
#[derive(Clone, Copy)]
pub enum Place<'a> {
    Repository {
        /// The `<owner>` half of the repository's `<owner>/<name>`.
        namespace: &'a str,
        repo: &'a rg_db::entities::repository::Model,
    },
    /// An organization with all of its repositories.
    Organization { id: i64, name: &'a str },
}

impl Place<'_> {
    fn rows(&self) -> left_access_ops::Place {
        match self {
            Self::Repository { repo, .. } => left_access_ops::Place::Repository(repo.id),
            Self::Organization { id, .. } => left_access_ops::Place::Organization(*id),
        }
    }

    fn namespace(&self) -> &str {
        match self {
            Self::Repository { namespace, .. } => namespace,
            Self::Organization { name, .. } => name,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    DeployKey,
    Webhook,
    PushMirror,
    PullMirror,
    /// A bot of theirs: its grant on a repository, or, with no `repository`,
    /// its membership of the organization.
    Bot,
    /// Their own grant on a repository of the organization they leave.
    Collaborator,
}

/// One thing that goes on working.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Left {
    pub kind: Kind,
    /// The row's id; the account's for a bot and a collaborator.
    pub id: i64,
    /// `owner/name`; `None` for what belongs to the organization itself.
    pub repository: Option<String>,
    /// The title of a key, the account of a bot. Of a webhook's or mirror's
    /// address only the origin: the rest can be a secret.
    pub name: String,
    /// What it gives: `read`, `write` or `admin`, or a role in the organization.
    pub access: String,
    #[serde(skip)]
    repo_id: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct LeftAccess {
    /// What a removal can take along.
    pub left: Vec<Left>,
    /// What is there without anybody's name on it. A removal leaves it alone.
    pub unattributed: Vec<Left>,
}

/// Scheme, host and port of `url`. A webhook's path is often its secret.
fn origin_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .filter(|url| url.has_host())
        .map(|url| {
            let port = url.port().map(|port| format!(":{port}"));
            format!(
                "{}://{}{}",
                url.scheme(),
                url.host_str().unwrap_or_default(),
                port.unwrap_or_default()
            )
        })
        .unwrap_or_else(|| "unreadable address".to_string())
}

fn rank(access: &str) -> u8 {
    match access {
        "read" => 1,
        "write" => 2,
        _ => 3,
    }
}

/// What `user_id` would leave, or has left, in `place`.
///
/// The answer is the same before the removal and after it.
pub async fn find<C: ConnectionTrait>(
    db: &C,
    place: Place<'_>,
    user_id: i64,
) -> Result<LeftAccess> {
    let names = left_access_ops::repository_names(db, place.rows()).await?;
    let item = |kind, id, repo_id: Option<i64>, name: String, access: &str| Left {
        kind,
        id,
        repository: repo_id.map(|repo_id| {
            let name = names.get(&repo_id).map(String::as_str).unwrap_or_default();
            format!("{}/{name}", place.namespace())
        }),
        name,
        access: access.to_string(),
        repo_id,
    };
    let configured = |rows: Configured| {
        let mut items = Vec::new();
        for key in rows.deploy_keys {
            let access = if key.read_only { "read" } else { "write" };
            items.push(item(
                Kind::DeployKey,
                key.id,
                Some(key.repo_id),
                key.title,
                access,
            ));
        }
        for hook in rows.webhooks {
            let repo_id = (hook.scope_kind == "repo").then_some(hook.repo_id);
            let name = origin_of(&hook.url);
            items.push(item(Kind::Webhook, hook.id, repo_id, name, "read"));
        }
        for mirror in rows.push_mirrors {
            let name = origin_of(&mirror.url);
            items.push(item(
                Kind::PushMirror,
                mirror.id,
                Some(mirror.repo_id),
                name,
                "read",
            ));
        }
        for mirror in rows.pull_mirrors {
            let name = origin_of(&mirror.url);
            items.push(item(
                Kind::PullMirror,
                mirror.id,
                Some(mirror.repo_id),
                name,
                "write",
            ));
        }
        items
    };

    let mut left =
        configured(left_access_ops::configured_by(db, place.rows(), Some(user_id)).await?);
    let unattributed = configured(left_access_ops::configured_by(db, place.rows(), None).await?);

    let bot_grants = left_access_ops::bot_grants(db, place.rows(), user_id).await?;
    let (bot_memberships, own_grants) = match place {
        Place::Repository { .. } => (Vec::new(), Vec::new()),
        Place::Organization { id, .. } => (
            left_access_ops::bot_memberships(db, id, user_id).await?,
            left_access_ops::own_grants(db, place.rows(), user_id).await?,
        ),
    };
    let accounts: Vec<i64> = bot_grants
        .iter()
        .chain(&own_grants)
        .map(|grant| grant.user_id)
        .chain(bot_memberships.iter().map(|member| member.user_id))
        .collect();
    let accounts = left_access_ops::usernames(db, &accounts).await?;
    let account = |id: i64| {
        accounts
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("#{id}"))
    };
    for member in bot_memberships {
        let name = account(member.user_id);
        left.push(item(Kind::Bot, member.user_id, None, name, &member.role));
    }
    for (kind, grants) in [(Kind::Bot, bot_grants), (Kind::Collaborator, own_grants)] {
        for grant in grants {
            left.push(item(
                kind,
                grant.user_id,
                Some(grant.repo_id),
                account(grant.user_id),
                &grant.permission,
            ));
        }
    }

    // Whoever leaves an organization keeps nothing in it. In one repository the
    // organization may still give them as much.
    if let Place::Repository { repo, .. } = place {
        let held = held_without_a_grant(db, repo, user_id).await?.map(rank);
        left.retain(|item| held.is_none_or(|held| rank(&item.access) > held));
    }
    Ok(LeftAccess { left, unattributed })
}

/// Take `items` away, and return those that were still there.
async fn revoke(
    txn: &DatabaseTransaction,
    place: Place<'_>,
    items: Vec<Left>,
) -> Result<Vec<Left>> {
    let mut revoked = Vec::with_capacity(items.len());
    for item in items {
        let done = match (item.kind, item.repo_id) {
            (Kind::DeployKey, _) => deploy_key_ops::delete_in(txn, item.id).await?,
            (Kind::Webhook, _) => webhook_ops::delete_in(txn, item.id).await?,
            (Kind::PushMirror, Some(repo_id)) => {
                push_mirror_ops::delete_in(txn, repo_id, item.id).await?
            }
            // Off, not deleted: the row says that this repository is a copy,
            // and whoever takes it over decides what becomes of it.
            (Kind::PullMirror, Some(repo_id)) => {
                mirror_ops::switch_off_in(txn, repo_id, item.id).await?
            }
            (Kind::Bot | Kind::Collaborator, Some(repo_id)) => {
                repo_collaborator_ops::delete_in(txn, repo_id, item.id).await?
            }
            (Kind::Bot | Kind::Collaborator, None) => match place {
                Place::Organization { id, .. } => {
                    // Goes with its owner, whose removal was allowed: no second
                    // question about who asks.
                    match org_ops::remove_org_member_in(txn, id, item.id, item.id).await? {
                        RemoveOrgMemberOutcome::Removed => true,
                        RemoveOrgMemberOutcome::NotMember => false,
                        RemoveOrgMemberOutcome::LastOwner => {
                            return Err(crate::org::last_owner_refusal())
                        }
                        RemoveOrgMemberOutcome::NotAllowed(needed) => {
                            return Err(crate::org::role_needed_refusal(needed))
                        }
                    }
                }
                Place::Repository { .. } => false,
            },
            (Kind::PushMirror | Kind::PullMirror, None) => false,
        };
        if done {
            revoked.push(item);
        }
    }
    Ok(revoked)
}

/// Remove `user_id` from the collaborators of `repo` and take away what they
/// left there, all of it or nothing. Returns what was taken.
///
/// Somebody whose grant is gone already is not an error as long as something of
/// theirs is still there.
pub async fn remove_collaborator(
    db: &DatabaseConnection,
    namespace: &str,
    repo: &rg_db::entities::repository::Model,
    user_id: i64,
) -> Result<Vec<Left>> {
    let place = Place::Repository { namespace, repo };
    let revoked = rg_db::contention::retry_transaction("remove a collaborator", || async {
        let txn = db.begin().await?;
        // The write comes first: SQLite refuses a transaction that read
        // before another connection wrote.
        let removed = repo_collaborator_ops::delete_in(&txn, repo.id, user_id).await?;
        let left = find(&txn, place, user_id).await?.left;
        let revoked = revoke(&txn, place, left).await?;
        if !removed && revoked.is_empty() {
            txn.rollback().await?;
            return Err(crate::error::not_found("collaborator"));
        }
        txn.commit().await?;
        Ok(revoked)
    })
    .await?;
    crate::repo::service::invalidate_perm_cache_repo(db, repo.id);
    Ok(revoked)
}

/// [`remove_collaborator`] for a whole organization: the membership, every
/// team, and what the person left in the organization and its repositories.
/// `by` is who asks, as in [`crate::org::remove_org_member`].
pub async fn remove_org_member(
    db: &DatabaseConnection,
    org: &rg_db::entities::organization::Model,
    user_id: i64,
    by: i64,
) -> Result<Vec<Left>> {
    let place = Place::Organization {
        id: org.id,
        name: &org.name,
    };
    let revoked = rg_db::contention::retry_transaction("remove an org member", || async {
        let txn = db.begin().await?;
        let outcome = org_ops::remove_org_member_in(&txn, org.id, user_id, by).await?;
        let refusal = match outcome {
            RemoveOrgMemberOutcome::LastOwner => Some(crate::org::last_owner_refusal()),
            RemoveOrgMemberOutcome::NotAllowed(needed) => {
                Some(crate::org::role_needed_refusal(needed))
            }
            RemoveOrgMemberOutcome::Removed | RemoveOrgMemberOutcome::NotMember => None,
        };
        if let Some(refusal) = refusal {
            txn.rollback().await?;
            return Err(refusal);
        }
        let left = find(&txn, place, user_id).await?.left;
        let revoked = revoke(&txn, place, left).await?;
        if outcome == RemoveOrgMemberOutcome::NotMember && revoked.is_empty() {
            txn.rollback().await?;
            return Err(crate::error::not_found("organization member"));
        }
        txn.commit().await?;
        Ok(revoked)
    })
    .await?;
    crate::repo::service::invalidate_perm_cache_all(db);
    Ok(revoked)
}

/// `user_id` and the bots that `revoked` names: whoever a removal took access
/// away from.
pub fn who_lost_access(user_id: i64, revoked: Option<&[Left]>) -> Vec<i64> {
    let bots = revoked
        .unwrap_or_default()
        .iter()
        .filter(|item| item.kind == Kind::Bot)
        .map(|item| item.id);
    let mut people: Vec<i64> = std::iter::once(user_id).chain(bots).collect();
    people.sort_unstable();
    people.dedup();
    people
}

/// Whether the agent runs that something was withdrawn from have ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use = "the answer to the request has to say when a run is still going"]
pub enum RunsEnded {
    Now,
    /// One could not be stopped. [`crate::agent::run::recover`] stops it within
    /// a minute; until then its agent works and its token opens the repository.
    WithinAMinute,
}

/// Stop the agent runs that rest on access `people` no longer have. For whoever
/// took it away, `by`, after the commit.
///
/// The access is gone by then, so a failure does not refuse the request: it is
/// logged and told, and recovery asks the same question within a minute.
pub async fn end_runs(db: &impl crate::db::DbPools, people: &[i64], by: i64) -> RunsEnded {
    let mut ended = RunsEnded::Now;
    for &user_id in people {
        if let Err(error) = crate::agent::run::end_runs_without_access(db, user_id, Some(by)).await
        {
            tracing::error!(
                user_id,
                error = %format!("{error:#}"),
                "the agent runs of somebody who lost access could not be stopped; recovery will \
                 retry"
            );
            ended = RunsEnded::WithinAMinute;
        }
    }
    ended
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_named_by_its_origin_alone() {
        for (url, shown) in [
            (
                "https://hooks.example.com/T0/secret",
                "https://hooks.example.com",
            ),
            (
                "http://user:pass@10.0.0.7:8080/x?token=1",
                "http://10.0.0.7:8080",
            ),
            ("ssh://git@example.com:2222/a.git", "ssh://example.com:2222"),
            ("git@example.com:a/b.git", "unreadable address"),
        ] {
            assert_eq!(origin_of(url), shown);
        }
    }
}
