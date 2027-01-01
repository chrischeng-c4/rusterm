//! The control server's side of a question. Its connection is held until the
//! window answers or the caller leaves. Both threads block: a question that
//! waits takes no time of the processor.

use std::io::{BufRead, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::control::{Call, ControlEnvelope, ControlRequest, ControlResponse};
use crate::names::APP;

/// The name of this question between the server and the window. The server
/// sets it, whatever the caller sent.
pub(crate) const TOKEN: &str = "_ask";

/// How often it looks for a caller that left while the window has not taken the
/// question.
const LOOK: Duration = Duration::from_millis(250);

pub(crate) fn hold<S>(
    stream: &UnixStream,
    reader: &mut impl BufRead,
    request: ControlRequest,
    dispatch: &(dyn Fn(ControlEnvelope) + Send + Sync),
    shutdown: &AtomicBool,
    window_limit: Duration,
    // The place among the clients that are served at the same time.
    slot: S,
) {
    hold_with_hooks(
        stream,
        reader,
        request,
        dispatch,
        shutdown,
        window_limit,
        slot,
        #[cfg(test)]
        HoldHooks::default(),
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriterState {
    Waiting,
    Writing,
    Done(WriterOutcome),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriterOutcome {
    Left,
    Finished { notify: bool, written: bool },
}

struct HoldSync {
    caller_left: bool,
    state: WriterState,
}

#[cfg(test)]
#[derive(Default)]
struct HoldHooks {
    after_write: Option<Box<dyn FnOnce() + Send>>,
    after_left_check: Option<Box<dyn FnOnce() + Send>>,
}

#[allow(clippy::too_many_arguments)]
fn hold_with_hooks<S>(
    stream: &UnixStream,
    reader: &mut impl BufRead,
    mut request: ControlRequest,
    dispatch: &(dyn Fn(ControlEnvelope) + Send + Sync),
    shutdown: &AtomicBool,
    window_limit: Duration,
    slot: S,
    #[cfg(test)] hooks: HoldHooks,
) {
    let token = crate::tab_id::new();
    let Some(params) = request.params.as_object_mut() else {
        let error = ControlResponse::err(request.id, "the params must be an object");
        let _ = write(stream, &error);
        return;
    };
    params.insert(TOKEN.into(), token.clone().into());
    let id = request.id.clone();
    // The first message says that the window has the question, or why not; the
    // second one is the answer. Keep `reply` solely owned by the window so
    // dropping it (window close / exit) disconnects `answers.recv()` at once.
    let (reply, answers) = mpsc::sync_channel::<ControlResponse>(2);
    let call = Call::default();
    dispatch(ControlEnvelope {
        request,
        reply,
        tty_client: None,
        call: call.clone(),
    });
    let left = |id, back: bool| {
        let (reply, _) = mpsc::sync_channel(1);
        dispatch(ControlEnvelope {
            request: ControlRequest {
                id,
                method: super::LEFT.into(),
                params: json!({ TOKEN: token, "back": back }),
            },
            reply,
            tty_client: None,
            call: Call::default(),
        });
    };
    let start = Instant::now();
    let first = loop {
        match answers.recv_timeout(window_limit.saturating_sub(start.elapsed()).min(LOOK)) {
            Ok(first) => break first,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        if start.elapsed() >= window_limit || shutdown.load(Ordering::Acquire) {
            // The window drops it when it comes to it.
            call.gone.store(true, Ordering::SeqCst);
            let why = format!("timed out waiting for {APP} UI; the question is not shown");
            let _ = write(stream, &ControlResponse::err(id.clone(), why));
            return left(id, false);
        }
    };
    let waits = first.ok
        && first
            .result
            .as_ref()
            .is_some_and(|r| r["state"] == "waiting");
    if write(stream, &first).is_err() {
        return left(id, false);
    }
    if !waits {
        return;
    }
    // A question can wait for hours. The window has a limit of its own for
    // them, so from here on it takes no place of the other commands.
    drop(slot);
    let _ = stream.set_read_timeout(None);
    let Ok(out) = stream.try_clone() else {
        return left(id, false);
    };
    let sync = Arc::new((
        Mutex::new(HoldSync {
            caller_left: false,
            state: WriterState::Waiting,
        }),
        Condvar::new(),
    ));
    let writer_sync = Arc::clone(&sync);
    let writer = std::thread::Builder::new()
        .name("rusterm-ask".into())
        .spawn(move || {
            let received = answers.recv();
            let outcome = match received {
                Ok(answer) if answer.ok => {
                    let notify = answer.result.as_ref().is_some_and(|r| {
                        r["result"] == "asked_back"
                            || (r["result"] == "not_answered" && r["reason"] == "stopped")
                    });
                    let proceed = {
                        let mut guard =
                            writer_sync.0.lock().unwrap_or_else(PoisonError::into_inner);
                        if guard.caller_left {
                            false
                        } else {
                            guard.state = WriterState::Writing;
                            true
                        }
                    };
                    if !proceed {
                        let _ = out.shutdown(Shutdown::Both);
                        return;
                    }
                    #[cfg(test)]
                    if let Some(after_left_check) = hooks.after_left_check {
                        after_left_check();
                    }
                    let written = write(&out, &answer).is_ok();
                    #[cfg(test)]
                    if let Some(after_write) = hooks.after_write {
                        after_write();
                    }
                    WriterOutcome::Finished { notify, written }
                }
                Ok(_) | Err(_) => WriterOutcome::Left,
            };
            {
                let mut guard = writer_sync.0.lock().unwrap_or_else(PoisonError::into_inner);
                if matches!(guard.state, WriterState::Waiting | WriterState::Writing) {
                    guard.state = WriterState::Done(outcome);
                    writer_sync.1.notify_all();
                }
            }
            // Ends the read below. A window that ends drops the question.
            let _ = out.shutdown(Shutdown::Both);
        });
    if writer.is_err() {
        return left(id, false);
    }
    // The end of what the caller sends is its leaving. The only thing that it
    // says before that is that its question went back to the agent.
    let mut said = Vec::new();
    let mut more = [0; 64];
    while let Ok(read @ 1..) = reader.read(&mut more) {
        let keep = read.min(super::client::BACK.len().saturating_sub(said.len()));
        said.extend_from_slice(&more[..keep]);
    }
    // Synchronize with the writer before dispatching:
    // - If it has not started writing yet, mark `caller_left` and emit `ask.left`
    //   without waiting on `answers.recv()`.
    // - If it is already writing, wait for its final decision so a caller that
    //   reads one line and closes immediately still reports `ask.sent`.
    let outcome = {
        let mut guard = sync.0.lock().unwrap_or_else(PoisonError::into_inner);
        guard.caller_left = true;
        match guard.state {
            WriterState::Waiting => {
                guard.state = WriterState::Done(WriterOutcome::Left);
                WriterOutcome::Left
            }
            WriterState::Writing => {
                while matches!(guard.state, WriterState::Writing) {
                    guard = sync.1.wait(guard).unwrap_or_else(PoisonError::into_inner);
                }
                match guard.state {
                    WriterState::Done(outcome) => outcome,
                    WriterState::Waiting | WriterState::Writing => unreachable!(),
                }
            }
            WriterState::Done(outcome) => outcome,
        }
    };
    // Complete BACK means the caller timed out without reading any result, so
    // it overrides the writer outcome (never `ask.sent`).
    let back = said == super::client::BACK;
    match outcome {
        _ if back => left(id, true),
        WriterOutcome::Finished {
            notify: true,
            written,
        } => {
            let (reply, _) = mpsc::sync_channel(1);
            dispatch(ControlEnvelope {
                request: ControlRequest {
                    id,
                    method: super::SENT.into(),
                    params: json!({ TOKEN: token, "written": written }),
                },
                reply,
                tty_client: None,
                call: Call::default(),
            });
        }
        WriterOutcome::Finished { notify: false, .. } | WriterOutcome::Left => left(id, false),
    }
}

fn write(mut stream: &UnixStream, response: &ControlResponse) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(response)?;
    line.push(b'\n');
    stream.write_all(&line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    #[test]
    fn held_reports_sent_written_true_on_live_socket_and_never_true_after_disconnect() {
        // 1. Live socket: writes `asked_back`, reports `ask.sent` with `written: true`.
        {
            let (server, client) = UnixStream::pair().expect("pair");
            let mut reader = BufReader::new(server.try_clone().expect("clone"));
            let (events_tx, events_rx) = mpsc::channel();
            let req = ControlRequest {
                id: json!(1),
                method: super::super::METHOD.into(),
                params: json!({}),
            };
            let shutdown = AtomicBool::new(false);
            let dispatch = move |env: ControlEnvelope| {
                if env.request.method == super::super::METHOD {
                    let _ = env
                        .reply
                        .try_send(ControlResponse::ok(json!(1), json!({ "state": "waiting" })));
                    let _ = env.reply.try_send(ControlResponse::ok(
                        json!(1),
                        super::super::asked_back(None, "why?"),
                    ));
                }
                let _ = events_tx.send((env.request.method, env.request.params));
            };
            hold(
                &server,
                &mut reader,
                req,
                &dispatch,
                &shutdown,
                Duration::from_secs(2),
                (),
            );
            let mut got = String::new();
            let mut cr = BufReader::new(&client);
            cr.read_line(&mut got).expect("waiting");
            got.clear();
            cr.read_line(&mut got).expect("asked_back");
            let events: Vec<_> = events_rx.try_iter().collect();
            let last = events.last().expect("sent event");
            assert_eq!(last.0, super::super::SENT);
            assert_eq!(last.1["written"], json!(true));
        }

        // 2. Peer closes right before writer sends `stopped`: never reports `written: true`.
        {
            let (server, client) = UnixStream::pair().expect("pair");
            let mut reader = BufReader::new(server.try_clone().expect("clone"));
            let (events_tx, events_rx) = mpsc::channel();
            let (reply_tx, reply_rx) = mpsc::channel();
            let req = ControlRequest {
                id: json!(2),
                method: super::super::METHOD.into(),
                params: json!({}),
            };
            let shutdown = AtomicBool::new(false);
            let handle = std::thread::spawn(move || {
                let dispatch = move |env: ControlEnvelope| {
                    if env.request.method == super::super::METHOD {
                        let _ = env
                            .reply
                            .try_send(ControlResponse::ok(json!(2), json!({ "state": "waiting" })));
                        let _ = reply_tx.send(env.reply);
                    }
                    let _ = events_tx.send((env.request.method, env.request.params));
                };
                hold(
                    &server,
                    &mut reader,
                    req,
                    &dispatch,
                    &shutdown,
                    Duration::from_secs(2),
                    (),
                );
            });
            let mut cr = BufReader::new(&client);
            let mut line = String::new();
            cr.read_line(&mut line).expect("waiting");
            drop(cr);
            drop(client);
            let reply = reply_rx.recv().expect("reply");
            let _ = reply.try_send(ControlResponse::ok(json!(2), super::super::stopped()));
            handle.join().expect("join");
            let events: Vec<_> = events_rx.try_iter().collect();
            let last = events.last().expect("final event");
            assert!(
                !(last.0 == super::super::SENT && last.1["written"] == json!(true)),
                "must never report written=true after disconnect: {events:?}"
            );
        }
    }

    #[test]
    fn held_cli_reads_one_line_and_closes_immediately_always_reports_sent() {
        for iter in 0..100 {
            let (server, client) = UnixStream::pair().expect("pair");
            let mut reader = BufReader::new(server.try_clone().expect("clone"));
            let (events_tx, events_rx) = mpsc::channel();
            let (reply_tx, reply_rx) = mpsc::channel();
            let req = ControlRequest {
                id: json!(iter),
                method: super::super::METHOD.into(),
                params: json!({}),
            };
            let shutdown = AtomicBool::new(false);
            let handle = std::thread::spawn(move || {
                let dispatch = move |env: ControlEnvelope| {
                    if env.request.method == super::super::METHOD {
                        let _ = env.reply.try_send(ControlResponse::ok(
                            json!(iter),
                            json!({ "state": "waiting" }),
                        ));
                        let _ = reply_tx.send(env.reply);
                    }
                    let _ = events_tx.send((env.request.method, env.request.params));
                };
                hold(
                    &server,
                    &mut reader,
                    req,
                    &dispatch,
                    &shutdown,
                    Duration::from_secs(2),
                    (),
                );
            });
            let client_handle = std::thread::spawn(move || {
                let mut cr = BufReader::new(client);
                let mut line = String::new();
                cr.read_line(&mut line).expect("waiting");
                line.clear();
                cr.read_line(&mut line).expect("stopped");
                // Immediately drop socket right after reading the one line (like `rusterm ask`).
            });
            let reply = reply_rx.recv().expect("reply");
            let _ = reply.try_send(ControlResponse::ok(json!(iter), super::super::stopped()));
            client_handle.join().expect("client join");
            handle.join().expect("hold join");
            let events: Vec<_> = events_rx.try_iter().collect();
            assert_eq!(
                events.len(),
                2,
                "iter {iter}: expected ask.user + exactly one final event, got {events:?}"
            );
            assert_eq!(
                events[1].0,
                super::super::SENT,
                "iter {iter}: caller read result then closed immediately, must report ask.sent, got {events:?}"
            );
            assert_eq!(events[1].1["written"], json!(true), "iter {iter}");
        }
    }

    #[test]
    fn held_forced_order_caller_closes_after_write_before_notify_still_reports_sent() {
        let (server, client) = UnixStream::pair().expect("pair");
        let mut reader = BufReader::new(server.try_clone().expect("clone"));
        let (events_tx, events_rx) = mpsc::channel();
        let (reply_tx, reply_rx) = mpsc::channel();
        let (wrote_tx, wrote_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let req = ControlRequest {
            id: json!(10),
            method: super::super::METHOD.into(),
            params: json!({}),
        };
        let shutdown = AtomicBool::new(false);
        let handle = std::thread::spawn(move || {
            let dispatch = move |env: ControlEnvelope| {
                if env.request.method == super::super::METHOD {
                    let _ = env.reply.try_send(ControlResponse::ok(
                        json!(10),
                        json!({ "state": "waiting" }),
                    ));
                    let _ = reply_tx.send(env.reply);
                }
                let _ = events_tx.send((env.request.method, env.request.params));
            };
            hold_with_hooks(
                &server,
                &mut reader,
                req,
                &dispatch,
                &shutdown,
                Duration::from_secs(2),
                (),
                HoldHooks {
                    after_write: Some(Box::new(move || {
                        let _ = wrote_tx.send(());
                        let _ = release_rx.recv();
                    })),
                    after_left_check: None,
                },
            );
        });
        let mut cr = BufReader::new(client);
        let mut line = String::new();
        cr.read_line(&mut line).expect("waiting");
        let reply = reply_rx.recv().expect("reply");
        let _ = reply.try_send(ControlResponse::ok(json!(10), super::super::stopped()));
        // Wait until writer finished writing to the socket, then pause it before notifying.
        wrote_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("wrote");
        // Client reads the line and closes immediately while writer is still paused!
        line.clear();
        cr.read_line(&mut line).expect("stopped");
        drop(cr);
        // Give the reader thread a moment to hit EOF before releasing the writer.
        std::thread::sleep(Duration::from_millis(50));
        let _ = release_tx.send(());
        handle.join().expect("hold join");
        let events: Vec<_> = events_rx.try_iter().collect();
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(
            events[1].0,
            super::super::SENT,
            "caller read line and closed while writer paused before notify: must report ask.sent, got {events:?}"
        );
        assert_eq!(events[1].1["written"], json!(true));
    }

    #[test]
    fn held_forced_order_write_failure_reports_sent_written_false() {
        let (server, client) = UnixStream::pair().expect("pair");
        let mut reader = BufReader::new(server.try_clone().expect("clone"));
        let (events_tx, events_rx) = mpsc::channel();
        let (reply_tx, reply_rx) = mpsc::channel();
        let (checked_tx, checked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let req = ControlRequest {
            id: json!(11),
            method: super::super::METHOD.into(),
            params: json!({}),
        };
        let shutdown = AtomicBool::new(false);
        let handle = std::thread::spawn(move || {
            let dispatch = move |env: ControlEnvelope| {
                if env.request.method == super::super::METHOD {
                    let _ = env.reply.try_send(ControlResponse::ok(
                        json!(11),
                        json!({ "state": "waiting" }),
                    ));
                    let _ = reply_tx.send(env.reply);
                }
                let _ = events_tx.send((env.request.method, env.request.params));
            };
            hold_with_hooks(
                &server,
                &mut reader,
                req,
                &dispatch,
                &shutdown,
                Duration::from_secs(2),
                (),
                HoldHooks {
                    after_write: None,
                    after_left_check: Some(Box::new(move || {
                        let _ = checked_tx.send(());
                        let _ = release_rx.recv();
                    })),
                },
            );
        });
        let mut cr = BufReader::new(client);
        let mut line = String::new();
        cr.read_line(&mut line).expect("waiting");
        let reply = reply_rx.recv().expect("reply");
        let _ = reply.try_send(ControlResponse::ok(json!(11), super::super::stopped()));
        // Writer saw caller_left=false; now drop the client socket so write fails.
        checked_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("checked");
        drop(cr);
        std::thread::sleep(Duration::from_millis(50));
        let _ = release_tx.send(());
        handle.join().expect("hold join");
        let events: Vec<_> = events_rx.try_iter().collect();
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[1].0, super::super::SENT);
        assert_eq!(events[1].1["written"], json!(false));
    }

    #[test]
    fn held_caller_closes_without_result_and_window_drop_both_end_cleanly_with_left() {
        // 1. Caller closes with no result sent: reader wakes writer via cancel_tx and dispatches ask.left.
        {
            let (server, client) = UnixStream::pair().expect("pair");
            let mut reader = BufReader::new(server.try_clone().expect("clone"));
            let (events_tx, events_rx) = mpsc::channel();
            let (reply_tx, reply_rx) = mpsc::channel();
            let req = ControlRequest {
                id: json!(12),
                method: super::super::METHOD.into(),
                params: json!({}),
            };
            let shutdown = AtomicBool::new(false);
            let handle = std::thread::spawn(move || {
                let dispatch = move |env: ControlEnvelope| {
                    if env.request.method == super::super::METHOD {
                        let _ = env.reply.try_send(ControlResponse::ok(
                            json!(12),
                            json!({ "state": "waiting" }),
                        ));
                        let _ = reply_tx.send(env.reply);
                    }
                    let _ = events_tx.send((env.request.method, env.request.params));
                };
                hold(
                    &server,
                    &mut reader,
                    req,
                    &dispatch,
                    &shutdown,
                    Duration::from_secs(2),
                    (),
                );
            });
            let mut cr = BufReader::new(client);
            let mut line = String::new();
            cr.read_line(&mut line).expect("waiting");
            // Keep `_reply` alive (simulating window hasn't dropped it yet) and close client.
            let _reply = reply_rx.recv().expect("reply");
            drop(cr);
            handle
                .join()
                .expect("hold must not hang when caller leaves");
            let events: Vec<_> = events_rx.try_iter().collect();
            assert_eq!(events.len(), 2, "{events:?}");
            assert_eq!(events[1].0, super::super::LEFT);
        }

        // 2. Window drops reply sender: writer wakes with Disconnected, shuts down socket, dispatches ask.left.
        {
            let (server, client) = UnixStream::pair().expect("pair");
            let mut reader = BufReader::new(server.try_clone().expect("clone"));
            let (events_tx, events_rx) = mpsc::channel();
            let req = ControlRequest {
                id: json!(13),
                method: super::super::METHOD.into(),
                params: json!({}),
            };
            let shutdown = AtomicBool::new(false);
            let handle = std::thread::spawn(move || {
                let dispatch = move |env: ControlEnvelope| {
                    if env.request.method == super::super::METHOD {
                        let _ = env.reply.try_send(ControlResponse::ok(
                            json!(13),
                            json!({ "state": "waiting" }),
                        ));
                        // Immediately drop `env.reply` (simulating window closing).
                    }
                    let _ = events_tx.send((env.request.method, env.request.params));
                };
                hold(
                    &server,
                    &mut reader,
                    req,
                    &dispatch,
                    &shutdown,
                    Duration::from_secs(2),
                    (),
                );
            });
            let mut cr = BufReader::new(client);
            let mut line = String::new();
            cr.read_line(&mut line).expect("waiting");
            handle
                .join()
                .expect("hold must exit when window drops reply");
            let events: Vec<_> = events_rx.try_iter().collect();
            assert_eq!(events.len(), 2, "{events:?}");
            assert_eq!(events[1].0, super::super::LEFT);
        }
    }

    #[test]
    fn held_back_while_writer_writes_always_reports_left_back_true_and_incomplete_back_stays_as_today(
    ) {
        // Case 1: Complete BACK sent while writer writes `stopped` (even when write succeeds):
        // must always dispatch `ask.left` with `back: true`, never `ask.sent`.
        {
            let (server, mut client) = UnixStream::pair().expect("pair");
            let mut reader = BufReader::new(server.try_clone().expect("clone"));
            let (events_tx, events_rx) = mpsc::channel();
            let (reply_tx, reply_rx) = mpsc::channel();
            let (wrote_tx, wrote_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let req = ControlRequest {
                id: json!(14),
                method: super::super::METHOD.into(),
                params: json!({}),
            };
            let shutdown = AtomicBool::new(false);
            let handle = std::thread::spawn(move || {
                let dispatch = move |env: ControlEnvelope| {
                    if env.request.method == super::super::METHOD {
                        let _ = env.reply.try_send(ControlResponse::ok(
                            json!(14),
                            json!({ "state": "waiting" }),
                        ));
                        let _ = reply_tx.send(env.reply);
                    }
                    let _ = events_tx.send((env.request.method, env.request.params));
                };
                hold_with_hooks(
                    &server,
                    &mut reader,
                    req,
                    &dispatch,
                    &shutdown,
                    Duration::from_secs(2),
                    (),
                    HoldHooks {
                        after_write: Some(Box::new(move || {
                            let _ = wrote_tx.send(());
                            let _ = release_rx.recv();
                        })),
                        after_left_check: None,
                    },
                );
            });
            let mut line = String::new();
            BufReader::new(client.try_clone().expect("clone"))
                .read_line(&mut line)
                .expect("waiting");
            let reply = reply_rx.recv().expect("reply");
            let _ = reply.try_send(ControlResponse::ok(json!(14), super::super::stopped()));
            wrote_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wrote");
            // Hook hits its timeout, sends complete BACK, and closes write side without reading.
            client.write_all(super::super::client::BACK).expect("back");
            client.shutdown(Shutdown::Write).expect("shutdown write");
            std::thread::sleep(Duration::from_millis(50));
            let _ = release_tx.send(());
            handle.join().expect("hold join");
            let events: Vec<_> = events_rx.try_iter().collect();
            assert_eq!(events.len(), 2, "{events:?}");
            assert_eq!(
                events[1].0,
                super::super::LEFT,
                "complete BACK must override writer success and emit ask.left, got {events:?}"
            );
            assert_eq!(events[1].1["back"], json!(true));
        }

        // Case 2: Incomplete BACK (`b"back"` without `\n`) while writer writes `stopped`:
        // stays as today (dispatches `ask.sent` with `written: true`).
        {
            let (server, mut client) = UnixStream::pair().expect("pair");
            let mut reader = BufReader::new(server.try_clone().expect("clone"));
            let (events_tx, events_rx) = mpsc::channel();
            let (reply_tx, reply_rx) = mpsc::channel();
            let (wrote_tx, wrote_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let req = ControlRequest {
                id: json!(15),
                method: super::super::METHOD.into(),
                params: json!({}),
            };
            let shutdown = AtomicBool::new(false);
            let handle = std::thread::spawn(move || {
                let dispatch = move |env: ControlEnvelope| {
                    if env.request.method == super::super::METHOD {
                        let _ = env.reply.try_send(ControlResponse::ok(
                            json!(15),
                            json!({ "state": "waiting" }),
                        ));
                        let _ = reply_tx.send(env.reply);
                    }
                    let _ = events_tx.send((env.request.method, env.request.params));
                };
                hold_with_hooks(
                    &server,
                    &mut reader,
                    req,
                    &dispatch,
                    &shutdown,
                    Duration::from_secs(2),
                    (),
                    HoldHooks {
                        after_write: Some(Box::new(move || {
                            let _ = wrote_tx.send(());
                            let _ = release_rx.recv();
                        })),
                        after_left_check: None,
                    },
                );
            });
            let mut line = String::new();
            BufReader::new(client.try_clone().expect("clone"))
                .read_line(&mut line)
                .expect("waiting");
            let reply = reply_rx.recv().expect("reply");
            let _ = reply.try_send(ControlResponse::ok(json!(15), super::super::stopped()));
            wrote_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("wrote");
            client
                .write_all(&super::super::client::BACK[..super::super::client::BACK.len() - 1])
                .expect("incomplete back");
            client.shutdown(Shutdown::Write).expect("shutdown write");
            std::thread::sleep(Duration::from_millis(50));
            let _ = release_tx.send(());
            handle.join().expect("hold join");
            let events: Vec<_> = events_rx.try_iter().collect();
            assert_eq!(events.len(), 2, "{events:?}");
            assert_eq!(
                events[1].0,
                super::super::SENT,
                "incomplete BACK must stay as today and report ask.sent, got {events:?}"
            );
            assert_eq!(events[1].1["written"], json!(true));
        }

        // Case 3: Complete BACK arriving while writer is paused in `after_left_check`
        // (and write fails after client closes) also reports `ask.left` with `back: true`.
        {
            let (server, mut client) = UnixStream::pair().expect("pair");
            let mut reader = BufReader::new(server.try_clone().expect("clone"));
            let (events_tx, events_rx) = mpsc::channel();
            let (reply_tx, reply_rx) = mpsc::channel();
            let (checked_tx, checked_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let req = ControlRequest {
                id: json!(16),
                method: super::super::METHOD.into(),
                params: json!({}),
            };
            let shutdown = AtomicBool::new(false);
            let handle = std::thread::spawn(move || {
                let dispatch = move |env: ControlEnvelope| {
                    if env.request.method == super::super::METHOD {
                        let _ = env.reply.try_send(ControlResponse::ok(
                            json!(16),
                            json!({ "state": "waiting" }),
                        ));
                        let _ = reply_tx.send(env.reply);
                    }
                    let _ = events_tx.send((env.request.method, env.request.params));
                };
                hold_with_hooks(
                    &server,
                    &mut reader,
                    req,
                    &dispatch,
                    &shutdown,
                    Duration::from_secs(2),
                    (),
                    HoldHooks {
                        after_write: None,
                        after_left_check: Some(Box::new(move || {
                            let _ = checked_tx.send(());
                            let _ = release_rx.recv();
                        })),
                    },
                );
            });
            let mut line = String::new();
            BufReader::new(client.try_clone().expect("clone"))
                .read_line(&mut line)
                .expect("waiting");
            let reply = reply_rx.recv().expect("reply");
            let _ = reply.try_send(ControlResponse::ok(json!(16), super::super::stopped()));
            checked_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("checked");
            client.write_all(super::super::client::BACK).expect("back");
            drop(client);
            std::thread::sleep(Duration::from_millis(50));
            let _ = release_tx.send(());
            handle.join().expect("hold join");
            let events: Vec<_> = events_rx.try_iter().collect();
            assert_eq!(events.len(), 2, "{events:?}");
            assert_eq!(
                events[1].0,
                super::super::LEFT,
                "complete BACK before write must emit ask.left, got {events:?}"
            );
            assert_eq!(events[1].1["back"], json!(true));
        }
    }
}
