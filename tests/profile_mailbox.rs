//! Compilable behavior RED tests for the single-channel, single-profile mailbox (#502).
//!
//! Uses only isolated temporary directories under `tests/support/home.rs` created
//! atomically with `fs::create_dir`, synthetic fixtures, and a deterministic `ManualClock`.
//! Runs against both `EngineKind::Rsqlite` and `EngineKind::Rusqlite`.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use rusterm::local_store::{Clock, EngineKind, FaultPoint, ManualClock};
use rusterm::mailbox::{
    execute_mail_command, run_mail_cli, ActiveTabContext, BodyStatus, CallerAuthority,
    CallerIdentity, CallerKind, LetterState, MailCommand, MailOutcome, MailOutput, MailboxConfig,
    MailboxError, MailboxStore,
};

const CHANNEL: &str = "mailbox-red-test";
const PROFILE_A: &str = "11111111111111111111111111111111";
const PROFILE_B: &str = "22222222222222222222222222222222";
const TAB_A1: &str = "11111111-1111-4111-8111-111111111111";
const TAB_A2: &str = "22222222-2222-4222-8222-222222222222";
const TAB_B1: &str = "33333333-3333-4333-8333-333333333333";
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
            let dir = base.join(format!("mb-red-{label}-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("atomic create_dir failed for {}: {err}", dir.display()),
            }
        }
        panic!("exhausted unique temp dir attempts for {label}");
    }

    fn sub(&self, name: &str) -> PathBuf {
        self.0.join(name)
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

struct SyntheticAuthority {
    result: Result<ActiveTabContext, MailboxError>,
}

impl SyntheticAuthority {
    fn active(channel: &str, profile_id: &str, tab_id: &str, name: &str, open: bool) -> Self {
        Self {
            result: Ok(ActiveTabContext {
                channel: channel.into(),
                profile_id: profile_id.into(),
                tab_id: tab_id.into(),
                workspace: "ws".into(),
                name: name.into(),
                numeric_session_id: Some(1),
                open,
                temporary_tty: false,
            }),
        }
    }

    fn temp_tty(channel: &str, profile_id: &str, tab_id: &str) -> Self {
        Self {
            result: Ok(ActiveTabContext {
                channel: channel.into(),
                profile_id: profile_id.into(),
                tab_id: tab_id.into(),
                workspace: "ws".into(),
                name: "tmp-tty".into(),
                numeric_session_id: Some(9),
                open: true,
                temporary_tty: true,
            }),
        }
    }

    fn denied(msg: &str) -> Self {
        Self {
            result: Err(MailboxError::Forbidden {
                message: msg.into(),
            }),
        }
    }
}

impl CallerAuthority for SyntheticAuthority {
    fn resolve_active_caller(&self) -> Result<ActiveTabContext, MailboxError> {
        self.result.clone()
    }
}

fn caller(channel: &str, profile_id: &str, tab_id: &str) -> CallerIdentity {
    CallerIdentity {
        channel: channel.into(),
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
    .expect("init mailbox store");
    store
        .register_route(PROFILE_A, TAB_A1, "ws", "sender", Some(1))
        .expect("register TAB_A1");
    store
        .register_route(PROFILE_A, TAB_A2, "ws", "reader", Some(2))
        .expect("register TAB_A2");
    store
}

fn sargs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

struct FailingWriter;

impl std::io::Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "simulated stdout write failure",
        ))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "simulated stdout flush failure",
        ))
    }
}

struct FailingFlushWriter;

impl std::io::Write for FailingFlushWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "simulated flush-only failure",
        ))
    }
}

#[test]
fn stable_tabs_bidirectional_send_list_read_show_reply_status_withdraw() {
    let temp = TempDir::new("lifecycle");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let store = init_pair(&dir, engine, clock.clone());
        let c1 = caller(CHANNEL, PROFILE_A, TAB_A1);
        let c2 = caller(CHANNEL, PROFILE_A, TAB_A2);

        // Send A1 -> A2.
        let s1 = store
            .send(&c1, "reader", "first-letter", true, None)
            .expect("send 1");
        assert_eq!(s1.to_tab_id, TAB_A2);
        assert_eq!(s1.state, LetterState::Waiting);

        // Rename A2; existing letter stays bound to TAB_A2.
        store
            .rename_route(PROFILE_A, TAB_A2, "ws", "reader-renamed")
            .expect("rename A2");

        // List recipient & sender.
        let inbox = store.list(&c2, false, Some(20)).expect("list inbox");
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].message_id, s1.message_id);
        let sent = store.list(&c1, true, Some(20)).expect("list sent");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].message_id, s1.message_id);

        // Read A2 -> transitions to Read, body returned.
        let batch = store.read(&c2, Some(10), None).expect("read");
        assert_eq!(batch.letters.len(), 1);
        assert_eq!(batch.letters[0].summary.message_id, s1.message_id);
        assert_eq!(batch.letters[0].summary.state, LetterState::Read);
        assert_eq!(batch.letters[0].body_utf8.as_deref(), Some("first-letter"));

        // Show (reopen) returns body without changing state.
        let reopened = store.reopen(&c2, &s1.message_id).expect("reopen");
        assert_eq!(reopened.summary.state, LetterState::Read);
        assert_eq!(reopened.body_utf8.as_deref(), Some("first-letter"));

        // Reply A2 -> A1.
        let rep = store
            .reply(&c2, &s1.message_id, "reply-body", false, None)
            .expect("reply");
        assert_eq!(rep.to_tab_id, TAB_A1);
        assert_eq!(rep.reply_to_id, s1.message_id);

        // Status distinguishes Read vs answered/reply_count.
        let st = store.status(&c1, &s1.message_id).expect("status");
        assert_eq!(st.summary.state, LetterState::Read);
        assert!(st.summary.answered);
        assert_eq!(st.summary.reply_count, 1);

        // Withdraw unread letter.
        let s2 = store
            .send(&c1, TAB_A2, "withdraw-me", false, None)
            .expect("send 2");
        let wd = store.withdraw(&c1, &s2.message_id).expect("withdraw");
        assert_eq!(wd.state, LetterState::Withdrawn);
        let wd_st = store.status(&c1, &s2.message_id).expect("withdraw status");
        assert_eq!(wd_st.summary.state, LetterState::Withdrawn);
        assert!(wd_st.summary.body_purged);
    }
}

#[test]
fn idempotent_send_reply_read_retries_deduplicate() {
    let temp = TempDir::new("idempotency");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let store = init_pair(&dir, engine, clock.clone());
        let c1 = caller(CHANNEL, PROFILE_A, TAB_A1);
        let c2 = caller(CHANNEL, PROFILE_A, TAB_A2);

        // send --key deduplicates.
        let s1 = store
            .send(&c1, "reader", "idem-msg-1", false, Some("sk-1"))
            .expect("send 1");
        let s1_dup = store
            .send(&c1, "reader", "idem-msg-1", false, Some("sk-1"))
            .expect("send 1 retry");
        assert_eq!(s1_dup.message_id, s1.message_id);
        assert!(s1_dup.deduplicated);

        // Second waiting message so read --key replay must NOT claim it.
        let s2 = store
            .send(&c1, "reader", "idem-msg-2", false, None)
            .expect("send 2");

        let r1 = store.read(&c2, Some(1), Some("rk-1")).expect("read 1");
        assert!(!r1.replayed);
        assert_eq!(r1.letters.len(), 1);
        assert_eq!(r1.letters[0].summary.message_id, s1.message_id);

        let r1_replay = store.read(&c2, Some(1), Some("rk-1")).expect("read replay");
        assert!(r1_replay.replayed);
        assert_eq!(r1_replay.letters.len(), 1);
        assert_eq!(r1_replay.letters[0].summary.message_id, s1.message_id);
        assert_eq!(
            store
                .status(&c1, &s2.message_id)
                .expect("s2 status")
                .summary
                .state,
            LetterState::Waiting
        );

        // reply --key deduplicates.
        let p1 = store
            .reply(&c2, &s1.message_id, "idem-reply", false, Some("pk-1"))
            .expect("reply 1");
        let p1_dup = store
            .reply(&c2, &s1.message_id, "idem-reply", false, Some("pk-1"))
            .expect("reply 1 retry");
        assert_eq!(p1_dup.message_id, p1.message_id);
        assert!(p1_dup.deduplicated);
    }
}

#[test]
fn retention_14d_unread_7d_read_or_active_reply_and_30d_metadata() {
    let temp = TempDir::new("retention");

    for engine in BOTH_ENGINES {
        let manual = Arc::new(ManualClock::new(BASE_MS));
        let clock: Arc<dyn Clock> = manual.clone();
        let dir = temp.sub(engine.as_str());
        let store = init_pair(&dir, engine, clock);
        let c1 = caller(CHANNEL, PROFILE_A, TAB_A1);
        let c2 = caller(CHANNEL, PROFILE_A, TAB_A2);

        let unread = store
            .send(&c1, "reader", "unread-body", false, None)
            .expect("send unread");
        let read_target = store
            .send(&c1, "reader", "read-body", true, None)
            .expect("send read target");

        // Read both initial messages at day 0.
        let batch = store.read(&c2, Some(10), None).expect("read");
        assert_eq!(batch.letters.len(), 2);
        let _ = unread;

        // Fresh unread message to verify 14-day unread expiry.
        let unread_exp = store
            .send(&c1, "reader", "will-expire", false, None)
            .expect("send expiring unread");

        // Reopen at day 3 must NOT extend read_target retention.
        manual.set_ms(BASE_MS + 3 * DAY_MS);
        let reopen_d3 = store
            .reopen(&c2, &read_target.message_id)
            .expect("reopen d3");
        assert_eq!(reopen_d3.body_utf8.as_deref(), Some("read-body"));

        // Active reply at day 5 extends read_target body retention to day 12 (5 + 7).
        manual.set_ms(BASE_MS + 5 * DAY_MS);
        let _active_reply = store
            .reply(&c2, &read_target.message_id, "active-reply", false, None)
            .expect("active reply");

        // At day 11: read_target body still available; unread_exp still waiting.
        manual.set_ms(BASE_MS + 11 * DAY_MS);
        assert_eq!(
            store
                .reopen(&c2, &read_target.message_id)
                .expect("d11 reopen")
                .body_status,
            BodyStatus::Available
        );
        assert_eq!(
            store
                .status(&c1, &unread_exp.message_id)
                .expect("d11 unread")
                .summary
                .state,
            LetterState::Waiting
        );

        // At day 12: read_target body purged (5 + 7 = 12).
        manual.set_ms(BASE_MS + 12 * DAY_MS);
        let st_d12 = store
            .status(&c1, &read_target.message_id)
            .expect("d12 status");
        assert!(st_d12.summary.body_purged);

        // At day 19 (5 + 14): unread_exp expires and body purged.
        manual.set_ms(BASE_MS + 19 * DAY_MS);
        let exp_st = store
            .status(&c1, &unread_exp.message_id)
            .expect("d19 unread");
        assert_eq!(exp_st.summary.state, LetterState::Expired);
        assert!(exp_st.summary.body_purged);

        // 30 days after unread_exp purge (19 + 30 = 49): metadata removed.
        manual.set_ms(BASE_MS + 49 * DAY_MS);
        assert!(matches!(
            store.status(&c1, &unread_exp.message_id),
            Err(MailboxError::NotFound { .. })
        ));
    }
}

#[test]
fn cross_identity_and_unauthorized_callers_refused() {
    let temp = TempDir::new("auth-refuse");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub(engine.as_str());
        let store = init_pair(&dir, engine, clock.clone());
        let cmd = MailCommand::Send {
            to: "reader".into(),
            body_utf8: "blocked".into(),
            wants_answer: false,
            key: None,
        };

        let bad_callers = [
            SyntheticAuthority::active(CHANNEL, PROFILE_B, TAB_B1, "other-profile", true),
            SyntheticAuthority::active("other-channel", PROFILE_A, TAB_A1, "other-chan", true),
            SyntheticAuthority::active(CHANNEL, PROFILE_A, TAB_A1, "closed", false),
            SyntheticAuthority::temp_tty(CHANNEL, PROFILE_A, TAB_A1),
            SyntheticAuthority::denied("unknown caller"),
        ];
        for auth in &bad_callers {
            let (res, audit) = execute_mail_command(&store, auth, &cmd, None);
            assert!(
                matches!(res, Err(MailboxError::Forbidden { .. })),
                "{engine:?}: expected Forbidden, got {res:?}"
            );
            assert!(!audit.ok);
            assert_eq!(audit.outcome, MailOutcome::NotDone);
        }
        assert_eq!(store.raw_table_count("mail_messages").expect("count"), 0);
    }
}

#[test]
fn output_failure_after_committed_send_or_read_preserves_non_zero_no_retry_and_no_leak() {
    let temp = TempDir::new("stdout-fail");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));
    let canary = "SECRET_MAIL_STDOUT_CANARY_4242";

    for engine in BOTH_ENGINES {
        for (label, writer_kind) in [("write", 0), ("flush", 1)] {
            let dir = temp.sub(&format!("{}-{label}", engine.as_str()));
            let store = init_pair(&dir, engine, clock.clone());
            let sender_auth =
                SyntheticAuthority::active(CHANNEL, PROFILE_A, TAB_A1, "sender", true);
            let reader_auth =
                SyntheticAuthority::active(CHANNEL, PROFILE_A, TAB_A2, "reader", true);
            let send_key = format!("sk-so-{label}");
            let read_key = format!("rk-so-{label}");

            let mut err_buf = Vec::new();
            let mut body = Cursor::new(canary);
            let s_run = if writer_kind == 0 {
                let mut w = FailingWriter;
                run_mail_cli(
                    &store,
                    &sender_auth,
                    &sargs(&["send", "reader", "--key", &send_key, "--json"]),
                    &mut body,
                    false,
                    None,
                    &mut w,
                    &mut err_buf,
                )
            } else {
                let mut w = FailingFlushWriter;
                run_mail_cli(
                    &store,
                    &sender_auth,
                    &sargs(&["send", "reader", "--key", &send_key, "--json"]),
                    &mut body,
                    false,
                    None,
                    &mut w,
                    &mut err_buf,
                )
            };

            assert_eq!(s_run.exit_code, 1, "{engine:?}/{label}: must exit 1");
            assert_eq!(
                s_run.outcome,
                MailOutcome::Done,
                "{engine:?}/{label}: committed send stdout failure must preserve Done, not NotDone/Unknown"
            );
            let s_audit = s_run.audit.as_ref().expect("send audit");
            assert!(
                !s_audit.ok,
                "{engine:?}/{label}: send audit.ok must be false"
            );
            assert!(
                s_audit.error_code.is_some(),
                "{engine:?}/{label}: send audit.error_code must be set"
            );
            let s_stderr = String::from_utf8_lossy(&err_buf);
            assert!(
                s_stderr.to_ascii_lowercase().contains("committed") || s_stderr.contains("已提交"),
                "{engine:?}/{label}: send stderr must explicitly indicate committed state, got: {s_stderr}"
            );
            assert!(!s_stderr.contains(canary));

            // Reopen confirms 1 committed row; same-key retry deduplicates.
            let reopened = MailboxStore::open_existing(
                MailboxConfig::new(dir.clone(), CHANNEL, engine),
                clock.clone(),
            )
            .expect("reopen after stdout fail");
            assert_eq!(reopened.raw_table_count("mail_messages").expect("count"), 1);
            let (retry_res, _) = execute_mail_command(
                &reopened,
                &sender_auth,
                &MailCommand::Send {
                    to: "reader".into(),
                    body_utf8: canary.into(),
                    wants_answer: false,
                    key: Some(send_key),
                },
                None,
            );
            assert!(matches!(
                retry_res,
                Ok(MailOutput::Send(r)) if r.deduplicated
            ));

            // Read stdout failure also preserves non-zero and non-NotDone.
            let mut empty = Cursor::new("");
            let mut r_err = Vec::new();
            let r_run = if writer_kind == 0 {
                let mut w = FailingWriter;
                run_mail_cli(
                    &reopened,
                    &reader_auth,
                    &sargs(&["read", "--limit", "1", "--key", &read_key, "--json"]),
                    &mut empty,
                    false,
                    None,
                    &mut w,
                    &mut r_err,
                )
            } else {
                let mut w = FailingFlushWriter;
                run_mail_cli(
                    &reopened,
                    &reader_auth,
                    &sargs(&["read", "--limit", "1", "--key", &read_key, "--json"]),
                    &mut empty,
                    false,
                    None,
                    &mut w,
                    &mut r_err,
                )
            };
            assert_eq!(
                r_run.exit_code, 1,
                "{engine:?}/{label}: read stdout fail must exit 1"
            );
            assert_eq!(
                r_run.outcome,
                MailOutcome::Done,
                "{engine:?}/{label}: committed read stdout failure must preserve Done"
            );
            let r_audit = r_run.audit.as_ref().expect("read audit");
            assert!(
                !r_audit.ok,
                "{engine:?}/{label}: read audit.ok must be false"
            );
            assert!(
                r_audit.error_code.is_some(),
                "{engine:?}/{label}: read audit.error_code must be set"
            );
            let r_stderr = String::from_utf8_lossy(&r_err);
            assert!(
                r_stderr.to_ascii_lowercase().contains("committed") || r_stderr.contains("已提交"),
                "{engine:?}/{label}: read stderr must explicitly indicate committed state, got: {r_stderr}"
            );
            assert!(!r_stderr.contains(canary));

            // Reopen and replay with the same read key returns original batch order.
            let reopened_r = MailboxStore::open_existing(
                MailboxConfig::new(dir.clone(), CHANNEL, engine),
                clock.clone(),
            )
            .expect("reopen after read stdout fail");
            let (replay_res, _) = execute_mail_command(
                &reopened_r,
                &reader_auth,
                &MailCommand::Read {
                    limit: Some(1),
                    key: Some(read_key),
                },
                None,
            );
            assert!(matches!(
                replay_res,
                Ok(MailOutput::Read(batch))
                    if batch.replayed
                        && batch.letters.len() == 1
                        && batch.letters[0].body_utf8.as_deref() == Some(canary)
            ));
        }
    }
}

#[test]
fn post_commit_error_preserves_committed_and_unknown_reconciles() {
    let temp = TempDir::new("post-commit-unknown");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        // 1. PostCommitPermissionCheck after commit: must preserve committed state + cause.
        let dir1 = temp.sub(&format!("{}-perm", engine.as_str()));
        let store1 = init_pair(&dir1, engine, clock.clone()).with_fault_hook(Arc::new(|pt| {
            if pt == FaultPoint::PostCommitPermissionCheck {
                Err(MailboxError::Forbidden {
                    message: "post-commit chmod failed".into(),
                })
            } else {
                Ok(())
            }
        }));
        let sender_auth = SyntheticAuthority::active(CHANNEL, PROFILE_A, TAB_A1, "sender", true);
        let (pc_res, pc_audit) = execute_mail_command(
            &store1,
            &sender_auth,
            &MailCommand::Send {
                to: "reader".into(),
                body_utf8: "pc-body".into(),
                wants_answer: false,
                key: Some("pc-key".into()),
            },
            None,
        );
        assert!(
            matches!(pc_res, Err(MailboxError::PostCommit { .. })),
            "{engine:?}: expected PostCommit preserving cause, got {pc_res:?}"
        );
        assert_ne!(pc_audit.outcome, MailOutcome::NotDone);

        let reopened1 =
            MailboxStore::open_existing(MailboxConfig::new(dir1, CHANNEL, engine), clock.clone())
                .expect("reopen 1");
        assert_eq!(
            reopened1.raw_table_count("mail_messages").expect("count"),
            1
        );

        // 2. Uncertain commit + reconcile failure -> Unknown (exit 3), retry yields 1 row.
        let dir2 = temp.sub(&format!("{}-unk", engine.as_str()));
        let fired = Arc::new(AtomicBool::new(false));
        let fired_c = fired.clone();
        let store2 = init_pair(&dir2, engine, clock.clone()).with_fault_hook(Arc::new(move |pt| {
            if pt == FaultPoint::AfterCommitBeforeReplyUnknownOutcome
                && !fired_c.swap(true, Ordering::SeqCst)
            {
                Err(MailboxError::Io {
                    message: "reply lost".into(),
                })
            } else if pt == FaultPoint::DuringReconcileReopen {
                Err(MailboxError::Io {
                    message: "reconcile reopen failed".into(),
                })
            } else {
                Ok(())
            }
        }));
        let (unk_res, unk_audit) = execute_mail_command(
            &store2,
            &sender_auth,
            &MailCommand::Send {
                to: "reader".into(),
                body_utf8: "unk-body".into(),
                wants_answer: false,
                key: Some("unk-key".into()),
            },
            None,
        );
        assert!(
            matches!(unk_res, Err(MailboxError::OutcomeUnknown { .. })),
            "{engine:?}: expected OutcomeUnknown, got {unk_res:?}"
        );
        assert_eq!(unk_audit.outcome, MailOutcome::Unknown);
        assert_eq!(unk_audit.outcome.exit_code(), 3);

        let reopened2 =
            MailboxStore::open_existing(MailboxConfig::new(dir2, CHANNEL, engine), clock.clone())
                .expect("reopen 2");
        let (retry_res, _) = execute_mail_command(
            &reopened2,
            &sender_auth,
            &MailCommand::Send {
                to: "reader".into(),
                body_utf8: "unk-body".into(),
                wants_answer: false,
                key: Some("unk-key".into()),
            },
            None,
        );
        assert!(matches!(
            retry_res,
            Ok(MailOutput::Send(r)) if r.deduplicated
        ));
        assert_eq!(
            reopened2.raw_table_count("mail_messages").expect("count"),
            1
        );
    }
}
