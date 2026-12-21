//! Newline-delimited JSON framing with a hard bound on line length.

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// Bytes of an oversized line kept so the caller can still find its `id`.
const OVERSIZE_PREFIX: usize = 128;

#[derive(Debug, PartialEq, Eq)]
pub enum LineRead {
    /// `buf` holds one line without its terminator.
    Line,
    /// The line exceeded the limit and was discarded; `buf` holds its first bytes.
    TooLong,
    Eof,
}

/// Reads one `\n`-terminated line (a trailing `\r` is dropped) of at most `max` bytes.
/// An unterminated final line is returned as a line before `Eof`.
pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<LineRead> {
    buf.clear();
    let mut overflow = false;
    let mut seen_any = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if overflow {
                LineRead::TooLong
            } else if seen_any {
                finish(buf);
                LineRead::Line
            } else {
                LineRead::Eof
            });
        }
        seen_any = true;
        let (chunk, consumed, done) = match available.iter().position(|b| *b == b'\n') {
            Some(i) => (&available[..i], i + 1, true),
            None => (available, available.len(), false),
        };
        if !overflow {
            if buf.len() + chunk.len() <= max {
                buf.extend_from_slice(chunk);
            } else {
                overflow = true;
                let keep = OVERSIZE_PREFIX.saturating_sub(buf.len()).min(chunk.len());
                buf.extend_from_slice(&chunk[..keep]);
                buf.truncate(OVERSIZE_PREFIX);
            }
        }
        reader.consume(consumed);
        if done {
            if overflow {
                return Ok(LineRead::TooLong);
            }
            finish(buf);
            return Ok(LineRead::Line);
        }
    }
}

fn finish(buf: &mut Vec<u8>) {
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
}

/// Finds `"id":<n>` near the start of a JSON line whose body could not be parsed.
pub fn leading_id(prefix: &[u8]) -> Option<u64> {
    let text = String::from_utf8_lossy(prefix);
    let start = text.find("\"id\"")? + 4;
    let rest = text[start..].trim_start().strip_prefix(':')?.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lines_are_bounded_and_keep_an_id_prefix() {
        let data = format!(
            "{{\"id\":1}}\r\n{{\"id\":42,\"x\":\"{}\"}}\nlast",
            "a".repeat(500)
        );
        let mut reader = tokio::io::BufReader::with_capacity(16, data.as_bytes());
        let mut buf = Vec::new();
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 64).await.unwrap(),
            LineRead::Line
        );
        assert_eq!(buf, b"{\"id\":1}");
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 64).await.unwrap(),
            LineRead::TooLong
        );
        assert_eq!(leading_id(&buf), Some(42));
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 64).await.unwrap(),
            LineRead::Line
        );
        assert_eq!(buf, b"last");
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf, 64).await.unwrap(),
            LineRead::Eof
        );
    }
}
