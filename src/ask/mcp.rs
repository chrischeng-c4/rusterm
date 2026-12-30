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

#[cfg(test)]
use super::client::Cancel;
#[cfg(not(test))]
use super::client::{self, Cancel};

/// How often a client that asked for progress hears that the question waits.
/// Claude Code ends a call that is silent for 30 minutes.
const PROGRESS: Duration = Duration::from_secs(5 * 60);

/// Whether the server offers the tool: not with the integration turned off.
pub(crate) fn offered() -> bool {
    !std::env::var_os(crate::names::var!("AGENT_CONTEXT")).is_some_and(|value| value == "0")
}

#[cfg(test)]
pub(crate) type AskRunnerHook =
    dyn Fn(&Value, &Cancel) -> Result<Option<Value>, String> + Send + Sync;

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AskPhase {
    AfterResultBeforeOutput,
    AfterWriteBeforeRelease,
}

#[cfg(test)]
pub(crate) type AskPhaseHook = dyn Fn(AskPhase, &Value) + Send + Sync;

#[cfg(test)]
std::thread_local! {
    static ASK_RUNNER_HOOK: std::cell::RefCell<Option<Arc<AskRunnerHook>>> =
        const { std::cell::RefCell::new(None) };
    static ASK_PHASE_HOOK: std::cell::RefCell<Option<Arc<AskPhaseHook>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct AskPhaseGuard(Option<Arc<AskPhaseHook>>);

#[cfg(test)]
impl AskPhaseGuard {
    pub(crate) fn install(hook: Arc<AskPhaseHook>) -> Self {
        let prev = ASK_PHASE_HOOK.with(|slot| slot.borrow_mut().replace(hook));
        Self(prev)
    }
}

#[cfg(test)]
impl Drop for AskPhaseGuard {
    fn drop(&mut self) {
        ASK_PHASE_HOOK.with(|slot| {
            *slot.borrow_mut() = self.0.take();
        });
    }
}

#[cfg(test)]
pub(crate) struct AskRunnerGuard(Option<Arc<AskRunnerHook>>);

#[cfg(test)]
impl AskRunnerGuard {
    pub(crate) fn install(hook: Arc<AskRunnerHook>) -> Self {
        let prev = ASK_RUNNER_HOOK.with(|slot| slot.borrow_mut().replace(hook));
        Self(prev)
    }
}

#[cfg(test)]
impl Drop for AskRunnerGuard {
    fn drop(&mut self) {
        ASK_RUNNER_HOOK.with(|slot| {
            *slot.borrow_mut() = self.0.take();
        });
    }
}

type WriteErrorHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct ActiveIdsState {
    next_seq: u64,
    ids: HashMap<String, u64>,
    fatal_write_err: Option<(io::ErrorKind, String)>,
    on_write_error: Vec<WriteErrorHook>,
}

/// Unified in-flight JSON-RPC request ID reservation shared across concurrent
/// MCP tool dispatchers (`ask` and `mail`) so duplicate IDs are rejected
/// atomically before any worker/RPC starts, cancellation wins without waiting
/// on the output lock, and old completions never release or overwrite a newer
/// owner.
#[derive(Clone, Default)]
pub(crate) struct ActiveIds(Arc<Mutex<ActiveIdsState>>);

impl ActiveIds {
    pub(crate) fn contains(&self, key: &str) -> bool {
        let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.ids.contains_key(key)
    }

    pub(crate) fn try_reserve(&self, key: &str) -> Option<u64> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.ids.contains_key(key) {
            return None;
        }
        let seq = state.next_seq;
        state.next_seq = state.next_seq.wrapping_add(1);
        state.ids.insert(key.to_owned(), seq);
        Some(seq)
    }

    pub(crate) fn is_owner(&self, key: &str, expected_seq: u64) -> bool {
        let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.ids.get(key) == Some(&expected_seq)
    }

    /// Atomically verifies that `(key, expected_seq)` still owns the ID and
    /// releases it. Callers MUST hold the `writer` mutex so cancellation cannot
    /// race with emitting a stale reply.
    pub(crate) fn claim_and_release(&self, key: &str, expected_seq: u64) -> bool {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.ids.get(key) == Some(&expected_seq) {
            state.ids.remove(key);
            true
        } else {
            false
        }
    }

    pub(crate) fn release(&self, key: &str, expected_seq: u64) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.ids.get(key) == Some(&expected_seq) {
            state.ids.remove(key);
        }
    }

    pub(crate) fn on_write_error(&self, hook: WriteErrorHook) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.on_write_error.push(hook);
    }

    pub(crate) fn record_write_error(&self, err: &io::Error) {
        let hooks = {
            let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if state.fatal_write_err.is_none() {
                state.fatal_write_err = Some((err.kind(), err.to_string()));
            }
            state.on_write_error.clone()
        };
        // Invoke cancellation hooks strictly after releasing `ActiveIds` lock
        // so waiters cancel immediately without lock inversion.
        for hook in hooks {
            hook();
        }
    }

    pub(crate) fn has_write_error(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.fatal_write_err.is_some()
    }

    pub(crate) fn take_write_error(&self) -> Option<io::Error> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .fatal_write_err
            .take()
            .map(|(kind, msg)| io::Error::new(kind, msg))
    }
}

/// The calls that wait, by the id of their request.
#[derive(Clone, Default)]
pub(crate) struct Calls(Arc<Mutex<HashMap<String, (u64, Cancel)>>>);

impl Calls {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u64, Cancel)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The client has given up the request `id`. Releases its ID reservation
    /// immediately without waiting on the output lock.
    pub(crate) fn cancel(&self, id: &Value, active_ids: &ActiveIds) {
        let key = id.to_string();
        let removed = self.lock().remove(&key);
        if let Some((seq, call)) = removed {
            call.cancel();
            active_ids.release(&key, seq);
        }
    }

    pub(crate) fn cancel_all(&self, active_ids: &ActiveIds) {
        let entries: Vec<(String, u64, Cancel)> = self
            .lock()
            .drain()
            .map(|(key, (seq, call))| (key, seq, call))
            .collect();
        for (key, seq, call) in entries {
            call.cancel();
            active_ids.release(&key, seq);
        }
    }

    /// Takes the request if it calls this tool, and answers it from a thread of
    /// `scope`.
    pub(crate) fn take<'scope, W: Write + Send>(
        &self,
        message: &Value,
        socket: PathBuf,
        writer: &'scope Mutex<W>,
        scope: &'scope Scope<'scope, '_>,
        active_ids: &ActiveIds,
    ) -> bool {
        let params = &message["params"];
        let id = message["id"].clone();
        #[cfg(test)]
        let test_runner = ASK_RUNNER_HOOK.with(|slot| slot.borrow().clone());
        #[cfg(test)]
        let phase_hook = ASK_PHASE_HOOK.with(|slot| slot.borrow().clone());
        #[cfg(test)]
        let is_offered = test_runner.is_some() || offered();
        #[cfg(not(test))]
        let is_offered = offered();
        if message["method"] != "tools/call"
            || params["name"] != super::TOOL
            || id.is_null()
            || !is_offered
        {
            return false;
        }
        let input = params["arguments"].clone();
        let token = params["_meta"]["progressToken"].clone();
        // The limits are those of the thread that serves.
        let patience = crate::control::limits().tool;
        let key = id.to_string();
        let Some(my_seq) = active_ids.try_reserve(&key) else {
            if let Err(err) = write(
                writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32600,
                        "message": "Invalid Request: duplicate in-flight request id"
                    }
                }),
            ) {
                active_ids.record_write_error(&err);
                self.cancel_all(active_ids);
            }
            return true;
        };
        let cancel = Cancel::default();
        self.lock().insert(key.clone(), (my_seq, cancel.clone()));
        let calls = self.clone();
        let ids = active_ids.clone();
        scope.spawn(move || {
            #[cfg(test)]
            let ask = || match &test_runner {
                Some(runner) => runner(&input, &cancel),
                None => Err(
                    "test build must install AskRunnerGuard instead of calling real ask::client"
                        .into(),
                ),
            };
            #[cfg(not(test))]
            let ask = || {
                let asker = client::Asker::Command;
                client::ask(&socket, &input, patience, None, &cancel, asker)
            };
            let _ = (&socket, patience);
            let answer = match token.is_null() {
                true => ask(),
                false => {
                    let progress_ids = ids.clone();
                    let progress_key = key.clone();
                    with_progress(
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
                            let write_err = {
                                let mut w = writer.lock().unwrap_or_else(PoisonError::into_inner);
                                if progress_ids.is_owner(&progress_key, my_seq) {
                                    write_locked(&mut *w, &progress).err()
                                } else {
                                    None
                                }
                            };
                            if let Some(err) = write_err {
                                progress_ids.record_write_error(&err);
                            }
                        },
                        ask,
                    )
                }
            };
            #[cfg(test)]
            if let Some(ref hook) = phase_hook {
                hook(AskPhase::AfterResultBeforeOutput, &id);
            }
            let result = match answer {
                Ok(None) => None,
                Ok(Some(answer)) => Some(json!({
                    "content": [{"type": "text", "text": answer.to_string()}],
                    "isError": false
                })),
                Err(why) => Some(crate::mcp::tool_error(&why)),
            };
            // Lock order: writer -> ActiveIds. Claim ownership and emit the
            // full line atomically; if cancellation already released the ID,
            // emit nothing.
            let write_err = {
                let mut w = writer.lock().unwrap_or_else(PoisonError::into_inner);
                if !ids.claim_and_release(&key, my_seq) {
                    None
                } else if let Some(result) = result {
                    write_locked(
                        &mut *w,
                        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
                    )
                    .err()
                } else {
                    None
                }
            };
            if let Some(err) = write_err {
                ids.record_write_error(&err);
            }
            #[cfg(test)]
            if let Some(ref hook) = phase_hook {
                hook(AskPhase::AfterWriteBeforeRelease, &id);
            }
            let mut map = calls.lock();
            if map.get(&key).is_some_and(|(seq, _)| *seq == my_seq) {
                map.remove(&key);
            }
        });
        true
    }
}

/// Writes one JSON-RPC message while the caller already holds the `writer` lock.
pub(crate) fn write_locked<W: Write>(writer: &mut W, message: &Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()
}

/// One message of the server.
pub(crate) fn write<W: Write>(writer: &Mutex<W>, message: &Value) -> io::Result<()> {
    let mut writer = writer.lock().unwrap_or_else(PoisonError::into_inner);
    write_locked(&mut *writer, message)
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
