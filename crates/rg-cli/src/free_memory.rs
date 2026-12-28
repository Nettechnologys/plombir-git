//! Memory the process is done with goes back to the system.
//!
//! glibc keeps what is freed in the middle of an arena for the next request, and
//! never looks at it again by itself: after a burst of large job logs a server went on
//! holding 240 MiB, most of it unused, for as long as nothing happened.

use std::io;
use std::time::Duration;

use anyhow::Context as _;

/// How often it is looked at.
const EVERY: Duration = Duration::from_secs(10);

/// It is given back once there is so much more of it than the last time left behind:
/// a page that holds one small thing in use stays.
const WORTH: usize = 64 * 1024 * 1024;

/// A process that has worked for more than one part in so many of the time, counted as
/// one processor's, is busy. Whoever allocates from an arena waits while what is free
/// in it is given back, and a busy process would take it from the system again.
const BUSY: u32 = 10;

/// Give free memory back whenever there is much of it and little to do. On a thread of
/// its own, which nothing waits for: neither a request nor the end of the process.
pub(crate) fn give_back_when_idle() -> anyhow::Result<()> {
    look_every(EVERY, || std::fs::read_to_string("/proc/self/statm"))
}

/// `statm` answers with what `/proc/self/statm` says.
fn look_every(
    period: Duration,
    statm: impl Fn() -> io::Result<String> + Send + 'static,
) -> anyhow::Result<()> {
    std::thread::Builder::new()
        .name("free-memory".to_string())
        .spawn(move || {
            let mut memory = Memory::default();
            let mut said = false;
            loop {
                std::thread::sleep(period);
                // A process out of file descriptors has them again later, and has much to
                // give back then.
                if let Err(error) = memory.look(period, &statm) {
                    if !std::mem::replace(&mut said, true) {
                        tracing::warn!(%error, "could not see how much free memory there is to give back; it is looked at again, and this is not said again");
                    }
                }
            }
        })
        .context("start the thread that gives free memory back")?;
    Ok(())
}

/// What the last look at it found.
#[derive(Default)]
struct Memory {
    worked: Duration,
    left_behind: usize,
}

impl Memory {
    fn look(
        &mut self,
        period: Duration,
        statm: &impl Fn() -> io::Result<String>,
    ) -> io::Result<()> {
        let before = std::mem::replace(&mut self.worked, time_worked()?);
        if self.worked.saturating_sub(before) > period / BUSY {
            return Ok(());
        }
        let unused = held_unused(&statm()?)?;
        self.left_behind = unused.min(self.left_behind);
        if unused < self.left_behind.saturating_add(WORTH) {
            return Ok(());
        }
        // SAFETY: takes no pointer, and may be called from any thread. The answer only
        // says whether there was anything to give back.
        unsafe { libc::malloc_trim(0) };
        self.left_behind = held_unused(&statm()?)?;
        tracing::debug!(
            bytes = unused.saturating_sub(self.left_behind),
            "gave free memory back to the system"
        );
        Ok(())
    }
}

/// The time this process has spent on processors.
fn time_worked() -> io::Result<Duration> {
    // SAFETY: a structure of numbers, for which zero is a value.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: writes the structure it is given, which outlives the call.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let spent = |time: libc::timeval| {
        // How wide they are depends on the platform. Neither is ever negative.
        let seconds = u64::try_from(time.tv_sec).unwrap_or_default();
        let micros = u64::try_from(time.tv_usec).unwrap_or_default();
        Duration::from_secs(seconds).saturating_add(Duration::from_micros(micros))
    };
    Ok(spent(usage.ru_utime).saturating_add(spent(usage.ru_stime)))
}

/// How many bytes are in memory for this process, belong to no file and are not in use.
/// What glibc calls free does not say: it counts what was given back as well.
fn held_unused(statm: &str) -> io::Result<usize> {
    // SAFETY: takes nothing and answers with numbers.
    let heap = unsafe { libc::mallinfo2() };
    let in_use = heap.uordblks.saturating_add(heap.hblkhd);
    Ok(held(statm)?.saturating_sub(in_use))
}

/// How many bytes are in memory for this process and belong to no file.
fn held(statm: &str) -> io::Result<usize> {
    let mut pages = statm
        .split_whitespace()
        .skip(1)
        .map_while(|size| size.parse::<usize>().ok());
    let (Some(resident), Some(of_files)) = (pages.next(), pages.next()) else {
        return Err(io::Error::other(format!("/proc/self/statm says {statm:?}")));
    };
    // SAFETY: takes a number and answers with one.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page = usize::try_from(page).map_err(io::Error::other)?;
    Ok(resident.saturating_sub(of_files).saturating_mul(page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    const PERIOD: Duration = Duration::from_millis(100);

    fn statm() -> io::Result<String> {
        std::fs::read_to_string("/proc/self/statm")
    }

    fn held_now() -> usize {
        held(&statm().unwrap()).unwrap()
    }

    fn held_unused_now() -> usize {
        held_unused(&statm().unwrap()).unwrap()
    }

    /// Hold 128 MiB, and free all of it but one block in 64: glibc has no free end of an
    /// arena to give back by itself. The blocks are small enough to come from one.
    fn free_most_of_it() -> Vec<Vec<u8>> {
        let blocks: Vec<Vec<u8>> = (0..8192).map(|_| vec![1_u8; 16 * 1024]).collect();
        blocks.into_iter().step_by(64).collect()
    }

    /// The first looks fail, as they do while the process has no file descriptor left.
    #[test]
    fn what_is_free_goes_back_once_there_is_little_to_do() {
        let in_use = free_most_of_it();
        let freed = held_now();
        assert!(freed > 100 << 20, "glibc gave it back by itself: {freed}");

        let looks = AtomicU32::new(0);
        look_every(PERIOD, move || {
            match looks.fetch_add(1, Ordering::Relaxed) {
                0..3 => Err(io::Error::from_raw_os_error(libc::EMFILE)),
                _ => statm(),
            }
        })
        .unwrap();
        // It works for ten looks.
        let began = Instant::now();
        while began.elapsed() < PERIOD * 10 {
            std::hint::black_box(began);
        }
        let busy = held_now();
        assert!(busy > freed / 2, "{busy} of {freed} while it was busy");

        let began = Instant::now();
        while held_now() > freed / 2 {
            let still = held_now();
            assert!(
                began.elapsed() < Duration::from_secs(20),
                "{still} of {freed} are still held"
            );
            std::thread::sleep(PERIOD);
        }
        assert_eq!(in_use.len(), 128);
    }

    /// What was given back is free all the same, and is not to be given back for ever.
    #[test]
    fn what_was_given_back_is_no_longer_counted() {
        let in_use = free_most_of_it();
        assert!(held_unused_now() > WORTH);
        // SAFETY: as above.
        unsafe { libc::malloc_trim(0) };
        assert!(held_unused_now() < WORTH);
        // SAFETY: as above.
        assert!(unsafe { libc::mallinfo2() }.fordblks > WORTH);
        assert_eq!(in_use.len(), 128);
    }
}
