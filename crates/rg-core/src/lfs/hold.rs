//! Keeping stored LFS objects while something that names them is being made
//! (card_a4d189b0974c).
//!
//! [`crate::lfs::gc::prune`] removes what no ref names. A commit about to be
//! put on a branch and a fork about to be copied name objects that no ref names
//! yet, or no longer does. Both mark the objects first (`last_claimed_at`), with
//! one conditional `UPDATE` each, which the clean-up's own `UPDATE` cannot
//! overlap: either the mark lands and the clean-up leaves the object alone for
//! [`ORPHAN_GRACE`], or the clean-up has the object and the mark says so. Then
//! there is nothing to publish: the caller refuses, and may be asked again.
//!
//! The clean-up also has the lock on the objects of the repository to itself
//! ([`crate::repo::objects`]), and nothing is put on a branch meanwhile. That
//! alone would let a commit wait for the clean-up and then name what has just
//! gone. The mark comes before the wait, so it is the object that stays, or the
//! caller who hears of it.
//!
//! The mark is a time, not a lock. Several may hold one object, nobody has to
//! let go, and a server that dies leaves nothing behind that needs clearing.
//! Because it runs out, whoever works for long renews it.

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use rg_db::ops::lfs_object_ops;
use sea_orm::DatabaseConnection;

use crate::lfs::gc::ORPHAN_GRACE;

/// How long a fork waits for an object that is being stored again, or removed.
const BUSY_WAIT: Duration = Duration::from_secs(30);
const BUSY_POLL: Duration = Duration::from_millis(250);

/// Objects of one repository that the clean-up leaves alone.
#[derive(Debug)]
pub(crate) struct ObjectHold {
    repo_id: i64,
    oids: Vec<String>,
    /// No later than the oldest mark.
    since: DateTime<Utc>,
}

/// How long after the first look at a repository its objects may still be held.
///
/// One that appeared and went between two looks is in neither, and the fork
/// would lack it without anybody noticing. That takes [`ORPHAN_GRACE`] at least,
/// since nothing younger is removed; half of it leaves room for clocks that
/// disagree.
const SEEN_FOR: chrono::Duration = chrono::Duration::hours(ORPHAN_GRACE.num_hours() / 2);

/// What a repository stored at one time or another since the first look.
#[derive(Clone, Debug)]
pub(crate) struct SeenObjects {
    repo_id: i64,
    oids: BTreeSet<String>,
    /// No later than the first look.
    since: DateTime<Utc>,
}

impl SeenObjects {
    /// What `repo_id` stores now. Whoever is about to clone it asks before.
    pub(crate) async fn stored_by(db: &DatabaseConnection, repo_id: i64) -> Result<Self> {
        let mut seen = Self {
            repo_id,
            oids: BTreeSet::new(),
            since: Utc::now(),
        };
        seen.look_again(db).await?;
        Ok(seen)
    }

    /// Add what it stores by now, keeping what it has let go.
    pub(crate) async fn look_again(&mut self, db: &DatabaseConnection) -> Result<()> {
        let stored = lfs_object_ops::list_uploaded_by_repo(db, self.repo_id).await?;
        self.oids
            .extend(stored.into_iter().map(|object| object.oid));
        Ok(())
    }

    pub(crate) fn oids(&self) -> &BTreeSet<String> {
        &self.oids
    }

    fn ensure_complete(&self) -> Result<()> {
        if Utc::now() - self.since < SEEN_FOR {
            return Ok(());
        }
        Err(took_too_long())
    }
}

/// A stored object, as a repository that receives a copy records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeldObject {
    pub oid: String,
    pub size: i64,
}

impl ObjectHold {
    fn starting_now(repo_id: i64) -> Self {
        Self {
            repo_id,
            oids: Vec::new(),
            since: Utc::now(),
        }
    }

    /// Hold every stored object of `repo_id` that a file about to be committed
    /// with one of `contents` would name.
    ///
    /// One that is being removed right now is a conflict, and the caller must
    /// not publish the commit. One the repository does not store is let
    /// through: such a pointer dangles today as it did before, and is what a
    /// commit made ahead of its upload looks like.
    pub(crate) async fn of_written_files(
        db: &DatabaseConnection,
        repo_id: i64,
        contents: &[&str],
    ) -> Result<Self> {
        let named: BTreeSet<String> = contents
            .iter()
            .flat_map(|content| crate::lfs::pointer::oids_named_by_written_file(content))
            .collect();
        let mut hold = Self::starting_now(repo_id);
        for oid in named {
            if stored_size(db, repo_id, &oid).await?.is_none() {
                continue;
            }
            if !lfs_object_ops::claim_uploaded(db, repo_id, &oid, Utc::now()).await? {
                return Err(being_removed(&oid));
            }
            hold.oids.push(oid);
        }
        Ok(hold)
    }

    /// Hold those of `needed` that the repository `seen` is about stores, and
    /// say which they are.
    ///
    /// One that was seen and is gone now was removed in between, and the caller
    /// would go on without it: that is a conflict. One that was never there is
    /// left out, which can only be told while the first look is recent: later
    /// than that is a conflict as well.
    pub(crate) async fn of_stored(
        db: &DatabaseConnection,
        needed: &BTreeSet<String>,
        seen: &SeenObjects,
    ) -> Result<(Self, Vec<HeldObject>)> {
        Self::of_stored_within(db, needed, seen, BUSY_WAIT).await
    }

    async fn of_stored_within(
        db: &DatabaseConnection,
        needed: &BTreeSet<String>,
        seen: &SeenObjects,
        wait: Duration,
    ) -> Result<(Self, Vec<HeldObject>)> {
        let repo_id = seen.repo_id;
        let deadline = tokio::time::Instant::now() + wait;
        let mut hold = Self::starting_now(repo_id);
        let mut objects = Vec::new();
        for oid in needed {
            loop {
                let Some(size) = stored_size(db, repo_id, oid).await? else {
                    if seen.oids.contains(oid) {
                        return Err(gone(oid));
                    }
                    break;
                };
                if lfs_object_ops::claim_uploaded(db, repo_id, oid, Utc::now()).await? {
                    hold.oids.push(oid.clone());
                    objects.push(HeldObject {
                        oid: oid.clone(),
                        size,
                    });
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(being_removed(oid));
                }
                tokio::time::sleep(BUSY_POLL.min(wait)).await;
            }
        }
        // After the last one is held: what is left out by then was never there.
        seen.ensure_complete()?;
        Ok((hold, objects))
    }

    /// Mark the objects again once half of the time is over. An object that
    /// cannot be marked any more is a conflict, never one fewer held.
    pub(crate) async fn renew_if_due(&mut self, db: &DatabaseConnection) -> Result<()> {
        let now = Utc::now();
        if now - self.since < ORPHAN_GRACE / 2 {
            return Ok(());
        }
        for oid in &self.oids {
            if !lfs_object_ops::claim_uploaded(db, self.repo_id, oid, Utc::now()).await? {
                return Err(gone(oid));
            }
        }
        self.since = now;
        Ok(())
    }

    /// Refuse to go on once the marks may have run out.
    pub(crate) fn ensure_live(&self) -> Result<()> {
        if self.oids.is_empty() || Utc::now() - self.since < ORPHAN_GRACE {
            return Ok(());
        }
        Err(took_too_long())
    }
}

fn took_too_long() -> anyhow::Error {
    crate::error::conflict(
        "this took so long that the LFS objects it needs may have been removed; try again",
    )
}

/// The size of `oid` if `repo_id` stores it, whether or not it is just being
/// removed.
async fn stored_size(db: &DatabaseConnection, repo_id: i64, oid: &str) -> Result<Option<i64>> {
    Ok(lfs_object_ops::find_by_repo_and_oid(db, repo_id, oid)
        .await?
        .filter(|row| row.uploaded)
        .map(|row| row.size))
}

fn being_removed(oid: &str) -> anyhow::Error {
    crate::error::conflict(format!(
        "LFS object {oid} is being removed or stored again right now; upload it again if it is \
         gone, and retry"
    ))
}

fn gone(oid: &str) -> anyhow::Error {
    crate::error::conflict(format!(
        "LFS object {oid} was removed from the repository in the meantime; try again"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rg_db::entities::lfs_object;
    use sea_orm::{EntityTrait, Set};

    async fn stored(db: &DatabaseConnection, oid: &str, lease: Option<&str>) -> lfs_object::Model {
        lfs_object_ops::create(
            db,
            lfs_object::ActiveModel {
                id: sea_orm::NotSet,
                repo_id: Set(1),
                oid: Set(oid.to_string()),
                size: Set(7),
                uploaded: Set(true),
                created_at: Set(Utc::now() - chrono::Duration::days(2)),
                publisher_token: Set(lease.map(str::to_string)),
                publisher_since: Set(lease.map(|_| Utc::now())),
                last_claimed_at: Set(None),
            },
        )
        .await
        .unwrap()
    }

    fn set(oids: &[&String]) -> BTreeSet<String> {
        oids.iter().map(|oid| oid.to_string()).collect()
    }

    fn seen(oids: &[&String]) -> SeenObjects {
        SeenObjects {
            repo_id: 1,
            oids: set(oids),
            since: Utc::now(),
        }
    }

    async fn removable(db: &DatabaseConnection, row: &lfs_object::Model) -> bool {
        lfs_object_ops::lease_unused_for_removal(
            db,
            1,
            row.id,
            "removal",
            Utc::now() - ORPHAN_GRACE,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn what_a_fork_needs_is_held_and_what_it_lost_is_a_conflict() {
        let db = crate::test_support::migrated_memory_database().await;
        let (here, never, lost) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
        let row = stored(&db, &here, None).await;

        // `here` was uploaded after the list of known objects was read.
        let (_, objects) = ObjectHold::of_stored(&db, &set(&[&here, &never]), &seen(&[]))
            .await
            .unwrap();
        assert_eq!(
            objects,
            [HeldObject {
                oid: here.clone(),
                size: 7
            }]
        );
        assert!(!removable(&db, &row).await, "a held object was removable");

        let error = ObjectHold::of_stored(&db, &set(&[&here, &lost]), &seen(&[&lost]))
            .await
            .unwrap_err();
        assert!(error.is::<crate::error::Conflict>(), "{error:#}");
        assert!(error.to_string().contains(&lost), "{error:#}");

        // By now an object could have come and gone without being in the list.
        let mut long_ago = seen(&[&here]);
        long_ago.since = Utc::now() - SEEN_FOR;
        let error = ObjectHold::of_stored(&db, &set(&[&here, &never]), &long_ago)
            .await
            .unwrap_err();
        assert!(error.is::<crate::error::Conflict>(), "{error:#}");
    }

    #[tokio::test]
    async fn what_was_seen_once_stays_seen() {
        let db = crate::test_support::migrated_memory_database().await;
        let (earlier, later) = ("a".repeat(64), "b".repeat(64));
        let row = stored(&db, &earlier, None).await;
        let mut seen = SeenObjects::stored_by(&db, 1).await.unwrap();
        lfs_object::Entity::delete_by_id(row.id)
            .exec(&db)
            .await
            .unwrap();
        stored(&db, &later, None).await;

        seen.look_again(&db).await.unwrap();

        assert_eq!(seen.oids(), &set(&[&earlier, &later]));
    }

    #[tokio::test]
    async fn an_object_under_a_removal_is_waited_for_and_then_refused() {
        let db = crate::test_support::migrated_memory_database().await;
        let oid = "a".repeat(64);
        let row = stored(&db, &oid, Some("removal")).await;
        let (needed, seen) = (set(&[&oid]), seen(&[&oid]));

        let error = ObjectHold::of_stored_within(&db, &needed, &seen, Duration::ZERO)
            .await
            .unwrap_err();
        assert!(error.is::<crate::error::Conflict>(), "{error:#}");

        let releasing = db.clone();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            lfs_object_ops::release_publication_lease(&releasing, row.id, "removal").await
        });
        let (_, objects) = ObjectHold::of_stored(&db, &needed, &seen).await.unwrap();
        assert!(release.await.unwrap().unwrap());
        assert_eq!(objects.len(), 1);
    }

    #[tokio::test]
    async fn a_hold_that_ran_out_is_renewed_or_refused() {
        let db = crate::test_support::migrated_memory_database().await;
        let oid = "a".repeat(64);
        let row = stored(&db, &oid, None).await;
        let (mut hold, _) = ObjectHold::of_stored(&db, &set(&[&oid]), &seen(&[&oid]))
            .await
            .unwrap();
        hold.ensure_live().unwrap();

        // The marks as they are after a copy that has taken two days.
        let long_ago = Utc::now() - chrono::Duration::days(2);
        hold.since = long_ago;
        lfs_object_ops::claim_uploaded(&db, 1, &oid, long_ago)
            .await
            .unwrap();
        assert!(hold.ensure_live().is_err());
        hold.renew_if_due(&db).await.unwrap();
        hold.ensure_live().unwrap();
        assert!(!removable(&db, &row).await, "the mark was not renewed");

        hold.since = long_ago;
        lfs_object_ops::claim_uploaded(&db, 1, &oid, long_ago)
            .await
            .unwrap();
        assert!(removable(&db, &row).await);
        let error = hold.renew_if_due(&db).await.unwrap_err();
        assert!(error.is::<crate::error::Conflict>(), "{error:#}");
    }
}
