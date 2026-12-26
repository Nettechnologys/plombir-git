use crate::common::{register_full, spawn_test_app_with_db};
use sea_orm::{ActiveValue::Set, EntityTrait};

#[tokio::test]
async fn admin_orgs_list_requires_auth() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{}/api/v1/admin/orgs", base))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 401);
}

#[tokio::test]
async fn admin_orgs_list_requires_admin() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    let (admin_token, _admin_id) = register_full(&base, "org_admin", "org_admin@example.com").await;
    let (user_token, _) = register_full(&base, "org_member", "org_member@example.com").await;

    let user_org_create = client
        .post(format!("{}/api/v1/orgs", base))
        .bearer_auth(&user_token)
        .json(&serde_json::json!({ "name": "normal-org", "display_name": "Normal Org" }))
        .send()
        .await
        .unwrap();
    assert_eq!(user_org_create.status(), 201);

    let admin_org_create = client
        .post(format!("{}/api/v1/orgs", base))
        .bearer_auth(&admin_token)
        .json(&serde_json::json!({ "name": "admin-org", "display_name": "Admin Org" }))
        .send()
        .await
        .unwrap();
    assert_eq!(admin_org_create.status(), 201);

    let normal_resp = client
        .get(format!("{}/api/v1/admin/orgs", base))
        .bearer_auth(&user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(normal_resp.status(), 403);

    let admin_resp = client
        .get(format!("{}/api/v1/admin/orgs", base))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(admin_resp.status(), 200);
    let list: serde_json::Value = admin_resp.json().await.unwrap();
    let items = list["data"]
        .as_array()
        .expect("admin org list should have data array");

    let names: Vec<&str> = items
        .iter()
        .filter_map(|item| item["name"].as_str())
        .collect();
    assert!(names.contains(&"normal-org"));
    assert!(names.contains(&"admin-org"));
    assert_eq!(list["pagination"]["total"], 2);
}

/// card_c6f108d0a896: the column is headed "Owner" and rendered `#4`.
///
/// An instance admin *can* find out who `#4` is — `/admin/users` is theirs —
/// but only by opening a second page and matching numbers by hand, which is a
/// listing that does not answer its own question. Both admin org endpoints
/// carry the owner's name now; the id stays for the row whose owner does not
/// resolve.
#[tokio::test]
async fn the_admin_org_listing_names_the_owner() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    let (owner_token, _) = register_full(&base, "org_owner", "org_owner@example.com").await;
    let (admin_token, admin_id) =
        register_full(&base, "org_naming_admin", "org_naming_admin@example.com").await;
    rg_db::ops::user_ops::update_by_id(&db, admin_id, None, None, Some(true), None)
        .await
        .unwrap()
        .expect("registered user must exist");

    let created = client
        .post(format!("{}/api/v1/orgs", base))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({ "name": "named-org", "display_name": "Named Org" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);

    let list: serde_json::Value = client
        .get(format!("{}/api/v1/admin/orgs", base))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = list["data"]
        .as_array()
        .expect("admin org list should have data array")
        .iter()
        .find(|item| item["name"] == "named-org")
        .expect("the organization is listed");
    assert_eq!(
        row["owner_username"], "org_owner",
        "the Owner column has nothing but a number to render: {list}"
    );
    assert!(
        row["owner_id"].is_i64(),
        "the id stays available as the fallback: {row}"
    );

    let single: serde_json::Value = client
        .get(format!("{}/api/v1/admin/orgs/named-org", base))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        single["owner_username"], "org_owner",
        "the single-organization view answers in the same shape: {single}"
    );
}

#[tokio::test]
async fn admin_orgs_get_not_found() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    let (admin_token, admin_id) =
        register_full(&base, "admin_org_get", "admin_org_get@example.com").await;
    rg_db::ops::user_ops::update_by_id(&db, admin_id, None, None, Some(true), None)
        .await
        .unwrap()
        .expect("registered user must exist");

    let get_resp = client
        .get(format!("{}/api/v1/admin/orgs/nope-org", base))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();

    assert_eq!(get_resp.status(), 404);
}

#[tokio::test]
async fn admin_orgs_delete() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    let (owner_token, _) = register_full(
        &base,
        "admin_del_org_owner",
        "admin_del_org_owner@example.com",
    )
    .await;
    let (admin_token, admin_id) =
        register_full(&base, "admin_del_org", "admin_del_org@example.com").await;

    let create_resp = client
        .post(format!("{}/api/v1/orgs", base))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({ "name": "victim-org", "display_name": "Victim Org" }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), 201);

    let hook = client
        .post(format!("{base}/api/v1/orgs/victim-org/hooks"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "url": "https://hooks.example.invalid/admin-org-delete",
            "secret": "an-org-secret",
            "events": ["push"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(hook.status(), 201);
    let hook_id = hook.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let delivery = rg_db::ops::webhook_ops::create_delivery(
        &db,
        rg_db::entities::webhook_delivery::ActiveModel {
            webhook_id: Set(hook_id),
            event: Set("push".to_string()),
            delivery_id: Set(format!("admin-org-delete-{hook_id}")),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    rg_db::ops::user_ops::update_by_id(&db, admin_id, None, None, Some(true), None)
        .await
        .unwrap()
        .expect("registered user must exist");

    let del_resp = client
        .delete(format!("{}/api/v1/admin/orgs/victim-org", base))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 200);
    let body: serde_json::Value = del_resp.json().await.unwrap();
    assert_eq!(body["deleted"], true);

    let get_after = client
        .get(format!("{}/api/v1/admin/orgs/victim-org", base))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(get_after.status(), 404);
    assert!(rg_db::entities::webhook::Entity::find_by_id(hook_id)
        .one(&db)
        .await
        .unwrap()
        .is_none());
    assert!(
        rg_db::entities::webhook_delivery::Entity::find_by_id(delivery.id)
            .one(&db)
            .await
            .unwrap()
            .is_none()
    );
}

/// The delete above passes on a fixture where the owner's user id and the
/// organization id are both 1, so an owner check fed the *organization* id
/// still succeeded. Here the owner owns the second organization, so the two
/// ids differ and the route has to answer on its own rule: an instance admin
/// may delete an organization they do not own.
#[tokio::test]
async fn admin_deletes_an_org_it_does_not_own_when_org_id_differs_from_owner_id() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();

    let (owner_token, owner_id) = register_full(
        &base,
        "admin_del_org_owner2",
        "admin_del_org_owner2@example.com",
    )
    .await;
    let (admin_token, admin_id) =
        register_full(&base, "admin_del_org2", "admin_del_org2@example.com").await;

    rg_db::ops::user_ops::update_by_id(&db, admin_id, None, None, Some(true), None)
        .await
        .unwrap()
        .expect("registered user must exist");

    // First organization only exists to push the victim's id off the owner's.
    let decoy = client
        .post(format!("{}/api/v1/orgs", base))
        .bearer_auth(&admin_token)
        .json(&serde_json::json!({ "name": "decoy-org", "display_name": "Decoy Org" }))
        .send()
        .await
        .unwrap();
    assert_eq!(decoy.status(), 201);

    let create_resp = client
        .post(format!("{}/api/v1/orgs", base))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({ "name": "victim-org-2", "display_name": "Victim Org 2" }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), 201);
    let created: serde_json::Value = create_resp.json().await.unwrap();
    let org_id = created["id"].as_i64().expect("created org carries an id");
    assert_ne!(
        org_id, owner_id,
        "fixture must not let the org id stand in for the owner's user id"
    );

    let del_resp = client
        .delete(format!("{}/api/v1/admin/orgs/victim-org-2", base))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        del_resp.status(),
        200,
        "instance admin must be able to delete an organization owned by someone else"
    );

    let get_after = client
        .get(format!("{}/api/v1/admin/orgs/victim-org-2", base))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(get_after.status(), 404);

    // The owner-only rule on the *user-facing* route is unchanged: a
    // non-owner admin is still refused there.
    let create_again = client
        .post(format!("{}/api/v1/orgs", base))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({ "name": "victim-org-3", "display_name": "Victim Org 3" }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_again.status(), 201);

    let user_route_del = client
        .delete(format!("{}/api/v1/orgs/victim-org-3", base))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        user_route_del.status(),
        403,
        "instance admin is not the owner — the user-facing route still refuses"
    );
}

/// card_2c68bc8dbffa: an organization whose `owner` role no person can use is
/// told apart in the administrator's list. Nobody but the instance can help it.
#[tokio::test]
async fn the_admin_org_listing_says_which_organization_nobody_can_manage() {
    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (admin_token, admin_id) =
        register_full(&base, "unmanaged_admin", "unmanaged_admin@example.com").await;
    rg_db::ops::user_ops::update_by_id(&db, admin_id, None, None, Some(true), None)
        .await
        .unwrap()
        .expect("registered user must exist");
    let (person_token, person) = register_full(&base, "org_person", "org_person@example.com").await;
    let (_, blocked) = register_full(&base, "org_blocked", "org_blocked@example.com").await;
    let bot = rg_db::ops::user_ops::create_bot(&db, person, "org-bot", "org-bot@example.com", None)
        .await
        .unwrap()
        .id;
    // Straight into the database: the API no longer makes a bot an owner.
    for (name, owner) in [
        ("kept-org", person),
        ("bots-org", bot),
        ("blocked-org", blocked),
    ] {
        rg_db::ops::org_ops::create_org(&db, name, None, None, owner, "public")
            .await
            .unwrap();
    }
    rg_db::ops::user_ops::update_by_id(&db, blocked, None, None, None, Some(false))
        .await
        .unwrap()
        .expect("registered user must exist");

    let get = |path: String| {
        let request = client
            .get(format!("{base}/api/v1/admin/orgs{path}"))
            .bearer_auth(&admin_token);
        async move {
            request
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        }
    };
    let list = get(String::new()).await;
    for (name, managed) in [
        ("kept-org", true),
        ("bots-org", false),
        ("blocked-org", false),
    ] {
        let row = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == name)
            .expect("the organization is listed");
        assert_eq!(row["has_person_owner"], managed, "{row}");
        let single = get(format!("/{name}")).await;
        assert_eq!(single["has_person_owner"], managed, "{single}");
    }

    // What `plombir-git set-org-owner` does. The person manages the
    // organization from then on, and may delete it.
    let bots_org = rg_db::ops::org_ops::get_org_by_name(&db, "bots-org")
        .await
        .unwrap()
        .unwrap()
        .id;
    let delete = || {
        client
            .delete(format!("{base}/api/v1/orgs/bots-org"))
            .bearer_auth(&person_token)
            .send()
    };
    assert_eq!(delete().await.unwrap().status(), 403, "baseline");
    assert_eq!(
        rg_db::ops::org_ops::assign_org_owner(&db, bots_org, person)
            .await
            .unwrap(),
        rg_db::ops::org_ops::AssignOrgOwnerOutcome::Assigned { was: None }
    );
    assert_eq!(get("/bots-org".to_string()).await["has_person_owner"], true);
    let deleted = delete().await.unwrap().status();
    assert!(
        deleted.is_success(),
        "the new owner may delete it: {deleted}"
    );
}
