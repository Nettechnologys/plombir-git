//! The one order in which transactions lock the rows a namespace hangs on.
//!
//! 1. **Organizations**, in ascending id.
//! 2. **Accounts**, in ascending id.
//! 3. **The repository**, and after it whatever hangs on it: leases,
//!    redirects, packages, deliveries. An issue goes before a pull request
//!    ([`crate::ops::merge_completion_ops`]).
//!
//! A transaction takes the steps it needs and skips the others, but never goes
//! back to an earlier one. PostgreSQL and MySQL lock row by row, so of two
//! transactions that go through the same rows in different orders each can end
//! up holding what the other waits for, and the database ends one of them.
//! Sorting by id within one table does not help when the tables are taken in
//! different orders (W3D-RR1).
//!
//! A row that *names* another one counts too: inserting it, or changing the
//! column that names, locks the named row against its deletion. A lease of a
//! repository belongs to step 3 for that reason, and a repository to a step
//! after its owner.
//!
//! A notification is the exception. Whom it goes to is known once the change it
//! reports is made, and a queued delivery names that account, so whoever queues
//! one while holding a repository goes back to step 2 and has to be run again
//! when the database ends it ([`crate::contention::retry_transaction`], around
//! the whole transaction and nothing outside the database).
//!
//! What was read before the locks is only good for choosing which rows to
//! lock. The decision is made on the rows as they are returned from here: the
//! owner of an organization may have left it in between. MySQL adds a reason to
//! lock before anything else — its first plain read fixes what all the later
//! ones see.
//!
//! SQLite has one writer and locks no rows. A transaction there starts with a
//! write instead, whichever row that is, and these functions only read.
//!
//! Who follows this: every change of an organization's membership and the end
//! of an account deletion ([`crate::ops::org_ops`], [`crate::ops::user_ops`]),
//! both transactions of a repository transfer and the creation of a repository
//! ([`crate::ops::repo_ops`]), and whoever writes a list of accounts into a
//! rule or an environment ([`crate::user_grants`]).

use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result};
use sea_orm::{DatabaseTransaction, EntityTrait, QuerySelect};

use crate::entities::{organization, user};

/// Step 1: lock the organizations of `ids` until `transaction` ends, and return
/// the ones that exist, by id.
pub(crate) async fn lock_organizations(
    transaction: &DatabaseTransaction,
    ids: impl IntoIterator<Item = i64>,
) -> Result<HashMap<i64, organization::Model>> {
    let mut locked = HashMap::new();
    for id in ids.into_iter().collect::<BTreeSet<_>>() {
        let row = organization::Entity::find_by_id(id)
            .lock_exclusive()
            .one(transaction)
            .await
            .context("db: lock an organization")?;
        locked.extend(row.map(|row| (id, row)));
    }
    Ok(locked)
}

/// Step 2: lock the accounts of `ids` until `transaction` ends, and return the
/// ones that exist, by id.
pub(crate) async fn lock_accounts(
    transaction: &DatabaseTransaction,
    ids: impl IntoIterator<Item = i64>,
) -> Result<HashMap<i64, user::Model>> {
    let mut locked = HashMap::new();
    for id in ids.into_iter().collect::<BTreeSet<_>>() {
        let row = user::Entity::find_by_id(id)
            .lock_exclusive()
            .one(transaction)
            .await
            .context("db: lock an account")?;
        locked.extend(row.map(|row| (id, row)));
    }
    Ok(locked)
}
