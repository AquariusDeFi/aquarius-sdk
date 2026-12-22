//! Blocking JSON transport shared by the public API, order registry and Stellar RPC.

use serde_json::Value;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TransportError {
    #[error("request failed")]
    Connection,
    #[error("HTTP {status}")]
    Http {
        status: u16,
        retry_after: Option<String>,
    },
    #[error("invalid or oversized JSON response")]
    InvalidResponse,
}

/// Implement this interface to reuse an application's HTTP client or test fixtures.
/// A body denotes POST. A missing body denotes GET. Return HTTP errors as
/// [TransportError::Http] so the client can recognize unsupported endpoints.
pub trait Transport: Send + Sync {
    fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError>;

    /// Ledger polling supplies the remaining time for each request. Override this
    /// to bound blocking I/O in a custom transport. Late replies are discarded
    /// even when the transport only implements `request`.
    fn request_with_timeout(
        &self,
        url: &str,
        body: Option<&Value>,
        _timeout: Duration,
    ) -> Result<Value, TransportError> {
        self.request(url, body)
    }
}

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub struct Http(ureq::Agent);

impl Default for Http {
    fn default() -> Self {
        let config = ureq::Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .build();
        Self(config.into())
    }
}

impl Transport for Http {
    fn request(&self, url: &str, body: Option<&Value>) -> Result<Value, TransportError> {
        self.request_with_timeout(url, body, HTTP_TIMEOUT)
    }

    fn request_with_timeout(
        &self,
        url: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, TransportError> {
        let timeout = Some(timeout.min(HTTP_TIMEOUT));
        let mut response = match body {
            Some(data) => self
                .0
                .post(url)
                .config()
                .timeout_global(timeout)
                .build()
                .header("Content-Type", "application/json")
                .send(data.to_string()),
            None => self
                .0
                .get(url)
                .config()
                .timeout_global(timeout)
                .build()
                .call(),
        }
        .map_err(|_| TransportError::Connection)?;
        if !response.status().is_success() {
            return Err(TransportError::Http {
                status: response.status().as_u16(),
                retry_after: response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned),
            });
        }
        let bytes = response
            .body_mut()
            .with_config()
            .limit(8 * 1024 * 1024)
            .read_to_vec()
            .map_err(|_| TransportError::InvalidResponse)?;
        serde_json::from_slice(&bytes).map_err(|_| TransportError::InvalidResponse)
    }
}

impl TransportError {
    /// Retry-After expressed as nonnegative seconds or an HTTP date.
    pub fn retry_delay(&self, now: std::time::SystemTime) -> Option<Duration> {
        let Self::Http {
            retry_after: Some(raw),
            ..
        } = self
        else {
            return None;
        };
        if let Ok(seconds) = raw.trim().parse::<f64>() {
            return Duration::try_from_secs_f64(seconds).ok();
        }
        Some(
            httpdate::parse_http_date(raw)
                .ok()?
                .duration_since(now)
                .unwrap_or_default(),
        )
    }
}
