use std::io::{self, Write};

use hyper::Method;
use serde_json::{Value, json};

use crate::client::{ClientError, UnixClient, encode_path_segment};
use crate::daemon::game_loop::FactoryEvent;
use crate::domain::state::{HistoryPoint, StateSnapshot};

fn write_json(value: &Value) -> Result<(), ClientError> {
    let mut out = io::stdout().lock();
    let text = serde_json::to_string_pretty(value)?;
    writeln!(out, "{text}")?;
    out.flush()?;
    Ok(())
}

fn write_line(text: &str) -> Result<(), ClientError> {
    let mut out = io::stdout().lock();
    writeln!(out, "{text}")?;
    out.flush()?;
    Ok(())
}

pub async fn run_status(client: &UnixClient, json_output: bool) -> Result<(), ClientError> {
    let value = client.request_json(Method::GET, "/v1/state", None).await?;
    if json_output {
        return write_json(&value);
    }

    let snap: StateSnapshot = serde_json::from_value(value)?;
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "Ships: {:.2} (Total: {:.2}) | SpS: {:.2} (gen {:.2} / cap {:.2}) | Queue: {:.2} | Commit: {:.2}",
        snap.ships,
        snap.total_ships,
        snap.effective_sps,
        snap.raw_generation_sps,
        snap.pipeline_capacity_sps,
        snap.build_queue,
        snap.commit_power
    )?;
    writeln!(
        out,
        "Rate Limit: {}/{} tokens (+{}/s) | Incident Mult: {:.2}x",
        snap.rate_limit.tokens,
        snap.rate_limit.max_tokens,
        snap.rate_limit.refill_per_sec,
        snap.incident_multiplier
    )?;

    writeln!(out, "\nComponents:")?;
    for comp in &snap.components {
        writeln!(
            out,
            "  {:<18} {:<24} owned={:<4} next_cost={:<8} eff_sps={:.2} (base {:.2}) cap={:.1}",
            comp.id,
            comp.name,
            comp.owned,
            comp.next_cost,
            comp.effective_sps_per_unit,
            comp.base_sps,
            comp.capacity_per_unit
        )?;
    }

    writeln!(out, "\nUpgrades:")?;
    for upg in &snap.upgrades {
        let status = if upg.purchased { "OWNED" } else { "READY" };
        writeln!(
            out,
            "  {:<18} [{}] cost={:<6} {}",
            upg.id, status, upg.cost, upg.name
        )?;
    }

    if !snap.active_incidents.is_empty() {
        writeln!(out, "\nActive Incidents:")?;
        for inc in &snap.active_incidents {
            writeln!(
                out,
                "  [{}] {} ({}) actions=[{}]",
                inc.severity.to_uppercase(),
                inc.id,
                inc.summary,
                inc.actions.join(", ")
            )?;
        }
    }

    out.flush()?;
    Ok(())
}

pub async fn run_history(
    client: &UnixClient,
    limit: usize,
    json_output: bool,
) -> Result<(), ClientError> {
    let path = format!("/v1/history?limit={limit}");
    let value = client.request_json(Method::GET, &path, None).await?;
    if json_output {
        return write_json(&value);
    }

    let points: Vec<HistoryPoint> = value
        .get("points")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();

    if points.is_empty() {
        return write_line("No history points recorded yet.");
    }

    let mut out = io::stdout().lock();
    writeln!(
        out,
        "{:>10}  {:>14}  {:>12}  {:>10}  {:>5}",
        "elapsed_s", "total_ships", "ships", "eff_sps", "inc"
    )?;
    for p in &points {
        writeln!(
            out,
            "{:>10.1}  {:>14.2}  {:>12.2}  {:>10.2}  {:>5}",
            p.elapsed_secs, p.total_ships, p.ships, p.effective_sps, p.incident_count
        )?;
    }
    out.flush()?;
    Ok(())
}

pub async fn run_commit(
    client: &UnixClient,
    count: u32,
    json_output: bool,
) -> Result<(), ClientError> {
    if count == 0 {
        return Err(ClientError::InvalidInput(
            "count must be >= 1".to_owned(),
        ));
    }
    let body = json!({ "count": count });
    let value = client
        .request_json(Method::POST, "/v1/commit", Some(&body))
        .await?;
    if json_output {
        return write_json(&value);
    }

    let commits = value.get("commits").and_then(Value::as_u64).unwrap_or(1);
    let delta = value.get("delta_ships").and_then(Value::as_f64).unwrap_or(0.0);
    let ships = value.get("ships").and_then(Value::as_f64).unwrap_or(0.0);
    let total = value.get("total_ships").and_then(Value::as_f64).unwrap_or(0.0);
    write_line(&format!(
        "Committed {commits}x (+{delta:.2} ships, ships={ships:.2}, total={total:.2})"
    ))
}

pub async fn run_buy(
    client: &UnixClient,
    id: &str,
    count: u32,
    json_output: bool,
) -> Result<(), ClientError> {
    if count == 0 {
        return Err(ClientError::InvalidInput(
            "count must be >= 1".to_owned(),
        ));
    }
    let encoded_id = encode_path_segment(id)?;
    let path = format!("/v1/components/{encoded_id}/buy");
    let body = json!({ "count": count });
    let value = client.request_json(Method::POST, &path, Some(&body)).await?;
    if json_output {
        return write_json(&value);
    }

    let cost = value.get("cost").and_then(Value::as_u64).unwrap_or(0);
    let remaining = value
        .get("ships_remaining")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    write_line(&format!(
        "Bought {count}x {id} for {cost} ships (remaining={remaining:.2})"
    ))
}

pub async fn run_upgrade(
    client: &UnixClient,
    id: &str,
    json_output: bool,
) -> Result<(), ClientError> {
    let encoded_id = encode_path_segment(id)?;
    let path = format!("/v1/upgrades/{encoded_id}/buy");
    let value = client.request_json(Method::POST, &path, None).await?;
    if json_output {
        return write_json(&value);
    }

    let cost = value.get("cost").and_then(Value::as_u64).unwrap_or(0);
    let remaining = value
        .get("ships_remaining")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    write_line(&format!(
        "Upgraded {id} for {cost} ships (remaining={remaining:.2})"
    ))
}

pub async fn run_hotfix(
    client: &UnixClient,
    incident_id: &str,
    action: &str,
    json_output: bool,
) -> Result<(), ClientError> {
    let encoded_id = encode_path_segment(incident_id)?;
    let path = format!("/v1/incidents/{encoded_id}/resolve");
    let body = json!({ "action": action });
    let value = client.request_json(Method::POST, &path, Some(&body)).await?;
    if json_output {
        return write_json(&value);
    }

    let resolved = value
        .get("resolved")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tag = if resolved { "RESOLVED" } else { "FAILED" };
    write_line(&format!("[{tag}] {incident_id} ({action}): {message}"))
}

pub async fn run_events(
    client: &UnixClient,
    stream: bool,
    json_output: bool,
) -> Result<(), ClientError> {
    if !stream {
        return Err(ClientError::InvalidInput(
            "use `st events --stream` to subscribe to real-time events".to_owned(),
        ));
    }

    client
        .stream_events(|raw| {
            if json_output {
                return write_line(raw);
            }
            match serde_json::from_str::<FactoryEvent>(raw) {
                Ok(event) => write_line(&format_event(&event)),
                Err(_) => write_line(raw),
            }
        })
        .await
}

fn format_event(event: &FactoryEvent) -> String {
    match event {
        FactoryEvent::Tick {
            tick,
            ships,
            effective_sps,
            build_queue,
        } => format!(
            "[tick {tick}] ships={ships:.2} sps={effective_sps:.2} queue={build_queue:.2}"
        ),
        FactoryEvent::Commit { delta_ships, ships } => {
            format!("[commit] +{delta_ships:.2} ships (ships={ships:.2})")
        }
        FactoryEvent::Purchase {
            kind,
            id,
            count,
            cost,
        } => format!("[purchase] {kind} {count}x {id} cost={cost}"),
        FactoryEvent::IncidentSpawned {
            id,
            severity,
            summary,
        } => format!("[incident_spawned] [{severity}] {id}: {summary}"),
        FactoryEvent::IncidentResolved { id, action, auto } => {
            let mode = if *auto { "auto" } else { "manual" };
            format!("[incident_resolved] {id} action={action} ({mode})")
        }
    }
}
