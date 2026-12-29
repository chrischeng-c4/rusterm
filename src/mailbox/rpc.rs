//! Server-side `mail.*` control RPC dispatch backed by a single private
//! `MailboxStore` per channel/window (#502).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use serde_json::{Map, Value};

use crate::local_store::{CancelFlag, EngineKind, SystemClock};

use super::command::{
    execute_mail_command, parse_mail_mcp_call, ActiveTabContext, CallerAuthority, MailOutcome,
};
use super::foundation::ensure_private_dir;
use super::peer::reject_self_claimed_caller_fields;
use super::store::MailboxStore;
use super::types::{MailboxConfig, MailboxError};

/// Maps a `mail.*` RPC method name to its corresponding MCP tool name so both
/// CLI and MCP share the exact same strict parser and validator.
pub fn mail_rpc_to_tool_name(method: &str) -> Option<&'static str> {
    match method {
        "mail.send" => Some("rusterm_mail_send"),
        "mail.list" => Some("rusterm_mail_list"),
        "mail.read" => Some("rusterm_mail_read"),
        "mail.show" => Some("rusterm_mail_show"),
        "mail.status" => Some("rusterm_mail_status"),
        "mail.reply" => Some("rusterm_mail_reply"),
        "mail.withdraw" => Some("rusterm_mail_withdraw"),
        _ => None,
    }
}

/// Maps a `rusterm_mail_*` MCP tool name to its `mail.*` control RPC method.
pub fn mail_tool_to_rpc_method(tool_name: &str) -> Option<&'static str> {
    match tool_name {
        "rusterm_mail_send" => Some("mail.send"),
        "rusterm_mail_list" => Some("mail.list"),
        "rusterm_mail_read" => Some("mail.read"),
        "rusterm_mail_show" => Some("mail.show"),
        "rusterm_mail_status" => Some("mail.status"),
        "rusterm_mail_reply" => Some("mail.reply"),
        "rusterm_mail_withdraw" => Some("mail.withdraw"),
        _ => None,
    }
}

/// Server-owned store registry keyed by private mailbox directory path.
fn store_registry() -> &'static Mutex<HashMap<PathBuf, Arc<MailboxStore>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<MailboxStore>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Resolves or initializes the private `MailboxStore` for `dir` and `channel`.
pub fn open_or_init_store(dir: PathBuf, channel: &str) -> Result<Arc<MailboxStore>, MailboxError> {
    let mut reg = store_registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = reg.get(&dir) {
        return Ok(Arc::clone(existing));
    }
    ensure_private_dir(&dir)?;
    let config = MailboxConfig::new(dir.clone(), channel, EngineKind::Rsqlite);
    let clock = Arc::new(SystemClock);
    let marker_path = dir.join(super::foundation::FORMAT_FILE);
    let store = if marker_path.exists() {
        MailboxStore::open_existing(config, clock)?
    } else {
        MailboxStore::init_new(config, clock)?
    };
    let arc = Arc::new(store);
    reg.insert(dir, Arc::clone(&arc));
    Ok(arc)
}

/// Snapshot of a known tab synced from the window into `mail_routes`.
#[derive(Clone, Debug)]
pub struct RouteSnapshot {
    pub profile_id: String,
    pub tab_id: String,
    pub workspace: String,
    pub name: String,
    pub numeric_session_id: Option<i64>,
    pub open: bool,
}

/// Syncs the window's known tabs into `store` without starting any tab or
/// touching focus or PTY input.
pub fn sync_routes(store: &MailboxStore, routes: &[RouteSnapshot]) -> Result<(), MailboxError> {
    for r in routes {
        let info = store.register_route(
            &r.profile_id,
            &r.tab_id,
            &r.workspace,
            &r.name,
            r.numeric_session_id,
        )?;
        if !r.open && info.state == super::types::RouteState::Open {
            let _ = store.close_route(&r.profile_id, &r.tab_id)?;
        }
    }
    Ok(())
}

/// `CallerAuthority` backed by an authoritative server-side re-check closure
/// that matches `peer_cred` uniquely against live tabs at execution time.
pub struct LiveCallerAuthority<F> {
    pub resolve: F,
}

impl<F> CallerAuthority for LiveCallerAuthority<F>
where
    F: Fn() -> Result<ActiveTabContext, MailboxError>,
{
    fn resolve_active_caller(&self) -> Result<ActiveTabContext, MailboxError> {
        (self.resolve)()
    }
}

/// Executes one verified `mail.*` RPC call against `store` and returns the
/// JSON response payload or a structured error string preserving outcome semantics.
pub fn handle_mail_rpc(
    store: &MailboxStore,
    method: &str,
    params: &Value,
    authority: &dyn CallerAuthority,
    cancel: Option<&CancelFlag>,
) -> Result<Value, (String, MailOutcome)> {
    let Some(tool_name) = mail_rpc_to_tool_name(method) else {
        return Err((
            format!("unknown mail method '{method}'"),
            MailOutcome::NotDone,
        ));
    };
    if let Err(msg) = reject_self_claimed_caller_fields(params) {
        return Err((msg, MailOutcome::NotDone));
    }
    let args_map: Map<String, Value> = params.as_object().cloned().unwrap_or_default();
    let max_body = store.config().limits.max_body_bytes;
    let command = parse_mail_mcp_call(tool_name, &args_map, max_body)
        .map_err(|err| (err.to_string(), MailOutcome::NotDone))?;

    let (result, _audit) = execute_mail_command(store, authority, &command, cancel);
    match result {
        Ok(output) => serde_json::to_value(&output).map_err(|err| {
            (
                format!("committed, but output serialization error: {err}"),
                MailOutcome::Done,
            )
        }),
        Err(err) => match &err {
            MailboxError::PostCommit { .. } => Ok(serde_json::json!({
                "ok": false,
                "outcome": "done",
                "code": "post_commit_error",
                "message": err.to_string(),
            })),
            MailboxError::OutcomeUnknown { .. } => Err((err.to_string(), MailOutcome::Unknown)),
            _ => Err((err.to_string(), MailOutcome::NotDone)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use serde_json::json;

    use crate::local_store::{LockTestHook, LockTestPoint, TestHookGuard};

    const TEST_CHANNEL: &str = "tx-reverify-channel";
    const TEST_PROFILE: &str = "prof-tx-1";
    const TAB_A: &str = "tab-tx-a";
    const TAB_B: &str = "tab-tx-b";
    const WAIT_LIMIT: Duration = Duration::from_secs(5);

    struct OwnedTempDir(PathBuf);

    impl OwnedTempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let base = std::env::temp_dir();
            for _ in 0..64 {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!("rm-tx-{label}-{}-{n}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => {
                        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                            .expect("chmod 0700 temp dir");
                        return Self(path);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create temp dir {}: {e}", path.display()),
                }
            }
            panic!("failed to allocate unique temp dir for {label}");
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for OwnedTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct FileLockGuard(File);

    impl FileLockGuard {
        fn lock_exclusive(path: &std::path::Path) -> Self {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)
                .unwrap_or_else(|e| panic!("open lock file {}: {e}", path.display()));
            // SAFETY: `file.as_raw_fd()` is a valid open descriptor owned by `file`.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(
                rc,
                0,
                "failed to acquire exclusive flock on {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
            Self(file)
        }
    }

    impl Drop for FileLockGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0.as_raw_fd()` is valid until `self.0` drops after unlock.
            unsafe {
                libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }

    fn tab_a_context() -> ActiveTabContext {
        ActiveTabContext {
            channel: TEST_CHANNEL.to_owned(),
            profile_id: TEST_PROFILE.to_owned(),
            tab_id: TAB_A.to_owned(),
            workspace: "ws-tx".to_owned(),
            name: "sender".to_owned(),
            numeric_session_id: Some(10),
            open: true,
            temporary_tty: false,
        }
    }

    fn init_store_pair(temp: &OwnedTempDir) -> Arc<MailboxStore> {
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create private mailbox dir");
        let config = MailboxConfig::new(dir, TEST_CHANNEL, EngineKind::Rsqlite);
        let store = Arc::new(
            MailboxStore::init_new(config, Arc::new(SystemClock)).expect("init mailbox store"),
        );
        store
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("register tab A");
        store
            .register_route(TEST_PROFILE, TAB_B, "ws-tx", "recipient", Some(20))
            .expect("register tab B");
        store
    }

    fn list_sent_ids(store: &MailboxStore) -> Vec<String> {
        let auth = LiveCallerAuthority {
            resolve: || Ok(tab_a_context()),
        };
        let res = handle_mail_rpc(
            store,
            "mail.list",
            &json!({ "sent": true, "limit": 50 }),
            &auth,
            None,
        )
        .expect("list sent messages");
        res["letters"]
            .as_array()
            .expect("letters array")
            .iter()
            .map(|l| l["message_id"].as_str().expect("message_id").to_owned())
            .collect()
    }

    fn run_contended_send(
        store: Arc<MailboxStore>,
        params: Value,
        revoke_after_contend: bool,
    ) -> (Result<Value, (String, MailOutcome)>, bool) {
        let lock_path = store.config().dir.join("mail.lock");
        let lock_guard = FileLockGuard::lock_exclusive(&lock_path);

        let revoked = Arc::new(AtomicBool::new(false));
        let revoked_for_auth = Arc::clone(&revoked);
        let cancel = CancelFlag::new();
        let cancel_for_thread = cancel.clone();

        let (contended_tx, contended_rx) = mpsc::sync_channel::<()>(1);
        let contended_once = Arc::new(AtomicBool::new(false));
        let (after_tx, after_rx) = mpsc::sync_channel::<()>(1);
        let after_once = Arc::new(AtomicBool::new(false));

        let hook: Arc<LockTestHook> = Arc::new(move |pt| match pt {
            LockTestPoint::HelperContendedFlock => {
                if !contended_once.swap(true, Ordering::SeqCst) {
                    let _ = contended_tx.try_send(());
                }
            }
            LockTestPoint::AfterContendedFlockAcquired => {
                if !after_once.swap(true, Ordering::SeqCst) {
                    let _ = after_tx.try_send(());
                }
            }
            _ => {}
        });

        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let _guard = TestHookGuard::install(hook);
            let auth = LiveCallerAuthority {
                resolve: move || {
                    if revoked_for_auth.load(Ordering::SeqCst) {
                        Err(MailboxError::Forbidden {
                            message: "caller generation revoked".into(),
                        })
                    } else {
                        Ok(tab_a_context())
                    }
                },
            };
            let res = handle_mail_rpc(
                &store,
                "mail.send",
                &params,
                &auth,
                Some(&cancel_for_thread),
            );
            let _ = done_tx.send(res);
        });

        contended_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("must observe HelperContendedFlock before changing caller generation");
        if revoke_after_contend {
            revoked.store(true, Ordering::SeqCst);
        }
        drop(lock_guard);

        after_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("must observe AfterContendedFlockAcquired after lock release");
        let res = done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("contended mail.send must finish within timeout");
        handle.join().expect("join contended worker");
        (res, cancel.is_cancelled())
    }

    #[test]
    fn revoked_caller_after_contended_flock_rejects_new_send_and_replay_without_mutation() {
        let temp = OwnedTempDir::new("revoked");
        let store = init_store_pair(&temp);

        // Seed one keyed letter so replay has an existing key to target.
        let seed_auth = LiveCallerAuthority {
            resolve: || Ok(tab_a_context()),
        };
        let seed = handle_mail_rpc(
            &store,
            "mail.send",
            &json!({ "to": "recipient", "body": "synthetic-seed-body", "key": "tx-replay-1" }),
            &seed_auth,
            None,
        )
        .expect("seed keyed send");
        let seed_id = seed["message_id"].as_str().expect("seed id").to_owned();
        assert_eq!(list_sent_ids(&store), vec![seed_id.clone()]);

        // Case 1: New send with caller revoked while contended on mail.lock.
        let (new_res, new_cancelled) = run_contended_send(
            Arc::clone(&store),
            json!({ "to": "recipient", "body": "synthetic-new-body", "key": "tx-new-1" }),
            true,
        );
        assert!(!new_cancelled, "cancel flag must remain false");
        match new_res {
            Err((msg, MailOutcome::NotDone)) => {
                let lower = msg.to_ascii_lowercase();
                assert!(
                    lower.contains("forbidden") || lower.contains("revoked"),
                    "expected explicit forbidden/revoked refusal for new send, got: {msg}"
                );
            }
            other => panic!("revoked new send must be refused inside lock, got: {other:?}"),
        }
        assert_eq!(
            list_sent_ids(&store),
            vec![seed_id.clone()],
            "revoked new send must not mutate mail_messages"
        );

        // Case 2: Replay of existing key with caller revoked while contended on mail.lock.
        let (replay_res, replay_cancelled) = run_contended_send(
            Arc::clone(&store),
            json!({ "to": "recipient", "body": "synthetic-seed-body", "key": "tx-replay-1" }),
            true,
        );
        assert!(!replay_cancelled, "cancel flag must remain false");
        match replay_res {
            Err((msg, MailOutcome::NotDone)) => {
                let lower = msg.to_ascii_lowercase();
                assert!(
                    lower.contains("forbidden") || lower.contains("revoked"),
                    "expected explicit forbidden/revoked refusal for replay, got: {msg}"
                );
            }
            other => panic!("revoked replay must be refused inside lock, got: {other:?}"),
        }
        assert_eq!(
            list_sent_ids(&store),
            vec![seed_id],
            "revoked replay must not mutate mail_messages"
        );
    }

    #[test]
    fn unrevoked_caller_after_contended_flock_succeeds_with_single_row() {
        let temp = OwnedTempDir::new("unrevoked");
        let store = init_store_pair(&temp);

        let (res, cancelled) = run_contended_send(
            Arc::clone(&store),
            json!({ "to": "recipient", "body": "synthetic-ok-body", "key": "tx-ok-1" }),
            false,
        );
        assert!(!cancelled, "cancel flag must remain false");
        let payload = res.expect("unrevoked contended send must succeed");
        let msg_id = payload["message_id"]
            .as_str()
            .expect("message_id")
            .to_owned();
        assert_eq!(payload["deduplicated"], json!(false));
        assert_eq!(list_sent_ids(&store), vec![msg_id]);
    }
}
