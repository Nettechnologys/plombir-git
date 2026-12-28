//! What somebody who loses access to a repository or an organization leaves
//! behind, and taking it back together with the access (card_1a06eda8bb7e,
//! card_ac4c407823df).
//!
//! An administrator can add a deploy key, a webhook, a mirror or a bot of
//! theirs. Each keeps opening the repository, or keeps sending it somewhere,
//! on its own: none of them asks whether the person is still welcome. So a
//! [`Change`] says what there is, and takes it away in the same transaction
//! when it is asked to. Nothing is taken unasked.
//!
//! **What stays.** An item is listed only if the person no longer holds, some
//! other way, what the item gives. Somebody who loses a collaborator grant but
//! administers the repository through a team could add the key again a moment
//! later. That anybody may read a public repository does not count: it is not
//! theirs to pass on.
//!
//! **What is listed and not taken** ([`Left::revocable`]). A bot that belongs to
//! the organization itself has its access from there, and keeps it until it is
//! removed from there. And somebody who leaves takes along no more than they
//! could have deleted before.
//!
//! **What carries no name.** Webhooks and mirrors older than their
//! `created_by_id` column, and the items of deleted accounts, belong to nobody
//! that can be told. They are listed apart and never taken.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rg_db::ops::left_access_ops::{self, Configured};
use rg_db::ops::org_ops::{self, Assumed, ChangeOrgMemberRoleOutcome, RemoveOrgMemberOutcome};
use rg_db::ops::repo_redirect_ops::Namespace;
use rg_db::ops::{
    administration_ops, deploy_key_ops, mirror_ops, push_mirror_ops, repo_collaborator_ops,
    webhook_ops,
};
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
}

/// What takes access away from somebody.
#[derive(Clone, Copy, Debug)]
pub enum Change<'a> {
    /// They are removed, or leave.
    Removed,
    /// Their grant on the repository becomes this permission.
    Permission(&'a str),
    /// Their role in the organization becomes this one.
    Role(&'a str),
    /// They lose their seat in this team of the organization.
    Team(i64),
    /// The team is deleted, and everybody in it loses their seat, bots included.
    TeamDeleted(i64),
}

/// What somebody holds once a [`Change`] is made, as [`rank`]s.
#[derive(Debug, Default)]
struct Held {
    everywhere: u8,
    /// Their own grants, by repository, where the change leaves them.
    grants: HashMap<i64, u8>,
}

impl Held {
    /// `None` for `repo_id` is the organization itself.
    fn covers(&self, repo_id: Option<i64>, access: &str) -> bool {
        let grant = repo_id.and_then(|id| self.grants.get(&id)).copied();
        rank(access) <= self.everywhere.max(grant.unwrap_or_default())
    }
}

/// What `user_id` still holds in `place` after `change`; `None` if it takes
/// nothing from them.
async fn held_after<C: ConnectionTrait>(
    db: &C,
    place: Place<'_>,
    user_id: i64,
    change: Change<'_>,
) -> Result<Option<Held>> {
    let level = |level: Option<&str>| level.map(rank).unwrap_or_default();
    let assumed = match (place, change) {
        // Whoever leaves an organization keeps nothing in it: grants of their
        // own are among what they leave.
        (Place::Organization { .. }, Change::Removed) => return Ok(Some(Held::default())),
        // In one repository the organization may still give them as much.
        (Place::Repository { repo, .. }, Change::Removed) => {
            return Ok(Some(Held {
                everywhere: level(held_without_a_grant(db, repo, user_id).await?),
                ..Default::default()
            }));
        }
        (Place::Repository { repo, .. }, Change::Permission(permission)) => {
            let otherwise = level(held_without_a_grant(db, repo, user_id).await?);
            let grants = left_access_ops::own_grants(db, place.rows(), user_id).await?;
            let before = grants.iter().map(|grant| rank(&grant.permission)).max();
            let after = otherwise.max(rank(permission));
            return Ok(
                (after < otherwise.max(before.unwrap_or_default())).then(|| Held {
                    everywhere: after,
                    ..Default::default()
                }),
            );
        }
        (_, Change::Role(role)) => Assumed {
            role: Some(role),
            ..Default::default()
        },
        (_, Change::Team(team_id) | Change::TeamDeleted(team_id)) => Assumed {
            without_team: Some(team_id),
            ..Default::default()
        },
        (Place::Organization { .. }, Change::Permission(_)) => {
            anyhow::bail!("an organization has roles, not permissions")
        }
    };
    let Place::Organization { id, .. } = place else {
        anyhow::bail!("a repository has neither roles nor teams");
    };
    let before = org_ops::level_through_org(db, id, user_id, Assumed::default()).await?;
    let after = level(org_ops::level_through_org(db, id, user_id, assumed).await?);
    if after >= level(before) {
        return Ok(None);
    }
    let grants = left_access_ops::own_grants(db, place.rows(), user_id).await?;
    Ok(Some(Held {
        everywhere: after,
        grants: grants
            .into_iter()
            .map(|grant| (grant.repo_id, rank(&grant.permission)))
            .collect(),
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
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
    /// Whether the change can take it along. What stays has to be taken away
    /// where it comes from.
    pub revocable: bool,
    /// Whose it is, where a change reaches several people.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left_by: Option<String>,
    #[serde(skip)]
    repo_id: Option<i64>,
}

#[derive(Debug, Default, Serialize)]
pub struct LeftAccess {
    /// What goes on working. Less the items that are not [`Left::revocable`], a
    /// change can take it along.
    pub left: Vec<Left>,
    /// What is there without anybody's name on it. A removal leaves it alone.
    pub unattributed: Vec<Left>,
}

impl LeftAccess {
    /// Whether a bot is listed because it is a member of the organization.
    pub fn names_members(&self) -> bool {
        self.left.iter().any(Left::is_a_member)
    }

    /// Without such bots, for somebody who may not see who the members are.
    pub fn without_members(mut self) -> Self {
        self.left.retain(|item| !item.is_a_member());
        self
    }
}

impl Left {
    fn is_a_member(&self) -> bool {
        self.kind == Kind::Bot && self.repo_id.is_none()
    }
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

/// How what is found in a [`Place`] is named.
struct Naming<'a> {
    namespace: &'a str,
    repositories: HashMap<i64, String>,
}

impl<'a> Naming<'a> {
    async fn of<C: ConnectionTrait>(db: &C, place: Place<'a>) -> Result<Self> {
        let namespace = match place {
            Place::Repository { namespace, .. } => namespace,
            Place::Organization { name, .. } => name,
        };
        Ok(Self {
            namespace,
            repositories: left_access_ops::repository_names(db, place.rows()).await?,
        })
    }

    fn item(&self, kind: Kind, id: i64, repo_id: Option<i64>, name: String, access: &str) -> Left {
        Left {
            kind,
            id,
            repository: repo_id.map(|repo_id| {
                let name = self.repositories.get(&repo_id).map(String::as_str);
                format!("{}/{}", self.namespace, name.unwrap_or_default())
            }),
            name,
            access: access.to_string(),
            revocable: true,
            left_by: None,
            repo_id,
        }
    }

    fn configured(&self, rows: Configured) -> Vec<Left> {
        let mut items = Vec::new();
        for key in rows.deploy_keys {
            let access = if key.read_only { "read" } else { "write" };
            let repo_id = Some(key.repo_id);
            items.push(self.item(Kind::DeployKey, key.id, repo_id, key.title, access));
        }
        for hook in rows.webhooks {
            let repo_id = (hook.scope_kind == "repo").then_some(hook.repo_id);
            let name = origin_of(&hook.url);
            items.push(self.item(Kind::Webhook, hook.id, repo_id, name, "read"));
        }
        for mirror in rows.push_mirrors {
            let repo_id = Some(mirror.repo_id);
            let name = origin_of(&mirror.url);
            items.push(self.item(Kind::PushMirror, mirror.id, repo_id, name, "read"));
        }
        for mirror in rows.pull_mirrors {
            let repo_id = Some(mirror.repo_id);
            let name = origin_of(&mirror.url);
            items.push(self.item(Kind::PullMirror, mirror.id, repo_id, name, "write"));
        }
        items
    }
}

/// What `user_id` leaves in `place` with `change`, and nothing if it takes
/// nothing from them.
///
/// Of a removal the answer is the same before and after it. Any other change is
/// asked about before it is made.
pub async fn find<C: ConnectionTrait>(
    db: &C,
    place: Place<'_>,
    user_id: i64,
    change: Change<'_>,
) -> Result<LeftAccess> {
    let Some(held) = held_after(db, place, user_id, change).await? else {
        return Ok(LeftAccess::default());
    };
    let naming = Naming::of(db, place).await?;
    let item = |kind, id, repo_id, name, access: &str| naming.item(kind, id, repo_id, name, access);
    let configured = |rows| naming.configured(rows);

    let mut left =
        configured(left_access_ops::configured_by(db, place.rows(), Some(user_id)).await?);
    let unattributed = configured(left_access_ops::configured_by(db, place.rows(), None).await?);

    let bot_grants = left_access_ops::bot_grants(db, place.rows(), user_id).await?;
    let org_id = match place {
        Place::Repository { repo, .. } => repo.org_id,
        Place::Organization { id, .. } => Some(id),
    };
    let bot_memberships = match org_id {
        Some(id) => left_access_ops::bot_memberships(db, id, user_id).await?,
        None => Vec::new(),
    };
    // A bot has a seat of its own, which goes only with the whole team.
    let of_a_bot = Assumed {
        without_team: match change {
            Change::TeamDeleted(team_id) => Some(team_id),
            _ => None,
        },
        ..Default::default()
    };
    let leaves_org = matches!(
        (place, change),
        (Place::Organization { .. }, Change::Removed)
    );
    let own_grants = if leaves_org {
        left_access_ops::own_grants(db, place.rows(), user_id).await?
    } else {
        Vec::new()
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
        // Who leaves takes their bots along. Otherwise the bot is a member in
        // its own right, with what its own role and teams give it.
        if leaves_org {
            left.push(item(Kind::Bot, member.user_id, None, name, &member.role));
        } else if let Some(access) =
            org_ops::level_through_org(db, member.org_id, member.user_id, of_a_bot).await?
        {
            left.push(Left {
                revocable: false,
                ..item(Kind::Bot, member.user_id, None, name, access)
            });
        }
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

    left.retain(|item| !held.covers(item.repo_id, &item.access));
    Ok(LeftAccess { left, unattributed })
}

/// Take away what is revocable of `items`, and return what was still there.
async fn revoke(
    txn: &DatabaseTransaction,
    place: Place<'_>,
    items: Vec<Left>,
) -> Result<Vec<Left>> {
    let mut revoked = Vec::with_capacity(items.len());
    for item in items.into_iter().filter(|item| item.revocable) {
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

/// Remove `user_id` from the collaborators of `repo` for `by`, an administrator of
/// it, and take away what they left there, all of it or nothing. Returns what was taken.
///
/// Somebody whose grant is gone already is not an error as long as something of
/// theirs is still there.
pub async fn remove_collaborator(
    db: &DatabaseConnection,
    by: i64,
    namespace: &str,
    repo: &rg_db::entities::repository::Model,
    user_id: i64,
) -> Result<Vec<Left>> {
    let place = Place::Repository { namespace, repo };
    let revoked = rg_db::contention::retry_transaction("remove a collaborator", || async {
        let txn = administration_ops::begin_in_repository(db, repo.id, Some(by)).await?;
        let removed = repo_collaborator_ops::delete_in(&txn, repo.id, user_id).await?;
        let left = find(&txn, place, user_id, Change::Removed).await?.left;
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

/// Change the grant `collaborator_id` of `repo` to `permission` and take away
/// what the person had set up beyond it.
pub async fn lower_permission(
    db: &DatabaseConnection,
    by: i64,
    namespace: &str,
    repo: &rg_db::entities::repository::Model,
    collaborator_id: i64,
    permission: &str,
) -> Result<(rg_db::entities::repo_collaborator::Model, Vec<Left>)> {
    crate::collaborator::service::check_permission(permission)?;
    let place = Place::Repository { namespace, repo };
    let gone = || crate::error::not_found("collaborator");
    let user_id = repo_collaborator_ops::find_by_id(db, collaborator_id)
        .await?
        .filter(|grant| grant.repo_id == repo.id)
        .ok_or_else(gone)?
        .user_id;
    let changed = rg_db::contention::retry_transaction("lower a collaborator", || async {
        let txn = administration_ops::begin_in_repository(db, repo.id, Some(by)).await?;
        administration_ops::lock_grant(&txn, repo.id, user_id).await?;
        let left = find(&txn, place, user_id, Change::Permission(permission))
            .await?
            .left;
        let updated = repo_collaborator_ops::update_permission_in(
            &txn,
            collaborator_id,
            permission.to_string(),
        )
        .await?;
        let Some(updated) = updated else {
            txn.rollback().await?;
            return Err(gone());
        };
        let revoked = revoke(&txn, place, left).await?;
        txn.commit().await?;
        Ok((updated.collaborator, revoked))
    })
    .await?;
    crate::repo::service::invalidate_perm_cache_repo(db, repo.id);
    Ok(changed)
}

fn whole(org: &rg_db::entities::organization::Model) -> Place<'_> {
    Place::Organization {
        id: org.id,
        name: &org.name,
    }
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
    let place = whole(org);
    let revoked = rg_db::contention::retry_transaction("remove an org member", || async {
        let txn = db.begin().await?;
        org_ops::lock_org(&txn, org.id).await?;
        // What they may take along is decided on the rights they are giving up.
        let left = if by == user_id {
            leaving(&txn, org, user_id).await?.left
        } else {
            find(&txn, place, user_id, Change::Removed).await?.left
        };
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

/// What `user_id` leaves in `org` by leaving it themselves.
///
/// Theirs to take along are their own grants and bots, and of the rest what they
/// administer until then: an organization that lowered somebody's role and kept
/// their deploy key does not lose the key to them.
pub async fn leaving<C: ConnectionTrait>(
    db: &C,
    org: &rg_db::entities::organization::Model,
    user_id: i64,
) -> Result<LeftAccess> {
    let place = whole(org);
    let mut found = find(db, place, user_id, Change::Removed).await?;
    let runs_org = org_ops::find_org_member(db, org.id, user_id)
        .await?
        .is_some_and(|member| matches!(member.role.as_str(), "owner" | "admin"));
    if runs_org {
        return Ok(found);
    }
    // What is without a name is for administrators to look at.
    found.unattributed.clear();
    let everywhere =
        org_ops::level_through_org(db, org.id, user_id, Assumed::default()).await? == Some("admin");
    let administered: HashSet<i64> = left_access_ops::own_grants(db, place.rows(), user_id)
        .await?
        .into_iter()
        .filter(|grant| grant.permission == "admin")
        .map(|grant| grant.repo_id)
        .collect();
    for item in &mut found.left {
        item.revocable = match (item.kind, item.repo_id) {
            (Kind::Bot | Kind::Collaborator, _) => true,
            (_, Some(repo_id)) => everywhere || administered.contains(&repo_id),
            (_, None) => false,
        };
    }
    Ok(found)
}

/// Give `user_id` the role `to` instead of `from` in `org` and take away what
/// they had set up beyond it. `by` is who asks, as in
/// [`crate::org::change_org_member_role`].
pub async fn change_org_member_role(
    db: &DatabaseConnection,
    org: &rg_db::entities::organization::Model,
    user_id: i64,
    from: &str,
    to: &str,
    by: i64,
) -> Result<(rg_db::entities::organization_member::Model, Vec<Left>)> {
    crate::org::check_new_role(db, user_id, to).await?;
    let place = whole(org);
    let changed = rg_db::contention::retry_transaction("lower an org role", || async {
        let txn = db.begin().await?;
        org_ops::lock_org(&txn, org.id).await?;
        let left = find(&txn, place, user_id, Change::Role(to)).await?.left;
        let outcome =
            org_ops::change_org_member_role_in(&txn, org.id, user_id, from, to, by).await?;
        let ChangeOrgMemberRoleOutcome::Changed(member) = outcome else {
            txn.rollback().await?;
            return Err(crate::org::role_change_refusal(outcome));
        };
        let revoked = revoke(&txn, place, left).await?;
        txn.commit().await?;
        Ok((member, revoked))
    })
    .await?;
    crate::repo::service::invalidate_perm_cache_all(db);
    Ok(changed)
}

/// Take `user_id` out of `team` of `org`, and away what they had set up with
/// what the team gave them. `by` is who asks, as in
/// [`crate::org::remove_team_member`].
pub async fn remove_team_member(
    db: &DatabaseConnection,
    by: i64,
    org: &rg_db::entities::organization::Model,
    team: &rg_db::entities::team::Model,
    user_id: i64,
) -> Result<Vec<Left>> {
    let place = whole(org);
    let revoked = rg_db::contention::retry_transaction("remove a team member", || async {
        let txn = org_ops::begin_in(db, org.id, Some(by), false)
            .await
            .map_err(crate::org::role_refusal)?;
        let left = find(&txn, place, user_id, Change::Team(team.id))
            .await?
            .left;
        if !org_ops::remove_team_member_in(&txn, team, user_id).await? {
            txn.rollback().await?;
            return Err(crate::error::not_found("team member"));
        }
        let revoked = revoke(&txn, place, left).await?;
        txn.commit().await?;
        Ok(revoked)
    })
    .await?;
    crate::repo::service::invalidate_perm_cache_all(db);
    Ok(revoked)
}

/// What the members of `team` leave when it is deleted, each item with the name
/// of whose it is.
pub async fn without_team<C: ConnectionTrait>(
    db: &C,
    org: &rg_db::entities::organization::Model,
    team_id: i64,
) -> Result<LeftAccess> {
    let members: Vec<i64> = org_ops::list_team_members(db, team_id)
        .await?
        .into_iter()
        .map(|member| member.user_id)
        .collect();
    let names = left_access_ops::usernames(db, &members).await?;
    let mut all = LeftAccess::default();
    // A bot can sit in the team beside its owner, and what it set up is both's.
    let mut seen = HashSet::new();
    for user_id in members {
        let found = find(db, whole(org), user_id, Change::TeamDeleted(team_id)).await?;
        for mut item in found.left {
            if seen.insert((item.kind, item.id, item.repo_id)) {
                item.left_by = names.get(&user_id).cloned();
                all.left.push(item);
            }
        }
        if all.unattributed.is_empty() {
            all.unattributed = found.unattributed;
        }
    }
    Ok(all)
}

/// Delete `team` of `org` for `by`, as [`crate::org::delete_team`] does, and what its
/// members had set up with what it gave them.
pub async fn delete_team(
    db: &DatabaseConnection,
    by: i64,
    org: &rg_db::entities::organization::Model,
    team_id: i64,
) -> Result<Vec<Left>> {
    let revoked = rg_db::contention::retry_transaction("delete a team", || async {
        let txn = org_ops::begin_in(db, org.id, Some(by), false)
            .await
            .map_err(crate::org::role_refusal)?;
        let left = without_team(&txn, org, team_id).await?.left;
        if !org_ops::delete_team_in(&txn, team_id).await? {
            txn.rollback().await?;
            return Err(crate::error::not_found("team"));
        }
        let revoked = revoke(&txn, whole(org), left).await?;
        txn.commit().await?;
        Ok(revoked)
    })
    .await?;
    crate::repo::service::invalidate_perm_cache_all(db);
    Ok(revoked)
}

/// What goes on working in `repo` for those who have less access to it once it is
/// where the row `moved` says, each item with the name of whose it is.
///
/// Rights through an organization or its teams, and an account's own over what is in
/// its namespace, end with the move. Grants on the repository itself move along: a
/// person's own keeps what it covers, and a bot's is listed if its owner has lost
/// theirs. What somebody had left there before is not listed again.
pub async fn by_transfer<C: ConnectionTrait>(
    db: &C,
    namespace: &str,
    repo: &rg_db::entities::repository::Model,
    moved: &rg_db::entities::repository::Model,
) -> Result<LeftAccess> {
    if Namespace::of(repo.owner_id, repo.org_id) == Namespace::of(moved.owner_id, moved.org_id) {
        return Ok(LeftAccess::default());
    }
    let place = Place::Repository { namespace, repo };
    let naming = Naming::of(db, place).await?;
    let nobodys = left_access_ops::configured_by(db, place.rows(), None).await?;
    let mut all = LeftAccess {
        left: Vec::new(),
        unattributed: naming.configured(nobodys),
    };
    let authors = left_access_ops::authors(db, repo.id).await?;
    let accounts: Vec<i64> = authors
        .iter()
        .flat_map(|(person, bots)| std::iter::once(person).chain(bots))
        .copied()
        .collect();
    let names = left_access_ops::usernames(db, &accounts).await?;
    for (person, bots) in authors {
        // Somebody whose own right goes on may keep what their bot set up.
        let (mut loses, held) = held_across(db, repo, moved, person).await?;
        for bot in bots {
            loses |= held_across(db, repo, moved, bot).await?.0;
        }
        if !loses {
            continue;
        }
        let rows = left_access_ops::configured_by(db, place.rows(), Some(person)).await?;
        let mut items = naming.configured(rows);
        for grant in left_access_ops::bot_grants(db, place.rows(), person).await? {
            let (bot, repo_id) = (grant.user_id, Some(grant.repo_id));
            let name = names
                .get(&bot)
                .cloned()
                .unwrap_or_else(|| format!("#{bot}"));
            items.push(naming.item(Kind::Bot, bot, repo_id, name, &grant.permission));
        }
        items.retain(|item| rank(&item.access) > held);
        for item in &mut items {
            item.left_by = names.get(&person).cloned();
        }
        all.left.append(&mut items);
    }
    Ok(all)
}

/// Whether `user_id` has less access to `repo` once it is `moved`, and the [`rank`] of
/// what they have then.
async fn held_across<C: ConnectionTrait>(
    db: &C,
    repo: &rg_db::entities::repository::Model,
    moved: &rg_db::entities::repository::Model,
    user_id: i64,
) -> Result<(bool, u8)> {
    let level = |level: Option<&str>| level.map(rank).unwrap_or_default();
    let place = left_access_ops::Place::Repository(repo.id);
    let grants = left_access_ops::own_grants(db, place, user_id).await?;
    let granted = grants.iter().map(|grant| rank(&grant.permission)).max();
    let granted = granted.unwrap_or_default();
    let before = granted.max(level(held_without_a_grant(db, repo, user_id).await?));
    let after = granted.max(level(held_without_a_grant(db, moved, user_id).await?));
    Ok((after < before, after))
}

/// Takes what [`by_transfer`] finds in the transaction of the transfer.
pub(crate) struct TakenByTransfer<'a> {
    /// Where the repository goes.
    pub namespace: &'a str,
    /// Its row as it was.
    pub repo: &'a rg_db::entities::repository::Model,
    pub audit: &'a crate::audit::AuditEvent,
    pub taken: &'a std::sync::Mutex<Vec<Left>>,
}

impl rg_db::ops::repo_ops::WithTransfer for TakenByTransfer<'_> {
    fn write<'a>(
        &'a self,
        transaction: &'a DatabaseTransaction,
        moved: &'a rg_db::entities::repository::Model,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<rg_db::ops::audit_log_ops::AuditEntry>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let place = Place::Repository {
                namespace: self.namespace,
                repo: self.repo,
            };
            let found = by_transfer(transaction, self.namespace, self.repo, moved).await?;
            let revoked = revoke(transaction, place, found.left).await?;
            let line = self
                .audit
                .with_details([("revoked", serde_json::json!(revoked))])
                .entry();
            *self.taken.lock().unwrap_or_else(|held| held.into_inner()) = revoked;
            Ok(line)
        })
    }
}

/// `people` and the bots that `revoked` names: whoever a change took access away
/// from.
pub fn who_lost_access(
    people: impl IntoIterator<Item = i64>,
    revoked: Option<&[Left]>,
) -> Vec<i64> {
    let bots = revoked
        .unwrap_or_default()
        .iter()
        .filter(|item| item.kind == Kind::Bot)
        .map(|item| item.id);
    let mut people: Vec<i64> = people.into_iter().chain(bots).collect();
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

/// [`end_runs`] for a transfer of `repo_id`: of everybody whose access was that of the
/// namespace it has left.
pub async fn end_runs_left_behind(
    db: &impl crate::db::DbPools,
    repo_id: i64,
    by: i64,
) -> RunsEnded {
    match crate::agent::run::end_runs_left_behind(db, repo_id, Some(by)).await {
        Ok(()) => RunsEnded::Now,
        Err(error) => {
            tracing::error!(
                repo_id,
                error = %format!("{error:#}"),
                "the agent runs a transfer took the access of could not be stopped; recovery \
                 will retry"
            );
            RunsEnded::WithinAMinute
        }
    }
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
