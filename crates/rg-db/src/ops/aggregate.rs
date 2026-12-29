//! Aggregates whose result type differs between the three backends.
//!
//! `SUM` over an integer column is not an integer everywhere: SQLite answers
//! `INTEGER`, PostgreSQL widens `sum(bigint)` to `numeric`, and MySQL answers
//! `DECIMAL` for any exact-integer `SUM`. sqlx type-checks a non-NULL value
//! before decoding it, so `Option<i64>` refuses the PostgreSQL and MySQL
//! answer with "mismatched types" — but only once the table has a row, since
//! the `SUM` of nothing is `NULL` and skips the check. SQLite tests stay green
//! and the first real upload on a server database turns the query into a 500.

use anyhow::Context;
use sea_orm::sea_query::{Alias, Expr, Func, SimpleExpr};
use sea_orm::{
    ColumnTrait, DatabaseConnection, DbBackend, EntityTrait, FromQueryResult, QuerySelect, Select,
};

/// `SUM(column)` as a value every backend decodes into `Option<i64>`.
///
/// PostgreSQL and MySQL get an explicit cast back to a 64-bit integer, spelled
/// the way each one accepts it (`BIGINT` is not a `CAST` target on MySQL,
/// `SIGNED` is its 64-bit spelling). A total beyond `i64::MAX` makes the cast
/// fail loudly instead of wrapping, which no byte or minute counter here can
/// reach.
pub(crate) fn sum_i64(backend: DbBackend, column: impl ColumnTrait) -> SimpleExpr {
    sum_i64_of(backend, Expr::col(column))
}

/// [`sum_i64`] of any integer.
pub(crate) fn sum_i64_of(backend: DbBackend, value: impl Into<SimpleExpr>) -> SimpleExpr {
    let sum: SimpleExpr = Func::sum(value).into();
    match backend {
        DbBackend::Postgres => Func::cast_as(sum, Alias::new("BIGINT")).into(),
        DbBackend::MySql => Func::cast_as(sum, Alias::new("SIGNED")).into(),
        DbBackend::Sqlite => sum,
        _ => unreachable!("no other database is supported"),
    }
}

/// How many bytes a text column takes, `0` where it is `NULL`.
///
/// `LENGTH` counts letters on SQLite and PostgreSQL and bytes on MySQL, and
/// SQLite has `OCTET_LENGTH` only since 3.43.
pub(crate) fn bytes_of(backend: DbBackend, text: impl Into<SimpleExpr>) -> SimpleExpr {
    let bytes: SimpleExpr = match backend {
        DbBackend::Postgres | DbBackend::MySql => {
            Func::cust(Alias::new("OCTET_LENGTH")).arg(text).into()
        }
        DbBackend::Sqlite => Func::char_length(Func::cast_as(text, Alias::new("BLOB"))).into(),
        _ => unreachable!("no other database is supported"),
    };
    Func::coalesce([bytes, Expr::val(0)]).into()
}

/// How many rows `select` matches, and the `SUM` of `size` over them, decoded
/// the same way on every backend. `select` carries the caller's filters and
/// joins; `what` names the question for the error chain.
pub(crate) async fn count_and_sum<E: EntityTrait>(
    db: &DatabaseConnection,
    select: Select<E>,
    id: impl ColumnTrait,
    size: impl ColumnTrait,
    what: &'static str,
) -> anyhow::Result<(u64, i64)> {
    #[derive(Debug, FromQueryResult)]
    struct Usage {
        count: i64,
        bytes: Option<i64>,
    }
    let usage = select
        .select_only()
        .column_as(id.count(), "count")
        .column_as(sum_i64(db.get_database_backend(), size), "bytes")
        .into_model::<Usage>()
        .one(db)
        .await
        .context(what)?;
    Ok(usage.map_or((0, 0), |usage| {
        (
            u64::try_from(usage.count).unwrap_or(0),
            usage.bytes.unwrap_or(0),
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::{bytes_of, sum_i64};
    use crate::entities::lfs_object;
    use sea_orm::{DbBackend, EntityTrait, QuerySelect, QueryTrait};

    fn rendered(backend: DbBackend) -> String {
        lfs_object::Entity::find()
            .select_only()
            .column_as(sum_i64(backend, lfs_object::Column::Size), "bytes")
            .build(backend)
            .to_string()
    }

    #[test]
    fn each_backend_gets_the_cast_it_accepts() {
        assert!(
            rendered(DbBackend::Postgres).contains(r#"CAST(SUM("size") AS BIGINT)"#),
            "{}",
            rendered(DbBackend::Postgres)
        );
        assert!(
            rendered(DbBackend::MySql).contains("CAST(SUM(`size`) AS SIGNED)"),
            "{}",
            rendered(DbBackend::MySql)
        );
        let sqlite = rendered(DbBackend::Sqlite);
        assert!(sqlite.contains(r#"SUM("size")"#), "{sqlite}");
        assert!(!sqlite.contains("CAST"), "{sqlite}");
    }

    #[test]
    fn a_text_is_measured_in_bytes_on_every_backend() {
        use sea_orm::sea_query::Expr;
        for (backend, measured) in [
            (DbBackend::Postgres, r#"OCTET_LENGTH("oid")"#),
            (DbBackend::MySql, "OCTET_LENGTH(`oid`)"),
            (DbBackend::Sqlite, r#"LENGTH(CAST("oid" AS BLOB))"#),
        ] {
            let query = lfs_object::Entity::find()
                .select_only()
                .expr_as(bytes_of(backend, Expr::col(lfs_object::Column::Oid)), "n")
                .build(backend)
                .to_string();
            assert!(query.contains(measured), "{query}");
        }
    }
}
