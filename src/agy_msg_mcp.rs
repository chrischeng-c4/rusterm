//! Restricted send-only MCP stdio server for `agy` tabs (`docs/agy-messaging.md`).
//!
//! Invoked via `rusterm mcp --send-only`. Completely independent from the
//! general-purpose [`crate::mcp`] server so it exposes and accepts only
//! `rusterm_send_message`, derives caller identity strictly from the tab's own
//! environment binding, handles `ping` and `notifications/cancelled` promptly
//! via a single bounded FIFO worker, and never resends or suggests a fallback
//! command.

use std::collections::VecDeque;
use std::io::{self, BufRead, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::caller::{as_json, Outcome};
use crate::cli::socket_path;
use crate::names::{var, APP, CLI};

const TOOL_NAME: &str = "rusterm_send_message";
const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;

/// Maximum number of validated `msg.send` calls allowed to wait in the FIFO
/// behind the single active call.
const MAX_QUEUE: usize = 16;

/// Matches `Patience::of_a_tool()` (`45s`).
fn tool_timeout() -> Duration {
    crate::control::limits().tool
}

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

struct SendJob {
    seq: u64,
    id: Value,
    rpc_params: Value,
}

struct ActiveJob {
    seq: u64,
    id: Value,
    cancelled: bool,
    stream: Option<UnixStream>,
}

struct Shared {
    queue: VecDeque<SendJob>,
    active: Option<ActiveJob>,
    eof: bool,
    abort: bool,
}

impl Shared {
    fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            active: None,
            eof: false,
            abort: false,
        }
    }

    fn has_inflight_id(&self, id: &Value) -> bool {
        self.active.as_ref().is_some_and(|job| &job.id == id)
            || self.queue.iter().any(|job| &job.id == id)
    }
}

struct State {
    shared: Mutex<Shared>,
    cv: Condvar,
}

impl State {
    fn new() -> Self {
        Self {
            shared: Mutex::new(Shared::new()),
            cv: Condvar::new(),
        }
    }

    fn record_error(slot: &Mutex<Option<io::Error>>, err: io::Error) {
        let mut first = slot.lock().unwrap_or_else(|e| e.into_inner());
        if first.is_none() {
            *first = Some(err);
        }
    }

    fn abort_all(&self) -> Option<UnixStream> {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        shared.abort = true;
        shared.eof = true;
        shared.queue.clear();
        let stream = shared.active.as_mut().and_then(|active| {
            active.cancelled = true;
            active.stream.take()
        });
        self.cv.notify_all();
        stream
    }
}

fn write_json_line<W: Write>(writer: &Mutex<W>, resp: &Value) -> io::Result<()> {
    let mut encoded = serde_json::to_string(resp)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    encoded.push('\n');
    let mut guard = writer.lock().unwrap_or_else(|e| e.into_inner());
    guard.write_all(encoded.as_bytes())?;
    guard.flush()
}

/// Runs the send-only MCP JSON-RPC 2.0 loop over arbitrary buffered I/O streams
/// against `socket`.
///
/// The stdin thread stays responsive to `ping`, `notifications/cancelled`, and
/// invalid/disallowed calls while at most one bounded FIFO worker performs
/// blocking `msg.send` socket I/O.
pub fn serve_io<R: BufRead, W: Write + Send>(
    mut reader: R,
    writer: W,
    socket: &Path,
) -> io::Result<()> {
    let writer = Mutex::new(writer);
    let state = State::new();
    let first_io_err: Mutex<Option<io::Error>> = Mutex::new(None);
    let mut next_seq: u64 = 1;

    std::thread::scope(|scope| {
        let state_ref = &state;
        let writer_ref = &writer;
        let err_ref = &first_io_err;
        let socket_ref = socket;

        scope.spawn(move || worker_loop(state_ref, writer_ref, err_ref, socket_ref));

        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    // Clean EOF: drain already-accepted queued requests, then exit.
                    let mut shared = state.shared.lock().unwrap_or_else(|e| e.into_inner());
                    shared.eof = true;
                    state.cv.notify_all();
                    break;
                }
                Ok(_) => {}
                Err(err) => {
                    State::record_error(&first_io_err, err);
                    if let Some(stream) = state.abort_all() {
                        let _ = stream.shutdown(Shutdown::Both);
                    }
                    break;
                }
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let immediate = match serde_json::from_str::<Value>(trimmed) {
                Ok(message) => handle_message(&message, &state, &mut next_seq, socket),
                Err(err) => Some(jsonrpc_error(
                    Value::Null,
                    ERR_PARSE,
                    &format!("Parse error: {err}"),
                )),
            };

            if let Some(resp) = immediate {
                if let Err(err) = write_json_line(&writer, &resp) {
                    State::record_error(&first_io_err, err);
                    if let Some(stream) = state.abort_all() {
                        let _ = stream.shutdown(Shutdown::Both);
                    }
                    break;
                }
            }
        }
    });

    match first_io_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn worker_loop<W: Write>(
    state: &State,
    writer: &Mutex<W>,
    first_io_err: &Mutex<Option<io::Error>>,
    socket: &Path,
) {
    loop {
        let job = {
            let mut shared = state.shared.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if shared.abort {
                    return;
                }
                if let Some(job) = shared.queue.pop_front() {
                    shared.active = Some(ActiveJob {
                        seq: job.seq,
                        id: job.id.clone(),
                        cancelled: false,
                        stream: None,
                    });
                    break job;
                }
                if shared.eof {
                    return;
                }
                shared = state.cv.wait(shared).unwrap_or_else(|e| e.into_inner());
            }
        };

        let result = run_send_job(state, socket, &job);

        // Clear active only if the sequence still matches this job.
        {
            let mut shared = state.shared.lock().unwrap_or_else(|e| e.into_inner());
            if shared.active.as_ref().is_some_and(|a| a.seq == job.seq) {
                shared.active = None;
            }
        }

        let resp = jsonrpc_result(job.id, result);
        if let Err(err) = write_json_line(writer, &resp) {
            State::record_error(first_io_err, err);
            if let Some(stream) = state.abort_all() {
                let _ = stream.shutdown(Shutdown::Both);
            }
            return;
        }
    }
}

fn is_job_cancelled(state: &State, seq: u64) -> bool {
    let shared = state.shared.lock().unwrap_or_else(|e| e.into_inner());
    shared.abort
        || shared
            .active
            .as_ref()
            .is_some_and(|a| a.seq == seq && a.cancelled)
}

fn run_send_job(state: &State, socket: &Path, job: &SendJob) -> Value {
    if is_job_cancelled(state, job.seq) {
        return tool_error(Outcome::NotDone, "Request cancelled before sending.");
    }

    let stream = match crate::peer::connect(socket) {
        Ok(stream) => stream,
        Err(err) => {
            let msg = match err.kind() {
                _ if crate::peer::refused(&err) => err.to_string(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused => format!(
                    "{APP} is not running (could not connect to {}). Launch {APP}.app first.",
                    socket.display()
                ),
                _ => format!(
                    "{APP} is not running (could not connect to {}: {err}). Launch {APP}.app first.",
                    socket.display()
                ),
            };
            return tool_error(Outcome::NotDone, &msg);
        }
    };

    // Register a cloned handle so cancellation on the stdin thread can shut
    // down the live socket immediately without holding the lock during I/O.
    if let Ok(cloned) = stream.try_clone() {
        let mut shared = state.shared.lock().unwrap_or_else(|e| e.into_inner());
        if shared.abort
            || shared
                .active
                .as_ref()
                .is_some_and(|a| a.seq == job.seq && a.cancelled)
        {
            return tool_error(Outcome::NotDone, "Request cancelled before sending.");
        }
        if let Some(active) = shared.active.as_mut().filter(|a| a.seq == job.seq) {
            active.stream = Some(cloned);
        }
    } else if is_job_cancelled(state, job.seq) {
        return tool_error(Outcome::NotDone, "Request cancelled before sending.");
    }

    let mut request =
        json!({ "id": 1, "method": "msg.send", "params": job.rpc_params }).to_string();
    request.push('\n');
    let total = request.len();
    let limit = tool_timeout();
    let deadline = Instant::now() + limit;

    let (sent, late) = write_all_bounded(&stream, request.as_bytes(), deadline);
    if is_job_cancelled(state, job.seq) {
        return if sent == 0 {
            tool_error(Outcome::NotDone, "Request cancelled before sending.")
        } else {
            tool_error(
                Outcome::Unknown,
                "Request cancelled; result is uncertain; do not resend automatically.",
            )
        };
    }

    let line = if late {
        Err(Lost::Late)
    } else {
        read_line_bounded(&stream, deadline)
    };

    match line {
        Ok(bytes) => parse_rpc_reply(&bytes),
        Err(lost) => {
            if is_job_cancelled(state, job.seq) {
                return if sent == 0 {
                    tool_error(Outcome::NotDone, "Request cancelled before sending.")
                } else {
                    tool_error(
                        Outcome::Unknown,
                        "Request cancelled; result is uncertain; do not resend automatically.",
                    )
                };
            }
            if sent + 1 < total {
                tool_error(
                    Outcome::NotDone,
                    &format!("{APP} did not take the request; nothing was done."),
                )
            } else {
                let why = match lost {
                    Lost::Late => format!(
                        "{APP} did not answer in {} s. Result is uncertain; do not resend automatically.",
                        limit.as_secs_f32()
                    ),
                    Lost::Ended => format!(
                        "{APP} closed the connection before it answered. Result is uncertain; do not resend automatically."
                    ),
                    Lost::TooLong => format!(
                        "{APP} sent a response exceeding the {} byte line limit. Result is uncertain; do not resend automatically.",
                        crate::control::MAX_LINE_BYTES
                    ),
                };
                tool_error(Outcome::Unknown, &why)
            }
        }
    }
}

enum Lost {
    Late,
    Ended,
    TooLong,
}

fn next_timeout(deadline: Instant) -> Option<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    Some(left.max(Duration::from_millis(1)))
}

fn is_late(err: &io::Error) -> bool {
    matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

fn write_all_bounded(mut stream: &UnixStream, bytes: &[u8], deadline: Instant) -> (usize, bool) {
    let mut sent = 0;
    while sent < bytes.len() {
        let _ = stream.set_write_timeout(next_timeout(deadline));
        match stream.write(&bytes[sent..]) {
            Ok(more) if more > 0 => sent += more,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) if is_late(&err) => {
                if Instant::now() >= deadline {
                    return (sent, true);
                }
            }
            Ok(_) | Err(_) => return (sent, false),
        }
    }
    (sent, false)
}

fn read_line_bounded(mut stream: &UnixStream, deadline: Instant) -> Result<Vec<u8>, Lost> {
    let max_bytes = crate::control::MAX_LINE_BYTES;
    let mut line = Vec::new();
    let mut part = [0u8; 16 * 1024];
    loop {
        if Instant::now() >= deadline {
            return Err(Lost::Late);
        }
        let _ = stream.set_read_timeout(next_timeout(deadline));
        match stream.read(&mut part) {
            Ok(0) => return Err(Lost::Ended),
            Ok(more) => {
                let chunk = &part[..more];
                if let Some(end) = chunk.iter().position(|byte| *byte == b'\n') {
                    if line.len() + end > max_bytes {
                        return Err(Lost::TooLong);
                    }
                    line.extend_from_slice(&chunk[..end]);
                    return Ok(line);
                }
                if line.len() + more > max_bytes {
                    return Err(Lost::TooLong);
                }
                line.extend_from_slice(chunk);
                if Instant::now() >= deadline {
                    return Err(Lost::Late);
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) if is_late(&err) => {
                if Instant::now() >= deadline {
                    return Err(Lost::Late);
                }
            }
            Err(_) => return Err(Lost::Ended),
        }
    }
}

fn parse_rpc_reply(line: &[u8]) -> Value {
    let answer: Value = serde_json::from_slice(line).unwrap_or_default();
    match answer["ok"].as_bool() {
        Some(true) => classify_delivery_result(&answer["result"]),
        Some(false) => {
            let raw = answer["error"]
                .as_str()
                .unwrap_or(concat!("unknown error from ", crate::names::app!()));
            let outcome = match answer["outcome"].as_str() {
                Some("not_done") => Outcome::NotDone,
                Some(_) => Outcome::Unknown,
                None => Outcome::of_an_older_window(raw),
            };
            let text = match outcome {
                Outcome::Unknown => {
                    let head = raw.split(". Look at ").next().unwrap_or(raw);
                    format!("{head}. Result is uncertain; do not resend automatically.")
                }
                Outcome::NotDone => raw.to_owned(),
            };
            tool_error(outcome, &text)
        }
        None => tool_error(
            Outcome::Unknown,
            &format!(
                "{APP} gave an answer that cannot be read. Result is uncertain; do not resend automatically."
            ),
        ),
    }
}

fn classify_delivery_result(result: &Value) -> Value {
    let Some([delivery]) = result
        .get("deliveries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    else {
        return tool_error(
            Outcome::Unknown,
            "Unexpected msg.send delivery response (expected exactly one delivery). Result is uncertain; do not resend automatically.",
        );
    };
    match delivery.get("status").and_then(Value::as_str) {
        Some("delivered") => {
            let text = serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string());
            json!({
                "content": [
                    {
                        "type": "text",
                        "text": text
                    }
                ],
                "isError": false
            })
        }
        Some("starting") => tool_error(
            Outcome::Unknown,
            "Delivery status is starting (queued for a not-started tab). Delivery is not confirmed; do not resend automatically.",
        ),
        Some("failed") => {
            let reason = delivery
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("delivery failed");
            let outcome = match delivery.get("outcome").and_then(Value::as_str) {
                Some("not_done") => Outcome::NotDone,
                Some(_) => Outcome::Unknown,
                None => Outcome::of_an_older_window(reason),
            };
            let text = match outcome {
                Outcome::Unknown => {
                    format!("delivery failed: {reason}. Result is uncertain; do not resend automatically.")
                }
                Outcome::NotDone => format!("delivery failed: {reason}"),
            };
            tool_error(outcome, &text)
        }
        _ => tool_error(
            Outcome::Unknown,
            "Unrecognized msg.send delivery status. Result is uncertain; do not resend automatically.",
        ),
    }
}

fn handle_message(
    message: &Value,
    state: &State,
    next_seq: &mut u64,
    socket: &Path,
) -> Option<Value> {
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

    if method == "notifications/cancelled" {
        return handle_cancel(message, state);
    }

    // Notifications (no `id` field) must not produce a JSON-RPC response or
    // trigger any side effect.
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
        "tools/call" => handle_tools_call(id, params, state, next_seq, socket),
        other => Some(jsonrpc_error(
            id,
            ERR_METHOD_NOT_FOUND,
            &format!("Method not found: {other}"),
        )),
    }
}

/// Handles `notifications/cancelled`: never emits a response for the
/// notification itself. Cancels either the matching active UDS call (via
/// `shutdown(Shutdown::Both)` outside the lock) or a matching queued call.
fn handle_cancel(message: &Value, state: &State) -> Option<Value> {
    let request_id = message.get("params").and_then(|p| p.get("requestId"))?;
    if request_id.is_null() {
        return None;
    }

    let (shutdown_stream, queued_cancelled) = {
        let mut shared = state.shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = shared
            .active
            .as_mut()
            .filter(|a| &a.id == request_id && !a.cancelled)
        {
            active.cancelled = true;
            (active.stream.take(), None)
        } else if let Some(pos) = shared.queue.iter().position(|job| &job.id == request_id) {
            (None, shared.queue.remove(pos))
        } else {
            (None, None)
        }
    };

    if let Some(stream) = shutdown_stream {
        let _ = stream.shutdown(Shutdown::Both);
    }

    queued_cancelled.map(|job| {
        jsonrpc_result(
            job.id,
            tool_error(Outcome::NotDone, "Request cancelled before sending."),
        )
    })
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
                    "description": "Single destination tab selector (numeric session_id, tab_id UUID, tab name, or workspace:tab-name). Broadcast selectors like @all are not allowed."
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

fn handle_tools_call(
    id: Value,
    params: Option<&Value>,
    state: &State,
    next_seq: &mut u64,
    socket: &Path,
) -> Option<Value> {
    let Some(params_obj) = params.and_then(Value::as_object) else {
        return Some(jsonrpc_error(
            id,
            ERR_INVALID_PARAMS,
            "Invalid params: expected JSON object with 'name'",
        ));
    };

    let Some(tool_name) = params_obj.get("name").and_then(Value::as_str) else {
        return Some(jsonrpc_error(
            id,
            ERR_INVALID_PARAMS,
            "Invalid params: missing string 'name'",
        ));
    };

    // Narrow entry point: reject every tool other than `rusterm_send_message`
    // before touching arguments or the control socket.
    if tool_name != TOOL_NAME {
        return Some(jsonrpc_error(
            id,
            ERR_INVALID_PARAMS,
            &format!("Unknown tool: {tool_name}"),
        ));
    }

    let args = match params_obj.get("arguments") {
        Some(Value::Object(map)) => map,
        _ => {
            return Some(jsonrpc_result(
                id,
                tool_error(
                    Outcome::NotDone,
                    "Invalid tool arguments: 'arguments' must be a JSON object.",
                ),
            ));
        }
    };

    let (to, message) = match validate_send_args(args) {
        Ok(pair) => pair,
        Err(why) => return Some(jsonrpc_result(id, tool_error(Outcome::NotDone, &why))),
    };

    let caller = match verified_caller(socket) {
        Ok(caller) => caller,
        Err(why) => return Some(jsonrpc_result(id, tool_error(Outcome::NotDone, &why))),
    };

    let mut rpc_params = Map::new();
    rpc_params.insert("to".to_owned(), Value::String(to));
    rpc_params.insert("message".to_owned(), Value::String(message));
    rpc_params.insert("from_session_id".to_owned(), json!(caller.session_id));
    if let Some(workspace) = caller.workspace {
        rpc_params.insert("caller_workspace".to_owned(), Value::String(workspace));
    }
    rpc_params.insert(
        "_caller".to_owned(),
        json!({
            "session_id": caller.session_id,
            "profile_id": caller.profile_id,
        }),
    );

    let seq = *next_seq;
    *next_seq = next_seq.wrapping_add(1).max(1);

    let mut shared = state.shared.lock().unwrap_or_else(|e| e.into_inner());
    if shared.has_inflight_id(&id) {
        return Some(jsonrpc_result(
            id,
            tool_error(
                Outcome::NotDone,
                "Duplicate in-flight request id; wait for the prior request to finish.",
            ),
        ));
    }
    if shared.queue.len() >= MAX_QUEUE {
        return Some(jsonrpc_result(
            id,
            tool_error(
                Outcome::NotDone,
                "Too many pending send requests; try again later.",
            ),
        ));
    }
    shared.queue.push_back(SendJob {
        seq,
        id,
        rpc_params: Value::Object(rpc_params),
    });
    state.cv.notify_one();
    None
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
    validate_target(&to)?;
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

fn validate_target(to: &str) -> Result<(), String> {
    let trimmed = to.trim();
    if trimmed.is_empty() {
        return Err(format!("'to' for {TOOL_NAME} must not be blank."));
    }
    if trimmed.eq_ignore_ascii_case("@all") {
        return Err(format!(
            "Broadcast selector '{trimmed}' is not allowed for {TOOL_NAME}."
        ));
    }
    if to.chars().any(char::is_control) {
        return Err(format!(
            "'to' for {TOOL_NAME} must be a single line without control characters."
        ));
    }
    Ok(())
}

struct VerifiedCaller {
    session_id: u64,
    profile_id: String,
    workspace: Option<String>,
}

/// Derives caller identity strictly from the calling Rusterm tab's own
/// environment binding. Fails closed when any binding variable is missing,
/// malformed, or does not match `socket`.
fn verified_caller(socket: &Path) -> Result<VerifiedCaller, String> {
    let socket_var = var!("SOCKET");
    let has_socket = std::env::var(socket_var).is_ok_and(|v| !v.trim().is_empty());
    if !has_socket {
        return Err("Missing or blank calling control socket (RUSTERM_SOCKET).".to_owned());
    }
    let owner_var = var!("TAB_SOCKET");
    let has_owner = std::env::var(owner_var).is_ok_and(|v| !v.trim().is_empty());
    if !has_owner {
        return Err("Missing or blank calling tab socket binding (RUSTERM_TAB_SOCKET).".to_owned());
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
    let workspace = std::env::var(var!("WORKSPACE"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    Ok(VerifiedCaller {
        session_id,
        profile_id,
        workspace,
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::Alone;
    use std::process::Command;

    const SUBPROC_ENV: &str = "RUSTERM_TEST_SUBPROC_SOCKET_BIND";
    const FAKE_SOCK: &str = "/tmp/rt508-synthetic-never-open.sock";

    fn run_in_clean_subprocess(test_name: &str, envs: &[(&str, &str)]) {
        let exe = std::env::current_exe().expect("current test executable");
        let mut cmd = Command::new(exe);
        cmd.alone()
            .env(SUBPROC_ENV, "1")
            .args(["--exact", test_name, "--nocapture"]);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("spawn isolated unit subprocess");
        assert!(
            out.status.success(),
            "subprocess {test_name} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn missing_rusterm_socket_is_rejected_even_when_tab_socket_matches() {
        if std::env::var_os(SUBPROC_ENV).is_some() {
            let err = verified_caller(Path::new(FAKE_SOCK))
                .err()
                .expect("missing RUSTERM_SOCKET must fail closed");
            assert!(
                err.contains("RUSTERM_SOCKET"),
                "expected RUSTERM_SOCKET in error: {err:?}"
            );
            return;
        }
        run_in_clean_subprocess(
            "agy_msg_mcp::tests::missing_rusterm_socket_is_rejected_even_when_tab_socket_matches",
            &[
                ("RUSTERM_TAB_SOCKET", FAKE_SOCK),
                ("RUSTERM_PROFILE_ID", "synthetic-profile"),
                ("RUSTERM_SESSION_ID", "42"),
            ],
        );
    }

    #[test]
    fn blank_rusterm_socket_is_rejected_even_when_tab_socket_matches() {
        if std::env::var_os(SUBPROC_ENV).is_some() {
            let err = verified_caller(Path::new(FAKE_SOCK))
                .err()
                .expect("blank RUSTERM_SOCKET must fail closed");
            assert!(
                err.contains("RUSTERM_SOCKET"),
                "expected RUSTERM_SOCKET in error: {err:?}"
            );
            return;
        }
        run_in_clean_subprocess(
            "agy_msg_mcp::tests::blank_rusterm_socket_is_rejected_even_when_tab_socket_matches",
            &[
                ("RUSTERM_SOCKET", "   "),
                ("RUSTERM_TAB_SOCKET", FAKE_SOCK),
                ("RUSTERM_PROFILE_ID", "synthetic-profile"),
                ("RUSTERM_SESSION_ID", "42"),
            ],
        );
    }

    #[test]
    fn matching_rusterm_socket_and_tab_socket_passes() {
        if std::env::var_os(SUBPROC_ENV).is_some() {
            let caller =
                verified_caller(Path::new(FAKE_SOCK)).expect("complete binding must succeed");
            assert_eq!(caller.session_id, 42);
            assert_eq!(caller.profile_id, "synthetic-profile");
            return;
        }
        run_in_clean_subprocess(
            "agy_msg_mcp::tests::matching_rusterm_socket_and_tab_socket_passes",
            &[
                ("RUSTERM_SOCKET", FAKE_SOCK),
                ("RUSTERM_TAB_SOCKET", FAKE_SOCK),
                ("RUSTERM_PROFILE_ID", "synthetic-profile"),
                ("RUSTERM_SESSION_ID", "42"),
            ],
        );
    }
}
