use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, broadcast, watch};
use tokio::time::{MissedTickBehavior, interval};
use tracing::{error, info, warn};

use crate::daemon::rate_limit::RateLimiter;
use crate::daemon::storage::Storage;
use crate::domain::GameState;
use crate::domain::economy::advance_tick;
use crate::domain::state::HistoryPoint;

pub const TICK_INTERVAL_MS: u64 = 100;
pub const SAVE_EVERY_TICKS: u64 = 50; // every 5 seconds
pub const EVENT_CHANNEL_CAPACITY: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FactoryEvent {
    Tick {
        tick: u64,
        ships: f64,
        effective_sps: f64,
        build_queue: f64,
    },
    Commit {
        delta_ships: f64,
        ships: f64,
    },
    Purchase {
        kind: String,
        id: String,
        count: u32,
        cost: u64,
    },
    IncidentSpawned {
        id: String,
        severity: String,
        summary: String,
    },
    IncidentResolved {
        id: String,
        action: String,
        auto: bool,
    },
}

pub struct DaemonState {
    pub game: GameState,
    pub rate_limiter: RateLimiter,
}

impl DaemonState {
    pub fn new(game: GameState, rate_limiter: RateLimiter) -> Self {
        Self { game, rate_limiter }
    }
}

pub async fn run_game_loop(
    state: Arc<Mutex<DaemonState>>,
    storage: Arc<Mutex<Storage>>,
    events_tx: broadcast::Sender<FactoryEvent>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut ticker = interval(Duration::from_millis(TICK_INTERVAL_MS));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let dt_secs = (TICK_INTERVAL_MS as f64) / 1000.0;
    let mut ticks_since_save: u64 = 0;

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    info!("Game loop received shutdown signal; flushing state to SQLite.");
                    let snapshot = state.lock().await.game.clone();
                    if let Err(err) = storage.lock().await.save(&snapshot) {
                        error!("Failed to persist final state on shutdown: {err}");
                    }
                    break;
                }
            }
            _ = ticker.tick() => {
                let (outcome, tick, ships, build_queue) = {
                    let mut guard = state.lock().await;
                    let outcome = advance_tick(&mut guard.game, dt_secs);
                    (outcome, guard.game.tick_count, guard.game.ships, guard.game.build_queue)
                };

                if let Some(inc) = outcome.spawned_incident {
                    let _ = events_tx.send(FactoryEvent::IncidentSpawned {
                        id: inc.id,
                        severity: inc.severity.as_str().to_owned(),
                        summary: inc.summary,
                    });
                }

                for resolved_id in outcome.auto_resolved_incidents {
                    let _ = events_tx.send(FactoryEvent::IncidentResolved {
                        id: resolved_id,
                        action: "self_healing".to_owned(),
                        auto: true,
                    });
                }

                // Emit periodic tick summaries once per second to keep SSE lightweight.
                if tick.is_multiple_of(10) {
                    let _ = events_tx.send(FactoryEvent::Tick {
                        tick,
                        ships,
                        effective_sps: outcome.metrics.effective_sps,
                        build_queue,
                    });
                }

                ticks_since_save = ticks_since_save.saturating_add(1);
                if ticks_since_save >= SAVE_EVERY_TICKS {
                    ticks_since_save = 0;
                    let snapshot = state.lock().await.game.clone();
                    let ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    let point = HistoryPoint {
                        ts,
                        elapsed_secs: snapshot.elapsed_secs,
                        total_ships: snapshot.total_ships,
                        ships: snapshot.ships,
                        effective_sps: outcome.metrics.effective_sps,
                        incident_count: u32::try_from(snapshot.active_incidents.len()).unwrap_or(0),
                    };
                    let mut store = storage.lock().await;
                    if let Err(err) = store.save(&snapshot) {
                        warn!("Periodic state save failed: {err}");
                    }
                    if let Err(err) = store.record_history(&point) {
                        warn!("Periodic history record failed: {err}");
                    }
                }
            }
        }
    }
}
