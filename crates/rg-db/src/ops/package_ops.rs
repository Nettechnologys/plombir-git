use crate::entities::{package, package::Entity as Package, package_registry};
use crate::exact;
use crate::package_name_key::package_name_key;
use sea_orm::*;

/// Create a new package entry. A name the registry has under another spelling
/// is a unique violation, like the name itself.
pub async fn create(
    db: &DatabaseConnection,
    registry_id: i64,
    owner_id: i64,
    name: &str,
    description: Option<&str>,
    homepage: Option<&str>,
    repository_url: Option<&str>,
) -> Result<package::Model, DbErr> {
    use package::ActiveModel;
    let now = chrono::Utc::now();
    let registry = registry(db, registry_id).await?;

    let pkg = ActiveModel {
        id: sea_orm::NotSet,
        package_registry_id: Set(registry_id),
        owner_id: Set(owner_id),
        name: Set(name.to_string()),
        protocol_name_key: Set(Some(package_name_key(&registry.package_type, name))),
        description: Set(description.map(|s| s.to_string())),
        homepage: Set(homepage.map(|s| s.to_string())),
        repository_url: Set(repository_url.map(|s| s.to_string())),
        is_public: Set(true),
        download_count: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
    };

    pkg.insert(db).await
}

async fn registry(
    db: &DatabaseConnection,
    registry_id: i64,
) -> Result<package_registry::Model, DbErr> {
    package_registry::Entity::find_by_id(registry_id)
        .one(db)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound(format!("package registry {registry_id}")))
}

/// Ensure the package `name` exists in a registry (get-or-create), under
/// whatever spelling it was first published.
///
/// Same shape, and same reason, as `package_registry_ops::find_or_create`: the
/// lookup and the insert are separate statements, and the name's protocol key is
/// UNIQUE in the registry. Two CI jobs publishing *different
/// versions of the same new package* — the ordinary case, not an exotic one —
/// both read `None` and both insert; the loser would get a 5xx on a request
/// that contradicts nothing.
///
/// The loser adopts the winner's row. The descriptive columns are deliberately
/// left as the winner wrote them: the existing-row branch does not rewrite them
/// either, so a package's description belongs to whoever published it first and
/// a race does not change that. The version row written afterwards is where a
/// genuine conflict lives, and that one is still reported (409).
pub async fn find_or_create(
    db: &DatabaseConnection,
    registry_id: i64,
    owner_id: i64,
    name: &str,
    description: Option<&str>,
    homepage: Option<&str>,
    repository_url: Option<&str>,
) -> Result<package::Model, DbErr> {
    let registry = registry(db, registry_id).await?;
    let found = || async {
        Ok::<_, DbErr>(
            find_every_spelling(db, &registry, name)
                .await?
                .into_iter()
                .next(),
        )
    };
    if let Some(existing) = found().await? {
        return Ok(existing);
    }

    match create(
        db,
        registry_id,
        owner_id,
        name,
        description,
        homepage,
        repository_url,
    )
    .await
    {
        Ok(created) => Ok(created),
        Err(error) if crate::is_unique_violation(&error) => {
            match found().await? {
                Some(winner) => Ok(winner),
                // Not there after all, so the collision was on some other
                // constraint. Report the original failure.
                None => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

/// Find a package by registry and name, as written.
pub async fn find_by_registry_and_name(
    db: &DatabaseConnection,
    registry_id: i64,
    name: &str,
) -> Result<Option<package::Model>, DbErr> {
    Package::find()
        .filter(package::Column::PackageRegistryId.eq(registry_id))
        .filter(exact::eq(
            db.get_database_backend(),
            package::Column::Name,
            name,
        ))
        .one(db)
        .await
}

/// The package `name` of a registry under every spelling its protocol takes for
/// the same: the one spelled `name` first, then the one that holds the key,
/// then the oldest.
///
/// More than one only where the registry had several before names had keys; see
/// [`package::Model::protocol_name_key`].
pub async fn find_every_spelling(
    db: &DatabaseConnection,
    registry: &package_registry::Model,
    name: &str,
) -> Result<Vec<package::Model>, DbErr> {
    let key = package_name_key(&registry.package_type, name);
    let mut found: Vec<package::Model> = Package::find()
        .filter(package::Column::PackageRegistryId.eq(registry.id))
        .filter(
            Condition::any()
                .add(exact::eq(
                    db.get_database_backend(),
                    package::Column::ProtocolNameKey,
                    &key,
                ))
                .add(package::Column::ProtocolNameKey.is_null()),
        )
        .all(db)
        .await?;
    found.retain(|package| {
        package.protocol_name_key.is_some()
            || package_name_key(&registry.package_type, &package.name) == key
    });
    found.sort_by_key(|package| {
        (
            package.name != name,
            package.protocol_name_key.is_none(),
            package.id,
        )
    });
    Ok(found)
}

/// Take a package's row for the rest of `transaction`.
///
/// What clients are told about a package is spread over its versions, their
/// files and its tags. Whatever changes one of them takes this row first, so a
/// transaction that has it reads the package as it will be when it commits.
///
/// It is an `UPDATE` rather than a `SELECT .. FOR UPDATE`, which SQLite does
/// not have: as the first statement it takes SQLite's writer slot before
/// anything is read, and on MySQL it comes before the snapshot of the reads.
/// A package that is gone is left for those reads to find.
pub async fn lock(transaction: &DatabaseTransaction, id: i64) -> Result<(), DbErr> {
    Package::update_many()
        .col_expr(
            package::Column::UpdatedAt,
            sea_query::Expr::col(package::Column::UpdatedAt).into(),
        )
        .filter(package::Column::Id.eq(id))
        .exec(transaction)
        .await?;
    Ok(())
}

/// Refresh the package-level metadata carried by a newly published version.
///
/// Missing fields deliberately stay untouched: package manifests commonly omit
/// optional metadata, and publishing one of those versions must not erase the
/// last value the package did provide.
pub async fn update_metadata(
    db: &DatabaseConnection,
    id: i64,
    description: Option<&str>,
    homepage: Option<&str>,
    repository_url: Option<&str>,
) -> Result<(), DbErr> {
    if description.is_none() && homepage.is_none() && repository_url.is_none() {
        return Ok(());
    }

    let mut package = package::ActiveModel {
        id: Unchanged(id),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    };
    if let Some(description) = description {
        package.description = Set(Some(description.to_string()));
    }
    if let Some(homepage) = homepage {
        package.homepage = Set(Some(homepage.to_string()));
    }
    if let Some(repository_url) = repository_url {
        package.repository_url = Set(Some(repository_url.to_string()));
    }

    package.update(db).await?;
    Ok(())
}

/// List all packages in a registry.
pub async fn list_by_registry(
    db: &DatabaseConnection,
    registry_id: i64,
) -> Result<Vec<package::Model>, DbErr> {
    Package::find()
        .filter(package::Column::PackageRegistryId.eq(registry_id))
        .order_by_asc(package::Column::Name)
        .all(db)
        .await
}

/// Increment download count.
pub async fn increment_download_count(db: &DatabaseConnection, id: i64) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    db.execute(Statement::from_sql_and_values(
        backend,
        crate::prepare_sql(
            backend,
            "UPDATE packages SET download_count = download_count + 1 WHERE id = ?",
        ),
        [Value::from(id)],
    ))
    .await?;
    Ok(())
}
