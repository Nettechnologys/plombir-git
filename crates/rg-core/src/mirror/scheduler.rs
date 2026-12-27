//! Mirror sync scheduler — the tick that makes `mirrors.next_sync_at` mean
//! something.
//!
//! Without it the periodic half of the mirror feature was wiring on paper only
//! (card_d2fd29942436): `POST .../mirror` accepted `sync_interval_seconds` and
//! wrote `next_sync_at`, the settings UI rendered both, `mirror_ops::list_due_sync`
//! existed for exactly this sweep — and [`sync_due_mirrors`] had no caller
//! anywhere in the process. The only thing that ever refreshed a mirror was
//! someone pressing "Sync now", which also happened to be the only thing that
//! ever moved `next_sync_at`, so the field an operator reads as "next sync at
//! …" described a moment at which nothing was scheduled to happen.
//!
//! [`sync_due_mirrors`]: crate::mirror::service::sync_due_mirrors
//!
//! The shape follows [`crate::audit::archiver`] and [`crate::backup`]: one
//! long-lived loop, one pass per poll interval, and an exit when `shutdown_rx`
//! flips rather than an abort mid-run. The one difference is where the work
//! itself runs — each pass is spawned through
//! [`crate::task_tracker::delivery_tracker`], which the shutdown waits for. The
//! `git clone --mirror` that a `SIGTERM` catches in flight could take hours yet,
//! so it is stopped, and the pass has the shutdown grace window to clean up after
//! it and give its lease back. The mirror stays due, and the next start goes on
//! with it.

use super::passes::Passes;
use crate::task_tracker::{delivery_tracker, wait_optional_shutdown};
use sea_orm::DatabaseConnection;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time;
use tokio_util::sync::CancellationToken;

/// Seconds between two passes over the due-mirror list.
///
/// This is the *polling* granularity, not a mirror's schedule: each mirror
/// carries its own `sync_interval_seconds`, and a pass only touches the rows
/// whose `next_sync_at` has already passed. A minute is fine-grained enough
/// that the shortest interval an operator can set through the UI (one hour) is
/// honoured to within ~1%, and coarse enough that an idle instance costs one
/// indexed query per minute.
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 60;

/// Upper bound on mirrors refreshed in a single pass.
///
/// A pass is sequential and each mirror means a `git` subprocess against a
/// third-party remote, so the bound is what stops an instance with a hundred
/// due mirrors from turning one tick into an hour of back-to-back fetches. The
/// leftovers are still due on the next pass, which does not wait for this one:
/// up to four are under way at once.
pub const DEFAULT_BATCH_SIZE: u64 = 10;

/// Tuning for [`spawn_mirror_sync_with_shutdown`].
#[derive(Clone, Debug)]
pub struct MirrorSyncConfig {
    /// Seconds between passes over the due-mirror list.
    pub poll_interval_secs: u64,
    /// Maximum mirrors refreshed per pass.
    pub batch_size: u64,
    /// Instance-owned exception for plaintext HTTP mirror remotes. Native
    /// `git://` remains disabled regardless of this policy value.
    pub transport_policy: super::transport::MirrorTransportPolicy,
    /// `[limits]`: the LFS objects a pass fetches are held to the mirror
    /// repository's budget like an upload to it would be.
    pub storage_limits: crate::storage_quota::StorageLimits,
}

impl Default for MirrorSyncConfig {
    fn default() -> Self {
        Self {
            poll_interval_secs: DEFAULT_POLL_INTERVAL_SECS,
            batch_size: DEFAULT_BATCH_SIZE,
            transport_policy: Default::default(),
            storage_limits: Default::default(),
        }
    }
}

impl MirrorSyncConfig {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.poll_interval_secs > 0,
            "`[mirror].poll_interval_secs` must be positive (a zero interval is a busy loop, \
             not a schedule); set `[mirror].enabled = false` to turn scheduled mirror sync off"
        );
        anyhow::ensure!(
            self.batch_size > 0,
            "`[mirror].batch_size` must be positive; a batch of 0 syncs nothing forever — set \
             `[mirror].enabled = false` to turn scheduled mirror sync off"
        );
        Ok(())
    }
}

/// Start the background mirror sync loop, optionally wired to a graceful
/// shutdown signal.
///
/// The numeric knobs are range-checked here, so a `poll_interval_secs = 0` in
/// the config file fails the server start rather than becoming a hot loop that
/// nobody notices until the CPU graph does.
///
/// `hooks` is the process's post-push wiring: the branches a pass moves owe
/// the open pull requests on them their new head (card_dbc5a1debb0a). `None`
/// in a process that has none.
pub fn spawn_mirror_sync_with_shutdown(
    db: DatabaseConnection,
    repo_root: PathBuf,
    encryption_key: String,
    config: MirrorSyncConfig,
    hooks: Option<crate::push_hooks::PostPushContext>,
    shutdown_rx: Option<watch::Receiver<bool>>,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    config.validate()?;
    let period = Duration::from_secs(config.poll_interval_secs);
    let batch_size = config.batch_size;
    let transport_policy = config.transport_policy;
    let storage_limits = config.storage_limits;

    Ok(tokio::spawn(async move {
        let mut shutdown_rx = shutdown_rx;
        // The first pass is a full period in, not immediate: a mirror that is
        // due at startup is still due a minute later, and a process that is
        // still opening its listeners should not simultaneously be cloning ten
        // third-party remotes. Same reasoning as `backup::STARTUP_GRACE`.
        let mut interval = time::interval_at(time::Instant::now() + period, period);
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut passes = Passes::new();
        let stop = CancellationToken::new();

        loop {
            tokio::select! {
                _ = interval.tick() => {}
                ended = passes.ended() => {
                    report(ended);
                    continue;
                }
                _ = wait_optional_shutdown(&mut shutdown_rx) => {
                    tracing::info!("mirror sync scheduler received shutdown, stopping");
                    stop.cancel();
                    break;
                }
            }

            if passes.are_enough() {
                continue;
            }

            // Passes may overlap: the lease of a mirror keeps two of them from
            // fetching into the same clone, which would corrupt it. The shutdown
            // waits for what is on the tracker.
            passes.add(delivery_tracker().spawn({
                let db = db.clone();
                let repo_root = repo_root.clone();
                let encryption_key = encryption_key.clone();
                let hooks = hooks.clone();
                crate::blocking::stopped_by(stop.clone(), async move {
                    crate::mirror::service::sync_due_mirrors(
                        &db,
                        &repo_root,
                        batch_size,
                        transport_policy,
                        &encryption_key,
                        &storage_limits,
                        hooks.as_ref(),
                    )
                    .await
                })
            }));
        }
    }))
}

fn report(pass: Result<anyhow::Result<usize>, tokio::task::JoinError>) {
    match pass {
        Ok(Ok(0)) => {}
        Ok(Ok(count)) => tracing::info!(count, "scheduled mirror sync refreshed mirrors"),
        // Per-mirror failures never get here — `sync_due_mirrors` records those
        // on the row and carries on. This is the listing query itself failing,
        // which means *no* mirror is being refreshed, so say that rather than
        // logging a bare error.
        Ok(Err(error)) => tracing::warn!(
            "scheduled mirror sync could not list due mirrors, no mirror is being refreshed: \
             {error:#}"
        ),
        Err(join_error) => {
            tracing::error!(%join_error, "scheduled mirror sync pass did not complete")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A zero interval or a zero batch is a config typo that would otherwise
    /// become a silent no-op (batch) or a busy loop (interval), so it has to
    /// fail the *spawn* — the same rule the audit archiver follows.
    #[test]
    fn a_zero_knob_refuses_to_start_the_scheduler() {
        for config in [
            MirrorSyncConfig {
                poll_interval_secs: 0,
                ..Default::default()
            },
            MirrorSyncConfig {
                batch_size: 0,
                ..Default::default()
            },
        ] {
            let error = config
                .validate()
                .expect_err("a zero knob must not produce a scheduler");
            assert!(
                format!("{error:#}").contains("[mirror]"),
                "the failure has to name the config key: {error:#}"
            );
        }
    }

    #[test]
    fn the_defaults_are_a_usable_schedule() {
        MirrorSyncConfig::default()
            .validate()
            .expect("the built-in defaults must be valid");
    }
}
