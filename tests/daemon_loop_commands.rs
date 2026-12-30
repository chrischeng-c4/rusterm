//! Wire-level RED tests for `loop_list` caller verification, profile/tab
//! scoping, and non-mutating reads over the `rustermd` Unix socket
//! (`#398` / `#507`).
//!
//! Uses only `tests/support/home.rs` (`alone()`), private `0700` short `/tmp`
//! directories, `DaemonServer::start_with_state`, `attach_loop_scheduler_with_lock`,
//! and raw `UnixStream` JSON lines. No real app, agent, or user endpoint is used.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::daemon::{
    DaemonServer, DaemonState, LoopSchedulerHandle, SpawnSessionRequest, WireSpawnOptions,
    DAEMON_PROTOCOL_VERSION,
};
use rusterm::loops::{LoopBinding, LoopRecord, LoopSnapshot, SystemLoopClock, MIN_INTERVAL_MS};
use rusterm::profiles::{AuthSource, Binding};
use rusterm::terminal::SpawnOptions;
use serde_json::{json, Value};

const HELPER_ENV: &str = "RUSTERM_TEST_LOOP_CMD_HELPER";
const HELPER_DIR_ENV: &str = "RUSTERM_TEST_LOOP_CMD_DIR";
const HELPER_SOCK_ENV: &str = "RUSTERM_TEST_LOOP_CMD_SOCK";
const HELPER_OUT_ENV: &str = "RUSTERM_TEST_LOOP_CMD_OUT";
const HELPER_GATE_ENV: &str = "RUSTERM_TEST_LOOP_CMD_GATE";

const TAB_A1: &str = "11111111-1111-4111-8111-111111111111";
const TAB_A2: &str = "22222222-2222-4222-8222-222222222222";
const TAB_B1: &str = "33333333-3333-4333-8333-333333333333";
const PROFILE_B: &str = "11111111111111111111111111111111";
const UNAUTHORIZED_MSG: &str = "loop caller identity could not be verified";
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const HELPER_TIMEOUT: Duration = Duration::from_secs(10);

static SEQ: AtomicU64 = AtomicU64::new(0);

struct PrivateDir(PathBuf);

impl PrivateDir {
    fn new(label: &str) -> Self {
        let dir = (0..64)
            .find_map(|_| {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let d = PathBuf::from(format!("/tmp/rlm-{}-{label}-{n}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&d) {
                    Ok(()) => Some(d),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create 0700 test dir failed: {e}"),
                }
            })
            .expect("allocate unique /tmp test dir within 64 attempts");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Ensures bounded release sentinel creation, daemon shutdown, and scheduler
/// stop even if an assertion panics mid-test.
struct TestHarness {
    gate_path: Option<PathBuf>,
    server: Option<DaemonServer>,
    handle: Option<LoopSchedulerHandle>,
}

impl TestHarness {
    fn finish(mut self) {
        self.teardown();
    }

    fn teardown(&mut self) {
        if let Some(gate) = self.gate_path.take() {
            if !gate.exists() {
                let _ = write_0600_idempotent(&gate, b"release");
            }
        }
        if let Some(server) = self.server.take() {
            server.shutdown();
            server.join();
        }
        if let Some(handle) = self.handle.take() {
            handle.stop_and_join();
        }
    }
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        self.teardown();
    }
}

fn write_0600(path: &Path, bytes: &[u8]) {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .expect("create 0600 file");
    f.write_all(bytes).expect("write 0600 file");
}

fn write_0600_idempotent(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(mut f) => f.write_all(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

fn assert_helper_endpoints_isolated() {
    let fixture_dir = PathBuf::from(std::env::var_os(HELPER_DIR_ENV).expect("helper dir env"));
    for key in [
        "RUSTERM_SOCKET",
        "RUSTERM_TAB_SOCKET",
        "RUSTERM_PTY_SOCKET",
        "RUSTERM_TAB_PTY_SOCKET",
    ] {
        let val = PathBuf::from(
            std::env::var_os(key).unwrap_or_else(|| panic!("helper missing isolated {key}")),
        );
        assert!(
            val.starts_with(&fixture_dir),
            "helper {key} ({val:?}) must stay inside private fixture dir ({fixture_dir:?})"
        );
    }
    for key in ["HOME", "TMPDIR", "RUSTERM_TEST_HOME"] {
        let val = PathBuf::from(
            std::env::var_os(key).unwrap_or_else(|| panic!("helper missing isolated {key}")),
        );
        assert!(
            val.starts_with(&fixture_dir),
            "helper {key} ({val:?}) must stay inside private fixture dir ({fixture_dir:?})"
        );
    }
    let cwd = std::env::current_dir().expect("helper cwd");
    let canon_dir = fixture_dir
        .canonicalize()
        .unwrap_or_else(|_| fixture_dir.clone());
    let canon_cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
    assert!(
        canon_cwd.starts_with(&canon_dir),
        "helper cwd ({cwd:?}) must stay inside private fixture dir ({fixture_dir:?})"
    );
}

fn helper_hold_until_released() {
    assert_helper_endpoints_isolated();
    let gate_path = PathBuf::from(std::env::var_os(HELPER_GATE_ENV).expect("helper gate env"));
    let _ = wait_for_file(&gate_path, HELPER_TIMEOUT);
}

fn helper_query_loop_list() {
    assert_helper_endpoints_isolated();
    let socket = PathBuf::from(std::env::var_os(HELPER_SOCK_ENV).expect("helper socket env"));
    let out_path = PathBuf::from(std::env::var_os(HELPER_OUT_ENV).expect("helper out env"));
    let gate_path = PathBuf::from(std::env::var_os(HELPER_GATE_ENV).expect("helper gate env"));
    let ready = wait_for_file(&gate_path, HELPER_TIMEOUT);
    assert!(
        ready,
        "query helper timed out waiting for parent ready sentinel"
    );
    let (raw_all, resp_all) = send_json_line(&socket, &json!({"op": "loop_list"}));
    let (raw_a1, resp_a1) = send_json_line(&socket, &json!({"op": "loop_list", "tab_id": TAB_A1}));
    let (raw_b1, resp_b1) = send_json_line(&socket, &json!({"op": "loop_list", "tab_id": TAB_B1}));
    let report = json!({
        "all": {"raw": raw_all, "json": resp_all},
        "a1": {"raw": raw_a1, "json": resp_a1},
        "b1": {"raw": raw_b1, "json": resp_b1},
    });
    let bytes = serde_json::to_vec(&report).expect("serialize helper report");
    write_0600(&out_path, &bytes);
}

fn isolated_helper_options(
    exe: &Path,
    test_name: &str,
    dir: &Path,
    ctl_socket: &Path,
    pty_socket: &Path,
    tab_id: &str,
    mode: &str,
    gate_path: &Path,
    out_path: Option<&Path>,
) -> SpawnOptions {
    let mut opts = SpawnOptions::new(exe, dir)
        .args(["--exact", test_name, "--nocapture"])
        .env("RUSTERM_TAB_ID", tab_id)
        .env("RUSTERM_SOCKET", ctl_socket)
        .env("RUSTERM_TAB_SOCKET", ctl_socket)
        .env("RUSTERM_PTY_SOCKET", pty_socket)
        .env("RUSTERM_TAB_PTY_SOCKET", pty_socket)
        .env("RUSTERM_TEST_HOME", dir)
        .env("HOME", dir)
        .env("TMPDIR", dir)
        .env("PATH", "/usr/bin:/bin")
        .env(HELPER_ENV, mode)
        .env(HELPER_DIR_ENV, dir)
        .env(HELPER_SOCK_ENV, pty_socket)
        .env(HELPER_GATE_ENV, gate_path);
    if let Some(out) = out_path {
        opts = opts.env(HELPER_OUT_ENV, out);
    }
    opts.alone();
    opts
}

fn paused_record(id: &str, profile: &str, tab_id: &str, conv: &str, prompt: &str) -> LoopRecord {
    LoopRecord {
        id: id.into(),
        binding: LoopBinding {
            channel: rusterm::instance_name().into(),
            profile: profile.into(),
            tab_id: tab_id.into(),
            conversation_id: conv.into(),
        },
        label: format!("label-{id}"),
        prompt: prompt.into(),
        interval_ms: MIN_INTERVAL_MS,
        next_due_ms: 60_000,
        orig_due_ms: None,
        missed_count: 0,
        waiting_reason: None,
        paused_individual: true,
        paused_by_global: false,
        pending_review: false,
        last_delivered_report_seq: None,
        attempts: Vec::new(),
    }
}

fn seed_snapshot_bytes() -> Vec<u8> {
    let snapshot = LoopSnapshot {
        version: 2,
        records: vec![
            paused_record("loop-a1", "default", TAB_A1, "conv-a1", "secret-alpha"),
            paused_record("loop-a2", "default", TAB_A2, "conv-a2", "secret-alpha-2"),
            paused_record("loop-b1", PROFILE_B, TAB_B1, "conv-b1", "secret-beta"),
        ],
        tab_holds: Vec::new(),
        tab_barriers: Vec::new(),
    };
    serde_json::to_vec(&snapshot).expect("serialize seeded snapshot")
}

fn send_json_line(socket: &Path, req: &Value) -> (String, Value) {
    let mut stream = UnixStream::connect(socket).expect("connect daemon socket");
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .expect("set write timeout");
    let mut line = serde_json::to_vec(req).expect("serialize request");
    line.push(b'\n');
    stream.write_all(&line).expect("write request");
    stream.flush().expect("flush request");
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    let n = reader.read_line(&mut resp_line).expect("read response");
    assert!(n > 0, "daemon closed connection without replying");
    let parsed: Value = serde_json::from_str(resp_line.trim()).expect("parse JSON response");
    (resp_line, parsed)
}

fn wait_hello_ready(socket: &Path) {
    let (_, resp) = send_json_line(
        socket,
        &json!({"op": "hello", "client_protocol": DAEMON_PROTOCOL_VERSION}),
    );
    assert_eq!(resp["kind"], "hello", "expected hello response, got {resp}");
    assert_eq!(
        resp["supports_loop_gate"], true,
        "scheduler must be attached and ready before running loop_list test (got {resp})"
    );
}

fn record_ids(resp: &Value) -> Vec<String> {
    resp["records"]
        .as_array()
        .expect("records must be an array")
        .iter()
        .map(|r| r["id"].as_str().expect("record id").to_owned())
        .collect()
}

fn assert_live_session_identity(state: &DaemonState, session_id: u64, tab_id: &str, profile: &str) {
    let info = state
        .get_session_info(session_id)
        .expect("session info must exist");
    assert_eq!(info.id, session_id, "session id mismatch");
    assert_eq!(
        info.tab_id.as_deref(),
        Some(tab_id),
        "spawn_session must preserve valid UUID tab_id"
    );
    assert_eq!(
        info.binding.profile_id, profile,
        "session profile_id mismatch"
    );
    assert!(info.pid.is_some(), "session must have a real child pid");
    assert!(
        info.exit.is_none(),
        "session must still be alive before sending loop_list (exit={:?})",
        info.exit
    );
}

#[test]
fn unverified_same_uid_peer_forging_existing_tab_profile_is_rejected() {
    if std::env::var_os(HELPER_ENV).as_deref() == Some("hold".as_ref()) {
        helper_hold_until_released();
        return;
    }

    let dir = PrivateDir::new("unauth");
    let ctl_socket = dir.path().join("ctl.sock");
    let socket = dir.path().join("pty.sock");
    let store_path = dir.path().join("pty.sock.loops.json");
    let release_path = dir.path().join("release-hold");
    let initial_bytes = seed_snapshot_bytes();
    write_0600(&store_path, &initial_bytes);

    let state = Arc::new(DaemonState::new());
    let handle = state
        .attach_loop_scheduler_with_lock(&store_path, Arc::new(SystemLoopClock))
        .expect("attach loop scheduler");
    let server = DaemonServer::start_with_state(&socket, Arc::clone(&state)).expect("start server");
    let harness = TestHarness {
        gate_path: Some(release_path.clone()),
        server: Some(server),
        handle: Some(handle),
    };
    wait_hello_ready(&socket);

    // Seed one real, live default-profile session with a valid UUID tab_id so
    // the forged tab_id/profile/session_id truly exist while the request runs.
    let exe = std::env::current_exe().expect("current test exe");
    let opts = isolated_helper_options(
        &exe,
        "unverified_same_uid_peer_forging_existing_tab_profile_is_rejected",
        dir.path(),
        &ctl_socket,
        &socket,
        TAB_A1,
        "hold",
        &release_path,
        None,
    );
    let session = state
        .spawn_session(SpawnSessionRequest {
            binding: Binding {
                profile_id: "default".into(),
                auth_source: AuthSource::Native,
            },
            workspace: "ws".into(),
            options: WireSpawnOptions::from(&opts),
            fallback: false,
            asked: None,
        })
        .expect("spawn synthetic default hold session");
    assert_live_session_identity(&state, session.id, TAB_A1, "default");

    let (raw, resp) = send_json_line(
        &socket,
        &json!({
            "op": "loop_list",
            "tab_id": TAB_A1,
            "profile": "default",
            "session_id": session.id,
            "verified": true
        }),
    );

    // Release hold helper and wait boundedly before tearing down daemon.
    write_0600_idempotent(&release_path, b"release").expect("write release sentinel");
    let deadline = Instant::now() + HELPER_TIMEOUT;
    let exited = loop {
        if state
            .get_session_info(session.id)
            .is_some_and(|info| info.exit.is_some())
        {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    harness.finish();
    assert!(
        exited,
        "hold helper tab must exit cleanly within {HELPER_TIMEOUT:?}"
    );

    assert_eq!(
        resp["kind"], "error",
        "unverified same-UID peer must be rejected (got {resp})"
    );
    assert_eq!(
        resp["message"], UNAUTHORIZED_MSG,
        "must return documented unauthorized message (got {resp})"
    );
    for forbidden in [
        "secret-alpha",
        "secret-alpha-2",
        "secret-beta",
        "loop-a1",
        "loop-a2",
        "loop-b1",
    ] {
        assert!(
            !raw.contains(forbidden),
            "unauthorized response must not leak `{forbidden}` (got {raw})"
        );
    }
    assert_eq!(
        fs::read(&store_path).expect("read store after"),
        initial_bytes,
        "rejected loop_list must never modify store file"
    );
}

#[test]
fn verified_tab_peer_lists_only_own_profile_and_tab_without_writing() {
    if std::env::var_os(HELPER_ENV).as_deref() == Some("query".as_ref()) {
        helper_query_loop_list();
        return;
    }

    let dir = PrivateDir::new("auth");
    let ctl_socket = dir.path().join("ctl.sock");
    let socket = dir.path().join("pty.sock");
    let store_path = dir.path().join("pty.sock.loops.json");
    let ready_path = dir.path().join("parent-ready");
    let out_path = dir.path().join("helper-result.json");
    let initial_bytes = seed_snapshot_bytes();
    write_0600(&store_path, &initial_bytes);

    let state = Arc::new(DaemonState::new());
    let handle = state
        .attach_loop_scheduler_with_lock(&store_path, Arc::new(SystemLoopClock))
        .expect("attach loop scheduler");
    let server = DaemonServer::start_with_state(&socket, Arc::clone(&state)).expect("start server");
    let harness = TestHarness {
        gate_path: Some(ready_path.clone()),
        server: Some(server),
        handle: Some(handle),
    };
    wait_hello_ready(&socket);

    // Spawn the helper directly through DaemonState so the connecting peer's
    // real OS PID belongs to the trusted synthetic PTY tab.
    let exe = std::env::current_exe().expect("current test exe");
    let opts = isolated_helper_options(
        &exe,
        "verified_tab_peer_lists_only_own_profile_and_tab_without_writing",
        dir.path(),
        &ctl_socket,
        &socket,
        TAB_A1,
        "query",
        &ready_path,
        Some(&out_path),
    );
    let session = state
        .spawn_session(SpawnSessionRequest {
            binding: Binding {
                profile_id: "default".into(),
                auth_source: AuthSource::Native,
            },
            workspace: "ws".into(),
            options: WireSpawnOptions::from(&opts),
            fallback: false,
            asked: None,
        })
        .expect("spawn trusted helper tab");
    assert_live_session_identity(&state, session.id, TAB_A1, "default");

    // Signal helper only after spawn_session completes and identity is verified.
    write_0600_idempotent(&ready_path, b"ready").expect("write ready sentinel");

    let deadline = Instant::now() + HELPER_TIMEOUT;
    let exited = loop {
        if state
            .get_session_info(session.id)
            .is_some_and(|info| info.exit.is_some())
        {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    harness.finish();

    assert!(exited, "helper tab must exit within {HELPER_TIMEOUT:?}");
    let report_bytes = fs::read(&out_path).expect("helper must write result JSON");
    let report: Value = serde_json::from_slice(&report_bytes).expect("parse helper report");

    let all = &report["all"]["json"];
    let raw_all = report["all"]["raw"].as_str().expect("raw_all string");
    assert_eq!(all["kind"], "loop_list", "expected loop_list, got {all}");
    let mut all_ids = record_ids(all);
    all_ids.sort();
    assert_eq!(
        all_ids,
        vec!["loop-a1".to_owned(), "loop-a2".to_owned()],
        "verified default-profile tab must see only default-profile records"
    );
    assert!(
        !raw_all.contains("loop-b1") && !raw_all.contains("secret-beta"),
        "loop_list must never leak another profile's records or prompt"
    );

    let a1 = &report["a1"]["json"];
    assert_eq!(a1["kind"], "loop_list", "expected loop_list, got {a1}");
    assert_eq!(
        record_ids(a1),
        vec!["loop-a1".to_owned()],
        "tab_id filter must return only matching record"
    );

    let b1 = &report["b1"]["json"];
    let raw_b1 = report["b1"]["raw"].as_str().expect("raw_b1 string");
    assert_eq!(b1["kind"], "loop_list", "expected loop_list, got {b1}");
    assert!(
        record_ids(b1).is_empty(),
        "cross-profile tab_id filter must return empty list"
    );
    assert!(
        !raw_b1.contains("loop-b1") && !raw_b1.contains("secret-beta"),
        "cross-profile tab_id filter must not leak another profile"
    );

    assert_eq!(
        fs::read(&store_path).expect("read store after"),
        initial_bytes,
        "read-only loop_list must never modify store file"
    );
}

#[test]
fn raw_spawn_session_peer_with_self_claimed_binding_is_rejected() {
    if std::env::var_os(HELPER_ENV).as_deref() == Some("query".as_ref()) {
        helper_query_loop_list();
        return;
    }

    let dir = PrivateDir::new("rawsp");
    let ctl_socket = dir.path().join("ctl.sock");
    let socket = dir.path().join("pty.sock");
    let store_path = dir.path().join("pty.sock.loops.json");
    let ready_path = dir.path().join("parent-ready");
    let out_path = dir.path().join("helper-result.json");
    let initial_bytes = seed_snapshot_bytes();
    write_0600(&store_path, &initial_bytes);

    let state = Arc::new(DaemonState::new());
    let handle = state
        .attach_loop_scheduler_with_lock(&store_path, Arc::new(SystemLoopClock))
        .expect("attach loop scheduler");
    let server = DaemonServer::start_with_state(&socket, Arc::clone(&state)).expect("start server");
    let harness = TestHarness {
        gate_path: Some(ready_path.clone()),
        server: Some(server),
        handle: Some(handle),
    };
    wait_hello_ready(&socket);

    // Send an unauthenticated ordinary raw SpawnSessionRequest with a
    // self-claimed default binding and valid UUID tab_id.
    let exe = std::env::current_exe().expect("current test exe");
    let opts = isolated_helper_options(
        &exe,
        "raw_spawn_session_peer_with_self_claimed_binding_is_rejected",
        dir.path(),
        &ctl_socket,
        &socket,
        TAB_A1,
        "query",
        &ready_path,
        Some(&out_path),
    );
    let spawn_req = SpawnSessionRequest {
        binding: Binding {
            profile_id: "default".into(),
            auth_source: AuthSource::Native,
        },
        workspace: "ws".into(),
        options: WireSpawnOptions::from(&opts),
        fallback: false,
        asked: None,
    };
    let (_, spawn_resp) = send_json_line(
        &socket,
        &json!({
            "op": "spawn_session",
            "request": serde_json::to_value(&spawn_req).expect("serialize SpawnSessionRequest"),
        }),
    );

    if spawn_resp["kind"] == "error" {
        // If unauthenticated raw spawn itself is rejected by future hardening,
        // verify it is an explicit identity refusal rather than a fixture/serde error.
        let msg = spawn_resp["message"].as_str().unwrap_or("");
        assert_eq!(
            msg, UNAUTHORIZED_MSG,
            "raw spawn rejection must be an explicit identity refusal (got {spawn_resp})"
        );
        harness.finish();
        assert_eq!(
            fs::read(&store_path).expect("read store after"),
            initial_bytes,
            "rejected raw spawn must never modify store file"
        );
        return;
    }

    assert_eq!(
        spawn_resp["kind"], "session_spawned",
        "expected session_spawned for raw SpawnSessionRequest fixture (got {spawn_resp})"
    );
    let session_id = spawn_resp["session"]["id"]
        .as_u64()
        .expect("spawned session id");
    assert_live_session_identity(&state, session_id, TAB_A1, "default");

    // Release helper only after raw spawn completed and session is verified live.
    write_0600_idempotent(&ready_path, b"ready").expect("write ready sentinel");

    let deadline = Instant::now() + HELPER_TIMEOUT;
    let exited = loop {
        if state
            .get_session_info(session_id)
            .is_some_and(|info| info.exit.is_some())
        {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    harness.finish();

    assert!(exited, "raw-spawned helper tab must exit within {HELPER_TIMEOUT:?}");
    let report_bytes = fs::read(&out_path).expect("helper must write result JSON");
    let report: Value = serde_json::from_slice(&report_bytes).expect("parse helper report");

    for case in ["all", "a1", "b1"] {
        let resp = &report[case]["json"];
        let raw = report[case]["raw"].as_str().expect("raw response string");
        assert_eq!(
            resp["kind"], "error",
            "peer from unauthenticated raw spawn_session must be rejected on `{case}` (got {resp})"
        );
        assert_eq!(
            resp["message"], UNAUTHORIZED_MSG,
            "must return documented unauthorized message on `{case}` (got {resp})"
        );
        for forbidden in [
            "secret-alpha",
            "secret-alpha-2",
            "secret-beta",
            "loop-a1",
            "loop-a2",
            "loop-b1",
        ] {
            assert!(
                !raw.contains(forbidden),
                "unauthorized response on `{case}` must not leak `{forbidden}` (got {raw})"
            );
        }
    }
    assert_eq!(
        fs::read(&store_path).expect("read store after"),
        initial_bytes,
        "rejected loop_list from raw-spawned peer must never modify store file"
    );
}
