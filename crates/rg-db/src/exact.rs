//! Comparing a name with the one that was asked for, byte for byte.
//!
//! A branch, a tag, a file or a package is whatever its bytes say. SQLite and
//! PostgreSQL compare it that way. MySQL compares by the collation of the
//! column, which since the names keep their case still takes `é` in one code
//! point for `é` in two, and does not see a character that takes no room: a push
//! to the one branch moved the pull requests of the other
//! (card_68c0134891d0).
//!
//! So a query that looks for such a name asks through [`eq`] or [`is_in`]. They
//! keep the comparison an index answers, and add on MySQL the one of the bytes,
//! which only drops rows. `exact-name-comparison-contract-check.mjs` knows the
//! columns and refuses a comparison that goes past this module.
//!
//! That a name is the only one of its kind is held by its bytes as well: the
//! unique indexes on MySQL go over a generated `<column>_exact`
//! (`m20261226_000018_names_unique_by_their_bytes_mysql`).

use sea_orm::sea_query::{Alias, Expr, ExprTrait, Func, SimpleExpr};
use sea_orm::{ColumnTrait, Condition, DatabaseBackend};

/// `value` as MySQL compares it byte for byte. Selected beside a column, it
/// keeps `DISTINCT` from folding two names into one.
pub fn bytes(value: impl Into<SimpleExpr>) -> SimpleExpr {
    value.into().cast_as(Alias::new("BINARY"))
}

/// `column` is exactly `name`.
pub fn eq(backend: DatabaseBackend, column: impl ColumnTrait, name: &str) -> Condition {
    let same = Condition::all().add(column.eq(name));
    match backend {
        DatabaseBackend::MySql => {
            same.add(Expr::expr(bytes(column.into_expr())).eq(bytes(Expr::val(name))))
        }
        DatabaseBackend::Postgres | DatabaseBackend::Sqlite => same,
        _ => unreachable!("no other database is supported"),
    }
}

/// `column` is exactly one of `names`.
pub fn is_in(backend: DatabaseBackend, column: impl ColumnTrait, names: &[String]) -> Condition {
    let listed = Condition::all().add(column.is_in(names));
    match backend {
        DatabaseBackend::MySql => listed.add(
            Expr::expr(bytes(column.into_expr()))
                .is_in(names.iter().map(|name| bytes(Expr::val(name.as_str())))),
        ),
        DatabaseBackend::Postgres | DatabaseBackend::Sqlite => listed,
        _ => unreachable!("no other database is supported"),
    }
}

/// `column` may start with `prefix`. `LIKE` reads a `_` or `%` of it as a
/// wildcard besides comparing by the collation, so the caller goes over the rows
/// itself.
pub fn may_start_with(column: impl ColumnTrait, prefix: &str) -> SimpleExpr {
    column.starts_with(prefix)
}

/// The database takes `column` for `name`: the row a unique index holds against
/// it, whether it has that very name or one the collation equates with it. The
/// caller tells the two apart.
pub fn taken_for(column: impl ColumnTrait, name: &str) -> SimpleExpr {
    column.eq(name)
}

/// `column` may be `name`, which is in lower case, but for its own capitals. On
/// MySQL the collation has its say as well, so the caller goes over the rows
/// itself.
pub fn may_be_in_any_case(column: impl ColumnTrait, name: &str) -> SimpleExpr {
    Expr::expr(Func::lower(column.into_expr())).eq(name)
}

/// [`may_be_in_any_case`] for a `LIKE` pattern in lower case.
pub fn may_be_like_in_any_case(column: impl ColumnTrait, pattern: &str) -> SimpleExpr {
    Expr::expr(Func::lower(column.into_expr())).like(pattern)
}

#[cfg(test)]
mod tests {
    use sea_orm::{DatabaseBackend, EntityTrait, QueryFilter, QueryTrait};

    use crate::entities::release;

    #[test]
    fn only_mysql_is_asked_for_the_bytes_and_keeps_the_comparison_of_the_index() {
        let sql = |backend| {
            release::Entity::find()
                .filter(super::eq(backend, release::Column::TagName, "v1"))
                .build(backend)
                .to_string()
        };
        assert!(
            sql(DatabaseBackend::MySql).ends_with(
                "WHERE `releases`.`tag_name` = 'v1' \
                 AND CAST(`releases`.`tag_name` AS BINARY) = CAST('v1' AS BINARY)"
            ),
            "{}",
            sql(DatabaseBackend::MySql)
        );
        for backend in [DatabaseBackend::Sqlite, DatabaseBackend::Postgres] {
            assert!(
                sql(backend).ends_with(r#"WHERE "releases"."tag_name" = 'v1'"#),
                "{}",
                sql(backend)
            );
        }

        let names = ["v1".to_string(), "v2".to_string()];
        let listed = release::Entity::find()
            .filter(super::is_in(
                DatabaseBackend::MySql,
                release::Column::TagName,
                &names,
            ))
            .build(DatabaseBackend::MySql)
            .to_string();
        assert!(
            listed.ends_with(
                "WHERE `releases`.`tag_name` IN ('v1', 'v2') \
                 AND CAST(`releases`.`tag_name` AS BINARY) \
                 IN (CAST('v1' AS BINARY), CAST('v2' AS BINARY))"
            ),
            "{listed}"
        );
    }
}
