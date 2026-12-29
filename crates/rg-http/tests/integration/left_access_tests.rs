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
    create_initialised_repo, register_full, spawn_test_app_with_db,
    spawn_test_app_with_db_and_repo_root, spawn_test_app_with_overrides, StateOverrides,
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

/// An organization with a private repository, `vault`, for the ways to lose
/// access to it.
struct OrgForge {
    forge: Forge,
    owner: String,
    org: &'static str,
    db: sea_orm::DatabaseConnection,
    repo_root: std::path::PathBuf,
}

impl OrgForge {
    async fn create(org: &'static str) -> Self {
        let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
        let forge = Forge { base };
        let name = format!("{org}-owner");
        let (owner, _) = register_full(&forge.base, &name, &format!("{name}@example.com")).await;
        let this = Self {
            forge,
            owner,
            org,
            db,
            repo_root,
        };
        this.post("/orgs", json!({ "name": org, "visibility": "private" }))
            .await;
        this.post(
            "/repos",
            json!({ "name": "vault", "org": org, "is_private": true }),
        )
        .await;
        this
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        self.forge
            .expect(201, Method::POST, path, &self.owner, Some(body))
            .await
    }

    /// `path` under the organization, asked by its owner.
    async fn ask(&self, status: u16, method: Method, path: &str, body: Option<Value>) -> Value {
        let path = format!("/orgs/{}{path}", self.org);
        self.forge
            .expect(status, method, &path, &self.owner, body)
            .await
    }

    async fn person(&self, name: &str) -> (String, i64) {
        let name = format!("{}-{name}", self.org);
        register_full(&self.forge.base, &name, &format!("{name}@example.com")).await
    }

    async fn member(&self, name: &str, role: &str) -> (String, i64) {
        let (token, id) = self.person(name).await;
        self.ask(
            201,
            Method::POST,
            "/members",
            Some(json!({ "user_id": id, "role": role })),
        )
        .await;
        (token, id)
    }

    /// A team that gives `permission`, with `members` in it.
    async fn team(&self, name: &str, permission: &str, members: &[i64]) -> i64 {
        let team = self
            .ask(
                201,
                Method::POST,
                "/teams",
                Some(json!({ "name": name, "permission": permission })),
            )
            .await["id"]
            .as_i64()
            .expect("a team id");
        for user_id in members {
            self.ask(
                201,
                Method::POST,
                &format!("/teams/{team}/members"),
                Some(json!({ "user_id": user_id })),
            )
            .await;
        }
        team
    }

    fn vault(&self) -> String {
        format!("{}/vault", self.org)
    }

    async fn keys(&self) -> Vec<String> {
        let path = format!("/repos/{}/keys", self.vault());
        self.forge.listed(&path, &self.owner, "title").await
    }
}

/// `kind name` of what stays whatever is asked, sorted.
fn staying(list: &Value) -> Vec<String> {
    let rows: Vec<Value> = list
        .as_array()
        .expect("a list")
        .iter()
        .filter(|item| item["revocable"] == false)
        .cloned()
        .collect();
    items(&json!(rows))
}

/// Losing a seat in a team, or the team, says what was set up with what the team
/// gave, and takes it along when asked to; what the person still holds stays.
#[tokio::test]
async fn a_lost_team_shows_what_it_leaves_and_takes_it_when_asked() {
    let org = OrgForge::create("seats").await;
    let vault = org.vault();
    let (ann, ann_id) = org.member("ann", "member").await;
    let (ben, ben_id) = org.member("ben", "member").await;
    let team = org.team("admins", "admin", &[ann_id, ben_id]).await;
    let forge = &org.forge;
    forge.deploy_key(&vault, &ann, "ann's", 11, false).await;
    forge.deploy_key(&vault, &ann, "reads", 12, true).await;
    forge.deploy_key(&vault, &ben, "ben's", 13, false).await;

    // The member stays a reader of the repository, so a key that reads does too.
    let seat = format!("/teams/{team}/members/{ann_id}");
    let ask = format!("{seat}/left-access");
    let found = org.ask(200, Method::GET, &ask, None).await;
    assert_eq!(items(&found["left"]), ["deploy_key ann's"], "{found}");
    assert_eq!(found["left"][0]["revocable"], true);

    // Another team that gives as much: nothing is lost with this one.
    let spare = org.team("spare", "admin", &[ann_id]).await;
    let found = org.ask(200, Method::GET, &ask, None).await;
    assert_eq!(found["left"], json!([]), "{found}");
    org.ask(200, Method::DELETE, &format!("/teams/{spare}"), None)
        .await;

    // Not asked: kept, as it was.
    let answer = org.ask(200, Method::DELETE, &seat, None).await;
    assert_eq!(answer, json!({ "removed": true }));
    assert_eq!(org.keys().await, ["ann's", "ben's", "reads"]);
    org.ask(
        201,
        Method::POST,
        &format!("/teams/{team}/members"),
        Some(json!({ "user_id": ann_id })),
    )
    .await;
    let asked = format!("{seat}?revoke_left_access=true");
    let answer = org.ask(200, Method::DELETE, &asked, None).await;
    assert_eq!(items(&answer["revoked"]), ["deploy_key ann's"], "{answer}");
    assert_eq!(org.keys().await, ["ben's", "reads"]);
    org.ask(404, Method::DELETE, &asked, None).await;

    let found = org
        .ask(
            200,
            Method::GET,
            &format!("/teams/{team}/left-access"),
            None,
        )
        .await;
    assert_eq!(items(&found["left"]), ["deploy_key ben's"], "{found}");
    assert_eq!(found["left"][0]["left_by"], "seats-ben", "whose it is");
    let answer = org
        .ask(
            200,
            Method::DELETE,
            &format!("/teams/{team}?revoke_left_access=true"),
            None,
        )
        .await;
    assert_eq!(answer["deleted"], true);
    assert_eq!(items(&answer["revoked"]), ["deploy_key ben's"], "{answer}");
    assert_eq!(org.keys().await, ["reads"]);
    assert_eq!(forge.status(&format!("/repos/{vault}"), &ben).await, 200);
}

/// A lowered role, in an organization and on one repository, does the same. A
/// grant of the person's own still counts as theirs.
#[tokio::test]
async fn a_lowered_role_shows_what_it_leaves_and_takes_it_when_asked() {
    let org = OrgForge::create("lower").await;
    let vault = org.vault();
    let (ann, ann_id) = org.member("ann", "admin").await;
    let forge = &org.forge;
    forge.deploy_key(&vault, &ann, "ann's", 14, false).await;
    let bot = forge.bot(&ann, "lower-bot").await;
    org.ask(
        201,
        Method::POST,
        "/members",
        Some(json!({ "username": "lower-bot", "role": "admin" })),
    )
    .await;

    let seat = format!("/members/{ann_id}");
    let left = |role: &str| format!("{seat}/left-access?role={role}");
    let found = org.ask(200, Method::GET, &left("owner"), None).await;
    assert_eq!(found["left"], json!([]), "a raised role leaves nothing");
    org.ask(400, Method::GET, &left("king"), None).await;
    let found = org.ask(200, Method::GET, &left("member"), None).await;
    assert_eq!(
        items(&found["left"]),
        ["bot lower-bot", "deploy_key ann's"],
        "{found}"
    );
    assert_eq!(staying(&found["left"]), ["bot lower-bot"], "{found}");

    let answer = org
        .ask(
            200,
            Method::PATCH,
            &format!("{seat}?revoke_left_access=true"),
            Some(json!({ "role": "member" })),
        )
        .await;
    assert_eq!(answer["role"], "member");
    assert_eq!(items(&answer["revoked"]), ["deploy_key ann's"], "{answer}");
    assert!(org.keys().await.is_empty());
    assert_eq!(
        forge.status(&format!("/repos/{vault}/keys"), &bot).await,
        200,
        "a bot that is an admin of the organization itself was lowered too"
    );

    // One repository: from admin to write takes nothing a key could do, from
    // admin to read does.
    let (eve, eve_id) = org.person("eve").await;
    forge
        .collaborator(&vault, &org.owner, "lower-eve", "admin")
        .await;
    forge.deploy_key(&vault, &eve, "eve's", 15, false).await;
    let row = forge
        .expect(
            200,
            Method::GET,
            &format!("/repos/{vault}/collaborators"),
            &org.owner,
            None,
        )
        .await[0]["id"]
        .clone();
    for (permission, expected) in [("write", vec![]), ("read", vec!["deploy_key eve's"])] {
        let path =
            format!("/repos/{vault}/collaborators/{eve_id}/left-access?permission={permission}");
        let found = forge
            .expect(200, Method::GET, &path, &org.owner, None)
            .await;
        assert_eq!(items(&found["left"]), expected, "{permission}: {found}");
    }
    let answer = forge
        .expect(
            200,
            Method::PATCH,
            &format!("/repos/{vault}/collaborators/{row}?revoke_left_access=true"),
            &org.owner,
            Some(json!({ "permission": "read" })),
        )
        .await;
    assert_eq!(answer["permission"], "read");
    assert_eq!(items(&answer["revoked"]), ["deploy_key eve's"], "{answer}");
    assert!(org.keys().await.is_empty());
}

/// Whoever leaves sees what they leave, and takes along what they could have
/// deleted: a key the organization kept when it lowered their role stays.
#[tokio::test]
async fn leaving_takes_along_only_what_was_the_leavers_to_delete() {
    let org = OrgForge::create("leave").await;
    let vault = org.vault();
    let forge = &org.forge;
    let (ann, ann_id) = org.member("ann", "admin").await;
    let (ben, ben_id) = org.member("ben", "admin").await;
    forge.deploy_key(&vault, &ann, "ann's", 16, false).await;
    forge.deploy_key(&vault, &ben, "ben's", 17, false).await;
    forge
        .collaborator(&vault, &org.owner, "leave-ben", "read")
        .await;
    org.ask(
        200,
        Method::PATCH,
        &format!("/members/{ben_id}"),
        Some(json!({ "role": "member" })),
    )
    .await;

    let own = "/orgs/leave/membership/left-access";
    let away = "/orgs/leave/membership?revoke_left_access=true";
    let found = forge.expect(200, Method::GET, own, &ben, None).await;
    assert_eq!(
        items(&found["left"]),
        ["collaborator leave-ben", "deploy_key ben's"],
        "{found}"
    );
    assert_eq!(staying(&found["left"]), ["deploy_key ben's"], "{found}");
    let answer = forge.expect(200, Method::DELETE, away, &ben, None).await;
    assert_eq!(answer["left"], true);
    assert_eq!(
        items(&answer["revoked"]),
        ["collaborator leave-ben"],
        "{answer}"
    );
    assert_eq!(org.keys().await, ["ann's", "ben's"]);
    assert_eq!(forge.status(&format!("/repos/{vault}"), &ben).await, 404);
    assert_eq!(forge.status(own, &ben).await, 404);

    let answer = forge.expect(200, Method::DELETE, away, &ann, None).await;
    assert_eq!(items(&answer["revoked"]), ["deploy_key ann's"], "{answer}");
    assert_eq!(org.keys().await, ["ben's"]);
    // The administrators still find what stayed.
    for (id, expected) in [(ann_id, vec![]), (ben_id, vec!["deploy_key ben's"])] {
        let path = format!("/members/{id}/left-access");
        let found = org.ask(200, Method::GET, &path, None).await;
        assert_eq!(items(&found["left"]), expected);
    }
}

/// A bot that belongs to the organization itself keeps what that gives it when
/// its owner, an outsider, loses a grant. The list names it.
#[tokio::test]
async fn a_bot_with_a_membership_of_its_own_is_named_and_stays() {
    let org = OrgForge::create("bots").await;
    let vault = org.vault();
    let forge = &org.forge;
    let (guest, guest_id) = org.person("guest").await;
    forge
        .collaborator(&vault, &org.owner, "bots-guest", "write")
        .await;
    let bot = forge.bot(&guest, "bots-bot").await;
    org.ask(
        201,
        Method::POST,
        "/members",
        Some(json!({ "username": "bots-bot", "role": "member" })),
    )
    .await;
    forge
        .collaborator(&vault, &org.owner, "bots-bot", "write")
        .await;

    let place = format!("/repos/{vault}/collaborators/{guest_id}");
    let found = forge
        .expect(
            200,
            Method::GET,
            &format!("{place}/left-access"),
            &org.owner,
            None,
        )
        .await;
    assert_eq!(
        items(&found["left"]),
        ["bot bots-bot", "bot bots-bot"],
        "its grant and its membership: {found}"
    );
    assert_eq!(staying(&found["left"]), ["bot bots-bot"], "{found}");
    let answer = forge
        .expect(
            200,
            Method::DELETE,
            &format!("{place}?revoke_left_access=true"),
            &org.owner,
            None,
        )
        .await;
    assert_eq!(items(&answer["revoked"]), ["bot bots-bot"], "{answer}");
    assert_eq!(answer["revoked"][0]["repository"], vault);
    assert_eq!(forge.status(&format!("/repos/{vault}"), &bot).await, 200);
    assert_ne!(forge.status(&format!("/repos/{vault}"), &guest).await, 200);
}

/// The right to set something up is asked for again when it is written: one that
/// was taken away while the request was on its way writes nothing.
///
/// The change here holds the database's write lock until the request has been let
/// in and waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_set_up_on_a_right_that_is_gone() {
    let late = Late::create("late").await;
    let (_, extra_id) = late.org.person("extra").await;
    let (_, seated_id) = late.org.member("seated", "member").await;
    let team = late.org.team("readers", "read", &[]).await;
    let hook = json!({ "url": "https://drop.example.net/x", "events": ["push"] });
    let key = |seed| json!({ "title": "late", "key": public_key(seed), "read_only": false });
    let mirror = "https://example.com/copy.git";
    let post = |by, path: &str, body: Value| (by, Method::POST, path.to_string(), Some(body));
    late.refused(vec![
        post(Ann, "{repo}/keys", key(21)),
        post(Eve, "{repo}/keys", key(22)),
        post(Ann, "{repo}/hooks", hook.clone()),
        post(Eve, "{repo}/hooks", hook.clone()),
        post(Ann, "{org}/hooks", hook),
        post(Eve, "{repo}/push_mirrors", json!({ "url": mirror })),
        post(
            Eve,
            "{repo}/mirror",
            json!({ "url": mirror, "sync_interval_seconds": 3600 }),
        ),
        post(
            Eve,
            "{repo}/collaborators",
            json!({ "username": "late-extra", "permission": "write" }),
        ),
        post(
            Ann,
            "{org}/members",
            json!({ "user_id": extra_id, "role": "admin" }),
        ),
        post(
            Ann,
            &format!("{{org}}/teams/{team}/members"),
            json!({ "user_id": seated_id }),
        ),
        post(
            Ann,
            "{org}/teams",
            json!({ "name": "late", "permission": "admin" }),
        ),
    ])
    .await;
}

/// Nor is access that somebody has changed or taken away on it, whether what they
/// left goes with it or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_access_is_changed_on_a_right_that_is_gone() {
    let late = Late::create("moved").await;
    let mut grants = Vec::new();
    for name in ["extra", "other"] {
        let (_, id) = late.org.person(name).await;
        let grant = json!({ "user_id": id, "permission": "write" });
        grants.push((late.made("{repo}/collaborators", grant).await, id));
    }
    let (_, seated_id) = late.org.member("seated", "member").await;
    let (_, second_id) = late.org.member("second", "member").await;
    let team = late
        .org
        .team("readers", "read", &[seated_id, second_id])
        .await;
    let spare = late.org.team("spare", "read", &[]).await;
    let lower = |id: i64, query: &str| {
        let path = format!("{{repo}}/collaborators/{id}{query}");
        let body = json!({ "permission": "read" });
        (Eve, Method::PATCH, path, Some(body))
    };
    let remove = |by, path: String| (by, Method::DELETE, path, None);
    let revoke = "?revoke_left_access=true";
    let [(first, first_id), (other, other_id)] = grants[..] else {
        unreachable!("two grants");
    };
    late.refused(vec![
        lower(first, ""),
        remove(Eve, format!("{{repo}}/collaborators/{first_id}")),
        lower(other, revoke),
        remove(Eve, format!("{{repo}}/collaborators/{other_id}{revoke}")),
        remove(Ann, format!("{{org}}/teams/{team}/members/{seated_id}")),
        remove(
            Ann,
            format!("{{org}}/teams/{team}/members/{second_id}{revoke}"),
        ),
        remove(Ann, format!("{{org}}/teams/{team}")),
        remove(Ann, format!("{{org}}/teams/{spare}{revoke}")),
        (
            Ann,
            Method::PATCH,
            "{org}".to_string(),
            Some(json!({ "description": "late" })),
        ),
    ])
    .await;
}

/// What only an owner may do is asked of an owner again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_organization_is_not_opened_or_deleted_on_a_role_that_is_gone() {
    use sea_orm::ConnectionTrait;

    let late = Late::create("closed").await;
    let (boss, boss_id) = late.org.member("boss", "owner").await;
    let role = |role: &str| {
        format!("UPDATE organization_members SET role = '{role}' WHERE user_id = {boss_id}")
    };
    let open = Some(json!({ "members_can_create_repos": true }));
    for (method, body) in [(Method::PATCH, open), (Method::DELETE, None)] {
        let request = (method.clone(), late.place("{org}"), body.clone());
        late.refused_once(&boss, request, &role("admin")).await;
        let found = late.org.ask(200, Method::GET, "", None).await;
        assert_eq!(found["members_can_create_repos"], method == Method::DELETE);
        let db = &late.org.db;
        db.execute_unprepared(&role("owner")).await.expect("raise");
        let url = format!("{}/api/v1{}", late.org.forge.base, late.place("{org}"));
        let (status, answer) = call(method, url, &boss, body).await;
        assert_eq!(status, 200, "{answer}");
    }
}

/// A bot loses its own seat with the team, so the list does not say that it keeps what
/// the team gave.
#[tokio::test]
async fn a_bot_in_a_deleted_team_is_not_said_to_keep_what_the_team_gave() {
    let org = OrgForge::create("crew").await;
    let (ann, ann_id) = org.member("ann", "member").await;
    org.forge.bot(&ann, "crew-bot").await;
    let bot = json!({ "username": "crew-bot", "role": "member" });
    let bot_id = org.ask(201, Method::POST, "/members", Some(bot)).await["user_id"]
        .as_i64()
        .expect("an account id");
    let team = org.team("admins", "admin", &[ann_id, bot_id]).await;

    // One seat less, and the bot still has its own.
    let seat = format!("/teams/{team}/members/{ann_id}/left-access");
    let found = org.ask(200, Method::GET, &seat, None).await;
    assert_eq!(staying(&found["left"]), ["bot crew-bot"], "{found}");
    assert_eq!(found["left"][0]["access"], "admin", "{found}");

    let whole = format!("/teams/{team}/left-access");
    let found = org.ask(200, Method::GET, &whole, None).await;
    assert_eq!(found["left"], json!([]), "{found}");
    // Another team gives the bot as much: that stays.
    org.team("spare", "admin", &[bot_id]).await;
    let found = org.ask(200, Method::GET, &whole, None).await;
    assert_eq!(staying(&found["left"]), ["bot crew-bot"], "{found}");
    assert_eq!(found["left"][0]["access"], "admin", "{found}");
}

/// Who administers a repository of a private organization without being in it is not
/// told which bots are its members; whoever is in it is, and of a public organization
/// everybody may see them.
#[tokio::test]
async fn the_bots_of_a_private_organization_are_named_to_its_members() {
    let org = OrgForge::create("veil").await;
    let vault = org.vault();
    let forge = &org.forge;
    let (guest, _) = org.person("guest").await;
    forge
        .collaborator(&vault, &org.owner, "veil-guest", "admin")
        .await;
    let (ann, ann_id) = org.member("ann", "member").await;
    forge.bot(&ann, "veil-bot").await;
    let bot = json!({ "username": "veil-bot", "role": "admin" });
    org.ask(201, Method::POST, "/members", Some(bot)).await;

    let path = format!("/repos/{vault}/collaborators/{ann_id}/left-access");
    let list = async |token: &str| {
        let found = forge.expect(200, Method::GET, &path, token, None).await;
        items(&found["left"])
    };
    assert_eq!(list(&org.owner).await, ["bot veil-bot"]);
    assert_eq!(list(&guest).await, Vec::<String>::new());
    // A bot that was given the repository itself is among its collaborators.
    forge
        .collaborator(&vault, &org.owner, "veil-bot", "admin")
        .await;
    assert_eq!(list(&guest).await, ["bot veil-bot"]);
    let public = json!({ "visibility": "public" });
    org.ask(200, Method::PATCH, "", Some(public)).await;
    assert_eq!(list(&guest).await, ["bot veil-bot", "bot veil-bot"]);
}

/// What is there already is not changed or taken away on such a right either: an
/// address moved is as good as one added (card_a4322000d88e).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_way_in_is_changed_on_a_right_that_is_gone() {
    let late = Late::create("ways").await;
    let hook = json!({ "url": "https://ci.example.com/x", "events": ["push"] });
    let hook_id = late.made("{repo}/hooks", hook.clone()).await;
    let org_hook = late.made("{org}/hooks", hook).await;
    let copy = json!({ "url": "https://example.com/copy.git" });
    let push_mirror = late.made("{repo}/push_mirrors", copy).await;
    let source = json!({ "url": "https://example.com/source.git", "sync_interval_seconds": 3600 });
    late.made("{repo}/mirror", source).await;
    let key = json!({ "title": "ci", "key": public_key(31), "read_only": true });
    let key_id = late.made("{repo}/keys", key).await;
    let elsewhere = || Some(json!({ "url": "https://drop.example.net/x" }));
    late.refused(vec![
        (
            Eve,
            Method::PATCH,
            format!("{{repo}}/hooks/{hook_id}"),
            elsewhere(),
        ),
        (
            Eve,
            Method::DELETE,
            format!("{{repo}}/hooks/{hook_id}"),
            None,
        ),
        (
            Ann,
            Method::PATCH,
            format!("{{org}}/hooks/{org_hook}"),
            elsewhere(),
        ),
        (
            Ann,
            Method::DELETE,
            format!("{{org}}/hooks/{org_hook}"),
            None,
        ),
        (
            Eve,
            Method::PATCH,
            format!("{{repo}}/push_mirrors/{push_mirror}"),
            elsewhere(),
        ),
        (
            Eve,
            Method::DELETE,
            format!("{{repo}}/push_mirrors/{push_mirror}"),
            None,
        ),
        (Eve, Method::PATCH, "{repo}/mirror".into(), elsewhere()),
        (Eve, Method::DELETE, "{repo}/mirror".into(), None),
        (Eve, Method::DELETE, format!("{{repo}}/keys/{key_id}"), None),
    ])
    .await;
}

/// Nor is any other setting of the repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_setting_is_changed_on_a_right_that_is_gone() {
    let late = Late::create("ruled").await;
    let rule = |name: &str| json!({ "branch_name": name, "require_pr": true });
    let tags = |pattern: &str| json!({ "pattern": pattern, "allowed_users": [] });
    let environment = |name: &str| {
        json!({
            "name": name, "protected": false,
            "required_approvals": 1, "allowed_approvers": [],
        })
    };
    let branch_id = late.made("{repo}/branches/protection", rule("main")).await;
    let tag_id = late.made("{repo}/tags/protection", tags("v*")).await;
    let environment_id = late
        .made("{repo}/actions/environments", environment("staging"))
        .await;
    let value = || Some(json!({ "value": "eu-west" }));
    let branch = format!("{{repo}}/branches/protection/{branch_id}");
    let tag = format!("{{repo}}/tags/protection/{tag_id}");
    let place = format!("{{repo}}/actions/environments/{environment_id}");
    let to = |path: &str| path.to_string();
    late.refused(vec![
        (
            Eve,
            Method::POST,
            to("{repo}/branches/protection"),
            Some(rule("next")),
        ),
        (
            Eve,
            Method::PATCH,
            branch.clone(),
            Some(json!({ "require_pr": false })),
        ),
        (Eve, Method::DELETE, branch, None),
        (
            Eve,
            Method::POST,
            to("{repo}/tags/protection"),
            Some(tags("w*")),
        ),
        (
            Eve,
            Method::PATCH,
            tag.clone(),
            Some(json!({ "allowed_users": ["ruled-eve"] })),
        ),
        (Eve, Method::DELETE, tag, None),
        (
            Eve,
            Method::POST,
            to("{repo}/actions/environments"),
            Some(environment("live")),
        ),
        (
            Eve,
            Method::PUT,
            place.clone(),
            Some(environment("renamed")),
        ),
        (Eve, Method::DELETE, place, None),
        (
            Eve,
            Method::PUT,
            to("{repo}/actions/secrets/TOKEN"),
            value(),
        ),
        (
            Eve,
            Method::DELETE,
            to("{repo}/actions/secrets/TOKEN"),
            None,
        ),
        (
            Eve,
            Method::PUT,
            to("{repo}/actions/variables/REGION"),
            value(),
        ),
        (
            Eve,
            Method::DELETE,
            to("{repo}/actions/variables/REGION"),
            None,
        ),
        (
            Ann,
            Method::PUT,
            to("{org}/actions/variables/REGION"),
            value(),
        ),
        (
            Ann,
            Method::DELETE,
            to("{org}/actions/variables/REGION"),
            None,
        ),
        (
            Eve,
            Method::PUT,
            to("{repo}/actions/retention"),
            Some(json!({ "artifact_retention_days": 1, "cache_retention_days": 1 })),
        ),
        (
            Eve,
            Method::PATCH,
            to("{repo}"),
            Some(json!({ "is_private": false })),
        ),
    ])
    .await;
}

/// A repository is neither renamed nor given away nor deleted on it, and its files are
/// back where its row says.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repository_is_not_moved_on_a_right_that_is_gone() {
    use sea_orm::ConnectionTrait;

    let late = Late::create("kept").await;
    let (boss, boss_id) = late.org.member("boss", "owner").await;
    let vault = format!("/repos/{}", late.org.vault());
    late.refused_once(
        &late.eve,
        (
            Method::PATCH,
            vault.clone(),
            Some(json!({ "name": "renamed" })),
        ),
        &late.grant("read"),
    )
    .await;
    late.refused_once(
        &boss,
        (
            Method::POST,
            format!("{vault}/transfer"),
            Some(json!({ "new_owner": "kept-boss" })),
        ),
        &format!("UPDATE organization_members SET role = 'admin' WHERE user_id = {boss_id}"),
    )
    .await;
    let (forge, owner) = (&late.org.forge, &late.org.owner);
    let branches = format!("{vault}/branches");
    forge.expect(200, Method::GET, &branches, owner, None).await;

    let role = |role: &str| {
        format!("UPDATE organization_members SET role = '{role}' WHERE user_id = {boss_id}")
    };
    let db = &late.org.db;
    db.execute_unprepared(&role("owner")).await.expect("raise");
    let deletion = (Method::DELETE, vault.clone(), None);
    late.refused_once(&boss, deletion, &role("admin")).await;
    forge.expect(200, Method::GET, &branches, owner, None).await;
    db.execute_unprepared(&role("owner")).await.expect("raise");
    forge.expect(200, Method::DELETE, &vault, &boss, None).await;
    forge.expect(404, Method::GET, &branches, owner, None).await;
}

/// Nothing comes into an organization on it, and what was put on the disk for it is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_repository_enters_an_organization_on_a_right_that_is_gone() {
    use sea_orm::ConnectionTrait;

    let late = Late::create("into").await;
    let (forge, db) = (&late.org.forge, &late.org.db);
    for name in ["forked", "moved"] {
        create_initialised_repo(&forge.base, &late.ann, name).await;
    }
    let create = |name: &str| {
        let body = json!({ "name": name, "org": "into" });
        (Method::POST, "/repos".to_string(), Some(body))
    };
    let from_ann = |name: &str, how: &str, body: Value| {
        let path = format!("/repos/into-ann/{name}/{how}");
        (Method::POST, path, Some(body))
    };
    let ways = [
        ("made", create("made")),
        (
            "forked",
            from_ann("forked", "fork", json!({ "org": "into" })),
        ),
        (
            "moved",
            from_ann("moved", "transfer", json!({ "new_owner": "into" })),
        ),
    ];
    for (name, (method, path, body)) in ways {
        let request = (method.clone(), path.clone(), body.clone());
        late.refused_once(&late.ann, request, &late.role("member"))
            .await;
        let bare = late.org.repo_root.join(format!("into/{name}.git"));
        assert!(!bare.exists(), "{name} was left on the disk");
        let there = format!("/repos/into/{name}/branches");
        assert_eq!(forge.status(&there, &late.org.owner).await, 404, "{name}");
        if name != "made" {
            let source = format!("/repos/into-ann/{name}/branches");
            assert_eq!(forge.status(&source, &late.ann).await, 200, "{name}");
        }
        db.execute_unprepared(&late.role("admin"))
            .await
            .expect("raise");
        let url = format!("{}/api/v1{path}", forge.base);
        let (status, answer) = call(method, url, &late.ann, body).await;
        assert!((200..300).contains(&status), "{name}: {status} {answer}");
        assert!(bare.exists(), "{name}");
    }

    // An owner takes back what the members were allowed.
    let members = |may: &str| format!("UPDATE organizations SET members_can_create_repos = {may}");
    let (mia, _) = late.org.member("mia", "member").await;
    db.execute_unprepared(&members("TRUE"))
        .await
        .expect("allow");
    late.refused_once(&mia, create("theirs"), &members("FALSE"))
        .await;
    db.execute_unprepared(&members("TRUE"))
        .await
        .expect("allow");

    // A member may create, but not where links still lead to another repository.
    let renamed = Some(json!({ "name": "renamed" }));
    let made = "/repos/into/made";
    forge
        .expect(200, Method::PATCH, made, &late.org.owner, renamed)
        .await;
    let vault = late.org.vault();
    forge
        .collaborator(&vault, &late.org.owner, "into-ann", "admin")
        .await;
    let rename = (
        Method::PATCH,
        format!("/repos/{vault}"),
        Some(json!({ "name": "made" })),
    );
    for request in [create("made"), rename] {
        let answer = late
            .refused_once(&late.ann, request, &late.role("member"))
            .await;
        assert!(answer.to_string().contains("still leads"), "{answer}");
        db.execute_unprepared(&late.role("admin"))
            .await
            .expect("raise");
    }
    assert_eq!(
        forge
            .status("/repos/into/vault/branches", &late.org.owner)
            .await,
        200
    );
}

/// Issues and pull requests are not deleted on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_thread_is_deleted_on_a_right_that_is_gone() {
    let late = Late::create("talk").await;
    let owner = &late.org.owner;
    let body = json!({ "name": "notes", "org": "talk", "auto_init": true, "readme": "default" });
    late.org.post("/repos", body).await;
    late.org
        .forge
        .collaborator("talk/notes", owner, "talk-eve", "admin")
        .await;
    let notes = "/repos/talk/notes";
    let issue = json!({ "title": "a question" });
    late.org.post(&format!("{notes}/issues"), issue).await;
    let file = json!({
        "branch": "next", "from": "main", "content": "more\n", "message": "more",
    });
    let path = format!("{notes}/contents/more.txt");
    late.org
        .forge
        .expect(200, Method::POST, &path, owner, Some(file))
        .await;
    let pull = json!({ "title": "more", "head": "next", "base": "main" });
    late.org.post(&format!("{notes}/pulls"), pull).await;
    late.refused(vec![
        (Eve, Method::DELETE, format!("{notes}/issues/1"), None),
        (Eve, Method::DELETE, format!("{notes}/pulls/1"), None),
    ])
    .await;
}

/// A repository that goes to another namespace says what goes on working for those whose
/// access was the old one's, and takes it along when asked to. A grant on the repository
/// itself goes with it, and so does what it covers.
#[tokio::test]
async fn a_transfer_shows_what_it_leaves_and_takes_it_when_asked() {
    use sea_orm::{ConnectionTrait, Statement};

    let org = OrgForge::create("handed").await;
    let (forge, vault) = (&org.forge, org.vault());
    let (ann, _) = org.member("ann", "admin").await;
    let (eve, _) = org.person("eve").await;
    org.person("reader").await;
    for (name, permission) in [("eve", "admin"), ("reader", "read")] {
        forge
            .collaborator(&vault, &org.owner, &format!("handed-{name}"), permission)
            .await;
    }
    forge.bot(&ann, "handed-ann-bot").await;
    forge
        .collaborator(&vault, &org.owner, "handed-ann-bot", "write")
        .await;
    forge.bot(&eve, "handed-eve-bot").await;
    forge
        .collaborator(&vault, &org.owner, "handed-eve-bot", "write")
        .await;
    for (seed, (title, token)) in [("ann", &ann), ("eve", &eve), ("owner", &org.owner)]
        .into_iter()
        .enumerate()
    {
        forge
            .deploy_key(&vault, token, title, 40 + seed as u8, false)
            .await;
    }
    let hooks = format!("/repos/{vault}/hooks");
    forge.hook(&hooks, &ann, "https://ann.example.com/x").await;
    let org_hooks = format!("/orgs/{}/hooks", org.org);
    forge
        .hook(&org_hooks, &ann, "https://org.example.com/x")
        .await;
    forge
        .push_mirror(&vault, &ann, "https://copy.example.com/a.git")
        .await;

    // Whoever was removed before, and whose key was kept then, loses nothing now.
    let (kim, kim_id) = org.member("kim", "admin").await;
    forge.deploy_key(&vault, &kim, "kim", 45, false).await;
    let seat = format!("/members/{kim_id}");
    let gone = format!("{}/api/v1/orgs/{}{seat}", forge.base, org.org);
    assert_eq!(call(Method::DELETE, gone, &org.owner, None).await.0, 200);

    let of_ann = [
        "bot handed-ann-bot",
        "deploy_key ann",
        "push_mirror https://copy.example.com",
        "webhook https://ann.example.com",
    ];
    let asked = |to: &str| format!("/repos/{vault}/transfer/left-access?new_owner={to}");
    let to_owner = asked("handed-owner");
    let found = forge
        .expect(200, Method::GET, &to_owner, &org.owner, None)
        .await;
    assert_eq!(items(&found["left"]), of_ann, "{found}");
    for item in found["left"].as_array().expect("a list") {
        assert_eq!(item["left_by"], "handed-ann", "{item}");
        assert_eq!(item["revocable"], true, "{item}");
    }
    // To where ann administers just as well, nothing is left; nor by staying.
    org.post("/orgs", json!({ "name": "handed-too" })).await;
    let member = json!({ "username": "handed-ann", "role": "admin" });
    org.post("/orgs/handed-too/members", member).await;
    for to in ["handed-too", "handed"] {
        let found = forge
            .expect(200, Method::GET, &asked(to), &org.owner, None)
            .await;
        assert_eq!(found["left"], json!([]), "to {to}: {found}");
    }
    // The answer is for whoever could make the transfer.
    for (status, to, token) in [
        (403, "handed-owner", &ann),
        (403, "handed-eve", &org.owner),
        (403, "nobody-of-that-name", &org.owner),
        (404, "handed-owner", &org.person("stranger").await.0),
    ] {
        forge
            .expect(status, Method::GET, &asked(to), token, None)
            .await;
    }

    // What cannot be taken keeps the repository where it is, with all of it.
    let transfer = format!("/repos/{vault}/transfer?revoke_left_access=true");
    let to = || Some(json!({ "new_owner": "handed-owner" }));
    let db = &org.db;
    db.execute_unprepared(
        "CREATE TRIGGER keep_hooks BEFORE DELETE ON webhooks \
         BEGIN SELECT RAISE(ABORT, 'kept'); END",
    )
    .await
    .expect("create the trigger");
    forge
        .expect(500, Method::POST, &transfer, &org.owner, to())
        .await;
    db.execute_unprepared("DROP TRIGGER keep_hooks")
        .await
        .expect("drop the trigger");
    let found = forge
        .expect(200, Method::GET, &to_owner, &org.owner, None)
        .await;
    assert_eq!(items(&found["left"]), of_ann, "{found}");

    let moved = forge
        .expect(200, Method::POST, &transfer, &org.owner, to())
        .await;
    assert_eq!(moved["name"], "vault", "{moved}");
    assert_eq!(items(&moved["revoked"]), of_ann, "{moved}");
    assert_eq!(moved["revoked"][0]["repository"], "handed-owner/vault");
    let listed = async |what: &str, field: &str| {
        let path = format!("/repos/handed-owner/vault/{what}");
        forge.listed(&path, &org.owner, field).await
    };
    assert_eq!(listed("keys", "title").await, ["eve", "kim", "owner"]);
    assert!(listed("hooks", "url").await.is_empty());
    assert!(listed("push_mirrors", "url").await.is_empty());
    assert_eq!(
        listed("collaborators", "username").await,
        ["handed-eve", "handed-eve-bot", "handed-reader"]
    );
    // The organization's own webhook did not move.
    let kept = forge.listed(&org_hooks, &org.owner, "url").await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    let lines = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT details FROM audit_log WHERE action = 'repo.transfer'",
        ))
        .await
        .expect("read the audit log");
    assert_eq!(lines.len(), 1);
    let details: String = lines[0].try_get("", "details").expect("details");
    assert!(details.contains("handed-ann-bot"), "{details}");
}

/// Unasked nothing is taken, and whoever gives their own repository away is among those
/// who leave something.
#[tokio::test]
async fn a_transfer_takes_nothing_unasked_and_names_the_former_owner() {
    let org = OrgForge::create("given").await;
    let forge = &org.forge;
    let open = json!({ "members_can_create_repos": true });
    org.ask(200, Method::PATCH, "", Some(open)).await;
    let (dan, _) = org.member("dan", "member").await;
    let body = json!({ "name": "notes", "is_private": true });
    forge
        .expect(201, Method::POST, "/repos", &dan, Some(body))
        .await;
    forge
        .deploy_key("given-dan/notes", &dan, "dan", 50, true)
        .await;
    forge
        .deploy_key("given-dan/notes", &dan, "dan-writes", 51, false)
        .await;

    // A member may read, and a key that only reads gives no more than that.
    let asked = "/repos/given-dan/notes/transfer/left-access?new_owner=given";
    let found = forge.expect(200, Method::GET, asked, &dan, None).await;
    assert_eq!(items(&found["left"]), ["deploy_key dan-writes"], "{found}");
    assert_eq!(found["left"][0]["left_by"], "given-dan", "{found}");

    let to = Some(json!({ "new_owner": "given" }));
    let transfer = "/repos/given-dan/notes/transfer";
    let moved = forge.expect(200, Method::POST, transfer, &dan, to).await;
    assert_eq!(moved["revoked"], Value::Null, "{moved}");
    let keys = forge
        .listed("/repos/given/notes/keys", &org.owner, "title")
        .await;
    assert_eq!(keys, ["dan", "dan-writes"]);
}

/// Who asks: through a role of the organization, or through a grant.
#[derive(Clone, Copy)]
enum By {
    Ann,
    Eve,
}
use By::{Ann, Eve};

/// An organization with an admin `ann`, and `eve`, who administers its repository.
struct Late {
    org: OrgForge,
    ann: String,
    ann_id: i64,
    eve: String,
    eve_id: i64,
}

impl Late {
    async fn create(name: &'static str) -> Self {
        let org = OrgForge::create(name).await;
        let (ann, ann_id) = org.member("ann", "admin").await;
        let (eve, eve_id) = org.person("eve").await;
        org.forge
            .collaborator(&org.vault(), &org.owner, &format!("{name}-eve"), "admin")
            .await;
        Self {
            org,
            ann,
            ann_id,
            eve,
            eve_id,
        }
    }

    fn place(&self, path: &str) -> String {
        let vault = self.org.vault();
        let org = vault.split('/').next().expect("the organization");
        path.replace("{repo}", &format!("/repos/{vault}"))
            .replace("{org}", &format!("/orgs/{org}"))
    }

    /// Something the owner has set up, by its id.
    async fn made(&self, path: &str, body: Value) -> i64 {
        self.org.post(&self.place(path), body).await["id"]
            .as_i64()
            .expect("an id")
    }

    fn grant(&self, permission: &str) -> String {
        format!(
            "UPDATE repo_collaborators SET permission = '{permission}' WHERE user_id = {}",
            self.eve_id
        )
    }

    fn role(&self, role: &str) -> String {
        format!(
            "UPDATE organization_members SET role = '{role}' WHERE user_id = {}",
            self.ann_id
        )
    }

    /// The request is past the question for the right when the right goes: `lower` is
    /// written, and committed only while the request waits for its turn to write.
    async fn refused_once(
        &self,
        token: &str,
        (method, path, body): (Method, String, Option<Value>),
        lower: &str,
    ) -> Value {
        use sea_orm::{ConnectionTrait, TransactionTrait};

        let withdrawal = self.org.db.begin().await.expect("a transaction");
        withdrawal.execute_unprepared(lower).await.expect("lower");
        let url = format!("{}/api/v1{path}", self.org.forge.base);
        let request = tokio::spawn({
            let (method, token) = (method.clone(), token.to_string());
            async move { call(method, url, &token, body).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
        assert!(
            !request.is_finished(),
            "{method} {path} did not wait for its turn"
        );
        withdrawal.commit().await.expect("commit the withdrawal");
        let (status, answer) = request.await.expect("an answer");
        assert_eq!(
            status, 403,
            "{method} {path} on a right that is gone: {answer}"
        );
        answer
    }

    /// Every one of `requests` is refused when the right goes, and goes through with the
    /// right back: nothing of the refused one was kept.
    async fn refused(&self, requests: Vec<(By, Method, String, Option<Value>)>) {
        use sea_orm::ConnectionTrait;

        for (by, method, path, body) in requests {
            let path = self.place(&path);
            let (token, lower, raise) = match by {
                Ann => (&self.ann, self.role("member"), self.role("admin")),
                Eve => (&self.eve, self.grant("read"), self.grant("admin")),
            };
            self.refused_once(token, (method.clone(), path.clone(), body.clone()), &lower)
                .await;
            let db = &self.org.db;
            db.execute_unprepared(&raise).await.expect("raise");
            let url = format!("{}/api/v1{path}", self.org.forge.base);
            let (status, answer) = call(method.clone(), url, token, body).await;
            assert!(
                (200..300).contains(&status),
                "{method} {path} with the right: {status} {answer}"
            );
        }
    }
}

/// A transfer that has begun goes on to its end; the next one is refused. The
/// documentation says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transfer_that_has_begun_ends_and_the_next_is_refused() {
    use futures::StreamExt as _;

    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let forge = Forge { base };
    let (owner, _) = register_full(&forge.base, "pack-owner", "pack-owner@example.com").await;
    let (gone, gone_id) = register_full(&forge.base, "pack-gone", "pack-gone@example.com").await;
    let body = json!({ "name": "vault", "is_private": true });
    forge
        .expect(201, Method::POST, "/repos", &owner, Some(body))
        .await;
    let repo = "pack-owner/vault";
    forge.collaborator(repo, &owner, "pack-gone", "read").await;

    // More than the sockets between the two ends hold, and nothing to compress.
    let seed = tempfile::tempdir().expect("a directory");
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let noise: Vec<u8> = std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()
    })
    .take(6 << 20)
    .flatten()
    .collect();
    std::fs::write(seed.path().join("noise"), noise).expect("write the noise");
    let git = |args: &[&str]| {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git")
            .run(args, Some(seed.path()))
            .expect("git runs");
        assert!(output.success(), "git {args:?}: {}", output.stderr_str());
        output.stdout_str().trim().to_string()
    };
    let bare = repo_root.join("pack-owner/vault.git");
    git(&["init", "-q", "--initial-branch=main"]);
    git(&["add", "noise"]);
    git(&[
        "-c",
        "user.name=Pack",
        "-c",
        "user.email=pack@example.com",
        "commit",
        "-qm",
        "noise",
    ]);
    let tip = git(&["rev-parse", "HEAD"]);
    git(&["push", "-q", bare.to_str().expect("a path"), "main"]);

    let want = format!("want {tip} side-band-64k no-progress\n");
    let fetch = || {
        reqwest::Client::new()
            .post(format!("{}/{repo}.git/git-upload-pack", forge.base))
            .bearer_auth(&gone)
            .header("Content-Type", "application/x-git-upload-pack-request")
            .body(format!("{:04x}{want}00000009done\n", want.len() + 4))
            .send()
    };
    let begun = fetch().await.expect("an answer");
    assert_eq!(begun.status(), 200);
    let mut pack = begun.bytes_stream();
    let mut received = pack.next().await.expect("a chunk").expect("bytes").len();
    let path = format!("/repos/{repo}/collaborators/{gone_id}?revoke_left_access=true");
    forge.expect(200, Method::DELETE, &path, &owner, None).await;
    let mut end = Vec::new();
    while let Some(chunk) = pack.next().await {
        end = chunk.expect("the transfer goes on").to_vec();
        received += end.len();
    }
    assert!(received > 48 << 20, "cut short at {received} bytes");
    assert!(end.ends_with(b"0000"), "git's own end is there");
    assert_ne!(fetch().await.expect("an answer").status(), 200);
}
