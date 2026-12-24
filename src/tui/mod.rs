pub mod app;
pub mod view;

use std::io::{self, Stdout};
use std::sync::Once;
use std::time::Duration;

use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use hyper::Method;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::time::Instant;

use crate::client::{ClientError, UnixClient, encode_path_segment};
use crate::domain::state::{HistoryPoint, StateSnapshot};
use crate::tui::app::{App, FocusPanel};

pub const REFRESH_INTERVAL_MS: u64 = 1000;
pub const HISTORY_REFRESH_EVERY: u32 = 5;
pub const INPUT_POLL_MS: u64 = 50;

static PANIC_HOOK_ONCE: Once = Once::new();

#[derive(Debug, Error)]
pub enum TuiError {
    #[error("terminal io error: {0}")]
    Io(#[from] io::Error),
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
}

fn install_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            prev_hook(info);
        }));
    });
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self, TuiError> {
        install_panic_hook();
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(TuiError::Io(err));
        }
        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(err) => {
                restore_terminal();
                Err(TuiError::Io(err))
            }
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

pub async fn run(client: &UnixClient) -> Result<(), TuiError> {
    let mut guard = TerminalGuard::enter()?;
    let mut app = App::new();

    // Initial fetch before entering the main loop.
    refresh_state(client, &mut app).await;
    refresh_history(client, &mut app).await;
    let mut refresh_count: u32 = 0;
    let mut next_refresh = Instant::now() + Duration::from_millis(REFRESH_INTERVAL_MS);
    let mut force_refresh = false;

    loop {
        guard.terminal.draw(|frame| view::render(frame, &app))?;

        if event::poll(Duration::from_millis(INPUT_POLL_MS))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            handle_key(client, &mut app, key, &mut force_refresh).await;
        }

        if app.should_quit {
            break;
        }

        if force_refresh || Instant::now() >= next_refresh {
            refresh_state(client, &mut app).await;
            refresh_count = refresh_count.saturating_add(1);
            if refresh_count.is_multiple_of(HISTORY_REFRESH_EVERY) {
                refresh_history(client, &mut app).await;
            }
            force_refresh = false;
            next_refresh = Instant::now() + Duration::from_millis(REFRESH_INTERVAL_MS);
        }
    }

    Ok(())
}

async fn refresh_history(client: &UnixClient, app: &mut App) {
    if let Ok(value) = client
        .request_json(Method::GET, "/v1/history?limit=120", None)
        .await
        && let Some(raw_points) = value.get("points").cloned()
        && let Ok(points) = serde_json::from_value::<Vec<HistoryPoint>>(raw_points)
    {
        app.set_ship_history(&points);
    }
}

async fn refresh_state(client: &UnixClient, app: &mut App) {
    match client.request_json(Method::GET, "/v1/state", None).await {
        Ok(value) => match serde_json::from_value::<StateSnapshot>(value) {
            Ok(snap) => {
                app.apply_snapshot(snap);
            }
            Err(err) => {
                app.set_status(format!("Failed to parse state: {err}"));
            }
        },
        Err(ClientError::Http { status: 429, .. }) => {
            app.set_status("Rate limit reached; waiting for token refill...");
        }
        Err(ClientError::DaemonUnavailable { .. }) => {
            app.set_offline("Daemon offline (start `st daemon`)");
        }
        Err(err) => {
            app.set_status(format!("Refresh failed: {err}"));
        }
    }
}

async fn handle_key(
    client: &UnixClient,
    app: &mut App,
    key: KeyEvent,
    force_refresh: &mut bool,
) {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.should_quit = true;
        return;
    }

    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
        KeyCode::Tab => app.next_focus(),
        KeyCode::BackTab => app.prev_focus(),
        KeyCode::Char('1') => app.set_focus(FocusPanel::Components),
        KeyCode::Char('2') => app.set_focus(FocusPanel::Upgrades),
        KeyCode::Char('3') => app.set_focus(FocusPanel::Incidents),
        KeyCode::Up | KeyCode::Char('k') => app.move_up(),
        KeyCode::Down | KeyCode::Char('j') => app.move_down(),
        KeyCode::Left | KeyCode::Char('h') => app.prev_action(),
        KeyCode::Right | KeyCode::Char('l') => app.next_action(),
        KeyCode::Char('r') => {
            *force_refresh = true;
            app.set_status("Refreshing state...");
        }
        KeyCode::Char(' ') | KeyCode::Char('c') => {
            do_commit(client, app).await;
        }
        KeyCode::Char('b') | KeyCode::Enter => {
            do_primary_action(client, app, force_refresh).await;
        }
        _ => {}
    }
}

async fn do_commit(client: &UnixClient, app: &mut App) {
    match client.request_json(Method::POST, "/v1/commit", None).await {
        Ok(value) => {
            let delta = value
                .get("delta_ships")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let ships = value.get("ships").and_then(Value::as_f64).unwrap_or(0.0);
            let total = value
                .get("total_ships")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            app.apply_commit_delta(delta, ships, total);
        }
        Err(err) => {
            app.push_log("tui", "warn", format!("Commit failed: {err}"));
            app.set_status(format!("Commit failed: {err}"));
        }
    }
}

async fn do_primary_action(client: &UnixClient, app: &mut App, force_refresh: &mut bool) {
    match app.focus {
        FocusPanel::Components => {
            let Some(id) = app.selected_component_id().map(str::to_owned) else {
                return;
            };
            let encoded = match encode_path_segment(&id) {
                Ok(val) => val,
                Err(err) => {
                    app.set_status(err.to_string());
                    return;
                }
            };
            let path = format!("/v1/components/{encoded}/buy");
            match client
                .request_json(Method::POST, &path, Some(&json!({ "count": 1 })))
                .await
            {
                Ok(value) => {
                    let cost = value.get("cost").and_then(Value::as_u64).unwrap_or(0);
                    let msg = format!("Bought 1x {id} for {cost} ships");
                    app.push_log("tui", "info", &msg);
                    app.set_status(msg);
                    *force_refresh = true;
                }
                Err(err) => {
                    app.push_log("tui", "warn", format!("Buy failed: {err}"));
                    app.set_status(format!("Buy failed: {err}"));
                }
            }
        }
        FocusPanel::Upgrades => {
            let Some(id) = app.selected_upgrade_id().map(str::to_owned) else {
                return;
            };
            let encoded = match encode_path_segment(&id) {
                Ok(val) => val,
                Err(err) => {
                    app.set_status(err.to_string());
                    return;
                }
            };
            let path = format!("/v1/upgrades/{encoded}/buy");
            match client.request_json(Method::POST, &path, None).await {
                Ok(value) => {
                    let cost = value.get("cost").and_then(Value::as_u64).unwrap_or(0);
                    let msg = format!("Upgraded {id} for {cost} ships");
                    app.push_log("tui", "info", &msg);
                    app.set_status(msg);
                    *force_refresh = true;
                }
                Err(err) => {
                    app.push_log("tui", "warn", format!("Upgrade failed: {err}"));
                    app.set_status(format!("Upgrade failed: {err}"));
                }
            }
        }
        FocusPanel::Incidents => {
            let Some((inc_id, action)) = app
                .selected_incident_and_action()
                .map(|(i, a)| (i.to_owned(), a.to_owned()))
            else {
                return;
            };
            let encoded = match encode_path_segment(&inc_id) {
                Ok(val) => val,
                Err(err) => {
                    app.set_status(err.to_string());
                    return;
                }
            };
            let path = format!("/v1/incidents/{encoded}/resolve");
            match client
                .request_json(Method::POST, &path, Some(&json!({ "action": action })))
                .await
            {
                Ok(value) => {
                    let resolved = value
                        .get("resolved")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let message = value
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let level = if resolved { "info" } else { "warn" };
                    let tag = if resolved { "RESOLVED" } else { "FAILED" };
                    let summary = format!("[{tag}] {inc_id} ({action}): {message}");
                    app.push_log("tui", level, &summary);
                    app.set_status(summary);
                    *force_refresh = true;
                }
                Err(err) => {
                    app.push_log("tui", "warn", format!("Hotfix failed: {err}"));
                    app.set_status(format!("Hotfix failed: {err}"));
                }
            }
        }
    }
}
