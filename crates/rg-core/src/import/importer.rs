//! In whose name an import writes, and whether it still may.

use anyhow::Result;
use rg_db::ops::{org_ops, repo_ops, user_ops};
use sea_orm::DatabaseConnection;

/// Whoever an import writes for.
#[derive(Clone, Copy, Debug)]
pub struct Importer {
    account_id: i64,
    /// Asked for on the server's own command line, which asks nobody for a
    /// right in the repository.
    by_operator: bool,
    /// The import created the repository, so what admitted it was the right to
    /// create one.
    into_a_new_repository: bool,
}

impl From<i64> for Importer {
    /// The account `account_id`, by its own rights.
    fn from(account_id: i64) -> Self {
        Self {
            account_id,
            by_operator: false,
            into_a_new_repository: false,
        }
    }
}

impl Importer {
    /// The account `account_id`, for the operator of this server.
    pub fn for_operator(account_id: i64) -> Self {
        Self {
            by_operator: true,
            ..Self::from(account_id)
        }
    }

    pub(super) fn into_a_new_repository(self, new: bool) -> Self {
        Self {
            into_a_new_repository: new,
            ..self
        }
    }

    pub(super) fn account_id(self) -> i64 {
        self.account_id
    }

    /// Whose right a write asks for, or `None` for the operator's word.
    pub(super) fn asks_as(self) -> Option<i64> {
        (!self.by_operator).then_some(self.account_id)
    }

    /// Why the import has to stop, if it does: the account was disabled or
    /// deleted since it began, or is a bot whose owner was, or may not write to
    /// `repo_id` any more. An error is a question that was not answered.
    pub(super) async fn refusal(
        self,
        db: &DatabaseConnection,
        repo_id: Option<i64>,
    ) -> Result<Option<anyhow::Error>> {
        let account = user_ops::finalize_standing_credential_owner(db, self.account_id).await?;
        let why = if !account.is_some_and(|account| account.is_usable()) {
            "is no longer active"
        } else if !may_write(self, db, repo_id).await? {
            "may no longer write to its repository"
        } else {
            return Ok(None);
        };
        Ok(Some(crate::error::forbidden(format!(
            "the account that started this import {why}; what was imported before that stays, and \
             nothing was written after it"
        ))))
    }
}

/// Whether the right that admitted the import still stands.
async fn may_write(
    importer: Importer,
    db: &DatabaseConnection,
    repo_id: Option<i64>,
) -> Result<bool> {
    let (false, Some(repo_id)) = (importer.by_operator, repo_id) else {
        return Ok(true);
    };
    // One that is gone is told apart by whoever writes to it.
    let Some(repo) = repo_ops::find_by_id(db, repo_id).await? else {
        return Ok(true);
    };
    if crate::repo::service::can_write_repo(db, &repo, Some(importer.account_id)).await? {
        return Ok(true);
    }
    let (true, Some(org_id)) = (importer.into_a_new_repository, repo.org_id) else {
        return Ok(false);
    };
    let Some(org) = org_ops::get_org(db, org_id).await? else {
        return Ok(false);
    };
    let member = org_ops::find_org_member(db, org_id, importer.account_id).await?;
    Ok(member.is_some_and(|member| crate::org::may_create_repositories(&org, &member.role)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, Database};

    /// An import that makes a repository in an organization is admitted by the
    /// right to do so, which does not bring the right to write to it.
    #[tokio::test]
    async fn an_import_goes_on_for_as_long_as_what_admitted_it_stands() {
        const AT: &str = "'2024-01-01 00:00:00', '2024-01-01 00:00:00'";
        let mut options = sea_orm::ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options).await.unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        for (id, name) in [(1, "owner"), (2, "member"), (3, "stranger")] {
            db.execute_unprepared(&format!(
                "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, \
                 created_at, updated_at) VALUES({id}, '{name}', '{name}@example.invalid', 'x', 0, \
                 1, {AT})"
            ))
            .await
            .unwrap();
        }
        let org = org_ops::create_org(&db, "team", None, None, 1, "public")
            .await
            .unwrap();
        org_ops::add_org_member(&db, org.id, 2, "member")
            .await
            .unwrap();
        db.execute_unprepared(&format!(
            "INSERT INTO repositories(id, owner_id, org_id, name, is_private, default_branch, \
             stars_count, forks_count, created_at, updated_at) VALUES(1, 1, {}, 'widgets', 0, \
             'main', 0, 0, {AT})",
            org.id
        ))
        .await
        .unwrap();
        let members_create = async |may: i32| {
            db.execute_unprepared(&format!(
                "UPDATE organizations SET members_can_create_repos = {may}"
            ))
            .await
            .unwrap();
        };
        let goes_on = async |importer: Importer| {
            let refusal = importer.refusal(&db, Some(1)).await.unwrap();
            refusal.is_none()
        };
        let new = |id: i64| Importer::from(id).into_a_new_repository(true);

        members_create(1).await;
        assert!(goes_on(Importer::from(1)).await, "an owner may write");
        assert!(goes_on(new(2)).await, "the member made the repository");
        assert!(!goes_on(Importer::from(2)).await, "it was there before");
        assert!(!goes_on(new(3)).await, "nobody admitted a stranger");
        assert!(goes_on(Importer::for_operator(3)).await, "nobody asks here");

        members_create(0).await;
        assert!(!goes_on(new(2)).await, "members may not create any more");
        assert!(goes_on(new(1)).await);
    }
}
