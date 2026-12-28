//! Reading the git directory of a repository that may be renamed meanwhile.
//!
//! A directory is found by the name of its repository, and the name can pass to another
//! one while a request is served. No lock keeps it: a repository that is always being
//! cloned could never be renamed. Instead the directory is opened, and then the row is
//! asked whether it still has the name. It loses that before another repository can
//! have it, so a row that is still what it was says whose directory has been opened. The
//! rest is read from what is open, whatever is called so by then.
//!
//! Not seen is a name that went and came back between the two.

use std::path::Path;

use anyhow::Result;
use rg_db::entities::repository;
use sea_orm::DatabaseConnection;

use crate::platform::held_directory::HeldDirectory;

fn unusable(directory: &Path, error: &std::io::Error) -> anyhow::Error {
    let hint = crate::platform::fs::REPO_ROOT_HINT;
    crate::platform::fs::path_error("repository directory", directory, error, hint)
}

/// Open the `directory` of the repository a request was let in to, whose row was `found`
/// then. There is none, as at any address without a repository, once it has another name.
pub async fn hold_directory(
    db: &DatabaseConnection,
    directory: &Path,
    found: &repository::Model,
) -> Result<HeldDirectory> {
    let held = HeldDirectory::open(directory);
    if !rg_db::ops::repo_ops::is_where_it_was(db, found).await? {
        return Err(crate::error::not_found("repository"));
    }
    held.map_err(|error| unusable(directory, &error))
}

/// Open the directory of repository `repo_id`, for whoever knows it by its id. A new
/// name is followed.
pub async fn hold_directory_of(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_id: i64,
) -> Result<HeldDirectory> {
    let address = || super::service::current_address(db, repo_id);
    let mut now = address().await?;
    loop {
        let Some((owner, name)) = &now else {
            return Err(crate::error::not_found("repository"));
        };
        let directory = repo_root.join(owner).join(format!("{name}.git"));
        let held = HeldDirectory::open(&directory);
        let then = address().await?;
        if then == now {
            return held.map_err(|error| unusable(&directory, &error));
        }
        now = then;
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use sea_orm::{ActiveModelTrait as _, Set};

    async fn call(db: &DatabaseConnection, repo: &repository::Model, name: &str) {
        let mut renamed: repository::ActiveModel = repo.clone().into();
        renamed.name = Set(name.to_string());
        renamed.update(db).await.unwrap();
    }

    #[tokio::test]
    async fn a_name_that_has_passed_to_another_repository_leads_nowhere() {
        let db = crate::test_support::migrated_memory_database().await;
        let user = rg_db::ops::user_ops::create_user(&db, "alice", "alice@example.com", "x", "");
        let user = user.await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(format!("alice/{name}.git"));
        let now = chrono::Utc::now();
        let mut repos = Vec::new();
        for name in ["app", "other"] {
            std::fs::create_dir_all(at(name)).unwrap();
            std::fs::write(at(name).join("whose"), name).unwrap();
            let repo = repository::ActiveModel {
                owner_id: Set(user.id),
                name: Set(name.to_string()),
                is_private: Set(true),
                default_branch: Set("main".to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            };
            repos.push(rg_db::ops::repo_ops::create(&db, repo).await.unwrap());
        }
        let whose = |held: &HeldDirectory| std::fs::read_to_string(held.path().join("whose"));
        let (app, other) = (&repos[0], &repos[1]);
        let before = hold_directory(&db, &at("app"), app).await.unwrap();

        std::fs::rename(at("app"), at("gone")).unwrap();
        call(&db, app, "gone").await;
        std::fs::rename(at("other"), at("app")).unwrap();
        call(&db, other, "app").await;

        assert_eq!(whose(&before).unwrap(), "app");
        let refused = hold_directory(&db, &at("app"), app).await.unwrap_err();
        assert!(refused.is::<crate::error::NotFound>(), "{refused:#}");
        // Whoever has the id finds it under its new name.
        for (repo, name) in [(app, "app"), (other, "other")] {
            let held = hold_directory_of(&db, root.path(), repo.id).await.unwrap();
            assert_eq!(whose(&held).unwrap(), name);
        }

        std::fs::remove_dir_all(at("gone")).unwrap();
        let missing = hold_directory_of(&db, root.path(), app.id).await;
        let missing = missing.unwrap_err();
        assert!(!missing.is::<crate::error::NotFound>(), "{missing:#}");
    }
}
