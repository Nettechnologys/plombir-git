//! card_05245ed87f97: a locked account answers a passkey login the way a bad
//! signature is answered.
//!
//! `login_finish` read `locked_until` before `finish_authentication` and said
//! `401 account is temporarily locked`. `login_start` hands out the challenge
//! cookie for a username alone, so the lock state of every account with a
//! passkey was readable without any secret. The password door already reads
//! the lock only after the hash verifies; this is the passkey half.
//!
//! Unlike the other passkey suites this one drives a *verified* assertion. A
//! software authenticator is a P-256 key: the stored credential is the
//! `Passkey` JSON `webauthn-rs` would have produced at registration, and the
//! assertion is authenticator data plus client data signed the way a browser's
//! authenticator signs them. Without a real signature the test could only show
//! that a bad assertion is refused — which says nothing about what a *good*
//! one on a locked account is told.

use base64::Engine as _;
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature, SigningKey};
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, Set};
use sha2::{Digest, Sha256};

use crate::common::{register_full, spawn_test_app_with_db};

const RP_ID: &str = "localhost";
const ORIGIN: &str = "http://localhost";
const CREDENTIAL_ID: &[u8] = b"lockout-test-credential";

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn authenticator() -> SigningKey {
    SigningKey::from_bytes(&[7u8; 32].into()).expect("a valid P-256 scalar")
}

/// The credential as `webauthn-rs` stores a user-verified, device-bound passkey
/// registered with `none` attestation and a zero counter.
fn stored_passkey(key: &SigningKey) -> String {
    let point = key.verifying_key().to_encoded_point(false);
    let passkey = serde_json::json!({
        "cred": {
            "cred_id": b64(CREDENTIAL_ID),
            "cred": {
                "type_": "ES256",
                "key": {"EC_EC2": {
                    "curve": "SECP256R1",
                    "x": b64(point.x().expect("uncompressed x")),
                    "y": b64(point.y().expect("uncompressed y")),
                }},
            },
            "counter": 0,
            "transports": null,
            "user_verified": true,
            "backup_eligible": false,
            "backup_state": false,
            "registration_policy": "required",
            "extensions": {},
            "attestation": {"data": "None", "metadata": "None"},
            "attestation_format": "none",
        }
    })
    .to_string();
    // Proved here rather than at the first login: a fixture the server cannot
    // parse is skipped as corrupt, and the login would fail for that reason.
    rg_core::auth::webauthn::passkey_from_json(&passkey).expect("the fixture is a Passkey");
    passkey
}

/// `POST /login/start` for `username`: the challenge and the cookie it is sealed in.
async fn start(base: &str, username: &str) -> (Vec<u8>, String) {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/users/passkeys/login/start"))
        // WebAuthn RP ids must be domains; the test host is a bare IP.
        .header(reqwest::header::HOST, RP_ID)
        .json(&serde_json::json!({"username": username}))
        .send()
        .await
        .expect("login/start");
    assert_eq!(response.status(), 200, "the login ceremony did not start");
    let cookie = response
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .expect("a ceremony cookie")
        .to_str()
        .expect("text")
        .split(';')
        .next()
        .expect("a cookie value")
        .to_string();
    let body: serde_json::Value = response.json().await.expect("json");
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(
            body["publicKey"]["challenge"]
                .as_str()
                .expect("a challenge"),
        )
        .expect("the challenge is url-safe base64");
    (challenge, cookie)
}

/// An assertion over `challenge`, signed by `key` (or garbage when `genuine` is false).
fn assertion(key: &SigningKey, challenge: &[u8], counter: u32, genuine: bool) -> serde_json::Value {
    let mut authenticator_data = Sha256::digest(RP_ID.as_bytes()).to_vec();
    // User present + user verified; not backup-eligible, as stored.
    authenticator_data.push(0x01 | 0x04);
    authenticator_data.extend_from_slice(&counter.to_be_bytes());
    let client_data = serde_json::json!({
        "type": "webauthn.get",
        "challenge": b64(challenge),
        "origin": ORIGIN,
        "crossOrigin": false,
    })
    .to_string();
    let mut signed = authenticator_data.clone();
    signed.extend_from_slice(&Sha256::digest(client_data.as_bytes()));
    let signature: Signature = key.sign(&signed);
    let mut signature = signature.to_der().as_bytes().to_vec();
    if !genuine {
        let last = signature.len() - 1;
        signature[last] ^= 0xff;
    }
    serde_json::json!({
        "id": b64(CREDENTIAL_ID),
        "rawId": b64(CREDENTIAL_ID),
        "type": "public-key",
        "response": {
            "authenticatorData": b64(&authenticator_data),
            "clientDataJSON": b64(client_data.as_bytes()),
            "signature": b64(&signature),
            "userHandle": null,
        },
        "extensions": {},
    })
}

async fn finish(base: &str, cookie: &str, assertion: &serde_json::Value) -> (u16, String) {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/users/passkeys/login/finish"))
        .header(reqwest::header::HOST, RP_ID)
        .header(reqwest::header::COOKIE, cookie)
        .json(assertion)
        .send()
        .await
        .expect("login/finish");
    (
        response.status().as_u16(),
        response.text().await.expect("body"),
    )
}

/// The refusal as a caller could compare two of them: everything but the
/// per-request id every error envelope carries.
fn comparable(body: &str) -> serde_json::Value {
    let mut body: serde_json::Value = serde_json::from_str(body).expect("a JSON error body");
    body["error"]
        .as_object_mut()
        .expect("an error envelope")
        .remove("request_id");
    body
}

async fn set_lock(db: &rg_db::DatabaseConnection, user_id: i64, locked: bool) {
    let mut user = rg_db::entities::user::Entity::find_by_id(user_id)
        .one(db)
        .await
        .expect("query")
        .expect("the user")
        .into_active_model();
    user.locked_until = Set(locked.then(|| chrono::Utc::now() + chrono::Duration::hours(1)));
    user.update(db).await.expect("set the lock");
}

#[tokio::test]
async fn an_operator_reset_after_assertion_storage_prevents_login_and_step_up() {
    use sea_orm::{ColumnTrait, ConnectionTrait, PaginatorTrait, QueryFilter, Statement};
    for reauthenticate in [false, true] {
        let (base, db) = spawn_test_app_with_db().await;
        let (session, id) = register_full(&base, "pk-reset", "pk-reset@example.test").await;
        let before = rg_db::ops::user_ops::find_by_id(&db, id)
            .await
            .unwrap()
            .unwrap();
        let key = authenticator();
        rg_db::ops::passkey_credential_ops::create(
            &db,
            id,
            &b64(CREDENTIAL_ID),
            &stored_passkey(&key),
            "reset fixture",
            RP_ID,
        )
        .await
        .unwrap();
        let count_successes = || async {
            rg_db::entities::login_log::Entity::find()
                .filter(rg_db::entities::login_log::Column::UserId.eq(id))
                .filter(rg_db::entities::login_log::Column::Success.eq(true))
                .count(&db)
                .await
                .unwrap()
        };
        let successes = count_successes().await;
        let notices = crate::notification_browser_tests::count(&db, id).await;
        // The cryptographic assertion is valid and its CAS write succeeds. This
        // models reset committing just after that write, before login finalizes.
        db.execute_raw(Statement::from_string(db.get_database_backend(), format!(
            "CREATE TRIGGER reset_after_counter AFTER UPDATE OF passkey ON passkey_credentials WHEN NEW.user_id = {id} BEGIN UPDATE users SET session_version = session_version + 1, mfa_enabled = 0, totp_secret = NULL WHERE id = {id}; DELETE FROM passkey_credentials WHERE user_id = {id}; END"
        ))).await.unwrap();
        let client = reqwest::Client::new();
        let mut request = client
            .post(format!("{base}/api/v1/users/passkeys/login/start"))
            .header(reqwest::header::HOST, RP_ID)
            .json(&serde_json::json!({"username":"pk-reset", "reauthenticate":reauthenticate}));
        if reauthenticate {
            request = request.bearer_auth(&session);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200);
        let cookie = response
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let body: serde_json::Value = response.json().await.unwrap();
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(body["publicKey"]["challenge"].as_str().unwrap())
            .unwrap();
        let mut request = client
            .post(format!("{base}/api/v1/users/passkeys/login/finish"))
            .header(reqwest::header::HOST, RP_ID)
            .header(reqwest::header::COOKIE, cookie)
            .json(&assertion(&key, &challenge, 1, true));
        if reauthenticate {
            request = request.bearer_auth(&session);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 401, "reauth={reauthenticate}");
        assert!(!response
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|v| v.starts_with("plombir_git_token=") && !v.starts_with("plombir_git_token=;")));
        let body: serde_json::Value = response.json().await.unwrap();
        assert!(body.get("token").is_none());
        let after = rg_db::ops::user_ops::find_by_id(&db, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after.session_version,
            before.session_version + 1,
            "fixture must actually reset the account"
        );
        assert_eq!(after.last_login_at, before.last_login_at);
        assert!(rg_db::ops::passkey_credential_ops::list_by_user(&db, id)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(count_successes().await, successes);
        assert_eq!(
            crate::notification_browser_tests::count(&db, id).await,
            notices
        );
    }
}

#[tokio::test]
async fn a_locked_account_answers_a_genuine_assertion_as_it_answers_a_forged_one() {
    let (base, db) = spawn_test_app_with_db().await;
    let (_, user_id) = register_full(&base, "pk-locked", "pk-locked@example.com").await;
    let key = authenticator();
    rg_db::ops::passkey_credential_ops::create(
        &db,
        user_id,
        &b64(CREDENTIAL_ID),
        &stored_passkey(&key),
        "software key",
        RP_ID,
    )
    .await
    .expect("register the passkey");
    set_lock(&db, user_id, true).await;

    let (challenge, cookie) = start(&base, "pk-locked").await;
    let forged = finish(&base, &cookie, &assertion(&key, &challenge, 1, false)).await;
    let (challenge, cookie) = start(&base, "pk-locked").await;
    let untouched = crate::maintenance_mode_tests::rows_besides_the_login_log(&db).await;
    let genuine = finish(&base, &cookie, &assertion(&key, &challenge, 1, true)).await;
    assert_eq!(
        crate::maintenance_mode_tests::rows_besides_the_login_log(&db).await,
        untouched,
        "a sign-in the lock refused was written"
    );

    assert_eq!(forged.0, 401, "a forged assertion: {}", forged.1);
    assert_eq!(
        (genuine.0, comparable(&genuine.1)),
        (forged.0, comparable(&forged.1)),
        "a locked account told a genuine assertion apart from a forged one"
    );
    assert!(
        !genuine.1.contains("locked"),
        "the refusal names the lock: {}",
        genuine.1
    );

    // The same key and the same shape of assertion sign the account in once
    // the lock is gone — so the refusal above was the lock, read after the
    // signature verified, and not a fixture the server could not verify.
    set_lock(&db, user_id, false).await;
    let (challenge, cookie) = start(&base, "pk-locked").await;
    let (status, body) = finish(&base, &cookie, &assertion(&key, &challenge, 2, true)).await;
    assert_eq!(status, 200, "the unlocked login failed: {body}");
}

/// A second browser may carry a cookie invalidated by a logout elsewhere.
/// It must still be able to complete a fresh, genuinely signed assertion.
#[tokio::test]
async fn passkey_login_replaces_a_revoked_cookie_with_a_current_session() {
    let (base, db) = spawn_test_app_with_db().await;
    let (old_token, user_id) =
        register_full(&base, "pk-recovery", "pk-recovery@example.test").await;
    let key = authenticator();
    rg_db::ops::passkey_credential_ops::create(
        &db,
        user_id,
        &b64(CREDENTIAL_ID),
        &stored_passkey(&key),
        "software key",
        RP_ID,
    )
    .await
    .unwrap();
    let (challenge, ceremony_cookie) = start(&base, "pk-recovery").await;
    // Revoke the browser's existing session while its platform prompt is open.
    rg_db::ops::user_ops::invalidate_sessions(&db, user_id)
        .await
        .unwrap();
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/api/v1/users/passkeys/login/finish"))
        .header(reqwest::header::HOST, RP_ID)
        .header(
            reqwest::header::COOKIE,
            format!("plombir_git_token={old_token}; {ceremony_cookie}"),
        )
        .json(&assertion(&key, &challenge, 1, true))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let cookies = response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect::<Vec<_>>();
    let sessions = cookies
        .iter()
        .filter(|c| c.starts_with("plombir_git_token="))
        .collect::<Vec<_>>();
    assert_eq!(
        sessions.len(),
        1,
        "a new cookie must not be followed by its deletion"
    );
    assert!(!sessions[0].contains("Max-Age=0"));
    let session_cookie = sessions[0].split(';').next().unwrap();
    let body: serde_json::Value = response.json().await.unwrap();
    let me = client
        .get(format!("{base}/api/v1/users/me"))
        .header(reqwest::header::COOKIE, session_cookie)
        .bearer_auth(body["token"].as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(
        me.status(),
        200,
        "fresh cookie and bearer must survive the standing gate"
    );
    assert_eq!(me.json::<serde_json::Value>().await.unwrap()["id"], user_id);
}

#[tokio::test]
async fn remembered_passkey_choice_is_bound_to_the_verified_ceremony() {
    let (base, db) = spawn_test_app_with_db().await;
    let (_, user_id) = register_full(&base, "pk-remember", "pk-remember@example.test").await;
    rg_db::ops::user_ops::stage_pending_totp_secret(&db, user_id, "fixture-encrypted-factor")
        .await
        .unwrap();
    rg_db::ops::user_ops::enable_mfa_with_backup_codes(&db, user_id, &[])
        .await
        .unwrap();
    let key = authenticator();
    rg_db::ops::passkey_credential_ops::create(
        &db,
        user_id,
        &b64(CREDENTIAL_ID),
        &stored_passkey(&key),
        "key",
        RP_ID,
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();
    for (counter, choice) in [(1, false), (2, true)] {
        let start = client
            .post(format!("{base}/api/v1/users/passkeys/login/start"))
            .header(reqwest::header::HOST, RP_ID)
            .json(&serde_json::json!({"username":"pk-remember","remember_me":choice}))
            .send()
            .await
            .unwrap();
        assert_eq!(start.status(), 200);
        let cookie = start.headers()[reqwest::header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let options: serde_json::Value = start.json().await.unwrap();
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(options["publicKey"]["challenge"].as_str().unwrap())
            .unwrap();
        let mut proof = assertion(&key, &challenge, counter, true);
        proof["remember_me"] = (!choice).into(); // Finish input cannot override the signed start choice.
        let finish = client
            .post(format!("{base}/api/v1/users/passkeys/login/finish"))
            .header(reqwest::header::HOST, RP_ID)
            .header(reqwest::header::COOKIE, cookie)
            .json(&proof)
            .send()
            .await
            .unwrap();
        assert_eq!(finish.status(), 200);
        let cookie = finish.headers()[reqwest::header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(cookie.contains("Max-Age="), choice);
        let body: serde_json::Value = finish.json().await.unwrap();
        let claims =
            rg_core::auth::jwt::validate_token(body["token"].as_str().unwrap(), "test-secret-key")
                .unwrap();
        assert!(
            claims.sudo_covers_mfa(Some("fixture-encrypted-factor"), "test-secret-key"),
            "a user-verified passkey is complete MFA proof"
        );
        assert_eq!(
            rg_core::auth::jwt::validate_token(body["token"].as_str().unwrap(), "test-secret-key")
                .unwrap()
                .remember_me,
            Some(choice)
        );
    }
}

#[tokio::test]
async fn new_device_passkey_completion_and_bound_step_up_are_distinct() {
    let (base, db) = spawn_test_app_with_db().await;
    let (session, id) = register_full(&base, "pk_notice", "pk_notice@example.invalid").await;
    let key = authenticator();
    rg_db::ops::passkey_credential_ops::create(
        &db,
        id,
        &b64(CREDENTIAL_ID),
        &stored_passkey(&key),
        "fixture key",
        RP_ID,
    )
    .await
    .unwrap();
    let before = crate::notification_browser_tests::count(&db, id).await;
    let (challenge, cookie) = start(&base, "pk_notice").await;
    assert_eq!(
        crate::notification_browser_tests::count(&db, id).await,
        before
    );
    assert_eq!(
        finish(&base, &cookie, &assertion(&key, &challenge, 1, true))
            .await
            .0,
        200
    );
    assert_eq!(
        crate::notification_browser_tests::count(&db, id).await,
        before + 1
    );
    let client = reqwest::Client::new();
    let path = format!("{base}/api/v1/users/passkeys/login/start");
    let body = serde_json::json!({"username":"pk_notice","reauthenticate":true});
    assert_eq!(
        client
            .post(&path)
            .header(reqwest::header::HOST, RP_ID)
            .json(&body)
            .send()
            .await
            .unwrap()
            .status(),
        401,
        "client flag cannot suppress a new-login alert without a session"
    );
    let response = client
        .post(&path)
        .header(reqwest::header::HOST, RP_ID)
        .bearer_auth(&session)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let cookie = response
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let body: serde_json::Value = response.json().await.unwrap();
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body["publicKey"]["challenge"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        finish(&base, &cookie, &assertion(&key, &challenge, 2, true))
            .await
            .0,
        401,
        "finish also requires the bound session"
    );
    let response = client
        .post(format!("{base}/api/v1/users/passkeys/login/finish"))
        .header(reqwest::header::HOST, RP_ID)
        .header(reqwest::header::COOKIE, cookie)
        .bearer_auth(&session)
        .json(&assertion(&key, &challenge, 2, true))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    assert_eq!(
        crate::notification_browser_tests::count(&db, id).await,
        before + 1,
        "sudo passkey does not create a new-device event"
    );
}

/// card_87f5f7b8ea29: the passkey door in maintenance mode. It opens for an
/// administrator only, answers a genuine assertion of anybody else as it answers
/// a forged one, and writes nothing for it: the challenge stays unspent.
#[tokio::test]
async fn maintenance_lets_only_an_administrator_in_with_a_passkey() {
    use crate::maintenance_mode_tests::{admin_token, rows_besides_the_login_log, set_maintenance};

    let (base, db) = spawn_test_app_with_db().await;
    let admin = admin_token(&base, &db, "pk-maint-admin").await;
    let (_, user_id) = register_full(&base, "pk-maint", "pk-maint@example.test").await;
    let key = authenticator();
    rg_db::ops::passkey_credential_ops::create(
        &db,
        user_id,
        &b64(CREDENTIAL_ID),
        &stored_passkey(&key),
        "software key",
        RP_ID,
    )
    .await
    .expect("register the passkey");
    assert_eq!(set_maintenance(&base, &admin, true).await.status(), 200);

    let (challenge, cookie) = start(&base, "pk-maint").await;
    let forged = finish(&base, &cookie, &assertion(&key, &challenge, 1, false)).await;
    let (challenge, cookie) = start(&base, "pk-maint").await;
    let genuine = assertion(&key, &challenge, 1, true);
    let untouched = rows_besides_the_login_log(&db).await;
    let refused = finish(&base, &cookie, &genuine).await;
    assert_eq!(rows_besides_the_login_log(&db).await, untouched);
    assert_eq!(refused.0, 503, "{}", refused.1);
    assert!(refused.1.contains("MAINTENANCE_MODE"), "{}", refused.1);
    assert_eq!(
        (forged.0, comparable(&forged.1)),
        (refused.0, comparable(&refused.1)),
        "the door told a genuine assertion from a forged one"
    );

    let mut user = rg_db::entities::user::Entity::find_by_id(user_id)
        .one(&db)
        .await
        .unwrap()
        .unwrap()
        .into_active_model();
    user.is_admin = Set(true);
    user.update(&db).await.unwrap();
    // The refusal spent nothing, so the same challenge lets an administrator in
    // — once.
    let (status, body) = finish(&base, &cookie, &genuine).await;
    assert_eq!(status, 200, "the administrator is locked out: {body}");
    let (status, body) = finish(&base, &cookie, &genuine).await;
    assert_eq!(status, 503, "a challenge was answered twice: {body}");
}
