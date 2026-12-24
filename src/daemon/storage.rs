use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;

use crate::daemon::ensure_private_parent_dir;
use crate::domain::GameState;
use crate::domain::state::HistoryPoint;

pub const SCHEMA_VERSION: i64 = 1;
pub const MAX_HISTORY_ROWS: usize = 2000;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported save schema version: found {found}, expected {expected}")]
    SchemaVersionMismatch { found: i64, expected: i64 },
}

pub struct Storage {
    conn: Connection,
}

impl Storage {
    pub fn open(db_path: &Path) -> Result<Self, StorageError> {
        ensure_private_parent_dir(db_path)?;
        let conn = Connection::open(db_path)?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, StorageError> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS game_state (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 schema_version INTEGER NOT NULL,
                 payload TEXT NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS metrics_history (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 ts INTEGER NOT NULL,
                 elapsed_secs REAL NOT NULL,
                 total_ships REAL NOT NULL,
                 ships REAL NOT NULL,
                 effective_sps REAL NOT NULL,
                 incident_count INTEGER NOT NULL
             );",
        )?;
        Ok(Self { conn })
    }

    #[cfg(test)]
    pub fn journal_mode(&self) -> Result<String, StorageError> {
        let mode: String = self
            .conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))?;
        Ok(mode)
    }

    pub fn save(&mut self, state: &GameState) -> Result<(), StorageError> {
        let payload = serde_json::to_string(state)?;
        let updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO game_state (id, schema_version, payload, updated_at)
             VALUES (1, ?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET
                 schema_version = excluded.schema_version,
                 payload = excluded.payload,
                 updated_at = excluded.updated_at",
            params![SCHEMA_VERSION, payload, updated_at],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn load(&self) -> Result<Option<GameState>, StorageError> {
        let row: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT schema_version, payload FROM game_state WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        match row {
            None => Ok(None),
            Some((version, _)) if version != SCHEMA_VERSION => {
                Err(StorageError::SchemaVersionMismatch {
                    found: version,
                    expected: SCHEMA_VERSION,
                })
            }
            Some((_, payload)) => {
                let mut state: GameState = serde_json::from_str(&payload)?;
                state.sanitize();
                Ok(Some(state))
            }
        }
    }

    pub fn record_history(&mut self, point: &HistoryPoint) -> Result<(), StorageError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO metrics_history (ts, elapsed_secs, total_ships, ships, effective_sps, incident_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                point.ts,
                point.elapsed_secs,
                point.total_ships,
                point.ships,
                point.effective_sps,
                i64::from(point.incident_count),
            ],
        )?;
        tx.execute(
            "DELETE FROM metrics_history
             WHERE id NOT IN (
                 SELECT id FROM metrics_history ORDER BY id DESC LIMIT ?1
             )",
            params![MAX_HISTORY_ROWS as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn load_history(&self, limit: usize) -> Result<Vec<HistoryPoint>, StorageError> {
        let bounded = limit.clamp(1, MAX_HISTORY_ROWS) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT ts, elapsed_secs, total_ships, ships, effective_sps, incident_count
             FROM (
                 SELECT id, ts, elapsed_secs, total_ships, ships, effective_sps, incident_count
                 FROM metrics_history
                 ORDER BY id DESC
                 LIMIT ?1
             )
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![bounded], |row| {
            let inc_raw: i64 = row.get(5)?;
            Ok(HistoryPoint {
                ts: row.get(0)?,
                elapsed_secs: row.get(1)?,
                total_ships: row.get(2)?,
                ships: row.get(3)?,
                effective_sps: row.get(4)?,
                incident_count: u32::try_from(inc_raw.max(0)).unwrap_or(0),
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wal_mode_enabled_and_state_roundtrips() {
        let dir = tempfile::tempdir();
        assert!(dir.is_ok());
        let Ok(dir) = dir else {
            return;
        };
        let db_path = dir.path().join("state.db");
        let mut storage = match Storage::open(&db_path) {
            Ok(s) => s,
            Err(e) => panic!("failed to open db: {e}"),
        };
        let mode = match storage.journal_mode() {
            Ok(m) => m,
            Err(e) => panic!("failed to query journal_mode: {e}"),
        };
        assert_eq!(mode, "wal");

        let mut state = GameState::new();
        state.ships = 123.5;
        state.total_ships = 456.75;
        state.components.insert("01_linter".to_owned(), 3);
        assert!(storage.save(&state).is_ok());
        drop(storage);

        let reopened = match Storage::open(&db_path) {
            Ok(s) => s,
            Err(e) => panic!("failed to reopen db: {e}"),
        };
        let loaded = match reopened.load() {
            Ok(Some(s)) => s,
            other => panic!("unexpected load result: {other:?}"),
        };
        assert!((loaded.ships - 123.5).abs() < 1e-9);
        assert!((loaded.total_ships - 456.75).abs() < 1e-9);
        assert_eq!(loaded.owned("01_linter"), 3);
    }

    #[test]
    fn sanitize_normalizes_invalid_state_and_relative_parent_dir_succeeds()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::domain::incidents::{Incident, IncidentKind, MAX_ACTIVE_INCIDENTS};
        use crate::domain::state::{LogEntry, MAX_LOG_ENTRIES};

        ensure_private_parent_dir(Path::new("state.db"))?;

        let mut state = GameState::new();
        state.ships = -10.0;
        state.total_ships = f64::NAN;
        state.build_queue = f64::INFINITY;
        state.elapsed_secs = -1.0;
        for i in 0..(MAX_LOG_ENTRIES + 5) {
            state.recent_logs.push_back(LogEntry {
                tick: i as u64,
                level: "info".to_owned(),
                message: format!("log {i}"),
            });
        }
        for i in 0..(MAX_ACTIVE_INCIDENTS + 2) {
            state
                .active_incidents
                .push(Incident::new(0x1_0000 + i as u64, IncidentKind::FlakyTest, 0));
        }

        state.sanitize();
        assert_eq!(state.ships, 0.0);
        assert_eq!(state.total_ships, 0.0);
        assert_eq!(state.build_queue, 0.0);
        assert_eq!(state.elapsed_secs, 0.0);
        assert_eq!(state.recent_logs.len(), MAX_LOG_ENTRIES);
        assert_eq!(state.active_incidents.len(), MAX_ACTIVE_INCIDENTS);
        assert_eq!(state.active_incidents[0].id, "inc_10000");
        Ok(())
    }

    #[test]
    fn history_roundtrips_in_chronological_order() -> Result<(), Box<dyn std::error::Error>> {
        let mut storage = Storage::open_in_memory()?;
        for i in 0..5u32 {
            storage.record_history(&HistoryPoint {
                ts: 1_700_000_000 + i64::from(i),
                elapsed_secs: f64::from(i) * 5.0,
                total_ships: f64::from(i) * 100.0,
                ships: f64::from(i) * 50.0,
                effective_sps: f64::from(i) * 10.0,
                incident_count: i % 2,
            })?;
        }
        let points = storage.load_history(3)?;
        assert_eq!(points.len(), 3);
        assert!((points[0].elapsed_secs - 10.0).abs() < 1e-9);
        assert!((points[2].total_ships - 400.0).abs() < 1e-9);
        Ok(())
    }
}
