//! The HTTP seam.
//!
//! [`UreqTransport`] is the only thing in mntk-core that touches the
//! network. Everything above it deals in plain strings, so providers are
//! fully testable with an in-memory transport.
//!
//! `Transport` is deliberately not `Send + Sync`: mntk usage is
//! single-threaded, and the in-memory test transports are simpler without
//! the bound.

use std::time::Duration;

/// A raw HTTP response from a metadata source.
#[derive(Debug, Clone)]
pub struct TransportResponse {
    /// The HTTP status code.
    pub status: u16,
    /// The decoded response body.
    pub body: String,
}

/// A transport-level failure: the request never got an HTTP response (DNS,
/// connection refused, timeout, TLS...).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct TransportError(pub String);

/// Sends HTTP requests and returns raw responses.
///
/// The only mandatory method is [`Transport::request`]; [`Transport::get`]
/// and [`Transport::post_json`] are conveniences with default
/// implementations. Test transports only need to implement `request`.
pub trait Transport {
    /// Perform an HTTP request.
    ///
    /// `headers` carries extra request headers (e.g. `Authorization` for
    /// bearer-token APIs); `body` is `None` for requests without a body.
    /// Non-2xx responses are returned, not turned into errors.
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<TransportResponse, TransportError>;

    /// A plain GET request.
    fn get(&self, url: &str) -> Result<TransportResponse, TransportError> {
        self.request("GET", url, &[], None)
    }

    /// A POST request with a JSON body.
    fn post_json(&self, url: &str, body: &str) -> Result<TransportResponse, TransportError> {
        self.request(
            "POST",
            url,
            &[("content-type", "application/json")],
            Some(body),
        )
    }
}

/// Total time budget for a request (connect, send, and body).
const TIMEOUT: Duration = Duration::from_secs(30);

/// Retries for rate-limited or server-errored responses.
const MAX_RETRIES: u32 = 2;

/// Attempts per request: the first try plus [`MAX_RETRIES`] retries.
const MAX_ATTEMPTS: u32 = MAX_RETRIES + 1;

/// The wait before retry `n` (1-based) when the server sent no hint.
const BACKOFF: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

/// A server-sent `Retry-After` longer than this is not honored, so a
/// misbehaving endpoint cannot stall a run.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

/// Whether a response status is worth retrying: rate limiting and
/// transient server errors. Every other status — including 4xx client
/// errors like a bad API key — is final.
fn is_retryable(status: u16) -> bool {
    status == 429 || (500..=599).contains(&status)
}

/// How long to wait before the next attempt: the server's `Retry-After`
/// (whole seconds, capped at [`MAX_RETRY_AFTER`]) when it sent a usable
/// one, otherwise the [`BACKOFF`] schedule. `attempt` is the 1-based
/// number of the retry about to happen.
fn retry_delay(attempt: u32, retry_after: Option<&str>) -> Duration {
    let scheduled = BACKOFF[(attempt - 1).min(BACKOFF.len() as u32 - 1) as usize];
    let hinted = retry_after
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    hinted.map_or(scheduled, |hinted| hinted.min(MAX_RETRY_AFTER))
}

/// The production transport, backed by ureq (rustls by default).
///
/// Rate-limited (429) and server-error (5xx) responses are retried up to
/// [`MAX_RETRIES`] times with backoff, honoring a whole-seconds
/// `Retry-After` header when the server sends one. Requests that never
/// reach the server (DNS, connection, timeout) are not retried.
pub struct UreqTransport {
    agent: ureq::Agent,
}

impl UreqTransport {
    pub fn new() -> Self {
        Self::with_timeout(TIMEOUT)
    }

    /// A transport whose every request gets `timeout` as its total time
    /// budget (connect, send, and body). Each retry attempt of a
    /// retryable response gets the full budget again.
    pub fn with_timeout(timeout: Duration) -> Self {
        let agent = ureq::Agent::new_with_config(
            ureq::config::Config::builder()
                .timeout_global(Some(timeout))
                .build(),
        );
        Self { agent }
    }
}

impl Default for UreqTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl Transport for UreqTransport {
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<TransportResponse, TransportError> {
        let mut attempt = 1;
        loop {
            let (response, retry_after) = self.once(method, url, headers, body)?;
            if attempt < MAX_ATTEMPTS && is_retryable(response.status) {
                std::thread::sleep(retry_delay(attempt, retry_after.as_deref()));
                attempt += 1;
                continue;
            }
            return Ok(response);
        }
    }
}

impl UreqTransport {
    /// One HTTP round trip: the response plus its `Retry-After` header
    /// when it carried a value worth keeping.
    fn once(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<(TransportResponse, Option<String>), TransportError> {
        let result = match method {
            "GET" => {
                let mut builder = self.agent.get(url);
                for (name, value) in headers {
                    builder = builder.header(*name, *value);
                }
                builder.call()
            }
            "POST" => {
                let mut builder = self.agent.post(url);
                for (name, value) in headers {
                    builder = builder.header(*name, *value);
                }
                let body =
                    body.ok_or_else(|| TransportError("POST request without a body".to_string()))?;
                builder.send(body.to_string())
            }
            other => {
                return Err(TransportError(format!(
                    "unsupported HTTP method {other:?} for this transport"
                )));
            }
        };
        match result {
            Ok(response) => {
                let status = response.status().as_u16();
                // Read the hint before the body consumes the response.
                let retry_after = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                let body = response
                    .into_body()
                    .read_to_string()
                    .map_err(|error| TransportError(error.to_string()))?;
                Ok((TransportResponse { status, body }, retry_after))
            }
            // ureq turns non-2xx statuses into Err(StatusCode) by default;
            // hand them back as responses so callers can react.
            Err(ureq::Error::StatusCode(status)) => Ok((
                TransportResponse {
                    status,
                    body: String::new(),
                },
                None,
            )),
            Err(error) => Err(TransportError(error.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_rate_limits_and_server_errors_are_retryable() {
        assert!(is_retryable(429));
        assert!(is_retryable(500));
        assert!(is_retryable(503));
        assert!(!is_retryable(200));
        assert!(!is_retryable(400));
        // A bad API key or a missing page is final, not transient.
        assert!(!is_retryable(401));
        assert!(!is_retryable(404));
    }

    #[test]
    fn retry_delay_follows_the_backoff_schedule() {
        assert_eq!(retry_delay(1, None), Duration::from_secs(1));
        assert_eq!(retry_delay(2, None), Duration::from_secs(3));
    }

    #[test]
    fn retry_delay_honors_a_capped_retry_after() {
        assert_eq!(retry_delay(1, Some("7")), Duration::from_secs(7));
        // Whitespace is tolerated.
        assert_eq!(retry_delay(1, Some(" 2 ")), Duration::from_secs(2));
        // Anything unparseable falls back to the schedule…
        assert_eq!(retry_delay(1, Some("soon")), Duration::from_secs(1));
        // …and an unreasonable hint is capped so a run cannot stall.
        assert_eq!(retry_delay(1, Some("86400")), Duration::from_secs(30));
    }
}
