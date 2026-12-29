//! Contract RED tests for the three core mailbox gaps found in independent review (#502).
//!
//! Uses only existing public APIs, isolated temporary `0700` directories under
//! `tests/support/home.rs`, synthetic fixtures, and a deterministic `ManualClock`.
//! Runs against both `EngineKind::Rsqlite` and `EngineKind::Rusqlite`.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rusterm::local_store::{Clock, EngineKind, ManualClock};
use rusterm::mailbox::{
    execute_mail_command, ActiveTabContext, CallerAuthority, CallerIdentity, CallerKind,
    LetterState, MailCommand, MailboxConfig, MailboxError, MailboxStore,
};

const CHANNEL: &str = "mailbox-contract-red";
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
            let dir = base.join(format!("mb-ctr-{label}-{}-{n}", std::process::id()));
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

/// Authority snapshot reporting a tab as open even after the route was closed in the DB.
struct StaleOpenAuthority {
    profile_id: String,
    tab_id: String,
    name: String,
}

impl StaleOpenAuthority {
    fn new(profile_id: &str, tab_id: &str, name: &str) -> Self {
        Self {
            profile_id: profile_id.into(),
            tab_id: tab_id.into(),
            name: name.into(),
        }
    }
}

impl CallerAuthority for StaleOpenAuthority {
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

#[test]
fn closed_route_before_lock_rejects_status_withdraw_list_and_show_without_mutating() {
    let temp = TempDir::new("closed-route");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub_private(engine.as_str());
        let store = init_pair(&dir, engine, clock.clone());
        let c1 = caller(PROFILE_A, TAB_A1);

        // Send a waiting letter from A1 -> A2 while both routes are open.
        let sent = store
            .send(&c1, "reader", "keep-waiting", false, None)
            .expect("send");
        assert_eq!(sent.state, LetterState::Waiting);

        // Close sender route in DB, while authority still reports a stale `open = true`.
        store.close_route(PROFILE_A, TAB_A1).expect("close A1");
        let stale_a1 = StaleOpenAuthority::new(PROFILE_A, TAB_A1, "sender");

        for cmd in [
            MailCommand::Status {
                message_id: sent.message_id.clone(),
            },
            MailCommand::Withdraw {
                message_id: sent.message_id.clone(),
            },
            MailCommand::List {
                sent: true,
                limit: Some(10),
            },
            MailCommand::Show {
                message_id: sent.message_id.clone(),
            },
        ] {
            let op = cmd.op();
            let (res, _audit) = execute_mail_command(&store, &stale_a1, &cmd, None);
            assert!(
                matches!(res, Err(MailboxError::Forbidden { .. })),
                "{engine:?} {op:?}: stale-open caller with closed DB route must be refused with Forbidden, got {res:?}"
            );
        }

        // Confirm the letter was NOT withdrawn or mutated.
        assert_eq!(store.raw_table_count("mail_messages").expect("msgs"), 1);
        assert_eq!(store.raw_table_count("mail_bodies").expect("bodies"), 1);
    }
}

#[test]
fn expiry_cleanup_commits_even_when_caller_receives_not_found_or_conflict() {
    let temp = TempDir::new("expiry-commit");

    for engine in BOTH_ENGINES {
        // Subcase A: withdraw on an unread letter that just expired (>14d) returns Conflict,
        // yet the expired body MUST be durably deleted on disk after reopen.
        let clock_a = Arc::new(ManualClock::new(BASE_MS));
        let dir_a = temp.sub_private(&format!("{}-withdraw", engine.as_str()));
        let store_a = init_pair(&dir_a, engine, clock_a.clone());
        let c1 = caller(PROFILE_A, TAB_A1);

        let msg_a = store_a
            .send(&c1, "reader", "expiring-body-a", false, Some("ka-1"))
            .expect("send A");
        assert_eq!(store_a.raw_table_count("mail_bodies").expect("bodies"), 1);

        clock_a.set_ms(BASE_MS + 14 * DAY_MS);
        let wd_res = store_a.withdraw(&c1, &msg_a.message_id);
        assert!(
            matches!(wd_res, Err(MailboxError::Conflict { .. })),
            "{engine:?}: withdraw on expired letter must return Conflict, got {wd_res:?}"
        );

        let reopened_a = MailboxStore::open_existing(
            MailboxConfig::new(dir_a, CHANNEL, engine),
            clock_a.clone(),
        )
        .expect("reopen A");
        assert_eq!(
            reopened_a
                .raw_table_count("mail_bodies")
                .expect("bodies after reopen A"),
            0,
            "{engine:?}: expired letter body must be purged durably even though withdraw returned Conflict"
        );

        // Subcase B: status on a letter past 14d unread + 30d metadata (44d) returns NotFound,
        // yet expired body, message metadata, and send key MUST be durably deleted on disk.
        let clock_b = Arc::new(ManualClock::new(BASE_MS));
        let dir_b = temp.sub_private(&format!("{}-status", engine.as_str()));
        let store_b = init_pair(&dir_b, engine, clock_b.clone());

        let msg_b = store_b
            .send(&c1, "reader", "expiring-body-b", false, Some("kb-1"))
            .expect("send B");
        clock_b.set_ms(BASE_MS + 14 * DAY_MS);
        let _ = store_b.status(&c1, &msg_b.message_id);

        clock_b.set_ms(BASE_MS + 44 * DAY_MS);
        let st_res = store_b.status(&c1, &msg_b.message_id);
        assert!(
            matches!(st_res, Err(MailboxError::NotFound { .. })),
            "{engine:?}: status past metadata retention must return NotFound, got {st_res:?}"
        );

        let reopened_b = MailboxStore::open_existing(
            MailboxConfig::new(dir_b, CHANNEL, engine),
            clock_b.clone(),
        )
        .expect("reopen B");
        assert_eq!(
            reopened_b
                .raw_table_count("mail_bodies")
                .expect("bodies after reopen B"),
            0,
            "{engine:?}: expired body must stay deleted after NotFound"
        );
        assert_eq!(
            reopened_b
                .raw_table_count("mail_messages")
                .expect("messages after reopen B"),
            0,
            "{engine:?}: expired metadata row must be deleted durably even though status returned NotFound"
        );
        assert_eq!(
            reopened_b
                .raw_table_count("mail_send_keys")
                .expect("send keys after reopen B"),
            0,
            "{engine:?}: expired send key must be deleted durably even though status returned NotFound"
        );
    }
}

#[test]
fn same_read_key_next_day_with_new_mail_replays_original_batch_without_claiming_new() {
    let temp = TempDir::new("read-key-next-day");

    for engine in BOTH_ENGINES {
        let clock = Arc::new(ManualClock::new(BASE_MS));
        let dir = temp.sub_private(engine.as_str());
        let store = init_pair(&dir, engine, clock.clone());
        let c1 = caller(PROFILE_A, TAB_A1);
        let c2 = caller(PROFILE_A, TAB_A2);

        // Day 0: send m1, claim with read key `rk-day`.
        let m1 = store
            .send(&c1, "reader", "day0-letter", false, None)
            .expect("send m1");
        let first = store.read(&c2, Some(1), Some("rk-day")).expect("read m1");
        assert!(!first.replayed);
        assert_eq!(first.letters.len(), 1);
        assert_eq!(first.letters[0].summary.message_id, m1.message_id);

        // Next day (24h later): send a new unread letter m2, then replay the SAME read key.
        clock.set_ms(BASE_MS + DAY_MS);
        let m2 = store
            .send(&c1, "reader", "day1-letter", false, None)
            .expect("send m2");

        let replay = store
            .read(&c2, Some(1), Some("rk-day"))
            .expect("replay rk-day next day");
        assert!(
            replay.replayed,
            "{engine:?}: same read key next day must replay original batch, not claim new mail"
        );
        assert_eq!(replay.letters.len(), 1);
        assert_eq!(
            replay.letters[0].summary.message_id, m1.message_id,
            "{engine:?}: replayed read key must return original m1, not m2"
        );
        assert_eq!(
            replay.letters[0].body_utf8.as_deref(),
            Some("day0-letter"),
            "{engine:?}: original m1 body is still within 7-day read retention"
        );
        assert_eq!(
            store
                .status(&c1, &m2.message_id)
                .expect("m2 status")
                .summary
                .state,
            LetterState::Waiting,
            "{engine:?}: new letter m2 must remain waiting and not be silently claimed by replayed key"
        );
    }
}
