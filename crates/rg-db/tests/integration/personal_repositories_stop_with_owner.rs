//! What a repository does by itself — its schedules, its pull mirror, its push
//! mirrors — stops with the account a personal repository belongs to, and goes
//! on when that account does (card_82e3cceb8c8e). A repository of an
//! organization belongs to nobody in particular and goes on.

use rg_db::entities::{mirror, push_mirror, repository, user};
use rg_db::ops::{mirror_ops, org_ops, push_mirror_ops, repo_ops, user_ops};
use rg_db::sea_orm::{ActiveModelTrait, DatabaseConnection, NotSet, Set};

async fn account(db: &DatabaseConnection, name: &str) -> user::Model {
    user_ops::create_user(db, name, &format!("{name}@example.invalid"), "", name)
        .await
        .expect("create an account")
}

/// Three repositories in a row, so that each does one thing: a schedule needs a
/// repository that is no mirror.
async fn repositories(
    db: &DatabaseConnection,
    owner_id: i64,
    org_id: Option<i64>,
    prefix: &str,
) -> [i64; 3] {
    let now = chrono::Utc::now();
    let mut ids = [0; 3];
    for (id, what) in ids.iter_mut().zip(["plain", "pulled", "pushed"]) {
        *id = repo_ops::create(
            db,
            repository::ActiveModel {
                owner_id: Set(owner_id),
                name: Set(format!("{prefix}-{what}")),
                is_private: Set(false),
                default_branch: Set("main".to_string()),
                stars_count: Set(0),
                forks_count: Set(0),
                org_id: Set(org_id),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("create a repository")
        .id;
    }
    mirror_ops::create(
        db,
        mirror::ActiveModel {
            id: NotSet,
            repo_id: Set(ids[1]),
            url: Set("https://example.invalid/up.git".to_string()),
            username: Set(None),
            password_encrypted: Set(None),
            sync_interval_seconds: Set(3600),
            next_sync_at: Set(None),
            last_sync_at: Set(None),
            last_sync_error: Set(None),
            timed_out_passes: Set(0),
            status: Set(mirror::STATUS_ACTIVE.to_string()),
            created_by_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        },
    )
    .await
    .expect("create a pull mirror");
    push_mirror_ops::create(
        db,
        push_mirror::ActiveModel {
            repo_id: Set(ids[2]),
            url: Set("https://example.invalid/down.git".to_string()),
            username: Set(None),
            password_encrypted: Set(None),
            sync_on_commit: Set(true),
            sync_interval_seconds: Set(0),
            force: Set(false),
            enabled: Set(true),
            next_sync_at: Set(Some((now - chrono::Duration::seconds(5)).into())),
            pending_since: Set(None),
            pending_revision: Set(0),
            last_sync_at: Set(None),
            last_success_at: Set(None),
            last_sync_error: Set(None),
            lease_token: Set(None),
            lease_acquired_at: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("create a push mirror");
    ids
}

/// The repositories among `of` that would do each of the three things now.
async fn at_work(db: &DatabaseConnection, of: [i64; 3]) -> [bool; 3] {
    let scheduled = repo_ops::list_schedulable_after(db, 0, 100).await.unwrap();
    let pulled = mirror_ops::list_due_sync(db, 100).await.unwrap();
    let pushed = push_mirror_ops::list_due(db, 100).await.unwrap();
    [
        scheduled.iter().any(|repo| repo.id == of[0]),
        pulled.iter().any(|mirror| mirror.repo_id == of[1]),
        pushed.iter().any(|mirror| mirror.repo_id == of[2]),
    ]
}

#[tokio::test]
async fn a_personal_repository_does_nothing_by_itself_while_its_owner_is_disabled() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("owners.db").display()
    );
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to throwaway database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    let owner = account(&db, "owner").await;
    let bot = account(&db, "owners-bot").await;
    let mut row: user::ActiveModel = bot.clone().into();
    row.bot_owner_id = Set(Some(owner.id));
    row.update(&db).await.expect("give the bot its owner");
    let bystander = account(&db, "bystander").await;
    let org = org_ops::create_org(&db, "guild", None, None, owner.id, "public")
        .await
        .expect("create an organization");

    let personal = repositories(&db, owner.id, None, "own").await;
    let of_the_bot = repositories(&db, bot.id, None, "bot").await;
    let of_the_org = repositories(&db, owner.id, Some(org.id), "org").await;
    let of_another = repositories(&db, bystander.id, None, "other").await;

    for (active, moment) in [(true, "before"), (false, "while"), (true, "after")] {
        user_ops::update_by_id(&db, owner.id, None, None, None, Some(active))
            .await
            .expect("switch the owner");
        let work = [
            at_work(&db, personal).await,
            at_work(&db, of_the_bot).await,
            at_work(&db, of_the_org).await,
            at_work(&db, of_another).await,
        ];
        assert_eq!(
            work,
            [[active; 3], [active; 3], [true; 3], [true; 3]],
            "{moment}: schedules, pull and push mirrors of the owner, their bot, their \
             organization and somebody else"
        );
    }
}
