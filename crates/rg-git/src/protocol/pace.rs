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

/// How long a request may take of which so many bytes have arrived: a minute, and a
/// second more for each 16 KiB, about 130 kbit/s.
pub fn time_to_arrive(received: u64) -> Duration {
    FIRST + Duration::from_secs(received / BYTES_A_SECOND)
}

/// A reader that fails once its bytes take longer than [`time_to_arrive`].
pub(super) struct Paced<R> {
    inner: R,
    started: Instant,
    received: u64,
    late: Pin<Box<Sleep>>,
}

impl<R> Paced<R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            inner,
            started: Instant::now(),
            received: 0,
            late: Box::pin(tokio::time::sleep(time_to_arrive(0))),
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
            this.received += (buf.filled().len() - before) as u64;
            let until = this.started + time_to_arrive(this.received);
            this.late.as_mut().reset(until);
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
            let read = Paced::new(server).read_to_end(&mut all).await;
            assert_eq!(read.is_ok(), arrives, "{bytes} a second: {read:?}");
            if let Err(late) = read {
                assert_eq!(late.kind(), io::ErrorKind::TimedOut);
                assert_eq!(started.elapsed().as_secs(), FIRST.as_secs());
            }
            sent.await.unwrap();
        }
    }
}
