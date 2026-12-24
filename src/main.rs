mod client;
mod daemon;
mod domain;
mod mcp;
mod tui;

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tracing::error;
use tracing_subscriber::EnvFilter;

use crate::client::UnixClient;

#[derive(Debug, Parser)]
#[command(name = "st", version, about = "Software Tycoon CLI")]
struct Cli {
    /// Override Unix domain socket path.
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    /// Output machine-readable JSON (NDJSON for streaming commands).
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the background factory daemon over a Unix domain socket.
    Daemon {
        /// Override SQLite database path.
        #[arg(long)]
        db: Option<PathBuf>,
    },
    /// Run the interactive terminal dashboard and manual control UI.
    Tui,
    /// Run the MCP (Model Context Protocol) JSON-RPC 2.0 server over stdio.
    Mcp,
    /// Show current factory state, pipeline throughput, and active incidents.
    Status,
    /// Manually commit and ship software (consumes 1 rate-limit token).
    Commit,
    /// Buy one or more factory components.
    Buy {
        /// Component ID (e.g. 01_linter, 02_ci_runner).
        id: String,
        /// Number of components to buy (default: 1).
        #[arg(default_value_t = 1)]
        count: u32,
    },
    /// Buy a factory upgrade.
    Upgrade {
        /// Upgrade ID (e.g. upg_fast_commit, upg_build_cache).
        id: String,
    },
    /// Attempt to resolve an active incident.
    Hotfix {
        /// Active incident ID (e.g. inc_1).
        incident_id: String,
        /// Mitigation action (e.g. clear_cache, rollback, rerun_tests).
        action: String,
    },
    /// Subscribe to real-time factory events via SSE.
    Events {
        /// Keep the connection open and stream events as they arrive.
        #[arg(long)]
        stream: bool,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    if !matches!(cli.command, Commands::Tui) {
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(io::stderr)
            .init();
    }

    let json = cli.json;
    let client = UnixClient::from_optional_path(cli.socket.clone());

    match cli.command {
        Commands::Daemon { db } => match daemon::run(cli.socket, db).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                error!("Fatal error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Tui => match tui::run(&client).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Mcp => match mcp::run(&client).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                error!("MCP server error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Status => finish_client(client::cli::run_status(&client, json).await),
        Commands::Commit => finish_client(client::cli::run_commit(&client, json).await),
        Commands::Buy { id, count } => {
            finish_client(client::cli::run_buy(&client, &id, count, json).await)
        }
        Commands::Upgrade { id } => {
            finish_client(client::cli::run_upgrade(&client, &id, json).await)
        }
        Commands::Hotfix {
            incident_id,
            action,
        } => finish_client(client::cli::run_hotfix(&client, &incident_id, &action, json).await),
        Commands::Events { stream } => {
            finish_client(client::cli::run_events(&client, stream, json).await)
        }
    }
}

fn finish_client(result: Result<(), client::ClientError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
