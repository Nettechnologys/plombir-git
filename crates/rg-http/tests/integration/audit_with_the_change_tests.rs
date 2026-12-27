//! card_0a8a0bcc0b07: a transfer, a rename and the deletion of a release, of one
//! of its files and of a package version are in the audit log if they happened.
//!
//! The line used to be written after the operation, by the request. It was
//! missing when the server died in between, and when the clean-up of a deletion
//! that was already committed failed. The same goes for an image of the registry
//! (card_0bdc0ab0f757), and the line says which files and which version went.

use rg_db::entities::{audit_log, package_version, repository};
use rg_db::ops::oci_ops;
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};
use sha2::{Digest as _, Sha256};

use crate::common::{
    create_initialised_repo,
    fault::{fail_db_writes, spawn_test_app_for_fault_sweep, DbWrite, FaultSweepApp, StoreStep},
    register_full,
};

const OWNER: &str = "logged";

struct Fixture {
    app: FaultSweepApp,
    token: String,
    /// `action`, and what is asked for it.
    operations: Vec<Operation>,
}

struct Operation {
    action: &'static str,
    method: reqwest::Method,
    address: String,
    body: serde_json::Value,
    /// What is there for as long as it has not happened.
    before: Before,
    resource: String,
    details: serde_json::Value,
    /// The write of the change itself.
    write: (&'static str, DbWrite),
}

enum Before {
    /// A repository of [`OWNER`]. Its old address leads to the new one, so the
    /// row is asked.
    Repository(&'static str),
    Page(String),
    Tag(&'static str),
    Manifest(String),
}

impl Fixture {
    async fn new() -> Self {
        let app = spawn_test_app_for_fault_sweep().await;
        let (token, _) = register_full(&app.base, OWNER, "logged@example.com").await;
        let mut fixture = Self {
            app,
            token,
            operations: Vec::new(),
        };
        fixture
            .created("orgs", serde_json::json!({ "name": "logged-org" }))
            .await;
        for name in ["given", "called", "kept"] {
            create_initialised_repo(&fixture.app.base, &fixture.token, name).await;
        }
        let kept = format!("repos/{OWNER}/kept");
        let mut releases = Vec::new();
        for tag in ["v1", "v2"] {
            let release = fixture
                .created(
                    &format!("{kept}/releases"),
                    serde_json::json!({ "tag_name": tag, "title": tag }),
                )
                .await["id"]
                .as_i64()
                .unwrap();
            let asset = fixture
                .asset(&format!("{kept}/releases/{release}/assets"))
                .await;
            releases.push((release, asset));
        }
        let published = fixture
            .request(
                reqwest::Method::POST,
                &format!("{kept}/packages/generic/publish?name=sample&version=1.0.0"),
            )
            .header("content-disposition", "attachment; filename=\"sample.bin\"")
            .body("sample")
            .send()
            .await
            .unwrap();
        assert_eq!(published.status(), 201);
        let version = package_version::Entity::find()
            .one(&fixture.app.db)
            .await
            .unwrap()
            .expect("the published version")
            .id;
        let image = fixture.image().await;

        let [(release, _), (other, asset)] = releases[..] else {
            unreachable!()
        };
        let package = format!("{kept}/packages/generic/sample/1.0.0");
        let deleted = |action, table, address: String, before, resource: &str, details| Operation {
            action,
            method: reqwest::Method::DELETE,
            address,
            body: serde_json::Value::Null,
            before,
            resource: resource.to_string(),
            details,
            write: (table, DbWrite::Delete),
        };
        let sha256 = hex::encode(Sha256::digest("sample"));
        fixture.operations = vec![
            Operation {
                action: "repo.transfer",
                method: reqwest::Method::POST,
                address: format!("repos/{OWNER}/given/transfer"),
                body: serde_json::json!({ "new_owner": "logged-org" }),
                before: Before::Repository("given"),
                resource: "logged-org/given".to_string(),
                details: serde_json::json!({
                    "old_owner": OWNER, "new_owner": "logged-org", "name": "given",
                }),
                write: ("repositories", DbWrite::Update),
            },
            Operation {
                action: "repo.rename",
                method: reqwest::Method::PATCH,
                address: format!("repos/{OWNER}/called"),
                body: serde_json::json!({ "name": "renamed" }),
                before: Before::Repository("called"),
                resource: format!("{OWNER}/renamed"),
                details: serde_json::json!({ "old_name": "called", "new_name": "renamed" }),
                write: ("repositories", DbWrite::Update),
            },
            deleted(
                "release.delete",
                "releases",
                format!("{kept}/releases/{release}"),
                Before::Page(format!("{kept}/releases/{release}")),
                "logged/kept@v1",
                serde_json::json!({
                    "repo": "logged/kept",
                    "tag": "v1",
                    "assets": [{ "filename": "sample.bin", "sha256": sha256 }],
                }),
            ),
            deleted(
                "release.asset.delete",
                "release_assets",
                format!("{kept}/releases/assets/{asset}"),
                Before::Page(format!("{kept}/releases/assets/{asset}/download")),
                "logged/kept@v2/sample.bin",
                serde_json::json!({
                    "repo": "logged/kept",
                    "tag": "v2",
                    "filename": "sample.bin",
                    "sha256": sha256,
                }),
            ),
            deleted(
                "package.delete",
                "package_versions",
                package.clone(),
                Before::Page(package),
                "logged/kept/sample@1.0.0",
                serde_json::json!({
                    "repo": "logged/kept",
                    "pkg_type": "generic",
                    "pkg_name": "sample",
                    "version": "1.0.0",
                    "version_id": version,
                }),
            ),
            deleted(
                "oci.manifest.delete",
                "oci_tag",
                format!("/v2/{OWNER}/kept/manifests/latest"),
                Before::Tag("latest"),
                "logged/kept:latest",
                serde_json::json!({ "reference": "latest" }),
            ),
            deleted(
                "oci.manifest.delete",
                "oci_manifest",
                format!("{kept}/packages/oci/images/{image}"),
                Before::Manifest(image.clone()),
                &format!("logged/kept@{image}"),
                serde_json::json!({ "reference": image }),
            ),
        ];
        assert_ne!(release, other);
        fixture
    }

    /// An image without a tag of its own beside one that has it, by its digest.
    async fn image(&self) -> String {
        let repo = self.repository("kept").await.expect("the repository");
        let registry = oci_ops::find_or_create_repo(
            &self.app.db,
            repo.id,
            &format!("{OWNER}/kept"),
            repo.owner_id,
        )
        .await
        .unwrap();
        let [tagged, image] = ["a", "b"].map(|digit| format!("sha256:{}", digit.repeat(64)));
        let kind = "application/vnd.oci.image.manifest.v1+json";
        oci_ops::upsert_tag_manifest(
            &self.app.db,
            registry.id,
            "latest",
            &tagged,
            kind,
            2,
            "{}",
            2,
            &[],
        )
        .await
        .unwrap();
        oci_ops::insert_digest_manifest(&self.app.db, registry.id, &image, kind, 2, "{}", 2, &[])
            .await
            .unwrap();
        image
    }

    async fn repository(&self, name: &str) -> Option<repository::Model> {
        rg_core::repo::service::find_repo_by_owner_name(&self.app.db, OWNER, name)
            .await
            .unwrap()
    }

    /// `address` is one of the API, unless it begins at the root.
    fn request(&self, method: reqwest::Method, address: &str) -> reqwest::RequestBuilder {
        let base = &self.app.base;
        let address = match address.strip_prefix('/') {
            Some(address) => format!("{base}/{address}"),
            None => format!("{base}/api/v1/{address}"),
        };
        reqwest::Client::new()
            .request(method, address)
            .bearer_auth(&self.token)
            .header(reqwest::header::USER_AGENT, "the audit test")
    }

    async fn created(&self, address: &str, body: serde_json::Value) -> serde_json::Value {
        let response = self
            .request(reqwest::Method::POST, address)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201, "{address}");
        response.json().await.unwrap()
    }

    async fn asset(&self, address: &str) -> i64 {
        self.asset_named(address, "sample.bin").await
    }

    async fn asset_named(&self, address: &str, filename: &str) -> i64 {
        let response = self
            .request(reqwest::Method::POST, address)
            .header("x-asset-filename", filename)
            .header("content-type", "application/octet-stream")
            .body("sample")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201, "{address}");
        response.json::<serde_json::Value>().await.unwrap()["id"]
            .as_i64()
            .unwrap()
    }

    async fn ask(&self, operation: &Operation) -> reqwest::StatusCode {
        self.request(operation.method.clone(), &operation.address)
            .json(&operation.body)
            .send()
            .await
            .unwrap()
            .status()
    }

    /// Whether what `operation` changes is as it was.
    async fn is_as_before(&self, operation: &Operation) -> bool {
        let db = &self.app.db;
        match &operation.before {
            Before::Repository(name) => self.repository(name).await.is_some(),
            Before::Page(address) => {
                let answer = self.request(reqwest::Method::GET, address).send();
                answer.await.unwrap().status().is_success()
            }
            Before::Tag(tag) => {
                let registry = self.repository("kept").await.unwrap().id;
                let registry = oci_ops::find_repo_by_id(db, registry).await.unwrap();
                let tags = oci_ops::list_tags(db, registry.unwrap().id, None, None);
                tags.await.unwrap().iter().any(|kept| kept == tag)
            }
            Before::Manifest(digest) => {
                let registry = self.repository("kept").await.unwrap().id;
                let registry = oci_ops::find_repo_by_id(db, registry).await.unwrap();
                let found = oci_ops::find_manifest_by_digest(db, registry.unwrap().id, digest);
                found.await.unwrap().is_some()
            }
        }
    }

    /// Who the lines about `operation` name, and what else they say.
    async fn lines(&self, operation: &Operation) -> Vec<Line> {
        audit_log::Entity::find()
            .filter(audit_log::Column::Action.eq(operation.action))
            .filter(audit_log::Column::ResourceName.eq(operation.resource.as_str()))
            .all(&self.app.db)
            .await
            .unwrap()
            .into_iter()
            .map(|line| Line {
                username: line.username,
                user_agent: line.user_agent,
                ip_address: line.ip_address,
                names_a_row: line.resource_id.is_some(),
                details: serde_json::from_str(&line.details.expect("details")).unwrap(),
            })
            .collect()
    }
}

#[derive(Debug, PartialEq)]
struct Line {
    username: Option<String>,
    user_agent: Option<String>,
    ip_address: Option<String>,
    names_a_row: bool,
    details: serde_json::Value,
}

impl Operation {
    fn line(&self) -> Line {
        Line {
            username: Some(OWNER.to_string()),
            user_agent: Some("the audit test".to_string()),
            ip_address: Some("127.0.0.1".to_string()),
            // One of the registry is told by its digest.
            names_a_row: self.action != "oci.manifest.delete",
            details: self.details.clone(),
        }
    }
}

/// What cannot be written down does not happen, and can be asked for again.
#[tokio::test]
async fn an_operation_that_cannot_be_logged_does_not_happen() {
    let fixture = Fixture::new().await;
    let mut unlogged = Vec::new();
    for operation in &fixture.operations {
        let action = operation.action;
        let refused = fail_db_writes(&fixture.app.db, "audit_log", DbWrite::Insert).await;
        let status = fixture.ask(operation).await;
        refused.clear().await;
        if !fixture.is_as_before(operation).await {
            unlogged.push(format!("{action} answered {status}"));
            continue;
        }
        assert_eq!(status, 500, "{action}");
        assert_eq!(fixture.lines(operation).await, [], "{action}");

        let status = fixture.ask(operation).await;
        assert!(status.is_success(), "{action} answered {status}");
        assert!(!fixture.is_as_before(operation).await, "{action}");
        assert_eq!(
            fixture.lines(operation).await,
            [operation.line()],
            "{action}"
        );
    }
    assert!(
        unlogged.is_empty(),
        "these happened and are not in the audit log: {unlogged:?}"
    );
}

/// The other way round: what did not happen is not in the log, so the
/// line is written with the change and not before it.
#[tokio::test]
async fn an_operation_that_is_refused_is_not_logged() {
    let fixture = Fixture::new().await;
    for operation in &fixture.operations {
        let action = operation.action;
        let (table, write) = operation.write;
        let refused = fail_db_writes(&fixture.app.db, table, write).await;
        let status = fixture.ask(operation).await;
        refused.clear().await;
        assert_eq!(status, 500, "{action}");
        assert!(fixture.is_as_before(operation).await, "{action}");
        assert_eq!(fixture.lines(operation).await, [], "{action}");

        let status = fixture.ask(operation).await;
        assert!(status.is_success(), "{action} answered {status}");
        assert_eq!(
            fixture.lines(operation).await,
            [operation.line()],
            "{action}"
        );
    }
}

/// A file that is added while its release is being deleted goes with it, and the
/// line names it too.
#[tokio::test]
async fn a_deleted_release_names_the_file_that_was_added_meanwhile() {
    let fixture = Fixture::new().await;
    let operation = fixture
        .operations
        .iter()
        .find(|operation| operation.action == "release.delete")
        .unwrap();
    let release = operation.address.rsplit('/').next().unwrap();
    let pause = fixture.app.blob_faults.pause(
        StoreStep::MovePrefix,
        &format!("releases/{OWNER}/kept/{release}"),
    );
    let (status, ()) = tokio::join!(fixture.ask(operation), async {
        pause.reached().await;
        fixture
            .asset_named(&format!("{}/assets", operation.address), "later.bin")
            .await;
        pause.go_on();
    });
    assert!(status.is_success(), "{status}");
    let lines = fixture.lines(operation).await;
    let [line] = &lines[..] else {
        panic!("{lines:?}")
    };
    let mut names: Vec<_> = line.details["assets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|asset| asset["filename"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["later.bin", "sample.bin"]);
}

/// The rows are gone and the bytes are left for a later pass: the answer is an
/// error, and the deletion is a fact.
#[tokio::test]
async fn a_deletion_whose_clean_up_failed_is_logged() {
    let fixture = Fixture::new().await;
    let mut unlogged = Vec::new();
    for operation in &fixture.operations {
        let action = operation.action;
        // The others leave no bytes to clean up.
        if !["release.delete", "release.asset.delete", "package.delete"].contains(&action) {
            continue;
        }
        fixture.app.blob_faults.fail_delete_prefix();
        let status = fixture.ask(operation).await;
        fixture.app.blob_faults.heal();
        assert_eq!(status, 500, "{action}");
        assert!(!fixture.is_as_before(operation).await, "{action}");
        let lines = fixture.lines(operation).await;
        if lines.is_empty() {
            unlogged.push(action);
            continue;
        }
        assert_eq!(lines, [operation.line()], "{action}");
    }
    assert!(
        unlogged.is_empty(),
        "these happened and are not in the audit log: {unlogged:?}"
    );
}
