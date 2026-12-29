//! card_aeeb6fc892f2: "Download ZIP / tar.gz" carries LFS files as the files
//! they stand for.
//!
//! `git archive` writes blobs as committed, and an LFS file is committed as a
//! pointer — so an archive of a repository with images or models in LFS handed
//! over three-line text stubs. These tests drive the real endpoint over a real
//! repository: objects uploaded the way `git lfs push` uploads them, pointers
//! committed by stock git, the archive read back by stock readers.

use std::io::Read as _;

use futures::StreamExt as _;
use sha2::{Digest, Sha256};

use crate::common::{
    register_full, spawn_test_app_with_db_and_repo_root, spawn_test_app_with_state,
};

#[allow(dead_code)]
mod repeated_tree {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/support/repeated_tree.rs"
    ));
}

const OWNER: &str = "lfs_archiver";

fn git(args: &[&str], cwd: Option<&std::path::Path>) -> String {
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway")
        .run(args, cwd)
        .expect("run git");
    output.ensure_success().expect("git command succeeds");
    output.stdout_str().trim().to_string()
}

fn pointer(payload: &[u8]) -> String {
    format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
        hex::encode(Sha256::digest(payload)),
        payload.len()
    )
}

fn noise(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x & 0xff) as u8
        })
        .collect()
}

async fn create_repo(base: &str, token: &str, name: &str) {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(token)
        .json(&serde_json::json!({ "name": name, "is_private": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
}

/// Store an object the way `git lfs push` does: the batch, then the `PUT`.
async fn upload_object(base: &str, token: &str, repo: &str, payload: &[u8]) {
    let client = reqwest::Client::new();
    let batch = client
        .post(format!(
            "{base}/api/v1/repos/{OWNER}/{repo}/lfs/objects/batch"
        ))
        .bearer_auth(token)
        .json(&serde_json::json!({
            "operation": "upload",
            "objects": [{"oid": hex::encode(Sha256::digest(payload)), "size": payload.len()}],
            "transfers": ["basic"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(batch.status(), 200, "LFS upload batch failed");
    let batch = batch.json::<serde_json::Value>().await.unwrap();
    let href = batch["objects"][0]["actions"]["upload"]["href"]
        .as_str()
        .expect("upload href")
        .to_string();
    let stored = client
        .put(href)
        .body(payload.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(stored.status(), 200, "LFS object upload failed");
}

/// Commit `files` as `main` of the bare repository, through a scratch clone.
fn commit_files(bare: &std::path::Path, files: &[(&str, Vec<u8>)]) -> String {
    commit_with_a_link(bare, files, None)
}

/// The same, with a symbolic link: its name, and where it leads.
fn commit_with_a_link(
    bare: &std::path::Path,
    files: &[(&str, Vec<u8>)],
    link: Option<(&str, &[u8])>,
) -> String {
    let work = tempfile::tempdir().unwrap();
    let path = work.path();
    git(&["init", "-q", "--initial-branch=main"], Some(path));
    git(&["config", "user.name", "Archiver"], Some(path));
    git(
        &["config", "user.email", "archiver@example.com"],
        Some(path),
    );
    for (name, data) in files {
        let file = path.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, data).unwrap();
    }
    git(&["add", "."], Some(path));
    if let Some((name, target)) = link {
        // No system would make one of any length, and git takes it.
        let blob = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(blob.path(), target).unwrap();
        let blob = blob.path().to_string_lossy();
        let blob = git(&["hash-object", "-w", "--no-filters", &blob], Some(path));
        let entry = format!("120000,{blob},{name}");
        git(
            &["update-index", "--add", "--cacheinfo", &entry],
            Some(path),
        );
    }
    git(&["commit", "-q", "-m", "assets"], Some(path));
    let bare = bare.to_string_lossy();
    git(&["push", "-q", "-f", &bare, "main"], Some(path));
    git(
        &[
            "--git-dir",
            &bare,
            "symbolic-ref",
            "HEAD",
            "refs/heads/main",
        ],
        None,
    );
    git(&["rev-parse", "HEAD"], Some(path))
}

async fn download(base: &str, repo: &str, archive: &str) -> Vec<u8> {
    let response = reqwest::get(format!(
        "{base}/api/v1/repos/{OWNER}/{repo}/archive/{archive}"
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), 200, "{archive}");
    response.bytes().await.unwrap().to_vec()
}

/// An object is stored under the name of its repository, and moves with it. An archive
/// that has begun finds the rest of them where they are by then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archive_finds_its_lfs_objects_when_the_repository_is_renamed() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (token, _) = register_full(&base, OWNER, &format!("{OWNER}@example.com")).await;
    create_repo(&base, &token, "assets").await;
    let model = noise(300_000, 7);
    upload_object(&base, &token, "assets", &model).await;
    // More than fits on the way to a client that does not read.
    let mut files: Vec<(String, Vec<u8>)> = (0..60)
        .map(|i| (format!("file-{i:02}"), noise(1 << 20, i + 100)))
        .collect();
    files.push(("model.bin".to_string(), pointer(&model).into_bytes()));
    files.push((".gitattributes".to_string(), b"*.bin filter=lfs\n".to_vec()));
    let files: Vec<_> = files
        .iter()
        .map(|(name, data)| (name.as_str(), data.clone()))
        .collect();
    commit_files(&repo_root.join(format!("{OWNER}/assets.git")), &files);

    let url = format!("{base}/api/v1/repos/{OWNER}/assets/archive/main.tar.gz");
    let mut answer = reqwest::get(url).await.unwrap();
    assert_eq!(answer.status(), 200);
    let mut got = answer.chunk().await.unwrap().expect("a beginning").to_vec();
    let renamed = reqwest::Client::new()
        .patch(format!("{base}/api/v1/repos/{OWNER}/assets"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "name": "renamed" }))
        .send()
        .await
        .unwrap();
    let status = renamed.status();
    assert!(
        status.is_success(),
        "{status}: {}",
        renamed.text().await.unwrap()
    );
    while let Some(part) = answer.chunk().await.expect("the archive goes on") {
        got.extend_from_slice(&part);
    }

    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(got.as_slice()));
    let mut found = None;
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        if entry.path().unwrap().ends_with("model.bin") {
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            found = Some(data);
        }
    }
    let found = found.expect("the model is in the archive");
    assert!(
        found == model,
        "{}",
        String::from_utf8_lossy(&found[..found.len().min(200)])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archive_carries_lfs_objects_and_names_the_ones_it_cannot() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (token, _) = register_full(&base, OWNER, &format!("{OWNER}@example.com")).await;
    create_repo(&base, &token, "assets").await;

    let model = noise(300_000, 7);
    let absent = noise(5_000, 11);
    upload_object(&base, &token, "assets", &model).await;
    let commit = commit_files(
        &repo_root.join(format!("{OWNER}/assets.git")),
        &[
            (
                ".gitattributes",
                b"*.bin filter=lfs diff=lfs merge=lfs -text\n".to_vec(),
            ),
            ("README.md", b"assets\n".to_vec()),
            ("models/model.bin", pointer(&model).into_bytes()),
            ("models/absent.bin", pointer(&absent).into_bytes()),
        ],
    );

    let zip = download(&base, "assets", "main.zip").await;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(zip)).expect("a readable zip");
    assert_eq!(zip.comment(), commit.as_bytes(), "the zip names its commit");
    let mut entry = |name: &str| {
        let mut data = Vec::new();
        zip.by_name(name)
            .unwrap_or_else(|_| panic!("{name} is in the zip"))
            .read_to_end(&mut data)
            .unwrap();
        data
    };
    assert_eq!(
        entry("models/model.bin"),
        model,
        "the zip holds the object, not its pointer"
    );
    assert_eq!(entry("README.md"), b"assets\n");
    assert_eq!(entry("models/absent.bin"), pointer(&absent).into_bytes());
    let note = String::from_utf8(entry("LFS-OBJECTS-MISSING.txt")).unwrap();
    assert!(note.contains("models/absent.bin"), "{note}");
    assert!(!note.contains("models/model.bin"), "{note}");

    let tar_gz = download(&base, "assets", "main.tar.gz").await;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tar_gz.as_slice()));
    let mut found = std::collections::HashMap::new();
    let mut commit_recorded = false;
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        if entry.header().entry_type().is_pax_global_extensions() {
            commit_recorded |= String::from_utf8_lossy(&data).contains(&commit);
            continue;
        }
        found.insert(entry.path().unwrap().to_string_lossy().into_owned(), data);
    }
    assert!(
        commit_recorded,
        "git get-tar-commit-id must still find the commit"
    );
    assert_eq!(found["models/model.bin"], model);
    assert_eq!(found["models/absent.bin"], pointer(&absent).into_bytes());
    assert!(found.contains_key("LFS-OBJECTS-MISSING.txt"));
}

/// A repository that stores no LFS object keeps git's own encoder: the bytes
/// are exactly `git archive`'s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repository_without_lfs_objects_gets_git_archive_byte_for_byte() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (token, _) = register_full(&base, OWNER, &format!("{OWNER}@example.com")).await;
    create_repo(&base, &token, "plain").await;
    let bare = repo_root.join(format!("{OWNER}/plain.git"));
    commit_files(
        &bare,
        &[
            ("README.md", b"plain\n".to_vec()),
            ("data/blob.bin", noise(70_000, 3)),
        ],
    );

    let served = download(&base, "plain", "main.zip").await;
    let output = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(&["archive", "--format=zip", "main"], Some(&bare))
        .unwrap();
    assert!(output.success());
    assert_eq!(
        served, output.stdout,
        "the archive of a repository without LFS changed"
    );
}

fn peak_resident_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status
        .lines()
        .find(|line| line.starts_with("VmHWM:"))?
        .strip_prefix("VmHWM:")?;
    let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
    Some(kib * 1024)
}

/// The object is streamed into the archive, not held: the server's peak
/// resident memory does not grow by anything like the object's size.
#[cfg_attr(not(target_os = "linux"), ignore = "reads /proc/self/status")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archive_of_a_large_lfs_object_does_not_grow_the_process_by_its_size() {
    const SIZE: usize = 24 * 1024 * 1024;

    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (token, _) = register_full(&base, OWNER, &format!("{OWNER}@example.com")).await;
    create_repo(&base, &token, "large").await;
    let model = noise(SIZE, 5);
    upload_object(&base, &token, "large", &model).await;
    let digest = Sha256::digest(&model);
    let committed_pointer = pointer(&model);
    drop(model);
    commit_files(
        &repo_root.join(format!("{OWNER}/large.git")),
        &[("model.bin", committed_pointer.into_bytes())],
    );

    // The upload above set the high-water mark at about the object's size;
    // left there, an archive that buffered the object would not raise it and
    // the assertion would hold for the wrong reason. `5` resets it.
    std::fs::write("/proc/self/clear_refs", "5").expect("reset the peak resident set");
    let before = peak_resident_bytes().expect("no /proc/self/status to measure against");
    let response = reqwest::get(format!(
        "{base}/api/v1/repos/{OWNER}/large/archive/main.tar.gz"
    ))
    .await
    .unwrap();
    assert_eq!(response.status(), 200);
    // Decode as it arrives, without keeping it: a client that collected the
    // body would be measuring itself.
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
    let reader = std::thread::spawn(move || {
        struct Chunks(std::sync::mpsc::Receiver<Vec<u8>>, std::io::Cursor<Vec<u8>>);
        impl std::io::Read for Chunks {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                loop {
                    let read = self.1.read(buf)?;
                    if read > 0 {
                        return Ok(read);
                    }
                    match self.0.recv() {
                        Ok(chunk) => self.1 = std::io::Cursor::new(chunk),
                        Err(_) => return Ok(0),
                    }
                }
            }
        }
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(Chunks(
            rx,
            std::io::Cursor::new(Vec::new()),
        )));
        let mut entry = archive
            .entries()
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.path().unwrap().to_string_lossy() == "model.bin")
            .expect("model.bin is in the archive");
        let mut hasher = Sha256::new();
        std::io::copy(&mut entry, &mut hasher).unwrap();
        hasher.finalize()
    });
    let mut body = response.bytes_stream();
    while let Some(chunk) = body.next().await {
        if tx.send(chunk.unwrap().to_vec()).is_err() {
            break;
        }
    }
    drop(tx);
    assert_eq!(
        reader.join().unwrap(),
        digest,
        "the archive holds the object"
    );

    let after = peak_resident_bytes().expect("no /proc/self/status to measure against");
    let grew = after.saturating_sub(before);
    assert!(
        grew < (SIZE / 2) as u64,
        "archiving a {SIZE}-byte LFS object raised the peak resident set by {grew} bytes"
    );
}

/// card_a4db13fd644c: a few objects are a million files, and a zip has a list
/// of them all at its end. That is said before the archive begins, not by an
/// archive that breaks off.
#[tokio::test]
async fn a_tree_of_too_many_files_is_refused_before_the_archive_begins() {
    use gix::objs::tree::EntryKind;

    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (token, _) = register_full(&base, OWNER, &format!("{OWNER}@example.com")).await;
    create_repo(&base, &token, "million").await;
    let bare = repo_root.join(format!("{OWNER}/million.git"));
    let first = commit_files(&bare, &[("readme.txt", b"hello".to_vec())]);
    let repo = gix::open(&bare).unwrap();
    let blob = repo.write_blob("x").unwrap().detach();
    let files = repeated_tree::tree_of(&repo, EntryKind::Blob, blob, 1_000);
    let million = repeated_tree::tree_of(&repo, EntryKind::Tree, files, 1_000);
    let first = gix::ObjectId::from_hex(first.as_bytes()).unwrap();
    let commit = repeated_tree::commit_with(&repo, first, million, false);
    git(&["update-ref", "refs/heads/main", &commit], Some(&bare));

    for with_lfs in [false, true] {
        if with_lfs {
            upload_object(&base, &token, "million", b"an object").await;
        }
        for archive in ["main.zip", "main.tar.gz"] {
            let url = format!("{base}/api/v1/repos/{OWNER}/million/archive/{archive}");
            let response = reqwest::get(url).await.unwrap();
            assert_eq!(response.status(), 413, "{archive}, LFS: {with_lfs}");
            let said = response.text().await.unwrap();
            assert!(said.contains("too many files"), "{said}");
        }
    }
    // What came before is an archive as ever.
    assert!(!download(&base, "million", &format!("{first}.zip"))
        .await
        .is_empty());
}

/// An archive that breaks off while the client is still busy with what came
/// before breaks the connection. A proper end would make a file of it that looks
/// whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_client_is_told_that_an_archive_broke_off() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let (base, _db, state) = spawn_test_app_with_state().await;
    let (token, _) = register_full(&base, OWNER, &format!("{OWNER}@example.com")).await;
    create_repo(&base, &token, "broken").await;
    let model = noise(3 * 1024 * 1024, 5);
    upload_object(&base, &token, "broken", &model).await;
    commit_with_a_link(
        &state.repo_root.join(format!("{OWNER}/broken.git")),
        &[("model.bin", pointer(&model).into_bytes())],
        Some(("z-link", &vec![b'a'; 2 * 1024 * 1024])),
    );

    // The system takes in megabytes for a client on the same machine, and the
    // server would never wait for it. This one holds little, as on a network.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_send_buffer_size(32 * 1024).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(16).unwrap();
    let address = listener.local_addr().unwrap();
    let app = rg_http::create_router_for_test(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let slowly = |archive: &'static str| async move {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(32 * 1024).unwrap();
        let mut stream = socket.connect(address).await.unwrap();
        let asked = format!(
            "GET /api/v1/repos/{OWNER}/broken/archive/{archive} HTTP/1.1\r\nHost: test\r\n\
             Connection: close\r\n\r\n"
        );
        stream.write_all(asked.as_bytes()).await.unwrap();
        // All that waits for a client fills up.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let mut answer = Vec::new();
        let mut piece = vec![0; 32 * 1024];
        // Closed or reset, the connection is over.
        while let Ok(read @ 1..) = stream.read(&mut piece).await {
            answer.extend_from_slice(&piece[..read]);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(answer.starts_with(b"HTTP/1.1 200"), "{archive}");
        assert!(
            answer.len() > 2 * 1024 * 1024,
            "{archive}: {}",
            answer.len()
        );
        (archive, answer.ends_with(b"\r\n0\r\n\r\n"))
    };
    let ended = tokio::join!(slowly("main.tar.gz"), slowly("main.zip"));
    assert_eq!(
        ended,
        (("main.tar.gz", false), ("main.zip", false)),
        "a proper end of what is not the whole archive"
    );
}
