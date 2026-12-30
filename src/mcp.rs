//! Zero-dependency Model Context Protocol (MCP) JSON-RPC 2.0 server over stdio.
//!
//! Speaks newline-delimited JSON-RPC 2.0 on `stdin`/`stdout` (never writing
//! diagnostic output to `stdout`) and forwards tool calls to the running
//! Rusterm instance over its local Unix domain control socket.

use crate::names::CLI;
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::Scope;

use serde_json::{json, Map, Value};

use crate::ask::mcp as ask;
use crate::caller::{as_json, Failed, Patience};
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

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MailPhase {
    ResultBeforeOutput,
    WriteBeforeRelease,
    WriteErrorHandled,
}

#[cfg(test)]
type MailPhaseHook = dyn Fn(MailPhase, &Value) + Send + Sync;

#[cfg(test)]
type EofGracefulHook = dyn Fn() + Send + Sync;

#[cfg(test)]
std::thread_local! {
    static FAIL_NEXT_MAIL_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MAIL_PHASE_HOOK: std::cell::RefCell<Option<Arc<MailPhaseHook>>> =
        const { std::cell::RefCell::new(None) };
    static EOF_GRACEFUL_HOOK: std::cell::RefCell<Option<Arc<EofGracefulHook>>> =
        const { std::cell::RefCell::new(None) };
}

const MAX_MAIL_WORKERS: usize = 8;

struct MailTask {
    id: Value,
    key: String,
    seq: u64,
    socket: PathBuf,
    rpc_method: &'static str,
    args_obj: Map<String, Value>,
    cancel: crate::ask::client::Cancel,
}

#[derive(Default)]
struct MailCallsState {
    in_flight: HashMap<String, (u64, crate::ask::client::Cancel)>,
    queue: VecDeque<MailTask>,
    running: bool,
    closed: bool,
    worker_started: bool,
}

#[derive(Clone, Default)]
struct MailCalls(Arc<(Mutex<MailCallsState>, Condvar)>);

impl MailCalls {
    fn lock(&self) -> std::sync::MutexGuard<'_, MailCallsState> {
        self.0 .0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Cancels `id` immediately without waiting on the output lock. A queued
    /// task is synchronously removed from the queue (freeing its capacity slot
    /// at once), while an actively running task keeps the physical `running`
    /// slot until the worker exits.
    fn cancel(&self, id: &Value, active_ids: &ask::ActiveIds) {
        let key = id.to_string();
        let removed = {
            let mut state = self.lock();
            let entry = state.in_flight.remove(&key);
            if let Some((seq, ref cancel)) = entry {
                cancel.cancel();
                state.queue.retain(|t| t.seq != seq);
            }
            entry
        };
        if let Some((seq, _)) = removed {
            active_ids.release(&key, seq);
        }
    }

    /// Clean stdin EOF: stop accepting new jobs and let the sequential FIFO
    /// worker drain already-accepted mail calls in order.
    fn finish_gracefully(&self) {
        self.lock().closed = true;
        self.0 .1.notify_all();
        #[cfg(test)]
        EOF_GRACEFUL_HOOK.with(|slot| {
            if let Some(ref hook) = *slot.borrow() {
                hook();
            }
        });
    }

    /// Stdin I/O error or broken stdout: cancel all queued/in-flight mail
    /// calls immediately, release their ID reservations, and wake the worker.
    fn cancel_all(&self, active_ids: &ask::ActiveIds) {
        let cleared: Vec<(String, u64)> = {
            let mut state = self.lock();
            state.closed = true;
            let entries: Vec<(String, u64)> = state
                .in_flight
                .drain()
                .map(|(key, (seq, cancel))| {
                    cancel.cancel();
                    (key, seq)
                })
                .collect();
            state.queue.clear();
            entries
        };
        for (key, seq) in cleared {
            active_ids.release(&key, seq);
        }
        self.0 .1.notify_all();
    }

    fn take<'scope, W: Write + Send>(
        &self,
        message: &Value,
        socket: &Path,
        writer: &'scope Mutex<W>,
        scope: &'scope Scope<'scope, '_>,
        active_ids: &ask::ActiveIds,
        ask_calls: &ask::Calls,
    ) -> bool {
        let Some(params_obj) = message.get("params").and_then(Value::as_object) else {
            return false;
        };
        if message["method"] != "tools/call" {
            return false;
        }
        let Some(tool_name) = params_obj.get("name").and_then(Value::as_str) else {
            return false;
        };
        let Some(rpc_method) = crate::mailbox::rpc::mail_tool_to_rpc_method(tool_name) else {
            return false;
        };
        let id = message["id"].clone();
        if id.is_null() {
            return false;
        }
        if active_ids.has_write_error() {
            return true;
        }
        let args_obj = match params_obj.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => {
                self.write_err_or_record(
                    writer,
                    &jsonrpc_result(
                        id,
                        tool_error_result(
                            &"Invalid tool arguments: 'arguments' must be a JSON object.".into(),
                        ),
                    ),
                    active_ids,
                    ask_calls,
                );
                return true;
            }
        };
        let max_body = crate::mailbox::MailboxLimits::default().max_body_bytes;
        if let Err(err) = crate::mailbox::parse_mail_mcp_call(tool_name, &args_obj, max_body) {
            self.write_err_or_record(
                writer,
                &jsonrpc_result(id, tool_error(&err.to_string())),
                active_ids,
                ask_calls,
            );
            return true;
        }

        let key = id.to_string();
        let Some(seq) = active_ids.try_reserve(&key) else {
            self.write_err_or_record(
                writer,
                &jsonrpc_error(
                    id,
                    ERR_INVALID_REQUEST,
                    "Invalid Request: duplicate in-flight request id",
                ),
                active_ids,
                ask_calls,
            );
            return true;
        };
        let (spawn_worker, reply_id_on_err) = {
            let mut state = self.lock();
            if state.closed || active_ids.has_write_error() {
                drop(state);
                active_ids.release(&key, seq);
                return true;
            }
            if usize::from(state.running) + state.queue.len() >= MAX_MAIL_WORKERS {
                drop(state);
                active_ids.release(&key, seq);
                self.write_err_or_record(
                    writer,
                    &jsonrpc_result(
                        id,
                        tool_error_result(
                            &"too many concurrent mailbox calls; nothing was done".into(),
                        ),
                    ),
                    active_ids,
                    ask_calls,
                );
                return true;
            }
            let cancel = crate::ask::client::Cancel::default();
            state.in_flight.insert(key.clone(), (seq, cancel.clone()));
            let reply_id = id.clone();
            state.queue.push_back(MailTask {
                id,
                key: key.clone(),
                seq,
                socket: socket.to_owned(),
                rpc_method,
                args_obj,
                cancel,
            });
            let start = !state.worker_started;
            if start {
                state.worker_started = true;
            }
            (start, reply_id)
        };
        self.0 .1.notify_one();

        if spawn_worker {
            let calls = self.clone();
            let ids = active_ids.clone();
            let asks = ask_calls.clone();
            #[cfg(test)]
            let inject_spawn_fail = FAIL_NEXT_MAIL_SPAWN.with(|slot| slot.replace(false));
            #[cfg(test)]
            let mail_phase_hook = MAIL_PHASE_HOOK.with(|slot| slot.borrow().clone());
            #[cfg(not(test))]
            let inject_spawn_fail = false;
            let spawned = if inject_spawn_fail {
                Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "injected mail worker spawn failure",
                ))
            } else {
                std::thread::Builder::new()
                    .name("mail-mcp-worker".into())
                    .spawn_scoped(scope, move || loop {
                        let task = {
                            let mut state = calls.lock();
                            loop {
                                if let Some(task) = state.queue.pop_front() {
                                    state.running = true;
                                    break Some(task);
                                }
                                if state.closed {
                                    state.running = false;
                                    state.worker_started = false;
                                    break None;
                                }
                                state = calls
                                    .0
                                     .1
                                    .wait(state)
                                    .unwrap_or_else(PoisonError::into_inner);
                            }
                        };
                        let Some(task) = task else {
                            break;
                        };
                        let outcome = if task.cancel.is_cancelled() {
                            Ok(None)
                        } else {
                            let mut patience = Patience::of_a_tool();
                            crate::caller::ask_cancellable(
                                &task.socket,
                                task.rpc_method,
                                Value::Object(task.args_obj),
                                &mut patience,
                                &task.cancel,
                            )
                        };
                        #[cfg(test)]
                        let observed_id = task.id.clone();
                        #[cfg(test)]
                        if let Some(ref hook) = mail_phase_hook {
                            hook(MailPhase::ResultBeforeOutput, &observed_id);
                        }
                        let result = match outcome {
                            Ok(None) => None,
                            Ok(Some(result)) => {
                                if result.get("ok").and_then(Value::as_bool) == Some(false) {
                                    let text = serde_json::to_string_pretty(&result)
                                        .unwrap_or_else(|_| result.to_string());
                                    let mut err_val = tool_error(&text);
                                    err_val["structuredContent"] = result;
                                    Some(err_val)
                                } else {
                                    let text = serde_json::to_string_pretty(&result)
                                        .unwrap_or_else(|_| result.to_string());
                                    Some(json!({
                                        "content": [{ "type": "text", "text": text }],
                                        "isError": false
                                    }))
                                }
                            }
                            Err(err) => Some(tool_error_result(&err)),
                        };
                        // Lock order: writer -> ActiveIds. Atomically claim and
                        // release the ID inside the writer critical section so
                        // cancellation never waits on output and stale replies
                        // are never written.
                        let write_err = {
                            let mut w = writer.lock().unwrap_or_else(PoisonError::into_inner);
                            if !ids.claim_and_release(&task.key, task.seq) {
                                None
                            } else if let Some(res) = result {
                                ask::write_locked(&mut *w, &jsonrpc_result(task.id, res)).err()
                            } else {
                                None
                            }
                        };
                        let had_write_err = if let Some(err) = write_err {
                            ids.record_write_error(&err);
                            true
                        } else {
                            false
                        };
                        #[cfg(test)]
                        if let Some(ref hook) = mail_phase_hook {
                            hook(MailPhase::WriteBeforeRelease, &observed_id);
                        }
                        {
                            let mut state = calls.lock();
                            if state
                                .in_flight
                                .get(&task.key)
                                .is_some_and(|(s, _)| *s == task.seq)
                            {
                                state.in_flight.remove(&task.key);
                            }
                            state.running = false;
                        }
                        if had_write_err {
                            calls.cancel_all(&ids);
                            asks.cancel_all(&ids);
                            {
                                let mut state = calls.lock();
                                state.worker_started = false;
                            }
                            #[cfg(test)]
                            if let Some(ref hook) = mail_phase_hook {
                                hook(MailPhase::WriteErrorHandled, &observed_id);
                            }
                            break;
                        }
                    })
            };
            if let Err(err) = spawned {
                {
                    let mut state = self.lock();
                    state.queue.retain(|t| t.seq != seq);
                    if state.in_flight.get(&key).is_some_and(|(s, _)| *s == seq) {
                        state.in_flight.remove(&key);
                    }
                    state.worker_started = false;
                }
                active_ids.release(&key, seq);
                let why = format!("failed to spawn mailbox worker ({err}); nothing was done");
                self.write_err_or_record(
                    writer,
                    &jsonrpc_result(reply_id_on_err, tool_error_result(&why.into())),
                    active_ids,
                    ask_calls,
                );
            }
        }
        true
    }

    fn write_err_or_record<W: Write>(
        &self,
        writer: &Mutex<W>,
        message: &Value,
        active_ids: &ask::ActiveIds,
        ask_calls: &ask::Calls,
    ) {
        if let Err(err) = ask::write(writer, message) {
            active_ids.record_write_error(&err);
            self.cancel_all(active_ids);
            ask_calls.cancel_all(active_ids);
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
    let active_ids = ask::ActiveIds::default();
    // The calls of the question tool wait beside the other requests.
    let calls = ask::Calls::default();
    let mail_calls = MailCalls::default();
    {
        let cancel_ids = active_ids.clone();
        let cancel_asks = calls.clone();
        let cancel_mails = mail_calls.clone();
        active_ids.on_write_error(Arc::new(move || {
            cancel_mails.cancel_all(&cancel_ids);
            cancel_asks.cancel_all(&cancel_ids);
        }));
    }
    let served = std::thread::scope(|scope| {
        let mut serve = || -> io::Result<()> {
            let mut line = String::new();
            loop {
                if let Some(err) = active_ids.take_write_error() {
                    return Err(err);
                }
                line.clear();
                let read = reader.read_line(&mut line)?;
                if let Some(err) = active_ids.take_write_error() {
                    return Err(err);
                }
                if read == 0 {
                    return Ok(());
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                let response = match serde_json::from_str::<Value>(trimmed) {
                    Ok(message) if message["method"] == "notifications/cancelled" => {
                        let req_id = &message["params"]["requestId"];
                        calls.cancel(req_id, &active_ids);
                        mail_calls.cancel(req_id, &active_ids);
                        None
                    }
                    Ok(message) if is_duplicate_inflight_id(&message, &active_ids) => {
                        let id = message.get("id").cloned().unwrap_or(Value::Null);
                        Some(jsonrpc_error(
                            id,
                            ERR_INVALID_REQUEST,
                            "Invalid Request: duplicate in-flight request id",
                        ))
                    }
                    Ok(message)
                        if calls.take(&message, socket.to_owned(), &writer, scope, &active_ids) =>
                    {
                        None
                    }
                    Ok(message)
                        if mail_calls.take(
                            &message,
                            socket,
                            &writer,
                            scope,
                            &active_ids,
                            &calls,
                        ) =>
                    {
                        None
                    }
                    Ok(message) => handle_message(&message, socket),
                    Err(err) => Some(jsonrpc_error(
                        Value::Null,
                        ERR_PARSE,
                        &format!("Parse error: {err}"),
                    )),
                };

                if let Some(resp) = response {
                    if let Err(err) = ask::write(&writer, &resp) {
                        active_ids.record_write_error(&err);
                        return Err(active_ids.take_write_error().unwrap_or(err));
                    }
                }
            }
        };
        let served = serve();
        // Nobody can hear question answers any more.
        calls.cancel_all(&active_ids);
        if served.is_ok() {
            // Clean stdin EOF: drain already-accepted mail calls in FIFO order.
            mail_calls.finish_gracefully();
            served
        } else {
            // Stdin/stdout I/O error: abort pending/in-flight mail calls immediately.
            mail_calls.cancel_all(&active_ids);
            served
        }
    });
    // Check for any stdout write error recorded during post-EOF mail drain
    // strictly after `thread::scope` has joined all workers. Primary stdin
    // errors already returned `Err` and always take precedence.
    if served.is_ok() {
        if let Some(err) = active_ids.take_write_error() {
            return Err(err);
        }
    }
    served
}

fn is_duplicate_inflight_id(message: &Value, active_ids: &ask::ActiveIds) -> bool {
    let Some(obj) = message.as_object() else {
        return false;
    };
    let Some(id) = obj.get("id").filter(|id| !id.is_null()) else {
        return false;
    };
    if obj
        .get("method")
        .and_then(Value::as_str)
        .is_some_and(|m| m.starts_with("notifications/"))
    {
        return false;
    }
    active_ids.contains(&id.to_string())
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

    if let Some(rpc_method) = crate::mailbox::rpc::mail_tool_to_rpc_method(tool_name) {
        return jsonrpc_result(
            id,
            handle_mail_tool_call(tool_name, rpc_method, params_obj, socket),
        );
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
        && ["agent", "model", "effort", "prompt", "prompt_file"]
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

fn handle_mail_tool_call(
    tool_name: &str,
    rpc_method: &str,
    params_obj: &Map<String, Value>,
    socket: &Path,
) -> Value {
    let args_obj = match params_obj.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return tool_error_result(
                &"Invalid tool arguments: 'arguments' must be a JSON object.".into(),
            );
        }
    };
    let max_body = crate::mailbox::MailboxLimits::default().max_body_bytes;
    if let Err(err) = crate::mailbox::parse_mail_mcp_call(tool_name, &args_obj, max_body) {
        return tool_error(&err.to_string());
    }
    // Never call `cli::add_caller`: mailbox identity is derived strictly by the
    // server from OS peer credentials matched to PTY owner spawn pins.
    let mut patience = Patience::of_a_tool();
    match crate::caller::ask(socket, rpc_method, Value::Object(args_obj), &mut patience) {
        Ok(result) => {
            if result.get("ok").and_then(Value::as_bool) == Some(false) {
                let text =
                    serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string());
                let mut err_val = tool_error(&text);
                err_val["structuredContent"] = result;
                return err_val;
            }
            let text = serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string());
            json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false
            })
        }
        Err(err) => tool_error_result(&err),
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
            request.workspace = crate::cli::env_default_workspace();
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
            request.workspace =
                crate::cli::env_default_workspace().map(|ws| crate::cli::workspace_param(&ws));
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
    result["structuredContent"] = as_json(failed.outcome, &message);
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
                "model": {
                    "type": "string",
                    "description": "Optional model when 'agent' is set."
                },
                "effort": {
                    "type": "string",
                    "enum": crate::effort::LEVELS,
                    "description": "Optional effort when 'agent' is claude or agy (refused for codex)."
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
        {"name":"rusterm_list_profiles","description":concat!("List ", crate::names::app!(), " profiles visible to the caller."),"inputSchema":{"type":"object","properties":{},"additionalProperties":false}},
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
                    "agent": {"type": "string", "enum": crate::new_work::AGENTS},
                    "model": {"type": "string"},
                    "effort": {"type": "string", "enum": crate::effort::LEVELS, "description": "How much the agent thinks (claude and agy; refused for codex)."},
                    "session_name": {"type": "string", "description": "Name of the new tab; claude gets it too."},
                    "prompt": {"type": "string", "description": "The first task: goal, files, what done means."},
                    "prompt_file": {"type": "string", "description": "Absolute path of a file with the first task, instead of 'prompt'."},
                    "background": {"type": "boolean", "description": "Do not focus the new tab."}
                },
                "required": ["name"],
                "additionalProperties": false
            }
        },
        {"name":"rusterm_current_profile","description":concat!("Show the calling ", crate::names::app!(), " profile and its default authentication source."),"inputSchema":{"type":"object","properties":{},"additionalProperties":false}},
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
    if let Some(mail_tools) = crate::mailbox::mail_mcp_tool_definitions().as_array() {
        tools
            .as_array_mut()
            .unwrap()
            .extend(mail_tools.iter().cloned());
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::Read;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    const WAIT_LIMIT: Duration = Duration::from_secs(3);

    struct ShortTempDir(PathBuf);

    impl ShortTempDir {
        fn new(prefix: &str) -> Self {
            static NONCE: AtomicU64 = AtomicU64::new(0);
            let pid = std::process::id();
            for _ in 0..32 {
                let n = NONCE.fetch_add(1, Ordering::Relaxed);
                let path = PathBuf::from(format!("/tmp/{prefix}-{pid}-{n}"));
                let mut builder = std::fs::DirBuilder::new();
                builder.mode(0o700);
                if builder.create(&path).is_ok() {
                    return Self(path);
                }
            }
            panic!("failed to create unique 0700 temp directory under /tmp");
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ShortTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct ChannelReader {
        rx: mpsc::Receiver<String>,
        buf: VecDeque<u8>,
    }

    impl Read for ChannelReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.buf.is_empty() {
                match self.rx.recv() {
                    Ok(line) => self.buf.extend(line.into_bytes()),
                    Err(_) => return Ok(0),
                }
            }
            let n = out.len().min(self.buf.len());
            for (dst, src) in out[..n].iter_mut().zip(self.buf.drain(..n)) {
                *dst = src;
            }
            Ok(n)
        }
    }

    struct ChannelWriter {
        tx: mpsc::SyncSender<Value>,
        partial: Vec<u8>,
    }

    impl Write for ChannelWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.partial.extend_from_slice(buf);
            while let Some(pos) = self.partial.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.partial.drain(..=pos).collect();
                let value: Value = serde_json::from_slice(&line)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                let _ = self.tx.try_send(value);
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct ServerGuard {
        stop: Arc<AtomicBool>,
        release_tx: mpsc::SyncSender<()>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for ServerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = self.release_tx.try_send(());
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn mail_tool_call_is_nonblocking_and_cancellable_by_matching_id() {
        let dir = ShortTempDir::new("mcp-mail-cxl");
        let sock_path = dir.path().join("c.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind synthetic control socket");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let (mail_seen_tx, mail_seen_rx) = mpsc::sync_channel::<String>(1);
        let (peer_closed_tx, peer_closed_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);

        let server_thread = std::thread::Builder::new()
            .name("mcp-mail-cancel-peer".into())
            .spawn(move || {
                let deadline = Instant::now() + WAIT_LIMIT;
                let stream = loop {
                    if stop_bg.load(Ordering::SeqCst) || Instant::now() >= deadline {
                        return;
                    }
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => return,
                    }
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                let mut reader = io::BufReader::new(stream.try_clone().expect("clone stream"));
                let mut req_line = String::new();
                loop {
                    if stop_bg.load(Ordering::SeqCst) || Instant::now() >= deadline {
                        return;
                    }
                    match reader.read_line(&mut req_line) {
                        Ok(0) => return,
                        Ok(_) => break,
                        Err(err)
                            if err.kind() == io::ErrorKind::WouldBlock
                                || err.kind() == io::ErrorKind::TimedOut =>
                        {
                            continue;
                        }
                        Err(_) => return,
                    }
                }
                let req: Value = serde_json::from_str(req_line.trim()).expect("parse control req");
                let method = req["method"].as_str().unwrap_or_default().to_owned();
                let _ = mail_seen_tx.try_send(method);

                // Hold the socket open without replying until either released or client closes.
                let mut probe = [0u8; 1];
                let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
                loop {
                    if stop_bg.load(Ordering::SeqCst) || Instant::now() >= deadline {
                        return;
                    }
                    if release_rx.try_recv().is_ok() {
                        return;
                    }
                    match (&stream).read(&mut probe) {
                        Ok(0) => {
                            let _ = peer_closed_tx.try_send(());
                            return;
                        }
                        Err(err)
                            if err.kind() == io::ErrorKind::WouldBlock
                                || err.kind() == io::ErrorKind::TimedOut =>
                        {
                            continue;
                        }
                        Err(_) => {
                            let _ = peer_closed_tx.try_send(());
                            return;
                        }
                        Ok(_) => continue,
                    }
                }
            })
            .expect("spawn synthetic control peer");
        let guard = ServerGuard {
            stop,
            release_tx: release_tx.clone(),
            thread: Some(server_thread),
        };

        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<String>(8);
        let (stdout_tx, stdout_rx) = mpsc::sync_channel::<Value>(8);
        let (served_tx, served_rx) = mpsc::sync_channel::<io::Result<()>>(1);
        let sock_for_serve = sock_path.clone();

        std::thread::Builder::new()
            .name("mcp-serve-io-test".into())
            .spawn(move || {
                let reader = io::BufReader::new(ChannelReader {
                    rx: stdin_rx,
                    buf: VecDeque::new(),
                });
                let writer = ChannelWriter {
                    tx: stdout_tx,
                    partial: Vec::new(),
                };
                let _ = served_tx.try_send(serve_io(reader, writer, &sock_for_serve));
            })
            .expect("spawn serve_io");

        // 1. Send valid mail.list tool call (held unanswered by peer).
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "tools/call",
                    "params": {
                        "name": "rusterm_mail_list",
                        "arguments": {}
                    }
                })
                .to_string()
                    + "\n",
            )
            .expect("send mail tool call");
        let method = mail_seen_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("control peer must receive mail.list request");
        assert_eq!(method, "mail.list");

        // 2. Cancel an unrelated id; must not abort id 10.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": { "requestId": 999 }
                })
                .to_string()
                    + "\n",
            )
            .expect("send wrong-id cancel");

        // 3. Send ping while mail.list is still held unanswered; ping MUST reply immediately.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "ping"
                })
                .to_string()
                    + "\n",
            )
            .expect("send ping");

        let ping_resp = stdout_rx.recv_timeout(WAIT_LIMIT);
        let Ok(ping_resp) = ping_resp else {
            // Release held socket so the blocked serve_io thread exits cleanly on RED.
            let _ = release_tx.try_send(());
            drop(stdin_tx);
            let _ = served_rx.recv_timeout(WAIT_LIMIT);
            drop(guard);
            panic!("serve_io blocked ping while rusterm_mail_list was waiting for control reply");
        };
        assert_eq!(ping_resp["id"], json!(11));
        assert_eq!(ping_resp["result"], json!({}));

        // Wrong-id cancel must not have closed the mail.list peer socket.
        assert!(
            peer_closed_rx.try_recv().is_err(),
            "cancelling unrelated requestId 999 must not close request 10"
        );

        // 4. Cancel the matching mail.list id; worker must stop waiting (close peer socket).
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": { "requestId": 10 }
                })
                .to_string()
                    + "\n",
            )
            .expect("send matching cancel");

        let closed = peer_closed_rx.recv_timeout(WAIT_LIMIT);
        let _ = release_tx.try_send(());
        drop(stdin_tx);
        let _ = served_rx.recv_timeout(WAIT_LIMIT);
        drop(guard);
        assert!(
            closed.is_ok(),
            "matching notifications/cancelled for requestId 10 must stop waiting on control socket"
        );
    }

    struct FailNextSpawnGuard;

    impl FailNextSpawnGuard {
        fn arm() -> Self {
            FAIL_NEXT_MAIL_SPAWN.with(|slot| slot.set(true));
            Self
        }
    }

    impl Drop for FailNextSpawnGuard {
        fn drop(&mut self) {
            FAIL_NEXT_MAIL_SPAWN.with(|slot| slot.set(false));
        }
    }

    type MultiPeerResponder = Arc<dyn Fn(usize, &Value) -> Option<Value> + Send + Sync>;

    fn spawn_multi_peer(
        sock_path: PathBuf,
        reply_with: Option<MultiPeerResponder>,
    ) -> (
        mpsc::Receiver<String>,
        mpsc::Receiver<()>,
        Arc<std::sync::atomic::AtomicUsize>,
        ServerGuard,
    ) {
        let listener = UnixListener::bind(&sock_path).expect("bind synthetic control socket");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_bg = Arc::clone(&accepted);
        let (seen_tx, seen_rx) = mpsc::sync_channel::<String>(16);
        let (closed_tx, closed_rx) = mpsc::sync_channel::<()>(16);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);

        let server_thread = std::thread::Builder::new()
            .name("mcp-mail-multi-peer".into())
            .spawn(move || {
                let deadline = Instant::now() + WAIT_LIMIT;
                let mut idx = 0usize;
                let mut released = false;
                loop {
                    if stop_bg.load(Ordering::SeqCst) || Instant::now() >= deadline {
                        return;
                    }
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(_) => return,
                    };
                    idx += 1;
                    accepted_bg.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                    let mut reader = io::BufReader::new(stream.try_clone().expect("clone stream"));
                    let mut req_line = String::new();
                    let read_ok = loop {
                        if stop_bg.load(Ordering::SeqCst) || Instant::now() >= deadline {
                            return;
                        }
                        match reader.read_line(&mut req_line) {
                            Ok(0) => break false,
                            Ok(_) => break true,
                            Err(err)
                                if err.kind() == io::ErrorKind::WouldBlock
                                    || err.kind() == io::ErrorKind::TimedOut =>
                            {
                                continue;
                            }
                            Err(_) => break false,
                        }
                    };
                    if !read_ok {
                        let _ = closed_tx.try_send(());
                        continue;
                    }
                    let req: Value =
                        serde_json::from_str(req_line.trim()).expect("parse control req");
                    let method = req["method"].as_str().unwrap_or_default().to_owned();
                    let _ = seen_tx.try_send(method);

                    if let Some(ref responder) = reply_with {
                        if let Some(resp) = responder(idx, &req) {
                            let mut line = resp.to_string();
                            line.push('\n');
                            let _ = (&stream).write_all(line.as_bytes());
                            continue;
                        }
                    }

                    // Hold open until released or peer closes.
                    let mut probe = [0u8; 1];
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
                    loop {
                        if stop_bg.load(Ordering::SeqCst) || Instant::now() >= deadline {
                            return;
                        }
                        if released || release_rx.try_recv().is_ok() {
                            released = true;
                            let resp = json!({
                                "id": req["id"],
                                "ok": true,
                                "result": { "messages": [], "held_seq": idx }
                            });
                            let mut line = resp.to_string();
                            line.push('\n');
                            let _ = (&stream).write_all(line.as_bytes());
                            break;
                        }
                        match (&stream).read(&mut probe) {
                            Ok(0) => {
                                let _ = closed_tx.try_send(());
                                break;
                            }
                            Err(err)
                                if err.kind() == io::ErrorKind::WouldBlock
                                    || err.kind() == io::ErrorKind::TimedOut =>
                            {
                                continue;
                            }
                            Err(_) => {
                                let _ = closed_tx.try_send(());
                                break;
                            }
                            Ok(_) => continue,
                        }
                    }
                }
            })
            .expect("spawn synthetic multi peer");
        let guard = ServerGuard {
            stop,
            release_tx,
            thread: Some(server_thread),
        };
        (seen_rx, closed_rx, accepted, guard)
    }

    fn spawn_serve(
        sock_path: PathBuf,
    ) -> (
        mpsc::SyncSender<String>,
        mpsc::Receiver<Value>,
        mpsc::Receiver<io::Result<()>>,
    ) {
        spawn_serve_inner(sock_path, false)
    }

    fn spawn_serve_inner(
        sock_path: PathBuf,
        fail_first_mail_spawn: bool,
    ) -> (
        mpsc::SyncSender<String>,
        mpsc::Receiver<Value>,
        mpsc::Receiver<io::Result<()>>,
    ) {
        spawn_serve_with_ask(sock_path, fail_first_mail_spawn, None)
    }

    fn spawn_serve_with_ask(
        sock_path: PathBuf,
        fail_first_mail_spawn: bool,
        ask_runner: Option<Arc<ask::AskRunnerHook>>,
    ) -> (
        mpsc::SyncSender<String>,
        mpsc::Receiver<Value>,
        mpsc::Receiver<io::Result<()>>,
    ) {
        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<String>(32);
        let (stdout_tx, stdout_rx) = mpsc::sync_channel::<Value>(32);
        let (served_tx, served_rx) = mpsc::sync_channel::<io::Result<()>>(1);
        std::thread::Builder::new()
            .name("mcp-serve-io-case".into())
            .spawn(move || {
                let _fail_guard = fail_first_mail_spawn.then(FailNextSpawnGuard::arm);
                let _ask_guard = ask_runner.map(ask::AskRunnerGuard::install);
                let reader = io::BufReader::new(ChannelReader {
                    rx: stdin_rx,
                    buf: VecDeque::new(),
                });
                let writer = ChannelWriter {
                    tx: stdout_tx,
                    partial: Vec::new(),
                };
                let _ = served_tx.try_send(serve_io(reader, writer, &sock_path));
            })
            .expect("spawn serve_io");
        (stdin_tx, stdout_rx, served_rx)
    }

    #[test]
    fn mail_worker_spawn_failure_returns_not_done_and_allows_retry() {
        let dir = ShortTempDir::new("mcp-mail-spw");
        let sock_path = dir.path().join("c.sock");
        let responder = Arc::new(|_idx: usize, req: &Value| {
            Some(json!({
                "id": req["id"],
                "ok": true,
                "result": { "messages": [] }
            }))
        });
        let (_seen_rx, _closed_rx, accepted, guard) =
            spawn_multi_peer(sock_path.clone(), Some(responder));
        let (stdin_tx, stdout_rx, served_rx) = spawn_serve_inner(sock_path, true);
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send first mail call");

        let first = stdout_rx.recv_timeout(WAIT_LIMIT);
        let Ok(first) = first else {
            drop(stdin_tx);
            let _ = served_rx.recv_timeout(WAIT_LIMIT);
            drop(guard);
            panic!(
                "spawn_scoped failure must immediately return explicit NotDone instead of hanging"
            );
        };
        assert_eq!(first["id"], json!(1));
        assert_eq!(first["result"]["isError"], json!(true));
        assert_eq!(
            first["result"]["structuredContent"]["outcome"],
            json!("not_done")
        );
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            0,
            "failed worker spawn must perform no external socket action"
        );

        // Second request must be able to spawn the worker and succeed cleanly.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send second mail call");
        let second = stdout_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("second mail call must succeed after spawn failure recovery");
        assert_eq!(second["id"], json!(2));
        assert_eq!(second["result"]["isError"], json!(false));
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        drop(stdin_tx);
        let _ = served_rx.recv_timeout(WAIT_LIMIT);
        drop(guard);
    }

    #[test]
    fn mail_and_ask_sharing_inflight_id_rejects_second_without_rpc() {
        let dir = ShortTempDir::new("mcp-mail-id");
        let sock_path = dir.path().join("c.sock");
        let responder = Arc::new(|idx: usize, req: &Value| {
            // Hold the very first mail.list unanswered; answer subsequent ones immediately.
            if idx == 1 {
                None
            } else {
                Some(json!({
                    "id": req["id"],
                    "ok": true,
                    "result": { "messages": [], "seq": idx }
                }))
            }
        });
        let (seen_rx, closed_rx, accepted, guard) =
            spawn_multi_peer(sock_path.clone(), Some(responder));
        let ask_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ask_calls_hook = Arc::clone(&ask_calls);
        let ask_runner: Arc<ask::AskRunnerHook> = Arc::new(move |_input, cancel| {
            ask_calls_hook.fetch_add(1, Ordering::SeqCst);
            let deadline = Instant::now() + WAIT_LIMIT;
            while Instant::now() < deadline {
                if cancel.is_cancelled() {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err("fake ask runner timed out".into())
        });
        let (stdin_tx, stdout_rx, served_rx) =
            spawn_serve_with_ask(sock_path, false, Some(ask_runner));

        // 1. Start mail.list with id 43 (held open on peer).
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 43,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send mail call 43");
        assert_eq!(
            seen_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("peer must receive mail.list 43"),
            "mail.list"
        );

        // 2. Send rusterm_ask_user sharing the same in-flight id 43.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 43,
                    "method": "tools/call",
                    "params": {
                        "name": "rusterm_ask_user",
                        "arguments": {
                            "questions": [{
                                "name": "q1",
                                "question": "pick one",
                                "options": [{"label": "a"}, {"label": "b"}]
                            }]
                        }
                    }
                })
                .to_string()
                    + "\n",
            )
            .expect("send colliding ask call 43");

        let colliding = stdout_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("colliding ask call must get immediate rejection");
        let is_duplicate_err = colliding["id"] == json!(43)
            && colliding["error"]["code"] == json!(ERR_INVALID_REQUEST);
        if !is_duplicate_err {
            let _ = guard.release_tx.try_send(());
            drop(stdin_tx);
            let _ = served_rx.recv_timeout(WAIT_LIMIT);
            drop(guard);
            panic!(
                "expected ERR_INVALID_REQUEST when ask shares in-flight id 43 with mail (ask_calls={}), got: {colliding}",
                ask_calls.load(Ordering::SeqCst)
            );
        }
        assert_eq!(
            ask_calls.load(Ordering::SeqCst),
            0,
            "colliding ask call must never invoke ask runner / RPC"
        );

        // 3. Wrong-id cancel must not disturb mail 43.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": { "requestId": 999 }
                })
                .to_string()
                    + "\n",
            )
            .expect("send wrong-id cancel");
        assert!(closed_rx.try_recv().is_err());

        // 4. Matching cancel stops mail 43 once.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": { "requestId": 43 }
                })
                .to_string()
                    + "\n",
            )
            .expect("send matching cancel");
        closed_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("matching cancel must close mail 43 socket");

        // 5. Reusing id 43 after completion/cancellation succeeds cleanly.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 43,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("reuse id 43");
        let reused = stdout_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("reused id 43 must succeed");
        assert_eq!(reused["id"], json!(43));
        assert_eq!(reused["result"]["isError"], json!(false));
        assert_eq!(accepted.load(Ordering::SeqCst), 2);

        drop(stdin_tx);
        let _ = served_rx.recv_timeout(WAIT_LIMIT);
        drop(guard);
    }

    #[test]
    fn ask_and_mail_sharing_inflight_id_rejects_second_without_rpc() {
        let dir = ShortTempDir::new("mcp-ask-id");
        let sock_path = dir.path().join("c.sock");
        let responder = Arc::new(|_idx: usize, req: &Value| {
            Some(json!({
                "id": req["id"],
                "ok": true,
                "result": { "messages": [] }
            }))
        });
        let (_seen_rx, _closed_rx, accepted, guard) =
            spawn_multi_peer(sock_path.clone(), Some(responder));

        let (ask_seen_tx, ask_seen_rx) = mpsc::sync_channel::<()>(1);
        let (ask_cancelled_tx, ask_cancelled_rx) = mpsc::sync_channel::<()>(1);
        let ask_runner: Arc<ask::AskRunnerHook> = Arc::new(move |_input, cancel| {
            let _ = ask_seen_tx.try_send(());
            let deadline = Instant::now() + WAIT_LIMIT;
            while Instant::now() < deadline {
                if cancel.is_cancelled() {
                    let _ = ask_cancelled_tx.try_send(());
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err("fake ask runner timed out".into())
        });
        let (stdin_tx, stdout_rx, served_rx) =
            spawn_serve_with_ask(sock_path, false, Some(ask_runner));

        // 1. Start rusterm_ask_user with id 44 (held by injected fake runner).
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 44,
                    "method": "tools/call",
                    "params": {
                        "name": "rusterm_ask_user",
                        "arguments": {
                            "questions": [{
                                "name": "q1",
                                "question": "pick one",
                                "options": [{"label": "a"}, {"label": "b"}]
                            }]
                        }
                    }
                })
                .to_string()
                    + "\n",
            )
            .expect("send ask call 44");
        ask_seen_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("fake ask runner must hold id 44");

        // 2. Send mail.list sharing the same in-flight id 44.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 44,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send colliding mail call 44");

        let colliding = stdout_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("colliding mail call must get immediate rejection");
        let is_duplicate_err = colliding["id"] == json!(44)
            && colliding["error"]["code"] == json!(ERR_INVALID_REQUEST);
        if !is_duplicate_err {
            drop(stdin_tx);
            let _ = served_rx.recv_timeout(WAIT_LIMIT);
            drop(guard);
            panic!(
                "expected ERR_INVALID_REQUEST when mail shares in-flight id 44 with ask (accepted={}), got: {colliding}",
                accepted.load(Ordering::SeqCst)
            );
        }
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            0,
            "colliding mail call must perform zero socket RPCs"
        );

        // 3. Wrong-id cancel must not cancel ask 44.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": { "requestId": 999 }
                })
                .to_string()
                    + "\n",
            )
            .expect("send wrong-id cancel");
        assert!(ask_cancelled_rx.try_recv().is_err());

        // 4. Matching cancel stops ask 44 once.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": { "requestId": 44 }
                })
                .to_string()
                    + "\n",
            )
            .expect("send matching cancel for ask 44");
        ask_cancelled_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("matching cancel must stop ask 44");

        // 5. Reusing id 44 after cancellation succeeds cleanly.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 44,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("reuse id 44");
        let reused = stdout_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("reused id 44 must succeed");
        assert_eq!(reused["id"], json!(44));
        assert_eq!(reused["result"]["isError"], json!(false));
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        drop(stdin_tx);
        let _ = served_rx.recv_timeout(WAIT_LIMIT);
        drop(guard);
    }

    #[test]
    fn ask_clean_eof_cancels_ask_while_draining_mail_in_fifo() {
        let dir = ShortTempDir::new("mcp-mix-eof");
        let sock_path = dir.path().join("c.sock");
        let responder = Arc::new(|_idx: usize, req: &Value| {
            Some(json!({
                "id": req["id"],
                "ok": true,
                "result": { "messages": [], "marker": "drained" }
            }))
        });
        let (_seen_rx, _closed_rx, accepted, guard) =
            spawn_multi_peer(sock_path.clone(), Some(responder));

        let (ask_seen_tx, ask_seen_rx) = mpsc::sync_channel::<()>(1);
        let (ask_cancelled_tx, ask_cancelled_rx) = mpsc::sync_channel::<()>(1);
        let ask_runner: Arc<ask::AskRunnerHook> = Arc::new(move |_input, cancel| {
            let _ = ask_seen_tx.try_send(());
            let deadline = Instant::now() + WAIT_LIMIT;
            while Instant::now() < deadline {
                if cancel.is_cancelled() {
                    let _ = ask_cancelled_tx.try_send(());
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err("fake ask runner timed out".into())
        });
        let (stdin_tx, stdout_rx, served_rx) =
            spawn_serve_with_ask(sock_path, false, Some(ask_runner));

        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 50,
                    "method": "tools/call",
                    "params": {
                        "name": "rusterm_ask_user",
                        "arguments": {
                            "questions": [{
                                "name": "q1",
                                "question": "pick one",
                                "options": [{"label": "a"}, {"label": "b"}]
                            }]
                        }
                    }
                })
                .to_string()
                    + "\n",
            )
            .expect("send ask call 50");
        ask_seen_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("fake ask runner must start id 50");

        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 51,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send mail call 51");
        drop(stdin_tx);

        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must finish cleanly on mixed EOF");
        assert!(served.is_ok());
        ask_cancelled_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("clean EOF must cancel in-flight ask call 50");

        let reply = stdout_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("clean EOF must drain accepted mail call 51");
        assert_eq!(reply["id"], json!(51));
        assert_eq!(reply["result"]["isError"], json!(false));
        assert!(reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("drained"));
        assert!(
            stdout_rx.try_recv().is_err(),
            "cancelled ask call 50 must emit no reply"
        );
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        drop(guard);
    }

    #[test]
    fn mail_queue_capacity_rejects_ninth_and_queued_cancel_skips_rpc() {
        let dir = ShortTempDir::new("mcp-mail-cap");
        let sock_path = dir.path().join("c.sock");
        let (seen_rx, _closed_rx, accepted, guard) = spawn_multi_peer(sock_path.clone(), None);
        let (stdin_tx, stdout_rx, served_rx) = spawn_serve(sock_path);

        // Fill all 8 slots (id 1 held on socket, id 2..=8 queued).
        for id in 1..=8 {
            stdin_tx
                .send(
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": "tools/call",
                        "params": { "name": "rusterm_mail_list", "arguments": {} }
                    })
                    .to_string()
                        + "\n",
                )
                .expect("send mail call");
        }
        assert_eq!(
            seen_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("first mail call must reach socket"),
            "mail.list"
        );

        // 9th must be rejected immediately without blocking ping.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 9,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send ninth mail call");
        let ninth = stdout_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("ninth mail call must be rejected immediately");
        assert_eq!(ninth["id"], json!(9));
        assert_eq!(ninth["result"]["isError"], json!(true));
        assert!(ninth["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("too many concurrent mailbox calls"));

        stdin_tx
            .send(json!({ "jsonrpc": "2.0", "id": 100, "method": "ping" }).to_string() + "\n")
            .expect("send ping");
        let ping = stdout_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("ping must reply immediately while queue is full");
        assert_eq!(ping["id"], json!(100));
        assert_eq!(ping["result"], json!({}));

        // Cancel all queued calls 2..=8 BEFORE releasing id 1.
        for id in 2..=8 {
            stdin_tx
                .send(
                    json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/cancelled",
                        "params": { "requestId": id }
                    })
                    .to_string()
                        + "\n",
                )
                .expect("cancel queued mail call");
        }
        let _ = guard.release_tx.try_send(());
        let first = stdout_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("released id 1 must complete");
        assert_eq!(first["id"], json!(1));
        assert_eq!(first["result"]["isError"], json!(false));

        drop(stdin_tx);
        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must exit cleanly");
        assert!(served.is_ok());
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            1,
            "cancelled queued requests 2..=8 and rejected 9 must never hit the socket"
        );
        drop(guard);
    }

    #[test]
    fn mail_clean_eof_drains_accepted_calls_in_fifo_order() {
        let dir = ShortTempDir::new("mcp-mail-fifo");
        let sock_path = dir.path().join("c.sock");
        let responder = Arc::new(|idx: usize, req: &Value| {
            let label = match idx {
                1 => "first",
                2 => "second",
                3 => "third",
                _ => "extra",
            };
            Some(json!({
                "id": req["id"],
                "ok": true,
                "result": { "messages": [], "marker": label }
            }))
        });
        let (_seen_rx, _closed_rx, accepted, guard) =
            spawn_multi_peer(sock_path.clone(), Some(responder));
        let (stdin_tx, stdout_rx, served_rx) = spawn_serve(sock_path);

        for id in [201, 202, 203] {
            stdin_tx
                .send(
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": "tools/call",
                        "params": { "name": "rusterm_mail_list", "arguments": {} }
                    })
                    .to_string()
                        + "\n",
                )
                .expect("send fifo mail call");
        }
        // Immediately close stdin (clean EOF) before replies come back.
        drop(stdin_tx);

        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must finish draining on clean EOF");
        assert!(served.is_ok());
        assert_eq!(accepted.load(Ordering::SeqCst), 3);

        let r1 = stdout_rx.recv_timeout(WAIT_LIMIT).expect("reply 201");
        let r2 = stdout_rx.recv_timeout(WAIT_LIMIT).expect("reply 202");
        let r3 = stdout_rx.recv_timeout(WAIT_LIMIT).expect("reply 203");
        assert_eq!(
            [&r1["id"], &r2["id"], &r3["id"]],
            [&json!(201), &json!(202), &json!(203)]
        );
        assert!(r1["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("first"));
        assert!(r2["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("second"));
        assert!(r3["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("third"));
        drop(guard);
    }

    #[test]
    fn mail_stdin_io_error_cancels_inflight_call_promptly() {
        struct ErrorAfterSeenReader {
            first: Option<Vec<u8>>,
            seen_rx: mpsc::Receiver<String>,
        }

        impl Read for ErrorAfterSeenReader {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if let Some(bytes) = self.first.take() {
                    let n = out.len().min(bytes.len());
                    out[..n].copy_from_slice(&bytes[..n]);
                    if n < bytes.len() {
                        self.first = Some(bytes[n..].to_vec());
                    }
                    return Ok(n);
                }
                let _ = self.seen_rx.recv_timeout(WAIT_LIMIT);
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "synthetic stdin error",
                ))
            }
        }

        let dir = ShortTempDir::new("mcp-mail-err");
        let sock_path = dir.path().join("c.sock");
        let (seen_rx, closed_rx, _accepted, guard) = spawn_multi_peer(sock_path.clone(), None);
        let (stdout_tx, _stdout_rx) = mpsc::sync_channel::<Value>(8);
        let (served_tx, served_rx) = mpsc::sync_channel::<io::Result<()>>(1);
        let first_line = json!({
            "jsonrpc": "2.0",
            "id": 301,
            "method": "tools/call",
            "params": { "name": "rusterm_mail_list", "arguments": {} }
        })
        .to_string()
            + "\n";
        let sock_for_serve = sock_path.clone();
        std::thread::Builder::new()
            .name("mcp-serve-io-err".into())
            .spawn(move || {
                let reader = io::BufReader::new(ErrorAfterSeenReader {
                    first: Some(first_line.into_bytes()),
                    seen_rx,
                });
                let writer = ChannelWriter {
                    tx: stdout_tx,
                    partial: Vec::new(),
                };
                let _ = served_tx.try_send(serve_io(reader, writer, &sock_for_serve));
            })
            .expect("spawn serve_io err case");

        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must return promptly on stdin error");
        assert!(served.is_err());
        let closed = closed_rx.recv_timeout(WAIT_LIMIT);
        let _ = guard.release_tx.try_send(());
        drop(guard);
        assert!(
            closed.is_ok(),
            "stdin I/O error must cancel in-flight mail call immediately"
        );
    }

    struct MailPhaseGuard(Option<Arc<MailPhaseHook>>);

    impl MailPhaseGuard {
        fn install(hook: Arc<MailPhaseHook>) -> Self {
            let prev = MAIL_PHASE_HOOK.with(|slot| slot.borrow_mut().replace(hook));
            Self(prev)
        }
    }

    impl Drop for MailPhaseGuard {
        fn drop(&mut self) {
            MAIL_PHASE_HOOK.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }

    #[test]
    fn mail_cancel_after_result_before_output_allows_reuse_without_stale_reply() {
        let dir = ShortTempDir::new("mcp-mail-race");
        let sock_path = dir.path().join("c.sock");
        let responder: MultiPeerResponder = Arc::new(|idx: usize, req: &Value| {
            let marker = if idx == 1 { "stale" } else { "fresh" };
            Some(json!({
                "id": req["id"],
                "ok": true,
                "result": { "messages": [], "marker": marker }
            }))
        });
        let (_seen_rx, _closed_rx, accepted, guard) =
            spawn_multi_peer(sock_path.clone(), Some(responder));

        let (paused_tx, paused_rx) = mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let first_once = Arc::new(AtomicBool::new(false));
        let phase_hook: Arc<MailPhaseHook> = Arc::new(move |phase, id| {
            if phase == MailPhase::ResultBeforeOutput
                && *id == json!(70)
                && !first_once.swap(true, Ordering::SeqCst)
            {
                let _ = paused_tx.try_send(());
                let rx = resume_rx.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = rx.recv_timeout(WAIT_LIMIT);
            }
        });

        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<String>(32);
        let (stdout_tx, stdout_rx) = mpsc::sync_channel::<Value>(32);
        let (served_tx, served_rx) = mpsc::sync_channel::<io::Result<()>>(1);
        let sock_for_serve = sock_path.clone();
        std::thread::Builder::new()
            .name("mcp-serve-mail-race".into())
            .spawn(move || {
                let _phase_guard = MailPhaseGuard::install(phase_hook);
                let reader = io::BufReader::new(ChannelReader {
                    rx: stdin_rx,
                    buf: VecDeque::new(),
                });
                let writer = ChannelWriter {
                    tx: stdout_tx,
                    partial: Vec::new(),
                };
                let _ = served_tx.try_send(serve_io(reader, writer, &sock_for_serve));
            })
            .expect("spawn serve_io");

        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 70,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send first mail 70");
        paused_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("first mail 70 must pause after result before output");

        // Cancel id 70 and synchronize with a ping barrier.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": { "requestId": 70 }
                })
                .to_string()
                    + "\n",
            )
            .expect("cancel mail 70");
        stdin_tx
            .send(json!({ "jsonrpc": "2.0", "id": 701, "method": "ping" }).to_string() + "\n")
            .expect("send ping barrier");
        let ping = stdout_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("ping barrier reply");
        assert_eq!(ping["id"], json!(701));

        // Reuse id 70 immediately after cancel + ping barrier, then send ping 702
        // as an acceptance barrier BEFORE resuming the paused FIFO worker.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 70,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("reuse mail 70");
        stdin_tx
            .send(json!({ "jsonrpc": "2.0", "id": 702, "method": "ping" }).to_string() + "\n")
            .expect("send acceptance ping barrier 702");

        let mut replies = Vec::new();
        loop {
            let msg = stdout_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("acceptance ping 702 must reply without blocking on FIFO worker");
            if msg["id"] == json!(702) {
                break;
            }
            replies.push(msg);
        }
        // Now unblock the paused old worker and drain cleanly on EOF.
        let _ = resume_tx.try_send(());
        drop(stdin_tx);
        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must drain cleanly after resume");
        drop(guard);
        while let Ok(msg) = stdout_rx.try_recv() {
            replies.push(msg);
        }

        assert!(served.is_ok(), "serve_io failed: {served:?}");
        if let Some(dup) = replies
            .iter()
            .find(|m| m["error"]["code"] == json!(ERR_INVALID_REQUEST))
        {
            panic!("reusing mail id 70 after cancel+ping was falsely rejected as duplicate: {dup}");
        }
        let mail_replies: Vec<&Value> = replies.iter().filter(|m| m["id"] == json!(70)).collect();
        assert_eq!(
            mail_replies.len(),
            1,
            "expected exactly 1 fresh reply for reused mail 70 (no stale), got: {replies:?}"
        );
        let text = mail_replies[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(
            text.contains("fresh") && !text.contains("stale"),
            "expected only fresh reply for reused mail 70, got: {:?}",
            mail_replies[0]
        );
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn ask_cancel_after_result_before_output_allows_reuse_without_stale_reply() {
        let dir = ShortTempDir::new("mcp-ask-race");
        let sock_path = dir.path().join("c.sock");
        let (paused_tx, paused_rx) = mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let run_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let run_count_hook = Arc::clone(&run_count);

        let ask_runner: Arc<ask::AskRunnerHook> = Arc::new(move |_input, _cancel| {
            let n = run_count_hook.fetch_add(1, Ordering::SeqCst) + 1;
            let label = if n == 1 { "stale" } else { "fresh" };
            Ok(Some(json!({ "state": "answered", "marker": label })))
        });
        let first_once = Arc::new(AtomicBool::new(false));
        let phase_hook: Arc<ask::AskPhaseHook> = Arc::new(move |phase, id| {
            if phase == ask::AskPhase::AfterResultBeforeOutput
                && *id == json!(71)
                && !first_once.swap(true, Ordering::SeqCst)
            {
                let _ = paused_tx.try_send(());
                let rx = resume_rx.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = rx.recv_timeout(WAIT_LIMIT);
            }
        });

        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<String>(32);
        let (stdout_tx, stdout_rx) = mpsc::sync_channel::<Value>(32);
        let (served_tx, served_rx) = mpsc::sync_channel::<io::Result<()>>(1);
        std::thread::Builder::new()
            .name("mcp-serve-ask-race".into())
            .spawn(move || {
                let _ask_guard = ask::AskRunnerGuard::install(ask_runner);
                let _phase_guard = ask::AskPhaseGuard::install(phase_hook);
                let reader = io::BufReader::new(ChannelReader {
                    rx: stdin_rx,
                    buf: VecDeque::new(),
                });
                let writer = ChannelWriter {
                    tx: stdout_tx,
                    partial: Vec::new(),
                };
                let _ = served_tx.try_send(serve_io(reader, writer, &sock_path));
            })
            .expect("spawn serve_io");

        let ask_req = json!({
            "jsonrpc": "2.0",
            "id": 71,
            "method": "tools/call",
            "params": {
                "name": "rusterm_ask_user",
                "arguments": {
                    "questions": [{
                        "name": "q1",
                        "question": "pick one",
                        "options": [{"label": "a"}, {"label": "b"}]
                    }]
                }
            }
        })
        .to_string()
            + "\n";
        stdin_tx.send(ask_req.clone()).expect("send first ask 71");
        paused_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("first ask 71 must pause after result before output");

        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": { "requestId": 71 }
                })
                .to_string()
                    + "\n",
            )
            .expect("cancel ask 71");
        stdin_tx
            .send(json!({ "jsonrpc": "2.0", "id": 711, "method": "ping" }).to_string() + "\n")
            .expect("send ping barrier");
        let ping = stdout_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("ping barrier reply");
        assert_eq!(ping["id"], json!(711));

        // Reuse id 71 immediately after cancel + ping barrier, then use ping 712
        // as an acceptance barrier BEFORE resuming the paused old ask worker.
        stdin_tx.send(ask_req).expect("reuse ask 71");
        stdin_tx
            .send(json!({ "jsonrpc": "2.0", "id": 712, "method": "ping" }).to_string() + "\n")
            .expect("send acceptance ping barrier 712");

        let mut replies = Vec::new();
        loop {
            let msg = stdout_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("acceptance ping 712 must reply");
            if msg["id"] == json!(712) {
                break;
            }
            replies.push(msg);
        }
        let _ = resume_tx.try_send(());
        // Wait for the new ask 71 reply (or duplicate rejection) BEFORE sending
        // clean EOF so stdin EOF does not cancel the still-running reused ask.
        let mut saw_71 = replies.iter().any(|m| m["id"] == json!(71));
        let deadline = Instant::now() + WAIT_LIMIT;
        while !saw_71 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match stdout_rx.recv_timeout(left) {
                Ok(msg) => {
                    if msg["id"] == json!(71) {
                        saw_71 = true;
                    }
                    replies.push(msg);
                }
                Err(_) => break,
            }
        }
        drop(stdin_tx);
        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must wait for old and new ask workers to finish");
        while let Ok(msg) = stdout_rx.try_recv() {
            replies.push(msg);
        }

        assert!(served.is_ok(), "serve_io failed: {served:?}");
        if let Some(dup) = replies
            .iter()
            .find(|m| m["error"]["code"] == json!(ERR_INVALID_REQUEST))
        {
            panic!("reusing ask id 71 after cancel+ping was falsely rejected as duplicate: {dup}");
        }
        let ask_replies: Vec<&Value> = replies.iter().filter(|m| m["id"] == json!(71)).collect();
        assert_eq!(
            ask_replies.len(),
            1,
            "expected exactly 1 fresh reply for reused ask 71 (no stale), got: {replies:?}"
        );
        let text = ask_replies[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(
            text.contains("fresh") && !text.contains("stale"),
            "expected only fresh reply for reused ask 71, got: {:?}",
            ask_replies[0]
        );
    }

    #[test]
    fn queued_mail_cancel_immediately_frees_capacity_slot() {
        let dir = ShortTempDir::new("mcp-mail-qfree");
        let sock_path = dir.path().join("c.sock");
        let (seen_rx, _closed_rx, _accepted, guard) = spawn_multi_peer(sock_path.clone(), None);
        let (stdin_tx, stdout_rx, served_rx) = spawn_serve(sock_path);

        for id in 1..=8 {
            stdin_tx
                .send(
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": "tools/call",
                        "params": { "name": "rusterm_mail_list", "arguments": {} }
                    })
                    .to_string()
                        + "\n",
                )
                .expect("send mail call");
        }
        assert_eq!(
            seen_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("first mail call must reach socket"),
            "mail.list"
        );

        // Cancel queued id 2 and sync via ping barrier while id 1 is still held.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": { "requestId": 2 }
                })
                .to_string()
                    + "\n",
            )
            .expect("cancel queued id 2");
        stdin_tx
            .send(json!({ "jsonrpc": "2.0", "id": 721, "method": "ping" }).to_string() + "\n")
            .expect("send ping barrier");
        let ping = stdout_rx.recv_timeout(WAIT_LIMIT).expect("ping reply");
        assert_eq!(ping["id"], json!(721));

        // Now send id 9 while id 1 is still held: slot freed by cancelling queued id 2 must allow id 9.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 9,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send mail id 9");
        // Cancel remaining queued calls 3..=8 (keeping id 1 held and id 9 queued),
        // then sync with ping 722 before releasing id 1.
        for id in 3..=8 {
            stdin_tx
                .send(
                    json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/cancelled",
                        "params": { "requestId": id }
                    })
                    .to_string()
                        + "\n",
                )
                .expect("cancel queued mail call");
        }
        stdin_tx
            .send(json!({ "jsonrpc": "2.0", "id": 722, "method": "ping" }).to_string() + "\n")
            .expect("send acceptance ping barrier 722");

        let mut replies = Vec::new();
        loop {
            let msg = stdout_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("acceptance ping 722 must reply");
            if msg["id"] == json!(722) {
                break;
            }
            replies.push(msg);
        }

        // Release id 1 and drain cleanly on EOF: both id 1 and id 9 must succeed.
        let _ = guard.release_tx.try_send(());
        drop(stdin_tx);
        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must drain id 1 and id 9 cleanly");
        drop(guard);
        while let Ok(msg) = stdout_rx.try_recv() {
            replies.push(msg);
        }

        assert!(served.is_ok(), "serve_io failed: {served:?}");
        let r1 = replies.iter().find(|m| m["id"] == json!(1));
        let r9 = replies.iter().find(|m| m["id"] == json!(9));
        assert!(
            r1.is_some_and(|m| m["result"]["isError"] == json!(false))
                && r9.is_some_and(|m| m["result"]["isError"] == json!(false)),
            "cancelling queued mail id 2 must free capacity so id 9 succeeds after id 1, got: {replies:?}"
        );
    }

    #[test]
    fn inflight_id_rejects_same_id_ping_and_malformed_mail_as_duplicate() {
        let dir = ShortTempDir::new("mcp-mail-dup");
        let sock_path = dir.path().join("c.sock");
        let (seen_rx, _closed_rx, _accepted, guard) = spawn_multi_peer(sock_path.clone(), None);
        let (stdin_tx, stdout_rx, served_rx) = spawn_serve(sock_path);

        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 77,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send mail 77");
        assert_eq!(
            seen_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("mail 77 must reach socket"),
            "mail.list"
        );

        // Same-id ping must be rejected as duplicate in-flight id.
        stdin_tx
            .send(json!({ "jsonrpc": "2.0", "id": 77, "method": "ping" }).to_string() + "\n")
            .expect("send colliding ping 77");
        let ping_dup = stdout_rx.recv_timeout(WAIT_LIMIT).expect("ping dup reply");

        // Same-id malformed mail must be rejected as duplicate before arg validation.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 77,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_send", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send colliding malformed mail 77");
        let mal_dup = stdout_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("malformed dup reply");

        let _ = guard.release_tx.try_send(());
        drop(stdin_tx);
        let _ = served_rx.recv_timeout(WAIT_LIMIT);
        drop(guard);

        assert_eq!(
            ping_dup["error"]["code"],
            json!(ERR_INVALID_REQUEST),
            "in-flight id 77 must reject colliding ping as duplicate, got: {ping_dup}"
        );
        assert_eq!(
            mal_dup["error"]["code"],
            json!(ERR_INVALID_REQUEST),
            "in-flight id 77 must reject colliding malformed mail as duplicate, got: {mal_dup}"
        );
    }

    #[test]
    fn mail_writer_error_stops_accepting_new_mail_and_returns_io_error() {
        struct FailFirstWriteWriter {
            failed_tx: mpsc::SyncSender<()>,
            failed: bool,
        }

        impl Write for FailFirstWriteWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                if !self.failed {
                    self.failed = true;
                    let _ = self.failed_tx.try_send(());
                }
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "synthetic writer failure",
                ))
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "synthetic writer flush failure",
                ))
            }
        }

        let dir = ShortTempDir::new("mcp-mail-werr");
        let sock_path = dir.path().join("c.sock");
        let responder: MultiPeerResponder = Arc::new(|_idx: usize, req: &Value| {
            Some(json!({
                "id": req["id"],
                "ok": true,
                "result": { "messages": [] }
            }))
        });
        let (_seen_rx, _closed_rx, accepted, guard) =
            spawn_multi_peer(sock_path.clone(), Some(responder));
        let (write_handled_tx, write_handled_rx) = mpsc::sync_channel::<()>(1);
        let phase_hook: Arc<MailPhaseHook> = Arc::new(move |phase, id| {
            if phase == MailPhase::WriteErrorHandled && *id == json!(81) {
                let _ = write_handled_tx.try_send(());
            }
        });
        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<String>(8);
        let (served_tx, served_rx) = mpsc::sync_channel::<io::Result<()>>(1);
        let sock_for_serve = sock_path.clone();

        std::thread::Builder::new()
            .name("mcp-serve-werr".into())
            .spawn(move || {
                let _phase_guard = MailPhaseGuard::install(phase_hook);
                let reader = io::BufReader::new(ChannelReader {
                    rx: stdin_rx,
                    buf: VecDeque::new(),
                });
                let writer = FailFirstWriteWriter {
                    failed_tx: mpsc::sync_channel(1).0,
                    failed: false,
                };
                let _ = served_tx.try_send(serve_io(reader, writer, &sock_for_serve));
            })
            .expect("spawn serve_io writer error case");

        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 81,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send first mail 81");
        write_handled_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("mail worker must handle write failure before sending id 82");

        // After writer failure is observed, send another mail + EOF.
        let _ = stdin_tx.send(
            json!({
                "jsonrpc": "2.0",
                "id": 82,
                "method": "tools/call",
                "params": { "name": "rusterm_mail_list", "arguments": {} }
            })
            .to_string()
                + "\n",
        );
        drop(stdin_tx);

        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must terminate promptly after writer error");
        drop(guard);
        assert!(
            served.is_err(),
            "serve_io must return I/O error after worker writer failure, got: {served:?}"
        );
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            1,
            "serve_io must not accept new mail after worker writer failure"
        );
    }

    #[test]
    fn mail_after_write_before_release_allows_immediate_reuse() {
        let dir = ShortTempDir::new("mcp-mail-awbr");
        let sock_path = dir.path().join("c.sock");
        let responder: MultiPeerResponder = Arc::new(|idx: usize, req: &Value| {
            let marker = if idx == 1 { "first" } else { "second" };
            Some(json!({
                "id": req["id"],
                "ok": true,
                "result": { "messages": [], "marker": marker }
            }))
        });
        let (_seen_rx, _closed_rx, accepted, guard) =
            spawn_multi_peer(sock_path.clone(), Some(responder));

        let (paused_tx, paused_rx) = mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let first_once = Arc::new(AtomicBool::new(false));
        let phase_hook: Arc<MailPhaseHook> = Arc::new(move |phase, id| {
            if phase == MailPhase::WriteBeforeRelease
                && *id == json!(73)
                && !first_once.swap(true, Ordering::SeqCst)
            {
                let _ = paused_tx.try_send(());
                let rx = resume_rx.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = rx.recv_timeout(WAIT_LIMIT);
            }
        });

        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<String>(32);
        let (stdout_tx, stdout_rx) = mpsc::sync_channel::<Value>(32);
        let (served_tx, served_rx) = mpsc::sync_channel::<io::Result<()>>(1);
        let sock_for_serve = sock_path.clone();
        std::thread::Builder::new()
            .name("mcp-serve-mail-awbr".into())
            .spawn(move || {
                let _phase_guard = MailPhaseGuard::install(phase_hook);
                let reader = io::BufReader::new(ChannelReader {
                    rx: stdin_rx,
                    buf: VecDeque::new(),
                });
                let writer = ChannelWriter {
                    tx: stdout_tx,
                    partial: Vec::new(),
                };
                let _ = served_tx.try_send(serve_io(reader, writer, &sock_for_serve));
            })
            .expect("spawn serve_io");

        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 73,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send first mail 73");
        paused_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("first mail 73 must pause after write before release");

        // Reuse id 73 while old worker has written its reply but not yet released ID,
        // then send ping 732 as an acceptance barrier BEFORE resuming.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 73,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("reuse mail 73");
        stdin_tx
            .send(json!({ "jsonrpc": "2.0", "id": 732, "method": "ping" }).to_string() + "\n")
            .expect("send ping barrier 732");

        let mut replies = Vec::new();
        loop {
            let msg = stdout_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("acceptance ping 732 must reply");
            if msg["id"] == json!(732) {
                break;
            }
            replies.push(msg);
        }
        let _ = resume_tx.try_send(());
        drop(stdin_tx);
        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must drain cleanly");
        drop(guard);
        while let Ok(msg) = stdout_rx.try_recv() {
            replies.push(msg);
        }

        assert!(served.is_ok(), "serve_io failed: {served:?}");
        if let Some(dup) = replies
            .iter()
            .find(|m| m["error"]["code"] == json!(ERR_INVALID_REQUEST))
        {
            panic!("mail id 73 written but not yet released rejected reuse as duplicate: {dup}");
        }
        let mail_replies: Vec<&Value> = replies.iter().filter(|m| m["id"] == json!(73)).collect();
        assert_eq!(
            mail_replies.len(),
            2,
            "expected both first and second replies: {replies:?}"
        );
        assert!(mail_replies[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("first"));
        assert!(mail_replies[1]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("second"));
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn ask_after_write_before_release_allows_immediate_reuse() {
        let dir = ShortTempDir::new("mcp-ask-awbr");
        let sock_path = dir.path().join("c.sock");
        let (paused_tx, paused_rx) = mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let run_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let run_count_hook = Arc::clone(&run_count);

        let ask_runner: Arc<ask::AskRunnerHook> = Arc::new(move |_input, _cancel| {
            let n = run_count_hook.fetch_add(1, Ordering::SeqCst) + 1;
            let label = if n == 1 { "first" } else { "second" };
            Ok(Some(json!({ "state": "answered", "marker": label })))
        });
        let first_once = Arc::new(AtomicBool::new(false));
        let phase_hook: Arc<ask::AskPhaseHook> = Arc::new(move |phase, id| {
            if phase == ask::AskPhase::AfterWriteBeforeRelease
                && *id == json!(74)
                && !first_once.swap(true, Ordering::SeqCst)
            {
                let _ = paused_tx.try_send(());
                let rx = resume_rx.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = rx.recv_timeout(WAIT_LIMIT);
            }
        });

        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<String>(32);
        let (stdout_tx, stdout_rx) = mpsc::sync_channel::<Value>(32);
        let (served_tx, served_rx) = mpsc::sync_channel::<io::Result<()>>(1);
        std::thread::Builder::new()
            .name("mcp-serve-ask-awbr".into())
            .spawn(move || {
                let _ask_guard = ask::AskRunnerGuard::install(ask_runner);
                let _phase_guard = ask::AskPhaseGuard::install(phase_hook);
                let reader = io::BufReader::new(ChannelReader {
                    rx: stdin_rx,
                    buf: VecDeque::new(),
                });
                let writer = ChannelWriter {
                    tx: stdout_tx,
                    partial: Vec::new(),
                };
                let _ = served_tx.try_send(serve_io(reader, writer, &sock_path));
            })
            .expect("spawn serve_io");

        let ask_req = json!({
            "jsonrpc": "2.0",
            "id": 74,
            "method": "tools/call",
            "params": {
                "name": "rusterm_ask_user",
                "arguments": {
                    "questions": [{
                        "name": "q1",
                        "question": "pick one",
                        "options": [{"label": "a"}, {"label": "b"}]
                    }]
                }
            }
        })
        .to_string()
            + "\n";
        stdin_tx.send(ask_req.clone()).expect("send first ask 74");
        paused_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("first ask 74 must pause after write before release");

        stdin_tx.send(ask_req).expect("reuse ask 74");
        stdin_tx
            .send(json!({ "jsonrpc": "2.0", "id": 742, "method": "ping" }).to_string() + "\n")
            .expect("send ping barrier 742");

        let mut replies = Vec::new();
        loop {
            let msg = stdout_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("acceptance ping 742 must reply");
            if msg["id"] == json!(742) {
                break;
            }
            replies.push(msg);
        }
        let _ = resume_tx.try_send(());
        // Wait for either the second ask 74 reply or an explicit duplicate rejection
        // BEFORE closing stdin so EOF does not cancel the new ask worker.
        let mut ask_count = replies.iter().filter(|m| m["id"] == json!(74)).count();
        let mut saw_dup = replies
            .iter()
            .any(|m| m["error"]["code"] == json!(ERR_INVALID_REQUEST));
        let deadline = Instant::now() + WAIT_LIMIT;
        while ask_count < 2 && !saw_dup {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match stdout_rx.recv_timeout(left) {
                Ok(msg) => {
                    if msg["error"]["code"] == json!(ERR_INVALID_REQUEST) {
                        saw_dup = true;
                    }
                    if msg["id"] == json!(74) {
                        ask_count += 1;
                    }
                    replies.push(msg);
                }
                Err(_) => break,
            }
        }
        drop(stdin_tx);
        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must wait for both ask workers");
        while let Ok(msg) = stdout_rx.try_recv() {
            replies.push(msg);
        }

        assert!(served.is_ok(), "serve_io failed: {served:?}");
        if let Some(dup) = replies
            .iter()
            .find(|m| m["error"]["code"] == json!(ERR_INVALID_REQUEST))
        {
            panic!("ask id 74 written but not yet released rejected reuse as duplicate: {dup}");
        }
        let ask_replies: Vec<&Value> = replies.iter().filter(|m| m["id"] == json!(74)).collect();
        assert_eq!(
            ask_replies.len(),
            2,
            "expected both first and second replies: {replies:?}"
        );
        let joined = format!("{ask_replies:?}");
        assert!(
            joined.contains("first") && joined.contains("second"),
            "expected both first and second ask replies: {replies:?}"
        );
    }

    struct EofGracefulGuard(Option<Arc<EofGracefulHook>>);

    impl EofGracefulGuard {
        fn install(hook: Arc<EofGracefulHook>) -> Self {
            let prev = EOF_GRACEFUL_HOOK.with(|slot| slot.borrow_mut().replace(hook));
            Self(prev)
        }
    }

    impl Drop for EofGracefulGuard {
        fn drop(&mut self) {
            EOF_GRACEFUL_HOOK.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }

    struct AlwaysFailWriter(io::ErrorKind);

    impl Write for AlwaysFailWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "synthetic always-fail writer"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(self.0, "synthetic always-fail flush"))
        }
    }

    #[test]
    fn mail_clean_eof_drain_writer_error_returns_io_error() {
        let dir = ShortTempDir::new("mcp-eof-werr");
        let sock_path = dir.path().join("c.sock");
        let (seen_rx, _closed_rx, _accepted, guard) = spawn_multi_peer(sock_path.clone(), None);

        let (eof_tx, eof_rx) = mpsc::sync_channel::<()>(1);
        let eof_hook: Arc<EofGracefulHook> = Arc::new(move || {
            let _ = eof_tx.try_send(());
        });
        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<String>(4);
        let (served_tx, served_rx) = mpsc::sync_channel::<io::Result<()>>(1);
        let sock_for_serve = sock_path.clone();

        std::thread::Builder::new()
            .name("mcp-serve-eof-werr".into())
            .spawn(move || {
                let _eof_guard = EofGracefulGuard::install(eof_hook);
                let reader = io::BufReader::new(ChannelReader {
                    rx: stdin_rx,
                    buf: VecDeque::new(),
                });
                let writer = AlwaysFailWriter(io::ErrorKind::BrokenPipe);
                let _ = served_tx.try_send(serve_io(reader, writer, &sock_for_serve));
            })
            .expect("spawn serve_io eof drain writer error case");

        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 901,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send mail 901");
        assert_eq!(
            seen_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("peer must hold mail 901"),
            "mail.list"
        );

        // Trigger clean stdin EOF and wait until serve_io actually called finish_gracefully().
        drop(stdin_tx);
        eof_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must observe clean EOF and call finish_gracefully");

        // Only now allow peer to reply so the BrokenPipe happens strictly during post-EOF drain.
        let _ = guard.release_tx.try_send(());
        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must join and return after drain");
        drop(guard);

        let err = served.expect_err(
            "serve_io must return BrokenPipe recorded during post-EOF mail drain, not Ok(())",
        );
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn mail_malformed_request_with_failing_writer_returns_io_error() {
        let dir = ShortTempDir::new("mcp-mal-werr");
        let sock_path = dir.path().join("unused.sock");
        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<String>(2);
        let (served_tx, served_rx) = mpsc::sync_channel::<io::Result<()>>(1);

        std::thread::Builder::new()
            .name("mcp-serve-mal-werr".into())
            .spawn(move || {
                let reader = io::BufReader::new(ChannelReader {
                    rx: stdin_rx,
                    buf: VecDeque::new(),
                });
                let writer = AlwaysFailWriter(io::ErrorKind::BrokenPipe);
                let _ = served_tx.try_send(serve_io(reader, writer, &sock_path));
            })
            .expect("spawn serve_io malformed writer error case");

        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 902,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_send", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send malformed mail 902");
        drop(stdin_tx);

        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must exit cleanly");
        let err = served.expect_err(
            "serve_io must return I/O error when writing immediate malformed mail error fails",
        );
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn mail_spawn_failure_with_failing_writer_returns_io_error() {
        let dir = ShortTempDir::new("mcp-spw-werr");
        let sock_path = dir.path().join("unused.sock");
        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<String>(2);
        let (served_tx, served_rx) = mpsc::sync_channel::<io::Result<()>>(1);

        std::thread::Builder::new()
            .name("mcp-serve-spw-werr".into())
            .spawn(move || {
                let _fail_guard = FailNextSpawnGuard::arm();
                let reader = io::BufReader::new(ChannelReader {
                    rx: stdin_rx,
                    buf: VecDeque::new(),
                });
                let writer = AlwaysFailWriter(io::ErrorKind::BrokenPipe);
                let _ = served_tx.try_send(serve_io(reader, writer, &sock_path));
            })
            .expect("spawn serve_io spawn failure writer error case");

        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 903,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send mail 903");
        drop(stdin_tx);

        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must exit cleanly");
        let err = served.expect_err(
            "serve_io must return I/O error when writing mail spawn failure error fails",
        );
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn mail_stdin_io_error_precedence_over_drain_writer_error() {
        struct PrimaryStdinErrReader {
            first: Option<Vec<u8>>,
            seen_rx: mpsc::Receiver<String>,
        }

        impl Read for PrimaryStdinErrReader {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if let Some(bytes) = self.first.take() {
                    let n = out.len().min(bytes.len());
                    out[..n].copy_from_slice(&bytes[..n]);
                    if n < bytes.len() {
                        self.first = Some(bytes[n..].to_vec());
                    }
                    return Ok(n);
                }
                let _ = self.seen_rx.recv_timeout(WAIT_LIMIT);
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "primary stdin failure",
                ))
            }
        }

        let dir = ShortTempDir::new("mcp-stdin-prio");
        let sock_path = dir.path().join("c.sock");
        let (seen_rx, closed_rx, _accepted, guard) = spawn_multi_peer(sock_path.clone(), None);
        let (served_tx, served_rx) = mpsc::sync_channel::<io::Result<()>>(1);
        let first_line = json!({
            "jsonrpc": "2.0",
            "id": 904,
            "method": "tools/call",
            "params": { "name": "rusterm_mail_list", "arguments": {} }
        })
        .to_string()
            + "\n";
        let sock_for_serve = sock_path.clone();

        std::thread::Builder::new()
            .name("mcp-serve-stdin-prio".into())
            .spawn(move || {
                let reader = io::BufReader::new(PrimaryStdinErrReader {
                    first: Some(first_line.into_bytes()),
                    seen_rx,
                });
                let writer = AlwaysFailWriter(io::ErrorKind::BrokenPipe);
                let _ = served_tx.try_send(serve_io(reader, writer, &sock_for_serve));
            })
            .expect("spawn serve_io stdin precedence case");

        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must return primary stdin error promptly");
        let closed = closed_rx.recv_timeout(WAIT_LIMIT);
        let _ = guard.release_tx.try_send(());
        drop(guard);

        let err = served.expect_err("expected primary stdin I/O error");
        assert_eq!(
            err.kind(),
            io::ErrorKind::UnexpectedEof,
            "primary stdin error must take precedence over drain writer BrokenPipe"
        );
        assert!(
            closed.is_ok(),
            "primary stdin error must cancel in-flight mail call immediately"
        );
    }

    #[test]
    fn ask_write_error_cancels_inflight_mail_promptly_without_new_input() {
        struct FailOnIdWriter {
            fail_once_tx: mpsc::SyncSender<()>,
            failed: bool,
        }

        impl Write for FailOnIdWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if !self.failed {
                    self.failed = true;
                    let _ = self.fail_once_tx.try_send(());
                }
                let _ = buf;
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "synthetic ask reply write failure",
                ))
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "synthetic ask reply flush failure",
                ))
            }
        }

        let dir = ShortTempDir::new("mcp-ask-werr");
        let sock_path = dir.path().join("c.sock");
        let (seen_rx, closed_rx, _accepted, guard) = spawn_multi_peer(sock_path.clone(), None);
        let (write_failed_tx, write_failed_rx) = mpsc::sync_channel::<()>(1);
        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<String>(8);
        let (served_tx, served_rx) = mpsc::sync_channel::<io::Result<()>>(1);
        let ask_runner: Arc<ask::AskRunnerHook> =
            Arc::new(|_input, _cancel| Ok(Some(json!({ "state": "answered", "marker": "ok" }))));
        let sock_for_serve = sock_path.clone();

        std::thread::Builder::new()
            .name("mcp-serve-ask-werr".into())
            .spawn(move || {
                let _ask_guard = ask::AskRunnerGuard::install(ask_runner);
                let reader = io::BufReader::new(ChannelReader {
                    rx: stdin_rx,
                    buf: VecDeque::new(),
                });
                let writer = FailOnIdWriter {
                    fail_once_tx: write_failed_tx,
                    failed: false,
                };
                let _ = served_tx.try_send(serve_io(reader, writer, &sock_for_serve));
            })
            .expect("spawn serve_io ask write error case");

        // Hold a mail.list call open on the controlled socket peer.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 951,
                    "method": "tools/call",
                    "params": { "name": "rusterm_mail_list", "arguments": {} }
                })
                .to_string()
                    + "\n",
            )
            .expect("send held mail 951");
        assert_eq!(
            seen_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("peer must hold mail 951"),
            "mail.list"
        );

        // Trigger ask 952 whose reply write immediately fails with BrokenPipe.
        // Do NOT send any further stdin input or EOF.
        stdin_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 952,
                    "method": "tools/call",
                    "params": {
                        "name": "rusterm_ask_user",
                        "arguments": {
                            "questions": [{
                                "name": "q1",
                                "question": "pick one",
                                "options": [{"label": "a"}, {"label": "b"}]
                            }]
                        }
                    }
                })
                .to_string()
                    + "\n",
            )
            .expect("send ask 952");
        write_failed_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("ask 952 reply write must fail");

        // Without sending EOF or new input, in-flight mail 951 must be cancelled promptly.
        let closed = closed_rx.recv_timeout(Duration::from_millis(500));
        let _ = guard.release_tx.try_send(());
        drop(stdin_tx);
        let served = served_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("serve_io must exit after cleanup");
        drop(guard);

        assert!(
            closed.is_ok(),
            "ask reply write failure must cancel in-flight mail 951 promptly without waiting for stdin/EOF"
        );
        assert!(
            served.is_err(),
            "serve_io must return BrokenPipe after ask reply write failure, got: {served:?}"
        );
    }
}
