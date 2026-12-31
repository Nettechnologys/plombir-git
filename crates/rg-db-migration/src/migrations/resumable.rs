//! Schema changes that can be repeated.
//!
//! MySQL commits every DDL statement by itself, so a migration interrupted
//! between two of them — or between the last one and its `seaql_migrations`
//! row — is started again from its first line on a schema that already has part
//! of its work. `CREATE TABLE` has `IF NOT EXISTS` for that. An index does not:
//! MySQL has no such clause, `sea-query` drops `if_not_exists()` for it without
//! a word, and the second run fails with `1061 Duplicate key name`. A column
//! has it nowhere portable.
//!
//! So ask the catalogue first. The same check lets a SQLite database that an
//! older release left half-migrated start again (see `sqlite_atomic` for why a
//! current one cannot get into that state).
//!
//! # A name is not a definition
//!
//! What is found has to be what the migration would have made; anything else
//! under the name stops the migration, which then stays unrecorded. Accepting
//! it would mark the change as applied on a schema that does not have it, and
//! no later start would look again.
//!
//! Compared are a column's type, nullability, default and — where the caller
//! asks for one — its reference and `ON DELETE` action, and an index's columns,
//! their order, direction and prefix lengths, its uniqueness, method and
//! predicate. A key the database counts up has a spelling of its own in each of
//! them, so compared are its type, that it is the primary key and that something
//! counts it. Three things are not, because there the catalogue can differ on a
//! database nobody touched:
//!
//! * a MySQL column's character set and collation: they are inherited from the
//!   table, and through it from the defaults of the server that created it;
//! * MySQL's display width of an integer, which 8.0.19 stopped reporting;
//! * SQLite's spelling of a type: `BIGINT` and `integer` are one type there, so
//!   the affinity is compared.
//!
//! # A name can be taken from another table
//!
//! PostgreSQL and SQLite have one set of index names for all tables, MySQL one of
//! foreign keys. A name taken there fails the statement that needs it, which on
//! MySQL is after the ones before it were committed. So a look for a table or an
//! index that finds none also asks whether its names are free.
//!
//! # Two shapes that look resumable and are not
//!
//! * `if has_table(t) { return }` in front of a `CREATE TABLE` *and* its
//!   indexes: the second run finds the table and never creates the indexes, so
//!   the constraint is silently missing for good;
//! * `if !has_column(c) { add c; create an index on c }`, for the same reason.

use sea_orm::{DatabaseBackend, Statement};
use sea_orm_migration::prelude::*;

/// Create `table`, unless it is already there.
pub(super) async fn create_table_if_absent(
    manager: &SchemaManager<'_>,
    table: &TableCreateStatement,
) -> Result<(), DbErr> {
    if has_this_table(manager, table).await? {
        return Ok(());
    }
    manager.create_table(table.clone()).await
}

/// Whether the database already has `table`: one of that name with every column
/// of it, as defined here and with its reference. Anything else of that name is
/// an error, and so is a foreign key of its own that another table has the name of.
pub(super) async fn has_this_table(
    manager: &SchemaManager<'_>,
    table: &TableCreateStatement,
) -> Result<bool, DbErr> {
    let Some(TableRef::Table(TableName(None, name), None)) = table.get_table_name() else {
        return Err(DbErr::Migration("a table without a name".to_owned()));
    };
    let name = name.to_string();
    if !manager.has_table(&name).await? {
        foreign_key_names_are_free(manager, table).await?;
        return Ok(false);
    }
    for column in table.get_columns() {
        let column_name = column.get_column_name();
        let found = if column.get_column_spec().auto_increment {
            has_counted_key(manager, &name, column).await?
        } else {
            let reference = reference_in(table, &column_name);
            has_column_with(manager, &name, column, reference.as_deref()).await?
        };
        if !found {
            return Err(taken(
                &format!("table `{name}`"),
                &format!("a table without `{column_name}`"),
                &format!("a table with `{column_name}`"),
            ));
        }
    }
    Ok(true)
}

/// Whether `table` has `column` as a primary key the database counts up, of the
/// type given here. Any other column of that name is an error: the server never says
/// what the next `id` is.
async fn has_counted_key(
    manager: &SchemaManager<'_>,
    table: &str,
    column: &ColumnDef,
) -> Result<bool, DbErr> {
    let backend = manager.get_database_backend();
    let name = column.get_column_name();
    let query = match backend {
        // Counted is the rowid under another name, and only that primary key has no
        // index: one of `BIGINT`, of two columns or `WITHOUT ROWID` does.
        DatabaseBackend::Sqlite => format!(
            "SELECT type, CASE WHEN pk = 0 THEN 'no' ELSE 'yes' END, \
                    CASE WHEN pk = 0 OR EXISTS (SELECT 1 FROM pragma_index_list('{table}') \
                                                WHERE origin = 'pk') THEN 'no' ELSE 'yes' END \
             FROM pragma_table_info('{table}') WHERE name = '{name}'"
        ),
        DatabaseBackend::Postgres => format!(
            "SELECT format_type(a.atttypid, a.atttypmod), \
                    CASE WHEN EXISTS (SELECT 1 FROM pg_index i \
                                      WHERE i.indrelid = a.attrelid AND i.indisprimary \
                                        AND i.indnatts = 1 AND i.indkey[0] = a.attnum) \
                         THEN 'yes' ELSE 'no' END, \
                    CASE WHEN a.attidentity IN ('a', 'd') \
                           OR pg_get_expr(d.adbin, d.adrelid) LIKE 'nextval(%' \
                         THEN 'yes' ELSE 'no' END \
             FROM pg_attribute a \
             JOIN pg_class c ON c.oid = a.attrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             WHERE n.nspname = current_schema() AND c.relname = '{table}' \
               AND a.attname = '{name}' AND NOT a.attisdropped"
        ),
        DatabaseBackend::MySql => format!(
            "SELECT c.COLUMN_TYPE, \
                    IF(c.COLUMN_KEY = 'PRI' \
                       AND (SELECT COUNT(*) FROM information_schema.STATISTICS s \
                            WHERE s.TABLE_SCHEMA = DATABASE() AND s.TABLE_NAME = '{table}' \
                              AND s.INDEX_NAME = 'PRIMARY') = 1, 'yes', 'no'), \
                    IF(c.EXTRA LIKE '%auto_increment%', 'yes', 'no') \
             FROM information_schema.COLUMNS c \
             WHERE c.TABLE_SCHEMA = DATABASE() AND c.TABLE_NAME = '{table}' \
               AND c.COLUMN_NAME = '{name}'"
        ),
        _ => unreachable!("no other database is supported"),
    };
    let Some(row) = read(manager, query).await?.into_iter().next() else {
        return Ok(false);
    };
    let is = |index| Ok::<_, DbErr>(text(&row, index)?.as_deref() == Some("yes"));
    let key = |data_type: &str, primary: bool, counted: bool| {
        format!(
            "{}{}{}",
            same_type(backend, data_type),
            if primary { " PRIMARY KEY" } else { "" },
            if counted { " AUTO_INCREMENT" } else { "" },
        )
    };
    let found = key(&text(&row, 0)?.unwrap_or_default(), is(1)?, is(2)?);
    let wanted = key(&written_type(backend, column), true, true);
    if found == wanted {
        return Ok(true);
    }
    Err(taken(
        &format!("column `{name}` of `{table}`"),
        &found,
        &wanted,
    ))
}

/// Refuse to go on when another table has a foreign key under the name of one of
/// `table`'s, which does not exist yet. Only MySQL has one set of these names for the
/// whole database.
async fn foreign_key_names_are_free(
    manager: &SchemaManager<'_>,
    table: &TableCreateStatement,
) -> Result<(), DbErr> {
    if manager.get_database_backend() != DatabaseBackend::MySql {
        return Ok(());
    }
    for key in table.get_foreign_key_create_stmts() {
        let Some(name) = key.get_foreign_key().get_name() else {
            continue;
        };
        let query = format!(
            "SELECT TABLE_NAME FROM information_schema.TABLE_CONSTRAINTS \
             WHERE CONSTRAINT_SCHEMA = DATABASE() AND CONSTRAINT_TYPE = 'FOREIGN KEY' \
               AND CONSTRAINT_NAME = '{name}'"
        );
        if let Some(row) = read(manager, query).await?.first() {
            let owner = text(row, 0)?.unwrap_or_default();
            return Err(taken(
                &format!("foreign key `{name}`"),
                &format!("a key of `{owner}`"),
                "a key of a table it creates",
            ));
        }
    }
    Ok(())
}

/// Refuse to go on when something else has the name of an index that `table` does not
/// have: PostgreSQL and SQLite have one set of these names for all tables. MySQL has
/// one for each.
async fn index_name_is_free(
    manager: &SchemaManager<'_>,
    table: &str,
    name: &str,
) -> Result<(), DbErr> {
    let query = match manager.get_database_backend() {
        DatabaseBackend::MySql => return Ok(()),
        DatabaseBackend::Sqlite => format!(
            "SELECT CASE type WHEN 'index' THEN 'an index on `' || tbl_name || '`' \
                              ELSE 'a ' || type END \
             FROM sqlite_master WHERE type IN ('index', 'table') \
               AND name = '{name}' COLLATE NOCASE"
        ),
        DatabaseBackend::Postgres => format!(
            "SELECT CASE WHEN t.relname IS NULL THEN 'something that is no index' \
                         ELSE 'an index on `' || t.relname::text || '`' END \
             FROM pg_class x \
             JOIN pg_namespace n ON n.oid = x.relnamespace \
             LEFT JOIN pg_index i ON i.indexrelid = x.oid \
             LEFT JOIN pg_class t ON t.oid = i.indrelid \
             WHERE n.nspname = current_schema() AND x.relname = '{name}'"
        ),
        _ => unreachable!("no other database is supported"),
    };
    match read(manager, query).await?.first() {
        Some(row) => Err(taken(
            &format!("name `{name}`"),
            &text(row, 0)?.unwrap_or_default(),
            &format!("an index on `{table}`"),
        )),
        None => Ok(()),
    }
}

/// What `table` makes `column` reference, in the words of [`references_of`].
fn reference_in(table: &TableCreateStatement, column: &str) -> Option<String> {
    let key = table
        .get_foreign_key_create_stmts()
        .iter()
        .map(ForeignKeyCreateStatement::get_foreign_key)
        .find(|key| key.get_columns() == [column])?;
    let Some(TableRef::Table(TableName(None, parent), None)) = key.get_ref_table() else {
        return None;
    };
    let action = match key.get_on_delete() {
        Some(ForeignKeyAction::Cascade) => "CASCADE",
        Some(ForeignKeyAction::SetNull) => "SET NULL",
        Some(ForeignKeyAction::SetDefault) => "SET DEFAULT",
        Some(ForeignKeyAction::Restrict) => "RESTRICT",
        Some(ForeignKeyAction::NoAction) | None => "NO ACTION",
        Some(_) => unreachable!("SQL has no other action"),
    };
    Some(format!(
        "{parent}({}) ON DELETE {action}",
        key.get_ref_columns().join(", ")
    ))
}

/// Create `index` as `name` on `table`, unless the table already has it.
pub(super) async fn create_index_if_absent<T>(
    manager: &SchemaManager<'_>,
    table: T,
    name: &str,
    mut index: IndexCreateStatement,
) -> Result<(), DbErr>
where
    T: IntoIden,
{
    let table = table.into_iden();
    let index = index.name(name).table(table.clone()).to_owned();
    if has_this_index(manager, &table.to_string(), name, &index).await? {
        return Ok(());
    }
    manager.create_index(index).await
}

/// Whether `table` already has `index` under `name`, as defined here. An index
/// of that name with another definition is an error, and so is one on another table
/// where the database would not let both be.
///
/// A migration of several tables asks for all of them before it changes the
/// first: MySQL would keep the changes made before a refusal.
pub(super) async fn has_this_index(
    manager: &SchemaManager<'_>,
    table: &str,
    name: &str,
    index: &IndexCreateStatement,
) -> Result<bool, DbErr> {
    let Some(found) = index_definition(manager, table, name).await? else {
        index_name_is_free(manager, table, name).await?;
        return Ok(false);
    };
    let index = index.clone().name(name).table(Alias::new(table)).to_owned();
    let wanted = index_shape(&manager.get_database_backend().build(&index).sql);
    let found = index_shape(&found);
    if found == wanted {
        return Ok(true);
    }
    Err(taken(
        &format!("index `{name}` on `{table}`"),
        &found,
        &wanted,
    ))
}

/// Add `column` to `table`, unless the table already has it.
pub(super) async fn add_column_if_absent<T>(
    manager: &SchemaManager<'_>,
    table: T,
    column: &mut ColumnDef,
) -> Result<(), DbErr>
where
    T: IntoIden,
{
    let table = table.into_iden();
    if has_this_column(manager, &table.to_string(), column, None).await? {
        return Ok(());
    }
    manager
        .alter_table(Table::alter().table(table).add_column(column).to_owned())
        .await
}

/// Drop the index `name` of `table`, unless it is gone. For a `down`, which starts
/// again from its first line as well when it was cut off.
pub(super) async fn drop_index_if_present<T>(
    manager: &SchemaManager<'_>,
    table: T,
    name: &str,
) -> Result<(), DbErr>
where
    T: IntoIden,
{
    let table = table.into_iden();
    if !manager.has_index(table.to_string(), name).await? {
        return Ok(());
    }
    manager
        .drop_index(Index::drop().name(name).table(table).to_owned())
        .await
}

/// [`drop_index_if_present`] for the `column` of `table`.
pub(super) async fn drop_column_if_present<T, C>(
    manager: &SchemaManager<'_>,
    table: T,
    column: C,
) -> Result<(), DbErr>
where
    T: IntoIden,
    C: IntoIden,
{
    let (table, column) = (table.into_iden(), column.into_iden());
    if !manager
        .has_column(table.to_string(), column.to_string())
        .await?
    {
        return Ok(());
    }
    manager
        .alter_table(Table::alter().table(table).drop_column(column).to_owned())
        .await
}

/// Whether `table` already has `column`, as defined here. A column of that name
/// with another definition is an error.
///
/// With `follows`, the column also has to be deleted together with the row of
/// that table whose `id` it holds.
pub(super) async fn has_this_column(
    manager: &SchemaManager<'_>,
    table: &str,
    column: &ColumnDef,
    follows: Option<&str>,
) -> Result<bool, DbErr> {
    let reference = follows.map(|parent| format!("{parent}(id) ON DELETE CASCADE"));
    has_column_with(manager, table, column, reference.as_deref()).await
}

/// Whether `table` already has `column`, as defined here and with `reference`,
/// such as `users(id) ON DELETE SET NULL`. Anything else of that name is an
/// error.
pub(super) async fn has_column_with(
    manager: &SchemaManager<'_>,
    table: &str,
    column: &ColumnDef,
    reference: Option<&str>,
) -> Result<bool, DbErr> {
    let backend = manager.get_database_backend();
    let name = column.get_column_name();
    let Some(mut found) = column_shape_of(manager, table, &name).await? else {
        return Ok(false);
    };
    let mut wanted = wanted_column_shape(backend, column);
    if let Some(reference) = reference {
        let references = references_of(manager, table, &name).await?;
        if !references.iter().any(|found| found == reference) {
            found.push_str(" with ");
            found.push_str(if references.is_empty() {
                "no reference"
            } else {
                "a reference to "
            });
            found.push_str(&references.join(", "));
            wanted.push_str(" with a reference to ");
            wanted.push_str(reference);
        }
    }
    if found == wanted {
        return Ok(true);
    }
    Err(taken(
        &format!("column `{name}` of `{table}`"),
        &found,
        &wanted,
    ))
}

pub(super) fn taken(what: &str, found: &str, wanted: &str) -> DbErr {
    DbErr::Migration(format!(
        "the {what} already exists as `{found}`, where this migration makes it `{wanted}`. It is \
         left as it is and the migration is not recorded as applied: correct or drop it, then \
         start again"
    ))
}

// ── Columns ─────────────────────────────────────────────────────────────────

fn shape(data_type: &str, required: bool, default: Option<String>) -> String {
    let mut shape = format!("{data_type} {}", if required { "NOT NULL" } else { "NULL" });
    if let Some(default) = default {
        shape.push_str(" DEFAULT ");
        shape.push_str(&default);
    }
    shape
}

/// The type `column` is written with.
fn written_type(backend: DatabaseBackend, column: &ColumnDef) -> String {
    let mut data_type = String::new();
    if let Some(column_type) = column.get_column_type() {
        match backend {
            DatabaseBackend::Sqlite => {
                SqliteQueryBuilder.prepare_column_type(column_type, &mut data_type)
            }
            DatabaseBackend::Postgres => {
                PostgresQueryBuilder.prepare_column_type(column_type, &mut data_type)
            }
            DatabaseBackend::MySql => {
                MysqlQueryBuilder.prepare_column_type(column_type, &mut data_type)
            }
            _ => unreachable!("no other database is supported"),
        };
    }
    data_type
}

fn wanted_column_shape(backend: DatabaseBackend, column: &ColumnDef) -> String {
    let data_type = written_type(backend, column);
    let spec = column.get_column_spec();
    let required = spec.nullable == Some(false);
    let default = spec.default.as_ref().and_then(|value| {
        let select = Query::select()
            .expr(value.clone())
            .to_string(SqliteQueryBuilder);
        default_in_sql(select.trim_start_matches("SELECT "))
    });
    shape(&same_type(backend, &data_type), required, default)
}

/// The definition the catalogue gives `table.column`, or `None` without one.
async fn column_shape_of(
    manager: &SchemaManager<'_>,
    table: &str,
    column: &str,
) -> Result<Option<String>, DbErr> {
    let backend = manager.get_database_backend();
    let query = match backend {
        DatabaseBackend::Sqlite => format!(
            "SELECT type, CASE \"notnull\" WHEN 0 THEN 'NULL' ELSE 'NOT NULL' END, dflt_value \
             FROM pragma_table_info('{table}') WHERE name = '{column}'"
        ),
        DatabaseBackend::Postgres => format!(
            "SELECT format_type(a.atttypid, a.atttypmod), \
                    CASE WHEN a.attnotnull THEN 'NOT NULL' ELSE 'NULL' END, \
                    pg_get_expr(d.adbin, d.adrelid) \
             FROM pg_attribute a \
             JOIN pg_class c ON c.oid = a.attrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             WHERE n.nspname = current_schema() AND c.relname = '{table}' \
               AND a.attname = '{column}' AND NOT a.attisdropped"
        ),
        // Only an expression is SQL here; any other default is the bare value.
        // MariaDB writes all of them as SQL, and MySQL 5.7 does not mark the
        // one expression it has.
        DatabaseBackend::MySql => format!(
            "SELECT COLUMN_TYPE, IF(IS_NULLABLE = 'YES', 'NULL', 'NOT NULL'), COLUMN_DEFAULT, \
                    IF(VERSION() LIKE '%MariaDB%' OR EXTRA LIKE '%DEFAULT_GENERATED%' \
                       OR (DATA_TYPE IN ('timestamp', 'datetime') \
                           AND COLUMN_DEFAULT LIKE 'CURRENT_TIMESTAMP%'), 'SQL', 'VALUE') \
             FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}' \
               AND COLUMN_NAME = '{column}'"
        ),
        _ => unreachable!("no other database is supported"),
    };
    let Some(row) = read(manager, query).await?.into_iter().next() else {
        return Ok(None);
    };
    let data_type = text(&row, 0)?.unwrap_or_default();
    let required = text(&row, 1)?.as_deref() == Some("NOT NULL");
    let default = text(&row, 2)?;
    let is_value = backend == DatabaseBackend::MySql && text(&row, 3)?.as_deref() == Some("VALUE");
    let default = if is_value {
        default.as_deref().map(literal)
    } else {
        default.as_deref().and_then(default_in_sql)
    };
    Ok(Some(shape(
        &same_type(backend, &data_type),
        required,
        default,
    )))
}

/// What `table.column` references, as `parent(column) ON DELETE action`.
async fn references_of(
    manager: &SchemaManager<'_>,
    table: &str,
    column: &str,
) -> Result<Vec<String>, DbErr> {
    let query = match manager.get_database_backend() {
        DatabaseBackend::Sqlite => format!(
            "SELECT \"table\" || '(' || COALESCE(\"to\", 'id') || ') ON DELETE ' || on_delete \
             FROM pragma_foreign_key_list('{table}') WHERE \"from\" = '{column}'"
        ),
        DatabaseBackend::Postgres => format!(
            "SELECT p.relname::text || '(' || pa.attname::text || ') ON DELETE ' || \
                    CASE k.confdeltype WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' \
                         WHEN 'd' THEN 'SET DEFAULT' WHEN 'r' THEN 'RESTRICT' \
                         ELSE 'NO ACTION' END \
             FROM pg_constraint k \
             JOIN pg_class c ON c.oid = k.conrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = k.conkey[1] \
             JOIN pg_class p ON p.oid = k.confrelid \
             JOIN pg_attribute pa ON pa.attrelid = k.confrelid AND pa.attnum = k.confkey[1] \
             WHERE k.contype = 'f' AND array_length(k.conkey, 1) = 1 \
               AND n.nspname = current_schema() AND c.relname = '{table}' \
               AND a.attname = '{column}'"
        ),
        DatabaseBackend::MySql => format!(
            "SELECT CONCAT(k.REFERENCED_TABLE_NAME, '(', k.REFERENCED_COLUMN_NAME, \
                           ') ON DELETE ', r.DELETE_RULE) \
             FROM information_schema.KEY_COLUMN_USAGE k \
             JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
               ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA \
              AND r.TABLE_NAME = k.TABLE_NAME AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
             WHERE k.TABLE_SCHEMA = DATABASE() AND k.TABLE_NAME = '{table}' \
               AND k.COLUMN_NAME = '{column}'"
        ),
        _ => unreachable!("no other database is supported"),
    };
    let mut references = Vec::new();
    for row in read(manager, query).await? {
        references.extend(text(&row, 0)?);
    }
    Ok(references)
}

/// One spelling for each type a database can report in several.
fn same_type(backend: DatabaseBackend, data_type: &str) -> String {
    let mut data_type = data_type.trim().to_ascii_lowercase();
    if backend == DatabaseBackend::MySql {
        // `information_schema` has the character set in columns of its own.
        if let Some(end) = data_type.find(" character set ") {
            data_type.truncate(end);
        }
    }
    match backend {
        // https://www.sqlite.org/datatype3.html#determination_of_column_affinity
        DatabaseBackend::Sqlite => {
            let holds = |part: &str| data_type.contains(part);
            if holds("int") {
                "INTEGER"
            } else if holds("char") || holds("clob") || holds("text") {
                "TEXT"
            } else if holds("blob") || data_type.is_empty() {
                "BLOB"
            } else if holds("real") || holds("floa") || holds("doub") {
                "REAL"
            } else {
                "NUMERIC"
            }
            .to_owned()
        }
        DatabaseBackend::Postgres => match data_type.strip_prefix("character varying") {
            Some(length) => format!("varchar{length}"),
            None if data_type == "boolean" => "bool".to_owned(),
            None => data_type,
        },
        DatabaseBackend::MySql => match data_type.split_once('(') {
            Some((integer, width)) if integer.ends_with("int") => {
                let modifiers = width.split_once(')').map_or("", |(_, rest)| rest);
                format!("{integer}{modifiers}")
            }
            _ if data_type == "bool" || data_type == "boolean" => "tinyint".to_owned(),
            _ => data_type,
        },
        _ => unreachable!("no other database is supported"),
    }
}

/// One spelling for a default written in SQL, or `None` for `NULL`, which is the
/// same as having none.
///
/// Every literal comes out in quotes, a number and a boolean too: what `0` and
/// `'0'` leave in a column is up to the column's type, and that is compared
/// beside it. What is not a literal stays bare, so the text `'NULL'` is never
/// taken for the absence of a default, nor `'now()'` for a call.
fn default_in_sql(sql: &str) -> Option<String> {
    let mut sql = sql.trim();
    while let Some(inner) = sql.strip_prefix('(').and_then(|sql| sql.strip_suffix(')')) {
        sql = inner.trim();
    }
    if let Some((text, rest)) = quoted(sql) {
        return Some(if is_a_cast(rest) {
            literal(&text)
        } else {
            sql.to_owned()
        });
    }
    let value = match sql.split_once("::") {
        Some((value, _)) if is_a_cast(&sql[value.len()..]) => value.trim(),
        _ => sql,
    };
    let is_number = |value: &str| {
        let digits = value.strip_prefix('-').unwrap_or(value);
        digits.starts_with(|first: char| first.is_ascii_digit())
            && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
    };
    match value.to_ascii_lowercase().as_str() {
        "null" => None,
        "false" => Some(literal("0")),
        "true" => Some(literal("1")),
        value if is_number(value) => Some(literal(value)),
        expression => Some(expression.to_owned()),
    }
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The text of the string literal `sql` starts with, and what follows it.
fn quoted(sql: &str) -> Option<(String, &str)> {
    let mut rest = sql.strip_prefix('\'')?;
    let mut text = String::new();
    loop {
        let (before, after) = rest.split_once('\'')?;
        text.push_str(before);
        rest = match after.strip_prefix('\'') {
            Some(after) => after,
            None => return Some((text, after)),
        };
        text.push('\'');
    }
}

/// Whether `sql`, found after a value, is nothing or the type PostgreSQL notes
/// down there: `::character varying(20)`.
fn is_a_cast(sql: &str) -> bool {
    let sql = sql.trim();
    sql.is_empty()
        || (sql.starts_with("::")
            && sql
                .chars()
                .all(|c| c.is_alphanumeric() || " :()[],._\"".contains(c)))
}

// ── Indexes ─────────────────────────────────────────────────────────────────

/// The statement that makes `table`'s index `name`, or `None` without one.
/// SQLite and PostgreSQL keep it; on MySQL it is put together.
pub(super) async fn index_definition(
    manager: &SchemaManager<'_>,
    table: &str,
    name: &str,
) -> Result<Option<String>, DbErr> {
    let query = match manager.get_database_backend() {
        DatabaseBackend::Sqlite => format!(
            "SELECT COALESCE(sql, 'CREATE UNIQUE INDEX automatic ON {table} (automatic)') \
             FROM sqlite_master \
             WHERE type = 'index' AND tbl_name = '{table}' AND name = '{name}'"
        ),
        DatabaseBackend::Postgres => format!(
            "SELECT pg_get_indexdef(i.indexrelid) || \
                    CASE WHEN i.indisvalid THEN '' ELSE ' INVALID' END \
             FROM pg_index i \
             JOIN pg_class x ON x.oid = i.indexrelid \
             JOIN pg_class c ON c.oid = i.indrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relname = '{table}' \
               AND x.relname = '{name}'"
        ),
        DatabaseBackend::MySql => format!(
            "SELECT CONCAT('CREATE ', IF(MAX(NON_UNIQUE) = 0, 'UNIQUE ', ''), \
                           'INDEX {name} ON {table} (', \
                           GROUP_CONCAT(CONCAT(COALESCE(COLUMN_NAME, 'expression'), \
                                               IF(SUB_PART IS NULL, '', \
                                                  CONCAT('(', SUB_PART, ')')), \
                                               IF(`COLLATION` = 'D', ' DESC', '')) \
                                        ORDER BY SEQ_IN_INDEX SEPARATOR ', '), ')', \
                           IF(MAX(INDEX_TYPE) = 'BTREE', '', CONCAT(' ', MAX(INDEX_TYPE)))) \
             FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}' \
               AND INDEX_NAME = '{name}' \
             HAVING COUNT(*) > 0"
        ),
        _ => unreachable!("no other database is supported"),
    };
    match read(manager, query).await?.first() {
        Some(row) => text(row, 0),
        None => Ok(None),
    }
}

/// What a `CREATE INDEX` makes, in one spelling: `UNIQUE (a, b DESC)`.
pub(super) fn index_shape(statement: &str) -> String {
    let statement = statement
        .replace(['"', '`', '[', ']', ';'], "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
        .replacen(" using btree", "", 1);
    let unique = statement.starts_with("create unique ");
    let on_table = statement
        .split_once(" on ")
        .map_or(statement.as_str(), |(_, rest)| rest);
    let made = on_table
        .find([' ', '('])
        .map_or("", |end| on_table[end..].trim_start())
        .replace(" (", "(")
        .replace("( ", "(")
        .replace(" )", ")")
        .replace(" ,", ",")
        .replace(", ", ",")
        .replace(" asc,", ",")
        .replace(" asc)", ")")
        .replace(',', ", ");
    // PostgreSQL puts the predicate of a partial index in parentheses.
    let made = match made.split_once(" where(") {
        Some((columns, predicate)) if predicate.ends_with(')') => {
            format!("{columns} where {}", &predicate[..predicate.len() - 1])
        }
        _ => made,
    };
    format!("{}{made}", if unique { "UNIQUE " } else { "" })
}

// ── The catalogue ───────────────────────────────────────────────────────────

pub(super) async fn read(
    manager: &SchemaManager<'_>,
    query: String,
) -> Result<Vec<sea_orm::QueryResult>, DbErr> {
    manager
        .get_connection()
        .query_all_raw(Statement::from_string(
            manager.get_database_backend(),
            query,
        ))
        .await
}

/// A catalogue value as text. MySQL hands some of them over as bytes.
pub(super) fn text(row: &sea_orm::QueryResult, index: usize) -> Result<Option<String>, DbErr> {
    row.try_get_by_index::<Option<String>>(index).or_else(|_| {
        Ok(row
            .try_get_by_index::<Option<Vec<u8>>>(index)?
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The left side is what `sea-query` writes, the right side what the
    /// database answers once it has run it.
    #[test]
    fn a_type_is_the_same_in_every_spelling() {
        use DatabaseBackend::{MySql, Postgres, Sqlite};
        for (backend, written, answered) in [
            (Postgres, "varchar(20)", "character varying(20)"),
            (Postgres, "varchar", "character varying"),
            (Postgres, "bool", "boolean"),
            (Postgres, "bigint", "bigint"),
            (MySql, "bool", "tinyint(1)"),
            (MySql, "bigint", "bigint(20)"),
            (MySql, "int", "int"),
            (MySql, "varchar(255)", "varchar(255)"),
            (
                MySql,
                "varchar(255) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_as_cs",
                "varchar(255)",
            ),
            (Sqlite, "bigint", "INTEGER"),
            (Sqlite, "timestamp_with_timezone_text", "TEXT"),
        ] {
            assert_eq!(same_type(backend, written), same_type(backend, answered));
        }
        for (backend, one, other) in [
            (Postgres, "varchar(20)", "character varying(255)"),
            (Postgres, "bigint", "integer"),
            (MySql, "bigint", "bigint(20) unsigned"),
            (MySql, "varchar(20)", "varchar(255)"),
            (
                MySql,
                "varchar(20) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_as_cs",
                "varchar(255)",
            ),
            (Sqlite, "bigint", "varchar"),
        ] {
            assert_ne!(same_type(backend, one), same_type(backend, other));
        }
    }

    #[test]
    fn a_literal_is_compared_by_its_text() {
        for (sql, text) in [
            ("'local'", "'local'"),
            ("'local'::character varying", "'local'"),
            ("('local')", "'local'"),
            ("'0'::bigint", "'0'"),
            ("0", "'0'"),
            ("(-1)", "'-1'"),
            ("FALSE", "'0'"),
            ("true", "'1'"),
            ("'it''s'", "'it''s'"),
            ("''", "''"),
        ] {
            assert_eq!(default_in_sql(sql).as_deref(), Some(text), "{sql}");
        }
    }

    #[test]
    fn only_a_bare_null_is_no_default() {
        for sql in ["NULL", "null", " (NULL) ", "NULL::character varying"] {
            assert_eq!(default_in_sql(sql), None, "{sql}");
        }
        for (sql, kept) in [
            ("'NULL'", "'NULL'"),
            ("'null'::text", "'null'"),
            ("'a::b'", "'a::b'"),
            ("'a::b'::character varying(20)", "'a::b'"),
            ("'''local'''", "'''local'''"),
            ("'now()'", "'now()'"),
            ("now()", "now()"),
            ("CURRENT_TIMESTAMP", "current_timestamp"),
            ("'a' || 'b'", "'a' || 'b'"),
        ] {
            assert_eq!(default_in_sql(sql).as_deref(), Some(kept), "{sql}");
        }
    }

    #[test]
    fn an_index_is_the_same_in_every_spelling() {
        for spelled in [
            r#"CREATE UNIQUE INDEX IF NOT EXISTS "u" ON "t" ("a", "position")"#,
            r#"CREATE UNIQUE INDEX u ON public.t USING btree (a, "position")"#,
            "CREATE UNIQUE INDEX `u` ON `t` (`a` ASC, `position`)",
            "CREATE UNIQUE INDEX u\n  ON t(a,position);",
        ] {
            assert_eq!(index_shape(spelled), "UNIQUE (a, position)", "{spelled}");
        }
        assert_eq!(
            index_shape("CREATE UNIQUE INDEX `k` ON `t` (`blob_key` (768))"),
            index_shape("CREATE UNIQUE INDEX k ON t (blob_key(768))"),
        );
        assert_eq!(
            index_shape(r#"CREATE INDEX "p" ON "t" ("a") WHERE "gone" IS NOT NULL"#),
            index_shape("CREATE INDEX p ON public.t USING btree (a) WHERE (gone IS NOT NULL)"),
        );
        for other in [
            "CREATE INDEX u ON t (a, position)",
            "CREATE UNIQUE INDEX u ON t (position, a)",
            "CREATE UNIQUE INDEX u ON t (a, position DESC)",
            "CREATE UNIQUE INDEX u ON t (a(10), position)",
            "CREATE UNIQUE INDEX u ON t (a, position) WHERE a > 0",
            "CREATE UNIQUE INDEX u ON public.t USING hash (a, position)",
            "CREATE UNIQUE INDEX u ON public.t USING btree (a, position) INVALID",
        ] {
            assert_ne!(index_shape(other), "UNIQUE (a, position)", "{other}");
        }
    }
}
