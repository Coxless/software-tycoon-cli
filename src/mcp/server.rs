use hyper::Method;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tracing::warn;

use crate::client::{ClientError, UnixClient, encode_path_segment};
use crate::daemon::game_loop::FactoryEvent;
use crate::daemon::server::{AppContext, DEFAULT_HISTORY_LIMIT, make_state_summary};
use crate::daemon::storage::MAX_HISTORY_ROWS;
use crate::domain::economy::{
    apply_commit, build_snapshot, buy_component, buy_upgrade, resolve_incident, sanitize_finite,
};
use crate::domain::incidents::INCIDENT_ACTIONS;
use crate::domain::state::StateSnapshot;

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
pub const RECENT_LOGS_LIMIT: usize = 20;

pub const RESOURCE_RECENT_LOGS: &str = "factory://logs/recent";
pub const RESOURCE_INCIDENT_LOGS: &str = "factory://logs/incident";

const ERR_PARSE_ERROR: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_RESOURCE_NOT_FOUND: i64 = -32002;
const ERR_INTERNAL_ERROR: i64 = -32603;

#[derive(Debug, Error)]
pub enum McpError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

pub async fn run_stdio(client: &UnixClient) -> Result<(), McpError> {
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    serve_stdio(client, stdin, stdout).await
}

pub async fn serve_stdio<R, W>(
    client: &UnixClient,
    mut reader: R,
    mut writer: W,
) -> Result<(), McpError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut line_buf = Vec::new();

    loop {
        line_buf.clear();
        let bytes_read = read_line_bounded(&mut reader, &mut line_buf, MAX_MESSAGE_BYTES).await?;
        match bytes_read {
            BoundedRead::Eof => break,
            BoundedRead::TooLarge => {
                warn!("Rejected oversized MCP message (>{MAX_MESSAGE_BYTES} bytes)");
                let resp = jsonrpc_error(
                    Value::Null,
                    ERR_INVALID_REQUEST,
                    format!("message exceeds maximum allowed size ({MAX_MESSAGE_BYTES} bytes)"),
                );
                write_json_line(&mut writer, &resp).await?;
            }
            BoundedRead::Line => {
                let raw = String::from_utf8_lossy(&line_buf);
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(resp) = handle_message(client, trimmed).await {
                    write_json_line(&mut writer, &resp).await?;
                }
            }
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundedRead {
    Eof,
    Line,
    TooLarge,
}

async fn read_line_bounded<R>(
    reader: &mut R,
    out: &mut Vec<u8>,
    limit: usize,
) -> Result<BoundedRead, std::io::Error>
where
    R: AsyncBufRead + Unpin,
{
    let mut overflowed = false;

    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if overflowed {
                BoundedRead::TooLarge
            } else if out.is_empty() {
                BoundedRead::Eof
            } else {
                BoundedRead::Line
            });
        }

        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..nl_pos];
            if !overflowed {
                if out.len().saturating_add(chunk.len()) > limit {
                    overflowed = true;
                } else {
                    out.extend_from_slice(chunk);
                }
            }
            let consume_len = nl_pos.saturating_add(1);
            reader.consume(consume_len);
            return Ok(if overflowed {
                BoundedRead::TooLarge
            } else {
                BoundedRead::Line
            });
        } else {
            let len = available.len();
            if !overflowed {
                if out.len().saturating_add(len) > limit {
                    overflowed = true;
                } else {
                    out.extend_from_slice(available);
                }
            }
            reader.consume(len);
        }
    }
}

async fn write_json_line<W>(writer: &mut W, value: &Value) -> Result<(), McpError>
where
    W: AsyncWrite + Unpin,
{
    let encoded = serde_json::to_string(value)?;
    writer.write_all(encoded.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn tool_text_result(text: String, is_error: bool) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": text,
            }
        ],
        "isError": is_error,
    })
}

fn tool_json_result(value: &Value) -> Value {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    tool_text_result(text, false)
}

fn tool_client_error(err: ClientError) -> Value {
    tool_text_result(err.to_string(), true)
}

#[derive(Clone, Copy)]
enum McpBackend<'a> {
    Client(&'a UnixClient),
    Direct(&'a AppContext),
}

fn tool_error(message: impl Into<String>) -> Value {
    tool_text_result(message.into(), true)
}

pub async fn handle_message(client: &UnixClient, raw: &str) -> Option<Value> {
    handle_message_with_backend(McpBackend::Client(client), raw).await
}

pub async fn handle_message_direct(ctx: &AppContext, raw: &str) -> Option<Value> {
    handle_message_with_backend(McpBackend::Direct(ctx), raw).await
}

async fn handle_message_with_backend(backend: McpBackend<'_>, raw: &str) -> Option<Value> {
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(val) => val,
        Err(err) => {
            return Some(jsonrpc_error(
                Value::Null,
                ERR_PARSE_ERROR,
                format!("parse error: {err}"),
            ));
        }
    };

    let Some(obj) = parsed.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            ERR_INVALID_REQUEST,
            "request must be a JSON object",
        ));
    };

    // Notifications omit `id` and never expect a response.
    let id = obj.get("id").cloned();

    let jsonrpc = obj.get("jsonrpc").and_then(Value::as_str);
    let method = obj.get("method").and_then(Value::as_str);
    let params = obj.get("params");

    if jsonrpc != Some("2.0") || method.is_none() {
        return Some(jsonrpc_error(
            id.unwrap_or(Value::Null),
            ERR_INVALID_REQUEST,
            "invalid JSON-RPC 2.0 request",
        ));
    }

    let method = method.unwrap_or("");
    let Some(id) = id else {
        // Ignore notifications such as `notifications/initialized`.
        return None;
    };

    if id.is_null() {
        return Some(jsonrpc_error(
            Value::Null,
            ERR_INVALID_REQUEST,
            "request id must not be null",
        ));
    }

    let response = match method {
        "initialize" => jsonrpc_result(id, handle_initialize()),
        "ping" => jsonrpc_result(id, json!({})),
        "tools/list" => jsonrpc_result(id, handle_tools_list()),
        "tools/call" => handle_tools_call(backend, id, params).await,
        "resources/list" => jsonrpc_result(id, handle_resources_list()),
        "resources/read" => handle_resources_read(backend, id, params).await,
        _ => jsonrpc_error(
            id,
            ERR_METHOD_NOT_FOUND,
            format!("method not found: {method}"),
        ),
    };

    Some(response)
}

fn handle_initialize() -> Value {
    json!({
        "protocolVersion": MCP_PROTOCOL_VERSION,
        "capabilities": {
            "tools": {},
            "resources": {},
        },
        "serverInfo": {
            "name": "software-tycoon-cli",
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
}

fn handle_tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "get_factory_status",
                "description": "Get a concise JSON snapshot of factory ships, SpS, build queue, components, upgrades, rate limit tokens, and active incidents.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "ship_commit",
                "description": "Manually commit and ship software (consumes 1 rate-limit token per commit, up to `count`).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "count": {
                            "type": "integer",
                            "minimum": 1,
                            "default": 1,
                            "description": "Maximum number of commits to execute using available rate-limit tokens (default: 1)."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "get_history",
                "description": "Get time-series history of cumulative total_ships, ships, effective_sps, and incident counts.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_HISTORY_ROWS,
                            "default": DEFAULT_HISTORY_LIMIT,
                            "description": "Maximum number of latest history points to return."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "buy_component",
                "description": "Purchase one or more factory components by ID.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "id": {
                            "type": "string",
                            "description": "Component ID (e.g. 01_linter, 02_ci_runner, 03_staging, 04_coding_agent, 05_orchestrator, 06_self_healing)."
                        },
                        "count": {
                            "type": "integer",
                            "minimum": 1,
                            "default": 1,
                            "description": "Number of components to purchase (default: 1)."
                        }
                    },
                    "required": ["id"],
                    "additionalProperties": false
                }
            },
            {
                "name": "upgrade_component",
                "description": "Purchase a performance upgrade by ID.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "id": {
                            "type": "string",
                            "description": "Upgrade ID (e.g. upg_fast_commit, upg_build_cache, upg_context_opt, upg_auto_tests)."
                        }
                    },
                    "required": ["id"],
                    "additionalProperties": false
                }
            },
            {
                "name": "resolve_incident",
                "description": "Attempt to resolve an active incident with a mitigation action.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "incident_id": {
                            "type": "string",
                            "description": "Active incident ID (e.g. inc_0001)."
                        },
                        "action": {
                            "type": "string",
                            "enum": INCIDENT_ACTIONS,
                            "description": "Mitigation action to apply."
                        }
                    },
                    "required": ["incident_id", "action"],
                    "additionalProperties": false
                }
            }
        ]
    })
}

async fn fetch_state_snapshot(backend: McpBackend<'_>) -> Result<StateSnapshot, String> {
    match backend {
        McpBackend::Client(client) => {
            let value = client
                .request_json(Method::GET, "/v1/state", None)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::from_value::<StateSnapshot>(value)
                .map_err(|err| format!("invalid state response from daemon: {err}"))
        }
        McpBackend::Direct(ctx) => {
            let mut guard = ctx.state.lock().await;
            if !guard.rate_limiter.try_consume(1.0) {
                return Err(
                    "rate limit exceeded; retry after refill or subscribe to /v1/events/stream"
                        .to_owned(),
                );
            }
            let rl = guard.rate_limiter.snapshot();
            Ok(build_snapshot(&guard.game, rl))
        }
    }
}

async fn handle_tools_call(backend: McpBackend<'_>, id: Value, params: Option<&Value>) -> Value {
    let Some(params_obj) = params.and_then(Value::as_object) else {
        return jsonrpc_error(id, ERR_INVALID_PARAMS, "tools/call requires params object");
    };
    let Some(tool_name) = params_obj.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(id, ERR_INVALID_PARAMS, "tools/call requires string name");
    };
    let args = params_obj.get("arguments").and_then(Value::as_object);

    match tool_name {
        "get_factory_status" => match fetch_state_snapshot(backend).await {
            Ok(snap) => jsonrpc_result(id, tool_json_result(&concise_state_json(&snap))),
            Err(err) => jsonrpc_result(id, tool_error(err)),
        },
        "get_history" => {
            let limit = match args.and_then(|a| a.get("limit")) {
                None => DEFAULT_HISTORY_LIMIT,
                Some(v) => match v.as_u64().and_then(|n| usize::try_from(n).ok()) {
                    Some(n) if n >= 1 => n.min(MAX_HISTORY_ROWS),
                    _ => {
                        return jsonrpc_error(
                            id,
                            ERR_INVALID_PARAMS,
                            "get_history argument `limit` must be an integer >= 1",
                        );
                    }
                },
            };
            match backend {
                McpBackend::Client(client) => {
                    let path = format!("/v1/history?limit={limit}");
                    match client.request_json(Method::GET, &path, None).await {
                        Ok(value) => jsonrpc_result(id, tool_json_result(&value)),
                        Err(err) => jsonrpc_result(id, tool_client_error(err)),
                    }
                }
                McpBackend::Direct(ctx) => {
                    {
                        let mut guard = ctx.state.lock().await;
                        if !guard.rate_limiter.try_consume(1.0) {
                            return jsonrpc_result(
                                id,
                                tool_error("rate limit exceeded; retry after refill"),
                            );
                        }
                    }
                    match ctx.storage.lock().await.load_history(limit) {
                        Ok(points) => jsonrpc_result(id, tool_json_result(&json!({ "points": points }))),
                        Err(err) => jsonrpc_result(id, tool_error(format!("history error: {err}"))),
                    }
                }
            }
        }
        "ship_commit" => {
            let count = match args.and_then(|a| a.get("count")) {
                None => 1u32,
                Some(v) => match v.as_u64().and_then(|n| u32::try_from(n).ok()) {
                    Some(n) if n >= 1 => n,
                    _ => {
                        return jsonrpc_error(
                            id,
                            ERR_INVALID_PARAMS,
                            "ship_commit argument `count` must be an integer >= 1",
                        );
                    }
                },
            };
            match backend {
                McpBackend::Client(client) => {
                    let body = json!({ "count": count });
                    match client
                        .request_json(Method::POST, "/v1/commit", Some(&body))
                        .await
                    {
                        Ok(value) => jsonrpc_result(id, tool_json_result(&value)),
                        Err(err) => jsonrpc_result(id, tool_client_error(err)),
                    }
                }
                McpBackend::Direct(ctx) => {
                    let (commits, delta, ships, total_ships, rl) = {
                        let mut guard = ctx.state.lock().await;
                        if !guard.rate_limiter.try_consume(1.0) {
                            return jsonrpc_result(
                                id,
                                tool_error("rate limit exceeded; retry after refill"),
                            );
                        }
                        let mut performed: u32 = 1;
                        let mut total_delta = apply_commit(&mut guard.game);
                        while performed < count && guard.rate_limiter.try_consume(1.0) {
                            total_delta += apply_commit(&mut guard.game);
                            performed = performed.saturating_add(1);
                        }
                        (
                            performed,
                            sanitize_finite(total_delta, 0.0),
                            guard.game.ships,
                            guard.game.total_ships,
                            guard.rate_limiter.snapshot(),
                        )
                    };
                    let _ = ctx.events_tx.send(FactoryEvent::Commit {
                        delta_ships: delta,
                        ships,
                    });
                    jsonrpc_result(
                        id,
                        tool_json_result(&json!({
                            "commits": commits,
                            "delta_ships": delta,
                            "ships": ships,
                            "total_ships": total_ships,
                            "rate_limit": rl,
                        })),
                    )
                }
            }
        }
        "buy_component" => {
            let Some(args) = args else {
                return jsonrpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    "buy_component requires arguments object",
                );
            };
            let Some(comp_id) = args.get("id").and_then(Value::as_str) else {
                return jsonrpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    "buy_component requires string argument `id`",
                );
            };
            let count = match args.get("count") {
                None => 1u32,
                Some(v) => match v.as_u64().and_then(|n| u32::try_from(n).ok()) {
                    Some(n) if n >= 1 => n,
                    _ => {
                        return jsonrpc_error(
                            id,
                            ERR_INVALID_PARAMS,
                            "buy_component argument `count` must be an integer >= 1",
                        );
                    }
                },
            };
            match backend {
                McpBackend::Client(client) => {
                    let encoded_id = match encode_path_segment(comp_id) {
                        Ok(s) => s,
                        Err(err) => {
                            return jsonrpc_error(id, ERR_INVALID_PARAMS, err.to_string());
                        }
                    };
                    let path = format!("/v1/components/{encoded_id}/buy");
                    let body = json!({ "count": count });
                    match client.request_json(Method::POST, &path, Some(&body)).await {
                        Ok(value) => jsonrpc_result(id, tool_json_result(&value)),
                        Err(err) => jsonrpc_result(id, tool_client_error(err)),
                    }
                }
                McpBackend::Direct(ctx) => {
                    let res = {
                        let mut guard = ctx.state.lock().await;
                        if !guard.rate_limiter.try_consume(1.0) {
                            return jsonrpc_result(
                                id,
                                tool_error("rate limit exceeded; retry after refill"),
                            );
                        }
                        buy_component(&mut guard.game, comp_id, count)
                            .map(|cost| (cost, guard.game.ships, make_state_summary(&guard)))
                    };
                    match res {
                        Ok((cost, ships_remaining, summary)) => {
                            let _ = ctx.events_tx.send(FactoryEvent::Purchase {
                                kind: "component".to_owned(),
                                id: comp_id.to_owned(),
                                count,
                                cost,
                            });
                            jsonrpc_result(
                                id,
                                tool_json_result(&json!({
                                    "id": comp_id,
                                    "count": count,
                                    "cost": cost,
                                    "ships_remaining": ships_remaining,
                                    "summary": summary,
                                })),
                            )
                        }
                        Err(err) => jsonrpc_result(id, tool_error(err.to_string())),
                    }
                }
            }
        }
        "upgrade_component" => {
            let Some(args) = args else {
                return jsonrpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    "upgrade_component requires arguments object",
                );
            };
            let Some(upg_id) = args.get("id").and_then(Value::as_str) else {
                return jsonrpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    "upgrade_component requires string argument `id`",
                );
            };
            match backend {
                McpBackend::Client(client) => {
                    let encoded_id = match encode_path_segment(upg_id) {
                        Ok(s) => s,
                        Err(err) => {
                            return jsonrpc_error(id, ERR_INVALID_PARAMS, err.to_string());
                        }
                    };
                    let path = format!("/v1/upgrades/{encoded_id}/buy");
                    match client.request_json(Method::POST, &path, None).await {
                        Ok(value) => jsonrpc_result(id, tool_json_result(&value)),
                        Err(err) => jsonrpc_result(id, tool_client_error(err)),
                    }
                }
                McpBackend::Direct(ctx) => {
                    let res = {
                        let mut guard = ctx.state.lock().await;
                        if !guard.rate_limiter.try_consume(1.0) {
                            return jsonrpc_result(
                                id,
                                tool_error("rate limit exceeded; retry after refill"),
                            );
                        }
                        buy_upgrade(&mut guard.game, upg_id)
                            .map(|cost| (cost, guard.game.ships, make_state_summary(&guard)))
                    };
                    match res {
                        Ok((cost, ships_remaining, summary)) => {
                            let _ = ctx.events_tx.send(FactoryEvent::Purchase {
                                kind: "upgrade".to_owned(),
                                id: upg_id.to_owned(),
                                count: 1,
                                cost,
                            });
                            jsonrpc_result(
                                id,
                                tool_json_result(&json!({
                                    "id": upg_id,
                                    "count": 1,
                                    "cost": cost,
                                    "ships_remaining": ships_remaining,
                                    "summary": summary,
                                })),
                            )
                        }
                        Err(err) => jsonrpc_result(id, tool_error(err.to_string())),
                    }
                }
            }
        }
        "resolve_incident" => {
            let Some(args) = args else {
                return jsonrpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    "resolve_incident requires arguments object",
                );
            };
            let Some(incident_id) = args.get("incident_id").and_then(Value::as_str) else {
                return jsonrpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    "resolve_incident requires string argument `incident_id`",
                );
            };
            let Some(action) = args.get("action").and_then(Value::as_str) else {
                return jsonrpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    "resolve_incident requires string argument `action`",
                );
            };
            match backend {
                McpBackend::Client(client) => {
                    let encoded_id = match encode_path_segment(incident_id) {
                        Ok(s) => s,
                        Err(err) => {
                            return jsonrpc_error(id, ERR_INVALID_PARAMS, err.to_string());
                        }
                    };
                    let path = format!("/v1/incidents/{encoded_id}/resolve");
                    let body = json!({ "action": action });
                    match client.request_json(Method::POST, &path, Some(&body)).await {
                        Ok(value) => jsonrpc_result(id, tool_json_result(&value)),
                        Err(err) => jsonrpc_result(id, tool_client_error(err)),
                    }
                }
                McpBackend::Direct(ctx) => {
                    let res = {
                        let mut guard = ctx.state.lock().await;
                        if !guard.rate_limiter.try_consume(1.0) {
                            return jsonrpc_result(
                                id,
                                tool_error("rate limit exceeded; retry after refill"),
                            );
                        }
                        resolve_incident(&mut guard.game, incident_id, action)
                            .map(|outcome| (outcome, make_state_summary(&guard)))
                    };
                    match res {
                        Ok((outcome, summary)) => {
                            if outcome.resolved {
                                let _ = ctx.events_tx.send(FactoryEvent::IncidentResolved {
                                    id: outcome.incident_id.clone(),
                                    action: outcome.action.clone(),
                                    auto: false,
                                });
                            }
                            jsonrpc_result(
                                id,
                                tool_json_result(&json!({
                                    "incident_id": outcome.incident_id,
                                    "action": outcome.action,
                                    "resolved": outcome.resolved,
                                    "message": outcome.message,
                                    "summary": summary,
                                })),
                            )
                        }
                        Err(err) => jsonrpc_result(id, tool_error(err.to_string())),
                    }
                }
            }
        }
        _ => jsonrpc_error(id, ERR_INVALID_PARAMS, format!("unknown tool: {tool_name}")),
    }
}

fn concise_state_json(snap: &StateSnapshot) -> Value {
    let incidents: Vec<Value> = snap
        .active_incidents
        .iter()
        .map(|inc| {
            json!({
                "id": inc.id,
                "severity": inc.severity,
                "summary": inc.summary,
                "actions": inc.actions,
            })
        })
        .collect();

    json!({
        "ships": snap.ships,
        "total_ships": snap.total_ships,
        "effective_sps": snap.effective_sps,
        "raw_generation_sps": snap.raw_generation_sps,
        "pipeline_capacity_sps": snap.pipeline_capacity_sps,
        "build_queue": snap.build_queue,
        "commit_power": snap.commit_power,
        "incident_multiplier": snap.incident_multiplier,
        "rate_limit": snap.rate_limit,
        "components": snap.components,
        "upgrades": snap.upgrades,
        "active_incidents": incidents,
    })
}

fn handle_resources_list() -> Value {
    json!({
        "resources": [
            {
                "uri": RESOURCE_RECENT_LOGS,
                "name": "Recent Build Logs",
                "description": "Latest ~20 build and factory event logs from the ring buffer.",
                "mimeType": "text/plain"
            },
            {
                "uri": RESOURCE_INCIDENT_LOGS,
                "name": "Active Incident Logs",
                "description": "Detailed natural-language logs for currently active factory incidents.",
                "mimeType": "text/plain"
            }
        ]
    })
}

async fn handle_resources_read(backend: McpBackend<'_>, id: Value, params: Option<&Value>) -> Value {
    let Some(uri) = params
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("uri"))
        .and_then(Value::as_str)
    else {
        return jsonrpc_error(id, ERR_INVALID_PARAMS, "resources/read requires string uri");
    };

    if uri != RESOURCE_RECENT_LOGS && uri != RESOURCE_INCIDENT_LOGS {
        return jsonrpc_error(
            id,
            ERR_RESOURCE_NOT_FOUND,
            format!("resource not found: {uri}"),
        );
    }

    let snap: StateSnapshot = match fetch_state_snapshot(backend).await {
        Ok(s) => s,
        Err(err) => return jsonrpc_error(id, ERR_INTERNAL_ERROR, err),
    };

    let text = match uri {
        RESOURCE_RECENT_LOGS => format_recent_logs(&snap),
        RESOURCE_INCIDENT_LOGS => format_incident_logs(&snap),
        _ => String::new(),
    };

    jsonrpc_result(
        id,
        json!({
            "contents": [
                {
                    "uri": uri,
                    "mimeType": "text/plain",
                    "text": text,
                }
            ]
        }),
    )
}

fn format_recent_logs(snap: &StateSnapshot) -> String {
    let start = snap.recent_logs.len().saturating_sub(RECENT_LOGS_LIMIT);
    let slice = &snap.recent_logs[start..];
    if slice.is_empty() {
        return "No build logs yet.".to_owned();
    }
    slice
        .iter()
        .map(|entry| {
            format!(
                "[tick {}] {} {}",
                entry.tick,
                entry.level.to_uppercase(),
                entry.message
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_incident_logs(snap: &StateSnapshot) -> String {
    if snap.active_incidents.is_empty() {
        return "No active incidents.".to_owned();
    }
    snap.active_incidents
        .iter()
        .map(|inc| {
            format!(
                "{}\nAvailable actions: {}",
                inc.log_detail,
                inc.actions.join(", ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n---\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use tokio::sync::{Mutex, broadcast, watch};

    use crate::daemon::game_loop::DaemonState;
    use crate::daemon::rate_limit::RateLimiter;
    use crate::daemon::server::{AppContext, bind_unix_socket, serve_unix};
    use crate::domain::GameState;
    use crate::domain::incidents::{Incident, IncidentKind};

    async fn spawn_test_daemon(
        game: GameState,
    ) -> Result<
        (
            tempfile::TempDir,
            UnixClient,
            watch::Sender<bool>,
            tokio::task::JoinHandle<std::io::Result<()>>,
        ),
        Box<dyn std::error::Error>,
    > {
        let dir = tempfile::tempdir()?;
        let sock_path = dir.path().join("st.sock");
        let listener = bind_unix_socket(&sock_path)?;

        let state = Arc::new(Mutex::new(DaemonState::new(
            game,
            RateLimiter::new(50.0, 0.0),
        )));
        let storage = Arc::new(Mutex::new(crate::daemon::storage::Storage::open_in_memory()?));
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let ctx = AppContext {
            state,
            storage,
            events_tx,
        };
        let sock_for_task = sock_path.clone();
        let handle =
            tokio::spawn(async move { serve_unix(listener, &sock_for_task, ctx, shutdown_rx).await });
        Ok((dir, UnixClient::new(sock_path), shutdown_tx, handle))
    }

    #[tokio::test]
    async fn mcp_initialize_and_lists() -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, client, shutdown_tx, handle) = spawn_test_daemon(GameState::new()).await?;

        let init = handle_message(
            &client,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
        )
        .await;
        let init = init.ok_or("expected initialize response")?;
        assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(init["result"]["serverInfo"]["name"], "software-tycoon-cli");

        // Notification produces no response.
        let notif = handle_message(
            &client,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        )
        .await;
        assert!(notif.is_none());

        let tools = handle_message(&client, r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .await
            .ok_or("expected tools/list response")?;
        let tool_list = tools["result"]["tools"]
            .as_array()
            .ok_or("tools must be array")?;
        assert_eq!(tool_list.len(), 6);

        let resources = handle_message(
            &client,
            r#"{"jsonrpc":"2.0","id":3,"method":"resources/list"}"#,
        )
        .await
        .ok_or("expected resources/list response")?;
        let res_list = resources["result"]["resources"]
            .as_array()
            .ok_or("resources must be array")?;
        assert_eq!(res_list.len(), 2);

        let _ = shutdown_tx.send(true);
        let _ = handle.await?;
        Ok(())
    }

    #[tokio::test]
    async fn mcp_tools_and_resources_end_to_end() -> Result<(), Box<dyn std::error::Error>> {
        let mut game = GameState::new();
        game.ships = 200.0;
        for i in 0..25 {
            game.push_log("info", format!("log line {i}"));
        }
        game.active_incidents
            .push(Incident::new(1, IncidentKind::FlakyTest, 42));

        let (_dir, client, shutdown_tx, handle) = spawn_test_daemon(game).await?;

        // get_factory_status returns concise JSON without recent_logs.
        let status_resp = handle_message(
            &client,
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"get_factory_status","arguments":{}}}"#,
        )
        .await
        .ok_or("expected status response")?;
        assert_eq!(status_resp["result"]["isError"], false);
        let status_text = status_resp["result"]["content"][0]["text"]
            .as_str()
            .ok_or("expected text content")?;
        let status_json: Value = serde_json::from_str(status_text)?;
        assert_eq!(status_json["ships"], 200.0);
        assert!(status_json.get("recent_logs").is_none());

        // ship_commit
        let commit_resp = handle_message(
            &client,
            r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"ship_commit"}}"#,
        )
        .await
        .ok_or("expected commit response")?;
        assert_eq!(commit_resp["result"]["isError"], false);

        // buy_component
        let buy_resp = handle_message(
            &client,
            r#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"buy_component","params_ignored":1,"arguments":{"id":"01_linter","count":1}}}"#,
        )
        .await
        .ok_or("expected buy response")?;
        assert_eq!(buy_resp["result"]["isError"], false);

        // upgrade_component
        let upg_resp = handle_message(
            &client,
            r#"{"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"upgrade_component","arguments":{"id":"upg_fast_commit"}}}"#,
        )
        .await
        .ok_or("expected upgrade response")?;
        assert_eq!(upg_resp["result"]["isError"], false);

        // resources/read recent logs capped to 20 entries.
        let recent_resp = handle_message(
            &client,
            r#"{"jsonrpc":"2.0","id":14,"method":"resources/read","params":{"uri":"factory://logs/recent"}}"#,
        )
        .await
        .ok_or("expected recent logs response")?;
        let recent_text = recent_resp["result"]["contents"][0]["text"]
            .as_str()
            .ok_or("expected recent log text")?;
        assert_eq!(recent_text.lines().count(), RECENT_LOGS_LIMIT);
        assert!(recent_text.contains("log line 24"));

        // resources/read incident logs.
        let inc_resp = handle_message(
            &client,
            r#"{"jsonrpc":"2.0","id":15,"method":"resources/read","params":{"uri":"factory://logs/incident"}}"#,
        )
        .await
        .ok_or("expected incident logs response")?;
        let inc_text = inc_resp["result"]["contents"][0]["text"]
            .as_str()
            .ok_or("expected incident log text")?;
        assert!(inc_text.contains("inc_0001"));
        assert!(inc_text.contains("rerun_tests"));

        // resolve_incident
        let resolve_resp = handle_message(
            &client,
            r#"{"jsonrpc":"2.0","id":16,"method":"tools/call","params":{"name":"resolve_incident","arguments":{"incident_id":"inc_0001","action":"rerun_tests"}}}"#,
        )
        .await
        .ok_or("expected resolve response")?;
        assert_eq!(resolve_resp["result"]["isError"], false);
        let resolve_text = resolve_resp["result"]["content"][0]["text"]
            .as_str()
            .ok_or("expected resolve text")?;
        let resolve_json: Value = serde_json::from_str(resolve_text)?;
        assert_eq!(resolve_json["resolved"], true);

        let _ = shutdown_tx.send(true);
        let _ = handle.await?;
        Ok(())
    }

    #[tokio::test]
    async fn mcp_errors_and_stdio_loop() -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, client, shutdown_tx, handle) = spawn_test_daemon(GameState::new()).await?;

        let input = [
            "not valid json",
            r#"{"jsonrpc":"2.0","id":1,"method":"unknown/method"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"nope"}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"buy_component","arguments":{"id":"01_linter","count":0}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"factory://logs/unknown"}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#,
        ]
        .join("\n")
            + "\n";

        let mut output = Vec::new();
        serve_stdio(&client, input.as_bytes(), &mut output).await?;

        let lines: Vec<Value> = String::from_utf8(output)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[0]["error"]["code"], ERR_PARSE_ERROR);
        assert_eq!(lines[1]["error"]["code"], ERR_METHOD_NOT_FOUND);
        assert_eq!(lines[2]["error"]["code"], ERR_INVALID_PARAMS);
        assert_eq!(lines[3]["error"]["code"], ERR_INVALID_PARAMS);
        assert_eq!(lines[4]["error"]["code"], ERR_RESOURCE_NOT_FOUND);
        assert!(lines[5]["result"].is_object());

        let _ = shutdown_tx.send(true);
        let _ = handle.await?;
        Ok(())
    }
}
