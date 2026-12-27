//! What an account can do about itself, and how an administrator hands one
//! over — over real HTTP, through the production route table.
//!
//! * card_ca894e30ac80 — change the password (other sessions out, tokens
//!   kept), edit the profile, upload a picture, move to another address,
//!   delete the account.
//! * card_9f18b657580b — with registration closed and no identity provider,
//!   an administrator creates the account; its first sign-in has to replace
//!   the password the administrator chose, and so does a reset.
//! * card_45f98ab2fe1a — `verify-email` registration answers a taken and a
//!   free address identically, and creates the account only from the link.

use reqwest::StatusCode;
use rg_core::user::registration::RegistrationMode;
use sea_orm::{EntityTrait, PaginatorTrait};

use crate::common::{register_full, register_user, spawn_test_app_with_overrides, StateOverrides};

const PW: &str = "Qz7$wRtm";

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

async fn login(base: &str, login: &str, password: &str) -> (StatusCode, serde_json::Value) {
    let resp = client()
        .post(format!("{base}/api/v1/users/login"))
        .json(&serde_json::json!({ "login": login, "password": password }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    (status, resp.json().await.unwrap_or(serde_json::Value::Null))
}

async fn me_status(base: &str, token: &str) -> StatusCode {
    client()
        .get(format!("{base}/api/v1/users/me"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .status()
}

/// An SMTP relay nobody listens on: mail is "configured", nothing arrives.
fn unreachable_smtp() -> rg_core::email::SmtpConfig {
    rg_core::email::SmtpConfig::new("127.0.0.1", 9, "mailer", "secret", "noreply@example.com")
}

// ── card_ca894e30ac80 ────────────────────────────────────────────────────

/// The acceptance: changing the password signs every other session out, the
/// session that changed it continues on the token it is handed, and the
/// account's personal access tokens keep working.
#[tokio::test]
async fn a_password_change_signs_other_sessions_out_and_keeps_tokens() {
    let (base, _db) = spawn_test_app_with_overrides(StateOverrides::default()).await;
    let first = register_user(&base, "alice", "alice@example.com", PW).await;
    let (_, second) = login(&base, "alice", PW).await;
    let second = second["token"].as_str().unwrap().to_string();
    let pat: serde_json::Value = client()
        .post(format!("{base}/api/v1/users/tokens"))
        .bearer_auth(&first)
        .json(&serde_json::json!({ "name": "ci", "scopes": "repo" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pat = pat["token"].as_str().unwrap().to_string();
    let created = client()
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&first)
        .json(&serde_json::json!({ "name": "notes", "private": true }))
        .send()
        .await
        .unwrap();
    assert!(created.status().is_success(), "{}", created.status());
    let pat_reads_repo = |pat: String| {
        let base = base.clone();
        async move {
            client()
                .get(format!("{base}/api/v1/repos/alice/notes"))
                .bearer_auth(pat)
                .send()
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(pat_reads_repo(pat.clone()).await, StatusCode::OK);

    let changed = client()
        .put(format!("{base}/api/v1/users/me/password"))
        .bearer_auth(&first)
        .json(&serde_json::json!({ "current_password": PW, "new_password": "N3w$ecret!" }))
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), StatusCode::OK);
    let changed: serde_json::Value = changed.json().await.unwrap();
    let fresh = changed["token"].as_str().unwrap();

    assert_eq!(me_status(&base, &first).await, StatusCode::UNAUTHORIZED);
    assert_eq!(me_status(&base, &second).await, StatusCode::UNAUTHORIZED);
    assert_eq!(me_status(&base, fresh).await, StatusCode::OK);
    assert_eq!(
        pat_reads_repo(pat.clone()).await,
        StatusCode::OK,
        "a PAT outlives the change"
    );

    assert_eq!(login(&base, "alice", PW).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(login(&base, "alice", "N3w$ecret!").await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_password_change_needs_the_current_password() {
    let (base, _db) = spawn_test_app_with_overrides(StateOverrides::default()).await;
    let token = register_user(&base, "bob", "bob@example.com", PW).await;
    let refused = client()
        .put(format!("{base}/api/v1/users/me/password"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "current_password": "wrong", "new_password": "N3w$ecret!" }))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(me_status(&base, &token).await, StatusCode::OK);
}

#[tokio::test]
async fn the_profile_is_edited_and_cleared_by_its_owner() {
    let (base, _db) = spawn_test_app_with_overrides(StateOverrides::default()).await;
    let token = register_user(&base, "carol", "carol@example.com", PW).await;
    let saved: serde_json::Value = client()
        .patch(format!("{base}/api/v1/users/me"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "display_name": " Carol ", "bio": "builds things" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved["display_name"], "Carol");
    assert_eq!(saved["bio"], "builds things");

    let cleared = client()
        .patch(format!("{base}/api/v1/users/me"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "bio": null }))
        .send()
        .await
        .unwrap();
    assert_eq!(cleared.status(), StatusCode::OK);
    let cleared: serde_json::Value = cleared.json().await.unwrap();
    assert_eq!(
        cleared["display_name"], "Carol",
        "an absent key is left alone"
    );
    assert!(cleared["bio"].is_null());

    let too_long = client()
        .patch(format!("{base}/api/v1/users/me"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "display_name": "x".repeat(256) }))
        .send()
        .await
        .unwrap();
    assert_eq!(too_long.status(), StatusCode::BAD_REQUEST);
}

/// A picture is stored under the type its bytes are, served with `nosniff`,
/// and anything that is not one of the accepted images is refused — an SVG
/// above all, which is a document that can run script.
#[tokio::test]
async fn an_avatar_is_served_as_the_image_its_bytes_are() {
    let (base, _db) = spawn_test_app_with_overrides(StateOverrides::default()).await;
    let token = register_user(&base, "dave", "dave@example.com", PW).await;
    let png = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 32]].concat();

    let uploaded = client()
        .put(format!("{base}/api/v1/users/me/avatar"))
        .bearer_auth(&token)
        .header("content-type", "text/html")
        .body(png.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(uploaded.status(), StatusCode::OK);
    let url = uploaded.json::<serde_json::Value>().await.unwrap()["avatar_url"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(url.starts_with("/api/v1/avatars/dave?v="), "{url}");

    let served = client().get(format!("{base}{url}")).send().await.unwrap();
    assert_eq!(served.status(), StatusCode::OK);
    assert_eq!(served.headers()["content-type"], "image/png");
    assert_eq!(served.headers()["x-content-type-options"], "nosniff");
    let policies = served.headers().get_all("content-security-policy");
    assert!(
        policies
            .iter()
            .any(|policy| policy == "default-src 'none'; sandbox"),
        "{:?}",
        served.headers()
    );
    assert_eq!(served.bytes().await.unwrap().as_ref(), png.as_slice());

    let svg = client()
        .put(format!("{base}/api/v1/users/me/avatar"))
        .bearer_auth(&token)
        .body(r#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#)
        .send()
        .await
        .unwrap();
    assert_eq!(svg.status(), StatusCode::BAD_REQUEST);

    let removed = client()
        .delete(format!("{base}/api/v1/users/me/avatar"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    let gone = client().get(format!("{base}{url}")).send().await.unwrap();
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
}

/// An account deletes itself with its password — and the instance's only
/// administrator cannot, or nobody could administer it afterwards.
#[tokio::test]
async fn an_account_deletes_itself_but_not_the_last_administrator() {
    let (base, db) = spawn_test_app_with_overrides(StateOverrides::default()).await;
    let founder = register_user(&base, "founder", "founder@example.com", PW).await;
    let leaver = register_user(&base, "leaver", "leaver@example.com", PW).await;

    let last_admin = client()
        .delete(format!("{base}/api/v1/users/me"))
        .bearer_auth(&founder)
        .json(&serde_json::json!({ "password": PW }))
        .send()
        .await
        .unwrap();
    assert_eq!(last_admin.status(), StatusCode::CONFLICT);

    let wrong = client()
        .delete(format!("{base}/api/v1/users/me"))
        .bearer_auth(&leaver)
        .json(&serde_json::json!({ "password": "wrong" }))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

    let deleted = client()
        .delete(format!("{base}/api/v1/users/me"))
        .bearer_auth(&leaver)
        .json(&serde_json::json!({ "password": PW }))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    assert!(rg_db::ops::user_ops::find_by_username(&db, "leaver")
        .await
        .unwrap()
        .is_none());
    assert_eq!(login(&base, "leaver", PW).await.0, StatusCode::UNAUTHORIZED);
}

/// Without outbound mail there is no way to prove a new address, so the
/// change is refused out loud rather than applied unproved.
#[tokio::test]
async fn an_address_change_needs_mail_to_confirm_it() {
    let (base, _db) = spawn_test_app_with_overrides(StateOverrides::default()).await;
    let token = register_user(&base, "erin", "erin@example.com", PW).await;
    let refused = client()
        .post(format!("{base}/api/v1/users/me/email"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "email": "erin@new.example", "password": PW }))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::CONFLICT);
}

/// With mail, the address changes only once the link is followed.
#[tokio::test]
async fn an_address_moves_when_its_link_is_followed() {
    let (base, db) = spawn_test_app_with_overrides(StateOverrides {
        smtp_config: Some(unreachable_smtp()),
        external_url: Some("https://git.example.test".to_string()),
        ..Default::default()
    })
    .await;
    let (token, user_id) = register_full(&base, "frank", "frank@example.com").await;
    let asked = client()
        .post(format!("{base}/api/v1/users/me/email"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "email": "frank@new.example", "password": PW }))
        .send()
        .await
        .unwrap();
    assert_eq!(asked.status(), StatusCode::ACCEPTED);
    let user = rg_db::ops::user_ops::find_by_id(&db, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        user.email, "frank@example.com",
        "nothing moves before the link"
    );
    assert_eq!(
        user.email_verified_at, None,
        "an address typed into an open registration is not proved"
    );

    // The token itself only ever leaves in the mail; re-issue the pending row
    // with one this test knows, the way the request above wrote it.
    let token_hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"known-token"));
    let proved = rg_db::ops::user_ops::find_by_id(&db, user_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        rg_db::ops::email_confirmation_ops::replace_pending_email_change(
            &db,
            &proved,
            "frank@new.example",
            &token_hash,
            chrono::Utc::now() + chrono::Duration::hours(1),
        )
        .await
        .unwrap()
    );
    let confirmed = client()
        .post(format!("{base}/api/v1/users/verify-email"))
        .json(&serde_json::json!({ "token": "known-token" }))
        .send()
        .await
        .unwrap();
    assert_eq!(confirmed.status(), StatusCode::OK);
    let user = rg_db::ops::user_ops::find_by_id(&db, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user.email, "frank@new.example");
    assert!(
        user.email_verified_at.is_some(),
        "the followed link proved the new address"
    );

    let again = client()
        .post(format!("{base}/api/v1/users/verify-email"))
        .json(&serde_json::json!({ "token": "known-token" }))
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::BAD_REQUEST, "a link works once");
}

// ── card_9f18b657580b ────────────────────────────────────────────────────

/// The acceptance: registration closed, no identity provider — the
/// administrator creates the account, its holder signs in and has to choose
/// a password before anything opens.
#[tokio::test]
async fn an_administrator_adds_a_colleague_to_a_closed_instance() {
    let (base, _db) = spawn_test_app_with_overrides(StateOverrides {
        registration: Some(RegistrationMode::Closed),
        ..Default::default()
    })
    .await;
    // The first account on an empty instance is admitted and is its admin.
    let admin = register_user(&base, "root", "root@example.com", PW).await;
    let closed = client()
        .post(format!("{base}/api/v1/users/register"))
        .json(
            &serde_json::json!({ "username": "gina", "email": "gina@example.com", "password": PW }),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(closed.status(), StatusCode::FORBIDDEN);

    let created = client()
        .post(format!("{base}/api/v1/admin/users"))
        .bearer_auth(&admin)
        .json(&serde_json::json!({ "username": "gina", "email": "gina@example.com" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let created: serde_json::Value = created.json().await.unwrap();
    let temporary = created["temporary_password"].as_str().unwrap().to_string();
    assert_eq!(created["user"]["username"], "gina");

    // The handed-over password opens no session.
    let (status, body) = login(&base, "gina", &temporary).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["password_change_required"], true);
    assert_eq!(body["token"], "");

    // Nor any other door: the registry's Basic login says why.
    let registry = client()
        .get(format!("{base}/v2/auth/token?service=plombir-git"))
        .basic_auth("gina", Some(&temporary))
        .send()
        .await
        .unwrap();
    assert_eq!(registry.status(), StatusCode::UNAUTHORIZED);
    assert!(registry.text().await.unwrap().contains("administrator"));

    // A weak replacement is refused and changes nothing.
    let weak = client()
        .post(format!("{base}/api/v1/users/password/initial"))
        .json(
            &serde_json::json!({ "login": "gina", "password": temporary, "new_password": "short" }),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(weak.status(), StatusCode::BAD_REQUEST);

    let chosen = client()
        .post(format!("{base}/api/v1/users/password/initial"))
        .json(&serde_json::json!({
            "login": "gina",
            "password": temporary,
            "new_password": "G1na$own",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(chosen.status(), StatusCode::OK);
    let chosen: serde_json::Value = chosen.json().await.unwrap();
    assert_eq!(
        me_status(&base, chosen["token"].as_str().unwrap()).await,
        StatusCode::OK
    );

    assert_eq!(
        login(&base, "gina", &temporary).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, body) = login(&base, "gina", "G1na$own").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("password_change_required").is_none());

    // Once replaced, there is nothing left to replace.
    let nothing_pending = client()
        .post(format!("{base}/api/v1/users/password/initial"))
        .json(&serde_json::json!({ "login": "gina", "password": "G1na$own", "new_password": "An0ther$pw" }))
        .send()
        .await
        .unwrap();
    assert_eq!(nothing_pending.status(), StatusCode::CONFLICT);
}

/// A reset by an administrator signs the account out everywhere and owes a
/// password change at the next sign-in, like a new account.
#[tokio::test]
async fn an_administrator_reset_signs_out_and_owes_a_change() {
    let (base, _db) = spawn_test_app_with_overrides(StateOverrides::default()).await;
    let admin = register_user(&base, "root", "root@example.com", PW).await;
    let (holder, holder_id) = register_full(&base, "hank", "hank@example.com").await;

    let own = client()
        .post(format!("{base}/api/v1/admin/users/1/password-reset"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert_eq!(
        own.status(),
        StatusCode::BAD_REQUEST,
        "not the administrator's own"
    );

    let reset = client()
        .post(format!(
            "{base}/api/v1/admin/users/{holder_id}/password-reset"
        ))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), StatusCode::OK);
    let temporary = reset.json::<serde_json::Value>().await.unwrap()["temporary_password"]
        .as_str()
        .unwrap()
        .to_string();

    assert_eq!(me_status(&base, &holder).await, StatusCode::UNAUTHORIZED);
    assert_eq!(login(&base, "hank", PW).await.0, StatusCode::UNAUTHORIZED);
    let (_, body) = login(&base, "hank", &temporary).await;
    assert_eq!(body["password_change_required"], true);

    let not_admin = client()
        .post(format!(
            "{base}/api/v1/admin/users/{holder_id}/password-reset"
        ))
        .bearer_auth(&holder)
        .send()
        .await
        .unwrap();
    assert!(
        not_admin.status() == StatusCode::UNAUTHORIZED
            || not_admin.status() == StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn an_administrator_cannot_create_a_taken_name() {
    let (base, _db) = spawn_test_app_with_overrides(StateOverrides::default()).await;
    let admin = register_user(&base, "root", "root@example.com", PW).await;
    for body in [
        serde_json::json!({ "username": "root", "email": "other@example.com" }),
        serde_json::json!({ "username": "other", "email": "root@example.com" }),
    ] {
        let taken = client()
            .post(format!("{base}/api/v1/admin/users"))
            .bearer_auth(&admin)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(taken.status(), StatusCode::CONFLICT, "{body}");
    }
    let reserved = client()
        .post(format!("{base}/api/v1/admin/users"))
        .bearer_auth(&admin)
        .json(&serde_json::json!({ "username": "settings", "email": "s@example.com" }))
        .send()
        .await
        .unwrap();
    assert_eq!(reserved.status(), StatusCode::BAD_REQUEST);
}

// ── card_c478c7987695 ────────────────────────────────────────────────────

/// One mailbox, written four other ways. Mail to any of them reaches
/// `root@example.com`, so none of them may hold an account of its own.
const OTHER_SPELLINGS: [&str; 4] = [
    "Root <root@example.com>",
    "\"Root, Jr.\" <root@example.com>",
    " root@example.com",
    "Root@Example.COM",
];

#[tokio::test]
async fn one_mailbox_cannot_hold_two_accounts_however_it_is_written() {
    let (base, db) = spawn_test_app_with_overrides(StateOverrides::default()).await;
    let admin = register_user(&base, "root", "root@example.com", PW).await;

    for (index, email) in OTHER_SPELLINGS.into_iter().enumerate() {
        let (status, body) = register(&base, &format!("twin{index}"), email).await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "registration took {email:?}: {}",
            String::from_utf8_lossy(&body)
        );
        let created = client()
            .post(format!("{base}/api/v1/admin/users"))
            .bearer_auth(&admin)
            .json(&serde_json::json!({ "username": format!("made{index}"), "email": email }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            created.status(),
            StatusCode::CONFLICT,
            "an administrator created a second account for {email:?}"
        );
    }
    assert_eq!(
        rg_db::entities::user::Entity::find()
            .count(&db)
            .await
            .unwrap(),
        1
    );
}

/// The address is kept bare, in lower case and without the spaces around it,
/// and its owner signs in however they type it.
#[tokio::test]
async fn an_address_is_kept_and_found_in_one_spelling() {
    let (base, db) = spawn_test_app_with_overrides(StateOverrides::default()).await;
    let (status, _) = register(&base, "nora", " Nora@Example.COM ").await;
    assert_eq!(status, StatusCode::CREATED);
    let nora = rg_db::ops::user_ops::find_by_username(&db, "nora")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(nora.email, "nora@example.com");

    for typed in ["nora@example.com", "NORA@example.com", " Nora@Example.com"] {
        assert_eq!(login(&base, typed, PW).await.0, StatusCode::OK, "{typed:?}");
    }

    // A name around the address is not an address.
    let (status, _) = register(&base, "otto", "Otto <otto@example.com>").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

// ── card_3c13f24b88ab ────────────────────────────────────────────────────

/// Two accounts of one mailbox, the way the upgrade to one spelling leaves
/// them: `holder` has the address, `older` still has it as `Twin@Example.com`.
/// Returns the older account's id and session.
async fn twins(base: &str, db: &sea_orm::DatabaseConnection) -> (i64, String) {
    register_user(base, "holder", "twin@example.com", PW).await;
    let (token, older) = register_full(base, "older", "older@example.com").await;
    set_address(db, older, "Twin@Example.com").await;
    (older, token)
}

/// Write an address as an earlier release stored it.
async fn set_address(db: &sea_orm::DatabaseConnection, user_id: i64, email: &str) {
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
    let mut user = account(db, user_id).await.into_active_model();
    user.email = Set(email.to_string());
    user.update(db).await.unwrap();
}

async fn account(db: &sea_orm::DatabaseConnection, user_id: i64) -> rg_db::entities::user::Model {
    rg_db::ops::user_ops::find_by_id(db, user_id)
        .await
        .unwrap()
        .unwrap()
}

/// What waits to be confirmed by a link: `(purpose, account)`, notices aside.
async fn pending_links(db: &sea_orm::DatabaseConnection) -> Vec<(String, Option<i64>)> {
    use rg_db::entities::email_confirmation::{Entity, PURPOSE_NOTICE};
    let links = Entity::find().all(db).await.unwrap();
    links
        .into_iter()
        .filter(|link| link.purpose != PURPOSE_NOTICE)
        .map(|link| (link.purpose, link.user_id))
        .collect()
}

async fn ask_to_move(base: &str, token: &str, email: &str) -> StatusCode {
    client()
        .post(format!("{base}/api/v1/users/me/email"))
        .bearer_auth(token)
        .json(&serde_json::json!({ "email": email, "password": PW }))
        .send()
        .await
        .unwrap()
        .status()
}

async fn follow(base: &str, link: &str) -> StatusCode {
    client()
        .post(format!("{base}/api/v1/users/verify-email"))
        .json(&serde_json::json!({ "token": link }))
        .send()
        .await
        .unwrap()
        .status()
}

/// Issue `user_id` a link to `email` whose token this test knows.
async fn link_to_move(db: &sea_orm::DatabaseConnection, user_id: i64, email: &str, link: &str) {
    let token_hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(link.as_bytes()));
    let written = rg_db::ops::email_confirmation_ops::replace_pending_email_change(
        db,
        &account(db, user_id).await,
        email,
        &token_hash,
        chrono::Utc::now() + chrono::Duration::hours(1),
    )
    .await
    .unwrap();
    assert!(written);
}

/// When the account that holds the address moves away or is deleted, the
/// mailbox still belongs to the one that kept the older spelling: nobody else
/// gets it, and that one may write it the usual way.
#[tokio::test]
async fn a_mailbox_stays_taken_by_an_account_with_an_older_spelling_of_it() {
    for deleted in [false, true] {
        let (base, db) = spawn_test_app_with_overrides(StateOverrides {
            smtp_config: Some(unreachable_smtp()),
            external_url: Some("https://git.example.test".to_string()),
            ..Default::default()
        })
        .await;
        let admin = register_user(&base, "root", "root@example.com", PW).await;
        let (stranger, stranger_id) =
            register_full(&base, "stranger", "stranger@example.com").await;
        let (older_id, older) = twins(&base, &db).await;
        let holder = rg_db::ops::user_ops::find_by_username(&db, "holder")
            .await
            .unwrap()
            .unwrap();
        if deleted {
            rg_db::ops::user_ops::delete_by_id(&db, holder.id)
                .await
                .unwrap();
        } else {
            set_address(&db, holder.id, "moved@example.com").await;
        }

        let (status, _) = register(&base, "third", "twin@example.com").await;
        assert_eq!(status, StatusCode::CONFLICT, "deleted: {deleted}");
        let created = client()
            .post(format!("{base}/api/v1/admin/users"))
            .bearer_auth(&admin)
            .json(&serde_json::json!({ "username": "made", "email": "twin@example.com" }))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CONFLICT, "deleted: {deleted}");

        // Each registration above was mailed a link to its own address.
        rg_db::entities::email_confirmation::Entity::delete_many()
            .exec(&db)
            .await
            .unwrap();
        // The answer does not say that the address is taken; the owner is
        // written to instead, and no link goes out.
        assert_eq!(
            ask_to_move(&base, &stranger, "twin@example.com").await,
            StatusCode::ACCEPTED
        );
        assert!(pending_links(&db).await.is_empty(), "deleted: {deleted}");
        // Nor does a link help that was mailed while the address looked free.
        link_to_move(&db, stranger_id, "twin@example.com", "stranger-link").await;
        assert_eq!(follow(&base, "stranger-link").await, StatusCode::CONFLICT);
        assert_eq!(
            account(&db, stranger_id).await.email,
            "stranger@example.com"
        );

        // The mail above keeps the address quiet for a while.
        rg_db::entities::email_confirmation::Entity::delete_many()
            .exec(&db)
            .await
            .unwrap();
        assert_eq!(
            ask_to_move(&base, &older, "twin@example.com").await,
            StatusCode::ACCEPTED
        );
        assert_eq!(
            pending_links(&db).await,
            [("email_change".to_string(), Some(older_id))],
            "its own older spelling stood in the way"
        );
        link_to_move(&db, older_id, "twin@example.com", "older-link").await;
        assert_eq!(follow(&base, "older-link").await, StatusCode::OK);
        assert_eq!(account(&db, older_id).await.email, "twin@example.com");
    }
}

/// Where registration waits for a link it answers the same for every address,
/// so the refusal shows in what is written, and when a link is followed.
#[tokio::test]
async fn no_registration_link_opens_a_mailbox_held_under_an_older_spelling() {
    let (base, db) = spawn_test_app_with_overrides(verify_email_instance()).await;
    let (_, root) = register_full(&base, "root", "root@example.com").await;
    set_address(&db, root, "Root@Example.com").await;

    let free = register(&base, "ivan", "ivan@example.com").await;
    rg_db::entities::email_confirmation::Entity::delete_many()
        .exec(&db)
        .await
        .unwrap();
    assert_eq!(register(&base, "jill", "root@example.com").await, free);
    assert!(pending_links(&db).await.is_empty());

    let token_hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"jill-link"));
    let password_hash = rg_core::auth::password::hash_password(PW).await.unwrap();
    rg_db::ops::email_confirmation_ops::replace_pending_registration(
        &db,
        "root@example.com",
        "jill",
        &password_hash,
        &token_hash,
        chrono::Utc::now() + chrono::Duration::hours(1),
    )
    .await
    .unwrap();
    assert_eq!(follow(&base, "jill-link").await, StatusCode::CONFLICT);
}

// ── card_45f98ab2fe1a ────────────────────────────────────────────────────

fn verify_email_instance() -> StateOverrides {
    StateOverrides {
        registration: Some(RegistrationMode::VerifyEmail),
        smtp_config: Some(unreachable_smtp()),
        external_url: Some("https://git.example.test".to_string()),
        ..Default::default()
    }
}

async fn register(base: &str, username: &str, email: &str) -> (StatusCode, Vec<u8>) {
    let resp = client()
        .post(format!("{base}/api/v1/users/register"))
        .json(&serde_json::json!({ "username": username, "email": email, "password": PW }))
        .send()
        .await
        .unwrap();
    (resp.status(), resp.bytes().await.unwrap().to_vec())
}

/// The acceptance: a taken address and a free one get the same status and the
/// same body, and neither creates an account until the link is followed.
#[tokio::test]
async fn a_taken_and_a_free_address_get_the_same_answer() {
    let (base, db) = spawn_test_app_with_overrides(verify_email_instance()).await;
    // The bootstrap account is created at once, mail or no mail.
    register_user(&base, "root", "root@example.com", PW).await;
    let accounts = rg_db::entities::user::Entity::find()
        .count(&db)
        .await
        .unwrap();

    let free = register(&base, "ivan", "ivan@example.com").await;
    let taken = register(&base, "jill", "root@example.com").await;
    assert_eq!(free.0, StatusCode::ACCEPTED);
    assert_eq!(
        free, taken,
        "the answer must not say whether the address has an account"
    );
    assert_eq!(
        rg_db::entities::user::Entity::find()
            .count(&db)
            .await
            .unwrap(),
        accounts,
        "nothing exists before the address is proved"
    );

    // A username is public, and refused out loud as on every other door.
    let (status, _) = register(&base, "root", "someone@example.com").await;
    assert_eq!(status, StatusCode::CONFLICT);
}

/// Following the link creates the account the registration described, signed
/// in; the link is spent by doing so.
#[tokio::test]
async fn the_link_creates_the_account() {
    let (base, db) = spawn_test_app_with_overrides(verify_email_instance()).await;
    register_user(&base, "root", "root@example.com", PW).await;
    assert_eq!(
        register(&base, "kate", "kate@example.com").await.0,
        StatusCode::ACCEPTED
    );

    // Re-issue the pending row with a token this test knows.
    let token_hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"kate-link"));
    let password_hash = rg_core::auth::password::hash_password(PW).await.unwrap();
    rg_db::ops::email_confirmation_ops::replace_pending_registration(
        &db,
        "kate@example.com",
        "kate",
        &password_hash,
        &token_hash,
        chrono::Utc::now() + chrono::Duration::hours(1),
    )
    .await
    .unwrap();

    let confirmed = client()
        .post(format!("{base}/api/v1/users/verify-email"))
        .json(&serde_json::json!({ "token": "kate-link" }))
        .send()
        .await
        .unwrap();
    assert_eq!(confirmed.status(), StatusCode::CREATED);
    let body: serde_json::Value = confirmed.json().await.unwrap();
    assert_eq!(body["username"], "kate");
    assert_eq!(
        me_status(&base, body["token"].as_str().unwrap()).await,
        StatusCode::OK
    );
    assert_eq!(login(&base, "kate", PW).await.0, StatusCode::OK);
    let user = rg_db::ops::user_ops::find_by_username(&db, "kate")
        .await
        .unwrap()
        .unwrap();
    assert!(
        !user.is_admin,
        "only the bootstrap account is an administrator"
    );
    assert!(
        user.email_verified_at.is_some(),
        "an account created by its confirmation link has a proved address"
    );
}

/// An account that was created is in the audit log, also when the server could
/// not sign it in afterwards and answered with an error.
#[tokio::test]
async fn an_account_whose_first_sign_in_failed_is_in_the_audit_log() {
    use sea_orm::{ColumnTrait as _, ConnectionTrait as _, QueryFilter as _};

    for by_link in [false, true] {
        let overrides = if by_link {
            verify_email_instance()
        } else {
            StateOverrides::default()
        };
        let (base, db) = spawn_test_app_with_overrides(overrides).await;
        register_user(&base, "root", "root@example.com", PW).await;
        db.execute_unprepared(
            "CREATE TRIGGER refuse_browsers BEFORE INSERT ON known_browsers \
             BEGIN SELECT RAISE(ABORT, 'no browser is remembered'); END",
        )
        .await
        .unwrap();

        let answer = if by_link {
            let password_hash = rg_core::auth::password::hash_password(PW).await.unwrap();
            rg_db::ops::email_confirmation_ops::replace_pending_registration(
                &db,
                "kate@example.com",
                "kate",
                &password_hash,
                &hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"kate-link")),
                chrono::Utc::now() + chrono::Duration::hours(1),
            )
            .await
            .unwrap();
            follow(&base, "kate-link").await
        } else {
            register(&base, "kate", "kate@example.com").await.0
        };
        assert_eq!(answer, StatusCode::INTERNAL_SERVER_ERROR);

        let kate = rg_db::ops::user_ops::find_by_username(&db, "kate")
            .await
            .unwrap()
            .expect("the account is there");
        use rg_db::entities::audit_log;
        let lines = audit_log::Entity::find()
            .filter(audit_log::Column::Action.eq("user.register"))
            .filter(audit_log::Column::ResourceId.eq(kate.id))
            .count(&db)
            .await
            .unwrap();
        assert_eq!(lines, 1, "by a link: {by_link}");
    }
}

/// So is a password a reset link replaced: the old one is gone by then.
#[tokio::test]
async fn a_password_reset_whose_sign_in_failed_is_in_the_audit_log() {
    use rg_db::entities::audit_log;
    use sea_orm::{ColumnTrait as _, ConnectionTrait as _, QueryFilter as _};

    let (base, db) = spawn_test_app_with_overrides(StateOverrides::default()).await;
    register_user(&base, "kate", "kate@example.com", PW).await;
    let kate = rg_db::ops::user_ops::find_by_username(&db, "kate")
        .await
        .unwrap()
        .expect("the account is there");
    rg_db::ops::password_reset_token_ops::create(
        &db,
        kate.id,
        &hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"kate-reset")),
        chrono::Utc::now() + chrono::Duration::minutes(15),
    )
    .await
    .unwrap();
    db.execute_unprepared(
        "CREATE TRIGGER refuse_browsers BEFORE INSERT ON known_browsers \
         BEGIN SELECT RAISE(ABORT, 'no browser is remembered'); END",
    )
    .await
    .unwrap();

    let answer = client()
        .post(format!("{base}/api/v1/users/reset-password"))
        .json(&serde_json::json!({ "token": "kate-reset", "new_password": "Rr1!replaced-by-the-link" }))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let after = rg_db::ops::user_ops::find_by_id(&db, kate.id)
        .await
        .unwrap()
        .expect("the account is there");
    assert_ne!(
        after.password_hash, kate.password_hash,
        "the password was replaced"
    );
    let lines = audit_log::Entity::find()
        .filter(audit_log::Column::Action.eq("user.reset_password"))
        .filter(audit_log::Column::ResourceId.eq(kate.id))
        .count(&db)
        .await
        .unwrap();
    assert_eq!(lines, 1);
}

// ── card_2296f052332b ────────────────────────────────────────────────────

/// An account whose address was only typed — an open registration — proves it
/// by a mailed link: the link marks `email_verified_at`, a second request is
/// refused as needless, and a link that outlived an address change proves
/// nothing. Without outbound mail the instance says so instead of pretending.
#[tokio::test]
async fn an_existing_account_proves_its_address_by_a_link() {
    let (base, _db) = spawn_test_app_with_overrides(StateOverrides::default()).await;
    let token = register_user(&base, "nomail", "nomail@example.com", PW).await;
    let refused = client()
        .post(format!("{base}/api/v1/users/me/email/verify"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        StatusCode::CONFLICT,
        "no outbound mail, no proof — the instance's state, not the caller's rights"
    );

    let (base, db) = spawn_test_app_with_overrides(StateOverrides {
        smtp_config: Some(unreachable_smtp()),
        external_url: Some("https://git.example.test".to_string()),
        ..Default::default()
    })
    .await;
    let (token, user_id) = register_full(&base, "olga", "olga@example.com").await;
    let me = |token: String| {
        let base = base.clone();
        async move {
            client()
                .get(format!("{base}/api/v1/users/me"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        }
    };
    assert!(
        me(token.clone()).await["email_verified_at"].is_null(),
        "an open registration's address is not proved"
    );
    let asked = client()
        .post(format!("{base}/api/v1/users/me/email/verify"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(asked.status(), StatusCode::ACCEPTED);
    let pending = rg_db::entities::email_confirmation::Entity::find()
        .all(&db)
        .await
        .unwrap()
        .into_iter()
        .filter(|row| {
            row.user_id == Some(user_id)
                && row.purpose == rg_db::entities::email_confirmation::PURPOSE_EMAIL_VERIFY
        })
        .count();
    assert_eq!(pending, 1, "the request recorded one live link");

    // A link for an address the account has since left proves nothing.
    let stale_hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"stale-link"));
    rg_db::ops::email_confirmation_ops::replace_pending_email_verification(
        &db,
        user_id,
        "olga@old.example",
        &stale_hash,
        chrono::Utc::now() + chrono::Duration::hours(1),
    )
    .await
    .unwrap();
    let stale = client()
        .post(format!("{base}/api/v1/users/verify-email"))
        .json(&serde_json::json!({ "token": "stale-link" }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert!(me(token.clone()).await["email_verified_at"].is_null());

    // The token only ever leaves in the mail; re-issue the row with a known one.
    let token_hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"olga-link"));
    rg_db::ops::email_confirmation_ops::replace_pending_email_verification(
        &db,
        user_id,
        "olga@example.com",
        &token_hash,
        chrono::Utc::now() + chrono::Duration::hours(1),
    )
    .await
    .unwrap();
    let confirmed = client()
        .post(format!("{base}/api/v1/users/verify-email"))
        .json(&serde_json::json!({ "token": "olga-link" }))
        .send()
        .await
        .unwrap();
    assert_eq!(confirmed.status(), StatusCode::OK);
    let body: serde_json::Value = confirmed.json().await.unwrap();
    assert_eq!(body["email_verified"], true);
    assert!(
        me(token.clone()).await["email_verified_at"].is_string(),
        "the followed link proved the address"
    );

    let again = client()
        .post(format!("{base}/api/v1/users/me/email/verify"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        again.status(),
        StatusCode::BAD_REQUEST,
        "a proved address needs no new link"
    );
}

/// Whoever replaces the administrator's password through a mailed link has
/// chosen their own, and owes nothing more: the registry and sudo take it, and
/// a login opens a session (card_efd87ae9f1f0; SSH is held by
/// `rg-ssh/tests/integration/ssh_mfa_password_tests.rs`). The next temporary
/// password is owed a change again.
#[tokio::test]
async fn a_password_chosen_through_a_mailed_link_is_owed_no_change() {
    use sha2::Digest as _;

    let (base, db) = spawn_test_app_with_overrides(StateOverrides::default()).await;
    let admin = register_user(&base, "root", "root@example.com", PW).await;
    let (_, holder_id) = register_full(&base, "hank", "hank@example.com").await;
    let reset_by_the_administrator = || async {
        let reset = client()
            .post(format!(
                "{base}/api/v1/admin/users/{holder_id}/password-reset"
            ))
            .bearer_auth(&admin)
            .send()
            .await
            .unwrap();
        assert_eq!(reset.status(), StatusCode::OK);
        reset.json::<serde_json::Value>().await.unwrap()["temporary_password"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let registry = |password: String| async {
        client()
            .get(format!("{base}/v2/auth/token?service=plombir-git"))
            .basic_auth("hank", Some(password))
            .send()
            .await
            .unwrap()
            .status()
    };
    let temporary = reset_by_the_administrator().await;
    assert_eq!(registry(temporary).await, StatusCode::UNAUTHORIZED);

    // The link itself only ever leaves the server by mail.
    let link = "raw-token-of-the-mailed-link";
    rg_db::ops::password_reset_token_ops::create(
        &db,
        holder_id,
        &hex::encode(sha2::Sha256::digest(link.as_bytes())),
        chrono::Utc::now() + chrono::Duration::minutes(15),
    )
    .await
    .unwrap();
    let own = "H4nk$own";
    let reset = client()
        .post(format!("{base}/api/v1/users/reset-password"))
        .json(&serde_json::json!({ "token": link, "new_password": own }))
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), StatusCode::OK);
    let session = reset.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    let sudo = client()
        .post(format!("{base}/api/v1/users/me/sudo"))
        .bearer_auth(&session)
        .json(&serde_json::json!({ "password": own }))
        .send()
        .await
        .unwrap();
    let sudo = (sudo.status(), sudo.text().await.unwrap());
    let docker = registry(own.to_string()).await;
    let (status, body) = login(&base, "hank", own).await;
    assert_eq!(
        (sudo.0, docker, status),
        (StatusCode::OK, StatusCode::OK, StatusCode::OK),
        "sudo, docker login, web login: {}",
        sudo.1
    );
    assert!(body.get("password_change_required").is_none(), "{body}");
    assert_ne!(body["token"], "");

    let temporary = reset_by_the_administrator().await;
    let (_, body) = login(&base, "hank", &temporary).await;
    assert_eq!(body["password_change_required"], true);
    assert_eq!(registry(temporary).await, StatusCode::UNAUTHORIZED);
}
