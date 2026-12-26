//! A setting the server cannot read stops the start and is named, instead of
//! being taken for "off" or handed to clients as an address (card_0c4e460b081b).

use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};

fn diagnostic(output: &Output) -> String {
    format!(
        "status: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Start a server in `dir` whose HTTP port is taken: with settings it accepts
/// it gets as far as the port and exits, so no test waits on a live server.
fn serve(dir: &Path, server_table: &str, encryption_key: &str, env: &[(&str, &str)]) -> Output {
    let occupied = TcpListener::bind("127.0.0.1:0").expect("reserve an HTTP port");
    let http_addr = occupied.local_addr().expect("reserved HTTP address");
    let config = dir.join("plombir-git.toml");
    std::fs::write(
        &config,
        format!("[server]\nshutdown_grace_secs = 1\n{server_table}\n"),
    )
    .expect("write the test config");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600))
            .expect("make the test config owner-only");
    }
    let path = |name: &str| dir.join(name).to_str().expect("UTF-8 path").to_owned();
    Command::new(env!("CARGO_BIN_EXE_plombir-git"))
        .args(["serve", "--ssh-addr", "127.0.0.1:0"])
        .args(["--http-addr", &http_addr.to_string()])
        .args(["--repo-root", &path("repos")])
        .args(["--host-key", &path("host_ed25519")])
        .args(["--db-url", &database_url(dir)])
        .args(["--jwt-secret", "test-jwt-secret-long-enough-for-startup"])
        .args(["--encryption-key", encryption_key])
        .args(["--config", &path("plombir-git.toml")])
        .env_remove("PLOMBIR_GIT_ENCRYPTION_KEY")
        .env_remove("PLOMBIR_GIT_ATTESTATION_ENABLED")
        .env_remove("PLOMBIR_GIT_NATIVE_INDEX_PACK")
        .envs(env.iter().copied())
        .current_dir(dir)
        .output()
        .expect("run plombir-git serve")
}

const ENCRYPTION_KEY: &str = "test-at-rest-key-independent-from-the-jwt-secret";

fn database_url(dir: &Path) -> String {
    format!("sqlite://{}?mode=rwc", dir.join("plombir-git.db").display())
}

/// The start was refused over `setting`, before anything was created.
fn assert_refused(dir: &Path, output: &Output, setting: &str, value: &str) {
    let text = diagnostic(output);
    assert!(!output.status.success(), "{setting}={value:?}:\n{text}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(setting),
        "the refusal of {value:?} does not name {setting}:\n{text}"
    );
    assert!(
        !dir.join("plombir-git.db").exists() && !dir.join("repos").exists(),
        "{setting}={value:?} was noticed only after the instance was created:\n{text}"
    );
}

#[test]
fn a_switch_that_is_neither_on_nor_off_stops_the_start() {
    for variable in [
        "PLOMBIR_GIT_ATTESTATION_ENABLED",
        "PLOMBIR_GIT_NATIVE_INDEX_PACK",
    ] {
        for value in ["", " ", "enabled", "2"] {
            let dir = tempfile::tempdir().unwrap();
            let output = serve(dir.path(), "", ENCRYPTION_KEY, &[(variable, value)]);
            assert_refused(dir.path(), &output, variable, value);
        }
    }
}

#[test]
fn a_switch_is_read_whatever_its_case() {
    let dir = tempfile::tempdir().unwrap();
    let output = serve(
        dir.path(),
        "",
        ENCRYPTION_KEY,
        &[
            ("PLOMBIR_GIT_ATTESTATION_ENABLED", "TRUE"),
            ("PLOMBIR_GIT_NATIVE_INDEX_PACK", "Off"),
        ],
    );
    let text = diagnostic(&output);
    assert!(text.contains("failed to bind"), "{text}");
}

#[test]
fn a_public_address_no_client_could_open_stops_the_start() {
    for value in [
        "",
        "git.example.com",
        "git.example.com:8080",
        "javascript:alert(1)",
        "ftp://git.example.com",
        "https://",
        "https://someone:password@git.example.com",
        "https://git.example.com/?page=1",
        "https://git.example.com/#top",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let setting = format!("external_url = {value:?}");
        let output = serve(dir.path(), &setting, ENCRYPTION_KEY, &[]);
        assert_refused(dir.path(), &output, "external_url", value);
    }
}

/// A refusal is printed to the terminal and kept by `docker logs`: it says
/// which setting is wrong and never what secret stands there (W7C-R1).
#[test]
fn a_refused_setting_does_not_print_the_secret_in_it() {
    const SECRET: &str = "s3cr3t-value";
    let address = "https://git.example.com";
    for (setting, table) in [
        (
            "external_url",
            format!("external_url = \"https://admin:{SECRET}@git.example.com\""),
        ),
        (
            "external_url",
            format!("external_url = \"https://{SECRET}@git.example.com\""),
        ),
        (
            "external_url",
            format!("external_url = \"{address}/?token={SECRET}\""),
        ),
        (
            "external_url",
            format!("external_url = \"admin:{SECRET}@git.example.com\""),
        ),
        (
            "external_url",
            format!("external_url = \"https://admin:{SECRET}/@git.example.com\""),
        ),
        (
            "source_url",
            format!("source_url = \"https://admin:{SECRET}@git.example.com/fork\""),
        ),
        (
            "[imports].trusted_origins",
            format!("[imports]\ntrusted_origins = [\"https://admin:{SECRET}@git.example.com\"]"),
        ),
        (
            "[auth].allow_insecure_oidc_origins",
            format!(
                "[auth]\nallow_insecure_oidc_origins = [\"http://git.example.com/?k={SECRET}\"]"
            ),
        ),
        (
            "[auth].allow_insecure_ldap_endpoints",
            format!(
                "[auth]\nallow_insecure_ldap_endpoints = [\"ldaps://admin:{SECRET}@ldap.lan\"]"
            ),
        ),
        // A line of the file that is not TOML, and one of the wrong type.
        ("[auth]", format!("[auth]\njwt_secret = \"{SECRET}")),
        ("[auth]", format!("[auth]\njwt_secret = {SECRET}")),
        ("[server]", format!("ssh_clone_port = \"{SECRET}\"")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let output = serve(dir.path(), &table, ENCRYPTION_KEY, &[]);
        assert_refused(dir.path(), &output, setting, &table);
        let text = diagnostic(&output);
        assert!(!text.contains(SECRET), "{table}\nis printed:\n{text}");
    }

    let dir = tempfile::tempdir().unwrap();
    let variable = "PLOMBIR_GIT_ATTESTATION_ENABLED";
    let output = serve(dir.path(), "", ENCRYPTION_KEY, &[(variable, SECRET)]);
    assert_refused(dir.path(), &output, variable, SECRET);
    let text = diagnostic(&output);
    assert!(!text.contains(SECRET), "{variable} is printed:\n{text}");
}

#[test]
fn a_public_address_may_have_a_port_a_path_and_a_trailing_slash() {
    for value in [
        "https://git.example.com",
        "http://git.lan:8080/",
        "https://example.com/git/",
        "http://[::1]:8080",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let setting = format!("external_url = {value:?}");
        let output = serve(dir.path(), &setting, ENCRYPTION_KEY, &[]);
        let text = diagnostic(&output);
        assert!(text.contains("failed to bind"), "{value:?}:\n{text}");
    }
}

/// The warning was written before there was a log to write it to.
#[test]
fn a_short_encryption_key_is_warned_about_in_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let output = serve(dir.path(), "", "short-key", &[]);
    let text = diagnostic(&output);
    assert!(text.contains("failed to bind"), "{text}");
    assert!(text.contains("shorter than 16 characters"), "{text}");
}

#[test]
fn create_repo_makes_nothing_outside_the_storage_root() {
    let dir = tempfile::tempdir().unwrap();
    let absolute = dir.path().join("absolute").display().to_string();
    for (owner, name) in [
        ("../outside", "site"),
        ("alice", "../../outside/site"),
        ("alice", ".."),
        ("alice", "nested/site"),
        ("alice", "site.git"),
        (absolute.as_str(), "site"),
    ] {
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_plombir-git"))
            .args(["create-repo", owner, name, "--repo-root", "repos"])
            .current_dir(&work)
            .output()
            .expect("run plombir-git create-repo");
        let text = diagnostic(&output);
        assert!(!output.status.success(), "{owner}/{name}:\n{text}");
        for made in ["work/repos", "work/outside", "outside", "absolute"] {
            assert!(
                !dir.path().join(made).exists(),
                "{owner}/{name} created {made}:\n{text}"
            );
        }
    }
}
