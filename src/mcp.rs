//! Zero-dependency Model Context Protocol (MCP) JSON-RPC 2.0 server over stdio.
//!
//! Speaks newline-delimited JSON-RPC 2.0 on `stdin`/`stdout` (never writing
//! diagnostic output to `stdout`) and forwards tool calls to the running
//! Rusterm instance over its local Unix domain control socket.

use crate::names::CLI;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::Mutex;

use serde_json::{json, Map, Value};

use crate::ask::mcp as ask;
use crate::caller::{Failed, Patience};
use crate::cli::{request, socket_path};
use crate::sort::SortOrder;
use crate::tab_id::TabRef;

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;

/// Runs the MCP server on standard input/output against the resolved Rusterm
/// control socket. Returns process exit code (`0` on clean EOF, `1` on I/O error).
pub fn run_stdio() -> i32 {
    let socket = socket_path();
    let stdin = io::stdin();
    match serve_io(stdin.lock(), io::stdout(), &socket) {
        Ok(()) => 0,
        Err(err) => {
            let _ = writeln!(io::stderr(), "{CLI} mcp: I/O error: {err}");
            1
        }
    }
}

/// Runs the MCP JSON-RPC 2.0 message loop over arbitrary buffered I/O streams
/// against `socket`.
pub fn serve_io<R: BufRead, W: Write + Send>(
    mut reader: R,
    writer: W,
    socket: &Path,
) -> io::Result<()> {
    let writer = Mutex::new(writer);
    // The calls of the question tool wait beside the other requests.
    let calls = ask::Calls::default();
    std::thread::scope(|scope| {
        let mut serve = || -> io::Result<()> {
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
                    Ok(message) if message["method"] == "notifications/cancelled" => {
                        calls.cancel(&message["params"]["requestId"]);
                        None
                    }
                    Ok(message) if calls.take(&message, socket.to_owned(), &writer, scope) => None,
                    Ok(message) => handle_message(&message, socket),
                    Err(err) => Some(jsonrpc_error(
                        Value::Null,
                        ERR_PARSE,
                        &format!("Parse error: {err}"),
                    )),
                };

                if let Some(resp) = response {
                    ask::write(&writer, &resp)?;
                }
            }
        };
        let served = serve();
        // Nobody can hear the answer any more.
        calls.cancel_all();
        served
    })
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
        // Notifications without an id that are not valid requests are ignored;
        // requests with an id receive an Invalid Request error.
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
        "tools/list" => Some(jsonrpc_result(id, json!({ "tools": tool_definitions() }))),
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
        "instructions": format!(
            "{}\nUse `rusterm_list_workspaces` and `rusterm_discover_workspace` to locate repositories. \
             Check `rusterm_list_tabs` and `rusterm_tab_status` before opening a new tab with `rusterm_open_tab` (focus=false for background). \
             Both `rusterm_send_message` and `rusterm_send_input` submit live input by default.{}",
            crate::cli::AGENT_BRIEF,
            if crate::hive::enabled() {
                concat!("\n", include_str!("../docs/agent-pipeline.md"))
            } else {
                ""
            },
        ),
        "capabilities": {
            "tools": {}
        },
        "serverInfo": {
            "name": crate::names::CLI,
            "version": env!("CARGO_PKG_VERSION")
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

    if tool_name == crate::new_work::TOOL {
        return jsonrpc_result(id, new_work(params_obj, socket));
    }

    let pipeline = tool_name
        .strip_prefix("rusterm_pipeline_")
        .filter(|_| crate::hive::enabled());
    let Some(rpc_method) = tool_to_rpc_method(tool_name).or(pipeline) else {
        return jsonrpc_error(
            id,
            ERR_INVALID_PARAMS,
            &format!("Unknown tool: {tool_name}"),
        );
    };

    let args_obj = match params_obj.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return jsonrpc_result(
                id,
                tool_error_result(
                    &"Invalid tool arguments: 'arguments' must be a JSON object.".into(),
                ),
            );
        }
    };

    if tool_name == "rusterm_open_tab"
        && [
            "agent",
            "role",
            "writable",
            "model",
            "effort",
            "prompt",
            "prompt_file",
        ]
        .iter()
        .any(|key| args_obj.get(*key).is_some_and(|v| !v.is_null()))
    {
        return jsonrpc_result(id, open_agent_tab(&args_obj, socket));
    }

    if let Err(validation_err) = validate_tool_args(tool_name, &args_obj) {
        return jsonrpc_result(id, tool_error_result(&validation_err.into()));
    }

    let result = match pipeline {
        // Its errors do not say whether the pipeline was changed.
        Some(action) => match crate::hive::cli::mcp(action, Value::Object(args_obj)) {
            Ok(result) => Ok(result),
            Err(why) => return jsonrpc_result(id, tool_error(&why)),
        },
        None => {
            let mut patience = Patience::of_a_tool();
            request(socket, rpc_method, Value::Object(args_obj), &mut patience)
        }
    };
    match result {
        Ok(result) => {
            let text = format_tool_output(tool_name, &result);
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
        Err(err) => jsonrpc_result(id, tool_error_result(&err)),
    }
}

/// The tool that runs `wt new` in this process.
fn new_work(params: &Map<String, Value>, socket: &Path) -> Value {
    let done = (|| -> Result<_, Failed> {
        let args = match params.get("arguments") {
            Some(Value::Object(args)) => args,
            _ => return Err("Invalid tool arguments: 'arguments' must be a JSON object.".into()),
        };
        let mut request = crate::new_work::request_from_tool(args)?;
        if request.workspace.is_none() {
            if let Some(ws) = crate::cli::env_default_workspace() {
                request.workspace = Some(ws);
                request.workspace_from_env = true;
            }
        }
        let mut env = crate::new_work::Env::current()?;
        env.socket = socket.to_owned();
        crate::new_work::start(&request, &env, &mut Patience::of_a_tool())
    })();
    match done {
        Ok(done) => json!({
            "content": [{"type": "text", "text": done.json().to_string()}],
            "isError": false
        }),
        Err(err) => tool_error_result(&err),
    }
}

/// `rusterm_open_tab` when launching an interactive agent in an existing folder (#494).
fn open_agent_tab(args: &Map<String, Value>, socket: &Path) -> Value {
    let done = (|| -> Result<_, Failed> {
        let mut request = crate::new_work::tab_open_from_tool(args)?;
        if request.workspace.is_none() {
            if let Some(ws) = crate::cli::env_default_workspace() {
                request.workspace = Some(crate::cli::workspace_param(&ws));
                request.workspace_from_env = true;
            }
        }
        let mut env = crate::new_work::Env::current()?;
        env.socket = socket.to_owned();
        crate::new_work::start_in_folder(&request, &env, &mut Patience::of_a_tool())
    })();
    match done {
        Ok(done) => json!({
            "content": [{"type": "text", "text": done.json().to_string()}],
            "isError": false
        }),
        Err(err) => tool_error_result(&err),
    }
}

fn tool_error_result(failed: &Failed) -> Value {
    let message = failed.for_tools();
    let mut result = tool_error(&message);
    result["structuredContent"] = failed.as_json(&message);
    result
}

pub(crate) fn tool_error(message: &str) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": message
            }
        ],
        "isError": true
    })
}

fn format_tool_output(tool_name: &str, result: &Value) -> String {
    if tool_name == "rusterm_read_screen" {
        if let Some(text) = result.get("text").and_then(Value::as_str) {
            return text.to_owned();
        }
        if let Some(lines) = result.get("lines").and_then(Value::as_array) {
            let joined: Vec<&str> = lines.iter().filter_map(Value::as_str).collect();
            return joined.join("\n");
        }
    }
    serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string())
}

fn tool_to_rpc_method(tool_name: &str) -> Option<&'static str> {
    match tool_name {
        "rusterm_list_profiles" => Some("profile.list"),
        "rusterm_current_profile" => Some("profile.current"),
        "rusterm_select_profile" => Some("profile.select"),
        "rusterm_config_auto_nudge" => Some("config.auto_nudge"),
        "rusterm_list_workspaces" => Some("workspace.list"),
        "rusterm_create_workspace" => Some("workspace.create"),
        "rusterm_update_workspace" => Some("workspace.update"),
        "rusterm_select_workspace" => Some("workspace.select"),
        "rusterm_pin_workspace" => Some("workspace.pin"),
        "rusterm_sort_workspaces" => Some("workspace.sort"),
        "rusterm_discover_workspace" => Some("workspace.discover"),
        "rusterm_list_tabs" => Some("tab.list"),
        "rusterm_open_tab" => Some("tab.open"),
        "rusterm_focus_tab" => Some("tab.focus"),
        "rusterm_pin_tab" => Some("tab.pin"),
        "rusterm_rename_tab" => Some("tab.rename"),
        "rusterm_move_tab" => Some("tab.move"),
        "rusterm_sort_tabs" => Some("tab.sort"),
        "rusterm_close_tab" => Some("tab.close"),
        "rusterm_reopen_tab" => Some("tab.reopen"),
        "rusterm_list_closed_tabs" => Some("tab.closed"),
        "rusterm_tab_status" => Some("tab.status"),
        "rusterm_read_screen" => Some("tab.read"),
        "rusterm_send_input" => Some("tab.send"),
        "rusterm_wait_session" => Some("tab.wait"),
        "rusterm_set_tab_auto_nudge" => Some("tab.auto_nudge"),
        "rusterm_send_message" => Some("msg.send"),
        "rusterm_message_history" => Some("msg.history"),
        _ => None,
    }
}

fn validate_tool_args(tool_name: &str, args: &Map<String, Value>) -> Result<(), String> {
    match tool_name {
        "rusterm_select_profile" => require_string(args, "profile", tool_name)?,
        "rusterm_create_workspace" => {
            require_string(args, "folder", tool_name)?;
        }
        "rusterm_update_workspace" => {
            if let Some(ws) = args.get("workspace") {
                if !ws.is_null() && !ws.is_string() && ws.as_u64().is_none() {
                    return Err(format!(
                        "'workspace' for {tool_name} must be a workspace name (string) or 0-based index (integer)."
                    ));
                }
            }
            let has_name = match args.get("name") {
                None | Some(Value::Null) => false,
                Some(Value::String(_)) => true,
                Some(_) => return Err(format!("'name' for {tool_name} must be a string.")),
            };
            let has_folder = match args.get("folder") {
                None | Some(Value::Null) => false,
                Some(Value::String(_)) => true,
                Some(_) => return Err(format!("'folder' for {tool_name} must be a string.")),
            };
            let has_auto_nudge = match args.get("auto_nudge") {
                None | Some(Value::Null) => false,
                Some(Value::String(_)) => true,
                Some(_) => return Err(format!("'auto_nudge' for {tool_name} must be a string.")),
            };
            if !has_name && !has_folder && !has_auto_nudge && !args.contains_key("worktree_layout")
            {
                return Err(format!(
                    "{tool_name} requires at least one of 'name', 'folder', 'auto_nudge' or 'worktree_layout'."
                ));
            }
        }
        "rusterm_select_workspace" => {
            require_workspace_selector(args, "workspace", tool_name)?;
        }
        "rusterm_pin_workspace" => {
            require_workspace_selector(args, "workspace", tool_name)?;
            if let Some(pinned) = args.get("pinned") {
                if !pinned.is_null() && !pinned.is_boolean() {
                    return Err(format!("'pinned' for {tool_name} must be a boolean."));
                }
            }
        }
        "rusterm_sort_workspaces" => {
            require_sort_order(args, "order", tool_name)?;
        }
        "rusterm_focus_tab" | "rusterm_tab_status" | "rusterm_read_screen" => {
            require_tab(args, "session_id", tool_name)?;
        }
        "rusterm_close_tab" => {
            require_tab(args, "session_id", tool_name)?;
            if let Some(force) = args.get("force") {
                if !force.is_null() && !force.is_boolean() {
                    return Err(format!("'force' for {tool_name} must be a boolean."));
                }
            }
        }
        "rusterm_rename_tab" => {
            require_tab(args, "session_id", tool_name)?;
            if !args.get("session_name").is_some_and(Value::is_string) {
                return Err(format!("{tool_name} requires a string 'session_name'."));
            }
        }
        "rusterm_pin_tab" => {
            require_tab(args, "session_id", tool_name)?;
            if let Some(pinned) = args.get("pinned") {
                if !pinned.is_null() && !pinned.is_boolean() {
                    return Err(format!("'pinned' for {tool_name} must be a boolean."));
                }
            }
        }
        "rusterm_move_tab" => {
            require_tab(args, "session_id", tool_name)?;
            let has_delta = match args.get("delta") {
                None | Some(Value::Null) => false,
                Some(v) if v.as_i64().is_some() => true,
                Some(_) => return Err(format!("'delta' for {tool_name} must be an integer.")),
            };
            let has_index = match args.get("index") {
                None | Some(Value::Null) => false,
                Some(v) if v.as_u64().is_some() => true,
                Some(_) => {
                    return Err(format!(
                        "'index' for {tool_name} must be a non-negative integer."
                    ));
                }
            };
            if has_delta == has_index {
                return Err(format!(
                    "{tool_name} requires exactly one of 'delta' or 'index'."
                ));
            }
        }
        "rusterm_sort_tabs" => {
            if let Some(ws) = args.get("workspace") {
                if !ws.is_null() && !ws.is_string() && ws.as_u64().is_none() {
                    return Err(format!(
                        "'workspace' for {tool_name} must be a workspace name (string) or 0-based index (integer)."
                    ));
                }
            }
            require_sort_order(args, "order", tool_name)?;
        }
        "rusterm_send_input" => {
            require_tab(args, "session_id", tool_name)?;
            require_string(args, "text", tool_name)?;
        }
        "rusterm_set_tab_auto_nudge" => {
            require_string(args, "mode", tool_name)?;
        }
        "rusterm_send_message" => {
            require_string(args, "to", tool_name)?;
            require_string(args, "message", tool_name)?;
        }
        _ => {}
    }
    Ok(())
}

fn require_sort_order(args: &Map<String, Value>, key: &str, tool_name: &str) -> Result<(), String> {
    match args.get(key).and_then(Value::as_str) {
        Some(raw) if SortOrder::parse(raw).is_some() => Ok(()),
        Some(raw) => Err(format!(
            "Invalid '{key}' value {raw:?} for {tool_name}; expected one of: manual, status, name, recent."
        )),
        None if args.contains_key(key) => Err(format!("'{key}' for {tool_name} must be a string.")),
        None => Err(format!(
            "Missing required argument '{key}' for {tool_name}."
        )),
    }
}

fn require_string(args: &Map<String, Value>, key: &str, tool_name: &str) -> Result<(), String> {
    match args.get(key) {
        Some(Value::String(_)) => Ok(()),
        Some(_) => Err(format!("'{key}' for {tool_name} must be a string.")),
        None => Err(format!(
            "Missing required argument '{key}' for {tool_name}."
        )),
    }
}

fn require_tab(args: &Map<String, Value>, key: &str, tool_name: &str) -> Result<(), String> {
    let known = args.get(key).is_some_and(|value| match value {
        Value::String(raw) => TabRef::parse(raw.trim()).is_some(),
        other => other.as_u64().is_some(),
    });
    match known.then_some(()) {
        Some(_) => Ok(()),
        None if args.contains_key(key) => Err(format!(
            "'{key}' for {tool_name} must be a non-negative integer or a tab id."
        )),
        None => Err(format!(
            "Missing required argument '{key}' for {tool_name}."
        )),
    }
}

fn require_workspace_selector(
    args: &Map<String, Value>,
    key: &str,
    tool_name: &str,
) -> Result<(), String> {
    match args.get(key) {
        Some(Value::String(_)) => Ok(()),
        Some(v) if v.as_u64().is_some() => Ok(()),
        Some(_) => Err(format!(
            "'{key}' for {tool_name} must be a workspace name (string) or 0-based index (integer)."
        )),
        None => Err(format!(
            "Missing required argument '{key}' for {tool_name}."
        )),
    }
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

fn workspace_selector_schema(description: &str) -> Value {
    json!({
        "oneOf": [
            { "type": "string" },
            { "type": "integer", "minimum": 0 }
        ],
        "description": description
    })
}

fn open_tab_tool_schema() -> Value {
    json!({
        "name": "rusterm_open_tab",
        "description": "Open a new terminal tab in a workspace, optionally starting an interactive agent (claude, agy or codex) in an existing folder, or creating/reusing a sibling git worktree and running an initial command.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "auth_source":{"type":"string","enum":["native","oauth","api_key"]},
                "workspace": workspace_selector_schema("Target workspace name or 0-based index; defaults to the currently selected workspace."),
                "cwd": {
                    "type": "string",
                    "description": "Working directory for the new tab (required when 'agent' is set; or base repository path when combined with 'worktree')."
                },
                "agent": {
                    "type": "string",
                    "enum": crate::new_work::AGENTS,
                    "description": "Start this interactive agent in an existing 'cwd' using the shared launch rules. Cannot be combined with 'cmd', 'reuse_existing', 'worktree', 'branch', or 'base'."
                },
                "role": {
                    "type": "string",
                    "enum": crate::roles::AgentRole::NAMES,
                    "description": format!(
                        "Optional role default from the calling Profile (flags override profile defaults, which override built-in defaults; changing 'agent' drops prior model and effort). Note: '{}' is read-only when its agent supports it (currently {}; unsupported: {}, refused unless 'writable: true' is set by the user); '{}' writes files and reports read_only: false; and codex 'persistent' warns that messages queue (#510).",
                        crate::roles::read_only_pending_names(),
                        crate::roles::read_only_supported_agents(),
                        crate::roles::read_only_unsupported_agents(),
                        crate::roles::AgentRole::Planner.as_str()
                    )
                },
                "writable": {
                    "type": "boolean",
                    "description": "Explicit user opt-in allowing write access when 'role' is 'reviewer' and the agent has no reliable read-only mode (reports read_only: false). Agents must set this only when the user explicitly asked for it. Refused without role 'reviewer'."
                },
                "model": {
                    "type": "string",
                    "description": "Optional model when 'agent' is set."
                },
                "effort": {
                    "type": "string",
                    "description": "Optional reasoning effort when 'agent' is set (claude and agy: low, medium, high, xhigh, max; codex: lowercase letters mapped to -c model_reasoning_effort=<level>; checked against a fresh catalog when available, else allowed with a warning)."
                },
                "prompt": {
                    "type": "string",
                    "description": "Optional first task delivered once when 'agent' is set."
                },
                "prompt_file": {
                    "type": "string",
                    "description": "Optional path to a file with the first task, instead of 'prompt', when 'agent' is set."
                },
                "worktree": {
                    "type": "string",
                    "description": "Git worktree name to create or reuse using the workspace worktree_layout."
                },
                "branch": {
                    "type": "string",
                    "description": "Git branch name to check out or create for the sibling worktree."
                },
                "base": {
                    "type": "string",
                    "description": "Git base ref (branch, tag, or commit) when creating a new worktree branch."
                },
                "cmd": {
                    "type": "string",
                    "description": "Initial shell command to send to the tab after its PTY starts."
                },
                "session_name": {
                    "type": "string",
                    "description": "Name of the tab. It is not typed into the program in it."
                },
                "focus": {
                    "type": "boolean",
                    "description": "Whether to focus the opened tab and workspace (default: true)."
                },
                "reuse_existing": {
                    "type": "boolean",
                    "description": "If true, reuse an existing tab in the target workspace already in the same canonical cwd (default: false)."
                }
            },
            "additionalProperties": false
        }
    })
}

/// Returns the JSON Schema definitions for Rusterm MCP tools.
pub fn tool_definitions() -> Value {
    let mut tools = json!([
        {"name":"rusterm_list_profiles","description":concat!("List ", crate::names::app!(), " profiles visible to the caller, including read-only role defaults."),"inputSchema":{"type":"object","properties":{},"additionalProperties":false}},
        {
            "name": crate::new_work::TOOL,
            "description": concat!("Start a separate piece of work: a new git worktree on a new branch from the latest origin/main, a new ", crate::names::app!(), " tab in it and Claude Code, Antigravity CLI (agent agy), or Codex CLI (agent codex), with a first task. Never reuses a folder or a branch. It returns when the agent runs."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Short name of the worktree and, by default, of the branch."},
                    "workspace": {"type": "string"},
                    "branch": {"type": "string"},
                    "base": {"type": "string", "description": "Start here instead; nothing is fetched."},
                    "role": {
                        "type": "string",
                        "enum": crate::roles::AgentRole::NAMES,
                        "description": format!(
                            "Optional role default from the calling Profile (flags override profile defaults, which override built-in defaults; changing 'agent' drops prior model and effort). Note: '{}' is read-only when its agent supports it (currently {}; unsupported: {}, refused unless 'writable: true' is set by the user); '{}' writes files and reports read_only: false; and codex 'persistent' warns that messages queue (#510).",
                            crate::roles::read_only_pending_names(),
                            crate::roles::read_only_supported_agents(),
                            crate::roles::read_only_unsupported_agents(),
                            crate::roles::AgentRole::Planner.as_str()
                        )
                    },
                    "writable": {
                        "type": "boolean",
                        "description": "Explicit user opt-in allowing write access when 'role' is 'reviewer' and the agent has no reliable read-only mode (reports read_only: false). Agents must set this only when the user explicitly asked for it. Refused without role 'reviewer'."
                    },
                    "agent": {"type": "string", "enum": crate::new_work::AGENTS},
                    "model": {"type": "string"},
                    "effort": {"type": "string", "description": "How much the agent thinks (claude and agy: low, medium, high, xhigh, max; codex: lowercase letters mapped to -c model_reasoning_effort=<level>; checked against a fresh catalog when available, else allowed with a warning)."},
                    "session_name": {"type": "string", "description": "Name of the new tab; claude gets it too."},
                    "prompt": {"type": "string", "description": "The first task: goal, files, what done means."},
                    "prompt_file": {"type": "string", "description": "Absolute path of a file with the first task, instead of 'prompt'."},
                    "background": {"type": "boolean", "description": "Do not focus the new tab."}
                },
                "required": ["name"],
                "additionalProperties": false
            }
        },
        {"name":"rusterm_current_profile","description":format!("Show the calling {} profile, its default authentication source, and read-only role defaults ({}).", crate::names::APP, crate::roles::names_comma()),"inputSchema":{"type":"object","properties":{},"additionalProperties":false}},
        {"name":"rusterm_select_profile","description":"Select a profile by name or ID from outside a tab.","inputSchema":{"type":"object","properties":{"profile":{"type":"string"}},"required":["profile"],"additionalProperties":false}},
        {
            "name": "rusterm_list_workspaces",
            "description": concat!("List all ", crate::names::app!(), " workspaces with their index, name, folder, selection, pinned state, tab sort mode, tab counts, repository kind, and overall workspace sort mode."),
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_create_workspace",
            "description": concat!("Create a new ", crate::names::app!(), " workspace rooted at the specified folder."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "worktree_layout": {
                        "type": "string",
                        "enum": ["grouped","alongside"],
                        "description": "Where new worktrees go: `<checkout>-wt/<name>` or beside the main checkout. Defaults to alongside when the main checkout is in a folder named `main`, else to grouped."
                    },
                    "folder": {
                        "type": "string",
                        "description": "Path to the workspace root folder (supports '~' expansion)."
                    },
                    "name": {
                        "type": "string",
                        "description": "Optional display name for the workspace; defaults to the folder basename, or to the name of the folder above for a folder named `main`."
                    },
                    "select": {
                        "type": "boolean",
                        "description": "Whether to switch to the newly created workspace (default: true)."
                    }
                },
                "required": ["folder"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_update_workspace",
            "description": concat!("Update a ", crate::names::app!(), " workspace's folder and/or display name without disturbing existing running tabs."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "worktree_layout": {"type":"string","enum":["grouped","alongside"]},
                    "workspace": workspace_selector_schema("Optional workspace name or 0-based index to update; defaults to the currently selected workspace."),
                    "name": {
                        "type": "string",
                        "description": "New display name for the workspace; pass an empty string to derive the name from the workspace folder."
                    },
                    "folder": {
                        "type": "string",
                        "description": "New root folder path for the workspace (supports '~' expansion; must exist and be a directory)."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_select_workspace",
            "description": concat!("Switch the active ", crate::names::app!(), " workspace by exact name or 0-based index."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": workspace_selector_schema("Workspace name or 0-based index to select.")
                },
                "required": ["workspace"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_pin_workspace",
            "description": concat!("Pin, unpin, or toggle the pinned state of a ", crate::names::app!(), " workspace. Pinned workspaces stay fixed at the top of the sidebar in manual order and cannot be closed until unpinned."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": workspace_selector_schema("Workspace name or 0-based index to pin or unpin."),
                    "pinned": {
                        "type": "boolean",
                        "description": "Set true to pin, false to unpin, or omit to toggle."
                    }
                },
                "required": ["workspace"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_sort_workspaces",
            "description": "Set the sidebar sort order for unpinned workspaces ('manual', 'status', 'name', or 'recent'). Pinned workspaces always remain at the top in manual order.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "order": {
                        "type": "string",
                        "enum": ["manual", "status", "name", "recent"],
                        "description": "Sort mode for unpinned workspaces."
                    }
                },
                "required": ["order"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_discover_workspace",
            "description": concat!("Discover the structure of a workspace (single git repo with worktrees, group of child git repos, or plain folder) along with currently open ", crate::names::app!(), " session IDs."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": workspace_selector_schema("Optional workspace name or 0-based index; defaults to the currently selected workspace.")
                },
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_list_tabs",
            "description": "List terminal tabs across all workspaces, or filtered to a specific workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": workspace_selector_schema("Optional workspace name or 0-based index to filter tabs; omits filter to list tabs across all workspaces.")
                },
                "additionalProperties": false
            }
        },
        open_tab_tool_schema(),
        {
            "name": "rusterm_focus_tab",
            "description": "Focus a specific terminal tab by its session_id or tab id, switching workspaces if needed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": ["integer", "string"],
                        "minimum": 0,
                        "description": concat!("Numeric ", crate::names::app!(), " session_id, or the tab id (UUID), of the tab to focus.")
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_rename_tab",
            "description": "Give a tab a new name, by its session_id or tab id. Nothing is typed into the program in it, and Claude Code keeps the name of its conversation.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": ["integer", "string"],
                        "minimum": 0,
                        "description": concat!("Numeric ", crate::names::app!(), " session_id, or the tab id (UUID), of the tab to rename.")
                    },
                    "session_name": {"type": "string"}
                },
                "required": ["session_id", "session_name"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_pin_tab",
            "description": "Pin, unpin, or toggle the pinned state of a terminal tab by its session_id or tab id. Pinned tabs stay fixed on the left of the tab strip and cannot be closed until unpinned.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": ["integer", "string"],
                        "minimum": 0,
                        "description": concat!("Numeric ", crate::names::app!(), " session_id, or the tab id (UUID), of the tab to pin or unpin.")
                    },
                    "pinned": {
                        "type": "boolean",
                        "description": "Set true to pin, false to unpin, or omit to toggle."
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_move_tab",
            "description": "Move a terminal tab within its own partition (pinned or unpinned) by a relative delta or target 0-based index. Moving an unpinned tab switches the workspace's tab sort mode to 'manual'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": ["integer", "string"],
                        "minimum": 0,
                        "description": concat!("Numeric ", crate::names::app!(), " session_id, or the tab id (UUID), of the tab to move.")
                    },
                    "delta": {
                        "type": "integer",
                        "description": "Relative offset (-1 for left, +1 for right). Mutually exclusive with 'index'."
                    },
                    "index": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Target 0-based index within the tab's pin partition. Mutually exclusive with 'delta'."
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_sort_tabs",
            "description": "Set the tab sort order ('manual', 'status', 'name', or 'recent') for a workspace's unpinned tabs. Pinned tabs always remain at the left in manual order.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": workspace_selector_schema("Optional workspace name or 0-based index; defaults to the currently selected workspace."),
                    "order": {
                        "type": "string",
                        "enum": ["manual", "status", "name", "recent"],
                        "description": "Sort mode for unpinned tabs in the target workspace."
                    }
                },
                "required": ["order"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_close_tab",
            "description": "Close a specific terminal tab. By default soft-closes it (keeping its PTY alive during the 60s undo grace window for instant revival via rusterm_reopen_tab); set force=true to terminate the PTY immediately.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": ["integer", "string"],
                        "minimum": 0,
                        "description": concat!("Numeric ", crate::names::app!(), " session_id, or the tab id (UUID), of the tab to close.")
                    },
                    "force": {
                        "type": "boolean",
                        "description": "If true, immediately terminate the PTY instead of parking it for undo revival (default: false)."
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_reopen_tab",
            "description": "Reopen the most recently closed tab across workspaces (LIFO). Revives the live PTY instantaneously if still within the undo grace window, or opens a fresh tab at the original folder and runs 'claude --resume <id>' when a Claude session ID was recorded. When the shell did not start, for example because the folder is gone, the tab is open without a shell and 'shell_error' has the reason; the next call takes the next older tab.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_list_closed_tabs",
            "description": "List recently closed tabs available to reopen (most recent first), including workspace, folder, session_name, claude_session_id, waiting_claude_session_id (a conversation that was not resumed because it may still run), whether the live PTY is still parked, and seconds since close.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_tab_status",
            "description": "Retrieve detailed status information (folder, branch, program, status, session_name, task summary, exit status) for a terminal tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": ["integer", "string"],
                        "minimum": 0,
                        "description": concat!("Numeric ", crate::names::app!(), " session_id, or the tab id (UUID), of the tab.")
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_read_screen",
            "description": "Read the most recent lines of terminal screen/scrollback output from a tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": ["integer", "string"],
                        "minimum": 0,
                        "description": concat!("Numeric ", crate::names::app!(), " session_id, or the tab id (UUID), of the tab to read.")
                    },
                    "lines": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 2000,
                        "description": "Maximum number of trailing lines to return (default: 80, max: 2000)."
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_send_input",
            "description": "Send text input to a terminal tab's PTY, optionally pressing Enter or wrapping in bracketed paste sequences.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": ["integer", "string"],
                        "minimum": 0,
                        "description": concat!("Numeric ", crate::names::app!(), " session_id, or the tab id (UUID), of the target tab.")
                    },
                    "text": {
                        "type": "string",
                        "description": "Text to write into the tab's PTY."
                    },
                    "enter": {
                        "type": "boolean",
                        "description": "Whether to append a carriage return after 'text' (default: true)."
                    },
                    "paste": {
                        "type": "boolean",
                        "description": "Whether to wrap 'text' in bracketed paste escape sequences (default: false)."
                    }
                },
                "required": ["session_id", "text"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_config_auto_nudge",
            "description": "Read or update the Global (App-level) Auto-Ask Nudge default ('on' or 'off').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "enabled": {
                        "type": "string",
                        "enum": ["on", "off"],
                        "description": "Set Global Auto-Ask default ('on' or 'off'). Omit to read current value."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_set_tab_auto_nudge",
            "description": concat!("Set the per-tab 3-state Auto-Ask Nudge override ('inherit', 'on', or 'off') and sync immediately to ", crate::names::daemon!(), "."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": ["integer", "string"], "minimum": 0 },
                    "target": { "type": "string" },
                    "caller_workspace": { "type": "string" },
                    "mode": { "type": "string", "enum": ["inherit", "on", "off"] }
                },
                "required": ["mode"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_wait_session",
            "description": "Get a single status snapshot using a session_id, a tab id or a target selector. This call returns immediately.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": ["integer", "string"], "minimum": 0 },
                    "target": { "type": "string" },
                    "caller_workspace": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_send_message",
            "description": "Immediately submit a labeled message as terminal input to a tab or '@all' in the workspace. Verify the target agent is ready first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to": { "type": "string" },
                    "message": { "type": "string" },
                    "from_session_id": { "type": "integer", "minimum": 0 },
                    "from_label": { "type": "string" },
                    "caller_workspace": { "type": "string" }
                },
                "required": ["to", "message"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_message_history",
            "description": concat!("Return recent cross-session messages from ", crate::names::app!(), "'s message history ring buffer."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string" },
                    "session_id": { "type": ["integer", "string"], "minimum": 0 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500 }
                },
                "additionalProperties": false
            }
        }
    ]);
    if ask::offered() {
        tools
            .as_array_mut()
            .unwrap()
            .push(crate::ask::tool_definition());
    }
    if crate::hive::enabled() {
        tools
            .as_array_mut()
            .unwrap()
            .extend(crate::hive::cli::tools());
    }
    tools
}
