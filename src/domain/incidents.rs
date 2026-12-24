use serde::{Deserialize, Serialize};

use crate::domain::state::GameState;

pub const MAX_ACTIVE_INCIDENTS: usize = 3;
pub const INCIDENT_SPAWN_PROB_PER_SEC: f64 = 0.014;
pub const INCIDENT_GRACE_MIN_COMPONENTS: u32 = 3;
pub const INCIDENT_GRACE_MIN_TOTAL_SHIPS: f64 = 100.0;
pub const INCIDENT_ACTIONS: &[&str] = &["clear_cache", "rollback", "rerun_tests"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warn,
    Critical,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentKind {
    FlakyTest,
    BreakingChange,
    CacheCorruption,
}

impl IncidentKind {
    pub fn best_action(self) -> &'static str {
        match self {
            Self::FlakyTest => "rerun_tests",
            Self::BreakingChange => "rollback",
            Self::CacheCorruption => "clear_cache",
        }
    }

    pub fn severity(self) -> Severity {
        match self {
            Self::FlakyTest => Severity::Warn,
            Self::BreakingChange => Severity::Critical,
            Self::CacheCorruption => Severity::Warn,
        }
    }

    pub fn base_penalty(self) -> f64 {
        match self {
            Self::FlakyTest => 0.25,
            Self::BreakingChange => 0.50,
            Self::CacheCorruption => 0.30,
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::FlakyTest => "CI Queue Saturation / Flaky Test Detected",
            Self::BreakingChange => "Dependency Breaking Change Failed Production Build",
            Self::CacheCorruption => "Build Cache Checksum Mismatch / Poisoned Artifact",
        }
    }

    pub fn log_detail(self, incident_id: &str) -> String {
        match self {
            Self::FlakyTest => format!(
                "[{incident_id}] WARN ci-runner: test suite `integration::deploy_pipeline` timed out on attempt 1/3.\n\
                 Non-deterministic socket race observed in mock registry. Suggested action: rerun_tests."
            ),
            Self::BreakingChange => format!(
                "[{incident_id}] CRIT build: crate `core-runtime v4.0.0` removed deprecated trait `ShipHook`.\n\
                 error[E0405]: cannot find trait `ShipHook` in this scope. Recent lockfile bump suspected. Suggested action: rollback."
            ),
            Self::CacheCorruption => format!(
                "[{incident_id}] WARN cache-daemon: sha256 mismatch on layer `/cache/cargo-target/deps-rel.tar`.\n\
                 Linker aborted with truncated archive EOF. Suggested action: clear_cache."
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Incident {
    pub id: String,
    pub kind: IncidentKind,
    pub severity: Severity,
    pub summary: String,
    pub log_detail: String,
    pub actions: Vec<String>,
    pub best_action: String,
    pub spawned_at_tick: u64,
}

impl Incident {
    pub fn new(seq: u64, kind: IncidentKind, spawned_at_tick: u64) -> Self {
        let id = format!("inc_{seq:04x}");
        let log_detail = kind.log_detail(&id);
        Self {
            id,
            kind,
            severity: kind.severity(),
            summary: kind.summary().to_owned(),
            log_detail,
            actions: INCIDENT_ACTIONS.iter().map(|s| (*s).to_owned()).collect(),
            best_action: kind.best_action().to_owned(),
            spawned_at_tick,
        }
    }
}

pub fn is_valid_action(action: &str) -> bool {
    INCIDENT_ACTIONS.contains(&action)
}

/// Spawns an incident deterministically if below capacity and factory has started producing.
pub fn maybe_spawn_incident(state: &mut GameState, dt_secs: f64) -> Option<Incident> {
    if state.active_incidents.len() >= MAX_ACTIVE_INCIDENTS {
        return None;
    }
    // Avoid punishing brand-new factories during the initial onboarding phase.
    let total_owned: u32 = state.components.values().copied().fold(0u32, u32::saturating_add);
    if total_owned < INCIDENT_GRACE_MIN_COMPONENTS
        && state.total_ships < INCIDENT_GRACE_MIN_TOTAL_SHIPS
    {
        return None;
    }

    let prob = (INCIDENT_SPAWN_PROB_PER_SEC * dt_secs).clamp(0.0, 1.0);
    if state.next_rand_f64() >= prob {
        return None;
    }

    let kind = match state.next_rand_u64() % 3 {
        0 => IncidentKind::FlakyTest,
        1 => IncidentKind::BreakingChange,
        _ => IncidentKind::CacheCorruption,
    };
    let seq = state.next_incident_seq;
    state.next_incident_seq = state.next_incident_seq.saturating_add(1);

    let incident = Incident::new(seq, kind, state.tick_count);
    state.push_log(incident.severity.as_str(), format!("Incident {} spawned: {}", incident.id, incident.summary));
    state.active_incidents.push(incident.clone());
    Some(incident)
}

/// Attempts automatic recovery using `06_self_healing` components.
pub fn maybe_auto_recover(state: &mut GameState, dt_secs: f64, auto_recovery_rate: f64) -> Vec<String> {
    if auto_recovery_rate <= 0.0 || state.active_incidents.is_empty() {
        return Vec::new();
    }
    let prob = (auto_recovery_rate * dt_secs).clamp(0.0, 1.0);
    if state.next_rand_f64() >= prob {
        return Vec::new();
    }
    let removed = state.active_incidents.remove(0);
    state.push_log(
        "info",
        format!(
            "Self-Healing Factory auto-resolved {} with {}",
            removed.id, removed.best_action
        ),
    );
    vec![removed.id]
}
