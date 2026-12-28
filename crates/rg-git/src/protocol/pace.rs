//! How fast a request has to arrive that has a place on the disk.
//!
//! There are only so many places, and others wait for them: a client that sends just
//! enough not to be idle would keep one for good.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, ReadBuf};
use tokio::time::{Instant, Sleep};

const FIRST: Duration = Duration::from_secs(60);
const BYTES_A_SECOND: u64 = 16 * 1024;

/// The longest silence that is allowed for, also where an idle client is not cut off:
/// what a client of a large repository may need to pack it.
const LONGEST_SILENCE: Duration = Duration::from_secs(60 * 60);

/// The clock of a request, which runs from when it has its place.
///
/// It may take a minute, a second more for each 16 KiB that has arrived, about 130
/// kbit/s, and one silence as long as an idle client may keep. A client that packs what
/// it sends is silent while it looks for deltas or compresses a large file, and it is
/// for the idle limit to end that. More such silences need the bytes to make up for them.
#[derive(Debug)]
pub struct Pace {
    started: Instant,
    silence: Duration,
    received: u64,
}

impl Pace {
    /// `idle_secs` is how long nothing may come, 0 for as long as the client likes.
    pub fn from_now(idle_secs: u64) -> Self {
        let silence = match idle_secs {
            0 => LONGEST_SILENCE,
            secs => Duration::from_secs(secs).min(LONGEST_SILENCE),
        };
        Self {
            silence,
            ..Self::of_what_is_ready()
        }
    }

    /// Of a request that its client has nothing left to work out for: no silence is
    /// allowed for.
    pub fn of_what_is_ready() -> Self {
        Self {
            started: Instant::now(),
            silence: Duration::ZERO,
            received: 0,
        }
    }

    /// So many more bytes are here.
    pub fn arrived(&mut self, bytes: usize) {
        self.received += bytes as u64;
    }

    /// How much time is left for the next byte.
    pub fn left(&self) -> Duration {
        self.time_to_arrive().saturating_sub(self.started.elapsed())
    }

    fn time_to_arrive(&self) -> Duration {
        FIRST
            .saturating_add(self.silence)
            .saturating_add(Duration::from_secs(self.received / BYTES_A_SECOND))
    }
}

/// A reader that fails once its bytes take longer than its [`Pace`] allows.
pub(super) struct Paced<R> {
    inner: R,
    pace: Pace,
    late: Pin<Box<Sleep>>,
}

impl<R> Paced<R> {
    pub(super) fn new(inner: R, idle_secs: u64) -> Self {
        let pace = Pace::from_now(idle_secs);
        Self {
            inner,
            late: Box::pin(tokio::time::sleep(pace.left())),
            pace,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Paced<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        if let Poll::Ready(read) = Pin::new(&mut this.inner).poll_read(cx, buf) {
            this.pace.arrived(buf.filled().len() - before);
            this.late.as_mut().reset(Instant::now() + this.pace.left());
            return Poll::Ready(read);
        }
        this.late.as_mut().poll(cx).map(|()| {
            let late = "the request arrives too slowly";
            Err(io::Error::new(io::ErrorKind::TimedOut, late))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Never idle for longer than a second, and still not for ever.
    #[tokio::test(start_paused = true)]
    async fn what_trickles_in_has_an_end() {
        for (bytes, arrives) in [(64, false), (32 * 1024, true)] {
            let (mut client, server) = tokio::io::duplex(64 * 1024);
            let sent = tokio::spawn(async move {
                for _ in 0..300 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if client.write_all(&vec![0; bytes]).await.is_err() {
                        break;
                    }
                }
            });
            let started = Instant::now();
            let mut all = Vec::new();
            let read = Paced::new(server, 30).read_to_end(&mut all).await;
            assert_eq!(read.is_ok(), arrives, "{bytes} a second: {read:?}");
            if let Err(late) = read {
                assert_eq!(late.kind(), io::ErrorKind::TimedOut);
                assert_eq!(started.elapsed().as_secs(), FIRST.as_secs() + 30);
            }
            sent.await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_silence_is_allowed_for_beyond_an_hour() {
        for idle_secs in [0, 60 * 60, 7200, u64::MAX] {
            assert_eq!(Pace::from_now(idle_secs).left(), FIRST + LONGEST_SILENCE);
        }
        assert_eq!(Pace::of_what_is_ready().left(), FIRST);
    }

    /// How long a client may be silent is for the idle limit to say, also when that is
    /// longer than a minute or there is none.
    #[tokio::test(start_paused = true)]
    async fn one_silence_within_the_idle_limit_is_not_slowness() {
        for (idle_secs, silent_for) in [(120, 119), (0, 45 * 60)] {
            let (mut client, server) = tokio::io::duplex(64 * 1024);
            let sent = tokio::spawn(async move {
                client.write_all(&[1; 1024]).await.unwrap();
                tokio::time::sleep(Duration::from_secs(silent_for)).await;
                client.write_all(&[2; 1024]).await
            });
            let mut all = Vec::new();
            let read = Paced::new(server, idle_secs).read_to_end(&mut all).await;
            assert_eq!(read.ok(), Some(2048), "{idle_secs}");
            sent.await.unwrap().unwrap();
        }
    }
}
