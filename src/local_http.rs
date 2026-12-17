//! Minimal pure-Rust loopback-only HTTP/1.1 client (no TLS, no external HTTP crates).
//! Properly terminates reads by Content-Length or chunked EOF rather than waiting for peer close
//! (Chrome's CDP HTTP server keeps HTTP/1.1 connections open even with `Connection: close`).
use std::io;
use std::time::Duration;

use serde::de::DeserializeOwned;
#[cfg(test)]
use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Error)]
pub enum LocalHttpError {
    #[error("non-loopback host is forbidden: {0}")]
    NonLoopback(String),
    #[error("connection/io error: {0}")]
    Io(#[from] io::Error),
    #[error("request timed out after {0} ms")]
    Timeout(u64),
    #[error("malformed HTTP response: {0}")]
    Protocol(String),
    #[error("HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error("resource_limit: {resource} exceeds {limit} bytes")]
    ResourceLimit {
        resource: &'static str,
        limit: usize,
    },
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone)]
pub struct LocalHttpResponse {
    pub status: u16,
    pub body: String,
}

pub fn validate_loopback_host(host: &str) -> Result<(), LocalHttpError> {
    if matches!(host, "127.0.0.1" | "localhost") {
        Ok(())
    } else {
        Err(LocalHttpError::NonLoopback(host.to_owned()))
    }
}

pub async fn request_raw(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<LocalHttpResponse, LocalHttpError> {
    check_body_size(body.map_or(0, str::len))?;
    let timeout_ms = timeout.as_millis() as u64;
    let fut = async move {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let mut headers = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nAccept: application/json\r\n"
        );
        if let Some(body) = body {
            headers.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            ));
        } else {
            headers.push_str("\r\n");
        }
        stream.write_all(headers.as_bytes()).await?;
        if let Some(body) = body {
            stream.write_all(body.as_bytes()).await?;
        }
        stream.flush().await?;

        read_http_response(&mut stream).await
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| LocalHttpError::Timeout(timeout_ms))?
}

async fn read_http_response(stream: &mut TcpStream) -> Result<LocalHttpResponse, LocalHttpError> {
    let mut buf = Vec::new();
    // Keep network scratch storage out of deeply nested async poll frames.
    let mut tmp = vec![0u8; 4096];

    // 1. Read until end of HTTP headers (\r\n\r\n).
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before HTTP headers completed",
            )
            .into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 {
            return Err(LocalHttpError::Protocol(
                "HTTP headers exceed 64 KiB".into(),
            ));
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| LocalHttpError::Protocol("missing HTTP status code".into()))?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in head.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            if lower == "content-length" {
                let length = val
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| LocalHttpError::Protocol("invalid Content-Length".into()))?;
                if content_length.is_some_and(|previous| previous != length) {
                    return Err(LocalHttpError::Protocol(
                        "conflicting Content-Length".into(),
                    ));
                }
                content_length = Some(length);
            } else if lower == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
        }
    }

    if is_chunked && content_length.is_some() {
        return Err(LocalHttpError::Protocol(
            "ambiguous HTTP body framing".into(),
        ));
    }
    let body_start = header_end + 4;
    if let Some(len) = content_length {
        check_body_size(len)?;
        let target = body_start.saturating_add(len);
        while buf.len() < target {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before HTTP body completed",
                )
                .into());
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        return Ok(LocalHttpResponse {
            status,
            body: String::from_utf8_lossy(&buf[body_start..target]).into_owned(),
        });
    }

    if is_chunked {
        let mut decoder = ChunkDecoder::default();
        let mut complete = decoder.feed(&buf[body_start..])?;
        // No wire prefix is retained or re-decoded after the first body fragment.
        drop(buf);
        while !complete {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated chunked response",
                )
                .into());
            }
            complete = decoder.feed(&tmp[..n])?;
        }
        return Ok(LocalHttpResponse {
            status,
            body: decoder.into_body(),
        });
    }

    // Fallback: read until peer closes connection.
    check_body_size(buf.len() - body_start)?;
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        check_body_size(buf.len().saturating_add(n).saturating_sub(body_start))?;
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(LocalHttpResponse {
        status,
        body: String::from_utf8_lossy(&buf[body_start..]).into_owned(),
    })
}

pub async fn get_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    let resp = request_raw(port, "GET", path, None, timeout).await?;
    if !(200..300).contains(&resp.status) {
        return Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        });
    }
    Ok(serde_json::from_str(&resp.body)?)
}

pub async fn post_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    payload: &impl serde::Serialize,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    let bytes = crate::budgets::encode_json(payload, crate::budgets::HTTP_BODY_BYTES)?;
    let encoded = String::from_utf8(bytes).map_err(|e| LocalHttpError::Protocol(e.to_string()))?;
    let resp = request_raw(port, "POST", path, Some(&encoded), timeout).await?;
    if !(200..300).contains(&resp.status) {
        return Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        });
    }
    Ok(serde_json::from_str(&resp.body)?)
}

pub async fn put_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    let resp = request_raw(port, "PUT", path, None, timeout).await?;
    if !(200..300).contains(&resp.status) {
        return Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        });
    }
    Ok(serde_json::from_str(&resp.body)?)
}

fn check_body_size(size: usize) -> Result<(), LocalHttpError> {
    if size > crate::budgets::HTTP_BODY_BYTES {
        return Err(LocalHttpError::ResourceLimit {
            resource: "HTTP body",
            limit: crate::budgets::HTTP_BODY_BYTES,
        });
    }
    Ok(())
}
fn check_wire_size(size: usize) -> Result<(), LocalHttpError> {
    if size > crate::budgets::HTTP_WIRE_BYTES {
        return Err(LocalHttpError::ResourceLimit {
            resource: "HTTP chunk framing",
            limit: crate::budgets::HTTP_WIRE_BYTES,
        });
    }
    Ok(())
}
const MAX_CHUNK_LINE_BYTES: usize = 8 * 1024;
const MAX_TRAILER_BYTES: usize = 64 * 1024;

#[derive(Default)]
enum ChunkPhase {
    #[default]
    Size,
    Data(usize),
    DataCr,
    DataLf,
    Trailer,
    Done,
}

/// Each wire byte is consumed once. Only the current bounded header line and
/// decoded payload survive between network reads.
#[derive(Default)]
struct ChunkDecoder {
    phase: ChunkPhase,
    line: Vec<u8>,
    line_cr: bool,
    output: Vec<u8>,
    wire_bytes: usize,
    trailer_bytes: usize,
}

impl ChunkDecoder {
    fn feed(&mut self, mut input: &[u8]) -> Result<bool, LocalHttpError> {
        self.wire_bytes = self
            .wire_bytes
            .checked_add(input.len())
            .ok_or_else(|| LocalHttpError::Protocol("chunk wire length overflow".into()))?;
        check_wire_size(self.wire_bytes)?;
        while !input.is_empty() {
            match self.phase {
                ChunkPhase::Done => return Ok(true),
                ChunkPhase::Data(remaining) => {
                    let count = remaining.min(input.len());
                    check_body_size(self.output.len().saturating_add(count))?;
                    self.output.extend_from_slice(&input[..count]);
                    input = &input[count..];
                    self.phase = if count == remaining {
                        ChunkPhase::DataCr
                    } else {
                        ChunkPhase::Data(remaining - count)
                    };
                }
                ChunkPhase::DataCr | ChunkPhase::DataLf => {
                    let expected = if matches!(self.phase, ChunkPhase::DataCr) {
                        b'\r'
                    } else {
                        b'\n'
                    };
                    if input[0] != expected {
                        return Err(LocalHttpError::Protocol("invalid chunk terminator".into()));
                    }
                    input = &input[1..];
                    self.phase = if expected == b'\r' {
                        ChunkPhase::DataLf
                    } else {
                        ChunkPhase::Size
                    };
                }
                ChunkPhase::Size | ChunkPhase::Trailer => {
                    let trailer = matches!(self.phase, ChunkPhase::Trailer);
                    let byte = input[0];
                    input = &input[1..];
                    if trailer {
                        self.trailer_bytes += 1;
                        if self.trailer_bytes > MAX_TRAILER_BYTES {
                            return Err(LocalHttpError::ResourceLimit {
                                resource: "HTTP trailers",
                                limit: MAX_TRAILER_BYTES,
                            });
                        }
                    }
                    if self.line_cr {
                        if byte != b'\n' {
                            return Err(LocalHttpError::Protocol("invalid chunk line CRLF".into()));
                        }
                        self.line_cr = false;
                        if trailer {
                            if self.line.is_empty() {
                                self.phase = ChunkPhase::Done;
                            } else if !self.line.contains(&b':') {
                                return Err(LocalHttpError::Protocol(
                                    "invalid HTTP trailer".into(),
                                ));
                            }
                        } else {
                            let end = self
                                .line
                                .iter()
                                .position(|byte| *byte == b';')
                                .unwrap_or(self.line.len());
                            let size = &self.line[..end];
                            if size.is_empty() || !size.iter().all(u8::is_ascii_hexdigit) {
                                return Err(LocalHttpError::Protocol("invalid chunk size".into()));
                            }
                            let mut length = 0usize;
                            for byte in size {
                                let digit = match byte {
                                    b'0'..=b'9' => byte - b'0',
                                    b'a'..=b'f' => byte - b'a' + 10,
                                    _ => byte - b'A' + 10,
                                } as usize;
                                length = length
                                    .checked_mul(16)
                                    .and_then(|value| value.checked_add(digit))
                                    .ok_or_else(|| {
                                        LocalHttpError::Protocol("chunk size overflow".into())
                                    })?;
                            }
                            check_body_size(self.output.len().saturating_add(length))?;
                            self.phase = if length == 0 {
                                ChunkPhase::Trailer
                            } else {
                                ChunkPhase::Data(length)
                            };
                        }
                        self.line.clear();
                    } else if byte == b'\r' {
                        self.line_cr = true;
                    } else if byte == b'\n' {
                        return Err(LocalHttpError::Protocol("bare LF in chunk framing".into()));
                    } else {
                        if self.line.len() >= MAX_CHUNK_LINE_BYTES {
                            return Err(LocalHttpError::ResourceLimit {
                                resource: "HTTP chunk line",
                                limit: MAX_CHUNK_LINE_BYTES,
                            });
                        }
                        if byte < 0x20 && byte != b'\t' || byte == 0x7f {
                            return Err(LocalHttpError::Protocol(
                                "control byte in chunk framing".into(),
                            ));
                        }
                        self.line.push(byte);
                    }
                }
            }
        }
        Ok(matches!(self.phase, ChunkPhase::Done))
    }

    fn into_body(self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }
}

#[cfg(test)]
fn try_decode_chunked(input: &[u8]) -> Result<Option<String>, LocalHttpError> {
    let mut decoder = ChunkDecoder::default();
    Ok(decoder.feed(input)?.then(|| decoder.into_body()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn fragmented_tiny_chunks_consume_each_byte_once() {
        let mut decoder = ChunkDecoder::default();
        let chunk = b"1;extension=yes\r\nx\r\n";
        for index in 0..10_000 {
            for byte in chunk {
                assert!(!decoder.feed(std::slice::from_ref(byte)).unwrap());
            }
            assert_eq!(decoder.output.len(), index + 1);
            assert_eq!(decoder.wire_bytes, chunk.len() * (index + 1));
            assert!(decoder.line.is_empty());
        }
        let tail = b"0\r\nChecksum: valid\r\n\r\n";
        for (index, byte) in tail.iter().enumerate() {
            assert_eq!(
                decoder.feed(std::slice::from_ref(byte)).unwrap(),
                index + 1 == tail.len()
            );
        }
        assert_eq!(decoder.into_body(), "x".repeat(10_000));
    }

    #[test]
    fn chunk_boundaries_trailers_and_independent_budgets() {
        for response in [
            b"2\r\nab\r\n0\r\n\r\n".as_slice(),
            b"2;foo=bar\r\nab\r\n0\r\nX-T: value\r\n\r\n".as_slice(),
        ] {
            for split in 0..=response.len() {
                let mut decoder = ChunkDecoder::default();
                let first = decoder.feed(&response[..split]).unwrap();
                let second = decoder.feed(&response[split..]).unwrap();
                assert!(first || second);
                assert_eq!(decoder.into_body(), "ab");
            }
        }
        for invalid in [
            b"1\na\r\n".as_slice(),
            b"1\rXa\r\n",
            b"0\r\nBad-Trailer\r\n\r\n",
            b"-1\r\n",
            b"10000000000000000\r\n",
        ] {
            assert!(try_decode_chunked(invalid).is_err());
        }
        let mut oversized_line = ChunkDecoder::default();
        assert!(
            oversized_line
                .feed(&vec![b'f'; MAX_CHUNK_LINE_BYTES + 1])
                .is_err()
        );
        let mut trailers = ChunkDecoder::default();
        trailers.feed(b"0\r\n").unwrap();
        let trailer = b"X: test\r\n";
        for _ in 0..MAX_TRAILER_BYTES / trailer.len() {
            trailers.feed(trailer).unwrap();
        }
        assert!(matches!(
            trailers.feed(trailer),
            Err(LocalHttpError::ResourceLimit {
                resource: "HTTP trailers",
                ..
            })
        ));
        let mut wire = ChunkDecoder {
            wire_bytes: crate::budgets::HTTP_WIRE_BYTES,
            ..Default::default()
        };
        assert!(matches!(
            wire.feed(b"1"),
            Err(LocalHttpError::ResourceLimit {
                resource: "HTTP chunk framing",
                ..
            })
        ));
        let mut body = ChunkDecoder::default();
        body.feed(b"1000000\r\n").unwrap();
        let block = [b'x'; 4096];
        for _ in 0..crate::budgets::HTTP_BODY_BYTES / block.len() {
            body.feed(&block).unwrap();
        }
        assert!(body.feed(b"\r\n1\r\n").is_err());
    }

    #[test]
    fn chunk_limits_framing_and_overflow_are_controlled() {
        assert!(matches!(
            try_decode_chunked(b"1000001\r\n"),
            Err(LocalHttpError::ResourceLimit { .. })
        ));
        assert!(try_decode_chunked(b"ffffffffffffffff\r\n").is_err());
        assert!(try_decode_chunked(b"1\r\naXX").is_err());
        assert_eq!(
            try_decode_chunked(b"2\r\nab\r\n0\r\n\r\n")
                .unwrap()
                .as_deref(),
            Some("ab")
        );
        assert!(try_decode_chunked(b"2\r\na").unwrap().is_none());
    }
    #[tokio::test]
    async fn oversized_length_rejected_without_reading_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 512];
            let _ = stream.read(&mut request).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 16777217\r\n\r\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        assert!(matches!(
            get_json::<Value>(port, "/", Duration::from_millis(500)).await,
            Err(LocalHttpError::ResourceLimit { .. })
        ));
        server.abort();
    }
    #[tokio::test]
    async fn eof_body_budget_and_truncation_are_controlled() {
        for response in [
            b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\nshort".to_vec(),
            {
                let mut r = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
                r.resize(r.len() + crate::budgets::HTTP_BODY_BYTES + 1, b'x');
                r
            },
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 512];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(&response).await;
            });
            assert!(
                request_raw(port, "GET", "/", None, Duration::from_secs(5))
                    .await
                    .is_err()
            );
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn content_length_response_does_not_wait_for_keepalive_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = stream.read(&mut req_buf).await;
            let body = r#"{"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            // Deliberately keep socket open like Chrome's CDP HTTP server.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let val: Value = get_json(port, "/json/version", Duration::from_millis(500))
            .await
            .unwrap();
        assert_eq!(val["ok"], true);
        server.abort();
    }

    #[test]
    fn chunked_decoder_rejects_overflow_and_missing_chunk_terminator() {
        assert!(try_decode_chunked(b"ffffffffffffffff\r\n").is_err());
        assert!(matches!(
            try_decode_chunked(b"1\r\naX\r\n0\r\n\r\n"),
            Err(LocalHttpError::Protocol(_))
        ));
    }
}
