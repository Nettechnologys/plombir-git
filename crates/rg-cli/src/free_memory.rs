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
    look_every(EVERY)
}

fn look_every(period: Duration) -> anyhow::Result<()> {
    std::thread::Builder::new()
        .name("free-memory".to_string())
        .spawn(move || {
            if let Err(error) = keep_looking(period) {
                tracing::warn!(%error, "free memory is no longer given back to the system");
            }
        })
        .context("start the thread that gives free memory back")?;
    Ok(())
}

fn keep_looking(period: Duration) -> io::Result<()> {
    let mut worked = time_worked()?;
    let mut left_behind = 0;
    loop {
        std::thread::sleep(period);
        let before = std::mem::replace(&mut worked, time_worked()?);
        if worked.saturating_sub(before) > period / BUSY {
            continue;
        }
        let unused = held_unused()?;
        left_behind = unused.min(left_behind);
        if unused < left_behind + WORTH {
            continue;
        }
        // SAFETY: takes no pointer, and may be called from any thread. The answer only
        // says whether there was anything to give back.
        unsafe { libc::malloc_trim(0) };
        left_behind = held_unused()?;
        tracing::debug!(
            bytes = unused.saturating_sub(left_behind),
            "gave free memory back to the system"
        );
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
        Duration::from_secs(time.tv_sec.unsigned_abs())
            + Duration::from_micros(time.tv_usec.unsigned_abs())
    };
    Ok(spent(usage.ru_utime) + spent(usage.ru_stime))
}

/// How many bytes are in memory for this process, belong to no file and are not in use.
/// What glibc calls free does not say: it counts what was given back as well.
fn held_unused() -> io::Result<usize> {
    // SAFETY: takes nothing and answers with numbers.
    let heap = unsafe { libc::mallinfo2() };
    Ok(held()?.saturating_sub(heap.uordblks + heap.hblkhd))
}

/// How many bytes are in memory for this process and belong to no file.
fn held() -> io::Result<usize> {
    let sizes = std::fs::read_to_string("/proc/self/statm")?;
    let mut pages = sizes
        .split_whitespace()
        .skip(1)
        .map_while(|size| size.parse::<usize>().ok());
    let (Some(resident), Some(of_files)) = (pages.next(), pages.next()) else {
        return Err(io::Error::other(format!("/proc/self/statm says {sizes:?}")));
    };
    // SAFETY: takes a number and answers with one.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page = usize::try_from(page).map_err(io::Error::other)?;
    Ok(resident.saturating_sub(of_files) * page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const PERIOD: Duration = Duration::from_millis(100);

    /// Hold 128 MiB, and free all of it but one block in 64: glibc has no free end of an
    /// arena to give back by itself. The blocks are small enough to come from one.
    fn free_most_of_it() -> Vec<Vec<u8>> {
        let blocks: Vec<Vec<u8>> = (0..8192).map(|_| vec![1_u8; 16 * 1024]).collect();
        blocks.into_iter().step_by(64).collect()
    }

    #[test]
    fn what_is_free_goes_back_once_there_is_little_to_do() {
        let in_use = free_most_of_it();
        let freed = held().unwrap();
        assert!(freed > 100 << 20, "glibc gave it back by itself: {freed}");

        look_every(PERIOD).unwrap();
        // It works for ten looks.
        let began = Instant::now();
        while began.elapsed() < PERIOD * 10 {
            std::hint::black_box(began);
        }
        let busy = held().unwrap();
        assert!(busy > freed / 2, "{busy} of {freed} while it was busy");

        let began = Instant::now();
        while held().unwrap() > freed / 2 {
            let still = held().unwrap();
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
        assert!(held_unused().unwrap() > WORTH);
        // SAFETY: as above.
        unsafe { libc::malloc_trim(0) };
        assert!(held_unused().unwrap() < WORTH);
        // SAFETY: as above.
        assert!(unsafe { libc::mallinfo2() }.fordblks > WORTH);
        assert_eq!(in_use.len(), 128);
    }
}
