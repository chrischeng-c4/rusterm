//! A stand-in for a `rustermd` that is late. It passes each request on to a
//! real one in the test, after as long as the test says for this kind of
//! request. Nothing here makes load.

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rusterm::daemon::DaemonServer;

#[derive(Default)]
struct Held {
    /// How long each kind of request waits, by its `op`.
    delays: HashMap<String, Duration>,
    /// Two ends of a connection that nobody uses. It is open for as long as
    /// the connections of the window are, so a program that has a copy of one
    /// of them has a copy of these too.
    witness: Option<(UnixStream, UnixStream)>,
    asked: Vec<(String, Option<u64>)>,
    /// The newest request of each kind that was passed on.
    passed: HashMap<String, serde_json::Value>,
    /// `rustermd` said to a subscriber that it ends.
    said_end: bool,
    /// Connections from now on belong to another process.
    replaced: bool,
    /// Fields that this `rustermd` is too old to know, in both directions.
    unknown: &'static [&'static str],
    /// The next request of this kind loses its connection.
    cut: Vec<(String, Cut)>,
    subscribers: Vec<UnixStream>,
    clients: Vec<Client>,
    /// How many connections are open.
    open: usize,
}

/// A connection that is open.
struct Client {
    number: u64,
    subscribed: bool,
    stream: UnixStream,
}

/// When a connection ends.
#[derive(Clone, Copy, PartialEq)]
pub enum Cut {
    /// `rustermd` never sees the request.
    Before,
    /// `rustermd` carries it out, and nobody hears its answer.
    After,
    /// Right after the answer.
    Behind,
}

type Shared = Arc<(Mutex<Held>, Condvar)>;

pub struct SlowDaemon {
    /// Where the window connects.
    pub socket: PathBuf,
    /// The real one, for the test itself.
    pub direct: PathBuf,
    pub server: DaemonServer,
    held: Shared,
}

impl SlowDaemon {
    pub fn start(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = |end: &str| {
            PathBuf::from(format!(
                "/tmp/rt-slow-{}-{tag}-{n}{end}",
                std::process::id()
            ))
        };
        let (socket, direct) = (name(".sock"), name("-real.sock"));
        let _ = std::fs::remove_file(&socket);
        let server = DaemonServer::start(&direct).expect("daemon");
        let listener = UnixListener::bind(&socket).expect("bind");
        let held = Shared::default();
        held.0.lock().unwrap().witness = Some(UnixStream::pair().expect("a pair"));
        let (shared, upstream) = (Arc::clone(&held), direct.clone());
        std::thread::spawn(move || {
            for (number, client) in (0..).zip(listener.incoming().flatten()) {
                let (shared, upstream) = (Arc::clone(&shared), upstream.clone());
                shared.0.lock().unwrap().open += 1;
                std::thread::spawn(move || {
                    relay(client, number, &upstream, &shared);
                    let mut held = shared.0.lock().unwrap();
                    held.clients.retain(|client| client.number != number);
                    held.open -= 1;
                });
            }
        });
        Self {
            socket,
            direct,
            server,
            held,
        }
    }

    /// From now on requests of these kinds wait for `delay`.
    pub fn hold(&self, ops: &[&str], delay: Duration) {
        let mut held = self.held.0.lock().unwrap();
        for op in ops {
            held.delays.insert((*op).to_owned(), delay);
        }
    }

    /// Lets every request through, also those that wait now.
    pub fn release(&self) {
        self.held.0.lock().unwrap().delays.clear();
        self.held.1.notify_all();
    }

    /// Lets the requests of one kind through, also those that wait now. The
    /// other kinds go on waiting.
    pub fn let_through(&self, op: &str) {
        self.held.0.lock().unwrap().delays.remove(op);
        self.held.1.notify_all();
    }

    /// Tells the window something, as `rustermd` does to a subscriber.
    pub fn push(&self, value: &serde_json::Value) {
        let line = format!("{value}\n");
        for stream in &mut self.held.0.lock().unwrap().subscribers {
            let _ = stream.write_all(line.as_bytes());
        }
    }

    /// From now on as a `rustermd` that does not know these fields.
    pub fn without(&self, fields: &'static [&'static str]) {
        self.held.0.lock().unwrap().unknown = fields;
    }

    /// Ends the connection of the next request of this kind.
    pub fn cut(&self, op: &str, when: Cut) {
        self.held.0.lock().unwrap().cut.push((op.to_owned(), when));
    }

    /// As `rustermd` does to a subscriber that did not read for 2 s.
    pub fn cut_subscriptions(&self) {
        for stream in self.held.0.lock().unwrap().subscribers.drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Whether a subscriber was told that `rustermd` ends.
    pub fn said_end(&self) -> bool {
        self.held.0.lock().unwrap().said_end
    }

    /// Another process takes the place of `rustermd`: every connection ends,
    /// and who connects from now on greets the other one. The subscription
    /// stays, so the window has not noticed it.
    pub fn replace(&self) {
        let mut held = self.held.0.lock().unwrap();
        held.replaced = true;
        let mut old = Vec::new();
        for client in held.clients.iter().filter(|client| !client.subscribed) {
            let _ = client.stream.shutdown(std::net::Shutdown::Both);
            old.push(client.number);
        }
        while held.clients.iter().any(|c| old.contains(&c.number)) {
            drop(held);
            std::thread::sleep(Duration::from_millis(1));
            held = self.held.0.lock().unwrap();
        }
    }

    /// Ends every connection, as a `rustermd` that has gone. A new one works.
    pub fn end_connections(&self) {
        let clients = std::mem::take(&mut self.held.0.lock().unwrap().clients);
        for client in clients {
            let _ = client.stream.shutdown(std::net::Shutdown::Both);
        }
        // An end that is still open here is not gone for the client.
        while self.held.0.lock().unwrap().open > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        // Nor is one of which a program has a copy that another test starts
        // just now, until that program runs.
        let next = UnixStream::pair().expect("a pair");
        let witness = self.held.0.lock().unwrap().witness.replace(next);
        let (ours, mut copies) = witness.expect("a witness");
        // macOS takes no limit for a connection that has ended.
        let limit = Some(super::PATIENCE);
        copies.set_read_timeout(limit).expect("a limit");
        drop(ours);
        let end = copies.read(&mut [0]);
        assert!(matches!(end, Ok(0)), "a copy is still open: {end:?}");
    }

    /// The kinds of all requests that arrived, in their order.
    pub fn order(&self) -> Vec<String> {
        let held = self.held.0.lock().unwrap();
        held.asked.iter().map(|(op, _)| op.clone()).collect()
    }

    /// The newest request of this kind that `rustermd` got.
    pub fn last(&self, op: &str) -> Option<serde_json::Value> {
        self.held.0.lock().unwrap().passed.get(op).cloned()
    }

    /// How many requests of this kind arrived, for one tab or for all.
    pub fn asked(&self, op: &str, id: Option<u64>) -> usize {
        let held = self.held.0.lock().unwrap();
        let of = |(name, tab): &&(String, Option<u64>)| name == op && (id.is_none() || *tab == id);
        held.asked.iter().filter(of).count()
    }
}

impl Drop for SlowDaemon {
    fn drop(&mut self) {
        self.release();
        self.server.shutdown();
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_file(&self.direct);
    }
}

fn relay(client: UnixStream, number: u64, upstream: &Path, held: &Shared) {
    let Ok(server) = UnixStream::connect(upstream) else {
        return;
    };
    let mut requests = BufReader::new(client.try_clone().expect("clone"));
    let known = client.try_clone().expect("clone");
    let replaced = {
        let mut held = held.0.lock().unwrap();
        held.clients.push(Client {
            number,
            subscribed: false,
            stream: known,
        });
        held.replaced
    };
    let mut answers = BufReader::new(server.try_clone().expect("clone"));
    let (mut to_client, mut to_server) = (client, server);
    let mut line = String::new();
    while requests.read_line(&mut line).is_ok_and(|count| count > 0) {
        let request: serde_json::Value = serde_json::from_str(&line).expect("json");
        let op = request["op"].as_str().unwrap_or_default().to_owned();
        if op == "subscribe" {
            let stream = to_client.try_clone().expect("clone");
            let mut held = held.0.lock().unwrap();
            held.subscribers.push(stream);
            let own = held.clients.iter_mut().find(|c| c.number == number);
            if let Some(own) = own {
                own.subscribed = true;
            }
        }
        wait(held, &op, request["id"].as_u64());
        let cut = {
            let mut state = held.0.lock().unwrap();
            let due = state.cut.iter().position(|(kind, _)| *kind == op);
            due.map(|at| state.cut.remove(at).1)
        };
        if cut == Some(Cut::Before) {
            break;
        }
        let unknown = held.0.lock().unwrap().unknown;
        if to_server
            .write_all(dropped(&line, unknown).as_bytes())
            .is_err()
        {
            break;
        }
        held.0.lock().unwrap().passed.insert(op.clone(), request);
        loop {
            line.clear();
            let heard = answers.read_line(&mut line).is_ok_and(|count| count > 0);
            if heard {
                line = dropped(&line, unknown);
            }
            if heard && replaced && op == "hello" {
                let mut hello: serde_json::Value = serde_json::from_str(&line).expect("json");
                hello["daemon_pid"] = (std::process::id() + 1).into();
                line = format!("{hello}\n");
            }
            if !heard
                || cut == Some(Cut::After)
                || to_client.write_all(line.as_bytes()).is_err()
                || cut == Some(Cut::Behind)
            {
                let _ = to_client.shutdown(std::net::Shutdown::Both);
                return;
            }
            // A subscription has answers without end.
            if op != "subscribe" {
                break;
            }
            if line.contains(r#""event":"shutdown""#) {
                held.0.lock().unwrap().said_end = true;
            }
        }
        line.clear();
    }
    let _ = to_server.shutdown(std::net::Shutdown::Both);
    let _ = to_client.shutdown(std::net::Shutdown::Both);
}

/// `line` without the fields that are named.
fn dropped(line: &str, fields: &[&str]) -> String {
    if fields.is_empty() {
        return line.to_owned();
    }
    let mut value: serde_json::Value = serde_json::from_str(line).expect("json");
    drop_from(&mut value, fields);
    format!("{value}\n")
}

fn drop_from(value: &mut serde_json::Value, fields: &[&str]) {
    match value {
        serde_json::Value::Object(map) => {
            map.retain(|key, _| !fields.contains(&key.as_str()));
            map.values_mut().for_each(|value| drop_from(value, fields));
        }
        serde_json::Value::Array(all) => all.iter_mut().for_each(|value| drop_from(value, fields)),
        _ => {}
    }
}

fn wait(held: &Shared, op: &str, id: Option<u64>) {
    let start = Instant::now();
    let mut state = held.0.lock().unwrap();
    state.asked.push((op.to_owned(), id));
    while let Some(left) = state
        .delays
        .get(op)
        .and_then(|delay| delay.checked_sub(start.elapsed()))
        .filter(|left| !left.is_zero())
    {
        state = held.1.wait_timeout(state, left).unwrap().0;
    }
}
