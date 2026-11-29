//! The seam between the typed client and the wire.
//!
//! Everything above this trait is hardware-free and testable: the real
//! implementation talks to a controller over TCP, the mock replays scripted
//! responses, and the simulator ([`crate::sim`]) implements it in-process so
//! integration tests drive the real client against a real protocol
//! implementation with no socket at all.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::http::{self, HttpError};

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error(transparent)]
    Http(#[from] HttpError),
    /// The controller answers 200 for application errors, so a non-200 means
    /// something structural: a bad path, or not a Luxor at all.
    #[error("controller answered HTTP {code} for {path}")]
    HttpStatus { code: u16, path: String },
    #[error("simulated transport failure: {0}")]
    Simulated(String),
}

impl TransportError {
    /// Whether the request may be worth repeating. A timeout or a refused
    /// connection might be Wi-Fi power-save; an HTTP 404 will never improve.
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Http(
                HttpError::Timeout { .. }
                    | HttpError::Connect { .. }
                    | HttpError::Read(_)
                    | HttpError::Write(_)
            ) | Self::Simulated(_)
        )
    }
}

/// A way to exchange one request body for one response body.
///
/// Implementors need not serialise concurrent calls — [`crate::client`] owns
/// that, because the controller services exactly one request at a time.
pub trait LuxorTransport: Send + 'static {
    fn request(
        &mut self,
        path: &str,
        body: &str,
    ) -> impl Future<Output = Result<String, TransportError>> + Send;
}

/// Talks to a real controller.
#[derive(Debug, Clone)]
pub struct TcpTransport {
    /// `host:port`. Never a compile-time default: the address is site data and
    /// lives in configuration.
    target: String,
    timeout: Duration,
}

impl TcpTransport {
    pub fn new(target: impl Into<String>, timeout: Duration) -> Self {
        Self {
            target: target.into(),
            timeout,
        }
    }

    pub fn target(&self) -> &str {
        &self.target
    }
}

impl LuxorTransport for TcpTransport {
    async fn request(&mut self, path: &str, body: &str) -> Result<String, TransportError> {
        let response = http::post_json(&self.target, path, body, self.timeout).await?;
        if response.code != 200 {
            return Err(TransportError::HttpStatus {
                code: response.code,
                path: path.to_string(),
            });
        }
        Ok(response.body)
    }
}

/// What a [`MockTransport`] should do for one call.
#[derive(Debug, Clone)]
pub enum MockReply {
    /// Return this body verbatim.
    Body(String),
    /// Behave as though the controller never answered.
    Timeout,
    /// Fail the way a dropped connection fails.
    Dropped,
}

impl MockReply {
    pub fn body(text: impl Into<String>) -> Self {
        Self::Body(text.into())
    }
}

#[derive(Debug, Default)]
struct MockState {
    /// Per-method queues, keyed by the method name (the path's last segment
    /// without `.json`), consumed in order.
    scripted: HashMap<String, Vec<MockReply>>,
    /// Used when a method has no scripted replies left.
    fallback: Option<MockReply>,
    calls: Vec<MockCall>,
}

/// One recorded exchange, so tests can assert on the exact call sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockCall {
    pub path: String,
    pub body: String,
}

/// Replays scripted responses and records every call.
#[derive(Debug, Clone, Default)]
pub struct MockTransport {
    state: Arc<Mutex<MockState>>,
}

impl MockTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue a reply for `method`. Replies are consumed in the order queued, so
    /// a method can return different things on successive polls.
    pub fn push(&self, method: &str, reply: MockReply) -> &Self {
        self.lock()
            .scripted
            .entry(method.to_string())
            .or_default()
            .push(reply);
        self
    }

    pub fn push_body(&self, method: &str, body: impl Into<String>) -> &Self {
        self.push(method, MockReply::body(body))
    }

    /// Reply used when a method's queue is empty. Without one, an unscripted
    /// method behaves like an unsupported method, which is what the real
    /// controller does.
    pub fn fallback(&self, reply: MockReply) -> &Self {
        self.lock().fallback = Some(reply);
        self
    }

    pub fn calls(&self) -> Vec<MockCall> {
        self.lock().calls.clone()
    }

    /// Method names in call order — the usual assertion in sequencing tests.
    pub fn call_methods(&self) -> Vec<String> {
        self.lock()
            .calls
            .iter()
            .map(|call| {
                call.path
                    .trim_start_matches('/')
                    .trim_end_matches(".json")
                    .to_string()
            })
            .collect()
    }

    pub fn clear_calls(&self) {
        self.lock().calls.clear();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MockState> {
        // A poisoned mock mutex means a test panicked while holding it; the
        // panic is the failure, so recover the guard rather than masking it.
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl LuxorTransport for MockTransport {
    async fn request(&mut self, path: &str, body: &str) -> Result<String, TransportError> {
        let method = path
            .trim_start_matches('/')
            .trim_end_matches(".json")
            .to_string();
        let reply = {
            let mut state = self.lock();
            state.calls.push(MockCall {
                path: path.to_string(),
                body: body.to_string(),
            });
            let queued = state.scripted.get_mut(&method).and_then(|queue| {
                if queue.is_empty() {
                    None
                } else {
                    Some(queue.remove(0))
                }
            });
            queued.or_else(|| state.fallback.clone())
        };

        match reply {
            Some(MockReply::Body(body)) => Ok(body),
            Some(MockReply::Timeout) => Err(TransportError::Http(HttpError::Timeout {
                timeout: Duration::from_secs(3),
            })),
            Some(MockReply::Dropped) => Err(TransportError::Simulated("connection dropped".into())),
            // Unscripted: answer the way the controller answers an unknown
            // method, so capability detection can be tested without ceremony.
            None => Ok(r#"{ "Status":1 }"#.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn replays_in_order_then_falls_through() {
        let mock = MockTransport::new();
        mock.push_body("GroupListGet", r#"{ "Status":0, "GroupList": [] }"#)
            .push(
                "GroupListGet",
                MockReply::body(
                    r#"{ "Status":0, "GroupList": [ {"Name":"a","Grp":1,"Inten":0,"Colr":0} ] }"#,
                ),
            );

        let mut transport = mock.clone();
        let first = transport.request("/GroupListGet.json", "{}").await.unwrap();
        assert!(first.contains("[]"));
        let second = transport.request("/GroupListGet.json", "{}").await.unwrap();
        assert!(second.contains("Grp"));
        // Queue exhausted and no fallback: unknown-method, like the real thing.
        let third = transport.request("/GroupListGet.json", "{}").await.unwrap();
        assert_eq!(third, r#"{ "Status":1 }"#);
    }

    #[tokio::test]
    async fn records_calls_with_bodies() {
        let mock = MockTransport::new();
        let mut transport = mock.clone();
        let _ = transport
            .request(
                "/IlluminateGroup.json",
                r#"{"GroupNumber":1,"Intensity":50}"#,
            )
            .await;
        assert_eq!(mock.call_methods(), vec!["IlluminateGroup"]);
        assert_eq!(mock.calls()[0].body, r#"{"GroupNumber":1,"Intensity":50}"#);
    }

    #[tokio::test]
    async fn surfaces_timeouts_as_transient() {
        let mock = MockTransport::new();
        mock.push("ControllerName", MockReply::Timeout);
        let mut transport = mock.clone();
        let err = transport
            .request("/ControllerName.json", "{}")
            .await
            .unwrap_err();
        assert!(err.is_transient());
    }

    #[test]
    fn http_404_is_not_transient() {
        let err = TransportError::HttpStatus {
            code: 404,
            path: "/Nope.json".into(),
        };
        assert!(!err.is_transient());
    }
}
