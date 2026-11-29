//! HTTP plumbing shared by the providers: retries, API errors, byte stream → events.

use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;

use crate::{EventStream, LlmError, StreamEvent};

/// Build an HTTP client with the configured timeouts.
pub(crate) fn client(read_timeout_secs: u64) -> Result<reqwest::Client, LlmError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(read_timeout_secs.max(1)))
        .build()
        .map_err(|e| LlmError::Config(format!("http client: {e}")))
}

/// Send `make()` until it succeeds, retrying rate limits, overload, 5xx and connection errors
/// (honoring `retry-after`) up to `max_retries` times.
pub(crate) async fn send_with_retries(
    provider: &str,
    max_retries: u32,
    make: impl Fn() -> reqwest::RequestBuilder,
) -> Result<reqwest::Response, LlmError> {
    let mut attempt = 0;
    loop {
        let result = make().send().await;
        let retry_after = match &result {
            Ok(r) if r.status().is_success() => return result.map_err(LlmError::from),
            Ok(r) if retryable(r.status().as_u16()) => r
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok()),
            Ok(_) => return Err(api_error(result?).await),
            Err(e) if e.is_connect() || e.is_timeout() => None,
            Err(_) => return result.map_err(LlmError::from),
        };
        if attempt >= max_retries {
            return match result {
                Ok(r) => Err(api_error(r).await),
                Err(e) => Err(e.into()),
            };
        }
        let delay = retry_after
            .map(Duration::from_secs)
            .unwrap_or_else(|| Duration::from_millis(500 << attempt))
            .min(Duration::from_secs(30));
        tracing::warn!(
            provider,
            attempt,
            ?delay,
            "model API busy or unreachable; retrying"
        );
        tokio::time::sleep(delay).await;
        attempt += 1;
    }
}

fn retryable(status: u16) -> bool {
    matches!(status, 408 | 409 | 429 | 500..=599)
}

/// Both APIs answer errors with `{"error": {"type": .., "message": ..}}`.
async fn api_error(response: reqwest::Response) -> LlmError {
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&text).unwrap_or_default();
    let error = &parsed["error"];
    LlmError::Api {
        status,
        kind: error["type"]
            .as_str()
            .or_else(|| error["code"].as_str())
            .unwrap_or("unknown")
            .to_owned(),
        message: error["message"]
            .as_str()
            .unwrap_or(&text)
            .chars()
            .take(500)
            .collect(),
    }
}

/// Turns a provider's response bytes into events.
pub(crate) trait StreamParser: Send + 'static {
    /// Feed raw bytes; returns the events they complete.
    fn feed(&mut self, bytes: &[u8]) -> Result<Vec<StreamEvent>, LlmError>;
    /// The body ended: the final events, or an error if the response is incomplete.
    fn finish(&mut self) -> Result<Vec<StreamEvent>, LlmError>;
}

/// Stream a response body through `parser`.
pub(crate) fn event_stream(response: reqwest::Response, parser: impl StreamParser) -> EventStream {
    let state = (
        response.bytes_stream(),
        parser,
        std::collections::VecDeque::<StreamEvent>::new(),
        false,
    );
    let stream = futures_util::stream::unfold(
        state,
        |(mut bytes, mut parser, mut queue, ended)| async move {
            loop {
                if let Some(ev) = queue.pop_front() {
                    return Some((Ok(ev), (bytes, parser, queue, ended)));
                }
                if ended {
                    return None;
                }
                let result = match bytes.next().await {
                    Some(Ok(chunk)) => parser.feed(&chunk).map(|evs| (evs, false)),
                    Some(Err(e)) => Err(e.into()),
                    None => parser.finish().map(|evs| (evs, true)),
                };
                match result {
                    Ok((events, done)) => {
                        queue.extend(events);
                        if done {
                            return queue
                                .pop_front()
                                .map(|ev| (Ok(ev), (bytes, parser, queue, true)));
                        }
                    }
                    Err(e) => return Some((Err(e), (bytes, parser, queue, true))),
                }
            }
        },
    );
    Box::pin(stream)
}
