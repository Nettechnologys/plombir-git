//! Deactivating an account has to close the SSH door too.
//!
//! SSH is the most durable way back into a Plombir Git instance: the key is
//! already on the laptop, `git push` needs no browser, and nothing in the
//! pubkey path ever looked at the key's *owner* — the fingerprint matched, so
//! the session was accepted. An administrator who deactivates a departing
//! developer would have had to hunt down and delete every key by hand.
//!
//! Both SSH authentication methods are driven here through a real russh client
//! against a real listener; the HTTP half of the same class (PAT, docker login,
//! password reset) lives in `rg-http/tests/integration/deactivated_account_tests.rs`.
//!
//! Closing the door is only half of it. Authentication happens once and an SSH
//! connection carries any number of `exec`s — under `ControlMaster`, or a held
//! `ssh -N`, that once was the entire lifetime of an offboarded developer's
//! access. So the tests below come in pairs: one drives a *fresh* connection
//! after the revocation, the other keeps the connection it already had and
//! asks again on it. The `_on_an_open_connection` half is the one that reads
//! the account and the key row on every exec rather than trusting what
//! authentication decided.
//!
//! The last group is the same shape for the *session*, not the account: a
//! password reset and a logout end the sessions that came before them, and an
//! SSH connection that authenticated by password is one of those sessions.
//! Nothing is deleted when they happen — the only record is that
//! `users.session_version` moved — so a connection that does not carry the
//! generation it authenticated at has no way to notice. A key session is
//! deliberately left alone by both: a registered key is a standing credential
//! of its own, revoked by deleting it, exactly as a personal access token is.

use std::sync::Arc;

use russh::keys::{Algorithm, PrivateKey, PrivateKeyWithHashAlg};
use russh::ChannelMsg;
use sea_orm::{ConnectionTrait, Set, Statement};

use crate::common::{self, AcceptAnyServer, TestSshServer};

const PASSWORD: &str = "Qz7$wRtm";
/// The repository every exec in this file names.
const REPO: &str = "ssh-scope";

/// Ask the server to serve `git-upload-pack` on a fresh channel of an
/// already-authenticated connection, and report whether it agreed.
///
/// `channel_success` means only that the exec request itself was accepted. A
/// rejected git command also uses it so the server can send a useful stderr +
/// exit-status instead of an opaque `channel_failure`. The ref advertisement
/// (`Data`) is therefore the proof that upload-pack actually started; a
/// non-zero exit status is a clean rejection.
async fn upload_pack_allowed(
    session: &russh::client::Handle<AcceptAnyServer>,
    owner: &str,
) -> bool {
    let Ok(mut channel) = session.channel_open_session().await else {
        return false;
    };
    if channel
        .exec(true, format!("git-upload-pack '/{owner}/{REPO}.git'"))
        .await
        .is_err()
    {
        return false;
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match tokio::time::timeout_at(deadline, channel.wait()).await {
            Ok(Some(ChannelMsg::Data { .. })) => return true,
            Ok(Some(ChannelMsg::ExitStatus { exit_status })) if exit_status != 0 => return false,
            Ok(Some(ChannelMsg::Failure) | None) | Err(_) => return false,
            Ok(Some(_)) => {}
        }
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    db: rg_db::DatabaseConnection,
    username: String,
    user_id: i64,
    ssh_key_id: i64,
    client_key: Arc<PrivateKey>,
    server: TestSshServer,
}

async fn harness(username: &str) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.db");
    let db = rg_db::connect_with_pool(
        &format!("sqlite://{}?mode=rwc", db_path.display()),
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        60,
        2,
    )
    .await
    .unwrap();
    rg_db::run_migrations(&db).await.unwrap();

    let password_hash = rg_core::auth::password::hash_password(PASSWORD)
        .await
        .unwrap();
    let user = rg_db::ops::user_ops::create_user(
        &db,
        username,
        &format!("{username}@example.com"),
        &password_hash,
        "SSH Owner",
    )
    .await
    .unwrap();

    let client_key = Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
    let openssh = client_key.public_key().to_openssh().unwrap();
    let fingerprint = rg_core::auth::ssh_key::fingerprint_from_openssh(&openssh).unwrap();
    let ssh_key = rg_db::ops::ssh_key_ops::create(
        &db,
        rg_db::entities::ssh_key::ActiveModel {
            id: sea_orm::NotSet,
            user_id: Set(user.id),
            title: Set("integration test".to_string()),
            public_key: Set(openssh),
            fingerprint: Set(fingerprint),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .unwrap();

    // Private on purpose: after the revocation the owner still *owns* the row,
    // so `can_read_repo` keeps answering yes. Any denial the exec tests see is
    // therefore the identity check and nothing else.
    let repo_root = dir.path().join("repos");
    rg_core::repo::service::create_repo(&db, user.id, REPO, None, true, &repo_root, None)
        .await
        .unwrap();

    let server_config = rg_ssh::SshServerConfig {
        host_key_path: dir.path().join("host_ed25519"),
        listen_addr: "127.0.0.1:0".to_string(),
        repo_root,
        db: db.clone(),
        db_write: db.clone(),
        instance_settings: Default::default(),
        git_stream_timeout_secs: 300,
        git_idle_timeout_secs: 30,
        post_push: None,
        lfs: None,
        storage_limits: Default::default(),
        shutdown: None,
        shutdown_grace_secs: 5,
    };
    let server = common::spawn_ssh_server(server_config).await;

    Harness {
        _dir: dir,
        db,
        username: username.to_string(),
        user_id: user.id,
        ssh_key_id: ssh_key.id,
        client_key,
        server,
    }
}

/// Drive the real password reset, token and all.
///
/// The generation bump lives inside `reset_password`, after the password write
/// — reaching for `invalidate_sessions` directly here would prove the primitive
/// works and leave the question of whether the reset calls it untested.
async fn reset_password(db: &rg_db::DatabaseConnection, user_id: i64, new_password: &str) {
    use sha2::Digest;

    const RAW_TOKEN: &str = "ssh-session-revocation-fixture-token";
    let token_hash = hex::encode(sha2::Sha256::digest(RAW_TOKEN.as_bytes()));
    rg_db::ops::password_reset_token_ops::create(
        db,
        user_id,
        &token_hash,
        chrono::Utc::now() + chrono::Duration::minutes(15),
    )
    .await
    .expect("issue a password reset token");

    rg_core::user::service::reset_password(db, RAW_TOKEN, new_password, "test-jwt-secret")
        .await
        .expect("reset the password");
}

async fn deactivate(db: &rg_db::DatabaseConnection, user_id: i64) {
    rg_db::ops::user_ops::update_by_id(db, user_id, None, None, None, Some(false))
        .await
        .expect("deactivate user")
        .expect("registered user must exist");
}

/// The registered key keeps matching after deactivation — what must change is
/// that the match no longer buys a session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deactivating_an_account_rejects_its_ssh_key() {
    let h = harness("ssh_deact_key").await;

    let key = || PrivateKeyWithHashAlg::new(h.client_key.clone(), None);

    let mut before = h.server.connect().await;
    assert!(
        before
            .authenticate_publickey("git", key())
            .await
            .unwrap()
            .success(),
        "baseline: a registered key authenticates while the account is active"
    );

    deactivate(&h.db, h.user_id).await;

    let mut after = h.server.connect().await;
    assert!(
        !after
            .authenticate_publickey("git", key())
            .await
            .unwrap()
            .success(),
        "SSH key of a deactivated account still authenticates"
    );

    h.server.abort();
}

/// A bot answers to a person, so its key stops with that person
/// (card_9a450a31eb2d).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_key_of_a_bot_stops_with_its_owner() {
    let h = harness("ssh_bot_key").await;
    let keeper = rg_db::ops::user_ops::create_user(
        &h.db,
        "bot-keeper",
        "bot-keeper@example.test",
        "unused",
        "Bot Keeper",
    )
    .await
    .expect("create the person behind the bot");
    h.db.execute_raw(Statement::from_string(
        h.db.get_database_backend(),
        format!(
            "UPDATE users SET bot_owner_id = {} WHERE id = {}",
            keeper.id, h.user_id
        ),
    ))
    .await
    .expect("make the key's account a bot");
    let key = || PrivateKeyWithHashAlg::new(h.client_key.clone(), None);

    let mut before = h.server.connect().await;
    assert!(
        before
            .authenticate_publickey("git", key())
            .await
            .unwrap()
            .success(),
        "baseline: the key of a bot authenticates while its owner stands"
    );

    deactivate(&h.db, keeper.id).await;

    let mut after = h.server.connect().await;
    assert!(
        !after
            .authenticate_publickey("git", key())
            .await
            .unwrap()
            .success(),
        "the key of a bot whose owner is disabled still authenticates"
    );

    h.server.abort();
}

/// A matching key is not yet an authenticated identity. The fingerprint lookup
/// does not read the owner; retirement or physical deletion committed since
/// the key last worked is caught by the owner finalizer that follows it, and
/// neither outcome may produce `Auth::Accept`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ssh_key_losing_to_retirement_or_delete_is_rejected() {
    for (index, delete) in [false, true].into_iter().enumerate() {
        let h = harness(&format!("ssh_key_lifecycle_{index}")).await;
        let key = || PrivateKeyWithHashAlg::new(h.client_key.clone(), None);

        let mut baseline = h.server.connect().await;
        assert!(
            baseline
                .authenticate_publickey("git", key())
                .await
                .expect("baseline public-key exchange")
                .success(),
            "baseline: a registered key must authenticate"
        );

        h.db.execute_raw(Statement::from_string(
            h.db.get_database_backend(),
            if delete {
                format!("DELETE FROM users WHERE id = {}", h.user_id)
            } else {
                format!(
                    "UPDATE users SET deleted_at = CURRENT_TIMESTAMP, \
                     updated_at = CURRENT_TIMESTAMP WHERE id = {}",
                    h.user_id
                )
            },
        ))
        .await
        .expect("retire or delete the SSH key owner");

        let mut losing = h.server.connect().await;
        assert!(
            !losing
                .authenticate_publickey("git", key())
                .await
                .expect("raced public-key exchange")
                .success(),
            "SSH published Auth::Accept after key-owner finalization lost"
        );
        h.server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deactivating_an_account_rejects_its_ssh_password() {
    let h = harness("ssh_deact_pw").await;

    let mut before = h.server.connect().await;
    assert!(
        before
            .authenticate_password("ssh_deact_pw", PASSWORD)
            .await
            .unwrap()
            .success(),
        "baseline: the password authenticates while the account is active"
    );

    deactivate(&h.db, h.user_id).await;

    let mut after = h.server.connect().await;
    assert!(
        !after
            .authenticate_password("ssh_deact_pw", PASSWORD)
            .await
            .unwrap()
            .success(),
        "SSH password auth of a deactivated account still succeeds"
    );

    h.server.abort();
}

/// The connection the departing developer already has open.
///
/// `authenticate_publickey` runs once; every `git push`/`git fetch` after it is
/// another `exec` on the same connection, and multiplexing (`ControlMaster`) or
/// a held `ssh -N` makes "the same connection" last for days. Until the exec
/// path re-read the account, deactivation reached this session never.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deactivating_an_account_stops_execs_on_an_open_connection() {
    let h = harness("ssh_deact_live").await;

    let mut session = h.server.connect().await;
    assert!(
        session
            .authenticate_publickey(
                "git",
                PrivateKeyWithHashAlg::new(h.client_key.clone(), None)
            )
            .await
            .unwrap()
            .success(),
        "baseline: the key authenticates while the account is active"
    );
    assert!(
        upload_pack_allowed(&session, &h.username).await,
        "baseline: the account may read its own repository over this connection"
    );

    deactivate(&h.db, h.user_id).await;

    assert!(
        !upload_pack_allowed(&session, &h.username).await,
        "a deactivated account kept serving git over the connection it already had"
    );

    h.server.abort();
}

/// Put retirement/DELETE inside the final owner check of an exec on a
/// connection which has already authenticated. Every repository/key proof has
/// succeeded by then; only a real final lifecycle boundary can stop the stale
/// identity from starting upload-pack.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retirement_or_delete_wins_open_ssh_exec_owner_finalization() {
    for (index, delete) in [false, true].into_iter().enumerate() {
        let h = harness(&format!("ssh_exec_lifecycle_{index}")).await;
        let mut session = h.server.connect().await;
        assert!(
            session
                .authenticate_publickey(
                    "git",
                    PrivateKeyWithHashAlg::new(h.client_key.clone(), None)
                )
                .await
                .expect("authenticate the baseline SSH connection")
                .success(),
            "baseline: the key must authenticate while its owner stands"
        );
        assert!(
            upload_pack_allowed(&session, &h.username).await,
            "baseline: a healthy owner must pass the exec finalizer"
        );

        h.db.execute_raw(Statement::from_string(
            h.db.get_database_backend(),
            if delete {
                format!("DELETE FROM users WHERE id = {}", h.user_id)
            } else {
                format!(
                    "UPDATE users SET deleted_at = CURRENT_TIMESTAMP, \
                     updated_at = CURRENT_TIMESTAMP WHERE id = {}",
                    h.user_id
                )
            },
        ))
        .await
        .expect("retire or delete the SSH key owner");

        assert!(
            !upload_pack_allowed(&session, &h.username).await,
            "SSH published a positive exec verdict after owner lifecycle loss"
        );

        let owner = rg_db::ops::user_ops::find_by_id(&h.db, h.user_id)
            .await
            .expect("read SSH exec owner after lifecycle loss");
        if delete {
            assert!(
                owner.is_none(),
                "physical SSH exec owner deletion did not happen"
            );
        } else {
            assert!(
                owner
                    .expect("retirement keeps the SSH exec owner row")
                    .deleted_at
                    .is_some(),
                "SSH exec owner retirement did not happen"
            );
        }

        h.server.abort();
    }
}

/// Deleting the key is the other half of offboarding, and it has the same gap:
/// the fingerprint was resolved once, at authentication, and the session went
/// on speaking for a key row that no longer exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_the_ssh_key_stops_execs_on_the_connection_it_opened() {
    let h = harness("ssh_key_revoked").await;

    let mut session = h.server.connect().await;
    assert!(
        session
            .authenticate_publickey(
                "git",
                PrivateKeyWithHashAlg::new(h.client_key.clone(), None)
            )
            .await
            .unwrap()
            .success(),
        "baseline: the key authenticates while it is registered"
    );
    assert!(
        upload_pack_allowed(&session, &h.username).await,
        "baseline: the key may read the repository over this connection"
    );

    assert!(
        rg_db::ops::ssh_key_ops::delete_by_id(&h.db, h.ssh_key_id)
            .await
            .expect("delete the SSH key"),
        "the delete reported no rows — the rest of this test would prove nothing"
    );

    assert!(
        !upload_pack_allowed(&session, &h.username).await,
        "a deleted SSH key kept serving git over the connection it had opened"
    );

    h.server.abort();
}

/// A deploy key opens a repository, and a personal one belongs to somebody:
/// while they are disabled the key opens nothing, and it does again after
/// (card_82e3cceb8c8e). One of an organization's repository goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deploy_key_of_a_personal_repository_stops_with_its_owner() {
    let h = harness("ssh_deploy_owner").await;

    let repo = rg_core::repo::service::find_repo_by_owner_name(&h.db, &h.username, REPO)
        .await
        .unwrap()
        .expect("the fixture repository");
    let deploy_private = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let openssh = deploy_private.public_key().to_openssh().unwrap();
    let fingerprint = rg_core::auth::ssh_key::fingerprint_from_openssh(&openssh).unwrap();
    rg_db::ops::deploy_key_ops::create(
        &h.db,
        rg_db::entities::deploy_key::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(repo.id),
            created_by_id: Set(Some(h.user_id)),
            title: Set("integration test".to_string()),
            public_key: Set(openssh),
            fingerprint: Set(fingerprint),
            read_only: Set(true),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .unwrap();

    let deploy_private = Arc::new(deploy_private);
    let mut session = h.server.connect().await;
    assert!(
        session
            .authenticate_publickey("git", PrivateKeyWithHashAlg::new(deploy_private, None))
            .await
            .unwrap()
            .success(),
        "baseline: a registered deploy key authenticates"
    );
    assert!(
        upload_pack_allowed(&session, &h.username).await,
        "baseline: a read-only deploy key may fetch its repository"
    );

    let org = rg_db::ops::org_ops::create_org(&h.db, "guild", None, None, h.user_id, "public")
        .await
        .expect("create an organization");
    let owner_is = |active: bool| {
        rg_db::ops::user_ops::update_by_id(&h.db, h.user_id, None, None, None, Some(active))
    };

    owner_is(false).await.expect("disable the owner");
    assert!(
        !upload_pack_allowed(&session, &h.username).await,
        "a deploy key opened the personal repository of a disabled account"
    );
    owner_is(true).await.expect("enable the owner");
    assert!(
        upload_pack_allowed(&session, &h.username).await,
        "the deploy key did not come back with the owner"
    );

    h.db.execute_raw(Statement::from_string(
        h.db.get_database_backend(),
        format!(
            "UPDATE repositories SET org_id = {} WHERE id = {}",
            org.id, repo.id
        ),
    ))
    .await
    .expect("give the repository to the organization");
    let repositories = h._dir.path().join("repos");
    std::fs::rename(repositories.join(&h.username), repositories.join("guild"))
        .expect("move it on disk");
    owner_is(false).await.expect("disable the owner again");
    assert!(
        upload_pack_allowed(&session, "guild").await,
        "a deploy key of an organization's repository stopped with one of its members"
    );

    h.server.abort();
}

/// A deploy key is the same story with no account behind it: the key row *is*
/// the identity, so revoking it has to reach the connection it opened. The
/// session used to carry a copy of the key's repository and its read-only flag,
/// taken at authentication and never looked at again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_deploy_key_stops_execs_on_the_connection_it_opened() {
    let h = harness("ssh_deploy_revoked").await;

    let repo = rg_core::repo::service::find_repo_by_owner_name(&h.db, &h.username, REPO)
        .await
        .unwrap()
        .expect("the fixture repository");
    let deploy_private = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let openssh = deploy_private.public_key().to_openssh().unwrap();
    let fingerprint = rg_core::auth::ssh_key::fingerprint_from_openssh(&openssh).unwrap();
    let deploy_key = rg_db::ops::deploy_key_ops::create(
        &h.db,
        rg_db::entities::deploy_key::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(repo.id),
            created_by_id: Set(Some(h.user_id)),
            title: Set("integration test".to_string()),
            public_key: Set(openssh),
            fingerprint: Set(fingerprint),
            read_only: Set(true),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .unwrap();

    let deploy_private = Arc::new(deploy_private);
    let mut session = h.server.connect().await;
    assert!(
        session
            .authenticate_publickey("git", PrivateKeyWithHashAlg::new(deploy_private, None))
            .await
            .unwrap()
            .success(),
        "baseline: a registered deploy key authenticates"
    );
    assert!(
        upload_pack_allowed(&session, &h.username).await,
        "baseline: a read-only deploy key may fetch its repository"
    );

    assert!(
        rg_db::ops::deploy_key_ops::delete_by_id(&h.db, None, deploy_key.id)
            .await
            .expect("delete the deploy key"),
        "the delete reported no rows — the rest of this test would prove nothing"
    );

    assert!(
        !upload_pack_allowed(&session, &h.username).await,
        "a deleted deploy key kept serving git over the connection it had opened"
    );

    h.server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn soft_deleted_repository_revokes_its_deploy_key_on_new_and_existing_connections() {
    let h = harness("ssh_repo_deploy_retired").await;
    let repo = rg_core::repo::service::find_repo_by_owner_name(&h.db, &h.username, REPO)
        .await
        .unwrap()
        .expect("the fixture repository");
    let deploy_private = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let openssh = deploy_private.public_key().to_openssh().unwrap();
    let fingerprint = rg_core::auth::ssh_key::fingerprint_from_openssh(&openssh).unwrap();
    rg_db::ops::deploy_key_ops::create(
        &h.db,
        rg_db::entities::deploy_key::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(repo.id),
            created_by_id: Set(Some(h.user_id)),
            title: Set("retired repository".to_string()),
            public_key: Set(openssh),
            fingerprint: Set(fingerprint.clone()),
            read_only: Set(true),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .unwrap();

    let deploy_private = Arc::new(deploy_private);
    let mut existing = h.server.connect().await;
    assert!(existing
        .authenticate_publickey(
            "git",
            PrivateKeyWithHashAlg::new(deploy_private.clone(), None),
        )
        .await
        .unwrap()
        .success());
    assert!(upload_pack_allowed(&existing, &h.username).await);

    assert_eq!(
        rg_db::ops::repo_ops::soft_delete_unless_mirror_syncing(
            &h.db,
            repo.id,
            chrono::Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER,
        )
        .await
        .unwrap(),
        rg_db::ops::repo_ops::RepositoryRetirement::Deleted,
    );
    assert!(
        rg_db::ops::deploy_key_ops::find_by_fingerprint(&h.db, &fingerprint)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !upload_pack_allowed(&existing, &h.username).await,
        "an existing connection still serves git after repository retirement"
    );

    let mut new_session = h.server.connect().await;
    assert!(
        !new_session
            .authenticate_publickey("git", PrivateKeyWithHashAlg::new(deploy_private, None))
            .await
            .unwrap()
            .success(),
        "a new SSH session accepted a deploy key whose repository was deleted"
    );
    h.server.abort();
}

/// The reason somebody resets a password is that somebody else has it.
///
/// The web session was closed by `session_version` the day it was introduced,
/// but SSH kept its own copy of "who authenticated": the connection the
/// attacker was holding went on serving `git-upload-pack` for as long as they
/// held it, which under `ControlMaster` is until the socket is closed. Nothing
/// visible changes in the database except that one counter, so this is the
/// whole of what the exec path had to learn to read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resetting_the_password_stops_execs_on_the_password_session_it_ended() {
    let h = harness("ssh_pw_reset_live").await;

    let mut session = h.server.connect().await;
    assert!(
        session
            .authenticate_password("ssh_pw_reset_live", PASSWORD)
            .await
            .unwrap()
            .success(),
        "baseline: the password authenticates before the reset"
    );
    assert!(
        upload_pack_allowed(&session, &h.username).await,
        "baseline: the account may read its own repository over this connection"
    );

    reset_password(&h.db, h.user_id, "Kp4!vNsy2Qd").await;

    assert!(
        !upload_pack_allowed(&session, &h.username).await,
        "a password session kept serving git over the connection it had opened after the password was reset"
    );

    h.server.abort();
}

/// Logout is the same act with a narrower reason: the machine is not yours.
///
/// `POST /users/logout` bumps the same counter — that is what makes it a
/// server-side end of session rather than a cookie deletion — so an SSH
/// connection authenticated by password before it must stop being served too.
/// Left alone, "log out of everything" would quietly mean "everything except
/// the thing that can push".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logging_out_stops_execs_on_the_password_session_it_ended() {
    let h = harness("ssh_pw_logout_live").await;

    let mut session = h.server.connect().await;
    assert!(
        session
            .authenticate_password("ssh_pw_logout_live", PASSWORD)
            .await
            .unwrap()
            .success(),
        "baseline: the password authenticates before the logout"
    );
    assert!(
        upload_pack_allowed(&session, &h.username).await,
        "baseline: the account may read its own repository over this connection"
    );

    // The primitive the logout handler calls; the HTTP half of the same act is
    // covered in `rg-http/tests/integration/password_reset_mfa_tests.rs`.
    rg_db::ops::user_ops::invalidate_sessions(&h.db, h.user_id)
        .await
        .expect("revoke the account's sessions");

    assert!(
        !upload_pack_allowed(&session, &h.username).await,
        "a password session kept serving git over the connection it had opened after logout"
    );

    h.server.abort();
}

/// The written-down half of the policy, so it cannot drift into an accident.
///
/// A registered SSH key survives a password change on purpose: it is a standing
/// credential, revoked by deleting it (proved above) or by deactivating the
/// account (proved above), and the alternative — every reset re-keying every
/// laptop and CI runner — is what people work around by never resetting.
/// `invalidate_sessions` records the same decision for personal access tokens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resetting_the_password_leaves_a_key_session_alone() {
    let h = harness("ssh_pw_reset_key").await;

    let mut session = h.server.connect().await;
    assert!(
        session
            .authenticate_publickey(
                "git",
                PrivateKeyWithHashAlg::new(h.client_key.clone(), None)
            )
            .await
            .unwrap()
            .success(),
        "baseline: the key authenticates before the reset"
    );
    assert!(
        upload_pack_allowed(&session, &h.username).await,
        "baseline: the key may read the repository over this connection"
    );

    reset_password(&h.db, h.user_id, "Kp4!vNsy2Qd").await;

    assert!(
        upload_pack_allowed(&session, &h.username).await,
        "a password reset cut off a session that authenticated with an SSH key, which is a durable credential of its own"
    );

    h.server.abort();
}
