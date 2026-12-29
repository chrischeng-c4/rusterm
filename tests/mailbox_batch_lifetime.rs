//! Read-batch replay lifetime RED tests (#502).
//!
//! Uses only existing public APIs, isolated `0700` temp directories under
//! `tests/support/home.rs`, synthetic fixtures, and a deterministic `ManualClock`.
//! Runs against both `EngineKind::Rsqlite` and `EngineKind::Rusqlite`.
//!
//! Verifies the approved retention rules from `docs/profile-mailbox.md`:
//! 1. A multi-message `read_key` batch stays replayable until its last member's
//!    metadata expires (accounting for a later active reply on a member thread).
//!    Already-removed earlier members report `BodyStatus::MetadataRemoved` in
//!    original batch order without resurrecting bodies or claiming new mail.
//! 2. An empty `read_key` batch replays as empty even after new mail arrives,
//!    and its processing-status ledger is retained only for the 30-day metadata
//!    period.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rusterm::local_store::{Clock, EngineKind, ManualClock};
use rusterm::mailbox::{
    BodyStatus, CallerIdentity, CallerKind, LetterState, MailboxConfig, MailboxError, MailboxStore,
};

const CHANNEL: &str = "mailbox-batch-lifetime-red";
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
            let dir = base.join(format!("mb-blt-{label}-{}-{n}", std::process::id()));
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
fn multi_message_batch_stays_replayable_until_last_member_metadata_expires() {
    let temp = TempDir::new("multi-member");

    for engine in BOTH_ENGINES {
        let clock = Arc::new(ManualClock::new(BASE_MS));
        let dir = temp.sub_private(engine.as_str());
        let store = init_pair(&dir, engine, clock.clone());
        let c1 = caller(PROFILE_A, TAB_A1);
        let c2 = caller(PROFILE_A, TAB_A2);

        // Day 0: send m1 and m2 in separate threads, claim both in one keyed batch.
        let m1 = store
            .send(&c1, "reader", "body-member-one", false, Some("k-m1"))
            .expect("send m1");
        let m2 = store
            .send(&c1, "reader", "body-member-two", false, Some("k-m2"))
            .expect("send m2");
        let first = store.read(&c2, Some(2), Some("rk-multi")).expect("read");
        assert!(!first.replayed);
        assert_eq!(first.letters.len(), 2);
        assert_eq!(first.letters[0].summary.message_id, m1.message_id);
        assert_eq!(first.letters[1].summary.message_id, m2.message_id);

        // Day 5: active reply on m2's thread extends m2's body retention to Day 12
        // and m2's metadata retention to Day 42. m1 expires on Day 7 / Day 37.
        clock.set_ms(BASE_MS + 5 * DAY_MS);
        let _r2 = store
            .reply(&c2, &m2.message_id, "active-reply-extends-m2", false, None)
            .expect("reply m2");

        // Trigger body purge for m1 (Day 7) and then m2 (Day 12).
        clock.set_ms(BASE_MS + 7 * DAY_MS);
        let _ = store.status(&c1, &m1.message_id);
        clock.set_ms(BASE_MS + 12 * DAY_MS);
        let _ = store.status(&c1, &m2.message_id);

        // Day 38: m1 metadata is removed (past Day 37), m2 metadata is still alive
        // (until Day 42). A brand-new unread letter m3 arrives.
        clock.set_ms(BASE_MS + 38 * DAY_MS);
        let reopened_38 = MailboxStore::open_existing(
            MailboxConfig::new(dir.clone(), CHANNEL, engine),
            clock.clone(),
        )
        .expect("reopen day 38");
        let m3 = reopened_38
            .send(&c1, "reader", "new-letter-day38", false, Some("k-m3"))
            .expect("send m3");

        assert!(
            matches!(
                reopened_38.status(&c1, &m1.message_id),
                Err(MailboxError::NotFound { .. })
            ),
            "{engine:?}: m1 metadata must already be deleted at day 38"
        );
        let m2_status = reopened_38
            .status(&c1, &m2.message_id)
            .expect("m2 metadata still alive at day 38");
        assert!(m2_status.summary.body_purged);

        // Only m3's body may exist in `mail_bodies`.
        assert_eq!(
            reopened_38.raw_table_count("mail_bodies").expect("bodies"),
            1,
            "{engine:?}: deleted m1 and m2 bodies must never be retained"
        );

        let replay = reopened_38
            .read(&c2, Some(2), Some("rk-multi"))
            .expect("replay rk-multi day 38");
        assert!(
            replay.replayed,
            "{engine:?}: batch must still replay at day 38 while member m2 metadata is alive"
        );
        assert_eq!(replay.letters.len(), 2);
        assert_eq!(replay.letters[0].summary.message_id, m1.message_id);
        assert_eq!(replay.letters[0].body_status, BodyStatus::MetadataRemoved);
        assert!(replay.letters[0].body_utf8.is_none());
        assert!(replay.letters[0].body_purged);
        assert_eq!(replay.letters[1].summary.message_id, m2.message_id);
        assert_eq!(replay.letters[1].body_status, BodyStatus::Purged);
        assert!(replay.letters[1].body_utf8.is_none());
        assert!(replay.letters[1].body_purged);

        // m3 must remain unread/waiting and not be claimed by the replayed key.
        assert_eq!(
            reopened_38
                .status(&c1, &m3.message_id)
                .expect("m3 status")
                .summary
                .state,
            LetterState::Waiting,
            "{engine:?}: new letter m3 must not be claimed by replayed read_key"
        );

        // Day 43: m2 metadata is now past Day 42; batch ledger must be deleted.
        clock.set_ms(BASE_MS + 43 * DAY_MS);
        let reopened_43 = MailboxStore::open_existing(
            MailboxConfig::new(dir, CHANNEL, engine),
            clock.clone(),
        )
        .expect("reopen day 43");
        let _ = reopened_43.list(&c2, false, Some(10)).expect("trigger maint");
        assert!(
            matches!(
                reopened_43.status(&c1, &m2.message_id),
                Err(MailboxError::NotFound { .. })
            ),
            "{engine:?}: m2 metadata must be deleted at day 43"
        );
        assert_eq!(
            reopened_43
                .raw_table_count("mail_read_batches")
                .expect("batches day 43"),
            0,
            "{engine:?}: read batch record must be removed after its last member's metadata expires"
        );
    }
}

#[test]
fn empty_read_batch_replays_same_day_without_claiming_new_and_expires_after_30_days() {
    let temp = TempDir::new("empty-batch");

    for engine in BOTH_ENGINES {
        let clock = Arc::new(ManualClock::new(BASE_MS));
        let dir = temp.sub_private(engine.as_str());
        let store = init_pair(&dir, engine, clock.clone());
        let c1 = caller(PROFILE_A, TAB_A1);
        let c2 = caller(PROFILE_A, TAB_A2);

        // Day 0: empty keyed read creates a processing-status batch row.
        let first = store
            .read(&c2, Some(5), Some("rk-empty"))
            .expect("empty read");
        assert!(!first.replayed);
        assert!(first.letters.is_empty());
        assert_eq!(store.raw_table_count("mail_read_batches").expect("b0"), 1);

        // Same day, new mail arrives; replaying rk-empty still returns empty.
        clock.set_ms(BASE_MS + 60_000);
        let m_new = store
            .send(&c1, "reader", "arrived-after-empty-read", false, None)
            .expect("send new");
        let reopened_same_day = MailboxStore::open_existing(
            MailboxConfig::new(dir.clone(), CHANNEL, engine),
            clock.clone(),
        )
        .expect("reopen same day");
        let replay = reopened_same_day
            .read(&c2, Some(5), Some("rk-empty"))
            .expect("replay empty same day");
        assert!(replay.replayed);
        assert!(replay.letters.is_empty());
        assert_eq!(
            reopened_same_day
                .status(&c1, &m_new.message_id)
                .expect("new status")
                .summary
                .state,
            LetterState::Waiting
        );

        // Day 29: still inside 30-day metadata retention for the empty batch.
        clock.set_ms(BASE_MS + 29 * DAY_MS);
        let reopened_29 = MailboxStore::open_existing(
            MailboxConfig::new(dir.clone(), CHANNEL, engine),
            clock.clone(),
        )
        .expect("reopen day 29");
        let _ = reopened_29.list(&c2, false, Some(10)).expect("list day 29");
        assert_eq!(
            reopened_29
                .raw_table_count("mail_read_batches")
                .expect("batches day 29"),
            1,
            "{engine:?}: empty batch metadata must still exist at day 29"
        );

        // Day 30: empty batch processing status expires and is deleted.
        clock.set_ms(BASE_MS + 30 * DAY_MS);
        let reopened_30 = MailboxStore::open_existing(
            MailboxConfig::new(dir, CHANNEL, engine),
            clock.clone(),
        )
        .expect("reopen day 30");
        let _ = reopened_30.list(&c2, false, Some(10)).expect("list day 30");
        assert_eq!(
            reopened_30
                .raw_table_count("mail_read_batches")
                .expect("batches day 30"),
            0,
            "{engine:?}: empty batch processing status must expire after 30 days"
        );
    }
}
