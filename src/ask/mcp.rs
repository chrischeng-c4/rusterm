//! The MCP tool `rusterm_ask_user`. A call runs beside the other requests,
//! which the server goes on to answer while the question waits.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::Scope;
use std::time::Duration;

use serde_json::{json, Value};

use super::client::{self, Cancel};

/// How often a client that asked for progress hears that the question waits.
/// Claude Code ends a call that is silent for 30 minutes.
const PROGRESS: Duration = Duration::from_secs(5 * 60);

/// Whether the server offers the tool: not with the integration turned off.
pub(crate) fn offered() -> bool {
    !std::env::var_os(crate::names::var!("AGENT_CONTEXT")).is_some_and(|value| value == "0")
}

/// The calls that wait, by the id of their request.
#[derive(Clone, Default)]
pub(crate) struct Calls(Arc<Mutex<HashMap<String, Cancel>>>);

impl Calls {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Cancel>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The client has given up the request `id`.
    pub(crate) fn cancel(&self, id: &Value) {
        if let Some(call) = self.lock().get(&id.to_string()) {
            call.cancel();
        }
    }

    pub(crate) fn cancel_all(&self) {
        self.lock().values().for_each(Cancel::cancel);
    }

    /// Takes the request if it calls this tool, and answers it from a thread of
    /// `scope`.
    pub(crate) fn take<'scope, W: Write + Send>(
        &self,
        message: &Value,
        socket: PathBuf,
        writer: &'scope Mutex<W>,
        scope: &'scope Scope<'scope, '_>,
    ) -> bool {
        let params = &message["params"];
        let id = message["id"].clone();
        if message["method"] != "tools/call"
            || params["name"] != super::TOOL
            || id.is_null()
            || !offered()
        {
            return false;
        }
        let input = params["arguments"].clone();
        let token = params["_meta"]["progressToken"].clone();
        // The limits are those of the thread that serves.
        let patience = crate::control::limits().tool;
        let (cancel, key) = (Cancel::default(), id.to_string());
        self.lock().insert(key.clone(), cancel.clone());
        let calls = self.clone();
        scope.spawn(move || {
            let asker = client::Asker::Command;
            let ask = || client::ask(&socket, &input, patience, None, &cancel, asker);
            let answer = match token.is_null() {
                true => ask(),
                false => with_progress(
                    PROGRESS,
                    |count| {
                        let progress = json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/progress",
                            "params": {
                                "progressToken": token,
                                "progress": count,
                                "message": "The question still waits for the user.",
                            },
                        });
                        let _ = write(writer, &progress);
                    },
                    ask,
                ),
            };
            calls.lock().remove(&key);
            // A cancelled request gets no answer.
            let result = match answer {
                Ok(None) => return,
                Ok(Some(answer)) => json!({
                    "content": [{"type": "text", "text": answer.to_string()}],
                    "isError": false
                }),
                Err(why) => crate::mcp::tool_error(&why),
            };
            // A client that is gone does not read.
            let _ = write(
                writer,
                &json!({"jsonrpc": "2.0", "id": id, "result": result}),
            );
        });
        true
    }
}

/// One message of the server.
pub(crate) fn write<W: Write>(writer: &Mutex<W>, message: &Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    line.push(b'\n');
    let mut writer = writer.lock().unwrap_or_else(PoisonError::into_inner);
    writer.write_all(&line)?;
    writer.flush()
}

/// Runs `work` and calls `say` with 1, 2, … every `every` until it ends.
fn with_progress<T>(
    every: Duration,
    mut say: impl FnMut(u32) + Send,
    work: impl FnOnce() -> T,
) -> T {
    let (done, waits) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let mut count = 0;
            while waits.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
                count += 1;
                say(count);
            }
        });
        let result = work();
        drop(done);
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_said_while_the_work_goes_on_and_not_after_it() {
        let (said, hears) = mpsc::channel();
        let result = with_progress(
            Duration::from_millis(5),
            move |count| {
                let _ = said.send(count);
            },
            || {
                let first = hears.recv_timeout(Duration::from_secs(20)).unwrap();
                let second = hears.recv_timeout(Duration::from_secs(20)).unwrap();
                (first, second, hears)
            },
        );
        assert_eq!((result.0, result.1), (1, 2));
        // The thread that says it has ended, and its sender with it.
        while result.2.try_recv().is_ok() {}
        assert_eq!(result.2.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
}
