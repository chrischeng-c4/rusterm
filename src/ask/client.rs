//! The side that asks: `rusterm ask` and the MCP tool. It waits for the window
//! to take the question as long as for any command, and then for the answer
//! without a limit of its own.

use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::names::{APP, CLI};

/// The line of a caller whose question goes back to the agent.
pub(super) const BACK: &[u8] = b"back\n";

/// Ends a call from another thread.
#[derive(Clone, Default)]
pub(crate) struct Cancel(Arc<Mutex<(bool, Option<UnixStream>)>>);

impl Cancel {
    pub(crate) fn cancel(&self) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.0 = true;
        if let Some(stream) = state.1.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    /// `false` when the call was cancelled before it was sent.
    pub(crate) fn hold(&self, stream: &UnixStream) -> bool {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.1 = stream.try_clone().ok();
        !state.0
    }
}

/// Who asks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asker {
    /// `rusterm ask` or the MCP tool.
    Command,
    /// The hook of an agent's own tool. Its texts may be longer, and it tells
    /// the window when the question goes back to the agent.
    Hook,
}

/// Asks the window at `socket`. `patience` is for the window to take the
/// question, `take` for all of it. `None` when `cancel` ended the call.
pub(crate) fn ask(
    socket: &Path,
    input: &Value,
    patience: Duration,
    take: Option<Duration>,
    cancel: &Cancel,
    asker: Asker,
) -> Result<Option<Value>, String> {
    let start = Instant::now();
    // The window checks it again.
    let request = json!({ "questions": input["questions"] });
    let mut params = request.clone();
    match asker {
        // Only here may the request have `to`.
        Asker::Command => {
            if let Some(target) = super::parse_to(input)? {
                params["to"] = target.into();
            }
            super::parse(input)?;
        }
        Asker::Hook => {
            params[super::HOOK] = true.into();
            super::parse_hook(&request)?;
        }
    };
    crate::cli::add_caller(socket, &mut params)?;
    if params.get("_caller").is_none() {
        return Err(format!(
            "cannot tell which {APP} tab asks: run this in a tab of the window that it asks. \
             An MCP server of Codex does not get the variables of the tab: run `{CLI} ask` in \
             the shell there. Otherwise ask the user in your own way."
        ));
    }
    let stream = crate::peer::connect(socket).map_err(|error| match error.kind() {
        _ if crate::peer::refused(&error) => error.to_string(),
        _ => format!(
            "{APP} is not running (could not connect to {}: {error}). Ask the user in your own \
             way.",
            socket.display()
        ),
    })?;
    if !cancel.hold(&stream) {
        return Ok(None);
    }
    let mut line = json!({ "id": 1, "method": super::METHOD, "params": params }).to_string();
    line.push('\n');
    let accept = take.map_or(patience, |take| take.min(patience));
    let _ = stream.set_write_timeout(Some(accept));
    let not_sent = |_| format!("{APP} did not take the question; ask the user in your own way");
    (&stream).write_all(line.as_bytes()).map_err(not_sent)?;

    let mut reader = BufReader::new(&stream);
    let mut waits = false;
    loop {
        let limit = match waits {
            true => take,
            false => Some(accept),
        };
        match read(&mut reader, start, limit) {
            _ if cancel.is_cancelled() => return Ok(None),
            Read::Late if waits => {
                if asker == Asker::Hook {
                    let _ = (&stream).write_all(BACK);
                }
                return Ok(Some(super::not_answered("timeout")));
            }
            Read::Late => {
                return Err(format!(
                    "{APP} did not take the question in {} s; ask the user in your own way",
                    accept.as_secs_f32()
                ))
            }
            Read::Ended => {
                return Err(format!(
                    "{APP} closed the connection before the answer; the question is gone, ask \
                     the user in your own way"
                ))
            }
            Read::Line(answer) => {
                if answer["ok"] != true {
                    return Err(refusal(answer["error"].as_str()));
                }
                if answer["result"]["state"] != "waiting" {
                    return Ok(Some(answer["result"].clone()));
                }
                waits = true;
            }
        }
    }
}

fn refusal(error: Option<&str>) -> String {
    match error {
        Some(error) if error.contains("unknown method") => format!(
            "this {APP} window is older than the command and shows no questions; ask the user \
             in your own way"
        ),
        Some(error) => error.to_owned(),
        None => format!("{APP} gave an answer that cannot be read"),
    }
}

enum Read {
    Line(Value),
    Late,
    Ended,
}

/// The next line, until `limit` after `start`.
fn read(reader: &mut BufReader<&UnixStream>, start: Instant, limit: Option<Duration>) -> Read {
    let mut line = Vec::new();
    loop {
        let left = limit.map(|limit| {
            limit
                .saturating_sub(start.elapsed())
                .max(Duration::from_millis(1))
        });
        // macOS refuses a limit when the other side has closed; a read does not
        // wait then.
        let _ = reader.get_ref().set_read_timeout(left);
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => return Read::Ended,
            Ok(_) if line.ends_with(b"\n") => {
                return Read::Line(serde_json::from_slice(&line).unwrap_or_default())
            }
            Ok(_) => return Read::Ended,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if limit.is_some_and(|limit| start.elapsed() >= limit) {
                    return Read::Late;
                }
            }
            Err(_) => return Read::Ended,
        }
    }
}
