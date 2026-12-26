//! A decided read waits for the writer, on whichever connection it is made.

use std::time::Duration;

use rg_db::entities::user;
use rg_db::sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, TransactionTrait,
};

async fn open_database(url: &str) -> DatabaseConnection {
    rg_db::connect_with_pool(url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("connect")
}

/// The first write of a connection to `repositories` opens the full-text index
/// behind the table, which reads. In a transaction that makes SQLite refuse the
/// write at once while anybody else is writing, and a caller that is told
/// nothing leaves a repository's bytes where no row names them.
#[tokio::test]
async fn a_new_connection_waits_for_the_writer_too() {
    let dir = tempfile::tempdir().expect("temp dir");
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("t.db").display());
    let writers = open_database(&url).await;
    rg_db::run_migrations(&writers).await.expect("migrate");

    for by_condition in [false, true] {
        let name = format!("late-{by_condition}");
        let reader = open_database(&url).await;
        let writer = writers.begin().await.expect("begin the write");
        writer
            .execute_unprepared(&format!(
                "INSERT INTO users (id, username, email, password_hash, created_at, updated_at) \
                 VALUES ({id}, '{name}', '{name}@example.com', 'x', \
                 '2026-01-01 00:00:00+00:00', '2026-01-01 00:00:00+00:00')",
                id = 100 + i64::from(by_condition),
            ))
            .await
            .expect("write");
        let commit = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            writer.commit().await.expect("commit the write");
        });

        let row = if by_condition {
            let named = Condition::all().add(user::Column::Username.eq(name.as_str()));
            rg_db::find_decided::<user::Entity>(&reader, named).await
        } else {
            rg_db::read_decided::<user::Entity>(&reader, 100).await
        };
        let row = row.expect("the read must wait for the writer instead of giving up");
        assert_eq!(
            row.map(|row| row.username),
            Some(name),
            "the read answered before the write was decided"
        );
        commit.await.expect("the writer");
    }
}
