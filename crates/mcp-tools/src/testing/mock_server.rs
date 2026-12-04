//! A mock API's connections, served until the test is done with them.
//!
//! A mock API that stops once its client has been quiet for two seconds
//! fails a test on a busy host: the client can be kept from its next request
//! for longer than that, and the request then finds no server. Here the
//! quiet moment counts only once the test awaits the server for what it saw;
//! until then the server waits for each connection as long as it takes to
//! notice a hang.

use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// How long the server waits for a connection while the test runs. A busy
/// host keeps a client from its next request far less: this bound only ends
/// a test that hung.
const WHILE_THE_TEST_RUNS: Duration = Duration::from_secs(60);

/// How long the server still waits for a connection once the test awaits
/// it, so that a request already on its way is served as it was before.
const ONCE_THE_TEST_IS_DONE: Duration = Duration::from_secs(2);

/// The connections a mock API serves, one at a time.
pub struct MockConnections {
    listener: TcpListener,
    done: oneshot::Receiver<()>,
    test_done: bool,
}

impl MockConnections {
    /// The connections to `listener`, and the switch that tells them the test
    /// is done, which [`ServedRequests`] holds.
    pub fn new(listener: TcpListener) -> (Self, oneshot::Sender<()>) {
        let (switch, done) = oneshot::channel();
        let connections = Self {
            listener,
            done,
            test_done: false,
        };
        (connections, switch)
    }

    /// The next connection, or `None` once none came for
    /// [`ONCE_THE_TEST_IS_DONE`] after the test was done (or for
    /// [`WHILE_THE_TEST_RUNS`] before it), or when it cannot be accepted.
    pub async fn accept(&mut self) -> Option<TcpStream> {
        loop {
            let wait = if self.test_done {
                ONCE_THE_TEST_IS_DONE
            } else {
                WHILE_THE_TEST_RUNS
            };
            tokio::select! {
                accepted = tokio::time::timeout(wait, self.listener.accept()) => {
                    return match accepted {
                        Ok(Ok((socket, _))) => Some(socket),
                        _ => None,
                    };
                }
                _ = &mut self.done, if !self.test_done => self.test_done = true,
            }
        }
    }
}

/// A mock API's task. Awaiting it, as its `JoinHandle` was awaited, tells the
/// server the test is done and yields what the server saw; dropping it tells
/// the server too.
pub struct ServedRequests<T> {
    task: tokio::task::JoinHandle<T>,
    done: oneshot::Sender<()>,
}

impl<T> ServedRequests<T> {
    /// `task`, serving connections whose switch is `done`.
    pub fn new(task: tokio::task::JoinHandle<T>, done: oneshot::Sender<()>) -> Self {
        Self { task, done }
    }
}

impl<T> std::future::IntoFuture for ServedRequests<T> {
    type Output = Result<T, tokio::task::JoinError>;
    type IntoFuture = tokio::task::JoinHandle<T>;

    fn into_future(self) -> Self::IntoFuture {
        drop(self.done);
        self.task
    }
}
