//! `org_ops::remove_org_member` keeps the last `owner` and keeps the columns
//! that name the organization's owner on someone who still belongs.
//!
//! Its first statement is a no-op write to the organization row — the row
//! lock on PostgreSQL and MySQL, the writer slot on SQLite — so the statements
//! that follow have to be valid on every backend. These tests honour
//! `PLOMBIR_GIT_TEST_DATABASE_URL` and run in the PostgreSQL and MySQL smoke
//! jobs for that reason.

use rg_db::entities::{organization, repository, user};
use rg_db::ops::org_ops::{self, ChangeOrgMemberRoleOutcome, RemoveOrgMemberOutcome};
use rg_db::ops::user_ops;
use rg_db::sea_orm::sea_query::Expr;
use rg_db::sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, NotSet, QueryFilter, Set,
    TransactionTrait,
};

/// A throwaway SQLite database file, removed with its WAL siblings on drop.
struct TempDb {
    path: std::path::PathBuf,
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

async fn setup() -> (DatabaseConnection, Option<TempDb>, String) {
    let (url, temp) = match std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL") {
        Ok(url) if !url.is_empty() => (url, None),
        _ => {
            let temp = TempDb {
                path: std::env::temp_dir().join(format!(
                    "plombir-git-org-member-removal-{}.db",
                    uuid::Uuid::new_v4().simple()
                )),
            };
            (
                format!("sqlite://{}?mode=rwc", temp.path.display()),
                Some(temp),
            )
        }
    };
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to throwaway database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    let suffix = uuid::Uuid::new_v4().simple().to_string()[..10].to_string();
    (db, temp, suffix)
}

async fn user(db: &DatabaseConnection, name: &str) -> i64 {
    rg_db::ops::user_ops::create_user(db, name, &format!("{name}@example.invalid"), "", name)
        .await
        .expect("create account")
        .id
}

#[tokio::test]
async fn the_last_owner_stays_and_the_recorded_owner_moves_to_one_who_does() {
    let (db, _temp, suffix) = setup().await;
    let creator = user(&db, &format!("rmc{suffix}")).await;
    let second = user(&db, &format!("rms{suffix}")).await;
    let member = user(&db, &format!("rmm{suffix}")).await;
    let outsider = user(&db, &format!("rmo{suffix}")).await;
    let org = org_ops::create_org(
        &db,
        &format!("rmorg{suffix}"),
        None,
        None,
        creator,
        "public",
    )
    .await
    .expect("create organization");
    org_ops::add_org_member(&db, org.id, second, "owner")
        .await
        .unwrap();
    org_ops::add_org_member(&db, org.id, member, "member")
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let repo = rg_db::ops::repo_ops::create(
        &db,
        repository::ActiveModel {
            id: NotSet,
            owner_id: Set(creator),
            name: Set(format!("rmrepo{suffix}")),
            description: Set(None),
            is_private: Set(true),
            default_branch: Set("main".to_string()),
            fork_id: Set(None),
            stars_count: Set(0),
            forks_count: Set(0),
            org_id: Set(Some(org.id)),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            origin_repo_id: Set(None),
        },
    )
    .await
    .expect("create the organization's repository");

    assert_eq!(
        org_ops::remove_org_member(&db, org.id, outsider, outsider)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::NotMember
    );
    assert_eq!(
        org_ops::remove_org_member(&db, org.id, member, member)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed
    );
    assert_eq!(
        org_ops::remove_org_member(&db, org.id, creator, creator)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed
    );
    let reloaded = organization::Entity::find_by_id(org.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reloaded.owner_id, second);
    let reloaded = repository::Entity::find_by_id(repo.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reloaded.owner_id, second);

    assert_eq!(
        org_ops::remove_org_member(&db, org.id, second, second)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::LastOwner
    );
    assert!(org_ops::find_org_member(&db, org.id, second)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        org_ops::list_orgs_solely_owned_by(&db, second)
            .await
            .unwrap()
            .into_iter()
            .map(|org| org.id)
            .collect::<Vec<_>>(),
        vec![org.id]
    );
}

/// Data from before a bot was refused the owner role: the bot's `owner` row is
/// nobody who could give the role back or delete the organization, so it does
/// not count as the owner who stays (card_ae5803b9e525).
#[tokio::test]
async fn a_bot_is_not_the_owner_who_stays() {
    let (db, _temp, suffix) = setup().await;
    let person = user(&db, &format!("rbp{suffix}")).await;
    let bot = rg_db::ops::user_ops::create_bot(
        &db,
        person,
        &format!("rbb{suffix}"),
        &format!("rbb{suffix}@example.invalid"),
        None,
    )
    .await
    .expect("create the bot")
    .id;
    let org = org_ops::create_org(&db, &format!("rborg{suffix}"), None, None, person, "public")
        .await
        .expect("create organization");
    org_ops::add_org_member(&db, org.id, bot, "owner")
        .await
        .unwrap();

    assert_eq!(
        org_ops::remove_org_member(&db, org.id, person, person)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::LastOwner
    );
    assert_eq!(
        org_ops::list_orgs_solely_owned_by(&db, person)
            .await
            .unwrap()
            .into_iter()
            .map(|org| org.id)
            .collect::<Vec<_>>(),
        vec![org.id]
    );
    // The bot managed nothing, so it goes although the person is blocked.
    block(&db, person).await;
    assert_eq!(
        org_ops::remove_org_member(&db, org.id, bot, bot)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed
    );
}

async fn block(db: &DatabaseConnection, id: i64) {
    let account = user_ops::update_by_id(db, id, None, None, None, Some(false))
        .await
        .expect("block an account")
        .expect("the account is there");
    assert!(!account.is_active);
}

fn repository_row(owner_id: i64, org_id: Option<i64>, name: &str) -> repository::ActiveModel {
    let now = chrono::Utc::now();
    repository::ActiveModel {
        id: NotSet,
        owner_id: Set(owner_id),
        name: Set(name.to_string()),
        description: Set(None),
        is_private: Set(true),
        default_branch: Set("main".to_string()),
        fork_id: Set(None),
        stars_count: Set(0),
        forks_count: Set(0),
        org_id: Set(org_id),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(None),
        origin_repo_id: Set(None),
    }
}

/// An organization two people own, with one repository. `first` created both
/// and is the account both rows name.
struct Owned {
    org: i64,
    repo: i64,
    first: i64,
    second: i64,
}

impl Owned {
    async fn create(db: &DatabaseConnection, prefix: &str, suffix: &str) -> Self {
        let first = user(db, &format!("{prefix}a{suffix}")).await;
        let second = user(db, &format!("{prefix}b{suffix}")).await;
        let name = format!("{prefix}org{suffix}");
        let org = org_ops::create_org(db, &name, None, None, first, "public")
            .await
            .expect("create organization")
            .id;
        org_ops::add_org_member(db, org, second, "owner")
            .await
            .unwrap();
        let repo = rg_db::ops::repo_ops::create(db, repository_row(first, Some(org), &name))
            .await
            .expect("create the organization's repository")
            .id;
        Self {
            org,
            repo,
            first,
            second,
        }
    }

    /// The accounts the organization and its repository name, `None` for a
    /// row that is gone.
    async fn recorded(&self, db: &DatabaseConnection) -> (Option<i64>, Option<i64>) {
        let org = organization::Entity::find_by_id(self.org)
            .one(db)
            .await
            .unwrap();
        let repo = repository::Entity::find_by_id(self.repo)
            .one(db)
            .await
            .unwrap();
        (org.map(|org| org.owner_id), repo.map(|repo| repo.owner_id))
    }
}

/// card_67f40facacf8, the deletion first: an account being deleted is nobody
/// who stays, so an owner cannot leave or step down in its favour, and another
/// owner is preferred to it.
#[tokio::test]
async fn an_owner_being_deleted_is_not_the_one_who_stays() {
    let (db, _temp, suffix) = setup().await;
    let owned = Owned::create(&db, "rod", &suffix).await;
    assert!(user_ops::begin_user_retirement(&db, owned.second)
        .await
        .unwrap());

    assert_eq!(
        org_ops::remove_org_member(&db, owned.org, owned.first, owned.first)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::LastOwner,
        "the organization was left to an account that is being deleted"
    );
    assert_eq!(
        org_ops::change_org_member_role(
            &db,
            owned.org,
            owned.first,
            "owner",
            "member",
            owned.first
        )
        .await
        .unwrap(),
        ChangeOrgMemberRoleOutcome::LastOwner
    );
    assert_eq!(
        org_ops::list_orgs_solely_owned_by(&db, owned.first)
            .await
            .unwrap()
            .len(),
        1,
        "two owners deleting their accounts at once would leave nobody"
    );
    assert_eq!(
        owned.recorded(&db).await,
        (Some(owned.first), Some(owned.first))
    );

    // Later in the organization than the one being deleted, and still first.
    let third = user(&db, &format!("rodc{suffix}")).await;
    org_ops::add_org_member(&db, owned.org, third, "owner")
        .await
        .unwrap();
    assert_eq!(
        org_ops::remove_org_member(&db, owned.org, owned.first, owned.first)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed
    );
    assert_eq!(owned.recorded(&db).await, (Some(third), Some(third)));
}

/// A blocked owner manages nothing: one who can sign in neither leaves nor steps
/// down in their favour, nor deletes the account, and can take them out.
#[tokio::test]
async fn an_owner_does_not_leave_the_organization_to_a_blocked_one() {
    let (db, _temp, suffix) = setup().await;
    let owned = Owned::create(&db, "rbl", &suffix).await;
    let Owned {
        org, first, second, ..
    } = owned;
    block(&db, second).await;

    assert_eq!(
        org_ops::remove_org_member(&db, org, first, first)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::LastOwner
    );
    assert_eq!(
        org_ops::change_org_member_role(&db, org, first, "owner", "admin", first)
            .await
            .unwrap(),
        ChangeOrgMemberRoleOutcome::LastOwner
    );
    let sole = |id| {
        let db = db.clone();
        async move {
            org_ops::list_orgs_solely_owned_by(&db, id)
                .await
                .unwrap()
                .len()
        }
    };
    assert_eq!(sole(first).await, 1);
    assert_eq!(sole(second).await, 0);
    assert_eq!(owned.recorded(&db).await, (Some(first), Some(first)));

    // One who can sign in comes first, however late they joined.
    let third = user(&db, &format!("rblc{suffix}")).await;
    org_ops::add_org_member(&db, org, third, "owner")
        .await
        .unwrap();
    assert_eq!(sole(first).await, 0);
    assert_eq!(
        org_ops::remove_org_member(&db, org, first, first)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed
    );
    assert_eq!(owned.recorded(&db).await, (Some(third), Some(third)));
    assert_eq!(
        org_ops::remove_org_member(&db, org, second, third)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed,
        "a blocked owner is taken out by the one who is left"
    );
}

/// Where nobody can sign in, one of the blocked owners goes as before, and the
/// columns name somebody who stays.
#[tokio::test]
async fn a_blocked_owner_goes_beside_another_blocked_one() {
    let (db, _temp, suffix) = setup().await;
    let owned = Owned::create(&db, "rbb", &suffix).await;
    block(&db, owned.first).await;
    block(&db, owned.second).await;
    assert!(org_ops::list_orgs_solely_owned_by(&db, owned.second)
        .await
        .unwrap()
        .is_empty());
    assert!(user_ops::begin_user_retirement(&db, owned.second)
        .await
        .unwrap());
    user_ops::delete_by_id(&db, owned.second)
        .await
        .expect("the account of a blocked owner is deleted beside another");
    assert_eq!(
        owned.recorded(&db).await,
        (Some(owned.first), Some(owned.first)),
        "a recorded owner who stays was replaced for being blocked"
    );

    let owned = Owned::create(&db, "rbh", &suffix).await;
    block(&db, owned.first).await;
    block(&db, owned.second).await;
    assert_eq!(
        org_ops::remove_org_member(&db, owned.org, owned.first, owned.first)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed
    );
    assert_eq!(
        owned.recorded(&db).await,
        (Some(owned.second), Some(owned.second))
    );
}

/// A recorded owner who is blocked stays recorded, and a member the column names
/// leaves it to an owner even when all of them are blocked.
#[tokio::test]
async fn the_recorded_owner_is_somebody_who_stays_blocked_or_not() {
    let (db, _temp, suffix) = setup().await;
    let owned = Owned::create(&db, "rbr", &suffix).await;
    let third = user(&db, &format!("rbrc{suffix}")).await;
    org_ops::add_org_member(&db, owned.org, third, "owner")
        .await
        .unwrap();
    block(&db, owned.first).await;
    assert_eq!(
        org_ops::remove_org_member(&db, owned.org, owned.second, owned.second)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed
    );
    assert_eq!(
        owned.recorded(&db).await,
        (Some(owned.first), Some(owned.first))
    );

    let member = user(&db, &format!("rbrm{suffix}")).await;
    org_ops::add_org_member(&db, owned.org, member, "member")
        .await
        .unwrap();
    organization::Entity::update_many()
        .col_expr(organization::Column::OwnerId, Expr::value(member))
        .filter(organization::Column::Id.eq(owned.org))
        .exec(&db)
        .await
        .unwrap();
    block(&db, third).await;
    assert_eq!(
        org_ops::remove_org_member(&db, owned.org, member, member)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed
    );
    assert_eq!(owned.recorded(&db).await.0, Some(owned.first));
}

/// The same for the account `organizations.owner_id` already names: what a
/// departing member leaves goes past it to an owner who stays.
#[tokio::test]
async fn a_recorded_owner_being_deleted_is_handed_nothing_more() {
    let (db, _temp, suffix) = setup().await;
    let owned = Owned::create(&db, "rrd", &suffix).await;
    let member = user(&db, &format!("rrdm{suffix}")).await;
    org_ops::add_org_member(&db, owned.org, member, "member")
        .await
        .unwrap();
    let theirs = rg_db::ops::repo_ops::create(
        &db,
        repository_row(member, Some(owned.org), &format!("rrdrepo{suffix}")),
    )
    .await
    .unwrap()
    .id;
    // A new repository names the recorded owner; a row from before that names
    // whoever created it.
    repository::Entity::update_many()
        .col_expr(repository::Column::OwnerId, Expr::value(member))
        .filter(repository::Column::Id.eq(theirs))
        .exec(&db)
        .await
        .unwrap();
    assert!(user_ops::begin_user_retirement(&db, owned.first)
        .await
        .unwrap());

    assert_eq!(
        org_ops::remove_org_member(&db, owned.org, member, member)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed
    );
    assert_eq!(
        repository::Entity::find_by_id(theirs)
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .owner_id,
        owned.second,
        "a repository was handed to an account that is being deleted"
    );
}

/// card_67f40facacf8, the handover first: whatever reached the account after
/// its deletion looked for the last time, the deletion does not take along.
#[tokio::test]
async fn an_account_handed_an_organization_is_not_deleted_with_it() {
    let (db, _temp, suffix) = setup().await;
    let owned = Owned::create(&db, "rho", &suffix).await;
    assert_eq!(
        org_ops::remove_org_member(&db, owned.org, owned.first, owned.first)
            .await
            .unwrap(),
        RemoveOrgMemberOutcome::Removed
    );
    assert_eq!(
        owned.recorded(&db).await,
        (Some(owned.second), Some(owned.second)),
        "baseline: the handover"
    );
    assert!(user_ops::begin_user_retirement(&db, owned.second)
        .await
        .unwrap());

    assert!(
        user_ops::delete_by_id(&db, owned.second).await.is_err(),
        "an account was deleted together with an organization's repositories"
    );
    assert_eq!(
        owned.recorded(&db).await,
        (Some(owned.second), Some(owned.second))
    );
    assert!(user_ops::find_by_id(&db, owned.second)
        .await
        .unwrap()
        .is_some());
}

/// The two orders with both sides under way at once, which only a server has:
/// SQLite runs one writer at a time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn a_handover_and_an_account_deletion_wait_for_each_other_on_a_server() {
    /// Long enough for a statement that is not waiting to have finished.
    const SETTLED: std::time::Duration = std::time::Duration::from_millis(700);

    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    assert!(
        !url.starts_with("sqlite"),
        "the SQLite cases run by default"
    );
    let (_small, _temp, suffix) = setup().await;
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 5)
        .await
        .expect("connect to the server database");

    // The handover first. It is held at its last step, the repository rows,
    // with the receiving account already chosen.
    let owned = Owned::create(&db, "rsh", &suffix).await;
    let holder = db.begin().await.unwrap();
    repository::Entity::update_many()
        .col_expr(
            repository::Column::UpdatedAt,
            Expr::col(repository::Column::UpdatedAt),
        )
        .filter(repository::Column::Id.eq(owned.repo))
        .exec(&holder)
        .await
        .unwrap();
    let (leaving_db, org, first) = (db.clone(), owned.org, owned.first);
    let leaving =
        tokio::spawn(
            async move { org_ops::remove_org_member(&leaving_db, org, first, first).await },
        );
    tokio::time::sleep(SETTLED).await;
    assert!(!leaving.is_finished(), "baseline: the handover is held");
    let (claim_db, second) = (db.clone(), owned.second);
    let claim =
        tokio::spawn(async move { user_ops::begin_user_retirement(&claim_db, second).await });
    tokio::time::sleep(SETTLED).await;
    assert!(
        !claim.is_finished(),
        "an account was claimed for deletion while an organization was being handed to it"
    );
    holder.rollback().await.unwrap();
    assert_eq!(
        leaving.await.unwrap().unwrap(),
        RemoveOrgMemberOutcome::Removed
    );
    assert!(claim.await.unwrap().unwrap());
    assert!(user_ops::delete_by_id(&db, owned.second).await.is_err());
    assert_eq!(
        owned.recorded(&db).await,
        (Some(owned.second), Some(owned.second))
    );

    // The claim first, or the account is being blocked: not committed yet when the
    // owner leaves.
    for (prefix, column, value) in [
        (
            "rsc",
            user::Column::DeletedAt,
            Expr::value(Some(chrono::Utc::now())),
        ),
        ("rsb", user::Column::IsActive, Expr::value(false)),
    ] {
        let owned = Owned::create(&db, prefix, &suffix).await;
        let change = db.begin().await.unwrap();
        user::Entity::update_many()
            .col_expr(column, value)
            .filter(user::Column::Id.eq(owned.second))
            .exec(&change)
            .await
            .unwrap();
        let (leaving_db, org, first) = (db.clone(), owned.org, owned.first);
        let leaving = tokio::spawn(async move {
            org_ops::remove_org_member(&leaving_db, org, first, first).await
        });
        tokio::time::sleep(SETTLED).await;
        assert!(
            !leaving.is_finished(),
            "{column:?}: an organization was handed over without waiting for the change"
        );
        change.commit().await.unwrap();
        assert_eq!(
            leaving.await.unwrap().unwrap(),
            RemoveOrgMemberOutcome::LastOwner,
            "{column:?}"
        );
        assert_eq!(
            owned.recorded(&db).await,
            (Some(owned.first), Some(owned.first)),
            "{column:?}"
        );
    }

    // The last statement of a deletion against a repository still arriving.
    let account = user(&db, &format!("rsl{suffix}")).await;
    let arriving = db.begin().await.unwrap();
    let repo = repository_row(account, None, &format!("rslrepo{suffix}"))
        .insert(&arriving)
        .await
        .unwrap()
        .id;
    let deleting_db = db.clone();
    let deleting = tokio::spawn(async move { user_ops::delete_by_id(&deleting_db, account).await });
    tokio::time::sleep(SETTLED).await;
    assert!(!deleting.is_finished(), "the deletion did not wait");
    arriving.commit().await.unwrap();
    assert!(
        deleting.await.unwrap().is_err(),
        "an account was deleted together with a repository that had just arrived"
    );
    assert!(repository::Entity::find_by_id(repo)
        .one(&db)
        .await
        .unwrap()
        .is_some());
}

/// A deploy key that comes while the right to it is being taken away waits for the
/// outcome and is refused; one written before is there for the withdrawal to find
/// (card_ac4c407823df).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn a_key_waits_for_the_loss_of_the_right_to_it_on_a_server() {
    use rg_db::entities::deploy_key;
    use rg_db::ops::administration_ops::NotAdministrator;
    use rg_db::ops::{deploy_key_ops, left_access_ops, repo_collaborator_ops};

    /// Long enough for a statement that is not waiting to have finished.
    const SETTLED: std::time::Duration = std::time::Duration::from_millis(700);

    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let (_small, _temp, suffix) = setup().await;
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 5)
        .await
        .expect("connect to the server database");
    let owner = user(&db, &format!("rko{suffix}")).await;
    let org = org_ops::create_org(&db, &format!("rkorg{suffix}"), None, None, owner, "private")
        .await
        .expect("create organization")
        .id;
    let repo = repository_row(owner, Some(org), &format!("rkrepo{suffix}"))
        .insert(&db)
        .await
        .unwrap()
        .id;
    let key = |by: i64, name: &str| deploy_key::ActiveModel {
        repo_id: Set(repo),
        created_by_id: Set(Some(by)),
        title: Set(name.to_string()),
        public_key: Set("key".into()),
        fingerprint: Set(format!("SHA256:{name}{suffix}")),
        read_only: Set(false),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    };

    // Through the organization and through a grant of their own.
    for through_org in [true, false] {
        let name = if through_org { "rkm" } else { "rkg" };
        let person = user(&db, &format!("{name}{suffix}")).await;
        if through_org {
            org_ops::add_org_member(&db, org, person, "admin")
                .await
                .unwrap();
        } else {
            let grant = rg_db::entities::repo_collaborator::ActiveModel {
                repo_id: Set(repo),
                user_id: Set(person),
                permission: Set("admin".into()),
                created_at: Set(chrono::Utc::now()),
                ..Default::default()
            };
            repo_collaborator_ops::create(&db, grant).await.unwrap();
        }
        let withdraw = |db: DatabaseConnection| async move {
            let txn = db.begin().await.unwrap();
            if through_org {
                org_ops::lock_org(&txn, org).await.unwrap();
                org_ops::remove_org_member_in(&txn, org, person, owner)
                    .await
                    .unwrap();
            } else {
                repo_collaborator_ops::delete_in(&txn, repo, person)
                    .await
                    .unwrap();
            }
            txn
        };

        let written = deploy_key_ops::create(&db, key(person, &format!("{name}-first")))
            .await
            .expect("the right is still there");

        // A withdrawal under way, not committed when the next key comes.
        let withdrawal = withdraw(db.clone()).await;
        let (writing_db, model) = (db.clone(), key(person, &format!("{name}-late")));
        let writing = tokio::spawn(async move { deploy_key_ops::create(&writing_db, model).await });
        tokio::time::sleep(SETTLED).await;
        assert!(
            !writing.is_finished(),
            "a key was written without waiting for the right to it to be settled"
        );
        withdrawal.commit().await.unwrap();
        let refused = writing.await.unwrap().expect_err("the right was gone");
        assert_eq!(
            refused.downcast_ref::<NotAdministrator>(),
            Some(&NotAdministrator::Repository),
            "{refused:?}"
        );
        let place = left_access_ops::Place::Repository(repo);
        let left = left_access_ops::configured_by(&db, place, Some(person))
            .await
            .unwrap();
        assert_eq!(left.deploy_keys.len(), 1, "only the first one is left");
        assert_eq!(left.deploy_keys[0].id, written.id);
    }
}

/// Whoever changes or removes a collaborator, or a team, takes the organization
/// first, as the removal of a member does: neither ever waits for the other with a
/// row in hand that the other needs. And they are refused on a role that is gone by
/// then (card_ac4c407823df).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database"]
async fn grants_and_teams_wait_for_the_organization_on_a_server() {
    use rg_db::ops::administration_ops::NotAdministrator;
    use rg_db::ops::org_ops::RoleNeeded;
    use rg_db::ops::repo_collaborator_ops;
    use rg_db::sea_orm::QuerySelect;

    /// Long enough for a statement that is not waiting to have finished.
    const SETTLED: std::time::Duration = std::time::Duration::from_millis(700);
    const PROMPT: std::time::Duration = std::time::Duration::from_secs(5);

    #[derive(Clone, Copy, Debug)]
    enum Write {
        LowerGrant,
        RemoveGrant,
        CreateTeam,
        RemoveSeat,
        DeleteTeam,
    }

    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let (_small, _temp, suffix) = setup().await;
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 5)
        .await
        .expect("connect to the server database");
    let owner = user(&db, &format!("gwo{suffix}")).await;
    let org = org_ops::create_org(&db, &format!("gworg{suffix}"), None, None, owner, "private")
        .await
        .expect("create organization")
        .id;
    let repo = repository_row(owner, Some(org), &format!("gwrepo{suffix}"))
        .insert(&db)
        .await
        .unwrap()
        .id;
    let guest = user(&db, &format!("gwg{suffix}")).await;
    let grant = rg_db::entities::repo_collaborator::ActiveModel {
        repo_id: Set(repo),
        user_id: Set(guest),
        permission: Set("write".into()),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    };
    let grant = repo_collaborator_ops::create(&db, grant).await.unwrap().id;
    let seated = user(&db, &format!("gws{suffix}")).await;
    org_ops::add_org_member(&db, org, seated, "member")
        .await
        .unwrap();
    let team = org_ops::create_team(&db, org, "readers", None, "read")
        .await
        .unwrap()
        .id;
    org_ops::add_team_member(&db, team, seated, "member", None)
        .await
        .unwrap();
    let write = |write: Write, by: i64| {
        let db = db.clone();
        async move {
            let by = Some(by);
            match write {
                Write::LowerGrant => {
                    repo_collaborator_ops::update_permission(&db, by, grant, "read".into())
                        .await
                        .map(|updated| updated.is_some())
                }
                Write::RemoveGrant => {
                    repo_collaborator_ops::delete_by_repo_and_user(&db, by, repo, guest).await
                }
                Write::CreateTeam => org_ops::create_team_for(&db, by, org, "late", None, "admin")
                    .await
                    .map(|_| true),
                Write::RemoveSeat => org_ops::remove_team_member(&db, by, team, seated).await,
                Write::DeleteTeam => org_ops::delete_team(&db, by, team).await,
            }
        }
    };
    for (number, what) in [
        Write::LowerGrant,
        Write::RemoveGrant,
        Write::CreateTeam,
        Write::RemoveSeat,
        Write::DeleteTeam,
    ]
    .into_iter()
    .enumerate()
    {
        let admin = user(&db, &format!("gw{number}{suffix}")).await;
        org_ops::add_org_member(&db, org, admin, "admin")
            .await
            .unwrap();
        let withdrawal = db.begin().await.unwrap();
        org_ops::lock_org(&withdrawal, org).await.unwrap();
        org_ops::remove_org_member_in(&withdrawal, org, admin, owner)
            .await
            .unwrap();
        let writing = tokio::spawn(write(what, admin));
        tokio::time::sleep(SETTLED).await;
        assert!(!writing.is_finished(), "{what:?} did not wait");
        // The removal of a member goes on to the repositories of the organization.
        let row = repository::Entity::find_by_id(repo)
            .lock_exclusive()
            .one(&withdrawal);
        let row = tokio::time::timeout(PROMPT, row).await;
        assert!(
            matches!(row, Ok(Ok(Some(_)))),
            "{what:?} holds the repository while it waits: {row:?}"
        );
        withdrawal.commit().await.unwrap();
        let refused = writing.await.unwrap().expect_err("the role was gone");
        assert!(
            refused.is::<NotAdministrator>() || refused.is::<RoleNeeded>(),
            "{what:?}: {refused:?}"
        );
        assert!(write(what, owner).await.unwrap(), "{what:?} by the owner");
    }
}
