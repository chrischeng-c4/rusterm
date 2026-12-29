//! Independent initialization and route-binding RED tests for `#502`.
//!
//! Directly tests `MailboxStore::init_new`, `MailboxStore::open_existing`,
//! channel/profile/engine isolation, and route persistence across reopen
//! without masking failures behind a shared `init_pair` helper.

#[path = "support/home.rs"]
mod home;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rusterm::local_store::{Clock, EngineKind, ManualClock};
use rusterm::mailbox::foundation::DB_FILE;
use rusterm::mailbox::{
    CallerIdentity, CallerKind, MailboxConfig, MailboxError, MailboxStore, RouteState,
};

const CHANNEL_A: &str = "mailbox-init-chan-a";
const CHANNEL_B: &str = "mailbox-init-chan-b";
const PROFILE_A: &str = "11111111111111111111111111111111";
const PROFILE_B: &str = "22222222222222222222222222222222";
const TAB_A1: &str = "11111111-1111-4111-8111-111111111111";
const TAB_A2: &str = "22222222-2222-4222-8222-222222222222";
const TAB_B1: &str = "33333333-3333-4333-8333-333333333333";
const BASE_MS: i64 = 1_767_000_000_000;
const BOTH_ENGINES: [EngineKind; 2] = [EngineKind::Rsqlite, EngineKind::Rusqlite];

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = home::home();
        for _ in 0..1000 {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("mb-init-{label}-{}-{n}", std::process::id()));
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

fn caller(channel: &str, profile_id: &str, tab_id: &str) -> CallerIdentity {
    CallerIdentity {
        channel: channel.into(),
        profile_id: profile_id.into(),
        tab_id: tab_id.into(),
        kind: CallerKind::Tab,
    }
}

#[test]
fn init_new_and_open_existing_create_private_store_and_refuse_overwrite() {
    let temp = TempDir::new("init-open");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub_private(engine.as_str());
        let cfg = MailboxConfig::new(dir.clone(), CHANNEL_A, engine);

        let store = MailboxStore::init_new(cfg.clone(), clock.clone()).expect("init_new");
        let caps = store.probe_capabilities().expect("probe_capabilities");
        assert_eq!(caps.engine, engine);
        assert_eq!(caps.journal_mode.to_ascii_lowercase(), "delete");
        assert!(caps.supports_secure_delete);

        let db_path = dir.join(DB_FILE);
        assert!(db_path.is_file(), "{engine:?}: mail.sqlite3 must exist");
        let mode = fs::symlink_metadata(&db_path)
            .expect("db metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "{engine:?}: mail.sqlite3 must be 0600");

        // Refusing initialization over an existing mailbox store.
        let overwrite = MailboxStore::init_new(cfg.clone(), clock.clone());
        assert!(
            matches!(overwrite, Err(MailboxError::Conflict { .. })),
            "{engine:?}: init_new over existing store must return Conflict, got {}",
            if overwrite.is_ok() {
                "Ok".into()
            } else {
                format!("{:?}", overwrite.err())
            }
        );

        // Reopen succeeds with matching channel and engine.
        let reopened = MailboxStore::open_existing(cfg, clock.clone()).expect("open_existing");
        assert_eq!(
            reopened.raw_table_count("mail_messages").expect("count"),
            0,
            "{engine:?}: fresh mailbox must have 0 messages"
        );
    }
}

#[test]
fn open_existing_refuses_wrong_channel_wrong_engine_and_missing_store() {
    let temp = TempDir::new("init-refuse");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub_private(engine.as_str());
        MailboxStore::init_new(
            MailboxConfig::new(dir.clone(), CHANNEL_A, engine),
            clock.clone(),
        )
        .expect("init_new");

        let wrong_chan = MailboxStore::open_existing(
            MailboxConfig::new(dir.clone(), CHANNEL_B, engine),
            clock.clone(),
        );
        assert!(
            matches!(wrong_chan, Err(MailboxError::IncompatibleFormat { .. })),
            "{engine:?}: wrong channel must return IncompatibleFormat"
        );

        let other_engine = if engine == EngineKind::Rsqlite {
            EngineKind::Rusqlite
        } else {
            EngineKind::Rsqlite
        };
        let wrong_engine = MailboxStore::open_existing(
            MailboxConfig::new(dir, CHANNEL_A, other_engine),
            clock.clone(),
        );
        assert!(
            matches!(wrong_engine, Err(MailboxError::IncompatibleFormat { .. })),
            "{engine:?}: wrong engine must return IncompatibleFormat"
        );

        let empty_dir = temp.sub_private(&format!("empty-{}", engine.as_str()));
        let missing = MailboxStore::open_existing(
            MailboxConfig::new(empty_dir, CHANNEL_A, engine),
            clock.clone(),
        );
        assert!(
            missing.is_err(),
            "{engine:?}: open_existing on empty directory must fail"
        );
    }
}

#[test]
fn route_binding_persists_across_reopen_and_isolates_profiles() {
    let temp = TempDir::new("routes");
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(BASE_MS));

    for engine in BOTH_ENGINES {
        let dir = temp.sub_private(engine.as_str());
        let cfg = MailboxConfig::new(dir, CHANNEL_A, engine);
        let store = MailboxStore::init_new(cfg.clone(), clock.clone()).expect("init_new");

        let r1 = store
            .register_route(PROFILE_A, TAB_A1, "ws-1", "alpha", Some(1))
            .expect("register A1");
        let r2 = store
            .register_route(PROFILE_A, TAB_A2, "ws-1", "beta", Some(2))
            .expect("register A2");
        let rb = store
            .register_route(PROFILE_B, TAB_B1, "ws-2", "other", Some(3))
            .expect("register B1");
        assert_eq!(r1.state, RouteState::Open);
        assert_eq!(r2.state, RouteState::Open);
        assert_eq!(rb.state, RouteState::Open);

        // Rebinding an existing tab_id to another profile must be refused.
        let cross_bind = store.register_route(PROFILE_B, TAB_A1, "ws-2", "steal", Some(4));
        assert!(
            matches!(cross_bind, Err(MailboxError::Forbidden { .. })),
            "{engine:?}: tab_id must stay permanently bound to its first profile_id"
        );

        // Rename A2 and close B1, then reopen and verify persistence & profile isolation.
        let renamed = store
            .rename_route(PROFILE_A, TAB_A2, "ws-1", "beta-renamed")
            .expect("rename A2");
        assert!(renamed.rev > r2.rev);
        let closed = store.close_route(PROFILE_B, TAB_B1).expect("close B1");
        assert_eq!(closed.state, RouteState::Closed);

        let reopened = MailboxStore::open_existing(cfg, clock.clone()).expect("reopen");
        let addrs_a = reopened
            .addresses(&caller(CHANNEL_A, PROFILE_A, TAB_A1))
            .expect("addresses A");
        assert_eq!(
            addrs_a.len(),
            2,
            "{engine:?}: profile A sees only its 2 tabs"
        );
        assert!(addrs_a
            .iter()
            .any(|a| a.tab_id == TAB_A1 && a.name == "alpha"));
        assert!(addrs_a
            .iter()
            .any(|a| a.tab_id == TAB_A2 && a.name == "beta-renamed"));
        assert!(
            addrs_a.iter().all(|a| a.profile_id_absent_check_ok()),
            "{engine:?}: sanity check"
        );

        let addrs_b = reopened
            .addresses(&caller(CHANNEL_A, PROFILE_B, TAB_B1))
            .expect("addresses B");
        assert_eq!(
            addrs_b.len(),
            1,
            "{engine:?}: profile B sees only its 1 tab"
        );
        assert_eq!(addrs_b[0].tab_id, TAB_B1);
        assert_eq!(addrs_b[0].state, RouteState::Closed);
    }
}

trait AddressCheckExt {
    fn profile_id_absent_check_ok(&self) -> bool;
}

impl AddressCheckExt for rusterm::mailbox::AddressInfo {
    fn profile_id_absent_check_ok(&self) -> bool {
        self.tab_id != TAB_B1
    }
}
