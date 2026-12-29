//! How the packing of a cache or of an artifact ends before it is done: with the
//! time of its job, or when the job is no longer its runner's.
//!
//! An archive is packed on a thread for blocking work, which goes on when the
//! future that waits for it is dropped. So the thread asks: before each name in the
//! workspace, before each piece it writes, and before each one of the archive that is
//! read again for its digest.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Whether the packing is to stop, for whoever packs.
#[derive(Debug, Clone, Default)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    pub fn check(&self) -> io::Result<()> {
        if self.0.load(Ordering::Relaxed) {
            return Err(io::Error::other("the packing was stopped"));
        }
        Ok(())
    }
}

/// What the future that waits for a packing holds: the packing stops when that goes.
#[derive(Debug, Default)]
pub struct StopOnDrop(Stop);

impl StopOnDrop {
    pub fn stop(&self) -> Stop {
        self.0.clone()
    }
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0 .0.store(true, Ordering::Relaxed);
    }
}

/// A writer that takes nothing more once it is to [`Stop`].
pub(crate) struct Stoppable<W> {
    pub(crate) writer: W,
    pub(crate) stop: Stop,
}

impl<W: Write> Write for Stoppable<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stop.check()?;
        self.writer.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

/// The time of a job was over before what it keeps was packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfTime {
    /// The whole time of the job.
    pub seconds: u64,
}

impl std::fmt::Display for OutOfTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "was not packed within the {} seconds that the job may take",
            self.seconds
        )
    }
}

impl std::error::Error for OutOfTime {}

/// When the time of a job is over.
#[derive(Debug, Clone, Copy)]
pub struct Deadline {
    at: Option<tokio::time::Instant>,
    seconds: u64,
}

impl Deadline {
    /// That of a job that starts now and may take `seconds`; none for 0.
    pub fn of_a_job(seconds: u64) -> Self {
        let now = tokio::time::Instant::now();
        let at = now.checked_add(std::time::Duration::from_secs(seconds));
        Self {
            at: at.filter(|_| seconds > 0),
            seconds,
        }
    }

    /// What `packing` answers in time. It is dropped when the time is over.
    pub async fn within<T>(
        self,
        packing: impl std::future::Future<Output = T>,
    ) -> Result<T, OutOfTime> {
        let Some(at) = self.at else {
            return Ok(packing.await);
        };
        let done = tokio::time::timeout_at(at, packing).await;
        done.map_err(|_| OutOfTime {
            seconds: self.seconds,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_packing_has_what_is_left_of_the_time_of_its_job() {
        let hour = || tokio::time::sleep(std::time::Duration::from_secs(3600));
        let deadline = Deadline::of_a_job(3700);
        assert_eq!(deadline.within(hour()).await, Ok(()));
        let late = deadline.within(hour()).await.unwrap_err();
        assert_eq!(late, OutOfTime { seconds: 3700 });
        assert_eq!(Deadline::of_a_job(0).within(hour()).await, Ok(()));
    }
}
