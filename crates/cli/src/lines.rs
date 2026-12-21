//! Newline-delimited JSON framing with a hard bound on line length.

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

#[derive(Debug, PartialEq, Eq)]
pub enum LineRead {
    /// `buf` holds one line without its terminator.
    Line,
    /// The line exceeded the limit and was discarded.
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
    // Room for the terminator of a line of exactly `max` bytes.
    let mut limited = (&mut *reader).take(max as u64 + 1);
    if limited.read_until(b'\n', buf).await? == 0 {
        return Ok(LineRead::Eof);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
    } else if buf.len() > max {
        loop {
            let rest = reader.fill_buf().await?;
            let end = rest.iter().position(|b| *b == b'\n');
            let used = end.map_or(rest.len(), |i| i + 1);
            reader.consume(used);
            if end.is_some() || used == 0 {
                return Ok(LineRead::TooLong);
            }
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Ok(LineRead::Line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lines_are_bounded_and_an_oversized_one_is_skipped() {
        let long = "a".repeat(500);
        let data = format!("{{\"id\":1}}\r\n{}\n{long}\nlast", "b".repeat(64));
        let mut reader = tokio::io::BufReader::with_capacity(16, data.as_bytes());
        let mut buf = Vec::new();
        for (read, line) in [
            (LineRead::Line, "{\"id\":1}"),
            (LineRead::Line, &"b".repeat(64)),
            (LineRead::TooLong, ""),
            (LineRead::Line, "last"),
            (LineRead::Eof, ""),
        ] {
            let got = read_bounded_line(&mut reader, &mut buf, 64).await.unwrap();
            assert_eq!(got, read);
            if got == LineRead::Line {
                assert_eq!(buf, line.as_bytes());
            }
        }
    }
}
