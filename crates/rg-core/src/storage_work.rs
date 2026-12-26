//! Whether somebody is still at work on an entry of the recovery journal that no
//! [`operation_lock`](crate::operation_lock) speaks for (card_dce72e707736).
//!
//! An upload, the creation of a repository and the deletion of a release or an
//! artifact are recorded in the journal ([`crate::deletion_recovery`]), and only
//! the server that runs one knows how long it takes. So the entry names its
//! server, and there are two questions to ask.
//!
//! - **Does the server live?** It holds the lock of a file of its own for as long
//!   as it runs ([`crate::lease`]), so any other server can find out.
//! - **Is the request still at work?** That only its own server knows, and it
//!   keeps the list here. A request puts its entries on it and takes them off by
//!   ending, however it ends: a client that goes away drops the request.
//!
//! Dropping a request does not stop a blocking thread it has started, and that
//! thread still writes. It takes the work along ([`current`]), so the list says
//! that nobody is at work when the last of them is done.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

tokio::task_local! {
    /// The work the running task is doing.
    static HELD: StorageWork;
}

/// What this process is at work on.
static UNDER_WAY: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// One piece of work, over when the last clone goes.
#[derive(Clone, Debug)]
pub(crate) struct StorageWork(Arc<Taken>);

#[derive(Debug)]
struct Taken {
    names: Mutex<Vec<String>>,
    /// The work this one is a part of, for its blocking steps to hold as well.
    _outer: Option<StorageWork>,
}

impl Drop for Taken {
    fn drop(&mut self) {
        let names = self.names.get_mut().unwrap_or_else(PoisonError::into_inner);
        let mut under_way = UNDER_WAY.lock().unwrap_or_else(PoisonError::into_inner);
        for name in names {
            under_way.remove(name);
        }
    }
}

impl StorageWork {
    pub(crate) fn begin() -> Self {
        Self(Arc::new(Taken {
            names: Mutex::default(),
            _outer: current(),
        }))
    }

    /// Run `work` as a part of this. On the heap, as in
    /// [`OperationLock::scope`](crate::operation_lock::OperationLock::scope).
    pub(crate) fn scope<F: Future>(&self, work: F) -> impl Future<Output = F::Output> + use<'_, F> {
        let work = Box::pin(work);
        async move { HELD.scope(self.clone(), work).await }
    }

    /// Put `name` on the list, unless it is there already.
    pub(crate) fn take(&self, name: &str) -> bool {
        let mut under_way = UNDER_WAY.lock().unwrap_or_else(PoisonError::into_inner);
        if !under_way.insert(name.to_string()) {
            return false;
        }
        self.0
            .names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name.to_string());
        true
    }
}

/// Run `work`, whose journal entries are its own until it ends.
///
/// What it changes on the disk has to go through
/// [`operation_lock`](crate::operation_lock)'s steps, as every
/// [`LocalBlobStorage`](crate::blob_storage::LocalBlobStorage) does: a thread that
/// nobody counts could still be writing when the work is taken for over.
pub fn recorded<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let work = Box::pin(work);
    async move { HELD.scope(StorageWork::begin(), work).await }
}

/// The work the running task is doing, for a blocking thread to keep until it is
/// done.
pub(crate) fn current() -> Option<StorageWork> {
    HELD.try_with(Clone::clone).ok()
}

/// Take `name` for whoever finishes what others left. Nothing while somebody in
/// this process is at work on it.
pub(crate) fn claim(name: &str) -> Option<StorageWork> {
    let work = StorageWork::begin();
    work.take(name).then_some(work)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn work_is_over_with_its_last_blocking_step() {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (started, has_started) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(recorded(async move {
            assert!(current().unwrap().take("w8e-step"));
            let held = current();
            let step = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                wait.recv().unwrap();
                drop(held);
            });
            step.await.unwrap();
        }));
        has_started.await.unwrap();
        assert!(claim("w8e-step").is_none(), "the work is under way");

        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(claim("w8e-step").is_none(), "its thread still writes");

        release.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while claim("w8e-step").is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("nobody is at work any more");
    }

    #[tokio::test]
    async fn a_part_ends_without_ending_the_whole() {
        recorded(async {
            assert!(current().unwrap().take("w8e-whole"));
            recorded(async {
                assert!(current().unwrap().take("w8e-part"));
                assert!(!current().unwrap().take("w8e-whole"));
            })
            .await;
            assert!(claim("w8e-part").is_some());
            assert!(claim("w8e-whole").is_none());
        })
        .await;
        assert!(claim("w8e-whole").is_some());
    }
}
