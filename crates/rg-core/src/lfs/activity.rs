//! Which repositories are receiving LFS objects, for a push that waits for
//! them (card_31e71050f8de).
//!
//! An SSH push opens its channel, and then git runs the `pre-push` hook, from
//! which git-lfs uploads every new object. The push is silent all that time, and
//! what says that its client is at work is the upload: another session, or
//! another connection, or HTTPS. Its bytes all pass through
//! [`crate::lfs::receive`], which reports them here.
//!
//! An upload is known by its repository and not by its account: a signed upload
//! URL names no account. So a push may be waited for because of a colleague's
//! upload, which costs its own account a place among the open pushes until that
//! upload ends.
//!
//! The record is the process's own. Another server on the same storage does not
//! see it.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use tokio::time::Instant;

/// Only the repositories somebody is uploading to or waiting for.
static REPOSITORIES: LazyLock<Mutex<HashMap<i64, Weak<UploadActivity>>>> =
    LazyLock::new(Mutex::default);

/// The LFS uploads into one repository, as far as a waiting push cares.
#[derive(Debug, Default)]
pub struct UploadActivity(Mutex<Uploads>);

#[derive(Debug, Default)]
struct Uploads {
    /// When a byte of an object arrived last, or an object was stored.
    last: Option<Instant>,
    /// Objects that have arrived and are being stored.
    storing: usize,
}

impl UploadActivity {
    /// The uploads into repository `repo_id`: the same for everybody who asks
    /// while anybody holds it.
    pub fn of(repo_id: i64) -> Arc<Self> {
        let mut repositories = REPOSITORIES.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(activity) = repositories.get(&repo_id).and_then(Weak::upgrade) {
            return activity;
        }
        repositories.retain(|_, activity| activity.strong_count() > 0);
        let activity = Arc::new(Self::default());
        repositories.insert(repo_id, Arc::downgrade(&activity));
        activity
    }

    fn uploads(&self) -> MutexGuard<'_, Uploads> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Bytes of an object have arrived.
    pub(crate) fn progressed(&self) {
        self.uploads().last = Some(Instant::now());
    }

    /// An object has arrived whole and is being stored. Its client waits for the
    /// answer, for as long as the storage takes.
    pub(crate) fn storing(self: Arc<Self>) -> Storing {
        self.uploads().storing += 1;
        Storing(self)
    }

    /// Return once nothing has been uploaded for `window`, and not before
    /// `window` has passed since the call.
    pub async fn quiet_for(&self, window: Duration) {
        let mut left = window;
        loop {
            tokio::time::sleep(left).await;
            let quiet = {
                let uploads = self.uploads();
                match uploads.last {
                    _ if uploads.storing > 0 => Duration::ZERO,
                    Some(last) => last.elapsed(),
                    None => return,
                }
            };
            left = window.saturating_sub(quiet);
            if left.is_zero() {
                return;
            }
        }
    }
}

/// An object being stored, until it is dropped.
pub(crate) struct Storing(Arc<UploadActivity>);

impl Drop for Storing {
    fn drop(&mut self) {
        let mut uploads = self.0.uploads();
        uploads.storing -= 1;
        uploads.last = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(300);

    /// How long [`UploadActivity::quiet_for`] takes while `upload` goes on.
    async fn waited(
        activity: &UploadActivity,
        upload: impl std::future::Future<Output = ()>,
    ) -> Duration {
        let started = Instant::now();
        let quiet = async {
            activity.quiet_for(WINDOW).await;
            started.elapsed()
        };
        tokio::join!(quiet, upload).0
    }

    fn about(waited: Duration, secs: u64) -> bool {
        (Duration::from_secs(secs)..Duration::from_secs(secs + 1)).contains(&waited)
    }

    #[tokio::test(start_paused = true)]
    async fn the_window_is_counted_from_the_last_byte_of_an_upload() {
        let activity = UploadActivity::of(1);
        let took = waited(&activity, async {
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_secs(200)).await;
                UploadActivity::of(1).progressed();
            }
        })
        .await;
        assert!(about(took, 2300), "{took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_but_an_upload_into_the_same_repository_moves_it() {
        // Before the wait began: it is counted from the call at the earliest.
        let activity = UploadActivity::of(2);
        activity.progressed();
        tokio::time::sleep(Duration::from_secs(100)).await;
        let took = waited(&activity, async {
            tokio::time::sleep(Duration::from_secs(200)).await;
            UploadActivity::of(3).progressed();
        })
        .await;
        assert!(about(took, 300), "{took:?}");
    }

    /// Compressing an object of gigabytes and sending it to a bucket brings no
    /// byte from the client, who waits for the answer.
    #[tokio::test(start_paused = true)]
    async fn an_object_being_stored_is_an_upload_that_goes_on() {
        let activity = UploadActivity::of(4);
        let took = waited(&activity, async {
            let storing = UploadActivity::of(4).storing();
            tokio::time::sleep(Duration::from_secs(1000)).await;
            drop(storing);
        })
        .await;
        assert!(about(took, 1300), "{took:?}");
    }

    #[test]
    fn a_repository_nobody_uploads_to_is_forgotten() {
        let held = UploadActivity::of(5);
        drop(UploadActivity::of(6));
        let _another = UploadActivity::of(7);
        let repositories = REPOSITORIES.lock().unwrap();
        assert!(repositories.contains_key(&5));
        assert!(!repositories.contains_key(&6));
        drop(held);
    }

    /// One panic must not end every upload after it.
    #[tokio::test]
    async fn a_panic_under_a_lock_does_not_stop_the_uploads_after_it() {
        crate::test_support::poison(&REPOSITORIES);
        let activity = UploadActivity::of(9);
        crate::test_support::poison(&activity.0);
        activity.progressed();
        assert!(activity.uploads().last.is_some());
    }
}
