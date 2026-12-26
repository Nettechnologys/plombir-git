//! The cargo registry driven by the real `cargo` binary.
//!
//! Which registry an index entry sends the resolver to, and under which path a
//! crate is looked for, is decided inside cargo. The HTTP tests pin what is
//! served; this one proves that cargo can use it (card_331a10786219).

use std::path::Path;
use std::process::Command;

use crate::common::{create_repo, register_full, spawn_test_app_with_db};

/// Run cargo with a home of its own: neither the developer's configuration nor
/// their credentials take part.
fn cargo_ok(package: &Path, home: &Path, index: &str, token: &str, args: &[&str]) {
    let output = Command::new("cargo")
        .current_dir(package)
        .env("CARGO_HOME", home)
        .env("CARGO_TARGET_DIR", home.join("target"))
        .env("CARGO_REGISTRIES_PLOMBIR_INDEX", index)
        .env("CARGO_REGISTRIES_PLOMBIR_TOKEN", token)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("run cargo {args:?}: {error}"));
    assert!(
        output.status.success(),
        "cargo {args:?} failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_crate(directory: &Path, name: &str, dependencies: &str) {
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::write(directory.join("src/lib.rs"), "").unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        format!(
            "[package]\nname = {name:?}\nversion = \"1.0.0\"\nedition = \"2021\"\n\
             description = \"A test\"\nlicense = \"MIT\"\n\n[workspace]\n\n\
             [dependencies]\n{dependencies}"
        ),
    )
    .unwrap();
}

// Multi-threaded because `Command::output()` blocks while the test server runs
// as another Tokio task in this process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "drives the stock cargo client and needs crates.io on the network; run with --ignored"]
async fn a_published_crate_resolves_with_its_dependencies() {
    let (base, _db) = spawn_test_app_with_db().await;
    let (token, _) = register_full(&base, "cargoliveowner", "cargoliveowner@example.com").await;
    create_repo(&base, &token, "crates").await;
    let index = format!(
        "sparse+{}/api/v1/repos/cargoliveowner/crates/packages/cargo/index/",
        base.trim_end_matches('/')
    );
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path().join("cargo-home");
    let publish = [
        "publish",
        "--registry",
        "plombir",
        "--no-verify",
        "--allow-dirty",
    ];

    // One dependency from crates.io, then one from this registry.
    let mixed = sandbox.path().join("mixed");
    write_crate(&mixed, "MixedCase", "cfg-if = \"1\"\n");
    cargo_ok(&mixed, &home, &index, &token, &publish);
    let upper = sandbox.path().join("upper");
    write_crate(
        &upper,
        "live-upper",
        "MixedCase = { version = \"1\", registry = \"plombir\" }\n",
    );
    cargo_ok(&upper, &home, &index, &token, &publish);

    let consumer = sandbox.path().join("consumer");
    write_crate(
        &consumer,
        "consumer",
        "live-upper = { version = \"1\", registry = \"plombir\" }\n",
    );
    cargo_ok(&consumer, &home, &index, &token, &["generate-lockfile"]);
    let lock = std::fs::read_to_string(consumer.join("Cargo.lock")).unwrap();
    for (name, source) in [
        (
            "cfg-if",
            "registry+https://github.com/rust-lang/crates.io-index",
        ),
        ("MixedCase", index.as_str()),
        ("live-upper", index.as_str()),
    ] {
        let package = lock
            .split("[[package]]")
            .find(|package| package.contains(&format!("name = {name:?}\n")))
            .unwrap_or_else(|| panic!("{name} is not in the lock file:\n{lock}"));
        assert!(
            package.contains(&format!("source = {source:?}")),
            "{name} is from somewhere else: {package}"
        );
    }
    // Downloads what it resolved, under the names the entries give.
    cargo_ok(&consumer, &home, &index, &token, &["fetch", "--locked"]);
}

/// A private registry asks for the token, and cargo has to bring it to the
/// index entries and the downloads as well as to `config.json` (audit finding
/// F88). Nothing here comes from crates.io.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "drives the stock cargo client; run with --ignored"]
async fn a_crate_of_a_private_repository_is_published_and_installed() {
    let (base, _db) = spawn_test_app_with_db().await;
    let (token, _) = register_full(&base, "cargoprivate", "cargoprivate@example.com").await;
    let created = reqwest::Client::new()
        .post(format!("{base}/api/v1/repos"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "name": "crates", "is_private": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);
    let index = format!(
        "sparse+{}/api/v1/repos/cargoprivate/crates/packages/cargo/index/",
        base.trim_end_matches('/')
    );
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path().join("cargo-home");
    // cargo refuses a registry that requires signing in until it is told where
    // the token is kept.
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[registry]\nglobal-credential-providers = [\"cargo:token\"]\n",
    )
    .unwrap();

    let library = sandbox.path().join("library");
    write_crate(&library, "live-private", "");
    cargo_ok(
        &library,
        &home,
        &index,
        &token,
        &[
            "publish",
            "--registry",
            "plombir",
            "--no-verify",
            "--allow-dirty",
        ],
    );

    let consumer = sandbox.path().join("consumer");
    write_crate(
        &consumer,
        "consumer",
        "live-private = { version = \"1\", registry = \"plombir\" }\n",
    );
    cargo_ok(&consumer, &home, &index, &token, &["generate-lockfile"]);
    cargo_ok(&consumer, &home, &index, &token, &["fetch", "--locked"]);
}
