//! Fixtures shared by unit tests of several protocol modules.

use std::sync::{Arc, Mutex};

/// Sink that keeps formatted log lines, so a path that deliberately does not
/// surface a failure can prove that an operator still sees it.
///
/// Three modules need exactly this: every one of them answers the client with
/// a fixed text and puts the real cause in a `tracing` event, and the half of
/// that contract a test can only check from the log side is the same in all
/// three.
#[derive(Clone, Default)]
pub(crate) struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLogs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl tracing_subscriber::fmt::MakeWriter<'_> for CapturedLogs {
    type Writer = CapturedLogs;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

impl CapturedLogs {
    /// Capture `WARN` and above for as long as the returned guard lives.
    pub(crate) fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let logs = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        (logs, guard)
    }

    pub(crate) fn rendered(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("log lock")).into_owned()
    }
}

/// A bare repository whose `main`, a tag, and one ref in each of the server's
/// private namespaces all point at one stored object — the shape every
/// advertisement test needs to tell "shown" from "hidden".
pub(crate) fn repository_with_server_private_refs(dir: &std::path::Path) -> std::path::PathBuf {
    let repo_path = dir.join("private-refs.git");
    // Through the server's own two points — the git gateway and
    // `repository::open` — so the fixture is not a repository opened on the
    // host's terms (`repository_open_ownership_guard` reads this file as
    // production: the `cfg(test)` sits on its `mod` line in `lib.rs`).
    crate::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway")
        .run(
            &["init", "-q", "--bare", &repo_path.to_string_lossy()],
            None,
        )
        .expect("run git init")
        .ensure_success()
        .expect("git init --bare");
    let repo = crate::repository::open(&repo_path).expect("open bare repository");
    let id = repo.write_blob(b"advertised").expect("write blob").detach();
    for refname in [
        "refs/heads/main",
        "refs/tags/v1",
        "refs/forks/alice/feature",
        "refs/merge-queue/7",
        "refs/imported-pulls/12/head",
        "refs/plombir/pr/3/head",
    ] {
        let path = repo_path.join(refname);
        std::fs::create_dir_all(path.parent().expect("ref directory")).expect("ref directory");
        std::fs::write(path, format!("{id}\n")).expect("write ref");
    }
    std::fs::write(repo_path.join("HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
    repo_path
}

/// The working tree of a CI job: `name` in `dir`, at `commit` of the bare repository
/// `repo_path`. Returns the file that is its `HEAD`.
pub(crate) fn working_tree(
    repo_path: &std::path::Path,
    dir: &std::path::Path,
    name: &str,
    commit: &str,
) -> std::path::PathBuf {
    let path = dir.join(name);
    crate::cli_gateway::global_gateway()
        .as_ref()
        .expect("git gateway")
        .run(
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &path.to_string_lossy(),
                commit,
            ],
            Some(repo_path),
        )
        .expect("run git worktree add")
        .ensure_success()
        .expect("git worktree add");
    let head = repo_path.join("worktrees").join(name).join("HEAD");
    assert!(head.is_file(), "git registered the working tree elsewhere");
    head
}

/// [`working_tree`] of `main` as it is when `git worktree add` has just begun: git
/// writes a `HEAD` of zeros first.
pub(crate) fn starting_working_tree(repo_path: &std::path::Path, dir: &std::path::Path) {
    let head = working_tree(repo_path, dir, "starting", "refs/heads/main");
    std::fs::write(head, format!("{}\n", "0".repeat(40))).expect("write HEAD");
}

/// Every server-private ref name `text` mentions.
pub(crate) fn server_private_refs_in(text: &str) -> Vec<&'static str> {
    [
        "refs/forks/",
        "refs/merge-queue/",
        "refs/imported-pulls/",
        "refs/plombir/",
    ]
    .into_iter()
    .filter(|namespace| text.contains(namespace))
    .collect()
}

/// What the code under test cost, counted per repository, so that tests running
/// side by side do not count each other: the git processes started in it and the
/// times it was opened in-process.
pub(crate) mod usage {
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, PoisonError};

    static GIT: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());
    static OPENED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(crate) fn note_git(repo: Option<&Path>, args: &[&str]) {
        if let Some(repo) = repo {
            GIT.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((repo.to_path_buf(), args.join(" ")));
        }
    }

    pub(crate) fn note_opened(repo: &Path) {
        OPENED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(repo.to_path_buf());
    }

    /// The git commands started in `repo` since this was last asked.
    pub(crate) fn take_git_commands(repo: &Path) -> Vec<String> {
        let mut all = GIT.lock().unwrap_or_else(PoisonError::into_inner);
        let (here, elsewhere): (Vec<_>, Vec<_>) = all.drain(..).partition(|(path, _)| path == repo);
        *all = elsewhere;
        here.into_iter().map(|(_, command)| command).collect()
    }

    /// How often `repo` was opened since this was last asked.
    pub(crate) fn take_openings(repo: &Path) -> usize {
        let mut all = OPENED.lock().unwrap_or_else(PoisonError::into_inner);
        let before = all.len();
        all.retain(|path| path != repo);
        before - all.len()
    }
}
