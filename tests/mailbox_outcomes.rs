//! Outcome, `--json` PostCommit, and `bell_warning` observability RED tests (#502).
//!
//! Uses only existing public APIs, isolated `0700` temp directories under
//! `tests/support/home.rs`, synthetic fixtures, and a deterministic `ManualClock`.
//! Runs against both `EngineKind::Rsqlite` and `EngineKind::Rusqlite`.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use rusterm::local_store::{Clock, EngineKind, FaultPoint, ManualClock};
use rusterm::mailbox::{
    run_mail_cli, run_mail_mcp_call, ActiveTabContext, CallerAuthority, MailOutcome, MailboxConfig,
    MailboxError, MailboxStore,
};
use serde_json::{json, Map, Value};

const CHANNEL: &str = "mailbox-outcomes-red";
const PROFILE_A: &str = "11111111111111111111111111111111";
const TAB_A1: &str = "11111111-1111-4111-8111-111111111111";
const TAB_A2: &str = "22222222-2222-4222-8222-222222222222";
const BASE_MS: i64 = 1_767_000_000_000;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const BOTH_ENGINES: [EngineKind; 2] = [EngineKind::Rsqlite, EngineKind::Rusqlite];

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = home::home();
        for _ in 0..1000 {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("mb-out-{label}-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                        .expect("chmod 0700 temp dir");
                    return Self(dir);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("atomic create_dir failed for {}: {err}", dir.display()),
            }
        }
        panic!("exhausted unique temp dir attempts for {label}");
    }

    fn sub_private(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir(&path).expect("mkdir private sub");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod 0700 sub");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.0) {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }
}

struct SyntheticAuth {
    profile_id: String,
    tab_id: String,
    name: String,
}

impl SyntheticAuth {
    fn active(profile_id: &str, tab_id: &str, name: &str) -> Self {
        Self {
            profile_id: profile_id.into(),
            tab_id: tab_id.into(),
            name: name.into(),
        }
    }
}

impl CallerAuthority for SyntheticAuth {
    fn resolve_active_caller(&self) -> Result<ActiveTabContext, MailboxError> {
        Ok(ActiveTabContext {
            channel: CHANNEL.into(),
            profile_id: self.profile_id.clone(),
            tab_id: self.tab_id.clone(),
            workspace: "ws".into(),
            name: self.name.clone(),
            numeric_session_id: Some(1),
            open: true,
            temporary_tty: false,
        })
    }
}

fn init_pair(dir: &Path, engine: EngineKind, clock: Arc<dyn Clock>) -> MailboxStore {
    let store = MailboxStore::init_new(
        MailboxConfig::new(dir.to_path_buf(), CHANNEL, engine),
        clock,
    )
    .expect("init store");
    store
        .register_route(PROFILE_A, TAB_A1, "ws", "sender", Some(1))
        .expect("reg A1");
    store
        .register_route(PROFILE_A, TAB_A2, "ws", "reader", Some(2))
        .expect("reg A2");
    store
}

fn sargs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn obj(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(m) => m,
        other => panic!("expected json object, got {other}"),
    }
}

#[test]
fn post_commit_json_cli_and_mcp_expose_committed_and_cause_without_body() {
    let temp = TempDir::new("post-commit-json");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));
    let canary = "SECRET_PC_JSON_CANARY_7731";
    let cause = "post-commit chmod failed";

    for engine in BOTH_ENGINES {
        // CLI --json path.
        let cli_dir = temp.sub_private(&format!("{}-cli", engine.as_str()));
        let cli_hits = Arc::new(AtomicUsize::new(0));
        let cli_hits_c = cli_hits.clone();
        let cli_store =
            init_pair(&cli_dir, engine, clock.clone()).with_fault_hook(Arc::new(move |pt| {
                if pt == FaultPoint::PostCommitPermissionCheck {
                    cli_hits_c.fetch_add(1, Ordering::SeqCst);
                    Err(MailboxError::Forbidden {
                        message: cause.into(),
                    })
                } else {
                    Ok(())
                }
            }));
        let sender_auth = SyntheticAuth::active(PROFILE_A, TAB_A1, "sender");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut body = Cursor::new(canary);
        let cli_run = run_mail_cli(
            &cli_store,
            &sender_auth,
            &sargs(&["send", "reader", "--key", "pc-cli-1", "--json"]),
            &mut body,
            false,
            None,
            &mut out,
            &mut err,
        );
        assert_eq!(cli_hits.load(Ordering::SeqCst), 1, "CLI fault must fire");
        assert_eq!(cli_run.exit_code, 1, "{engine:?}: PostCommit exits 1");
        assert_eq!(
            cli_run.outcome,
            MailOutcome::Done,
            "{engine:?}: PostCommit preserves Done"
        );
        let stdout_str = String::from_utf8_lossy(&out);
        let stderr_str = String::from_utf8_lossy(&err);
        assert!(!stdout_str.contains(canary), "CLI stdout leaked body");
        assert!(!stderr_str.contains(canary), "CLI stderr leaked body");
        let parsed: Value = serde_json::from_slice(&out).unwrap_or_else(|e| {
            panic!("{engine:?}: PostCommit --json must emit valid JSON on stdout ({e}); stdout='{stdout_str}' stderr='{stderr_str}'")
        });
        assert_eq!(parsed["outcome"], "done");
        assert_eq!(parsed["code"], "post_commit_error");
        assert!(
            parsed.to_string().contains(cause),
            "{engine:?}: PostCommit JSON must retain cause '{cause}', got {parsed}"
        );

        // MCP path.
        let mcp_dir = temp.sub_private(&format!("{}-mcp", engine.as_str()));
        let mcp_hits = Arc::new(AtomicUsize::new(0));
        let mcp_hits_c = mcp_hits.clone();
        let mcp_store =
            init_pair(&mcp_dir, engine, clock.clone()).with_fault_hook(Arc::new(move |pt| {
                if pt == FaultPoint::PostCommitPermissionCheck {
                    mcp_hits_c.fetch_add(1, Ordering::SeqCst);
                    Err(MailboxError::Forbidden {
                        message: cause.into(),
                    })
                } else {
                    Ok(())
                }
            }));
        let mcp_res = run_mail_mcp_call(
            &mcp_store,
            &sender_auth,
            "rusterm_mail_send",
            &obj(json!({"to": "reader", "body": canary, "key": "pc-mcp-1"})),
            None,
        );
        assert_eq!(mcp_hits.load(Ordering::SeqCst), 1, "MCP fault must fire");
        assert!(mcp_res.is_error, "{engine:?}: MCP PostCommit sets is_error");
        assert_eq!(
            mcp_res.outcome,
            MailOutcome::Done,
            "{engine:?}: MCP PostCommit preserves Done"
        );
        assert_eq!(mcp_res.content_json["outcome"], "done");
        assert_eq!(mcp_res.content_json["code"], "post_commit_error");
        let mcp_text = mcp_res.content_json.to_string();
        assert!(
            mcp_text.contains(cause),
            "{engine:?}: MCP PostCommit must retain cause '{cause}', got {mcp_text}"
        );
        assert!(!mcp_text.contains(canary), "MCP PostCommit leaked body");
    }
}

#[test]
fn bell_failure_reports_warning_without_failing_commit_across_human_json_and_mcp() {
    let temp = TempDir::new("bell-warning");
    let bell_reason = "bell write disk full";

    for engine in BOTH_ENGINES {
        let clock = Arc::new(ManualClock::new(BASE_MS));
        let dir = temp.sub_private(engine.as_str());
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = hits.clone();
        let store = init_pair(&dir, engine, clock.clone()).with_fault_hook(Arc::new(move |pt| {
            if pt == FaultPoint::PostCommitBeforeBell {
                hits_c.fetch_add(1, Ordering::SeqCst);
                Err(MailboxError::Io {
                    message: bell_reason.into(),
                })
            } else {
                Ok(())
            }
        }));
        let sender_auth = SyntheticAuth::active(PROFILE_A, TAB_A1, "sender");
        let reader_auth = SyntheticAuth::active(PROFILE_A, TAB_A2, "reader");

        // 1. Human CLI send.
        let mut h_out = Vec::new();
        let mut h_err = Vec::new();
        let mut h_body = Cursor::new("bell-human");
        let h_run = run_mail_cli(
            &store,
            &sender_auth,
            &sargs(&["send", "reader"]),
            &mut h_body,
            false,
            None,
            &mut h_out,
            &mut h_err,
        );
        assert_eq!(h_run.exit_code, 0, "{engine:?}: bell failure stays exit 0");
        assert_eq!(h_run.outcome, MailOutcome::Done);
        let h_combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&h_out),
            String::from_utf8_lossy(&h_err)
        );
        assert!(
            h_combined.to_ascii_lowercase().contains("bell") && h_combined.contains(bell_reason),
            "{engine:?}: human CLI output/stderr must expose bell warning, got: {h_combined}"
        );

        // 2. JSON CLI send.
        let mut j_out = Vec::new();
        let mut j_err = Vec::new();
        let mut j_body = Cursor::new("bell-json");
        let j_run = run_mail_cli(
            &store,
            &sender_auth,
            &sargs(&["send", "reader", "--json"]),
            &mut j_body,
            false,
            None,
            &mut j_out,
            &mut j_err,
        );
        assert_eq!(j_run.exit_code, 0);
        let j_val: Value = serde_json::from_slice(&j_out).expect("json send");
        assert!(
            j_val["bell_warning"]
                .as_str()
                .is_some_and(|s| s.contains(bell_reason)),
            "{engine:?}: JSON send must include bell_warning, got {j_val}"
        );

        // 3. MCP send.
        let m_res = run_mail_mcp_call(
            &store,
            &sender_auth,
            "rusterm_mail_send",
            &obj(json!({"to": "reader", "body": "bell-mcp"})),
            None,
        );
        assert!(
            !m_res.is_error,
            "{engine:?}: bell failure must not fail MCP"
        );
        assert_eq!(m_res.outcome, MailOutcome::Done);
        assert!(
            m_res.content_json["bell_warning"]
                .as_str()
                .is_some_and(|s| s.contains(bell_reason)),
            "{engine:?}: MCP send must include bell_warning, got {}",
            m_res.content_json
        );

        // 4. Empty read that triggers retention expiry cleanup reports bell_warning durably.
        clock.set_ms(BASE_MS + 14 * DAY_MS);
        let mut r_out = Vec::new();
        let mut r_err = Vec::new();
        let mut empty = Cursor::new("");
        let r_run = run_mail_cli(
            &store,
            &reader_auth,
            &sargs(&["read", "--limit", "10", "--json"]),
            &mut empty,
            false,
            None,
            &mut r_out,
            &mut r_err,
        );
        assert_eq!(r_run.exit_code, 0);
        let r_val: Value = serde_json::from_slice(&r_out).expect("json read");
        assert!(
            r_val["bell_warning"]
                .as_str()
                .is_some_and(|s| s.contains(bell_reason)),
            "{engine:?}: read triggering expiry cleanup must report bell_warning, got {r_val}"
        );
        assert!(
            hits.load(Ordering::SeqCst) >= 4,
            "{engine:?}: bell fault must fire on all 4 mutations"
        );
        assert_eq!(store.raw_table_count("mail_bodies").expect("bodies"), 0);
    }
}
