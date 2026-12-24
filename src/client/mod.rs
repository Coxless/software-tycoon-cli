pub mod cli;

use std::path::PathBuf;

use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use thiserror::Error;
use tokio::net::UnixStream;

use crate::daemon::default_data_dir;

pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("could not connect to daemon at {path}: {source} (is `st daemon` running?)")]
    DaemonUnavailable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("api error ({status}): {message}")]
    Http { status: u16, message: String },
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("response exceeded maximum allowed size ({limit} bytes)")]
    ResponseTooLarge { limit: usize },
    #[error("{0}")]
    InvalidInput(String),
}

#[derive(Debug, Clone)]
pub struct UnixClient {
    socket_path: PathBuf,
}

impl UnixClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    pub fn from_optional_path(socket_path: Option<PathBuf>) -> Self {
        let path = socket_path.unwrap_or_else(|| default_data_dir().join("st.sock"));
        Self::new(path)
    }

    async fn connect(&self) -> Result<http1::SendRequest<String>, ClientError> {
        let stream = UnixStream::connect(&self.socket_path)
            .await
            .map_err(|source| ClientError::DaemonUnavailable {
                path: self.socket_path.clone(),
                source,
            })?;
        let io = TokioIo::new(stream);
        let (sender, conn) = http1::handshake(io)
            .await
            .map_err(|err| ClientError::Protocol(err.to_string()))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(sender)
    }

    async fn send_request(
        &self,
        method: Method,
        path: &str,
        body: Option<&str>,
        accept: &str,
    ) -> Result<hyper::Response<Incoming>, ClientError> {
        let mut sender = self.connect().await?;
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("accept", accept);
        let payload = match body {
            Some(text) => {
                builder = builder.header("content-type", "application/json");
                text.to_owned()
            }
            None => String::new(),
        };
        let req = builder
            .body(payload)
            .map_err(|err| ClientError::Protocol(err.to_string()))?;
        sender
            .send_request(req)
            .await
            .map_err(|err| ClientError::Protocol(err.to_string()))
    }

    async fn read_body_bounded(
        &self,
        mut body: Incoming,
        limit: usize,
    ) -> Result<Vec<u8>, ClientError> {
        let mut buf = Vec::new();
        while let Some(frame_res) = body.frame().await {
            let frame = frame_res.map_err(|err| ClientError::Protocol(err.to_string()))?;
            if let Ok(data) = frame.into_data() {
                let next_len = buf
                    .len()
                    .checked_add(data.len())
                    .ok_or(ClientError::ResponseTooLarge { limit })?;
                if next_len > limit {
                    return Err(ClientError::ResponseTooLarge { limit });
                }
                buf.extend_from_slice(&data);
            }
        }
        Ok(buf)
    }

    fn parse_http_error(status: StatusCode, bytes: &[u8]) -> ClientError {
        let message = serde_json::from_slice::<Value>(bytes)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| {
                let text = String::from_utf8_lossy(bytes).trim().to_owned();
                if text.is_empty() {
                    status
                        .canonical_reason()
                        .unwrap_or("request failed")
                        .to_owned()
                } else {
                    text
                }
            });
        ClientError::Http {
            status: status.as_u16(),
            message,
        }
    }

    pub async fn request_json(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, ClientError> {
        let encoded = body.map(serde_json::to_string).transpose()?;
        let res = self
            .send_request(method, path, encoded.as_deref(), "application/json")
            .await?;
        let status = res.status();
        let bytes = self
            .read_body_bounded(res.into_body(), MAX_RESPONSE_BYTES)
            .await?;

        if !status.is_success() {
            return Err(Self::parse_http_error(status, &bytes));
        }

        let value: Value = serde_json::from_slice(&bytes)?;
        Ok(value)
    }

    pub async fn stream_events<F>(&self, mut on_event: F) -> Result<(), ClientError>
    where
        F: FnMut(&str) -> Result<(), ClientError>,
    {
        let res = self
            .send_request(Method::GET, "/v1/events/stream", None, "text/event-stream")
            .await?;
        let status = res.status();
        if !status.is_success() {
            let bytes = self
                .read_body_bounded(res.into_body(), MAX_RESPONSE_BYTES)
                .await?;
            return Err(Self::parse_http_error(status, &bytes));
        }

        let mut body = res.into_body();
        let mut line_buf: Vec<u8> = Vec::new();
        let mut data_lines: Vec<String> = Vec::new();
        let mut event_bytes: usize = 0;

        loop {
            let next_frame = tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(()),
                frame = body.frame() => frame,
            };

            let Some(frame_res) = next_frame else {
                break;
            };
            let frame = frame_res.map_err(|err| ClientError::Protocol(err.to_string()))?;
            let Ok(chunk) = frame.into_data() else {
                continue;
            };

            for &byte in chunk.iter() {
                if byte == b'\n' {
                    if line_buf.last() == Some(&b'\r') {
                        let _ = line_buf.pop();
                    }
                    let line = String::from_utf8_lossy(&line_buf).into_owned();
                    line_buf.clear();

                    if line.is_empty() {
                        if !data_lines.is_empty() {
                            let payload = data_lines.join("\n");
                            data_lines.clear();
                            event_bytes = 0;
                            on_event(&payload)?;
                        }
                    } else if let Some(rest) = line.strip_prefix("data:") {
                        let data = rest.strip_prefix(' ').unwrap_or(rest);
                        event_bytes = event_bytes
                            .checked_add(data.len())
                            .ok_or(ClientError::ResponseTooLarge {
                                limit: MAX_SSE_EVENT_BYTES,
                            })?;
                        if event_bytes > MAX_SSE_EVENT_BYTES {
                            return Err(ClientError::ResponseTooLarge {
                                limit: MAX_SSE_EVENT_BYTES,
                            });
                        }
                        data_lines.push(data.to_owned());
                    }
                } else {
                    if line_buf.len() >= MAX_SSE_EVENT_BYTES {
                        return Err(ClientError::ResponseTooLarge {
                            limit: MAX_SSE_EVENT_BYTES,
                        });
                    }
                    line_buf.push(byte);
                }
            }
        }

        if !data_lines.is_empty() {
            let payload = data_lines.join("\n");
            on_event(&payload)?;
        }

        Ok(())
    }
}

pub fn encode_path_segment(segment: &str) -> Result<String, ClientError> {
    if segment.is_empty() {
        return Err(ClientError::InvalidInput("id must not be empty".to_owned()));
    }
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(hex_digit(byte >> 4));
            out.push(hex_digit(byte & 0x0f));
        }
    }
    Ok(out)
}

fn hex_digit(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        10..=15 => (b'A' + (n - 10)) as char,
        _ => '0',
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use serde_json::json;
    use tokio::sync::{Mutex, broadcast, watch};

    use crate::daemon::game_loop::{DaemonState, FactoryEvent};
    use crate::daemon::rate_limit::RateLimiter;
    use crate::daemon::server::{AppContext, bind_unix_socket, serve_unix};
    use crate::domain::GameState;

    #[test]
    fn encode_path_segment_handles_reserved_chars() {
        assert_eq!(
            encode_path_segment("01_linter").ok().as_deref(),
            Some("01_linter")
        );
        assert_eq!(
            encode_path_segment("inc/a b").ok().as_deref(),
            Some("inc%2Fa%20b")
        );
        assert!(encode_path_segment("").is_err());
    }

    #[tokio::test]
    async fn client_handles_crud_errors_and_missing_daemon()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let missing_sock = dir.path().join("missing.sock");
        let missing_client = UnixClient::new(missing_sock);
        let err = missing_client
            .request_json(Method::GET, "/v1/state", None)
            .await;
        assert!(matches!(err, Err(ClientError::DaemonUnavailable { .. })));

        let sock_path = dir.path().join("st.sock");
        let listener = bind_unix_socket(&sock_path)?;

        let mut game = GameState::new();
        game.ships = 200.0;
        let state = Arc::new(Mutex::new(DaemonState::new(
            game,
            RateLimiter::new(5.0, 0.0),
        )));
        let storage = Arc::new(Mutex::new(crate::daemon::storage::Storage::open_in_memory()?));
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let ctx = AppContext {
            state,
            storage,
            events_tx: events_tx.clone(),
        };
        let sock_for_task = sock_path.clone();
        let server_handle =
            tokio::spawn(async move { serve_unix(listener, &sock_for_task, ctx, shutdown_rx).await });

        let client = UnixClient::new(sock_path);

        // GET /v1/state
        let state_json = client.request_json(Method::GET, "/v1/state", None).await?;
        assert_eq!(state_json["rate_limit"]["tokens"], 4);

        // POST /v1/commit
        let commit_json = client.request_json(Method::POST, "/v1/commit", None).await?;
        assert_eq!(commit_json["delta_ships"], 1.0);

        // POST /v1/components/{id}/buy
        let buy_json = client
            .request_json(
                Method::POST,
                "/v1/components/01_linter/buy",
                Some(&json!({ "count": 1 })),
            )
            .await?;
        assert_eq!(buy_json["cost"], 15);

        // POST /v1/upgrades/{id}/buy
        let upg_json = client
            .request_json(Method::POST, "/v1/upgrades/upg_fast_commit/buy", None)
            .await?;
        assert_eq!(upg_json["cost"], 120);

        // 404 Not Found on missing incident
        let err = client
            .request_json(
                Method::POST,
                "/v1/incidents/inc_missing/resolve",
                Some(&json!({ "action": "clear_cache" })),
            )
            .await;
        assert!(matches!(err, Err(ClientError::Http { status: 404, .. })));

        // Rate limit exhausted -> 429
        let err = client.request_json(Method::GET, "/v1/state", None).await;
        assert!(matches!(err, Err(ClientError::Http { status: 429, .. })));

        let _ = shutdown_tx.send(true);
        let _ = server_handle.await?;
        Ok(())
    }

    #[tokio::test]
    async fn client_streams_sse_events() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let sock_path = dir.path().join("st.sock");
        let listener = bind_unix_socket(&sock_path)?;

        let state = Arc::new(Mutex::new(DaemonState::new(
            GameState::new(),
            RateLimiter::new(10.0, 0.0),
        )));
        let storage = Arc::new(Mutex::new(crate::daemon::storage::Storage::open_in_memory()?));
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let ctx = AppContext {
            state,
            storage,
            events_tx: events_tx.clone(),
        };
        let sock_for_task = sock_path.clone();
        let server_handle =
            tokio::spawn(async move { serve_unix(listener, &sock_for_task, ctx, shutdown_rx).await });

        let client = UnixClient::new(sock_path);
        let tx_clone = events_tx.clone();
        let emitter = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let _ = tx_clone.send(FactoryEvent::Commit {
                delta_ships: 1.0,
                ships: 1.0,
            });
            let _ = tx_clone.send(FactoryEvent::Purchase {
                kind: "component".to_owned(),
                id: "01_linter".to_owned(),
                count: 1,
                cost: 15,
            });
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let _ = shutdown_tx.send(true);
        });

        let mut received = Vec::new();
        let stream_task = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            client.stream_events(|raw| {
                received.push(raw.to_owned());
                if received.len() >= 2 {
                    return Err(ClientError::InvalidInput("stop".to_owned()));
                }
                Ok(())
            }),
        )
        .await?;
        assert!(matches!(stream_task, Err(ClientError::InvalidInput(msg)) if msg == "stop"));
        emitter.await?;
        let _ = server_handle.await?;

        assert_eq!(received.len(), 2);
        let ev0: FactoryEvent = serde_json::from_str(&received[0])?;
        assert!(matches!(ev0, FactoryEvent::Commit { delta_ships: 1.0, .. }));
        let ev1: FactoryEvent = serde_json::from_str(&received[1])?;
        assert!(matches!(ev1, FactoryEvent::Purchase { cost: 15, .. }));
        Ok(())
    }
}
