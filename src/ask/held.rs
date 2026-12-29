//! The control server's side of a question. Its connection is held until the
//! window answers or the caller leaves. Both threads block: a question that
//! waits takes no time of the processor.

use std::io::{BufRead, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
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
    mut request: ControlRequest,
    dispatch: &(dyn Fn(ControlEnvelope) + Send + Sync),
    shutdown: &AtomicBool,
    window_limit: Duration,
    // The place among the clients that are served at the same time.
    slot: S,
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
    // second one is the answer.
    let (reply, answers) = mpsc::sync_channel::<ControlResponse>(2);
    let call = Call::default();
    dispatch(ControlEnvelope {
        request,
        reply,
        tty_client: None,
        peer_cred: None,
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
            peer_cred: None,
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
    let writer = std::thread::Builder::new()
        .name("rusterm-ask".into())
        .spawn(move || {
            if let Ok(answer) = answers.recv() {
                let _ = write(&out, &answer);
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
    left(id, said == super::client::BACK);
}

fn write(mut stream: &UnixStream, response: &ControlResponse) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(response)?;
    line.push(b'\n');
    stream.write_all(&line)
}
