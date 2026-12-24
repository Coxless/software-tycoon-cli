use thiserror::Error;

use crate::domain::incidents::{self, Incident, is_valid_action};
use crate::domain::state::{
    BASE_COMMIT_POWER, BASE_PIPELINE_CAPACITY_SPS, COMPONENT_CATALOG, COST_GROWTH_RATE,
    ComponentSnapshot, GameState, IncidentSnapshot, RateLimitSnapshot, StateSnapshot,
    UPGRADE_CATALOG, UpgradeEffect, UpgradeSnapshot, find_component_def, find_upgrade_def,
};

#[derive(Debug, Error, Clone, PartialEq)]
pub enum DomainError {
    #[error("unknown component id: {0}")]
    UnknownComponent(String),
    #[error("unknown upgrade id: {0}")]
    UnknownUpgrade(String),
    #[error("invalid count: must be >= 1")]
    InvalidCount,
    #[error("cost overflow for component {0}")]
    CostOverflow(String),
    #[error("insufficient ships: need {needed}, have {available:.2}")]
    InsufficientShips { needed: u64, available: f64 },
    #[error("upgrade already purchased: {0}")]
    UpgradeAlreadyPurchased(String),
    #[error("incident not found: {0}")]
    IncidentNotFound(String),
    #[error("invalid incident action: {0}")]
    InvalidIncidentAction(String),
}

#[derive(Debug, Clone, Copy)]
pub struct EconomyMetrics {
    pub raw_generation_sps: f64,
    pub pipeline_capacity_sps: f64,
    pub effective_sps: f64,
    pub commit_power: f64,
    pub incident_multiplier: f64,
    pub auto_recovery_rate: f64,
}

#[derive(Debug, Clone)]
pub struct TickOutcome {
    pub metrics: EconomyMetrics,
    pub spawned_incident: Option<Incident>,
    pub auto_resolved_incidents: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ResolveOutcome {
    pub incident_id: String,
    pub action: String,
    pub resolved: bool,
    pub message: String,
}

/// Ensures floating point values stay finite and non-negative.
pub fn sanitize_finite(value: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        fallback.max(0.0)
    }
}

pub fn component_cost(base_cost: f64, owned: u32) -> Result<u64, String> {
    let exp = i32::try_from(owned).map_err(|_| "overflow".to_owned())?;
    let raw = base_cost * COST_GROWTH_RATE.powi(exp);
    if !raw.is_finite() || raw < 0.0 || raw > (u64::MAX as f64) {
        return Err("overflow".to_owned());
    }
    Ok(raw.ceil() as u64)
}

pub fn bulk_component_cost(component_id: &str, base_cost: f64, owned: u32, count: u32) -> Result<u64, DomainError> {
    if count == 0 {
        return Err(DomainError::InvalidCount);
    }
    let mut total: u64 = 0;
    for offset in 0..count {
        let idx = owned
            .checked_add(offset)
            .ok_or_else(|| DomainError::CostOverflow(component_id.to_owned()))?;
        let unit = component_cost(base_cost, idx)
            .map_err(|_| DomainError::CostOverflow(component_id.to_owned()))?;
        total = total
            .checked_add(unit)
            .ok_or_else(|| DomainError::CostOverflow(component_id.to_owned()))?;
    }
    Ok(total)
}

fn upgrade_multiplier(state: &GameState, target: UpgradeEffect) -> f64 {
    let mut mult = 1.0;
    for def in UPGRADE_CATALOG {
        if def.effect == target && state.upgrades.contains(def.id) {
            mult *= def.factor;
        }
    }
    sanitize_finite(mult, 1.0)
}

fn incident_penalty_reduction(state: &GameState, stability_bonus: f64) -> f64 {
    let mut reduction = stability_bonus.clamp(0.0, 0.75);
    for def in UPGRADE_CATALOG {
        if def.effect == UpgradeEffect::IncidentPenaltyReduction && state.upgrades.contains(def.id) {
            reduction = 1.0 - (1.0 - reduction) * (1.0 - def.factor.clamp(0.0, 0.9));
        }
    }
    reduction.clamp(0.0, 0.85)
}

pub fn compute_metrics(state: &GameState) -> EconomyMetrics {
    let ci_mult = upgrade_multiplier(state, UpgradeEffect::CiCapacityMultiplier);
    let agent_mult = upgrade_multiplier(state, UpgradeEffect::AgentGenerationMultiplier);
    let commit_mult = upgrade_multiplier(state, UpgradeEffect::CommitPowerMultiplier);

    let mut raw_generation_sps = 0.0;
    let mut pipeline_capacity_sps = BASE_PIPELINE_CAPACITY_SPS;
    let mut commit_power = BASE_COMMIT_POWER;
    let mut stability_bonus = 0.0;
    let mut auto_recovery_rate = 0.0;

    for def in COMPONENT_CATALOG {
        let owned = state.owned(def.id) as f64;
        let gen_factor = match def.id {
            "04_coding_agent" | "05_orchestrator" => agent_mult,
            _ => 1.0,
        };
        let cap_factor = match def.id {
            "02_ci_runner" => ci_mult,
            _ => 1.0,
        };
        raw_generation_sps += def.base_sps * owned * gen_factor;
        pipeline_capacity_sps += def.base_capacity * owned * cap_factor;
        commit_power += def.commit_bonus * owned;
        stability_bonus += def.stability_bonus * owned;
        auto_recovery_rate += def.auto_recovery_rate * owned;
    }

    commit_power = sanitize_finite(commit_power * commit_mult, BASE_COMMIT_POWER);
    raw_generation_sps = sanitize_finite(raw_generation_sps, 0.0);
    pipeline_capacity_sps = sanitize_finite(pipeline_capacity_sps, BASE_PIPELINE_CAPACITY_SPS);
    auto_recovery_rate = sanitize_finite(auto_recovery_rate, 0.0);

    let reduction = incident_penalty_reduction(state, stability_bonus);
    let mut incident_multiplier = 1.0;
    for inc in &state.active_incidents {
        let penalty = (inc.kind.base_penalty() * (1.0 - reduction)).clamp(0.0, 0.9);
        incident_multiplier *= 1.0 - penalty;
    }
    incident_multiplier = incident_multiplier.clamp(0.1, 1.0);

    let effective_capacity = sanitize_finite(pipeline_capacity_sps * incident_multiplier, 0.0);
    let effective_sps = if state.build_queue > 0.0 {
        effective_capacity
    } else {
        raw_generation_sps.min(effective_capacity)
    };

    EconomyMetrics {
        raw_generation_sps,
        pipeline_capacity_sps,
        effective_sps: sanitize_finite(effective_sps, 0.0),
        commit_power,
        incident_multiplier,
        auto_recovery_rate,
    }
}

/// Advances simulation by `dt_secs`, enforcing finite/non-negative bounds.
pub fn advance_tick(state: &mut GameState, dt_secs: f64) -> TickOutcome {
    let dt = sanitize_finite(dt_secs, 0.0);
    let metrics_before = compute_metrics(state);

    let generated = sanitize_finite(metrics_before.raw_generation_sps * dt, 0.0);
    state.build_queue = sanitize_finite(state.build_queue + generated, 0.0);

    let max_shippable = sanitize_finite(
        metrics_before.pipeline_capacity_sps * metrics_before.incident_multiplier * dt,
        0.0,
    );
    let shipped = state.build_queue.min(max_shippable);
    state.build_queue = sanitize_finite(state.build_queue - shipped, 0.0);
    state.ships = sanitize_finite(state.ships + shipped, 0.0);
    state.total_ships = sanitize_finite(state.total_ships + shipped, 0.0);
    state.elapsed_secs = sanitize_finite(state.elapsed_secs + dt, 0.0);
    state.tick_count = state.tick_count.saturating_add(1);

    let auto_resolved_incidents =
        incidents::maybe_auto_recover(state, dt, metrics_before.auto_recovery_rate);
    let spawned_incident = incidents::maybe_spawn_incident(state, dt);
    let metrics = compute_metrics(state);

    TickOutcome {
        metrics,
        spawned_incident,
        auto_resolved_incidents,
    }
}

/// Option A: manual commits add directly to `ships`, while still respecting rate limits and incident penalty.
pub fn apply_commit(state: &mut GameState) -> f64 {
    let metrics = compute_metrics(state);
    let delta = sanitize_finite(metrics.commit_power * metrics.incident_multiplier, 0.0);
    state.ships = sanitize_finite(state.ships + delta, 0.0);
    state.total_ships = sanitize_finite(state.total_ships + delta, 0.0);
    state.push_log("info", format!("Manual commit shipped +{delta:.2}"));
    delta
}

pub fn buy_component(state: &mut GameState, component_id: &str, count: u32) -> Result<u64, DomainError> {
    let def = find_component_def(component_id)
        .ok_or_else(|| DomainError::UnknownComponent(component_id.to_owned()))?;
    let owned = state.owned(def.id);
    let cost = bulk_component_cost(def.id, def.base_cost, owned, count)?;
    if state.ships + 1e-9 < cost as f64 {
        return Err(DomainError::InsufficientShips {
            needed: cost,
            available: state.ships,
        });
    }
    state.ships = sanitize_finite(state.ships - cost as f64, 0.0);
    let new_owned = owned.saturating_add(count);
    state.components.insert(def.id.to_owned(), new_owned);
    state.push_log(
        "info",
        format!("Purchased {count}x {} (now {new_owned}) for {cost} ships", def.name),
    );
    Ok(cost)
}

pub fn buy_upgrade(state: &mut GameState, upgrade_id: &str) -> Result<u64, DomainError> {
    let def = find_upgrade_def(upgrade_id)
        .ok_or_else(|| DomainError::UnknownUpgrade(upgrade_id.to_owned()))?;
    if state.upgrades.contains(def.id) {
        return Err(DomainError::UpgradeAlreadyPurchased(def.id.to_owned()));
    }
    if state.ships + 1e-9 < def.cost as f64 {
        return Err(DomainError::InsufficientShips {
            needed: def.cost,
            available: state.ships,
        });
    }
    state.ships = sanitize_finite(state.ships - def.cost as f64, 0.0);
    state.upgrades.insert(def.id.to_owned());
    state.push_log(
        "info",
        format!("Purchased upgrade {} for {} ships", def.name, def.cost),
    );
    Ok(def.cost)
}

pub fn resolve_incident(
    state: &mut GameState,
    incident_id: &str,
    action: &str,
) -> Result<ResolveOutcome, DomainError> {
    if !is_valid_action(action) {
        return Err(DomainError::InvalidIncidentAction(action.to_owned()));
    }
    let idx = state
        .active_incidents
        .iter()
        .position(|inc| inc.id == incident_id)
        .ok_or_else(|| DomainError::IncidentNotFound(incident_id.to_owned()))?;

    let is_best = state.active_incidents[idx].best_action == action;
    if is_best {
        let removed = state.active_incidents.remove(idx);
        let msg = format!("Incident {} resolved via {}", removed.id, action);
        state.push_log("info", &msg);
        Ok(ResolveOutcome {
            incident_id: removed.id,
            action: action.to_owned(),
            resolved: true,
            message: msg,
        })
    } else {
        let msg = format!(
            "Action `{action}` did not resolve incident {incident_id}; inspect incident logs and try another action."
        );
        state.push_log("warn", &msg);
        Ok(ResolveOutcome {
            incident_id: incident_id.to_owned(),
            action: action.to_owned(),
            resolved: false,
            message: msg,
        })
    }
}

pub fn build_snapshot(state: &GameState, rate_limit: RateLimitSnapshot) -> StateSnapshot {
    let metrics = compute_metrics(state);
    let ci_mult = upgrade_multiplier(state, UpgradeEffect::CiCapacityMultiplier);
    let agent_mult = upgrade_multiplier(state, UpgradeEffect::AgentGenerationMultiplier);
    let components = COMPONENT_CATALOG
        .iter()
        .map(|def| {
            let owned = state.owned(def.id);
            let next_cost = component_cost(def.base_cost, owned).unwrap_or(u64::MAX);
            let gen_factor = match def.id {
                "04_coding_agent" | "05_orchestrator" => agent_mult,
                _ => 1.0,
            };
            let cap_factor = match def.id {
                "02_ci_runner" => ci_mult,
                _ => 1.0,
            };
            ComponentSnapshot {
                id: def.id.to_owned(),
                name: def.name.to_owned(),
                owned,
                next_cost,
                base_sps: def.base_sps,
                effective_sps_per_unit: sanitize_finite(def.base_sps * gen_factor, 0.0),
                capacity_per_unit: sanitize_finite(def.base_capacity * cap_factor, 0.0),
                stability_bonus: def.stability_bonus,
                auto_recovery_per_sec: def.auto_recovery_rate,
                role: def.role,
            }
        })
        .collect();

    let upgrades = UPGRADE_CATALOG
        .iter()
        .map(|def| UpgradeSnapshot {
            id: def.id.to_owned(),
            name: def.name.to_owned(),
            description: def.description.to_owned(),
            cost: def.cost,
            purchased: state.upgrades.contains(def.id),
        })
        .collect();

    let active_incidents = state
        .active_incidents
        .iter()
        .map(|inc| IncidentSnapshot {
            id: inc.id.clone(),
            severity: inc.severity.as_str().to_owned(),
            summary: inc.summary.clone(),
            log_detail: inc.log_detail.clone(),
            actions: inc.actions.clone(),
        })
        .collect();

    StateSnapshot {
        ships: sanitize_finite(state.ships, 0.0),
        total_ships: sanitize_finite(state.total_ships, 0.0),
        effective_sps: metrics.effective_sps,
        raw_generation_sps: metrics.raw_generation_sps,
        pipeline_capacity_sps: metrics.pipeline_capacity_sps,
        build_queue: sanitize_finite(state.build_queue, 0.0),
        commit_power: metrics.commit_power,
        incident_multiplier: metrics.incident_multiplier,
        rate_limit,
        components,
        upgrades,
        active_incidents,
        recent_logs: state.recent_logs.iter().cloned().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::incidents::{Incident, IncidentKind};
    use crate::domain::state::MAX_LOG_ENTRIES;

    #[test]
    fn cost_formula_matches_spec() {
        assert_eq!(component_cost(15.0, 0), Ok(15));
        assert_eq!(component_cost(15.0, 1), Ok(18)); // ceil(17.25)
        assert_eq!(component_cost(15.0, 2), Ok(20)); // ceil(19.8375)
        assert_eq!(component_cost(15.0, u32::MAX), Err("overflow".to_owned()));
        assert_eq!(bulk_component_cost("01_linter", 15.0, 0, 2), Ok(33));
        assert_eq!(
            bulk_component_cost("01_linter", 15.0, 0, 0),
            Err(DomainError::InvalidCount)
        );
    }

    #[test]
    fn bottleneck_caps_effective_sps_and_grows_queue() {
        let mut state = GameState::new();
        state.components.insert("04_coding_agent".to_owned(), 2); // 24 raw SpS vs 5 capacity
        let outcome = advance_tick(&mut state, 1.0);
        assert!(outcome.metrics.raw_generation_sps > outcome.metrics.pipeline_capacity_sps);
        assert!((outcome.metrics.effective_sps - 5.0).abs() < 1e-6);
        assert!((state.ships - 5.0).abs() < 1e-6);
        assert!((state.build_queue - 19.0).abs() < 1e-6);
    }

    #[test]
    fn sanitize_finite_recovers_nan_and_inf() {
        assert_eq!(sanitize_finite(f64::NAN, 0.0), 0.0);
        assert_eq!(sanitize_finite(f64::INFINITY, 1.0), 1.0);
        assert_eq!(sanitize_finite(-5.0, 1.0), 0.0);
    }

    #[test]
    fn manual_commit_adds_directly_and_respects_incident_penalty() {
        let mut state = GameState::new();
        let delta_clean = apply_commit(&mut state);
        assert!((delta_clean - 1.0).abs() < 1e-6);
        assert!((state.ships - 1.0).abs() < 1e-6);
        assert_eq!(state.build_queue, 0.0);

        state
            .active_incidents
            .push(Incident::new(1, IncidentKind::BreakingChange, state.tick_count));
        let delta_degraded = apply_commit(&mut state);
        assert!(delta_degraded < delta_clean);
    }

    #[test]
    fn incident_resolution_checks_best_action() {
        let mut state = GameState::new();
        let inc = Incident::new(42, IncidentKind::CacheCorruption, 0);
        let id = inc.id.clone();
        state.active_incidents.push(inc);

        let wrong = resolve_incident(&mut state, &id, "rollback");
        assert!(matches!(wrong, Ok(ref r) if !r.resolved));
        assert_eq!(state.active_incidents.len(), 1);

        let right = resolve_incident(&mut state, &id, "clear_cache");
        assert!(matches!(right, Ok(ref r) if r.resolved));
        assert!(state.active_incidents.is_empty());

        let bad_action = resolve_incident(&mut state, &id, "rm_rf");
        assert!(matches!(bad_action, Err(DomainError::InvalidIncidentAction(_))));
    }

    #[test]
    fn log_ring_buffer_is_bounded() {
        let mut state = GameState::new();
        for i in 0..(MAX_LOG_ENTRIES + 50) {
            state.push_log("info", format!("entry {i}"));
        }
        assert_eq!(state.recent_logs.len(), MAX_LOG_ENTRIES);
    }

    #[test]
    fn incident_grace_period_protects_early_game() {
        let mut state = GameState::new();
        state.components.insert("01_linter".to_owned(), 1);
        for _ in 0..100 {
            let outcome = advance_tick(&mut state, 1.0);
            if state.total_ships < 100.0 {
                assert!(outcome.spawned_incident.is_none());
            }
        }
    }

    #[test]
    fn orchestrator_base_roi_exceeds_coding_agent() {
        let agent = find_component_def("04_coding_agent");
        let orch = find_component_def("05_orchestrator");
        assert!(agent.is_some() && orch.is_some());
        if let (Some(agent), Some(orch)) = (agent, orch) {
            let agent_roi = agent.base_sps / agent.base_cost;
            let orch_roi = orch.base_sps / orch.base_cost;
            assert!(
                orch_roi > agent_roi,
                "expected orchestrator ROI ({orch_roi:.4}) > coding agent ROI ({agent_roi:.4})"
            );
        }
    }

    fn simulate_strategy(mode: &str, target_total: f64, max_secs: usize) -> (usize, f64) {
        let mut state = GameState::new();
        let mut resolve_delay = 0usize;
        let mut t = 0usize;

        while t < max_secs && state.total_ships < target_total {
            if mode == "smart_ai" && !state.active_incidents.is_empty() {
                resolve_delay += 1;
                if resolve_delay >= 3 {
                    let inc_id = state.active_incidents[0].id.clone();
                    let best_action = state.active_incidents[0].best_action.clone();
                    let _ = resolve_incident(&mut state, &inc_id, &best_action);
                    resolve_delay = 0;
                }
            } else {
                resolve_delay = 0;
            }

            loop {
                let metrics = compute_metrics(&state);
                if mode == "naive_greedy" {
                    let best = COMPONENT_CATALOG
                        .iter()
                        .filter(|def| def.base_sps > 0.0)
                        .filter_map(|def| {
                            let cost = component_cost(def.base_cost, state.owned(def.id)).ok()?;
                            if state.ships + 1e-9 >= cost as f64 {
                                Some((def.base_sps / (cost as f64), def.id))
                            } else {
                                None
                            }
                        })
                        .max_by(|a, b| a.0.total_cmp(&b.0));
                    if let Some((_, id)) = best
                        && buy_component(&mut state, id, 1).is_ok()
                    {
                        continue;
                    }
                    break;
                }

                // Buy high-impact upgrades when affordable
                let mut bought = false;
                for def in UPGRADE_CATALOG {
                    if state.upgrades.contains(def.id) || state.ships + 1e-9 < def.cost as f64 {
                        continue;
                    }
                    let should_buy = match def.id {
                        "upg_fast_commit" => state.total_ships < 5_000.0,
                        "upg_build_cache" => state.owned("02_ci_runner") >= 1,
                        "upg_context_opt" => state.owned("04_coding_agent") >= 1,
                        "upg_auto_tests" => mode == "capacity_aware",
                        _ => false,
                    };
                    if should_buy && buy_upgrade(&mut state, def.id).is_ok() {
                        bought = true;
                        break;
                    }
                }
                if bought {
                    continue;
                }

                // Expand CI capacity when bottlenecked or queue grows
                if metrics.raw_generation_sps > metrics.pipeline_capacity_sps * 0.9
                    || state.build_queue > 5.0
                {
                    if buy_component(&mut state, "02_ci_runner", 1).is_ok() {
                        continue;
                    }
                    break;
                }

                let agent_mult = upgrade_multiplier(&state, UpgradeEffect::AgentGenerationMultiplier);
                let best = COMPONENT_CATALOG
                    .iter()
                    .filter(|def| def.base_sps > 0.0)
                    .filter(|def| !(def.id == "01_linter" && state.owned(def.id) >= 3))
                    .filter(|def| !(def.id == "06_self_healing" && state.owned(def.id) >= 2))
                    .filter_map(|def| {
                        let cost = component_cost(def.base_cost, state.owned(def.id)).ok()?;
                        if state.ships + 1e-9 >= cost as f64 {
                            let mult = if matches!(def.id, "04_coding_agent" | "05_orchestrator") {
                                agent_mult
                            } else {
                                1.0
                            };
                            Some(((def.base_sps * mult) / (cost as f64), def.id))
                        } else {
                            None
                        }
                    })
                    .max_by(|a, b| a.0.total_cmp(&b.0));
                if let Some((_, id)) = best
                    && buy_component(&mut state, id, 1).is_ok()
                {
                    continue;
                }
                break;
            }

            let _ = advance_tick(&mut state, 1.0);
            // Simulate light human/script commit rate (~1.5 commits/sec)
            let metrics = compute_metrics(&state);
            let commit_delta =
                sanitize_finite(metrics.commit_power * metrics.incident_multiplier * 1.5, 0.0);
            state.ships = sanitize_finite(state.ships + commit_delta, 0.0);
            state.total_ships = sanitize_finite(state.total_ships + commit_delta, 0.0);
            t += 1;
        }

        (t, state.total_ships)
    }

    #[test]
    fn balance_rewards_bottleneck_and_incident_management() {
        let target = 100_000.0;
        let max_secs = 3_600;
        let (naive_t, naive_total) = simulate_strategy("naive_greedy", target, max_secs);
        let (cap_t, cap_total) = simulate_strategy("capacity_aware", target, max_secs);
        let (ai_t, ai_total) = simulate_strategy("smart_ai", target, max_secs);

        assert!(naive_t == max_secs && naive_total < target * 0.5);
        assert!(cap_total >= target);
        assert!(ai_total >= target);
        assert!(
            (cap_t as f64) >= (ai_t as f64) * 1.5,
            "expected smart_ai ({ai_t}s) to be >= 1.5x faster than capacity_aware ({cap_t}s)"
        );
    }
}
