//! A minimal HTTP/1.1 POST client for the controller (protocol §1).
//!
//! The entire surface used against the controller is: one POST, to a fixed
//! address, with a JSON body, reading a body back. No TLS, no redirects, no
//! cookies, no auth, no keep-alive, no chunked encoding.
//!
//! **Why this is hand-written.** Measured against this crate's actual
//! dependency graph, adding `reqwest` (with `default-features = false`, so no
//! TLS backend) pulls in **33 further crates** — most of them the ICU/Unicode
//! normalisation stack, reached through `url` -> `idna`. That is a lot of
//! machinery to send a fixed ASCII path to a LAN address, and the repo's
//! dependency rule (design §9) says to write the small thing instead.
//!
//! **What is *not* the reason**, despite what an earlier version of this
//! comment claimed: the controller's missing `Content-Length` is not something
//! HTTP clients struggle with. A response with `Connection: close` and neither
//! `Content-Length` nor `Transfer-Encoding` is a valid HTTP/1.1 message whose
//! body is terminated by the close (RFC 9112 §6.3), and `curl`, hyper and
//! reqwest all handle it correctly. It shapes the *parser* below — read to
//! EOF, do not require a length — but it is not an argument against using a
//! crate.
//!
//! Note that hyper is in the dependency graph regardless, pulled in by `axum`
//! for the metrics listener; this module is not avoiding it.
//!
//! `Content-Length` is still honoured on responses if some firmware starts
//! sending one; the default path is read-to-EOF.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Cap on a response body. The largest real response is a 250-entry palette at
/// roughly 8 KB; this is three orders of magnitude of headroom and exists only
/// so a confused peer cannot exhaust memory.
const MAX_RESPONSE_BYTES: usize = 1 << 20;

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("connecting to {target}: {source}")]
    Connect {
        target: String,
        #[source]
        source: std::io::Error,
    },
    #[error("resolving {target}: {source}")]
    Resolve {
        target: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{target} did not resolve to any address")]
    NoAddress { target: String },
    #[error("writing request: {0}")]
    Write(#[source] std::io::Error),
    #[error("reading response: {0}")]
    Read(#[source] std::io::Error),
    #[error("no response within {}ms", timeout.as_millis())]
    Timeout { timeout: Duration },
    #[error("response headers absent or malformed")]
    MalformedResponse,
    #[error("response exceeded {MAX_RESPONSE_BYTES} bytes")]
    ResponseTooLarge,
    #[error("HTTP {code}")]
    HttpStatus { code: u16 },
}

/// A decoded response: the status line's code plus the body.
#[derive(Debug, Clone)]
pub struct Response {
    pub code: u16,
    pub body: String,
}

/// POST `body` to `path` on `target` (`host:port`), with a total deadline.
///
/// The deadline covers connect, write and read together: a controller that
/// accepts the connection and then stalls must not hang the caller past the
/// timeout.
pub async fn post_json(
    target: &str,
    path: &str,
    body: &str,
    timeout: Duration,
) -> Result<Response, HttpError> {
    tokio::time::timeout(timeout, exchange(target, path, body))
        .await
        .map_err(|_| HttpError::Timeout { timeout })?
}

async fn exchange(target: &str, path: &str, body: &str) -> Result<Response, HttpError> {
    let addr = tokio::net::lookup_host(target)
        .await
        .map_err(|source| HttpError::Resolve {
            target: target.to_string(),
            source,
        })?
        .next()
        .ok_or_else(|| HttpError::NoAddress {
            target: target.to_string(),
        })?;

    let mut stream = TcpStream::connect(addr)
        .await
        .map_err(|source| HttpError::Connect {
            target: target.to_string(),
            source,
        })?;

    // Nagle would add up to 40 ms to a request this small, and the controller
    // serialises requests anyway, so latency is the only thing to optimise.
    let _ = stream.set_nodelay(true);

    // `Content-Type` is sent for politeness and interoperability with the
    // simulator; the real controller ignores it entirely (protocol §1).
    let request = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {len}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        host = target,
        len = body.len(),
    );

    stream
        .write_all(request.as_bytes())
        .await
        .map_err(HttpError::Write)?;
    stream.flush().await.map_err(HttpError::Write)?;

    let raw = read_response(&mut stream).await?;
    parse_response(&raw)
}

async fn read_response(stream: &mut TcpStream) -> Result<Vec<u8>, HttpError> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    loop {
        let read = stream.read(&mut chunk).await.map_err(HttpError::Read)?;
        if read == 0 {
            break; // Connection closed: this is the normal body terminator.
        }
        if buf.len() + read > MAX_RESPONSE_BYTES {
            return Err(HttpError::ResponseTooLarge);
        }
        buf.extend_from_slice(&chunk[..read]);

        // If the peer did send a Content-Length, stop as soon as the body is
        // complete rather than waiting for a close that may never come.
        if let Some((headers_len, Some(content_length))) = headers_complete(&buf)
            && buf.len() >= headers_len + content_length
        {
            buf.truncate(headers_len + content_length);
            break;
        }
    }

    Ok(buf)
}

/// If the header block is complete, returns its byte length (including the
/// blank line) and the `Content-Length` value if one was advertised.
fn headers_complete(buf: &[u8]) -> Option<(usize, Option<usize>)> {
    let end = find_subslice(buf, b"\r\n\r\n").map(|i| i + 4)?;
    let headers = std::str::from_utf8(&buf[..end]).ok()?;
    let content_length = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok());
    Some((end, content_length))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_response(raw: &[u8]) -> Result<Response, HttpError> {
    let split = find_subslice(raw, b"\r\n\r\n").ok_or(HttpError::MalformedResponse)?;
    let headers = std::str::from_utf8(&raw[..split]).map_err(|_| HttpError::MalformedResponse)?;
    let code = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or(HttpError::MalformedResponse)?;

    // The body is JSON, but a 404 for an unknown path is plain text, so decode
    // lossily and let the caller decide what the bytes mean.
    let body = String::from_utf8_lossy(&raw[split + 4..]).into_owned();
    Ok(Response { code, body })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE_RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\n\
        Connection: close\r\n\
        Content-Type: application/json\r\n\
        Cache-Control: no-cache\r\n\
        \r\n\
        { \"Status\":0, \"Controller\":\"lxtwo-1\", \"ConnType\":\"WiFi\", \"RSSI\":53 }";

    #[test]
    fn parses_a_verbatim_controller_response() {
        // Exactly what the controller sends: four headers, no Content-Length,
        // no Server, no Date.
        let resp = parse_response(LIVE_RESPONSE).unwrap();
        assert_eq!(resp.code, 200);
        assert!(resp.body.starts_with("{ \"Status\":0"));
        assert!(resp.body.ends_with('}'));
    }

    #[test]
    fn reports_no_content_length_in_the_live_header_block() {
        let (len, content_length) = headers_complete(LIVE_RESPONSE).unwrap();
        assert!(len > 0);
        assert_eq!(
            content_length, None,
            "controller must not advertise a length"
        );
    }

    #[test]
    fn honours_content_length_when_present() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\n{\"Status\":0}\r\n";
        let (headers_len, content_length) = headers_complete(raw).unwrap();
        assert_eq!(content_length, Some(13));
        assert_eq!(&raw[headers_len..headers_len + 13], b"{\"Status\":0}\r");
    }

    #[test]
    fn parses_the_404_for_a_get() {
        let raw = b"HTTP/1.1 404 Not Found\r\nContent-Type: text/html\r\n\r\n404: File not found";
        let resp = parse_response(raw).unwrap();
        assert_eq!(resp.code, 404);
        assert!(resp.body.contains("File not found"));
    }

    #[test]
    fn rejects_a_truncated_header_block() {
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nConnection: close\r\n").is_err());
        assert!(headers_complete(b"HTTP/1.1 200 OK\r\n").is_none());
    }

    #[test]
    fn finds_subslices_at_the_edges() {
        assert_eq!(find_subslice(b"abc\r\n\r\n", b"\r\n\r\n"), Some(3));
        assert_eq!(find_subslice(b"\r\n\r\n", b"\r\n\r\n"), Some(0));
        assert_eq!(find_subslice(b"abc", b"\r\n\r\n"), None);
        assert_eq!(find_subslice(b"", b"x"), None);
    }
}
