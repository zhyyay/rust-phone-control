//! Request lifecycle management for the companion Unicode text protocol.
//!
//! This layer deliberately does not own a socket or claim a secure pairing.
//! It tracks request IDs, response matching, deadlines, and bounded in-flight
//! work so a future authenticated transport can remain small and testable.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use super::text_protocol::{TEXT_PROTOCOL_VERSION, TextProtocolError, TextRequest, TextResponse};

/// Default maximum number of unacknowledged text requests.
pub const DEFAULT_MAX_IN_FLIGHT_TEXT_REQUESTS: usize = 8;

/// Default acknowledgement deadline for one text request.
pub const DEFAULT_TEXT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextSessionError {
    InvalidConfiguration,
    TooManyPending { maximum: usize },
    Protocol(TextProtocolError),
    UnsupportedVersion(u16),
    UnknownRequest(u64),
    SessionClosed,
}

impl std::fmt::Display for TextSessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfiguration => formatter.write_str(
                "text session timeout and in-flight request limit must be greater than zero",
            ),
            Self::TooManyPending { maximum } => {
                write!(
                    formatter,
                    "too many pending text requests (maximum {maximum})"
                )
            }
            Self::Protocol(error) => write!(formatter, "invalid text request: {error}"),
            Self::UnsupportedVersion(version) => {
                write!(formatter, "unsupported text response version: {version}")
            }
            Self::UnknownRequest(request_id) => {
                write!(formatter, "no pending text request with ID {request_id}")
            }
            Self::SessionClosed => formatter.write_str("text session is closed"),
        }
    }
}

impl std::error::Error for TextSessionError {}

impl From<TextProtocolError> for TextSessionError {
    fn from(error: TextProtocolError) -> Self {
        Self::Protocol(error)
    }
}

/// A response matched to the original request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedTextRequest {
    pub request_id: u64,
    pub accepted: bool,
    pub message: Option<String>,
}

/// Bounded request tracker for one already-authenticated companion session.
#[derive(Debug)]
pub struct TextSessionManager {
    next_request_id: u64,
    timeout: Duration,
    max_in_flight: usize,
    pending: HashMap<u64, Instant>,
    closed: bool,
}

impl Default for TextSessionManager {
    fn default() -> Self {
        Self::new(
            DEFAULT_TEXT_REQUEST_TIMEOUT,
            DEFAULT_MAX_IN_FLIGHT_TEXT_REQUESTS,
        )
        .expect("non-zero default text session configuration")
    }
}

impl TextSessionManager {
    pub fn new(timeout: Duration, max_in_flight: usize) -> Result<Self, TextSessionError> {
        if timeout.is_zero() || max_in_flight == 0 {
            return Err(TextSessionError::InvalidConfiguration);
        }

        Ok(Self {
            next_request_id: 1,
            timeout,
            max_in_flight,
            pending: HashMap::new(),
            closed: false,
        })
    }

    /// Create and register a request. The clock is injectable for deterministic tests.
    pub fn begin_request(
        &mut self,
        text: impl Into<String>,
        now: Instant,
    ) -> Result<TextRequest, TextSessionError> {
        if self.closed {
            return Err(TextSessionError::SessionClosed);
        }
        if self.pending.len() >= self.max_in_flight {
            return Err(TextSessionError::TooManyPending {
                maximum: self.max_in_flight,
            });
        }

        let request_id = self.allocate_request_id()?;
        let request = TextRequest::new(request_id, text);
        request.validate()?;
        self.pending.insert(request_id, now + self.timeout);
        Ok(request)
    }

    /// Match a response to its request and remove the pending entry.
    pub fn complete(
        &mut self,
        response: TextResponse,
    ) -> Result<CompletedTextRequest, TextSessionError> {
        if self.closed {
            return Err(TextSessionError::SessionClosed);
        }
        if response.version != TEXT_PROTOCOL_VERSION {
            return Err(TextSessionError::UnsupportedVersion(response.version));
        }
        if self.pending.remove(&response.request_id).is_none() {
            return Err(TextSessionError::UnknownRequest(response.request_id));
        }

        Ok(CompletedTextRequest {
            request_id: response.request_id,
            accepted: response.accepted,
            message: response.message,
        })
    }

    /// Remove requests whose acknowledgement deadline has elapsed.
    pub fn expire(&mut self, now: Instant) -> Vec<u64> {
        let mut expired: Vec<u64> = self
            .pending
            .iter()
            .filter_map(|(request_id, deadline)| (*deadline <= now).then_some(*request_id))
            .collect();
        expired.sort_unstable();

        for request_id in &expired {
            self.pending.remove(request_id);
        }
        expired
    }

    /// Close the session and discard all outstanding requests.
    /// Returns the cancelled request IDs in ascending order. Closing is idempotent.
    pub fn disconnect(&mut self) -> Vec<u64> {
        self.closed = true;
        let mut cancelled: Vec<_> = self
            .pending
            .drain()
            .map(|(request_id, _)| request_id)
            .collect();
        cancelled.sort_unstable();
        cancelled
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Cancel a single request while the session remains active.
    pub fn cancel(&mut self, request_id: u64) -> bool {
        self.pending.remove(&request_id).is_some()
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    fn allocate_request_id(&mut self) -> Result<u64, TextSessionError> {
        for _ in 0..=self.pending.len() {
            let candidate = self.next_request_id;
            self.next_request_id = self.next_request_id.wrapping_add(1);
            if self.next_request_id == 0 {
                self.next_request_id = 1;
            }
            if candidate != 0 && !self.pending.contains_key(&candidate) {
                return Ok(candidate);
            }
        }
        Err(TextSessionError::TooManyPending {
            maximum: self.max_in_flight,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{TextSessionError, TextSessionManager};
    use crate::input::text_protocol::TextResponse;

    #[test]
    fn correlates_out_of_order_responses_by_request_id() {
        let now = Instant::now();
        let mut session = TextSessionManager::new(Duration::from_secs(5), 2)
            .expect("valid session configuration");
        let first = session.begin_request("first", now).expect("first request");
        let second = session
            .begin_request("第二条", now)
            .expect("second request");

        let completed = session
            .complete(TextResponse::accepted(second.request_id))
            .expect("second response");
        assert_eq!(completed.request_id, second.request_id);
        assert_eq!(session.pending_count(), 1);

        let completed = session
            .complete(TextResponse::rejected(first.request_id, "no focused field"))
            .expect("first response");
        assert!(!completed.accepted);
        assert_eq!(completed.message.as_deref(), Some("no focused field"));
        assert_eq!(session.pending_count(), 0);
    }

    #[test]
    fn enforces_in_flight_limit_and_releases_capacity_after_completion() {
        let now = Instant::now();
        let mut session = TextSessionManager::new(Duration::from_secs(5), 1)
            .expect("valid session configuration");
        let request = session.begin_request("one", now).expect("first request");

        assert_eq!(
            session.begin_request("two", now),
            Err(TextSessionError::TooManyPending { maximum: 1 })
        );
        session
            .complete(TextResponse::accepted(request.request_id))
            .expect("acknowledgement");
        assert!(session.begin_request("two", now).is_ok());
    }

    #[test]
    fn expires_requests_at_deadline_and_rejects_late_response() {
        let now = Instant::now();
        let timeout = Duration::from_secs(3);
        let mut session = TextSessionManager::new(timeout, 2).expect("valid session configuration");
        let request = session.begin_request("hello", now).expect("request");

        assert!(
            session
                .expire(now + timeout - Duration::from_nanos(1))
                .is_empty()
        );
        assert_eq!(session.expire(now + timeout), vec![request.request_id]);
        assert_eq!(
            session.complete(TextResponse::accepted(request.request_id)),
            Err(TextSessionError::UnknownRequest(request.request_id))
        );
    }

    #[test]
    fn disconnect_cancellation_clears_pending_request() {
        let now = Instant::now();
        let mut session = TextSessionManager::default();
        let request = session.begin_request("disconnect", now).expect("request");

        assert!(session.cancel(request.request_id));
        assert!(!session.cancel(request.request_id));
        assert_eq!(session.pending_count(), 0);
    }

    #[test]
    fn rejects_zero_timeout_or_zero_capacity() {
        assert!(matches!(
            TextSessionManager::new(Duration::ZERO, 1),
            Err(TextSessionError::InvalidConfiguration)
        ));
        assert!(matches!(
            TextSessionManager::new(Duration::from_secs(1), 0),
            Err(TextSessionError::InvalidConfiguration)
        ));
    }

    #[test]
    fn disconnect_closes_session_and_cancels_all_pending_requests() {
        let now = Instant::now();
        let mut session = TextSessionManager::new(Duration::from_secs(5), 4)
            .expect("valid session configuration");
        let first = session.begin_request("first", now).expect("first request");
        let second = session
            .begin_request("second", now)
            .expect("second request");

        let mut cancelled = vec![first.request_id, second.request_id];
        cancelled.sort_unstable();
        assert_eq!(session.disconnect(), cancelled);
        assert!(session.is_closed());
        assert_eq!(session.pending_count(), 0);
        assert!(session.disconnect().is_empty());
        assert_eq!(
            session.begin_request("after disconnect", now),
            Err(TextSessionError::SessionClosed)
        );
        assert_eq!(
            session.complete(TextResponse::accepted(first.request_id)),
            Err(TextSessionError::SessionClosed)
        );
    }

}

