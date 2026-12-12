//! A minimal Chrome DevTools Protocol client (ARCHITECTURE.md §8d).
//!
//! Messages are JSON objects, each followed by a NUL byte: the framing of
//! `--remote-debugging-pipe`. Commands carry an `id` and an optional
//! `sessionId` (flat sessions: one connection for the browser and every
//! attached target); responses are matched by `id`; everything else is an
//! event, broadcast to subscribers.
//!
//! The client is generic over the byte streams, so tests drive it with an
//! in-memory fake browser.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, broadcast, mpsc, oneshot};

/// How long a command waits for its response by default.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// The largest message read from the browser (a full-page screenshot is
/// the biggest). A larger one closes the connection.
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024 * 1024;

/// Events buffered per subscriber before it lags.
const EVENT_CAPACITY: usize = 4096;

/// Why a command failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CdpError {
    #[error("the browser connection is closed")]
    Closed,
    #[error("the browser did not answer {method} within {timeout:?}")]
    Timeout { method: String, timeout: Duration },
    /// The browser answered with an error.
    #[error("{method}: {message} ({code})")]
    Protocol {
        method: String,
        code: i64,
        message: String,
    },
    #[error("cancelled")]
    Cancelled,
}

/// An event from the browser or one of its targets.
#[derive(Debug, Clone, PartialEq)]
pub struct CdpEvent {
    /// The flat session of the target it came from; `None` for the browser.
    pub session_id: Option<String>,
    pub method: String,
    pub params: Value,
}

type Reply = Result<Value, (i64, String)>;

struct Inner {
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Reply>>>,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    events: broadcast::Sender<CdpEvent>,
    closed: AtomicBool,
    closed_notify: Notify,
}

impl Inner {
    fn pending(&self) -> MutexGuard<'_, HashMap<u64, oneshot::Sender<Reply>>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            // Dropping the senders fails every waiting call with `Closed`.
            self.pending().clear();
            self.closed_notify.notify_waiters();
        }
    }
}

/// A CDP connection. Cheap to clone; clones share it. Must be created
/// inside a tokio runtime (it spawns its reader and writer tasks).
#[derive(Clone)]
pub struct CdpClient {
    inner: Arc<Inner>,
}

impl fmt::Debug for CdpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdpClient")
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

impl CdpClient {
    /// Starts reading `reader` and writing `writer` (Chrome's fd 4 and fd
    /// 3) on the current runtime.
    pub fn connect<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, rx) = mpsc::unbounded_channel();
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let inner = Arc::new(Inner {
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            tx,
            events,
            closed: AtomicBool::new(false),
            closed_notify: Notify::new(),
        });
        drop(tokio::spawn(write_loop(writer, rx)));
        drop(tokio::spawn(read_loop(reader, Arc::clone(&inner))));
        Self { inner }
    }

    /// Events from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.inner.events.subscribe()
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    /// Resolves once the connection is closed (the browser exited).
    pub async fn closed(&self) {
        loop {
            let notified = self.inner.closed_notify.notified();
            if self.is_closed() {
                return;
            }
            notified.await;
        }
    }

    /// Marks the connection closed: waiting and later calls fail with
    /// [`CdpError::Closed`].
    pub fn close(&self) {
        self.inner.close();
    }

    /// Sends `method` (to the target of `session`, or the browser) and waits
    /// up to [`DEFAULT_CALL_TIMEOUT`] for the result.
    pub async fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, CdpError> {
        self.call_timeout(session, method, params, DEFAULT_CALL_TIMEOUT)
            .await
    }

    /// [`call`](Self::call) with its own timeout.
    pub async fn call_timeout(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        if self.is_closed() {
            return Err(CdpError::Closed);
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            message["sessionId"] = Value::String(session.to_owned());
        }
        let mut bytes = serde_json::to_vec(&message).map_err(|_| CdpError::Closed)?;
        bytes.push(0);
        let (tx, rx) = oneshot::channel();
        self.inner.pending().insert(id, tx);
        if self.inner.tx.send(bytes).is_err() {
            self.inner.pending().remove(&id);
            return Err(CdpError::Closed);
        }
        let outcome = tokio::time::timeout(timeout, rx).await;
        self.inner.pending().remove(&id);
        match outcome {
            Err(_) => Err(CdpError::Timeout {
                method: method.to_owned(),
                timeout,
            }),
            Ok(Err(_)) => Err(CdpError::Closed),
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err((code, message)))) => Err(CdpError::Protocol {
                method: method.to_owned(),
                code,
                message,
            }),
        }
    }
}

async fn write_loop<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
) {
    while let Some(bytes) = rx.recv().await {
        if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
            break;
        }
    }
}

async fn read_loop<R: AsyncRead + Unpin>(reader: R, inner: Arc<Inner>) {
    let mut reader = BufReader::with_capacity(64 * 1024, reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match read_message(&mut reader, &mut buf).await {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => {
                tracing::warn!(error = %e, "CDP read failed; closing the connection");
                break;
            }
        }
        if inner.closed.load(Ordering::SeqCst) {
            break;
        }
        let Ok(message) = serde_json::from_slice::<Value>(&buf) else {
            tracing::debug!("ignoring a malformed CDP message");
            continue;
        };
        dispatch(&inner, message);
    }
    inner.close();
}

/// Reads one NUL-terminated message into `buf`. `false` at a clean end of
/// stream.
async fn read_message<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut Vec<u8>,
) -> std::io::Result<bool> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(false);
        }
        let (chunk, done) = match available.iter().position(|&b| b == 0) {
            Some(i) => (&available[..i], Some(i + 1)),
            None => (available, None),
        };
        if buf.len() + chunk.len() > MAX_MESSAGE_BYTES {
            return Err(std::io::Error::other(format!(
                "a CDP message is larger than {MAX_MESSAGE_BYTES} bytes"
            )));
        }
        buf.extend_from_slice(chunk);
        match done {
            Some(consumed) => {
                reader.consume(consumed);
                return Ok(true);
            }
            None => {
                let n = chunk.len();
                reader.consume(n);
            }
        }
    }
}

fn dispatch(inner: &Inner, mut message: Value) {
    if let Some(id) = message.get("id").and_then(Value::as_u64) {
        let Some(tx) = inner.pending().remove(&id) else {
            return;
        };
        let reply = match message.get_mut("error") {
            Some(error) => Err((
                error.get("code").and_then(Value::as_i64).unwrap_or(0),
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
                    .to_owned(),
            )),
            None => Ok(message
                .get_mut("result")
                .map(Value::take)
                .unwrap_or(Value::Null)),
        };
        let _ = tx.send(reply);
        return;
    }
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return;
    };
    let event = CdpEvent {
        session_id: message
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        method: method.to_owned(),
        params: message
            .get_mut("params")
            .map(Value::take)
            .unwrap_or(Value::Null),
    };
    // No subscribers is fine.
    let _ = inner.events.send(event);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, duplex};

    /// A browser that answers every command with `{"echo": method}`, fails
    /// `Fail.me`, never answers `Hang.up`, and emits an event before each
    /// answer.
    async fn fake_browser(stream: tokio::io::DuplexStream) {
        let (read, mut write) = tokio::io::split(stream);
        let mut reader = BufReader::new(read);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if !read_message(&mut reader, &mut buf).await.unwrap() {
                return;
            }
            let msg: Value = serde_json::from_slice(&buf).unwrap();
            let method = msg["method"].as_str().unwrap().to_owned();
            if method == "Hang.up" {
                continue;
            }
            let mut event = json!({"method": "Test.event", "params": {"for": method}});
            if let Some(s) = msg.get("sessionId") {
                event["sessionId"] = s.clone();
            }
            let reply = if method == "Fail.me" {
                json!({"id": msg["id"], "error": {"code": -32000, "message": "nope"}})
            } else {
                json!({"id": msg["id"], "result": {"echo": method, "session": msg.get("sessionId")}})
            };
            for m in [event, reply] {
                let mut bytes = serde_json::to_vec(&m).unwrap();
                bytes.push(0);
                write.write_all(&bytes).await.unwrap();
            }
        }
    }

    fn pair() -> (CdpClient, tokio::task::JoinHandle<()>) {
        let (ours, theirs) = duplex(1024);
        let browser = tokio::spawn(fake_browser(theirs));
        let (read, write) = tokio::io::split(ours);
        (CdpClient::connect(read, write), browser)
    }

    #[tokio::test]
    async fn commands_are_matched_to_responses_and_events_broadcast() {
        let (client, _browser) = pair();
        let mut events = client.subscribe();
        let a = client.call(None, "Browser.getVersion", json!({}));
        let b = client.call(Some("S1"), "Page.enable", json!({}));
        let (a, b) = tokio::join!(a, b);
        assert_eq!(a.unwrap()["echo"], "Browser.getVersion");
        let b = b.unwrap();
        assert_eq!(
            (b["echo"].as_str(), b["session"].as_str()),
            (Some("Page.enable"), Some("S1"))
        );
        let mut seen = Vec::new();
        for _ in 0..2 {
            let e = events.recv().await.unwrap();
            seen.push((e.session_id, e.params["for"].as_str().unwrap().to_owned()));
        }
        seen.sort();
        assert_eq!(
            seen,
            [
                (None, "Browser.getVersion".to_owned()),
                (Some("S1".to_owned()), "Page.enable".to_owned())
            ]
        );
    }

    #[tokio::test]
    async fn errors_timeouts_and_close() {
        let (client, browser) = pair();
        let err = client.call(None, "Fail.me", json!({})).await.unwrap_err();
        assert!(
            matches!(&err, CdpError::Protocol { code: -32000, message, .. } if message == "nope"),
            "{err:?}"
        );
        let err = client
            .call_timeout(None, "Hang.up", json!({}), Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(matches!(err, CdpError::Timeout { .. }));

        // A call waiting when the browser goes away fails with Closed.
        let waiting = {
            let client = client.clone();
            tokio::spawn(async move { client.call(None, "Hang.up", json!({})).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        browser.abort();
        let _ = browser.await;
        assert_eq!(waiting.await.unwrap().unwrap_err(), CdpError::Closed);
        tokio::time::timeout(Duration::from_secs(1), client.closed())
            .await
            .unwrap();
        assert_eq!(
            client.call(None, "X.y", json!({})).await.unwrap_err(),
            CdpError::Closed
        );
    }

    #[tokio::test]
    async fn framing_handles_split_and_joined_messages() {
        let (ours, mut theirs) = duplex(64);
        let (read, write) = tokio::io::split(ours);
        let client = CdpClient::connect(read, write);
        let mut events = client.subscribe();
        let call = tokio::spawn({
            let client = client.clone();
            async move { client.call(None, "A.b", json!({})).await }
        });
        // Read the command, then answer in pieces with an event glued on.
        let mut got = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            theirs.read_exact(&mut byte).await.unwrap();
            if byte[0] == 0 {
                break;
            }
            got.push(byte[0]);
        }
        let id = serde_json::from_slice::<Value>(&got).unwrap()["id"].clone();
        let text = format!(
            "{}\0{}\0",
            json!({"id": id, "result": {"ok": true}}),
            json!({"method": "E.v", "params": {"n": 1}})
        );
        for piece in text.as_bytes().chunks(7) {
            theirs.write_all(piece).await.unwrap();
        }
        assert_eq!(call.await.unwrap().unwrap(), json!({"ok": true}));
        assert_eq!(events.recv().await.unwrap().method, "E.v");
    }
}
