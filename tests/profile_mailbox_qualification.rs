//! Minimal dual-engine storage qualification for #502/#506.
//!
//! Exercises two separate private 0700 temporary databases per test:
//! - `EngineKind::Rsqlite` (`rsqlite-db @ d266e5d2`)
//! - `EngineKind::Rusqlite` (`rusqlite 0.40.2` reference store)
//!
//! Never dual-writes one database file, never touches real user/Hive data,
//! and uses `ManualClock` instead of wall-clock waits for retention checks.

#[path = "support/home.rs"]
mod home;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::local_store::open_engine;
use rusterm::mailbox::foundation::{DB_FILE, FORMAT_FILE};
use rusterm::mailbox::{
    integrity_check_copy, CallerIdentity, CallerKind, Clock, EngineKind, FaultPoint, LetterState,
    MailboxConfig, MailboxStore, ManualClock, SqlValue, SystemClock,
};

const CHANNEL: &str = "qual-506-channel";
const PROFILE_A: &str = "11111111111111111111111111111111";
const TAB_A1: &str = "11111111-1111-4111-8111-111111111111";
const TAB_A2: &str = "22222222-2222-4222-8222-222222222222";
const BASE_TIME_MS: i64 = 1_767_000_000_000;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const BOTH_ENGINES: [EngineKind; 2] = [EngineKind::Rsqlite, EngineKind::Rusqlite];

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = home::home().join(format!("mb506-qual-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod 0700 temp dir");
        Self { path }
    }

    fn sub_private(&self, name: &str) -> PathBuf {
        let dir = self.path.join(name);
        fs::create_dir_all(&dir).expect("create sub dir");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700 sub dir");
        dir
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn caller(tab_id: &str) -> CallerIdentity {
    CallerIdentity {
        channel: CHANNEL.to_owned(),
        profile_id: PROFILE_A.to_owned(),
        tab_id: tab_id.to_owned(),
        kind: CallerKind::Tab,
    }
}

fn make_config(dir: &Path, engine: EngineKind) -> MailboxConfig {
    let mut cfg = MailboxConfig::new(dir.to_owned(), CHANNEL, engine);
    if engine == EngineKind::Rusqlite {
        cfg.rusqlite_secure_delete = true;
    }
    cfg
}

fn init_pair(dir: &Path, engine: EngineKind, clock: Arc<dyn Clock>) -> MailboxStore {
    let store = MailboxStore::init_new(make_config(dir, engine), clock).expect("init_new");
    store
        .register_route(PROFILE_A, TAB_A1, "ws", "sender", Some(1))
        .expect("register TAB_A1");
    store
        .register_route(PROFILE_A, TAB_A2, "ws", "reader", Some(2))
        .expect("register TAB_A2");
    store
}

fn assert_integrity_ok(dir: &Path, temp: &TempDir, label: &str) {
    let src = dir.join(DB_FILE);
    let copy = temp.path.join(format!("integrity-{label}.sqlite3"));
    let check = integrity_check_copy(&src, &copy).expect("integrity_check_copy");
    assert_eq!(check, "ok", "integrity check failed for {label}: {check}");
}

fn assert_engine_pragmas(dir: &Path, engine: EngineKind, stage: &str) {
    let mut db = open_engine(engine, &dir.join(DB_FILE), engine == EngineKind::Rusqlite)
        .expect("open_engine for pragma check");
    let jm = db.query("PRAGMA journal_mode", &[]).expect("journal_mode");
    assert_eq!(
        jm[0][0].as_text().map(str::to_ascii_lowercase),
        Some("delete".to_owned()),
        "{engine:?} ({stage}): expected journal_mode=delete"
    );
    let sd = db
        .query("PRAGMA secure_delete", &[])
        .expect("secure_delete");
    assert_eq!(
        sd[0][0].as_i64(),
        Some(1),
        "{engine:?} ({stage}): expected secure_delete=1"
    );
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Scans only the actual SQLite main file (and any rollback sidefile) inside `dir`.
fn scan_db_files(dir: &Path, canary: &[u8]) -> Vec<String> {
    let mut hits = Vec::new();
    for name in [
        DB_FILE,
        &format!("{DB_FILE}-journal"),
        &format!("{DB_FILE}-wal"),
        &format!("{DB_FILE}-shm"),
    ] {
        let path = dir.join(name);
        if path.is_file() {
            let bytes = fs::read(&path).expect("read db file for canary scan");
            if contains_bytes(&bytes, canary) {
                hits.push(name.to_owned());
            }
        }
    }
    hits.sort();
    hits
}

fn parse_engine(raw: &str) -> EngineKind {
    match raw {
        "rsqlite" => EngineKind::Rsqlite,
        "rusqlite" => EngineKind::Rusqlite,
        other => panic!("unknown engine {other}"),
    }
}

#[test]
fn secure_delete_short_overflow_update_withdraw_reopen_rollback_both_engines() {
    let temp = TempDir::new("sec-del");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_TIME_MS));

    let short_canary = "QUAL_SHORT_DEL_7101";
    let long_marker = "QUAL_OVERFLOW_DEL_7102_";
    let long_body = long_marker.repeat(760); // ~17.5 KiB overflow pages.
    let upd_old = "QUAL_UPDATE_OLD_7103_";
    let upd_old_body = upd_old.repeat(400);
    let upd_new = "QUAL_UPDATE_NEW_7104_";
    let upd_new_body = upd_new.repeat(400);
    let reopen_short = "QUAL_REOPEN_SHORT_7105";
    let reopen_long_marker = "QUAL_REOPEN_LONG_7106_";
    let reopen_long = reopen_long_marker.repeat(760);
    let rb_short = "QUAL_ROLLBACK_SHORT_7107";
    let rb_long_marker = "QUAL_ROLLBACK_LONG_7108_";
    let rb_long = rb_long_marker.repeat(760);

    for engine in BOTH_ENGINES {
        let dir = temp.sub_private(engine.as_str());
        let store = init_pair(&dir, engine, clock.clone());
        let sender = caller(TAB_A1);

        assert_engine_pragmas(&dir, engine, "init");

        // 1. Short body withdraw -> zero raw-byte residue without VACUUM.
        let s_short = store
            .send(&sender, "reader", short_canary, false, None)
            .expect("send short");
        assert!(
            scan_db_files(&dir, short_canary.as_bytes()).contains(&DB_FILE.to_owned()),
            "{engine:?}: short canary must exist in DB before withdraw"
        );
        store
            .withdraw(&sender, &s_short.message_id)
            .expect("withdraw short");
        assert!(
            scan_db_files(&dir, short_canary.as_bytes()).is_empty(),
            "{engine:?}: short canary residue remained after withdraw (no VACUUM)"
        );

        // 2. Cross-page overflow body withdraw -> zero raw-byte residue without VACUUM.
        let s_long = store
            .send(&sender, "reader", &long_body, false, None)
            .expect("send overflow");
        assert!(
            scan_db_files(&dir, long_marker.as_bytes()).contains(&DB_FILE.to_owned()),
            "{engine:?}: overflow canary must exist in DB before withdraw"
        );
        store
            .withdraw(&sender, &s_long.message_id)
            .expect("withdraw overflow");
        assert!(
            scan_db_files(&dir, long_marker.as_bytes()).is_empty(),
            "{engine:?}: overflow canary residue remained after withdraw (no VACUUM)"
        );

        // 3. Update then delete -> neither old nor new body canary remains without VACUUM.
        let s_upd = store
            .send(&sender, "reader", &upd_old_body, false, None)
            .expect("send update target");
        assert!(
            scan_db_files(&dir, upd_old.as_bytes()).contains(&DB_FILE.to_owned()),
            "{engine:?}: old update canary must exist before UPDATE"
        );
        {
            let mut db = open_engine(engine, &dir.join(DB_FILE), engine == EngineKind::Rusqlite)
                .expect("open_engine for update");
            db.execute(
                "UPDATE mail_bodies SET body_utf8 = ?1 WHERE message_id = ?2",
                &[
                    SqlValue::Text(upd_new_body.clone()),
                    SqlValue::Text(s_upd.message_id.clone()),
                ],
            )
            .expect("update body_utf8");
        }
        assert!(
            scan_db_files(&dir, upd_old.as_bytes()).is_empty(),
            "{engine:?}: old canary must be cleared after UPDATE (no VACUUM)"
        );
        assert!(
            scan_db_files(&dir, upd_new.as_bytes()).contains(&DB_FILE.to_owned()),
            "{engine:?}: new canary must exist after UPDATE"
        );
        store
            .withdraw(&sender, &s_upd.message_id)
            .expect("withdraw updated message");
        assert!(
            scan_db_files(&dir, upd_new.as_bytes()).is_empty(),
            "{engine:?}: new canary must be cleared after withdraw (no VACUUM)"
        );
        drop(store);

        // 4. Reopen -> confirm pragmas again, send + withdraw short & overflow.
        let reopened =
            MailboxStore::open_existing(make_config(&dir, engine), clock.clone()).expect("reopen");
        assert_engine_pragmas(&dir, engine, "reopen");
        let rs = reopened
            .send(&sender, "reader", reopen_short, false, None)
            .expect("reopen send short");
        assert!(!scan_db_files(&dir, reopen_short.as_bytes()).is_empty());
        reopened
            .withdraw(&sender, &rs.message_id)
            .expect("reopen wd short");
        assert!(
            scan_db_files(&dir, reopen_short.as_bytes()).is_empty(),
            "{engine:?}: reopen short canary residue"
        );
        let rl = reopened
            .send(&sender, "reader", &reopen_long, false, None)
            .expect("reopen send overflow");
        assert!(!scan_db_files(&dir, reopen_long_marker.as_bytes()).is_empty());
        reopened
            .withdraw(&sender, &rl.message_id)
            .expect("reopen wd overflow");
        assert!(
            scan_db_files(&dir, reopen_long_marker.as_bytes()).is_empty(),
            "{engine:?}: reopen overflow canary residue"
        );
        drop(reopened);

        // 5. Rollback on MidTransactionBeforeCommit -> zero raw-byte residue for short & overflow.
        let rb_store = MailboxStore::open_existing(make_config(&dir, engine), clock.clone())
            .expect("open for rollback")
            .with_fault_hook(Arc::new(|pt| {
                if pt == FaultPoint::MidTransactionBeforeCommit {
                    Err(rusterm::mailbox::MailboxError::Io {
                        message: "injected rollback".into(),
                    })
                } else {
                    Ok(())
                }
            }));
        assert!(rb_store
            .send(&sender, "reader", rb_short, false, None)
            .is_err());
        assert!(
            scan_db_files(&dir, rb_short.as_bytes()).is_empty(),
            "{engine:?}: rollback short canary residue"
        );
        assert!(rb_store
            .send(&sender, "reader", &rb_long, false, None)
            .is_err());
        assert!(
            scan_db_files(&dir, rb_long_marker.as_bytes()).is_empty(),
            "{engine:?}: rollback overflow canary residue"
        );

        assert!(
            dir.join(FORMAT_FILE).is_file(),
            "{engine:?}: format marker must stay present"
        );
        assert_integrity_ok(&dir, &temp, &format!("secdel-{}", engine.as_str()));
    }
}

#[test]
fn retention_unread_expiry_and_read_purge_zero_raw_residue_both_engines() {
    let temp = TempDir::new("retention");

    for engine in BOTH_ENGINES {
        let clock = Arc::new(ManualClock::new(BASE_TIME_MS));
        let dir = temp.sub_private(engine.as_str());
        let store = init_pair(&dir, engine, clock.clone());
        let sender = caller(TAB_A1);
        let reader = caller(TAB_A2);

        // 1. Unread expiry (14 days) removes body with zero raw-byte residue (no VACUUM).
        let unread_canary = "QUAL_UNREAD_EXP_8201";
        let m_unread = store
            .send(&sender, "reader", unread_canary, false, Some("qual-unr-1"))
            .expect("send unread");
        assert!(
            scan_db_files(&dir, unread_canary.as_bytes()).contains(&DB_FILE.to_owned()),
            "{engine:?}: unread canary must exist before expiry"
        );
        clock.advance_ms(14 * DAY_MS + 1);
        let st = store
            .status(&sender, &m_unread.message_id)
            .expect("status after 14d");
        assert_eq!(st.summary.state, LetterState::Expired);
        assert!(st.summary.body_purged);
        assert!(
            scan_db_files(&dir, unread_canary.as_bytes()).is_empty(),
            "{engine:?}: expired unread canary residue remained (no VACUUM)"
        );

        // 2. Day-8 first read keeps body for 7 days from read; purge clears raw bytes (no VACUUM).
        let day8_canary = "QUAL_DAY8_KEEP_8202";
        let m_day8 = store
            .send(&sender, "reader", day8_canary, false, Some("qual-d8-1"))
            .expect("send day8");
        clock.advance_ms(8 * DAY_MS);
        let claimed = store
            .read(&reader, Some(5), Some("qual-d8-rk"))
            .expect("read day8");
        assert_eq!(claimed.letters.len(), 1);
        assert_eq!(claimed.letters[0].body_utf8.as_deref(), Some(day8_canary));
        assert!(!claimed.letters[0].body_purged);
        let first_read_ms = claimed.letters[0].summary.read_at_ms.expect("read_at_ms");

        // Replay within 24h keeps read_at_ms unchanged.
        clock.advance_ms(12 * 60 * 60 * 1000);
        let replay = store
            .read(&reader, Some(5), Some("qual-d8-rk"))
            .expect("replay day8");
        assert!(replay.replayed);
        assert_eq!(replay.letters[0].summary.read_at_ms, Some(first_read_ms));
        assert_eq!(replay.letters[0].body_utf8.as_deref(), Some(day8_canary));

        // 6d after first read: still intact.
        clock.set_ms(first_read_ms + 6 * DAY_MS);
        let day6 = store
            .reopen(&reader, &m_day8.message_id)
            .expect("reopen 6d after read");
        assert_eq!(day6.body_utf8.as_deref(), Some(day8_canary));
        assert!(!day6.body_purged);
        assert!(scan_db_files(&dir, day8_canary.as_bytes()).contains(&DB_FILE.to_owned()));

        // 7d + 1ms after first read: purged with zero raw-byte residue (no VACUUM).
        clock.set_ms(first_read_ms + 7 * DAY_MS + 1);
        let day7 = store
            .reopen(&reader, &m_day8.message_id)
            .expect("reopen 7d+1ms after read");
        assert_eq!(day7.body_utf8, None);
        assert!(day7.body_purged);
        assert!(
            scan_db_files(&dir, day8_canary.as_bytes()).is_empty(),
            "{engine:?}: purged read canary residue remained (no VACUUM)"
        );

        // 3. Case B: reply anchor at Day 5 keeps parent until Day 12;
        //    deduplicated retry of that reply at Day 10 must NOT extend parent past Day 12.
        let t0 = clock.now_ms();
        let m2_canary = "QUAL_M2_REPLY_ANCHOR_8203";
        let m2 = store
            .send(&sender, "reader", m2_canary, true, Some("qual-m2-k"))
            .expect("send m2");
        clock.set_ms(t0 + DAY_MS);
        let _ = store.read(&reader, Some(10), None).expect("read m2 day 1");
        clock.set_ms(t0 + 5 * DAY_MS);
        let r1 = store
            .reply(
                &reader,
                &m2.message_id,
                "R1_ACTIVE_8204",
                false,
                Some("qual-r1-k"),
            )
            .expect("reply r1 day 5");
        clock.set_ms(t0 + 9 * DAY_MS);
        let m2_d9 = store.reopen(&reader, &m2.message_id).expect("m2 day 9");
        assert_eq!(m2_d9.body_utf8.as_deref(), Some(m2_canary));
        assert!(scan_db_files(&dir, m2_canary.as_bytes()).contains(&DB_FILE.to_owned()));

        clock.set_ms(t0 + 10 * DAY_MS);
        let r1_dup = store
            .reply(
                &reader,
                &m2.message_id,
                "R1_ACTIVE_8204",
                false,
                Some("qual-r1-k"),
            )
            .expect("dedup r1 day 10");
        assert!(r1_dup.deduplicated);
        assert_eq!(r1_dup.message_id, r1.message_id);

        clock.set_ms(t0 + 12 * DAY_MS + 1);
        let m2_d12 = store.reopen(&reader, &m2.message_id).expect("m2 day 12");
        assert_eq!(m2_d12.body_utf8, None);
        assert!(m2_d12.body_purged);
        assert!(
            scan_db_files(&dir, m2_canary.as_bytes()).is_empty(),
            "{engine:?}: Case B parent canary residue remained past Day 12 (no VACUUM)"
        );

        // 4. Case C: withdrawn reply at Day 6 must NOT extend parent retention past Day 8.
        let t1 = clock.now_ms();
        let m3_canary = "QUAL_M3_WD_REPLY_8205";
        let m3 = store
            .send(&sender, "reader", m3_canary, true, Some("qual-m3-k"))
            .expect("send m3");
        clock.set_ms(t1 + DAY_MS);
        let _ = store.read(&reader, Some(10), None).expect("read m3 day 1");
        clock.set_ms(t1 + 6 * DAY_MS);
        let r_wd = store
            .reply(&reader, &m3.message_id, "R_WITHDRAWN_8206", false, None)
            .expect("reply wd day 6");
        store
            .withdraw(&reader, &r_wd.message_id)
            .expect("withdraw reply");
        assert!(scan_db_files(&dir, m3_canary.as_bytes()).contains(&DB_FILE.to_owned()));

        clock.set_ms(t1 + 8 * DAY_MS + 1);
        let m3_d8 = store.reopen(&reader, &m3.message_id).expect("m3 day 8");
        assert_eq!(m3_d8.body_utf8, None);
        assert!(m3_d8.body_purged);
        assert!(
            scan_db_files(&dir, m3_canary.as_bytes()).is_empty(),
            "{engine:?}: Case C parent canary residue remained past Day 8 (no VACUUM)"
        );

        assert_integrity_ok(&dir, &temp, &format!("ret-{}", engine.as_str()));
    }
}

#[test]
fn same_process_multithread_contention_and_shared_read_key_reopen_integrity() {
    let temp = TempDir::new("mt-qual");
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);

    for engine in BOTH_ENGINES {
        // 1. 6 sender threads x 5 messages + 2 competing readers -> 30 unique ordered claims.
        let dir = temp.sub_private(&format!("mt-{}", engine.as_str()));
        let store = Arc::new(
            MailboxStore::init_new(make_config(&dir, engine), clock.clone()).expect("init mt"),
        );
        store
            .register_route(PROFILE_A, TAB_A2, "ws", "collector", Some(2))
            .expect("reg collector");
        for i in 0..6 {
            let tab = format!("00000000-0000-4000-8000-{i:012}");
            store
                .register_route(PROFILE_A, &tab, "ws", &format!("t{i}"), Some(10 + i as i64))
                .expect("reg sender");
        }

        let mut senders = Vec::new();
        for i in 0..6 {
            let s = Arc::clone(&store);
            senders.push(std::thread::spawn(move || {
                let tab = format!("00000000-0000-4000-8000-{i:012}");
                let me = caller(&tab);
                for m in 0..5 {
                    s.send(
                        &me,
                        TAB_A2,
                        &format!("mt-{i}-{m}"),
                        false,
                        Some(&format!("mtk-{i}-{m}")),
                    )
                    .expect("mt send");
                }
            }));
        }
        let mut readers = Vec::new();
        for _ in 0..2 {
            let s = Arc::clone(&store);
            readers.push(std::thread::spawn(move || {
                let reader = caller(TAB_A2);
                let mut ids = Vec::new();
                let deadline = Instant::now() + Duration::from_secs(20);
                while Instant::now() < deadline {
                    let b = s.read(&reader, Some(5), None).expect("mt read");
                    let seqs: Vec<i64> = b.letters.iter().map(|l| l.summary.seq).collect();
                    for w in seqs.windows(2) {
                        assert!(w[0] < w[1], "seq order violated: {seqs:?}");
                    }
                    ids.extend(b.letters.into_iter().map(|l| l.summary.message_id));
                    let all = s.list(&reader, false, Some(100)).expect("list");
                    if all.len() == 30 && all.iter().all(|l| l.state == LetterState::Read) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                ids
            }));
        }
        for h in senders {
            h.join().expect("sender join");
        }
        let mut seen = BTreeSet::new();
        for rh in readers {
            for id in rh.join().expect("reader join") {
                assert!(seen.insert(id), "{engine:?}: duplicate claimed id");
            }
        }
        assert_eq!(seen.len(), 30);
        assert_integrity_ok(&dir, &temp, &format!("mt-{}", engine.as_str()));

        // 2. 4 threads sharing same read_key concurrently + reopen verification.
        let rk_dir = temp.sub_private(&format!("mt-rk-{}", engine.as_str()));
        let rk_store = Arc::new(init_pair(&rk_dir, engine, clock.clone()));
        let sender = caller(TAB_A1);
        for i in 0..10 {
            rk_store
                .send(&sender, "reader", &format!("rk-body-{i}"), false, None)
                .expect("seed");
        }
        let barrier = Arc::new(Barrier::new(4));
        let mut rk_threads = Vec::new();
        for _ in 0..4 {
            let s = Arc::clone(&rk_store);
            let b = Arc::clone(&barrier);
            rk_threads.push(std::thread::spawn(move || {
                let reader = caller(TAB_A2);
                b.wait();
                s.read(&reader, Some(5), Some("mt-shared-rk"))
                    .expect("shared read")
            }));
        }
        let results: Vec<_> = rk_threads
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect();
        assert_eq!(results.iter().filter(|r| !r.replayed).count(), 1);
        assert_eq!(results.iter().filter(|r| r.replayed).count(), 3);
        let first_pairs: Vec<(String, Option<String>)> = results[0]
            .letters
            .iter()
            .map(|l| (l.summary.message_id.clone(), l.body_utf8.clone()))
            .collect();
        assert_eq!(first_pairs.len(), 5);
        for r in &results[1..] {
            let pairs: Vec<(String, Option<String>)> = r
                .letters
                .iter()
                .map(|l| (l.summary.message_id.clone(), l.body_utf8.clone()))
                .collect();
            assert_eq!(pairs, first_pairs);
        }
        drop(rk_store);

        let reopened = MailboxStore::open_existing(make_config(&rk_dir, engine), clock.clone())
            .expect("reopen mt-rk");
        let replay = reopened
            .read(&caller(TAB_A2), Some(5), Some("mt-shared-rk"))
            .expect("replay after reopen");
        assert!(replay.replayed);
        let replay_pairs: Vec<(String, Option<String>)> = replay
            .letters
            .iter()
            .map(|l| (l.summary.message_id.clone(), l.body_utf8.clone()))
            .collect();
        assert_eq!(replay_pairs, first_pairs);
        let waiting = reopened
            .list(&caller(TAB_A2), false, Some(20))
            .expect("list after reopen")
            .into_iter()
            .filter(|l| l.state == LetterState::Waiting)
            .count();
        assert_eq!(waiting, 5);
        assert_integrity_ok(&rk_dir, &temp, &format!("mt-rk-{}", engine.as_str()));
    }
}

struct ChildGroup(Vec<std::process::Child>);

impl ChildGroup {
    fn push(&mut self, child: std::process::Child) {
        self.0.push(child);
    }

    fn wait_all(&mut self, deadline: Instant) -> Result<Vec<std::process::Output>, String> {
        let mut outputs = Vec::with_capacity(self.0.len());
        while !self.0.is_empty() {
            let mut child = self.0.remove(0);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Ok(None) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err("mp worker timed out".to_owned());
                    }
                    Err(err) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("try_wait failed: {err}"));
                    }
                }
            }
            let out = child
                .wait_with_output()
                .map_err(|err| format!("wait_with_output failed: {err}"))?;
            outputs.push(out);
        }
        Ok(outputs)
    }
}

impl Drop for ChildGroup {
    fn drop(&mut self) {
        for mut child in self.0.drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn multiprocess_delivery_and_shared_read_key_reopen_integrity() {
    let temp = TempDir::new("mp-qual");
    let exe = std::env::current_exe().expect("current_exe");
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);

    for engine in BOTH_ENGINES {
        let dir = temp.sub_private(engine.as_str());
        let store = init_pair(&dir, engine, clock.clone());
        let sender = caller(TAB_A1);
        for i in 0..10 {
            store
                .send(&sender, "reader", &format!("mp-body-{i}"), false, None)
                .expect("seed mp");
        }
        drop(store);

        let mut group = ChildGroup(Vec::new());
        for _ in 0..4 {
            let child = Command::new(&exe)
                .alone()
                .args([
                    "--exact",
                    "mp_worker_shared_read_key",
                    "--ignored",
                    "--nocapture",
                ])
                .env("RUSTERM_TEST_MB_DIR", &dir)
                .env("RUSTERM_TEST_MB_ENGINE", engine.as_str())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn mp shared read worker");
            group.push(child);
        }

        let deadline = Instant::now() + Duration::from_secs(20);
        let outputs = group
            .wait_all(deadline)
            .unwrap_or_else(|msg| panic!("{engine:?}: {msg}"));
        let mut parsed = Vec::with_capacity(outputs.len());
        for out in outputs {
            assert!(
                out.status.success(),
                "{engine:?}: worker failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let txt = String::from_utf8(out.stdout).expect("utf8 stdout");
            let line = txt
                .lines()
                .find_map(|l| l.strip_prefix("RK:"))
                .unwrap_or_else(|| panic!("missing RK: line in {txt}"));
            let (replayed, pairs): (bool, Vec<(String, Option<String>)>) =
                serde_json::from_str(line).expect("parse RK payload");
            parsed.push((replayed, pairs));
        }

        assert_eq!(parsed.iter().filter(|(r, _)| !*r).count(), 1);
        assert_eq!(parsed.iter().filter(|(r, _)| *r).count(), 3);
        let first_pairs = &parsed[0].1;
        assert_eq!(first_pairs.len(), 5);
        for (_, pairs) in &parsed[1..] {
            assert_eq!(pairs, first_pairs);
        }

        let reopened = MailboxStore::open_existing(make_config(&dir, engine), clock.clone())
            .expect("reopen mp");
        let replay = reopened
            .read(&caller(TAB_A2), Some(5), Some("mp-shared-rk"))
            .expect("mp replay after reopen");
        assert!(replay.replayed);
        let replay_pairs: Vec<(String, Option<String>)> = replay
            .letters
            .iter()
            .map(|l| (l.summary.message_id.clone(), l.body_utf8.clone()))
            .collect();
        assert_eq!(&replay_pairs, first_pairs);
        let waiting = reopened
            .list(&caller(TAB_A2), false, Some(20))
            .expect("mp list after reopen")
            .into_iter()
            .filter(|l| l.state == LetterState::Waiting)
            .count();
        assert_eq!(waiting, 5);
        assert_integrity_ok(&dir, &temp, &format!("mp-{}", engine.as_str()));
    }
}

#[test]
#[ignore = "spawned by multiprocess_delivery_and_shared_read_key_reopen_integrity"]
fn mp_worker_shared_read_key() {
    let dir = PathBuf::from(std::env::var_os("RUSTERM_TEST_MB_DIR").expect("dir"));
    let engine = parse_engine(&std::env::var("RUSTERM_TEST_MB_ENGINE").expect("engine"));
    let store = MailboxStore::open_existing(make_config(&dir, engine), Arc::new(SystemClock))
        .expect("open");
    let reader = caller(TAB_A2);
    let batch = store
        .read(&reader, Some(5), Some("mp-shared-rk"))
        .expect("mp shared read");
    let pairs: Vec<(String, Option<String>)> = batch
        .letters
        .iter()
        .map(|l| (l.summary.message_id.clone(), l.body_utf8.clone()))
        .collect();
    println!(
        "RK:{}",
        serde_json::to_string(&(batch.replayed, pairs)).expect("serialize RK")
    );
}

fn wait_for_file(path: &Path, deadline: Instant, label: &str) {
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn multiprocess_concurrent_writes_and_distinct_batch_read_keys() {
    const SENDERS: usize = 3;
    const MSGS_PER_SENDER: usize = 4;
    const READERS: usize = 3;
    const TOTAL_MSGS: usize = SENDERS * MSGS_PER_SENDER;

    let temp = TempDir::new("mp-storm-distinct");
    let exe = std::env::current_exe().expect("current_exe");
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);

    for engine in BOTH_ENGINES {
        let dir = temp.sub_private(engine.as_str());
        let coord = temp.sub_private(&format!("coord-{}", engine.as_str()));
        let store = MailboxStore::init_new(make_config(&dir, engine), clock.clone())
            .expect("init storm distinct store");
        store
            .register_route(PROFILE_A, TAB_A2, "ws", "reader", Some(2))
            .expect("register reader");
        for i in 0..SENDERS {
            let tab = format!("00000000-0000-4000-9000-{i:012}");
            store
                .register_route(PROFILE_A, &tab, "ws", &format!("s{i}"), Some(20 + i as i64))
                .expect("register sender");
        }
        drop(store);

        // Phase 1: 3 independent sender processes start together via file barrier.
        let send_go = coord.join("send.go");
        let send_deadline = Instant::now() + Duration::from_secs(20);
        let mut senders = ChildGroup(Vec::new());
        for i in 0..SENDERS {
            let child = Command::new(&exe)
                .alone()
                .args([
                    "--exact",
                    "mp_worker_storm_distinct_send",
                    "--ignored",
                    "--nocapture",
                ])
                .env("RUSTERM_TEST_MB_DIR", &dir)
                .env("RUSTERM_TEST_MB_COORD", &coord)
                .env("RUSTERM_TEST_MB_ENGINE", engine.as_str())
                .env("RUSTERM_TEST_MB_WORKER", i.to_string())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn storm sender");
            senders.push(child);
        }
        for i in 0..SENDERS {
            wait_for_file(
                &coord.join(format!("ready-s{i}")),
                send_deadline,
                &format!("{engine:?} sender {i} ready"),
            );
        }
        fs::write(&send_go, b"go").expect("release senders");
        let send_outputs = senders
            .wait_all(send_deadline)
            .unwrap_or_else(|msg| panic!("{engine:?} senders: {msg}"));
        let mut sent_map: BTreeMap<String, String> = BTreeMap::new();
        for out in send_outputs {
            assert!(
                out.status.success(),
                "{engine:?}: sender failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let txt = String::from_utf8(out.stdout).expect("sender stdout utf8");
            let line = txt
                .lines()
                .find_map(|l| l.strip_prefix("SENT:"))
                .unwrap_or_else(|| panic!("missing SENT: line in {txt}"));
            let items: Vec<(String, String)> =
                serde_json::from_str(line).expect("parse SENT payload");
            assert_eq!(items.len(), MSGS_PER_SENDER);
            for (id, body) in items {
                assert!(
                    sent_map.insert(id, body).is_none(),
                    "{engine:?}: duplicate sent message_id"
                );
            }
        }
        assert_eq!(sent_map.len(), TOTAL_MSGS);

        // Phase 2: 3 independent reader processes with distinct read keys start together.
        let read_go = coord.join("read.go");
        let read_deadline = Instant::now() + Duration::from_secs(20);
        let mut readers = ChildGroup(Vec::new());
        for r in 0..READERS {
            let child = Command::new(&exe)
                .alone()
                .args([
                    "--exact",
                    "mp_worker_distinct_batch_read",
                    "--ignored",
                    "--nocapture",
                ])
                .env("RUSTERM_TEST_MB_DIR", &dir)
                .env("RUSTERM_TEST_MB_COORD", &coord)
                .env("RUSTERM_TEST_MB_ENGINE", engine.as_str())
                .env("RUSTERM_TEST_MB_WORKER", r.to_string())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn batch reader");
            readers.push(child);
        }
        for r in 0..READERS {
            wait_for_file(
                &coord.join(format!("ready-r{r}")),
                read_deadline,
                &format!("{engine:?} reader {r} ready"),
            );
        }
        fs::write(&read_go, b"go").expect("release readers");
        let read_outputs = readers
            .wait_all(read_deadline)
            .unwrap_or_else(|msg| panic!("{engine:?} readers: {msg}"));

        type BatchLetters = Vec<(i64, String, Option<String>)>;
        type KeyedBatch = (String, BatchLetters);
        let mut seen_ids: BTreeSet<String> = BTreeSet::new();
        let mut batches: Vec<KeyedBatch> = Vec::new();
        for out in read_outputs {
            assert!(
                out.status.success(),
                "{engine:?}: reader failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let txt = String::from_utf8(out.stdout).expect("reader stdout utf8");
            let line = txt
                .lines()
                .find_map(|l| l.strip_prefix("BATCH:"))
                .unwrap_or_else(|| panic!("missing BATCH: line in {txt}"));
            let (read_key, pairs): KeyedBatch =
                serde_json::from_str(line).expect("parse BATCH payload");
            assert_eq!(pairs.len(), MSGS_PER_SENDER);
            assert!(
                pairs.windows(2).all(|w| w[0].0 < w[1].0),
                "{engine:?}: summary.seq must be strictly increasing within batch {read_key}: {:?}",
                pairs.iter().map(|(seq, _, _)| *seq).collect::<Vec<_>>()
            );
            for (_, id, body) in &pairs {
                assert!(
                    seen_ids.insert(id.clone()),
                    "{engine:?}: overlapping message_id {id} across distinct read keys"
                );
                assert_eq!(
                    body.as_deref(),
                    sent_map.get(id).map(String::as_str),
                    "{engine:?}: body mismatch for message_id {id}"
                );
            }
            batches.push((read_key, pairs));
        }
        assert_eq!(
            seen_ids,
            sent_map.keys().cloned().collect::<BTreeSet<_>>(),
            "{engine:?}: union of claimed batches must equal all sent IDs"
        );

        // Phase 3: Reopen and verify every distinct read key replays its exact original batch,
        // preserving summary.seq order with zero unread letters left and clean integrity check.
        let reopened = MailboxStore::open_existing(make_config(&dir, engine), clock.clone())
            .expect("reopen storm distinct store");
        for (read_key, expected_pairs) in &batches {
            let replay = reopened
                .read(&caller(TAB_A2), Some(MSGS_PER_SENDER), Some(read_key))
                .expect("replay distinct batch after reopen");
            assert!(
                replay.replayed,
                "{engine:?}: expected replay for {read_key}"
            );
            let got_pairs: BatchLetters = replay
                .letters
                .iter()
                .map(|l| {
                    (
                        l.summary.seq,
                        l.summary.message_id.clone(),
                        l.body_utf8.clone(),
                    )
                })
                .collect();
            assert_eq!(&got_pairs, expected_pairs);
        }
        let listed = reopened
            .list(&caller(TAB_A2), false, Some(TOTAL_MSGS + 5))
            .expect("list after reopen");
        assert_eq!(listed.len(), TOTAL_MSGS);
        assert_eq!(
            listed
                .iter()
                .filter(|l| l.state == LetterState::Waiting)
                .count(),
            0,
            "{engine:?}: no unread letters may remain"
        );
        assert_eq!(
            listed
                .iter()
                .filter(|l| l.state == LetterState::Read)
                .count(),
            TOTAL_MSGS
        );
        assert_integrity_ok(&dir, &temp, &format!("mp-distinct-{}", engine.as_str()));
    }
}

#[test]
#[ignore = "spawned by multiprocess_concurrent_writes_and_distinct_batch_read_keys"]
fn mp_worker_storm_distinct_send() {
    let dir = PathBuf::from(std::env::var_os("RUSTERM_TEST_MB_DIR").expect("dir"));
    let coord = PathBuf::from(std::env::var_os("RUSTERM_TEST_MB_COORD").expect("coord"));
    let engine = parse_engine(&std::env::var("RUSTERM_TEST_MB_ENGINE").expect("engine"));
    let worker: usize = std::env::var("RUSTERM_TEST_MB_WORKER")
        .expect("worker")
        .parse()
        .expect("parse worker");

    fs::write(coord.join(format!("ready-s{worker}")), b"ready").expect("mark sender ready");
    wait_for_file(
        &coord.join("send.go"),
        Instant::now() + Duration::from_secs(15),
        "send.go",
    );

    let store = MailboxStore::open_existing(make_config(&dir, engine), Arc::new(SystemClock))
        .expect("open sender store");
    let tab = format!("00000000-0000-4000-9000-{worker:012}");
    let me = caller(&tab);
    let mut sent = Vec::with_capacity(4);
    for m in 0..4 {
        let body = format!("storm-distinct-{worker}-{m}");
        let res = store
            .send(
                &me,
                TAB_A2,
                &body,
                false,
                Some(&format!("sdk-{worker}-{m}")),
            )
            .expect("storm send");
        sent.push((res.message_id, body));
    }
    println!(
        "SENT:{}",
        serde_json::to_string(&sent).expect("serialize SENT")
    );
}

#[test]
#[ignore = "spawned by multiprocess_concurrent_writes_and_distinct_batch_read_keys"]
fn mp_worker_distinct_batch_read() {
    let dir = PathBuf::from(std::env::var_os("RUSTERM_TEST_MB_DIR").expect("dir"));
    let coord = PathBuf::from(std::env::var_os("RUSTERM_TEST_MB_COORD").expect("coord"));
    let engine = parse_engine(&std::env::var("RUSTERM_TEST_MB_ENGINE").expect("engine"));
    let worker: usize = std::env::var("RUSTERM_TEST_MB_WORKER")
        .expect("worker")
        .parse()
        .expect("parse worker");

    fs::write(coord.join(format!("ready-r{worker}")), b"ready").expect("mark reader ready");
    wait_for_file(
        &coord.join("read.go"),
        Instant::now() + Duration::from_secs(15),
        "read.go",
    );

    let store = MailboxStore::open_existing(make_config(&dir, engine), Arc::new(SystemClock))
        .expect("open reader store");
    let read_key = format!("mp-batch-{worker}");
    let batch = store
        .read(&caller(TAB_A2), Some(4), Some(&read_key))
        .expect("distinct batch read");
    assert!(!batch.replayed, "first batch read must be fresh");
    let pairs: Vec<(i64, String, Option<String>)> = batch
        .letters
        .iter()
        .map(|l| {
            (
                l.summary.seq,
                l.summary.message_id.clone(),
                l.body_utf8.clone(),
            )
        })
        .collect();
    println!(
        "BATCH:{}",
        serde_json::to_string(&(read_key, pairs)).expect("serialize BATCH")
    );
}
