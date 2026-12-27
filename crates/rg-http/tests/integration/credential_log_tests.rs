//! What a client puts where its name belongs may be its token: `docker login`
//! takes one there, and people paste the wrong thing into a form. No such name
//! reaches the server log or the login history (card_9a9460eaaa32).
//!
//! The server runs on the current-thread runtime of the test, so the subscriber
//! of this thread sees what its requests log.

use sea_orm::{ConnectionTrait, EntityTrait};

use crate::common::{register_full, spawn_test_app_with_db};
use crate::transport_access_log_tests::CapturedLogs;

fn token() -> String {
    rg_core::auth::access_token::generate_access_token()
}

fn capture() -> (CapturedLogs, tracing::subscriber::DefaultGuard) {
    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .finish();
    (logs, tracing::subscriber::set_default(subscriber))
}

/// The captured log, which must hold `line` and must not hold `secret`.
fn assert_logged_without(logs: &CapturedLogs, line: &str, secret: &str) {
    let logged = logs.lines().join("\n");
    assert!(logged.contains(line), "no `{line}` in: {logged}");
    assert!(
        !logged.contains(secret),
        "the token is in the log: {logged}"
    );
}

/// Each step of the registry's sign-in fails in turn.
#[tokio::test]
async fn a_token_given_as_the_registry_name_is_not_logged_when_the_database_fails() {
    for broken in ["the token", "the account", "the password"] {
        let (base, db) = spawn_test_app_with_db().await;
        let (_, user_id) = register_full(&base, "logged", "logged@example.com").await;
        let token = token();
        let fault = match broken {
            "the token" => "ALTER TABLE access_tokens RENAME TO gone".to_string(),
            "the account" => "ALTER TABLE users RENAME TO gone".to_string(),
            _ => format!(
                "UPDATE users SET username = '{token}', password_hash = 'no hash' WHERE id = {user_id}"
            ),
        };
        db.execute_unprepared(&fault).await.unwrap();

        let (logs, _guard) = capture();
        let answer = reqwest::Client::new()
            .get(format!("{base}/v2/auth/token?service=registry"))
            .basic_auth(&token, Some("not-the-password"))
            .send()
            .await
            .unwrap();
        assert!(answer.status().is_server_error(), "{broken}: {answer:?}");
        assert_logged_without(&logs, "registry basic auth could not be evaluated", &token);
    }
}

#[tokio::test]
async fn a_token_typed_as_the_login_is_not_logged_when_its_check_fails() {
    let (base, db) = spawn_test_app_with_db().await;
    let (_, user_id) = register_full(&base, "logged", "logged@example.com").await;
    let token = token();
    db.execute_unprepared(&format!(
        "UPDATE users SET username = '{token}', password_hash = 'no hash' WHERE id = {user_id}"
    ))
    .await
    .unwrap();

    let (logs, _guard) = capture();
    let answer = reqwest::Client::new()
        .post(format!("{base}/api/v1/users/login"))
        .json(&serde_json::json!({ "login": token, "password": "Qz7$wRtm" }))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 500);
    assert_logged_without(&logs, "cannot verify the password", &token);
}

/// `docker login` repeats the name in the query, and `npm logout` puts the token
/// into the path. The log has both of every request.
#[tokio::test]
async fn a_token_in_the_address_of_a_request_is_not_logged() {
    let (base, _db) = spawn_test_app_with_db().await;
    let token = token();
    let client = reqwest::Client::new();

    let (logs, _guard) = capture();
    let refused = client
        .get(format!(
            "{base}/v2/auth/token?account={token}&service=registry"
        ))
        .basic_auth(&token, Some("not-the-password"))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 401);
    assert_logged_without(&logs, "service=registry", &token);

    let unknown = client
        .delete(format!(
            "{base}/api/v1/repos/alice/app/packages/npm/-/user/token/{token}"
        ))
        .send()
        .await
        .unwrap();
    assert!(unknown.status().is_client_error(), "{unknown:?}");
    assert_logged_without(&logs, "/packages/npm/-/user/token/", &token);
}

/// The login history shows an administrator what was typed as the name.
#[tokio::test]
async fn a_token_given_as_the_name_is_not_kept_in_the_login_history() {
    let (base, db) = spawn_test_app_with_db().await;
    let (session, _) = register_full(&base, "logged", "logged@example.com").await;
    let client = reqwest::Client::new();

    for name in [token().as_str(), session.as_str(), "nobody_here"] {
        let refused = client
            .get(format!("{base}/v2/auth/token?service=registry"))
            .basic_auth(name, Some("not-the-password"))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), 401);
        let refused = client
            .post(format!("{base}/api/v1/users/login"))
            .json(&serde_json::json!({ "login": name, "password": "not-the-password" }))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), 401);
    }

    let kept: Vec<String> = rg_db::ops::login_log_ops::Entity::find()
        .all(&db)
        .await
        .unwrap()
        .into_iter()
        .filter(|attempt| !attempt.success)
        .map(|attempt| attempt.username)
        .collect();
    assert_eq!(
        kept,
        [
            "[redacted]",
            "[redacted]",
            "[redacted]",
            "[redacted]",
            "nobody_here",
            "nobody_here",
        ]
    );
}
