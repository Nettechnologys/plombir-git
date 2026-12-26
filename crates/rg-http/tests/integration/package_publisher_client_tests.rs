//! What `npm`, `twine` and Composer are given and send on the way from
//! publishing a package to installing it (card_01faee5afcc5). The clients
//! themselves run in `package_live_client_tests`.

use base64::Engine as _;
use reqwest::{Client, Method, StatusCode};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, TransactionTrait};
use serde_json::{json, Value};
use sha2::Digest as _;
use tokio::task::JoinHandle;

use crate::common::{
    create_repo, register_full, setup_test_db_with_connections, spawn_test_app_over_db,
    spawn_test_app_with_db_and_repo_root,
};
use crate::package_client_protocol_tests::{access_token, registry};
use crate::package_format_e2e_tests::{tar_gz, zip_archive};

/// The document `npm publish` sends.
fn npm_document(name: &str, version: &str, archive: &[(&str, &[u8])]) -> Value {
    let tarball = tar_gz(archive);
    json!({
        "_id": name,
        "name": name,
        "dist-tags": { "latest": version },
        "versions": { version: { "name": name, "version": version } },
        "_attachments": {
            format!("{name}-{version}.tgz"): {
                "content_type": "application/octet-stream",
                "data": base64::engine::general_purpose::STANDARD.encode(&tarball),
                "length": tarball.len()
            }
        }
    })
}

struct Npm {
    base: String,
    token: String,
    client: Client,
}

impl Npm {
    async fn new() -> Self {
        let (base, token) = registry().await;
        Self {
            base,
            token,
            client: Client::new(),
        }
    }

    /// With a database a test can hold up. Keep the directory: the database is
    /// in it.
    async fn over_a_database() -> (Self, rg_db::DatabaseConnection, tempfile::TempDir) {
        let (db, directory) = setup_test_db_with_connections(6).await;
        let base = spawn_test_app_over_db(db.clone()).await;
        let (session, _) = register_full(&base, "client-owner", "client-owner@example.com").await;
        create_repo(&base, &session, "registry").await;
        let token = access_token(&base, &session).await;
        let npm = Self {
            base,
            token,
            client: Client::new(),
        };
        (npm, db, directory)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> (StatusCode, Value) {
        let mut request = self.client.request(
            method,
            format!(
                "{}/api/v1/repos/client-owner/registry/packages/npm/{path}",
                self.base
            ),
        );
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn put(&self, path: &str, body: &Value) -> (StatusCode, Value) {
        self.send(Method::PUT, path, Some(&self.token), Some(body))
            .await
    }

    async fn delete(&self, path: &str) -> (StatusCode, Value) {
        self.send(Method::DELETE, path, Some(&self.token), None)
            .await
    }

    /// The document as npm asks for it before it changes something.
    async fn for_writing(&self, name: &str) -> Value {
        let (status, document) = self
            .send(Method::GET, &format!("{name}?write=true"), None, None)
            .await;
        assert_eq!(status, StatusCode::OK, "{document}");
        document
    }

    async fn publish(&self, name: &str, version: &str) {
        let manifest = json!({ "name": name, "version": version }).to_string();
        let document = npm_document(
            name,
            version,
            &[("package/package.json", manifest.as_bytes())],
        );
        let (status, answer) = self.put(name, &document).await;
        assert_eq!(status, StatusCode::CREATED, "{name}@{version}: {answer}");
    }
}

fn versions(document: &Value) -> Vec<&str> {
    document["versions"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

/// A package may carry other `package.json` files, for a bundled dependency or
/// a directory of its own, and they may come first in the archive. npm reads
/// the one in the archive's top directory, whatever that directory is called.
#[tokio::test]
async fn npm_metadata_comes_from_the_manifest_at_the_root_of_the_archive() {
    let npm = Npm::new().await;
    for (name, root) in [("client-npm", "package"), ("client-node", "node")] {
        let nested = json!({
            "name": name, "version": "1.0.0", "dependencies": { "foreign": "^9.0.0" }
        })
        .to_string();
        let bundled = json!({ "name": "bundled", "version": "3.2.1" }).to_string();
        let own = json!({
            "name": name, "version": "1.0.0", "dependencies": { "wanted": "^1.0.0" }
        })
        .to_string();
        let paths = [
            format!("{root}/node_modules/bundled/package.json"),
            format!("{root}/package/package.json"),
            format!("{root}/package.json"),
        ];
        let document = npm_document(
            name,
            "1.0.0",
            &[
                (paths[0].as_str(), bundled.as_bytes()),
                (paths[1].as_str(), nested.as_bytes()),
                (paths[2].as_str(), own.as_bytes()),
            ],
        );
        let (status, answer) = npm.put(name, &document).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {answer}");
        let document = npm.for_writing(name).await;
        assert_eq!(
            document["versions"]["1.0.0"]["dependencies"],
            json!({ "wanted": "^1.0.0" }),
            "{document}"
        );
    }

    let bundled = json!({ "name": "client-hollow", "version": "1.0.0" }).to_string();
    let hollow = npm_document(
        "client-hollow",
        "1.0.0",
        &[(
            "package/node_modules/client-hollow/package.json",
            bundled.as_bytes(),
        )],
    );
    let (status, answer) = npm.put("client-hollow", &hollow).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a package without a manifest of its own was published: {answer}"
    );
}

/// npm prints the `error` of an answer as it is, so an object reads
/// `[object Object]`. The web interface and the JSON API keep their own shape.
#[tokio::test]
async fn npm_is_told_the_reason_as_a_string() {
    let npm = Npm::new().await;
    npm.publish("client-npm", "1.0.0").await;
    let manifest = json!({ "name": "other", "version": "2.0.0" }).to_string();
    let foreign = npm_document(
        "client-npm",
        "2.0.0",
        &[("package/package.json", manifest.as_bytes())],
    );

    let refused = npm.put("client-npm", &foreign).await;
    let anonymous = npm
        .send(Method::PUT, "client-npm", None, Some(&foreign))
        .await;
    let dead = npm
        .send(
            Method::PUT,
            "client-npm",
            Some("not-a-token"),
            Some(&foreign),
        )
        .await;
    let absent = npm.send(Method::GET, "client-absent", None, None).await;
    let no_tag = npm.delete("-/package/client-npm/dist-tags/nightly").await;
    for ((status, answer), expected, says) in [
        (refused, StatusCode::BAD_REQUEST, "package.json"),
        (anonymous, StatusCode::UNAUTHORIZED, ""),
        (dead, StatusCode::UNAUTHORIZED, ""),
        (absent, StatusCode::NOT_FOUND, "not found"),
        (no_tag, StatusCode::NOT_FOUND, "not found"),
    ] {
        assert_eq!(status, expected, "{answer}");
        let reason = answer["error"].as_str().unwrap_or_default();
        assert!(!reason.is_empty() && reason.contains(says), "{answer}");
    }

    let browser = npm
        .client
        .get(format!(
            "{}/api/v1/repos/client-owner/registry/packages/npm/client-absent",
            npm.base
        ))
        .header("Sec-Fetch-Site", "same-origin")
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(browser["error"]["message"].is_string(), "{browser}");
    let (_, api) = npm
        .send(Method::GET, "client-absent/versions", None, None)
        .await;
    assert!(api["error"]["message"].is_string(), "{api}");
}

/// `npm deprecate` sends the whole document back with one field changed.
#[tokio::test]
async fn npm_deprecates_a_version_and_takes_it_back() {
    let npm = Npm::new().await;
    npm.publish("client-npm", "1.0.0").await;
    npm.publish("client-npm", "1.1.0").await;

    let mut document = npm.for_writing("client-npm").await;
    document["versions"]["1.0.0"]["deprecated"] = json!("use 1.1.0");
    let (stranger, _) =
        register_full(&npm.base, "client-stranger", "client-stranger@example.com").await;
    let stranger = access_token(&npm.base, &stranger).await;
    let (status, _) = npm
        .send(Method::PUT, "client-npm", Some(&stranger), Some(&document))
        .await;
    assert!(status.is_client_error(), "{status}");
    let (status, answer) = npm.put("client-npm", &document).await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    let mut document = npm.for_writing("client-npm").await;
    assert_eq!(document["versions"]["1.0.0"]["deprecated"], "use 1.1.0");
    assert!(document["versions"]["1.1.0"].get("deprecated").is_none());
    document["versions"]["1.0.0"]["deprecated"] = json!("");
    let (status, answer) = npm.put("client-npm", &document).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let document = npm.for_writing("client-npm").await;
    assert!(
        document["versions"]["1.0.0"].get("deprecated").is_none(),
        "{document}"
    );

    // A version comes with its tarball or not at all, and a document this long
    // is no place for a book.
    let mut invented = document.clone();
    invented["versions"]["9.9.9"] = json!({ "name": "client-npm", "version": "9.9.9" });
    let mut long = document.clone();
    long["versions"]["1.0.0"]["deprecated"] = json!("x".repeat(100_000));
    for refused in [invented, long] {
        let (status, _) = npm.put("client-npm", &refused).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let after = npm.for_writing("client-npm").await;
    assert_eq!(after["versions"], document["versions"]);
}

/// The three requests of `npm unpublish <name>@<version>`, then the one of
/// `npm unpublish <name> --force`.
#[tokio::test]
async fn npm_unpublishes_a_version_and_a_package() {
    let npm = Npm::new().await;
    for version in ["1.0.0", "1.1.0", "2.0.0"] {
        npm.publish("client-npm", version).await;
    }
    let before = npm.for_writing("client-npm").await;
    let old_revision = before["_rev"].as_str().unwrap_or_default().to_owned();
    let mut document = before.clone();
    document["versions"]
        .as_object_mut()
        .unwrap()
        .remove("2.0.0");
    document["dist-tags"]["latest"] = json!("1.1.0");

    let (stranger, _) =
        register_full(&npm.base, "client-stranger", "client-stranger@example.com").await;
    let stranger = access_token(&npm.base, &stranger).await;
    for (method, body) in [(Method::PUT, Some(&document)), (Method::DELETE, None)] {
        let path = format!("client-npm/-rev/{old_revision}");
        let (status, _) = npm.send(method, &path, Some(&stranger), body).await;
        assert!(status.is_client_error(), "{status}");
    }
    assert_eq!(npm.for_writing("client-npm").await, before);

    let (status, answer) = npm
        .put(&format!("client-npm/-rev/{old_revision}"), &document)
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let after = npm.for_writing("client-npm").await;
    assert_eq!(versions(&after), ["1.0.0", "1.1.0"]);
    assert_eq!(after["dist-tags"]["latest"], "1.1.0");
    let revision = after["_rev"].as_str().unwrap().to_owned();
    assert_ne!(revision, old_revision);
    let (status, answer) = npm
        .delete(&format!(
            "client-npm/2.0.0/client-npm-2.0.0.tgz/-rev/{revision}"
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    // The name of a published version is not given to other bytes.
    let manifest = json!({ "name": "client-npm", "version": "2.0.0", "main": "x.js" }).to_string();
    let again = npm_document(
        "client-npm",
        "2.0.0",
        &[("package/package.json", manifest.as_bytes())],
    );
    let (status, _) = npm.put("client-npm", &again).await;
    assert!(status.is_client_error(), "{status}");

    // A document read before somebody else's publish says nothing about the
    // version it does not know.
    npm.publish("client-npm", "3.0.0").await;
    let mut stale = after.clone();
    stale["versions"].as_object_mut().unwrap().remove("1.0.0");
    let path = format!("client-npm/-rev/{revision}");
    assert_eq!(npm.put(&path, &stale).await.0, StatusCode::CONFLICT);
    assert_eq!(npm.delete(&path).await.0, StatusCode::CONFLICT);
    let current = npm.for_writing("client-npm").await;
    assert_eq!(versions(&current), ["1.0.0", "1.1.0", "3.0.0"]);

    let revision = current["_rev"].as_str().unwrap();
    let (status, answer) = npm.delete(&format!("client-npm/-rev/{revision}")).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(versions(&npm.for_writing("client-npm").await).is_empty());
}

/// Run `sql` in a transaction that is committed a second later. Until then its
/// change is not seen, and no other write gets through.
async fn commits_in_a_second(db: &rg_db::DatabaseConnection, sql: &str) -> JoinHandle<()> {
    let transaction = db.begin().await.unwrap();
    let changed = transaction.execute_unprepared(sql).await.unwrap();
    assert!(changed.rows_affected() > 0, "{sql}");
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        transaction.commit().await.unwrap();
    })
}

/// The revision npm sends back names what its user has seen. A change somebody
/// else commits while the request is under way makes it as stale as an earlier
/// one does.
#[tokio::test]
async fn npm_changes_only_the_package_it_has_read() {
    let (npm, db, _directory) = Npm::over_a_database().await;
    let of = |name: &str| format!("package_id = (SELECT id FROM packages WHERE name = '{name}')");
    for (name, meanwhile) in [
        (
            "client-deprecated",
            "UPDATE package_versions SET metadata = '{\"deprecated\":\"theirs\"}' WHERE version = '1.0.0' AND",
        ),
        (
            "client-yanked",
            "UPDATE package_versions SET is_yanked = TRUE WHERE version = '1.0.0' AND",
        ),
        ("client-tagged", "DELETE FROM npm_dist_tags WHERE"),
        (
            "client-published",
            "INSERT INTO package_versions (package_id, version, protocol_variant_key, size, \
             is_yanked, download_count, created_at) SELECT package_id, '3.0.0', '', 0, FALSE, 0, \
             created_at FROM package_versions WHERE version = '2.0.0' AND",
        ),
    ] {
        npm.publish(name, "1.0.0").await;
        npm.publish(name, "2.0.0").await;
        let read = npm.for_writing(name).await;
        let revision = read["_rev"].as_str().unwrap().to_owned();
        let mut deprecated = read.clone();
        deprecated["versions"]["1.0.0"]["deprecated"] = json!("ours");
        let mut without = read;
        without["versions"].as_object_mut().unwrap().remove("1.0.0");

        let theirs = commits_in_a_second(&db, &format!("{meanwhile} {}", of(name))).await;
        let whole = format!("{name}/-rev/{revision}");
        let tarball = format!("{name}/1.0.0/{name}-1.0.0.tgz/-rev/{revision}");
        let answers = tokio::join!(
            npm.put(name, &deprecated),
            npm.put(&whole, &without),
            npm.delete(&tarball),
            npm.delete(&whole),
        );
        theirs.await.unwrap();
        for (status, answer) in [answers.0, answers.1, answers.2, answers.3] {
            assert_eq!(status, StatusCode::CONFLICT, "{name}: {answer}");
        }
        let after = npm.for_writing(name).await;
        let deprecated = &after["versions"]["1.0.0"]["deprecated"];
        assert_ne!(deprecated, "ours", "{name}: {after}");
        assert!(versions(&after).contains(&"2.0.0"), "{name}: {after}");
    }
}

#[tokio::test]
async fn of_two_changes_npm_made_to_one_state_only_one_is_taken() {
    let (npm, db, _directory) = Npm::over_a_database().await;
    npm.publish("client-npm", "1.0.0").await;
    let read = npm.for_writing("client-npm").await;
    let [mut one, mut other] = [read.clone(), read];
    one["versions"]["1.0.0"]["deprecated"] = json!("one");
    other["versions"]["1.0.0"]["deprecated"] = json!("other");

    // Both requests are under way before either can write.
    let held = commits_in_a_second(&db, "UPDATE users SET updated_at = updated_at").await;
    let (first, second) = tokio::join!(npm.put("client-npm", &one), npm.put("client-npm", &other));
    held.await.unwrap();
    let kept = match (first.0, second.0) {
        (StatusCode::OK, StatusCode::CONFLICT) => "one",
        (StatusCode::CONFLICT, StatusCode::OK) => "other",
        _ => panic!("{first:?}, {second:?}"),
    };
    let after = npm.for_writing("client-npm").await;
    assert_eq!(after["versions"]["1.0.0"]["deprecated"], kept);
}

/// Deprecating a version, moving a tag and withdrawing a version arrive as one
/// document and are one change.
#[tokio::test]
async fn an_npm_change_that_fails_halfway_leaves_nothing_behind() {
    let (npm, db, _directory) = Npm::over_a_database().await;
    npm.publish("client-npm", "1.0.0").await;
    npm.publish("client-npm", "2.0.0").await;
    let before = npm.for_writing("client-npm").await;
    let path = format!("client-npm/-rev/{}", before["_rev"].as_str().unwrap());
    let mut document = before.clone();
    document["versions"]["1.0.0"]["deprecated"] = json!("old");
    document["versions"]
        .as_object_mut()
        .unwrap()
        .remove("2.0.0");
    document["dist-tags"]["latest"] = json!("1.0.0");
    let journal = || async {
        rg_db::entities::audit_log::Entity::find()
            .filter(rg_db::entities::audit_log::Column::Action.starts_with("package."))
            .all(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.action)
            .collect::<Vec<_>>()
    };
    let journaled = journal().await;

    db.execute_unprepared(
        "CREATE TRIGGER no_withdrawal BEFORE UPDATE OF is_yanked ON package_versions \
         BEGIN SELECT RAISE(ABORT, 'no withdrawal'); END",
    )
    .await
    .unwrap();
    let (status, answer) = npm.put(&path, &document).await;
    assert!(status.is_server_error(), "{status}: {answer}");
    assert_eq!(npm.for_writing("client-npm").await, before);
    assert_eq!(journal().await, journaled);

    db.execute_unprepared("DROP TRIGGER no_withdrawal")
        .await
        .unwrap();
    let (status, answer) = npm.put(&path, &document).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let after = npm.for_writing("client-npm").await;
    assert_eq!(versions(&after), ["1.0.0"]);
    assert_eq!(after["versions"]["1.0.0"]["deprecated"], "old");
    assert_eq!(after["dist-tags"]["latest"], "1.0.0");
    let mut added = journal().await.split_off(journaled.len());
    added.sort();
    assert_eq!(
        added,
        ["package.deprecate", "package.dist_tag.set", "package.yank"]
    );
}

/// Twine replaces every run of other characters in a project's name with one
/// `-` before it sends the name; the archive keeps the name as it was written.
#[tokio::test]
async fn twine_publishes_a_project_whose_name_has_an_underscore() {
    let (base, token) = registry().await;
    let client = Client::new();
    let upload = |sent: &'static str, version: &'static str| {
        let wheel = zip_archive(&[(
            "client_wheel-1.0.0.dist-info/METADATA",
            b"Metadata-Version: 2.1\nName: client_wheel\nVersion: 1.0.0\n",
        )]);
        let form = reqwest::multipart::Form::new()
            .text(":action", "file_upload")
            .text("protocol_version", "1")
            .text("name", sent)
            .text("version", version)
            .text("filetype", "bdist_wheel")
            .text("sha256_digest", hex::encode(sha2::Sha256::digest(&wheel)))
            .part(
                "content",
                reqwest::multipart::Part::bytes(wheel)
                    .file_name("client_wheel-1.0.0-py3-none-any.whl"),
            );
        client
            .post(format!(
                "{base}/api/v1/repos/client-owner/registry/packages/pypi/legacy/"
            ))
            .basic_auth("__token__", Some(&token))
            .multipart(form)
            .send()
    };
    for (sent, version) in [("another-project", "1.0.0"), ("client-wheel", "2.0.0")] {
        let refused = upload(sent, version).await.unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{sent}");
    }
    let accepted = upload("client-wheel", "1.0.0").await.unwrap();
    let status = accepted.status();
    let answer = accepted.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");

    let page = client
        .get(format!(
            "{base}/api/v1/repos/client-owner/registry/packages/pypi/simple/client-wheel/"
        ))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        page.contains("client_wheel-1.0.0-py3-none-any.whl"),
        "{page}"
    );
    let listed = client
        .get(format!(
            "{base}/api/v1/repos/client-owner/registry/packages/pypi/list"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        listed.contains("client_wheel"),
        "not the project's own spelling: {listed}"
    );
}

/// A PHP package normally leaves its version to the tag, so the version comes
/// with the request, and everything else still comes from `composer.json`.
#[tokio::test]
async fn composer_metadata_does_not_depend_on_a_version_in_the_manifest() {
    let (base, token) = registry().await;
    let client = Client::new();
    let publish = |query: &str, archive: Vec<u8>| {
        client
            .post(format!(
                "{base}/api/v1/repos/client-owner/registry/packages/composer/publish{query}"
            ))
            .bearer_auth(&token)
            .header("Content-Disposition", "attachment; filename=\"client.zip\"")
            .body(archive)
            .send()
    };
    let requirements = json!({ "php": ">=8.1", "vendor/base": "^2.0" });
    let autoload = json!({ "psr-4": { "Client\\": "src/" } });
    let manifest = json!({
        "name": "client/lib", "require": requirements, "autoload": autoload
    })
    .to_string();
    let nameless = json!({ "require": requirements, "autoload": autoload }).to_string();
    let foreign = json!({ "name": "client/lib", "require": { "foreign/lib": "*" } }).to_string();

    let refused = publish("", zip_archive(&[("composer.json", manifest.as_bytes())]))
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let said = refused.text().await.unwrap();
    assert!(said.contains("version"), "{said}");
    let refused = publish(
        "?name=client/other&version=1.0.0",
        zip_archive(&[("composer.json", manifest.as_bytes())]),
    )
    .await
    .unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "a foreign name");

    // `git archive --prefix` and the archives of the forges have one directory
    // at the top, and a vendored package may come first in it.
    for (name, version, archive) in [
        (
            "client/lib",
            "1.0.0",
            zip_archive(&[("composer.json", manifest.as_bytes())]),
        ),
        (
            "client/nameless",
            "1.0.0",
            zip_archive(&[("composer.json", nameless.as_bytes())]),
        ),
        (
            "client/lib",
            "2.0.0",
            zip_archive(&[
                ("lib-2/fixtures/composer.json", foreign.as_bytes()),
                ("lib-2/composer.json", manifest.as_bytes()),
            ]),
        ),
    ] {
        let published = publish(&format!("?name={name}&version={version}"), archive)
            .await
            .unwrap();
        let status = published.status();
        let answer = published.text().await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "{name} {version}: {answer}");
        let index = client
            .get(format!(
                "{base}/api/v1/repos/client-owner/registry/packages/composer/packages.json"
            ))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let entry = &index["packages"][name][version];
        assert_eq!(entry["require"], requirements, "{name} {version}: {index}");
        assert_eq!(entry["autoload"], autoload, "{name} {version}: {index}");
    }
}

/// The same rule for the other formats whose archives have one top directory:
/// a crate's fixture, a chart's subchart and a vendored Python project all come
/// with a manifest of the same name.
#[tokio::test]
async fn a_manifest_below_the_top_directory_is_somebody_elses() {
    let (base, token) = registry().await;
    for (format, filename, manifest, foreign, own) in [
        (
            "cargo",
            "own-1.0.0.crate",
            "Cargo.toml",
            "[package]\nname = \"foreign\"\nversion = \"9.9.9\"\n",
            "[package]\nname = \"own\"\nversion = \"1.0.0\"\n",
        ),
        (
            "helm",
            "own-1.0.0.tgz",
            "Chart.yaml",
            "apiVersion: v2\nname: foreign\nversion: 9.9.9\n",
            "apiVersion: v2\nname: own\nversion: 1.0.0\n",
        ),
        (
            "pypi",
            "own-1.0.0.tar.gz",
            "PKG-INFO",
            "Metadata-Version: 2.1\nName: foreign\nVersion: 9.9.9\n",
            "Metadata-Version: 2.1\nName: own\nVersion: 1.0.0\n",
        ),
    ] {
        let archive = tar_gz(&[
            (&format!("own/carried/{manifest}"), foreign.as_bytes()),
            (&format!("own/{manifest}"), own.as_bytes()),
        ]);
        let published = Client::new()
            .post(format!(
                "{base}/api/v1/repos/client-owner/registry/packages/{format}/publish\
                 ?name=own&version=1.0.0"
            ))
            .bearer_auth(&token)
            .header(
                "Content-Disposition",
                format!("attachment; filename=\"{filename}\""),
            )
            .body(archive)
            .send()
            .await
            .unwrap();
        let status = published.status();
        let answer = published.text().await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "{format}: {answer}");
    }
}

/// `plombir-git package check` names the versions published while the metadata
/// was read wrongly, and no others.
#[tokio::test]
async fn versions_recorded_wrongly_are_found_by_their_archives() {
    let (base, db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (session, _) = register_full(&base, "check-owner", "check-owner@example.com").await;
    create_repo(&base, &session, "registry").await;
    let publish = |path: &str, filename: &str, archive: Vec<u8>| {
        Client::new()
            .post(format!(
                "{base}/api/v1/repos/check-owner/registry/packages/{path}"
            ))
            .bearer_auth(&session)
            .header(
                "Content-Disposition",
                format!("attachment; filename=\"{filename}\""),
            )
            .body(archive)
            .send()
    };
    let npm = |version: &str| {
        let manifest = json!({
            "name": "check-npm", "version": version, "dependencies": { "wanted": "^1.0.0" }
        })
        .to_string();
        tar_gz(&[("package/package.json", manifest.as_bytes())])
    };
    let php = json!({ "name": "check/php", "require": { "vendor/base": "^2.0" } }).to_string();
    for (path, filename, archive) in [
        ("npm/publish", "check-npm-1.0.0.tgz", npm("1.0.0")),
        ("npm/publish", "check-npm-2.0.0.tgz", npm("2.0.0")),
        (
            "composer/publish?name=check/php&version=1.0.0",
            "php-1.0.0.zip",
            zip_archive(&[("composer.json", php.as_bytes())]),
        ),
        (
            "composer/publish?name=check/php&version=2.0.0",
            "php-2.0.0.zip",
            zip_archive(&[("composer.json", php.as_bytes())]),
        ),
    ] {
        let published = publish(path, filename, archive).await.unwrap();
        assert_eq!(published.status(), StatusCode::CREATED, "{filename}");
    }

    let storage = rg_core::package_registry::PackageStorage::new(&repo_root);
    let check = || rg_core::package_registry::manifest_check::check_manifests(&db, &storage);
    let clean = check().await.unwrap();
    assert_eq!(clean.checked, 4);
    assert!(clean.mismatched.is_empty(), "{:?}", clean.mismatched);

    // What the registry used to record for such archives.
    let repo = rg_core::repo::service::find_repo_by_owner_name(&db, "check-owner", "registry")
        .await
        .unwrap()
        .unwrap();
    for (format, name, recorded) in [
        (
            "npm",
            "check-npm",
            r#"{"dependencies":{"foreign":"^9.0.0"}}"#,
        ),
        ("composer", "check/php", "{}"),
    ] {
        let registry =
            rg_db::ops::package_registry_ops::find_by_repo_and_type(&db, repo.id, format)
                .await
                .unwrap()
                .unwrap();
        let package = rg_db::ops::package_ops::find_by_registry_and_name(&db, registry.id, name)
            .await
            .unwrap()
            .unwrap();
        let version =
            rg_db::ops::package_version_ops::find_by_package_and_version(&db, package.id, "1.0.0")
                .await
                .unwrap()
                .unwrap();
        rg_db::ops::package_version_ops::set_metadata(&db, version.id, recorded)
            .await
            .unwrap();
    }
    let mut found = check()
        .await
        .unwrap()
        .mismatched
        .into_iter()
        .map(|found| {
            assert_eq!(found.repository, "check-owner/registry");
            format!("{}@{}: {}", found.package, found.version, found.problem)
        })
        .collect::<Vec<_>>();
    found.sort();
    assert_eq!(
        found,
        [
            "check-npm@1.0.0: not as in the archive: dependencies",
            "check/php@1.0.0: not as in the archive: require",
        ]
    );
}
