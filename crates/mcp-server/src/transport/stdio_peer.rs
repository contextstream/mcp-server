//! The stdio client as a tool call reaches it mid-call (`mcp_tools::peer`).
//!
//! The stdio loop handles one client message at a time. For a tool to ask the person
//! something (`elicitation/create`) while its call runs, the client's answer must be read
//! while the loop is busy with that call. So a reader task reads every line: an answer to a
//! request this server sent goes straight to whoever is waiting for it, and everything else
//! (the client's requests and notifications) is queued for the loop in arrival order. Every
//! write, the loop's answers and a call's progress or question alike, goes through one lock,
//! so lines never interleave.

use async_trait::async_trait;
use mcp_tools::peer::PeerChannel;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tracing::debug;

use super::stdio_feed::{Held, InHand};

type Answer = std::result::Result<Value, String>;
type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<Answer>>>>;

/// Writes to the client, one whole line at a time.
pub(crate) struct LineWriter<W> {
    inner: tokio::sync::Mutex<W>,
}

impl<W: AsyncWrite + Unpin + Send> LineWriter<W> {
    pub(crate) fn new(writer: W) -> Self {
        Self {
            inner: tokio::sync::Mutex::new(writer),
        }
    }

    /// Write `line` and a newline, and flush.
    pub(crate) async fn write_line(&self, line: &str) -> std::io::Result<()> {
        let mut writer = self.inner.lock().await;
        writer.write_all(line.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await
    }

    /// Lets no line be written while the guard lives; none is half written
    /// then.
    #[cfg(unix)]
    pub(crate) async fn hold(&self) -> tokio::sync::MutexGuard<'_, W> {
        self.inner.lock().await
    }
}

/// The client, for requests and notifications a tool call sends.
pub(crate) struct StdioPeer<W> {
    writer: Arc<LineWriter<W>>,
    pending: Pending,
    next_id: AtomicU64,
}

impl<W> StdioPeer<W> {
    pub(crate) fn new(writer: Arc<LineWriter<W>>) -> Self {
        Self::starting_at(writer, 1)
    }

    /// A peer whose requests are numbered from `next_id` on: a client that
    /// answers a request of the program before this one (`crate::handover`)
    /// does not answer one of this program's.
    pub(crate) fn starting_at(writer: Arc<LineWriter<W>>, next_id: u64) -> Self {
        Self {
            writer,
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: AtomicU64::new(next_id),
        }
    }

    /// The number the next request to the client gets.
    #[cfg(unix)]
    pub(crate) fn next_id(&self) -> u64 {
        self.next_id.load(Ordering::Relaxed)
    }

    /// Where the reader delivers the client's answers.
    pub(crate) fn pending(&self) -> Pending {
        self.pending.clone()
    }
}

#[async_trait]
impl<W: AsyncWrite + Unpin + Send + Sync> PeerChannel for StdioPeer<W> {
    async fn notify(&self, method: &str, params: Value) {
        let line = json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string();
        if let Err(error) = self.writer.write_line(&line).await {
            debug!(%error, method, "stdio: a notification could not be written");
        }
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Answer {
        let id = format!(
            "contextstream-{}",
            self.next_id.fetch_add(1, Ordering::Relaxed)
        );
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id.clone(), sender);
        let line =
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
        if let Err(error) = self.writer.write_line(&line).await {
            self.forget(&id);
            return Err(format!("the request could not be written: {error}"));
        }
        let mut receiver = receiver;
        let answer = match tokio::time::timeout(timeout, &mut receiver).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err("the client went away".to_string()),
            Err(_) => {
                // No further answer can be delivered once the request is forgotten; one that
                // landed as the timer fired is still the person's answer (their no must not
                // be dropped and the call go on without it).
                self.forget(&id);
                match receiver.try_recv() {
                    Ok(answer) => answer,
                    Err(_) => {
                        // Nobody waits for the answer any more: say so, so the client can
                        // take the question down instead of leaving the person to answer
                        // into nothing.
                        self.notify(
                            "notifications/cancelled",
                            json!({"requestId": id, "reason": "No answer came in time; the tool went on without one."}),
                        )
                        .await;
                        Err(format!(
                            "no answer within {} seconds",
                            timeout.as_secs().max(1)
                        ))
                    }
                }
            }
        };
        self.forget(&id);
        answer
    }
}

impl<W> StdioPeer<W> {
    fn forget(&self, id: &str) {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(id);
    }
}

/// When `message` answers a request (an `id` with a `result` or an `error`, and no
/// `method`): its id as text, and the answer.
pub(crate) fn as_answer(message: &Value) -> Option<(String, Answer)> {
    let object = message.as_object()?;
    if object.contains_key("method") {
        return None;
    }
    let id = match object.get("id")? {
        Value::String(id) => id.clone(),
        Value::Number(id) => id.to_string(),
        _ => return None,
    };
    if let Some(result) = object.get("result") {
        return Some((id, Ok(result.clone())));
    }
    let error = object.get("error")?;
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("the client refused the request");
    Some((
        id,
        Err(format!("the client answered with an error: {message}")),
    ))
}

/// A message of the client, for the loop that handles them.
pub(crate) struct ClientLine {
    pub(crate) text: String,
    /// It is handled and nothing is written in answer: the client said it to
    /// the program before this one (`crate::handover`).
    pub(crate) silent: bool,
    /// In hand until it is dealt with: dropped once its answer is written.
    pub(crate) held: Option<Held>,
}

/// What is queued for a line that is not UTF-8: no JSON, so it is answered as
/// a parse error.
const NOT_UTF8: &str = "\u{fffd}";

/// Read the client's lines until it closes stdin: answers to this server's requests go to
/// `pending`, every other non-empty line to `queue`. A client that says its roots changed
/// is also told to `roots_changed` at once, for a listing that waits for its roots while
/// the loop is busy with it (`transport::stdio_roots`). With `in_hand`, which counted what
/// `reader` reads, each line is in hand until it is dealt with (`transport::stdio_feed`).
pub(crate) async fn read_client<R: AsyncBufRead + Unpin>(
    reader: R,
    pending: Pending,
    queue: mpsc::Sender<ClientLine>,
    roots_changed: Arc<tokio::sync::Notify>,
    in_hand: Option<Arc<InHand>>,
) {
    let mut reader = reader;
    let mut bytes = Vec::new();
    loop {
        // Read as bytes: a line that is not UTF-8 is one bad message, which
        // the loop answers with a parse error, not the end of the session.
        bytes.clear();
        let read = match reader.read_until(b'\n', &mut bytes).await {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) => {
                debug!(%error, "stdio: reading the client stopped");
                break;
            }
        };
        let held = in_hand.as_ref().map(|in_hand| in_hand.hold(read));
        // Never repaired into a message the client did not send.
        let line = std::str::from_utf8(&bytes).unwrap_or(NOT_UTF8).trim();
        if line.is_empty() {
            continue;
        }
        let message = serde_json::from_str::<Value>(line).ok();
        if let Some((id, answer)) = message.as_ref().and_then(as_answer) {
            let waiting = pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&id);
            match waiting {
                Some(sender) => {
                    let _ = sender.send(answer);
                }
                None => debug!(
                    id,
                    "stdio: an answer to no request this server is waiting on"
                ),
            }
            continue;
        }
        if message
            .as_ref()
            .and_then(|message| message.get("method"))
            .and_then(Value::as_str)
            == Some(super::stdio_roots::ROOTS_LIST_CHANGED)
        {
            roots_changed.notify_one();
        }
        let line = ClientLine {
            text: line.to_string(),
            silent: false,
            held,
        };
        if queue.send(line).await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, BufReader};

    #[test]
    fn tells_answers_from_requests() {
        assert_eq!(
            as_answer(
                &json!({"jsonrpc": "2.0", "id": "contextstream-1", "result": {"action": "accept"}})
            ),
            Some((
                "contextstream-1".to_string(),
                Ok(json!({"action": "accept"}))
            ))
        );
        assert!(matches!(
            as_answer(&json!({"jsonrpc": "2.0", "id": 4, "error": {"code": -1, "message": "no"}})),
            Some((id, Err(_))) if id == "4"
        ));
        assert_eq!(
            as_answer(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {}})),
            None
        );
        assert_eq!(
            as_answer(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})),
            None
        );
    }

    #[tokio::test]
    async fn a_question_mid_call_gets_its_answer_while_requests_queue() {
        // What the server writes.
        let (server_out, mut client_in) = tokio::io::duplex(64 * 1024);
        // What the client writes.
        let (mut client_out, server_in) = tokio::io::duplex(64 * 1024);

        let writer = Arc::new(LineWriter::new(server_out));
        let peer = Arc::new(StdioPeer::new(writer.clone()));
        let (queue_tx, mut queue_rx) = mpsc::channel(8);
        let roots_changed = Arc::new(tokio::sync::Notify::new());
        tokio::spawn(read_client(
            BufReader::new(server_in),
            peer.pending(),
            queue_tx,
            roots_changed.clone(),
            None,
        ));

        // The question is answered below; its limit only catches a hang, not
        // a busy host slow to run the client's side.
        let asking = {
            let peer = peer.clone();
            tokio::spawn(async move {
                peer.request(
                    "elicitation/create",
                    json!({"message": "Go?"}),
                    Duration::from_secs(60),
                )
                .await
            })
        };

        // The client sees the question, sends another request first, then answers.
        let mut seen = vec![0u8; 4096];
        let read = client_in.read(&mut seen).await.unwrap();
        let question: Value = serde_json::from_slice(&seen[..read]).unwrap();
        assert_eq!(question["method"], "elicitation/create");
        let id = question["id"].as_str().unwrap().to_string();
        client_out
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        client_out
            .write_all(
                format!(
                    "{}\n",
                    json!({"jsonrpc": "2.0", "id": id, "result": {"action": "decline"}})
                )
                .as_bytes(),
            )
            .await
            .unwrap();

        let answer = asking.await.unwrap();
        assert_eq!(answer, Ok(json!({"action": "decline"})));
        let queued = queue_rx.recv().await.unwrap().text;
        assert!(queued.contains("\"ping\""));
        assert!(peer.pending().lock().unwrap().is_empty());

        // A change of roots is queued like any notification, and said at once.
        client_out
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/roots/list_changed\"}\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(60), roots_changed.notified())
            .await
            .expect("the change is said");
        let queued = queue_rx.recv().await.unwrap().text;
        assert!(queued.contains("roots/list_changed"));

        // A notification goes out as one line.
        peer.notify(
            "notifications/progress",
            json!({"progressToken": 1, "progress": 5}),
        )
        .await;
        let read = client_in.read(&mut seen).await.unwrap();
        let note: Value = serde_json::from_slice(seen[..read].trim_ascii()).unwrap();
        assert_eq!(note["method"], "notifications/progress");

        // Closing stdin ends the reader and the queue.
        drop(client_out);
        assert!(queue_rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn a_line_that_is_not_utf8_is_one_bad_message_and_the_next_is_read() {
        let (mut client_out, server_in) = tokio::io::duplex(1024);
        let (queue_tx, mut queue_rx) = mpsc::channel::<ClientLine>(4);
        let (server_out, _client_in) = tokio::io::duplex(1024);
        let peer = StdioPeer::new(Arc::new(LineWriter::new(server_out)));
        tokio::spawn(read_client(
            tokio::io::BufReader::new(server_in),
            peer.pending(),
            queue_tx,
            Arc::new(tokio::sync::Notify::new()),
            None,
        ));
        client_out
            .write_all(b"\xff\xfe\n{\"id\":1}\r\n{\"id\":2}")
            .await
            .unwrap();
        drop(client_out);
        let mut next = async || queue_rx.recv().await.map(|line| line.text);
        let bad = next().await.expect("the bad line is answered");
        assert!(serde_json::from_str::<Value>(&bad).is_err(), "{bad}");
        assert_eq!(next().await.as_deref(), Some("{\"id\":1}"));
        // A last line without its newline is read too, as before.
        assert_eq!(next().await.as_deref(), Some("{\"id\":2}"));
        assert_eq!(next().await, None);
    }

    #[tokio::test]
    async fn an_unanswered_question_times_out_and_is_forgotten() {
        let (server_out, mut client_in) = tokio::io::duplex(64 * 1024);
        let peer = StdioPeer::new(Arc::new(LineWriter::new(server_out)));
        let answer = peer
            .request("elicitation/create", json!({}), Duration::from_millis(50))
            .await;
        assert!(answer.unwrap_err().contains("no answer"));
        assert!(peer.pending().lock().unwrap().is_empty());

        // The client is told the server stopped waiting, so it can take the question down
        // rather than leave the person answering into nothing.
        let mut seen = vec![0u8; 4096];
        let mut written = String::new();
        // The bound only catches a cancel that never comes.
        while written.lines().count() < 2 {
            let read = tokio::time::timeout(Duration::from_secs(60), client_in.read(&mut seen))
                .await
                .unwrap_or_else(|_| panic!("the client was told nothing more: {written}"))
                .unwrap();
            assert!(read > 0, "the client got: {written}");
            written.push_str(std::str::from_utf8(&seen[..read]).unwrap());
        }
        let lines: Vec<Value> = written
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["method"], "elicitation/create");
        assert_eq!(lines[1]["method"], "notifications/cancelled");
        assert_eq!(lines[1]["params"]["requestId"], lines[0]["id"]);
        assert!(lines[1]["params"]["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty()));
    }
}
