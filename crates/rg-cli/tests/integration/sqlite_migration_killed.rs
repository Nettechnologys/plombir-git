//! card_54ae1f314149: `kill -9` in the middle of a SQLite migration, for real.
//!
//! `rg-db-migration` proves that every commit of a migration run is a database
//! the next start can continue. This is the same promise made by the shipped
//! binary, with its real process, file lease and connection options: sixty
//! starts killed at sixty points spread over the migrations, and a second
//! start that has to finish each of them.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use rg_db::sea_orm::{ConnectionTrait as _, DatabaseBackend, Statement};

const KILLED_STARTS: u32 = 60;
const WORKERS: usize = 6;

fn migrate(database: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_plombir-git"));
    command.args([
        "migrate",
        "--db-url",
        &format!("sqlite://{}?mode=rwc", database.display()),
    ]);
    // What it says as it goes is how far it got.
    command.env("RUST_LOG", "info");
    command
}

/// Whether the start says in `line` that it begins a migration.
fn begins_a_migration(line: &str) -> bool {
    line.contains("Applying migration '")
}

/// One whole run: how many migrations it has, how long one of them takes, and the
/// database it leaves.
struct WholeRun {
    migrations: u32,
    one: Duration,
    schema: Vec<String>,
}

/// Everything the database is made of, and the migrations it has on record.
fn schema(database: &Path) -> Vec<String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a runtime");
    runtime.block_on(async {
        let url = format!("sqlite://{}", database.display());
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
            .await
            .expect("open the database");
        let rows = db
            .query_all_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT type || ' ' || name || ' ' || COALESCE(sql, '') FROM sqlite_master \
                 UNION ALL SELECT version FROM seaql_migrations ORDER BY 1",
            ))
            .await
            .expect("read the schema");
        rows.iter()
            .map(|row| row.try_get_by_index(0).expect("one text a row"))
            .collect()
    })
}

/// Kill the `attempt`-th start and run the next one; `Err` is what it printed.
///
/// It is killed once it has begun as many migrations as the attempt is to get to, not
/// after so much time: a machine is not as busy now as when the whole run was timed.
fn killed_and_started_again(whole: &WholeRun, attempt: u32) -> Result<bool, String> {
    let directory = tempfile::tempdir().expect("create a test directory");
    let database = directory.path().join("plombir-git.db");
    let mut first = migrate(&database)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the first migration");
    // The first of them is killed before it has said anything.
    let begun = (whole.migrations * attempt).div_ceil(KILLED_STARTS);
    let mut said = BufReader::new(first.stdout.take().expect("what it says")).lines();
    for _ in 0..begun {
        // It says no more once it is through.
        said.by_ref()
            .map_while(Result::ok)
            .find(|line| begins_a_migration(line));
    }
    // At its beginning, or some way into it.
    std::thread::sleep(whole.one * (attempt % 4) / 4);
    // `Child::kill` is SIGKILL on Unix: no handler, no cleanup.
    let killed = first.try_wait().expect("look at the first start").is_none();
    if killed {
        first.kill().expect("kill the first start");
    }
    first.wait().expect("reap the first start");

    let second = migrate(&database).output().expect("start again");
    if !second.status.success() {
        return Err(format!(
            "attempt {attempt}: {}{}",
            String::from_utf8_lossy(&second.stdout),
            String::from_utf8_lossy(&second.stderr)
        ));
    }
    let left = schema(&database);
    let missing = whole.schema.iter().find(|part| !left.contains(part));
    let added = left.iter().find(|part| !whole.schema.contains(part));
    if let Some(part) = missing.or(added) {
        return Err(format!(
            "attempt {attempt}: a start that nobody killed leaves another database: {part}"
        ));
    }
    Ok(killed)
}

#[test]
fn sixty_starts_killed_while_migrating_are_each_finished_by_the_next_one() {
    let directory = tempfile::tempdir().expect("create a test directory");
    let started = Instant::now();
    let database = directory.path().join("plombir-git.db");
    let clean = migrate(&database)
        .output()
        .expect("run one migration to its end");
    let took = started.elapsed();
    assert!(
        clean.status.success(),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );

    let migrations = String::from_utf8_lossy(&clean.stdout)
        .lines()
        .filter(|line| begins_a_migration(line))
        .count();
    assert!(migrations > 0, "it does not say which migration it is at");
    let migrations = u32::try_from(migrations).expect("a number of migrations");
    let whole = WholeRun {
        migrations,
        one: took / migrations,
        schema: schema(&database),
    };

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
                        outcomes.push(killed_and_started_again(&whole, attempt));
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
        "{} of {KILLED_STARTS} killed starts left a database the next one does not finish; the first:\n{}",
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
