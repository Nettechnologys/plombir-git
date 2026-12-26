//! What a role in an organization lets its holder do, and how it is given,
//! changed and laid down (card_ae5803b9e525; audit findings F6, F11, F16).
//!
//! Every door that brings a repository into the organization — create, fork,
//! transfer, import — asked for a membership and nothing more, so the lowest
//! role could put a repository of its own at a name others still followed. A
//! bot account could own an organization that no session could then manage.
//! Adding somebody twice was answered as a server failure, a role could be
//! changed only by removing the member first, and a member had no way out.

use reqwest::Method;
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, TransactionTrait,
};
use serde_json::{json, Value};

use crate::common::{register_full, spawn_test_app_with_db};

/// One request that follows no redirect: a repository's old address answers
/// `308`, and that answer is part of what is asserted here.
async fn call(method: Method, url: String, token: &str, body: Option<Value>) -> (u16, Value) {
    let mut request = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client")
        .request(method, url)
        .bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("request");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

struct Org {
    base: String,
    db: rg_db::DatabaseConnection,
    name: &'static str,
    owner: String,
    owner_id: i64,
}

impl Org {
    /// An organization `name` created by the account `{name}-owner`.
    async fn create(name: &'static str, visibility: &str) -> Self {
        let (base, db) = spawn_test_app_with_db().await;
        let account = format!("{name}-owner");
        let (owner, owner_id) =
            register_full(&base, &account, &format!("{account}@example.com")).await;
        let org = Self {
            base,
            db,
            name,
            owner,
            owner_id,
        };
        let (status, body) = org
            .call(
                Method::POST,
                "/orgs",
                &org.owner,
                Some(json!({ "name": name, "visibility": visibility })),
            )
            .await;
        assert_eq!(status, 201, "baseline: creating the organization: {body}");
        org
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        call(method, format!("{}/api/v1{path}", self.base), token, body).await
    }

    /// Register `{org}-{suffix}` and give the account `role` here.
    async fn member(&self, suffix: &str, role: &str) -> (String, i64) {
        let account = format!("{}-{suffix}", self.name);
        let (token, id) =
            register_full(&self.base, &account, &format!("{account}@example.com")).await;
        let (status, body) = self
            .call(
                Method::POST,
                &format!("/orgs/{}/members", self.name),
                &self.owner,
                Some(json!({ "user_id": id, "role": role })),
            )
            .await;
        assert_eq!(status, 201, "baseline: adding {account} as {role}: {body}");
        (token, id)
    }

    /// The role the member list gives `user_id`; `None` for a non-member.
    async fn role_of(&self, user_id: i64) -> Option<String> {
        let (status, members) = self
            .call(
                Method::GET,
                &format!("/orgs/{}/members", self.name),
                &self.owner,
                None,
            )
            .await;
        assert_eq!(status, 200, "{members}");
        members
            .as_array()
            .expect("a member list")
            .iter()
            .find(|member| member["user_id"] == user_id)
            .map(|member| member["role"].as_str().expect("a role").to_string())
    }

    async fn set_role(&self, token: &str, user_id: i64, role: &str) -> (u16, Value) {
        self.call(
            Method::PATCH,
            &format!("/orgs/{}/members/{user_id}", self.name),
            token,
            Some(json!({ "role": role })),
        )
        .await
    }

    async fn leave(&self, token: &str) -> (u16, Value) {
        self.call(
            Method::DELETE,
            &format!("/orgs/{}/membership", self.name),
            token,
            None,
        )
        .await
    }

    async fn create_repo(&self, token: &str, name: &str) -> (u16, Value) {
        self.call(
            Method::POST,
            "/repos",
            token,
            Some(json!({ "name": name, "org": self.name, "auto_init": true, "readme": "default" })),
        )
        .await
    }

    /// Set whether plain members may create repositories here.
    async fn open_to_members(&self, token: &str, open: bool) -> (u16, Value) {
        self.call(
            Method::PATCH,
            &format!("/orgs/{}", self.name),
            token,
            Some(json!({ "members_can_create_repos": open })),
        )
        .await
    }

    /// Bring `name` in as `token`, whose account is `{org}-{suffix}` and owns
    /// a repository of that name, by all four doors in turn: create, fork of
    /// `source`, transfer, import.
    async fn by_every_door(
        &self,
        token: &str,
        suffix: &str,
        source: &str,
        [created, forked, moved, imported]: [&str; 4],
    ) -> [(u16, Value); 4] {
        assert!(source.ends_with(forked), "a fork keeps the source's name");
        [
            self.create_repo(token, created).await,
            self.call(
                Method::POST,
                &format!("/repos/{source}/fork"),
                token,
                Some(json!({ "org": self.name })),
            )
            .await,
            self.call(
                Method::POST,
                &format!("/repos/{}-{suffix}/{moved}/transfer", self.name),
                token,
                Some(json!({ "new_owner": self.name })),
            )
            .await,
            // `.invalid` never resolves: an accepted import fails in its worker.
            self.call(
                Method::POST,
                "/imports",
                token,
                Some(json!({
                    "platform": "git",
                    "source_url": "https://example.invalid/octo/widgets.git",
                    "target_owner": self.name,
                    "target_name": imported,
                })),
            )
            .await,
        ]
    }

    /// A repository of the caller's own, outside the organization.
    async fn own_repo(&self, token: &str, name: &str) {
        let (status, body) = self
            .call(
                Method::POST,
                "/repos",
                token,
                Some(json!({ "name": name, "auto_init": true, "readme": "default" })),
            )
            .await;
        assert_eq!(status, 201, "baseline: {name}: {body}");
    }

    async fn repo_status(&self, name: &str) -> u16 {
        self.call(
            Method::GET,
            &format!("/repos/{}/{name}", self.name),
            &self.owner,
            None,
        )
        .await
        .0
    }
}

fn message(body: &Value) -> &str {
    body["error"]["message"].as_str().unwrap_or_default()
}

/// The four doors, asked by all three roles. The refused member's attempts
/// come first, so a door that let one through also breaks the accepted ones.
#[tokio::test]
async fn owners_and_admins_bring_repositories_in_and_members_do_not_by_any_door() {
    let org = Org::create("doors", "public").await;
    let (member, _) = org.member("member", "member").await;
    let (admin, _) = org.member("admin", "admin").await;

    // Something to fork, and something of each caller's own to transfer.
    let (status, body) = org
        .call(
            Method::POST,
            "/repos",
            &org.owner,
            Some(json!({ "name": "forked", "auto_init": true, "readme": "default" })),
        )
        .await;
    assert_eq!(status, 201, "baseline: a source to fork: {body}");
    for token in [&member, &admin] {
        let (status, body) = org
            .call(
                Method::POST,
                "/repos",
                token,
                Some(json!({ "name": "moved" })),
            )
            .await;
        assert_eq!(status, 201, "baseline: a repository to transfer: {body}");
    }

    for (role, token, account, expected) in [
        ("member", &member, "doors-member", [403, 403, 403, 403]),
        ("admin", &admin, "doors-admin", [201, 201, 200, 201]),
    ] {
        let (created, create_body) = org.create_repo(token, "created").await;
        let (forked, fork_body) = org
            .call(
                Method::POST,
                "/repos/doors-owner/forked/fork",
                token,
                Some(json!({ "org": "doors" })),
            )
            .await;
        let (moved, move_body) = org
            .call(
                Method::POST,
                &format!("/repos/{account}/moved/transfer"),
                token,
                Some(json!({ "new_owner": "doors" })),
            )
            .await;
        // `.invalid` never resolves: an accepted import fails in its worker.
        let (imported, import_body) = org
            .call(
                Method::POST,
                "/imports",
                token,
                Some(json!({
                    "platform": "git",
                    "source_url": "https://example.invalid/octo/widgets.git",
                    "target_owner": "doors",
                    "target_name": "imported",
                })),
            )
            .await;
        assert_eq!(
            [created, forked, moved, imported],
            expected,
            "the {role}'s create / fork / transfer / import: \
             {create_body} {fork_body} {move_body} {import_body}"
        );
        if role == "member" {
            for body in [&create_body, &fork_body, &move_body, &import_body] {
                assert!(
                    message(body).contains("owners and admins"),
                    "a member is told whose right it is: {body}"
                );
            }
            for name in ["created", "forked", "moved", "imported"] {
                assert_eq!(
                    org.repo_status(name).await,
                    404,
                    "a refused member still left `{name}` in the organization"
                );
            }
        }
    }
    let (status, body) = org.create_repo(&org.owner, "by-owner").await;
    assert_eq!(status, 201, "an owner creates: {body}");
}

/// The owner may open the four doors to every member and close them again.
/// Nobody else sees the setting or touches it, and each change is on record.
#[tokio::test]
async fn an_owner_opens_creation_to_members_and_closes_it_again() {
    let org = Org::create("opened", "public").await;
    let (member, _) = org.member("member", "member").await;
    let (admin, _) = org.member("admin", "admin").await;
    org.own_repo(&org.owner, "forked").await;
    org.own_repo(&member, "moved").await;

    let setting = |token: String| {
        let org = &org;
        async move {
            let (status, body) = org.call(Method::GET, "/orgs/opened", &token, None).await;
            assert_eq!(status, 200, "{body}");
            body["members_can_create_repos"].clone()
        }
    };
    assert_eq!(
        setting(org.owner.clone()).await,
        json!(false),
        "the owner is shown the setting, and it is off until they turn it on"
    );
    for (role, token) in [("an admin", &admin), ("a member", &member)] {
        assert_eq!(
            setting(token.clone()).await,
            Value::Null,
            "{role} is shown the owner's setting"
        );
        let (status, body) = org
            .call(
                Method::PATCH,
                "/orgs/opened",
                token,
                Some(json!({ "description": "by the way", "members_can_create_repos": true })),
            )
            .await;
        assert_eq!(status, 403, "{role} opened the organization: {body}");
    }
    let (_, body) = org
        .call(Method::GET, "/orgs/opened", &org.owner, None)
        .await;
    assert_eq!(body["members_can_create_repos"], false, "{body}");
    assert_eq!(
        body["description"],
        Value::Null,
        "half of a refused change was saved: {body}"
    );

    // Closed: the refusal names who can change it and where.
    let (status, body) = org.create_repo(&member, "early").await;
    assert_eq!(status, 403, "{body}");
    assert!(
        message(&body).contains("an owner can")
            && message(&body).contains("members_can_create_repos"),
        "a member is not told who can let them in, and where: {body}"
    );

    let viewer_can = |token: String| {
        let org = &org;
        async move {
            let (_, one) = org.call(Method::GET, "/orgs/opened", &token, None).await;
            let (_, list) = org.call(Method::GET, "/orgs", &token, None).await;
            [
                one["viewer_can_create_repositories"].clone(),
                list[0]["viewer_can_create_repositories"].clone(),
            ]
        }
    };
    assert_eq!(
        viewer_can(member.clone()).await,
        [json!(false), json!(false)]
    );

    let (status, body) = org.open_to_members(&org.owner, true).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["members_can_create_repos"], true, "{body}");
    assert_eq!(viewer_can(member.clone()).await, [json!(true), json!(true)]);
    let answers = org
        .by_every_door(
            &member,
            "member",
            "opened-owner/forked",
            ["created", "forked", "moved", "imported"],
        )
        .await;
    assert_eq!(
        answers.each_ref().map(|(status, _)| *status),
        [201, 201, 200, 201],
        "the member's create / fork / transfer / import: {answers:?}"
    );

    let (status, body) = org.open_to_members(&org.owner, false).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = org.create_repo(&member, "late").await;
    assert_eq!(status, 403, "the setting is off again: {body}");

    let recorded: Vec<(Option<i64>, Value)> = rg_db::entities::audit_log::Entity::find()
        .filter(rg_db::entities::audit_log::Column::Action.eq("org.update"))
        .order_by_asc(rg_db::entities::audit_log::Column::Id)
        .all(&org.db)
        .await
        .expect("read the audit log")
        .into_iter()
        .map(|row| {
            let details: Value =
                serde_json::from_str(row.details.as_deref().unwrap_or("null")).expect("details");
            (row.user_id, details["members_can_create_repos"].clone())
        })
        .collect();
    assert_eq!(
        recorded,
        [
            (Some(org.owner_id), json!(true)),
            (Some(org.owner_id), json!(false))
        ],
        "each change of the setting is in the audit log, and a refused one is not"
    );
}

/// The setting gives members free names only. An address that still leads to a
/// repository stays an owner's or an admin's to reuse, whichever door is used.
#[tokio::test]
async fn an_open_organization_still_keeps_followed_addresses_from_its_members() {
    let org = Org::create("kept", "public").await;
    let (member, _) = org.member("member", "member").await;
    let (admin, _) = org.member("admin", "admin").await;
    let (status, body) = org.create_repo(&org.owner, "tool").await;
    assert_eq!(status, 201, "baseline: {body}");
    let (status, body) = org
        .call(
            Method::PATCH,
            "/repos/kept/tool",
            &org.owner,
            Some(json!({ "name": "tool-next" })),
        )
        .await;
    assert_eq!(status, 200, "baseline: the rename: {body}");
    org.own_repo(&org.owner, "tool").await;
    org.own_repo(&member, "tool").await;

    let (status, body) = org.open_to_members(&org.owner, true).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = org.create_repo(&member, "free").await;
    assert_eq!(status, 201, "the setting lets a member create: {body}");

    let answers = org
        .by_every_door(&member, "member", "kept-owner/tool", ["tool"; 4])
        .await;
    assert_eq!(
        answers.each_ref().map(|(status, _)| *status),
        [403; 4],
        "a member took the old address by create / fork / transfer / import: {answers:?}"
    );
    for (_, body) in &answers {
        assert!(message(body).contains("still leads"), "{body}");
    }
    assert_eq!(
        org.repo_status("tool").await,
        308,
        "the old address no longer leads to the repository that left it"
    );

    let (status, body) = org.create_repo(&admin, "tool").await;
    assert_eq!(status, 201, "an admin reuses an old address: {body}");
}

/// A renamed repository's old address keeps leading to it. Taking that name is
/// taking over whoever still follows it, so it needs a right over the
/// namespace, not over one repository in it — by creation and by rename alike.
#[tokio::test]
async fn an_address_that_still_leads_somewhere_is_not_taken_by_less_than_an_admin() {
    let org = Org::create("trail", "public").await;
    let (member, member_id) = org.member("member", "member").await;
    for name in ["tool", "side"] {
        let (status, body) = org.create_repo(&org.owner, name).await;
        assert_eq!(status, 201, "baseline: {name}: {body}");
    }
    let rename = |token: String, from: &'static str, to: &'static str| {
        let org = &org;
        async move {
            org.call(
                Method::PATCH,
                &format!("/repos/trail/{from}"),
                &token,
                Some(json!({ "name": to })),
            )
            .await
        }
    };
    let (status, body) = rename(org.owner.clone(), "tool", "tool-next").await;
    assert_eq!(status, 200, "baseline: the rename: {body}");
    assert_eq!(
        org.repo_status("tool").await,
        308,
        "baseline: the old address leads on"
    );

    // Repository admin through a collaborator grant; still only a member of
    // the organization.
    for name in ["side", "tool-next"] {
        let (status, body) = org
            .call(
                Method::POST,
                &format!("/repos/trail/{name}/collaborators"),
                &org.owner,
                Some(json!({ "user_id": member_id, "permission": "admin" })),
            )
            .await;
        assert!((200..300).contains(&status), "baseline: {status} {body}");
    }

    let (status, body) = org.create_repo(&member, "tool").await;
    assert_eq!(status, 403, "a member created at the old address: {body}");
    let (status, body) = rename(member.clone(), "side", "tool").await;
    assert_eq!(status, 403, "a member renamed onto the old address: {body}");
    assert_eq!(
        org.repo_status("tool").await,
        308,
        "the old address no longer leads to the repository that left it"
    );
    assert_eq!(
        org.repo_status("side").await,
        200,
        "the refused rename moved it"
    );

    // What the repository's admin keeps: a name nobody left, and the
    // repository's own old name.
    let (status, body) = rename(member.clone(), "side", "side-next").await;
    assert_eq!(
        status, 200,
        "a repository admin renames to a free name: {body}"
    );
    let (status, body) = rename(member.clone(), "tool-next", "tool").await;
    assert_eq!(
        status, 200,
        "a repository takes its own old name back: {body}"
    );
    // And the namespace's owner may reuse a name others still follow.
    let (status, body) = rename(org.owner.clone(), "side-next", "tool-next").await;
    assert_eq!(status, 200, "an owner reuses an old address: {body}");
}

/// Nobody signs in as a bot, and running an organization asks for a session:
/// an organization owned by one has nobody to manage or delete it.
#[tokio::test]
async fn a_bot_works_in_an_organization_and_never_owns_one() {
    let org = Org::create("botless", "public").await;
    let (status, bot) = org
        .call(
            Method::POST,
            "/users/bots",
            &org.owner,
            Some(json!({ "username": "botless-agent", "display_name": "Agent" })),
        )
        .await;
    assert_eq!(status, 201, "baseline: the bot: {bot}");
    let (status, token) = org
        .call(
            Method::POST,
            "/users/bots/botless-agent/tokens",
            &org.owner,
            Some(json!({ "name": "agent" })),
        )
        .await;
    assert_eq!(status, 201, "baseline: the bot's token: {token}");
    let token = token["token"].as_str().expect("a raw token").to_string();

    let (status, body) = org
        .call(
            Method::POST,
            "/orgs",
            &token,
            Some(json!({ "name": "agent-org" })),
        )
        .await;
    assert_eq!(status, 403, "a bot created an organization: {body}");
    let (status, _) = org
        .call(Method::GET, "/orgs/agent-org", &org.owner, None)
        .await;
    assert_eq!(status, 404, "the refused organization exists");

    let add = |role: &'static str| {
        let org = &org;
        async move {
            org.call(
                Method::POST,
                "/orgs/botless/members",
                &org.owner,
                Some(json!({ "username": "botless-agent", "role": role })),
            )
            .await
        }
    };
    let (status, body) = add("owner").await;
    assert_eq!(status, 400, "a bot was added as an owner: {body}");
    let (status, body) = add("member").await;
    assert_eq!(status, 201, "a bot is still welcome as a member: {body}");
    let bot_id = body["user_id"].as_i64().expect("the bot's id");

    let (status, body) = org.set_role(&org.owner, bot_id, "owner").await;
    assert_eq!(status, 400, "a bot was promoted to owner: {body}");
    assert_eq!(org.role_of(bot_id).await.as_deref(), Some("member"));
    let (status, body) = org.set_role(&org.owner, bot_id, "admin").await;
    assert_eq!(status, 200, "a bot may administer: {body}");
}

/// The second of two identical requests is the caller's news, not a failure of
/// the server, and it changes nothing.
#[tokio::test]
async fn adding_what_is_already_there_is_a_conflict_that_changes_nothing() {
    let org = Org::create("twice", "public").await;
    let (_, member_id) = org.member("member", "member").await;

    let team = json!({ "name": "crew", "permission": "write" });
    let (status, created) = org
        .call(
            Method::POST,
            "/orgs/twice/teams",
            &org.owner,
            Some(team.clone()),
        )
        .await;
    assert_eq!(status, 201, "baseline: {created}");
    let team_members = format!("/orgs/twice/teams/{}/members", created["id"]);
    let seat = json!({ "user_id": member_id, "role": "member" });
    let (status, body) = org
        .call(Method::POST, &team_members, &org.owner, Some(seat.clone()))
        .await;
    assert_eq!(status, 201, "baseline: {body}");

    let (status, body) = org
        .call(
            Method::POST,
            "/orgs/twice/members",
            &org.owner,
            Some(json!({ "user_id": member_id, "role": "admin" })),
        )
        .await;
    assert_eq!(status, 409, "adding a member twice: {body}");
    assert_eq!(
        org.role_of(member_id).await.as_deref(),
        Some("member"),
        "a refused second addition changed the role"
    );
    let (status, body) = org
        .call(Method::POST, "/orgs/twice/teams", &org.owner, Some(team))
        .await;
    assert_eq!(status, 409, "creating a team twice: {body}");
    let (status, body) = org
        .call(Method::POST, &team_members, &org.owner, Some(seat))
        .await;
    assert_eq!(status, 409, "adding a team member twice: {body}");

    let (status, seats) = org.call(Method::GET, &team_members, &org.owner, None).await;
    assert_eq!(status, 200);
    assert_eq!(
        seats.as_array().map(Vec::len),
        Some(1),
        "the refused additions cost the member their team: {seats}"
    );
}

/// A role changes in place: the access follows at once, the team seat stays,
/// and the owner role is still an owner's to give and to take.
#[tokio::test]
async fn a_role_changes_in_place_and_the_owner_role_stays_the_owners_to_give() {
    let org = Org::create("ranks", "private").await;
    let (deputy, deputy_id) = org.member("deputy", "member").await;
    let (admin, admin_id) = org.member("admin", "admin").await;
    let (_, stranger_id) =
        register_full(&org.base, "ranks-stranger", "ranks-stranger@example.com").await;
    let (status, body) = org.create_repo(&org.owner, "vault").await;
    assert_eq!(status, 201, "baseline: {body}");
    let (status, team) = org
        .call(
            Method::POST,
            "/orgs/ranks/teams",
            &org.owner,
            Some(json!({ "name": "readers", "permission": "read" })),
        )
        .await;
    assert_eq!(status, 201, "baseline: {team}");
    let team_members = format!("/orgs/ranks/teams/{}/members", team["id"]);
    let (status, body) = org
        .call(
            Method::POST,
            &team_members,
            &org.owner,
            Some(json!({ "user_id": deputy_id })),
        )
        .await;
    assert_eq!(status, 201, "baseline: {body}");

    let administer = |token: String| {
        let org = &org;
        async move {
            org.call(
                Method::PATCH,
                "/repos/ranks/vault",
                &token,
                Some(json!({ "description": "touched" })),
            )
            .await
            .0
        }
    };
    assert_eq!(
        administer(deputy.clone()).await,
        403,
        "baseline: a plain member"
    );

    let (status, body) = org.set_role(&deputy, deputy_id, "admin").await;
    assert_eq!(status, 403, "a member promoted themselves: {body}");
    let (status, body) = org.set_role(&admin, deputy_id, "admin").await;
    assert_eq!(status, 200, "an admin appoints an admin: {body}");
    assert_eq!(body["role"], "admin", "{body}");
    assert_eq!(body["username"], "ranks-deputy", "{body}");
    assert_eq!(org.role_of(deputy_id).await.as_deref(), Some("admin"));
    assert_eq!(
        administer(deputy.clone()).await,
        200,
        "the new role did not reach the repository"
    );
    let (status, seats) = org.call(Method::GET, &team_members, &org.owner, None).await;
    assert_eq!(status, 200);
    assert_eq!(
        seats.as_array().map(Vec::len),
        Some(1),
        "changing the role cost the member their team: {seats}"
    );

    // The owner role, asked for by an admin in both directions.
    let (status, body) = org.set_role(&admin, admin_id, "owner").await;
    assert_eq!(status, 403, "an admin made themselves an owner: {body}");
    let (status, body) = org.set_role(&admin, org.owner_id, "member").await;
    assert_eq!(status, 403, "an admin demoted an owner: {body}");
    let (status, body) = org.set_role(&org.owner, org.owner_id, "admin").await;
    assert_eq!(status, 409, "the last owner stepped down: {body}");
    let (status, body) = org.set_role(&org.owner, deputy_id, "captain").await;
    assert_eq!(status, 400, "an unknown role: {body}");
    let (status, body) = org.set_role(&org.owner, stranger_id, "member").await;
    assert_eq!(status, 404, "a stranger has no role to change: {body}");

    // Handed over: the second owner is in place, the first steps down and the
    // rows that name an owner — with a cascade on that account — follow.
    let (status, body) = org.set_role(&org.owner, deputy_id, "owner").await;
    assert_eq!(status, 200, "an owner appoints an owner: {body}");
    let (status, body) = org.set_role(&org.owner, org.owner_id, "member").await;
    assert_eq!(status, 200, "one of two owners steps down: {body}");
    let (status, body) = org.call(Method::GET, "/orgs/ranks", &deputy, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["owner_id"], deputy_id,
        "the organization still records an owner who is not one: {body}"
    );
    assert_eq!(
        administer(org.owner.clone()).await,
        403,
        "the role was laid down and the access kept"
    );
    let (status, repo) = org
        .call(Method::GET, "/repos/ranks/vault", &deputy, None)
        .await;
    assert_eq!(status, 200, "{repo}");
    assert_eq!(repo["owner_id"], deputy_id, "{repo}");
}

/// A member leaves without asking anyone. The last owner cannot, and somebody
/// who is not there learns only that.
#[tokio::test]
async fn a_member_leaves_on_their_own_and_the_last_owner_does_not() {
    let org = Org::create("exits", "private").await;
    let (member, member_id) = org.member("member", "member").await;
    let (outsider, _) =
        register_full(&org.base, "exits-outsider", "exits-outsider@example.com").await;
    // Private, or leaving takes nothing away: anybody reads a public one.
    let (status, body) = org
        .call(
            Method::POST,
            "/repos",
            &org.owner,
            Some(json!({ "name": "vault", "org": "exits", "is_private": true })),
        )
        .await;
    assert_eq!(status, 201, "baseline: {body}");
    let read = |token: String| {
        let org = &org;
        async move {
            org.call(Method::GET, "/repos/exits/vault", &token, None)
                .await
                .0
        }
    };
    assert_eq!(read(member.clone()).await, 200, "baseline: a member reads");

    let (status, body) = org.leave(&member).await;
    assert_eq!(status, 200, "a member may leave: {body}");
    assert_eq!(org.role_of(member_id).await, None, "still on the roll");
    assert_eq!(read(member.clone()).await, 404, "left, and still reading");

    // Outside, twice over: the one who left and the one who never came get the
    // answer a name nobody uses gets.
    let told = |mut answer: (u16, Value)| {
        // Fresh on every answer.
        answer.1["error"]["request_id"].take();
        answer
    };
    let absent = org
        .call(
            Method::DELETE,
            "/orgs/no-such-org/membership",
            &outsider,
            None,
        )
        .await;
    let absent = told(absent);
    assert_eq!(absent.0, 404, "{}", absent.1);
    for token in [&member, &outsider] {
        assert_eq!(told(org.leave(token).await), absent);
    }

    let (status, body) = org.leave(&org.owner).await;
    assert_eq!(status, 409, "the last owner left: {body}");
    assert_eq!(org.role_of(org.owner_id).await.as_deref(), Some("owner"));
}

/// card_67f38287b170: the right to remove a member, or to change their role, is
/// decided on the roles as they are when the change is made, not on what the
/// request read on its way in.
///
/// The other request lands right after the first write of this one, which is
/// the write that keeps every later one waiting.
#[tokio::test]
async fn a_right_that_changed_on_the_way_is_not_acted_on() {
    let org = Org::create("recall", "private").await;
    let (admin, admin_id) = org.member("admin", "admin").await;
    let (_, deputy_id) = org.member("deputy", "member").await;
    let member = format!("/orgs/recall/members/{deputy_id}");
    let meanwhile = |user_id: i64, role: &'static str| {
        let db = org.db.clone();
        async move {
            // On one connection: another one of the pool may still remember the
            // trigger dropped here, and refuses to create it a second time.
            let transaction = db.begin().await.expect("take one connection");
            // The first statement has to write, or SQLite lets another writer
            // in and then refuses this one. Dropping a trigger that is not
            // there writes nothing.
            transaction
                .execute_unprepared("UPDATE organizations SET id = id WHERE 1 = 0")
                .await
                .expect("take the write lock");
            transaction
                .execute_unprepared("DROP TRIGGER IF EXISTS meanwhile")
                .await
                .expect("drop the previous change");
            transaction
                .execute_unprepared(&format!(
                    "CREATE TRIGGER meanwhile AFTER UPDATE ON organizations BEGIN \
                     UPDATE organization_members SET role = '{role}' \
                     WHERE org_id = OLD.id AND user_id = {user_id}; END"
                ))
                .await
                .expect("plant the change");
            transaction.commit().await.expect("keep the change");
        }
    };

    meanwhile(deputy_id, "owner").await;
    let (status, body) = org.call(Method::DELETE, &member, &admin, None).await;
    assert_eq!(status, 403, "an admin removed an owner: {body}");
    assert!(org.role_of(deputy_id).await.is_some());

    meanwhile(admin_id, "member").await;
    let (status, body) = org.call(Method::DELETE, &member, &admin, None).await;
    assert_eq!(status, 403, "a plain member removed somebody: {body}");
    assert!(org.role_of(deputy_id).await.is_some());
    let (status, body) = org.set_role(&admin, deputy_id, "admin").await;
    assert_eq!(status, 403, "a plain member gave a role away: {body}");
    assert_eq!(org.role_of(deputy_id).await.as_deref(), Some("member"));

    org.db
        .execute_unprepared("DROP TRIGGER meanwhile")
        .await
        .expect("leave the roles alone again");
    let (status, body) = org.call(Method::DELETE, &member, &admin, None).await;
    assert_eq!(status, 200, "baseline: {body}");
    assert_eq!(org.role_of(deputy_id).await, None);
}
