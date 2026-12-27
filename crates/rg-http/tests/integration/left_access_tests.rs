//! What somebody removed from a repository or an organization leaves behind
//! (card_1a06eda8bb7e; audit findings F5, F31).
//!
//! Taking a person off the access list used to close only the door they came
//! in by. The deploy key they added, the webhook and the mirror that carried
//! the repository to an address of their choosing, and the bot they had
//! brought in all stayed, nothing said so, and a job log already open went on
//! until the next look at the clock.

use reqwest::Method;
use serde_json::{json, Value};

use crate::common::{
    create_initialised_repo, register_full, spawn_test_app_with_db, spawn_test_app_with_overrides,
    StateOverrides,
};

async fn call(method: Method, url: String, token: &str, body: Option<Value>) -> (u16, Value) {
    let mut request = reqwest::Client::new()
        .request(method, url)
        .bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("request");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// A well-formed ed25519 public key that is nobody's.
fn public_key(seed: u8) -> String {
    use base64::Engine as _;
    let mut blob = Vec::new();
    blob.extend_from_slice(&11u32.to_be_bytes());
    blob.extend_from_slice(b"ssh-ed25519");
    blob.extend_from_slice(&32u32.to_be_bytes());
    blob.extend_from_slice(&[seed; 32]);
    format!(
        "ssh-ed25519 {} left-behind",
        base64::engine::general_purpose::STANDARD.encode(blob)
    )
}

struct Forge {
    base: String,
}

impl Forge {
    async fn expect(
        &self,
        status: u16,
        method: Method,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> Value {
        let (got, answer) = call(
            method.clone(),
            format!("{}/api/v1{path}", self.base),
            token,
            body,
        )
        .await;
        assert_eq!(got, status, "{method} {path}: {answer}");
        answer
    }

    async fn status(&self, path: &str, token: &str) -> u16 {
        call(
            Method::GET,
            format!("{}/api/v1{path}", self.base),
            token,
            None,
        )
        .await
        .0
    }

    async fn deploy_key(&self, repo: &str, token: &str, title: &str, seed: u8, read_only: bool) {
        self.expect(
            201,
            Method::POST,
            &format!("/repos/{repo}/keys"),
            token,
            Some(json!({ "title": title, "key": public_key(seed), "read_only": read_only })),
        )
        .await;
    }

    async fn hook(&self, path: &str, token: &str, url: &str) {
        self.expect(
            201,
            Method::POST,
            path,
            token,
            Some(json!({ "url": url, "events": ["push"] })),
        )
        .await;
    }

    async fn push_mirror(&self, repo: &str, token: &str, url: &str) {
        self.expect(
            201,
            Method::POST,
            &format!("/repos/{repo}/push_mirrors"),
            token,
            Some(json!({ "url": url })),
        )
        .await;
    }

    async fn collaborator(&self, repo: &str, token: &str, username: &str, permission: &str) {
        self.expect(
            201,
            Method::POST,
            &format!("/repos/{repo}/collaborators"),
            token,
            Some(json!({ "username": username, "permission": permission })),
        )
        .await;
    }

    /// A bot of `token`'s account, and a token of the bot.
    async fn bot(&self, token: &str, username: &str) -> String {
        self.expect(
            201,
            Method::POST,
            "/users/bots",
            token,
            Some(json!({ "username": username })),
        )
        .await;
        self.expect(
            201,
            Method::POST,
            &format!("/users/bots/{username}/tokens"),
            token,
            Some(json!({ "name": "work" })),
        )
        .await["token"]
            .as_str()
            .expect("a raw token")
            .to_string()
    }

    /// The `field` of every row `path` lists, sorted.
    async fn listed(&self, path: &str, token: &str, field: &str) -> Vec<String> {
        let rows = self.expect(200, Method::GET, path, token, None).await;
        let mut values: Vec<String> = rows
            .as_array()
            .unwrap_or_else(|| panic!("{path} lists rows: {rows}"))
            .iter()
            .map(|row| row[field].as_str().unwrap_or_default().to_string())
            .collect();
        values.sort();
        values
    }
}

/// `kind name` of every item of a left-access list, sorted.
fn items(list: &Value) -> Vec<String> {
    let mut items: Vec<String> = list
        .as_array()
        .unwrap_or_else(|| panic!("a list of what is left: {list}"))
        .iter()
        .map(|item| {
            format!(
                "{} {}",
                item["kind"].as_str().unwrap_or_default(),
                item["name"].as_str().unwrap_or_default()
            )
        })
        .collect();
    items.sort();
    items
}

/// The owner removes an administrator and takes back what they left: nothing
/// of it reads the repository afterwards, and what others made stays.
#[tokio::test]
async fn removing_a_collaborator_with_what_they_left_closes_every_way_in() {
    let (base, _db) = spawn_test_app_with_db().await;
    let forge = Forge { base };
    let (owner, _) = register_full(&forge.base, "left-owner", "left-owner@example.com").await;
    let (admin, admin_id) =
        register_full(&forge.base, "left-admin", "left-admin@example.com").await;
    create_initialised_repo(&forge.base, &owner, "vault").await;
    let repo = "left-owner/vault";
    // Private, or there is no way in to close: anybody reads a public one.
    forge
        .expect(
            200,
            Method::PATCH,
            &format!("/repos/{repo}"),
            &owner,
            Some(json!({ "is_private": true })),
        )
        .await;
    forge
        .collaborator(repo, &owner, "left-admin", "admin")
        .await;

    forge.deploy_key(repo, &owner, "the owner's", 1, true).await;
    forge
        .hook(
            &format!("/repos/{repo}/hooks"),
            &owner,
            "https://ci.example.com/build",
        )
        .await;
    forge
        .deploy_key(repo, &admin, "the admin's", 2, false)
        .await;
    forge
        .hook(
            &format!("/repos/{repo}/hooks"),
            &admin,
            "https://drop.example.net/secret-path",
        )
        .await;
    forge
        .push_mirror(repo, &admin, "https://example.com/copy/vault.git")
        .await;
    let bot = forge.bot(&admin, "left-admin-bot").await;
    forge
        .collaborator(repo, &owner, "left-admin-bot", "write")
        .await;
    let inside = format!("/repos/{repo}");
    assert_eq!(
        forge.status(&inside, &bot).await,
        200,
        "baseline: the bot reads"
    );

    let (status, answer) = call(
        Method::DELETE,
        format!(
            "{}/api/v1/repos/{repo}/collaborators/{admin_id}?revoke_left_access=true",
            forge.base
        ),
        &owner,
        None,
    )
    .await;
    assert!((200..300).contains(&status), "{status} {answer}");

    assert_eq!(
        forge
            .listed(&format!("/repos/{repo}/keys"), &owner, "title")
            .await,
        ["the owner's"],
        "the deploy key of a removed administrator still opens the repository"
    );
    assert_eq!(
        forge
            .listed(&format!("/repos/{repo}/hooks"), &owner, "url")
            .await,
        ["https://ci.example.com/build"],
        "the webhook of a removed administrator still reports every push"
    );
    assert!(
        forge
            .listed(&format!("/repos/{repo}/push_mirrors"), &owner, "url")
            .await
            .is_empty(),
        "the push mirror of a removed administrator still copies the repository out"
    );
    assert_ne!(
        forge.status(&inside, &bot).await,
        200,
        "the bot of a removed administrator still reads the repository"
    );
    assert_ne!(forge.status(&inside, &admin).await, 200);
    assert_eq!(
        items(&answer["revoked"]),
        [
            "bot left-admin-bot",
            "deploy_key the admin's",
            "push_mirror https://example.com",
            "webhook https://drop.example.net",
        ],
        "the answer names what was closed, without a webhook's secret path: {answer}"
    );
}

/// Without being asked, a removal takes nothing else away — and says what is
/// there to take, before and after.
#[tokio::test]
async fn what_somebody_would_leave_is_listed_and_kept_until_asked_for() {
    let (base, _db) = spawn_test_app_with_db().await;
    let forge = Forge { base };
    let (owner, _) = register_full(&forge.base, "keep-owner", "keep-owner@example.com").await;
    let (admin, admin_id) =
        register_full(&forge.base, "keep-admin", "keep-admin@example.com").await;
    create_initialised_repo(&forge.base, &owner, "vault").await;
    let repo = "keep-owner/vault";
    forge
        .collaborator(repo, &owner, "keep-admin", "admin")
        .await;
    forge.deploy_key(repo, &admin, "build", 3, true).await;

    let left = format!("/repos/{repo}/collaborators/{admin_id}/left-access");
    let before = forge.expect(200, Method::GET, &left, &owner, None).await;
    assert_eq!(items(&before["left"]), ["deploy_key build"], "{before}");
    assert_eq!(before["left"][0]["repository"], repo);
    assert_eq!(before["left"][0]["access"], "read");
    assert_eq!(items(&before["unattributed"]), Vec::<String>::new());

    forge
        .expect(
            204,
            Method::DELETE,
            &format!("/repos/{repo}/collaborators/{admin_id}"),
            &owner,
            None,
        )
        .await;
    let after = forge.expect(200, Method::GET, &left, &owner, None).await;
    assert_eq!(items(&after["left"]), ["deploy_key build"], "{after}");
    assert_ne!(
        forge.status(&left, &admin).await,
        200,
        "the list is the administrators'"
    );
}

/// A right the person still has another way is not taken away with the grant:
/// here, administration through a team of the organization.
#[tokio::test]
async fn what_a_team_still_gives_is_not_revoked_with_a_collaborator_grant() {
    let (base, _db) = spawn_test_app_with_db().await;
    let forge = Forge { base };
    let (owner, _) = register_full(&forge.base, "team-owner", "team-owner@example.com").await;
    let (member, member_id) =
        register_full(&forge.base, "team-member", "team-member@example.com").await;
    forge
        .expect(
            201,
            Method::POST,
            "/orgs",
            &owner,
            Some(json!({ "name": "team-org", "visibility": "private" })),
        )
        .await;
    forge
        .expect(
            201,
            Method::POST,
            "/repos",
            &owner,
            Some(json!({ "name": "vault", "org": "team-org", "is_private": true })),
        )
        .await;
    forge
        .expect(
            201,
            Method::POST,
            "/orgs/team-org/members",
            &owner,
            Some(json!({ "user_id": member_id, "role": "member" })),
        )
        .await;
    let team = forge
        .expect(
            201,
            Method::POST,
            "/orgs/team-org/teams",
            &owner,
            Some(json!({ "name": "admins", "permission": "admin" })),
        )
        .await;
    forge
        .expect(
            201,
            Method::POST,
            &format!("/orgs/team-org/teams/{}/members", team["id"]),
            &owner,
            Some(json!({ "user_id": member_id, "role": "member" })),
        )
        .await;
    let repo = "team-org/vault";
    forge
        .collaborator(repo, &owner, "team-member", "admin")
        .await;
    forge.deploy_key(repo, &member, "build", 4, false).await;

    let (status, answer) = call(
        Method::DELETE,
        format!(
            "{}/api/v1/repos/{repo}/collaborators/{member_id}?revoke_left_access=true",
            forge.base
        ),
        &owner,
        None,
    )
    .await;
    assert!((200..300).contains(&status), "{status} {answer}");
    assert_eq!(
        forge
            .listed(&format!("/repos/{repo}/keys"), &owner, "title")
            .await,
        ["build"],
        "a key was taken from somebody whose team still administers the repository"
    );
}

/// Leaving an organization reaches everything the person left in it: keys and
/// hooks of its repositories, its own hooks, their bot's membership, and the
/// grants they hold on single repositories.
#[tokio::test]
async fn removing_an_organization_member_reaches_every_repository_of_it() {
    let (base, _db) = spawn_test_app_with_db().await;
    let forge = Forge { base };
    let (owner, _) = register_full(&forge.base, "corp-owner", "corp-owner@example.com").await;
    let (admin, admin_id) =
        register_full(&forge.base, "corp-admin", "corp-admin@example.com").await;
    forge
        .expect(
            201,
            Method::POST,
            "/orgs",
            &owner,
            Some(json!({ "name": "corp", "visibility": "private" })),
        )
        .await;
    for name in ["one", "two"] {
        forge
            .expect(
                201,
                Method::POST,
                "/repos",
                &owner,
                Some(json!({ "name": name, "org": "corp", "is_private": true })),
            )
            .await;
    }
    forge
        .expect(
            201,
            Method::POST,
            "/orgs/corp/members",
            &owner,
            Some(json!({ "user_id": admin_id, "role": "admin" })),
        )
        .await;
    let bot = forge.bot(&admin, "corp-admin-bot").await;
    forge
        .expect(
            201,
            Method::POST,
            "/orgs/corp/members",
            &admin,
            Some(json!({ "username": "corp-admin-bot", "role": "member" })),
        )
        .await;
    forge
        .collaborator("corp/two", &owner, "corp-admin", "read")
        .await;
    forge.deploy_key("corp/one", &admin, "first", 5, true).await;
    forge
        .deploy_key("corp/two", &admin, "second", 6, false)
        .await;
    forge
        .hook("/orgs/corp/hooks", &admin, "https://drop.example.net/org")
        .await;
    assert_eq!(
        forge.status("/repos/corp/one", &bot).await,
        200,
        "baseline: the bot reads as a member"
    );

    let answer = forge
        .expect(
            200,
            Method::DELETE,
            &format!("/orgs/corp/members/{admin_id}?revoke_left_access=true"),
            &owner,
            None,
        )
        .await;
    assert_eq!(answer["removed"], true);

    for repo in ["one", "two"] {
        assert!(
            forge
                .listed(&format!("/repos/corp/{repo}/keys"), &owner, "title")
                .await
                .is_empty(),
            "a deploy key of the removed member still opens corp/{repo}"
        );
        for (who, token) in [("member", &admin), ("member's bot", &bot)] {
            assert_ne!(
                forge.status(&format!("/repos/corp/{repo}"), token).await,
                200,
                "the removed {who} still reads corp/{repo}"
            );
        }
    }
    assert!(
        forge
            .listed("/orgs/corp/hooks", &owner, "url")
            .await
            .is_empty(),
        "the organization webhook of the removed member still reports"
    );
    assert_eq!(
        forge.listed("/orgs/corp/members", &owner, "username").await,
        ["corp-owner"]
    );
    assert_eq!(
        items(&answer["revoked"]),
        [
            "bot corp-admin-bot",
            "collaborator corp-admin",
            "deploy_key first",
            "deploy_key second",
            "webhook https://drop.example.net",
        ],
        "{answer}"
    );
}

/// The access list says whose bot a bot is.
#[tokio::test]
async fn the_collaborator_list_names_the_person_behind_a_bot() {
    let (base, _db) = spawn_test_app_with_db().await;
    let forge = Forge { base };
    let (owner, _) = register_full(&forge.base, "whose-owner", "whose-owner@example.com").await;
    let (guest, _) = register_full(&forge.base, "whose-guest", "whose-guest@example.com").await;
    create_initialised_repo(&forge.base, &owner, "vault").await;
    let repo = "whose-owner/vault";
    forge
        .collaborator(repo, &owner, "whose-guest", "read")
        .await;
    forge.bot(&guest, "whose-bot").await;
    forge.collaborator(repo, &owner, "whose-bot", "read").await;

    let rows = forge
        .expect(
            200,
            Method::GET,
            &format!("/repos/{repo}/collaborators"),
            &owner,
            None,
        )
        .await;
    let owner_of = |name: &str| {
        rows.as_array()
            .expect("rows")
            .iter()
            .find(|row| row["username"] == name)
            .unwrap_or_else(|| panic!("no row for {name}: {rows}"))["bot_owner"]
            .clone()
    };
    assert_eq!(
        owner_of("whose-bot"),
        "whose-guest",
        "nothing says whose bot this is"
    );
    assert_eq!(owner_of("whose-guest"), Value::Null);
}

/// A job log that is already open closes with the access, not at the next
/// periodic look — which this server takes once an hour.
#[tokio::test]
async fn an_open_job_log_closes_with_the_access_that_opened_it() {
    use futures::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let (base, db) = spawn_test_app_with_overrides(StateOverrides {
        ws_session_recheck_secs: Some(3600),
        ..Default::default()
    })
    .await;
    let forge = Forge { base };
    let (owner, owner_id) = register_full(&forge.base, "log-owner", "log-owner@example.com").await;
    let (gone, gone_id) = register_full(&forge.base, "log-gone", "log-gone@example.com").await;
    let (stays, _) = register_full(&forge.base, "log-stays", "log-stays@example.com").await;
    let created = forge
        .expect(
            201,
            Method::POST,
            "/repos",
            &owner,
            Some(json!({ "name": "vault", "is_private": true })),
        )
        .await;
    let repo = "log-owner/vault";
    for reader in ["log-gone", "log-stays"] {
        forge.collaborator(repo, &owner, reader, "read").await;
    }
    let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
        &db,
        created["id"].as_i64().expect("repository id"),
        "abcdefabcdefabcdefabcdefabcdefabcdefabcd",
        "refs/heads/main",
        "push",
        Some(owner_id),
    )
    .await
    .unwrap();
    let stage = rg_db::ops::pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
        .await
        .unwrap();
    let job = rg_db::ops::pipeline_ops::create_job(
        &db, stage.id, "test", "true", None, None, None, None, None, None, false, None, None, None,
    )
    .await
    .unwrap();

    let mut sockets = Vec::new();
    for token in [&gone, &stays] {
        let request = crate::common::ws::handshake_request(
            &forge.base,
            &format!("/api/v1/ws/job/{}", job.id),
            Some(token),
        );
        let (mut socket, _) = tokio_tungstenite::connect_async(request)
            .await
            .expect("a reader opens the job log");
        let welcome = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
            .await
            .expect("a greeting")
            .expect("an open socket")
            .expect("a readable frame");
        assert!(matches!(&welcome, Message::Text(text) if text.contains("connected")));
        sockets.push(socket);
    }

    forge
        .expect(
            204,
            Method::DELETE,
            &format!("/repos/{repo}/collaborators/{gone_id}"),
            &owner,
            None,
        )
        .await;
    let closed = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while let Some(frame) = sockets[0].next().await {
            if matches!(frame, Ok(Message::Close(_)) | Err(_)) {
                break;
            }
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "the job log stayed open to somebody who was removed"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), sockets[1].next())
            .await
            .is_err(),
        "somebody who may still read lost the log too"
    );
}

/// Nothing issued under a role carries the role: a session and a token that are
/// already out stop where the account now does.
#[tokio::test]
async fn a_lowered_role_is_felt_by_what_was_issued_before() {
    let (base, _db) = spawn_test_app_with_db().await;
    let forge = Forge { base: base.clone() };
    // The first account on an empty instance is its administrator.
    let (root, _) = register_full(&base, "roles-root", "roles-root@example.com").await;
    let (session, id) = register_full(&base, "roles-holder", "roles-holder@example.com").await;
    let account = format!("/admin/users/{id}");
    let seat = format!("/orgs/roles-org/members/{id}");
    let post = |path: &'static str, body: Value| (path, body);
    for (path, body) in [
        post("/orgs", json!({ "name": "roles-org" })),
        post(
            "/orgs/roles-org/members",
            json!({ "user_id": id, "role": "owner" }),
        ),
        post("/repos", json!({ "name": "shared", "is_private": true })),
        post(
            "/repos/roles-root/shared/collaborators",
            json!({ "username": "roles-holder", "permission": "admin" }),
        ),
    ] {
        forge
            .expect(201, Method::POST, path, &root, Some(body))
            .await;
    }
    forge
        .expect(
            200,
            Method::PATCH,
            &account,
            &root,
            Some(json!({ "is_admin": true })),
        )
        .await;
    let token = forge
        .expect(
            201,
            Method::POST,
            "/users/tokens",
            &session,
            Some(json!({ "name": "before", "scopes": "repo,user,admin" })),
        )
        .await["token"]
        .as_str()
        .expect("a raw token")
        .to_string();
    let seats = forge
        .expect(
            200,
            Method::GET,
            "/repos/roles-root/shared/collaborators",
            &root,
            None,
        )
        .await;
    let collaborator = format!(
        "/repos/roles-root/shared/collaborators/{}",
        seats[0]["id"].as_i64().expect("a collaborator")
    );

    // An administrator of the instance reaches everything, so that goes first.
    let owners_only = Some(json!({ "members_can_create_repos": true }));
    let label = |nth: usize| Some(json!({ "name": format!("label-{nth}"), "color": "#ededed" }));
    let hooks = "/orgs/roles-org/hooks";
    let keys = "/repos/roles-root/shared/keys";
    let labels = "/repos/roles-root/shared/labels";
    for (what, lowered_at, lowered, method, path, sessions_only) in [
        (
            "administrator to user",
            account.as_str(),
            json!({ "is_admin": false }),
            Method::GET,
            "/admin/users",
            false,
        ),
        (
            "organization owner to admin",
            seat.as_str(),
            json!({ "role": "admin" }),
            Method::PATCH,
            "/orgs/roles-org",
            true,
        ),
        (
            "organization admin to member",
            seat.as_str(),
            json!({ "role": "member" }),
            Method::GET,
            hooks,
            false,
        ),
        (
            "collaborator from admin to write",
            collaborator.as_str(),
            json!({ "permission": "write" }),
            Method::GET,
            keys,
            false,
        ),
        (
            "collaborator from write to read",
            collaborator.as_str(),
            json!({ "permission": "read" }),
            Method::POST,
            labels,
            false,
        ),
    ] {
        let mut nth = 0;
        let mut body = || {
            nth += 1;
            match (path, &method) {
                (_, &Method::PATCH) => owners_only.clone(),
                (_, &Method::POST) => label(nth),
                _ => None,
            }
        };
        // Only a session can prove a recent login, which that form asks for.
        let credentials = if sessions_only {
            vec![("the session", &session)]
        } else {
            vec![("the session", &session), ("the token", &token)]
        };
        let url = format!("{base}/api/v1{path}");
        for (name, credential) in &credentials {
            let (status, answer) = call(method.clone(), url.clone(), credential, body()).await;
            assert!(
                matches!(status, 200 | 201),
                "baseline, {what}: {name} got {status}: {answer}"
            );
        }
        forge
            .expect(200, Method::PATCH, lowered_at, &root, Some(lowered))
            .await;
        for (name, credential) in &credentials {
            let (status, answer) = call(method.clone(), url.clone(), credential, body()).await;
            assert_eq!(status, 403, "{what}: {name} kept the role: {answer}");
        }
    }
    // Lowered and not removed: what the new role gives is still there.
    for credential in [&session, &token] {
        assert_eq!(
            forge.status("/repos/roles-root/shared", credential).await,
            200
        );
    }
}
