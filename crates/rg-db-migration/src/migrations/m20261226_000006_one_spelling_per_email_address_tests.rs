use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait, Statement};
use sea_orm_migration::MigratorTrait;

use super::{digest, settle_addresses, Settled, NAME};
use rg_db::entities::{audit_log, user};

async fn migrated_to(before: &str) -> (tempfile::TempDir, DatabaseConnection) {
    let dir = tempfile::tempdir().expect("temporary directory");
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("test.db").display());
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("connect to throwaway SQLite database");
    let steps = crate::migrations::Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == before)
        .unwrap_or_else(|| panic!("{before} must be part of the migration list"));
    crate::migrations::Migrator::up(&db, Some(u32::try_from(steps).unwrap()))
        .await
        .expect("migrate to the schema right before the migration");
    (dir, db)
}

async fn run<const N: usize>(db: &DatabaseConnection, sql: &str, values: [sea_orm::Value; N]) {
    let backend = db.get_database_backend();
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        crate::prepare_sql(backend, sql),
        values,
    ))
    .await
    .expect("write a fixture row");
}

/// An account whose address is spelled `email`, as an earlier release stored
/// it: `create_user` writes the spelling this migration introduces.
async fn account(db: &DatabaseConnection, name: &str, email: &str) -> i64 {
    let id =
        rg_db::ops::user_ops::create_user(db, name, &format!("{name}@example.invalid"), "", name)
            .await
            .expect("create account")
            .id;
    run(
        db,
        "UPDATE users SET email = ? WHERE id = ?",
        [email.into(), id.into()],
    )
    .await;
    id
}

async fn prove(db: &DatabaseConnection, id: i64) {
    run(
        db,
        "UPDATE users SET email_verified_at = ? WHERE id = ?",
        [chrono::Utc::now().into(), id.into()],
    )
    .await;
}

async fn email(db: &DatabaseConnection, id: i64) -> String {
    user::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("read account")
        .expect("nobody loses an account")
        .email
}

/// `(account, the account that holds the address)` of every report.
async fn reported(db: &DatabaseConnection) -> Vec<(i64, i64)> {
    let mut rows: Vec<_> = audit_log::Entity::find()
        .all(db)
        .await
        .expect("audit rows decode")
        .into_iter()
        .filter(|row| row.action == "user.email_shared")
        .map(|row| {
            let details: serde_json::Value =
                serde_json::from_str(row.details.as_deref().unwrap()).unwrap();
            assert!(
                !row.details.unwrap().contains('@'),
                "the report does not repeat the address"
            );
            (
                row.resource_id.unwrap(),
                details["address_held_by"].as_i64().unwrap(),
            )
        })
        .collect();
    rows.sort_unstable();
    rows
}

#[tokio::test]
async fn addresses_get_one_spelling_and_shared_ones_are_reported_not_merged() {
    let (_dir, db) = migrated_to(NAME).await;

    let bare = account(&db, "bare", "bare@example.com").await;
    let capitals = account(&db, "capitals", "Capitals@Example.com").await;
    let named = account(&db, "named", "Named One <named@example.com>").await;
    // Held already in the final spelling, by the younger account.
    let twin_old = account(&db, "twin-old", "Twin@example.com").await;
    let twin_new = account(&db, "twin-new", "twin@example.com").await;
    // Nobody has the final spelling; the younger account proved the address.
    let pair_typed = account(&db, "pair-typed", " pair@example.com").await;
    let pair_proved = account(&db, "pair-proved", "PAIR@example.com").await;
    prove(&db, pair_proved).await;
    // Nobody proved it: the older account holds it.
    let old = account(&db, "old", "Even@example.com").await;
    let young = account(&db, "young", "EVEN@example.com").await;
    let nonsense = account(&db, "nonsense", "not an address").await;

    crate::migrations::Migrator::up(&db, Some(1))
        .await
        .expect("run the migration");

    assert_eq!(email(&db, bare).await, "bare@example.com");
    assert_eq!(email(&db, capitals).await, "capitals@example.com");
    assert_eq!(email(&db, named).await, "named@example.com");
    assert_eq!(email(&db, twin_old).await, "Twin@example.com");
    assert_eq!(email(&db, twin_new).await, "twin@example.com");
    assert_eq!(email(&db, pair_typed).await, " pair@example.com");
    assert_eq!(email(&db, pair_proved).await, "pair@example.com");
    assert_eq!(email(&db, old).await, "even@example.com");
    assert_eq!(email(&db, young).await, "EVEN@example.com");
    assert_eq!(email(&db, nonsense).await, "not an address");

    let mut expected = vec![
        (twin_old, twin_new),
        (pair_typed, pair_proved),
        (young, old),
    ];
    expected.sort_unstable();
    assert_eq!(reported(&db).await, expected);

    // Whoever kept another spelling is still found by typing it.
    for (typed, found) in [
        ("Twin@example.com", twin_old),
        ("twin@example.com", twin_new),
        ("TWIN@example.com", twin_new),
        ("EVEN@example.com", young),
        ("Capitals@Example.com", capitals),
    ] {
        assert_eq!(
            rg_db::ops::user_ops::find_by_email(&db, typed)
                .await
                .unwrap()
                .map(|user| user.id),
            Some(found),
            "{typed}"
        );
    }

    // A second run finds nothing to rewrite and reports nobody twice.
    assert_eq!(
        settle_addresses(&db).await.unwrap(),
        Settled {
            rewritten: 0,
            shared: 3,
            unreadable: 1
        }
    );
    assert_eq!(reported(&db).await, expected);

    // Whoever kept another spelling has the mailbox still, once the account that
    // holds the address is elsewhere (card_3c13f24b88ab).
    let taken = |typed: &'static str, except| {
        let db = db.clone();
        async move {
            rg_db::ops::user_ops::mailbox_is_taken(&db, typed, except)
                .await
                .unwrap()
        }
    };
    let accented = account(&db, "accented", "J\u{d6}RG_1 <J\u{d6}rg_1@Example.com>").await;
    for (typed, except, expected) in [
        ("twin@example.com", Some(twin_new), true),
        ("twin@example.com", Some(twin_old), true),
        ("bare@example.com", Some(bare), false),
        ("j\u{f6}rg_1@example.com", None, true),
        ("j\u{f6}rg_1@example.com", Some(accented), false),
        ("j\u{f6}rgx1@example.com", None, false),
        // Part of an address is another address.
        ("win@example.com", None, false),
        ("twin@example.co", None, false),
        ("not an address", None, true),
        ("", None, false),
    ] {
        assert_eq!(taken(typed, except).await, expected, "{typed}, {except:?}");
    }
}

/// What waits in a queue at the moment of the upgrade is compared with the
/// address afterwards, so it is rewritten with it.
#[tokio::test]
async fn waiting_mail_and_links_follow_the_address() {
    let (_dir, db) = migrated_to(NAME).await;
    let id = account(&db, "waiting", "Waiting@Example.com").await;
    let now = chrono::Utc::now();
    run(
        &db,
        "INSERT INTO notification_deliveries (user_id, event_id, event_key, channel, \
         destination_hash, status, metadata, admin_only, generation, is_test, attempts, \
         next_attempt_at, created_at, expires_at) \
         VALUES (?, 'password_changed', 'k', 'email', ?, 'queued', '{}', ?, 0, ?, 0, ?, ?, ?)",
        [
            id.into(),
            digest("Waiting@Example.com").into(),
            false.into(),
            false.into(),
            now.into(),
            now.into(),
            now.into(),
        ],
    )
    .await;
    for (purpose, token, email, user_id) in [
        ("email_verify", "t1", "Waiting@Example.com", Some(id)),
        ("email_change", "t2", "Next@Example.com", Some(id)),
        ("registration", "t3", "New <New@Example.com>", None),
    ] {
        run(
            &db,
            "INSERT INTO email_confirmations \
             (purpose, token_hash, email, user_id, expires_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
            [
                purpose.into(),
                token.into(),
                email.into(),
                user_id.into(),
                now.into(),
                now.into(),
            ],
        )
        .await;
    }

    crate::migrations::Migrator::up(&db, Some(1))
        .await
        .expect("run the migration");

    let hash: String = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT destination_hash FROM notification_deliveries",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "destination_hash")
        .unwrap();
    assert_eq!(
        hash,
        rg_db::token_digest("waiting@example.com"),
        "the dispatcher compares this with the account's address and drops the mail otherwise"
    );
    let links: Vec<String> = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT email FROM email_confirmations ORDER BY token_hash",
        ))
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.try_get("", "email").unwrap())
        .collect();
    assert_eq!(
        links,
        ["waiting@example.com", "next@example.com", "new@example.com"]
    );
}

/// The same pass against whatever database `PLOMBIR_GIT_TEST_DATABASE_URL`
/// names — the PostgreSQL and MySQL jobs run it there — on a schema that is
/// already fully migrated. The twin is spelled with a name around the address,
/// which no collation takes for the bare one.
#[tokio::test]
async fn the_addresses_settle_on_every_backend() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let url = match std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL") {
        Ok(url) if !url.is_empty() => url,
        _ => format!("sqlite://{}?mode=rwc", dir.path().join("test.db").display()),
    };
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("connect to the test database");
    crate::run_migrations(&db).await.expect("run migrations");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("em{}", &suffix[..10]);
    let address = format!("{name}@example.com");
    let first = account(&db, &name, &format!("F.{address}")).await;
    let holder = account(&db, &format!("{name}h"), &address).await;
    let twin = account(&db, &format!("{name}t"), &format!("Twin <{address}>")).await;

    for _ in 0..2 {
        settle_addresses(&db).await.expect("settle the addresses");
        assert_eq!(email(&db, first).await, format!("f.{address}"));
        assert_eq!(email(&db, holder).await, address);
        assert_eq!(email(&db, twin).await, format!("Twin <{address}>"));
        let mine: Vec<_> = reported(&db)
            .await
            .into_iter()
            .filter(|(id, _)| [first, holder, twin].contains(id))
            .collect();
        assert_eq!(mine, [(twin, holder)]);
    }
}
