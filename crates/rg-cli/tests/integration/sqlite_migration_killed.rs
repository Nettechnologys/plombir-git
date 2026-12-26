//! card_54ae1f314149: `kill -9` in the middle of a SQLite migration, for real.
//!
//! `rg-db-migration` proves that every commit of a migration run is a database
//! the next start can continue. This is the same promise made by the shipped
//! binary, with its real process, file lease and connection options: sixty
//! starts killed at sixty points spread over one migration run, and a second
//! start that has to finish each of them.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const KILLED_STARTS: u32 = 60;
const WORKERS: usize = 6;

fn migrate(database: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_plombir-git"));
    command.args([
        "migrate",
        "--db-url",
        &format!("sqlite://{}?mode=rwc", database.display()),
    ]);
    command
}

/// Kill the `attempt`-th start and run the next one; `Err` is what it printed.
fn killed_and_started_again(whole_run: Duration, attempt: u32) -> Result<bool, String> {
    let directory = tempfile::tempdir().expect("create a test directory");
    let database = directory.path().join("plombir-git.db");
    let mut first = migrate(&database)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the first migration");
    std::thread::sleep(whole_run * attempt / KILLED_STARTS);
    // `Child::kill` is SIGKILL on Unix: no handler, no cleanup.
    let killed = first.try_wait().expect("look at the first start").is_none();
    if killed {
        first.kill().expect("kill the first start");
    }
    first.wait().expect("reap the first start");

    let second = migrate(&database).output().expect("start again");
    if second.status.success() {
        Ok(killed)
    } else {
        Err(format!(
            "attempt {attempt}: {}{}",
            String::from_utf8_lossy(&second.stdout),
            String::from_utf8_lossy(&second.stderr)
        ))
    }
}

#[test]
fn sixty_starts_killed_while_migrating_are_each_finished_by_the_next_one() {
    let directory = tempfile::tempdir().expect("create a test directory");
    let started = Instant::now();
    let clean = migrate(&directory.path().join("plombir-git.db"))
        .output()
        .expect("run one migration to its end");
    let whole_run = started.elapsed();
    assert!(
        clean.status.success(),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );

    let next = AtomicU32::new(0);
    let outcomes: Vec<Result<bool, String>> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..WORKERS)
            .map(|_| {
                scope.spawn(|| {
                    let mut outcomes = Vec::new();
                    loop {
                        let attempt = next.fetch_add(1, Ordering::Relaxed);
                        if attempt >= KILLED_STARTS {
                            return outcomes;
                        }
                        outcomes.push(killed_and_started_again(whole_run, attempt));
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("a worker panicked"))
            .collect()
    });

    let broken: Vec<&String> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().err())
        .collect();
    assert!(
        broken.is_empty(),
        "{} of {KILLED_STARTS} killed starts left a database the next one cannot open; the first:\n{}",
        broken.len(),
        broken[0]
    );
    let killed = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, Ok(true)))
        .count();
    assert!(
        killed * 2 >= outcomes.len(),
        "only {killed} of {KILLED_STARTS} starts were still running when they were to be killed, \
         so this run proves little"
    );
}
