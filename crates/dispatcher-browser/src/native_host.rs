//! The native-messaging host: a relay between Chrome (stdio frames) and the
//! daemon's bridge socket (JSON lines). ARCHITECTURE.md §8c, "Transport".
//!
//! It interprets nothing but its own few messages: `native_hello` (sent to
//! the daemon first), `bridge` (state for the extension), `start_daemon`
//! (from the extension's popup). Everything else is relayed as is.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use crate::framing::{read_frame, read_line, write_frame, write_line};
use crate::wire::{
    MAX_FROM_EXTENSION_BYTES, MAX_TO_EXTENSION_BYTES, NativeHostInfo, PROTOCOL_VERSION, ToDaemon,
};

/// Starts the daemon when the extension asks (`start_daemon`).
pub type StartDaemon = Box<dyn Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// How the relay runs.
pub struct NativeHostOptions {
    /// The daemon's bridge socket.
    pub bridge_socket: PathBuf,
    /// `chrome-extension://<id>/`: Chrome's first argument.
    pub origin: String,
    /// How often to retry the bridge socket while the daemon is down.
    pub retry: Duration,
    /// Called on `start_daemon`; `None` answers that it can't.
    pub start_daemon: Option<StartDaemon>,
    /// This relay runs in what looks like a coding agent's shell; sent in
    /// `native_hello` so the bridge refuses popup actions through it.
    pub agent_env: bool,
}

impl fmt::Debug for NativeHostOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeHostOptions")
            .field("bridge_socket", &self.bridge_socket)
            .field("origin", &self.origin)
            .field("retry", &self.retry)
            .field("agent_env", &self.agent_env)
            .finish_non_exhaustive()
    }
}

enum FromChrome {
    Message(Vec<u8>),
    Closed,
}

/// Relays until Chrome closes stdin. Errors only for stdout failures
/// (Chrome went away); a missing daemon is waited for, not an error.
pub async fn run<R, W>(stdin: R, mut stdout: W, options: NativeHostOptions) -> io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let (chrome_tx, mut chrome_rx) = mpsc::channel::<FromChrome>(64);
    let reader = tokio::spawn(async move {
        let mut stdin = stdin;
        loop {
            match read_frame(&mut stdin, MAX_FROM_EXTENSION_BYTES).await {
                Ok(Some(frame)) => {
                    if chrome_tx.send(FromChrome::Message(frame)).await.is_err() {
                        return;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "bad frame from Chrome");
                    break;
                }
            }
        }
        let _ = chrome_tx.send(FromChrome::Closed).await;
    });
    let result = relay(&mut chrome_rx, &mut stdout, &options).await;
    reader.abort();
    match result {
        // Chrome closed the pipe while we were telling it something: it is
        // gone, which is how a native host normally ends.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

async fn send_chrome<W: AsyncWrite + Unpin>(stdout: &mut W, message: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(message).map_err(io::Error::other)?;
    write_frame(stdout, &bytes, MAX_TO_EXTENSION_BYTES).await
}

fn message_type(frame: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(frame)
        .ok()?
        .get("type")?
        .as_str()
        .map(str::to_owned)
}

async fn relay<W: AsyncWrite + Unpin>(
    chrome: &mut mpsc::Receiver<FromChrome>,
    stdout: &mut W,
    options: &NativeHostOptions,
) -> io::Result<()> {
    let mut last_waiting: Option<String> = None;
    loop {
        let stream = match UnixStream::connect(&options.bridge_socket).await {
            Ok(stream) => stream,
            Err(e) => {
                let detail = if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) {
                    "the Dispatcher daemon is not running".to_owned()
                } else {
                    format!("cannot reach the Dispatcher daemon: {e}")
                };
                if last_waiting.as_deref() != Some(detail.as_str()) {
                    send_chrome(
                        stdout,
                        &json!({"type": "bridge", "state": "waiting", "detail": detail}),
                    )
                    .await?;
                    last_waiting = Some(detail);
                }
                // Wait for the retry, or handle what Chrome sends meanwhile.
                let retry = tokio::time::sleep(options.retry);
                tokio::pin!(retry);
                loop {
                    tokio::select! {
                        () = &mut retry => break,
                        message = chrome.recv() => match message {
                            None | Some(FromChrome::Closed) => return Ok(()),
                            Some(FromChrome::Message(frame)) => {
                                if message_type(&frame).as_deref() == Some("start_daemon") {
                                    let detail = start(options).await;
                                    send_chrome(stdout, &json!({"type": "bridge", "state": "waiting", "detail": detail})).await?;
                                    last_waiting = Some(detail);
                                    break;
                                }
                                // Nobody to give it to.
                                tracing::debug!("dropping a message while the daemon is down");
                            }
                        },
                    }
                }
                continue;
            }
        };
        last_waiting = None;
        match connected(stream, chrome, stdout, options).await? {
            Ended::Chrome => return Ok(()),
            Ended::Daemon => {}
            // The daemon refused us (untrusted id, protocol mismatch): the
            // extension has shown why; retrying soon would only repeat it.
            Ended::Refused => {
                tokio::select! {
                    () = tokio::time::sleep(REFUSED_PAUSE) => {}
                    message = chrome.recv() => match message {
                        None | Some(FromChrome::Closed) => return Ok(()),
                        // A new hello (the user fixed something) retries now.
                        Some(FromChrome::Message(_)) => {}
                    },
                }
            }
        }
    }
}

async fn start(options: &NativeHostOptions) -> String {
    match &options.start_daemon {
        Some(start) => match start().await {
            Ok(()) => "starting the Dispatcher daemon…".to_owned(),
            Err(e) => format!("cannot start the Dispatcher daemon: {e}"),
        },
        None => "start the daemon with `dispatch daemon start`".to_owned(),
    }
}

/// How long to wait before reconnecting after the daemon refused us.
const REFUSED_PAUSE: Duration = Duration::from_secs(60);

enum Ended {
    Chrome,
    Daemon,
    Refused,
}

async fn connected<W: AsyncWrite + Unpin>(
    stream: UnixStream,
    chrome: &mut mpsc::Receiver<FromChrome>,
    stdout: &mut W,
    options: &NativeHostOptions,
) -> io::Result<Ended> {
    let (read, mut write) = stream.into_split();
    let hello = ToDaemon::NativeHello {
        protocol: PROTOCOL_VERSION,
        origin: options.origin.clone(),
        native_host: NativeHostInfo {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id(),
        },
        agent_env: options.agent_env,
    };
    let line = serde_json::to_vec(&hello).map_err(io::Error::other)?;
    if write_line(&mut write, &line).await.is_err() {
        return Ok(Ended::Daemon);
    }
    send_chrome(stdout, &json!({"type": "bridge", "state": "connected"})).await?;

    let (daemon_tx, mut daemon_rx) = mpsc::channel::<Option<Vec<u8>>>(64);
    let reader = tokio::spawn(async move {
        let mut reader = BufReader::new(read);
        while let Ok(Some(line)) = read_line(&mut reader, MAX_FROM_EXTENSION_BYTES).await {
            if daemon_tx.send(Some(line)).await.is_err() {
                return;
            }
        }
        let _ = daemon_tx.send(None).await;
    });

    let mut refused = false;
    let ended = loop {
        tokio::select! {
            message = chrome.recv() => match message {
                None | Some(FromChrome::Closed) => break Ended::Chrome,
                Some(FromChrome::Message(frame)) => {
                    let Ok(value) = serde_json::from_slice::<Value>(&frame) else {
                        tracing::debug!("dropping a non-JSON message from Chrome");
                        continue;
                    };
                    if value.get("type").and_then(Value::as_str) == Some("start_daemon") {
                        send_chrome(stdout, &json!({"type": "bridge", "state": "connected"})).await?;
                        continue;
                    }
                    // Re-encoding guarantees one line per message.
                    let line = serde_json::to_vec(&value).map_err(io::Error::other)?;
                    if write_line(&mut write, &line).await.is_err() {
                        break Ended::Daemon;
                    }
                }
            },
            line = daemon_rx.recv() => match line {
                None | Some(None) => break Ended::Daemon,
                Some(Some(line)) => {
                    if line.len() > MAX_TO_EXTENSION_BYTES {
                        // Chrome would close the port: refuse it, and tell
                        // the daemon if someone waits for an answer.
                        tracing::warn!(bytes = line.len(), "dropping a message over Chrome's 1 MiB limit");
                        let id = serde_json::from_slice::<Value>(&line)
                            .ok()
                            .and_then(|v| v.get("id").cloned());
                        if let Some(id) = id {
                            let error = json!({"type": "result", "id": id, "ok": false, "error": {
                                "code": "too_large",
                                "message": "the message is over Chrome's 1 MiB native-messaging limit",
                            }});
                            let line = serde_json::to_vec(&error).map_err(io::Error::other)?;
                            let _ = write_line(&mut write, &line).await;
                        }
                        continue;
                    }
                    if message_type(&line).as_deref() == Some("error") {
                        refused = true;
                    }
                    write_frame(stdout, &line, MAX_TO_EXTENSION_BYTES).await?;
                }
            },
        }
    };
    reader.abort();
    if refused && matches!(ended, Ended::Daemon) {
        return Ok(Ended::Refused);
    }
    if let Ended::Daemon = ended {
        send_chrome(
            stdout,
            &json!({"type": "bridge", "state": "waiting", "detail": "the Dispatcher daemon stopped"}),
        )
        .await?;
    }
    Ok(ended)
}
