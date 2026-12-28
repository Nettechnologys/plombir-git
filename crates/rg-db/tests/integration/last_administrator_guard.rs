//! card_e49592b4fd03 (L18): no write may leave the instance without an open
//! administrator account — not a demotion, not a deactivation, not the start of
//! an account deletion, and not two of them racing.
//!
//! The guard reads a set that spans the whole `users` table, so a database
//! shared with other tests cannot answer "is this the last one". The tests run
//! on a throwaway SQLite file by default. The race also has a server variant,
//! ignored by default: point `PLOMBIR_GIT_TEST_DATABASE_URL` at a *disposable*
//! PostgreSQL or MySQL database that holds no administrators yet and run it
//! with `--ignored`.

use rg_db::entities::user;
use rg_db::ops::administration_ops::{self, NotAdministrator};
use rg_db::ops::user_ops::{self, LastAdministrator};
use rg_db::sea_orm::sea_query::Expr;
use rg_db::sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    PaginatorTrait, QueryFilter, Set, TransactionTrait,
};

struct TempDb {
    path: std::path::PathBuf,
}

impl TempDb {
    fn new() -> Self {
        Self {
            path: std::env::temp_dir().join(format!(
                "plombir-git-last-admin-{}.db",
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

/// A migrated database with several pooled connections, so racing tasks run
/// on separate connections.
async fn open_database(url: &str) -> DatabaseConnection {
    let db = rg_db::connect_with_pool(url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .expect("connect to the test database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    db
}

/// An open administrator, written as rows: promoting through `update_by_id`
/// would also queue an authority notice, which these tests do not look at.
async fn administrator(db: &DatabaseConnection, name: &str) -> i64 {
    let name = format!("{name}{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let account = user_ops::create_user(db, &name, &format!("{name}@example.invalid"), "", &name)
        .await
        .expect("create an account");
    user::ActiveModel {
        id: Set(account.id),
        is_admin: Set(true),
        ..Default::default()
    }
    .update(db)
    .await
    .expect("make it an administrator");
    account.id
}

async fn open_administrators(db: &DatabaseConnection) -> u64 {
    user::Entity::find()
        .filter(user::Column::IsAdmin.eq(true))
        .filter(user::Column::IsActive.eq(true))
        .filter(user::Column::DeletedAt.is_null())
        .filter(user::Column::BotOwnerId.is_null())
        .count(db)
        .await
        .expect("count open administrators")
}

fn is_last_administrator(error: &anyhow::Error) -> bool {
    error.downcast_ref::<LastAdministrator>().is_some()
}

#[tokio::test]
async fn the_last_open_administrator_is_neither_demoted_deactivated_nor_retired() {
    let temp = TempDb::new();
    let db = open_database(&temp.url()).await;
    let only = administrator(&db, "only").await;

    let demoted = user_ops::update_by_id(&db, only, None, None, Some(false), None).await;
    assert!(
        demoted.as_ref().is_err_and(is_last_administrator),
        "demoting the last administrator: {demoted:?}"
    );
    let deactivated = user_ops::update_by_id(&db, only, None, None, None, Some(false)).await;
    assert!(
        deactivated.as_ref().is_err_and(is_last_administrator),
        "deactivating the last administrator: {deactivated:?}"
    );
    let retired = user_ops::begin_user_retirement(&db, only).await;
    assert!(
        retired.as_ref().is_err_and(is_last_administrator),
        "retiring the last administrator: {retired:?}"
    );
    let row = user_ops::find_by_id(&db, only).await.unwrap().unwrap();
    assert!(row.is_admin && row.is_active && row.deleted_at.is_none());

    // Edits that keep the account an open administrator are not refused.
    let renamed = user_ops::update_by_id(
        &db,
        only,
        Some(Some("Still here".into())),
        None,
        Some(true),
        Some(true),
    )
    .await
    .expect("an edit that keeps the administrator")
    .expect("the account exists");
    assert_eq!(renamed.display_name.as_deref(), Some("Still here"));

    // With a second administrator either may step down — once.
    let second = administrator(&db, "second").await;
    user_ops::update_by_id(&db, only, None, None, Some(false), None)
        .await
        .expect("demotion with another administrator left")
        .expect("the account exists");
    let last = user_ops::update_by_id(&db, second, None, None, None, Some(false)).await;
    assert!(
        last.as_ref().is_err_and(is_last_administrator),
        "the remaining administrator is now the last: {last:?}"
    );
    assert_eq!(open_administrators(&db).await, 1);

    // A bot never counts as the administrator that keeps the instance open.
    let bot = administrator(&db, "bot").await;
    user::ActiveModel {
        id: Set(bot),
        bot_owner_id: Set(Some(second)),
        ..Default::default()
    }
    .update(&db)
    .await
    .unwrap();
    let still_last = user_ops::begin_user_retirement(&db, second).await;
    assert!(
        still_last.as_ref().is_err_and(is_last_administrator),
        "a bot administrator does not stand in: {still_last:?}"
    );
}

/// Two writes that each remove one of the last two administrators, started
/// together, again and again. Exactly one wins each round; the other is refused
/// as the last administrator, and one open administrator is left after every
/// round. Without the shared lock both read "two administrators" and both
/// commit.
async fn racing_removals_leave_one_administrator(url: &str) {
    let db = open_database(url).await;
    assert_eq!(
        open_administrators(&db).await,
        0,
        "this test needs a database without administrators"
    );
    let mut survivor = administrator(&db, "first").await;
    for round in 0..40 {
        let newcomer = administrator(&db, "next").await;
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        // Alternate the kinds of removal, so demotion, deactivation and the
        // start of a deletion each race each other.
        let remove = |id: i64, kind: usize| {
            let db = db.clone();
            let barrier = barrier.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                match kind % 3 {
                    0 => user_ops::update_by_id(&db, id, None, None, Some(false), None)
                        .await
                        .map(|_| ()),
                    1 => user_ops::update_by_id(&db, id, None, None, None, Some(false))
                        .await
                        .map(|_| ()),
                    _ => user_ops::begin_user_retirement(&db, id).await.map(|_| ()),
                }
            })
        };
        let first = remove(survivor, round);
        let second = remove(newcomer, round + 1);
        let outcomes = [first.await.unwrap(), second.await.unwrap()];
        let won = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
        let refused = outcomes
            .iter()
            .filter(|outcome| outcome.as_ref().is_err_and(is_last_administrator))
            .count();
        assert_eq!(
            (won, refused),
            (1, 1),
            "round {round}: exactly one removal goes through: {outcomes:?}"
        );
        assert_eq!(
            open_administrators(&db).await,
            1,
            "round {round}: the instance keeps one open administrator"
        );
        survivor = if outcomes[0].is_ok() {
            newcomer
        } else {
            survivor
        };
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn racing_removals_never_leave_the_instance_without_an_administrator() {
    let temp = TempDb::new();
    racing_removals_leave_one_administrator(&temp.url()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable PostgreSQL or MySQL database without administrators"]
async fn racing_removals_never_leave_a_server_instance_without_an_administrator() {
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    assert!(
        !url.starts_with("sqlite"),
        "the SQLite case runs by default"
    );
    racing_removals_leave_one_administrator(&url).await;
    a_demotion_that_waited_decides_on_who_is_an_administrator_now(&url).await;
    administrators_who_demote_each_other(&url).await;
}

async fn set_right(on: &DatabaseTransaction, id: i64, is_admin: bool) {
    user::Entity::update_many()
        .col_expr(user::Column::IsAdmin, Expr::value(is_admin))
        .filter(user::Column::Id.eq(id))
        .exec(on)
        .await
        .expect("give or take the right");
}

/// While a demotion waits for the only administrator, the account it is about is
/// made one and the other stops being one. It is the last by the time the
/// demotion gets its turn, although the instance had another when it began.
async fn a_demotion_that_waited_decides_on_who_is_an_administrator_now(url: &str) {
    let db = open_database(url).await;
    user::Entity::update_many()
        .col_expr(user::Column::IsAdmin, Expr::value(false))
        .exec(&db)
        .await
        .expect("begin without administrators");
    let before = administrator(&db, "before").await;
    let after = administrator(&db, "after").await;
    let promoting = db.begin().await.unwrap();
    set_right(&promoting, after, false).await;
    promoting.commit().await.unwrap();

    let promoting = db.begin().await.unwrap();
    set_right(&promoting, before, true).await;
    let demoting = {
        let db = db.clone();
        tokio::spawn(async move {
            user_ops::update_by_id(&db, after, None, None, Some(false), None).await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    assert!(!demoting.is_finished(), "baseline: the demotion waits");
    set_right(&promoting, after, true).await;
    set_right(&promoting, before, false).await;
    promoting.commit().await.unwrap();

    let demoted = demoting.await.unwrap();
    assert!(
        demoted.as_ref().is_err_and(is_last_administrator),
        "the last administrator was demoted: {demoted:?}"
    );
    assert_eq!(open_administrators(&db).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_demotion_that_waited_does_not_take_the_right_from_the_last_administrator() {
    let temp = TempDb::new();
    a_demotion_that_waited_decides_on_who_is_an_administrator_now(&temp.url()).await;
}

/// Two of three administrators take the right from each other at once. One of them
/// does; the other has none by then and is refused as such, although a third
/// administrator keeps the instance open.
async fn administrators_who_demote_each_other(url: &str) {
    let db = open_database(url).await;
    let _third = administrator(&db, "third").await;
    for round in 0..40 {
        let (first, second) = (
            administrator(&db, "one").await,
            administrator(&db, "two").await,
        );
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let remove = |by: i64, id: i64, kind: usize| {
            let (db, barrier) = (db.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                match kind % 3 {
                    0 => user_ops::update_by_administrator(
                        &db,
                        by,
                        id,
                        None,
                        None,
                        Some(false),
                        None,
                    )
                    .await
                    .map(|_| ()),
                    1 => user_ops::update_by_administrator(
                        &db,
                        by,
                        id,
                        None,
                        None,
                        None,
                        Some(false),
                    )
                    .await
                    .map(|_| ()),
                    _ => user_ops::begin_user_retirement_by_administrator(&db, by, id)
                        .await
                        .map(|_| ()),
                }
            })
        };
        let one = remove(first, second, round);
        let two = remove(second, first, round + 1);
        let outcomes = [one.await.unwrap(), two.await.unwrap()];
        assert_eq!(
            (
                outcomes.iter().filter(|outcome| outcome.is_ok()).count(),
                outcomes
                    .iter()
                    .filter(|outcome| outcome.as_ref().is_err_and(is_no_administrator))
                    .count()
            ),
            (1, 1),
            "round {round}: {outcomes:?}"
        );
    }
}

fn is_no_administrator(error: &anyhow::Error) -> bool {
    error.downcast_ref::<NotAdministrator>() == Some(&NotAdministrator::Instance)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_two_administrators_who_demote_each_other_the_second_is_refused() {
    let temp = TempDb::new();
    administrators_who_demote_each_other(&temp.url()).await;
}

/// Every way an account stops being an open administrator ends its right to write
/// as one, and two of them writing at once do not end each other's transactions.
async fn only_an_open_administrator_writes_as_one(url: &str) {
    let db = open_database(url).await;
    let keeper = administrator(&db, "keeper").await;
    let account = administrator(&db, "leaving").await;
    let written = |by: i64| {
        let db = db.clone();
        async move {
            administration_ops::begin_on_instance(&db, Some(by))
                .await?
                .commit()
                .await?;
            anyhow::Ok(())
        }
    };
    written(account).await.expect("an open administrator");
    for (what, change) in [
        (
            "demoted",
            user::ActiveModel {
                is_admin: Set(false),
                ..Default::default()
            },
        ),
        (
            "deactivated",
            user::ActiveModel {
                is_active: Set(false),
                ..Default::default()
            },
        ),
        (
            "being deleted",
            user::ActiveModel {
                deleted_at: Set(Some(chrono::Utc::now())),
                ..Default::default()
            },
        ),
        (
            "a bot",
            user::ActiveModel {
                bot_owner_id: Set(Some(keeper)),
                ..Default::default()
            },
        ),
    ] {
        user::ActiveModel {
            id: Set(account),
            ..change
        }
        .update(&db)
        .await
        .expect(what);
        let refused = written(account).await;
        assert!(
            refused.as_ref().is_err_and(is_no_administrator),
            "{what}: {refused:?}"
        );
        user::ActiveModel {
            id: Set(account),
            is_admin: Set(true),
            is_active: Set(true),
            deleted_at: Set(None),
            bot_owner_id: Set(None),
            ..Default::default()
        }
        .update(&db)
        .await
        .expect("make it an administrator again");
    }

    // Each write tells every administrator, which holds the other's row too.
    for round in 0..20 {
        let create = |by: i64, name: &'static str| {
            let db = db.clone();
            tokio::spawn(async move {
                let name = format!("{name}{}", uuid::Uuid::new_v4().simple());
                user_ops::create_for(
                    &db,
                    Some(by),
                    user::ActiveModel {
                        username: Set(name.clone()),
                        email: Set(format!("{name}@example.invalid")),
                        password_hash: Set(String::new()),
                        is_admin: Set(true),
                        is_active: Set(true),
                        created_at: Set(chrono::Utc::now()),
                        updated_at: Set(chrono::Utc::now()),
                        ..Default::default()
                    },
                )
                .await
            })
        };
        let (one, two) = (create(keeper, "a"), create(account, "b"));
        for made in [one.await.unwrap(), two.await.unwrap()] {
            made.unwrap_or_else(|error| panic!("round {round}: {error:#}"));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whoever_is_no_open_administrator_does_not_write_as_one() {
    let temp = TempDb::new();
    only_an_open_administrator_writes_as_one(&temp.url()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a PostgreSQL or MySQL database"]
async fn whoever_is_no_open_administrator_does_not_write_as_one_on_a_server() {
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    only_an_open_administrator_writes_as_one(&url).await;
}
