//! Indexed prefix lookup (`find_latest_cache_by_prefix`), byte-order edge cases,
//! `next_utf8_prefix`/`next_bytes_prefix`, and query-plan index usage across
//! SQLite, PostgreSQL, MySQL, and MariaDB (`card_8179ead9099d`).

use chrono::{Duration, Utc};
use rg_db::entities::repository;
use rg_db::ops::ci_retention_ops::{
    self, find_latest_cache_by_prefix, next_bytes_prefix, next_utf8_prefix,
    replace_cache_entry_with_meta, CacheKeyMeta,
};
use rg_db::ops::{repo_ops, user_ops};
use rg_db::sea_orm::{
    ActiveValue::{NotSet, Set},
    ConnectionTrait as _, DatabaseBackend, DatabaseConnection, Statement, TransactionTrait as _,
};

async fn setup() -> (DatabaseConnection, tempfile::TempDir) {
    let temp = tempfile::tempdir().expect("temp dir for sqlite");
    let url = match std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL") {
        Ok(url) if !url.is_empty() => url,
        _ => format!(
            "sqlite://{}?mode=rwc",
            temp.path().join("cache-prefix.db").display()
        ),
    };
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
        .await
        .expect("connect to test database");
    rg_db::run_migrations(&db).await.expect("run migrations");
    (db, temp)
}

#[test]
fn next_prefix_handles_unicode_edges_and_0xff_tails() {
    assert_eq!(
        next_utf8_prefix("Linux-cargo-").as_deref(),
        Some("Linux-cargo.")
    );
    assert_eq!(next_utf8_prefix("A").as_deref(), Some("B"));
    assert_eq!(next_utf8_prefix("a").as_deref(), Some("b"));
    assert_eq!(next_utf8_prefix("x\u{D7FF}").as_deref(), Some("x\u{E000}"));
    assert_eq!(next_utf8_prefix("a\u{10FFFF}").as_deref(), Some("b"));
    assert_eq!(next_utf8_prefix("\u{10FFFF}"), None);
    assert_eq!(next_utf8_prefix("\u{10FFFF}\u{10FFFF}"), None);
    assert_eq!(next_utf8_prefix(""), None);

    assert_eq!(next_bytes_prefix(b"abc"), Some(b"abd".to_vec()));
    assert_eq!(next_bytes_prefix(&[0x61, 0xFF, 0xFF]), Some(vec![0x62]));
    assert_eq!(next_bytes_prefix(&[0xFF]), None);
    assert_eq!(next_bytes_prefix(&[0xFF, 0xFF]), None);
    assert_eq!(next_bytes_prefix(&[]), None);
}

#[tokio::test]
async fn cache_prefix_lookup_is_byte_ordered_versioned_and_indexed_on_every_backend() {
    let (db, _temp) = setup().await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = format!("cachep-{}", &suffix[..10]);
    let user = user_ops::create_user(
        &db,
        &owner,
        &format!("{owner}@example.invalid"),
        "",
        "Owner",
    )
    .await
    .expect("create user");
    let now = Utc::now();
    let repo = repo_ops::create(
        &db,
        repository::ActiveModel {
            id: NotSet,
            owner_id: Set(user.id),
            name: Set(owner.clone()),
            description: Set(None),
            is_private: Set(false),
            default_branch: Set("main".to_string()),
            fork_id: Set(None),
            stars_count: Set(0),
            forks_count: Set(0),
            org_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            origin_repo_id: Set(None),
        },
    )
    .await
    .expect("create repo");

    let scope_main = "a".repeat(64);
    let scope_other = "b".repeat(64);
    let ver_cargo = "1".repeat(64);
    let ver_node = "2".repeat(64);

    let insert = |tag: &str, scope: &str, ver: &str, key: &str, size: i64, days: i32| {
        let db = db.clone();
        let key_hash = format!("{:0>64}", tag);
        let path = format!("_ci_cache/{}/{tag}.tar", repo.id);
        let scope = scope.to_owned();
        let ver = ver.to_owned();
        let key = key.to_owned();
        async move {
            replace_cache_entry_with_meta(
                &db,
                repo.id,
                &key_hash,
                None,
                &path,
                size,
                Some(&"f".repeat(64)),
                days,
                Some(CacheKeyMeta {
                    scope_hash: &scope,
                    version_hash: &ver,
                    cache_key: &key,
                }),
            )
            .await
            .expect("insert cache entry")
        }
    };

    // Case sensitivity, `-`, `_`, `/`, trailing spaces, non-ASCII, surrogate-edge, max-codepoint.
    let e_lower = insert("k01", &scope_main, &ver_cargo, "Linux-cargo-aaa", 4096, 7).await;
    let e_upper = insert("k02", &scope_main, &ver_cargo, "Linux-Cargo-aaa", 4096, 7).await;
    let e_under = insert("k03", &scope_main, &ver_cargo, "Linux_cargo_aaa", 4096, 7).await;
    let e_slash = insert("k04", &scope_main, &ver_cargo, "Linux/cargo/aaa", 4096, 7).await;
    let e_utf8 = insert("k05", &scope_main, &ver_cargo, "ключ-🦀-v1", 4096, 7).await;
    let e_space_short = insert("k06", &scope_main, &ver_cargo, "pad", 4096, 7).await;
    let e_space_long = insert("k07", &scope_main, &ver_cargo, "pad key", 4096, 7).await;
    let e_max = insert("k08", &scope_main, &ver_cargo, "\u{10FFFF}tail-1", 4096, 7).await;
    let e_surrogate = insert("k09", &scope_main, &ver_cargo, "s\u{D7FF}hit", 4096, 7).await;
    let _e_after_surrogate = insert("k10", &scope_main, &ver_cargo, "s\u{E000}miss", 4096, 7).await;
    // Different path version with the same key prefix must not leak.
    let _e_other_ver = insert("k11", &scope_main, &ver_node, "Linux-cargo-zzz", 4096, 7).await;
    // Different scope must not leak.
    let _e_other_scope = insert("k12", &scope_other, &ver_cargo, "Linux-cargo-zzz", 4096, 7).await;
    // Empty archive (1024 bytes) and expired entry must be skipped.
    let _e_empty = insert("k13", &scope_main, &ver_cargo, "Linux-cargo-empty", 1024, 7).await;
    let _e_expired = insert(
        "k14",
        &scope_main,
        &ver_cargo,
        "Linux-cargo-expired",
        4096,
        -1,
    )
    .await;
    // Newer entry under the same prefix wins over `e_lower`.
    let e_newer = insert("k15", &scope_main, &ver_cargo, "Linux-cargo-bbb", 4096, 7).await;

    let now = Utc::now() + Duration::seconds(1);
    let lookup = |scope: &str, ver: &str, prefix: &str| {
        let db = db.clone();
        let scope = scope.to_owned();
        let ver = ver.to_owned();
        let prefix = prefix.to_owned();
        async move { find_latest_cache_by_prefix(&db, repo.id, &scope, &ver, &prefix, now, 1024).await }
    };

    assert_eq!(
        lookup(&scope_main, &ver_cargo, "Linux-cargo-")
            .await
            .unwrap()
            .map(|m| m.id),
        Some(e_newer.id),
        "newest live non-empty entry wins (not expired, not empty, not other version/scope)"
    );
    assert_eq!(
        lookup(&scope_main, &ver_cargo, "Linux-cargo-a")
            .await
            .unwrap()
            .map(|m| m.id),
        Some(e_lower.id)
    );
    assert_eq!(
        lookup(&scope_main, &ver_cargo, "Linux-Cargo-")
            .await
            .unwrap()
            .map(|m| m.id),
        Some(e_upper.id)
    );
    assert_eq!(
        lookup(&scope_main, &ver_cargo, "Linux_cargo_")
            .await
            .unwrap()
            .map(|m| m.id),
        Some(e_under.id)
    );
    assert_eq!(
        lookup(&scope_main, &ver_cargo, "Linux/cargo/")
            .await
            .unwrap()
            .map(|m| m.id),
        Some(e_slash.id)
    );
    assert_eq!(
        lookup(&scope_main, &ver_cargo, "ключ-🦀-")
            .await
            .unwrap()
            .map(|m| m.id),
        Some(e_utf8.id)
    );
    // Trailing-space PAD SPACE trap: prefix `"pad "` must NOT match `"pad"`.
    assert_eq!(
        lookup(&scope_main, &ver_cargo, "pad ")
            .await
            .unwrap()
            .map(|m| m.id),
        Some(e_space_long.id)
    );
    assert_eq!(
        lookup(&scope_main, &ver_cargo, "pad  ")
            .await
            .unwrap()
            .map(|m| m.id),
        None
    );
    let _ = e_space_short;
    assert_eq!(
        lookup(&scope_main, &ver_cargo, "\u{10FFFF}")
            .await
            .unwrap()
            .map(|m| m.id),
        Some(e_max.id)
    );
    assert_eq!(
        lookup(&scope_main, &ver_cargo, "s\u{D7FF}")
            .await
            .unwrap()
            .map(|m| m.id),
        Some(e_surrogate.id)
    );
    // Quota usage counts every new entry alongside legacy entries.
    let (count, _bytes) = ci_retention_ops::repo_cache_usage(&db, repo.id)
        .await
        .unwrap();
    assert_eq!(count, 15);

    // Verify the query plan uses `idx_ci_cache_entries_prefix_lookup` on every backend.
    let backend = db.get_database_backend();
    let plan = match backend {
        DatabaseBackend::Sqlite => {
            let rows = db
                .query_all(Statement::from_sql_and_values(
                    backend,
                    "EXPLAIN QUERY PLAN \
                     SELECT id FROM ci_cache_entries \
                     WHERE repo_id = ? AND scope_hash = ? AND version_hash = ? \
                       AND cache_key >= ? AND cache_key < ? \
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                    [
                        repo.id.into(),
                        scope_main.clone().into(),
                        ver_cargo.clone().into(),
                        "Linux-cargo-".into(),
                        "Linux-cargo.".into(),
                    ],
                ))
                .await
                .unwrap();
            rows.iter()
                .map(|row| row.try_get_by_index::<String>(3).unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n")
        }
        DatabaseBackend::Postgres => {
            // Force index consideration even on tiny test tables.
            let tx = db.begin().await.unwrap();
            tx.execute_unprepared("SET LOCAL enable_seqscan = off")
                .await
                .unwrap();
            let rows = tx
                .query_all(Statement::from_sql_and_values(
                    backend,
                    "EXPLAIN \
                     SELECT id FROM ci_cache_entries \
                     WHERE repo_id = $1 AND scope_hash = $2 AND version_hash = $3 \
                       AND cache_key >= $4 AND cache_key < $5 \
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                    [
                        repo.id.into(),
                        scope_main.clone().into(),
                        ver_cargo.clone().into(),
                        "Linux-cargo-".into(),
                        "Linux-cargo.".into(),
                    ],
                ))
                .await
                .unwrap();
            tx.rollback().await.unwrap();
            rows.iter()
                .map(|row| row.try_get_by_index::<String>(0).unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n")
        }
        DatabaseBackend::MySql => {
            let rows = db
                .query_all(Statement::from_sql_and_values(
                    backend,
                    "EXPLAIN \
                     SELECT id FROM ci_cache_entries \
                     WHERE repo_id = ? AND scope_hash = ? AND version_hash = ? \
                       AND cache_key_exact >= ? AND cache_key_exact < ? \
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                    [
                        repo.id.into(),
                        scope_main.clone().into(),
                        ver_cargo.clone().into(),
                        b"Linux-cargo-".to_vec().into(),
                        b"Linux-cargo.".to_vec().into(),
                    ],
                ))
                .await
                .unwrap();
            rows.iter()
                .map(|row| {
                    let key = row
                        .try_get::<Option<String>>("", "key")
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    let possible = row
                        .try_get::<Option<String>>("", "possible_keys")
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    format!("key={key} possible_keys={possible}")
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
    };
    assert!(
        plan.contains("idx_ci_cache_entries_prefix_lookup"),
        "prefix lookup did not use idx_ci_cache_entries_prefix_lookup on {backend:?}:\n{plan}"
    );
}
