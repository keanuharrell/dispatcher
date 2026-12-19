//! Newline-delimited framing with a size cap.

use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// What [`read_frame`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Frame {
    /// A line is in the buffer (without its `\n`).
    Line,
    /// A line longer than the cap was skipped up to and including its `\n`
    /// (or EOF), so the stream is in sync again.
    TooLarge,
    /// The peer closed the stream and no partial line was pending.
    Eof,
}

/// Reads one `\n`-terminated line into `buf` (cleared first), never holding
/// more than `max` bytes of it. A final line without `\n` before EOF counts as
/// a line.
pub(crate) async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
    buf: &mut Vec<u8>,
) -> io::Result<Frame> {
    buf.clear();
    let mut oversized = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if oversized {
                Frame::TooLarge
            } else if buf.is_empty() {
                Frame::Eof
            } else {
                Frame::Line
            });
        }
        let (chunk, done) = match available.iter().position(|&b| b == b'\n') {
            Some(pos) => (&available[..pos], pos + 1),
            None => (available, available.len()),
        };
        let found_newline = done > chunk.len();
        if !oversized {
            if buf.len() + chunk.len() > max {
                oversized = true;
                buf.clear();
            } else {
                buf.extend_from_slice(chunk);
            }
        }
        reader.consume(done);
        if found_newline {
            return Ok(if oversized {
                Frame::TooLarge
            } else {
                Frame::Line
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    async fn frames(input: &[u8], max: usize) -> Vec<(Frame, String)> {
        // A tiny buffer exercises lines that span several fills.
        let mut reader = BufReader::with_capacity(4, input);
        let mut buf = Vec::new();
        let mut out = Vec::new();
        loop {
            let frame = read_frame(&mut reader, max, &mut buf).await.unwrap();
            out.push((frame, String::from_utf8_lossy(&buf).into_owned()));
            if frame == Frame::Eof {
                return out;
            }
        }
    }

    #[tokio::test]
    async fn splits_lines_and_skips_oversized() {
        let got = frames(b"abc\n0123456789\nxy\nlast", 5).await;
        assert_eq!(
            got,
            vec![
                (Frame::Line, "abc".into()),
                (Frame::TooLarge, String::new()),
                (Frame::Line, "xy".into()),
                (Frame::Line, "last".into()),
                (Frame::Eof, String::new()),
            ]
        );
    }

    #[tokio::test]
    async fn exact_cap_fits() {
        let got = frames(b"12345\n", 5).await;
        assert_eq!(got[0], (Frame::Line, "12345".into()));
    }
}
