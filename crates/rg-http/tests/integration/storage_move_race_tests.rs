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
use sea_orm::{ActiveModelTrait as _, ConnectionTrait as _, Set};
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
    renamed_while_arriving(Uploaded::LfsObject, &format!("{OWNER}.lfs")).await;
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
        let mount = tokio::spawn(async move { mount.send().await.unwrap() });
        // The last thing it writes before it asks for the repositories.
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while rg_db::ops::oci_ops::find_repo_by_id(&self.app.db, app)
                .await
                .unwrap()
                .is_none()
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the mount never got to the repository");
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
