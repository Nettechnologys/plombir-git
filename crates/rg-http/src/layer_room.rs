//! How many image layers may be on their way here, and how much of the disk they take.
//!
//! An upload that was begun stays for a day, so that it can go on after a break, and
//! nothing said how many of them an account may have or how large they are together
//! (card_c7391f0a14b1). Their number has an end now, and so has the space: a share of the
//! volume for each account, and for all of them what must stay free on it.
//!
//! `docker push` shows what a `429` says and gives up, while of a `503` it says nothing
//! and tries again. So there is a `503` where another moment helps, and a `429` where
//! somebody has to do something.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rg_core::package_registry::oci::unfinished;
pub use rg_core::platform::volume::Space;

use crate::AppState;

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

pub struct LayerLimits {
    /// How many uploads one account may have open.
    pub open: u64,
    /// After how long without a byte an upload makes room for another of its account.
    pub idle_for: Duration,
    /// The uploads of one account may take a quarter of the volume, or this if it is more.
    pub least_share: u64,
    /// A twentieth of the volume stays free, or this if it is more.
    pub least_free: u64,
    /// How much may arrive between two looks at all this.
    pub step: u64,
    pub space_of: fn(&Path) -> io::Result<Space>,
}

impl Default for LayerLimits {
    fn default() -> Self {
        Self {
            open: 256,
            idle_for: Duration::from_secs(60 * 60),
            least_share: 20 * GIB,
            least_free: GIB,
            step: 64 * MIB,
            space_of: space_on_disk,
        }
    }
}

fn space_on_disk(path: &Path) -> io::Result<Space> {
    rg_core::platform::volume::space_of(path)
}

pub struct LayerRoom {
    limits: LayerLimits,
    /// One is held from counting the uploads of an account until there is one more. Accounts
    /// share them, so that they need not be cleared away.
    starting: [tokio::sync::Mutex<()>; 64],
    /// What of each account is being received and not in the database yet.
    coming: Mutex<HashMap<i64, u64>>,
    /// When it was last said that the space of the volume cannot be told.
    complained: Mutex<Option<Instant>>,
}

/// Why nothing more is received.
#[derive(Debug, thiserror::Error)]
pub(crate) enum NoRoom {
    #[error(
        "your account has {0} image uploads that are not finished, as many as it may; \
         try again when some are"
    )]
    Open(u64),
    #[error(
        "the image uploads of your account that are not finished would take more than \
         {} GiB, the share of one account; push fewer images at a time, or wait an hour \
         for those that were given up to make room", .0 / GIB
    )]
    Share(u64),
    #[error(
        "the server has too little disk space left to receive images; its administrator \
         has to make room"
    )]
    Volume,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl LayerRoom {
    pub fn new(limits: LayerLimits) -> Self {
        Self {
            limits,
            starting: std::array::from_fn(|_| tokio::sync::Mutex::default()),
            coming: Mutex::default(),
            complained: Mutex::default(),
        }
    }

    /// That of the whole process.
    pub fn global() -> &'static Self {
        static ROOM: OnceLock<LayerRoom> = OnceLock::new();
        ROOM.get_or_init(|| Self::new(LayerLimits::default()))
    }

    /// Take away what `account` has given up, if it has as many uploads as it may. To be
    /// called without any lock on a repository, since those are in several.
    pub(crate) async fn tidy(&self, state: &AppState, account: i64) -> anyhow::Result<()> {
        let (open, _) = rg_db::ops::oci_ops::account_upload_usage(&state.db, account).await?;
        if open >= self.limits.open {
            self.discard_idle(state, account).await?;
        }
        Ok(())
    }

    /// Open an upload with `start` if `account` may have one more.
    pub(crate) async fn begin<T>(
        &self,
        state: &AppState,
        account: Option<i64>,
        start: impl std::future::Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let mut _one_at_a_time = None;
        if let Some(account) = account {
            let its = account.unsigned_abs() % self.starting.len() as u64;
            _one_at_a_time = Some(self.starting[its as usize].lock().await);
            let (open, _) = rg_db::ops::oci_ops::account_upload_usage(&state.db, account).await?;
            if open >= self.limits.open {
                tracing::warn!(
                    account,
                    open,
                    "an image upload was refused: too many are open"
                );
                return Err(NoRoom::Open(open).into());
            }
        }
        start.await
    }

    async fn discard_idle(&self, state: &AppState, account: i64) -> anyhow::Result<()> {
        let idle_for = self.limits.idle_for;
        let since = chrono::Utc::now() - chrono::Duration::from_std(idle_for)?;
        for upload in rg_db::ops::oci_ops::list_account_uploads(&state.db, account).await? {
            if upload.created_at > since {
                continue;
            }
            let (db, root) = (&state.db, &state.repo_root);
            let storage = &state.oci_storage;
            match unfinished::discard_if_idle(db, root, storage, &upload, idle_for).await {
                Ok(true) => tracing::info!(
                    account,
                    upload = %upload.uuid,
                    "an idle image upload made room for another"
                ),
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    account,
                    upload = %upload.uuid,
                    error = %format!("{error:#}"),
                    "an idle image upload could not be removed"
                ),
            }
        }
        Ok(())
    }

    /// The space of the volume `path` is on, or nothing if that cannot be told. Then
    /// uploads go on, which a full disk still ends.
    async fn space_of(&self, path: &Path) -> Option<Space> {
        let (space_of, at) = (self.limits.space_of, path.to_path_buf());
        let asked = tokio::task::spawn_blocking(move || space_of(&at)).await;
        let error = match asked.map_err(io::Error::other).and_then(|space| space) {
            Ok(space) => return Some(space),
            Err(error) => error,
        };
        let mut complained = locked(&self.complained);
        if complained.is_none_or(|last| last.elapsed() >= Duration::from_secs(60)) {
            *complained = Some(Instant::now());
            tracing::warn!(
                path = %path.display(),
                %error,
                "it cannot be told how much disk space is left, so image uploads are \
                 received without a limit to their space"
            );
        }
        None
    }
}

/// What one request adds to an upload. Keep it until that is in the database.
pub(crate) struct Meter<'a> {
    state: &'a AppState,
    account: Option<i64>,
    /// How much is still to come, if the client said.
    expected: Option<u64>,
    /// What there was found to be room for, and how much of that has come.
    granted: u64,
    received: u64,
}

impl<'a> Meter<'a> {
    pub(crate) fn new(state: &'a AppState, account: Option<i64>, expected: Option<u64>) -> Self {
        Self {
            state,
            account,
            expected,
            granted: 0,
            received: 0,
        }
    }

    /// Make sure that there is room for `bytes` more.
    pub(crate) async fn admit(&mut self, bytes: u64) -> anyhow::Result<()> {
        self.received += bytes;
        let Some(missing) = self.received.checked_sub(self.granted).filter(|it| *it > 0) else {
            return Ok(());
        };
        let room = self.state.layer_room;
        let to_come = self.expected.map(|all| all.saturating_sub(self.granted));
        let step = to_come.map_or(room.limits.step, |all| all.min(room.limits.step));
        let step = step.max(missing);
        self.granted += step;
        // Before looking what the others have: of two that look at the same time at
        // least one sees both.
        if let Some(account) = self.account {
            *locked(&room.coming).entry(account).or_default() += step;
        }

        let path = self.state.oci_storage.upload_root();
        let Some(mut space) = room.space_of(path).await else {
            return Ok(());
        };
        let keep_free = (space.total / 20).max(room.limits.least_free);
        let needed = keep_free.saturating_add(step);
        if let Some(account) = self.account.filter(|_| space.free < needed) {
            room.discard_idle(self.state, account).await?;
            space = room.space_of(path).await.unwrap_or(space);
        }
        if space.free < needed {
            tracing::error!(
                path = %path.display(),
                free = space.free,
                keep_free,
                "an image upload was refused: the disk is almost full"
            );
            return Err(NoRoom::Volume.into());
        }
        let Some(account) = self.account else {
            return Ok(());
        };
        let share = (space.total / 4).max(room.limits.least_share);
        if self.taken_by(account).await? <= share {
            return Ok(());
        }
        room.discard_idle(self.state, account).await?;
        let taken = self.taken_by(account).await?;
        if taken <= share {
            return Ok(());
        }
        tracing::warn!(
            account,
            taken,
            share,
            "an image upload was refused: too much is open"
        );
        Err(NoRoom::Share(share).into())
    }

    async fn taken_by(&self, account: i64) -> anyhow::Result<u64> {
        // In this order: what is recorded in between is counted twice rather than not.
        let coming = locked(&self.state.layer_room.coming).get(&account).copied();
        let (_, stored) =
            rg_db::ops::oci_ops::account_upload_usage(&self.state.db, account).await?;
        let stored = u64::try_from(stored).unwrap_or(0);
        Ok(stored.saturating_add(coming.unwrap_or(0)))
    }
}

impl Drop for Meter<'_> {
    fn drop(&mut self) {
        let Some(account) = self.account else {
            return;
        };
        let mut coming = locked(&self.state.layer_room.coming);
        if let Some(bytes) = coming.get_mut(&account) {
            *bytes = bytes.saturating_sub(self.granted);
            if *bytes == 0 {
                coming.remove(&account);
            }
        }
    }
}
