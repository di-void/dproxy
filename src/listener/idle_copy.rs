use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Instant, sleep};

/// One direction of the copy: reader -> buf -> writer.
struct Lane {
    buf: Box<[u8]>,
    pos: usize, // next byte in buf to write
    cap: usize, // bytes in buf that are valid (buf[pos..cap] still needs writing)
    total: u64, // bytes written so far
    eof: bool,  // reader returned 0 bytes
    done: bool, // eof + drained + writer shut down
}

impl Lane {
    fn new() -> Self {
        Self {
            buf: vec![0; 8 * 1024].into_boxed_slice(), // 8KB
            pos: 0,
            cap: 0,
            total: 0,
            eof: false,
            done: false,
        }
    }

    /// Moves bytes reader -> writer until something returns Pending.
    /// Ready(Ok) once this direction is finished. Sets `*active = true` when bytes were read.
    fn poll_copy<R, W>(
        &mut self,
        cx: &mut Context<'_>,
        mut r: Pin<&mut R>,
        mut w: Pin<&mut W>,
        active: &mut bool,
    ) -> Poll<io::Result<()>>
    where
        R: AsyncRead + ?Sized,
        W: AsyncWrite + ?Sized,
    {
        if self.done {
            return Poll::Ready(Ok(())); // never touch a finished lane again
        }

        loop {
            // Step 1: buffer empty -> read more
            if self.pos == self.cap && !self.eof {
                let mut rb = ReadBuf::new(&mut self.buf);
                match r.as_mut().poll_read(cx, &mut rb) {
                    Poll::Ready(Ok(())) => {
                        let n = rb.filled().len();

                        if n == 0 {
                            // EOF
                            self.eof = true;
                        } else {
                            // buf[0..n] is fresh data
                            // update pos/cap, mark `active`.
                            self.pos = 0;
                            self.cap = n;
                            *active = true;
                        }
                    }
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => {
                        //  nothing to read right now, so we'll return Pending (the read
                        //  registered our waker). Before that, flush the writer with
                        // `w.as_mut().poll_flush(cx)`. Wrap it in `ready!(..)?`.
                        //  Why: a buffered writer (TLS, BufWriter) may be holding bytes
                        //  the other side is waiting for -> deadlock.
                        ready!(w.as_mut().poll_flush(cx))?;
                        return Poll::Pending;
                    }
                }
            }

            // drain buf[pos..cap] into the writer
            while self.pos < self.cap {
                // wrapped in `ready!(..)?` gives you n = bytes written.
                let n_bytes = ready!(w.as_mut().poll_write(cx, &self.buf[self.pos..self.cap]))?;

                // n == 0 means the writer is dead: return io::ErrorKind::WriteZero.
                if n_bytes == 0 {
                    return Poll::Ready(Err(io::Error::from(io::ErrorKind::WriteZero)));
                }

                // Writes can be partial: advance pos, add to total.
                self.pos += n_bytes;
                self.total += n_bytes as u64;
            }

            // EOF and fully drained -> half-close the writer (sends FIN to that side).
            // NOT the other reader: the other direction keeps flowing until it EOFs too.
            if self.eof {
                ready!(w.as_mut().poll_shutdown(cx))?;
                self.done = true;
                return Poll::Ready(Ok(())); // lane is done
            }
            // buffer drained; go read again
        }
    }
}

pub async fn copy_bidirectional_with_idle_timer<A, B>(
    a: &mut A,
    b: &mut B,
    idle: Option<Duration>,
) -> io::Result<(u64, u64)>
where
    // Unpin so `Pin::new(&mut *a)` works. TcpStream is Unpin.
    A: AsyncRead + AsyncWrite + Unpin + ?Sized,
    B: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    // Why no tasks/select!: both lanes need `&mut a` (one reads it, one writes it), and the
    // borrow checker won't allow two futures to hold that. Instead ONE poll function owns
    // `&mut a` and `&mut b` and calls poll_read/poll_write one after the other. No locks.
    let (mut a_to_b, mut b_to_a) = (Lane::new(), Lane::new());
    let mut timer = idle.map(|d| (d, Box::pin(sleep(d))));

    poll_fn(|cx| -> Poll<io::Result<(u64, u64)>> {
        let mut active = false;
        // Poll both lanes on every wake: we can't know which one woke us.
        let ab = a_to_b.poll_copy(cx, Pin::new(&mut *a), Pin::new(&mut *b), &mut active)?;
        let ba = b_to_a.poll_copy(cx, Pin::new(&mut *b), Pin::new(&mut *a), &mut active)?;
        if ab.is_ready() && ba.is_ready() {
            return Poll::Ready(Ok((a_to_b.total, b_to_a.total)));
        }

        if let Some((d, sleep)) = timer.as_mut() {
            // if `active`, push the deadline out:
            // `sleep.as_mut().reset(..)` with `Instant::now() + *d`.
            if active {
                sleep.as_mut().reset(Instant::now() + *d);
            }

            // poll the timer: `sleep.as_mut().poll(cx)`
            // Poll AFTER reset, so the waker is registered for the new deadline.
            match sleep.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                // If Ready, there's been no traffic
                _ => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "idle timeout",
                    )));
                }
            }
        }
        Poll::Pending
    })
    .await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::time::timeout;

    // duplex(64) = in-memory socket pair; no real network needed.
    // client <-> [a  proxy  b] <-> upstream

    #[tokio::test]
    async fn copies_both_ways_with_half_close() {
        let (mut client, mut a) = duplex(64);
        let (mut b, mut upstream) = duplex(64);
        let proxy = tokio::spawn(async move {
            copy_bidirectional_with_idle_timer(&mut a, &mut b, Some(Duration::from_secs(5))).await
        });

        client.write_all(b"ping").await.unwrap();
        client.shutdown().await.unwrap(); // client half-closes
        let mut got = Vec::new();
        upstream.read_to_end(&mut got).await.unwrap(); // sees EOF
        assert_eq!(got, b"ping");

        upstream.write_all(b"pong!").await.unwrap(); // reply still flows after half-close
        upstream.shutdown().await.unwrap();
        let mut got = Vec::new();
        client.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"pong!");

        let res = timeout(Duration::from_secs(2), proxy).await;
        assert_eq!(res.unwrap().unwrap().unwrap(), (4, 5));
    }

    #[tokio::test]
    async fn idle_timeout_fires_and_resets_on_traffic() {
        let (mut client, mut a) = duplex(64);
        let (mut b, mut upstream) = duplex(64);
        let proxy = tokio::spawn(async move {
            copy_bidirectional_with_idle_timer(&mut a, &mut b, Some(Duration::from_millis(300)))
                .await
        });

        let start = Instant::now();
        sleep(Duration::from_millis(200)).await;
        client.write_all(b"x").await.unwrap(); // activity at ~200ms -> deadline moves to ~500ms
        let mut one = [0u8; 1];
        upstream.read_exact(&mut one).await.unwrap();

        let res = timeout(Duration::from_secs(2), proxy).await;
        let err = res.expect("idle timer never fired").unwrap().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() >= Duration::from_millis(500));
    }
}
