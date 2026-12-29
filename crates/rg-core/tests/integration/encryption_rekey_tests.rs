//! Rotating the at-rest encryption key itself (card_e7574c9de39f).
//!
//! The gap these close: card_d740512de0a8 made rotating the *signing* secret
//! safe and made a wrong encryption key refuse the start — but left the
//! encryption key itself permanent for the life of a database. A leaked
//! `encryption_key` had exactly one answer, "wipe every encrypted value and
//! have MFA re-enrolled and every stored credential re-entered by hand", for an
//! incident that is otherwise routine.
//!
//! The contract now: the pass moves every registered column onto the new key in
//! one transaction, reports what it could not open instead of destroying it,
//! and refuses to commit a rotation whose old key opens nothing.

use std::path::Path;

use rg_core::auth::encrypted_columns::LABELS;
use rg_core::auth::encryption;
use rg_core::auth::key_check::verify_encryption_key;
use rg_core::auth::rekey::{rekey, RekeyReport};
use sea_orm::{ActiveValue::NotSet, ColumnTrait, DatabaseConnection, QueryFilter, Set};

const OLD_SECRET: &str = "the-secret-this-database-was-built-with";
const NEW_SECRET: &str = "a-freshly-generated-secret-after-a-leak";

const TOTP_PLAINTEXT: &str = "JBSWY3DPEHPK3PXP";
const CI_SECRET_PLAINTEXT: &str = "ghp_a-deploy-token-nobody-wants-to-retype";
const WEBHOOK_SECRET_PLAINTEXT: &str = "the-key-every-delivery-is-signed-with";
const MODEL_KEY_PLAINTEXT: &str = "sk-ant-rekey-0123456789";

async fn fresh_db(dir: &Path) -> DatabaseConnection {
    let db = crate::common::migrated_sqlite(&dir.join("test.db"), 2).await;
    db
}

/// Land an encrypted TOTP secret in `users.totp_secret` the way enrolment does.
///
/// Since card_08400088bb40 the setup step only *stages* the secret
/// (`users.pending_totp_secret`); the column the login path verifies against is
/// written by the enable step, which promotes what was staged. A test that
/// wants a live factor has to walk both halves — writing the column by hand
/// would be testing a state the server can no longer produce.
async fn store_live_totp_secret(db: &sea_orm::DatabaseConnection, user_id: i64, ciphertext: &str) {
    rg_db::ops::user_ops::stage_pending_totp_secret(db, user_id, ciphertext)
        .await
        .expect("stage the TOTP secret")
        .expect("the account is open");
    rg_db::ops::user_ops::enable_mfa_with_backup_codes(db, user_id, &[])
        .await
        .expect("promote the staged TOTP secret")
        .expect("the account is open");
}

/// A database that looks like a live instance: a user enrolled in MFA, a CI
/// secret and a signed webhook on a repository, and the instance signing key
/// established — the things an operator would lose if a key rotation quietly
/// skipped a column.
async fn live_instance(db: &DatabaseConnection, secret: &str) -> i64 {
    let user = rg_db::ops::user_ops::create_user(db, "alice", "alice@example.invalid", "", "Alice")
        .await
        .expect("create user");
    let stored = encryption::encrypt(TOTP_PLAINTEXT, &encryption::derive_key(secret))
        .expect("encrypt totp secret");
    store_live_totp_secret(db, user.id, &stored).await;

    let now = chrono::Utc::now();
    let repo = rg_db::ops::repo_ops::create(
        db,
        rg_db::entities::repository::ActiveModel {
            id: NotSet,
            owner_id: Set(user.id),
            name: Set("deploy".to_string()),
            description: Set(None),
            is_private: Set(false),
            default_branch: Set("main".to_string()),
            fork_id: Set(None),
            stars_count: Set(0),
            forks_count: Set(0),
            org_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            origin_repo_id: Set(None),
        },
    )
    .await
    .expect("create repository");

    let ci = encryption::encrypt(CI_SECRET_PLAINTEXT, &encryption::derive_key(secret))
        .expect("encrypt ci secret");
    rg_db::ops::ci_secret_ops::upsert(db, repo.id, None, "DEPLOY_TOKEN", &ci, user.id)
        .await
        .expect("store ci secret");

    // A webhook whose deliveries are signed. Registered through the service so
    // the secret is sealed exactly the way a running server seals it.
    rg_core::webhook::service::create_webhook(
        db,
        None,
        repo.id,
        &rg_core::webhook::service::CreateWebhookRequest {
            url: "https://hooks.example.invalid/plombir-git".to_string(),
            content_type: None,
            secret: Some(WEBHOOK_SECRET_PLAINTEXT.to_string()),
            active: Some(true),
            events: vec!["push".to_string()],
        },
        secret,
        rg_core::webhook::transport::WebhookTransportPolicy::default(),
    )
    .await
    .expect("register webhook");

    // A bot whose agent profile carries a model key, sealed through the
    // service the API uses (ADR-0001 D5).
    let bot = rg_core::user::bots::create_bot(
        db,
        rg_core::user::service::LdapDirectories {
            encryption_key: "test-encryption-key",
            transport_policy: &Default::default(),
        },
        user.id,
        "alice-agent",
        None,
    )
    .await
    .expect("create bot");
    rg_core::agent::profile::save(
        db,
        &encryption::derive_key(secret),
        &bot,
        rg_core::agent::profile::ProfileUpdate {
            enabled: true,
            preset: "claude_code".to_string(),
            image: None,
            command: None,
            runner_tags: None,
            model_key: rg_core::agent::profile::ModelKey::Set(MODEL_KEY_PLAINTEXT.to_string()),
            timeout_secs: None,
            max_runs_per_day: None,
            max_iterations: None,
            can_create_issues: false,
            max_issues_per_run: None,
            egress_allow: Vec::new(),
            repository_ids: vec![repo.id],
        },
    )
    .await
    .expect("store agent profile");

    // Establishes `instance_signing_keys.seed_encrypted` the way the first
    // server start does, then retires that key: the retired row keeps no seed,
    // and the rotation below must step over it rather than trip on it.
    rg_core::auth::instance_key::establish(db, "a-signing-secret", secret)
        .await
        .expect("establish the instance signing key");
    rg_core::auth::instance_key::rotate(
        db,
        secret,
        rg_core::auth::instance_key::RotationReason::Routine,
    )
    .await
    .expect("retire the first instance signing key");
    repo.id
}

async fn stored_totp(db: &DatabaseConnection) -> String {
    rg_db::ops::user_ops::find_by_username(db, "alice")
        .await
        .expect("read user")
        .expect("user exists")
        .totp_secret
        .expect("totp secret stored")
}

async fn stored_webhook_secret(db: &DatabaseConnection) -> String {
    use sea_orm::EntityTrait;
    rg_db::entities::webhook::Entity::find()
        .one(db)
        .await
        .expect("read webhook")
        .expect("webhook exists")
        .secret_encrypted
        .expect("webhook secret stored")
}

fn opens(value: &str, secret: &str) -> bool {
    encryption::decrypt(value, &encryption::derive_key(secret)).is_ok()
}

fn column<'a>(report: &'a RekeyReport, label: &str) -> &'a rg_core::auth::rekey::ColumnRekey {
    report
        .columns
        .iter()
        .find(|c| c.column == label)
        .unwrap_or_else(|| panic!("{label} missing from the report: {report:?}"))
}

/// The card's acceptance, end to end: a live database with MFA and a CI secret
/// moves onto the new key, starts under it, and refuses the old one.
#[tokio::test]
async fn a_live_database_moves_onto_the_new_key() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(dir.path()).await;
    live_instance(&db, OLD_SECRET).await;

    let report = rekey(&db, OLD_SECRET, NEW_SECRET, false)
        .await
        .expect("rotate the encryption key");

    assert_eq!(column(&report, "users.totp_secret").rewritten, 1);
    assert_eq!(column(&report, "ci_secrets.encrypted_value").rewritten, 1);
    assert_eq!(
        column(&report, "instance_signing_keys.seed_encrypted").rewritten,
        1
    );
    assert_eq!(column(&report, "webhooks.secret_encrypted").rewritten, 1);
    assert_eq!(
        column(&report, "agent_profiles.model_key_encrypted").rewritten,
        1
    );
    assert_eq!(report.unreadable(), 0, "{report:?}");
    let bot = rg_db::ops::user_ops::find_by_username(&db, "alice-agent")
        .await
        .unwrap()
        .expect("the bot survives the rotation");
    let sealed_key = rg_db::ops::agent_profile_ops::find_by_bot(&db, bot.id)
        .await
        .unwrap()
        .and_then(|profile| profile.model_key_encrypted)
        .expect("the profile keeps its model key");
    assert!(!opens(&sealed_key, OLD_SECRET));
    assert_eq!(
        encryption::decrypt(&sealed_key, &encryption::derive_key(NEW_SECRET)).unwrap(),
        MODEL_KEY_PLAINTEXT
    );

    // The values are the same secrets, just sealed differently.
    let totp = stored_totp(&db).await;
    assert!(
        !opens(&totp, OLD_SECRET),
        "the old key must no longer open it"
    );
    assert_eq!(
        encryption::decrypt(&totp, &encryption::derive_key(NEW_SECRET)).unwrap(),
        TOTP_PLAINTEXT,
        "re-encryption must preserve the plaintext, not just the shape"
    );

    // Same for the signing secret: a rotation that changed it would leave every
    // receiver rejecting deliveries it used to accept.
    let webhook_secret = stored_webhook_secret(&db).await;
    assert!(
        !opens(&webhook_secret, OLD_SECRET),
        "the old key must no longer open it"
    );
    assert_eq!(
        encryption::decrypt(&webhook_secret, &encryption::derive_key(NEW_SECRET)).unwrap(),
        WEBHOOK_SECRET_PLAINTEXT,
    );

    verify_encryption_key(&db, NEW_SECRET)
        .await
        .expect("the server must start under the new key");
    verify_encryption_key(&db, OLD_SECRET)
        .await
        .expect_err("the old key must now be refused");
}

/// An in-flight runner still needs its original mask after the at-rest key is
/// rotated. A stored mask must travel with the encrypted registry regardless
/// of the job's other state.
#[tokio::test]
async fn a_stored_job_mask_survives_key_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(dir.path()).await;
    let repo_id = live_instance(&db, OLD_SECRET).await;
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &db,
        repo_id,
        "0123456789abcdef",
        "main",
        "push",
        None,
    )
    .await
    .expect("create pipeline");
    let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
        .await
        .expect("create stage");
    let job = rg_db::ops::pipeline_ops::create_job(
        &db,
        stage.id,
        "test",
        "echo test",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .expect("create job");
    let old_mask = r#"["secret-delivered-to-runner"]"#;
    let sealed = encryption::encrypt(old_mask, &encryption::derive_key(OLD_SECRET)).unwrap();
    use sea_orm::EntityTrait;
    rg_db::entities::pipeline_job::Entity::update_many()
        .col_expr(
            rg_db::entities::pipeline_job::Column::MaskSecretsEncrypted,
            sea_orm::sea_query::Expr::value(sealed),
        )
        .filter(rg_db::entities::pipeline_job::Column::Id.eq(job.id))
        .exec(&db)
        .await
        .expect("store the assigned mask");

    let report = rekey(&db, OLD_SECRET, NEW_SECRET, false)
        .await
        .expect("rotate the encryption key");
    assert_eq!(
        column(&report, "pipeline_jobs.mask_secrets_encrypted").rewritten,
        1
    );
    let job = rg_db::ops::pipeline_ops::get_job(&db, job.id)
        .await
        .expect("read job")
        .expect("job remains");
    let rotated = job.mask_secrets_encrypted.expect("mask remains");
    assert!(!opens(&rotated, OLD_SECRET));
    assert_eq!(
        encryption::decrypt(&rotated, &encryption::derive_key(NEW_SECRET)).unwrap(),
        old_mask
    );
}

/// The instance's provenance identity has to survive the rotation *unchanged*:
/// a re-encryption that minted a new key would invalidate every attestation
/// this server ever signed, silently, as a side effect of a config chore.
#[tokio::test]
async fn the_instance_signing_key_keeps_its_identity() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(dir.path()).await;
    live_instance(&db, OLD_SECRET).await;

    let before = rg_core::auth::instance_key::load(&db, OLD_SECRET)
        .await
        .expect("read the established keys");

    rekey(&db, OLD_SECRET, NEW_SECRET, false)
        .await
        .expect("rotate the encryption key");

    let after = rg_core::auth::instance_key::load(&db, NEW_SECRET)
        .await
        .expect("read the keys under the new encryption key");
    assert_eq!(
        before.active().kid(),
        after.active().kid(),
        "re-encrypting the seed must not change the instance's identity"
    );
    assert_eq!(
        after.keys().len(),
        2,
        "the retired key must survive the rotation"
    );
}

/// `--dry-run` reports the same numbers the real run would produce and leaves
/// every byte where it was.
#[tokio::test]
async fn a_dry_run_reports_everything_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(dir.path()).await;
    live_instance(&db, OLD_SECRET).await;
    let before = stored_totp(&db).await;

    let report = rekey(&db, OLD_SECRET, NEW_SECRET, true)
        .await
        .expect("dry run");
    assert!(report.dry_run);
    assert_eq!(report.rewritten(), 5, "{report:?}");

    assert_eq!(before, stored_totp(&db).await, "a dry run must not write");
    verify_encryption_key(&db, OLD_SECRET)
        .await
        .expect("the database must still be readable with the old key");
}

/// A key that opens nothing is a mistyped `--old`, not an instruction to seal
/// the database away. The transaction must roll back, not commit.
#[tokio::test]
async fn an_old_key_that_opens_nothing_is_refused_and_rolled_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(dir.path()).await;
    live_instance(&db, OLD_SECRET).await;
    let before = stored_totp(&db).await;

    let error = rekey(&db, "a-key-this-database-never-saw", NEW_SECRET, false)
        .await
        .expect_err("a key that opens nothing must not be committed");
    let message = format!("{error:#}");
    assert!(
        message.contains("Nothing has been changed"),
        "the refusal must say the database is intact: {message}"
    );

    assert_eq!(before, stored_totp(&db).await, "the pass must roll back");
    verify_encryption_key(&db, OLD_SECRET)
        .await
        .expect("the database must still open with its real key");
}

/// Legacy plaintext predates encryption and its readers still expect it in the
/// clear; ciphertext neither key opens is per-row damage. Both are reported and
/// left alone — and neither stops the rest of the rotation.
#[tokio::test]
async fn plaintext_and_damaged_values_are_reported_not_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(dir.path()).await;
    live_instance(&db, OLD_SECRET).await;

    let bob = rg_db::ops::user_ops::create_user(&db, "bob", "bob@example.invalid", "", "Bob")
        .await
        .expect("create user");
    store_live_totp_secret(&db, bob.id, TOTP_PLAINTEXT).await;

    let carol = rg_db::ops::user_ops::create_user(&db, "carol", "carol@example.invalid", "", "C")
        .await
        .expect("create user");
    let damaged = encryption::encrypt("x", &encryption::derive_key("some-third-key")).unwrap();
    store_live_totp_secret(&db, carol.id, &damaged).await;

    let report = rekey(&db, OLD_SECRET, NEW_SECRET, false)
        .await
        .expect("one damaged row must not abort the rotation");

    let totp = column(&report, "users.totp_secret");
    assert_eq!(
        (totp.rewritten, totp.plaintext, totp.unreadable),
        (1, 1, 1),
        "{report:?}"
    );
    assert_eq!(report.unreadable_columns(), vec!["users.totp_secret"]);

    let bob_after = rg_db::ops::user_ops::find_by_id(&db, bob.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        bob_after.totp_secret.as_deref(),
        Some(TOTP_PLAINTEXT),
        "plaintext must not be encrypted by a pass that was told to re-encrypt"
    );
    let carol_after = rg_db::ops::user_ops::find_by_id(&db, carol.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        carol_after.totp_secret.as_deref(),
        Some(damaged.as_str()),
        "a value nothing opens must be left for a human, not destroyed"
    );
}

/// Re-running the command — after a crash, or because the operator is not sure
/// it finished — must be a no-op rather than an alarm about unreadable data.
#[tokio::test]
async fn a_second_run_recognises_the_already_rotated_values() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(dir.path()).await;
    live_instance(&db, OLD_SECRET).await;

    rekey(&db, OLD_SECRET, NEW_SECRET, false)
        .await
        .expect("first run");
    let second = rekey(&db, OLD_SECRET, NEW_SECRET, false)
        .await
        .expect("a re-run must not fail");

    assert_eq!(second.rewritten(), 0, "{second:?}");
    assert_eq!(second.already_new(), 5, "{second:?}");
    assert_eq!(second.unreadable(), 0, "{second:?}");
}

/// card_b2924cff888d, on PostgreSQL and MySQL: refused beside a running server,
/// and once the server is gone every secret moves to the new key.
#[tokio::test]
#[ignore = "needs PLOMBIR_GIT_TEST_ROTATION_DATABASE_URL pointing at an empty server database"]
async fn a_server_database_rotates_once_its_server_is_gone() {
    let url = std::env::var("PLOMBIR_GIT_TEST_ROTATION_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_ROTATION_DATABASE_URL must be set");
    assert!(!url.starts_with("sqlite"), "SQLite is covered above");
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .expect("connect to the empty server database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    live_instance(&db, OLD_SECRET).await;

    let server = rg_db::server_presence::announce(&db)
        .await
        .expect("start a server")
        .expect("a server database has places");
    let refused = rekey(&db, OLD_SECRET, NEW_SECRET, false)
        .await
        .expect_err("a server runs");
    assert!(
        refused.is::<rg_db::server_presence::ShutOut>(),
        "{refused:#}"
    );
    assert!(
        opens(&stored_totp(&db).await, OLD_SECRET),
        "a refused rotation must not change anything"
    );

    // The database notices that the session is gone, but not on the instant.
    drop(server);
    let mut attempt = 0;
    let report = loop {
        match rekey(&db, OLD_SECRET, NEW_SECRET, false).await {
            Ok(report) => break report,
            Err(error) if error.is::<rg_db::server_presence::ShutOut>() && attempt < 50 => {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            Err(error) => panic!("the rotation after the server is gone: {error:#}"),
        }
    };
    assert_eq!(report.unreadable(), 0, "{report:?}");
    assert_eq!(column(&report, "ci_secrets.encrypted_value").rewritten, 1);
    for sealed in [stored_totp(&db).await, stored_webhook_secret(&db).await] {
        assert!(opens(&sealed, NEW_SECRET));
        assert!(!opens(&sealed, OLD_SECRET));
    }
    verify_encryption_key(&db, NEW_SECRET)
        .await
        .expect("the server starts under the new key");
    rg_db::server_presence::announce(&db)
        .await
        .expect("the rotation lets servers in again");
}

/// An operator whose rotation ends with an error has to know which key opens
/// the database now. A deferred constraint makes the `COMMIT` itself fail.
#[tokio::test]
async fn a_commit_that_failed_leaves_the_old_key_and_says_so() {
    use sea_orm::ConnectionTrait;
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(dir.path()).await;
    live_instance(&db, OLD_SECRET).await;
    rg_core::auth::key_check::ensure_encryption_key_check(&db, OLD_SECRET)
        .await
        .unwrap();
    db.execute_unprepared(
        "CREATE TABLE commit_outage_parent (id INTEGER PRIMARY KEY); \
         CREATE TABLE commit_outage (parent_id INTEGER \
             REFERENCES commit_outage_parent (id) DEFERRABLE INITIALLY DEFERRED); \
         CREATE TRIGGER commit_outage_of_the_rotation AFTER UPDATE ON encryption_key_check \
         BEGIN INSERT INTO commit_outage VALUES (1); END;",
    )
    .await
    .expect("install the fault");

    let error = rekey(&db, OLD_SECRET, NEW_SECRET, false)
        .await
        .expect_err("the transaction cannot commit");
    let message = format!("{error:#}");
    assert!(message.contains("nothing has been changed"), "{message}");
    assert!(opens(&stored_totp(&db).await, OLD_SECRET));
    verify_encryption_key(&db, OLD_SECRET)
        .await
        .expect("the database is still on the old key");
}

/// A fresh install has nothing encrypted yet, so there is nothing to rotate and
/// nothing to complain about.
#[tokio::test]
async fn an_empty_database_rotates_to_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(dir.path()).await;

    let report = rekey(&db, OLD_SECRET, NEW_SECRET, false)
        .await
        .expect("an empty database must not be an error");
    assert_eq!(report.rewritten(), 0);
    assert!(!report.old_key_is_wrong());
}

#[tokio::test]
async fn rotating_onto_the_same_key_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(dir.path()).await;

    rekey(&db, OLD_SECRET, OLD_SECRET, false)
        .await
        .expect_err("rotating onto the same key is a mistake, not a no-op");
    rekey(&db, OLD_SECRET, "   ", false)
        .await
        .expect_err("an empty new key must never be accepted");
}

/// The drift guard the whole registry exists for: the rotation must cover
/// exactly the columns the startup preflight watches. If someone adds an
/// encrypted column to one and not the other, a rotation reports success while
/// leaving that column sealed under the discarded key.
#[tokio::test]
async fn the_rotation_covers_every_registered_column() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(dir.path()).await;

    let report = rekey(&db, OLD_SECRET, NEW_SECRET, true)
        .await
        .expect("dry run");
    let covered: Vec<&str> = report.columns.iter().map(|c| c.column).collect();
    assert_eq!(covered, LABELS.to_vec(), "{report:?}");
    assert!(
        LABELS.contains(&"instance_signing_keys.seed_encrypted"),
        "the registry must include the stored signing key, not just user data"
    );
}

async fn store_push_mirror(
    db: &DatabaseConnection,
    repo_id: i64,
) -> rg_db::entities::push_mirror::Model {
    rg_core::mirror::push::create_push_mirror(
        db,
        None,
        repo_id,
        rg_core::mirror::push::NewPushMirror {
            url: "https://mirror.example.invalid/fixture.git".to_string(),
            username: Some("fixture".to_string()),
            password: Some("fixture-push-password".to_string()),
            sync_on_commit: false,
            sync_interval_seconds: 0,
            force: false,
        },
        rg_core::mirror::transport::MirrorTransportPolicy::default(),
        OLD_SECRET,
    )
    .await
    .unwrap()
}

async fn stored_push_password(db: &DatabaseConnection, id: i64) -> String {
    use sea_orm::EntityTrait;
    rg_db::entities::push_mirror::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .password_encrypted
        .unwrap()
}

#[tokio::test]
async fn push_mirror_only_database_checks_and_rotates_its_key() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(dir.path()).await;
    let owner = rg_db::ops::user_ops::create_user(
        &db,
        "mirrorowner",
        "mirrorowner@example.invalid",
        "unused",
        "Mirror owner",
    )
    .await
    .unwrap();
    let now = chrono::Utc::now();
    let repository = rg_db::ops::repo_ops::create(
        &db,
        rg_db::entities::repository::ActiveModel {
            id: NotSet,
            owner_id: Set(owner.id),
            name: Set("push".to_string()),
            description: Set(None),
            is_private: Set(true),
            default_branch: Set("main".to_string()),
            fork_id: Set(None),
            stars_count: Set(0),
            forks_count: Set(0),
            org_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            origin_repo_id: Set(None),
        },
    )
    .await
    .unwrap();
    let mirror = store_push_mirror(&db, repository.id).await;
    let old = stored_push_password(&db, mirror.id).await;

    // No marker or other encrypted value can mask an omitted push-mirror column.
    verify_encryption_key(&db, OLD_SECRET).await.unwrap();
    verify_encryption_key(&db, NEW_SECRET)
        .await
        .expect_err("wrong key must fail on the push mirror alone");
    let dry = rekey(&db, OLD_SECRET, NEW_SECRET, true).await.unwrap();
    assert_eq!(column(&dry, "push_mirrors.password_encrypted").rewritten, 1);
    assert_eq!(dry.rewritten(), 1);
    assert_eq!(stored_push_password(&db, mirror.id).await, old);
    let report = rekey(&db, OLD_SECRET, NEW_SECRET, false).await.unwrap();
    assert_eq!(
        column(&report, "push_mirrors.password_encrypted").rewritten,
        1
    );
    assert_eq!(report.unreadable(), 0);
    let new = stored_push_password(&db, mirror.id).await;
    assert_ne!(new, old);
    assert_eq!(
        encryption::decrypt(&new, &encryption::derive_key(NEW_SECRET)).unwrap(),
        "fixture-push-password"
    );
    assert!(!opens(&new, OLD_SECRET));
    verify_encryption_key(&db, NEW_SECRET).await.unwrap();
    verify_encryption_key(&db, OLD_SECRET).await.unwrap_err();
    let repeated = rekey(&db, OLD_SECRET, NEW_SECRET, false).await.unwrap();
    assert_eq!(
        column(&repeated, "push_mirrors.password_encrypted").already_new,
        1
    );
    assert_eq!(repeated.rewritten(), 0);
    assert_eq!(stored_push_password(&db, mirror.id).await, new);
}

#[tokio::test]
async fn a_previously_skipped_push_mirror_can_be_recovered_without_rewriting_new_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let db = fresh_db(dir.path()).await;
    let repo_id = live_instance(&db, NEW_SECRET).await;
    rg_core::auth::key_check::ensure_encryption_key_check(&db, NEW_SECRET)
        .await
        .unwrap();
    let mirror = store_push_mirror(&db, repo_id).await;
    let unchanged_totp = stored_totp(&db).await;
    let report = rekey(&db, OLD_SECRET, NEW_SECRET, false).await.unwrap();
    assert_eq!(report.rewritten(), 1);
    assert_eq!(
        column(&report, "push_mirrors.password_encrypted").rewritten,
        1
    );
    assert_eq!(report.already_new(), 5);
    assert_eq!(report.unreadable(), 0);
    assert_eq!(stored_totp(&db).await, unchanged_totp);
    assert_eq!(
        encryption::decrypt(
            &stored_push_password(&db, mirror.id).await,
            &encryption::derive_key(NEW_SECRET),
        )
        .unwrap(),
        "fixture-push-password"
    );
}
