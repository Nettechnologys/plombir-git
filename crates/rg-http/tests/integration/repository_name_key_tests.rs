//! A repository keeps its stored files whatever its name turns into (F66).
//!
//! A storage key spells a name its own way: a leading dot is percent-encoded,
//! so `.github` is `%2Egithub` in every key. Moving a repository moves the bytes
//! by such keys and then rewrites the keys its rows recorded, and the second
//! half used to put the names in as they are. The two agreed for every name
//! without a leading dot.

use reqwest::{Method, StatusCode};
use rg_core::blob_storage::BlobKey;
use sea_orm::EntityTrait as _;
use sha2::{Digest, Sha256};

use crate::common::{create_repo, register_full, spawn_test_app_with_state};

const OWNER: &str = "dotted";
const PACKAGE: &[u8] = b"package bytes";
const LAYER: &[u8] = b"image layer bytes";
const LFS_OBJECT: &[u8] = b"large file bytes";

fn sha256(payload: &[u8]) -> String {
    hex::encode(Sha256::digest(payload))
}

struct Fixture {
    base: String,
    db: rg_db::DatabaseConnection,
    state: rg_http::AppState,
    token: String,
}

impl Fixture {
    async fn new() -> Self {
        let (base, db, state) = spawn_test_app_with_state().await;
        let (token, _) = register_full(&base, OWNER, "dotted@example.com").await;
        Self {
            base,
            db,
            state,
            token,
        }
    }

    fn send(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
    }

    /// `dotted/<name>` with a package, an image layer and an LFS object, each
    /// stored by the request its client makes.
    async fn repository_with_files(&self, name: &str) {
        create_repo(&self.base, &self.token, name).await;

        let published = self
            .send(
                Method::POST,
                &format!("/api/v1/repos/{OWNER}/{name}/packages/generic/publish"),
            )
            .query(&[("name", "widget"), ("version", "1.0.0")])
            .header(
                reqwest::header::CONTENT_DISPOSITION,
                "attachment; filename=\"widget.bin\"",
            )
            .body(PACKAGE)
            .send()
            .await
            .unwrap();
        assert_eq!(published.status(), StatusCode::CREATED, "publish to {name}");

        let upload = self
            .send(Method::POST, &format!("/v2/{OWNER}/{name}/blobs/uploads/"))
            .send()
            .await
            .unwrap();
        assert_eq!(upload.status(), StatusCode::ACCEPTED, "push to {name}");
        let location = upload.headers()[reqwest::header::LOCATION]
            .to_str()
            .unwrap()
            .to_string();
        let chunk = self
            .send(Method::PATCH, &location)
            .body(LAYER)
            .send()
            .await
            .unwrap();
        assert_eq!(chunk.status(), StatusCode::ACCEPTED);
        let finished = self
            .send(Method::PUT, &location)
            .query(&[("digest", format!("sha256:{}", sha256(LAYER)))])
            .send()
            .await
            .unwrap();
        crate::common::assert_blob_push_created(finished, LAYER.len()).await;

        let href = self
            .lfs_action(OWNER, name, "upload")
            .await
            .expect("an upload link");
        let stored = reqwest::Client::new()
            .put(href)
            .body(LFS_OBJECT)
            .send()
            .await
            .unwrap();
        assert_eq!(stored.status(), StatusCode::OK);
    }

    async fn lfs_action(&self, owner: &str, name: &str, operation: &str) -> Option<String> {
        let batch = self
            .send(
                Method::POST,
                &format!("/api/v1/repos/{owner}/{name}/lfs/objects/batch"),
            )
            .json(&serde_json::json!({
                "operation": operation,
                "objects": [{ "oid": sha256(LFS_OBJECT), "size": LFS_OBJECT.len() }],
                "transfers": ["basic"],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(batch.status(), StatusCode::OK, "LFS batch for {name}");
        let batch: serde_json::Value = batch.json().await.unwrap();
        batch["objects"][0]["actions"][operation]["href"]
            .as_str()
            .map(str::to_string)
    }

    async fn assert_files_at(&self, owner: &str, name: &str, moved: &str) {
        let package = self
            .send(
                Method::GET,
                &format!("/api/v1/repos/{owner}/{name}/packages/generic/widget/1.0.0/widget.bin"),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(
            package.status(),
            StatusCode::OK,
            "{moved}: the package cannot be downloaded any more"
        );
        assert_eq!(package.bytes().await.unwrap(), PACKAGE, "{moved}");

        let layer = self
            .send(
                Method::GET,
                &format!("/v2/{owner}/{name}/blobs/sha256:{}", sha256(LAYER)),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(layer.status(), StatusCode::OK, "{moved}: the image layer");
        assert_eq!(layer.bytes().await.unwrap(), LAYER, "{moved}");

        let href = self
            .lfs_action(owner, name, "download")
            .await
            .unwrap_or_else(|| panic!("{moved}: the LFS object is not offered"));
        let object = reqwest::get(href).await.unwrap();
        assert_eq!(object.status(), StatusCode::OK, "{moved}: the LFS object");
        assert_eq!(object.bytes().await.unwrap(), LFS_OBJECT, "{moved}");

        // A pull falls back to the key it works out itself, so only the rows
        // show an image layer recorded where nothing is.
        for recorded in self.recorded_keys().await {
            let key = BlobKey::new(recorded.clone())
                .unwrap_or_else(|_| panic!("{moved}: a row records {recorded}, which is no key"));
            assert!(
                self.state.blob_storage.exists(&key).await.unwrap(),
                "{moved}: a row records {recorded}, where nothing is stored"
            );
        }
    }

    async fn recorded_keys(&self) -> Vec<String> {
        let files = rg_db::entities::package_file::Entity::find()
            .all(&self.db)
            .await
            .unwrap();
        let layers = rg_db::entities::oci_blob::Entity::find()
            .all(&self.db)
            .await
            .unwrap();
        assert!(!files.is_empty() && !layers.is_empty(), "fixture: rows");
        files
            .into_iter()
            .map(|file| file.storage_path)
            .chain(layers.into_iter().map(|layer| layer.storage_path))
            .collect()
    }

    async fn rename(&self, from: &str, to: &str) {
        let renamed = self
            .send(Method::PATCH, &format!("/api/v1/repos/{OWNER}/{from}"))
            .json(&serde_json::json!({ "name": to }))
            .send()
            .await
            .unwrap();
        assert_eq!(renamed.status(), StatusCode::OK, "rename {from} to {to}");
    }
}

#[tokio::test]
async fn a_rename_that_drops_the_leading_dot_keeps_the_stored_files() {
    let fixture = Fixture::new().await;
    fixture.repository_with_files(".dotfiles").await;

    fixture.rename(".dotfiles", "dotfiles").await;

    fixture
        .assert_files_at(OWNER, "dotfiles", ".dotfiles -> dotfiles")
        .await;
}

#[tokio::test]
async fn a_rename_that_adds_a_leading_dot_keeps_the_stored_files() {
    let fixture = Fixture::new().await;
    fixture.repository_with_files("gamma").await;

    fixture.rename("gamma", ".github").await;

    fixture
        .assert_files_at(OWNER, ".github", "gamma -> .github")
        .await;
}

/// The name stays and the namespace changes: the same rewrite, by the other
/// route that asks for it.
#[tokio::test]
async fn a_transfer_of_a_dotted_repository_keeps_the_stored_files() {
    let fixture = Fixture::new().await;
    fixture.repository_with_files(".profile").await;
    let organization = fixture
        .send(Method::POST, "/api/v1/orgs")
        .json(&serde_json::json!({ "name": "harbour" }))
        .send()
        .await
        .unwrap();
    assert_eq!(organization.status(), StatusCode::CREATED);

    let transferred = fixture
        .send(
            Method::POST,
            &format!("/api/v1/repos/{OWNER}/.profile/transfer"),
        )
        .json(&serde_json::json!({ "new_owner": "harbour" }))
        .send()
        .await
        .unwrap();
    assert_eq!(transferred.status(), StatusCode::OK);

    fixture
        .assert_files_at("harbour", ".profile", "transfer of .profile")
        .await;
}
