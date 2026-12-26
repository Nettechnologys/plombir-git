//! A transaction that begins with a write waits for the writer before it, on a
//! connection of any age.

use std::time::{Duration, Instant};

use rg_db::sea_orm::{ConnectionTrait, DatabaseConnection, TransactionTrait};

/// Shorter than `busy_timeout`, and longer than any statement here takes.
const HOLD: Duration = Duration::from_millis(300);

async fn open_database(url: &str) -> DatabaseConnection {
    rg_db::connect_with_pool(url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("connect")
}

/// Repositories, issues and wiki pages have triggers that write to a full-text
/// index, and the last statement reaches one through a foreign key. SQLite
/// opens the index while it prepares the first such statement of a connection,
/// which reads, and refuses whoever has read the wait for the writer.
#[tokio::test]
async fn the_first_write_of_a_new_connection_waits_for_the_writer() {
    let dir = tempfile::tempdir().expect("temp dir");
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("t.db").display());
    let writers = open_database(&url).await;
    rg_db::run_migrations(&writers).await.expect("migrate");

    for statement in [
        "UPDATE users SET updated_at = updated_at",
        "UPDATE repositories SET name = name",
        "UPDATE issues SET title = title",
        "UPDATE wiki_pages SET title = title",
        "DELETE FROM milestones",
    ] {
        let late = open_database(&url).await;
        let writer = writers.begin().await.expect("begin the write");
        writer
            .execute_unprepared("UPDATE instance_settings SET updated_at = updated_at")
            .await
            .expect("become the writer");
        let commit = tokio::spawn(async move {
            tokio::time::sleep(HOLD).await;
            writer.commit().await.expect("commit the write");
        });

        let asked = Instant::now();
        let transaction = late.begin().await.expect("begin");
        if let Err(error) = transaction.execute_unprepared(statement).await {
            panic!("{statement}: refused after {:?}: {error}", asked.elapsed());
        }
        transaction.commit().await.expect("commit");
        commit.await.expect("the writer");
    }
}
