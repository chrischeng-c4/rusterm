//! Route lifecycle, monotonic revision, profile deactivation, and authorization
//! RED/control tests (#502).
//!
//! Uses only isolated `0700` temp directories under `tests/support/home.rs`,
//! synthetic fixtures, and a deterministic `ManualClock`. Runs against both
//! `EngineKind::Rsqlite` and `EngineKind::Rusqlite`.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rusterm::local_store::{Clock, EngineKind, ManualClock};
use rusterm::mailbox::{
    CallerIdentity, CallerKind, LetterState, MailboxConfig, MailboxError, MailboxStore, RouteState,
};

const CHANNEL: &str = "mailbox-routes-red";
const PROFILE_A: &str = "11111111111111111111111111111111";
const PROFILE_B: &str = "22222222222222222222222222222222";
const TAB_A1: &str = "11111111-1111-4111-8111-111111111111";
const TAB_A2: &str = "22222222-2222-4222-8222-222222222222";
const TAB_A3: &str = "33333333-3333-4333-8333-333333333333";
const TAB_B1: &str = "44444444-4444-4444-8444-444444444444";
const TAB_B2: &str = "55555555-5555-4555-8555-555555555555";
const BASE_MS: i64 = 1_767_000_000_000;
const BOTH_ENGINES: [EngineKind; 2] = [EngineKind::Rsqlite, EngineKind::Rusqlite];

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = home::home();
        for _ in 0..1000 {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("mb-rte-{label}-{}-{n}", std::process::id()));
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

fn caller(profile_id: &str, tab_id: &str) -> CallerIdentity {
    CallerIdentity {
        channel: CHANNEL.into(),
        profile_id: profile_id.into(),
        tab_id: tab_id.into(),
        kind: CallerKind::Tab,
    }
}

fn init_store(dir: &Path, engine: EngineKind, clock: Arc<dyn Clock>) -> MailboxStore {
    let store = MailboxStore::init_new(
        MailboxConfig::new(dir.to_path_buf(), CHANNEL, engine),
        clock,
    )
    .expect("init store");
    store
        .register_route(PROFILE_A, TAB_A1, "ws1", "alpha", Some(10))
        .expect("reg A1");
    store
        .register_route(PROFILE_A, TAB_A2, "ws1", "beta", Some(20))
        .expect("reg A2");
    store
        .register_route(PROFILE_A, TAB_A3, "ws1", "bystander", Some(30))
        .expect("reg A3");
    store
        .register_route(PROFILE_B, TAB_B1, "ws1", "alpha", Some(10))
        .expect("reg B1");
    store
        .register_route(PROFILE_B, TAB_B2, "ws1", "beta", Some(20))
        .expect("reg B2");
    store
}

#[test]
fn cross_profile_and_same_profile_non_participant_cannot_access_or_withdraw() {
    let temp = TempDir::new("authz");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub_private(engine.as_str());
        let store = init_store(&dir, engine, clock.clone());
        let a1 = caller(PROFILE_A, TAB_A1);
        let a2 = caller(PROFILE_A, TAB_A2);
        let a3 = caller(PROFILE_A, TAB_A3);
        let b1 = caller(PROFILE_B, TAB_B1);

        let sent = store
            .send(&a1, "beta", "private-a1-to-a2", true, Some("k-authz-1"))
            .expect("send A1->A2");

        // Registered active Profile B and same-profile bystander A3 cannot access/withdraw.
        for intruder in [&b1, &a3] {
            assert!(
                matches!(
                    store.status(intruder, &sent.message_id),
                    Err(MailboxError::Forbidden { .. })
                ),
                "{engine:?}: intruder must not inspect status"
            );
            assert!(
                matches!(
                    store.reopen(intruder, &sent.message_id),
                    Err(MailboxError::Forbidden { .. })
                ),
                "{engine:?}: intruder must not reopen/show letter"
            );
            assert!(
                matches!(
                    store.withdraw(intruder, &sent.message_id),
                    Err(MailboxError::Forbidden { .. })
                ),
                "{engine:?}: intruder must not withdraw letter"
            );
            assert!(
                matches!(
                    store.reply(intruder, &sent.message_id, "spoof-reply", false, None),
                    Err(MailboxError::Forbidden { .. })
                ),
                "{engine:?}: intruder must not reply to letter"
            );
            assert!(
                store
                    .list(intruder, false, Some(20))
                    .expect("list")
                    .is_empty(),
                "{engine:?}: intruder inbox must remain empty"
            );
            assert!(
                store
                    .list(intruder, true, Some(20))
                    .expect("list sent")
                    .is_empty(),
                "{engine:?}: intruder sent list must remain empty"
            );
        }

        // Profile B cannot address Profile A's UUID directly.
        assert!(
            matches!(
                store.send(&b1, TAB_A2, "cross-profile-uuid", false, None),
                Err(MailboxError::Forbidden { .. })
            ),
            "{engine:?}: cross-profile send by UUID must be forbidden"
        );

        // Original letter remains Waiting and readable by A2.
        let claimed = store.read(&a2, Some(1), None).expect("A2 read");
        assert_eq!(claimed.letters.len(), 1);
        assert_eq!(claimed.letters[0].summary.message_id, sent.message_id);
        assert_eq!(
            claimed.letters[0].body_utf8.as_deref(),
            Some("private-a1-to-a2")
        );
    }
}

#[test]
fn addressing_duplicate_names_rename_numeric_reuse_and_unstarted_tab_preserve_binding() {
    let temp = TempDir::new("addressing");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub_private(engine.as_str());
        let store = init_store(&dir, engine, clock.clone());
        let a1 = caller(PROFILE_A, TAB_A1);
        let a2 = caller(PROFILE_A, TAB_A2);
        let a3 = caller(PROFILE_A, TAB_A3);

        // Register duplicate name "beta" in ws2 with no numeric session id (unstarted tab).
        let unstarted_id = "66666666-6666-4666-8666-666666666666";
        store
            .register_route(PROFILE_A, unstarted_id, "ws2", "beta", None)
            .expect("reg unstarted ws2:beta");
        let u_caller = caller(PROFILE_A, unstarted_id);

        // Bare ambiguous name fails with AmbiguousTarget and stores nothing.
        assert!(
            matches!(
                store.send(&a1, "beta", "ambiguous-body", false, None),
                Err(MailboxError::AmbiguousTarget { .. })
            ),
            "{engine:?}: ambiguous bare name must fail"
        );
        assert_eq!(store.raw_table_count("mail_messages").expect("m0"), 0);

        // Qualified workspace:name delivers to the unstarted tab without starting anything.
        let to_unstarted = store
            .send(&a1, "ws2:beta", "for-unstarted-tab", false, None)
            .expect("send ws2:beta");
        assert_eq!(to_unstarted.to_tab_id, unstarted_id);
        assert_eq!(to_unstarted.state, LetterState::Waiting);

        // Rename A2 and give A3 A2's old name and reused numeric session id 20.
        let orig_to_a2 = store
            .send(&a1, TAB_A2, "bound-to-a2-uuid", true, None)
            .expect("send by UUID to A2");
        store
            .rename_route(PROFILE_A, TAB_A2, "ws3", "beta-renamed")
            .expect("rename A2");
        store
            .register_route(PROFILE_A, TAB_A3, "ws1", "beta", Some(20))
            .expect("reuse name & numeric session id on A3");

        // Reopen store: A2's original letter and reply binding must stay with A2.
        let reopened = MailboxStore::open_existing(
            MailboxConfig::new(dir.clone(), CHANNEL, engine),
            clock.clone(),
        )
        .expect("reopen");
        assert_eq!(
            reopened
                .read(&a3, Some(10), None)
                .expect("A3 read")
                .letters
                .len(),
            0,
            "{engine:?}: name/session reuse must not redirect mail to A3"
        );
        let a2_read = reopened.read(&a2, Some(10), None).expect("A2 read");
        assert_eq!(a2_read.letters.len(), 1);
        assert_eq!(a2_read.letters[0].summary.message_id, orig_to_a2.message_id);

        // Unstarted recipient can read its queued letter later.
        let u_read = reopened
            .read(&u_caller, Some(10), None)
            .expect("unstarted read");
        assert_eq!(u_read.letters.len(), 1);
        assert_eq!(
            u_read.letters[0].summary.message_id,
            to_unstarted.message_id
        );
        assert_eq!(
            u_read.letters[0].body_utf8.as_deref(),
            Some("for-unstarted-tab")
        );
    }
}

#[test]
fn stale_route_revisions_are_rejected_without_reverting_latest_binding() {
    let temp = TempDir::new("rev-guards");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub_private(engine.as_str());
        let store = MailboxStore::init_new(
            MailboxConfig::new(dir.clone(), CHANNEL, engine),
            clock.clone(),
        )
        .expect("init store");

        let reg = store
            .register_route_at_rev(PROFILE_A, TAB_A1, "ws1", "alpha", Some(10), 10)
            .expect("register at rev 10");
        assert_eq!(reg.rev, 10);
        assert_eq!(reg.state, RouteState::Open);

        // Stale/equal revisions for register, rename, close must be rejected with Conflict.
        assert!(
            matches!(
                store.register_route_at_rev(PROFILE_A, TAB_A1, "ws-old", "stale", Some(9), 8),
                Err(MailboxError::Conflict { .. })
            ),
            "{engine:?}: stale register_route_at_rev must return Conflict"
        );
        assert!(
            matches!(
                store.rename_route_at_rev(PROFILE_A, TAB_A1, "ws-old", "stale", 10),
                Err(MailboxError::Conflict { .. })
            ),
            "{engine:?}: equal-rev rename_route_at_rev must return Conflict"
        );
        assert!(
            matches!(
                store.close_route_at_rev(PROFILE_A, TAB_A1, 9),
                Err(MailboxError::Conflict { .. })
            ),
            "{engine:?}: stale close_route_at_rev must return Conflict"
        );

        // Advancing rev closes cleanly; stale reopen is rejected; newer rev reopens cleanly.
        let closed = store
            .close_route_at_rev(PROFILE_A, TAB_A1, 11)
            .expect("close at rev 11");
        assert_eq!(closed.state, RouteState::Closed);
        assert_eq!(closed.rev, 11);
        assert!(
            matches!(
                store.reopen_route_at_rev(PROFILE_A, TAB_A1, 10),
                Err(MailboxError::Conflict { .. })
            ),
            "{engine:?}: stale reopen_route_at_rev must return Conflict"
        );
        let reopened = store
            .reopen_route_at_rev(PROFILE_A, TAB_A1, 12)
            .expect("reopen at rev 12");
        assert_eq!(reopened.state, RouteState::Open);
        assert_eq!(reopened.rev, 12);
        assert_eq!(reopened.name, "alpha");
        assert_eq!(reopened.workspace, "ws1");
    }
}

#[test]
fn deactivated_profile_refuses_all_seven_operations_and_cannot_resurrect() {
    let temp = TempDir::new("deactivate");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub_private(engine.as_str());
        let store = init_store(&dir, engine, clock.clone());
        let a1 = caller(PROFILE_A, TAB_A1);
        let a2 = caller(PROFILE_A, TAB_A2);
        let b1 = caller(PROFILE_B, TAB_B1);
        let b2 = caller(PROFILE_B, TAB_B2);

        let waiting = store
            .send(&a1, "beta", "waiting-before-deactivate", false, None)
            .expect("seed waiting");
        let read_msg = store
            .send(&a1, "beta", "read-before-deactivate", true, None)
            .expect("seed read");
        let _ = store.read(&a2, Some(1), None).expect("claim one");

        store
            .deactivate_profile(PROFILE_A)
            .expect("deactivate profile A");

        // All 7 operations for Profile A must be refused with Forbidden.
        assert!(matches!(
            store.send(&a1, "beta", "blocked", false, None),
            Err(MailboxError::Forbidden { .. })
        ));
        assert!(matches!(
            store.list(&a1, true, Some(10)),
            Err(MailboxError::Forbidden { .. })
        ));
        assert!(matches!(
            store.read(&a2, Some(10), None),
            Err(MailboxError::Forbidden { .. })
        ));
        assert!(matches!(
            store.reopen(&a2, &read_msg.message_id),
            Err(MailboxError::Forbidden { .. })
        ));
        assert!(matches!(
            store.status(&a1, &waiting.message_id),
            Err(MailboxError::Forbidden { .. })
        ));
        assert!(matches!(
            store.reply(&a2, &read_msg.message_id, "blocked-reply", false, None),
            Err(MailboxError::Forbidden { .. })
        ));
        assert!(matches!(
            store.withdraw(&a1, &waiting.message_id),
            Err(MailboxError::Forbidden { .. })
        ));

        // Deactivated profile must not be resurrected by register_route.
        assert!(
            matches!(
                store.register_route(PROFILE_A, TAB_A1, "ws1", "alpha", Some(99)),
                Err(MailboxError::Forbidden { .. })
            ),
            "{engine:?}: deactivated profile must not resurrect"
        );

        // Active Profile B stays unaffected.
        let b_msg = store
            .send(&b1, "beta", "profile-b-still-works", false, None)
            .expect("Profile B send");
        let b_read = store.read(&b2, Some(1), None).expect("Profile B read");
        assert_eq!(b_read.letters.len(), 1);
        assert_eq!(b_read.letters[0].summary.message_id, b_msg.message_id);
    }
}
