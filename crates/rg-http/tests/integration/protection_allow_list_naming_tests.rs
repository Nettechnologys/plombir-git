//! The allow-lists of branch protection, tag protection and protected CI
//! environments, named (card_ce28fbce054c, card_1614d7e0612a).
//!
//! Each of these lists took and returned numeric ids alone, and the settings
//! form that fills it carried a placeholder made of numbers — `42, 108` for the
//! two protection rules, `12, 34` for the environment approvers. There is no
//! `/users/{username}` on this instance, `/search` does not index accounts and
//! `/admin/users` belongs to the instance admin — so the owner of a repository
//! who wanted to let one colleague push to `main` had no way to obtain the
//! number the form asked for. That is the dead end `UserRef` exists for, and
//! the one the live incident behind this phase came out of.
//!
//! The three are one class because they are one store: `user_grants::Target`
//! names exactly these three, and the environment approver list was the one
//! left numeric after the first two were fixed — its form read "Allowed
//! approver user IDs" with the placeholder `12, 34`. Approving a deployment is
//! handing out access like the other two, so it belongs in the same file.
//!
//! Every assertion below is about the pair: a name goes in, and the id the gate
//! compares against comes out of it — a rule that accepted the name and stored
//! nobody would read as success on both ends.

use crate::common::{create_repo, register_full, spawn_test_app_with_db};

async fn bad_request_message(response: reqwest::Response) -> String {
    let status = response.status();
    let body = response
        .json::<serde_json::Value>()
        .await
        .expect("decode error response");
    assert_eq!(status, 400, "expected a client error, got {status}: {body}");
    body["error"]["message"]
        .as_str()
        .expect("an error response carries a message")
        .to_string()
}

/// The names on a rule's allow-list, in the order the response carries them.
fn named(rule: &serde_json::Value, field: &str) -> Vec<String> {
    rule[field]
        .as_array()
        .unwrap_or_else(|| panic!("{field} is an array: {rule}"))
        .iter()
        .map(|user| {
            user["username"]
                .as_str()
                .unwrap_or_else(|| panic!("an allow-list entry carries a username: {rule}"))
                .to_string()
        })
        .collect()
}

#[tokio::test]
async fn a_branch_rule_takes_the_names_of_the_people_it_excepts_and_gives_them_back() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (owner_token, _) =
        register_full(&base, "namedpush-owner", "namedpush-owner@example.com").await;
    let (_, alice_id) =
        register_full(&base, "namedpush-alice", "namedpush-alice@example.com").await;
    let (_, bob_id) = register_full(&base, "namedpush-bob", "namedpush-bob@example.com").await;
    create_repo(&base, &owner_token, "namedpush-repo").await;
    let endpoint =
        format!("{base}/api/v1/repos/namedpush-owner/namedpush-repo/branches/protection");

    // card_9e97b992d4a6: an e-mail on an allow-list is refused, not resolved —
    // the account holding an unconfirmed address is whoever typed it first,
    // and this list decides who may push past the protection.
    let by_email = client
        .post(&endpoint)
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "branch_name": "main",
            "require_pr": true,
            "allowed_push_users": ["namedpush-alice", "namedpush-bob@example.com"]
        }))
        .send()
        .await
        .expect("create the rule");
    assert_eq!(
        by_email.status(),
        400,
        "an e-mail must not name an exception"
    );

    // A username and a marked id: `UserRef::from_identifier` decides which is
    // which, so the form can ask for "user".
    let created = client
        .post(&endpoint)
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "branch_name": "main",
            "require_pr": true,
            "allowed_push_users": ["namedpush-alice", format!("#{bob_id}")]
        }))
        .send()
        .await
        .expect("create the rule");
    assert_eq!(created.status(), 201);
    let created: serde_json::Value = created.json().await.expect("a JSON rule");
    assert_eq!(
        named(&created, "allowed_push_users"),
        vec!["namedpush-alice", "namedpush-bob"],
        "the rule did not name the people it was created for: {created}"
    );

    // The half that matters: the names resolved to the ids the push gate reads.
    // `allowed_push_user_ids` is the stored mirror of exactly that list.
    let stored: Vec<i64> = serde_json::from_str(
        created["allowed_push_user_ids"]
            .as_str()
            .unwrap_or_else(|| panic!("the stored mirror is a JSON string: {created}")),
    )
    .expect("the stored mirror is a JSON array of ids");
    assert_eq!(
        stored
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>(),
        [alice_id, bob_id].into_iter().collect(),
        "the names were accepted but the grant stored somebody else: {created}"
    );

    // Reading the rule back names them too — the listing is what the settings
    // page fills its form from, and filling it from ids is the whole defect.
    let listed: serde_json::Value = client
        .get(&endpoint)
        .bearer_auth(&owner_token)
        .send()
        .await
        .expect("list the rules")
        .json()
        .await
        .expect("a JSON listing");
    assert_eq!(
        named(&listed[0], "allowed_push_users"),
        vec!["namedpush-alice", "namedpush-bob"],
        "the listing did not name the allow-list: {listed}"
    );

    // Revoking one grant, by name.
    let rule_id = created["id"].as_i64().expect("the rule carries an id");
    let updated: serde_json::Value = client
        .patch(format!("{endpoint}/{rule_id}"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({ "allowed_push_users": ["namedpush-alice"] }))
        .send()
        .await
        .expect("update the rule")
        .json()
        .await
        .expect("a JSON rule");
    assert_eq!(
        named(&updated, "allowed_push_users"),
        vec!["namedpush-alice"],
        "the update did not replace the allow-list: {updated}"
    );

    // A name that matches nobody is the caller's to fix, and the refusal says
    // which one — a number would have been guessed at and silently stored.
    let message = bad_request_message(
        client
            .patch(format!("{endpoint}/{rule_id}"))
            .bearer_auth(&owner_token)
            .json(&serde_json::json!({ "allowed_push_users": ["namedpush-alice", "nobody-here"] }))
            .send()
            .await
            .expect("update with an unknown name"),
    )
    .await;
    assert!(
        message.contains("nobody-here"),
        "the refusal did not name the entry that failed: {message}"
    );

    // And the refused update changed nothing.
    let after: serde_json::Value = client
        .get(format!("{endpoint}/{rule_id}"))
        .bearer_auth(&owner_token)
        .send()
        .await
        .expect("read the rule back")
        .json()
        .await
        .expect("a JSON rule");
    assert_eq!(named(&after, "allowed_push_users"), vec!["namedpush-alice"]);
}

#[tokio::test]
async fn a_tag_rule_takes_the_names_of_the_people_it_excepts_and_gives_them_back() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (owner_token, _) =
        register_full(&base, "namedtag-owner", "namedtag-owner@example.com").await;
    let (_, alice_id) = register_full(&base, "namedtag-alice", "namedtag-alice@example.com").await;
    create_repo(&base, &owner_token, "namedtag-repo").await;
    let endpoint = format!("{base}/api/v1/repos/namedtag-owner/namedtag-repo/tags/protection");

    let created = client
        .post(&endpoint)
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "pattern": "v*",
            "allowed_users": ["namedtag-alice"]
        }))
        .send()
        .await
        .expect("create the rule");
    assert_eq!(created.status(), 201);
    let created: serde_json::Value = created.json().await.expect("a JSON rule");
    assert_eq!(named(&created, "allowed_users"), vec!["namedtag-alice"]);
    assert_eq!(
        created["allowed_user_ids"],
        serde_json::json!([alice_id]),
        "the name was accepted but the grant stored somebody else: {created}"
    );

    let rule_id = created["id"].as_i64().expect("the rule carries an id");

    // `PATCH` updates the allow-list and nothing else, so a body that names no
    // list at all is a request with no content — answering it `200` would tell
    // the operator a change was made.
    let message = bad_request_message(
        client
            .patch(format!("{endpoint}/{rule_id}"))
            .bearer_auth(&owner_token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("update with an empty body"),
    )
    .await;
    assert!(
        message.contains("allowed_users"),
        "the refusal did not say what the body was missing: {message}"
    );

    // Clearing it is still possible, and still means "nobody": an empty list is
    // not a missing one.
    let cleared: serde_json::Value = client
        .patch(format!("{endpoint}/{rule_id}"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({ "allowed_users": [] }))
        .send()
        .await
        .expect("clear the allow-list")
        .json()
        .await
        .expect("a JSON rule");
    assert_eq!(cleared["allowed_user_ids"], serde_json::json!([]));
    assert_eq!(cleared["allowed_users"], serde_json::json!([]));
}

/// The environment half. Its allow-list decides who may release a job waiting
/// on a protected environment, and `authorize_approval` compares the caller's
/// id against exactly the ids stored here.
#[tokio::test]
async fn an_environment_takes_the_names_of_its_approvers_and_gives_them_back() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (owner_token, _) =
        register_full(&base, "namedenv-owner", "namedenv-owner@example.com").await;
    let (_, alice_id) = register_full(&base, "namedenv-alice", "namedenv-alice@example.com").await;
    let (_, bob_id) = register_full(&base, "namedenv-bob", "namedenv-bob@example.com").await;
    create_repo(&base, &owner_token, "namedenv-repo").await;
    let endpoint = format!("{base}/api/v1/repos/namedenv-owner/namedenv-repo/actions/environments");

    // An e-mail is refused here too: whoever registered the address first
    // would be the one releasing production deployments.
    let by_email = client
        .post(&endpoint)
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "name": "production",
            "protected": true,
            "required_approvals": 2,
            "allowed_approvers": ["namedenv-alice", "namedenv-bob@example.com"]
        }))
        .send()
        .await
        .expect("create the environment");
    assert_eq!(
        by_email.status(),
        400,
        "an e-mail must not name an approver"
    );

    // A username and a marked id, as on the other two rules.
    let created = client
        .post(&endpoint)
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "name": "production",
            "protected": true,
            "required_approvals": 2,
            "allowed_approvers": ["namedenv-alice", format!("#{bob_id}")]
        }))
        .send()
        .await
        .expect("create the environment");
    assert_eq!(created.status(), 201);
    let created: serde_json::Value = created.json().await.expect("a JSON environment");
    assert_eq!(
        named(&created, "allowed_approvers"),
        vec!["namedenv-alice", "namedenv-bob"],
        "the environment did not name the approvers it was created for: {created}"
    );
    assert_eq!(
        created["allowed_approver_ids"]
            .as_array()
            .unwrap_or_else(|| panic!("the stored ids are an array: {created}"))
            .iter()
            .filter_map(serde_json::Value::as_i64)
            .collect::<std::collections::BTreeSet<_>>(),
        [alice_id, bob_id].into_iter().collect(),
        "the names were accepted but the grant stored somebody else: {created}"
    );

    // The listing is what the settings page fills its form from, and filling it
    // from ids is the whole defect.
    let listed: serde_json::Value = client
        .get(&endpoint)
        .bearer_auth(&owner_token)
        .send()
        .await
        .expect("list the environments")
        .json()
        .await
        .expect("a JSON listing");
    assert_eq!(
        named(&listed[0], "allowed_approvers"),
        vec!["namedenv-alice", "namedenv-bob"],
        "the listing did not name the approver list: {listed}"
    );

    let environment_id = created["id"]
        .as_i64()
        .expect("the environment carries an id");

    // Two entries naming one person are one approver, and the grant table
    // stores them as one row — so `required_approvals: 2` here would leave the
    // environment waiting for an approval nobody can supply. The count has to
    // be taken after the names are resolved, which is the one thing this route
    // does that the other two do not.
    let message = bad_request_message(
        client
            .put(format!("{endpoint}/{environment_id}"))
            .bearer_auth(&owner_token)
            .json(&serde_json::json!({
                "name": "production",
                "protected": true,
                "required_approvals": 2,
                "allowed_approvers": ["namedenv-alice", format!("#{alice_id}")]
            }))
            .send()
            .await
            .expect("update with one person named twice"),
    )
    .await;
    assert!(
        message.contains("required approvals"),
        "the refusal did not say the list is too short: {message}"
    );

    // A name that matches nobody is the caller's to fix, and the refusal says
    // which one.
    let message = bad_request_message(
        client
            .put(format!("{endpoint}/{environment_id}"))
            .bearer_auth(&owner_token)
            .json(&serde_json::json!({
                "name": "production",
                "protected": true,
                "required_approvals": 1,
                "allowed_approvers": ["namedenv-alice", "nobody-here"]
            }))
            .send()
            .await
            .expect("update with an unknown name"),
    )
    .await;
    assert!(
        message.contains("nobody-here"),
        "the refusal did not name the entry that failed: {message}"
    );

    // Neither refusal changed the stored list.
    let after: serde_json::Value = client
        .get(&endpoint)
        .bearer_auth(&owner_token)
        .send()
        .await
        .expect("read the environments back")
        .json()
        .await
        .expect("a JSON listing");
    assert_eq!(
        named(&after[0], "allowed_approvers"),
        vec!["namedenv-alice", "namedenv-bob"]
    );

    // The numeric list a client written before names were accepted still sends
    // keeps working, and comes back named like any other.
    let updated: serde_json::Value = client
        .put(format!("{endpoint}/{environment_id}"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "name": "production",
            "protected": true,
            "required_approvals": 1,
            "allowed_approver_ids": [alice_id]
        }))
        .send()
        .await
        .expect("update by id")
        .json()
        .await
        .expect("a JSON environment");
    assert_eq!(
        named(&updated, "allowed_approvers"),
        vec!["namedenv-alice"],
        "the numeric list was not named back: {updated}"
    );

    // Both routes carry the whole environment, so a body naming no list at all
    // clears it — "every repository admin approves" — rather than leaving the
    // stored one in place.
    let cleared: serde_json::Value = client
        .put(format!("{endpoint}/{environment_id}"))
        .bearer_auth(&owner_token)
        .json(&serde_json::json!({
            "name": "production",
            "protected": true,
            "required_approvals": 1
        }))
        .send()
        .await
        .expect("clear the approver list")
        .json()
        .await
        .expect("a JSON environment");
    assert_eq!(cleared["allowed_approver_ids"], serde_json::json!([]));
    assert_eq!(cleared["allowed_approvers"], serde_json::json!([]));
}

/// card_320ca4072be8: a rule saved by an earlier version asks for an approval
/// and lets everyone push past it. The listing says so.
#[tokio::test]
async fn the_listing_marks_a_rule_that_a_direct_push_goes_around() {
    use sea_orm::{ActiveModelTrait as _, Set};

    let (base, db) = spawn_test_app_with_db().await;
    let (token, _) = register_full(&base, "oldrule-owner", "oldrule-owner@example.com").await;
    create_repo(&base, &token, "oldrule-repo").await;
    let endpoint = format!("{base}/api/v1/repos/oldrule-owner/oldrule-repo/branches/protection");
    let client = reqwest::Client::new();
    let mut ids = Vec::new();
    for branch in ["kept", "old"] {
        let created = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "branch_name": branch, "require_pr": true, "require_approval": true,
            }))
            .send()
            .await
            .expect("create the rule");
        assert_eq!(created.status(), 201);
        let created: serde_json::Value = created.json().await.expect("a JSON rule");
        assert_eq!(created["direct_push_bypasses"], false, "{created}");
        ids.push(created["id"].as_i64().expect("a rule has an id"));
    }
    // The API refuses to save this one (card_1b189c69b5ec).
    rg_db::entities::protected_branch::ActiveModel {
        id: Set(ids[1]),
        require_pr: Set(false),
        ..Default::default()
    }
    .update(&db)
    .await
    .expect("make the rule an old one");

    // Whoever may read the rules is told, not only those who may change them.
    for reader in [Some(&token), None] {
        let mut request = client.get(&endpoint);
        if let Some(token) = reader {
            request = request.bearer_auth(token);
        }
        let listed: serde_json::Value = request
            .send()
            .await
            .expect("list the rules")
            .json()
            .await
            .expect("a JSON listing");
        let marks: Vec<_> = listed
            .as_array()
            .unwrap_or_else(|| panic!("a list: {listed}"))
            .iter()
            .map(|rule| (rule["branch_name"].as_str(), &rule["direct_push_bypasses"]))
            .collect();
        assert_eq!(
            marks,
            [(Some("kept"), &false.into()), (Some("old"), &true.into())],
            "{listed}"
        );
    }
}

/// Every account on a list is looked up and held until the list is written, so a
/// list has 200 entries at most. One that is longer from before there was a limit is
/// still shown, and gets shorter one person at a time.
#[tokio::test]
async fn an_allow_list_ends_at_200_entries_and_a_longer_one_can_only_shrink() {
    use rg_db::user_grants::{lock_principals, replace, Target};

    let (base, db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (token, _) = register_full(&base, "longlist-owner", "longlist-owner@example.com").await;
    create_repo(&base, &token, "longlist-repo").await;
    let mut people = Vec::new();
    for index in 0..204 {
        let name = format!("longlist-{index}");
        let email = format!("{name}@example.com");
        let account = rg_db::ops::user_ops::create_user(&db, &name, &email, "", &name).await;
        people.push(account.expect("create an account").id);
    }
    let repository = format!("{base}/api/v1/repos/longlist-owner/longlist-repo");
    for (path, method, names, ids) in [
        (
            "branches/protection",
            reqwest::Method::PATCH,
            "allowed_push_users",
            "allowed_push_user_ids",
        ),
        (
            "tags/protection",
            reqwest::Method::PATCH,
            "allowed_users",
            "allowed_user_ids",
        ),
        (
            "actions/environments",
            reqwest::Method::PUT,
            "allowed_approvers",
            "allowed_approver_ids",
        ),
    ] {
        let endpoint = format!("{repository}/{path}");
        let body = |field: &str, count: usize| {
            let mut body = serde_json::json!({
                "branch_name": "main", "require_pr": true, "pattern": "v*",
                "name": "production", "protected": true, "required_approvals": 1,
            });
            body[field] = if field == ids {
                serde_json::json!(people[..count])
            } else {
                people[..count].iter().map(|id| format!("#{id}")).collect()
            };
            body
        };
        let send = |method: reqwest::Method, url: String, body: serde_json::Value| {
            let request = client.request(method, url).bearer_auth(&token).json(&body);
            async move { request.send().await.expect("write the list") }
        };
        for field in [names, ids] {
            let refused = send(reqwest::Method::POST, endpoint.clone(), body(field, 201)).await;
            let message = bad_request_message(refused).await;
            assert!(message.contains("200"), "{path} {field}: {message}");
        }
        let created = send(reqwest::Method::POST, endpoint.clone(), body(names, 200)).await;
        assert_eq!(created.status(), 201, "{path}");
        let created: serde_json::Value = created.json().await.expect("a JSON rule");
        assert_eq!(named(&created, names).len(), 200, "{path}");
        let id = created["id"].as_i64().expect("the rule carries an id");

        // As an earlier version may have left it.
        let target = match names {
            "allowed_push_users" => Target::ProtectedBranch(id),
            "allowed_users" => Target::ProtectedTag(id),
            _ => Target::CiEnvironment(id),
        };
        let transaction = rg_db::sea_orm::TransactionTrait::begin(&db).await.unwrap();
        let held = lock_principals(&transaction, &people[..203]).await.unwrap();
        replace(&transaction, &held, target, Some(&people[..203]))
            .await
            .expect("store a long list");
        transaction.commit().await.unwrap();

        let rule = format!("{endpoint}/{id}");
        for (count, status) in [(204, 400), (203, 200), (202, 200), (203, 400)] {
            let answer = send(method.clone(), rule.clone(), body(names, count)).await;
            assert_eq!(answer.status(), status, "{path}: {count} entries");
        }
        let listed: serde_json::Value = client
            .get(&endpoint)
            .bearer_auth(&token)
            .send()
            .await
            .expect("list the rules")
            .json()
            .await
            .expect("a JSON listing");
        assert_eq!(named(&listed[0], names).len(), 202, "{path}");

        // The length of a list is not to be had through another repository.
        let other = format!("longlist-{}", names.replace('_', "-"));
        create_repo(&base, &token, &other).await;
        let foreign = format!("{base}/api/v1/repos/longlist-owner/{other}/{path}/{id}");
        let mut answers = Vec::new();
        for count in [202, 203] {
            let answer = send(method.clone(), foreign.clone(), body(names, count)).await;
            answers.push(answer.status().as_u16());
        }
        assert_eq!(answers[0], answers[1], "{path}: another repository");
        assert!(answers[0] >= 400, "{path}: another repository: {answers:?}");
    }
}
