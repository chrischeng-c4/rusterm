//! Maintenance isolation and `list`/`show` `bell_warning` RED tests (#502).
//!
//! Covers two review-confirmed gaps using isolated `0700` temp directories under
//! `tests/support/home.rs`, synthetic fixtures, and a deterministic `ManualClock`:
//! 1. When expired mail triggers retention cleanup during a keyed `send`, a
//!    `PostCommitPermissionCheck` failure in the maintenance transaction must not
//!    report `MailOutcome::Done` for a requested `send` that was never committed.
//! 2. When `list` or `show` triggers retention cleanup whose `bell` write fails,
//!    CLI (human and `--json`) and MCP responses must surface `bell_warning`
//!    without dropping it or leaking letter body text.
//!
//! Runs against both `EngineKind::Rsqlite` and `EngineKind::Rusqlite`.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use rusterm::local_store::{Clock, EngineKind, FaultPoint, ManualClock};
use rusterm::mailbox::{
    run_mail_cli, run_mail_mcp_call, ActiveTabContext, CallerAuthority, CallerIdentity, CallerKind,
    LetterState, MailOutcome, MailboxConfig, MailboxError, MailboxStore,
};
use serde_json::{json, Map, Value};

const CHANNEL: &str = "mailbox-maintenance-red";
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
            let dir = base.join(format!("mb-mnt-{label}-{}-{n}", std::process::id()));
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

fn caller(profile_id: &str, tab_id: &str) -> CallerIdentity {
    CallerIdentity {
        channel: CHANNEL.into(),
        profile_id: profile_id.into(),
        tab_id: tab_id.into(),
        kind: CallerKind::Tab,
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
fn maintenance_post_commit_failure_does_not_report_unsent_letter_as_done() {
    let temp = TempDir::new("mnt-post-commit");
    let canary = "SECRET_NEW_LETTER_MNT_9042";
    let cause = "maintenance chmod failed";

    for engine in BOTH_ENGINES {
        let clock = Arc::new(ManualClock::new(BASE_MS));
        let dir = temp.sub_private(engine.as_str());
        let c1 = caller(PROFILE_A, TAB_A1);
        let sender_auth = SyntheticAuth::active(PROFILE_A, TAB_A1, "sender");

        let seed_store = init_pair(&dir, engine, clock.clone());
        let old_msg = seed_store
            .send(&c1, "reader", "old-expiring-body", false, Some("old-k1"))
            .expect("seed old letter");
        assert_eq!(seed_store.raw_table_count("mail_messages").expect("m"), 1);
        assert_eq!(seed_store.raw_table_count("mail_bodies").expect("b"), 1);

        // Advance past 14-day unread retention so the next send triggers maintenance.
        clock.set_ms(BASE_MS + 14 * DAY_MS);

        let fired = Arc::new(AtomicBool::new(false));
        let hits = Arc::new(AtomicUsize::new(0));
        let fired_c = fired.clone();
        let hits_c = hits.clone();
        let store = MailboxStore::open_existing(
            MailboxConfig::new(dir.clone(), CHANNEL, engine),
            clock.clone(),
        )
        .expect("reopen with fault")
        .with_fault_hook(Arc::new(move |pt| {
            if pt == FaultPoint::PostCommitPermissionCheck && !fired_c.swap(true, Ordering::SeqCst)
            {
                hits_c.fetch_add(1, Ordering::SeqCst);
                Err(MailboxError::Forbidden {
                    message: cause.into(),
                })
            } else {
                Ok(())
            }
        }));

        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut body = Cursor::new(canary);
        let run = run_mail_cli(
            &store,
            &sender_auth,
            &sargs(&["send", "reader", "--key", "new-k1", "--json"]),
            &mut body,
            false,
            None,
            &mut out,
            &mut err,
        );

        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "{engine:?}: fault must fire once"
        );
        assert!(
            !String::from_utf8_lossy(&out).contains(canary),
            "{engine:?}: stdout leaked new letter body"
        );
        assert!(
            !String::from_utf8_lossy(&err).contains(canary),
            "{engine:?}: stderr leaked new letter body"
        );

        // Reopen and verify the actual durable state of both old and new letters.
        let reopened = MailboxStore::open_existing(
            MailboxConfig::new(dir.clone(), CHANNEL, engine),
            clock.clone(),
        )
        .expect("reopen after maintenance fault");
        let sent_list = reopened.list(&c1, true, Some(20)).expect("list sent");
        let new_exists = sent_list.iter().any(|l| l.message_id != old_msg.message_id);

        if new_exists {
            assert_eq!(
                run.outcome,
                MailOutcome::Done,
                "{engine:?}: if the new letter actually committed, outcome must be Done"
            );
        } else {
            assert_eq!(
                run.outcome,
                MailOutcome::NotDone,
                "{engine:?}: new letter was never committed, so maintenance PostCommit must report NotDone for send"
            );
            let audit = run.audit.as_ref().expect("send audit");
            assert_eq!(
                audit.outcome,
                MailOutcome::NotDone,
                "{engine:?}: audit outcome must be NotDone when the requested send did not commit"
            );
        }
    }
}

#[test]
fn maintenance_outcome_unknown_does_not_claim_new_send_executed() {
    let temp = TempDir::new("mnt-outcome-unknown");
    let canary = "SECRET_NEW_LETTER_UNK_7741";

    for engine in BOTH_ENGINES {
        let clock = Arc::new(ManualClock::new(BASE_MS));
        let dir = temp.sub_private(engine.as_str());
        let c1 = caller(PROFILE_A, TAB_A1);
        let sender_auth = SyntheticAuth::active(PROFILE_A, TAB_A1, "sender");

        let seed_store = init_pair(&dir, engine, clock.clone());
        let old_msg = seed_store
            .send(&c1, "reader", "old-expiring-unk", false, Some("old-unk-1"))
            .expect("seed old letter");

        // Advance past 14-day unread retention so the next send triggers maintenance.
        clock.set_ms(BASE_MS + 14 * DAY_MS);

        let fired = Arc::new(AtomicBool::new(false));
        let hits = Arc::new(AtomicUsize::new(0));
        let fired_c = fired.clone();
        let hits_c = hits.clone();
        let store = MailboxStore::open_existing(
            MailboxConfig::new(dir.clone(), CHANNEL, engine),
            clock.clone(),
        )
        .expect("reopen with unknown-outcome fault")
        .with_fault_hook(Arc::new(move |pt| {
            if pt == FaultPoint::DuringCommitUnknownOutcome && !fired_c.swap(true, Ordering::SeqCst)
            {
                hits_c.fetch_add(1, Ordering::SeqCst);
                Err(MailboxError::Io {
                    message: "simulated maintenance commit uncertainty".into(),
                })
            } else if pt == FaultPoint::DuringReconcileReopen {
                Err(MailboxError::Io {
                    message: "simulated maintenance reconcile failure".into(),
                })
            } else {
                Ok(())
            }
        }));

        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut body = Cursor::new(canary);
        let run = run_mail_cli(
            &store,
            &sender_auth,
            &sargs(&["send", "reader", "--key", "new-unk-1", "--json"]),
            &mut body,
            false,
            None,
            &mut out,
            &mut err,
        );

        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "{engine:?}: maintenance unknown-outcome fault must fire once"
        );
        assert!(
            !String::from_utf8_lossy(&out).contains(canary),
            "{engine:?}: stdout leaked new letter body"
        );
        assert!(
            !String::from_utf8_lossy(&err).contains(canary),
            "{engine:?}: stderr leaked new letter body"
        );

        // Reopen and confirm the requested new letter was never written.
        let reopened = MailboxStore::open_existing(
            MailboxConfig::new(dir.clone(), CHANNEL, engine),
            clock.clone(),
        )
        .expect("reopen after maintenance unknown outcome");
        let sent_list = reopened.list(&c1, true, Some(20)).expect("list sent");
        let new_exists = sent_list.iter().any(|l| l.message_id != old_msg.message_id);
        assert!(
            !new_exists,
            "{engine:?}: new letter must not exist when maintenance failed before send"
        );
        assert_eq!(
            run.outcome,
            MailOutcome::NotDone,
            "{engine:?}: maintenance OutcomeUnknown before send must report NotDone for send"
        );
        assert_eq!(
            run.exit_code, 1,
            "{engine:?}: maintenance OutcomeUnknown before send must exit 1"
        );
        let audit = run.audit.as_ref().expect("send audit");
        assert_eq!(
            audit.outcome,
            MailOutcome::NotDone,
            "{engine:?}: audit outcome must be NotDone when send did not run"
        );
    }
}

#[test]
fn failed_send_across_expiry_keeps_expiry_durable_and_no_partial_new_letter() {
    let temp = TempDir::new("mnt-mid-tx-fail");

    for engine in BOTH_ENGINES {
        let clock = Arc::new(ManualClock::new(BASE_MS));
        let dir = temp.sub_private(engine.as_str());
        let c1 = caller(PROFILE_A, TAB_A1);

        let seed_store = init_pair(&dir, engine, clock.clone());
        let old_msg = seed_store
            .send(&c1, "reader", "old-to-expire", false, Some("exp-k1"))
            .expect("seed old");

        clock.set_ms(BASE_MS + 14 * DAY_MS);

        let fired = Arc::new(AtomicBool::new(false));
        let hits = Arc::new(AtomicUsize::new(0));
        let fired_c = fired.clone();
        let hits_c = hits.clone();
        let store = MailboxStore::open_existing(
            MailboxConfig::new(dir.clone(), CHANNEL, engine),
            clock.clone(),
        )
        .expect("open with mid-tx fault")
        .with_fault_hook(Arc::new(move |pt| {
            if pt == FaultPoint::MidTransactionBeforeCommit && !fired_c.swap(true, Ordering::SeqCst)
            {
                hits_c.fetch_add(1, Ordering::SeqCst);
                Err(MailboxError::Forbidden {
                    message: "simulated mid-tx abort".into(),
                })
            } else {
                Ok(())
            }
        }));

        let res = store.send(&c1, "reader", "should-not-persist", false, Some("new-k2"));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "{engine:?}: fault must hit");
        assert!(res.is_err(), "{engine:?}: faulted send must fail");

        let reopened = MailboxStore::open_existing(
            MailboxConfig::new(dir.clone(), CHANNEL, engine),
            clock.clone(),
        )
        .expect("reopen after failed send");
        let messages = reopened.list(&c1, true, Some(20)).expect("list sent");
        let old_state = reopened
            .status(&c1, &old_msg.message_id)
            .expect("old status")
            .summary;
        let new_exists = messages.iter().any(|l| l.message_id != old_msg.message_id);

        if old_state.state == LetterState::Expired {
            assert!(
                old_state.body_purged,
                "{engine:?}: expired letter body must be purged durably"
            );
            assert!(
                !new_exists,
                "{engine:?}: failed send must not leave a partial new letter"
            );
            assert_eq!(
                reopened.raw_table_count("mail_bodies").expect("bodies"),
                0,
                "{engine:?}: no body should remain when old expired and new failed"
            );
            assert_eq!(
                reopened
                    .raw_table_count("mail_send_keys")
                    .expect("send keys"),
                1,
                "{engine:?}: failed new send must not leave its send key behind"
            );
        } else {
            assert_eq!(
                old_state.state,
                LetterState::Waiting,
                "{engine:?}: if maintenance itself aborted before commit, old letter stays intact"
            );
            assert!(
                !new_exists,
                "{engine:?}: failed send must not leave a partial new letter"
            );
        }
    }
}

#[test]
fn list_and_show_surface_bell_warning_when_maintenance_bell_fails_without_body_leak() {
    let temp = TempDir::new("mnt-list-show-bell");
    let bell_reason = "maintenance bell disk full";
    let show_canary = "SECRET_SHOW_BODY_MNT_5519";

    for engine in BOTH_ENGINES {
        let sender_auth = SyntheticAuth::active(PROFILE_A, TAB_A1, "sender");
        let bell_hits = Arc::new(AtomicUsize::new(0));

        let setup = |label: &str| {
            let clock = Arc::new(ManualClock::new(BASE_MS));
            let dir = temp.sub_private(&format!("{}-{label}", engine.as_str()));
            let c1 = caller(PROFILE_A, TAB_A1);
            let c2 = caller(PROFILE_A, TAB_A2);
            let seed = init_pair(&dir, engine, clock.clone());
            let kept = seed
                .send(&c1, "reader", show_canary, false, Some("kept-1"))
                .expect("send kept");
            let _ = seed.read(&c2, Some(1), Some("rk-kept")).expect("read kept");
            seed.send(&c1, "reader", "expiring-for-maint", false, None)
                .expect("seed expiring");
            clock.advance_ms(14 * DAY_MS);

            let hits_c = bell_hits.clone();
            let store =
                MailboxStore::open_existing(MailboxConfig::new(dir, CHANNEL, engine), clock)
                    .expect("reopen with bell fault")
                    .with_fault_hook(Arc::new(move |pt| {
                        if pt == FaultPoint::PostCommitBeforeBell {
                            hits_c.fetch_add(1, Ordering::SeqCst);
                            Err(MailboxError::Io {
                                message: bell_reason.into(),
                            })
                        } else {
                            Ok(())
                        }
                    }));
            (store, kept)
        };

        let mut empty = Cursor::new("");

        // 1. Human CLI `list`
        let (store, _) = setup("list-human");
        let mut lh_out = Vec::new();
        let mut lh_err = Vec::new();
        let lh_run = run_mail_cli(
            &store,
            &sender_auth,
            &sargs(&["list", "--sent", "--limit", "20"]),
            &mut empty,
            false,
            None,
            &mut lh_out,
            &mut lh_err,
        );
        assert_eq!(lh_run.exit_code, 0);
        assert_eq!(lh_run.outcome, MailOutcome::Done);
        let lh_combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&lh_out),
            String::from_utf8_lossy(&lh_err)
        );
        assert!(
            lh_combined.to_ascii_lowercase().contains("bell") && lh_combined.contains(bell_reason),
            "{engine:?}: human CLI list must expose bell warning, got: {lh_combined}"
        );
        assert!(
            !lh_combined.contains(show_canary),
            "{engine:?}: list must never leak body"
        );

        // 2. JSON CLI `list`
        let (store, _) = setup("list-json");
        let mut lj_out = Vec::new();
        let mut lj_err = Vec::new();
        let lj_run = run_mail_cli(
            &store,
            &sender_auth,
            &sargs(&["list", "--sent", "--limit", "20", "--json"]),
            &mut empty,
            false,
            None,
            &mut lj_out,
            &mut lj_err,
        );
        assert_eq!(lj_run.exit_code, 0);
        let lj_val: Value = serde_json::from_slice(&lj_out).expect("json list");
        let lj_warn = lj_val["bell_warning"]
            .as_str()
            .or_else(|| {
                lj_run
                    .audit
                    .as_ref()
                    .and_then(|a| a.bell_warning.as_deref())
            })
            .unwrap_or("");
        assert!(
            lj_warn.contains(bell_reason),
            "{engine:?}: JSON CLI list must expose bell warning, got json={lj_val} audit={:?}",
            lj_run.audit
        );

        // 3. MCP `list`
        let (store, _) = setup("list-mcp");
        let lm_res = run_mail_mcp_call(
            &store,
            &sender_auth,
            "rusterm_mail_list",
            &obj(json!({"sent": true, "limit": 20})),
            None,
        );
        assert!(!lm_res.is_error);
        assert_eq!(lm_res.outcome, MailOutcome::Done);
        let lm_warn = lm_res.content_json["bell_warning"]
            .as_str()
            .or(lm_res.audit.bell_warning.as_deref())
            .unwrap_or("");
        assert!(
            lm_warn.contains(bell_reason),
            "{engine:?}: MCP list must expose bell warning, got content={} audit={:?}",
            lm_res.content_json,
            lm_res.audit
        );

        // 4. Human CLI `show`
        let (store, kept) = setup("show-human");
        let mut sh_out = Vec::new();
        let mut sh_err = Vec::new();
        let sh_run = run_mail_cli(
            &store,
            &sender_auth,
            &sargs(&["show", &kept.message_id]),
            &mut empty,
            false,
            None,
            &mut sh_out,
            &mut sh_err,
        );
        assert_eq!(sh_run.exit_code, 0);
        assert_eq!(sh_run.outcome, MailOutcome::Done);
        let sh_err_str = String::from_utf8_lossy(&sh_err);
        let sh_combined = format!("{}\n{sh_err_str}", String::from_utf8_lossy(&sh_out));
        assert!(
            sh_combined.to_ascii_lowercase().contains("bell") && sh_combined.contains(bell_reason),
            "{engine:?}: human CLI show must expose bell warning, got: {sh_combined}"
        );
        assert!(
            !sh_err_str.contains(show_canary),
            "{engine:?}: show stderr must never leak body"
        );

        // 5. JSON CLI `show`
        let (store, kept) = setup("show-json");
        let mut sj_out = Vec::new();
        let mut sj_err = Vec::new();
        let sj_run = run_mail_cli(
            &store,
            &sender_auth,
            &sargs(&["show", &kept.message_id, "--json"]),
            &mut empty,
            false,
            None,
            &mut sj_out,
            &mut sj_err,
        );
        assert_eq!(sj_run.exit_code, 0);
        let sj_val: Value = serde_json::from_slice(&sj_out).expect("json show");
        let sj_warn = sj_val["bell_warning"]
            .as_str()
            .or_else(|| {
                sj_run
                    .audit
                    .as_ref()
                    .and_then(|a| a.bell_warning.as_deref())
            })
            .unwrap_or("");
        assert!(
            sj_warn.contains(bell_reason),
            "{engine:?}: JSON CLI show must expose bell warning, got json={sj_val} audit={:?}",
            sj_run.audit
        );
        assert!(
            !String::from_utf8_lossy(&sj_err).contains(show_canary),
            "{engine:?}: JSON show stderr must never leak body"
        );

        // 6. MCP `show`
        let (store, kept) = setup("show-mcp");
        let sm_res = run_mail_mcp_call(
            &store,
            &sender_auth,
            "rusterm_mail_show",
            &obj(json!({"message_id": kept.message_id})),
            None,
        );
        assert!(!sm_res.is_error);
        assert_eq!(sm_res.outcome, MailOutcome::Done);
        let sm_warn = sm_res.content_json["bell_warning"]
            .as_str()
            .or(sm_res.audit.bell_warning.as_deref())
            .unwrap_or("");
        assert!(
            sm_warn.contains(bell_reason),
            "{engine:?}: MCP show must expose bell warning, got content={} audit={:?}",
            sm_res.content_json,
            sm_res.audit
        );
        assert!(
            !format!("{:?}", sm_res.audit).contains(show_canary),
            "{engine:?}: MCP show audit must never leak body"
        );

        assert!(
            bell_hits.load(Ordering::SeqCst) >= 6,
            "{engine:?}: bell fault must fire across all 6 list/show maintenance calls"
        );
    }
}
