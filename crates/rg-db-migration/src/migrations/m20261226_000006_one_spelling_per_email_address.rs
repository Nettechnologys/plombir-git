//! Rewrite account addresses into the one spelling they are looked up in
//! (card_c478c7987695, see [`crate::email_address`]).
//!
//! Addresses used to be compared byte for byte, so one mailbox could hold
//! several accounts. From this release on an address is stored bare and in
//! lower case, and looked up the same way.
//!
//! ## What happens to accounts that share a mailbox
//!
//! Nothing is merged, and nobody loses an account. One of them holds the
//! address from now on: the one already spelled that way, else one that proved
//! the address, else the oldest. The others keep the spelling they have. They
//! still sign in by username, or by typing the address exactly as they
//! registered it. Every one of them is named in the log and gets a
//! `user.email_shared` row in `audit_log`, for an administrator to settle by
//! hand. Neither repeats the address: the log is read by more people than the
//! list of accounts is.
//!
//! An address no bare one can be read out of is left alone and counted.
//!
//! ## What is written along with an address
//!
//! * `notification_deliveries.destination_hash` — a queued mail is dropped as
//!   "destination changed" when it no longer matches the account's address, and
//!   a security warning must not be lost to an upgrade.
//! * `email_confirmations.email` — a link mailed before the upgrade is compared
//!   with the account's address, or becomes one, when it is followed.
//!
//! Idempotent: an address in its final spelling is not touched again, and all
//! of it commits together. `down` takes nothing back: the old spellings are not
//! kept, and the previous release reads the new ones.

use std::collections::{BTreeMap, HashSet};

use sea_orm::{ConnectionTrait, DbErr, TransactionTrait};
use sea_orm_migration::prelude::*;
use sha2::{Digest, Sha256};

use crate::email_address::{canonical_email, email_lookup_key};

pub const NAME: &str = "m20261226_000006_one_spelling_per_email_address";

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        NAME
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let txn = manager.get_connection().begin().await?;
        let settled = settle_addresses(&txn).await?;
        txn.commit().await?;
        if settled.rewritten > 0 {
            tracing::info!(
                accounts = settled.rewritten,
                "account email addresses rewritten in lower case, without a name around them"
            );
        }
        if settled.unreadable > 0 {
            tracing::warn!(
                accounts = settled.unreadable,
                "accounts whose email address is not a plain address were left as they are"
            );
        }
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}

/// What [`settle_addresses`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Settled {
    /// Accounts whose address was rewritten.
    pub rewritten: u64,
    /// Accounts left with another spelling of an address somebody else holds.
    pub shared: u64,
    /// Accounts whose address is no address.
    pub unreadable: u64,
}

struct Account {
    id: i64,
    username: String,
    email: String,
}

fn alias(name: &str) -> Alias {
    Alias::new(name)
}

/// Apart from the migration so it can be run against a server database that
/// has already been migrated.
pub(crate) async fn settle_addresses<C: ConnectionTrait>(db: &C) -> Result<Settled, DbErr> {
    let backend = db.get_database_backend();
    let mut proved = HashSet::new();
    for row in db
        .query_all_raw(
            backend.build(
                Query::select()
                    .column(alias("id"))
                    .from(alias("users"))
                    .and_where(Expr::col(alias("email_verified_at")).is_not_null()),
            ),
        )
        .await?
    {
        proved.insert(row.try_get::<i64>("", "id")?);
    }

    let mut settled = Settled::default();
    let mut mailboxes: BTreeMap<String, Vec<Account>> = BTreeMap::new();
    for row in db
        .query_all_raw(
            backend.build(
                Query::select()
                    .columns([alias("id"), alias("username"), alias("email")])
                    .from(alias("users"))
                    .order_by(alias("id"), Order::Asc),
            ),
        )
        .await?
    {
        let account = Account {
            id: row.try_get("", "id")?,
            username: row.try_get("", "username")?,
            email: row.try_get("", "email")?,
        };
        match canonical_email(&email_lookup_key(&account.email)) {
            Some(address) => mailboxes.entry(address).or_default().push(account),
            None => settled.unreadable += 1,
        }
    }

    for (address, accounts) in mailboxes {
        // Accounts come oldest first, and `position` takes the first match.
        let holder = accounts
            .iter()
            .position(|account| account.email == address)
            .or_else(|| {
                accounts
                    .iter()
                    .position(|account| proved.contains(&account.id))
            })
            .unwrap_or(0);
        let holder_id = accounts[holder].id;
        for account in &accounts {
            if account.id != holder_id {
                report_shared(db, account, holder_id).await?;
                settled.shared += 1;
            }
        }
        let holder = &accounts[holder];
        if holder.email == address {
            continue;
        }
        // The column's own collation may call two addresses equal that this
        // code does not — accents, on MySQL. That is a mailbox shared as far
        // as the UNIQUE index is concerned, and hitting it would stop the
        // upgrade.
        if let Some(other) = other_account_at(db, &address, holder_id).await? {
            report_shared(db, holder, other).await?;
            settled.shared += 1;
            continue;
        }
        rewrite(db, holder, &address).await?;
        settled.rewritten += 1;
    }
    rewrite_pending_links(db).await?;
    Ok(settled)
}

async fn other_account_at<C: ConnectionTrait>(
    db: &C,
    address: &str,
    not: i64,
) -> Result<Option<i64>, DbErr> {
    db.query_one_raw(
        db.get_database_backend().build(
            Query::select()
                .column(alias("id"))
                .from(alias("users"))
                .and_where(Expr::col(alias("email")).eq(address))
                .and_where(Expr::col(alias("id")).ne(not))
                .limit(1),
        ),
    )
    .await?
    .map(|row| row.try_get("", "id"))
    .transpose()
}

/// Rewrite one account's address and everything compared with it.
async fn rewrite<C: ConnectionTrait>(
    db: &C,
    account: &Account,
    address: &str,
) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    db.execute_raw(
        backend.build(
            Query::update()
                .table(alias("users"))
                .value(alias("email"), address)
                .and_where(Expr::col(alias("id")).eq(account.id)),
        ),
    )
    .await?;
    db.execute_raw(
        backend.build(
            Query::update()
                .table(alias("notification_deliveries"))
                .value(alias("destination_hash"), digest(address))
                .and_where(Expr::col(alias("user_id")).eq(account.id))
                .and_where(Expr::col(alias("destination_hash")).eq(digest(&account.email))),
        ),
    )
    .await?;
    db.execute_raw(
        backend.build(
            Query::update()
                .table(alias("email_confirmations"))
                .value(alias("email"), address)
                .and_where(Expr::col(alias("user_id")).eq(account.id))
                .and_where(Expr::col(alias("email")).eq(account.email.as_str())),
        ),
    )
    .await?;
    Ok(())
}

/// `rg_db::token_digest`, as it stood when the rows were written.
fn digest(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

/// Links whose address is not an account's yet: a waiting registration, a
/// change of address, and the notices the mail cooldown counts. A link that
/// proves the address an account has stays as that account is spelled.
async fn rewrite_pending_links<C: ConnectionTrait>(db: &C) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    let rows = db
        .query_all_raw(
            backend.build(
                Query::select()
                    .columns([alias("id"), alias("email")])
                    .from(alias("email_confirmations"))
                    .and_where(Expr::col(alias("purpose")).ne("email_verify")),
            ),
        )
        .await?;
    for row in rows {
        let id: i64 = row.try_get("", "id")?;
        let email: String = row.try_get("", "email")?;
        let Some(address) = canonical_email(&email_lookup_key(&email)) else {
            continue;
        };
        if address != email {
            db.execute_raw(
                backend.build(
                    Query::update()
                        .table(alias("email_confirmations"))
                        .value(alias("email"), address)
                        .and_where(Expr::col(alias("id")).eq(id)),
                ),
            )
            .await?;
        }
    }
    Ok(())
}

/// Name an account that shares its mailbox with `holder_id`, once.
async fn report_shared<C: ConnectionTrait>(
    db: &C,
    account: &Account,
    holder_id: i64,
) -> Result<(), DbErr> {
    const ACTION: &str = "user.email_shared";
    let backend = db.get_database_backend();
    let known = db
        .query_one_raw(
            backend.build(
                Query::select()
                    .column(alias("id"))
                    .from(alias("audit_log"))
                    .and_where(Expr::col(alias("action")).eq(ACTION))
                    .and_where(Expr::col(alias("resource_id")).eq(account.id))
                    .limit(1),
            ),
        )
        .await?;
    if known.is_some() {
        return Ok(());
    }
    tracing::warn!(
        user_id = account.id,
        username = %account.username,
        address_held_by = holder_id,
        "two accounts use one email address in different spellings; both were kept, and the \
         other one holds the address"
    );
    let details = serde_json::json!({
        "source": format!("migration:{NAME}"),
        "address_held_by": holder_id,
    })
    .to_string();
    db.execute_raw(
        backend.build(
            Query::insert()
                .into_table(alias("audit_log"))
                .columns([
                    alias("action"),
                    alias("resource_type"),
                    alias("resource_id"),
                    alias("resource_name"),
                    alias("details"),
                    alias("created_at"),
                ])
                .values_panic([
                    ACTION.into(),
                    "user".into(),
                    account.id.into(),
                    account.username.clone().into(),
                    details.into(),
                    chrono::Utc::now().into(),
                ]),
        ),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
#[path = "m20261226_000006_one_spelling_per_email_address_tests.rs"]
mod tests;
