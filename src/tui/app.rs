use std::collections::VecDeque;

use crate::domain::state::{HistoryPoint, StateSnapshot};

pub const MAX_SPS_HISTORY: usize = 120;
pub const MAX_SHIP_HISTORY: usize = 120;
pub const MAX_LOG_LINES: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPanel {
    Components,
    Upgrades,
    Incidents,
}

impl FocusPanel {
    pub fn next(self) -> Self {
        match self {
            Self::Components => Self::Upgrades,
            Self::Upgrades => Self::Incidents,
            Self::Incidents => Self::Components,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Components => Self::Incidents,
            Self::Upgrades => Self::Components,
            Self::Incidents => Self::Upgrades,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LogLine {
    pub source: String,
    pub level: String,
    pub message: String,
}

pub struct App {
    pub snapshot: Option<StateSnapshot>,
    pub sps_history: VecDeque<f64>,
    pub ship_history: Vec<(f64, f64)>,
    pub logs: VecDeque<LogLine>,
    pub focus: FocusPanel,
    pub selected_component: usize,
    pub selected_upgrade: usize,
    pub selected_incident: usize,
    pub selected_action: usize,
    pub status_message: Option<String>,
    pub daemon_online: bool,
    pub should_quit: bool,
    last_seen_tick: Option<u64>,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    pub fn new() -> Self {
        let mut app = Self {
            snapshot: None,
            sps_history: VecDeque::with_capacity(MAX_SPS_HISTORY),
            ship_history: Vec::with_capacity(MAX_SHIP_HISTORY),
            logs: VecDeque::with_capacity(MAX_LOG_LINES),
            focus: FocusPanel::Components,
            selected_component: 0,
            selected_upgrade: 0,
            selected_incident: 0,
            selected_action: 0,
            status_message: Some("Connecting to daemon...".to_owned()),
            daemon_online: false,
            should_quit: false,
            last_seen_tick: None,
        };
        app.push_log("tui", "info", "Dashboard started. Press 'q' to quit.");
        app
    }

    pub fn apply_snapshot(&mut self, snap: StateSnapshot) {
        let sps = if snap.effective_sps.is_finite() {
            snap.effective_sps.max(0.0)
        } else {
            0.0
        };
        if self.sps_history.len() >= MAX_SPS_HISTORY {
            let _ = self.sps_history.pop_front();
        }
        self.sps_history.push_back(sps);

        // Append only new daemon log entries based on tick progression.
        let max_tick = snap.recent_logs.iter().map(|entry| entry.tick).max();
        match self.last_seen_tick {
            None => {
                for entry in &snap.recent_logs {
                    self.push_log("daemon", &entry.level, entry.message.clone());
                }
            }
            Some(prev_tick) => {
                for entry in &snap.recent_logs {
                    if entry.tick > prev_tick {
                        self.push_log("daemon", &entry.level, entry.message.clone());
                    }
                }
            }
        }
        if let Some(tick) = max_tick {
            self.last_seen_tick = Some(match self.last_seen_tick {
                Some(prev) => prev.max(tick),
                None => tick,
            });
        }

        self.snapshot = Some(snap);
        self.daemon_online = true;
        self.clamp_selections();
    }

    pub fn set_ship_history(&mut self, points: &[HistoryPoint]) {
        self.ship_history = points
            .iter()
            .filter(|p| p.elapsed_secs.is_finite() && p.total_ships.is_finite())
            .map(|p| (p.elapsed_secs.max(0.0), p.total_ships.max(0.0)))
            .collect();
        if self.ship_history.len() > MAX_SHIP_HISTORY {
            let drain_count = self.ship_history.len() - MAX_SHIP_HISTORY;
            self.ship_history.drain(0..drain_count);
        }
    }

    pub fn push_log(&mut self, source: &str, level: &str, message: impl Into<String>) {
        if self.logs.len() >= MAX_LOG_LINES {
            let _ = self.logs.pop_front();
        }
        self.logs.push_back(LogLine {
            source: source.to_owned(),
            level: level.to_owned(),
            message: message.into(),
        });
    }

    pub fn set_status(&mut self, message: impl Into<String>) {
        self.status_message = Some(message.into());
    }

    pub fn set_offline(&mut self, reason: impl Into<String>) {
        self.daemon_online = false;
        self.status_message = Some(reason.into());
    }

    pub fn apply_commit_delta(&mut self, delta: f64, ships: f64, total_ships: f64) {
        if let Some(snap) = &mut self.snapshot {
            if ships.is_finite() {
                snap.ships = ships.max(0.0);
            }
            if total_ships.is_finite() {
                snap.total_ships = total_ships.max(0.0);
            }
            snap.rate_limit.tokens = snap.rate_limit.tokens.saturating_sub(1);
        }
        self.push_log(
            "tui",
            "info",
            format!("Committed +{delta:.2} ships (total={total_ships:.2})"),
        );
        self.set_status(format!("Committed +{delta:.2} ships"));
    }

    pub fn next_focus(&mut self) {
        self.focus = self.focus.next();
    }

    pub fn prev_focus(&mut self) {
        self.focus = self.focus.prev();
    }

    pub fn set_focus(&mut self, panel: FocusPanel) {
        self.focus = panel;
    }

    pub fn move_up(&mut self) {
        match self.focus {
            FocusPanel::Components => {
                self.selected_component = self.selected_component.saturating_sub(1);
            }
            FocusPanel::Upgrades => {
                self.selected_upgrade = self.selected_upgrade.saturating_sub(1);
            }
            FocusPanel::Incidents => {
                let prev = self.selected_incident;
                self.selected_incident = self.selected_incident.saturating_sub(1);
                if self.selected_incident != prev {
                    self.selected_action = 0;
                }
            }
        }
    }

    pub fn move_down(&mut self) {
        let Some(snap) = &self.snapshot else {
            return;
        };
        match self.focus {
            FocusPanel::Components => {
                if !snap.components.is_empty() {
                    let max_idx = snap.components.len().saturating_sub(1);
                    self.selected_component = self.selected_component.saturating_add(1).min(max_idx);
                }
            }
            FocusPanel::Upgrades => {
                if !snap.upgrades.is_empty() {
                    let max_idx = snap.upgrades.len().saturating_sub(1);
                    self.selected_upgrade = self.selected_upgrade.saturating_add(1).min(max_idx);
                }
            }
            FocusPanel::Incidents => {
                if !snap.active_incidents.is_empty() {
                    let prev = self.selected_incident;
                    let max_idx = snap.active_incidents.len().saturating_sub(1);
                    self.selected_incident = self.selected_incident.saturating_add(1).min(max_idx);
                    if self.selected_incident != prev {
                        self.selected_action = 0;
                    }
                }
            }
        }
    }

    pub fn next_action(&mut self) {
        let Some(inc) = self.current_incident() else {
            return;
        };
        if !inc.actions.is_empty() {
            let max_idx = inc.actions.len().saturating_sub(1);
            self.selected_action = self.selected_action.saturating_add(1).min(max_idx);
        }
    }

    pub fn prev_action(&mut self) {
        self.selected_action = self.selected_action.saturating_sub(1);
    }

    pub fn clamp_selections(&mut self) {
        let Some(snap) = &self.snapshot else {
            self.selected_component = 0;
            self.selected_upgrade = 0;
            self.selected_incident = 0;
            self.selected_action = 0;
            return;
        };

        if snap.components.is_empty() {
            self.selected_component = 0;
        } else {
            self.selected_component = self
                .selected_component
                .min(snap.components.len().saturating_sub(1));
        }

        if snap.upgrades.is_empty() {
            self.selected_upgrade = 0;
        } else {
            self.selected_upgrade = self
                .selected_upgrade
                .min(snap.upgrades.len().saturating_sub(1));
        }

        if snap.active_incidents.is_empty() {
            self.selected_incident = 0;
            self.selected_action = 0;
        } else {
            self.selected_incident = self
                .selected_incident
                .min(snap.active_incidents.len().saturating_sub(1));
            if let Some(inc) = snap.active_incidents.get(self.selected_incident) {
                if inc.actions.is_empty() {
                    self.selected_action = 0;
                } else {
                    self.selected_action = self
                        .selected_action
                        .min(inc.actions.len().saturating_sub(1));
                }
            }
        }
    }

    pub fn selected_component_id(&self) -> Option<&str> {
        self.snapshot
            .as_ref()?
            .components
            .get(self.selected_component)
            .map(|c| c.id.as_str())
    }

    pub fn selected_upgrade_id(&self) -> Option<&str> {
        self.snapshot
            .as_ref()?
            .upgrades
            .get(self.selected_upgrade)
            .map(|u| u.id.as_str())
    }

    pub fn selected_incident_and_action(&self) -> Option<(&str, &str)> {
        let inc = self.current_incident()?;
        let action = inc.actions.get(self.selected_action)?;
        Some((inc.id.as_str(), action.as_str()))
    }

    fn current_incident(&self) -> Option<&crate::domain::state::IncidentSnapshot> {
        self.snapshot
            .as_ref()?
            .active_incidents
            .get(self.selected_incident)
    }

    /// Ratio in [0.0, 1.0] representing pipeline utilization (generation vs capacity).
    pub fn utilization_ratio(&self) -> f64 {
        let Some(snap) = &self.snapshot else {
            return 0.0;
        };
        if !snap.pipeline_capacity_sps.is_finite()
            || !snap.raw_generation_sps.is_finite()
            || snap.pipeline_capacity_sps <= 0.0
        {
            return 0.0;
        }
        (snap.raw_generation_sps / snap.pipeline_capacity_sps).clamp(0.0, 1.0)
    }

    pub fn is_bottlenecked(&self) -> bool {
        let Some(snap) = &self.snapshot else {
            return false;
        };
        snap.raw_generation_sps > snap.pipeline_capacity_sps || snap.build_queue > 1.0
    }

    /// Scales floating-point SpS history into u64 values for ratatui Sparkline.
    pub fn sps_sparkline_data(&self) -> Vec<u64> {
        self.sps_history
            .iter()
            .map(|&sps| {
                if !sps.is_finite() || sps <= 0.0 {
                    0
                } else {
                    let scaled = (sps * 10.0).round();
                    if scaled >= (u64::MAX as f64) {
                        u64::MAX
                    } else {
                        scaled as u64
                    }
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::state::{
        ComponentRole, ComponentSnapshot, IncidentSnapshot, LogEntry, RateLimitSnapshot,
        UpgradeSnapshot,
    };

    fn sample_snapshot() -> StateSnapshot {
        StateSnapshot {
            ships: 100.0,
            total_ships: 250.0,
            effective_sps: 5.0,
            raw_generation_sps: 8.0,
            pipeline_capacity_sps: 5.0,
            build_queue: 4.5,
            commit_power: 1.5,
            incident_multiplier: 0.7,
            rate_limit: RateLimitSnapshot {
                tokens: 12,
                max_tokens: 15,
                refill_per_sec: 5,
            },
            components: vec![
                ComponentSnapshot {
                    id: "01_linter".to_owned(),
                    name: "Linter".to_owned(),
                    owned: 1,
                    next_cost: 18,
                    base_sps: 0.2,
                    effective_sps_per_unit: 0.2,
                    capacity_per_unit: 0.0,
                    stability_bonus: 0.0,
                    auto_recovery_per_sec: 0.0,
                    role: ComponentRole::Quality,
                },
                ComponentSnapshot {
                    id: "02_ci_runner".to_owned(),
                    name: "CI Runner".to_owned(),
                    owned: 0,
                    next_cost: 60,
                    base_sps: 0.0,
                    effective_sps_per_unit: 0.0,
                    capacity_per_unit: 7.0,
                    stability_bonus: 0.0,
                    auto_recovery_per_sec: 0.0,
                    role: ComponentRole::Capacity,
                },
            ],
            upgrades: vec![UpgradeSnapshot {
                id: "upg_fast_commit".to_owned(),
                name: "Fast Commit".to_owned(),
                description: "Commit x2".to_owned(),
                cost: 120,
                purchased: false,
            }],
            active_incidents: vec![IncidentSnapshot {
                id: "inc_1".to_owned(),
                severity: "warn".to_owned(),
                summary: "Flaky test".to_owned(),
                log_detail: "test_foo failed intermittently".to_owned(),
                actions: vec!["clear_cache".to_owned(), "rerun_tests".to_owned()],
            }],
            recent_logs: vec![LogEntry {
                tick: 1,
                level: "info".to_owned(),
                message: "Factory started".to_owned(),
            }],
        }
    }

    #[test]
    fn app_bounds_buffers_and_handles_selection() {
        let mut app = App::new();
        for i in 0..(MAX_SPS_HISTORY + 25) {
            let mut snap = sample_snapshot();
            snap.effective_sps = i as f64;
            snap.recent_logs = vec![LogEntry {
                tick: (i + 1) as u64,
                level: "info".to_owned(),
                message: format!("tick {i}"),
            }];
            app.apply_snapshot(snap);
        }
        assert_eq!(app.sps_history.len(), MAX_SPS_HISTORY);
        assert!(app.logs.len() <= MAX_LOG_LINES);

        for i in 0..(MAX_LOG_LINES + 50) {
            app.push_log("tui", "info", format!("extra {i}"));
        }
        assert_eq!(app.logs.len(), MAX_LOG_LINES);

        assert_eq!(app.selected_component_id(), Some("01_linter"));
        app.move_down();
        assert_eq!(app.selected_component_id(), Some("02_ci_runner"));
        app.move_down();
        assert_eq!(app.selected_component_id(), Some("02_ci_runner"));

        app.set_focus(FocusPanel::Incidents);
        assert_eq!(app.selected_incident_and_action(), Some(("inc_1", "clear_cache")));
        app.next_action();
        assert_eq!(app.selected_incident_and_action(), Some(("inc_1", "rerun_tests")));
        app.prev_action();
        assert_eq!(app.selected_incident_and_action(), Some(("inc_1", "clear_cache")));

        assert_eq!(app.utilization_ratio(), 1.0);
        assert!(app.is_bottlenecked());
    }

    #[test]
    fn app_sanitizes_non_finite_sps() {
        let mut app = App::new();
        let mut snap = sample_snapshot();
        snap.effective_sps = f64::NAN;
        snap.raw_generation_sps = f64::INFINITY;
        snap.pipeline_capacity_sps = 0.0;
        app.apply_snapshot(snap);

        assert_eq!(app.sps_sparkline_data(), vec![0]);
        assert_eq!(app.utilization_ratio(), 0.0);
    }
}
