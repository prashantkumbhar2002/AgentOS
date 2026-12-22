//! Line framing for the stdio transport: one JSON message per line.

use std::io;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

/// Reads one message per line.
pub struct LineReader<R> {
    inner: BufReader<R>,
    /// Reused for every line, so a long session does not allocate per message.
    buffer: Vec<u8>,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    pub fn new(inner: R) -> Self {
        LineReader {
            inner: BufReader::new(inner),
            buffer: Vec::new(),
        }
    }

    /// The next non-empty line without its line ending. `Ok(None)` at end of input.
    ///
    /// Bytes that are not valid UTF-8 become the replacement character.
    /// A bad byte must not stop the proxy.
    pub async fn next_line(&mut self) -> io::Result<Option<String>> {
        loop {
            self.buffer.clear();
            let bytes_read = self.inner.read_until(b'\n', &mut self.buffer).await?;
            if bytes_read == 0 {
                return Ok(None);
            }
            if self.buffer.last() == Some(&b'\n') {
                self.buffer.pop();
            }
            if self.buffer.last() == Some(&b'\r') {
                self.buffer.pop();
            }
            if self.buffer.is_empty() {
                continue;
            }
            return Ok(Some(String::from_utf8_lossy(&self.buffer).into_owned()));
        }
    }
}

/// Writes one message per line.
pub struct LineWriter<W> {
    inner: W,
}

impl<W: AsyncWrite + Unpin> LineWriter<W> {
    pub fn new(inner: W) -> Self {
        LineWriter { inner }
    }

    /// Writes the line and a newline, then flushes so the reader sees it now.
    pub async fn write_line(&mut self, line: &str) -> io::Result<()> {
        self.inner.write_all(line.as_bytes()).await?;
        self.inner.write_all(b"\n").await?;
        self.inner.flush().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read_all(input: &'static [u8]) -> Vec<String> {
        let mut reader = LineReader::new(input);
        let mut lines = Vec::new();
        while let Some(line) = reader.next_line().await.unwrap() {
            lines.push(line);
        }
        lines
    }

    #[tokio::test]
    async fn reads_lines_and_strips_endings() {
        assert_eq!(read_all(b"a\nb\r\n").await, ["a", "b"]);
    }

    #[tokio::test]
    async fn skips_empty_lines() {
        assert_eq!(read_all(b"a\n\n\r\nb\n").await, ["a", "b"]);
    }

    #[tokio::test]
    async fn returns_last_line_without_newline() {
        assert_eq!(read_all(b"a").await, ["a"]);
    }

    #[tokio::test]
    async fn replaces_invalid_utf8() {
        assert_eq!(read_all(b"a\xffb\n").await, ["a\u{fffd}b"]);
    }

    #[tokio::test]
    async fn writes_line_with_newline() {
        let mut output = Vec::new();
        let mut writer = LineWriter::new(&mut output);
        writer.write_line("x").await.unwrap();
        writer.write_line("y").await.unwrap();
        assert_eq!(output, b"x\ny\n");
    }
}
