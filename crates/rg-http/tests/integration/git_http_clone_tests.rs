//! Live HTTP smart-transport clone coverage.
//!
//! Guards the upload-pack **response** path, which streams the finished pack to
//! the client through a bounded, idle-guarded channel (`git_response_body_with_idle`)
//! instead of a single in-memory frame (the download-side slow-drip defense,
//! `card_751408c41e0c`). A real `git clone` against a live `axum::serve` proves
//! the streamed, chunked response is a byte-valid pack a stock git client
//! accepts — i.e. no clone regression from the streaming change.

use std::path::Path;

use crate::common::{build_test_app_state, setup_test_db, wait_for_listener};

/// Run git through the sanctioned gateway (the `test_no_raw_git_command_in_crates`
/// regression guard forbids raw git process construction). Returns trimmed stdout.
/// A `cwd` is passed as the gateway's repo path (`-C <cwd>`).
fn git(args: &[&str], cwd: Option<&Path>) -> String {
    let gateway = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway must initialize");
    let output = gateway.run(args, cwd).expect("git invocation failed");
    assert!(
        output.success(),
        "git {args:?} failed: {}",
        output.stderr_str().trim()
    );
    output.stdout_str().trim().to_string()
}

/// A public repo with a multi-frame-sized pack clones cleanly over HTTP: the
/// streamed upload-pack response reconstructs to the exact committed content.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_repo_clones_over_live_http() {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();

    let user = rg_db::ops::user_ops::create_user(
        &db,
        "http-owner",
        "http-owner@example.com",
        "",
        "HTTP Owner",
    )
    .await
    .unwrap();
    // Public (is_private = false) so an anonymous clone is authorized.
    rg_core::repo::service::create_repo(&db, user.id, "clone-repo", None, false, &repo_root, None)
        .await
        .unwrap();
    let bare_path = repo_root.join("http-owner/clone-repo.git");

    // ── Seed the bare repo with a commit whose pack spans several 64 KiB
    //    stream frames. Incompressible bytes keep the pack from shrinking so the
    //    response genuinely exercises multi-chunk streaming + backpressure. ──
    let worktree = tempfile::tempdir().unwrap();
    git(&["init", "--initial-branch=main"], Some(worktree.path()));
    git(
        &["config", "user.name", "HTTP Integration"],
        Some(worktree.path()),
    );
    git(
        &["config", "user.email", "http-integration@example.com"],
        Some(worktree.path()),
    );
    // ~1 MiB of pseudo-random, poorly-compressible content.
    let mut blob = Vec::with_capacity(1024 * 1024);
    let mut x: u32 = 0x9e3779b9;
    for _ in 0..(1024 * 1024) {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        blob.push((x & 0xff) as u8);
    }
    std::fs::write(worktree.path().join("big.bin"), &blob).unwrap();
    std::fs::write(worktree.path().join("README.md"), "cloned over HTTP\n").unwrap();
    git(&["add", "."], Some(worktree.path()));
    git(&["commit", "-m", "seed content"], Some(worktree.path()));
    // Push into the bare repo directly (filesystem), then point HEAD at main.
    let bare_str = bare_path.to_string_lossy().to_string();
    git(&["push", &bare_str, "main"], Some(worktree.path()));
    git(
        &[
            "--git-dir",
            &bare_str,
            "symbolic-ref",
            "HEAD",
            "refs/heads/main",
        ],
        None,
    );
    let expected_sha = git(&["rev-parse", "HEAD"], Some(worktree.path()));

    // ── Spawn the live HTTP app. ──
    let state = build_test_app_state(db.clone(), repo_root.clone());
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        let _dir = dir;
        axum::serve(listener, app).await.unwrap();
    });
    wait_for_listener(&addr).await;

    // ── Clone anonymously over HTTP — exercises the streamed upload-pack body. ──
    let dest = tempfile::tempdir().unwrap();
    let clone_path = dest.path().join("clone");
    let url = format!("http://{addr}/http-owner/clone-repo.git");
    git(&["clone", &url, &clone_path.to_string_lossy()], None);

    // The streamed pack must reconstruct the exact committed content + tip.
    let cloned_blob = std::fs::read(clone_path.join("big.bin")).expect("big.bin must be cloned");
    assert_eq!(cloned_blob, blob, "cloned blob must match byte-for-byte");
    let cloned_sha = git(&["rev-parse", "HEAD"], Some(clone_path.as_path()));
    assert_eq!(
        cloned_sha, expected_sha,
        "cloned HEAD must match origin tip"
    );

    server.abort();
}

/// The `.pack` files under a clone's object store.
fn packs_in(clone: &Path) -> std::collections::BTreeSet<std::path::PathBuf> {
    std::fs::read_dir(clone.join(".git/objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "pack"))
        .collect()
}

fn pack_object_count(pack: &Path) -> u32 {
    let bytes = std::fs::read(pack).unwrap();
    assert_eq!(&bytes[..4], b"PACK");
    u32::from_be_bytes(bytes[8..12].try_into().unwrap())
}

/// card_ad83ad72d14a: a protocol v0/v1 fetch — libgit2, JGit, go-git, any git
/// older than 2.26 — used to get `pack-objects --all` on every request: the
/// whole repository, the objects of hidden refs included, and a pack in answer
/// to a negotiation round that expected acknowledgments. A stock git client
/// pinned to v0 now clones without the hidden ref's objects, and an
/// incremental fetch from a clone with commits of its own — more than one
/// stateless round of haves — receives only what it lacks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_protocol_v0_fetch_gets_what_it_lacks_and_never_a_hidden_ref() {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let user = rg_db::ops::user_ops::create_user(&db, "v0-owner", "v0-owner@example.com", "", "V0")
        .await
        .unwrap();
    rg_core::repo::service::create_repo(&db, user.id, "v0-repo", None, false, &repo_root, None)
        .await
        .unwrap();
    let bare = repo_root.join("v0-owner/v0-repo.git");
    let bare_str = bare.to_string_lossy().to_string();

    let scratch = tempfile::tempdir().unwrap();
    let seed = scratch.path().join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git(&["init", "-q", "--initial-branch=main"], Some(&seed));
    git(&["config", "user.name", "V0 Seed"], Some(&seed));
    git(
        &["config", "user.email", "v0-seed@example.com"],
        Some(&seed),
    );
    let commit = |work: &Path, name: &str| {
        std::fs::write(work.join(name), format!("{name}\n")).unwrap();
        git(&["add", name], Some(work));
        git(&["commit", "-q", "-m", name], Some(work));
        git(&["rev-parse", "HEAD"], Some(work))
    };
    for index in 0..20 {
        commit(&seed, &format!("history-{index}.txt"));
    }
    git(&["push", "-q", &bare_str, "main"], Some(&seed));
    git(
        &[
            "--git-dir",
            &bare_str,
            "symbolic-ref",
            "HEAD",
            "refs/heads/main",
        ],
        None,
    );
    // A commit only a server-private ref holds.
    git(&["checkout", "-q", "-b", "secret"], Some(&seed));
    let secret = commit(&seed, "secret.txt");
    git(
        &["push", "-q", &bare_str, "secret:refs/forks/x"],
        Some(&seed),
    );
    git(&["checkout", "-q", "main"], Some(&seed));

    let state = build_test_app_state(db.clone(), repo_root.clone());
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    wait_for_listener(&addr).await;

    let url = format!("http://{addr}/v0-owner/v0-repo.git");
    let clone = scratch.path().join("clone");
    let (clone_for_git, url_for_git) = (clone.clone(), url.clone());
    tokio::task::spawn_blocking(move || {
        git(
            &[
                "-c",
                "protocol.version=0",
                "clone",
                "-q",
                &url_for_git,
                &clone_for_git.to_string_lossy(),
            ],
            None,
        );
    })
    .await
    .unwrap();
    let probe = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(&["cat-file", "-e", &secret], Some(&clone))
        .unwrap();
    assert!(
        !probe.success(),
        "a v0 clone received the commit only refs/forks/x holds"
    );

    // Commits of the clone's own, so its haves start with objects the server
    // has never seen and take more than one stateless round.
    git(&["config", "user.name", "V0 Client"], Some(&clone));
    git(
        &["config", "user.email", "v0-client@example.com"],
        Some(&clone),
    );
    for index in 0..40 {
        commit(&clone, &format!("local-{index}.txt"));
    }
    let before = git(&["rev-parse", "main"], Some(&seed));
    let upstream = commit(&seed, "upstream.txt");
    git(&["push", "-q", &bare_str, "main"], Some(&seed));

    let packs_before = packs_in(&clone);
    let clone_for_git = clone.clone();
    tokio::task::spawn_blocking(move || {
        git(
            &[
                "-c",
                "protocol.version=0",
                "-c",
                "fetch.unpackLimit=1",
                "fetch",
                "-q",
                "origin",
            ],
            Some(&clone_for_git),
        );
    })
    .await
    .unwrap();
    assert_eq!(git(&["rev-parse", "origin/main"], Some(&clone)), upstream);
    let new_packs: Vec<_> = packs_in(&clone)
        .difference(&packs_before)
        .cloned()
        .collect();
    let [pack] = new_packs.as_slice() else {
        panic!("one fetched pack expected, got {new_packs:?}");
    };
    let lacking = git(
        &["rev-list", "--objects", &upstream, "--not", &before],
        Some(&bare),
    )
    .lines()
    .count() as u32;
    let whole = git(&["rev-list", "--objects", "--all"], Some(&bare))
        .lines()
        .count() as u32;
    // A thin pack is completed on arrival: `index-pack --fix-thin` appends
    // the delta bases it needed from the clone, so the kept pack may carry a
    // few more objects than were sent — never the repository.
    let count = pack_object_count(pack);
    assert!(
        (lacking..=2 * lacking).contains(&count) && count < whole / 4,
        "the incremental v0 fetch kept {count} objects; it lacked {lacking}, the repository holds {whole}"
    );

    server.abort();
    drop(dir);
}

/// card_28f9a52fcd9a: a client that speaks only protocol v0/v1 — git before
/// 2.26, libgit2, JGit, go-git — clones with `--depth`, deepens, fetches into
/// the shallow clone and unshallows it. The v0 advertisement carried no
/// `shallow` capability and the `shallow` / `deepen` lines were skipped, so
/// stock `fetch-pack` refused all of it with `Server does not support shallow
/// clients`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_protocol_v0_client_clones_shallow_deepens_and_unshallows() {
    let (db, dir) = setup_test_db().await;
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let user = rg_db::ops::user_ops::create_user(&db, "v0-shallow", "v0s@example.com", "", "V0")
        .await
        .unwrap();
    rg_core::repo::service::create_repo(&db, user.id, "deep", None, false, &repo_root, None)
        .await
        .unwrap();
    let bare = repo_root.join("v0-shallow/deep.git");
    let bare_str = bare.to_string_lossy().to_string();

    let scratch = tempfile::tempdir().unwrap();
    let seed = scratch.path().join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git(&["init", "-q", "--initial-branch=main"], Some(&seed));
    git(&["config", "user.name", "V0 Seed"], Some(&seed));
    git(&["config", "user.email", "v0s@example.com"], Some(&seed));
    let commit = |work: &Path, name: &str| {
        std::fs::write(work.join(name), format!("{name}\n")).unwrap();
        git(&["add", name], Some(work));
        git(&["commit", "-q", "-m", name], Some(work));
        git(&["rev-parse", "HEAD"], Some(work))
    };
    for index in 0..6 {
        commit(&seed, &format!("history-{index}.txt"));
    }
    git(&["push", "-q", &bare_str, "main"], Some(&seed));
    git(
        &[
            "--git-dir",
            &bare_str,
            "symbolic-ref",
            "HEAD",
            "refs/heads/main",
        ],
        None,
    );

    let state = build_test_app_state(db.clone(), repo_root.clone());
    let app = rg_http::create_router_for_test(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    wait_for_listener(&addr).await;

    let url = format!("http://{addr}/v0-shallow/deep.git");
    let clone = scratch.path().join("clone");
    // Every command pins v0; a run against v2 would prove nothing here.
    let v0 = move |args: Vec<String>, cwd: Option<std::path::PathBuf>| async move {
        tokio::task::spawn_blocking(move || {
            let mut full = vec!["-c".to_string(), "protocol.version=0".to_string()];
            full.extend(args);
            let refs = full.iter().map(String::as_str).collect::<Vec<_>>();
            git(&refs, cwd.as_deref())
        })
        .await
        .unwrap()
    };
    let depth = |clone: &Path| git(&["rev-list", "--count", "HEAD"], Some(clone));

    v0(
        vec![
            "clone".into(),
            "-q".into(),
            "--depth".into(),
            "1".into(),
            url.clone(),
            clone.to_string_lossy().into_owned(),
        ],
        None,
    )
    .await;
    assert!(
        clone.join(".git/shallow").is_file(),
        "the clone is not shallow"
    );
    assert_eq!(depth(&clone), "1", "a depth-1 clone holds one commit");

    v0(
        vec!["fetch".into(), "-q".into(), "--deepen".into(), "2".into()],
        Some(clone.clone()),
    )
    .await;
    assert_eq!(
        depth(&clone),
        "3",
        "--deepen 2 fetches two more generations"
    );

    // A plain fetch into the shallow clone: the client sends its `shallow`
    // lines and no depth, and gets the new commit.
    let upstream = commit(&seed, "upstream.txt");
    git(&["push", "-q", &bare_str, "main"], Some(&seed));
    v0(
        vec!["fetch".into(), "-q".into(), "origin".into()],
        Some(clone.clone()),
    )
    .await;
    assert_eq!(git(&["rev-parse", "origin/main"], Some(&clone)), upstream);

    v0(
        vec!["fetch".into(), "-q".into(), "--unshallow".into()],
        Some(clone.clone()),
    )
    .await;
    assert!(
        !clone.join(".git/shallow").exists(),
        "--unshallow left the clone shallow"
    );
    assert_eq!(
        git(&["rev-list", "--count", "origin/main"], Some(&clone)),
        "7",
        "the unshallowed clone holds the whole history"
    );
    let fsck = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .unwrap()
        .run(&["fsck", "--connectivity-only"], Some(&clone))
        .unwrap();
    assert!(fsck.success(), "{}", fsck.stderr_str());

    server.abort();
    drop(dir);
}

/// Stock git sends every stateless upload-pack request over 1 KiB with
/// `Content-Encoding: gzip`. The body used to reach the protocol parser still
/// compressed, so a fetch with enough `have` lines died with `500 invalid utf-8
/// sequence` — intermittently, because the number of haves per round is the
/// client negotiator's choice. Here the request is gzipped on purpose.
#[tokio::test]
async fn a_gzipped_upload_pack_request_is_read_decoded() {
    use std::io::Write as _;

    let base = crate::common::spawn_test_app().await;
    let token =
        crate::common::register_user(&base, "gzip-owner", "gzip-owner@example.com", "Qz7$wRtm")
            .await;
    crate::common::create_repo(&base, &token, "gzip-repo").await;

    let mut request = b"0014command=ls-refs\n0001".to_vec();
    for n in 0..60 {
        let line = format!("ref-prefix refs/heads/branch-{n:03}\n");
        request.extend_from_slice(format!("{:04x}{line}", line.len() + 4).as_bytes());
    }
    request.extend_from_slice(b"0000");
    assert!(
        request.len() > 1024,
        "large enough that git itself would gzip it"
    );
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&request).unwrap();
    let compressed = encoder.finish().unwrap();

    let response = reqwest::Client::new()
        .post(format!("{base}/gzip-owner/gzip-repo.git/git-upload-pack"))
        .bearer_auth(&token)
        .header("Git-Protocol", "version=2")
        .header("Content-Type", "application/x-git-upload-pack-request")
        .header("Content-Encoding", "gzip")
        .body(compressed)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.bytes().await.unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert!(
        body.ends_with(b"0000"),
        "an ls-refs answer ends in a flush: {body:?}"
    );
}

/// A repository served over live HTTP, and the working tree its history comes
/// from. Pushes go straight to the bare repository: what is under test is what
/// a client is sent afterwards.
struct ShallowServer {
    url: String,
    bare: std::path::PathBuf,
    seed: std::path::PathBuf,
    scratch: tempfile::TempDir,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl ShallowServer {
    async fn start(owner: &str) -> Self {
        let (db, dir) = setup_test_db().await;
        let repo_root = dir.path().join("repos");
        std::fs::create_dir_all(&repo_root).unwrap();
        let email = format!("{owner}@example.com");
        let user = rg_db::ops::user_ops::create_user(&db, owner, &email, "", "Shallow")
            .await
            .unwrap();
        rg_core::repo::service::create_repo(&db, user.id, "deep", None, false, &repo_root, None)
            .await
            .unwrap();
        let bare = repo_root.join(owner).join("deep.git");
        git(&["symbolic-ref", "HEAD", "refs/heads/main"], Some(&bare));

        let scratch = tempfile::tempdir().unwrap();
        let seed = scratch.path().join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&["init", "-q", "--initial-branch=main"], Some(&seed));
        git(&["config", "user.name", "Seed"], Some(&seed));
        git(&["config", "user.email", &email], Some(&seed));

        let app = rg_http::create_router_for_test(build_test_app_state(db, repo_root));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        wait_for_listener(&addr).await;
        Self {
            url: format!("http://{addr}/{owner}/deep.git"),
            bare,
            seed,
            scratch,
            server,
            _dir: dir,
        }
    }

    fn commit_all(&self, message: &str) -> String {
        git(&["add", "-A"], Some(&self.seed));
        git(&["commit", "-q", "-m", message], Some(&self.seed));
        git(&["rev-parse", "HEAD"], Some(&self.seed))
    }

    fn push(&self) {
        let bare = self.bare.to_string_lossy();
        git(&["push", "-q", "--all", &bare], Some(&self.seed));
    }

    /// Stock git, pinned to one protocol version.
    fn client(&self, version: &str, args: &[&str], cwd: Option<&Path>) -> String {
        let protocol = format!("protocol.version={version}");
        // Every fetch keeps the pack it was sent, so a test can count it. Newer
        // git repacks a clone in the background after a fetch, and would take the
        // pack from under the `fsck` that follows.
        let mut full = vec![
            "-c",
            protocol.as_str(),
            "-c",
            "fetch.unpackLimit=1",
            "-c",
            "maintenance.auto=false",
        ];
        full.extend_from_slice(args);
        git(&full, cwd)
    }

    fn shallow_clone(&self, version: &str, extra: &[&str]) -> std::path::PathBuf {
        let clone = self.scratch.path().join(format!("clone-v{version}"));
        let target = clone.to_string_lossy();
        let mut args = vec!["clone", "-q", "--depth", "1"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&[&self.url, &target]);
        self.client(version, &args, None);
        assert!(clone.join(".git/shallow").is_file(), "not a shallow clone");
        clone
    }
}

impl Drop for ShallowServer {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// card_80b5f1376c21: a shallow clone — a deploy directory, a CI checkout —
/// stopped updating once the server had packed its repository. The clone's
/// boundary never reached `pack-objects`, so with a bitmap the server left out
/// a file it believed the client had from behind that boundary, and every
/// `git pull` died with `missing blob object`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shallow_clone_pulls_after_the_server_repacks() {
    let server = ShallowServer::start("shallow-gc").await;
    let old = (0..2000).map(|n| format!("{n}\n")).collect::<String>();
    std::fs::write(server.seed.join("old.txt"), &old).unwrap();
    server.commit_all("add the file");
    std::fs::remove_file(server.seed.join("old.txt")).unwrap();
    std::fs::write(server.seed.join("kept.txt"), "one\n").unwrap();
    server.commit_all("remove the file");
    std::fs::write(server.seed.join("kept.txt"), "two\n").unwrap();
    server.commit_all("go on");
    server.push();

    let clones = ["0", "2"].map(|version| (version, server.shallow_clone(version, &[])));

    // The new commit brings back what only the history behind the boundary has.
    std::fs::write(server.seed.join("old.txt"), &old).unwrap();
    let tip = server.commit_all("bring the file back");
    server.push();
    git(&["gc", "-q"], Some(&server.bare));
    let packed_with_bitmap = std::fs::read_dir(server.bare.join("objects/pack"))
        .unwrap()
        .any(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "bitmap")
        });
    assert!(packed_with_bitmap, "the defect needs a reachability bitmap");

    for (version, clone) in &clones {
        server.client(version, &["pull", "-q", "--ff-only"], Some(clone));
        assert_eq!(git(&["rev-parse", "HEAD"], Some(clone)), tip, "v{version}");
        assert_eq!(
            std::fs::read_to_string(clone.join("old.txt")).unwrap(),
            old,
            "v{version}"
        );
        git(&["fsck"], Some(clone));
        assert_eq!(
            git(&["rev-list", "--count", "HEAD"], Some(clone)),
            "2",
            "the pull keeps the clone shallow over v{version}"
        );
    }
}

/// A fetch that asks for a depth is sent what is new and nothing it already
/// has, and it moves no boundary of a branch it did not ask for. The server
/// used to ignore the client's `have` lines here and send the whole snapshot
/// again, and answered `unshallow` for every boundary outside the new ones: the
/// client then looked for parents it had never been sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shallow_fetch_sends_only_what_is_new_and_keeps_other_boundaries() {
    let server = ShallowServer::start("shallow-delta").await;
    for n in 0..60 {
        std::fs::write(server.seed.join(format!("file-{n}.txt")), format!("{n}\n")).unwrap();
    }
    server.commit_all("snapshot");
    for n in 0..4 {
        std::fs::write(server.seed.join("file-1.txt"), format!("earlier {n}\n")).unwrap();
        server.commit_all("earlier");
    }
    std::fs::write(server.seed.join("file-0.txt"), "second\n").unwrap();
    server.commit_all("second");
    git(&["branch", "other"], Some(&server.seed));
    std::fs::write(server.seed.join("file-0.txt"), "third\n").unwrap();
    server.commit_all("third");
    server.push();

    let clones = ["0", "2"].map(|version| {
        (
            version,
            server.shallow_clone(version, &["--no-single-branch"]),
        )
    });
    std::fs::write(server.seed.join("file-0.txt"), "fourth\n").unwrap();
    let tip = server.commit_all("fourth");
    server.push();

    for (version, clone) in &clones {
        let before = packs_in(clone);
        server.client(
            version,
            &["fetch", "-q", "--depth", "1", "origin", "main"],
            Some(clone),
        );
        assert_eq!(git(&["rev-parse", "FETCH_HEAD"], Some(clone)), tip);
        let sent = packs_in(clone)
            .difference(&before)
            .map(|pack| pack_object_count(pack))
            .sum::<u32>();
        assert!(
            (1..10).contains(&sent),
            "a one-line commit took {sent} objects over v{version}"
        );
        // The clone's own `main` and `origin/other` still end at their old
        // boundaries, and nothing points behind them.
        git(&["fsck"], Some(clone));
        assert_eq!(git(&["rev-list", "--count", "HEAD"], Some(clone)), "1");

        server.client(version, &["fetch", "-q", "--deepen", "1"], Some(clone));
        git(&["fsck"], Some(clone));

        server.client(version, &["fetch", "-q", "--unshallow"], Some(clone));
        git(&["fsck"], Some(clone));
        assert!(!clone.join(".git/shallow").exists(), "v{version}");
        assert_eq!(
            git(&["rev-list", "--count", "origin/main"], Some(clone)),
            "8",
            "v{version}"
        );
    }
}

/// The everyday use of a shallow clone of two branches: a pull asks for no
/// depth, and a deepening of one branch has nothing to say about the boundary of
/// the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shallow_clone_of_two_branches_pulls_and_deepens() {
    let server = ShallowServer::start("shallow-two").await;
    let write = |text: &str| {
        std::fs::write(server.seed.join("file.txt"), text).unwrap();
        server.commit_all(text)
    };
    for n in 0..4 {
        write(&format!("base {n}\n"));
    }
    git(&["checkout", "-q", "-b", "other"], Some(&server.seed));
    write("other\n");
    git(&["checkout", "-q", "main"], Some(&server.seed));
    write("main\n");
    server.push();
    let clones = ["0", "2"].map(|version| {
        (
            version,
            server.shallow_clone(version, &["--no-single-branch"]),
        )
    });
    let tip = write("main goes on\n");
    server.push();

    for (version, clone) in &clones {
        server.client(version, &["pull", "-q", "--ff-only"], Some(clone));
        assert_eq!(git(&["rev-parse", "HEAD"], Some(clone)), tip, "v{version}");
        server.client(
            version,
            &["fetch", "-q", "--deepen", "1", "origin", "main"],
            Some(clone),
        );
        git(&["fsck"], Some(clone));
        let commits = |of: &str| git(&["rev-list", "--count", of], Some(clone));
        assert_eq!(commits("HEAD"), "3", "v{version}");
        assert_eq!(commits("origin/other"), "1", "v{version}");
    }
}
