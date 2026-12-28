//! card_a103c0da4123: a lease ends with the work it was taken for, however that
//! ended.
//!
//! hyper drops a request's future when its client hangs up, wherever it stands,
//! and a killed server ends everything at once. Neither gave its leases back:
//! the LFS object could not be uploaded for 15 minutes, the mirror not synced
//! and its repository not deleted for 6 hours.
//!
//! The cut is a point, not a race. [`cut_short`] polls the work itself, looks at
//! the database before it polls again, and drops the work as soon as it holds what
//! the test waits for; in between, the work stands still.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Wake, Waker};
use std::time::Duration;

use rg_core::blob_storage::{BlobStorage, LocalBlobStorage};
use rg_core::lfs::service::{lfs_object_key, LfsRepository};
use rg_core::mirror::service::{sync_mirror, SyncOutcome};
use rg_core::mirror::transport::MirrorTransportPolicy;
use rg_core::package_registry::oci::acquire_publication_lease;
use rg_db::entities::{lfs_object, mirror, push_mirror, repository};
use rg_db::ops::{lfs_object_ops, mirror_ops, oci_ops, push_mirror_ops};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, NotSet, Set};
use sha2::{Digest, Sha256};

const OWNER: &str = "holder";
const REPO: &str = "assets";
const ENCRYPTION_KEY: &str = "a-key-for-these-tests-of-32-bytes";

/// How long the next one may have to wait for a lease nobody uses any more.
/// Far below what every lease here waits, or lasts, by itself.
const SOON: Duration = Duration::from_secs(20);

struct Fixture {
    db: DatabaseConnection,
    repo_root: PathBuf,
    repo: repository::Model,
}

async fn fixture(directory: &Path) -> Fixture {
    let db = crate::common::migrated_sqlite(&directory.join("test.db"), 4).await;
    let repo_root = directory.join("repos");
    let owner = rg_db::ops::user_ops::create_user(&db, OWNER, "holder@example.invalid", "", OWNER)
        .await
        .expect("create a user");
    let repo =
        rg_core::repo::service::create_repo(&db, owner.id, REPO, None, false, &repo_root, None)
            .await
            .expect("create a repository");
    Fixture {
        db,
        repo_root,
        repo,
    }
}

/// Remembers that the work asked to be polled again.
#[derive(Default)]
struct Woken(tokio::sync::Notify);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }
}

/// Run `work` until `begun` says so, and drop it there.
///
/// What the last poll began, a statement for one, may end while nobody looks.
/// So once the work is woken `begun` is asked again before the next poll, or the
/// work could go past the point between two looks.
async fn cut_short<W, B, F>(work: W, begun: B)
where
    W: Future,
    B: Fn() -> F,
    F: Future<Output = bool>,
{
    assert!(
        was_cut_short(work, begun).await,
        "the work ended before it could be cut short"
    );
}

/// [`cut_short`] for work that may take and give back its lease within one
/// poll. `false` when it was over first.
async fn was_cut_short<W, B, F>(work: W, begun: B) -> bool
where
    W: Future,
    B: Fn() -> F,
    F: Future<Output = bool>,
{
    let mut work = Box::pin(work);
    let woken = Arc::new(Woken::default());
    let waker = Waker::from(woken.clone());
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if work
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_ready()
            {
                return false;
            }
            let mut goes_on = false;
            while !goes_on {
                goes_on = tokio::time::timeout(Duration::from_millis(1), woken.0.notified())
                    .await
                    .is_ok();
                if begun().await {
                    return true;
                }
            }
        }
    })
    .await
    .expect("the work never got to where it is to be cut short")
}

fn oid_of(payload: &[u8]) -> String {
    hex::encode(Sha256::digest(payload))
}

fn long_ago() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() - chrono::Duration::days(30)
}

impl Fixture {
    async fn upload(&self, payload: &[u8]) -> anyhow::Result<()> {
        let oid = oid_of(payload);
        let spool = self
            .repo_root
            .join(format!("{oid}.{}.tmp", uuid::Uuid::new_v4().simple()));
        std::fs::write(&spool, payload).expect("spool the upload");
        rg_core::lfs::service::store_object_from_file(
            &self.db,
            self.repo.id,
            &LocalBlobStorage::new(&self.repo_root),
            &self.repo_root,
            &oid,
            &spool,
            payload.len() as i64,
        )
        .await
    }

    async fn object(&self, payload: &[u8]) -> Option<lfs_object::Model> {
        lfs_object_ops::find_by_repo_and_oid(&self.db, self.repo.id, &oid_of(payload))
            .await
            .expect("look the object up")
    }

    async fn is_leased(&self, payload: &[u8]) -> bool {
        self.object(payload)
            .await
            .is_some_and(|object| object.publisher_token.is_some())
    }

    /// Record `payload` as announced, or as stored, two days ago.
    async fn record(&self, payload: &[u8], uploaded: bool) -> lfs_object::Model {
        lfs_object_ops::create(
            &self.db,
            lfs_object::ActiveModel {
                id: NotSet,
                repo_id: Set(self.repo.id),
                oid: Set(oid_of(payload)),
                size: Set(payload.len() as i64),
                uploaded: Set(uploaded),
                created_at: Set(chrono::Utc::now() - chrono::Duration::days(2)),
                publisher_token: Set(None),
                publisher_since: Set(None),
                last_claimed_at: Set(None),
            },
        )
        .await
        .expect("record the object")
    }

    /// A mirror whose pass ends before it dials anybody: its credential is not
    /// one this server sealed. It still takes the lease and records how it went.
    async fn mirror(&self) -> mirror::Model {
        let now = chrono::Utc::now();
        mirror_ops::create(
            &self.db,
            mirror::ActiveModel {
                id: NotSet,
                repo_id: Set(self.repo.id),
                url: Set("https://example.com/upstream.git".to_string()),
                username: Set(Some("sync-bot".to_string())),
                password_encrypted: Set(Some("not sealed by anybody".to_string())),
                sync_interval_seconds: Set(3600),
                next_sync_at: Set(None),
                last_sync_at: Set(None),
                last_sync_error: Set(None),
                timed_out_passes: Set(0),
                status: Set(mirror::STATUS_ACTIVE.to_string()),
                created_by_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            },
        )
        .await
        .expect("create a mirror")
    }

    async fn sync(&self, mirror: &mirror::Model) -> SyncOutcome {
        sync_mirror(
            &self.db,
            mirror,
            &self.repo_root,
            MirrorTransportPolicy::default(),
            ENCRYPTION_KEY,
            &Default::default(),
            None,
        )
        .await
        .expect("run a mirror pass")
    }

    async fn push_mirror(&self) -> push_mirror::Model {
        let now = chrono::Utc::now();
        push_mirror::ActiveModel {
            id: NotSet,
            repo_id: Set(self.repo.id),
            url: Set("https://example.com/downstream.git".to_string()),
            username: Set(None),
            password_encrypted: Set(None),
            sync_on_commit: Set(true),
            sync_interval_seconds: Set(3600),
            force: Set(false),
            enabled: Set(true),
            next_sync_at: Set(None),
            pending_since: Set(None),
            pending_revision: Set(0),
            last_sync_at: Set(None),
            last_success_at: Set(None),
            last_sync_error: Set(None),
            timed_out_passes: Set(0),
            lease_token: Set(None),
            lease_acquired_at: Set(None),
            created_by_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&self.db)
        .await
        .expect("create a push mirror")
    }
}

#[tokio::test]
async fn an_upload_cut_short_leaves_its_object_to_the_next_one() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let payload = b"an object whose first upload hangs up";

    cut_short(fixture.upload(payload), || fixture.is_leased(payload)).await;

    tokio::time::timeout(SOON, fixture.upload(payload))
        .await
        .expect("the next upload waits for the lease of the one that was cut short")
        .expect("the next upload is refused");
    let object = fixture.object(payload).await.expect("the object's row");
    assert!(object.uploaded);
    assert_eq!(object.publisher_token, None);
}

#[tokio::test]
async fn a_clean_up_cut_short_leaves_its_objects_to_the_next_upload() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let storage = LocalBlobStorage::new(&fixture.repo_root);
    let payload = b"an unused object";
    let oid = oid_of(payload);
    storage
        .put(&lfs_object_key(OWNER, REPO, &oid, false).unwrap(), payload)
        .await
        .expect("store the bytes");
    fixture.record(payload, true).await;

    let repo_path = fixture.repo_root.join(format!("{OWNER}/{REPO}.git"));
    cut_short(
        rg_core::lfs::gc::prune(
            &fixture.db,
            &storage,
            &fixture.repo_root,
            LfsRepository {
                id: fixture.repo.id,
                owner: OWNER,
                name: REPO,
            },
            &repo_path,
            std::slice::from_ref(&oid),
            chrono::Utc::now(),
        ),
        || fixture.is_leased(payload),
    )
    .await;

    tokio::time::timeout(SOON, fixture.upload(payload))
        .await
        .expect("an upload waits for the lease of a clean-up that was cut short")
        .expect("the upload is refused");
}

#[tokio::test]
async fn a_mirror_pass_cut_short_leaves_the_mirror_to_the_next_one() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let mirror = fixture.mirror().await;

    let mut attempts = 0..50;
    while !was_cut_short(fixture.sync(&mirror), || async {
        mirror_ops::sync_lease_in_flight(&fixture.db, fixture.repo.id, long_ago())
            .await
            .expect("read the lease")
            .is_some()
    })
    .await
    {
        attempts
            .next()
            .expect("every pass ended before it could be cut short");
    }

    tokio::time::timeout(SOON, async {
        while fixture.sync(&mirror).await == SyncOutcome::AlreadySyncing {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the mirror still counts as syncing after its pass was cut short");
}

#[tokio::test]
async fn a_registry_publication_cut_short_leaves_its_key_to_the_next_one() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let key = "oci/holder/assets/blobs/sha256/feed";

    drop(acquire_publication_lease(&fixture.db, key).await.unwrap());

    let lease = tokio::time::timeout(SOON, acquire_publication_lease(&fixture.db, key))
        .await
        .expect("the next push waits for the lease of the one that was cut short")
        .expect("the next push is refused");
    assert!(lease.exclusive());
}

/// `Duration::ZERO` is what a server says that has its database to itself: every
/// lease it finds there is of a process that is gone.
#[tokio::test]
async fn the_leases_of_a_run_end_when_the_next_one_starts() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let object_id = fixture.record(b"announced", false).await.id;
    fixture.mirror().await;
    let push_mirror_id = fixture.push_mirror().await.id;
    let key = "oci/holder/assets/blobs/sha256/beef";

    let bids = |token: &'static str| {
        let (db, repo_id) = (&fixture.db, fixture.repo.id);
        async move {
            [
                lfs_object_ops::bid_for_publication_lease(db, object_id, token, long_ago())
                    .await
                    .unwrap()
                    == lfs_object_ops::PublicationLeaseBid::Granted,
                mirror_ops::bid_for_sync_lease(db, repo_id, token, long_ago())
                    .await
                    .unwrap()
                    == mirror_ops::SyncLeaseBid::Granted,
                push_mirror_ops::acquire_lease(db, push_mirror_id, token)
                    .await
                    .unwrap(),
                oci_ops::bid_for_publication_lease(db, key, token, long_ago())
                    .await
                    .unwrap()
                    == oci_ops::PublicationLeaseBid::Granted,
            ]
        }
    };
    assert_eq!(bids("previous-run").await, [true; 4]);
    assert_eq!(bids("neighbour").await, [false; 4]);

    rg_core::deletion_recovery::recover_interrupted_storage_at(
        &fixture.db,
        &fixture.repo_root,
        Duration::ZERO,
    )
    .await;

    assert_eq!(
        bids("this-run").await,
        [true; 4],
        "an LFS object, a mirror, a push mirror or a registry key is still held by a run that is \
         over"
    );
}

/// The lock file of a server, and what its tokens begin with. Written out: a
/// server has to understand the files and rows of the version before it.
fn server(repo_root: &Path, number: i64) -> (std::fs::File, String) {
    let locks = repo_root.join(".locks");
    std::fs::create_dir_all(&locks).unwrap();
    let file = std::fs::File::create(locks.join(format!("server-{number:016x}.lock"))).unwrap();
    (file, format!("srv-{number:016x}-"))
}

/// Two servers on one database, one killed in the middle of its work and one
/// that is merely slow. Neither age nor the lease tells them apart.
#[tokio::test]
async fn the_leases_of_a_dead_server_end_and_those_of_a_live_neighbour_do_not() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    let (db, repo_root) = (&fixture.db, fixture.repo_root.as_path());
    let (dead_file, dead) = server(repo_root, 0x2b);
    drop(dead_file);
    let (neighbour_file, neighbour) = server(repo_root, 0x2a);
    // Held through a descriptor of its own, as another process holds it.
    neighbour_file.try_lock().expect("the neighbour's lock");

    let bid = |key: &'static str, token: String| async move {
        oci_ops::bid_for_publication_lease(db, key, &token, long_ago())
            .await
            .unwrap()
            == oci_ops::PublicationLeaseBid::Granted
    };
    assert!(bid("of-the-dead", format!("{dead}1")).await);
    assert!(bid("of-the-neighbour", format!("{neighbour}1")).await);
    assert!(bid("of-an-older-version", "1".to_string()).await);
    fixture.mirror().await;
    mirror_ops::bid_for_sync_lease(db, fixture.repo.id, &format!("{neighbour}2"), long_ago())
        .await
        .unwrap();

    let an_hour = Duration::from_secs(60 * 60);
    let started =
        rg_core::deletion_recovery::recover_interrupted_storage_at(db, repo_root, an_hour).await;
    assert_eq!((started.released_leases, started.failed), (1, 0));
    assert!(bid("of-the-dead", "next".to_string()).await);
    assert!(!bid("of-the-neighbour", "next".to_string()).await);
    assert!(!bid("of-an-older-version", "next".to_string()).await);
    let files = || {
        let mut names: Vec<_> = std::fs::read_dir(repo_root.join(".locks"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("server-"))
            .collect();
        names.sort();
        names
    };
    assert_eq!(files(), ["server-000000000000002a.lock"]);

    // The neighbour dies too, and the servers that go on see it by themselves.
    let mut watch = rg_core::deletion_recovery::RecoveryWatch::default();
    assert_eq!(watch.pass(db, repo_root).await.released_leases, 0);
    drop(neighbour_file);
    assert_eq!(watch.pass(db, repo_root).await.released_leases, 2);
    assert!(bid("of-the-neighbour", "next".to_string()).await);
    assert_eq!(files(), Vec::<String>::new());
}

/// Everything a server leases once it has said that it runs carries its number,
/// and no recovery takes it away while it does.
#[tokio::test]
async fn a_running_server_keeps_what_it_leases() {
    let directory = tempfile::tempdir().unwrap();
    let fixture = fixture(directory.path()).await;
    rg_core::lease::announce_server(&fixture.repo_root).await;
    let key = "oci/holder/assets/blobs/sha256/cafe";

    let lease = acquire_publication_lease(&fixture.db, key).await.unwrap();
    let report = rg_core::deletion_recovery::RecoveryWatch::default()
        .pass(&fixture.db, &fixture.repo_root)
        .await;

    assert_eq!(report.released_leases, 0);
    let row = rg_db::entities::oci_publication_lease::Entity::find()
        .one(&fixture.db)
        .await
        .unwrap()
        .expect("the lease is still there");
    assert!(row.token.starts_with("srv-"), "{}", row.token);
    drop(lease);
}
