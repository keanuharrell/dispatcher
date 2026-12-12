//! Framing: Chrome native messaging on stdio, JSON lines on the bridge
//! socket.
//!
//! Native messaging (Chrome's spec): each message is a 32-bit length in
//! native byte order, then that many bytes of UTF-8 JSON. Chrome sends at
//! most 64 MiB and accepts at most 1 MiB.

use std::io;

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
};

/// Reads one native-messaging frame. `Ok(None)` on a clean end of input
/// (Chrome closed the port); an error for a truncated frame or one over
/// `max` bytes.
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    let mut filled = 0;
    while filled < len.len() {
        let n = reader.read(&mut len[filled..]).await?;
        if n == 0 {
            if filled == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated native-messaging length",
            ));
        }
        filled += n;
    }
    let len = u32::from_ne_bytes(len) as usize;
    if len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("native-messaging frame of {len} bytes is over the {max}-byte limit"),
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    Ok(Some(body))
}

/// Writes one native-messaging frame and flushes. Refuses a message over
/// `max` bytes without writing anything.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &[u8],
    max: usize,
) -> io::Result<()> {
    if message.len() > max {
        return Err(too_large(message.len(), max));
    }
    let len = u32::try_from(message.len()).map_err(|_| too_large(message.len(), max))?;
    writer.write_all(&len.to_ne_bytes()).await?;
    writer.write_all(message).await?;
    writer.flush().await
}

fn too_large(len: usize, max: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("message of {len} bytes is over the {max}-byte limit"),
    )
}

/// Reads one `\n`-terminated line without the newline. `Ok(None)` at the
/// end of input; an error for a line over `max` bytes (the rest of the
/// connection can't be trusted then).
pub async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Ok(Some(line))
            };
        }
        let (chunk, done) = match available.iter().position(|b| *b == b'\n') {
            Some(i) => (&available[..i], Some(i + 1)),
            None => (available, None),
        };
        if line.len() + chunk.len() > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("line over the {max}-byte limit"),
            ));
        }
        line.extend_from_slice(chunk);
        match done {
            Some(consumed) => {
                reader.consume(consumed);
                return Ok(Some(line));
            }
            None => {
                let n = available.len();
                reader.consume(n);
            }
        }
    }
}

/// Writes `message` followed by `\n` and flushes. `message` must not
/// contain a newline (serialized JSON never does).
pub async fn write_line<W: AsyncWrite + Unpin>(writer: &mut W, message: &[u8]) -> io::Result<()> {
    writer.write_all(message).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn frames_round_trip_in_native_byte_order() {
        let mut buf = Vec::new();
        write_frame(&mut buf, br#"{"a":1}"#, 1024).await.unwrap();
        assert_eq!(&buf[..4], &7u32.to_ne_bytes());
        write_frame(&mut buf, b"{}", 1024).await.unwrap();
        let mut reader = &buf[..];
        assert_eq!(
            read_frame(&mut reader, 1024).await.unwrap().unwrap(),
            br#"{"a":1}"#
        );
        assert_eq!(read_frame(&mut reader, 1024).await.unwrap().unwrap(), b"{}");
        assert!(read_frame(&mut reader, 1024).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn oversized_and_truncated_frames_fail() {
        let mut out = Vec::new();
        assert!(write_frame(&mut out, &[b'x'; 11], 10).await.is_err());
        assert!(out.is_empty(), "nothing written");

        let mut big = 100u32.to_ne_bytes().to_vec();
        big.extend_from_slice(&[b' '; 100]);
        assert_eq!(
            read_frame(&mut &big[..], 99).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let short = 10u32.to_ne_bytes();
        assert_eq!(
            read_frame(&mut &short[..2], 99).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        let mut cut = 10u32.to_ne_bytes().to_vec();
        cut.extend_from_slice(b"abc");
        assert!(read_frame(&mut &cut[..], 99).await.is_err());
    }

    #[tokio::test]
    async fn lines_are_split_and_capped() {
        let data = b"one\ntwo\nthree";
        let mut reader = BufReader::with_capacity(2, &data[..]);
        assert_eq!(read_line(&mut reader, 10).await.unwrap().unwrap(), b"one");
        assert_eq!(read_line(&mut reader, 10).await.unwrap().unwrap(), b"two");
        assert_eq!(read_line(&mut reader, 10).await.unwrap().unwrap(), b"three");
        assert!(read_line(&mut reader, 10).await.unwrap().is_none());

        let mut reader = BufReader::new(&b"0123456789ab\n"[..]);
        assert!(read_line(&mut reader, 10).await.is_err());

        let mut out = Vec::new();
        write_line(&mut out, b"{}").await.unwrap();
        assert_eq!(out, b"{}\n");
    }
}
