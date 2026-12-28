//! An open `git-lfs-transfer` session keeps asking whether it may
//! (card_1a06eda8bb7e; audit finding F31).
//!
//! The session is one `exec`: its access used to be decided when it opened and
//! then held for as long as the client kept the channel, so somebody removed
//! from the repository went on fetching and storing objects through it.

use std::sync::Arc;

use russh::keys::{Algorithm, PrivateKey, PrivateKeyWithHashAlg};
use russh::ChannelMsg;
use sea_orm::Set;

use crate::common::{self, TestSshServer};

const OWNER: &str = "lfs-session-owner";
const REPO: &str = "assets";

struct Harness {
    dir: tempfile::TempDir,
    db: rg_db::DatabaseConnection,
    repo_id: i64,
    /// A collaborator of the repository, and the key they sign in with.
    guest_id: i64,
    guest_key: Arc<PrivateKey>,
    server: TestSshServer,
}

async fn harness() -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let db = rg_db::connect_with_pool(
        &format!("sqlite://{}?mode=rwc", dir.path().join("test.db").display()),
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        60,
        2,
    )
    .await
    .unwrap();
    rg_db::run_migrations(&db).await.unwrap();
    let mut ids = Vec::new();
    for name in [OWNER, "lfs-session-guest"] {
        let user =
            rg_db::ops::user_ops::create_user(&db, name, &format!("{name}@example.com"), "", name)
                .await
                .unwrap();
        ids.push(user.id);
    }
    let guest_key = Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
    let openssh = guest_key.public_key().to_openssh().unwrap();
    rg_db::ops::ssh_key_ops::create(
        &db,
        rg_db::entities::ssh_key::ActiveModel {
            id: sea_orm::NotSet,
            user_id: Set(ids[1]),
            title: Set("laptop".to_string()),
            fingerprint: Set(rg_core::auth::ssh_key::fingerprint_from_openssh(&openssh).unwrap()),
            public_key: Set(openssh),
            created_at: Set(chrono::Utc::now()),
            last_used_at: Set(None),
        },
    )
    .await
    .unwrap();
    let repo_root = dir.path().join("repos");
    let repo = rg_core::repo::service::create_repo(&db, ids[0], REPO, None, true, &repo_root, None)
        .await
        .unwrap();
    rg_core::collaborator::service::add_collaborator(
        &db,
        OWNER,
        REPO,
        ids[1],
        "write".into(),
        None,
    )
    .await
    .unwrap();
    let server = common::spawn_ssh_server(rg_ssh::SshServerConfig {
        host_key_path: dir.path().join("host_ed25519"),
        listen_addr: "127.0.0.1:0".to_string(),
        repo_root,
        db: db.clone(),
        db_write: db.clone(),
        instance_settings: Default::default(),
        git_stream_timeout_secs: 300,
        git_idle_timeout_secs: 30,
        post_push: None,
        lfs: None,
        storage_limits: Default::default(),
        shutdown: None,
        shutdown_grace_secs: 5,
    })
    .await;
    Harness {
        dir,
        db,
        repo_id: repo.id,
        guest_id: ids[1],
        guest_key,
        server,
    }
}

/// One pkt-line data packet.
fn packet(payload: &[u8]) -> Vec<u8> {
    let mut framed = format!("{:04x}", payload.len() + 4).into_bytes();
    framed.extend_from_slice(payload);
    framed
}

/// The client half of one transfer session.
struct Transfer {
    _connection: russh::client::Handle<common::AcceptAnyServer>,
    channel: russh::Channel<russh::client::Msg>,
    seen: Vec<u8>,
    ended: bool,
}

impl Transfer {
    async fn open(h: &Harness, operation: &str) -> Self {
        let mut connection = h.server.connect().await;
        assert!(connection
            .authenticate_publickey("git", PrivateKeyWithHashAlg::new(h.guest_key.clone(), None))
            .await
            .unwrap()
            .success());
        let channel = connection.channel_open_session().await.unwrap();
        channel
            .exec(
                true,
                format!("git-lfs-transfer '/{OWNER}/{REPO}.git' {operation}"),
            )
            .await
            .unwrap();
        let mut transfer = Self {
            _connection: connection,
            channel,
            seen: Vec::new(),
            ended: false,
        };
        let greeting = transfer.answer().await;
        assert!(greeting.contains("version=1"), "{greeting:?}");
        transfer
    }

    async fn send(&self, bytes: Vec<u8>) {
        self.channel.data(&bytes[..]).await.unwrap();
    }

    /// Everything up to the flush that ends one response; what came before the
    /// end when the server closed the session instead.
    async fn answer(&mut self) -> String {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(end) = self.seen.windows(4).position(|window| window == b"0000") {
                let answer = self.seen.drain(..end + 4).collect::<Vec<u8>>();
                return String::from_utf8_lossy(&answer).into_owned();
            }
            if self.ended {
                return String::from_utf8_lossy(&std::mem::take(&mut self.seen)).into_owned();
            }
            match tokio::time::timeout_at(deadline, self.channel.wait()).await {
                Ok(Some(ChannelMsg::Data { data })) => self.seen.extend_from_slice(&data),
                Ok(Some(ChannelMsg::Close) | None) => self.ended = true,
                Ok(Some(_)) => {}
                Err(_) => panic!(
                    "no answer; so far {:?}",
                    String::from_utf8_lossy(&self.seen)
                ),
            }
        }
    }

    /// Whether the server ends the session within a few seconds.
    async fn closes(&mut self) -> bool {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !self.ended {
            match tokio::time::timeout_at(deadline, self.channel.wait()).await {
                Ok(Some(ChannelMsg::Close) | None) => self.ended = true,
                Ok(Some(_)) => {}
                Err(_) => return false,
            }
        }
        true
    }

    /// Ask what to do with one object.
    async fn batch(&mut self, oid: &str, size: usize) -> String {
        let mut request = packet(b"batch\n");
        request.extend_from_slice(b"0001");
        request.extend_from_slice(&packet(format!("{oid} {size}\n").as_bytes()));
        request.extend_from_slice(b"0000");
        self.send(request).await;
        self.answer().await
    }
}

async fn remove_the_guest(h: &Harness) {
    assert!(rg_db::ops::repo_collaborator_ops::delete_by_repo_and_user(
        &h.db, None, h.repo_id, h.guest_id
    )
    .await
    .unwrap());
}

/// Asked again on every request: the batch after the removal is refused, and
/// the session ends with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_collaborator_gets_nothing_more_from_an_open_session() {
    let h = harness().await;
    let oid = "a".repeat(64);
    let mut transfer = Transfer::open(&h, "download").await;
    let before = transfer.batch(&oid, 3).await;
    assert!(before.contains("status 200"), "baseline: {before:?}");

    remove_the_guest(&h).await;
    let after = transfer.batch(&oid, 3).await;
    assert!(
        after.contains("status 403"),
        "an open session went on serving a removed collaborator: {after:?}"
    );
    assert!(transfer.closes().await, "the refused session stayed open");
    h.server.abort();
}

/// An object whose bytes were on the way when the access ended is not stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_object_sent_across_the_removal_is_not_stored() {
    use sha2::Digest;

    let h = harness().await;
    let payload = b"sent across the removal";
    let oid = hex::encode(sha2::Sha256::digest(payload));
    let mut transfer = Transfer::open(&h, "upload").await;
    let mut request = packet(format!("put-object {oid}\n").as_bytes());
    request.extend_from_slice(&packet(format!("size={}\n", payload.len()).as_bytes()));
    request.extend_from_slice(b"0001");
    request.extend_from_slice(&packet(&payload[..5]));
    transfer.send(request).await;
    // The server is inside the object: its spool exists.
    let lfs = h.dir.path().join("repos");
    let receiving = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !walk(&lfs).iter().any(|name| name.starts_with(".tmp_")) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(receiving.is_ok(), "baseline: the upload never started");

    remove_the_guest(&h).await;
    let mut rest = packet(&payload[5..]);
    rest.extend_from_slice(b"0000");
    transfer.send(rest).await;
    let answer = transfer.answer().await;
    assert!(
        answer.contains("status 403"),
        "a removed collaborator's object was taken: {answer:?}"
    );
    let row = rg_db::ops::lfs_object_ops::find_by_repo_and_oid(&h.db, h.repo_id, &oid)
        .await
        .unwrap();
    assert!(row.is_none_or(|row| !row.uploaded), "the object was stored");
    assert!(
        !walk(&lfs).iter().any(|name| name.starts_with(".tmp_")),
        "the refused object left its spool behind"
    );
    h.server.abort();
}

async fn rename_the_repository(h: &Harness) {
    let repo_root = h.dir.path().join("repos");
    let store = Arc::new(rg_core::blob_storage::LocalBlobStorage::new(&repo_root));
    let images = rg_core::package_registry::oci::storage::OciStorage::from_backend(
        store.clone(),
        h.dir.path().join("oci-uploads"),
        None,
    );
    let nobody = rg_core::audit::AuditActor::none();
    rg_core::repo::service::rename_repo(
        &h.db,
        OWNER,
        REPO,
        "renamed",
        Default::default(),
        &repo_root,
        store.as_ref(),
        &images,
        &rg_core::audit::AuditEvent::new(&nobody, "test", None, None, None, None, None),
    )
    .await
    .expect("rename the repository");
}

/// card_cd66e248dc01: a push of many objects takes as long as it takes, and the
/// repository may be renamed meanwhile. Nobody lost their access by that, and
/// every object goes where the repository is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_session_goes_on_after_its_repository_was_renamed() {
    use sha2::Digest;

    let h = harness().await;
    let put = |payload: &[u8]| {
        let oid = hex::encode(sha2::Sha256::digest(payload));
        let mut request = packet(format!("put-object {oid}\n").as_bytes());
        request.extend_from_slice(&packet(format!("size={}\n", payload.len()).as_bytes()));
        request.extend_from_slice(b"0001");
        (oid, request)
    };
    let mut download = Transfer::open(&h, "download").await;
    let mut upload = Transfer::open(&h, "upload").await;
    let halfway = b"half of it came before the rename";
    let (first, request) = put(halfway);
    upload.send(request).await;
    upload.send(packet(&halfway[..9])).await;
    let repo_root = h.dir.path().join("repos");
    let receiving = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !walk(&repo_root)
            .iter()
            .any(|name| name.starts_with(".tmp_"))
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(receiving.is_ok(), "baseline: the upload never started");

    rename_the_repository(&h).await;
    let mut rest = packet(&halfway[9..]);
    rest.extend_from_slice(b"0000");
    upload.send(rest).await;
    let answer = upload.answer().await;
    assert!(answer.contains("status 200"), "{answer:?}");
    let after = b"all of it came after the rename";
    let (second, mut request) = put(after);
    request.extend_from_slice(&packet(after));
    request.extend_from_slice(b"0000");
    upload.send(request).await;
    let answer = upload.answer().await;
    assert!(answer.contains("status 200"), "{answer:?}");

    for (oid, payload) in [(&first, &halfway[..]), (&second, &after[..])] {
        let size = payload.len();
        let there = upload.batch(oid, size).await;
        assert!(there.contains(&format!("{oid} {size} noop")), "{there:?}");
        let mut request = packet(format!("get-object {oid}\n").as_bytes());
        request.extend_from_slice(b"0000");
        download.send(request).await;
        let answer = download.answer().await;
        let bytes = String::from_utf8_lossy(payload);
        assert!(answer.contains(&*bytes), "{answer:?}");
    }
    let old_place = repo_root.join(format!("{OWNER}.lfs")).join(REPO);
    assert!(!old_place.exists(), "a directory under the name it had");
    assert!(
        !walk(&repo_root)
            .iter()
            .any(|name| name.starts_with(".tmp_")),
        "a spool was left behind"
    );
    h.server.abort();
}

/// The name of every file under `root`.
fn walk(root: &std::path::Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.path().is_dir() {
                pending.push(entry.path());
            } else {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names
}
