//! The client's input of a local server, in hand until it is dealt with.
//!
//! A local server that updated itself goes on as the new release in its own
//! process (`crate::handover`). The pipes to the client stay open, but what
//! the old program had read and not answered would be gone with it, and the
//! client would wait for that answer for good. So:
//!
//! - What was read is in hand until the message it belongs to was dealt with
//!   ([`Held`]).
//! - A thread waits until there is something to read without taking it, and
//!   only then reads. (A plain read that waits for input, as
//!   `tokio::io::stdin` always has one under way, takes whatever comes next,
//!   whenever it comes.)
//! - The program is exchanged with nothing in hand and the reading held back
//!   ([`InHand::while_empty`]). What the client sends meanwhile stays in the
//!   pipe, and the new program reads it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// How much of the client's input was read and is not dealt with yet.
#[derive(Debug, Default)]
pub(crate) struct InHand {
    bytes: AtomicUsize,
    /// Held while input is read, and while nothing may be read.
    #[cfg(unix)]
    reading: std::sync::Mutex<()>,
}

impl InHand {
    /// `bytes` of what was read, until they are dealt with: when the value is
    /// dropped.
    pub(crate) fn hold(self: &Arc<Self>, bytes: usize) -> Held {
        Held {
            in_hand: self.clone(),
            bytes,
        }
    }

    /// Runs `run` if nothing is in hand, and reads nothing while it runs.
    #[cfg(unix)]
    pub(crate) fn while_empty<T>(&self, run: impl FnOnce() -> T) -> Option<T> {
        use std::sync::TryLockError;

        let _reading = match self.reading.try_lock() {
            Ok(reading) => reading,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        (self.bytes.load(Ordering::SeqCst) == 0).then(run)
    }

    /// One read of `input`, counted as in hand.
    #[cfg(unix)]
    fn read(&self, input: &mut impl std::io::Read, chunk: &mut [u8]) -> std::io::Result<usize> {
        let _reading = self
            .reading
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let read = input.read(chunk)?;
        self.bytes.fetch_add(read, Ordering::SeqCst);
        Ok(read)
    }
}

/// A message of the client that is in hand until this is dropped.
#[derive(Debug)]
pub(crate) struct Held {
    in_hand: Arc<InHand>,
    bytes: usize,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.in_hand.bytes.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

#[cfg(unix)]
pub(crate) use feed::stdin;

#[cfg(unix)]
mod feed {
    use super::InHand;
    use std::io;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{ready, Context, Poll};
    use std::time::Duration;
    use tokio::io::{AsyncRead, ReadBuf};
    use tokio::sync::mpsc;

    /// The most one read takes: what a pipe holds on Linux.
    const CHUNK_BYTES: usize = 64 * 1024;

    /// The pause before an input is asked again that said it had nothing.
    const ASK_AGAIN: Duration = Duration::from_millis(10);

    /// What the reading thread brings, in the order it was read.
    pub(crate) struct Feed {
        chunks: mpsc::Receiver<io::Result<Vec<u8>>>,
        chunk: Vec<u8>,
        /// How much of `chunk` was given out.
        given: usize,
    }

    impl AsyncRead for Feed {
        fn poll_read(
            self: Pin<&mut Self>,
            context: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            while this.given == this.chunk.len() {
                match ready!(this.chunks.poll_recv(context)) {
                    Some(Ok(chunk)) => {
                        this.chunk = chunk;
                        this.given = 0;
                    }
                    Some(Err(error)) => return Poll::Ready(Err(error)),
                    // The client closed its end.
                    None => return Poll::Ready(Ok(())),
                }
            }
            let rest = &this.chunk[this.given..];
            let size = rest.len().min(buffer.remaining());
            buffer.put_slice(&rest[..size]);
            this.given += size;
            Poll::Ready(Ok(()))
        }
    }

    /// This process's own input, counted in `in_hand`. It is read here and
    /// nowhere else: `std::io::stdin` would read ahead into a buffer of its
    /// own.
    pub(crate) fn stdin(in_hand: Arc<InHand>) -> io::Result<Feed> {
        feed(io::stdin().as_fd().try_clone_to_owned()?, in_hand)
    }

    /// Reads `input` on a thread of its own until it ends or nobody takes what
    /// is read.
    pub(super) fn feed(input: OwnedFd, in_hand: Arc<InHand>) -> io::Result<Feed> {
        let (sender, chunks) = mpsc::channel(1);
        std::thread::Builder::new()
            .name("client-input".to_string())
            .spawn(move || {
                let mut input = std::fs::File::from(input);
                let mut chunk = vec![0_u8; CHUNK_BYTES];
                loop {
                    wait_for_input(input.as_fd());
                    let read = match in_hand.read(&mut input, &mut chunk) {
                        Ok(0) => break,
                        Ok(read) => Ok(chunk[..read].to_vec()),
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(ASK_AGAIN);
                            continue;
                        }
                        Err(error) => Err(error),
                    };
                    let ended = read.is_err();
                    if sender.blocking_send(read).is_err() || ended {
                        break;
                    }
                }
            })?;
        Ok(Feed {
            chunks,
            chunk: Vec::new(),
            given: 0,
        })
    }

    /// Returns once `input` has something to read or has ended, and takes
    /// nothing from it. For an input that cannot be waited for it returns at
    /// once; the read then waits, and holds an update back until it is over.
    fn wait_for_input(input: BorrowedFd<'_>) {
        let mut wanted = libc::pollfd {
            fd: input.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `wanted` is one valid `pollfd` for as long as the call takes,
        // and its descriptor is open while it is borrowed.
        while unsafe { libc::poll(&mut wanted, 1, -1) } < 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};

    /// Only catches a hang.
    const HANG: Duration = Duration::from_secs(60);

    struct Editor {
        pipe: std::io::PipeWriter,
        in_hand: Arc<InHand>,
        lines: BufReader<feed::Feed>,
    }

    impl Editor {
        fn new() -> Self {
            let (reader, pipe) = std::io::pipe().expect("pipe");
            let in_hand = Arc::new(InHand::default());
            let lines = BufReader::new(
                feed::feed(reader.into(), in_hand.clone()).expect("the reading thread"),
            );
            Self {
                pipe,
                in_hand,
                lines,
            }
        }

        async fn line(&mut self) -> (String, Held) {
            let mut line = String::new();
            let read = tokio::time::timeout(HANG, self.lines.read_line(&mut line))
                .await
                .expect("a line comes")
                .expect("read");
            (line, self.in_hand.hold(read))
        }

        /// Waits until as much as `bytes` was read and not dealt with.
        async fn until_in_hand(&self, bytes: usize) {
            tokio::time::timeout(HANG, async {
                while self.in_hand.bytes.load(Ordering::SeqCst) != bytes {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("it is read");
        }

        fn is_free(&self) -> bool {
            self.in_hand.while_empty(|| ()).is_some()
        }
    }

    #[tokio::test]
    async fn a_message_is_in_hand_until_it_is_dealt_with() {
        let mut client = Editor::new();
        assert!(client.is_free());

        client.pipe.write_all(b"one\ntwo\n").expect("write");
        let (one, first) = client.line().await;
        assert_eq!(one, "one\n");
        assert!(!client.is_free(), "both were read");
        drop(first);
        assert!(!client.is_free(), "the second was read too");
        let (two, second) = client.line().await;
        assert_eq!(two, "two\n");
        assert!(!client.is_free());
        drop(second);
        assert!(client.is_free());
    }

    #[tokio::test]
    async fn half_a_message_is_in_hand_too() {
        let mut client = Editor::new();
        client.pipe.write_all(b"half").expect("write");
        client.until_in_hand(4).await;
        assert!(!client.is_free());
        client.pipe.write_all(b" and half\n").expect("write");
        let (line, held) = client.line().await;
        assert_eq!(line, "half and half\n");
        drop(held);
        assert!(client.is_free());
    }

    #[tokio::test]
    async fn what_comes_while_nothing_may_be_read_stays_in_the_pipe() {
        let mut client = Editor::new();
        for round in 0..20 {
            let line = format!("round {round}\n");
            let mut pipe = client.pipe.try_clone().expect("pipe");
            let in_hand = client.in_hand.clone();
            let bytes = line.clone();
            // As an update exchanges the program: on a thread that waits for
            // nothing else.
            let read = tokio::task::spawn_blocking(move || {
                in_hand.while_empty(|| {
                    pipe.write_all(bytes.as_bytes()).expect("write");
                    // Long enough for the thread that waits for input to wake up.
                    std::thread::sleep(Duration::from_millis(5));
                    in_hand.bytes.load(Ordering::SeqCst)
                })
            })
            .await
            .expect("no panic");
            assert_eq!(read, Some(0), "read while it may not be");
            let (seen, held) = client.line().await;
            assert_eq!(seen, line);
            drop(held);
        }
    }

    #[tokio::test]
    async fn a_message_larger_than_one_read_comes_whole_and_the_end_is_seen() {
        let mut client = Editor::new();
        let long = "x".repeat(300 * 1024) + "\n";
        let mut pipe = client.pipe.try_clone().expect("pipe");
        let sent = long.clone();
        let writing = std::thread::spawn(move || pipe.write_all(sent.as_bytes()).expect("write"));
        let (line, held) = client.line().await;
        assert!(line == long, "{} bytes came", line.len());
        writing.join().expect("written");
        assert!(!client.is_free());
        drop(held);
        assert!(client.is_free());

        let Editor {
            pipe, mut lines, ..
        } = client;
        drop(pipe);
        let mut rest = String::new();
        let read = tokio::time::timeout(HANG, lines.read_line(&mut rest))
            .await
            .expect("the end is seen")
            .expect("read");
        assert_eq!(read, 0);
    }
}
