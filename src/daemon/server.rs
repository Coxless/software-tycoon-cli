use std::convert::Infallible;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::net::UnixListener;
use tokio::sync::{Mutex, broadcast, watch};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tracing::info;

use crate::daemon::game_loop::{DaemonState, FactoryEvent};
use crate::domain::economy::{
    DomainError, apply_commit, build_snapshot, buy_component, buy_upgrade, resolve_incident,
};

pub const MAX_BODY_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub struct AppContext {
    pub state: Arc<Mutex<DaemonState>>,
    pub events_tx: broadcast::Sender<FactoryEvent>,
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    error: String,
}

#[derive(Debug, Serialize)]
struct CommitResponse {
    delta_ships: f64,
    ships: f64,
    total_ships: f64,
}

#[derive(Debug, Deserialize)]
struct BuyComponentRequest {
    #[serde(default = "default_buy_count")]
    count: u32,
}

fn default_buy_count() -> u32 {
    1
}

#[derive(Debug, Serialize)]
struct BuyResponse {
    id: String,
    count: u32,
    cost: u64,
    ships_remaining: f64,
}

#[derive(Debug, Deserialize)]
struct ResolveIncidentRequest {
    action: String,
}

#[derive(Debug, Serialize)]
struct ResolveIncidentResponse {
    incident_id: String,
    action: String,
    resolved: bool,
    message: String,
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(ErrorBody {
            error: message.into(),
        }),
    )
        .into_response()
}

fn map_domain_error(err: DomainError) -> Response {
    let status = match err {
        DomainError::UnknownComponent(_)
        | DomainError::UnknownUpgrade(_)
        | DomainError::InvalidCount
        | DomainError::CostOverflow(_)
        | DomainError::InvalidIncidentAction(_) => StatusCode::BAD_REQUEST,
        DomainError::IncidentNotFound(_) => StatusCode::NOT_FOUND,
        DomainError::InsufficientShips { .. } | DomainError::UpgradeAlreadyPurchased(_) => {
            StatusCode::CONFLICT
        }
    };
    json_error(status, err.to_string())
}

fn try_consume_token(guard: &mut DaemonState) -> Option<Response> {
    if guard.rate_limiter.try_consume(1.0) {
        None
    } else {
        Some(json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate limit exceeded; retry after refill or subscribe to /v1/events/stream",
        ))
    }
}

async fn get_state(State(ctx): State<AppContext>) -> Response {
    let mut guard = ctx.state.lock().await;
    if let Some(resp) = try_consume_token(&mut guard) {
        return resp;
    }
    let rl = guard.rate_limiter.snapshot();
    let snapshot = build_snapshot(&guard.game, rl);
    (StatusCode::OK, Json(snapshot)).into_response()
}

async fn post_commit(State(ctx): State<AppContext>) -> Response {
    let (delta, ships, total_ships) = {
        let mut guard = ctx.state.lock().await;
        if let Some(resp) = try_consume_token(&mut guard) {
            return resp;
        }
        let delta = apply_commit(&mut guard.game);
        (delta, guard.game.ships, guard.game.total_ships)
    };
    let _ = ctx.events_tx.send(FactoryEvent::Commit {
        delta_ships: delta,
        ships,
    });
    (
        StatusCode::OK,
        Json(CommitResponse {
            delta_ships: delta,
            ships,
            total_ships,
        }),
    )
        .into_response()
}

async fn post_buy_component(
    State(ctx): State<AppContext>,
    AxumPath(id): AxumPath<String>,
    body: Result<Json<BuyComponentRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let req = match body {
        Ok(Json(req)) => req,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, format!("invalid json: {err}")),
    };

    let (cost, ships_remaining) = {
        let mut guard = ctx.state.lock().await;
        if let Some(resp) = try_consume_token(&mut guard) {
            return resp;
        }
        match buy_component(&mut guard.game, &id, req.count) {
            Ok(cost) => (cost, guard.game.ships),
            Err(err) => return map_domain_error(err),
        }
    };

    let _ = ctx.events_tx.send(FactoryEvent::Purchase {
        kind: "component".to_owned(),
        id: id.clone(),
        count: req.count,
        cost,
    });

    (
        StatusCode::OK,
        Json(BuyResponse {
            id,
            count: req.count,
            cost,
            ships_remaining,
        }),
    )
        .into_response()
}

async fn post_buy_upgrade(
    State(ctx): State<AppContext>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let (cost, ships_remaining) = {
        let mut guard = ctx.state.lock().await;
        if let Some(resp) = try_consume_token(&mut guard) {
            return resp;
        }
        match buy_upgrade(&mut guard.game, &id) {
            Ok(cost) => (cost, guard.game.ships),
            Err(err) => return map_domain_error(err),
        }
    };

    let _ = ctx.events_tx.send(FactoryEvent::Purchase {
        kind: "upgrade".to_owned(),
        id: id.clone(),
        count: 1,
        cost,
    });

    (
        StatusCode::OK,
        Json(BuyResponse {
            id,
            count: 1,
            cost,
            ships_remaining,
        }),
    )
        .into_response()
}

async fn post_resolve_incident(
    State(ctx): State<AppContext>,
    AxumPath(id): AxumPath<String>,
    body: Result<Json<ResolveIncidentRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let req = match body {
        Ok(Json(req)) => req,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, format!("invalid json: {err}")),
    };

    let outcome = {
        let mut guard = ctx.state.lock().await;
        if let Some(resp) = try_consume_token(&mut guard) {
            return resp;
        }
        match resolve_incident(&mut guard.game, &id, &req.action) {
            Ok(outcome) => outcome,
            Err(err) => return map_domain_error(err),
        }
    };

    if outcome.resolved {
        let _ = ctx.events_tx.send(FactoryEvent::IncidentResolved {
            id: outcome.incident_id.clone(),
            action: outcome.action.clone(),
            auto: false,
        });
    }

    (
        StatusCode::OK,
        Json(ResolveIncidentResponse {
            incident_id: outcome.incident_id,
            action: outcome.action,
            resolved: outcome.resolved,
            message: outcome.message,
        }),
    )
        .into_response()
}

async fn get_events_stream(
    State(ctx): State<AppContext>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let rx = ctx.events_tx.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|msg| match msg {
        Ok(event) => serde_json::to_string(&event)
            .ok()
            .map(|data| Ok(Event::default().data(data))),
        Err(_) => None,
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

pub fn build_router(ctx: AppContext) -> Router {
    Router::new()
        .route("/v1/state", get(get_state))
        .route("/v1/commit", post(post_commit))
        .route("/v1/components/{id}/buy", post(post_buy_component))
        .route("/v1/upgrades/{id}/buy", post(post_buy_upgrade))
        .route("/v1/incidents/{id}/resolve", post(post_resolve_incident))
        .route("/v1/events/stream", get(get_events_stream))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(ctx)
}

pub fn bind_unix_socket(socket_path: &Path) -> std::io::Result<UnixListener> {
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }

    if socket_path.exists() {
        // Check if another daemon is already actively listening.
        if std::os::unix::net::UnixStream::connect(socket_path).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("daemon is already listening on {}", socket_path.display()),
            ));
        }
        fs::remove_file(socket_path)?;
    }

    let listener = UnixListener::bind(socket_path)?;
    info!("Listening on Unix socket {}", socket_path.display());
    Ok(listener)
}

pub async fn serve_unix(
    listener: UnixListener,
    socket_path: &Path,
    ctx: AppContext,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let app = build_router(ctx);
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.changed().await;
        })
        .await;

    if socket_path.exists() {
        let _ = fs::remove_file(socket_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::rate_limit::RateLimiter;
    use crate::domain::GameState;
    use http_body_util::BodyExt;
    use hyper::body::Incoming;
    use hyper::{Method, Request};
    use hyper_util::rt::TokioIo;
    use tokio::net::UnixStream;

    async fn send_unix(
        socket_path: &Path,
        method: Method,
        uri: &str,
        body: Option<&str>,
    ) -> Result<(StatusCode, serde_json::Value), Box<dyn std::error::Error>> {
        let stream = UnixStream::connect(socket_path).await?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json");
        let req = builder.body(body.unwrap_or("").to_owned())?;
        let res: hyper::Response<Incoming> = sender.send_request(req).await?;
        let status = StatusCode::from_u16(res.status().as_u16())?;
        let bytes = res.into_body().collect().await?.to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes)?;
        Ok((status, json))
    }

    #[tokio::test]
    async fn unix_socket_api_endpoints_and_errors() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let sock_path = dir.path().join("st.sock");
        let listener = bind_unix_socket(&sock_path)?;

        let mut game = GameState::new();
        game.ships = 20.0;
        let state = Arc::new(Mutex::new(DaemonState::new(
            game,
            RateLimiter::new(10.0, 0.0),
        )));
        let (events_tx, _) = broadcast::channel(32);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let ctx = AppContext { state, events_tx };
        let sock_for_task = sock_path.clone();
        let server_handle =
            tokio::spawn(async move { serve_unix(listener, &sock_for_task, ctx, shutdown_rx).await });

        let (st, json) = send_unix(&sock_path, Method::GET, "/v1/state", None).await?;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(json["rate_limit"]["tokens"], 9);

        let (st, json) = send_unix(&sock_path, Method::POST, "/v1/commit", None).await?;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(json["delta_ships"], 1.0);

        let (st, _) = send_unix(
            &sock_path,
            Method::POST,
            "/v1/components/01_linter/buy",
            Some(r#"{"count":0}"#),
        )
        .await?;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _) = send_unix(
            &sock_path,
            Method::POST,
            "/v1/components/04_coding_agent/buy",
            Some(r#"{"count":1}"#),
        )
        .await?;
        assert_eq!(st, StatusCode::CONFLICT);

        let (st, json) = send_unix(
            &sock_path,
            Method::POST,
            "/v1/components/01_linter/buy",
            Some(r#"{"count":1}"#),
        )
        .await?;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(json["cost"], 15);

        let (st, _) = send_unix(
            &sock_path,
            Method::POST,
            "/v1/incidents/inc_missing/resolve",
            Some(r#"{"action":"clear_cache"}"#),
        )
        .await?;
        assert_eq!(st, StatusCode::NOT_FOUND);

        let (st, _) = send_unix(
            &sock_path,
            Method::POST,
            "/v1/incidents/inc_missing/resolve",
            Some(r#"{"action":"bad_action"}"#),
        )
        .await?;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // Drain remaining 3 tokens then expect 429 Too Many Requests.
        for _ in 0..3 {
            let (st, _) = send_unix(&sock_path, Method::GET, "/v1/state", None).await?;
            assert_eq!(st, StatusCode::OK);
        }
        let (st, _) = send_unix(&sock_path, Method::GET, "/v1/state", None).await?;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);

        let _ = shutdown_tx.send(true);
        let _ = server_handle.await?;
        assert!(!sock_path.exists());
        Ok(())
    }
}
