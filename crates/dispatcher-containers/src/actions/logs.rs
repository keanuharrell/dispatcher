//! `container.logs`: a snapshot, or a follow that streams
//! [`Event::ContainerLog`] (ARCHITECTURE.md §8e, "Streams").

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dispatcher_core::action::{Action, ActionContext, ActionError, Caller, SideEffect};
use dispatcher_core::events::{ContainerLogLine, Event};
use futures::StreamExt;
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{invalid, resolve};
use crate::engine::{LogChunk, LogOptions, LogStream};
use crate::service::engine_error;

/// Lines from the end when `tail` is omitted.
pub const DEFAULT_TAIL: u64 = 200;
/// Lines kept in the output when `max_lines` is omitted.
pub const DEFAULT_MAX_LINES: usize = 1000;
const MAX_MAX_LINES: usize = 10_000;
/// An agent's or MCP client's follow: default and longest.
pub const AGENT_FOLLOW_DEFAULT: Duration = Duration::from_secs(30);
pub const AGENT_FOLLOW_MAX: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LogsInput {
    /// The engine (see `container.engines`); the default one if omitted.
    #[serde(default)]
    pub engine: Option<String>,
    /// Container id, unique id prefix or name.
    pub container: String,
    /// Lines from the end to start with (default 200; 0 for none).
    #[serde(default)]
    pub tail: Option<u64>,
    /// Only lines after this: Unix seconds (`1735689600`) or a duration
    /// ago (`30s`, `10m`, `2h`, `1d`).
    #[serde(default)]
    pub since: Option<String>,
    /// Prefix lines with the engine's RFC 3339 timestamps (in `ts`).
    #[serde(default)]
    pub timestamps: bool,
    /// Keep streaming new lines until the container stops, `timeout_ms`
    /// passes or the call is cancelled. Run it as a job: lines arrive as
    /// `container_log` events.
    #[serde(default)]
    pub follow: bool,
    /// Stop following after this long. Agents and MCP clients: default
    /// 30 s, at most 300 s.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Lines kept in the output, the most recent (default 1000, at most
    /// 10000). Events carry every line.
    #[serde(default)]
    pub max_lines: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LogsOutput {
    pub engine: String,
    pub container: String,
    /// The last `max_lines` lines, oldest first.
    pub lines: Vec<ContainerLogLine>,
    /// Every line seen, including the ones not kept.
    pub line_count: u64,
    /// Lines were dropped from `lines`.
    pub truncated: bool,
    /// `eof` (the snapshot is complete or the container stopped) or
    /// `timeout`.
    pub ended: String,
}

/// `container.logs`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ContainerLogs;

impl Action for ContainerLogs {
    const ID: &'static str = "container.logs";
    const TITLE: &'static str = "Container Logs";
    const DESCRIPTION: &'static str = "A container's stdout and stderr: the last `tail` lines \
(default 200), optionally `since` a time. With `follow`, keeps streaming new lines (as \
container_log events when run as a job) until the container stops or `timeout_ms` passes; \
for agents a follow ends after 30 s by default, 300 s at most.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    // A follow is a stream: clients should run it as a job.
    const LONG_RUNNING: bool = true;
    type Input = LogsInput;
    type Output = LogsOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: LogsInput,
    ) -> BoxFuture<'static, Result<LogsOutput, ActionError>> {
        async move {
            if input.container.trim().is_empty() {
                return Err(invalid("/container", "container must not be empty"));
            }
            let since = match &input.since {
                Some(s) => Some(parse_since(s, now_s()).map_err(|e| invalid("/since", e))?),
                None => None,
            };
            let max_lines = input
                .max_lines
                .unwrap_or(DEFAULT_MAX_LINES)
                .clamp(1, MAX_MAX_LINES);
            let timeout = follow_timeout(cx.caller(), input.follow, input.timeout_ms);
            let (engine, client) = resolve(&cx, input.engine.as_deref())?;
            let options = LogOptions {
                follow: input.follow,
                tail: Some(input.tail.unwrap_or(DEFAULT_TAIL)),
                since,
                timestamps: input.timestamps,
            };
            let mut stream = client.logs(&input.container, options).ready_chunks(256);
            let deadline = timeout.map(|t| tokio::time::Instant::now() + t);
            let mut assembler = Assembler::default();
            let mut kept: VecDeque<ContainerLogLine> = VecDeque::new();
            let mut line_count: u64 = 0;
            let mut ended = "eof";
            let mut emit = |lines: Vec<ContainerLogLine>| {
                if lines.is_empty() {
                    return;
                }
                line_count += lines.len() as u64;
                if input.follow {
                    cx.events().emit(Event::ContainerLog {
                        job_id: cx.job_id().cloned(),
                        engine: engine.name.clone(),
                        container: input.container.clone(),
                        lines: lines.clone(),
                    });
                }
                for line in lines {
                    if kept.len() == max_lines {
                        kept.pop_front();
                    }
                    kept.push_back(line);
                }
            };
            loop {
                let next = match deadline {
                    Some(deadline) => {
                        match tokio::time::timeout_at(deadline, stream.next()).await {
                            Ok(next) => next,
                            Err(_) => {
                                ended = "timeout";
                                break;
                            }
                        }
                    }
                    None => stream.next().await,
                };
                let Some(batch) = next else { break };
                let mut lines = Vec::new();
                for item in batch {
                    let chunk = item.map_err(|e| engine_error(&engine, e))?;
                    lines.extend(assembler.feed(&chunk, input.timestamps));
                }
                emit(lines);
            }
            emit(assembler.finish(input.timestamps));
            Ok(LogsOutput {
                engine: engine.name.clone(),
                container: input.container.clone(),
                truncated: line_count > kept.len() as u64,
                lines: kept.into_iter().collect(),
                line_count,
                ended: ended.to_owned(),
            })
        }
        .boxed()
    }
}

/// How long a follow may run: as asked for the user's own clients; bounded
/// for agents and MCP clients so a tool call always ends.
fn follow_timeout(caller: &Caller, follow: bool, timeout_ms: Option<u64>) -> Option<Duration> {
    if !follow {
        return None;
    }
    let asked = timeout_ms.map(Duration::from_millis);
    match caller {
        Caller::Agent { .. } | Caller::Mcp { .. } => {
            Some(asked.unwrap_or(AGENT_FOLLOW_DEFAULT).min(AGENT_FOLLOW_MAX))
        }
        _ => asked,
    }
}

fn now_s() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// `since` as Unix seconds: digits are a timestamp, `<n>s|m|h|d` a
/// duration before `now`.
pub fn parse_since(since: &str, now: i64) -> Result<i64, String> {
    let s = since.trim();
    if let Ok(ts) = s.parse::<i64>() {
        return Ok(ts);
    }
    let unit = s
        .chars()
        .last()
        .ok_or_else(|| "since must not be empty".to_owned())?;
    let factor = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        _ => {
            return Err(format!(
                "since must be Unix seconds or a duration like 30s, 10m, 2h, 1d; got {since:?}"
            ));
        }
    };
    let n: i64 = s[..s.len() - 1]
        .parse()
        .map_err(|_| format!("since: bad duration {since:?}"))?;
    Ok(now - n.saturating_mul(factor))
}

/// Turns chunks into lines, per stream, keeping incomplete ones for later.
#[derive(Default)]
struct Assembler {
    partial: HashMap<&'static str, Vec<u8>>,
}

fn line(stream: &str, bytes: &[u8], timestamps: bool) -> ContainerLogLine {
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    let text = String::from_utf8_lossy(bytes).into_owned();
    let (ts, text) = if timestamps {
        match text.split_once(' ') {
            Some((ts, rest)) if ts.contains('T') => (Some(ts.to_owned()), rest.to_owned()),
            _ => (None, text),
        }
    } else {
        (None, text)
    };
    ContainerLogLine {
        stream: stream.to_owned(),
        text,
        ts,
    }
}

impl Assembler {
    fn feed(&mut self, chunk: &LogChunk, timestamps: bool) -> Vec<ContainerLogLine> {
        let stream = chunk.stream.as_str();
        let buffer = self.partial.entry(stream).or_default();
        buffer.extend_from_slice(&chunk.bytes);
        let mut out = Vec::new();
        while let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
            let rest = buffer.split_off(pos + 1);
            out.push(line(stream, &buffer[..pos], timestamps));
            *buffer = rest;
        }
        out
    }

    fn finish(&mut self, timestamps: bool) -> Vec<ContainerLogLine> {
        let mut out: Vec<ContainerLogLine> = Vec::new();
        for stream in [LogStream::Stdout, LogStream::Stderr, LogStream::Console] {
            if let Some(buffer) = self.partial.remove(stream.as_str())
                && !buffer.is_empty()
            {
                out.push(line(stream.as_str(), &buffer, timestamps));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_forms() {
        assert_eq!(parse_since("1700000000", 0), Ok(1_700_000_000));
        assert_eq!(parse_since("10m", 1000), Ok(400));
        assert_eq!(parse_since("2h", 10_000), Ok(10_000 - 7200));
        assert_eq!(parse_since("1d", 100_000), Ok(100_000 - 86_400));
        assert!(parse_since("10x", 0).is_err());
        assert!(parse_since("m", 0).is_err());
        assert!(parse_since("", 0).is_err());
    }

    #[test]
    fn assembles_lines_across_chunks() {
        let mut a = Assembler::default();
        let out = |s: LogStream, b: &str| LogChunk {
            stream: s,
            bytes: b.as_bytes().to_vec(),
        };
        assert!(a.feed(&out(LogStream::Stdout, "hel"), false).is_empty());
        let lines = a.feed(&out(LogStream::Stdout, "lo\nwor"), false);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "hello");
        let lines = a.feed(&out(LogStream::Stderr, "e1\r\ne2\n"), false);
        assert_eq!(
            lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["e1", "e2"]
        );
        assert_eq!(lines[0].stream, "stderr");
        let rest = a.finish(false);
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].text, "wor");

        let lines = a.feed(
            &out(LogStream::Stdout, "2026-01-01T00:00:00.1Z started\n"),
            true,
        );
        assert_eq!(lines[0].ts.as_deref(), Some("2026-01-01T00:00:00.1Z"));
        assert_eq!(lines[0].text, "started");
    }

    #[test]
    fn agents_get_bounded_follows() {
        let agent = Caller::Agent {
            session: "s".into(),
        };
        let ui = Caller::Ui { client: "w".into() };
        assert_eq!(follow_timeout(&ui, false, Some(5)), None);
        assert_eq!(follow_timeout(&ui, true, None), None);
        assert_eq!(
            follow_timeout(&ui, true, Some(5)),
            Some(Duration::from_millis(5))
        );
        assert_eq!(
            follow_timeout(&agent, true, None),
            Some(AGENT_FOLLOW_DEFAULT)
        );
        assert_eq!(
            follow_timeout(&agent, true, Some(10_000_000)),
            Some(AGENT_FOLLOW_MAX)
        );
    }
}
