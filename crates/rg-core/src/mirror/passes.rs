//! The passes a mirror scheduler has under way.
//!
//! A pass goes through the due mirrors one after another, and one big transfer
//! can take hours. So the next pass does not wait for it: the mirror under way
//! holds a lease, which keeps it out of the list of the next one.

use futures::stream::{FuturesUnordered, StreamExt as _};
use tokio::task::{JoinError, JoinHandle};

/// How many passes may be under way, and with them how many mirrors.
pub(super) const AT_ONCE: usize = 4;

/// Dropping this leaves the passes to the task tracker they were spawned on.
pub(super) struct Passes<T>(FuturesUnordered<JoinHandle<T>>);

impl<T> Passes<T> {
    pub(super) fn new() -> Self {
        Self(FuturesUnordered::new())
    }

    pub(super) fn any(&self) -> bool {
        !self.0.is_empty()
    }

    /// Whether another one has to wait until one of these ends.
    pub(super) fn are_enough(&self) -> bool {
        self.0.len() >= AT_ONCE
    }

    pub(super) fn add(&mut self, pass: JoinHandle<T>) {
        self.0.push(pass);
    }

    /// The next one to end; never, while there is none.
    pub(super) async fn ended(&mut self) -> Result<T, JoinError> {
        match self.0.next().await {
            Some(ended) => ended,
            None => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn passes_do_not_wait_for_a_long_one() {
        let mut passes = Passes::new();
        assert!(!passes.any());
        passes.add(tokio::spawn(std::future::pending::<u8>()));
        assert!(!passes.are_enough());
        passes.add(tokio::spawn(async { 7 }));
        assert_eq!(passes.ended().await.unwrap(), 7);
        assert!(passes.any());

        while !passes.are_enough() {
            passes.add(tokio::spawn(std::future::pending()));
        }
        assert_eq!(passes.0.len(), AT_ONCE);
    }
}
