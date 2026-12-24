pub mod game_loop;
pub mod rate_limit;
pub mod server;
pub mod storage;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use thiserror::Error;
use tokio::sync::{Mutex, broadcast, watch};
use tracing::info;

use crate::daemon::game_loop::{DaemonState, EVENT_CHANNEL_CAPACITY, run_game_loop};
use crate::daemon::rate_limit::RateLimiter;
use crate::daemon::server::{AppContext, bind_unix_socket, serve_mcp_http, serve_unix};
use crate::daemon::storage::{Storage, StorageError};
use crate::domain::GameState;

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub fn ensure_private_parent_dir(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

pub fn default_data_dir() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("software-tycoon");
    }
    if let Ok(home) = env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".local/share/software-tycoon");
    }
    PathBuf::from(".software-tycoon")
}

pub async fn run(
    socket_path: Option<PathBuf>,
    db_path: Option<PathBuf>,
    mcp_port: Option<u16>,
) -> Result<(), DaemonError> {
    let data_dir = default_data_dir();
    let socket_path = socket_path.unwrap_or_else(|| data_dir.join("st.sock"));
    let db_path = db_path.unwrap_or_else(|| data_dir.join("state.db"));

    let storage = Storage::open(&db_path)?;
    let initial_game = match storage.load()? {
        Some(loaded) => {
            info!("Loaded existing factory state (total_ships={:.2}).", loaded.total_ships);
            loaded
        }
        None => {
            info!("No existing save found; starting a new Software Factory.");
            GameState::new()
        }
    };

    let listener = bind_unix_socket(&socket_path)?;
    let shared_state = Arc::new(Mutex::new(DaemonState::new(
        initial_game,
        RateLimiter::default_factory(),
    )));
    let shared_storage = Arc::new(Mutex::new(storage));
    let (events_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let loop_handle = tokio::spawn(run_game_loop(
        Arc::clone(&shared_state),
        Arc::clone(&shared_storage),
        events_tx.clone(),
        shutdown_rx.clone(),
    ));

    let sig_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = sig_tx.send(true);
    });

    let ctx = AppContext {
        state: shared_state,
        storage: shared_storage,
        events_tx,
    };

    let mcp_handle = mcp_port.map(|port| {
        let mcp_ctx = ctx.clone();
        let mcp_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            if let Err(err) = serve_mcp_http(port, mcp_ctx, mcp_shutdown).await {
                tracing::error!("MCP HTTP server failed on port {port}: {err}");
            }
        })
    });

    let serve_result = serve_unix(listener, &socket_path, ctx, shutdown_rx).await;
    let _ = shutdown_tx.send(true);
    let _ = loop_handle.await;
    if let Some(handle) = mcp_handle {
        let _ = handle.await;
    }

    serve_result?;
    info!("Software Tycoon daemon exited cleanly.");
    Ok(())
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
