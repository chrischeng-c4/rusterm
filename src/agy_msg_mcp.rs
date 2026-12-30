//! Restricted send-only MCP stdio server for `agy` tabs (`docs/agy-messaging.md`).
//!
//! Invoked via `rusterm mcp --send-only`. Completely independent from the
//! general-purpose [`crate::mcp`] server so it exposes and accepts only
//! `rusterm_send_message`, derives `_caller` strictly from the tab's own
//! environment binding, and never resends or suggests a fallback command.

use std::io::{self, BufRead, Write};
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::caller::{as_json, ask, Outcome, Patience};
use crate::cli::socket_path;
use crate::names::{var, CLI};

const TOOL_NAME: &str = "rusterm_send_message";
const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;

/// Runs the send-only MCP server on standard input/output against the resolved
/// Rusterm control socket. Returns `0` on clean EOF, `1` on I/O error.
pub fn run_stdio() -> i32 {
    let socket = socket_path();
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    match serve_io(stdin.lock(), &mut stdout, &socket) {
        Ok(()) => 0,
        Err(err) => {
            let _ = writeln!(io::stderr(), "{CLI} mcp --send-only: I/O error: {err}");
            1
        }
    }
}

/// Runs the send-only MCP JSON-RPC 2.0 loop over arbitrary buffered I/O streams
/// against `socket`.
pub fn serve_io<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    socket: &Path,
) -> io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Ok(());
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(message) => handle_message(&message, socket),
            Err(err) => Some(jsonrpc_error(
                Value::Null,
                ERR_PARSE,
                &format!("Parse error: {err}"),
            )),
        };
        if let Some(resp) = response {
            let mut encoded = serde_json::to_string(&resp)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            encoded.push('\n');
            writer.write_all(encoded.as_bytes())?;
            writer.flush()?;
        }
    }
}

fn handle_message(message: &Value, socket: &Path) -> Option<Value> {
    let Some(obj) = message.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            ERR_INVALID_REQUEST,
            "Invalid Request: expected JSON object",
        ));
    };

    let id = obj.get("id").cloned();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return id.map(|id| {
            jsonrpc_error(
                id,
                ERR_INVALID_REQUEST,
                "Invalid Request: missing string 'method'",
            )
        });
    };

    // Notifications (no `id` field) must not produce a JSON-RPC response.
    if method == "notifications/initialized" || method.starts_with("notifications/") || id.is_none()
    {
        return None;
    }

    let id = id.unwrap_or(Value::Null);
    let params = obj.get("params");

    match method {
        "initialize" => Some(jsonrpc_result(id, handle_initialize(params))),
        "ping" => Some(jsonrpc_result(id, json!({}))),
        "tools/list" => Some(jsonrpc_result(id, json!({ "tools": [tool_definition()] }))),
        "tools/call" => Some(handle_tools_call(id, params, socket)),
        other => Some(jsonrpc_error(
            id,
            ERR_METHOD_NOT_FOUND,
            &format!("Method not found: {other}"),
        )),
    }
}

fn handle_initialize(params: Option<&Value>) -> Value {
    let requested = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str);
    let negotiated = requested
        .filter(|ver| SUPPORTED_PROTOCOL_VERSIONS.contains(ver))
        .unwrap_or(DEFAULT_PROTOCOL_VERSION);

    json!({
        "protocolVersion": negotiated,
        "instructions": "Use `rusterm_send_message` to send a message to another tab when requested. Only `rusterm_send_message` is available in this mode. Verify the destination before sending. Messages submit live input. Do not resend automatically after a refusal, cancellation, or uncertain result.",
        "capabilities": {
            "tools": {}
        },
        "serverInfo": {
            "name": CLI,
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

fn tool_definition() -> Value {
    json!({
        "name": TOOL_NAME,
        "description": "Send a labeled message as immediate terminal input to a destination tab using the calling tab's verified identity. Verify the destination is ready first. Do not resend automatically after a refusal or uncertain result.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "to": {
                    "type": "string",
                    "description": "Destination tab selector (numeric session_id, tab_id UUID, tab name, workspace:tab-name, or @all)."
                },
                "message": {
                    "type": "string",
                    "description": "Message text to submit to the destination tab."
                }
            },
            "required": ["to", "message"],
            "additionalProperties": false
        }
    })
}

fn handle_tools_call(id: Value, params: Option<&Value>, socket: &Path) -> Value {
    let Some(params_obj) = params.and_then(Value::as_object) else {
        return jsonrpc_error(
            id,
            ERR_INVALID_PARAMS,
            "Invalid params: expected JSON object with 'name'",
        );
    };

    let Some(tool_name) = params_obj.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(
            id,
            ERR_INVALID_PARAMS,
            "Invalid params: missing string 'name'",
        );
    };

    // Narrow entry point: reject every tool other than `rusterm_send_message`
    // before touching arguments or the control socket.
    if tool_name != TOOL_NAME {
        return jsonrpc_error(
            id,
            ERR_INVALID_PARAMS,
            &format!("Unknown tool: {tool_name}"),
        );
    }

    let args = match params_obj.get("arguments") {
        Some(Value::Object(map)) => map,
        _ => {
            return jsonrpc_result(
                id,
                tool_error(
                    Outcome::NotDone,
                    "Invalid tool arguments: 'arguments' must be a JSON object.",
                ),
            );
        }
    };

    let (to, message) = match validate_send_args(args) {
        Ok(pair) => pair,
        Err(why) => return jsonrpc_result(id, tool_error(Outcome::NotDone, &why)),
    };

    let caller = match verified_caller(socket) {
        Ok(caller) => caller,
        Err(why) => return jsonrpc_result(id, tool_error(Outcome::NotDone, &why)),
    };

    let rpc_params = json!({
        "to": to,
        "message": message,
        "_caller": caller,
    });

    // Forward exactly once. Never retry automatically and never suggest a
    // fallback terminal command.
    let mut patience = Patience::of_a_tool();
    match ask(socket, "msg.send", rpc_params, &mut patience) {
        Ok(result) => {
            let text = serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string());
            jsonrpc_result(
                id,
                json!({
                    "content": [
                        {
                            "type": "text",
                            "text": text
                        }
                    ],
                    "isError": false
                }),
            )
        }
        Err(failed) => {
            let outcome = failed.outcome;
            let raw = failed.to_string();
            let text = match outcome {
                Outcome::Unknown => {
                    let head = raw.split(". Look at ").next().unwrap_or(&raw);
                    format!("{head}. Result is uncertain; do not resend automatically.")
                }
                Outcome::NotDone => raw,
            };
            jsonrpc_result(id, tool_error(outcome, &text))
        }
    }
}

fn validate_send_args(args: &Map<String, Value>) -> Result<(String, String), String> {
    for key in args.keys() {
        if key != "to" && key != "message" {
            return Err(format!(
                "Unexpected argument '{key}' for {TOOL_NAME}. Only 'to' and 'message' are accepted."
            ));
        }
    }
    let to = match args.get("to") {
        Some(Value::String(value)) => value.clone(),
        Some(_) => return Err(format!("'to' for {TOOL_NAME} must be a string.")),
        None => return Err(format!("Missing required argument 'to' for {TOOL_NAME}.")),
    };
    let message = match args.get("message") {
        Some(Value::String(value)) => value.clone(),
        Some(_) => return Err(format!("'message' for {TOOL_NAME} must be a string.")),
        None => {
            return Err(format!(
                "Missing required argument 'message' for {TOOL_NAME}."
            ));
        }
    };
    Ok((to, message))
}

/// Derives `_caller` strictly from the calling Rusterm tab's own environment
/// binding. Fails closed when any binding variable is missing, malformed, or
/// does not match `socket`.
fn verified_caller(socket: &Path) -> Result<Value, String> {
    let owner_var = var!("TAB_SOCKET");
    let has_owner = std::env::var_os(owner_var).is_some_and(|v| !v.is_empty());
    if !has_owner {
        return Err("Missing calling tab socket binding.".to_owned());
    }
    if !crate::is_tab_owner(socket, owner_var) {
        return Err("Calling tab socket binding does not match target socket.".to_owned());
    }
    let profile_id = std::env::var(var!("PROFILE_ID"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "Missing calling tab profile binding.".to_owned())?;
    let session_raw = std::env::var(var!("SESSION_ID"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "Missing calling tab session binding.".to_owned())?;
    let session_id = session_raw
        .parse::<u64>()
        .map_err(|_| "Invalid calling tab session binding.".to_owned())?;
    Ok(json!({
        "session_id": session_id,
        "profile_id": profile_id,
    }))
}

fn tool_error(outcome: Outcome, message: &str) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": message
            }
        ],
        "isError": true,
        "structuredContent": as_json(outcome, message)
    })
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}
