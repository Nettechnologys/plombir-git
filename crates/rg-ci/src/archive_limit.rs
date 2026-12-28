//! `[ci].archive_max_mb`: how large the archive of a cache or of an artifact may
//! become that the server's own runner makes.
//!
//! The archive is written to the disk that all repositories share, so the limit
//! is on the writing and not on the finished file.

use std::io::{self, Write};

/// A writer that takes no more than it may.
pub(crate) struct Limited<W> {
    writer: W,
    most: Option<u64>,
    written: u64,
}

impl<W> Limited<W> {
    /// `None` is no limit.
    pub(crate) fn new(writer: W, most: Option<u64>) -> Self {
        Self {
            writer,
            most,
            written: 0,
        }
    }
}

impl<W: Write> Write for Limited<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(most) = self.most {
            if self.written.saturating_add(bytes.len() as u64) > most {
                return Err(io::Error::other(TooLarge { most }));
            }
        }
        let written = self.writer.write(bytes)?;
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

/// The archive would have become larger than the operator allows.
#[derive(Debug)]
pub(crate) struct TooLarge {
    most: u64,
}

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "is larger than `[ci].archive_max_mb` allows: {} MiB ({} bytes)",
            self.most / (1024 * 1024),
            self.most
        )
    }
}

impl std::error::Error for TooLarge {}

/// The [`TooLarge`] that `error` comes from, if it does.
pub(crate) fn refusal(error: &anyhow::Error) -> Option<&TooLarge> {
    let mut causes = error.chain();
    causes.find_map(|cause| cause.downcast_ref::<io::Error>()?.get_ref()?.downcast_ref())
}
