//! HTTP client for the controller (protocol §1).
//!
//! A thin wrapper over `reqwest`. The protocol needs very little of it — one
//! POST, a fixed path, a JSON body, read a body back — but two of its defaults
//! are wrong for this device and are overridden here:
//!
//! - **Connection pooling is disabled.** The controller answers with
//!   `Connection: close` and means it, and it services exactly one request at
//!   a time. A pooled idle connection is one it has already hung up on.
//! - **No TLS backend is compiled in** (`default-features = false` in
//!   `Cargo.toml`). There is no TLS anywhere in this protocol.
//!
//! On the controller's missing `Content-Length`: responses carry neither a
//! length nor `Transfer-Encoding`, so the body is terminated by the connection
//! close. That is a valid HTTP/1.1 framing (RFC 9112 §6.3) and reqwest reads it
//! correctly — `tests/end_to_end.rs` asserts exactly that, against a simulated
//! controller that reproduces the real header block byte for byte. Keep that
//! test: it is the only thing standing between this module and a future change
//! that assumes a length is present.

use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("building the HTTP client: {0}")]
    Build(#[source] reqwest::Error),
    #[error("no response within {}ms", timeout.as_millis())]
    Timeout { timeout: Duration },
    #[error("connecting to {target}: {source}")]
    Connect {
        target: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("requesting {path}: {source}")]
    Request {
        path: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("reading the response body for {path}: {source}")]
    Body {
        path: String,
        #[source]
        source: reqwest::Error,
    },
}

/// A decoded response: the status code plus the body.
///
/// The controller answers HTTP 200 for application errors too, so the body is
/// the only success signal — see [`crate::status`].
#[derive(Debug, Clone)]
pub struct Response {
    pub code: u16,
    pub body: String,
}

/// An HTTP client configured for a Luxor controller.
#[derive(Debug, Clone)]
pub struct HttpClient {
    client: reqwest::Client,
    timeout: Duration,
}

impl HttpClient {
    pub fn new(timeout: Duration) -> Result<Self, HttpError> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            // One connection per request: the controller closes every
            // connection, so a pool only ever holds sockets it has hung up on.
            .pool_max_idle_per_host(0)
            // Nagle would add up to 40ms to requests this small.
            .tcp_nodelay(true)
            .build()
            .map_err(HttpError::Build)?;
        Ok(Self { client, timeout })
    }

    /// POST `body` to `path` on `target` (`host:port`).
    pub async fn post_json(
        &self,
        target: &str,
        path: &str,
        body: &str,
    ) -> Result<Response, HttpError> {
        // `Content-Type` is sent for politeness and for the simulator; the real
        // controller ignores the header entirely (protocol §5).
        let response = self
            .client
            .post(format!("http://{target}{path}"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|source| self.classify(target, path, source))?;

        let code = response.status().as_u16();
        let body = response.text().await.map_err(|source| HttpError::Body {
            path: path.to_string(),
            source,
        })?;
        Ok(Response { code, body })
    }

    /// Map a reqwest error onto something the retry logic can reason about.
    /// A timeout and a refused connection are both routine for a Wi-Fi
    /// controller in power-save; a malformed request is not.
    fn classify(&self, target: &str, path: &str, source: reqwest::Error) -> HttpError {
        if source.is_timeout() {
            return HttpError::Timeout {
                timeout: self.timeout,
            };
        }
        if source.is_connect() {
            return HttpError::Connect {
                target: target.to_string(),
                source,
            };
        }
        HttpError::Request {
            path: path.to_string(),
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_builds_with_pooling_off() {
        assert!(HttpClient::new(Duration::from_secs(3)).is_ok());
    }

    #[tokio::test]
    async fn an_unreachable_controller_reports_a_connect_error() {
        // Port 1 on loopback: nothing listens there and the refusal is
        // immediate, so this does not depend on the timeout firing.
        let client = HttpClient::new(Duration::from_millis(500)).unwrap();
        let error = client
            .post_json("127.0.0.1:1", "/ControllerName.json", "{}")
            .await
            .unwrap_err();
        assert!(
            matches!(error, HttpError::Connect { .. }),
            "expected a connect error, got {error:?}"
        );
    }
}
