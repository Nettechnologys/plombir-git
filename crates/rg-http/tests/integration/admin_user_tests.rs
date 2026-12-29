use crate::common::{register_full, spawn_test_app_with_db};
use rg_db::sea_orm::{ConnectionTrait, Statement};

async fn install_retirement_before_user_update(
    db: &rg_db::DatabaseConnection,
    user_id: i64,
    trigger_name: &str,
    columns: &str,
) {
    db.execute_raw(Statement::from_string(
        db.get_database_backend(),
        format!(
            "CREATE TRIGGER {trigger_name} BEFORE UPDATE OF {columns} ON users \
             WHEN OLD.id = {user_id} \
             BEGIN \
                 UPDATE users \
                 SET deleted_at = CURRENT_TIMESTAMP, updated_at = CURRENT_TIMESTAMP \
                 WHERE id = OLD.id; \
                 SELECT RAISE(IGNORE); \
             END"
        ),
    ))
    .await
    .expect("install the competing account retirement");
}

async fn install_delete_before_user_update(
    db: &rg_db::DatabaseConnection,
    user_id: i64,
    trigger_name: &str,
    columns: &str,
) {
    db.execute_raw(Statement::from_string(
        db.get_database_backend(),
        format!(
            "CREATE TRIGGER {trigger_name} BEFORE UPDATE OF {columns} ON users \
             WHEN OLD.id = {user_id} \
             BEGIN \
                 DELETE FROM users WHERE id = OLD.id; \
                 SELECT RAISE(IGNORE); \
             END"
        ),
    ))
    .await
    .expect("install the competing account delete");
}

async fn assert_typed_user_absence(response: reqwest::Response, operation: &str) {
    assert_eq!(
        response.status(),
        reqwest::StatusCode::NOT_FOUND,
        "{operation} did not classify a winning account retirement as typed absence"
    );
    let body = response.text().await.expect("read typed-absence response");
    assert!(
        !body.contains("RecordNotUpdated") && !body.contains("db:"),
        "{operation} leaked a backend-shaped failure: {body}"
    );
}

async fn audit_total(base: &str, admin_token: &str, action: &str) -> i64 {
    let response = reqwest::Client::new()
        .get(format!("{base}/api/v1/admin/audit/logs?action={action}"))
        .bearer_auth(admin_token)
        .send()
        .await
        .expect("list filtered audit events");
    assert_eq!(response.status(), 200);
    response
        .json::<serde_json::Value>()
        .await
        .expect("decode filtered audit events")["total"]
        .as_i64()
        .expect("audit total")
}

async fn promote_user_to_admin(db: &rg_db::DatabaseConnection, user_id: i64) {
    rg_db::ops::user_ops::update_by_id(db, user_id, None, None, Some(true), None)
        .await
        .expect("promote user to admin")
        .expect("registered user must exist");
}

/// A query string the caller was never going to be allowed to send must not be
/// parsed before the caller is turned away.
///
/// `Query<_>` is a `FromRequestParts` and axum runs a handler's arguments left
/// to right, so a gate written as the first statement of the function *body*
/// still runs after the query is deserialized. `?per_page=abc` therefore
/// answered an anonymous caller `400` with serde's complaint — which names the
/// parameter and the type it wanted — instead of `401`.
///
/// The four probes are one argument, not four assertions. The admin's `400` is
/// what makes the anonymous `401` mean something: it shows the deserializer
/// really does reject `abc`, so the denial is the gate having run first rather
/// than a parser that happened to be lenient. The admin's `200` is the live
/// baseline — without it every line here would still pass against a route that
/// had simply stopped working.
#[tokio::test]
async fn admin_users_denies_before_it_parses_the_query() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let url = format!("{base}/api/v1/admin/users?per_page=abc");

    let anon = client.get(&url).send().await.unwrap();
    assert_eq!(
        anon.status(),
        401,
        "an anonymous caller was answered about the query instead of about itself"
    );
    let body = anon.text().await.unwrap();
    assert!(
        !body.contains("per_page") && !body.contains("u64"),
        "the denial handed out the parameter's name or type: {body}"
    );

    let (admin_token, _) = register_full(&base, "founder", "founder@example.com").await;
    let (user_token, _) = register_full(&base, "queryuser", "queryuser@example.com").await;
    let outsider = client
        .get(&url)
        .bearer_auth(&user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        outsider.status(),
        403,
        "a signed-in non-admin was answered about the query instead of about itself"
    );

    let admin = client
        .get(&url)
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        admin.status(),
        400,
        "`per_page=abc` is supposed to be a bad request once you are past the gate — if it \
         is not, the two denials above prove nothing about ordering"
    );

    let alive = client
        .get(format!("{base}/api/v1/admin/users?per_page=5"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        alive.status(),
        200,
        "the route is dead, so every denial above is meaningless"
    );
}

#[tokio::test]
async fn admin_users_list_requires_auth() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{}/api/v1/admin/users", base))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

#[tokio::test]
async fn admin_users_list_requires_admin() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    let (admin_token, _) = register_full(&base, "founder", "founder@example.com").await;
    let (user_token, _) = register_full(&base, "nona", "nona@example.com").await;
    let user_resp = client
        .get(format!("{}/api/v1/admin/users", base))
        .bearer_auth(&user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(user_resp.status(), 403);

    let admin_resp = client
        .get(format!("{}/api/v1/admin/users", base))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(admin_resp.status(), 200);
    let body: serde_json::Value = admin_resp.json().await.unwrap();
    assert_eq!(body["pagination"]["total"], 2);
}

#[tokio::test]
async fn admin_users_get_and_update() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    let (admin_token, admin_id) = register_full(&base, "adminx", "adminx@example.com").await;
    let (_, target_id) = register_full(&base, "target", "target@example.com").await;
    promote_user_to_admin(&db, admin_id).await;

    let get_resp = client
        .get(format!("{}/api/v1/admin/users/{}", base, target_id))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status(), 200);
    let target_body: serde_json::Value = get_resp.json().await.unwrap();
    assert_eq!(target_body["id"], target_id);

    let update_resp = client
        .patch(format!("{}/api/v1/admin/users/{}", base, target_id))
        .bearer_auth(&admin_token)
        .json(&serde_json::json!({
            "display_name": "Target User",
            "bio": "Updated for admin test",
            "is_admin": true,
            "is_active": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(update_resp.status(), 200);
    let updated: serde_json::Value = update_resp.json().await.unwrap();
    assert_eq!(updated["id"], target_id);
    assert_eq!(updated["display_name"], "Target User");
    assert_eq!(updated["is_admin"], true);
    assert_eq!(updated["is_active"], false);

    let missing = client
        .patch(format!("{}/api/v1/admin/users/999999", base))
        .bearer_auth(&admin_token)
        .json(&serde_json::json!({ "display_name": "Missing" }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
}

/// Both triggers run inside the real conditional UPDATE. `RAISE(IGNORE)` keeps
/// the retirement marker (or DELETE) but prevents the outer PATCH assignment,
/// making the lifecycle winner deterministic without a timing race.
#[tokio::test]
async fn admin_user_patch_losing_to_retirement_or_delete_is_404_without_audit() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (admin_token, admin_id) =
        register_full(&base, "patch_race_admin", "patch_race_admin@example.com").await;
    let (_, retiring_id) = register_full(
        &base,
        "patch_retiring_target",
        "patch_retiring_target@example.com",
    )
    .await;
    let (_, deleted_id) = register_full(
        &base,
        "patch_deleted_target",
        "patch_deleted_target@example.com",
    )
    .await;
    promote_user_to_admin(&db, admin_id).await;

    install_retirement_before_user_update(
        &db,
        retiring_id,
        "retire_user_inside_admin_patch",
        "display_name",
    )
    .await;
    let retirement = client
        .patch(format!("{base}/api/v1/admin/users/{retiring_id}"))
        .bearer_auth(&admin_token)
        .json(&serde_json::json!({"display_name": "must not land"}))
        .send()
        .await
        .expect("race admin PATCH against retirement");
    assert_typed_user_absence(retirement, "admin PATCH vs retirement").await;

    let retiring = rg_db::ops::user_ops::find_by_id(&db, retiring_id)
        .await
        .expect("read the retiring target")
        .expect("retirement keeps the row until its storage is retired");
    assert!(retiring.deleted_at.is_some());
    assert_ne!(retiring.display_name.as_deref(), Some("must not land"));

    install_delete_before_user_update(
        &db,
        deleted_id,
        "delete_user_inside_admin_patch",
        "display_name",
    )
    .await;
    let deletion = client
        .patch(format!("{base}/api/v1/admin/users/{deleted_id}"))
        .bearer_auth(&admin_token)
        .json(&serde_json::json!({"display_name": "must not resurrect"}))
        .send()
        .await
        .expect("race admin PATCH against physical delete");
    assert_typed_user_absence(deletion, "admin PATCH vs physical delete").await;
    assert!(
        rg_db::ops::user_ops::find_by_id(&db, deleted_id)
            .await
            .expect("look for the deleted target")
            .is_none(),
        "the losing PATCH resurrected the deleted account"
    );
    assert_eq!(
        audit_total(&base, &admin_token, "admin.update_user").await,
        0,
        "a losing admin PATCH published a success audit event"
    );
}

#[tokio::test]
async fn admin_users_delete_block_self() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    let (admin_token, admin_id) =
        register_full(&base, "admin_delete_self", "admin_delete_self@example.com").await;
    promote_user_to_admin(&db, admin_id).await;

    let del_resp = client
        .delete(format!("{}/api/v1/admin/users/{}", base, admin_id))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 400);
}

#[tokio::test]
async fn admin_users_delete_target() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    let (admin_token, admin_id) = register_full(&base, "admin_del", "admin_del@example.com").await;
    let (_, target_id) = register_full(&base, "victim", "victim@example.com").await;
    promote_user_to_admin(&db, admin_id).await;

    let del_resp = client
        .delete(format!("{}/api/v1/admin/users/{}", base, target_id))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 200);
    let del_body: serde_json::Value = del_resp.json().await.unwrap();
    assert_eq!(del_body["deleted"], true);

    let missing = client
        .delete(format!("{}/api/v1/admin/users/{}", base, target_id))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        missing.status(),
        404,
        "deleting a user that no longer exists must not look like a database failure"
    );
    let missing_body: serde_json::Value = missing.json().await.unwrap();
    assert_eq!(missing_body["error"]["message"], "user not found");

    let get_after = client
        .get(format!("{}/api/v1/admin/users/{}", base, target_id))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(get_after.status(), 404);
}

#[tokio::test]
async fn admin_can_unlock_user_and_action_is_audited() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (admin_token, admin_id) =
        register_full(&base, "unlock_admin", "unlock_admin@example.com").await;
    let (user_token, target_id) =
        register_full(&base, "locked_target", "locked_target@example.com").await;
    promote_user_to_admin(&db, admin_id).await;

    let (first, second, third, fourth, fifth) = tokio::join!(
        rg_db::ops::user_ops::record_failed_login(&db, target_id, 5),
        rg_db::ops::user_ops::record_failed_login(&db, target_id, 5),
        rg_db::ops::user_ops::record_failed_login(&db, target_id, 5),
        rg_db::ops::user_ops::record_failed_login(&db, target_id, 5),
        rg_db::ops::user_ops::record_failed_login(&db, target_id, 5),
    );
    for result in [first, second, third, fourth, fifth] {
        result.unwrap();
    }
    let locked = rg_db::ops::user_ops::find_by_id(&db, target_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(locked.login_attempts, 5);
    assert!(locked.locked_until.is_some());

    let forbidden = client
        .post(format!("{}/api/v1/admin/users/{}/unlock", base, target_id))
        .bearer_auth(&user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), 403);

    let unlocked = client
        .post(format!("{}/api/v1/admin/users/{}/unlock", base, target_id))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(unlocked.status(), 200);
    let body: serde_json::Value = unlocked.json().await.unwrap();
    assert_eq!(body["login_attempts"], 0);
    assert!(body["locked_until"].is_null());
    let target = rg_db::ops::user_ops::find_by_id(&db, target_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(target.login_attempts, 0);
    assert!(target.locked_until.is_none());

    let audit = client
        .get(format!(
            "{}/api/v1/admin/audit/logs?action=admin.unlock_user",
            base
        ))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(audit.status(), 200);
    let audit_body: serde_json::Value = audit.json().await.unwrap();
    assert_eq!(audit_body["total"], 1);
    assert_eq!(audit_body["logs"][0]["resource_id"], target_id);

    let missing = client
        .post(format!("{}/api/v1/admin/users/999999/unlock", base))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
}

#[tokio::test]
async fn admin_unlock_losing_to_retirement_or_delete_is_404_without_audit() {
    use rg_db::sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};

    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (admin_token, admin_id) =
        register_full(&base, "unlock_race_admin", "unlock_race_admin@example.com").await;
    let (_, retiring_id) = register_full(
        &base,
        "unlock_retiring_target",
        "unlock_retiring_target@example.com",
    )
    .await;
    let (_, deleted_id) = register_full(
        &base,
        "unlock_deleted_target",
        "unlock_deleted_target@example.com",
    )
    .await;
    promote_user_to_admin(&db, admin_id).await;
    for user_id in [retiring_id, deleted_id] {
        rg_db::ops::user_ops::record_failed_login(&db, user_id, 5)
            .await
            .expect("seed a failed login");
    }
    let queued_before = rg_db::entities::notification_delivery::Entity::find()
        .filter(
            rg_db::entities::notification_delivery::Column::EventKey.eq("admin_security_changed"),
        )
        .count(&db)
        .await
        .expect("count notices before the losing unlocks");

    install_retirement_before_user_update(
        &db,
        retiring_id,
        "retire_user_inside_admin_unlock",
        "login_attempts, locked_until",
    )
    .await;
    let retirement = client
        .post(format!("{base}/api/v1/admin/users/{retiring_id}/unlock"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("race admin unlock against retirement");
    assert_typed_user_absence(retirement, "admin unlock vs retirement").await;

    let retiring = rg_db::ops::user_ops::find_by_id(&db, retiring_id)
        .await
        .expect("read the retiring target")
        .expect("retirement keeps the row until its storage is retired");
    assert!(retiring.deleted_at.is_some());
    assert_eq!(retiring.login_attempts, 1);

    install_delete_before_user_update(
        &db,
        deleted_id,
        "delete_user_inside_admin_unlock",
        "login_attempts, locked_until",
    )
    .await;
    let deletion = client
        .post(format!("{base}/api/v1/admin/users/{deleted_id}/unlock"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("race admin unlock against physical delete");
    assert_typed_user_absence(deletion, "admin unlock vs physical delete").await;
    assert!(
        rg_db::ops::user_ops::find_by_id(&db, deleted_id)
            .await
            .expect("look for the deleted target")
            .is_none(),
        "the losing unlock resurrected the deleted account"
    );
    assert_eq!(
        audit_total(&base, &admin_token, "admin.unlock_user").await,
        0,
        "a losing admin unlock published a success audit event"
    );
    assert_eq!(
        rg_db::entities::notification_delivery::Entity::find()
            .filter(
                rg_db::entities::notification_delivery::Column::EventKey
                    .eq("admin_security_changed")
            )
            .count(&db)
            .await
            .expect("count notices after the losing unlocks"),
        queued_before,
        "a losing admin unlock queued a success notification"
    );
}

/// card_e49592b4fd03: the instance's last open administrator can neither demote
/// nor deactivate themselves — the refusal is a 409 and changes nothing. With a
/// second administrator, stepping down works.
#[tokio::test]
async fn the_last_administrator_cannot_step_down() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    // The first account on an empty instance is its administrator.
    let (admin_token, admin_id) = register_full(&base, "lastadmin", "lastadmin@example.com").await;
    let (_, other_id) = register_full(&base, "nextadmin", "nextadmin@example.com").await;
    let patch = |id: i64, body: serde_json::Value| {
        client
            .patch(format!("{base}/api/v1/admin/users/{id}"))
            .bearer_auth(&admin_token)
            .json(&body)
            .send()
    };

    for body in [
        serde_json::json!({ "is_admin": false }),
        serde_json::json!({ "is_active": false }),
        serde_json::json!({ "is_admin": false, "is_active": false }),
    ] {
        let refused = patch(admin_id, body.clone()).await.unwrap();
        let status = refused.status();
        let text = refused.text().await.unwrap();
        assert_eq!(status, 409, "{body}: {text}");
        assert!(text.contains("only active administrator"), "{body}: {text}");
    }
    let row = rg_db::ops::user_ops::find_by_id(&db, admin_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        row.is_admin && row.is_active,
        "a refused change changes nothing"
    );

    let promoted = patch(other_id, serde_json::json!({ "is_admin": true }))
        .await
        .unwrap();
    assert_eq!(promoted.status(), 200);
    let stepped_down = patch(admin_id, serde_json::json!({ "is_admin": false }))
        .await
        .unwrap();
    assert_eq!(stepped_down.status(), 200);
    assert_eq!(
        stepped_down.json::<serde_json::Value>().await.unwrap()["is_admin"],
        false
    );
}

/// The list used to answer everybody to `?q=`, as if nobody had asked.
#[tokio::test]
async fn an_administrator_finds_a_user_by_name_or_address() {
    let (base, db) = spawn_test_app_with_db().await;
    let (admin, _) = register_full(&base, "seeker", "root@example.com").await;
    let (_, ivan) = register_full(&base, "ivan", "first@example.org").await;
    register_full(&base, "maria", "maria_x@example.com").await;
    rg_db::ops::user_ops::update_by_id(
        &db,
        ivan,
        Some(Some("Иван Петров".to_string())),
        None,
        None,
        None,
    )
    .await
    .expect("name the user")
    .expect("the user exists");

    let find = |query: &'static str| {
        let request = reqwest::Client::new()
            .get(format!("{base}/api/v1/admin/users"))
            .query(&[("q", query), ("per_page", "2")])
            .bearer_auth(&admin);
        async move {
            let response = request.send().await.expect("list users");
            assert_eq!(response.status(), 200, "{query}");
            let body: serde_json::Value = response.json().await.expect("a page of users");
            let mut names: Vec<String> = body["data"]
                .as_array()
                .expect("users")
                .iter()
                .map(|user| user["username"].as_str().unwrap().to_string())
                .collect();
            names.sort();
            (names, body["pagination"]["total"].as_i64().unwrap())
        }
    };
    assert_eq!(find("IVA").await, (vec!["ivan".to_string()], 1));
    assert_eq!(find("петров иван").await, (vec!["ivan".to_string()], 1));
    assert_eq!(find("example.org").await, (vec!["ivan".to_string()], 1));
    // `_` and `%` stand for themselves.
    assert_eq!(find("a_x@").await, (vec!["maria".to_string()], 1));
    assert_eq!(find("%").await, (vec![], 0));
    assert_eq!(find("nobody").await, (vec![], 0));
    // The total counts what was found, not the page or the instance.
    assert_eq!(find("example").await.1, 3);
    assert_eq!(find("  ").await.1, 3);
}
