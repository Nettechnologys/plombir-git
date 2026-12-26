//! Package files a rename lost are found again by the next start.
//!
//! A repository named with a leading dot has it percent-encoded in every
//! storage key. The rename used to write the plain name into the file rows, so
//! the bytes moved to one key and the row named another: `404` or `500` for
//! every package of the repository, with all of them still in storage (F66).

use rg_core::blob_storage::{BlobKey, BlobStorage as _};

use crate::interrupted_operation_start::{instance_with_repository, start_once};

/// The rest of a package file's key, below its repository.
const FILE: &str = "generic/widget/1.0.0/objects/0123456789abcdef0123456789abcdef/widget.bin";

/// The key a start leaves in the row of a file of `alice/<name>` that recorded
/// `recorded`, with its bytes where the repository's own keys are.
async fn recorded_after_a_start(name: &str, recorded: &str, bytes_are_there: bool) -> String {
    let dir = tempfile::tempdir().expect("temporary instance directory");
    let database_url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("plombir-git.db").display()
    );
    let (db, repo_id) = instance_with_repository(&database_url, name).await;
    let owner = rg_db::ops::user_ops::find_by_username(&db, "alice")
        .await
        .unwrap()
        .expect("the owner");
    let registry = rg_db::ops::package_registry_ops::find_or_create(&db, repo_id, "generic")
        .await
        .expect("create the registry");
    let package = rg_db::ops::package_ops::find_or_create(
        &db,
        registry.id,
        owner.id,
        "widget",
        None,
        None,
        None,
    )
    .await
    .expect("create the package");
    let version = rg_db::ops::package_version_ops::create(
        &db,
        package.id,
        "1.0.0",
        None,
        None,
        None,
        5,
        None,
        Some(owner.id),
    )
    .await
    .expect("create the version");
    let file = rg_db::ops::package_file_ops::create(
        &db,
        version.id,
        "widget.bin",
        5,
        Default::default(),
        recorded,
    )
    .await
    .expect("create the file row");
    db.close().await.expect("close the database");
    if bytes_are_there {
        let mut segments = vec!["packages", "alice", name];
        segments.extend(FILE.split('/'));
        rg_core::blob_storage::instance_blob_storage(&dir.path().join("repos"))
            .put(&BlobKey::from_segments(segments).unwrap(), b"bytes")
            .await
            .expect("store the bytes where the rename put them");
    }

    start_once(dir.path(), &database_url);

    let db = rg_db::connect_with_pool(
        &database_url,
        rg_db::TEST_CONNECT_TIMEOUT_SECS,
        rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
        rg_db::DEFAULT_MAX_CONNECTIONS,
    )
    .await
    .expect("open the database again");
    rg_db::ops::package_file_ops::list_by_version(&db, file.version_id)
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.id == file.id)
        .expect("the file row")
        .storage_path
}

/// `.dotfiles` became `dotfiles`: the row kept the encoded name it had.
#[tokio::test]
async fn a_row_left_at_the_old_encoded_name_is_pointed_at_its_bytes() {
    assert_eq!(
        recorded_after_a_start(
            "dotfiles",
            &format!("packages/alice/%2Edotfiles/{FILE}"),
            true
        )
        .await,
        format!("packages/alice/dotfiles/{FILE}")
    );
}

/// `gamma` became `.github`: the row got a name that is no key at all.
#[tokio::test]
async fn a_row_with_the_plain_name_is_pointed_at_its_bytes() {
    assert_eq!(
        recorded_after_a_start(".github", &format!("packages/alice/.github/{FILE}"), true).await,
        format!("packages/alice/%2Egithub/{FILE}")
    );
}

/// Without the bytes there is nothing to point the row at, and what it says is
/// the only trace of where they were.
#[tokio::test]
async fn a_row_whose_bytes_are_nowhere_keeps_what_it_recorded() {
    let recorded = format!("packages/alice/%2Edotfiles/{FILE}");
    assert_eq!(
        recorded_after_a_start("dotfiles", &recorded, false).await,
        recorded
    );
}
