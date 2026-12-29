//! A repository that is renamed while something of it is being deleted or stored.
//!
//! Release files, package files, images and LFS objects are stored under
//! `<owner>/<name>`, so a rename moves them, and the name it leaves can be taken
//! by another repository at once. A deletion that began before the rename and
//! goes on after it puts bytes back where nobody looks for them, or deletes what
//! somebody else has stored there since. An upload stores them there.
//!
//! The store stops the work halfway, and the test tries to rename there.
//! Whether that is refused is up to the server. What is asserted is that, once
//! the renames are through, every file is where its repository is.

use std::path::Path;

use rg_core::deletion_recovery::RecoveryWatch;
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, ConnectionTrait as _, EntityTrait as _,
    QueryFilter as _, Set,
};
use sha2::Digest as _;

use crate::common::{
    assert_blob_push_created, create_initialised_repo, create_repo,
    fault::{
        fail_db_writes, spawn_test_app_for_fault_sweep, DbWrite, FaultSweepApp, Pause, StoreStep,
    },
    register_full,
};

const OWNER: &str = "mover";
const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";

struct Fixture {
    app: FaultSweepApp,
    token: String,
    client: reqwest::Client,
}

impl Fixture {
    async fn new() -> Self {
        let app = spawn_test_app_for_fault_sweep().await;
        rg_core::lease::announce_server(&app.repo_root).await;
        let (token, _) = register_full(&app.base, OWNER, "mover@example.com").await;
        Self {
            app,
            token,
            client: reqwest::Client::new(),
        }
    }

    fn api(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(
                method,
                format!("{}/api/v1/repos/{OWNER}/{path}", self.app.base),
            )
            .bearer_auth(&self.token)
    }

    async fn rename(&self, from: &str, to: &str) -> u16 {
        let response = self
            .api(reqwest::Method::PATCH, from)
            .json(&serde_json::json!({ "name": to }))
            .send()
            .await
            .unwrap();
        response.status().as_u16()
    }

    /// Rename `app` to `moved`, and answer whether that went through. A server
    /// that is at work on it may refuse, and nothing else may be the reason.
    async fn moves_away(&self) -> bool {
        match self.rename("app", "moved").await {
            200 => true,
            409 => false,
            other => panic!("the rename answered {other}"),
        }
    }

    /// The same, and `other` takes the name `app` right after.
    async fn moves_away_for_another(&self) -> bool {
        let moved = self.moves_away().await;
        if moved {
            assert_eq!(self.rename("other", "app").await, 200);
        }
        moved
    }

    async fn repo_id(&self, name: &str) -> i64 {
        rg_core::repo::service::find_repo_by_owner_name(&self.app.db, OWNER, name)
            .await
            .unwrap()
            .expect("the repository exists")
            .id
    }

    async fn push_blob(&self, repo: &str, payload: &[u8]) -> String {
        let digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(payload)));
        let base = &self.app.base;
        let started = self
            .client
            .post(format!("{base}/v2/{OWNER}/{repo}/blobs/uploads/"))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap();
        assert_eq!(started.status(), 202);
        let location = started.headers()[reqwest::header::LOCATION]
            .to_str()
            .unwrap()
            .to_string();
        let finished = self
            .client
            .put(format!("{base}{location}"))
            .query(&[("digest", digest.as_str())])
            .bearer_auth(&self.token)
            .body(payload.to_vec())
            .send()
            .await
            .unwrap();
        assert_blob_push_created(finished, payload.len()).await;
        digest
    }

    /// The push of an image of one layer that is there already.
    fn image(&self, repo: &str, layer: &str, size: usize) -> reqwest::RequestBuilder {
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST,
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "size": size,
                "digest": layer,
            },
            "layers": [],
        });
        self.client
            .put(format!(
                "{}/v2/{OWNER}/{repo}/manifests/latest",
                self.app.base
            ))
            .bearer_auth(&self.token)
            .header(reqwest::header::CONTENT_TYPE, MANIFEST)
            .body(manifest.to_string())
    }

    async fn push_image(&self, repo: &str, layer: &str, size: usize) -> u16 {
        let pushed = self.image(repo, layer, size).send().await.unwrap();
        pushed.status().as_u16()
    }

    /// The same, as a client does it that comes back when it is told to: the first
    /// push takes the lease of a stalled collection over, and is refused.
    async fn push_image_until_taken(&self, repo: &str, layer: &str, size: usize) {
        let mut answer = 503;
        for _ in 0..3 {
            answer = self.push_image(repo, layer, size).await;
            if answer != 503 {
                break;
            }
        }
        assert_eq!(answer, 201);
    }

    /// What pulling the `latest` image of `repo` answers: its manifest, and `layer`.
    async fn pull(&self, repo: &str, layer: &str) -> [u16; 2] {
        let mut answers = [0; 2];
        for (answer, object) in answers
            .iter_mut()
            .zip(["manifests/latest".to_string(), format!("blobs/{layer}")])
        {
            *answer = self
                .client
                .get(format!("{}/v2/{OWNER}/{repo}/{object}", self.app.base))
                .bearer_auth(&self.token)
                .header(reqwest::header::ACCEPT, MANIFEST)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16();
        }
        answers
    }

    /// Where the server lets `payload` be uploaded to `repo` as an LFS object, or
    /// downloaded from it.
    async fn lfs_address(&self, repo: &str, operation: &str, payload: &[u8]) -> String {
        let answer = self
            .api(reqwest::Method::POST, &format!("{repo}/lfs/objects/batch"))
            .json(&serde_json::json!({
                "operation": operation,
                "objects": [{
                    "oid": hex::encode(sha2::Sha256::digest(payload)),
                    "size": payload.len(),
                }],
                "transfers": ["basic"],
            }))
            .send()
            .await
            .unwrap();
        let answer: serde_json::Value = answer.json().await.unwrap();
        answer["objects"][0]["actions"][operation]["href"]
            .as_str()
            .unwrap_or_else(|| panic!("no address for the {operation}: {answer}"))
            .to_string()
    }

    /// Let `digest` look like it was pushed two days ago.
    async fn age_blob(&self, repo_id: i64, digest: &str) {
        let registry = rg_db::ops::oci_ops::find_repo_by_id(&self.app.db, repo_id)
            .await
            .unwrap()
            .unwrap();
        let row = rg_db::ops::oci_ops::find_blob(&self.app.db, registry.id, digest)
            .await
            .unwrap()
            .unwrap();
        let mut aged: rg_db::entities::oci_blob::ActiveModel = row.into();
        aged.created_at = Set(chrono::Utc::now() - chrono::Duration::days(2));
        aged.update(&self.app.db).await.unwrap();
    }

    /// Run the clean-up of `repo` in the background.
    fn collect(&self, repo: &str) -> tokio::task::JoinHandle<serde_json::Value> {
        let request = self.api(
            reqwest::Method::DELETE,
            &format!("{repo}/actions/retention/expired"),
        );
        tokio::spawn(async move {
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), 200);
            response.json().await.unwrap()
        })
    }
}

/// Let every file under `root` look two days old.
fn age_files(root: &Path) {
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            age_files(&path);
            continue;
        }
        let two_days = std::time::Duration::from_secs(2 * 24 * 60 * 60);
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() - two_days)
            .unwrap();
    }
}

/// The files under `root`. A directory stays when its last file goes.
fn count_files(root: &Path) -> usize {
    let entries = std::fs::read_dir(root).unwrap().map(|entry| entry.unwrap());
    let count = |path: std::path::PathBuf| match path.is_dir() {
        true => count_files(&path),
        false => 1,
    };
    entries.map(|entry| count(entry.path())).sum()
}

/// Let `push` finish while a collection stands still at `pause`, or let the
/// collection go on once the push is waiting for it.
async fn go_on_unless_done(pause: &Pause, push: impl std::future::Future<Output = ()>) {
    let mut push = std::pin::pin!(push);
    let early = tokio::time::timeout(std::time::Duration::from_secs(3), &mut push).await;
    pause.go_on();
    if early.is_err() {
        push.await;
    }
}

/// The collector looks once which layers are in use, under a lease of fifteen
/// minutes. When it took longer, an image could be pushed over a layer already
/// on its list, and the layer went after it.
#[tokio::test]
async fn a_collection_that_outlives_its_lease_leaves_a_new_image_alone() {
    let fixture = Fixture::new().await;
    create_repo(&fixture.app.base, &fixture.token, "app").await;
    let repo_id = fixture.repo_id("app").await;
    let payloads = [b"first unused layer".as_slice(), b"second unused layer"];
    let mut layers = Vec::new();
    for payload in payloads {
        let layer = fixture.push_blob("app", payload).await;
        fixture.age_blob(repo_id, &layer).await;
        layers.push(layer);
    }
    let pause = fixture
        .app
        .blob_faults
        .pause(StoreStep::Delete, &format!("oci/{OWNER}/app/"));
    let collection = fixture.collect("app");
    pause.reached().await;

    // Fifteen minutes later.
    fixture
        .app
        .db
        .execute_unprepared(
            "UPDATE oci_publication_lease SET since = '2020-01-01T00:00:00Z' \
             WHERE storage_key LIKE 'oci/metadata/%'",
        )
        .await
        .unwrap();
    // The one whose bytes are not being deleted at this moment.
    let registry = rg_db::ops::oci_ops::find_repo_by_id(&fixture.app.db, repo_id)
        .await
        .unwrap()
        .unwrap();
    let mut left = None;
    for (layer, payload) in layers.iter().zip(payloads) {
        let row = rg_db::ops::oci_ops::find_blob(&fixture.app.db, registry.id, layer);
        if row.await.unwrap().is_some() {
            left = Some((layer, payload));
        }
    }
    let (layer, payload) = left.expect("the collector takes one layer after the other");
    let push = fixture.push_image_until_taken("app", layer, payload.len());
    go_on_unless_done(&pause, push).await;
    let summary = collection.await.unwrap();
    assert_eq!(
        fixture.pull("app", layer).await,
        [200, 200],
        "the collector deleted a layer of an image pushed meanwhile: {summary}"
    );
}

/// card_033274aa098f: one that stood still where the bytes go went on after its
/// lease had run out. What was pushed again meanwhile had found them in place,
/// and lost them.
#[tokio::test]
async fn what_is_pushed_again_outlives_a_collection_that_stalled() {
    for what in ["blobs", "manifests"] {
        let fixture = Fixture::new().await;
        create_repo(&fixture.app.base, &fixture.token, "app").await;
        let payload = b"needed again after all";
        let layer = fixture.push_blob("app", payload).await;
        let oci = fixture.app.repo_root.join("oci");
        if what == "blobs" {
            let repo_id = fixture.repo_id("app").await;
            fixture.age_blob(repo_id, &layer).await;
        } else {
            assert_eq!(fixture.push_image("app", &layer, payload.len()).await, 201);
            let db = &fixture.app.db;
            for table in ["oci_tag", "oci_manifest"] {
                let forget = format!("DELETE FROM {table}");
                db.execute_unprepared(&forget).await.unwrap();
            }
            age_files(&oci);
        }

        let prefix = format!("oci/{OWNER}/app/{what}/");
        let pause = fixture.app.blob_faults.pause(StoreStep::Delete, &prefix);
        let collection = fixture.collect("app");
        pause.reached().await;
        // Fifteen minutes later.
        fixture
            .app
            .db
            .execute_unprepared("UPDATE oci_publication_lease SET since = '2020-01-01T00:00:00Z'")
            .await
            .unwrap();

        let push = async {
            if what == "blobs" {
                fixture.push_blob("app", payload).await;
                return;
            }
            fixture
                .push_image_until_taken("app", &layer, payload.len())
                .await;
        };
        go_on_unless_done(&pause, push).await;
        let summary = collection.await.unwrap();

        if what == "blobs" {
            let [_, blob] = fixture.pull("app", &layer).await;
            assert_eq!(blob, 200, "the collector deleted the layer: {summary}");
        } else {
            // A pull is answered from the row, and would not notice.
            let stored = oci.join(OWNER).join("app/manifests/sha256");
            let stored = std::fs::read_dir(stored).map_or(0, |files| files.count());
            assert_eq!(stored, 1, "the collector deleted the manifest: {summary}");
        }
    }
}

/// card_033274aa098f: the server that recorded a layer can be ahead of the one
/// that collects. A row from the future was none to the collector, and the bytes
/// it names went as if nobody had recorded them.
#[tokio::test]
async fn a_collection_keeps_what_a_clock_that_is_ahead_recorded() {
    let fixture = Fixture::new().await;
    let db = &fixture.app.db;
    create_repo(&fixture.app.base, &fixture.token, "app").await;
    let repo_id = fixture.repo_id("app").await;
    let mut layers = Vec::new();
    for payload in [b"one".as_slice(), b"two"] {
        layers.push(fixture.push_blob("app", payload).await);
    }
    age_files(&fixture.app.repo_root.join("oci"));
    let registry = rg_db::ops::oci_ops::find_repo_by_id(db, repo_id)
        .await
        .unwrap()
        .unwrap();
    let ahead = chrono::Utc::now() + chrono::Duration::hours(1);
    let mut rows = Vec::new();
    for layer in &layers {
        let row = rg_db::ops::oci_ops::find_blob(db, registry.id, layer).await;
        let mut row: rg_db::entities::oci_blob::ActiveModel = row.unwrap().unwrap().into();
        row.created_at = Set(ahead);
        rows.push(row.update(db).await.unwrap());
    }
    let blobs = fixture
        .app
        .repo_root
        .join("oci")
        .join(OWNER)
        .join("app/blobs");
    let stored = || count_files(&blobs);
    assert_eq!(stored(), 2);
    let summary = fixture.collect("app").await.unwrap();
    assert_eq!(stored(), 2, "it did not see the rows: {summary}");

    // Recorded while the collector is at work on the first of two objects that no
    // row named when it began.
    db.execute_unprepared("DELETE FROM oci_blob").await.unwrap();
    let pause = fixture
        .app
        .blob_faults
        .pause(StoreStep::Delete, &format!("oci/{OWNER}/app/blobs/"));
    let mut collection = fixture.collect("app");
    tokio::select! {
        () = pause.reached() => {}
        done = &mut collection => panic!("it deleted nothing: {}", done.unwrap()),
    }
    for row in rows {
        let row: rg_db::entities::oci_blob::ActiveModel = row.into();
        let row = row.reset_all();
        row.insert(db).await.unwrap();
    }
    pause.go_on();
    let summary = collection.await.unwrap();
    assert_eq!(stored(), 1, "it did not look again: {summary}");
}

/// card_033274aa098f: a layer nobody used for a day was pushed again for a new
/// image, and collected before the image named it.
#[tokio::test]
async fn a_layer_pushed_again_is_not_collected_before_its_image_comes() {
    let fixture = Fixture::new().await;
    create_repo(&fixture.app.base, &fixture.token, "app").await;
    let payload = b"unused for two days";
    let layer = fixture.push_blob("app", payload).await;
    fixture.age_blob(fixture.repo_id("app").await, &layer).await;
    fixture.push_blob("app", payload).await;
    let summary = fixture.collect("app").await.unwrap();
    let pushed = fixture.push_image("app", &layer, payload.len()).await;
    assert_eq!(pushed, 201, "the layer was collected: {summary}");
    assert_eq!(fixture.pull("app", &layer).await, [200, 200]);
}

/// The collector looks for objects no row names under the name the repository
/// had when it began.
#[tokio::test]
async fn a_collection_leaves_the_images_of_the_next_holder_of_a_name_alone() {
    let fixture = Fixture::new().await;
    for repo in ["app", "other"] {
        create_repo(&fixture.app.base, &fixture.token, repo).await;
    }
    let unused = fixture.push_blob("app", b"an unused layer").await;
    fixture
        .age_blob(fixture.repo_id("app").await, &unused)
        .await;
    let payload = b"a layer in use";
    let layer = fixture.push_blob("other", payload).await;
    assert_eq!(
        fixture.push_image("other", &layer, payload.len()).await,
        201
    );
    age_files(&fixture.app.repo_root.join("oci"));

    let pause = fixture
        .app
        .blob_faults
        .pause(StoreStep::Delete, &format!("oci/{OWNER}/app/"));
    let collection = fixture.collect("app");
    pause.reached().await;
    let moved = fixture.moves_away_for_another().await;
    pause.go_on();
    let summary = collection.await.unwrap();
    if !moved {
        assert!(
            fixture.moves_away_for_another().await,
            "a repository nothing works on any more cannot be renamed"
        );
    }

    assert_eq!(
        fixture.pull("app", &layer).await,
        [200, 200],
        "the collector deleted the image of another repository: {summary}"
    );
}

/// Unused LFS objects are deleted by the name the repository had as well, and two
/// repositories can hold the same object.
#[tokio::test]
async fn a_prune_leaves_the_objects_of_the_next_holder_of_a_name_alone() {
    let fixture = Fixture::new().await;
    let payload = b"a texture two repositories store";
    let oid = hex::encode(sha2::Sha256::digest(payload));
    for repo in ["app", "other"] {
        create_initialised_repo(&fixture.app.base, &fixture.token, repo).await;
        let href = fixture.lfs_address(repo, "upload", payload).await;
        let stored = fixture.client.put(href).body(payload.to_vec()).send();
        assert_eq!(stored.await.unwrap().status(), 200);
    }
    fixture
        .app
        .db
        .execute_unprepared(
            "UPDATE lfs_objects SET created_at = '2020-01-01T00:00:00Z', last_claimed_at = NULL",
        )
        .await
        .unwrap();

    let pause = fixture
        .app
        .blob_faults
        .pause(StoreStep::Delete, &format!("lfs/{OWNER}/app/"));
    let request = fixture
        .api(reqwest::Method::POST, "app/lfs/orphans/prune")
        .json(&serde_json::json!({ "oids": [oid] }));
    let pruning = tokio::spawn(async move { request.send().await.unwrap() });
    pause.reached().await;
    let moved = fixture.moves_away_for_another().await;
    pause.go_on();
    let pruned = pruning.await.unwrap();
    assert_eq!(pruned.status(), 200, "{}", pruned.text().await.unwrap());
    if !moved {
        assert!(fixture.moves_away_for_another().await);
    }

    let href = fixture.lfs_address("app", "download", payload).await;
    let downloaded = fixture.client.get(href).bearer_auth(&fixture.token).send();
    assert_eq!(
        downloaded.await.unwrap().status(),
        200,
        "the object of another repository was deleted"
    );
}

/// Something with bytes under the name of its repository.
#[derive(Clone, Copy, Debug)]
enum Stored {
    Release,
    ReleaseAsset,
    PackageVersion,
}

const STORED: [Stored; 3] = [
    Stored::Release,
    Stored::ReleaseAsset,
    Stored::PackageVersion,
];

impl Stored {
    fn table(self) -> &'static str {
        match self {
            Self::Release => "releases",
            Self::ReleaseAsset => "release_assets",
            Self::PackageVersion => "package_versions",
        }
    }
}

/// Where a file is deleted and downloaded, below its repository.
struct StoredFile {
    deletion: String,
    download: String,
}

async fn store(fixture: &Fixture, what: Stored) -> StoredFile {
    create_initialised_repo(&fixture.app.base, &fixture.token, "app").await;
    if matches!(what, Stored::PackageVersion) {
        let published = fixture
            .api(
                reqwest::Method::POST,
                "app/packages/generic/publish?name=sample&version=1.0.0",
            )
            .header(
                reqwest::header::CONTENT_DISPOSITION,
                "attachment; filename=\"file.bin\"",
            )
            .body("the bytes")
            .send()
            .await
            .unwrap();
        assert_eq!(published.status(), 201);
        return StoredFile {
            deletion: "packages/generic/sample/1.0.0".to_string(),
            download: "packages/generic/sample/1.0.0/file.bin".to_string(),
        };
    }
    let id = |response: reqwest::Response| async move {
        assert_eq!(response.status(), 201);
        response.json::<serde_json::Value>().await.unwrap()["id"]
            .as_i64()
            .unwrap()
    };
    let release = fixture
        .api(reqwest::Method::POST, "app/releases")
        .json(&serde_json::json!({ "tag_name": "v1.0.0", "title": "one" }))
        .send()
        .await
        .unwrap();
    let release = id(release).await;
    let asset = fixture
        .api(
            reqwest::Method::POST,
            &format!("app/releases/{release}/assets"),
        )
        .header("x-asset-filename", "file.bin")
        .body("the bytes")
        .send()
        .await
        .unwrap();
    let asset = id(asset).await;
    StoredFile {
        deletion: match what {
            Stored::Release => format!("releases/{release}"),
            _ => format!("releases/assets/{asset}"),
        },
        download: format!("releases/assets/{asset}/download"),
    }
}

/// The database refuses the deletion, and the repository is renamed before the
/// bytes are back.
async fn renamed_while_bytes_go_back(what: Stored) {
    let fixture = Fixture::new().await;
    let file = store(&fixture, what).await;
    let refused = fail_db_writes(&fixture.app.db, what.table(), DbWrite::Delete).await;
    let pause = fixture
        .app
        .blob_faults
        .pause(StoreStep::MovePrefix, "_deleted/");

    let request = fixture.api(reqwest::Method::DELETE, &format!("app/{}", file.deletion));
    let deletion = tokio::spawn(async move { request.send().await.unwrap() });
    pause.reached().await;
    let moved = fixture.moves_away().await;
    pause.go_on();
    assert_eq!(deletion.await.unwrap().status(), 500);
    refused.clear().await;
    if !moved {
        assert!(fixture.moves_away().await, "{what:?}");
    }

    let downloaded = fixture.api(reqwest::Method::GET, &format!("moved/{}", file.download));
    assert_eq!(
        downloaded.send().await.unwrap().status(),
        200,
        "{what:?}: its bytes went back to a name its repository no longer has"
    );
}

#[tokio::test]
async fn a_release_that_stays_keeps_its_files_through_a_rename() {
    renamed_while_bytes_go_back(Stored::Release).await;
}

#[tokio::test]
async fn a_release_file_that_stays_keeps_its_bytes_through_a_rename() {
    renamed_while_bytes_go_back(Stored::ReleaseAsset).await;
}

#[tokio::test]
async fn a_package_version_that_stays_keeps_its_files_through_a_rename() {
    renamed_while_bytes_go_back(Stored::PackageVersion).await;
}

/// card_f976871ae3c0: the bytes could not be put back at once, and the journal
/// remembers where they belong. The rename comes before recovery does.
#[tokio::test]
async fn a_rename_takes_along_what_a_failed_deletion_left_aside() {
    for what in STORED {
        let fixture = Fixture::new().await;
        let file = store(&fixture, what).await;
        let refused = fail_db_writes(&fixture.app.db, what.table(), DbWrite::Delete).await;
        fixture.app.blob_faults.fail_restore();
        let deletion = fixture.api(reqwest::Method::DELETE, &format!("app/{}", file.deletion));
        assert_eq!(deletion.send().await.unwrap().status(), 500);
        refused.clear().await;

        // As long as they cannot go back, the name they belong to stays.
        assert_eq!(
            fixture.rename("app", "moved").await,
            409,
            "{what:?}: the repository moved away from bytes that were still aside"
        );
        fixture.app.blob_faults.heal();
        assert_eq!(fixture.rename("app", "moved").await, 200, "{what:?}");

        let report = RecoveryWatch::default()
            .pass(&fixture.app.db, &fixture.app.repo_root)
            .await;
        assert_eq!(report.failed, 0, "{report:?}");
        let downloaded = fixture.api(reqwest::Method::GET, &format!("moved/{}", file.download));
        assert_eq!(downloaded.send().await.unwrap().status(), 200, "{what:?}");
    }
}

impl Fixture {
    /// A repository `app` with a release, and an upload to it that sends `body`.
    async fn upload_to_a_release(&self, body: reqwest::Body) -> reqwest::RequestBuilder {
        create_initialised_repo(&self.app.base, &self.token, "app").await;
        let release = self
            .api(reqwest::Method::POST, "app/releases")
            .json(&serde_json::json!({ "tag_name": "v1.0.0", "title": "one" }))
            .send()
            .await
            .unwrap();
        assert_eq!(release.status(), 201);
        let release: serde_json::Value = release.json().await.unwrap();
        self.api(
            reqwest::Method::POST,
            &format!("app/releases/{}/assets", release["id"]),
        )
        .header("x-asset-filename", "file.bin")
        .body(body)
    }

    /// The file `uploaded` answers for can be downloaded from `moved`.
    async fn assert_moved_along(&self, uploaded: reqwest::Response) {
        assert_eq!(uploaded.status(), 201);
        let asset: serde_json::Value = uploaded.json().await.unwrap();
        let downloaded = self
            .api(
                reqwest::Method::GET,
                &format!("moved/releases/assets/{}/download", asset["id"]),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(
            downloaded.status(),
            200,
            "the file was stored under a name its repository no longer has"
        );
        assert_eq!(downloaded.bytes().await.unwrap().as_ref(), b"the bytes");
    }
}

/// W8E-R1: the row of a release file does not say where its bytes are, so they
/// have to be where the repository is by the time the upload is answered.
#[tokio::test]
async fn a_release_file_stored_beside_a_rename_can_be_downloaded() {
    let fixture = Fixture::new().await;
    let upload = fixture.upload_to_a_release("the bytes".into()).await;
    let pause = fixture
        .app
        .blob_faults
        .pause(StoreStep::PutFile, &format!("releases/{OWNER}/app/"));
    let upload = tokio::spawn(async move { upload.send().await.unwrap() });
    pause.reached().await;
    let moved = fixture.moves_away().await;
    pause.go_on();
    let uploaded = upload.await.unwrap();
    if !moved {
        assert!(fixture.moves_away().await);
    }
    fixture.assert_moved_along(uploaded).await;
}

/// The body of an upload can take an hour, and nobody has to wait that long for
/// a rename. The file goes where the repository is once the body is there.
#[tokio::test]
async fn a_repository_is_renamed_while_a_release_file_is_still_arriving() {
    let fixture = Fixture::new().await;
    let (sender, body) = SlowBody::new();
    let upload = fixture.upload_to_a_release(body).await;
    let upload = tokio::spawn(async move { upload.send().await.unwrap() });
    sender.send(b"the ");
    let spool = rg_core::staging::StagingArea::ReleaseUploads.path_in(&fixture.app.repo_root);
    arrives_under(&spool).await;

    assert_eq!(fixture.rename("app", "moved").await, 200);
    sender.send(b"bytes");
    drop(sender);
    fixture.assert_moved_along(upload.await.unwrap()).await;
}

/// A request body the test sends piece by piece.
struct SlowBody(tokio::sync::mpsc::UnboundedSender<std::io::Result<Vec<u8>>>);

impl SlowBody {
    fn new() -> (Self, reqwest::Body) {
        let (sender, arriving) = tokio::sync::mpsc::unbounded_channel();
        let arriving = futures::stream::unfold(arriving, |mut arriving| async move {
            arriving.recv().await.map(|part| (part, arriving))
        });
        (Self(sender), reqwest::Body::wrap_stream(arriving))
    }

    fn send(&self, part: &[u8]) {
        self.0.send(Ok(part.to_vec())).unwrap();
    }
}

/// How many bytes the files under `root` have together.
fn bytes_under(root: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    entries
        .map(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                bytes_under(&path)
            } else {
                path.metadata().map_or(0, |file| file.len())
            }
        })
        .sum()
}

/// Wait until the first part of a body is in a file under `spool`.
async fn arrives_under(spool: &Path) {
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while bytes_under(spool) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the server never began to take the body");
}

const PAYLOAD: &[u8] = b"stored beside a rename";
/// Where the test server keeps the layers that are arriving, from its repositories.
const ARRIVING_LAYERS: &str = "../oci-storage/oci-uploads";
const ARRIVING_LFS_OBJECTS: &str = ".tmp/lfs-objects";

fn layer_digest() -> String {
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(PAYLOAD)))
}

/// What is uploaded to the repository `app`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Uploaded {
    LfsObject,
    Package,
    Layer,
    Manifest,
}

impl Uploaded {
    /// Where its bytes are, below which come the owner and the repository.
    fn prefix(self) -> &'static str {
        match self {
            Self::LfsObject => "lfs",
            Self::Package => "packages",
            Self::Layer | Self::Manifest => "oci",
        }
    }

    /// Begin the upload. The layer of a manifest is there already.
    async fn begin(
        self,
        fixture: &Fixture,
        body: reqwest::Body,
    ) -> tokio::task::JoinHandle<reqwest::Response> {
        let request = match self {
            Self::LfsObject => {
                let address = fixture.lfs_address("app", "upload", PAYLOAD).await;
                fixture.client.put(address).body(body)
            }
            Self::Package => fixture
                .api(
                    reqwest::Method::POST,
                    "app/packages/generic/publish?name=sample&version=1.0.0",
                )
                .header(
                    reqwest::header::CONTENT_DISPOSITION,
                    "attachment; filename=\"file.bin\"",
                )
                .body(body),
            Self::Layer => {
                let base = &fixture.app.base;
                let started = fixture
                    .client
                    .post(format!("{base}/v2/{OWNER}/app/blobs/uploads/"))
                    .bearer_auth(&fixture.token)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(started.status(), 202);
                let location = started.headers()[reqwest::header::LOCATION]
                    .to_str()
                    .unwrap()
                    .to_string();
                fixture
                    .client
                    .put(format!("{base}{location}"))
                    .query(&[("digest", layer_digest())])
                    .bearer_auth(&fixture.token)
                    .body(body)
            }
            Self::Manifest => fixture.image("app", &layer_digest(), PAYLOAD.len()),
        };
        tokio::spawn(async move { request.send().await.unwrap() })
    }

    /// What fetching it from the repository `moved` answers.
    async fn fetch(self, fixture: &Fixture) -> u16 {
        let base = &fixture.app.base;
        let request = match self {
            Self::LfsObject => {
                let address = fixture.lfs_address("moved", "download", PAYLOAD).await;
                fixture.client.get(address)
            }
            Self::Package => fixture.api(
                reqwest::Method::GET,
                "moved/packages/generic/sample/1.0.0/file.bin",
            ),
            Self::Layer => fixture
                .client
                .get(format!("{base}/v2/{OWNER}/moved/blobs/{}", layer_digest())),
            Self::Manifest => fixture
                .client
                .get(format!("{base}/v2/{OWNER}/moved/manifests/latest"))
                .header(reqwest::header::ACCEPT, MANIFEST),
        };
        let answer = request.bearer_auth(&fixture.token).send().await.unwrap();
        answer.status().as_u16()
    }

    /// It is stored under the name its repository has now, and nothing of it is
    /// under the one that the next repository can take.
    async fn assert_moved_along(self, fixture: &Fixture, answer: reqwest::Response) {
        let status = answer.status();
        let said = answer.text().await.unwrap();
        assert!(status.is_success(), "{self:?}: {status} {said}");
        assert_eq!(self.fetch(fixture).await, 200, "{self:?}");
        let stored = fixture.app.repo_root.join(self.prefix()).join(OWNER);
        assert_eq!(
            bytes_under(&stored.join("app")),
            0,
            "{self:?}: stored under a name its repository no longer has"
        );
        assert!(bytes_under(&stored.join("moved")) > 0, "{self:?}");
    }
}

/// card_ba653ce89a35: the store stops the upload at its bytes, and the repository
/// is renamed there.
async fn stored_beside_a_rename(what: Uploaded) {
    let fixture = Fixture::new().await;
    create_initialised_repo(&fixture.app.base, &fixture.token, "app").await;
    if what == Uploaded::Manifest {
        fixture.push_blob("app", PAYLOAD).await;
    }
    let pause = fixture.app.blob_faults.pause(
        StoreStep::PutFile,
        &format!("{}/{OWNER}/app/", what.prefix()),
    );
    let upload = what.begin(&fixture, PAYLOAD.into()).await;
    pause.reached().await;
    let moved = fixture.moves_away().await;
    pause.go_on();
    let answer = upload.await.unwrap();
    if !moved {
        assert!(fixture.moves_away().await, "{what:?}");
    }
    what.assert_moved_along(&fixture, answer).await;
}

#[tokio::test]
async fn an_lfs_object_stored_beside_a_rename_can_be_downloaded() {
    stored_beside_a_rename(Uploaded::LfsObject).await;
}

#[tokio::test]
async fn a_package_stored_beside_a_rename_is_where_its_repository_is() {
    stored_beside_a_rename(Uploaded::Package).await;
}

#[tokio::test]
async fn a_layer_stored_beside_a_rename_is_where_its_repository_is() {
    stored_beside_a_rename(Uploaded::Layer).await;
}

#[tokio::test]
async fn a_manifest_stored_beside_a_rename_is_where_its_repository_is() {
    stored_beside_a_rename(Uploaded::Manifest).await;
}

/// The repository is renamed while the body is still arriving. That is nothing
/// to refuse, and what has arrived moves along.
async fn renamed_while_arriving(what: Uploaded, spool: &str) {
    let fixture = Fixture::new().await;
    create_initialised_repo(&fixture.app.base, &fixture.token, "app").await;
    let (sender, body) = SlowBody::new();
    let upload = what.begin(&fixture, body).await;
    let (first, rest) = PAYLOAD.split_at(7);
    sender.send(first);
    arrives_under(&fixture.app.repo_root.join(spool)).await;

    assert_eq!(fixture.rename("app", "moved").await, 200, "{what:?}");
    sender.send(rest);
    drop(sender);
    what.assert_moved_along(&fixture, upload.await.unwrap())
        .await;
}

#[tokio::test]
async fn a_repository_is_renamed_while_an_lfs_object_is_still_arriving() {
    renamed_while_arriving(Uploaded::LfsObject, ARRIVING_LFS_OBJECTS).await;
}

/// card_cd66e248dc01: it was looked for by the name it had come with, once it was
/// here, and the answer was a 404.
#[tokio::test]
async fn a_repository_is_renamed_while_a_package_is_still_arriving() {
    renamed_while_arriving(Uploaded::Package, ".tmp/package-uploads").await;
}

/// The journal names the repository a file was added to as it is called then.
#[tokio::test]
async fn a_package_file_added_across_a_rename_is_journalled_under_the_new_name() {
    let fixture = Fixture::new().await;
    create_initialised_repo(&fixture.app.base, &fixture.token, "app").await;
    let publish = |file: &str| {
        let path = "app/packages/generic/publish?name=sample&version=1.0.0";
        let disposition = format!("attachment; filename=\"{file}\"");
        fixture
            .api(reqwest::Method::POST, path)
            .header(reqwest::header::CONTENT_DISPOSITION, disposition)
    };
    let first = publish("first.bin").body("first").send().await.unwrap();
    assert_eq!(first.status(), 201);
    let (sender, body) = SlowBody::new();
    let second = publish("second.bin").body(body);
    let second = tokio::spawn(async move { second.send().await.unwrap() });
    sender.send(b"sec");
    arrives_under(&fixture.app.repo_root.join(".tmp/package-uploads")).await;
    assert_eq!(fixture.rename("app", "moved").await, 200);
    sender.send(b"ond");
    drop(sender);
    assert_eq!(second.await.unwrap().status(), 200);

    let added = rg_db::entities::audit_log::Entity::find()
        .filter(rg_db::entities::audit_log::Column::Action.eq("package.file.add"))
        .all(&fixture.app.db)
        .await
        .unwrap();
    let named: Vec<_> = added
        .iter()
        .map(|row| row.resource_name.as_deref())
        .collect();
    assert_eq!(named, [Some("mover/moved/sample@1.0.0")]);
}

/// card_cd66e248dc01: a client that gives up after a rename. What had arrived was
/// deleted where it no longer was, and stayed until the next start.
#[tokio::test]
async fn an_lfs_object_that_never_arrived_leaves_nothing_after_a_rename() {
    let fixture = Fixture::new().await;
    create_initialised_repo(&fixture.app.base, &fixture.token, "app").await;
    let (sender, body) = SlowBody::new();
    let address = fixture.lfs_address("app", "upload", PAYLOAD).await;
    let upload = fixture.client.put(address).body(body);
    let upload = tokio::spawn(async move { upload.send().await });
    sender.send(&PAYLOAD[..7]);
    let spools = || files_named(&fixture.app.repo_root, ".tmp_");
    let arrived = eventually(|| !spools().is_empty()).await;
    assert!(arrived, "the server never began to take the body");
    assert_eq!(fixture.rename("app", "moved").await, 200);

    let broken = std::io::Error::other("the client gives up");
    sender.0.send(Err(broken)).unwrap();
    assert!(upload.await.unwrap().is_err());
    let gone = eventually(|| spools().is_empty()).await;
    assert!(gone, "left behind: {:?}", spools());
}

async fn eventually(mut is_so: impl FnMut() -> bool) -> bool {
    let wait = async {
        while !is_so() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    let limit = std::time::Duration::from_secs(20);
    tokio::time::timeout(limit, wait).await.is_ok()
}

/// The files under `root` whose names begin with `prefix`.
fn files_named(root: &Path, prefix: &str) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let paths = entries.filter_map(|entry| Some(entry.ok()?.path()));
    paths
        .flat_map(
            |path| match path.file_name().and_then(|name| name.to_str()) {
                _ if path.is_dir() => files_named(&path, prefix),
                Some(name) if name.starts_with(prefix) => vec![path],
                _ => Vec::new(),
            },
        )
        .collect()
}

impl Fixture {
    /// Begin to upload a layer to `app`, and answer with the id of the session.
    async fn begin_a_layer(&self) -> String {
        let started = self
            .client
            .post(format!("{}/v2/{OWNER}/app/blobs/uploads/", self.app.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap();
        assert_eq!(started.status(), 202);
        let location = started.headers()[reqwest::header::LOCATION].to_str();
        let (_, session) = location.unwrap().rsplit_once('/').unwrap();
        session.to_string()
    }

    fn session(
        &self,
        method: reqwest::Method,
        repo: &str,
        session: &str,
    ) -> reqwest::RequestBuilder {
        let base = &self.app.base;
        self.client
            .request(
                method,
                format!("{base}/v2/{OWNER}/{repo}/blobs/uploads/{session}"),
            )
            .bearer_auth(&self.token)
    }

    fn staging_of(&self, repo: &str, session: &str) -> std::path::PathBuf {
        let layers = self.app.repo_root.join(ARRIVING_LAYERS);
        layers.join(OWNER).join(repo).join(session).join("data")
    }
}

/// How often this process, the server in it included, has `path` open.
#[cfg(target_os = "linux")]
fn times_open(path: &Path) -> usize {
    let path = path.canonicalize().unwrap();
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .filter(|open| *open == path)
        .count()
}

/// card_cd66e248dc01: a request that waits for the one before it has the staging
/// file open. A rename meanwhile takes both along.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_chunk_that_waited_across_a_rename_is_taken() {
    let fixture = Fixture::new().await;
    create_initialised_repo(&fixture.app.base, &fixture.token, "app").await;
    let session = fixture.begin_a_layer().await;
    let staging = fixture.staging_of("app", &session);
    let before = std::fs::File::open(&staging).unwrap();
    before.lock().unwrap();
    let chunk = fixture
        .session(reqwest::Method::PATCH, "app", &session)
        .body(PAYLOAD);
    let chunk = tokio::spawn(async move { chunk.send().await.unwrap() });
    let waits = eventually(|| times_open(&staging) == 2).await;
    assert!(waits, "the server never opened the staging file");

    assert_eq!(fixture.rename("app", "moved").await, 200);
    drop(before);
    let chunk = chunk.await.unwrap();
    let status = chunk.status();
    assert_eq!(status, 202, "{}", chunk.text().await.unwrap());
    let finished = fixture
        .session(reqwest::Method::PUT, "moved", &session)
        .query(&[("digest", layer_digest())])
        .send()
        .await
        .unwrap();
    Uploaded::Layer.assert_moved_along(&fixture, finished).await;
}

/// The same without an order: whatever a request finds between two renames, the
/// staging file is there, or the name is not. Neither is a failure of the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_request_of_an_upload_fails_because_of_a_rename() {
    let fixture = Fixture::new().await;
    create_initialised_repo(&fixture.app.base, &fixture.token, "app").await;
    let session = fixture.begin_a_layer().await;
    let first = fixture
        .session(reqwest::Method::PATCH, "app", &session)
        .body(PAYLOAD);
    assert_eq!(first.send().await.unwrap().status(), 202);

    let over = std::sync::atomic::AtomicBool::new(false);
    let ask = |again: bool| {
        let (fixture, session, over) = (&fixture, &session, &over);
        async move {
            let mut taken = 0;
            while !over.load(std::sync::atomic::Ordering::Relaxed) {
                for repo in ["app", "moved"] {
                    let request = if again {
                        fixture
                            .session(reqwest::Method::PATCH, repo, session)
                            .header(reqwest::header::CONTENT_RANGE, "0-6")
                            .body(&PAYLOAD[..7])
                    } else {
                        fixture.session(reqwest::Method::GET, repo, session)
                    };
                    let answer = request.send().await.unwrap();
                    let status = answer.status().as_u16();
                    let said = answer.text().await.unwrap();
                    // The last two are the answers to a name nobody has.
                    assert!(matches!(status, 202 | 204 | 401 | 404), "{status} {said}");
                    taken += usize::from(status < 300);
                }
            }
            taken
        }
    };
    let renames = async {
        for round in 0..40 {
            let (from, to) = [("app", "moved"), ("moved", "app")][round % 2];
            // Refused while a request that opens the file keeps it in place.
            let renamed = async { while fixture.rename(from, to).await != 200 {} };
            let limit = std::time::Duration::from_secs(20);
            let renamed = tokio::time::timeout(limit, renamed).await;
            renamed.expect("the repository was never renamed");
        }
        over.store(true, std::sync::atomic::Ordering::Relaxed);
    };
    let (_, a, b, c, d) = tokio::join!(renames, ask(false), ask(true), ask(false), ask(true));
    assert!(a + b + c + d > 0, "no request found the session");
}

#[tokio::test]
async fn a_repository_is_renamed_while_a_layer_is_still_arriving() {
    renamed_while_arriving(Uploaded::Layer, ARRIVING_LAYERS).await;
}

/// What is left of an upload when its repository is deleted meanwhile: the
/// registry has no such name, and says so.
async fn assert_name_unknown(answer: reqwest::Response) {
    let status = answer.status().as_u16();
    let said = answer.text().await.unwrap();
    assert_eq!(status, 404, "{said}");
    assert!(said.contains("NAME_UNKNOWN"), "{said}");
}

/// Review of card_ba653ce89a35, R3.
#[tokio::test]
async fn a_layer_that_outlives_its_repository_is_answered_with_an_unknown_name() {
    let fixture = Fixture::new().await;
    create_initialised_repo(&fixture.app.base, &fixture.token, "app").await;
    let (sender, body) = SlowBody::new();
    let upload = Uploaded::Layer.begin(&fixture, body).await;
    let (first, rest) = PAYLOAD.split_at(7);
    sender.send(first);
    arrives_under(&fixture.app.repo_root.join(ARRIVING_LAYERS)).await;

    let deleted = fixture.api(reqwest::Method::DELETE, "app").send().await;
    assert!(deleted.unwrap().status().is_success());
    sender.send(rest);
    drop(sender);
    assert_name_unknown(upload.await.unwrap()).await;
}

impl Fixture {
    /// Ask for a mount of `other`'s layer in `app`, and keep it waiting for `app`
    /// until `meanwhile` is through. By then it has seen the layer in `other`.
    async fn mount_while(&self, meanwhile: impl std::future::Future<Output = ()>) -> u16 {
        use rg_core::operation_lock::{take, Subject};

        for repo in ["app", "other"] {
            create_repo(&self.app.base, &self.token, repo).await;
        }
        let layer = self.push_blob("other", PAYLOAD).await;
        let app = self.repo_id("app").await;
        let busy = take(&self.app.repo_root, Subject::Repository(app))
            .await
            .unwrap();
        let mount = self
            .client
            .post(format!(
                "{}/v2/{OWNER}/app/blobs/uploads/?mount={layer}&from={OWNER}/other",
                self.app.base
            ))
            .bearer_auth(&self.token);
        let pause = self
            .app
            .blob_faults
            .pause(StoreStep::Exists, &format!("oci/{OWNER}/other/"));
        let mount = tokio::spawn(async move { mount.send().await.unwrap() });
        pause.reached().await;
        pause.go_on();
        // From the answer of the store to the question for the repositories.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        meanwhile.await;
        drop(busy);
        mount.await.unwrap().status().as_u16()
    }
}

/// A source that is gone is no source: the client gets an upload to send the
/// layer itself (review of card_ba653ce89a35, R3).
#[tokio::test]
async fn a_mount_from_a_repository_that_goes_away_becomes_an_upload() {
    let fixture = Fixture::new().await;
    let deletion = async {
        let deleted = fixture.api(reqwest::Method::DELETE, "other").send().await;
        assert!(deleted.unwrap().status().is_success());
    };
    assert_eq!(fixture.mount_while(deletion).await, 202);
}

/// The same with a source that stays.
#[tokio::test]
async fn a_mount_that_waited_for_its_repository_is_made() {
    let fixture = Fixture::new().await;
    assert_eq!(fixture.mount_while(async {}).await, 201);
}

impl Fixture {
    /// What the registry has for the repository `repo_id`: its tags with what they
    /// point to, its layers, and how many uploads are open.
    async fn registry_of(&self, repo_id: i64) -> (Vec<(String, String)>, Vec<String>, usize) {
        use rg_db::entities::{oci_blob, oci_manifest, oci_tag, oci_upload};

        let db = &self.app.db;
        let Some(registry) = rg_db::ops::oci_ops::find_repo_by_id(db, repo_id)
            .await
            .unwrap()
        else {
            return Default::default();
        };
        let tags = oci_tag::Entity::find()
            .filter(oci_tag::Column::OciRepositoryId.eq(registry.id))
            .find_also_related(oci_manifest::Entity)
            .all(db)
            .await
            .unwrap()
            .into_iter()
            .map(|(tag, manifest)| (tag.tag, manifest.expect("what the tag points to").digest))
            .collect();
        let layers = oci_blob::Entity::find()
            .filter(oci_blob::Column::OciRepositoryId.eq(registry.id))
            .all(db)
            .await
            .unwrap();
        let uploads = oci_upload::Entity::find()
            .filter(oci_upload::Column::OciRepositoryId.eq(registry.id))
            .all(db)
            .await
            .unwrap();
        let layers = layers.into_iter().map(|layer| layer.digest).collect();
        (tags, layers, uploads.len())
    }
}

/// card_2ecf3c150b69: an image is pushed to the repository the request was let in
/// to. Its manifest arrives after that, and until it has, the name can go to
/// another one.
#[tokio::test]
async fn a_manifest_goes_to_the_repository_the_request_was_let_in_to() {
    let fixture = Fixture::new().await;
    let mut ids = Vec::new();
    for repo in ["app", "other"] {
        ids.push(create_repo(&fixture.app.base, &fixture.token, repo).await);
        fixture.push_blob(repo, PAYLOAD).await;
    }
    let theirs = fixture.push_blob("other", b"another layer").await;
    assert_eq!(fixture.push_image("other", &theirs, 13).await, 201);
    let untouched = fixture.registry_of(ids[1]).await;

    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST,
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "size": PAYLOAD.len(),
            "digest": layer_digest(),
        },
        "layers": [],
    })
    .to_string();
    let (sender, body) = SlowBody::new();
    let push = fixture
        .image("app", &layer_digest(), PAYLOAD.len())
        .body(body);
    let push = tokio::spawn(async move { push.send().await.unwrap() });
    let (first, rest) = manifest.as_bytes().split_at(manifest.len() / 2);
    sender.send(first);
    // Past the question who may, and waiting for the rest.
    tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
    assert!(fixture.moves_away_for_another().await);
    sender.send(rest);
    drop(sender);
    let answer = push.await.unwrap();
    let status = answer.status();
    let said = answer.text().await.unwrap();

    // The one that has the name `app` now was not asked about.
    assert_eq!(
        fixture.registry_of(ids[1]).await,
        untouched,
        "another repository's image was changed: {status} {said}"
    );
    assert_eq!(status, 201, "{said}");
    let (tags, _, _) = fixture.registry_of(ids[0]).await;
    let digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(&manifest)));
    assert_eq!(tags, [("latest".to_string(), digest)]);
    let journal = rg_db::entities::audit_log::Entity::find()
        .filter(rg_db::entities::audit_log::Column::Action.eq("oci.manifest.push"))
        .all(&fixture.app.db)
        .await
        .unwrap();
    let named: Vec<_> = journal
        .iter()
        .filter_map(|row| row.resource_name.as_deref())
        .collect();
    assert_eq!(named, ["mover/other:latest", "mover/moved:latest"]);
}

/// The same for the mount of a layer of a third repository, which is looked for
/// there first. Without it the client is given an upload to send the layer in.
#[tokio::test]
async fn a_mount_goes_to_the_repository_the_request_was_let_in_to() {
    for in_source in [true, false] {
        let fixture = Fixture::new().await;
        let mut ids = Vec::new();
        for repo in ["app", "other", "source"] {
            ids.push(create_repo(&fixture.app.base, &fixture.token, repo).await);
        }
        let layer = match in_source {
            true => fixture.push_blob("source", PAYLOAD).await,
            false => layer_digest(),
        };
        let pause = fixture
            .app
            .blob_faults
            .pause(StoreStep::Exists, &format!("oci/{OWNER}/source/"));
        let mount = fixture
            .client
            .post(format!(
                "{}/v2/{OWNER}/app/blobs/uploads/?mount={layer}&from={OWNER}/source",
                fixture.app.base
            ))
            .bearer_auth(&fixture.token);
        let mount = tokio::spawn(async move { mount.send().await.unwrap() });
        pause.reached().await;
        assert!(fixture.moves_away_for_another().await);
        pause.go_on();
        let answer = mount.await.unwrap();
        let status = answer.status();
        let said = answer.text().await.unwrap();

        assert_eq!(
            fixture.registry_of(ids[1]).await,
            Default::default(),
            "another repository was given the layer or the upload: {status} {said}"
        );
        let (_, layers, uploads) = fixture.registry_of(ids[0]).await;
        if in_source {
            assert_eq!(status, 201, "{said}");
            assert_eq!((layers, uploads), (vec![layer], 0));
        } else {
            assert_eq!(status, 202, "{said}");
            assert_eq!((layers, uploads), (Vec::new(), 1));
        }
    }
}

/// And for its source: a layer is mounted from the repository the request may
/// read, and not from the one that has its name since.
#[tokio::test]
async fn a_mount_comes_from_the_repository_the_request_may_read() {
    let fixture = Fixture::new().await;
    for repo in ["app", "other", "target"] {
        create_repo(&fixture.app.base, &fixture.token, repo).await;
    }
    let layer = fixture.push_blob("other", PAYLOAD).await;
    let target = fixture.repo_id("target").await;
    let pause = fixture
        .app
        .blob_faults
        .pause(StoreStep::Exists, &format!("oci/{OWNER}/app/"));
    let mount = fixture
        .client
        .post(format!(
            "{}/v2/{OWNER}/target/blobs/uploads/?mount={layer}&from={OWNER}/app",
            fixture.app.base
        ))
        .bearer_auth(&fixture.token);
    let mount = tokio::spawn(async move { mount.send().await.unwrap() });
    pause.reached().await;
    assert!(fixture.moves_away_for_another().await);
    pause.go_on();
    let answer = mount.await.unwrap();
    let status = answer.status();
    let said = answer.text().await.unwrap();
    // `app` has the layer now, and had none when it was asked about.
    let (_, layers, uploads) = fixture.registry_of(target).await;
    assert_eq!((layers, uploads), (Vec::new(), 1), "{status} {said}");
    assert_eq!(status, 202, "{said}");
}

impl Fixture {
    /// The mount of `layer` of `source` in `target`.
    fn mount(&self, target: &str, layer: &str, source: &str) -> reqwest::RequestBuilder {
        self.client
            .post(format!(
                "{}/v2/{OWNER}/{target}/blobs/uploads/?mount={layer}&from={OWNER}/{source}",
                self.app.base
            ))
            .bearer_auth(&self.token)
    }
}

/// The first layer of a repository that is given to somebody else meanwhile: the
/// registry has it down under its new address, as the new owner's.
#[tokio::test]
async fn a_first_layer_is_recorded_for_the_owner_the_repository_has_by_then() {
    let fixture = Fixture::new().await;
    for repo in ["app", "source"] {
        create_repo(&fixture.app.base, &fixture.token, repo).await;
    }
    let app = fixture.repo_id("app").await;
    let layer = fixture.push_blob("source", PAYLOAD).await;
    let (chief, chief_id) = register_full(&fixture.app.base, "chief", "chief@example.com").await;
    for (path, body) in [
        ("orgs", serde_json::json!({ "name": "guild" })),
        (
            "orgs/guild/members",
            serde_json::json!({ "username": OWNER, "role": "admin" }),
        ),
    ] {
        let made = fixture
            .client
            .post(format!("{}/api/v1/{path}", fixture.app.base))
            .bearer_auth(&chief)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(made.status().is_success(), "{path}: {}", made.status());
    }

    let pause = fixture
        .app
        .blob_faults
        .pause(StoreStep::Exists, &format!("oci/{OWNER}/source/"));
    let mount = fixture.mount("app", &layer, "source");
    let mount = tokio::spawn(async move { mount.send().await.unwrap() });
    pause.reached().await;
    let given = fixture
        .api(reqwest::Method::POST, "app/transfer")
        .json(&serde_json::json!({ "new_owner": "guild" }))
        .send()
        .await
        .unwrap();
    assert_eq!(given.status(), 200, "{}", given.text().await.unwrap());
    pause.go_on();
    let answer = mount.await.unwrap();
    assert_eq!(answer.status(), 201, "{}", answer.text().await.unwrap());

    let registry = rg_db::ops::oci_ops::find_repo_by_id(&fixture.app.db, app)
        .await
        .unwrap()
        .expect("the registry has the repository");
    assert_eq!(
        (registry.namespace.as_str(), registry.owner_id),
        ("guild/app", chief_id)
    );
}

/// The registry has a repository down for whoever owns it, under its address. A
/// transfer changes both, so the row is not made while one is under way.
#[tokio::test]
async fn a_repository_enters_the_registry_while_it_stays_in_place() {
    use rg_core::operation_lock::{take, Subject};

    let fixture = Fixture::new().await;
    create_repo(&fixture.app.base, &fixture.token, "source").await;
    let layer = fixture.push_blob("source", PAYLOAD).await;
    for (repo, query, status) in [
        ("uploaded", String::new(), 202),
        (
            "mounted",
            format!("?mount={layer}&from={OWNER}/source"),
            201,
        ),
    ] {
        let id = create_repo(&fixture.app.base, &fixture.token, repo).await;
        let registered = async || {
            let row = rg_db::ops::oci_ops::find_repo_by_id(&fixture.app.db, id).await;
            row.unwrap().is_some()
        };
        let moving = take(&fixture.app.repo_root, Subject::Repository(id))
            .await
            .unwrap();
        let push = fixture
            .client
            .post(format!(
                "{}/v2/{OWNER}/{repo}/blobs/uploads/{query}",
                fixture.app.base
            ))
            .bearer_auth(&fixture.token);
        let push = tokio::spawn(async move { push.send().await.unwrap() });
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert!(!push.is_finished(), "{repo}: the push did not wait");
        assert!(!registered().await, "{repo} is in the registry already");
        drop(moving);
        assert_eq!(push.await.unwrap().status(), status, "{repo}");
        assert!(registered().await, "{repo}");
    }
}

/// A layer stored under another spelling of its repository is where its row says,
/// and is mounted from there as it is pulled from there.
#[tokio::test]
async fn a_layer_is_mounted_from_the_key_its_row_names() {
    use rg_db::entities::oci_blob;

    let fixture = Fixture::new().await;
    for repo in ["app", "source"] {
        create_repo(&fixture.app.base, &fixture.token, repo).await;
    }
    let layer = fixture.push_blob("source", PAYLOAD).await;
    let stored = oci_blob::Entity::find()
        .one(&fixture.app.db)
        .await
        .unwrap()
        .expect("the layer has a row");
    let elsewhere = stored.storage_path.replace("/source/", "/Source/");
    let there = fixture.app.repo_root.join(&elsewhere);
    std::fs::create_dir_all(there.parent().unwrap()).unwrap();
    std::fs::rename(fixture.app.repo_root.join(&stored.storage_path), &there).unwrap();
    oci_blob::ActiveModel {
        id: Set(stored.id),
        storage_path: Set(elsewhere),
        ..Default::default()
    }
    .update(&fixture.app.db)
    .await
    .unwrap();

    let answer = fixture.mount("app", &layer, "source").send().await.unwrap();
    assert_eq!(answer.status(), 201, "{}", answer.text().await.unwrap());
    let pulled = fixture
        .client
        .get(format!("{}/v2/{OWNER}/app/blobs/{layer}", fixture.app.base))
        .bearer_auth(&fixture.token)
        .send()
        .await
        .unwrap();
    assert_eq!(pulled.status(), 200);
    assert_eq!(pulled.bytes().await.unwrap(), PAYLOAD);

    // The path of a layer from before there were keys, whose file is gone: there is
    // no such layer, and the client sends its own.
    std::fs::remove_file(&there).unwrap();
    oci_blob::ActiveModel {
        id: Set(stored.id),
        storage_path: Set(there.to_str().unwrap().to_string()),
        ..Default::default()
    }
    .update(&fixture.app.db)
    .await
    .unwrap();
    create_repo(&fixture.app.base, &fixture.token, "next").await;
    let answer = fixture.mount("next", &layer, "source").send().await;
    assert_eq!(answer.unwrap().status(), 202);
}

/// An LFS object is downloaded from the repository the request was let in to: the
/// one that has its name when the store is asked is not a substitute.
#[tokio::test]
async fn an_lfs_object_comes_from_the_repository_the_request_was_let_in_to() {
    let fixture = Fixture::new().await;
    for repo in ["app", "other"] {
        create_repo(&fixture.app.base, &fixture.token, repo).await;
    }
    let address = fixture.lfs_address("other", "upload", PAYLOAD).await;
    let stored = fixture.client.put(address).body(PAYLOAD.to_vec()).send();
    assert_eq!(stored.await.unwrap().status(), 200);
    let object = format!(
        "app/lfs/objects/{}",
        hex::encode(sha2::Sha256::digest(PAYLOAD))
    );

    let pause = fixture
        .app
        .blob_faults
        .pause(StoreStep::Exists, &format!("lfs/{OWNER}/app/"));
    let download = fixture.api(reqwest::Method::GET, &object);
    let download = tokio::spawn(async move { download.send().await.unwrap() });
    pause.reached().await;
    assert!(fixture.moves_away_for_another().await);
    pause.go_on();
    assert_eq!(download.await.unwrap().status(), 404);
    // Asked again, the name means the other one, which has it.
    let again = fixture.api(reqwest::Method::GET, &object).send().await;
    assert_eq!(again.unwrap().status(), 200);
}

/// Which change of a published package a client asks for in a body.
#[derive(Clone, Copy, Debug)]
enum Change {
    NpmDeprecate,
    NpmUnpublish,
    NpmTag,
    Yank,
    GemYank,
}

impl Change {
    fn registry(self) -> &'static str {
        match self {
            Self::GemYank => "rubygems",
            _ => "npm",
        }
    }

    /// The request to `app`, without its body, and the body.
    async fn request(self, fixture: &Fixture) -> (reqwest::RequestBuilder, Vec<u8>) {
        use reqwest::Method;
        let (method, path, body) = match self {
            Self::NpmDeprecate => (
                Method::PUT,
                "app/packages/npm/sample".to_string(),
                serde_json::json!({
                    "_id": "sample",
                    "name": "sample",
                    "versions": {
                        "1.0.0": { "name": "sample", "version": "1.0.0", "deprecated": "old" },
                    },
                }),
            ),
            Self::NpmUnpublish => {
                let read = fixture.api(Method::GET, "app/packages/npm/sample?write=true");
                let mut document: serde_json::Value =
                    read.send().await.unwrap().json().await.unwrap();
                let versions = document["versions"].as_object_mut().unwrap();
                assert!(versions.remove("1.0.0").is_some());
                let revision = document["_rev"].as_str().unwrap();
                let path = format!("app/packages/npm/sample/-rev/{revision}");
                (Method::PUT, path, document)
            }
            Self::NpmTag => (
                Method::PUT,
                "app/packages/npm/-/package/sample/dist-tags/next".to_string(),
                serde_json::json!("1.0.0"),
            ),
            Self::Yank => (
                Method::PATCH,
                "app/packages/npm/sample/1.0.0/yank".to_string(),
                serde_json::json!({ "yank": true }),
            ),
            Self::GemYank => {
                let path = "app/packages/rubygems/api/v1/gems/yank";
                let form = "application/x-www-form-urlencoded";
                let request = fixture
                    .api(Method::DELETE, path)
                    .header(reqwest::header::CONTENT_TYPE, form);
                return (request, b"gem_name=sample&version=1.0.0".to_vec());
            }
        };
        let request = fixture
            .api(method, &path)
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        (request, serde_json::to_vec(&body).unwrap())
    }
}

/// Two versions of the package `sample`, as a publish leaves them.
async fn publish_two_versions(fixture: &Fixture, repo_id: i64, registry: &str) {
    use rg_core::package_registry::{service, PackageArtifact, PackageStorage, PublishInfo};

    let author = rg_db::ops::user_ops::find_by_username(&fixture.app.db, OWNER)
        .await
        .unwrap()
        .unwrap();
    for version in ["1.0.0", "2.0.0"] {
        let info = PublishInfo {
            repo_id,
            package_type: registry.into(),
            name: "sample".into(),
            version: version.into(),
            semver: Some(version.into()),
            metadata: (registry == "rubygems").then(|| r#"{"platform":"ruby"}"#.into()),
            description: None,
            homepage: None,
            repository_url: None,
            author_id: author.id,
            npm_dist_tag: (registry == "npm").then(|| "latest".into()),
            files: vec![(
                format!("sample-{version}.tgz"),
                PackageArtifact::from_bytes(version.as_bytes()),
            )],
        };
        let root = &fixture.app.repo_root;
        let storage = PackageStorage::new(root);
        service::publish(&fixture.app.db, &storage, root, info, &Default::default())
            .await
            .unwrap();
    }
}

/// What clients are told about the package `sample` of the repository `repo`.
async fn package_state(fixture: &Fixture, repo: &str, registry: &str) -> Vec<String> {
    use rg_core::package_registry::service;

    let db = &fixture.app.db;
    let repo_id = fixture.repo_id(repo).await;
    let package = service::get_package(db, repo_id, registry, "sample")
        .await
        .unwrap();
    let mut state: Vec<String> = package
        .versions
        .iter()
        .map(|version| {
            format!(
                "{} yanked={} {:?}",
                version.version, version.is_yanked, version.metadata
            )
        })
        .collect();
    if registry == "npm" {
        let tags = service::list_npm_dist_tags(db, repo_id, "sample")
            .await
            .unwrap();
        state.push(format!("{tags:?}"));
    }
    state
}

/// A change of a package is made in the repository the request was let in to. The
/// body arrives after that, and until it has, the name can go to another one.
#[tokio::test]
async fn a_package_is_changed_in_the_repository_the_request_was_let_in_to() {
    for change in [
        Change::NpmDeprecate,
        Change::NpmUnpublish,
        Change::NpmTag,
        Change::Yank,
        Change::GemYank,
    ] {
        let fixture = Fixture::new().await;
        let registry = change.registry();
        for repo in ["app", "other"] {
            let id = create_repo(&fixture.app.base, &fixture.token, repo).await;
            publish_two_versions(&fixture, id, registry).await;
        }
        let untouched = package_state(&fixture, "other", registry).await;
        let before = package_state(&fixture, "app", registry).await;

        let (request, bytes) = change.request(&fixture).await;
        let (sender, body) = SlowBody::new();
        let request = request.body(body);
        let answer = tokio::spawn(async move { request.send().await.unwrap() });
        let (first, rest) = bytes.split_at(bytes.len() / 2);
        sender.send(first);
        // Past the question who may, and waiting for the rest.
        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
        assert!(fixture.moves_away_for_another().await, "{change:?}");
        sender.send(rest);
        drop(sender);
        let answer = answer.await.unwrap();
        let status = answer.status();
        let said = answer.text().await.unwrap();

        // The one that has the name `app` now was not asked about.
        assert_eq!(
            package_state(&fixture, "app", registry).await,
            untouched,
            "{change:?} changed another repository's package: {status} {said}"
        );
        assert!(status.is_success(), "{change:?}: {status} {said}");
        assert_ne!(
            package_state(&fixture, "moved", registry).await,
            before,
            "{change:?} was answered {status} and not made"
        );
        let journal = rg_db::entities::audit_log::Entity::find()
            .filter(rg_db::entities::audit_log::Column::ResourceType.eq("package_version"))
            .all(&fixture.app.db)
            .await
            .unwrap();
        for row in &journal {
            let named = row.resource_name.as_deref().unwrap_or_default();
            assert!(
                named.starts_with("mover/moved/"),
                "{change:?} is journalled about {named}"
            );
        }
    }
}

/// Another request finished the upload and took the staging file with it. The
/// session is gone a moment later, and that is the answer, not a failure.
#[tokio::test]
async fn a_request_that_finds_its_upload_finished_is_told_so() {
    let fixture = Fixture::new().await;
    create_initialised_repo(&fixture.app.base, &fixture.token, "app").await;
    let get = |session: &str| fixture.session(reqwest::Method::GET, "app", session);
    let put = |session: &str| {
        fixture
            .session(reqwest::Method::PUT, "app", session)
            .query(&[("digest", layer_digest())])
    };
    let patch = |session: &str| {
        fixture
            .session(reqwest::Method::PATCH, "app", session)
            .body(PAYLOAD)
    };
    let requests: [&dyn Fn(&str) -> reqwest::RequestBuilder; 3] = [&get, &put, &patch];
    for request in requests {
        let session = fixture.begin_a_layer().await;
        std::fs::remove_file(fixture.staging_of("app", &session)).unwrap();
        let answer = tokio::spawn(request(&session).send());
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        rg_db::entities::oci_upload::Entity::delete_many()
            .filter(rg_db::entities::oci_upload::Column::Uuid.eq(session))
            .exec(&fixture.app.db)
            .await
            .unwrap();
        let answer = answer.await.unwrap().unwrap();
        assert_eq!(answer.status(), 404);
        let said: serde_json::Value = answer.json().await.unwrap();
        assert_eq!(said["errors"][0]["code"], "BLOB_UPLOAD_UNKNOWN", "{said}");
    }

    // A file that is missing from a session that goes on is still a failure.
    let session = fixture.begin_a_layer().await;
    std::fs::remove_file(fixture.staging_of("app", &session)).unwrap();
    assert_eq!(get(&session).send().await.unwrap().status(), 500);
}

/// The same with the requests of a real upload, in whatever order they come.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_request_of_an_upload_fails_because_another_finished_it() {
    let fixture = Fixture::new().await;
    create_initialised_repo(&fixture.app.base, &fixture.token, "app").await;
    for round in 0..30 {
        let session = fixture.begin_a_layer().await;
        let chunk = fixture
            .session(reqwest::Method::PATCH, "app", &session)
            .body(PAYLOAD);
        assert_eq!(chunk.send().await.unwrap().status(), 202);
        let finish = || {
            fixture
                .session(reqwest::Method::PUT, "app", &session)
                .query(&[("digest", layer_digest())])
                .send()
        };
        let ask = || async {
            let mut asked = Vec::new();
            for _ in 0..6 {
                let request = fixture.session(reqwest::Method::GET, "app", &session);
                asked.push(request.send().await.unwrap().status().as_u16());
            }
            asked
        };
        let (one, two, a, b, c) = tokio::join!(finish(), finish(), ask(), ask(), ask());
        let finished = [one, two].map(|answer| answer.unwrap().status().as_u16());
        assert!(finished.contains(&201), "round {round}: {finished:?}");
        for status in [&finished[..], &a, &b, &c].concat() {
            assert!(
                matches!(status, 201 | 204 | 404),
                "round {round}: {status} among {finished:?} {a:?} {b:?} {c:?}"
            );
        }
    }
}

/// A registry that was left alone for long has many layers to delete. A push does
/// not wait for the last of them, and what its image uses stays, though the
/// collection found it unused when it began.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_image_is_pushed_in_the_middle_of_a_long_collection() {
    const UNUSED: usize = 150;
    let fixture = Fixture::new().await;
    let db = &fixture.app.db;
    create_repo(&fixture.app.base, &fixture.token, "app").await;
    for number in 0..UNUSED {
        let payload = format!("unused layer {number}");
        fixture.push_blob("app", payload.as_bytes()).await;
    }
    let long_ago = chrono::Utc::now() - chrono::Duration::days(2);
    rg_db::entities::oci_blob::Entity::update_many()
        .set(rg_db::entities::oci_blob::ActiveModel {
            created_at: Set(long_ago),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
    let registry = rg_db::ops::oci_ops::find_repo_by_id(db, fixture.repo_id("app").await).await;
    let registry = registry.unwrap().unwrap().id;
    let unused = rg_db::ops::oci_ops::list_mature_blobs(db, registry, chrono::Utc::now()).await;
    // The one the collection comes to last.
    let layer = unused.unwrap().pop().unwrap();
    let (layer, size) = (layer.digest.as_str(), usize::try_from(layer.size).unwrap());

    let pause = fixture
        .app
        .blob_faults
        .pause(StoreStep::Delete, &format!("oci/{OWNER}/app/"));
    let collection = fixture.collect("app");
    pause.reached().await;
    pause.go_on();
    assert_eq!(fixture.push_image("app", layer, size).await, 201);
    assert!(
        !collection.is_finished(),
        "the push waited for the whole collection"
    );
    let summary = collection.await.unwrap();
    assert_eq!(fixture.pull("app", layer).await, [200, 200], "{summary}");
    assert_eq!(summary["oci_blobs_deleted"], UNUSED - 1, "{summary}");
    assert_eq!(summary["failures"], 0, "{summary}");
}

/// A layer that is cleaned up while its manifest waits is one the client has to send
/// again, and it is told so.
#[tokio::test]
async fn an_image_whose_layer_was_just_cleaned_up_is_refused_by_that_layer() {
    let fixture = Fixture::new().await;
    create_repo(&fixture.app.base, &fixture.token, "app").await;
    let payload = b"unused until now";
    let layer = fixture.push_blob("app", payload).await;
    let repo_id = fixture.repo_id("app").await;
    fixture.age_blob(repo_id, &layer).await;
    let prefix = format!("oci/{OWNER}/app/blobs/");
    let pause = fixture.app.blob_faults.pause(StoreStep::Delete, &prefix);
    let collection = fixture.collect("app");
    pause.reached().await;
    let push = fixture.image("app", &layer, payload.len());
    let push = tokio::spawn(async move { push.send().await.unwrap() });
    tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
    assert!(!push.is_finished(), "the push did not wait");
    pause.go_on();
    let answer = push.await.unwrap();
    let status = answer.status();
    let said: serde_json::Value = answer.json().await.unwrap();
    assert_eq!(status, 400, "{said}");
    let code = &said["errors"][0]["code"];
    assert_eq!(code, "MANIFEST_BLOB_UNKNOWN", "{said}");
    collection.await.unwrap();
}

/// A client asks which layers are there, and does not send those. One nothing uses
/// yet stays until the image comes, if it was a push that asked.
#[tokio::test]
async fn a_layer_a_push_found_is_there_when_its_manifest_comes() {
    let fixture = Fixture::new().await;
    let db = &fixture.app.db;
    create_repo(&fixture.app.base, &fixture.token, "app").await;
    let repo_id = fixture.repo_id("app").await;
    let found = b"found by a push".as_slice();
    let found_layer = fixture.push_blob("app", found).await;
    let read_layer = fixture.push_blob("app", b"found by a reader").await;
    let registry = rg_db::ops::oci_ops::find_repo_by_id(db, repo_id).await;
    let registry = registry.unwrap().unwrap();
    let since = async |layer: &str| {
        let row = rg_db::ops::oci_ops::find_blob(db, registry.id, layer).await;
        row.unwrap().unwrap().created_at
    };
    let head = async |layer: &str, token: Option<&str>| {
        let base = &fixture.app.base;
        let mut request = fixture
            .client
            .head(format!("{base}/v2/{OWNER}/app/blobs/{layer}"));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        request.send().await.unwrap().status().as_u16()
    };
    let (reader, _) = register_full(&fixture.app.base, "reader", "reader@example.com").await;

    // One that is new needs no write.
    let new = since(&found_layer).await;
    assert_eq!(head(&found_layer, Some(&fixture.token)).await, 200);
    assert_eq!(since(&found_layer).await, new);

    fixture.age_blob(repo_id, &found_layer).await;
    fixture.age_blob(repo_id, &read_layer).await;
    let aged = since(&read_layer).await;
    for token in [None, Some(reader.as_str())] {
        assert_eq!(head(&read_layer, token).await, 200);
        assert_eq!(since(&read_layer).await, aged, "a reader wrote");
    }
    let day_ago = chrono::Utc::now() - chrono::Duration::days(1);
    let listed = rg_db::ops::oci_ops::list_mature_blobs(db, registry.id, day_ago).await;
    let listed = listed.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(head(&found_layer, Some(&fixture.token)).await, 200);

    // A collection that has it on its list from before leaves it as well.
    let found_row = listed.iter().find(|row| row.digest == found_layer).unwrap();
    let deleted = rg_db::ops::oci_ops::delete_mature_blob(db, found_row.id, day_ago).await;
    assert!(!deleted.unwrap(), "deleted although a push had found it");
    let summary = fixture.collect("app").await.unwrap();
    assert_eq!(summary["oci_blobs_deleted"], 1, "{summary}");
    assert_eq!(head(&read_layer, Some(&fixture.token)).await, 404);
    let pushed = fixture.push_image("app", &found_layer, found.len()).await;
    assert_eq!(pushed, 201, "{summary}");
    assert_eq!(fixture.pull("app", &found_layer).await, [200, 200]);
}

/// A repository of one commit that `app` knows nothing of, to be pushed to it.
fn commit_to_push() -> tempfile::TempDir {
    let work = tempfile::tempdir().unwrap();
    for args in [
        &["init", "--quiet"][..],
        &["commit", "--quiet", "--allow-empty", "-m", "a commit"],
    ] {
        let (done, said) = git(work.path(), args);
        assert!(done, "git {args:?}: {said}");
    }
    work
}

fn git(cwd: &Path, args: &[&str]) -> (bool, String) {
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run_with_env(
            args,
            Some(cwd),
            &[
                ("GIT_AUTHOR_NAME", OWNER),
                ("GIT_AUTHOR_EMAIL", "mover@example.com"),
                ("GIT_COMMITTER_NAME", OWNER),
                ("GIT_COMMITTER_EMAIL", "mover@example.com"),
                ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_TRACE_CURL", &requests_of(cwd).to_string_lossy()),
                ("GIT_TRACE_CURL_NO_DATA", "1"),
            ],
        )
        .unwrap();
    (output.success(), output.stderr_str().to_string())
}

/// Where the git that works in `cwd` writes down the requests it makes.
fn requests_of(cwd: &Path) -> std::path::PathBuf {
    cwd.join("requests.log")
}

impl Fixture {
    /// Push what is in `work` to the branch `arrived` of the repository `app`.
    /// Answers whether git was content, and what it said.
    fn push(&self, work: &tempfile::TempDir) -> tokio::task::JoinHandle<(bool, String)> {
        let host = self.app.base.strip_prefix("http://").unwrap();
        let to = format!("http://{OWNER}:{}@{host}/{OWNER}/app.git", self.token);
        let work = work.path().to_path_buf();
        tokio::task::spawn_blocking(move || git(&work, &["push", &to, "HEAD:refs/heads/arrived"]))
    }

    async fn has_arrived(&self, repo: &str) -> bool {
        let branches = self
            .api(reqwest::Method::GET, &format!("{repo}/branches"))
            .send()
            .await
            .unwrap();
        assert_eq!(branches.status(), 200);
        branches.text().await.unwrap().contains("arrived")
    }
}

/// card_31b9196610b7: a push is written to the directory of a name. The name stays
/// with the repository whose access was checked until the refs are written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_goes_to_the_repository_whose_access_was_checked() {
    use rg_core::operation_lock::{take, take_if_free, Subject};

    let fixture = Fixture::new().await;
    for repo in ["app", "other"] {
        create_initialised_repo(&fixture.app.base, &fixture.token, repo).await;
    }
    let root = &fixture.app.repo_root;
    let app = fixture.repo_id("app").await;
    // The pack of the push waits for this one, and everything before it is done.
    let cleaning = take(root, Subject::Objects(app)).await.unwrap();
    let work = commit_to_push();
    let push = fixture.push(&work);
    // The first request of a push only asks for the refs, and a rename may come after
    // it. The pack is the second one.
    let sends_the_pack = || {
        std::fs::read_to_string(requests_of(work.path()))
            .is_ok_and(|requests| requests.contains("POST "))
    };
    let mut holds_the_name = false;
    for _ in 0..600 {
        if sends_the_pack() {
            let free = take_if_free(root, Subject::Repository(app)).await.unwrap();
            holds_the_name = free.is_none();
        }
        if holds_the_name || push.is_finished() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(holds_the_name, "the pack does not hold the name");

    let moved = fixture.moves_away_for_another().await;
    drop(cleaning);
    let (pushed, said) = push.await.unwrap();
    assert!(pushed, "{said}");
    let (ours, others) = if moved {
        ("moved", "app")
    } else {
        ("app", "other")
    };
    assert!(
        !fixture.has_arrived(others).await,
        "the push is in another repository"
    );
    assert!(fixture.has_arrived(ours).await);

    // And it is in nobody's way once it is done.
    if !moved {
        assert!(fixture.moves_away_for_another().await);
        assert!(fixture.has_arrived("moved").await);
    }
}

/// A push that meets a rename waits for it a while, and can be repeated as it is
/// when that was not enough.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_waits_for_a_rename_under_way() {
    use rg_core::operation_lock::{take, Subject};

    let fixture = Fixture::new().await;
    create_initialised_repo(&fixture.app.base, &fixture.token, "app").await;
    let app = fixture.repo_id("app").await;
    let work = commit_to_push();
    let renaming = take(&fixture.app.repo_root, Subject::Repository(app))
        .await
        .unwrap();
    let (pushed, said) = fixture.push(&work).await.unwrap();
    assert!(!pushed && said.contains("503"), "{said}");
    assert!(!fixture.has_arrived("app").await);

    let push = fixture.push(&work);
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(!push.is_finished(), "the push did not wait");
    drop(renaming);
    let (pushed, said) = push.await.unwrap();
    assert!(pushed, "{said}");
    assert!(fixture.has_arrived("app").await);
}

/// The same while the directory has its new name already and the row does not say
/// so: a push finds no directory then, which is no failure of the server's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_waits_for_a_rename_that_has_moved_the_directory() {
    use rg_core::operation_lock::{take, Subject};

    let fixture = Fixture::new().await;
    let root = &fixture.app.repo_root;
    create_initialised_repo(&fixture.app.base, &fixture.token, "app").await;
    let app = fixture.repo_id("app").await;
    let address = format!("{}/{OWNER}/app.git", fixture.app.base);
    let ask = |request: reqwest::RequestBuilder| {
        let request = request.basic_auth(OWNER, Some(&fixture.token));
        async move { request.send().await.unwrap().status().as_u16() }
    };
    // How a push begins, and the end of it.
    let begin = || {
        ask(fixture
            .client
            .get(format!("{address}/info/refs?service=git-receive-pack")))
    };
    let send = || {
        ask(fixture
            .client
            .post(format!("{address}/git-receive-pack"))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-git-receive-pack-request",
            )
            .body("0000"))
    };

    let renaming = take(root, Subject::Repository(app)).await.unwrap();
    let directory = |name: &str| root.join(OWNER).join(format!("{name}.git"));
    std::fs::rename(directory("app"), directory("moved")).unwrap();
    assert_eq!(tokio::join!(begin(), send()), (503, 503));

    let done = async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let renamed = rg_db::entities::repository::ActiveModel {
            id: Set(app),
            name: Set("moved".to_string()),
            ..Default::default()
        };
        renamed.update(&fixture.app.db).await.unwrap();
        drop(renaming);
    };
    let (begun, sent, ()) = tokio::join!(begin(), send(), done);
    assert_eq!((begun, sent), (404, 404));
}

/// Whoever begins a push is asked for their access again once the wait is over: the
/// answer lists the branches of the repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_that_waited_begins_only_with_the_access_it_still_has() {
    use rg_core::operation_lock::{take, Subject};

    let fixture = Fixture::new().await;
    let base = &fixture.app.base;
    create_initialised_repo(base, &fixture.token, "app").await;
    let (guest, _) = register_full(base, "guest", "guest@example.com").await;
    let made_private = fixture
        .api(reqwest::Method::PATCH, "app")
        .json(&serde_json::json!({ "is_private": true }));
    assert_eq!(made_private.send().await.unwrap().status(), 200);
    let invited = fixture
        .api(reqwest::Method::POST, "app/collaborators")
        .json(&serde_json::json!({ "username": "guest", "permission": "write" }));
    assert_eq!(invited.send().await.unwrap().status(), 201);
    let begin = || {
        let request = fixture
            .client
            .get(format!(
                "{base}/{OWNER}/app.git/info/refs?service=git-receive-pack"
            ))
            .basic_auth("guest", Some(&guest));
        tokio::spawn(async move {
            let answer = request.send().await.unwrap();
            (answer.status().as_u16(), answer.text().await.unwrap())
        })
    };
    let (status, said) = begin().await.unwrap();
    assert!(status == 200 && said.contains("refs/heads/main"), "{said}");

    let app = fixture.repo_id("app").await;
    let renaming = take(&fixture.app.repo_root, Subject::Repository(app))
        .await
        .unwrap();
    let begun = begin();
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(!begun.is_finished(), "it did not wait");
    let gone = rg_db::entities::repo_collaborator::Entity::delete_many()
        .filter(rg_db::entities::repo_collaborator::Column::RepoId.eq(app))
        .exec(&fixture.app.db)
        .await
        .unwrap();
    assert_eq!(gone.rows_affected, 1);
    drop(renaming);
    let (status, said) = begun.await.unwrap();
    assert_eq!(status, 404, "{said}");
}
