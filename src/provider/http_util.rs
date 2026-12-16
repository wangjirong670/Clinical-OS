use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use reqwest::StatusCode;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::is_loopback_url;
use crate::protocol::StreamEvent;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_ERROR_BODY_BYTES: usize = 32 * 1024;
pub const MAX_ERROR_SNIPPET_CHARS: usize = 512;
pub const MAX_PRE_DELTA_RETRIES: usize = 3;

const RETRY_BACKOFFS: [Duration; MAX_PRE_DELTA_RETRIES] = [
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(2000),
];
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Builds a shared `reqwest::Client` using `rustls-tls` (via Cargo features),
/// 15s connect timeout, and explicit `.no_proxy()` for loopback endpoints.
pub fn build_http_client(base_url: &str) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT);
    if is_loopback_url(base_url) {
        builder = builder.no_proxy();
    }
    builder.build()
}

#[derive(Debug)]
pub enum UpstreamStreamError {
    IdleTimeout,
    Transport(reqwest::Error),
}

impl fmt::Display for UpstreamStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdleTimeout => f.write_str("idle timeout while waiting for upstream bytes"),
            Self::Transport(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for UpstreamStreamError {}

/// Wraps a `reqwest` byte stream with a per-chunk `idle_timeout` BEFORE `Eventsource`
/// so any incoming bytes (including `: ping` SSE comments) reset the idle timer.
pub fn idle_timed_bytes_stream<S>(
    bytes_stream: S,
    idle_timeout: Duration,
) -> impl Stream<Item = Result<Bytes, UpstreamStreamError>>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Unpin,
{
    futures::stream::unfold(Some(bytes_stream), move |state| async move {
        let mut stream = state?;
        match tokio::time::timeout(idle_timeout, stream.next()).await {
            Ok(Some(Ok(chunk))) => Some((Ok(chunk), Some(stream))),
            Ok(Some(Err(err))) => Some((Err(UpstreamStreamError::Transport(err)), None)),
            Ok(None) => None,
            Err(_) => Some((Err(UpstreamStreamError::IdleTimeout), None)),
        }
    })
}

/// Sends a [`StreamEvent`] while aborting immediately on cancellation or closed receiver.
pub async fn send_event(
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
    event: StreamEvent,
) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        _ = tx.closed() => false,
        res = tx.send(event) => res.is_ok(),
    }
}

/// Sends an upstream HTTP request with bounded pre-delta retries.
///
/// Retries at most [`MAX_PRE_DELTA_RETRIES`] times ONLY before any 2xx response
/// stream begins, on connection/transport errors, HTTP 429, or HTTP 500/502/503/504
/// (excluding explicit non-retryable payloads like `context_length_exceeded`,
/// insufficient quota/balance, `content_filter`, or `refusal`).
pub async fn send_with_pre_delta_retry<F>(
    make_request: F,
    idle_timeout: Duration,
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
) -> Option<reqwest::Response>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    for attempt in 0..=MAX_PRE_DELTA_RETRIES {
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            _ = tx.closed() => return None,
            res = make_request().send() => match res {
                Ok(resp) => resp,
                Err(err) => {
                    if attempt < MAX_PRE_DELTA_RETRIES {
                        if !sleep_or_cancel(RETRY_BACKOFFS[attempt], tx, cancel).await {
                            return None;
                        }
                        continue;
                    }
                    let _ = send_event(
                        tx,
                        cancel,
                        StreamEvent::Error {
                            message: format!("请求上游失败: {err}"),
                        },
                    )
                    .await;
                    return None;
                }
            }
        };

        let status = resp.status();
        if status.is_success() {
            return Some(resp);
        }

        let retry_after_raw = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let retry_after_delay = retry_after_raw.as_deref().and_then(parse_retry_after);

        let snippet = read_bounded_error_snippet(resp, idle_timeout, tx, cancel).await?;
        let retryable =
            is_retryable_status(status) && !is_non_retryable_body(snippet.as_deref());

        if retryable && attempt < MAX_PRE_DELTA_RETRIES {
            let delay = retry_after_delay.unwrap_or(RETRY_BACKOFFS[attempt]);
            if !sleep_or_cancel(delay, tx, cancel).await {
                return None;
            }
            continue;
        }

        let message = format_http_error(status, retry_after_raw.as_deref(), snippet);
        let _ = send_event(tx, cancel, StreamEvent::Error { message }).await;
        return None;
    }

    None
}

fn is_retryable_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

fn is_non_retryable_body(snippet: Option<&str>) -> bool {
    let Some(text) = snippet else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    [
        "context_length_exceeded",
        "insufficient_quota",
        "insufficient_balance",
        "content_filter",
        "refusal",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Parses `Retry-After` header values (integer seconds or RFC 2822 / HTTP-date).
pub fn parse_retry_after(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER));
    }
    if let Ok(target) = chrono::DateTime::parse_from_rfc2822(trimmed) {
        let delta = target.signed_duration_since(chrono::Utc::now());
        if delta <= chrono::Duration::zero() {
            return Some(Duration::ZERO);
        }
        return delta.to_std().ok().map(|d| d.min(MAX_RETRY_AFTER));
    }
    None
}

async fn sleep_or_cancel(
    delay: Duration,
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
) -> bool {
    if delay.is_zero() {
        return !cancel.is_cancelled() && !tx.is_closed();
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        _ = tx.closed() => false,
        _ = tokio::time::sleep(delay) => true,
    }
}

fn format_http_error(
    status: StatusCode,
    retry_after: Option<&str>,
    snippet: Option<String>,
) -> String {
    let ra_note = retry_after
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!(" (Retry-After: {s})"))
        .unwrap_or_default();
    match snippet {
        Some(text) if !text.is_empty() => format!("上游返回 HTTP {status}{ra_note}: {text}"),
        _ => format!("上游返回 HTTP {status}{ra_note}"),
    }
}

/// Reads up to `MAX_ERROR_BODY_BYTES` from a non-2xx response while honoring cancellation.
/// Returns `None` if cancelled/closed, or `Some(Option<String>)` preserving status if body read fails.
pub async fn read_bounded_error_snippet(
    resp: reqwest::Response,
    idle_timeout: Duration,
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
) -> Option<Option<String>> {
    let read_timeout = idle_timeout.min(Duration::from_secs(10));
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    let mut read_failed = false;

    loop {
        let next_chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            _ = tx.closed() => return None,
            res = tokio::time::timeout(read_timeout, stream.next()) => res,
        };

        match next_chunk {
            Ok(Some(Ok(bytes))) => {
                let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
                if remaining == 0 {
                    break;
                }
                let take = bytes.len().min(remaining);
                buf.extend_from_slice(&bytes[..take]);
                if buf.len() >= MAX_ERROR_BODY_BYTES {
                    break;
                }
            }
            Ok(Some(Err(err))) => {
                tracing::debug!(error = %err, "failed reading non-2xx error body");
                read_failed = true;
                break;
            }
            Ok(None) => break,
            Err(_) => {
                read_failed = true;
                break;
            }
        }
    }

    if buf.is_empty() {
        return Some(if read_failed { None } else { Some(String::new()) });
    }

    let raw = String::from_utf8_lossy(&buf);
    let compact: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = compact.chars().take(MAX_ERROR_SNIPPET_CHARS).collect();
    if compact.chars().count() > MAX_ERROR_SNIPPET_CHARS {
        Some(Some(format!("{truncated}...")))
    } else {
        Some(Some(truncated))
    }
}
