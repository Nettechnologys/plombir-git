//! card_8f69fb8c0887: the key commands of `docs/install.md` work on the server
//! `docs/install.md` sets up.
//!
//! The server creates its encryption key beside the host key it was started
//! with. The commands had no way to be told that host key, looked in
//! `~/.ssh` instead, and then blamed the key.

use std::path::Path;
use std::process::{Command, Output};

use crate::running_server::RunningServer;

const GUIDE: &str = include_str!("../../../../docs/install.md");

/// The bash blocks of the guide from the line `start` up to the line `end`.
fn blocks(start: &str, end: &str) -> Vec<String> {
    let section = GUIDE
        .split_once(start)
        .unwrap_or_else(|| panic!("the guide has no `{start}`"))
        .1;
    let section = section
        .split_once(end)
        .unwrap_or_else(|| panic!("the guide has no `{end}` after `{start}`"))
        .0;
    section
        .split("```bash\n")
        .skip(1)
        .map(|block| block.split_once("\n```").expect("a closed block").0.into())
        .collect()
}

/// A shell where the guide is followed: the repository root with the binary
/// built, and a home directory with nothing in it.
fn shell(root: &Path, script: &str) -> Command {
    let mut command = Command::new("bash");
    command
        .args(["-c", &format!("set -euo pipefail\n{script}")])
        .current_dir(root)
        .env("HOME", root.join("home"))
        .env_remove("PLOMBIR_GIT_JWT_SECRET")
        .env_remove("PLOMBIR_GIT_ENCRYPTION_KEY");
    command
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn follow(root: &Path, script: &str) -> String {
    let output = shell(root, script).output().expect("run a shell");
    let text = text(&output);
    assert!(
        output.status.success(),
        "a step of the guide failed.\n{script}\n---\n{text}"
    );
    text
}

/// Start the server with `script`, a `serve` command line.
fn serve(root: &Path, script: &str) -> RunningServer {
    let script = format!("exec {script} --listen-address-file listening");
    RunningServer::start(root, shell(root, &script))
}

#[test]
fn the_key_commands_of_the_guide_work_as_printed() {
    let dir = tempfile::tempdir().expect("a directory to follow the guide in");
    let root = dir.path();
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::create_dir_all(root.join("target/release")).unwrap();
    std::os::unix::fs::symlink(
        env!("CARGO_BIN_EXE_plombir-git"),
        root.join("target/release/plombir-git"),
    )
    .unwrap();

    for block in blocks(
        "### Generate an SSH host key\n",
        "\nIn a second terminal, from the repository root:",
    ) {
        follow(root, &block);
    }
    let command_line = blocks(
        "\nIn a second terminal, from the repository root:",
        "\n| Flag |",
    )[0]
    .replace("127.0.0.1:8080", "127.0.0.1:0")
    .replace("127.0.0.1:2222", "127.0.0.1:0");
    let server = serve(root, &command_line);

    let commands = blocks(
        "is reported as `revoked`. External verifiers can check only keys in the JWKS,",
        "**Rotating the encryption key**",
    );
    for command in commands[0].lines().filter(|line| !line.starts_with('#')) {
        // A new instance has no legacy key to revoke.
        if !command.contains("<legacy kid>") {
            follow(root, command);
        }
    }
    server.stop();

    let rotation = &blocks("**Rotating the encryption key**", "\nThe dry run reports")[0];
    let report = follow(root, rotation);
    assert!(report.contains("nothing was changed"), "{report}");
    assert!(
        std::fs::read_dir(root.join("home"))
            .unwrap()
            .next()
            .is_none(),
        "the guide keeps everything in the repository root"
    );
}

/// Somebody who started the server with `--host-key` and did not write it into
/// the config file has to be told where the key was looked for.
#[test]
fn a_key_that_is_not_where_it_was_looked_for_is_named_with_its_path() {
    let dir = tempfile::tempdir().expect("an instance directory");
    let root = dir.path();
    std::fs::create_dir_all(root.join("home")).unwrap();
    let binary = env!("CARGO_BIN_EXE_plombir-git");
    follow(
        root,
        &format!(
            "umask 077; mkdir keys; ssh-keygen -q -t ed25519 -f keys/host -N ''; \
             printf '[auth]\\njwt_secret = \"%s\"\\n' \"$('{binary}' gen-secret)\" > plombir-git.toml"
        ),
    );
    serve(
        root,
        &format!(
            "'{binary}' serve --repo-root repos --http-addr 127.0.0.1:0 --ssh-addr 127.0.0.1:0 \
             --host-key keys/host --config plombir-git.toml"
        ),
    )
    .stop();

    let looked_in = root.join("home/.ssh/encryption_key");
    for command in [
        "instance-key-status --config plombir-git.toml",
        "rotate-instance-key --reason routine --yes --config plombir-git.toml",
        "rotate-encryption-key --new a-new-key-that-is-long-enough --dry-run \
         --config plombir-git.toml",
    ] {
        let output = shell(root, &format!("'{binary}' {command}"))
            .output()
            .expect("run a shell");
        let text = text(&output);
        assert!(!output.status.success(), "{command} succeeded:\n{text}");
        // The log above it names the path too, but not as what went wrong.
        let error = text.split_once("Error:").map_or("", |(_, error)| error);
        assert!(
            error.contains(&*looked_in.to_string_lossy()) && error.contains("--host-key"),
            "`{command}` does not say where it looked for the key:\n{text}"
        );
        follow(root, &format!("'{binary}' {command} --host-key keys/host"));
    }
}
