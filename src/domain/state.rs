use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::domain::incidents::{Incident, MAX_ACTIVE_INCIDENTS};

pub const MAX_LOG_ENTRIES: usize = 500;
pub const BASE_COMMIT_POWER: f64 = 1.0;
pub const BASE_PIPELINE_CAPACITY_SPS: f64 = 5.0;
pub const COST_GROWTH_RATE: f64 = 1.15;
pub const DEFAULT_RNG_SEED: u64 = 0x57F0_A7E1_CAFE_BABEu64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentRole {
    Quality,
    Capacity,
    Stability,
    Generation,
    AutoRecovery,
}

#[derive(Debug, Clone, Copy)]
pub struct ComponentDef {
    pub id: &'static str,
    pub name: &'static str,
    pub role: ComponentRole,
    pub base_cost: f64,
    pub base_sps: f64,
    pub base_capacity: f64,
    pub commit_bonus: f64,
    pub stability_bonus: f64,
    pub auto_recovery_rate: f64,
}

pub const COMPONENT_CATALOG: &[ComponentDef] = &[
    ComponentDef {
        id: "01_linter",
        name: "Linter / Formatter",
        role: ComponentRole::Quality,
        base_cost: 15.0,
        base_sps: 0.25,
        base_capacity: 0.0,
        commit_bonus: 0.5,
        stability_bonus: 0.0,
        auto_recovery_rate: 0.0,
    },
    ComponentDef {
        id: "02_ci_runner",
        name: "CI/CD Runner",
        role: ComponentRole::Capacity,
        base_cost: 60.0,
        base_sps: 0.0,
        base_capacity: 7.0,
        commit_bonus: 0.0,
        stability_bonus: 0.0,
        auto_recovery_rate: 0.0,
    },
    ComponentDef {
        id: "03_staging",
        name: "Staging Environment",
        role: ComponentRole::Stability,
        base_cost: 200.0,
        base_sps: 0.0,
        base_capacity: 2.0,
        commit_bonus: 0.0,
        stability_bonus: 0.15,
        auto_recovery_rate: 0.0,
    },
    ComponentDef {
        id: "04_coding_agent",
        name: "Coding Agent",
        role: ComponentRole::Generation,
        base_cost: 500.0,
        base_sps: 12.0,
        base_capacity: 0.0,
        commit_bonus: 0.0,
        stability_bonus: 0.0,
        auto_recovery_rate: 0.0,
    },
    ComponentDef {
        id: "05_orchestrator",
        name: "Multi-Agent Orchestrator",
        role: ComponentRole::Generation,
        base_cost: 3_500.0,
        base_sps: 88.0,
        base_capacity: 0.0,
        commit_bonus: 0.0,
        stability_bonus: 0.0,
        auto_recovery_rate: 0.0,
    },
    ComponentDef {
        id: "06_self_healing",
        name: "Self-Healing Factory",
        role: ComponentRole::AutoRecovery,
        base_cost: 15_000.0,
        base_sps: 45.0,
        base_capacity: 25.0,
        commit_bonus: 0.0,
        stability_bonus: 0.15,
        auto_recovery_rate: 0.08,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeEffect {
    CiCapacityMultiplier,
    AgentGenerationMultiplier,
    IncidentPenaltyReduction,
    CommitPowerMultiplier,
}

#[derive(Debug, Clone, Copy)]
pub struct UpgradeDef {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub cost: u64,
    pub effect: UpgradeEffect,
    pub factor: f64,
}

pub const UPGRADE_CATALOG: &[UpgradeDef] = &[
    UpgradeDef {
        id: "upg_build_cache",
        name: "Build Cache & Parallel Jobs",
        description: "CI/CD Runner throughput x2.0",
        cost: 300,
        effect: UpgradeEffect::CiCapacityMultiplier,
        factor: 2.0,
    },
    UpgradeDef {
        id: "upg_fast_commit",
        name: "Editor Snippets & Pre-commit Hooks",
        description: "Manual commit power x2.0",
        cost: 120,
        effect: UpgradeEffect::CommitPowerMultiplier,
        factor: 2.0,
    },
    UpgradeDef {
        id: "upg_context_opt",
        name: "Context Optimization",
        description: "Coding Agent & Orchestrator output x2.0",
        cost: 2_500,
        effect: UpgradeEffect::AgentGenerationMultiplier,
        factor: 2.0,
    },
    UpgradeDef {
        id: "upg_auto_tests",
        name: "Expanded Automated Test Suite",
        description: "Reduces incident throughput penalty by 40%",
        cost: 1_000,
        effect: UpgradeEffect::IncidentPenaltyReduction,
        factor: 0.4,
    },
];

pub fn find_component_def(id: &str) -> Option<&'static ComponentDef> {
    COMPONENT_CATALOG.iter().find(|def| def.id == id)
}

pub fn find_upgrade_def(id: &str) -> Option<&'static UpgradeDef> {
    UPGRADE_CATALOG.iter().find(|def| def.id == id)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub tick: u64,
    pub level: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameState {
    pub ships: f64,
    pub total_ships: f64,
    pub build_queue: f64,
    pub elapsed_secs: f64,
    pub tick_count: u64,
    pub components: BTreeMap<String, u32>,
    pub upgrades: BTreeSet<String>,
    pub active_incidents: Vec<Incident>,
    pub recent_logs: VecDeque<LogEntry>,
    pub rng_state: u64,
    pub next_incident_seq: u64,
}

impl Default for GameState {
    fn default() -> Self {
        Self::new()
    }
}

impl GameState {
    pub fn new() -> Self {
        let mut state = Self {
            ships: 0.0,
            total_ships: 0.0,
            build_queue: 0.0,
            elapsed_secs: 0.0,
            tick_count: 0,
            components: BTreeMap::new(),
            upgrades: BTreeSet::new(),
            active_incidents: Vec::new(),
            recent_logs: VecDeque::with_capacity(MAX_LOG_ENTRIES),
            rng_state: DEFAULT_RNG_SEED,
            next_incident_seq: 1,
        };
        state.push_log("info", "Software Factory initialized.");
        state
    }

    pub fn owned(&self, component_id: &str) -> u32 {
        self.components.get(component_id).copied().unwrap_or(0)
    }

    /// Normalizes loaded or external state to enforce finite, non-negative, bounded invariants.
    pub fn sanitize(&mut self) {
        self.ships = if self.ships.is_finite() {
            self.ships.max(0.0)
        } else {
            0.0
        };
        self.total_ships = if self.total_ships.is_finite() {
            self.total_ships.max(0.0)
        } else {
            0.0
        };
        self.build_queue = if self.build_queue.is_finite() {
            self.build_queue.max(0.0)
        } else {
            0.0
        };
        self.elapsed_secs = if self.elapsed_secs.is_finite() {
            self.elapsed_secs.max(0.0)
        } else {
            0.0
        };
        while self.recent_logs.len() > MAX_LOG_ENTRIES {
            let _ = self.recent_logs.pop_front();
        }
        if self.active_incidents.len() > MAX_ACTIVE_INCIDENTS {
            self.active_incidents.truncate(MAX_ACTIVE_INCIDENTS);
        }
    }

    pub fn push_log(&mut self, level: impl Into<String>, message: impl Into<String>) {
        if self.recent_logs.len() >= MAX_LOG_ENTRIES {
            let _ = self.recent_logs.pop_front();
        }
        self.recent_logs.push_back(LogEntry {
            tick: self.tick_count,
            level: level.into(),
            message: message.into(),
        });
    }

    /// Deterministic xorshift64 PRNG so domain logic stays I/O-free.
    pub fn next_rand_u64(&mut self) -> u64 {
        let mut x = if self.rng_state == 0 {
            DEFAULT_RNG_SEED
        } else {
            self.rng_state
        };
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        x
    }

    /// Returns a deterministic float in [0.0, 1.0).
    pub fn next_rand_f64(&mut self) -> f64 {
        let val = self.next_rand_u64() >> 11;
        (val as f64) * (1.0 / ((1u64 << 53) as f64))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitSnapshot {
    pub tokens: u32,
    pub max_tokens: u32,
    pub refill_per_sec: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentSnapshot {
    pub id: String,
    pub name: String,
    pub owned: u32,
    pub next_cost: u64,
    pub base_sps: f64,
    #[serde(default)]
    pub effective_sps_per_unit: f64,
    #[serde(default)]
    pub capacity_per_unit: f64,
    #[serde(default)]
    pub stability_bonus: f64,
    #[serde(default)]
    pub auto_recovery_per_sec: f64,
    pub role: ComponentRole,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryPoint {
    pub ts: i64,
    pub elapsed_secs: f64,
    pub total_ships: f64,
    pub ships: f64,
    pub effective_sps: f64,
    pub incident_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpgradeSnapshot {
    pub id: String,
    pub name: String,
    pub description: String,
    pub cost: u64,
    pub purchased: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncidentSnapshot {
    pub id: String,
    pub severity: String,
    pub summary: String,
    pub log_detail: String,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub ships: f64,
    pub total_ships: f64,
    pub effective_sps: f64,
    pub raw_generation_sps: f64,
    pub pipeline_capacity_sps: f64,
    pub build_queue: f64,
    pub commit_power: f64,
    pub incident_multiplier: f64,
    pub rate_limit: RateLimitSnapshot,
    pub components: Vec<ComponentSnapshot>,
    pub upgrades: Vec<UpgradeSnapshot>,
    pub active_incidents: Vec<IncidentSnapshot>,
    pub recent_logs: Vec<LogEntry>,
}
