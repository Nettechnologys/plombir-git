//! card_c7391f0a14b1: an image upload that was begun stayed for a day, and neither the
//! number of those of one account nor what they took of the disk had an end.

use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use reqwest::{header, Response, StatusCode};
use rg_db::ops::oci_ops;
use rg_http::layer_room::{LayerLimits, LayerRoom, Space};
use sha2::{Digest as _, Sha256};

use crate::common::{
    build_test_app_state_with, create_repo, register_full, setup_test_db_with_connections,
    wait_for_listener, StateOverrides,
};

const KIB: u64 = 1024;
const REPO: &str = "images";

struct Registry {
    base: String,
    state: rg_http::AppState,
}

async fn registry(limits: LayerLimits) -> Registry {
    let (db, dir) = setup_test_db_with_connections(8).await;
    let root = dir.path().join("repos");
    std::fs::create_dir_all(&root).unwrap();
    let overrides = StateOverrides {
        layer_room: Some(Box::leak(Box::new(LayerRoom::new(limits)))),
        ..Default::default()
    };
    let state = build_test_app_state_with(db, root, overrides);
    let app = rg_http::create_router_for_test(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let _dir = dir;
        rg_http::serve_for_test(listener, app).await;
    });
    wait_for_listener(&address).await;
    Registry {
        base: format!("http://{address}"),
        state,
    }
}

struct Someone {
    base: String,
    name: String,
    token: String,
    id: i64,
}

impl Registry {
    async fn someone(&self, name: &str) -> Someone {
        let mail = format!("{name}@example.com");
        let (token, id) = register_full(&self.base, name, &mail).await;
        create_repo(&self.base, &token, REPO).await;
        Someone {
            base: self.base.clone(),
            name: name.to_string(),
            token,
            id,
        }
    }

    async fn is_open(&self, who: &Someone, at: &str) -> bool {
        let uuid = at.rsplit('/').next().unwrap();
        let file = self.state.oci_storage.upload_file(&who.name, REPO, uuid);
        let row = oci_ops::find_upload(&self.state.db, uuid).await.unwrap();
        assert_eq!(
            row.is_some(),
            file.exists(),
            "a session and its file go together"
        );
        file.exists()
    }

    /// Make the upload `at` one that nothing has come to for two hours.
    async fn forget(&self, who: &Someone, at: &str) {
        let uuid = at.rsplit('/').next().unwrap();
        let file = self.state.oci_storage.upload_file(&who.name, REPO, uuid);
        let file = std::fs::File::options().write(true).open(file).unwrap();
        let long_ago = Duration::from_secs(2 * 60 * 60);
        file.set_modified(SystemTime::now() - long_ago).unwrap();
        let row = oci_ops::find_upload(&self.state.db, uuid).await.unwrap();
        let mut row: rg_db::entities::oci_upload::ActiveModel = row.unwrap().into();
        row.created_at = sea_orm::Set(chrono::Utc::now() - chrono::Duration::hours(2));
        sea_orm::ActiveModelTrait::update(row, &self.state.db)
            .await
            .unwrap();
    }
}

impl Someone {
    async fn starts(&self) -> Response {
        let url = format!("{}/v2/{}/{REPO}/blobs/uploads/", self.base, self.name);
        let request = reqwest::Client::new().post(url).bearer_auth(&self.token);
        request.send().await.unwrap()
    }

    async fn upload(&self) -> String {
        let started = self.starts().await;
        assert_eq!(started.status(), StatusCode::ACCEPTED);
        started.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .to_string()
    }

    fn sends(&self, at: &str, body: impl Into<reqwest::Body>) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .patch(format!("{}{at}", self.base))
            .bearer_auth(&self.token)
            .body(body)
    }

    async fn patch(&self, at: &str, bytes: u64) -> Response {
        let body = vec![7; bytes as usize];
        self.sends(at, body).send().await.unwrap()
    }

    async fn finish(&self, at: &str, layer: Vec<u8>) -> StatusCode {
        let digest = hex::encode(Sha256::digest(&layer));
        let answer = reqwest::Client::new()
            .put(format!("{}{at}?digest=sha256:{digest}", self.base))
            .bearer_auth(&self.token)
            .body(layer)
            .send()
            .await
            .unwrap();
        answer.status()
    }
}

/// `docker push` shows this, and does not try again.
async fn assert_refused(answer: Response, why: &str) {
    assert_eq!(answer.status(), StatusCode::TOO_MANY_REQUESTS);
    let said: serde_json::Value = answer.json().await.unwrap();
    assert_eq!(said["errors"][0]["code"], "TOOMANYREQUESTS", "{said}");
    let message = said["errors"][0]["message"].as_str().unwrap();
    assert!(message.contains(why), "{message}");
}

/// Never full, and small enough for a share of 100 KiB.
fn small(_: &Path) -> io::Result<Space> {
    Ok(Space {
        total: 400 * KIB,
        free: 400 * KIB,
    })
}

fn tight() -> LayerLimits {
    LayerLimits {
        open: 3,
        least_share: 0,
        least_free: 0,
        step: 10 * KIB,
        space_of: small,
        ..Default::default()
    }
}

#[tokio::test]
async fn an_account_has_only_so_many_uploads_open() {
    let registry = registry(tight()).await;
    let one = registry.someone("layers_many").await;
    let other = registry.someone("layers_other").await;
    let mut open = Vec::new();
    for _ in 0..3 {
        open.push(one.upload().await);
    }
    // Docker tries this again by itself.
    let refused = one.starts().await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(refused.headers().contains_key(header::RETRY_AFTER));
    other.upload().await;

    // One that is done makes room, and so does one that was given up, but not one to
    // which something is coming right now, however long it took.
    assert_eq!(
        one.finish(&open[0], b"layer".to_vec()).await,
        StatusCode::CREATED
    );
    open[0] = one.upload().await;
    registry.forget(&one, &open[0]).await;
    registry.forget(&one, &open[1]).await;
    let uuid = open[1].rsplit('/').next().unwrap();
    let written = registry
        .state
        .oci_storage
        .upload_file(&one.name, REPO, uuid);
    let written = std::fs::File::open(written).unwrap();
    written.lock().unwrap();
    let new = one.upload().await;
    assert!(!registry.is_open(&one, &open[0]).await);
    assert!(registry.is_open(&one, &open[1]).await);
    assert_eq!(one.starts().await.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(written);
    one.upload().await;
    assert!(!registry.is_open(&one, &open[1]).await);
    assert!(registry.is_open(&one, &open[2]).await && registry.is_open(&one, &new).await);
}

/// However many uploads begin at the same time, three are open.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_begun_at_once_are_counted() {
    let registry = registry(tight()).await;
    let one = registry.someone("layers_at_once").await;
    // One client, which has a connection already: to make 24 takes longer than what they
    // are to do at the same time.
    let url = format!("{}/v2/{}/{REPO}/blobs/uploads/", one.base, one.name);
    let client = reqwest::Client::new();
    let start = || client.post(&url).bearer_auth(&one.token).send();
    let started = futures::future::try_join_all((0..24).map(|_| start()));
    let started = started.await.unwrap();
    let accepted = |it: &&Response| it.status() == StatusCode::ACCEPTED;
    assert_eq!(started.iter().filter(accepted).count(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_uploads_of_an_account_have_a_share_of_the_disk() {
    let registry = registry(tight()).await;
    let one = registry.someone("layers_share").await;
    let other = registry.someone("layers_share_other").await;
    let first = one.upload().await;
    assert_eq!(
        one.patch(&first, 60 * KIB).await.status(),
        StatusCode::ACCEPTED
    );
    let second = one.upload().await;
    assert_refused(one.patch(&second, 60 * KIB).await, "of your account").await;
    // Nothing of it stays, and it can go on with what fits.
    assert_eq!(
        one.patch(&second, 30 * KIB).await.status(),
        StatusCode::ACCEPTED
    );
    let of_other = other.upload().await;
    let sent = other.patch(&of_other, 60 * KIB).await;
    assert_eq!(sent.status(), StatusCode::ACCEPTED);

    // What is still on its way counts as well.
    let (more, body) = tokio::sync::mpsc::unbounded_channel::<io::Result<Vec<u8>>>();
    let body = futures::stream::unfold(body, |mut body| async {
        body.recv().await.map(|piece| (piece, body))
    });
    let third = other.upload().await;
    let slow = other.sends(&third, reqwest::Body::wrap_stream(body)).send();
    let slow = tokio::spawn(slow);
    more.send(Ok(vec![0; 30 * KIB as usize])).unwrap();
    let uuid = third.rsplit('/').next().unwrap();
    let file = registry
        .state
        .oci_storage
        .upload_file(&other.name, REPO, uuid);
    tokio::time::timeout(Duration::from_secs(10), async {
        while std::fs::metadata(&file).unwrap().len() < 30 * KIB {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the slow upload never arrives");
    let fourth = other.upload().await;
    assert_refused(other.patch(&fourth, 20 * KIB).await, "of your account").await;
    drop(more);
    assert_eq!(slow.await.unwrap().unwrap().status(), StatusCode::ACCEPTED);

    // What was given up makes room.
    registry.forget(&one, &first).await;
    let third = one.upload().await;
    assert_eq!(
        one.patch(&third, 60 * KIB).await.status(),
        StatusCode::ACCEPTED
    );
    assert!(!registry.is_open(&one, &first).await);
    // The end of an upload takes no room.
    let layer = vec![7; 60 * KIB as usize];
    let digest = hex::encode(Sha256::digest(&layer));
    let done = reqwest::Client::new()
        .put(format!("{}{third}?digest=sha256:{digest}", one.base))
        .bearer_auth(&one.token)
        .send()
        .await
        .unwrap();
    assert_eq!(done.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn a_disk_that_is_almost_full_takes_no_layers() {
    let full = |_: &Path| {
        Ok(Space {
            total: 1000 * KIB,
            free: 55 * KIB,
        })
    };
    let limits = LayerLimits {
        least_free: 0,
        space_of: full,
        ..Default::default()
    };
    let registry = registry(limits).await;
    let one = registry.someone("layers_full").await;
    let at = one.upload().await;
    assert_refused(one.patch(&at, 6 * KIB).await, "too little disk space").await;
    // A twentieth is left with this.
    assert_eq!(one.patch(&at, 5 * KIB).await.status(), StatusCode::ACCEPTED);
}

fn size_of(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return std::fs::metadata(path).map_or(0, |file| file.len());
    };
    entries.map(|entry| size_of(&entry.unwrap().path())).sum()
}

/// What an account has given up makes room for its next push, also where the volume has
/// too little and not its share.
#[tokio::test]
async fn a_full_disk_is_first_cleared_of_what_the_account_gave_up() {
    // A volume with nothing on it but the uploads.
    let limits = LayerLimits {
        least_free: 0,
        least_share: 1 << 40,
        space_of: |uploads| {
            let total = 1000 * KIB;
            Ok(Space {
                total,
                free: total.saturating_sub(size_of(uploads)),
            })
        },
        ..Default::default()
    };
    let registry = registry(limits).await;
    let one = registry.someone("layers_gave_up").await;
    let other = registry.someone("layers_beside").await;
    let given_up = one.upload().await;
    assert_eq!(
        one.patch(&given_up, 900 * KIB).await.status(),
        StatusCode::ACCEPTED
    );
    let at = one.upload().await;
    let why = "too little disk space";
    assert_refused(one.patch(&at, 100 * KIB).await, why).await;
    registry.forget(&one, &given_up).await;
    let beside = other.upload().await;
    assert_refused(other.patch(&beside, 100 * KIB).await, why).await;
    assert!(registry.is_open(&one, &given_up).await);

    assert_eq!(
        one.patch(&at, 100 * KIB).await.status(),
        StatusCode::ACCEPTED
    );
    assert!(!registry.is_open(&one, &given_up).await);
}

#[tokio::test]
async fn layers_are_received_where_the_space_cannot_be_told() {
    let limits = LayerLimits {
        space_of: |_| Err(io::ErrorKind::Unsupported.into()),
        ..tight()
    };
    let registry = registry(limits).await;
    let one = registry.someone("layers_unknown").await;
    let at = one.upload().await;
    assert_eq!(
        one.patch(&at, 200 * KIB).await.status(),
        StatusCode::ACCEPTED
    );
}

/// The five layers `docker push` sends at once, of several jobs of one account.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ordinary_pushes_find_room() {
    let limits = LayerLimits {
        space_of: |_| {
            Ok(Space {
                total: 1 << 40,
                free: 1 << 39,
            })
        },
        ..Default::default()
    };
    let registry = registry(limits).await;
    let one = registry.someone("layers_docker").await;
    let push = |i: u8| {
        let one = &one;
        async move {
            let layer = vec![i; 300 * KIB as usize];
            let at = one.upload().await;
            let sent = one.sends(&at, layer.clone()).send().await.unwrap();
            assert_eq!(sent.status(), StatusCode::ACCEPTED);
            let digest = hex::encode(Sha256::digest(&layer));
            let done = reqwest::Client::new()
                .put(format!("{}{at}?digest=sha256:{digest}", one.base))
                .bearer_auth(&one.token)
                .send();
            assert_eq!(done.await.unwrap().status(), StatusCode::CREATED);
        }
    };
    futures::future::join_all((0..20).map(push)).await;
}

/// An account may have uploads in the repositories of others, where they stayed.
#[tokio::test]
async fn the_uploads_of_a_deleted_account_go_with_it() {
    let registry = registry(tight()).await;
    let owner = registry.someone("layers_owner").await;
    let helper = registry.someone("layers_helper").await;
    let added = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/repos/{}/{REPO}/collaborators",
            owner.base, owner.name
        ))
        .bearer_auth(&owner.token)
        .json(&serde_json::json!({"user_id": helper.id, "permission": "write"}))
        .send()
        .await
        .unwrap();
    assert!(added.status().is_success(), "{}", added.status());
    let there = Someone {
        base: owner.base.clone(),
        name: owner.name.clone(),
        token: helper.token.clone(),
        id: helper.id,
    };
    let of_owner = owner.upload().await;
    let of_helper = there.upload().await;
    assert_eq!(
        there.patch(&of_helper, KIB).await.status(),
        StatusCode::ACCEPTED
    );

    let state = &registry.state;
    let nobody = rg_core::audit::AuditActor::none();
    let audit = rg_core::audit::AuditEvent::new(&nobody, "test", None, None, None, None, None);
    rg_core::user::service::delete_user(
        &state.db,
        None,
        &state.repo_root,
        &state.blob_storage,
        &state.oci_storage,
        helper.id,
        &audit,
    )
    .await
    .unwrap();
    assert!(!registry.is_open(&owner, &of_helper).await);
    assert!(registry.is_open(&owner, &of_owner).await);
}
