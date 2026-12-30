//! Server-side `mail.*` control RPC dispatch backed by a single private
//! `MailboxStore` per channel/window (#502).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc, Mutex, OnceLock, PoisonError};
use std::thread;

use serde_json::{Map, Value};

use crate::caller;
use crate::control::{Call, ControlEnvelope, ControlResponse};
use crate::local_store::{CancelFlag, EngineKind, LockWait, SystemClock};

use super::command::{
    execute_mail_command, parse_mail_mcp_call, ActiveTabContext, CallerAuthority, MailOutcome,
};
use super::foundation::ensure_private_dir;
#[cfg(not(test))]
use super::peer::live_peer_cred;
use super::peer::{
    match_unique_tab, peer_cred_matches_live, reject_self_claimed_caller_fields, PeerCred, SpawnPin,
};
use super::store::{LifecycleRoute, MailboxStore};
use super::types::{MailboxConfig, MailboxError, RouteInfo, RouteState};

/// Bounded FIFO queue capacity for the per-window background mail worker.
/// Never uses `Newest`, so queued mail requests are never silently dropped.
pub const MAIL_QUEUE_CAPACITY: usize = 64;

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

/// Per-root coordination lock so concurrent cold opens of the same root
/// serialize without creating duplicate writers, while unrelated roots never
/// block each other or hold the global `store_registry()` mutex across I/O.
fn root_init_locks() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn root_init_lock(dir: &Path) -> Arc<Mutex<()>> {
    let mut map = root_init_locks()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    Arc::clone(
        map.entry(dir.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

fn check_registry_channel(
    existing: &Arc<MailboxStore>,
    channel: &str,
) -> Result<Arc<MailboxStore>, MailboxError> {
    if existing.config().channel != channel {
        return Err(MailboxError::IncompatibleFormat {
            message: format!(
                "mailbox channel mismatch: expected '{}', got '{channel}'",
                existing.config().channel
            ),
        });
    }
    Ok(Arc::clone(existing))
}

#[cfg(test)]
fn acquire_root_init_lock<'a>(
    dir: &Path,
    init_lock: &'a Mutex<()>,
    timeout: std::time::Duration,
    cancel: Option<&CancelFlag>,
) -> Result<std::sync::MutexGuard<'a, ()>, MailboxError> {
    let deadline = std::time::Instant::now() + timeout;
    acquire_root_init_lock_until(dir, init_lock, deadline, cancel)
}

fn acquire_root_init_lock_until<'a>(
    #[cfg(test)] dir: &Path,
    init_lock: &'a Mutex<()>,
    deadline: std::time::Instant,
    cancel: Option<&CancelFlag>,
) -> Result<std::sync::MutexGuard<'a, ()>, MailboxError> {
    #[cfg(test)]
    let mut fired_wait_hook = false;
    loop {
        if cancel.is_some_and(CancelFlag::is_cancelled) {
            return Err(MailboxError::Cancelled {
                message: "mailbox request cancelled while waiting for store initialization".into(),
            });
        }
        #[cfg(test)]
        if fired_wait_hook {
            tests::fire_same_root_init_before_try_lock_hook(dir);
        }
        match init_lock.try_lock() {
            Ok(guard) => {
                if cancel.is_some_and(CancelFlag::is_cancelled) {
                    drop(guard);
                    return Err(MailboxError::Cancelled {
                        message: "mailbox request cancelled while waiting for store initialization"
                            .into(),
                    });
                }
                if std::time::Instant::now() >= deadline {
                    drop(guard);
                    return Err(MailboxError::Busy {
                        message: "timed out waiting for store initialization lock".into(),
                    });
                }
                return Ok(guard);
            }
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                let guard = poisoned.into_inner();
                if cancel.is_some_and(CancelFlag::is_cancelled) {
                    drop(guard);
                    return Err(MailboxError::Cancelled {
                        message: "mailbox request cancelled while waiting for store initialization"
                            .into(),
                    });
                }
                if std::time::Instant::now() >= deadline {
                    drop(guard);
                    return Err(MailboxError::Busy {
                        message: "timed out waiting for store initialization lock".into(),
                    });
                }
                return Ok(guard);
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                #[cfg(test)]
                if !fired_wait_hook {
                    fired_wait_hook = true;
                    tests::fire_same_root_init_wait_hook(dir);
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(MailboxError::Busy {
                        message: "timed out waiting for store initialization lock".into(),
                    });
                }
                thread::sleep(remaining.min(std::time::Duration::from_millis(20)));
            }
        }
    }
}

/// Resolves or initializes the private `MailboxStore` for `dir` and `channel`.
pub fn open_or_init_store(dir: PathBuf, channel: &str) -> Result<Arc<MailboxStore>, MailboxError> {
    open_or_init_store_with_cancel(dir, channel, None)
}

/// Same as [`open_or_init_store`], but cancels cold `StoreLock` acquisition
/// promptly when `cancel` is triggered and never holds the global registry
/// mutex across filesystem or lock waits.
pub fn open_or_init_store_with_cancel(
    dir: PathBuf,
    channel: &str,
    cancel: Option<CancelFlag>,
) -> Result<Arc<MailboxStore>, MailboxError> {
    {
        let reg = store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = reg.get(&dir) {
            return check_registry_channel(existing, channel);
        }
    }
    if cancel.as_ref().is_some_and(CancelFlag::is_cancelled) {
        return Err(MailboxError::Cancelled {
            message: "mailbox request cancelled before opening store".into(),
        });
    }
    let config = MailboxConfig::new(dir.clone(), channel, EngineKind::Rsqlite);
    #[cfg(test)]
    let config = match tests::test_lock_timeout_override() {
        Some(override_timeout) => {
            let mut c = config;
            c.lock_timeout = override_timeout;
            c
        }
        None => config,
    };
    let deadline = std::time::Instant::now() + config.lock_timeout;
    let init_lock = root_init_lock(&dir);
    let _per_root = acquire_root_init_lock_until(
        #[cfg(test)]
        &dir,
        &init_lock,
        deadline,
        cancel.as_ref(),
    )?;
    {
        let reg = store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = reg.get(&dir) {
            return check_registry_channel(existing, channel);
        }
    }
    if cancel.as_ref().is_some_and(CancelFlag::is_cancelled) {
        return Err(MailboxError::Cancelled {
            message: "mailbox request cancelled before opening store".into(),
        });
    }
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return Err(MailboxError::Busy {
            message: "timed out waiting for store initialization lock".into(),
        });
    }
    #[cfg(test)]
    tests::fire_before_store_wait_hook(&dir, deadline);
    if cancel.as_ref().is_some_and(CancelFlag::is_cancelled) {
        return Err(MailboxError::Cancelled {
            message: "mailbox request cancelled before opening store".into(),
        });
    }
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return Err(MailboxError::Busy {
            message: "timed out waiting for store initialization lock".into(),
        });
    }
    ensure_private_dir(&dir)?;
    let mut wait = LockWait::with_timeout(remaining);
    if let Some(flag) = cancel {
        wait = wait.with_cancel(flag);
    }
    let clock = Arc::new(SystemClock);
    let marker_path = dir.join(super::foundation::FORMAT_FILE);
    let store = if marker_path.exists() {
        MailboxStore::open_existing_until(config, clock, &wait, deadline)?
    } else {
        MailboxStore::init_new_until(config, clock, &wait, deadline)?
    };
    let arc = Arc::new(store);
    let mut reg = store_registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let entry = reg.entry(dir).or_insert_with(|| Arc::clone(&arc));
    check_registry_channel(entry, channel)
}

/// Snapshot of a known tab synced from the window into `mail_routes`.
#[derive(Clone, Debug, PartialEq, Eq)]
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

/// Pure-memory authoritative snapshot pushed from the UI thread on every
/// relevant profile/workspace/tab lifecycle change (never touches disk).
#[derive(Clone, Debug, Default)]
pub struct LiveMailSnapshot {
    pub active_profiles: Vec<String>,
    pub routes: Vec<RouteSnapshot>,
    pub live_tabs: Vec<(ActiveTabContext, Option<SpawnPin>)>,
}

struct HubInner {
    snapshot: LiveMailSnapshot,
    tab_gens: HashMap<String, u64>,
    prev_open_pins: HashMap<String, (String, Option<SpawnPin>)>,
    prev_lifecycle: Option<(Vec<String>, Vec<RouteSnapshot>)>,
    /// Monotonic generation published *before* `try_send`, never regressed.
    lifecycle_gen: u64,
    /// Highest `lifecycle_gen` confirmed persisted to the mailbox store (or
    /// acknowledged when no database file has been initialized yet).
    acked_lifecycle_gen: u64,
    /// Set when a `Sync` notification hits `TrySendError::Full`.
    overflow_pending: bool,
    closed: bool,
}

/// Target route pinned at enqueue time for `mail.send` so a close, removal,
/// ABA rename, or ambiguity cannot redirect or deliver to a wrong recipient.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ExpectedTarget {
    tab_id: String,
    profile_id: String,
    /// `Some(original_name)` when the caller addressed the target by name
    /// or `workspace:name` rather than stable UUID.
    addressed_name: Option<String>,
    /// `Some(original_workspace)` when addressed via `workspace:name`.
    addressed_workspace: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TargetResolution {
    Pinned(ExpectedTarget),
    Ambiguous(String, Vec<RouteInfo>),
    NotFound(String),
}

struct MailJob {
    id: Value,
    method: String,
    params: Value,
    peer_cred: Option<PeerCred>,
    expected_ctx: ActiveTabContext,
    expected_gen: u64,
    expected_target: Option<TargetResolution>,
    call: Call,
    reply: mpsc::SyncSender<ControlResponse>,
}

enum WorkerJob {
    Mail(Box<MailJob>),
    Sync {
        gen: u64,
        profiles: Vec<String>,
        routes: Vec<RouteSnapshot>,
    },
}

/// Global monotonic authority epoch per trusted mailbox root directory.
fn root_epochs() -> &'static Mutex<HashMap<PathBuf, u64>> {
    static EPOCHS: OnceLock<Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();
    EPOCHS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Explicitly removed profile IDs per trusted mailbox root retained in memory
/// until confirmed committed to SQLite (survives busy queues, window closes,
/// and stale snapshots).
fn root_deactivations() -> &'static Mutex<HashMap<PathBuf, std::collections::HashSet<String>>> {
    static PENDING: OnceLock<Mutex<HashMap<PathBuf, std::collections::HashSet<String>>>> =
        OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_root_deactivation(dir: &Path, profile_id: &str) {
    let mut map = root_deactivations()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    map.entry(dir.to_path_buf())
        .or_default()
        .insert(profile_id.to_owned());
}

fn pending_root_deactivations(dir: Option<&Path>) -> Vec<String> {
    let Some(dir) = dir else {
        return Vec::new();
    };
    let map = root_deactivations()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    map.get(dir)
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default()
}

fn ack_root_deactivations(dir: Option<&Path>, committed: &[String]) {
    let Some(dir) = dir else {
        return;
    };
    if committed.is_empty() {
        return;
    }
    let mut map = root_deactivations()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(set) = map.get_mut(dir) {
        for pid in committed {
            set.remove(pid);
        }
        if set.is_empty() {
            map.remove(dir);
        }
    }
}

fn next_root_epoch(dir: &Path) -> u64 {
    let mut map = root_epochs().lock().unwrap_or_else(PoisonError::into_inner);
    let entry = map.entry(dir.to_path_buf()).or_insert(0);
    *entry = entry.saturating_add(1);
    *entry
}

type DeactivationAckSink = Arc<dyn Fn(Vec<String>) + Send + Sync>;

struct HubShared {
    channel: String,
    store_dir: Option<PathBuf>,
    epoch: u64,
    /// Count of jobs successfully sent into the bounded FIFO channel and not
    /// yet dequeued by the worker.
    in_flight: std::sync::atomic::AtomicUsize,
    inner: Mutex<HubInner>,
    ack_sink: Mutex<Option<DeactivationAckSink>>,
}

type LifecycleSnapshot = (Vec<String>, Vec<String>, Vec<LifecycleRoute>);

impl HubShared {
    fn is_current_authority(&self) -> bool {
        let closed = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed;
        if closed {
            return false;
        }
        if let Some(dir) = &self.store_dir {
            let epochs = root_epochs().lock().unwrap_or_else(PoisonError::into_inner);
            if epochs.get(dir).copied() != Some(self.epoch) {
                return false;
            }
        }
        true
    }

    fn current_lifecycle_snapshot_with_gen(&self) -> Option<(u64, LifecycleSnapshot)> {
        if !self.is_current_authority() {
            return None;
        }
        // Strict lock order: `inner` -> `root_deactivations` (never reversed;
        // `deactivate_profile` drops `root_deactivations` before locking `inner`).
        // Reading both inside one `inner` critical section ensures a deactivation
        // recorded concurrently with `mail.lock` wait can never be paired as empty
        // with its newer `lifecycle_gen`.
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.closed {
            return None;
        }
        let explicit_deactivated = pending_root_deactivations(self.store_dir.as_deref());
        let gen = inner.lifecycle_gen;
        let (profiles, routes) =
            to_lifecycle_pair(&inner.snapshot.active_profiles, &inner.snapshot.routes);
        Some((gen, (profiles, explicit_deactivated, routes)))
    }

    fn is_sync_stale(&self, gen: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.closed || gen <= inner.acked_lifecycle_gen
    }

    fn ack_lifecycle_gen(&self, gen: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if gen > inner.acked_lifecycle_gen {
            inner.acked_lifecycle_gen = gen;
        }
        if inner.lifecycle_gen <= inner.acked_lifecycle_gen {
            inner.overflow_pending = false;
        }
    }

    fn pending_lifecycle_to_flush(&self) -> Option<(u64, Vec<String>, Vec<RouteSnapshot>)> {
        if !self.is_current_authority() {
            return None;
        }
        let queue_empty = self.in_flight.load(Ordering::Acquire) == 0;
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.closed || inner.lifecycle_gen <= inner.acked_lifecycle_gen {
            inner.overflow_pending = false;
            return None;
        }
        if !inner.overflow_pending && !queue_empty {
            return None;
        }
        inner.overflow_pending = false;
        Some((
            inner.lifecycle_gen,
            inner.snapshot.active_profiles.clone(),
            inner.snapshot.routes.clone(),
        ))
    }

    fn notify_deactivation_ack(&self, committed: Vec<String>) {
        if committed.is_empty() {
            return;
        }
        let sink = self
            .ack_sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(sink) = sink {
            sink(committed);
        }
    }

    fn verify_same_generation(
        &self,
        peer: Option<&PeerCred>,
        expected: &ActiveTabContext,
        expected_gen: u64,
    ) -> Result<ActiveTabContext, MailboxError> {
        if !self.is_current_authority() {
            return Err(MailboxError::Forbidden {
                message: "caller window is closed or superseded".into(),
            });
        }
        let Some(peer_cred) = peer else {
            return Err(MailboxError::Forbidden {
                message: "caller peer identity is missing".into(),
            });
        };
        let peer_still_live = {
            #[cfg(test)]
            {
                PEER_LOOKUP_HOOK.with(|slot| match slot.borrow().as_ref() {
                    Some(hook) => peer_cred_matches_live(peer_cred, |pid| hook(pid)),
                    None => false,
                })
            }
            #[cfg(not(test))]
            {
                peer_cred_matches_live(peer_cred, live_peer_cred)
            }
        };
        if !peer_still_live {
            return Err(MailboxError::Forbidden {
                message: "caller OS peer identity is no longer live or was replaced".into(),
            });
        }
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.closed {
            return Err(MailboxError::Forbidden {
                message: "caller window is closed".into(),
            });
        }
        let current_gen = inner.tab_gens.get(&expected.tab_id).copied().unwrap_or(0);
        if current_gen != expected_gen {
            return Err(MailboxError::Forbidden {
                message: "caller tab generation is closed or replaced".into(),
            });
        }
        let matched = match_unique_tab(Some(peer_cred), inner.snapshot.live_tabs.clone())
            .ok_or_else(|| MailboxError::Forbidden {
                message: "caller peer identity is no longer a live tab".into(),
            })?;
        if matched.channel != expected.channel
            || matched.profile_id != expected.profile_id
            || matched.tab_id != expected.tab_id
        {
            return Err(MailboxError::Forbidden {
                message: "caller tab identity changed while waiting for mailbox lock".into(),
            });
        }
        Ok(matched)
    }

    /// Re-verifies the pinned `mail.send` target inside the actual transaction
    /// *after* the idempotency ledger check misses. Never runs for matching
    /// replays. Returns the pinned stable UUID to write into DB so a raw name
    /// is never re-resolved against a stale DB row.
    fn verify_send_target(
        &self,
        resolution: Option<&TargetResolution>,
    ) -> Result<Option<String>, MailboxError> {
        let Some(resolution) = resolution else {
            return Ok(None);
        };
        let target = match resolution {
            TargetResolution::Pinned(t) => t,
            TargetResolution::Ambiguous(raw, candidates) => {
                return Err(MailboxError::AmbiguousTarget {
                    target: raw.clone(),
                    candidates: candidates.clone(),
                });
            }
            TargetResolution::NotFound(raw) => {
                return Err(MailboxError::NotFound {
                    message: format!("unknown destination '{raw}'"),
                });
            }
        };
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if !inner
            .snapshot
            .active_profiles
            .iter()
            .any(|p| p == &target.profile_id)
        {
            return Err(MailboxError::Forbidden {
                message: "destination profile is inactive or removed".into(),
            });
        }
        let route = inner
            .snapshot
            .routes
            .iter()
            .find(|r| r.profile_id == target.profile_id && r.tab_id == target.tab_id)
            .ok_or_else(|| MailboxError::Forbidden {
                message: "destination tab is no longer registered".into(),
            })?;
        if !route.open {
            return Err(MailboxError::Forbidden {
                message: "destination tab is closed".into(),
            });
        }
        if let Some(orig_name) = &target.addressed_name {
            if route.name != *orig_name {
                return Err(MailboxError::Forbidden {
                    message: "destination route name changed while waiting for mailbox lock".into(),
                });
            }
            let exact_count = inner
                .snapshot
                .routes
                .iter()
                .filter(|r| r.profile_id == target.profile_id && r.open && r.name == *orig_name)
                .count();
            if let Some(orig_ws) = &target.addressed_workspace {
                if route.workspace != *orig_ws {
                    return Err(MailboxError::Forbidden {
                        message: "destination workspace changed while waiting for mailbox lock"
                            .into(),
                    });
                }
                let ws_count = inner
                    .snapshot
                    .routes
                    .iter()
                    .filter(|r| {
                        r.profile_id == target.profile_id
                            && r.open
                            && r.workspace == *orig_ws
                            && r.name == *orig_name
                    })
                    .count();
                if ws_count != 1 {
                    return Err(MailboxError::Forbidden {
                        message: "destination workspace:name is ambiguous or reused".into(),
                    });
                }
            } else if exact_count != 1 {
                return Err(MailboxError::Forbidden {
                    message: "destination route name is ambiguous or reused".into(),
                });
            }
        }
        Ok(Some(target.tab_id.clone()))
    }

    fn is_recipient_closed(&self, profile_id: &str, tab_id: &str) -> Option<bool> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let route = inner
            .snapshot
            .routes
            .iter()
            .find(|r| r.profile_id == profile_id && r.tab_id == tab_id);
        Some(route.is_none_or(|r| !r.open))
    }
}

fn to_lifecycle_pair(
    active_profiles: &[String],
    routes: &[RouteSnapshot],
) -> (Vec<String>, Vec<LifecycleRoute>) {
    let profiles = active_profiles.to_vec();
    let converted = routes
        .iter()
        .map(|r| LifecycleRoute {
            profile_id: r.profile_id.clone(),
            tab_id: r.tab_id.clone(),
            workspace: r.workspace.clone(),
            name: r.name.clone(),
            numeric_session_id: r.numeric_session_id,
            open: r.open,
        })
        .collect();
    (profiles, converted)
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HubTestPoint {
    WorkerJobDequeued,
    AfterTrySendFullBeforeDirty,
    AfterWorkerJobBeforeDirtyCheck,
    AfterDirtyCheckEmptyBeforeRecv,
    AfterReconcileBeforeMailRpc,
    AfterPendingDeactCapturedBeforeReconcile,
    AfterRetryTimeoutFired,
    AfterStaleRetryCleared,
}

#[cfg(test)]
type HubTestHook = dyn Fn(HubTestPoint) + Send + Sync;

#[cfg(test)]
std::thread_local! {
    static HUB_TEST_HOOK: std::cell::RefCell<Option<Arc<HubTestHook>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
struct HubTestHookGuard(Option<Arc<HubTestHook>>);

#[cfg(test)]
impl HubTestHookGuard {
    fn install(hook: Arc<HubTestHook>) -> Self {
        let prev = HUB_TEST_HOOK.with(|slot| slot.borrow_mut().replace(hook));
        Self(prev)
    }
}

#[cfg(test)]
impl Drop for HubTestHookGuard {
    fn drop(&mut self) {
        HUB_TEST_HOOK.with(|slot| {
            *slot.borrow_mut() = self.0.take();
        });
    }
}

#[cfg(test)]
fn fire_hub_hook(hook: &Option<Arc<HubTestHook>>, point: HubTestPoint) {
    if let Some(f) = hook {
        f(point);
    }
}

/// Synthetic `#[cfg(test)]` peer lookup hook (never queries real OS PIDs).
#[cfg(test)]
type PeerLookupHook = dyn Fn(u32) -> Option<PeerCred> + Send + Sync;

#[cfg(test)]
std::thread_local! {
    static PEER_LOOKUP_HOOK: std::cell::RefCell<Option<Arc<PeerLookupHook>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
struct PeerLookupGuard(Option<Arc<PeerLookupHook>>);

#[cfg(test)]
impl PeerLookupGuard {
    fn install(hook: Arc<PeerLookupHook>) -> Self {
        let prev = PEER_LOOKUP_HOOK.with(|slot| slot.borrow_mut().replace(hook));
        Self(prev)
    }
}

#[cfg(test)]
impl Drop for PeerLookupGuard {
    fn drop(&mut self) {
        PEER_LOOKUP_HOOK.with(|slot| {
            *slot.borrow_mut() = self.0.take();
        });
    }
}

/// Per-window in-memory mailbox authority hub + bounded sequential FIFO
/// background worker. The UI thread only updates memory and enqueues jobs;
/// SQLite open, lifecycle reconciliation, and transactions run exclusively
/// on the worker thread.
///
/// The worker holds only a `Weak<HubShared>` so dropping `LiveMailHub` (even
/// without an explicit `end_window` call) breaks the channel, exits the worker
/// thread, and releases all state without blocking the UI thread.
pub struct LiveMailHub {
    shared: Arc<HubShared>,
    sender: Mutex<Option<mpsc::SyncSender<WorkerJob>>>,
}

impl Drop for LiveMailHub {
    fn drop(&mut self) {
        self.mark_window_closed();
    }
}

const MAX_SYNC_RETRIES: u32 = 5;
const SYNC_RETRY_BASE: std::time::Duration = std::time::Duration::from_millis(20);
const SYNC_RETRY_MAX: std::time::Duration = std::time::Duration::from_millis(320);

fn sync_retry_delay(attempt: u32) -> std::time::Duration {
    let shift = attempt.saturating_sub(1).min(5);
    SYNC_RETRY_BASE
        .saturating_mul(1u32 << shift)
        .min(SYNC_RETRY_MAX)
}

impl LiveMailHub {
    pub fn new(channel: String, store_dir: Option<PathBuf>) -> Arc<Self> {
        let epoch = store_dir.as_deref().map_or(0, next_root_epoch);
        let (tx, rx) = mpsc::sync_channel::<WorkerJob>(MAIL_QUEUE_CAPACITY);
        let shared = Arc::new(HubShared {
            channel,
            store_dir,
            epoch,
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            inner: Mutex::new(HubInner {
                snapshot: LiveMailSnapshot::default(),
                tab_gens: HashMap::new(),
                prev_open_pins: HashMap::new(),
                prev_lifecycle: None,
                lifecycle_gen: 0,
                acked_lifecycle_gen: 0,
                overflow_pending: false,
                closed: false,
            }),
            ack_sink: Mutex::new(None),
        });
        let worker_shared = Arc::downgrade(&shared);
        #[cfg(test)]
        let worker_hook = HUB_TEST_HOOK.with(|slot| slot.borrow().clone());
        #[cfg(test)]
        let worker_peer_lookup = PEER_LOOKUP_HOOK.with(|slot| slot.borrow().clone());
        #[cfg(test)]
        let worker_lock_hook = crate::local_store::lock::current_test_hook();
        #[cfg(test)]
        let worker_commit_hook = crate::local_store::handle::current_commit_barrier_hook();
        let _ = thread::Builder::new()
            .name("mail-worker".into())
            .spawn(move || {
                #[cfg(test)]
                let _worker_peer_guard = worker_peer_lookup.map(PeerLookupGuard::install);
                #[cfg(test)]
                let _worker_lock_guard =
                    worker_lock_hook.map(crate::local_store::TestHookGuard::install);
                #[cfg(test)]
                let _worker_commit_guard =
                    worker_commit_hook.map(crate::local_store::handle::CommitBarrierGuard::install);
                let mut retry_gen: Option<u64> = None;
                let mut retry_attempt: u32 = 0;
                let mut retry_job: Option<(u64, Vec<String>, Vec<RouteSnapshot>)> = None;
                let record_sync_failure = |shared: &HubShared,
                                           gen: u64,
                                           profiles: Vec<String>,
                                           routes: Vec<RouteSnapshot>,
                                           retry_gen: &mut Option<u64>,
                                           retry_attempt: &mut u32,
                                           retry_job: &mut Option<(
                    u64,
                    Vec<String>,
                    Vec<RouteSnapshot>,
                )>| {
                    if *retry_gen == Some(gen) {
                        *retry_attempt = retry_attempt.saturating_add(1);
                    } else if retry_gen.is_some_and(|prev| gen < prev) {
                        return;
                    } else {
                        *retry_gen = Some(gen);
                        *retry_attempt = 1;
                    }
                    if shared.is_current_authority() && *retry_attempt < MAX_SYNC_RETRIES {
                        *retry_job = Some((gen, profiles, routes));
                    } else {
                        *retry_job = None;
                    }
                };
                loop {
                    let received = match &retry_job {
                        Some(_) if retry_attempt < MAX_SYNC_RETRIES => {
                            let delay = sync_retry_delay(retry_attempt + 1);
                            match rx.recv_timeout(delay) {
                                Ok(job) => Ok(job),
                                Err(mpsc::RecvTimeoutError::Timeout) => {
                                    let Some(shared) = worker_shared.upgrade() else {
                                        break;
                                    };
                                    if let Some((gen, profiles, routes)) = retry_job.take() {
                                        if shared.is_sync_stale(gen)
                                            || run_sync_job(
                                                &shared,
                                                gen,
                                                profiles.clone(),
                                                routes.clone(),
                                                #[cfg(test)]
                                                &worker_hook,
                                            )
                                        {
                                            retry_attempt = 0;
                                        } else {
                                            record_sync_failure(
                                                &shared,
                                                gen,
                                                profiles,
                                                routes,
                                                &mut retry_gen,
                                                &mut retry_attempt,
                                                &mut retry_job,
                                            );
                                        }
                                    }
                                    #[cfg(test)]
                                    fire_hub_hook(
                                        &worker_hook,
                                        HubTestPoint::AfterRetryTimeoutFired,
                                    );
                                    #[cfg(test)]
                                    fire_hub_hook(
                                        &worker_hook,
                                        HubTestPoint::AfterDirtyCheckEmptyBeforeRecv,
                                    );
                                    continue;
                                }
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                        _ => {
                            retry_job = None;
                            rx.recv()
                        }
                    };
                    let Ok(job) = received else {
                        break;
                    };
                    let Some(shared) = worker_shared.upgrade() else {
                        break;
                    };
                    shared.in_flight.fetch_sub(1, Ordering::AcqRel);
                    #[cfg(test)]
                    fire_hub_hook(&worker_hook, HubTestPoint::WorkerJobDequeued);
                    match job {
                        WorkerJob::Mail(mail_job) => {
                            run_mail_job(
                                &shared,
                                *mail_job,
                                #[cfg(test)]
                                &worker_hook,
                            );
                        }
                        WorkerJob::Sync {
                            gen,
                            profiles,
                            routes,
                        } => {
                            if shared.is_sync_stale(gen) {
                                if retry_job.as_ref().is_some_and(|(g, _, _)| *g <= gen) {
                                    retry_job = None;
                                    retry_attempt = 0;
                                    #[cfg(test)]
                                    fire_hub_hook(
                                        &worker_hook,
                                        HubTestPoint::AfterStaleRetryCleared,
                                    );
                                }
                            } else if run_sync_job(
                                &shared,
                                gen,
                                profiles.clone(),
                                routes.clone(),
                                #[cfg(test)]
                                &worker_hook,
                            ) {
                                retry_job = None;
                                retry_attempt = 0;
                            } else {
                                record_sync_failure(
                                    &shared,
                                    gen,
                                    profiles,
                                    routes,
                                    &mut retry_gen,
                                    &mut retry_attempt,
                                    &mut retry_job,
                                );
                            }
                        }
                    }
                    #[cfg(test)]
                    fire_hub_hook(&worker_hook, HubTestPoint::AfterWorkerJobBeforeDirtyCheck);
                    // Flush at most once per loop iteration on overflow or when the
                    // channel is drained, preserving FIFO ordering for queued mail and
                    // preventing lost wakes or stale snapshot regression.
                    if let Some((gen, profiles, routes)) = shared.pending_lifecycle_to_flush() {
                        if shared.is_sync_stale(gen) {
                            if retry_job.as_ref().is_some_and(|(g, _, _)| *g <= gen) {
                                retry_job = None;
                                retry_attempt = 0;
                            }
                        } else if run_sync_job(
                            &shared,
                            gen,
                            profiles.clone(),
                            routes.clone(),
                            #[cfg(test)]
                            &worker_hook,
                        ) {
                            retry_job = None;
                            retry_attempt = 0;
                        } else {
                            record_sync_failure(
                                &shared,
                                gen,
                                profiles,
                                routes,
                                &mut retry_gen,
                                &mut retry_attempt,
                                &mut retry_job,
                            );
                        }
                    }
                    #[cfg(test)]
                    fire_hub_hook(&worker_hook, HubTestPoint::AfterDirtyCheckEmptyBeforeRecv);
                }
            });
        Arc::new(Self {
            shared,
            sender: Mutex::new(Some(tx)),
        })
    }

    pub fn store_dir(&self) -> Option<&Path> {
        self.shared.store_dir.as_deref()
    }

    /// Updates the in-memory authoritative snapshot and immediately bumps the
    /// generation of any tab that closed, exited, vanished, changed profile,
    /// or changed `SpawnPin`. Never touches disk or blocks on `StoreLock`.
    ///
    /// When the `(active_profiles, routes)` shape changes, enqueues an ordered
    /// `WorkerJob::Sync` onto the background FIFO worker so already-initialized
    /// mailboxes persist durable `rev` bumps even with no new `mail.*` traffic.
    pub fn update_snapshot(&self, next: LiveMailSnapshot) {
        let sync_payload = {
            let mut inner = self
                .shared
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if inner.closed {
                return;
            }
            let mut next_open_pins: HashMap<String, (String, Option<SpawnPin>)> =
                HashMap::with_capacity(next.live_tabs.len());
            for (ctx, pin) in &next.live_tabs {
                if ctx.open {
                    next_open_pins.insert(ctx.tab_id.clone(), (ctx.profile_id.clone(), *pin));
                }
            }
            let bumped: Vec<String> = inner
                .prev_open_pins
                .iter()
                .filter(|&(tab_id, old_entry)| next_open_pins.get(tab_id) != Some(old_entry))
                .map(|(tab_id, _)| tab_id.clone())
                .collect();
            for tab_id in bumped {
                let g = inner.tab_gens.entry(tab_id).or_insert(0);
                *g = g.saturating_add(1);
            }
            let next_lifecycle = (next.active_profiles.clone(), next.routes.clone());
            let changed = inner.prev_lifecycle.as_ref() != Some(&next_lifecycle);
            let gen = if changed {
                inner.prev_lifecycle = Some(next_lifecycle.clone());
                inner.lifecycle_gen = inner.lifecycle_gen.saturating_add(1);
                inner.lifecycle_gen
            } else {
                inner.lifecycle_gen
            };
            inner.prev_open_pins = next_open_pins;
            inner.snapshot = next;
            (changed && self.shared.store_dir.is_some()).then_some((gen, next_lifecycle))
        };
        if let Some((gen, (profiles, routes))) = sync_payload {
            self.enqueue_sync(gen, profiles, routes);
        }
    }

    #[cfg(test)]
    fn set_snapshot_without_sync(&self, next: LiveMailSnapshot) {
        let mut inner = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut next_open_pins: HashMap<String, (String, Option<SpawnPin>)> =
            HashMap::with_capacity(next.live_tabs.len());
        for (ctx, pin) in &next.live_tabs {
            if ctx.open {
                next_open_pins.insert(ctx.tab_id.clone(), (ctx.profile_id.clone(), *pin));
            }
        }
        inner.prev_lifecycle = Some((next.active_profiles.clone(), next.routes.clone()));
        inner.prev_open_pins = next_open_pins;
        inner.snapshot = next;
    }

    fn enqueue_sync(&self, gen: u64, profiles: Vec<String>, routes: Vec<RouteSnapshot>) {
        let sender_guard = self.sender.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(tx) = sender_guard.as_ref() else {
            return;
        };
        // Increment `in_flight` before `try_send` so a worker can never observe
        // `in_flight == 0` while a queued job is already in the channel.
        self.shared.in_flight.fetch_add(1, Ordering::AcqRel);
        if let Err(err) = tx.try_send(WorkerJob::Sync {
            gen,
            profiles,
            routes,
        }) {
            self.shared.in_flight.fetch_sub(1, Ordering::AcqRel);
            if let mpsc::TrySendError::Full(job) = err {
                drop(sender_guard);
                #[cfg(test)]
                {
                    let hook = HUB_TEST_HOOK.with(|slot| slot.borrow().clone());
                    fire_hub_hook(&hook, HubTestPoint::AfterTrySendFullBeforeDirty);
                }
                // `lifecycle_gen` was already published before `try_send`; mark
                // `overflow_pending` so the worker flushes the latest snapshot
                // and skips older queued `Sync` jobs with `gen <= acked_lifecycle_gen`.
                let still_pending = {
                    let mut inner = self
                        .shared
                        .inner
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if inner.closed || inner.lifecycle_gen <= inner.acked_lifecycle_gen {
                        false
                    } else {
                        inner.overflow_pending = true;
                        true
                    }
                };
                // Zero-blocking wake retry after publishing `overflow_pending`:
                // - If the worker already drained the queue while the producer was
                //   paused, the channel is no longer full so this send wakes it.
                // - If this retry returns `Full`, the channel still holds 64 real
                //   jobs and the worker will observe `overflow_pending == true`.
                if still_pending {
                    let sender_guard = self.sender.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(tx) = sender_guard.as_ref() {
                        self.shared.in_flight.fetch_add(1, Ordering::AcqRel);
                        if tx.try_send(job).is_err() {
                            self.shared.in_flight.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                }
            }
        }
    }

    /// Attaches a UI callback notified when explicitly removed profile IDs have
    /// been durably deactivated (or confirmed to have no initialized mailbox DB).
    pub fn set_deactivation_ack_sink(&self, sink: Arc<dyn Fn(Vec<String>) + Send + Sync>) {
        *self
            .shared
            .ack_sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(sink);
    }

    /// Seeds explicitly removed profile IDs restored from `Saved` into the
    /// per-root pending registry and immediately enqueues a non-blocking sync
    /// so restarts finish pending deactivations even without new `mail.*` traffic.
    pub fn seed_pending_deactivations(&self, profile_ids: &[String]) {
        let valid: Vec<String> = profile_ids
            .iter()
            .filter(|p| !p.trim().is_empty() && !p.contains('\0'))
            .cloned()
            .collect();
        if valid.is_empty() {
            return;
        }
        if let Some(dir) = self.shared.store_dir.as_deref() {
            for pid in &valid {
                record_root_deactivation(dir, pid);
            }
        }
        let sync_payload = {
            let mut inner = self
                .shared
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for pid in &valid {
                inner.snapshot.active_profiles.retain(|p| p != pid);
                for route in &mut inner.snapshot.routes {
                    if route.profile_id == *pid {
                        route.open = false;
                    }
                }
            }
            let next_lifecycle = (
                inner.snapshot.active_profiles.clone(),
                inner.snapshot.routes.clone(),
            );
            inner.prev_lifecycle = Some(next_lifecycle.clone());
            inner.lifecycle_gen = inner.lifecycle_gen.saturating_add(1);
            (!inner.closed && self.shared.store_dir.is_some())
                .then_some((inner.lifecycle_gen, next_lifecycle))
        };
        if let Some((gen, (profiles, routes))) = sync_payload {
            self.enqueue_sync(gen, profiles, routes);
        }
    }

    /// Explicitly and permanently deactivates `profile_id` after a confirmed
    /// profile removal operation (never inferred from transient snapshot absence).
    /// Retained on this trusted root until confirmed committed to SQLite.
    pub fn deactivate_profile(&self, profile_id: &str) {
        if profile_id.trim().is_empty() || profile_id.contains('\0') {
            return;
        }
        if let Some(dir) = self.shared.store_dir.as_deref() {
            record_root_deactivation(dir, profile_id);
        }
        let sync_payload = {
            let mut inner = self
                .shared
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            inner.snapshot.active_profiles.retain(|p| p != profile_id);
            let mut gone_ids = Vec::new();
            inner.snapshot.live_tabs.retain(|(ctx, _)| {
                if ctx.profile_id == profile_id {
                    gone_ids.push(ctx.tab_id.clone());
                    false
                } else {
                    true
                }
            });
            for route in &mut inner.snapshot.routes {
                if route.profile_id == profile_id {
                    route.open = false;
                }
            }
            for tab_id in gone_ids {
                inner.prev_open_pins.remove(&tab_id);
                let g = inner.tab_gens.entry(tab_id).or_insert(0);
                *g = g.saturating_add(1);
            }
            let next_lifecycle = (
                inner.snapshot.active_profiles.clone(),
                inner.snapshot.routes.clone(),
            );
            inner.prev_lifecycle = Some(next_lifecycle.clone());
            inner.lifecycle_gen = inner.lifecycle_gen.saturating_add(1);
            (!inner.closed && self.shared.store_dir.is_some())
                .then_some((inner.lifecycle_gen, next_lifecycle))
        };
        if let Some((gen, (profiles, routes))) = sync_payload {
            self.enqueue_sync(gen, profiles, routes);
        }
    }

    /// Immediately invalidates any live tab matching numeric `session_id`
    /// (called synchronously from `hard_close` / `park` before the reactive
    /// effect runs, so waiting workers observe invalidation without delay).
    pub fn invalidate_session(&self, session_id: i64) {
        let mut inner = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut gone_ids: Vec<String> = Vec::new();
        inner.snapshot.live_tabs.retain(|(ctx, _)| {
            if ctx.numeric_session_id == Some(session_id) {
                gone_ids.push(ctx.tab_id.clone());
                false
            } else {
                true
            }
        });
        for route in &mut inner.snapshot.routes {
            if route.numeric_session_id == Some(session_id) {
                route.open = false;
            }
        }
        for tab_id in gone_ids {
            inner.prev_open_pins.remove(&tab_id);
            let g = inner.tab_gens.entry(tab_id).or_insert(0);
            *g = g.saturating_add(1);
        }
    }

    /// Marks the window closed, immediately invalidating all tab generations
    /// and shutting down the worker channel so queued callers hear refusal.
    pub fn mark_window_closed(&self) {
        {
            let mut inner = self
                .shared
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            inner.closed = true;
            inner.overflow_pending = false;
            let keys: Vec<String> = inner.prev_open_pins.drain().map(|(k, _)| k).collect();
            for tab_id in keys {
                let g = inner.tab_gens.entry(tab_id).or_insert(0);
                *g = g.saturating_add(1);
            }
            inner.snapshot.live_tabs.clear();
            for route in &mut inner.snapshot.routes {
                route.open = false;
            }
        }
        self.sender
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    fn verify_peer(
        &self,
        peer: Option<&PeerCred>,
    ) -> Result<(ActiveTabContext, u64), MailboxError> {
        if !self.shared.is_current_authority() {
            return Err(MailboxError::Forbidden {
                message: "caller window is closed or superseded".into(),
            });
        }
        let inner = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if inner.closed {
            return Err(MailboxError::Forbidden {
                message: "caller window is closed".into(),
            });
        }
        let matched =
            match_unique_tab(peer, inner.snapshot.live_tabs.clone()).ok_or_else(|| {
                MailboxError::Forbidden {
                    message: "caller peer identity could not be verified as a single live tab"
                        .into(),
                }
            })?;
        let gen = inner.tab_gens.get(&matched.tab_id).copied().unwrap_or(0);
        Ok((matched, gen))
    }

    fn resolve_expected_target(
        &self,
        profile_id: &str,
        method: &str,
        params: &Value,
    ) -> Option<TargetResolution> {
        if method != "mail.send" {
            return None;
        }
        let raw_to = params.get("to").and_then(Value::as_str)?.trim();
        if raw_to.is_empty() {
            return None;
        }
        let is_uuid = raw_to.len() == 36
            && raw_to.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_hexdigit(),
            });
        let inner = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if is_uuid {
            let norm = raw_to.to_ascii_lowercase();
            return match inner
                .snapshot
                .routes
                .iter()
                .find(|r| r.profile_id == profile_id && r.tab_id.eq_ignore_ascii_case(&norm))
            {
                Some(route) => Some(TargetResolution::Pinned(ExpectedTarget {
                    tab_id: route.tab_id.clone(),
                    profile_id: profile_id.to_owned(),
                    addressed_name: None,
                    addressed_workspace: None,
                })),
                None => Some(TargetResolution::NotFound(norm)),
            };
        }
        // Match exact `store.rs::resolve_destination` precedence: exact full name
        // first, then `workspace:name`. Only open routes inside `profile_id`
        // compete (closed historical routes and other profiles are excluded).
        let to_route_info = |r: &RouteSnapshot| RouteInfo {
            tab_id: r.tab_id.clone(),
            profile_id: r.profile_id.clone(),
            workspace: r.workspace.clone(),
            name: r.name.clone(),
            numeric_session_id: r.numeric_session_id,
            state: RouteState::Open,
            rev: 0,
            bell_warning: None,
        };
        let exact: Vec<&RouteSnapshot> = inner
            .snapshot
            .routes
            .iter()
            .filter(|r| r.profile_id == profile_id && r.open && r.name == raw_to)
            .collect();
        if !exact.is_empty() {
            return if exact.len() == 1 {
                Some(TargetResolution::Pinned(ExpectedTarget {
                    tab_id: exact[0].tab_id.clone(),
                    profile_id: profile_id.to_owned(),
                    addressed_name: Some(exact[0].name.clone()),
                    addressed_workspace: None,
                }))
            } else {
                let candidates = exact.into_iter().map(to_route_info).collect();
                Some(TargetResolution::Ambiguous(raw_to.to_owned(), candidates))
            };
        }
        if let Some((ws, name)) = raw_to.split_once(':') {
            let scoped: Vec<&RouteSnapshot> = inner
                .snapshot
                .routes
                .iter()
                .filter(|r| {
                    r.profile_id == profile_id && r.open && r.workspace == ws && r.name == name
                })
                .collect();
            return match scoped.len() {
                0 => Some(TargetResolution::NotFound(raw_to.to_owned())),
                1 => Some(TargetResolution::Pinned(ExpectedTarget {
                    tab_id: scoped[0].tab_id.clone(),
                    profile_id: profile_id.to_owned(),
                    addressed_name: Some(scoped[0].name.clone()),
                    addressed_workspace: Some(scoped[0].workspace.clone()),
                })),
                _ => {
                    let candidates = scoped.into_iter().map(to_route_info).collect();
                    Some(TargetResolution::Ambiguous(raw_to.to_owned(), candidates))
                }
            };
        }
        Some(TargetResolution::NotFound(raw_to.to_owned()))
    }

    /// Validates caller identity in memory and enqueues `envelope` onto the
    /// bounded FIFO background worker without touching disk or blocking UI.
    pub fn enqueue(&self, envelope: ControlEnvelope) {
        let id = envelope.request.id.clone();
        let method = envelope.request.method;
        let params = envelope.request.params;
        let peer_cred = envelope.peer_cred;

        if let Err(msg) = reject_self_claimed_caller_fields(&params) {
            let _ = envelope.reply.send(ControlResponse::err(id, msg));
            return;
        }
        let (expected_ctx, expected_gen) = match self.verify_peer(peer_cred.as_ref()) {
            Ok(pair) => pair,
            Err(err) => {
                let _ = envelope
                    .reply
                    .send(ControlResponse::err(id, err.to_string()));
                return;
            }
        };
        if self.shared.store_dir.is_none() {
            let _ = envelope.reply.send(ControlResponse::err(
                id,
                "Forbidden: mailbox store root is unavailable without a trusted store file",
            ));
            return;
        }
        let expected_target =
            self.resolve_expected_target(&expected_ctx.profile_id, &method, &params);
        let job = WorkerJob::Mail(Box::new(MailJob {
            id: id.clone(),
            method,
            params,
            peer_cred,
            expected_ctx,
            expected_gen,
            expected_target,
            call: envelope.call,
            reply: envelope.reply,
        }));
        let sender_guard = self.sender.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(tx) = sender_guard.as_ref() else {
            let _ = match job {
                WorkerJob::Mail(job) => job.reply.send(ControlResponse::err(
                    id,
                    "Forbidden: window mailbox is closed; nothing was done",
                )),
                WorkerJob::Sync { .. } => Ok(()),
            };
            return;
        };
        // Reserve `in_flight` before `try_send` so the worker can never observe
        // 0 and underflow when dequeuing a freshly enqueued mail job.
        self.shared.in_flight.fetch_add(1, Ordering::AcqRel);
        match tx.try_send(job) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(WorkerJob::Mail(job))) => {
                self.shared.in_flight.fetch_sub(1, Ordering::AcqRel);
                let _ = job.reply.send(ControlResponse::err(
                    job.id,
                    "mailbox queue is full; nothing was done",
                ));
            }
            Err(mpsc::TrySendError::Disconnected(WorkerJob::Mail(job))) => {
                self.shared.in_flight.fetch_sub(1, Ordering::AcqRel);
                let _ = job.reply.send(ControlResponse::err(
                    job.id,
                    "Forbidden: window mailbox is closed; nothing was done",
                ));
            }
            Err(
                mpsc::TrySendError::Full(WorkerJob::Sync { .. })
                | mpsc::TrySendError::Disconnected(WorkerJob::Sync { .. }),
            ) => {
                self.shared.in_flight.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

fn valid_explicit_deactivations(ids: &[String]) -> Vec<String> {
    ids.iter()
        .filter(|pid| !pid.trim().is_empty() && !pid.contains('\0'))
        .cloned()
        .collect()
}

fn confirm_committed_lifecycle(shared: &HubShared, gen: Option<u64>, committed_deact: Vec<String>) {
    ack_root_deactivations(shared.store_dir.as_deref(), &committed_deact);
    shared.notify_deactivation_ack(committed_deact);
    if let Some(gen) = gen {
        if shared.is_current_authority() {
            shared.ack_lifecycle_gen(gen);
        }
    }
}

/// Returns `true` when sync completed (or no further retry is appropriate
/// because the hub was superseded, the commit is already confirmed, or the
/// store was never initialized), and `false` when a transient pre-commit or
/// unknown error occurred.
fn run_sync_job(
    shared: &HubShared,
    gen: u64,
    profiles: Vec<String>,
    routes: Vec<RouteSnapshot>,
    #[cfg(test)] worker_hook: &Option<Arc<HubTestHook>>,
) -> bool {
    if !shared.is_current_authority() {
        return true;
    }
    let Some(store_dir) = shared.store_dir.clone() else {
        return true;
    };
    let pending_deact = pending_root_deactivations(shared.store_dir.as_deref());
    // Never create a mailbox database for windows/users who have not initialized it.
    // Missing `format` alone does NOT prove absence: reuse the store-layer check
    // covering DB, SQLite sidefiles (`-journal`, `-wal`, `-shm`), symlinks, and
    // permission/IO errors.
    match std::fs::symlink_metadata(store_dir.join(super::foundation::FORMAT_FILE)) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return false,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if crate::local_store::refuse_existing_store_files(
                &store_dir,
                super::foundation::FORMAT_FILE,
                super::foundation::DB_FILE,
            )
            .is_err()
            {
                return false;
            }
            shared.ack_lifecycle_gen(gen);
            if !pending_deact.is_empty() {
                ack_root_deactivations(shared.store_dir.as_deref(), &pending_deact);
                shared.notify_deactivation_ack(pending_deact);
            }
            return true;
        }
        Err(_) => return false,
    }
    let store = match open_or_init_store(store_dir, &shared.channel) {
        Ok(s) => s,
        Err(err) => return matches!(err, MailboxError::IncompatibleFormat { .. }),
    };
    let wait = LockWait::with_timeout(store.config().lock_timeout);
    let pair = to_lifecycle_pair(&profiles, &routes);
    #[cfg(test)]
    fire_hub_hook(
        worker_hook,
        HubTestPoint::AfterPendingDeactCapturedBeforeReconcile,
    );
    let captured = std::cell::RefCell::new(None::<(u64, Vec<String>)>);
    match store.reconcile_lifecycle_with(&wait, || {
        captured.borrow_mut().take();
        if !shared.is_current_authority() {
            return None;
        }
        let valid_deact = valid_explicit_deactivations(&pending_deact);
        *captured.borrow_mut() = Some((gen, valid_deact));
        Some((pair.0.clone(), pending_deact.clone(), pair.1.clone()))
    }) {
        Ok(committed_deact) => {
            let committed_gen = captured.borrow_mut().take().map(|(g, _)| g);
            confirm_committed_lifecycle(shared, committed_gen, committed_deact);
            true
        }
        Err(MailboxError::PostCommit { .. }) => {
            if let Some((committed_gen, committed_deact)) = captured.borrow_mut().take() {
                confirm_committed_lifecycle(shared, Some(committed_gen), committed_deact);
                return true;
            }
            false
        }
        Err(err) => matches!(err, MailboxError::IncompatibleFormat { .. }),
    }
}

fn run_mail_job(
    shared: &HubShared,
    job: MailJob,
    #[cfg(test)] worker_hook: &Option<Arc<HubTestHook>>,
) {
    if job.call.gone.load(Ordering::Acquire) {
        return;
    }
    if !shared.is_current_authority() {
        let _ = job.reply.send(ControlResponse::err(
            job.id,
            "Forbidden: caller window is closed or superseded",
        ));
        return;
    }
    let cancel = CancelFlag::from_shared(Arc::clone(&job.call.gone));
    let Some(store_dir) = shared.store_dir.clone() else {
        let _ = job.reply.send(ControlResponse::err(
            job.id,
            "Forbidden: mailbox store root is unavailable without a trusted store file",
        ));
        return;
    };
    let store =
        match open_or_init_store_with_cancel(store_dir, &shared.channel, Some(cancel.clone())) {
            Ok(s) => s,
            Err(err) => {
                let _ = job
                    .reply
                    .send(ControlResponse::err(job.id, err.to_string()));
                return;
            }
        };
    let wait = LockWait::with_timeout(store.config().lock_timeout).with_cancel(cancel.clone());
    if !shared.is_current_authority() {
        let _ = job.reply.send(ControlResponse::err(
            job.id,
            "Forbidden: caller window is closed or superseded",
        ));
        return;
    }
    let captured = std::cell::RefCell::new(None::<(u64, Vec<String>)>);
    let committed_deact = match store.reconcile_lifecycle_with(&wait, || {
        captured.borrow_mut().take();
        let (gen, snap) = shared.current_lifecycle_snapshot_with_gen()?;
        let valid_deact = valid_explicit_deactivations(&snap.1);
        *captured.borrow_mut() = Some((gen, valid_deact));
        Some(snap)
    }) {
        Ok(list) => list,
        Err(err) => {
            if matches!(err, MailboxError::PostCommit { .. }) {
                if let Some((committed_gen, committed_deact)) = captured.borrow_mut().take() {
                    confirm_committed_lifecycle(shared, Some(committed_gen), committed_deact);
                }
            }
            let _ = job
                .reply
                .send(ControlResponse::err(job.id, err.to_string()));
            return;
        }
    };
    let committed_gen = captured.borrow_mut().take().map(|(g, _)| g);
    confirm_committed_lifecycle(shared, committed_gen, committed_deact);
    if job.call.gone.load(Ordering::Acquire) {
        return;
    }
    #[cfg(test)]
    fire_hub_hook(worker_hook, HubTestPoint::AfterReconcileBeforeMailRpc);
    struct HubAuthority<'a> {
        shared: &'a HubShared,
        job: &'a MailJob,
        observer: &'a crate::local_store::handle::CommitObserver<'a>,
    }

    impl CallerAuthority for HubAuthority<'_> {
        fn resolve_active_caller(&self) -> Result<ActiveTabContext, MailboxError> {
            self.shared.verify_same_generation(
                self.job.peer_cred.as_ref(),
                &self.job.expected_ctx,
                self.job.expected_gen,
            )
        }

        fn verify_send_target(&self) -> Result<Option<String>, MailboxError> {
            self.shared
                .verify_send_target(self.job.expected_target.as_ref())
        }

        fn is_recipient_closed(&self, profile_id: &str, tab_id: &str) -> Option<bool> {
            Some(
                self.shared
                    .is_recipient_closed(profile_id, tab_id)
                    .unwrap_or(true),
            )
        }

        fn commit_observer(&self) -> Option<&crate::local_store::handle::CommitObserver<'_>> {
            Some(self.observer)
        }
    }

    let before_commit = || job.call.begin();
    let on_committed = || job.call.mark_committed();
    let observer = crate::local_store::handle::CommitObserver {
        before_commit: &before_commit,
        on_committed: &on_committed,
    };
    let authority = HubAuthority {
        shared,
        job: &job,
        observer: &observer,
    };
    let response =
        match handle_mail_rpc(&store, &job.method, &job.params, &authority, Some(&cancel)) {
            Ok(val) => ControlResponse::ok(job.id, val),
            Err((msg, MailOutcome::Done)) => ControlResponse::ok(
                job.id,
                serde_json::json!({
                    "ok": false,
                    "outcome": "done",
                    "code": "post_commit_error",
                    "message": msg,
                }),
            ),
            Err((msg, MailOutcome::Unknown)) => {
                let mut resp = ControlResponse::err(job.id, msg);
                resp.outcome = Some(caller::Outcome::Unknown);
                resp
            }
            Err((msg, MailOutcome::NotDone)) => ControlResponse::err(job.id, msg),
        };
    let _ = job.reply.send(response);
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
pub(crate) mod tests {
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

    pub(crate) struct OwnedTempDir(PathBuf);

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
            LockTestPoint::AfterContendedFlockAcquired
                if !after_once.swap(true, Ordering::SeqCst) =>
            {
                let _ = after_tx.try_send(());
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

    #[test]
    fn hub_drop_without_mark_window_closed_releases_worker_and_arc() {
        let hub = LiveMailHub::new("hub-drop-channel".into(), None);
        let weak = Arc::downgrade(&hub);
        drop(hub);

        let deadline = std::time::Instant::now() + WAIT_LIMIT;
        while weak.upgrade().is_some() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            weak.upgrade().is_none(),
            "dropping LiveMailHub without mark_window_closed must break the Arc cycle and release the worker"
        );
    }

    #[test]
    fn closed_old_hub_waiting_on_lock_does_not_deactivate_new_window_profile_or_route() {
        let temp = OwnedTempDir::new("stale-hub-reconcile");
        let store = init_store_pair(&temp);

        // Simulate a newer window having registered a new profile and route in
        // the shared durable mailbox store before the old hub's reconcile runs.
        store
            .register_route("prof-new", "tab-new", "ws-new", "new-tab", Some(99))
            .expect("register new window profile and route");

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));
        let old_hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));
        old_hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "recipient".to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });

        let lock_path = store.config().dir.join("mail.lock");
        let lock_guard = FileLockGuard::lock_exclusive(&lock_path);

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        old_hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(1),
                method: "mail.send".into(),
                params: json!({
                    "to": "recipient",
                    "body": "synthetic-stale-hub-body",
                    "key": "stale-hub-1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });

        // Close the old window while `mail.lock` is held, then release the lock.
        old_hub.mark_window_closed();
        drop(lock_guard);

        let old_resp = reply_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("closed old hub worker must reply within timeout");
        assert!(
            !old_resp.ok,
            "closed old hub must refuse the queued send: {old_resp:?}"
        );

        let new_caller = crate::mailbox::CallerIdentity {
            channel: TEST_CHANNEL.to_owned(),
            profile_id: "prof-new".to_owned(),
            tab_id: "tab-new".to_owned(),
            kind: crate::mailbox::CallerKind::Tab,
        };
        let addrs = store
            .addresses(&new_caller)
            .expect("closed old hub must not deactivate prof-new or close tab-new");
        assert!(
            addrs
                .iter()
                .any(|a| a.tab_id == "tab-new" && a.state == crate::mailbox::RouteState::Open),
            "tab-new must remain open after old hub finishes: {addrs:?}"
        );
    }

    const FIXED_RECIPIENT_ID: &str = "00000000-0000-4000-8000-0000000000c3";
    const FIXED_RECIPIENT_NAME: &str = "fixed-target";

    fn make_sync_snapshot(tab_b_name: &str, tab_b_open: bool) -> LiveMailSnapshot {
        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: tab_b_name.to_owned(),
                    numeric_session_id: Some(20),
                    open: tab_b_open,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        }
    }

    fn tab_b_route_name(store: &MailboxStore) -> String {
        let caller = crate::mailbox::CallerIdentity {
            channel: TEST_CHANNEL.to_owned(),
            profile_id: TEST_PROFILE.to_owned(),
            tab_id: TAB_A.to_owned(),
            kind: crate::mailbox::CallerKind::Tab,
        };
        store
            .addresses(&caller)
            .expect("read addresses")
            .into_iter()
            .find(|a| a.tab_id == TAB_B)
            .map(|a| a.name)
            .expect("tab B route must exist")
    }

    #[test]
    fn overflow_sync_after_last_drain_persists_latest_route_without_extra_mail() {
        let temp = OwnedTempDir::new("overflow-lost-wake");
        let store = init_store_pair(&temp);
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                FIXED_RECIPIENT_NAME,
                Some(30),
            )
            .expect("register fixed recipient route");

        let (step0_tx, step0_rx) = mpsc::sync_channel::<()>(1);
        let step0_once = Arc::new(AtomicBool::new(false));
        let (empty_tx, empty_rx) = mpsc::sync_channel::<()>(1);
        let (resume_worker_tx, resume_worker_rx) = mpsc::sync_channel::<()>(1);
        let resume_worker_rx = Arc::new(Mutex::new(resume_worker_rx));
        let worker_jobs_done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_jobs_for_hook = Arc::clone(&worker_jobs_done);
        let resume_for_hook = Arc::clone(&resume_worker_rx);
        let expected_queued = 1 + MAIL_QUEUE_CAPACITY;

        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued if !step0_once.swap(true, Ordering::SeqCst) => {
                let _ = step0_tx.try_send(());
            }
            HubTestPoint::AfterWorkerJobBeforeDirtyCheck => {
                worker_jobs_for_hook.fetch_add(1, Ordering::SeqCst);
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv
                if worker_jobs_for_hook.load(Ordering::SeqCst) == expected_queued =>
            {
                let _ = empty_tx.try_send(());
                let rx = resume_for_hook
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                rx.recv_timeout(WAIT_LIMIT)
                    .expect("release worker after producer sets dirty");
            }
            _ => {}
        });
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));
        let _worker_guard = HubTestHookGuard::install(worker_hook);
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));

        // Hold `mail.lock` so the first sync job blocks inside the worker.
        let lock_path = store.config().dir.join("mail.lock");
        let lock_guard = FileLockGuard::lock_exclusive(&lock_path);

        // Item 0: wait until the worker actually dequeued it so all 64 slots are free.
        hub.update_snapshot(make_sync_snapshot("step-0", true));
        step0_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must dequeue step-0 before filling queue");

        // Fill all MAIL_QUEUE_CAPACITY queue slots: 1 real mail.send + (CAPACITY - 1) syncs.
        let (mail_reply_tx, mail_reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(99),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-overflow-body",
                    "key": "overflow-keep-1",
                }),
            },
            reply: mail_reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        for i in 1..MAIL_QUEUE_CAPACITY {
            hub.update_snapshot(make_sync_snapshot(&format!("queued-{i}"), true));
        }

        // Producer thread hits `TrySendError::Full` and pauses BEFORE setting `lifecycle_dirty`.
        let (full_tx, full_rx) = mpsc::sync_channel::<()>(1);
        let (go_dirty_tx, go_dirty_rx) = mpsc::sync_channel::<()>(1);
        let go_dirty_rx = Arc::new(Mutex::new(go_dirty_rx));
        let go_dirty_for_hook = Arc::clone(&go_dirty_rx);
        let producer_hook: Arc<HubTestHook> = Arc::new(move |pt| {
            if pt == HubTestPoint::AfterTrySendFullBeforeDirty {
                let _ = full_tx.try_send(());
                let rx = go_dirty_for_hook
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                rx.recv_timeout(WAIT_LIMIT)
                    .expect("release producer after worker checks dirty empty");
            }
        });
        let hub_for_producer = Arc::clone(&hub);
        let producer = thread::spawn(move || {
            let _guard = HubTestHookGuard::install(producer_hook);
            hub_for_producer.update_snapshot(make_sync_snapshot("final-latest", true));
        });

        full_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("producer must hit TrySendError::Full");

        // Release lock so worker drains the mail job and all queued syncs, then confirms
        // `take_dirty_lifecycle()` returned `None` right before returning to `rx.recv()`.
        drop(lock_guard);
        let mail_resp = mail_reply_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("queued mail.send must complete and never be dropped");
        assert!(mail_resp.ok, "queued mail.send must succeed: {mail_resp:?}");
        empty_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish all queued jobs and see empty dirty check");

        // Now release producer to set `lifecycle_dirty = true` AFTER the last empty check,
        // wait for producer to finish, and only then let the worker proceed to `rx.recv()`.
        go_dirty_tx.send(()).expect("resume producer");
        producer.join().expect("join producer");
        resume_worker_tx.send(()).expect("resume worker");

        let deadline = std::time::Instant::now() + WAIT_LIMIT;
        let mut observed = tab_b_route_name(&store);
        while observed != "final-latest" && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
            observed = tab_b_route_name(&store);
        }
        assert_eq!(
            observed, "final-latest",
            "overflowed latest route update must persist without an extra mail.* request"
        );
    }

    #[test]
    fn overflow_sync_does_not_regress_latest_route_with_older_queued_sync() {
        let temp = OwnedTempDir::new("overflow-no-regress");
        let store = init_store_pair(&temp);

        let (step0_tx, step0_rx) = mpsc::sync_channel::<()>(1);
        let step0_once = Arc::new(AtomicBool::new(false));
        let (drained_tx, drained_rx) = mpsc::sync_channel::<()>(1);
        let worker_jobs_done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_jobs_for_hook = Arc::clone(&worker_jobs_done);
        let expected_queued = 1 + MAIL_QUEUE_CAPACITY;

        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued if !step0_once.swap(true, Ordering::SeqCst) => {
                let _ = step0_tx.try_send(());
            }
            HubTestPoint::AfterWorkerJobBeforeDirtyCheck => {
                let done = worker_jobs_for_hook.fetch_add(1, Ordering::SeqCst) + 1;
                if done == expected_queued {
                    let _ = drained_tx.try_send(());
                }
            }
            _ => {}
        });
        let _worker_guard = HubTestHookGuard::install(worker_hook);
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));

        let lock_path = store.config().dir.join("mail.lock");
        let lock_guard = FileLockGuard::lock_exclusive(&lock_path);

        // Item 0: wait until dequeued so all 64 slots are free before filling.
        hub.update_snapshot(make_sync_snapshot("step-0", true));
        step0_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must dequeue step-0 before filling queue");
        // Fill all MAIL_QUEUE_CAPACITY queue slots with older snapshots.
        for i in 1..=MAIL_QUEUE_CAPACITY {
            hub.update_snapshot(make_sync_snapshot(&format!("old-{i}"), true));
        }
        // Overflow update sets `lifecycle_dirty = true` with the latest name.
        hub.update_snapshot(make_sync_snapshot("latest-final", true));

        drop(lock_guard);
        drained_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish all queued jobs");

        let deadline = std::time::Instant::now() + WAIT_LIMIT;
        let mut observed = tab_b_route_name(&store);
        while observed != "latest-final" && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
            observed = tab_b_route_name(&store);
        }
        assert_eq!(
            observed, "latest-final",
            "older queued sync jobs must not overwrite/regress the newer overflowed snapshot"
        );
    }

    #[test]
    fn recipient_closed_between_reconcile_and_send_tx_must_be_refused() {
        let temp = OwnedTempDir::new("target-closed-between-locks");
        let store = init_store_pair(&temp);
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                FIXED_RECIPIENT_NAME,
                Some(30),
            )
            .expect("register fixed recipient route");

        let (hook_tx, hook_rx) = mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let resume_for_hook = Arc::clone(&resume_rx);

        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| {
            if pt == HubTestPoint::AfterReconcileBeforeMailRpc {
                let _ = hook_tx.try_send(());
                let rx = resume_for_hook
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                rx.recv_timeout(WAIT_LIMIT)
                    .expect("resume worker after closing recipient");
            }
        });
        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));
        let _worker_guard = HubTestHookGuard::install(worker_hook);
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));

        let open_snapshot = LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        };
        hub.update_snapshot(open_snapshot);

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(201),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-stale-target-body",
                    "key": "target-race-1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });

        hook_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must pause between reconcile lock and mail.send tx lock");

        // Close recipient while caller TAB_A stays live, before mail.send acquires StoreLock.
        let closed_target_snapshot = LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: false,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        };
        hub.update_snapshot(closed_target_snapshot);
        resume_tx.send(()).expect("resume worker");

        let resp = reply_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("mail.send must reply within timeout");
        assert!(
            !resp.ok,
            "send to recipient closed between reconcile lock and send tx lock must be refused: {resp:?}"
        );
        assert!(
            list_sent_ids(&store).is_empty(),
            "refused send to closed recipient must not write any mail row"
        );
    }

    #[test]
    fn unchanged_recipient_after_reconcile_succeeds_with_single_row() {
        let temp = OwnedTempDir::new("target-unchanged-ok");
        let store = init_store_pair(&temp);
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                FIXED_RECIPIENT_NAME,
                Some(30),
            )
            .expect("register fixed recipient route");

        let (hook_tx, hook_rx) = mpsc::sync_channel::<()>(1);
        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| {
            if pt == HubTestPoint::AfterReconcileBeforeMailRpc {
                let _ = hook_tx.try_send(());
            }
        });
        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));
        let _worker_guard = HubTestHookGuard::install(worker_hook);
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));

        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(202),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-ok-target-body",
                    "key": "target-ok-1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });

        hook_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must pass AfterReconcileBeforeMailRpc");
        let resp = reply_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("mail.send must reply within timeout");
        assert!(resp.ok, "unchanged recipient send must succeed: {resp:?}");
        assert_eq!(list_sent_ids(&store).len(), 1);
    }

    #[test]
    fn caller_peer_replaced_while_ui_snapshot_stale_rejects_new_send_and_replay() {
        let temp = OwnedTempDir::new("peer-replaced-stale-ui");
        let store = init_store_pair(&temp);
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                FIXED_RECIPIENT_NAME,
                Some(30),
            )
            .expect("register fixed recipient route");

        let seed_auth = LiveCallerAuthority {
            resolve: || Ok(tab_a_context()),
        };
        let seed = handle_mail_rpc(
            &store,
            "mail.send",
            &json!({
                "to": FIXED_RECIPIENT_ID,
                "body": "synthetic-peer-seed",
                "key": "peer-replay-1",
            }),
            &seed_auth,
            None,
        )
        .expect("seed keyed send");
        let seed_id = seed["message_id"].as_str().expect("seed id").to_owned();
        assert_eq!(list_sent_ids(&store), vec![seed_id.clone()]);

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let replaced_peer_a = PeerCred {
            pid: 4242,
            sid: 9999,
            started_us: 1_700_000_005_000_000,
            leader_started_us: 1_700_000_005_000_000,
        };

        for (req_id, key, body) in [
            (301, "peer-new-1", "synthetic-peer-new"),
            (302, "peer-replay-1", "synthetic-peer-seed"),
        ] {
            let replaced = Arc::new(AtomicBool::new(false));
            let replaced_for_lookup = Arc::clone(&replaced);
            let lookup: Arc<PeerLookupHook> = Arc::new(move |pid| {
                if pid != 4242 {
                    return None;
                }
                if replaced_for_lookup.load(Ordering::SeqCst) {
                    Some(replaced_peer_a)
                } else {
                    Some(peer_a)
                }
            });
            let _lookup_guard = PeerLookupGuard::install(lookup);

            let (saw_orig_tx, saw_orig_rx) = mpsc::sync_channel::<()>(1);
            let (saw_replaced_tx, saw_replaced_rx) = mpsc::sync_channel::<()>(1);
            let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
            let resume_rx = Arc::new(Mutex::new(resume_rx));
            let resume_for_hook = Arc::clone(&resume_rx);
            let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| {
                if pt == HubTestPoint::AfterReconcileBeforeMailRpc {
                    let before =
                        PEER_LOOKUP_HOOK.with(|slot| slot.borrow().as_ref().and_then(|f| f(4242)));
                    assert_eq!(
                        before,
                        Some(peer_a),
                        "worker thread must observe original synthetic peer before replacement"
                    );
                    let _ = saw_orig_tx.try_send(());
                    let rx = resume_for_hook
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    rx.recv_timeout(WAIT_LIMIT)
                        .expect("resume worker after peer replacement");
                    let after =
                        PEER_LOOKUP_HOOK.with(|slot| slot.borrow().as_ref().and_then(|f| f(4242)));
                    assert_eq!(
                        after,
                        Some(replaced_peer_a),
                        "worker thread must observe replaced synthetic peer after swap"
                    );
                    let _ = saw_replaced_tx.try_send(());
                }
            });
            let _worker_guard = HubTestHookGuard::install(worker_hook);
            let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));

            hub.update_snapshot(LiveMailSnapshot {
                active_profiles: vec![TEST_PROFILE.to_owned()],
                routes: vec![
                    RouteSnapshot {
                        profile_id: TEST_PROFILE.to_owned(),
                        tab_id: TAB_A.to_owned(),
                        workspace: "ws-tx".to_owned(),
                        name: "sender".to_owned(),
                        numeric_session_id: Some(10),
                        open: true,
                    },
                    RouteSnapshot {
                        profile_id: TEST_PROFILE.to_owned(),
                        tab_id: FIXED_RECIPIENT_ID.to_owned(),
                        workspace: "ws-tx".to_owned(),
                        name: FIXED_RECIPIENT_NAME.to_owned(),
                        numeric_session_id: Some(30),
                        open: true,
                    },
                ],
                live_tabs: vec![(tab_a_context(), Some(pin_a))],
            });

            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            hub.enqueue(ControlEnvelope {
                request: crate::control::ControlRequest {
                    id: json!(req_id),
                    method: "mail.send".into(),
                    params: json!({
                        "to": FIXED_RECIPIENT_ID,
                        "body": body,
                        "key": key,
                    }),
                },
                reply: reply_tx,
                tty_client: None,
                peer_cred: Some(peer_a),
                call: Call::default(),
            });

            saw_orig_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("worker must confirm original synthetic peer before replacement");

            // Replace caller process identity while intentionally leaving UI snapshot stale.
            replaced.store(true, Ordering::SeqCst);
            resume_tx.send(()).expect("resume worker");
            saw_replaced_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("worker must confirm replaced synthetic peer before mail.send");

            let resp = reply_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("mail.send must reply within timeout");
            assert!(
                !resp.ok,
                "key '{key}' with replaced peer identity (stale UI snapshot) must be refused: {resp:?}"
            );
            assert_eq!(
                list_sent_ids(&store),
                vec![seed_id.clone()],
                "refused send/replay for key '{key}' must not mutate mail_messages"
            );
        }
    }

    #[test]
    fn recipient_renamed_between_reconcile_and_send_tx_refuses_old_name_and_hijack() {
        const HIJACK_ID: &str = "00000000-0000-4000-8000-0000000000d4";
        let temp = OwnedTempDir::new("target-renamed-hijack");
        let store = init_store_pair(&temp);
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                "worker",
                Some(30),
            )
            .expect("register original worker");
        store
            .register_route(TEST_PROFILE, HIJACK_ID, "ws-tx", "other", Some(40))
            .expect("register bystander tab");

        let (hook_tx, hook_rx) = mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let resume_for_hook = Arc::clone(&resume_rx);
        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| {
            if pt == HubTestPoint::AfterReconcileBeforeMailRpc {
                let _ = hook_tx.try_send(());
                let rx = resume_for_hook
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                rx.recv_timeout(WAIT_LIMIT)
                    .expect("resume worker after rename/hijack");
            }
        });
        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));
        let _worker_guard = HubTestHookGuard::install(worker_hook);
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));

        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "worker".to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: HIJACK_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "other".to_owned(),
                    numeric_session_id: Some(40),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(303),
                method: "mail.send".into(),
                params: json!({
                    "to": "worker",
                    "body": "synthetic-rename-hijack-body",
                    "key": "rename-hijack-1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });

        hook_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must pause between reconcile lock and mail.send tx lock");

        // Rename original recipient away and give the old name "worker" to a different tab.
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "worker-renamed".to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: HIJACK_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "worker".to_owned(),
                    numeric_session_id: Some(40),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });
        resume_tx.send(()).expect("resume worker");

        let resp = reply_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("mail.send must reply within timeout");
        assert!(
            !resp.ok,
            "send to old name 'worker' after rename/hijack must be refused: {resp:?}"
        );
        assert!(
            list_sent_ids(&store).is_empty(),
            "refused send after rename/hijack must not deliver to either old or new tab"
        );
    }

    #[test]
    fn send_aba_rename_and_ambiguous_enqueue_must_not_redirect_to_wrong_tab() {
        const TAB_C_ID: &str = "00000000-0000-4000-8000-0000000000e5";
        let temp = OwnedTempDir::new("aba-rename-ambiguous");
        let store = init_store_pair(&temp);
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                "worker",
                Some(30),
            )
            .expect("register B");
        store
            .register_route(TEST_PROFILE, TAB_C_ID, "ws-tx", "other", Some(40))
            .expect("register C");

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));

        let snap_worker_b = || LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "worker".to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_C_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "other".to_owned(),
                    numeric_session_id: Some(40),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        };
        let snap_worker_c = || LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "other".to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_C_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "worker".to_owned(),
                    numeric_session_id: Some(40),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        };

        // Case 1: Enqueue resolves "worker" -> B. While waiting on mail.lock, first
        // reconcile sees "worker" -> C and persists that into DB. At
        // AfterReconcileBeforeMailRpc, snapshot switches back to "worker" -> B.
        // send must NOT verify B in memory yet deliver to C from stale DB!
        let (step0_tx, step0_rx) = mpsc::sync_channel::<()>(1);
        let step0_once = Arc::new(AtomicBool::new(false));
        let (reconcile_tx, reconcile_rx) = mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let resume_for_hook = Arc::clone(&resume_rx);
        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued if !step0_once.swap(true, Ordering::SeqCst) => {
                let _ = step0_tx.try_send(());
            }
            HubTestPoint::AfterReconcileBeforeMailRpc => {
                let _ = reconcile_tx.try_send(());
                let rx = resume_for_hook
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                rx.recv_timeout(WAIT_LIMIT)
                    .expect("resume worker after ABA swap back");
            }
            _ => {}
        });
        let _worker_guard = HubTestHookGuard::install(worker_hook);
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));

        let lock_path = store.config().dir.join("mail.lock");
        let lock_guard = FileLockGuard::lock_exclusive(&lock_path);

        hub.update_snapshot(snap_worker_b());
        step0_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must dequeue initial sync");

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(401),
                method: "mail.send".into(),
                params: json!({
                    "to": "worker",
                    "body": "synthetic-aba-body",
                    "key": "aba-send-1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });

        // Before first reconcile runs, flip "worker" to C so DB gets worker=C.
        hub.update_snapshot(snap_worker_c());
        drop(lock_guard);

        reconcile_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must pause after reconciling worker=C");
        // Flip memory snapshot back to worker=B before mail.send acquires lock #2.
        hub.update_snapshot(snap_worker_b());
        resume_tx.send(()).expect("resume worker");

        let resp = reply_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("ABA mail.send must reply");
        if resp.ok {
            let to_tab_id = resp.result.as_ref().and_then(|v| v["to_tab_id"].as_str());
            assert_eq!(
                to_tab_id,
                Some(FIXED_RECIPIENT_ID),
                "ABA send must never verify B in memory yet deliver to C from DB: {resp:?}"
            );
        }
    }

    #[test]
    fn ambiguous_target_at_enqueue_must_not_deliver_after_disambiguation() {
        const TAB_C_ID: &str = "00000000-0000-4000-8000-0000000000e5";
        let temp = OwnedTempDir::new("ambiguous-enqueue");
        let store = init_store_pair(&temp);
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                "worker",
                Some(30),
            )
            .expect("register B");
        store
            .register_route(TEST_PROFILE, TAB_C_ID, "ws-tx", "worker", Some(40))
            .expect("register C with same name");

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));

        let lock_path = store.config().dir.join("mail.lock");
        let lock_guard = FileLockGuard::lock_exclusive(&lock_path);
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "worker".to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_C_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "worker".to_owned(),
                    numeric_session_id: Some(40),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });

        let (amb_tx, amb_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(402),
                method: "mail.send".into(),
                params: json!({
                    "to": "worker",
                    "body": "synthetic-amb-body",
                    "key": "amb-send-1",
                }),
            },
            reply: amb_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });

        // Disambiguate after enqueue by renaming C away before lock is released.
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "worker".to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_C_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "other".to_owned(),
                    numeric_session_id: Some(40),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });
        drop(lock_guard);

        let amb_resp = amb_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("ambiguous mail.send must reply");
        assert!(
            !amb_resp.ok,
            "target that was ambiguous at enqueue must not silently deliver after becoming unique: {amb_resp:?}"
        );
    }

    #[test]
    fn keyed_send_replay_after_recipient_closed_renamed_or_removed_returns_original_id() {
        const REUSE_ID: &str = "00000000-0000-4000-8000-0000000000f6";
        let temp = OwnedTempDir::new("replay-target-changed");
        let store = init_store_pair(&temp);
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                "worker",
                Some(30),
            )
            .expect("register B");
        store
            .register_route(TEST_PROFILE, REUSE_ID, "ws-tx", "other", Some(40))
            .expect("register reuse tab");

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));

        let open_snap = LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "worker".to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: REUSE_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "other".to_owned(),
                    numeric_session_id: Some(40),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        };
        hub.update_snapshot(open_snap);

        let (seed_tx, seed_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(501),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-replay-contract",
                    "key": "replay-stable-1",
                }),
            },
            reply: seed_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let seed_resp = seed_rx.recv_timeout(WAIT_LIMIT).expect("seed reply");
        assert!(seed_resp.ok, "seed send must succeed: {seed_resp:?}");
        let orig_id = seed_resp
            .result
            .as_ref()
            .and_then(|v| v["message_id"].as_str())
            .expect("original message_id")
            .to_owned();

        // Mark B closed, renamed, and reuse old name "worker" on REUSE_ID.
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "worker-closed".to_owned(),
                    numeric_session_id: Some(30),
                    open: false,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: REUSE_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "worker".to_owned(),
                    numeric_session_id: Some(40),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });

        // Identical key/body replay MUST return original message_id with deduplicated=true.
        let (rep_tx, rep_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(502),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-replay-contract",
                    "key": "replay-stable-1",
                }),
            },
            reply: rep_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let rep_resp = rep_rx.recv_timeout(WAIT_LIMIT).expect("replay reply");
        assert!(
            rep_resp.ok,
            "matching idempotent send replay must succeed even after target closed/renamed: {rep_resp:?}"
        );
        let rep_val = rep_resp.result.expect("replay result");
        assert_eq!(rep_val["message_id"].as_str(), Some(orig_id.as_str()));
        assert_eq!(rep_val["deduplicated"], json!(true));
        assert_eq!(list_sent_ids(&store), vec![orig_id.clone()]);

        // Mismatched fingerprint with same key MUST still fail with Conflict.
        let (bad_tx, bad_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(503),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-different-body",
                    "key": "replay-stable-1",
                }),
            },
            reply: bad_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let bad_resp = bad_rx.recv_timeout(WAIT_LIMIT).expect("mismatch reply");
        assert!(
            !bad_resp.ok,
            "mismatched fingerprint replay must fail: {bad_resp:?}"
        );
        assert_eq!(list_sent_ids(&store), vec![orig_id]);
    }

    #[test]
    fn reply_after_sender_closed_or_reopened_reflects_actual_tx_state() {
        let temp = OwnedTempDir::new("reply-state-recheck");
        let store = init_store_pair(&temp);

        let pin_b = SpawnPin {
            leader_pid: 5252,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_b = PeerCred {
            pid: 5252,
            sid: 5252,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_b.pid).then_some(peer_b)));

        let tab_b_ctx = || ActiveTabContext {
            channel: TEST_CHANNEL.to_owned(),
            profile_id: TEST_PROFILE.to_owned(),
            tab_id: TAB_B.to_owned(),
            workspace: "ws-tx".to_owned(),
            name: "recipient".to_owned(),
            numeric_session_id: Some(20),
            open: true,
            temporary_tty: false,
        };

        // A sends to B, and B reads the letter so B can reply.
        let auth_a = LiveCallerAuthority {
            resolve: || Ok(tab_a_context()),
        };
        let sent = handle_mail_rpc(
            &store,
            "mail.send",
            &json!({ "to": "recipient", "body": "synthetic-orig", "wants_answer": true }),
            &auth_a,
            None,
        )
        .expect("A send to B");
        let orig_id = sent["message_id"].as_str().expect("orig id").to_owned();
        let auth_b = LiveCallerAuthority {
            resolve: || Ok(tab_b_ctx()),
        };
        handle_mail_rpc(&store, "mail.read", &json!({ "limit": 10 }), &auth_b, None)
            .expect("B read letter");

        let make_snap = |tab_a_open: bool| LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: tab_a_open,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "recipient".to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_b_ctx(), Some(pin_b))],
        };

        // Case 1: Reconcile sees A open, then at AfterReconcileBeforeMailRpc A closes.
        // Reply must still succeed to TAB_A and report recipient_closed == true.
        let (hook_tx, hook_rx) = mpsc::sync_channel::<()>(1);
        let hook_once = Arc::new(AtomicBool::new(false));
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let resume_for_hook = Arc::clone(&resume_rx);
        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| {
            if pt == HubTestPoint::AfterReconcileBeforeMailRpc
                && !hook_once.swap(true, Ordering::SeqCst)
            {
                let _ = hook_tx.try_send(());
                let rx = resume_for_hook
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                rx.recv_timeout(WAIT_LIMIT)
                    .expect("resume worker after closing A");
            }
        });
        let _worker_guard = HubTestHookGuard::install(worker_hook);
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));
        hub.update_snapshot(make_snap(true));

        let (rep_tx, rep_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(601),
                method: "mail.reply".into(),
                params: json!({
                    "reply_to_id": orig_id,
                    "body": "synthetic-reply-1",
                    "key": "reply-state-1",
                }),
            },
            reply: rep_tx,
            tty_client: None,
            peer_cred: Some(peer_b),
            call: Call::default(),
        });
        hook_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must pause before reply tx");
        hub.update_snapshot(make_snap(false));
        resume_tx.send(()).expect("resume worker");

        let rep = rep_rx.recv_timeout(WAIT_LIMIT).expect("reply result");
        assert!(rep.ok, "reply to closed sender must succeed: {rep:?}");
        let val = rep.result.expect("reply payload");
        assert_eq!(val["to_tab_id"].as_str(), Some(TAB_A));
        assert_eq!(
            val["recipient_closed"],
            json!(true),
            "recipient_closed must reflect actual tx-time closed state: {val}"
        );
        let reply_id = val["message_id"].as_str().expect("reply id").to_owned();

        // Same-key retry must still return single original reply_id.
        let (retry_tx, retry_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(602),
                method: "mail.reply".into(),
                params: json!({
                    "reply_to_id": orig_id,
                    "body": "synthetic-reply-1",
                    "key": "reply-state-1",
                }),
            },
            reply: retry_tx,
            tty_client: None,
            peer_cred: Some(peer_b),
            call: Call::default(),
        });
        let retry = retry_rx.recv_timeout(WAIT_LIMIT).expect("retry reply");
        assert!(retry.ok, "same-key reply retry must succeed: {retry:?}");
        let retry_val = retry.result.expect("retry payload");
        assert_eq!(retry_val["message_id"].as_str(), Some(reply_id.as_str()));
        assert_eq!(retry_val["deduplicated"], json!(true));
    }

    #[test]
    fn transient_profile_absence_in_snapshot_must_not_permanently_deactivate_profile() {
        const PROF_B: &str = "prof-tx-b";
        const TAB_B1: &str = "00000000-0000-4000-8000-0000000000b1";
        const TAB_B2: &str = "00000000-0000-4000-8000-0000000000b2";

        let temp = OwnedTempDir::new("transient-profile-absence");
        let store = init_store_pair(&temp);
        store
            .register_route(PROF_B, TAB_B1, "ws-b", "b-sender", Some(50))
            .expect("register B1");
        store
            .register_route(PROF_B, TAB_B2, "ws-b", "b-recv", Some(60))
            .expect("register B2");

        let auth_b1 = LiveCallerAuthority {
            resolve: || {
                Ok(ActiveTabContext {
                    channel: TEST_CHANNEL.to_owned(),
                    profile_id: PROF_B.to_owned(),
                    tab_id: TAB_B1.to_owned(),
                    workspace: "ws-b".to_owned(),
                    name: "b-sender".to_owned(),
                    numeric_session_id: Some(50),
                    open: true,
                    temporary_tty: false,
                })
            },
        };
        let seeded_b = handle_mail_rpc(
            &store,
            "mail.send",
            &json!({ "to": TAB_B2, "body": "synthetic-prof-b-secret", "key": "pb-seed-1" }),
            &auth_b1,
            None,
        )
        .expect("seed Profile B letter");
        let b_msg_id = seeded_b["message_id"]
            .as_str()
            .expect("b message_id")
            .to_owned();

        let (sync_done_tx, sync_done_rx) = mpsc::sync_channel::<()>(4);
        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| {
            if pt == HubTestPoint::AfterDirtyCheckEmptyBeforeRecv {
                let _ = sync_done_tx.try_send(());
            }
        });
        let _worker_guard = HubTestHookGuard::install(worker_hook);
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));

        // Transient snapshot containing ONLY Profile A (NO explicit profile removal of B).
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "recipient".to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
            ],
            live_tabs: vec![],
        });
        sync_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("partial sync must finish");

        // Snapshot later shows BOTH Profile A and Profile B again.
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned(), PROF_B.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "recipient".to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: PROF_B.to_owned(),
                    tab_id: TAB_B1.to_owned(),
                    workspace: "ws-b".to_owned(),
                    name: "b-sender".to_owned(),
                    numeric_session_id: Some(50),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: PROF_B.to_owned(),
                    tab_id: TAB_B2.to_owned(),
                    workspace: "ws-b".to_owned(),
                    name: "b-recv".to_owned(),
                    numeric_session_id: Some(60),
                    open: true,
                },
            ],
            live_tabs: vec![],
        });
        sync_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("restored sync must finish");

        // Profile B must still be able to see its own letter after transient absence.
        let b_list = handle_mail_rpc(
            &store,
            "mail.list",
            &json!({ "sent": true, "limit": 10 }),
            &auth_b1,
            None,
        )
        .expect("transient snapshot absence must NOT permanently deactivate Profile B");
        assert!(
            b_list["letters"]
                .as_array()
                .expect("letters array")
                .iter()
                .any(|l| l["message_id"].as_str() == Some(b_msg_id.as_str())),
            "Profile B must still see its own letter: {b_list}"
        );

        // Profile A must never see Profile B's letter.
        let auth_a = LiveCallerAuthority {
            resolve: || Ok(tab_a_context()),
        };
        let a_status = handle_mail_rpc(
            &store,
            "mail.status",
            &json!({ "message_id": b_msg_id }),
            &auth_a,
            None,
        );
        assert!(a_status.is_err(), "Profile A must not see Profile B letter");
    }

    #[test]
    fn explicit_profile_deactivation_stays_closed_against_stale_snapshot() {
        const PROF_B: &str = "prof-tx-del";
        const TAB_B1: &str = "00000000-0000-4000-8000-0000000000b3";

        let temp = OwnedTempDir::new("explicit-profile-deactivate");
        let store = init_store_pair(&temp);
        store
            .register_route(PROF_B, TAB_B1, "ws-b", "b-tab", Some(51))
            .expect("register B1");

        // Explicit removal deactivates PROF_B permanently.
        store
            .deactivate_profile(PROF_B)
            .expect("explicitly deactivate PROF_B");

        // Stale snapshot still containing PROF_B must never resurrect it.
        let wait = LockWait::with_timeout(WAIT_LIMIT);
        store
            .reconcile_lifecycle_with(&wait, || {
                Some((
                    vec![TEST_PROFILE.to_owned(), PROF_B.to_owned()],
                    Vec::new(),
                    vec![LifecycleRoute {
                        profile_id: PROF_B.to_owned(),
                        tab_id: TAB_B1.to_owned(),
                        workspace: "ws-b".to_owned(),
                        name: "b-tab".to_owned(),
                        numeric_session_id: Some(51),
                        open: true,
                    }],
                ))
            })
            .expect("reconcile stale snapshot");

        let caller_b = crate::mailbox::CallerIdentity {
            channel: TEST_CHANNEL.to_owned(),
            profile_id: PROF_B.to_owned(),
            tab_id: TAB_B1.to_owned(),
            kind: crate::mailbox::CallerKind::Tab,
        };
        let err = store
            .addresses(&caller_b)
            .expect_err("explicitly deactivated profile must stay inactive");
        assert!(
            matches!(err, MailboxError::Forbidden { .. }),
            "expected Forbidden for deactivated profile, got: {err:?}"
        );
    }

    #[test]
    fn workspace_name_exact_match_precedence() {
        const LITERAL_WS_NAME_ID: &str = "00000000-0000-4000-8000-0000000000c5";
        const SCOPED_ID: &str = "00000000-0000-4000-8000-0000000000c6";

        let temp = OwnedTempDir::new("ws-name-exact-precedence");
        let store = init_store_pair(&temp);
        store
            .register_route(
                TEST_PROFILE,
                LITERAL_WS_NAME_ID,
                "other",
                "ws-1:worker",
                Some(70),
            )
            .expect("register literal exact name");
        store
            .register_route(TEST_PROFILE, SCOPED_ID, "ws-1", "worker", Some(71))
            .expect("register scoped workspace:name");

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: LITERAL_WS_NAME_ID.to_owned(),
                    workspace: "other".to_owned(),
                    name: "ws-1:worker".to_owned(),
                    numeric_session_id: Some(70),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: SCOPED_ID.to_owned(),
                    workspace: "ws-1".to_owned(),
                    name: "worker".to_owned(),
                    numeric_session_id: Some(71),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });

        let (tx, rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(701),
                method: "mail.send".into(),
                params: json!({
                    "to": "ws-1:worker",
                    "body": "synthetic-exact-precedence",
                    "key": "ws-exact-1",
                }),
            },
            reply: tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let resp = rx.recv_timeout(WAIT_LIMIT).expect("exact precedence reply");
        assert!(resp.ok, "exact name match must succeed: {resp:?}");
        assert_eq!(
            resp.result.as_ref().and_then(|v| v["to_tab_id"].as_str()),
            Some(LITERAL_WS_NAME_ID),
            "exact full name must take precedence over workspace:name"
        );
    }

    #[test]
    fn reply_after_sender_reopened_reflects_open_state_and_deduplicates() {
        let temp = OwnedTempDir::new("reply-reopened-control");
        let store = init_store_pair(&temp);

        let pin_b = SpawnPin {
            leader_pid: 5252,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_b = PeerCred {
            pid: 5252,
            sid: 5252,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_b.pid).then_some(peer_b)));

        let tab_b_ctx = || ActiveTabContext {
            channel: TEST_CHANNEL.to_owned(),
            profile_id: TEST_PROFILE.to_owned(),
            tab_id: TAB_B.to_owned(),
            workspace: "ws-tx".to_owned(),
            name: "recipient".to_owned(),
            numeric_session_id: Some(20),
            open: true,
            temporary_tty: false,
        };

        let auth_a = LiveCallerAuthority {
            resolve: || Ok(tab_a_context()),
        };
        let sent = handle_mail_rpc(
            &store,
            "mail.send",
            &json!({ "to": "recipient", "body": "synthetic-reopen-orig", "wants_answer": true }),
            &auth_a,
            None,
        )
        .expect("A send to B");
        let orig_id = sent["message_id"].as_str().expect("orig id").to_owned();
        let auth_b = LiveCallerAuthority {
            resolve: || Ok(tab_b_ctx()),
        };
        handle_mail_rpc(&store, "mail.read", &json!({ "limit": 10 }), &auth_b, None)
            .expect("B read letter");

        let make_snap = |tab_a_open: bool| LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: tab_a_open,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "recipient".to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_b_ctx(), Some(pin_b))],
        };

        let (hook_tx, hook_rx) = mpsc::sync_channel::<()>(1);
        let hook_once = Arc::new(AtomicBool::new(false));
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let resume_for_hook = Arc::clone(&resume_rx);
        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| {
            if pt == HubTestPoint::AfterReconcileBeforeMailRpc
                && !hook_once.swap(true, Ordering::SeqCst)
            {
                let _ = hook_tx.try_send(());
                let rx = resume_for_hook
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                rx.recv_timeout(WAIT_LIMIT)
                    .expect("resume worker after reopening A");
            }
        });
        let _worker_guard = HubTestHookGuard::install(worker_hook);
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));

        // Start with original sender A closed.
        hub.update_snapshot(make_snap(false));

        let (rep_tx, rep_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(702),
                method: "mail.reply".into(),
                params: json!({
                    "reply_to_id": orig_id,
                    "body": "synthetic-reopen-reply",
                    "key": "reply-reopen-1",
                }),
            },
            reply: rep_tx,
            tty_client: None,
            peer_cred: Some(peer_b),
            call: Call::default(),
        });
        hook_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must pause before reply tx");
        // Reopen A with original TAB_A before the reply transaction runs.
        hub.update_snapshot(make_snap(true));
        resume_tx.send(()).expect("resume worker");

        let rep = rep_rx.recv_timeout(WAIT_LIMIT).expect("reply result");
        assert!(rep.ok, "reply after reopening A must succeed: {rep:?}");
        let val = rep.result.expect("reply payload");
        assert_eq!(val["to_tab_id"].as_str(), Some(TAB_A));
        assert_eq!(
            val["recipient_closed"],
            json!(false),
            "recipient_closed must reflect actual tx-time reopened state: {val}"
        );
        let reply_id = val["message_id"].as_str().expect("reply id").to_owned();

        // Same-key reply retry must return original reply_id without duplicating.
        let (retry_tx, retry_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(703),
                method: "mail.reply".into(),
                params: json!({
                    "reply_to_id": orig_id,
                    "body": "synthetic-reopen-reply",
                    "key": "reply-reopen-1",
                }),
            },
            reply: retry_tx,
            tty_client: None,
            peer_cred: Some(peer_b),
            call: Call::default(),
        });
        let retry = retry_rx.recv_timeout(WAIT_LIMIT).expect("retry reply");
        assert!(retry.ok, "same-key reply retry must succeed: {retry:?}");
        let retry_val = retry.result.expect("retry payload");
        assert_eq!(retry_val["message_id"].as_str(), Some(reply_id.as_str()));
        assert_eq!(retry_val["deduplicated"], json!(true));
    }

    #[test]
    fn ambiguous_same_profile_send_returns_ambiguous_target_with_scoped_candidates() {
        const TAB_B1: &str = "00000000-0000-4000-8000-0000000000d1";
        const TAB_B2: &str = "00000000-0000-4000-8000-0000000000d2";
        const TAB_B_CLOSED: &str = "00000000-0000-4000-8000-0000000000d3";
        const OTHER_PROF: &str = "prof-other-iso";
        const OTHER_TAB: &str = "00000000-0000-4000-8000-0000000000d9";

        let temp = OwnedTempDir::new("ambiguous-candidates");
        let store = init_store_pair(&temp);
        store
            .register_route(TEST_PROFILE, TAB_B1, "ws-1", "dup", Some(31))
            .expect("register B1");
        store
            .register_route(TEST_PROFILE, TAB_B2, "ws-2", "dup", Some(32))
            .expect("register B2");
        store
            .register_route(TEST_PROFILE, TAB_B_CLOSED, "ws-1", "solo", Some(33))
            .expect("register closed historical solo");
        store
            .close_route(TEST_PROFILE, TAB_B_CLOSED)
            .expect("close historical solo");
        store
            .register_route(OTHER_PROF, OTHER_TAB, "ws-other", "dup", Some(91))
            .expect("register other profile dup");

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned(), OTHER_PROF.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B1.to_owned(),
                    workspace: "ws-1".to_owned(),
                    name: "dup".to_owned(),
                    numeric_session_id: Some(31),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B2.to_owned(),
                    workspace: "ws-2".to_owned(),
                    name: "dup".to_owned(),
                    numeric_session_id: Some(32),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B_CLOSED.to_owned(),
                    workspace: "ws-1".to_owned(),
                    name: "solo".to_owned(),
                    numeric_session_id: Some(33),
                    open: false,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "solo".to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: OTHER_PROF.to_owned(),
                    tab_id: OTHER_TAB.to_owned(),
                    workspace: "ws-other".to_owned(),
                    name: "dup".to_owned(),
                    numeric_session_id: Some(91),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });

        // 1. Ambiguous open name must report AmbiguousTarget + same-profile candidates only (0 rows).
        let (tx, rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(801),
                method: "mail.send".into(),
                params: json!({
                    "to": "dup",
                    "body": "synthetic-amb-cand",
                    "key": "amb-cand-1",
                }),
            },
            reply: tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let resp = rx.recv_timeout(WAIT_LIMIT).expect("ambiguous reply");
        assert!(!resp.ok, "ambiguous send must fail: {resp:?}");
        let err_text = resp.error.unwrap_or_default();
        assert!(
            err_text.to_ascii_lowercase().contains("ambiguous"),
            "expected AmbiguousTarget error, got: {err_text}"
        );
        assert!(
            err_text.contains(TAB_B1) && err_text.contains(TAB_B2),
            "expected same-profile open candidates in error, got: {err_text}"
        );
        assert!(
            !err_text.contains(OTHER_TAB) && !err_text.contains(OTHER_PROF),
            "must never leak other-profile candidates: {err_text}"
        );
        assert!(
            list_sent_ids(&store).is_empty(),
            "ambiguous send must store zero rows"
        );

        // 2. Closed historical tab with same name "solo" must not block open TAB_B.
        let (solo_tx, solo_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(802),
                method: "mail.send".into(),
                params: json!({
                    "to": "solo",
                    "body": "synthetic-solo-ok",
                    "key": "solo-ok-1",
                }),
            },
            reply: solo_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let solo_resp = solo_rx.recv_timeout(WAIT_LIMIT).expect("solo reply");
        assert!(
            solo_resp.ok,
            "closed historical same-name tab must not compete with open target: {solo_resp:?}"
        );
        assert_eq!(
            solo_resp
                .result
                .as_ref()
                .and_then(|v| v["to_tab_id"].as_str()),
            Some(TAB_B)
        );

        // 3. Closed UUID must still be refused.
        let (closed_tx, closed_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(803),
                method: "mail.send".into(),
                params: json!({
                    "to": TAB_B_CLOSED,
                    "body": "synthetic-closed-uuid",
                    "key": "closed-uuid-1",
                }),
            },
            reply: closed_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let closed_resp = closed_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("closed uuid reply");
        assert!(
            !closed_resp.ok,
            "send to closed UUID must be refused: {closed_resp:?}"
        );

        // 4. Scoped workspace:name resolves uniquely.
        let (ws_tx, ws_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(804),
                method: "mail.send".into(),
                params: json!({
                    "to": "ws-2:dup",
                    "body": "synthetic-ws-scoped",
                    "key": "ws-scoped-1",
                }),
            },
            reply: ws_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let ws_resp = ws_rx.recv_timeout(WAIT_LIMIT).expect("ws:name reply");
        assert!(
            ws_resp.ok,
            "workspace:name should resolve uniquely when no exact full name matches: {ws_resp:?}"
        );
        assert_eq!(
            ws_resp
                .result
                .as_ref()
                .and_then(|v| v["to_tab_id"].as_str()),
            Some(TAB_B2)
        );
    }

    #[test]
    fn pinned_non_uuid_tab_id_never_redirects_to_tab_with_matching_name() {
        const LOOKALIKE_ID: &str = "00000000-0000-4000-8000-0000000000f9";
        let temp = OwnedTempDir::new("pinned-id-only");
        let store = init_store_pair(&temp);
        store
            .register_route(TEST_PROFILE, LOOKALIKE_ID, "ws-tx", TAB_B, Some(88))
            .expect("register lookalike tab literally named tab-tx-b");

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));
        let hub = LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()));
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "real-recipient".to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: LOOKALIKE_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: TAB_B.to_owned(),
                    numeric_session_id: Some(88),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });

        let (tx, rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(901),
                method: "mail.send".into(),
                params: json!({
                    "to": "real-recipient",
                    "body": "synthetic-id-only-body",
                    "key": "pinned-id-only-1",
                }),
            },
            reply: tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let resp = rx.recv_timeout(WAIT_LIMIT).expect("pinned id-only reply");
        assert!(resp.ok, "send to real-recipient must succeed: {resp:?}");
        let val = resp.result.expect("result payload");
        assert_eq!(
            val["to_tab_id"].as_str(),
            Some(TAB_B),
            "pinned TAB_B must NEVER redirect to lookalike tab named 'tab-tx-b'"
        );
        assert_eq!(val["to_name_snapshot"].as_str(), Some("real-recipient"));
    }

    #[test]
    fn superseded_hub_must_not_ack_pending_deactivation_when_snapshot_is_none() {
        const PROF_B: &str = "prof-deact-race";
        const TAB_B1: &str = "00000000-0000-4000-8000-0000000000e1";

        let temp = OwnedTempDir::new("deact-superseded-ack");
        let store = init_store_pair(&temp);
        store
            .register_route(PROF_B, TAB_B1, "ws-b", "b-tab", Some(55))
            .expect("register PROF_B");

        // Pre-register the exact same Arc<MailboxStore> so old_hub's worker does
        // not block in `open_existing` before reaching AfterPendingDeactCapturedBeforeReconcile.
        struct RegistryGuard(PathBuf);
        impl Drop for RegistryGuard {
            fn drop(&mut self) {
                store_registry()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&self.0);
            }
        }
        let store_dir = store.config().dir.clone();
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(store_dir.clone(), Arc::clone(&store));
        let _reg_guard = RegistryGuard(store_dir.clone());
        let warmed = open_or_init_store(store_dir, TEST_CHANNEL).expect("warm registry lookup");
        assert!(
            Arc::ptr_eq(&warmed, &store),
            "registry must return the exact pre-registered store handle"
        );

        let (old_cap_tx, old_cap_rx) = mpsc::sync_channel::<()>(1);
        let (old_done_tx, old_done_rx) = mpsc::sync_channel::<()>(1);
        let old_cap_once = Arc::new(AtomicBool::new(false));
        let old_hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::AfterPendingDeactCapturedBeforeReconcile
                if !old_cap_once.swap(true, Ordering::SeqCst) =>
            {
                let _ = old_cap_tx.try_send(());
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = old_done_tx.try_send(());
            }
            _ => {}
        });

        let old_hub = {
            let _old_guard = HubTestHookGuard::install(old_hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()))
        };

        // Hold mail.lock so old_hub captures pending_deact and then waits on the lock.
        let lock_path = store.config().dir.join("mail.lock");
        let lock_guard = FileLockGuard::lock_exclusive(&lock_path);

        old_hub.deactivate_profile(PROF_B);
        old_cap_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("old hub worker must capture pending_deact before takeover");

        // A new hub takes over the exact same root before old_hub acquires mail.lock.
        let (new_done_tx, new_done_rx) = mpsc::sync_channel::<()>(2);
        let new_hook: Arc<HubTestHook> = Arc::new(move |pt| {
            if pt == HubTestPoint::AfterDirtyCheckEmptyBeforeRecv {
                let _ = new_done_tx.try_send(());
            }
        });
        let new_hub = {
            let _new_guard = HubTestHookGuard::install(new_hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(store.config().dir.clone()))
        };

        // Release mail.lock so old_hub's reconcile runs with snapshot() == None (returns Ok(false)).
        drop(lock_guard);
        old_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("old hub worker must finish its skipped reconcile");

        // Now new_hub sends a stale snapshot still containing PROF_B.
        // Because old_hub never wrote PROF_B's deactivation, it must NOT have acked it.
        new_hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned(), PROF_B.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: PROF_B.to_owned(),
                    tab_id: TAB_B1.to_owned(),
                    workspace: "ws-b".to_owned(),
                    name: "b-tab".to_owned(),
                    numeric_session_id: Some(55),
                    open: true,
                },
            ],
            live_tabs: vec![],
        });
        new_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("new hub worker must finish reconciling stale snapshot");

        let caller_b = crate::mailbox::CallerIdentity {
            channel: TEST_CHANNEL.to_owned(),
            profile_id: PROF_B.to_owned(),
            tab_id: TAB_B1.to_owned(),
            kind: crate::mailbox::CallerKind::Tab,
        };
        let err = store.addresses(&caller_b).expect_err(
            "superseded old_hub must not ack pending deactivation when snapshot() returned None",
        );
        assert!(
            matches!(err, MailboxError::Forbidden { .. }),
            "expected Forbidden for explicitly removed PROF_B, got: {err:?}"
        );
    }

    #[test]
    fn explicit_deactivation_retries_after_two_tx_failures_without_new_event() {
        const PROF_B: &str = "prof-deact-retry";
        const TAB_B1: &str = "00000000-0000-4000-8000-0000000000e2";

        let temp = OwnedTempDir::new("deact-retry-after-fault");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create private mailbox dir");
        let config = MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite);

        let worker_tid: Arc<Mutex<Option<thread::ThreadId>>> = Arc::new(Mutex::new(None));
        let worker_tid_for_hook = Arc::clone(&worker_tid);
        let worker_tid_for_fault = Arc::clone(&worker_tid);

        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_hook = Arc::clone(&attempts);
        let (third_tx, third_rx) = mpsc::sync_channel::<()>(1);
        let third_once = Arc::new(AtomicBool::new(false));
        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::MidTransactionBeforeCommit {
                let is_worker = {
                    let slot = worker_tid_for_fault
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    *slot == Some(thread::current().id())
                };
                if is_worker {
                    let n = attempts_for_hook.fetch_add(1, Ordering::SeqCst) + 1;
                    if n <= 2 {
                        return Err(MailboxError::Io {
                            message: format!("injected deactivation failure {n}"),
                        });
                    }
                    if !third_once.swap(true, Ordering::SeqCst) {
                        let _ = third_tx.try_send(());
                    }
                }
            }
            Ok(())
        });

        let store = Arc::new(
            MailboxStore::init_new(config, Arc::new(SystemClock))
                .expect("init mailbox store")
                .with_fault_hook(fault),
        );
        store
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("register tab A");
        store
            .register_route(PROF_B, TAB_B1, "ws-b", "b-tab", Some(56))
            .expect("register PROF_B");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            0,
            "setup registrations must never count as worker deactivation attempts"
        );

        // Place the fault-injected store into the registry for this isolated dir.
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.clone(), Arc::clone(&store));

        let (done_tx, done_rx) = mpsc::sync_channel::<()>(4);
        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued => {
                let mut slot = worker_tid_for_hook
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *slot = Some(thread::current().id());
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = done_tx.try_send(());
            }
            _ => {}
        });
        let hub = {
            let _worker_guard = HubTestHookGuard::install(worker_hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
        };
        hub.deactivate_profile(PROF_B);

        // Wait strictly for the worker thread to reach its 3rd commit attempt
        // WITHOUT running any test-thread store transactions that could consume
        // the injected fault hook.
        let got_third = third_rx.recv_timeout(WAIT_LIMIT);
        let _ = done_rx.recv_timeout(Duration::from_millis(200));

        // Clean up the temporary registry entry before OwnedTempDir drops.
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&dir);

        assert!(
            got_third.is_ok() && attempts.load(Ordering::SeqCst) >= 3,
            "expected worker to retry to at least 3 attempts (2 injected failures + 1 retry) without new event, got {}",
            attempts.load(Ordering::SeqCst)
        );
        let caller_b = crate::mailbox::CallerIdentity {
            channel: TEST_CHANNEL.to_owned(),
            profile_id: PROF_B.to_owned(),
            tab_id: TAB_B1.to_owned(),
            kind: crate::mailbox::CallerKind::Tab,
        };
        let err = store
            .addresses(&caller_b)
            .expect_err("PROF_B must be permanently deactivated after retry succeeds");
        assert!(
            matches!(err, MailboxError::Forbidden { .. }),
            "expected Forbidden after deactivation retry, got: {err:?}"
        );
    }

    fn run_mail_send_contended_flock_case(cancel_while_waiting: bool) -> (Vec<String>, bool) {
        let temp = OwnedTempDir::new(if cancel_while_waiting {
            "call-gone-while-locked"
        } else {
            "call-alive-while-locked"
        });
        let store = init_store_pair(&temp);
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                FIXED_RECIPIENT_NAME,
                Some(30),
            )
            .expect("register fixed recipient");

        // Pre-register store so worker hits mail.lock inside reconcile_lifecycle_with
        // (after passing the initial `job.call.gone` check).
        struct RegistryGuard(PathBuf);
        impl Drop for RegistryGuard {
            fn drop(&mut self) {
                store_registry()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&self.0);
            }
        }
        let store_dir = store.config().dir.clone();
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(store_dir.clone(), Arc::clone(&store));
        let _reg_guard = RegistryGuard(store_dir.clone());

        let (sync_done_tx, sync_done_rx) = mpsc::sync_channel::<()>(4);
        let (contended_tx, contended_rx) = mpsc::sync_channel::<()>(1);
        let armed = Arc::new(AtomicBool::new(false));
        let armed_for_hub = Arc::clone(&armed);
        let in_mail_job = Arc::new(AtomicBool::new(false));
        let in_mail_job_for_hub = Arc::clone(&in_mail_job);
        let in_mail_job_for_lock = Arc::clone(&in_mail_job);
        let mail_worker_tid: Arc<Mutex<Option<thread::ThreadId>>> = Arc::new(Mutex::new(None));
        let mail_worker_tid_for_hub = Arc::clone(&mail_worker_tid);
        let mail_deq_once = Arc::new(AtomicBool::new(false));
        let contended_once = Arc::new(AtomicBool::new(false));

        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued
                if armed_for_hub.load(Ordering::SeqCst)
                    && !mail_deq_once.swap(true, Ordering::SeqCst) =>
            {
                let mut slot = mail_worker_tid_for_hub
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *slot = Some(thread::current().id());
                in_mail_job_for_hub.store(true, Ordering::SeqCst);
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = sync_done_tx.try_send(());
            }
            _ => {}
        });

        let lock_hook: Arc<crate::local_store::LockTestHook> = Arc::new(move |pt| {
            if pt == crate::local_store::LockTestPoint::HelperContendedFlock
                && in_mail_job_for_lock.load(Ordering::SeqCst)
                && !contended_once.swap(true, Ordering::SeqCst)
            {
                let _ = contended_tx.try_send(());
            }
        });

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));
        let hub = {
            let _worker_guard = HubTestHookGuard::install(worker_hook);
            let _lock_guard = crate::local_store::TestHookGuard::install(lock_hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(store_dir))
        };
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });
        // Wait for the initial snapshot sync to finish before arming the mail barrier.
        sync_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("initial snapshot sync must finish");
        armed.store(true, Ordering::SeqCst);

        let lock_path = store.config().dir.join("mail.lock");
        let lock_guard = FileLockGuard::lock_exclusive(&lock_path);

        let call = Call::default();
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(if cancel_while_waiting { 950 } else { 951 }),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-contended-body",
                    "key": if cancel_while_waiting { "call-gone-1" } else { "call-alive-1" },
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: call.clone(),
        });

        // Wait until this mail.send worker's flock helper truly hits contention on mail.lock.
        contended_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("mail.send worker must hit HelperContendedFlock on mail.lock");
        assert!(
            mail_worker_tid
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some(),
            "mail.send worker thread must be captured before contention"
        );

        if cancel_while_waiting {
            call.gone.store(true, Ordering::SeqCst);
        }
        drop(lock_guard);

        sync_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish after lock release");
        let replied_ok = reply_rx
            .try_recv()
            .ok()
            .is_some_and(|resp| resp.error.is_none());
        (list_sent_ids(&store), replied_ok)
    }

    #[test]
    fn caller_gone_while_waiting_on_lock_cancels_mail_send_without_committing() {
        let (sent_ids, _replied_ok) = run_mail_send_contended_flock_case(true);
        assert!(
            sent_ids.is_empty(),
            "mail.send whose Call.gone became true while waiting on mail.lock must NOT commit"
        );
    }

    #[test]
    fn caller_alive_while_waiting_on_lock_commits_mail_send() {
        let (sent_ids, replied_ok) = run_mail_send_contended_flock_case(false);
        assert!(
            replied_ok && sent_ids.len() == 1,
            "uncancelled mail.send waiting on mail.lock must commit exactly once, replied_ok={replied_ok}, count={}",
            sent_ids.len()
        );
    }

    pub(crate) struct BeginRegistryGuard(PathBuf);
    impl Drop for BeginRegistryGuard {
        fn drop(&mut self) {
            store_registry()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    pub(crate) struct BeginGuards {
        _reg: BeginRegistryGuard,
        _peer: PeerLookupGuard,
    }

    pub(crate) const BEGIN_FIXED_RECIPIENT_ID: &str = FIXED_RECIPIENT_ID;

    pub(crate) fn test_list_sent_ids(store: &MailboxStore) -> Vec<String> {
        list_sent_ids(store)
    }

    pub(crate) fn setup_begin_hub_fixture(
        label: &str,
        fault: Option<crate::mailbox::FaultHook>,
        arm_after_reconcile: Option<Arc<AtomicBool>>,
    ) -> (
        OwnedTempDir,
        Arc<MailboxStore>,
        Arc<LiveMailHub>,
        PeerCred,
        mpsc::Receiver<()>,
        BeginGuards,
    ) {
        let temp = OwnedTempDir::new(label);
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create private mailbox dir");
        let config = MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite);
        let base_store = MailboxStore::init_new(config, Arc::new(SystemClock)).expect("init store");
        let store = Arc::new(match fault {
            Some(f) => base_store.with_fault_hook(f),
            None => base_store,
        });
        store
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("register sender");
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                FIXED_RECIPIENT_NAME,
                Some(30),
            )
            .expect("register fixed recipient");

        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.clone(), Arc::clone(&store));

        let (sync_done_tx, sync_done_rx) = mpsc::sync_channel::<()>(8);
        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::AfterReconcileBeforeMailRpc => {
                if let Some(ref flag) = arm_after_reconcile {
                    flag.store(true, Ordering::SeqCst);
                }
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = sync_done_tx.try_send(());
            }
            _ => {}
        });
        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));
        let hub = {
            let _worker_guard = HubTestHookGuard::install(worker_hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
        };
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });
        sync_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("initial snapshot sync must finish");

        (
            temp,
            store,
            hub,
            peer_a,
            sync_done_rx,
            BeginGuards {
                _reg: BeginRegistryGuard(dir),
                _peer: peer_guard,
            },
        )
    }

    #[test]
    fn mail_send_cancelled_before_commit_barrier_rolls_back_and_reports_not_done() {
        let (paused_tx, paused_rx) = mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let armed = Arc::new(AtomicBool::new(false));
        let armed_hook = Arc::clone(&armed);
        let once = Arc::new(AtomicBool::new(false));
        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::MidTransactionBeforeCommit
                && armed_hook.load(Ordering::SeqCst)
                && !once.swap(true, Ordering::SeqCst)
            {
                let _ = paused_tx.try_send(());
                let rx = resume_rx.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = rx.recv_timeout(WAIT_LIMIT);
            }
            Ok(())
        });

        let (_temp, store, hub, peer_a, sync_done_rx, _guard) =
            setup_begin_hub_fixture("begin-before-commit", Some(fault), Some(Arc::clone(&armed)));

        let call = Call::default();
        let (reply_tx, _reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(960),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-pre-commit-cancel",
                    "key": "begin-pre-1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: call.clone(),
        });

        paused_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("mail.send must pause at MidTransactionBeforeCommit");
        let (_msg, outcome) = call.test_time_out(false, "nothing was done");
        let _ = resume_tx.try_send(());
        sync_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish rollback after resume");

        assert_eq!(
            outcome,
            caller::Outcome::NotDone,
            "cancel before irreversible commit boundary must report NotDone"
        );
        assert!(
            list_sent_ids(&store).is_empty(),
            "cancelled pre-commit transaction must roll back and leave zero letters"
        );

        // Retrying the same key must NOT find a ledger row from the rolled-back tx.
        let (retry_tx, retry_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(964),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-pre-commit-cancel",
                    "key": "begin-pre-1",
                }),
            },
            reply: retry_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let retry = retry_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("retry after rollback must succeed");
        assert!(retry.ok, "retry failed: {retry:?}");
        let retry_res = retry.result.expect("retry result");
        assert_eq!(
            retry_res["deduplicated"],
            json!(false),
            "rolled-back send must leave no idempotency ledger entry: {retry_res}"
        );
        assert_eq!(list_sent_ids(&store).len(), 1);
    }

    #[test]
    fn mail_send_caller_gives_up_during_commit_phase_reports_unknown_not_not_done() {
        let (paused_tx, paused_rx) = mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let armed = Arc::new(AtomicBool::new(false));
        let armed_hook = Arc::clone(&armed);
        let once = Arc::new(AtomicBool::new(false));
        let commit_hook: Arc<crate::local_store::handle::CommitBarrierHook> = Arc::new(move || {
            if armed_hook.load(Ordering::SeqCst) && !once.swap(true, Ordering::SeqCst) {
                let _ = paused_tx.try_send(());
                let rx = resume_rx.lock().unwrap_or_else(PoisonError::into_inner);
                rx.recv_timeout(WAIT_LIMIT)
                    .expect("commit barrier resume must arrive within WAIT_LIMIT");
            }
        });
        let _commit_guard = crate::local_store::handle::CommitBarrierGuard::install(commit_hook);

        let (_temp, _store, hub, peer_a, sync_done_rx, _guard) =
            setup_begin_hub_fixture("begin-during-commit", None, Some(Arc::clone(&armed)));

        let call = Call::default();
        let (reply_tx, _reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(961),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-during-commit-cancel",
                    "key": "begin-commit-1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: call.clone(),
        });

        paused_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("mail.send must pause strictly after final check_cancelled before COMMIT");
        let begun = call.test_give_up();
        let (_msg, outcome) = call.test_time_out(false, "nothing was done");
        let _ = resume_tx.try_send(());
        sync_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish after resume");

        assert!(
            begun && outcome == caller::Outcome::Unknown,
            "once mail.send passes final check_cancelled before COMMIT, caller give_up/time_out must report Unknown (begun={begun}, outcome={outcome:?})"
        );
    }

    #[test]
    fn mail_send_post_commit_fault_preserves_done_and_same_key_control_is_single() {
        let armed = Arc::new(AtomicBool::new(false));
        let armed_hook = Arc::clone(&armed);
        let once = Arc::new(AtomicBool::new(false));
        let post_commit_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let post_commit_hits_hook = Arc::clone(&post_commit_hits);
        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::PostCommitPermissionCheck
                && armed_hook.load(Ordering::SeqCst)
                && !once.swap(true, Ordering::SeqCst)
            {
                post_commit_hits_hook.fetch_add(1, Ordering::SeqCst);
                return Err(MailboxError::Io {
                    message: "injected post-commit permission fault".into(),
                });
            }
            Ok(())
        });

        let (_temp, store, hub, peer_a, sync_done_rx, _guard) =
            setup_begin_hub_fixture("begin-post-commit", Some(fault), Some(Arc::clone(&armed)));

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(962),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-post-commit",
                    "key": "begin-post-1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let first = reply_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("post-commit fault reply");
        sync_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish first post-commit request");
        assert!(first.ok, "PostCommit uses ok:true envelope: {first:?}");
        let res = first.result.expect("PostCommit result payload");
        assert_eq!(res["ok"], json!(false));
        assert_eq!(res["outcome"], json!("done"));
        assert_eq!(res["code"], json!("post_commit_error"));
        assert!(
            res["message"]
                .as_str()
                .unwrap_or_default()
                .contains("injected post-commit permission fault"),
            "PostCommit message must preserve reason: {res}"
        );

        // Retry with the same idempotency key must return the single committed receipt.
        let (reply_tx2, reply_rx2) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(963),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-post-commit",
                    "key": "begin-post-1",
                }),
            },
            reply: reply_tx2,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let second = reply_rx2.recv_timeout(WAIT_LIMIT).expect("same-key retry");
        sync_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish retry request");
        assert!(second.ok, "same-key retry must succeed: {second:?}");
        let res2 = second.result.expect("retry payload");
        let sent_count = list_sent_ids(&store).len();
        assert_eq!(
            post_commit_hits.load(Ordering::SeqCst),
            1,
            "expected PostCommitPermissionCheck to fire exactly once on the initial send"
        );
        let diag = format!(
            "kind={:?} ok={:?} outcome={:?} code={:?} has_message={} deduplicated={:?} sent_count={} post_commit_hits={} same_key=true",
            res2.get("kind"),
            res2.get("ok"),
            res2.get("outcome"),
            res2.get("code"),
            res2.get("message").is_some(),
            res2.get("deduplicated"),
            sent_count,
            post_commit_hits.load(Ordering::SeqCst),
        );
        assert_eq!(
            res2["deduplicated"],
            json!(true),
            "expected deduplicated=true on same-key retry after PostCommitPermissionCheck ({diag})"
        );
        assert_eq!(sent_count, 1, "expected exactly 1 sent row ({diag})");
    }

    #[test]
    fn mail_send_post_commit_before_bell_reports_warning_and_same_key_deduplicates() {
        let armed = Arc::new(AtomicBool::new(false));
        let armed_hook = Arc::clone(&armed);
        let once = Arc::new(AtomicBool::new(false));
        let bell_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bell_hits_hook = Arc::clone(&bell_hits);
        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::PostCommitBeforeBell
                && armed_hook.load(Ordering::SeqCst)
                && !once.swap(true, Ordering::SeqCst)
            {
                bell_hits_hook.fetch_add(1, Ordering::SeqCst);
                return Err(MailboxError::Io {
                    message: "injected bell fault".into(),
                });
            }
            Ok(())
        });

        let (_temp, store, hub, peer_a, sync_done_rx, _guard) =
            setup_begin_hub_fixture("begin-before-bell", Some(fault), Some(Arc::clone(&armed)));

        let (reply_tx1, reply_rx1) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(967),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-bell-warning",
                    "key": "begin-bell-1",
                }),
            },
            reply: reply_tx1,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let first = reply_rx1
            .recv_timeout(WAIT_LIMIT)
            .expect("first bell reply");
        sync_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish first bell request");
        assert!(first.ok, "BeforeBell must return ok:true: {first:?}");
        let res1 = first.result.expect("first bell payload");
        assert_eq!(res1["kind"], json!("send"));
        assert_eq!(res1["deduplicated"], json!(false));
        assert!(
            res1["bell_warning"]
                .as_str()
                .unwrap_or_default()
                .contains("injected bell fault"),
            "expected bell_warning on BeforeBell fault: {res1}"
        );
        let first_id = res1["message_id"]
            .as_str()
            .expect("message_id string")
            .to_owned();
        assert_eq!(bell_hits.load(Ordering::SeqCst), 1);

        let (reply_tx2, reply_rx2) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(968),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-bell-warning",
                    "key": "begin-bell-1",
                }),
            },
            reply: reply_tx2,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let second = reply_rx2
            .recv_timeout(WAIT_LIMIT)
            .expect("bell retry reply");
        sync_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish bell retry request");
        assert!(second.ok, "bell retry must succeed: {second:?}");
        let res2 = second.result.expect("bell retry payload");
        assert_eq!(res2["kind"], json!("send"));
        assert_eq!(res2["deduplicated"], json!(true));
        assert_eq!(res2["message_id"], json!(first_id));
        assert_eq!(list_sent_ids(&store).len(), 1);
    }

    #[test]
    fn mail_send_same_key_without_fault_deduplicates_once() {
        let (_temp, store, hub, peer_a, sync_done_rx, _guard) =
            setup_begin_hub_fixture("begin-same-key-control", None, None);

        let (reply_tx1, reply_rx1) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(965),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-control-body",
                    "key": "begin-ctrl-1",
                }),
            },
            reply: reply_tx1,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let first = reply_rx1.recv_timeout(WAIT_LIMIT).expect("first send");
        sync_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish first control request");
        assert!(first.ok, "first control send failed: {first:?}");
        let res1 = first.result.expect("first payload");
        assert_eq!(
            res1["deduplicated"],
            json!(false),
            "first send must not be deduplicated; keys={:?}",
            res1.as_object().map(|m| m.keys().collect::<Vec<_>>())
        );

        let (reply_tx2, reply_rx2) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(966),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-control-body",
                    "key": "begin-ctrl-1",
                }),
            },
            reply: reply_tx2,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let second = reply_rx2.recv_timeout(WAIT_LIMIT).expect("retry send");
        assert!(second.ok, "retry control send failed: {second:?}");
        let res2 = second.result.expect("retry payload");
        assert_eq!(
            res2["deduplicated"],
            json!(true),
            "same-key control retry must report deduplicated=true; keys={:?}",
            res2.as_object().map(|m| m.keys().collect::<Vec<_>>())
        );
        assert_eq!(list_sent_ids(&store).len(), 1);
    }

    #[test]
    fn missing_format_with_existing_db_must_not_clear_pending_deactivation() {
        const PROF_MISSING_FMT: &str = "prof-missing-fmt";
        let temp = OwnedTempDir::new("missing-fmt-db");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create private mailbox dir");
        let config = MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite);
        let store = MailboxStore::init_new(config, Arc::new(SystemClock)).expect("init store");
        let fmt_path = dir.join(super::super::foundation::FORMAT_FILE);
        assert!(fmt_path.is_file(), "format marker must exist after init");
        assert!(
            dir.join(super::super::foundation::DB_FILE).is_file(),
            "sqlite DB file must exist after init"
        );
        drop(store);

        // Remove ONLY the format marker while leaving the real DB file intact.
        fs::remove_file(&fmt_path).expect("remove format marker only");
        assert!(!fmt_path.exists());
        assert!(dir.join(super::super::foundation::DB_FILE).is_file());

        let (done_tx, done_rx) = mpsc::sync_channel::<()>(4);
        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| {
            if pt == HubTestPoint::AfterDirtyCheckEmptyBeforeRecv {
                let _ = done_tx.try_send(());
            }
        });
        let acked = Arc::new(Mutex::new(Vec::<String>::new()));
        let acked_hook = Arc::clone(&acked);
        let hub = {
            let _worker_guard = HubTestHookGuard::install(worker_hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
        };
        hub.set_deactivation_ack_sink(Arc::new(move |ids| {
            acked_hook
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(ids);
        }));

        hub.deactivate_profile(PROF_MISSING_FMT);
        done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish sync attempt for missing-format store");

        let still_pending = pending_root_deactivations(Some(&dir));
        let acked_ids = acked.lock().unwrap_or_else(PoisonError::into_inner).clone();
        // Clean up any leftover test pending entry before asserting.
        ack_root_deactivations(Some(&dir), &[PROF_MISSING_FMT.to_owned()]);

        assert!(
            acked_ids.is_empty(),
            "missing format marker with existing DB must NOT ack/clear pending deactivation, got acked={acked_ids:?}"
        );
        assert!(
            still_pending.iter().any(|p| p == PROF_MISSING_FMT),
            "pending deactivation must remain recorded when DB exists without format marker, got pending={still_pending:?}"
        );
    }

    #[test]
    fn truly_empty_root_clears_pending_deactivation_without_creating_files() {
        const PROF_EMPTY_ROOT: &str = "prof-empty-root";
        let temp = OwnedTempDir::new("empty-root-deact");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create empty private mailbox dir");

        let (done_tx, done_rx) = mpsc::sync_channel::<()>(4);
        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| {
            if pt == HubTestPoint::AfterDirtyCheckEmptyBeforeRecv {
                let _ = done_tx.try_send(());
            }
        });
        let acked = Arc::new(Mutex::new(Vec::<String>::new()));
        let acked_hook = Arc::clone(&acked);
        let hub = {
            let _worker_guard = HubTestHookGuard::install(worker_hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
        };
        hub.set_deactivation_ack_sink(Arc::new(move |ids| {
            acked_hook
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(ids);
        }));

        hub.deactivate_profile(PROF_EMPTY_ROOT);
        done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish empty-root sync");

        let acked_ids = acked.lock().unwrap_or_else(PoisonError::into_inner).clone();
        assert!(
            acked_ids.iter().any(|p| p == PROF_EMPTY_ROOT),
            "truly empty root must ack pending deactivation, got acked={acked_ids:?}"
        );
        assert!(
            pending_root_deactivations(Some(&dir)).is_empty(),
            "truly empty root must clear pending deactivation"
        );
        assert_eq!(
            fs::read_dir(&dir).expect("read empty dir").count(),
            0,
            "truly empty root must not create any mailbox files"
        );
    }

    #[test]
    fn missing_format_with_existing_sidefile_must_not_clear_pending_deactivation() {
        const PROF_SIDEFILE: &str = "prof-missing-fmt-wal";
        let temp = OwnedTempDir::new("missing-fmt-wal");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create private mailbox dir");
        let wal_path = dir.join(format!("{}-wal", super::super::foundation::DB_FILE));
        fs::write(&wal_path, b"synthetic-wal-marker").expect("write synthetic wal sidefile");

        let (done_tx, done_rx) = mpsc::sync_channel::<()>(4);
        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| {
            if pt == HubTestPoint::AfterDirtyCheckEmptyBeforeRecv {
                let _ = done_tx.try_send(());
            }
        });
        let acked = Arc::new(Mutex::new(Vec::<String>::new()));
        let acked_hook = Arc::clone(&acked);
        let hub = {
            let _worker_guard = HubTestHookGuard::install(worker_hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
        };
        hub.set_deactivation_ack_sink(Arc::new(move |ids| {
            acked_hook
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(ids);
        }));

        hub.deactivate_profile(PROF_SIDEFILE);
        done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish sync attempt for sidefile-only dir");

        let still_pending = pending_root_deactivations(Some(&dir));
        let acked_ids = acked.lock().unwrap_or_else(PoisonError::into_inner).clone();
        ack_root_deactivations(Some(&dir), &[PROF_SIDEFILE.to_owned()]);

        assert!(
            acked_ids.is_empty(),
            "missing format marker with existing DB sidefile must NOT ack pending deactivation, got acked={acked_ids:?}"
        );
        assert!(
            still_pending.iter().any(|p| p == PROF_SIDEFILE),
            "pending deactivation must remain recorded when DB sidefile exists without format marker, got pending={still_pending:?}"
        );
    }

    #[test]
    fn mail_send_timeout_after_confirmed_commit_must_not_report_unknown() {
        let (paused_tx, paused_rx) = mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let armed = Arc::new(AtomicBool::new(false));
        let armed_hook = Arc::clone(&armed);
        let once = Arc::new(AtomicBool::new(false));
        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::PostCommitPermissionCheck
                && armed_hook.load(Ordering::SeqCst)
                && !once.swap(true, Ordering::SeqCst)
            {
                let _ = paused_tx.try_send(());
                let rx = resume_rx.lock().unwrap_or_else(PoisonError::into_inner);
                rx.recv_timeout(WAIT_LIMIT)
                    .expect("post-commit timeout barrier resume must arrive");
            }
            Ok(())
        });

        let (_temp, store, hub, peer_a, sync_done_rx, _guard) = setup_begin_hub_fixture(
            "timeout-after-commit",
            Some(fault),
            Some(Arc::clone(&armed)),
        );

        let call = Call::default();
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(980),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "synthetic-timeout-after-commit",
                    "key": "post-commit-to-1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: call.clone(),
        });

        paused_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must pause after COMMIT inside PostCommitPermissionCheck");
        let (timeout_msg, timeout_outcome) = call.test_time_out(false, "nothing was done");
        let _ = resume_tx.try_send(());
        let reply = reply_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish post-commit reply");
        sync_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish cycle");

        assert!(
            reply.ok && list_sent_ids(&store).len() == 1,
            "letter must be durably committed exactly once: reply={reply:?}"
        );
        assert_ne!(
            timeout_outcome,
            caller::Outcome::Unknown,
            "confirmed post-commit timeout must not report Outcome::Unknown (msg={timeout_msg:?}); should distinguish committed done / post_commit_error"
        );
    }

    #[test]
    fn temporary_tty_cross_profile_and_cross_channel_callers_are_rejected() {
        const PROF_A: &str = "prof-scope-a";
        const PROF_B: &str = "prof-scope-b";
        const TAB_A_ID: &str = "00000000-0000-4000-8000-00000000a001";
        const TAB_B_ID: &str = "00000000-0000-4000-8000-00000000b002";
        const TAB_C_ID: &str = "00000000-0000-4000-8000-00000000c003";
        const TAB_D_ID: &str = "00000000-0000-4000-8000-00000000d004";
        const TAB_TTY_ID: &str = "00000000-0000-4000-8000-00000000e005";

        let temp = OwnedTempDir::new("scope-rejections");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create private mailbox dir");
        let config = MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite);
        let store = Arc::new(
            MailboxStore::init_new(config, Arc::new(SystemClock)).expect("init mailbox store"),
        );
        store
            .register_route(PROF_A, TAB_A_ID, "ws-a", "sender-a", Some(101))
            .expect("register A");
        store
            .register_route(PROF_A, TAB_B_ID, "ws-a", "recip-b", Some(102))
            .expect("register B");
        store
            .register_route(PROF_B, TAB_C_ID, "ws-b", "sender-c", Some(201))
            .expect("register C");
        store
            .register_route(PROF_B, TAB_D_ID, "ws-b", "recip-d", Some(202))
            .expect("register D");

        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.clone(), Arc::clone(&store));
        let _reg = BeginRegistryGuard(dir.clone());

        let (sync_tx, sync_rx) = mpsc::sync_channel::<()>(8);
        let worker_hook: Arc<HubTestHook> = Arc::new(move |pt| {
            if pt == HubTestPoint::AfterDirtyCheckEmptyBeforeRecv {
                let _ = sync_tx.try_send(());
            }
        });

        let peer_a = PeerCred {
            pid: 5101,
            sid: 5101,
            started_us: 1_700_000_001_000_000,
            leader_started_us: 1_700_000_001_000_000,
        };
        let peer_c = PeerCred {
            pid: 5102,
            sid: 5102,
            started_us: 1_700_000_002_000_000,
            leader_started_us: 1_700_000_002_000_000,
        };
        let peer_tty = PeerCred {
            pid: 5103,
            sid: 5103,
            started_us: 1_700_000_003_000_000,
            leader_started_us: 1_700_000_003_000_000,
        };
        let pin = |p: PeerCred| SpawnPin {
            leader_pid: p.pid,
            leader_started_us: p.leader_started_us,
        };
        let _peer_guard = PeerLookupGuard::install(Arc::new(move |pid| {
            [peer_a, peer_c, peer_tty]
                .into_iter()
                .find(|p| p.pid == pid)
        }));

        let hub = {
            let _worker_guard = HubTestHookGuard::install(worker_hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir))
        };
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![PROF_A.to_owned(), PROF_B.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: PROF_A.to_owned(),
                    tab_id: TAB_A_ID.to_owned(),
                    workspace: "ws-a".to_owned(),
                    name: "sender-a".to_owned(),
                    numeric_session_id: Some(101),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: PROF_A.to_owned(),
                    tab_id: TAB_B_ID.to_owned(),
                    workspace: "ws-a".to_owned(),
                    name: "recip-b".to_owned(),
                    numeric_session_id: Some(102),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: PROF_B.to_owned(),
                    tab_id: TAB_C_ID.to_owned(),
                    workspace: "ws-b".to_owned(),
                    name: "sender-c".to_owned(),
                    numeric_session_id: Some(201),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: PROF_B.to_owned(),
                    tab_id: TAB_D_ID.to_owned(),
                    workspace: "ws-b".to_owned(),
                    name: "recip-d".to_owned(),
                    numeric_session_id: Some(202),
                    open: true,
                },
            ],
            live_tabs: vec![
                (
                    ActiveTabContext {
                        channel: TEST_CHANNEL.to_owned(),
                        profile_id: PROF_A.to_owned(),
                        tab_id: TAB_A_ID.to_owned(),
                        workspace: "ws-a".to_owned(),
                        name: "sender-a".to_owned(),
                        numeric_session_id: Some(101),
                        open: true,
                        temporary_tty: false,
                    },
                    Some(pin(peer_a)),
                ),
                (
                    ActiveTabContext {
                        channel: TEST_CHANNEL.to_owned(),
                        profile_id: PROF_B.to_owned(),
                        tab_id: TAB_C_ID.to_owned(),
                        workspace: "ws-b".to_owned(),
                        name: "sender-c".to_owned(),
                        numeric_session_id: Some(201),
                        open: true,
                        temporary_tty: false,
                    },
                    Some(pin(peer_c)),
                ),
                (
                    ActiveTabContext {
                        channel: TEST_CHANNEL.to_owned(),
                        profile_id: PROF_A.to_owned(),
                        tab_id: TAB_TTY_ID.to_owned(),
                        workspace: "ws-a".to_owned(),
                        name: "temp-tty".to_owned(),
                        numeric_session_id: Some(301),
                        open: true,
                        temporary_tty: true,
                    },
                    Some(pin(peer_tty)),
                ),
            ],
        });
        sync_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("initial scope snapshot sync");

        let send_via_hub = |id: u64, peer: PeerCred, method: &str, params: Value| {
            let (tx, rx) = mpsc::sync_channel(1);
            hub.enqueue(ControlEnvelope {
                request: crate::control::ControlRequest {
                    id: json!(id),
                    method: method.into(),
                    params,
                },
                reply: tx,
                tty_client: None,
                peer_cred: Some(peer),
                call: Call::default(),
            });
            rx.recv_timeout(WAIT_LIMIT).expect("hub reply")
        };

        let count_sent_a = || -> usize {
            let auth = LiveCallerAuthority {
                resolve: || {
                    Ok(ActiveTabContext {
                        channel: TEST_CHANNEL.to_owned(),
                        profile_id: PROF_A.to_owned(),
                        tab_id: TAB_A_ID.to_owned(),
                        workspace: "ws-a".to_owned(),
                        name: "sender-a".to_owned(),
                        numeric_session_id: Some(101),
                        open: true,
                        temporary_tty: false,
                    })
                },
            };
            let listed = handle_mail_rpc(
                &store,
                "mail.list",
                &json!({ "sent": true, "limit": 50 }),
                &auth,
                None,
            )
            .expect("list sent letters for PROF_A sender");
            listed["letters"].as_array().expect("letters array").len()
        };

        // 1. Positive control: A -> B inside PROF_A succeeds.
        let canary = "SCOPE_CANARY_AB_9101";
        let ok_send = send_via_hub(
            1,
            peer_a,
            "mail.send",
            json!({ "to": TAB_B_ID, "body": canary, "key": "scope-ok-1" }),
        );
        sync_rx.recv_timeout(WAIT_LIMIT).expect("ok send sync");
        assert!(ok_send.ok, "positive control must succeed: {ok_send:?}");
        let msg_id = ok_send.result.expect("result")["message_id"]
            .as_str()
            .expect("message_id")
            .to_owned();
        assert_eq!(count_sent_a(), 1);

        // 2. Temporary TTY caller must be rejected even if its peer matches a live entry.
        let tty_res = send_via_hub(
            2,
            peer_tty,
            "mail.send",
            json!({ "to": TAB_B_ID, "body": "tty-must-fail", "key": "scope-tty-1" }),
        );
        assert!(
            !tty_res.ok,
            "temporary TTY caller must be rejected: {tty_res:?}"
        );
        assert_eq!(count_sent_a(), 1);

        // 3. Same-channel cross-profile caller (C in PROF_B) cannot send to B or read A's status.
        let xprof_send = send_via_hub(
            3,
            peer_c,
            "mail.send",
            json!({ "to": TAB_B_ID, "body": "xprof-must-fail", "key": "scope-xp-1" }),
        );
        sync_rx.recv_timeout(WAIT_LIMIT).expect("xprof send sync");
        assert!(
            !xprof_send.ok,
            "cross-profile send must be rejected: {xprof_send:?}"
        );
        let xprof_status = send_via_hub(4, peer_c, "mail.status", json!({ "message_id": msg_id }));
        sync_rx.recv_timeout(WAIT_LIMIT).expect("xprof status sync");
        assert!(
            !xprof_status.ok,
            "cross-profile status must be rejected: {xprof_status:?}"
        );
        assert!(
            !format!("{xprof_status:?}").contains(canary),
            "cross-profile rejection must not leak body"
        );
        assert_eq!(count_sent_a(), 1);

        // 4. Cross-channel caller identity must be rejected by the store.
        let other_channel_caller = crate::mailbox::CallerIdentity {
            channel: "other-channel".to_owned(),
            profile_id: PROF_A.to_owned(),
            tab_id: TAB_A_ID.to_owned(),
            kind: crate::mailbox::CallerKind::Tab,
        };
        assert!(
            store.addresses(&other_channel_caller).is_err(),
            "cross-channel addresses must be rejected"
        );
        assert!(
            store.status(&other_channel_caller, &msg_id).is_err(),
            "cross-channel status must be rejected"
        );
        assert!(
            store
                .send(
                    &other_channel_caller,
                    TAB_B_ID,
                    "xchan-must-fail",
                    false,
                    Some("scope-xc-1"),
                )
                .is_err(),
            "cross-channel send must be rejected"
        );
        assert_eq!(count_sent_a(), 1);
    }

    #[test]
    fn hive_and_legacy_workspace_canaries_untouched_and_body_hidden_outside_read() {
        let (fix_temp, store, hub, peer_a, sync_done_rx, _guard) =
            setup_begin_hub_fixture("hive-canary-active", None, None);

        // Place synthetic legacy workspaces.json and hive.json canaries directly
        // beside the active fixture's `mailbox/` store root.
        let legacy_ws_path = fix_temp.path().join("workspaces.json");
        let hive_path = fix_temp.path().join("hive.json");
        let legacy_bytes = br#"{"version":1,"canary":"LEGACY_WS_KEEP_42"}"#;
        let hive_bytes = br#"{"version":1,"canary":"HIVE_KEEP_73"}"#;
        fs::write(&legacy_ws_path, legacy_bytes).expect("write legacy canary");
        fs::write(&hive_path, hive_bytes).expect("write hive canary");
        assert!(
            fix_temp.path().join("mailbox").is_dir(),
            "canaries must live beside the active mailbox root"
        );

        let unused_ws_dir = fix_temp.path().join("unused-legacy-window");
        ensure_private_dir(&unused_ws_dir).expect("create unused legacy dir");

        // Snapshot update on an unused window without mail root must never create a mailbox dir.
        let unused_hub = LiveMailHub::new("unused-channel".into(), None);
        unused_hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec!["default".to_owned()],
            routes: vec![],
            live_tabs: vec![],
        });
        assert!(
            !unused_ws_dir.join("mailbox").exists(),
            "unused legacy/hive workspace must not create mailbox db"
        );

        let body_canary = "BODY_CANARY_BUSY_DRAFT_9912";
        let (send_tx, send_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(995),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": body_canary,
                    "key": "hive-canary-send-1",
                }),
            },
            reply: send_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let sent = send_rx.recv_timeout(WAIT_LIMIT).expect("send reply");
        sync_done_rx.recv_timeout(WAIT_LIMIT).expect("send sync");
        assert!(sent.ok, "send must succeed: {sent:?}");
        assert!(
            !format!("{sent:?}").contains(body_canary),
            "send response must not echo body canary"
        );
        let msg_id = sent.result.expect("send result")["message_id"]
            .as_str()
            .expect("message_id")
            .to_owned();

        let (status_tx, status_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(996),
                method: "mail.status".into(),
                params: json!({ "message_id": msg_id }),
            },
            reply: status_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let status = status_rx.recv_timeout(WAIT_LIMIT).expect("status reply");
        sync_done_rx.recv_timeout(WAIT_LIMIT).expect("status sync");
        assert!(status.ok, "status must succeed: {status:?}");
        assert!(
            !format!("{status:?}").contains(body_canary),
            "status response must not leak body canary"
        );

        let (list_tx, list_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(997),
                method: "mail.list".into(),
                params: json!({}),
            },
            reply: list_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        let list = list_rx.recv_timeout(WAIT_LIMIT).expect("list reply");
        sync_done_rx.recv_timeout(WAIT_LIMIT).expect("list sync");
        assert!(list.ok, "list must succeed: {list:?}");
        assert!(
            !format!("{list:?}").contains(body_canary),
            "list response must not leak body canary"
        );

        // Only explicit read by the recipient reveals the body canary.
        let recip_caller = crate::mailbox::CallerIdentity {
            channel: TEST_CHANNEL.to_owned(),
            profile_id: TEST_PROFILE.to_owned(),
            tab_id: FIXED_RECIPIENT_ID.to_owned(),
            kind: crate::mailbox::CallerKind::Tab,
        };
        let read_out = store
            .read(&recip_caller, Some(10), Some("hive-canary-read-1"))
            .expect("recipient explicit read");
        assert_eq!(read_out.letters.len(), 1);
        assert_eq!(read_out.letters[0].body_utf8.as_deref(), Some(body_canary));

        // Synthetic legacy workspaces.json and hive.json canaries remain byte-for-byte intact.
        assert_eq!(
            fs::read(&legacy_ws_path).expect("read legacy canary"),
            legacy_bytes
        );
        assert_eq!(fs::read(&hive_path).expect("read hive canary"), hive_bytes);
    }

    #[test]
    fn cold_store_open_blocked_on_lock_must_not_block_other_root() {
        let cold_temp = OwnedTempDir::new("cold-root-locked");
        let cold_dir = cold_temp.path().join("mailbox");
        ensure_private_dir(&cold_dir).expect("create cold mailbox dir");
        let lock_guard = FileLockGuard::lock_exclusive(&cold_dir.join("mail.lock"));

        let other_temp = OwnedTempDir::new("other-root-ready");
        let other_dir = other_temp.path().join("mailbox");
        ensure_private_dir(&other_dir).expect("create other mailbox dir");
        let other_store = Arc::new(
            MailboxStore::init_new(
                MailboxConfig::new(other_dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
                Arc::new(SystemClock),
            )
            .expect("init other root store"),
        );
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(other_dir.clone(), Arc::clone(&other_store));
        let _other_reg = BeginRegistryGuard(other_dir.clone());

        let (contended_tx, contended_rx) = mpsc::sync_channel::<()>(1);
        let cold_dir_for_thread = cold_dir.clone();
        let cold_thread = thread::spawn(move || {
            let hook: Arc<LockTestHook> = Arc::new(move |pt| {
                if pt == LockTestPoint::HelperContendedFlock {
                    let _ = contended_tx.try_send(());
                }
            });
            let _hook_guard = TestHookGuard::install(hook);
            open_or_init_store(cold_dir_for_thread, TEST_CHANNEL)
        });

        contended_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("cold open_or_init_store must genuinely contend on cold mail.lock");

        // While cold_dir waits on its exclusive lock, an already-ready second root
        // must remain immediately usable.
        let (other_tx, other_rx) = mpsc::sync_channel(1);
        let other_dir_for_thread = other_dir.clone();
        let other_thread = thread::spawn(move || {
            let res = open_or_init_store(other_dir_for_thread, TEST_CHANNEL).is_ok();
            let _ = other_tx.send(res);
        });
        let other_outcome = other_rx.recv_timeout(Duration::from_millis(500));

        // Release cold lock so cold_thread terminates cleanly before asserting.
        drop(lock_guard);
        let cold_res = cold_thread.join().expect("cold thread must finish");
        let _ = other_thread.join();
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&cold_dir);
        assert!(cold_res.is_ok(), "cold root init after unlock must succeed");

        assert_eq!(
            other_outcome,
            Ok(true),
            "cold root waiting on exclusive mail.lock must NOT hold the global store_registry lock and block another ready root"
        );
    }

    fn run_cold_store_cancel_while_locked(
        label: &str,
        init_existing: bool,
        drain_initial_sync_first: bool,
    ) {
        let cold_temp = OwnedTempDir::new(label);
        let cold_dir = cold_temp.path().join("mailbox");
        ensure_private_dir(&cold_dir).expect("create cold mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(cold_dir.clone());

        if init_existing {
            let seeded = MailboxStore::init_new(
                MailboxConfig::new(cold_dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
                Arc::new(SystemClock),
            )
            .expect("seed existing cold store");
            seeded
                .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
                .expect("register sender");
            seeded
                .register_route(
                    TEST_PROFILE,
                    FIXED_RECIPIENT_ID,
                    "ws-tx",
                    FIXED_RECIPIENT_NAME,
                    Some(30),
                )
                .expect("register recipient");
            drop(seeded);
        }

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));

        let (sync_done_tx, sync_done_rx) = mpsc::sync_channel::<()>(8);
        let (dequeued_tx, dequeued_rx) = mpsc::sync_channel::<()>(8);
        let hub_hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued => {
                let _ = dequeued_tx.try_send(());
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = sync_done_tx.try_send(());
            }
            _ => {}
        });
        let (contended_tx, contended_rx) = mpsc::sync_channel::<()>(4);
        let lock_hook: Arc<LockTestHook> = Arc::new(move |pt| {
            if pt == LockTestPoint::HelperContendedFlock {
                let _ = contended_tx.try_send(());
            }
        });

        let early_lock = if !drain_initial_sync_first {
            Some(FileLockGuard::lock_exclusive(&cold_dir.join("mail.lock")))
        } else {
            None
        };

        let hub = {
            let _hub_guard = HubTestHookGuard::install(hub_hook);
            let _lock_guard = TestHookGuard::install(lock_hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(cold_dir.clone()))
        };
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });

        let late_lock = if drain_initial_sync_first {
            // Complete the initial Sync first, then evict ONLY this synthetic root
            // from store_registry (no files removed) so the next mail.send hits a cold open/init.
            sync_done_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("initial snapshot Sync must finish before cold mail.send");
            while dequeued_rx.try_recv().is_ok() {}
            while contended_rx.try_recv().is_ok() {}
            store_registry()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&cold_dir);
            Some(FileLockGuard::lock_exclusive(&cold_dir.join("mail.lock")))
        } else {
            None
        };
        let lock_guard = early_lock.or(late_lock).expect("lock guard installed");

        let call = Call::default();
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(998),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "cold-cancel-canary",
                    "key": "cold-cancel-1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: call.clone(),
        });

        if drain_initial_sync_first {
            dequeued_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("cold mail.send job must be dequeued before lock wait");
        }
        contended_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must genuinely contend on cold mail.lock before cancel");

        // Cancel through the real Call timeout/give_up mechanism while lock is still held.
        let _ = call.test_time_out(false, "nothing was done");
        let early_reply = reply_rx.recv_timeout(Duration::from_secs(2));
        let early_cancelled = matches!(&early_reply, Ok(resp) if !resp.ok)
            || matches!(&early_reply, Err(mpsc::RecvTimeoutError::Disconnected));
        let early_debug = format!("{early_reply:?}");

        // Release lock cleanly before asserting so the worker always exits boundedly.
        drop(lock_guard);
        let final_reply = match early_reply {
            Ok(resp) => Some(resp),
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => reply_rx.recv_timeout(WAIT_LIMIT).ok(),
        };

        assert!(
            early_cancelled,
            "cancelled cold mail.send must exit promptly (<2s) while mail.lock is still held; early_reply={early_debug}, final_reply={final_reply:?}"
        );

        // After unlock, the same database must be usable and contain zero committed letters.
        let store = open_or_init_store(cold_dir, TEST_CHANNEL)
            .expect("same cold store must open cleanly after unlock");
        assert!(
            list_sent_ids(&store).is_empty(),
            "cancelled cold mail.send must not commit any letter"
        );
    }

    #[test]
    fn cold_existing_store_open_cancels_promptly_while_lock_held() {
        run_cold_store_cancel_while_locked("cold-cancel-existing", true, true);
    }

    #[test]
    fn cold_new_store_init_cancels_promptly_while_lock_held() {
        let cold_temp = OwnedTempDir::new("cold-cancel-new");
        let cold_dir = cold_temp.path().join("mailbox");
        ensure_private_dir(&cold_dir).expect("create cold mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(cold_dir.clone());

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));

        let (dequeued_tx, dequeued_rx) = mpsc::sync_channel::<()>(4);
        let hub_hook: Arc<HubTestHook> = Arc::new(move |pt| {
            if pt == HubTestPoint::WorkerJobDequeued {
                let _ = dequeued_tx.try_send(());
            }
        });
        let (contended_tx, contended_rx) = mpsc::sync_channel::<()>(4);
        let lock_hook: Arc<LockTestHook> = Arc::new(move |pt| {
            if pt == LockTestPoint::HelperContendedFlock {
                let _ = contended_tx.try_send(());
            }
        });

        let lock_guard = FileLockGuard::lock_exclusive(&cold_dir.join("mail.lock"));
        let hub = {
            let _hub_guard = HubTestHookGuard::install(hub_hook);
            let _lock_guard = TestHookGuard::install(lock_hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(cold_dir.clone()))
        };
        hub.set_snapshot_without_sync(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });

        // Prove no format marker, DB, or sidefiles exist before mail.send hits init_new.
        assert!(
            !cold_dir
                .join(super::super::foundation::FORMAT_FILE)
                .exists(),
            "new cold root must have no format marker before mail.send"
        );
        for name in ["mail.db", "mail.db-wal", "mail.db-shm", "mail.db-journal"] {
            assert!(
                !cold_dir.join(name).exists(),
                "new cold root must have no {name} before mail.send"
            );
        }

        let call = Call::default();
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(997),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "cold-new-cancel-canary",
                    "key": "cold-new-cancel-1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: call.clone(),
        });

        dequeued_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("new cold mail.send must be dequeued before lock wait");
        contended_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("new cold mail.send must contend on mail.lock inside init_new");

        let _ = call.test_time_out(false, "nothing was done");
        let early_reply = reply_rx.recv_timeout(Duration::from_secs(2));
        let early_cancelled = matches!(&early_reply, Ok(resp) if !resp.ok)
            || matches!(&early_reply, Err(mpsc::RecvTimeoutError::Disconnected));
        let early_debug = format!("{early_reply:?}");

        drop(lock_guard);
        let final_reply = match early_reply {
            Ok(resp) => Some(resp),
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => reply_rx.recv_timeout(WAIT_LIMIT).ok(),
        };
        assert!(
            early_cancelled,
            "cancelled cold init_new mail.send must exit promptly (<2s) while mail.lock is held; early_reply={early_debug}, final_reply={final_reply:?}"
        );

        let store = open_or_init_store(cold_dir, TEST_CHANNEL)
            .expect("same cold root must init cleanly after unlock");
        store
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("register sender route after unlock");
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                FIXED_RECIPIENT_NAME,
                Some(30),
            )
            .expect("register recipient route after unlock");
        assert!(
            list_sent_ids(&store).is_empty(),
            "cancelled cold init_new must not commit any letter"
        );
    }

    #[test]
    fn cold_existing_sync_then_send_cancels_while_lock_held() {
        let cold_temp = OwnedTempDir::new("cold-cancel-sync-then-send");
        let cold_dir = cold_temp.path().join("mailbox");
        ensure_private_dir(&cold_dir).expect("create cold mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(cold_dir.clone());

        let seeded = MailboxStore::init_new(
            MailboxConfig::new(cold_dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
            Arc::new(SystemClock),
        )
        .expect("seed existing cold store");
        seeded
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("register sender");
        seeded
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                FIXED_RECIPIENT_NAME,
                Some(30),
            )
            .expect("register recipient");
        drop(seeded);

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));

        let (dequeued_tx, dequeued_rx) = mpsc::sync_channel::<()>(4);
        let (sync_done_tx, sync_done_rx) = mpsc::sync_channel::<()>(4);
        let hub_hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued => {
                let _ = dequeued_tx.try_send(());
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = sync_done_tx.try_send(());
            }
            _ => {}
        });
        let (contended_tx, contended_rx) = mpsc::sync_channel::<()>(4);
        let lock_hook: Arc<LockTestHook> = Arc::new(move |pt| {
            if pt == LockTestPoint::HelperContendedFlock {
                let _ = contended_tx.try_send(());
            }
        });

        let lock_guard = FileLockGuard::lock_exclusive(&cold_dir.join("mail.lock"));
        let hub = {
            let _hub_guard = HubTestHookGuard::install(hub_hook);
            let _lock_guard = TestHookGuard::install(lock_hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(cold_dir.clone()))
        };
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });

        // Prove the background Sync job itself is dequeued and blocked on mail.lock first.
        dequeued_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("background Sync job must be dequeued first");
        contended_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("background Sync must be blocked on cold mail.lock");

        // Enqueue mail.send behind the blocked Sync, then cancel before it can be dequeued.
        let call = Call::default();
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(999),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "queued-behind-sync-canary",
                    "key": "queued-sync-cancel-1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: call.clone(),
        });
        assert!(
            dequeued_rx.try_recv().is_err(),
            "mail.send must remain queued behind the blocked Sync job"
        );
        let _ = call.test_time_out(false, "nothing was done");

        // Release Sync's lock and wait boundedly for the worker to drain.
        drop(lock_guard);
        let _ = sync_done_rx.recv_timeout(WAIT_LIMIT);
        if let Ok(resp) = reply_rx.recv_timeout(Duration::from_millis(500)) {
            assert!(
                !resp.ok,
                "cancelled mail.send queued behind Sync must never succeed: {resp:?}"
            );
        }

        let store = open_or_init_store(cold_dir, TEST_CHANNEL)
            .expect("same cold store must open cleanly after unlock");
        assert!(
            list_sent_ids(&store).is_empty(),
            "cancelled mail.send queued behind Sync must not commit any letter"
        );
    }

    type SameRootInitWaitHook = Arc<dyn Fn(&Path) + Send + Sync>;

    thread_local! {
        static SAME_ROOT_INIT_WAIT_HOOK: std::cell::RefCell<Option<SameRootInitWaitHook>> =
            const { std::cell::RefCell::new(None) };
        static SAME_ROOT_INIT_BEFORE_TRY_LOCK_HOOK: std::cell::RefCell<Option<SameRootInitWaitHook>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn fire_same_root_init_wait_hook(dir: &Path) {
        let hook = SAME_ROOT_INIT_WAIT_HOOK.with(|slot| slot.borrow().clone());
        if let Some(hook) = hook {
            hook(dir);
        }
    }

    pub(super) fn fire_same_root_init_before_try_lock_hook(dir: &Path) {
        let hook = SAME_ROOT_INIT_BEFORE_TRY_LOCK_HOOK.with(|slot| slot.borrow().clone());
        if let Some(hook) = hook {
            hook(dir);
        }
    }

    struct SameRootInitBeforeTryLockHookGuard(Option<SameRootInitWaitHook>);

    impl SameRootInitBeforeTryLockHookGuard {
        fn install(hook: SameRootInitWaitHook) -> Self {
            let prev =
                SAME_ROOT_INIT_BEFORE_TRY_LOCK_HOOK.with(|slot| slot.borrow_mut().replace(hook));
            Self(prev)
        }
    }

    impl Drop for SameRootInitBeforeTryLockHookGuard {
        fn drop(&mut self) {
            let prev = self.0.take();
            SAME_ROOT_INIT_BEFORE_TRY_LOCK_HOOK.with(|slot| {
                *slot.borrow_mut() = prev;
            });
        }
    }

    fn read_durable_routes(dir: &Path, profile_id: &str) -> Vec<(String, String, String, i64)> {
        let db_path = dir.join(super::super::foundation::DB_FILE);
        let wait = LockWait::with_timeout(WAIT_LIMIT);
        let deadline = std::time::Instant::now() + WAIT_LIMIT;
        loop {
            let _guard = crate::local_store::StoreLock::acquire_until(
                dir,
                super::super::foundation::LOCK_FILE,
                &wait,
                deadline,
            )
            .expect("acquire mail.lock for read_durable_routes");
            let mut engine =
                match crate::local_store::open_engine(EngineKind::Rsqlite, &db_path, true) {
                    Ok(e) => e,
                    Err(crate::local_store::StoreError::Busy(_))
                        if std::time::Instant::now() < deadline =>
                    {
                        drop(_guard);
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(err) => panic!("open mail db for read_durable_routes failed: {err}"),
                };
            let rows = match engine.query(
                "SELECT tab_id, name, state, rev FROM mail_routes WHERE profile_id = ?1",
                &[crate::local_store::SqlValue::Text(profile_id.to_owned())],
            ) {
                Ok(rows) => rows,
                Err(crate::local_store::StoreError::Busy(_))
                    if std::time::Instant::now() < deadline =>
                {
                    drop(_guard);
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(err) => panic!("query mail_routes failed: {err}"),
            };
            return rows
                .into_iter()
                .map(|r| {
                    let tab_id = r[0].as_text().expect("tab_id").to_owned();
                    let name = r[1].as_text().expect("name").to_owned();
                    let state = r[2].as_text().expect("state").to_owned();
                    let rev = r[3].as_i64().expect("rev");
                    (tab_id, name, state, rev)
                })
                .collect();
        }
    }

    struct SameRootInitWaitHookGuard(Option<SameRootInitWaitHook>);

    impl SameRootInitWaitHookGuard {
        fn install(hook: SameRootInitWaitHook) -> Self {
            let prev = SAME_ROOT_INIT_WAIT_HOOK.with(|slot| slot.borrow_mut().replace(hook));
            Self(prev)
        }
    }

    impl Drop for SameRootInitWaitHookGuard {
        fn drop(&mut self) {
            let prev = self.0.take();
            SAME_ROOT_INIT_WAIT_HOOK.with(|slot| {
                *slot.borrow_mut() = prev;
            });
        }
    }

    #[test]
    fn second_same_root_cold_open_cancels_promptly_while_first_holds_init_lock() {
        let cold_temp = OwnedTempDir::new("same-root-cancel");
        let cold_dir = cold_temp.path().join("mailbox");
        ensure_private_dir(&cold_dir).expect("create cold mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(cold_dir.clone());

        let init_lock = root_init_lock(&cold_dir);
        let first_guard = init_lock.lock().unwrap_or_else(PoisonError::into_inner);

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_for_thread = CancelFlag::from_shared(Arc::clone(&cancel_flag));
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (done_tx, done_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let dir_for_waiter = cold_dir.clone();
        let expected_dir = cold_dir.clone();

        let waiter = thread::spawn(move || {
            let hook: SameRootInitWaitHook = Arc::new(move |dir| {
                if dir == expected_dir.as_path() {
                    let _ = entered_tx.try_send(());
                }
            });
            let _hook_guard = SameRootInitWaitHookGuard::install(hook);
            let outcome = match open_or_init_store_with_cancel(
                dir_for_waiter,
                TEST_CHANNEL,
                Some(cancel_for_thread),
            ) {
                Ok(_) => Ok(()),
                Err(MailboxError::Cancelled { message }) => Err(format!("cancelled:{message}")),
                Err(other) => Err(format!("other:{other}")),
            };
            let _ = done_tx.send(outcome);
        });

        entered_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("second cold open must reach same-root init_lock wait");

        cancel_flag.store(true, Ordering::Release);
        let early = done_rx.recv_timeout(Duration::from_secs(2));
        let cancelled_while_held = matches!(&early, Ok(Err(msg)) if msg.starts_with("cancelled:"));

        // Always release lock and join worker before asserting so RED never hangs.
        drop(first_guard);
        let _ = waiter.join();
        let format_exists = cold_dir
            .join(super::super::foundation::FORMAT_FILE)
            .exists();

        assert!(
            cancelled_while_held,
            "second same-root cold open must return Cancelled promptly (<2s) while first holds init_lock; early={early:?}"
        );
        assert!(
            !format_exists,
            "cancelled second cold open must not create format marker or open store"
        );
    }

    #[test]
    fn two_concurrent_same_root_cold_opens_reuse_single_store_instance() {
        let shared_temp = OwnedTempDir::new("same-root-reuse");
        let shared_dir = shared_temp.path().join("mailbox");
        ensure_private_dir(&shared_dir).expect("create shared mailbox dir");
        let _shared_reg = BeginRegistryGuard(shared_dir.clone());

        let other_temp = OwnedTempDir::new("same-root-other");
        let other_dir = other_temp.path().join("mailbox");
        ensure_private_dir(&other_dir).expect("create other mailbox dir");
        let _other_reg = BeginRegistryGuard(other_dir.clone());

        let init_lock = root_init_lock(&shared_dir);
        let hold_guard = init_lock.lock().unwrap_or_else(PoisonError::into_inner);

        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(2);
        let spawn_opener = |dir: PathBuf, tx: mpsc::SyncSender<()>| {
            let expected = dir.clone();
            thread::spawn(move || {
                let hook: SameRootInitWaitHook = Arc::new(move |d| {
                    if d == expected.as_path() {
                        let _ = tx.try_send(());
                    }
                });
                let _hook_guard = SameRootInitWaitHookGuard::install(hook);
                open_or_init_store_with_cancel(dir, TEST_CHANNEL, None)
            })
        };

        let t1 = spawn_opener(shared_dir.clone(), entered_tx.clone());
        let t2 = spawn_opener(shared_dir.clone(), entered_tx);

        entered_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("first opener must reach init_lock");
        entered_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("second opener must reach init_lock");

        // Unrelated root must still open while shared_dir's init_lock is held.
        let other_store = open_or_init_store(other_dir, TEST_CHANNEL)
            .expect("unrelated root must open while shared_dir holds init_lock");

        drop(hold_guard);
        let s1 = t1
            .join()
            .expect("opener 1 join")
            .expect("opener 1 must succeed");
        let s2 = t2
            .join()
            .expect("opener 2 join")
            .expect("opener 2 must succeed");

        assert!(
            Arc::ptr_eq(&s1, &s2),
            "concurrent cold opens of the same root must reuse the single store instance"
        );
        assert!(
            !Arc::ptr_eq(&s1, &other_store),
            "distinct roots must stay isolated store instances"
        );
    }

    #[test]
    fn ordinary_rename_and_close_retry_after_two_tx_failures_without_mail_traffic() {
        let temp = OwnedTempDir::new("ordinary-sync-retry");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create private mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(dir.clone());

        let worker_tid: Arc<Mutex<Option<thread::ThreadId>>> = Arc::new(Mutex::new(None));
        let worker_tid_for_hook = Arc::clone(&worker_tid);
        let worker_tid_for_fault = Arc::clone(&worker_tid);

        let armed = Arc::new(AtomicBool::new(false));
        let armed_for_fault = Arc::clone(&armed);
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_fault = Arc::clone(&attempts);
        let (third_tx, third_rx) = mpsc::sync_channel::<()>(1);
        let third_once = Arc::new(AtomicBool::new(false));

        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::MidTransactionBeforeCommit
                && armed_for_fault.load(Ordering::SeqCst)
            {
                let is_worker = {
                    let slot = worker_tid_for_fault
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    *slot == Some(thread::current().id())
                };
                if is_worker {
                    let n = attempts_for_fault.fetch_add(1, Ordering::SeqCst) + 1;
                    if n <= 2 {
                        return Err(MailboxError::Io {
                            message: format!("injected ordinary sync failure {n}"),
                        });
                    }
                    if !third_once.swap(true, Ordering::SeqCst) {
                        let _ = third_tx.try_send(());
                    }
                }
            }
            Ok(())
        });

        let store = Arc::new(
            MailboxStore::init_new(
                MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
                Arc::new(SystemClock),
            )
            .expect("init store")
            .with_fault_hook(fault),
        );
        store
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("register sender");
        store
            .register_route(TEST_PROFILE, TAB_B, "ws-tx", "orig-name", Some(20))
            .expect("register TAB_B");
        let initial_rev = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("initial TAB_B")
            .3;
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.clone(), Arc::clone(&store));

        let (done_tx, done_rx) = mpsc::sync_channel::<()>(8);
        let hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued => {
                *worker_tid_for_hook
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(thread::current().id());
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = done_tx.try_send(());
            }
            _ => {}
        });
        let hub = {
            let _guard = HubTestHookGuard::install(hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
        };

        // Warm snapshot with original route name and open state.
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "orig-name".to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
            ],
            live_tabs: vec![],
        });
        done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("initial warm snapshot sync");

        // Arm two transient failures for the ordinary rename+close (NO pending_deact, NO mail.*).
        armed.store(true, Ordering::SeqCst);
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "renamed-b".to_owned(),
                    numeric_session_id: Some(20),
                    open: false,
                },
            ],
            live_tabs: vec![],
        });

        let recovered = third_rx.recv_timeout(Duration::from_secs(2));
        armed.store(false, Ordering::SeqCst);
        let _ = done_rx.recv_timeout(WAIT_LIMIT);
        let total_attempts = attempts.load(Ordering::SeqCst);

        assert!(
            recovered.is_ok(),
            "ordinary rename/close with no pending_deact and no mail.* traffic must retry after two transient failures; attempts={total_attempts}"
        );
        assert_eq!(
            total_attempts, 3,
            "expected exactly two failures followed by one successful retry"
        );
        let routes = read_durable_routes(&dir, TEST_PROFILE);
        let (_, b_name, b_state, b_rev) = routes
            .iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("TAB_B route");
        assert_eq!(b_name, "renamed-b");
        assert_eq!(b_state, "closed");
        assert!(
            *b_rev > initial_rev,
            "ordinary rename/close must advance rev ({initial_rev} -> {b_rev})"
        );
        assert!(
            !routes.iter().any(|(_, name, _, _)| name == "orig-name"),
            "old route name must not remain after rename"
        );
    }

    #[test]
    fn persistent_ordinary_sync_failure_stops_after_bounded_retries() {
        let temp = OwnedTempDir::new("ordinary-sync-bounded");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create private mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(dir.clone());

        let worker_tid: Arc<Mutex<Option<thread::ThreadId>>> = Arc::new(Mutex::new(None));
        let worker_tid_for_hook = Arc::clone(&worker_tid);
        let worker_tid_for_fault = Arc::clone(&worker_tid);

        let armed = Arc::new(AtomicBool::new(false));
        let armed_for_fault = Arc::clone(&armed);
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_fault = Arc::clone(&attempts);
        let (attempt_tx, attempt_rx) = mpsc::sync_channel::<usize>(16);

        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::MidTransactionBeforeCommit
                && armed_for_fault.load(Ordering::SeqCst)
            {
                let is_worker = {
                    let slot = worker_tid_for_fault
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    *slot == Some(thread::current().id())
                };
                if is_worker {
                    let n = attempts_for_fault.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = attempt_tx.try_send(n);
                    return Err(MailboxError::Io {
                        message: "permanent ordinary sync failure".into(),
                    });
                }
            }
            Ok(())
        });

        let store = Arc::new(
            MailboxStore::init_new(
                MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
                Arc::new(SystemClock),
            )
            .expect("init store")
            .with_fault_hook(fault),
        );
        store
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("register sender");
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.clone(), Arc::clone(&store));

        let (done_tx, done_rx) = mpsc::sync_channel::<()>(16);
        let hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued => {
                *worker_tid_for_hook
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(thread::current().id());
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = done_tx.try_send(());
            }
            _ => {}
        });
        let hub = {
            let _guard = HubTestHookGuard::install(hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir))
        };

        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![RouteSnapshot {
                profile_id: TEST_PROFILE.to_owned(),
                tab_id: TAB_A.to_owned(),
                workspace: "ws-tx".to_owned(),
                name: "sender".to_owned(),
                numeric_session_id: Some(10),
                open: true,
            }],
            live_tabs: vec![],
        });
        done_rx.recv_timeout(WAIT_LIMIT).expect("initial sync");

        armed.store(true, Ordering::SeqCst);
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![RouteSnapshot {
                profile_id: TEST_PROFILE.to_owned(),
                tab_id: TAB_A.to_owned(),
                workspace: "ws-tx".to_owned(),
                name: "sender-renamed".to_owned(),
                numeric_session_id: Some(10),
                open: true,
            }],
            live_tabs: vec![],
        });

        // Wait for deterministic attempt events until retries stop (exceeding SYNC_RETRY_MAX=320ms)
        // or a bounded runaway cap is hit so an infinite loop never hangs the test.
        let max_expected = (MAX_SYNC_RETRIES as usize) + 1;
        let idle_quiet = SYNC_RETRY_MAX + Duration::from_millis(130);
        let first_attempt = attempt_rx.recv_timeout(WAIT_LIMIT);
        let mut observed = usize::from(first_attempt.is_ok());
        while observed < max_expected + 3 {
            match attempt_rx.recv_timeout(idle_quiet) {
                Ok(_) => observed += 1,
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let count_after_window = attempts.load(Ordering::SeqCst);
        let quiet_extra = attempt_rx.recv_timeout(idle_quiet);
        let count_later = attempts.load(Ordering::SeqCst);
        armed.store(false, Ordering::SeqCst);
        drop(hub);

        assert!(
            count_after_window >= 3,
            "persistent ordinary sync failure must actually enter bounded retry (>2 attempts); got {count_after_window}"
        );
        assert!(
            count_after_window <= max_expected,
            "persistent sync failure must stop within MAX_SYNC_RETRIES: got {count_after_window}"
        );
        assert!(
            matches!(quiet_extra, Err(mpsc::RecvTimeoutError::Timeout)),
            "no further retry attempt may fire after budget exhausted: {quiet_extra:?}"
        );
        assert_eq!(
            count_later, count_after_window,
            "persistent sync failure must not spin or retry forever after budget exhausted"
        );
    }

    #[test]
    fn same_root_warm_store_rejects_mismatched_channel_and_preserves_state() {
        const CHANNEL_B: &str = "mismatched-channel-b";

        let temp = OwnedTempDir::new("same-root-channel-mismatch");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(dir.clone());

        let store_a =
            open_or_init_store(dir.clone(), TEST_CHANNEL).expect("warm store for channel A");
        store_a
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("register sender on channel A");
        let rev_before = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_A)
            .expect("TAB_A route")
            .3;
        let bell_before =
            fs::read(dir.join(super::super::foundation::BELL_FILE)).expect("read bell before");

        // 1. Warm fast-path request for channel B on the same root must be refused.
        let fast_err = open_or_init_store_with_cancel(dir.clone(), CHANNEL_B, None);
        assert!(
            matches!(fast_err, Err(MailboxError::IncompatibleFormat { .. })),
            "warm fast-path must reject mismatched channel B on channel A root"
        );

        // 2. Positive control: same channel A reuses the exact Arc<MailboxStore>.
        let reused =
            open_or_init_store_with_cancel(dir.clone(), TEST_CHANNEL, None).expect("reuse A");
        assert!(
            Arc::ptr_eq(&reused, &store_a),
            "same channel A must reuse the existing store instance"
        );

        // 3. Queued waiter path: channel B waits behind first init of channel A,
        //    then re-checks registry after lock release and must still be refused.
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&dir);
        let init_lock = root_init_lock(&dir);
        let hold_guard = init_lock.lock().unwrap_or_else(PoisonError::into_inner);

        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let dir_for_b = dir.clone();
        let expected = dir.clone();
        let waiter_b = thread::spawn(move || {
            let hook: SameRootInitWaitHook = Arc::new(move |d| {
                if d == expected.as_path() {
                    let _ = entered_tx.try_send(());
                }
            });
            let _hook_guard = SameRootInitWaitHookGuard::install(hook);
            open_or_init_store_with_cancel(dir_for_b, CHANNEL_B, None).map(|_| ())
        });

        entered_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("queued channel B waiter must hit init_lock WouldBlock");
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.clone(), Arc::clone(&store_a));
        drop(hold_guard);
        let queued_res = waiter_b.join().expect("join queued waiter B");
        assert!(
            matches!(queued_res, Err(MailboxError::IncompatibleFormat { .. })),
            "queued waiter for channel B must be rejected after channel A warms registry: {queued_res:?}"
        );

        // Channel A route, rev, and bell remain completely unchanged.
        let routes_after = read_durable_routes(&dir, TEST_PROFILE);
        let (_, _, _, a_rev_after) = routes_after
            .iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_A)
            .expect("TAB_A still present");
        assert_eq!(*a_rev_after, rev_before, "channel A rev must not change");
        assert_eq!(
            fs::read(dir.join(super::super::foundation::BELL_FILE)).expect("read bell after"),
            bell_before,
            "channel A bell must not change"
        );
    }

    #[test]
    fn acquire_root_init_lock_rejects_after_deadline_even_if_lock_becomes_free() {
        let temp = OwnedTempDir::new("init-lock-deadline");
        let dir = temp.path().join("mailbox");
        let init_lock_arc = Arc::new(Mutex::new(()));

        // Case 1: waiter hits WouldBlock, passes cancel check, pauses BEFORE try_lock
        // while holder still holds the lock. Deadline expires, holder drops the lock,
        // then waiter runs try_lock — it must reject as Busy rather than returning Ok(guard).
        let guard = init_lock_arc.lock().unwrap_or_else(PoisonError::into_inner);
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (paused_tx, paused_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let release_rx = Arc::new(Mutex::new(release_rx));
        let (done_tx, done_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let once = Arc::new(AtomicBool::new(false));
        let expected = dir.clone();
        let expected_pause = dir.clone();
        let dir_for_thread = dir.clone();
        let lock_for_thread = Arc::clone(&init_lock_arc);
        let waiter = thread::spawn(move || {
            let wait_hook: SameRootInitWaitHook = Arc::new(move |d| {
                if d == expected.as_path() {
                    let _ = entered_tx.try_send(());
                }
            });
            let pause_hook: SameRootInitWaitHook = Arc::new(move |d| {
                if d == expected_pause.as_path() && !once.swap(true, Ordering::SeqCst) {
                    let _ = paused_tx.try_send(());
                    let rx = release_rx.lock().unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                }
            });
            let _wait_guard = SameRootInitWaitHookGuard::install(wait_hook);
            let _pause_guard = SameRootInitBeforeTryLockHookGuard::install(pause_hook);
            let res = acquire_root_init_lock(
                &dir_for_thread,
                &lock_for_thread,
                Duration::from_millis(80),
                None,
            )
            .map(|_| ())
            .map_err(|e| format!("{e:?}"));
            let _ = done_tx.send(res);
        });

        entered_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("waiter must hit WouldBlock");
        paused_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("waiter must pause after cancel check and before try_lock");
        // Wait until the 80ms deadline has elapsed while holder still holds the lock,
        // then release the lock right before unblocking waiter's try_lock.
        thread::sleep(Duration::from_millis(120));
        drop(guard);
        let _ = release_tx.try_send(());
        let outcome = done_rx.recv_timeout(WAIT_LIMIT).expect("waiter done");
        let _ = waiter.join();
        assert!(
            matches!(outcome, Err(ref msg) if msg.contains("Busy")),
            "waiter whose deadline already expired before try_lock must return Busy even if lock became free: {outcome:?}"
        );

        // Case 2: waiter hits WouldBlock, passes cancel check, pauses BEFORE try_lock
        // while holder still holds the lock. Cancel fires, holder drops the lock,
        // then waiter runs try_lock — it must reject as Cancelled rather than returning Ok(guard).
        let guard2 = init_lock_arc.lock().unwrap_or_else(PoisonError::into_inner);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_flag = CancelFlag::from_shared(Arc::clone(&cancel));
        let (entered2_tx, entered2_rx) = mpsc::sync_channel::<()>(1);
        let (paused2_tx, paused2_rx) = mpsc::sync_channel::<()>(1);
        let (release2_tx, release2_rx) = mpsc::sync_channel::<()>(1);
        let release2_rx = Arc::new(Mutex::new(release2_rx));
        let (done2_tx, done2_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let once2 = Arc::new(AtomicBool::new(false));
        let expected2 = dir.clone();
        let expected2_pause = dir.clone();
        let dir2 = dir;
        let lock2 = Arc::clone(&init_lock_arc);
        let waiter2 = thread::spawn(move || {
            let wait_hook: SameRootInitWaitHook = Arc::new(move |d| {
                if d == expected2.as_path() {
                    let _ = entered2_tx.try_send(());
                }
            });
            let pause_hook: SameRootInitWaitHook = Arc::new(move |d| {
                if d == expected2_pause.as_path() && !once2.swap(true, Ordering::SeqCst) {
                    let _ = paused2_tx.try_send(());
                    let rx = release2_rx.lock().unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                }
            });
            let _wait_guard = SameRootInitWaitHookGuard::install(wait_hook);
            let _pause_guard = SameRootInitBeforeTryLockHookGuard::install(pause_hook);
            let res = acquire_root_init_lock(&dir2, &lock2, WAIT_LIMIT, Some(&cancel_flag))
                .map(|_| ())
                .map_err(|e| format!("{e:?}"));
            let _ = done2_tx.send(res);
        });

        entered2_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("waiter2 must hit WouldBlock");
        paused2_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("waiter2 must pause after cancel check and before try_lock");
        cancel.store(true, Ordering::Release);
        drop(guard2);
        let _ = release2_tx.try_send(());
        let outcome2 = done2_rx.recv_timeout(WAIT_LIMIT).expect("waiter2 done");
        let _ = waiter2.join();
        assert!(
            matches!(outcome2, Err(ref msg) if msg.contains("Cancelled")),
            "cancelled waiter before try_lock must return Cancelled even if lock became free: {outcome2:?}"
        );
    }

    type BeforeStoreWaitHook = Arc<dyn Fn(&Path, std::time::Instant) + Send + Sync>;

    thread_local! {
        static TEST_LOCK_TIMEOUT_OVERRIDE: std::cell::Cell<Option<Duration>> =
            const { std::cell::Cell::new(None) };
        static BEFORE_STORE_WAIT_HOOK: std::cell::RefCell<Option<BeforeStoreWaitHook>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn test_lock_timeout_override() -> Option<Duration> {
        TEST_LOCK_TIMEOUT_OVERRIDE.with(std::cell::Cell::get)
    }

    pub(super) fn fire_before_store_wait_hook(dir: &Path, deadline: std::time::Instant) {
        let hook = BEFORE_STORE_WAIT_HOOK.with(|slot| slot.borrow().clone());
        if let Some(hook) = hook {
            hook(dir, deadline);
        }
    }

    struct TestLockTimeoutGuard(Option<Duration>);

    impl TestLockTimeoutGuard {
        fn install(timeout: Duration) -> Self {
            let prev = TEST_LOCK_TIMEOUT_OVERRIDE.with(|slot| slot.replace(Some(timeout)));
            Self(prev)
        }
    }

    impl Drop for TestLockTimeoutGuard {
        fn drop(&mut self) {
            TEST_LOCK_TIMEOUT_OVERRIDE.with(|slot| slot.set(self.0));
        }
    }

    struct BeforeStoreWaitHookGuard(Option<BeforeStoreWaitHook>);

    impl BeforeStoreWaitHookGuard {
        fn install(hook: BeforeStoreWaitHook) -> Self {
            let prev = BEFORE_STORE_WAIT_HOOK.with(|slot| slot.borrow_mut().replace(hook));
            Self(prev)
        }
    }

    impl Drop for BeforeStoreWaitHookGuard {
        fn drop(&mut self) {
            let prev = self.0.take();
            BEFORE_STORE_WAIT_HOOK.with(|slot| {
                *slot.borrow_mut() = prev;
            });
        }
    }

    #[test]
    fn cold_existing_store_rejects_busy_when_original_deadline_passed_before_store_wait() {
        let temp = OwnedTempDir::new("budget-expired-existing");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(dir.clone());

        let seeded = MailboxStore::init_new(
            MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
            Arc::new(SystemClock),
        )
        .expect("seed existing store");
        seeded
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("register sender");
        drop(seeded);

        let db_path = dir.join(super::super::foundation::DB_FILE);
        let marker_path = dir.join(super::super::foundation::FORMAT_FILE);
        let db_before = fs::read(&db_path).expect("read db before");
        let marker_before = fs::read(&marker_path).expect("read marker before");

        let lock_guard = FileLockGuard::lock_exclusive(&dir.join("mail.lock"));
        let (paused_tx, paused_rx) = mpsc::sync_channel::<std::time::Instant>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let expected = dir.clone();
        let dir_for_waiter = dir.clone();

        let waiter = thread::spawn(move || {
            let _timeout_guard = TestLockTimeoutGuard::install(Duration::from_millis(150));
            let hook: BeforeStoreWaitHook = Arc::new(move |d, deadline| {
                if d == expected.as_path() {
                    let _ = paused_tx.try_send(deadline);
                    let rx = resume_rx.lock().unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                }
            });
            let _hook_guard = BeforeStoreWaitHookGuard::install(hook);
            open_or_init_store_with_cancel(dir_for_waiter, TEST_CHANNEL, None).map(|_| ())
        });

        let orig_deadline = paused_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("waiter must pause after computing remaining and before store lock wait");
        // Hold until the original single monotonic deadline genuinely expires,
        // then drop mail.lock and release waiter into open_existing_with_wait.
        while std::time::Instant::now() < orig_deadline {
            let left = orig_deadline.saturating_duration_since(std::time::Instant::now());
            thread::sleep(left.min(Duration::from_millis(10)));
        }
        drop(lock_guard);
        let _ = resume_tx.try_send(());
        let outcome = waiter.join().expect("waiter join");

        assert!(
            matches!(outcome, Err(MailboxError::Busy { .. })),
            "existing cold open whose original deadline passed before store lock wait must reject as Busy: {outcome:?}"
        );
        assert_eq!(
            fs::read(&db_path).expect("read db after"),
            db_before,
            "existing DB must not be modified after expired deadline"
        );
        assert_eq!(
            fs::read(&marker_path).expect("read marker after"),
            marker_before,
            "existing format marker must not be modified after expired deadline"
        );
    }

    #[test]
    fn cold_new_store_rejects_busy_when_original_deadline_passed_before_store_wait() {
        let temp = OwnedTempDir::new("budget-expired-new");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create empty mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(dir.clone());

        let lock_guard = FileLockGuard::lock_exclusive(&dir.join("mail.lock"));
        let (paused_tx, paused_rx) = mpsc::sync_channel::<std::time::Instant>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let expected = dir.clone();
        let dir_for_waiter = dir.clone();

        let waiter = thread::spawn(move || {
            let _timeout_guard = TestLockTimeoutGuard::install(Duration::from_millis(150));
            let hook: BeforeStoreWaitHook = Arc::new(move |d, deadline| {
                if d == expected.as_path() {
                    let _ = paused_tx.try_send(deadline);
                    let rx = resume_rx.lock().unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                }
            });
            let _hook_guard = BeforeStoreWaitHookGuard::install(hook);
            open_or_init_store_with_cancel(dir_for_waiter, TEST_CHANNEL, None).map(|_| ())
        });

        let orig_deadline = paused_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("waiter must pause after computing remaining and before store lock wait");
        while std::time::Instant::now() < orig_deadline {
            let left = orig_deadline.saturating_duration_since(std::time::Instant::now());
            thread::sleep(left.min(Duration::from_millis(10)));
        }
        drop(lock_guard);
        let _ = resume_tx.try_send(());
        let outcome = waiter.join().expect("waiter join");

        assert!(
            matches!(outcome, Err(MailboxError::Busy { .. })),
            "new cold init whose original deadline passed before store lock wait must reject as Busy: {outcome:?}"
        );
        assert!(
            !dir.join(super::super::foundation::FORMAT_FILE).exists(),
            "expired cold init must not create format marker"
        );
        assert!(
            !dir.join(super::super::foundation::DB_FILE).exists(),
            "expired cold init must not create database file"
        );
    }

    #[test]
    fn cold_store_with_remaining_budget_succeeds_before_original_deadline() {
        let temp = OwnedTempDir::new("budget-valid-control");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create empty mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(dir.clone());

        let lock_guard = FileLockGuard::lock_exclusive(&dir.join("mail.lock"));
        let (paused_tx, paused_rx) = mpsc::sync_channel::<std::time::Instant>(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel::<()>(1);
        let resume_rx = Arc::new(Mutex::new(resume_rx));
        let expected = dir.clone();
        let dir_for_waiter = dir.clone();

        let waiter = thread::spawn(move || {
            let _timeout_guard = TestLockTimeoutGuard::install(WAIT_LIMIT);
            let hook: BeforeStoreWaitHook = Arc::new(move |d, deadline| {
                if d == expected.as_path() {
                    let _ = paused_tx.try_send(deadline);
                    let rx = resume_rx.lock().unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                }
            });
            let _hook_guard = BeforeStoreWaitHookGuard::install(hook);
            open_or_init_store_with_cancel(dir_for_waiter, TEST_CHANNEL, None).map(|_| ())
        });

        let orig_deadline = paused_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("waiter must pause before store lock wait");
        drop(lock_guard);
        let _ = resume_tx.try_send(());
        assert!(
            std::time::Instant::now() < orig_deadline,
            "positive control must release before original deadline"
        );
        let outcome = waiter.join().expect("waiter join");
        assert!(
            outcome.is_ok(),
            "cold init with remaining budget before original deadline must succeed: {outcome:?}"
        );
    }

    #[test]
    fn mail_reconcile_acks_committed_gen_so_queued_stale_sync_cannot_regress_route() {
        let temp = OwnedTempDir::new("mail-ack-stale-sync");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(dir.clone());

        let store = Arc::new(
            MailboxStore::init_new(
                MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
                Arc::new(SystemClock),
            )
            .expect("init store"),
        );
        store
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("register sender");
        store
            .register_route(TEST_PROFILE, TAB_B, "ws-tx", "name-a", Some(20))
            .expect("register TAB_B");
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                FIXED_RECIPIENT_NAME,
                Some(30),
            )
            .expect("register fixed recipient");
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.clone(), Arc::clone(&store));

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));

        let phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let phase_h = Arc::clone(&phase);
        let after_job_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let after_job_h = Arc::clone(&after_job_count);

        let (mail_deq_tx, mail_deq_rx) = mpsc::sync_channel::<()>(1);
        let (mail_deq_go_tx, mail_deq_go_rx) = mpsc::sync_channel::<()>(1);
        let mail_deq_go_rx = Arc::new(Mutex::new(mail_deq_go_rx));

        let (after_mail_tx, after_mail_rx) = mpsc::sync_channel::<()>(1);
        let (after_mail_go_tx, after_mail_go_rx) = mpsc::sync_channel::<()>(1);
        let after_mail_go_rx = Arc::new(Mutex::new(after_mail_go_rx));

        let (after_sync2_tx, after_sync2_rx) = mpsc::sync_channel::<()>(1);
        let (after_sync2_go_tx, after_sync2_go_rx) = mpsc::sync_channel::<()>(1);
        let after_sync2_go_rx = Arc::new(Mutex::new(after_sync2_go_rx));

        let (idle_tx, idle_rx) = mpsc::sync_channel::<()>(8);

        let hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued if phase_h.load(Ordering::SeqCst) == 1 => {
                phase_h.store(2, Ordering::SeqCst);
                let _ = mail_deq_tx.try_send(());
                let rx = mail_deq_go_rx
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let _ = rx.recv_timeout(WAIT_LIMIT);
            }
            HubTestPoint::AfterWorkerJobBeforeDirtyCheck if phase_h.load(Ordering::SeqCst) == 2 => {
                let n = after_job_h.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    let _ = after_mail_tx.try_send(());
                    let rx = after_mail_go_rx
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                } else if n == 2 {
                    let _ = after_sync2_tx.try_send(());
                    let rx = after_sync2_go_rx
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                }
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = idle_tx.try_send(());
            }
            _ => {}
        });

        let hub = {
            let _guard = HubTestHookGuard::install(hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
        };

        let make_snap = |name_b: &str| LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: name_b.to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        };

        // Initial warm snapshot (gen 1).
        hub.update_snapshot(make_snap("name-a"));
        idle_rx.recv_timeout(WAIT_LIMIT).expect("initial sync idle");

        // Enqueue mail.send and pause immediately after dequeue.
        phase.store(1, Ordering::SeqCst);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(1101),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "mail-ack-canary",
                    "key": "mail-ack-k1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        mail_deq_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("mail job must be dequeued and paused");

        // While mail job is paused, enqueue gen 2 ("name-b") and gen 3 ("name-c").
        hub.update_snapshot(make_snap("name-b"));
        hub.update_snapshot(make_snap("name-c"));

        // Release mail job so it reconciles latest snapshot (gen 3: "name-c") and commits mail.send.
        let _ = mail_deq_go_tx.try_send(());
        after_mail_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("worker must finish mail job before queued Sync(gen=2)");
        let mail_reply = reply_rx.recv_timeout(WAIT_LIMIT).expect("mail reply");
        assert!(mail_reply.ok, "mail.send must succeed: {mail_reply:?}");

        let (_, name_after_mail, _, rev_after_mail) = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("TAB_B after mail");
        let bell_after_mail =
            fs::read(dir.join(super::super::foundation::BELL_FILE)).expect("bell after mail");
        assert_eq!(
            name_after_mail, "name-c",
            "mail reconcile must have persisted latest gen 3 name-c"
        );

        // Release worker to process the next queued job (Sync(gen=2: "name-b")) and pause before gen 3.
        let _ = after_mail_go_tx.try_send(());
        let saw_sync2 = after_sync2_rx.recv_timeout(WAIT_LIMIT);
        let (_, name_after_sync2, _, rev_after_sync2) = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("TAB_B after sync2");
        let bell_after_sync2 =
            fs::read(dir.join(super::super::foundation::BELL_FILE)).expect("bell after sync2");

        // Always release and drain worker before asserting so tests never hang.
        let _ = after_sync2_go_tx.try_send(());
        while idle_rx.try_recv().is_ok() {}
        let _ = idle_rx.recv_timeout(WAIT_LIMIT);
        let (_, name_final, _, rev_final) = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("TAB_B final");
        let bell_final =
            fs::read(dir.join(super::super::foundation::BELL_FILE)).expect("bell final");

        assert!(saw_sync2.is_ok(), "queued Sync(gen=2) must be drained");
        assert_eq!(
            name_after_sync2, "name-c",
            "stale Sync(gen=2) must NOT regress already-committed gen 3 'name-c' back to 'name-b'"
        );
        assert_eq!(
            rev_after_sync2, rev_after_mail,
            "stale Sync(gen=2) must NOT bump rev after mail reconcile already committed gen 3"
        );
        assert_eq!(
            bell_after_sync2, bell_after_mail,
            "stale Sync(gen=2) must NOT bump bell after mail reconcile already committed gen 3"
        );
        assert_eq!(name_final, "name-c");
        assert_eq!(rev_final, rev_after_mail);
        assert_eq!(bell_final, bell_after_mail);
    }

    #[test]
    fn mail_reconcile_failure_or_newer_gen_must_not_ack_uncommitted_gen() {
        // Sub-case A: mail reconcile fails on MidTransactionBeforeCommit -> queued Sync must persist gen 2.
        {
            let temp = OwnedTempDir::new("mail-ack-fail-no-ack");
            let dir = temp.path().join("mailbox");
            ensure_private_dir(&dir).expect("create mailbox dir");
            let _reg_cleanup = BeginRegistryGuard(dir.clone());

            let worker_tid: Arc<Mutex<Option<thread::ThreadId>>> = Arc::new(Mutex::new(None));
            let worker_tid_h = Arc::clone(&worker_tid);
            let worker_tid_f = Arc::clone(&worker_tid);
            let fail_once = Arc::new(AtomicBool::new(false));
            let fail_once_f = Arc::clone(&fail_once);

            let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
                if pt == crate::local_store::FaultPoint::MidTransactionBeforeCommit {
                    let is_worker = *worker_tid_f.lock().unwrap_or_else(PoisonError::into_inner)
                        == Some(thread::current().id());
                    if is_worker && fail_once_f.swap(false, Ordering::SeqCst) {
                        return Err(MailboxError::Io {
                            message: "injected mail reconcile failure".into(),
                        });
                    }
                }
                Ok(())
            });

            let store = Arc::new(
                MailboxStore::init_new(
                    MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
                    Arc::new(SystemClock),
                )
                .expect("init store")
                .with_fault_hook(fault),
            );
            store
                .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
                .expect("reg A");
            store
                .register_route(TEST_PROFILE, TAB_B, "ws-tx", "init-name", Some(20))
                .expect("reg B");
            store
                .register_route(
                    TEST_PROFILE,
                    FIXED_RECIPIENT_ID,
                    "ws-tx",
                    FIXED_RECIPIENT_NAME,
                    Some(30),
                )
                .expect("reg fixed");
            store_registry()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(dir.clone(), Arc::clone(&store));

            let pin_a = SpawnPin {
                leader_pid: 4242,
                leader_started_us: 1_700_000_000_000_000,
            };
            let peer_a = PeerCred {
                pid: 4242,
                sid: 4242,
                started_us: 1_700_000_000_000_000,
                leader_started_us: 1_700_000_000_000_000,
            };
            let _peer_guard = PeerLookupGuard::install(Arc::new(move |pid| {
                (pid == peer_a.pid).then_some(peer_a)
            }));

            let phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let phase_h = Arc::clone(&phase);
            let (deq_tx, deq_rx) = mpsc::sync_channel::<()>(1);
            let (deq_go_tx, deq_go_rx) = mpsc::sync_channel::<()>(1);
            let deq_go_rx = Arc::new(Mutex::new(deq_go_rx));
            let (job_done_tx, job_done_rx) = mpsc::sync_channel::<usize>(8);
            let job_done_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let job_done_h = Arc::clone(&job_done_count);
            let (idle_tx, idle_rx) = mpsc::sync_channel::<()>(8);

            let hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
                HubTestPoint::WorkerJobDequeued => {
                    *worker_tid_h.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(thread::current().id());
                    if phase_h.load(Ordering::SeqCst) == 1 {
                        phase_h.store(2, Ordering::SeqCst);
                        let _ = deq_tx.try_send(());
                        let rx = deq_go_rx.lock().unwrap_or_else(PoisonError::into_inner);
                        let _ = rx.recv_timeout(WAIT_LIMIT);
                    }
                }
                HubTestPoint::AfterWorkerJobBeforeDirtyCheck
                    if phase_h.load(Ordering::SeqCst) >= 2 =>
                {
                    let n = job_done_h.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = job_done_tx.try_send(n);
                }
                HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                    let _ = idle_tx.try_send(());
                }
                _ => {}
            });

            let hub = {
                let _guard = HubTestHookGuard::install(hook);
                LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
            };
            let make_snap = |name_b: &str| LiveMailSnapshot {
                active_profiles: vec![TEST_PROFILE.to_owned()],
                routes: vec![
                    RouteSnapshot {
                        profile_id: TEST_PROFILE.to_owned(),
                        tab_id: TAB_A.to_owned(),
                        workspace: "ws-tx".to_owned(),
                        name: "sender".to_owned(),
                        numeric_session_id: Some(10),
                        open: true,
                    },
                    RouteSnapshot {
                        profile_id: TEST_PROFILE.to_owned(),
                        tab_id: TAB_B.to_owned(),
                        workspace: "ws-tx".to_owned(),
                        name: name_b.to_owned(),
                        numeric_session_id: Some(20),
                        open: true,
                    },
                    RouteSnapshot {
                        profile_id: TEST_PROFILE.to_owned(),
                        tab_id: FIXED_RECIPIENT_ID.to_owned(),
                        workspace: "ws-tx".to_owned(),
                        name: FIXED_RECIPIENT_NAME.to_owned(),
                        numeric_session_id: Some(30),
                        open: true,
                    },
                ],
                live_tabs: vec![(tab_a_context(), Some(pin_a))],
            };
            hub.update_snapshot(make_snap("init-name"));
            idle_rx.recv_timeout(WAIT_LIMIT).expect("initial sync");

            phase.store(1, Ordering::SeqCst);
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            hub.enqueue(ControlEnvelope {
                request: crate::control::ControlRequest {
                    id: json!(1102),
                    method: "mail.send".into(),
                    params: json!({
                        "to": FIXED_RECIPIENT_ID,
                        "body": "should-fail-reconcile",
                        "key": "mail-ack-fail-1",
                    }),
                },
                reply: reply_tx,
                tty_client: None,
                peer_cred: Some(peer_a),
                call: Call::default(),
            });
            deq_rx.recv_timeout(WAIT_LIMIT).expect("mail dequeued");
            hub.update_snapshot(make_snap("must-persist"));
            fail_once.store(true, Ordering::SeqCst);
            let _ = deq_go_tx.try_send(());
            let failed_reply = reply_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("failed mail reply");
            assert!(!failed_reply.ok, "mail reconcile must fail as injected");
            // Wait deterministically for both queued worker jobs to finish:
            // #1 failed mail.send, #2 queued Sync(gen=2).
            for expected_n in 1..=2 {
                let got_n = job_done_rx
                    .recv_timeout(WAIT_LIMIT)
                    .unwrap_or_else(|e| panic!("worker job #{expected_n} did not finish: {e}"));
                assert_eq!(got_n, expected_n, "unexpected worker job completion order");
            }

            let (_, name_b, _, _) = read_durable_routes(&dir, TEST_PROFILE)
                .into_iter()
                .find(|(tab_id, _, _, _)| tab_id == TAB_B)
                .expect("TAB_B after fallback sync");
            assert_eq!(
                name_b, "must-persist",
                "failed mail reconcile must NOT ack uncommitted gen 2"
            );
        }

        // Sub-case B: new gen 3 published after mail reconcile of gen 2 -> gen 3 must still persist.
        {
            let temp = OwnedTempDir::new("mail-ack-newer-gen");
            let dir = temp.path().join("mailbox");
            ensure_private_dir(&dir).expect("create mailbox dir");
            let _reg_cleanup = BeginRegistryGuard(dir.clone());

            let store = Arc::new(
                MailboxStore::init_new(
                    MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
                    Arc::new(SystemClock),
                )
                .expect("init store"),
            );
            store
                .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
                .expect("reg A");
            store
                .register_route(TEST_PROFILE, TAB_B, "ws-tx", "gen1", Some(20))
                .expect("reg B");
            store
                .register_route(
                    TEST_PROFILE,
                    FIXED_RECIPIENT_ID,
                    "ws-tx",
                    FIXED_RECIPIENT_NAME,
                    Some(30),
                )
                .expect("reg fixed");
            store_registry()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(dir.clone(), Arc::clone(&store));

            let pin_a = SpawnPin {
                leader_pid: 4242,
                leader_started_us: 1_700_000_000_000_000,
            };
            let peer_a = PeerCred {
                pid: 4242,
                sid: 4242,
                started_us: 1_700_000_000_000_000,
                leader_started_us: 1_700_000_000_000_000,
            };
            let _peer_guard = PeerLookupGuard::install(Arc::new(move |pid| {
                (pid == peer_a.pid).then_some(peer_a)
            }));

            let phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let phase_h = Arc::clone(&phase);
            let (deq_tx, deq_rx) = mpsc::sync_channel::<()>(1);
            let (deq_go_tx, deq_go_rx) = mpsc::sync_channel::<()>(1);
            let deq_go_rx = Arc::new(Mutex::new(deq_go_rx));
            let (after_rec_tx, after_rec_rx) = mpsc::sync_channel::<()>(1);
            let (after_rec_go_tx, after_rec_go_rx) = mpsc::sync_channel::<()>(1);
            let after_rec_go_rx = Arc::new(Mutex::new(after_rec_go_rx));
            let (job_done_tx, job_done_rx) = mpsc::sync_channel::<usize>(8);
            let job_done_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let job_done_h = Arc::clone(&job_done_count);
            let (idle_tx, idle_rx) = mpsc::sync_channel::<()>(8);

            let hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
                HubTestPoint::WorkerJobDequeued if phase_h.load(Ordering::SeqCst) == 1 => {
                    phase_h.store(2, Ordering::SeqCst);
                    let _ = deq_tx.try_send(());
                    let rx = deq_go_rx.lock().unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                }
                HubTestPoint::AfterReconcileBeforeMailRpc
                    if phase_h.load(Ordering::SeqCst) == 2 =>
                {
                    phase_h.store(3, Ordering::SeqCst);
                    let _ = after_rec_tx.try_send(());
                    let rx = after_rec_go_rx
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                }
                HubTestPoint::AfterWorkerJobBeforeDirtyCheck
                    if phase_h.load(Ordering::SeqCst) >= 2 =>
                {
                    let n = job_done_h.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = job_done_tx.try_send(n);
                }
                HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                    let _ = idle_tx.try_send(());
                }
                _ => {}
            });

            let hub = {
                let _guard = HubTestHookGuard::install(hook);
                LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
            };
            let make_snap = |name_b: &str| LiveMailSnapshot {
                active_profiles: vec![TEST_PROFILE.to_owned()],
                routes: vec![
                    RouteSnapshot {
                        profile_id: TEST_PROFILE.to_owned(),
                        tab_id: TAB_A.to_owned(),
                        workspace: "ws-tx".to_owned(),
                        name: "sender".to_owned(),
                        numeric_session_id: Some(10),
                        open: true,
                    },
                    RouteSnapshot {
                        profile_id: TEST_PROFILE.to_owned(),
                        tab_id: TAB_B.to_owned(),
                        workspace: "ws-tx".to_owned(),
                        name: name_b.to_owned(),
                        numeric_session_id: Some(20),
                        open: true,
                    },
                    RouteSnapshot {
                        profile_id: TEST_PROFILE.to_owned(),
                        tab_id: FIXED_RECIPIENT_ID.to_owned(),
                        workspace: "ws-tx".to_owned(),
                        name: FIXED_RECIPIENT_NAME.to_owned(),
                        numeric_session_id: Some(30),
                        open: true,
                    },
                ],
                live_tabs: vec![(tab_a_context(), Some(pin_a))],
            };
            hub.update_snapshot(make_snap("gen1"));
            idle_rx.recv_timeout(WAIT_LIMIT).expect("initial sync");

            phase.store(1, Ordering::SeqCst);
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            hub.enqueue(ControlEnvelope {
                request: crate::control::ControlRequest {
                    id: json!(1103),
                    method: "mail.send".into(),
                    params: json!({
                        "to": FIXED_RECIPIENT_ID,
                        "body": "mail-newer-gen-body",
                        "key": "mail-ack-newer-1",
                    }),
                },
                reply: reply_tx,
                tty_client: None,
                peer_cred: Some(peer_a),
                call: Call::default(),
            });
            deq_rx.recv_timeout(WAIT_LIMIT).expect("mail dequeued");
            hub.update_snapshot(make_snap("gen2"));
            let _ = deq_go_tx.try_send(());
            after_rec_rx
                .recv_timeout(WAIT_LIMIT)
                .expect("mail reconcile of gen2 complete");

            // Publish gen3 after gen2 was reconciled by mail job.
            hub.update_snapshot(make_snap("gen3"));
            let _ = after_rec_go_tx.try_send(());
            let mail_reply = reply_rx.recv_timeout(WAIT_LIMIT).expect("mail reply");
            assert!(mail_reply.ok, "mail.send must succeed: {mail_reply:?}");
            // Wait deterministically for all 3 queued worker jobs to finish:
            // #1 mail.send, #2 Sync(gen=2), #3 Sync(gen=3).
            for expected_n in 1..=3 {
                let got_n = job_done_rx
                    .recv_timeout(WAIT_LIMIT)
                    .unwrap_or_else(|e| panic!("worker job #{expected_n} did not finish: {e}"));
                assert_eq!(got_n, expected_n, "unexpected worker job completion order");
            }

            let (_, name_b, _, _) = read_durable_routes(&dir, TEST_PROFILE)
                .into_iter()
                .find(|(tab_id, _, _, _)| tab_id == TAB_B)
                .expect("TAB_B after gen3");
            assert_eq!(
                name_b, "gen3",
                "mail reconcile of gen2 must NOT ack uncommitted gen3"
            );
        }
    }

    #[test]
    fn stale_retry_job_after_mail_reconcile_must_not_regress_route_or_bump_rev_bell() {
        let temp = OwnedTempDir::new("stale-retry-job");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(dir.clone());

        let worker_tid: Arc<Mutex<Option<thread::ThreadId>>> = Arc::new(Mutex::new(None));
        let worker_tid_h = Arc::clone(&worker_tid);
        let worker_tid_f = Arc::clone(&worker_tid);
        let fail_gen2_once = Arc::new(AtomicBool::new(false));
        let fail_gen2_f = Arc::clone(&fail_gen2_once);

        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::MidTransactionBeforeCommit {
                let is_worker = *worker_tid_f.lock().unwrap_or_else(PoisonError::into_inner)
                    == Some(thread::current().id());
                if is_worker && fail_gen2_f.swap(false, Ordering::SeqCst) {
                    return Err(MailboxError::Io {
                        message: "injected gen2 sync failure".into(),
                    });
                }
            }
            Ok(())
        });

        let store = Arc::new(
            MailboxStore::init_new(
                MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
                Arc::new(SystemClock),
            )
            .expect("init store")
            .with_fault_hook(fault),
        );
        store
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("reg A");
        store
            .register_route(TEST_PROFILE, TAB_B, "ws-tx", "name-a", Some(20))
            .expect("reg B");
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                FIXED_RECIPIENT_NAME,
                Some(30),
            )
            .expect("reg fixed");
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.clone(), Arc::clone(&store));

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));

        let phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let phase_h = Arc::clone(&phase);
        let job_done_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let job_done_h = Arc::clone(&job_done_count);

        let (sync2_paused_tx, sync2_paused_rx) = mpsc::sync_channel::<()>(1);
        let (sync2_go_tx, sync2_go_rx) = mpsc::sync_channel::<()>(1);
        let sync2_go_rx = Arc::new(Mutex::new(sync2_go_rx));
        let (job_done_tx, job_done_rx) = mpsc::sync_channel::<usize>(8);
        let (retry_fired_tx, retry_fired_rx) = mpsc::sync_channel::<()>(4);
        let (idle_tx, idle_rx) = mpsc::sync_channel::<()>(8);

        let hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued => {
                *worker_tid_h.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(thread::current().id());
            }
            HubTestPoint::AfterPendingDeactCapturedBeforeReconcile
                if phase_h.load(Ordering::SeqCst) == 1 =>
            {
                phase_h.store(2, Ordering::SeqCst);
                let _ = sync2_paused_tx.try_send(());
                let rx = sync2_go_rx.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = rx.recv_timeout(WAIT_LIMIT);
            }
            HubTestPoint::AfterWorkerJobBeforeDirtyCheck if phase_h.load(Ordering::SeqCst) >= 2 => {
                let n = job_done_h.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = job_done_tx.try_send(n);
            }
            HubTestPoint::AfterRetryTimeoutFired | HubTestPoint::AfterStaleRetryCleared => {
                let _ = retry_fired_tx.try_send(());
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = idle_tx.try_send(());
            }
            _ => {}
        });

        let hub = {
            let _guard = HubTestHookGuard::install(hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
        };

        let make_snap = |name_b: &str| LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: name_b.to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        };

        // Warm gen 1.
        hub.update_snapshot(make_snap("name-a"));
        idle_rx.recv_timeout(WAIT_LIMIT).expect("initial warm sync");

        // Enqueue gen 2 ("name-b") and pause it right before reconcile.
        phase.store(1, Ordering::SeqCst);
        fail_gen2_once.store(true, Ordering::SeqCst);
        hub.update_snapshot(make_snap("name-b"));
        sync2_paused_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("Sync(gen=2) must pause before reconcile");

        // While Sync(gen=2) is paused, enqueue mail.send followed by gen 3 ("name-c").
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(1201),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "stale-retry-canary",
                    "key": "stale-retry-k1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        hub.update_snapshot(make_snap("name-c"));

        // Release Sync(gen=2) so it fails and stores gen=2 in `retry_job`,
        // then mail.send reconciles latest gen=3 ("name-c") and acks gen=3,
        // and queued Sync(gen=3) skips as stale.
        let _ = sync2_go_tx.try_send(());
        for expected_n in 1..=3 {
            let got_n = job_done_rx
                .recv_timeout(WAIT_LIMIT)
                .unwrap_or_else(|e| panic!("worker job #{expected_n} did not finish: {e}"));
            assert_eq!(got_n, expected_n, "unexpected worker job order");
        }
        let mail_reply = reply_rx.recv_timeout(WAIT_LIMIT).expect("mail reply");
        assert!(mail_reply.ok, "mail.send must succeed: {mail_reply:?}");

        let (_, name_before_retry, _, rev_before_retry) = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("TAB_B before retry timeout");
        let bell_before_retry =
            fs::read(dir.join(super::super::foundation::BELL_FILE)).expect("bell before retry");
        assert_eq!(
            name_before_retry, "name-c",
            "mail reconcile must have persisted latest gen 3 'name-c'"
        );

        // Wait deterministically for the stale retry_job timeout path to fire (NO extra events).
        let retry_fired = retry_fired_rx.recv_timeout(WAIT_LIMIT);
        let (_, name_after_retry, _, rev_after_retry) = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("TAB_B after retry timeout");
        let bell_after_retry =
            fs::read(dir.join(super::super::foundation::BELL_FILE)).expect("bell after retry");

        assert!(
            retry_fired.is_ok(),
            "stale retry_job must reach retry timeout path without extra events (or be cleared cleanly)"
        );
        assert_eq!(
            name_after_retry, "name-c",
            "stale retry_job for gen 2 must NOT regress committed gen 3 'name-c' back to 'name-b'"
        );
        assert_eq!(
            rev_after_retry, rev_before_retry,
            "stale retry_job for gen 2 must NOT bump rev"
        );
        assert_eq!(
            bell_after_retry, bell_before_retry,
            "stale retry_job for gen 2 must NOT bump bell"
        );
    }

    #[test]
    fn mail_reconcile_must_not_ack_newer_deactivation_captured_outside_lock() {
        const PROF_P: &str = "prof-pending-ack-race";
        const TAB_P: &str = "00000000-0000-4000-8000-0000000000p1";

        let temp = OwnedTempDir::new("pending-ack-race");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(dir.clone());

        let store = Arc::new(
            MailboxStore::init_new(
                MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
                Arc::new(SystemClock),
            )
            .expect("init store"),
        );
        store
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("reg A");
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                FIXED_RECIPIENT_NAME,
                Some(30),
            )
            .expect("reg fixed");
        store
            .register_route(PROF_P, TAB_P, "ws-p", "tab-p", Some(40))
            .expect("reg PROF_P");
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.clone(), Arc::clone(&store));

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));

        let phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let phase_h = Arc::clone(&phase);
        let job_done_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let job_done_h = Arc::clone(&job_done_count);

        let (mail_contended_tx, mail_contended_rx) = mpsc::sync_channel::<()>(1);
        let (job_done_tx, job_done_rx) = mpsc::sync_channel::<usize>(8);
        let (idle_tx, idle_rx) = mpsc::sync_channel::<()>(8);

        let lock_hook: Arc<LockTestHook> = Arc::new(move |pt| {
            if pt == LockTestPoint::HelperContendedFlock && phase_h.load(Ordering::SeqCst) == 1 {
                let _ = mail_contended_tx.try_send(());
            }
        });
        let phase_hub = Arc::clone(&phase);
        let hub_hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::AfterWorkerJobBeforeDirtyCheck
                if phase_hub.load(Ordering::SeqCst) >= 1 =>
            {
                let n = job_done_h.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = job_done_tx.try_send(n);
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = idle_tx.try_send(());
            }
            _ => {}
        });

        let hub = {
            let _lock_guard = TestHookGuard::install(lock_hook);
            let _hub_guard = HubTestHookGuard::install(hub_hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
        };

        // Warm gen 1 with both TEST_PROFILE and PROF_P active.
        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned(), PROF_P.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: PROF_P.to_owned(),
                    tab_id: TAB_P.to_owned(),
                    workspace: "ws-p".to_owned(),
                    name: "tab-p".to_owned(),
                    numeric_session_id: Some(40),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        });
        idle_rx.recv_timeout(WAIT_LIMIT).expect("initial warm sync");

        // Hold mail.lock so mail.send reads empty `pending_deact` OUTSIDE the lock
        // and then blocks waiting on mail.lock inside reconcile_lifecycle_with.
        let lock_guard = FileLockGuard::lock_exclusive(&dir.join("mail.lock"));
        phase.store(1, Ordering::SeqCst);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(1301),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "sender-still-active",
                    "key": "pending-ack-race-k1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        mail_contended_rx.recv_timeout(WAIT_LIMIT).expect(
            "mail.send must genuinely block on mail.lock after capturing empty pending_deact",
        );

        // While mail.send waits on mail.lock, explicitly deactivate PROF_P:
        // records PROF_P in root_deactivations(), increments gen to 2, enqueues Sync(gen=2).
        hub.deactivate_profile(PROF_P);

        // Release mail.lock and deterministically wait for BOTH jobs:
        // #1 mail.send, #2 queued Sync(gen=2).
        drop(lock_guard);
        let mail_reply = reply_rx.recv_timeout(WAIT_LIMIT).expect("mail reply");
        assert!(
            mail_reply.ok,
            "active profile mail.send must succeed: {mail_reply:?}"
        );
        for expected_n in 1..=2 {
            let got_n = job_done_rx
                .recv_timeout(WAIT_LIMIT)
                .unwrap_or_else(|e| panic!("worker job #{expected_n} did not finish: {e}"));
            assert_eq!(got_n, expected_n, "unexpected worker job order");
        }

        // Read DB directly (NO extra mail.* call that could mask the lost deactivation).
        let db_path = dir.join(super::super::foundation::DB_FILE);
        let mut engine = crate::local_store::open_engine(EngineKind::Rsqlite, &db_path, true)
            .expect("open db for PROF_P check");
        let prof_rows = engine
            .query(
                "SELECT active FROM mail_profiles WHERE profile_id = ?1",
                &[crate::local_store::SqlValue::Text(PROF_P.to_owned())],
            )
            .expect("query mail_profiles");
        let active_flag = prof_rows
            .first()
            .and_then(|r| r.first())
            .and_then(crate::local_store::SqlValue::as_i64);
        assert_eq!(
            active_flag,
            Some(0),
            "PROF_P must be durably inactive in mail_profiles after queued Sync(gen=2) finishes"
        );
        let caller_p = crate::mailbox::CallerIdentity {
            channel: TEST_CHANNEL.to_owned(),
            profile_id: PROF_P.to_owned(),
            tab_id: TAB_P.to_owned(),
            kind: crate::mailbox::CallerKind::Tab,
        };
        assert!(
            matches!(
                store.addresses(&caller_p),
                Err(MailboxError::Forbidden { .. })
            ),
            "deactivated PROF_P route must be Forbidden"
        );
        assert!(
            !pending_root_deactivations(Some(&dir))
                .iter()
                .any(|p| p == PROF_P),
            "pending_root_deactivations must be cleared once PROF_P deactivation commits"
        );
    }

    #[test]
    fn mail_reconcile_post_commit_error_still_acks_committed_gen_so_stale_sync_cannot_regress() {
        let temp = OwnedTempDir::new("mail-reconcile-post-commit-ack");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(dir.clone());

        let worker_tid: Arc<Mutex<Option<thread::ThreadId>>> = Arc::new(Mutex::new(None));
        let worker_tid_h = Arc::clone(&worker_tid);
        let worker_tid_f = Arc::clone(&worker_tid);
        let fail_post_once = Arc::new(AtomicBool::new(false));
        let fail_post_f = Arc::clone(&fail_post_once);
        let post_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let post_hits_f = Arc::clone(&post_hits);

        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::PostCommitPermissionCheck {
                let is_worker = *worker_tid_f.lock().unwrap_or_else(PoisonError::into_inner)
                    == Some(thread::current().id());
                if is_worker && fail_post_f.swap(false, Ordering::SeqCst) {
                    post_hits_f.fetch_add(1, Ordering::SeqCst);
                    return Err(MailboxError::Io {
                        message: "injected reconcile post-commit permission check failure".into(),
                    });
                }
            }
            Ok(())
        });

        let store = Arc::new(
            MailboxStore::init_new(
                MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
                Arc::new(SystemClock),
            )
            .expect("init store")
            .with_fault_hook(fault),
        );
        store
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("reg A");
        store
            .register_route(TEST_PROFILE, TAB_B, "ws-tx", "name-a", Some(20))
            .expect("reg B");
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                FIXED_RECIPIENT_NAME,
                Some(30),
            )
            .expect("reg fixed");
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.clone(), Arc::clone(&store));

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));

        let phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let phase_h = Arc::clone(&phase);
        let after_job_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let after_job_h = Arc::clone(&after_job_count);

        let (mail_deq_tx, mail_deq_rx) = mpsc::sync_channel::<()>(1);
        let (mail_deq_go_tx, mail_deq_go_rx) = mpsc::sync_channel::<()>(1);
        let mail_deq_go_rx = Arc::new(Mutex::new(mail_deq_go_rx));
        let (after_mail_tx, after_mail_rx) = mpsc::sync_channel::<()>(1);
        let (after_mail_go_tx, after_mail_go_rx) = mpsc::sync_channel::<()>(1);
        let after_mail_go_rx = Arc::new(Mutex::new(after_mail_go_rx));
        let (after_sync2_tx, after_sync2_rx) = mpsc::sync_channel::<()>(1);
        let (after_sync2_go_tx, after_sync2_go_rx) = mpsc::sync_channel::<()>(1);
        let after_sync2_go_rx = Arc::new(Mutex::new(after_sync2_go_rx));
        let (after_sync3_tx, after_sync3_rx) = mpsc::sync_channel::<()>(1);
        let (idle_tx, idle_rx) = mpsc::sync_channel::<()>(8);

        let hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued => {
                *worker_tid_h.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(thread::current().id());
                if phase_h.load(Ordering::SeqCst) == 1 {
                    phase_h.store(2, Ordering::SeqCst);
                    let _ = mail_deq_tx.try_send(());
                    let rx = mail_deq_go_rx
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                }
            }
            HubTestPoint::AfterWorkerJobBeforeDirtyCheck if phase_h.load(Ordering::SeqCst) == 2 => {
                let n = after_job_h.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    let _ = after_mail_tx.try_send(());
                    let rx = after_mail_go_rx
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                } else if n == 2 {
                    let _ = after_sync2_tx.try_send(());
                    let rx = after_sync2_go_rx
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                } else if n == 3 {
                    let _ = after_sync3_tx.try_send(());
                }
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = idle_tx.try_send(());
            }
            _ => {}
        });

        let hub = {
            let _guard = HubTestHookGuard::install(hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
        };

        let make_snap = |name_b: &str| LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: name_b.to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
            ],
            live_tabs: vec![(tab_a_context(), Some(pin_a))],
        };

        hub.update_snapshot(make_snap("name-a"));
        idle_rx.recv_timeout(WAIT_LIMIT).expect("initial warm sync");

        phase.store(1, Ordering::SeqCst);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(1401),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "post-commit-ack-canary",
                    "key": "post-commit-ack-k1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        mail_deq_rx.recv_timeout(WAIT_LIMIT).expect("mail dequeued");

        hub.update_snapshot(make_snap("name-b"));
        hub.update_snapshot(make_snap("name-c"));

        // Inject PostCommitPermissionCheck on the reconcile transaction itself (NOT mail.send).
        fail_post_once.store(true, Ordering::SeqCst);
        let _ = mail_deq_go_tx.try_send(());
        after_mail_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("mail job finished after reconcile post-commit error");
        let mail_reply = reply_rx.recv_timeout(WAIT_LIMIT).expect("mail reply");
        assert!(
            !mail_reply.ok,
            "mail must NOT falsely report sent when reconcile returned PostCommit error: {mail_reply:?}"
        );
        assert_eq!(
            post_hits.load(Ordering::SeqCst),
            1,
            "PostCommitPermissionCheck fault must have fired exactly once on reconcile"
        );
        assert!(
            list_sent_ids(&store).is_empty(),
            "mail.send itself must not have committed when reconcile failed post-commit"
        );

        let (_, name_after_mail, _, rev_after_mail) = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("TAB_B after post-commit reconcile");
        let bell_after_mail =
            fs::read(dir.join(super::super::foundation::BELL_FILE)).expect("bell after mail");
        assert_eq!(
            name_after_mail, "name-c",
            "reconcile committed gen 3 'name-c' before PostCommitPermissionCheck failed"
        );

        // Release queued Sync(gen=2: "name-b") and check BEFORE Sync(gen=3) runs.
        let _ = after_mail_go_tx.try_send(());
        let saw_sync2 = after_sync2_rx.recv_timeout(WAIT_LIMIT);
        let (_, name_after_sync2, _, rev_after_sync2) = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("TAB_B after sync2");
        let bell_after_sync2 =
            fs::read(dir.join(super::super::foundation::BELL_FILE)).expect("bell after sync2");

        // Always drain Sync(gen=3) before asserting.
        let _ = after_sync2_go_tx.try_send(());
        let saw_sync3 = after_sync3_rx.recv_timeout(WAIT_LIMIT);
        let (_, name_final, _, rev_final) = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("TAB_B final");
        let bell_final =
            fs::read(dir.join(super::super::foundation::BELL_FILE)).expect("bell final");

        assert!(saw_sync2.is_ok(), "queued Sync(gen=2) must be processed");
        assert!(saw_sync3.is_ok(), "queued Sync(gen=3) must be processed");
        assert_eq!(
            name_after_sync2, "name-c",
            "stale Sync(gen=2) must NOT regress gen 3 'name-c' after reconcile PostCommit error"
        );
        assert_eq!(rev_after_sync2, rev_after_mail);
        assert_eq!(bell_after_sync2, bell_after_mail);
        assert_eq!(name_final, "name-c");
        assert_eq!(rev_final, rev_after_mail);
        assert_eq!(bell_final, bell_after_mail);
    }

    #[test]
    fn newer_sync_generation_gets_fresh_bounded_retry_budget_after_prior_gen_failures() {
        let temp = OwnedTempDir::new("sync-fresh-retry-budget");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(dir.clone());

        let worker_tid: Arc<Mutex<Option<thread::ThreadId>>> = Arc::new(Mutex::new(None));
        let worker_tid_h = Arc::clone(&worker_tid);
        let worker_tid_f = Arc::clone(&worker_tid);
        let armed = Arc::new(AtomicBool::new(false));
        let armed_f = Arc::clone(&armed);
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_f = Arc::clone(&attempts);
        let (attempt_tx, attempt_rx) = mpsc::sync_channel::<usize>(16);

        // Fail 4 times on gen 2, then after gen 3 arrives fail 2 more times (#5, #6)
        // and let #7 succeed. If retry_attempt is NOT reset for gen 3, gen 3 dies at #5.
        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::MidTransactionBeforeCommit
                && armed_f.load(Ordering::SeqCst)
            {
                let is_worker = *worker_tid_f.lock().unwrap_or_else(PoisonError::into_inner)
                    == Some(thread::current().id());
                if is_worker {
                    let n = attempts_f.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = attempt_tx.try_send(n);
                    if n <= 6 {
                        return Err(MailboxError::Io {
                            message: format!("injected bounded-budget fault {n}"),
                        });
                    }
                }
            }
            Ok(())
        });

        let store = Arc::new(
            MailboxStore::init_new(
                MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
                Arc::new(SystemClock),
            )
            .expect("init store")
            .with_fault_hook(fault),
        );
        store
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("reg A");
        store
            .register_route(TEST_PROFILE, TAB_B, "ws-tx", "init", Some(20))
            .expect("reg B");
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.clone(), Arc::clone(&store));

        let (idle_tx, idle_rx) = mpsc::sync_channel::<()>(8);
        let hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued => {
                *worker_tid_h.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(thread::current().id());
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = idle_tx.try_send(());
            }
            _ => {}
        });

        let hub = {
            let _guard = HubTestHookGuard::install(hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
        };

        let make_snap = |name_b: &str| LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: name_b.to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
            ],
            live_tabs: vec![],
        };

        hub.update_snapshot(make_snap("init"));
        idle_rx.recv_timeout(WAIT_LIMIT).expect("initial warm sync");

        // Publish gen 2 and wait until it consumes 4 of the 5 retry attempts.
        armed.store(true, Ordering::SeqCst);
        hub.update_snapshot(make_snap("gen2-name"));
        for expected in 1..=4 {
            let got = attempt_rx
                .recv_timeout(WAIT_LIMIT)
                .unwrap_or_else(|e| panic!("gen2 attempt #{expected} missing: {e}"));
            assert_eq!(got, expected);
        }

        // Now publish gen 3: it must get its own fresh bounded retry budget and succeed on #7.
        hub.update_snapshot(make_snap("gen3-name"));
        let mut saw_7 = false;
        for _ in 0..3 {
            match attempt_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(7) => {
                    saw_7 = true;
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        armed.store(false, Ordering::SeqCst);
        let _ = idle_rx.recv_timeout(WAIT_LIMIT);

        assert!(
            saw_7,
            "newer gen 3 must receive a fresh bounded retry budget after gen 2 used 4 attempts; total_attempts={}",
            attempts.load(Ordering::SeqCst)
        );
        let (_, name_b, _, _) = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("TAB_B final");
        assert_eq!(
            name_b, "gen3-name",
            "gen 3 rename must persist on its 3rd attempt"
        );
    }

    #[test]
    fn mail_reconcile_post_commit_with_pending_deactivation_must_ack_gen_and_deact_without_regression(
    ) {
        const PROF_P: &str = "prof-post-pending-ack";
        const TAB_P: &str = "00000000-0000-4000-8000-0000000000p2";

        let temp = OwnedTempDir::new("mail-post-pending-ack");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(dir.clone());

        let worker_tid: Arc<Mutex<Option<thread::ThreadId>>> = Arc::new(Mutex::new(None));
        let worker_tid_h = Arc::clone(&worker_tid);
        let worker_tid_f = Arc::clone(&worker_tid);
        let fail_post_once = Arc::new(AtomicBool::new(false));
        let fail_post_f = Arc::clone(&fail_post_once);
        let post_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let post_hits_f = Arc::clone(&post_hits);

        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::PostCommitPermissionCheck {
                let is_worker = *worker_tid_f.lock().unwrap_or_else(PoisonError::into_inner)
                    == Some(thread::current().id());
                if is_worker && fail_post_f.swap(false, Ordering::SeqCst) {
                    post_hits_f.fetch_add(1, Ordering::SeqCst);
                    return Err(MailboxError::Io {
                        message: "injected post-commit permission check with pending deact".into(),
                    });
                }
            }
            Ok(())
        });

        let store = Arc::new(
            MailboxStore::init_new(
                MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
                Arc::new(SystemClock),
            )
            .expect("init store")
            .with_fault_hook(fault),
        );
        store
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("reg A");
        store
            .register_route(TEST_PROFILE, TAB_B, "ws-tx", "name-a", Some(20))
            .expect("reg B");
        store
            .register_route(
                TEST_PROFILE,
                FIXED_RECIPIENT_ID,
                "ws-tx",
                FIXED_RECIPIENT_NAME,
                Some(30),
            )
            .expect("reg fixed");
        store
            .register_route(PROF_P, TAB_P, "ws-p", "tab-p", Some(40))
            .expect("reg PROF_P");
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.clone(), Arc::clone(&store));

        let pin_a = SpawnPin {
            leader_pid: 4242,
            leader_started_us: 1_700_000_000_000_000,
        };
        let peer_a = PeerCred {
            pid: 4242,
            sid: 4242,
            started_us: 1_700_000_000_000_000,
            leader_started_us: 1_700_000_000_000_000,
        };
        let _peer_guard =
            PeerLookupGuard::install(Arc::new(move |pid| (pid == peer_a.pid).then_some(peer_a)));

        let phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let phase_h = Arc::clone(&phase);
        let after_job_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let after_job_h = Arc::clone(&after_job_count);

        let (mail_deq_tx, mail_deq_rx) = mpsc::sync_channel::<()>(1);
        let (mail_deq_go_tx, mail_deq_go_rx) = mpsc::sync_channel::<()>(1);
        let mail_deq_go_rx = Arc::new(Mutex::new(mail_deq_go_rx));
        let (after_mail_tx, after_mail_rx) = mpsc::sync_channel::<()>(1);
        let (after_mail_go_tx, after_mail_go_rx) = mpsc::sync_channel::<()>(1);
        let after_mail_go_rx = Arc::new(Mutex::new(after_mail_go_rx));
        let (after_sync2_tx, after_sync2_rx) = mpsc::sync_channel::<()>(1);
        let (after_sync2_go_tx, after_sync2_go_rx) = mpsc::sync_channel::<()>(1);
        let after_sync2_go_rx = Arc::new(Mutex::new(after_sync2_go_rx));
        let (after_sync3_tx, after_sync3_rx) = mpsc::sync_channel::<()>(1);
        let (after_sync4_tx, after_sync4_rx) = mpsc::sync_channel::<()>(1);
        let (idle_tx, idle_rx) = mpsc::sync_channel::<()>(8);

        let hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued => {
                *worker_tid_h.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(thread::current().id());
                if phase_h.load(Ordering::SeqCst) == 1 {
                    phase_h.store(2, Ordering::SeqCst);
                    let _ = mail_deq_tx.try_send(());
                    let rx = mail_deq_go_rx
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                }
            }
            HubTestPoint::AfterWorkerJobBeforeDirtyCheck if phase_h.load(Ordering::SeqCst) == 2 => {
                let n = after_job_h.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    let _ = after_mail_tx.try_send(());
                    let rx = after_mail_go_rx
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                } else if n == 2 {
                    let _ = after_sync2_tx.try_send(());
                    let rx = after_sync2_go_rx
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let _ = rx.recv_timeout(WAIT_LIMIT);
                } else if n == 3 {
                    let _ = after_sync3_tx.try_send(());
                } else if n == 4 {
                    let _ = after_sync4_tx.try_send(());
                }
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = idle_tx.try_send(());
            }
            _ => {}
        });

        let deact_acks: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let deact_acks_sink = Arc::clone(&deact_acks);
        let hub = {
            let _guard = HubTestHookGuard::install(hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
        };
        hub.set_deactivation_ack_sink(Arc::new(move |ids| {
            deact_acks_sink
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(ids);
        }));

        let make_snap = |name_b: &str, p_active: bool| {
            let mut active_profiles = vec![TEST_PROFILE.to_owned()];
            let mut routes = vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: name_b.to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: FIXED_RECIPIENT_ID.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: FIXED_RECIPIENT_NAME.to_owned(),
                    numeric_session_id: Some(30),
                    open: true,
                },
            ];
            if p_active {
                active_profiles.push(PROF_P.to_owned());
                routes.push(RouteSnapshot {
                    profile_id: PROF_P.to_owned(),
                    tab_id: TAB_P.to_owned(),
                    workspace: "ws-p".to_owned(),
                    name: "tab-p".to_owned(),
                    numeric_session_id: Some(40),
                    open: true,
                });
            }
            LiveMailSnapshot {
                active_profiles,
                routes,
                live_tabs: vec![(tab_a_context(), Some(pin_a))],
            }
        };

        hub.update_snapshot(make_snap("name-a", true));
        idle_rx.recv_timeout(WAIT_LIMIT).expect("initial warm sync");

        phase.store(1, Ordering::SeqCst);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        hub.enqueue(ControlEnvelope {
            request: crate::control::ControlRequest {
                id: json!(1501),
                method: "mail.send".into(),
                params: json!({
                    "to": FIXED_RECIPIENT_ID,
                    "body": "post-pending-canary",
                    "key": "post-pending-k1",
                }),
            },
            reply: reply_tx,
            tty_client: None,
            peer_cred: Some(peer_a),
            call: Call::default(),
        });
        mail_deq_rx.recv_timeout(WAIT_LIMIT).expect("mail dequeued");

        // Queue stale gen 2 ("name-b"), gen 3 ("name-c"), and unrelated PROF_P deactivation (gen 4).
        hub.update_snapshot(make_snap("name-b", true));
        hub.update_snapshot(make_snap("name-c", true));
        hub.deactivate_profile(PROF_P);

        // Inject PostCommitPermissionCheck on the mail reconcile transaction itself.
        fail_post_once.store(true, Ordering::SeqCst);
        let _ = mail_deq_go_tx.try_send(());
        after_mail_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("mail job finished after post-commit fault with pending deact");
        let mail_reply = reply_rx.recv_timeout(WAIT_LIMIT).expect("mail reply");

        let db_path = dir.join(super::super::foundation::DB_FILE);
        let mut engine = crate::local_store::open_engine(EngineKind::Rsqlite, &db_path, true)
            .expect("open db after mail reconcile");
        let p_active_after_mail = engine
            .query(
                "SELECT active FROM mail_profiles WHERE profile_id = ?1",
                &[crate::local_store::SqlValue::Text(PROF_P.to_owned())],
            )
            .expect("query PROF_P active after mail")
            .first()
            .and_then(|r| r.first())
            .and_then(crate::local_store::SqlValue::as_i64);
        let (_, name_after_mail, _, rev_after_mail) = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("TAB_B after mail reconcile");
        let bell_after_mail =
            fs::read(dir.join(super::super::foundation::BELL_FILE)).expect("bell after mail");
        let p_acks_after_mail = deact_acks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|id| id.as_str() == PROF_P)
            .count();
        let pending_after_mail = pending_root_deactivations(Some(&dir));

        // Release queued Sync(gen=2: "name-b") and inspect before gen 3/4 run.
        let _ = after_mail_go_tx.try_send(());
        let saw_sync2 = after_sync2_rx.recv_timeout(WAIT_LIMIT);
        let (_, name_after_sync2, _, rev_after_sync2) = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("TAB_B after sync2");
        let bell_after_sync2 =
            fs::read(dir.join(super::super::foundation::BELL_FILE)).expect("bell after sync2");

        // Always drain remaining queued Sync jobs before asserting.
        let _ = after_sync2_go_tx.try_send(());
        let saw_sync3 = after_sync3_rx.recv_timeout(WAIT_LIMIT);
        let saw_sync4 = after_sync4_rx.recv_timeout(WAIT_LIMIT);
        let (_, name_final, _, rev_final) = read_durable_routes(&dir, TEST_PROFILE)
            .into_iter()
            .find(|(tab_id, _, _, _)| tab_id == TAB_B)
            .expect("TAB_B final");
        let bell_final =
            fs::read(dir.join(super::super::foundation::BELL_FILE)).expect("bell final");
        let p_active_final = engine
            .query(
                "SELECT active FROM mail_profiles WHERE profile_id = ?1",
                &[crate::local_store::SqlValue::Text(PROF_P.to_owned())],
            )
            .expect("query PROF_P active final")
            .first()
            .and_then(|r| r.first())
            .and_then(crate::local_store::SqlValue::as_i64);
        let p_acks_final = deact_acks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|id| id.as_str() == PROF_P)
            .count();

        assert!(saw_sync2.is_ok(), "queued Sync(gen=2) must finish");
        assert!(saw_sync3.is_ok(), "queued Sync(gen=3) must finish");
        assert!(saw_sync4.is_ok(), "queued Sync(gen=4) must finish");
        assert!(
            !mail_reply.ok,
            "mail must NOT falsely report sent when reconcile returned PostCommit error: {mail_reply:?}"
        );
        assert_eq!(post_hits.load(Ordering::SeqCst), 1);
        assert!(list_sent_ids(&store).is_empty());
        assert_eq!(name_after_mail, "name-c");
        assert_eq!(p_active_after_mail, Some(0));
        assert_eq!(
            p_acks_after_mail, 1,
            "committed PROF_P deactivation must be acknowledged once after reconcile PostCommit"
        );
        assert!(
            !pending_after_mail.iter().any(|p| p == PROF_P),
            "pending_root_deactivations must clear once PROF_P deactivation is durably committed"
        );
        assert_eq!(
            name_after_sync2, "name-c",
            "stale Sync(gen=2) must NOT regress committed 'name-c' when reconcile also carried PROF_P deactivation"
        );
        assert_eq!(rev_after_sync2, rev_after_mail);
        assert_eq!(bell_after_sync2, bell_after_mail);
        assert_eq!(name_final, "name-c");
        assert_eq!(rev_final, rev_after_mail);
        assert_eq!(bell_final, bell_after_mail);
        assert_eq!(p_active_final, Some(0));
        assert_eq!(
            p_acks_final, 1,
            "PROF_P deactivation ack must be delivered at most once"
        );
    }

    #[test]
    fn sync_job_post_commit_error_must_ack_gen_and_deactivation_without_retrying() {
        const PROF_P: &str = "prof-sync-post-commit";
        const TAB_P: &str = "00000000-0000-4000-8000-0000000000p3";

        let temp = OwnedTempDir::new("sync-post-commit-ack");
        let dir = temp.path().join("mailbox");
        ensure_private_dir(&dir).expect("create mailbox dir");
        let _reg_cleanup = BeginRegistryGuard(dir.clone());

        let worker_tid: Arc<Mutex<Option<thread::ThreadId>>> = Arc::new(Mutex::new(None));
        let worker_tid_h = Arc::clone(&worker_tid);
        let worker_tid_f = Arc::clone(&worker_tid);
        let armed = Arc::new(AtomicBool::new(false));
        let armed_f = Arc::clone(&armed);
        let post_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let post_hits_f = Arc::clone(&post_hits);

        let fault: crate::mailbox::FaultHook = Arc::new(move |pt| {
            if pt == crate::local_store::FaultPoint::PostCommitPermissionCheck
                && armed_f.load(Ordering::SeqCst)
            {
                let is_worker = *worker_tid_f.lock().unwrap_or_else(PoisonError::into_inner)
                    == Some(thread::current().id());
                if is_worker {
                    post_hits_f.fetch_add(1, Ordering::SeqCst);
                    return Err(MailboxError::Io {
                        message: "injected sync post-commit permission check failure".into(),
                    });
                }
            }
            Ok(())
        });

        let store = Arc::new(
            MailboxStore::init_new(
                MailboxConfig::new(dir.clone(), TEST_CHANNEL, EngineKind::Rsqlite),
                Arc::new(SystemClock),
            )
            .expect("init store")
            .with_fault_hook(fault),
        );
        store
            .register_route(TEST_PROFILE, TAB_A, "ws-tx", "sender", Some(10))
            .expect("reg A");
        store
            .register_route(TEST_PROFILE, TAB_B, "ws-tx", "name-a", Some(20))
            .expect("reg B");
        store
            .register_route(PROF_P, TAB_P, "ws-p", "tab-p", Some(40))
            .expect("reg PROF_P");
        store_registry()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.clone(), Arc::clone(&store));

        let (job_done_tx, job_done_rx) = mpsc::sync_channel::<()>(8);
        let (retry_tx, retry_rx) = mpsc::sync_channel::<()>(8);
        let (idle_tx, idle_rx) = mpsc::sync_channel::<()>(8);
        let hook: Arc<HubTestHook> = Arc::new(move |pt| match pt {
            HubTestPoint::WorkerJobDequeued => {
                *worker_tid_h.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(thread::current().id());
            }
            HubTestPoint::AfterWorkerJobBeforeDirtyCheck => {
                let _ = job_done_tx.try_send(());
            }
            HubTestPoint::AfterRetryTimeoutFired => {
                let _ = retry_tx.try_send(());
            }
            HubTestPoint::AfterDirtyCheckEmptyBeforeRecv => {
                let _ = idle_tx.try_send(());
            }
            _ => {}
        });

        let deact_acks: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let deact_acks_sink = Arc::clone(&deact_acks);
        let hub = {
            let _guard = HubTestHookGuard::install(hook);
            LiveMailHub::new(TEST_CHANNEL.into(), Some(dir.clone()))
        };
        hub.set_deactivation_ack_sink(Arc::new(move |ids| {
            deact_acks_sink
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(ids);
        }));

        hub.update_snapshot(LiveMailSnapshot {
            active_profiles: vec![TEST_PROFILE.to_owned(), PROF_P.to_owned()],
            routes: vec![
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_A.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "sender".to_owned(),
                    numeric_session_id: Some(10),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: TEST_PROFILE.to_owned(),
                    tab_id: TAB_B.to_owned(),
                    workspace: "ws-tx".to_owned(),
                    name: "name-a".to_owned(),
                    numeric_session_id: Some(20),
                    open: true,
                },
                RouteSnapshot {
                    profile_id: PROF_P.to_owned(),
                    tab_id: TAB_P.to_owned(),
                    workspace: "ws-p".to_owned(),
                    name: "tab-p".to_owned(),
                    numeric_session_id: Some(40),
                    open: true,
                },
            ],
            live_tabs: vec![],
        });
        idle_rx.recv_timeout(WAIT_LIMIT).expect("initial warm sync");
        let _ = job_done_rx.try_recv();

        // Arm PostCommitPermissionCheck for run_sync_job and deactivate PROF_P.
        armed.store(true, Ordering::SeqCst);
        hub.deactivate_profile(PROF_P);
        job_done_rx
            .recv_timeout(WAIT_LIMIT)
            .expect("sync job finished after post-commit fault");

        let db_path = dir.join(super::super::foundation::DB_FILE);
        let mut engine = crate::local_store::open_engine(EngineKind::Rsqlite, &db_path, true)
            .expect("open db after sync post-commit");
        let p_active = engine
            .query(
                "SELECT active FROM mail_profiles WHERE profile_id = ?1",
                &[crate::local_store::SqlValue::Text(PROF_P.to_owned())],
            )
            .expect("query PROF_P active")
            .first()
            .and_then(|r| r.first())
            .and_then(crate::local_store::SqlValue::as_i64);
        let pending_after_sync = pending_root_deactivations(Some(&dir));
        let p_acks_after_sync = deact_acks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|id| id.as_str() == PROF_P)
            .count();

        // Observe briefly if run_sync_job erroneously scheduled a retry.
        let saw_retry = retry_rx.recv_timeout(Duration::from_millis(250)).is_ok();
        armed.store(false, Ordering::SeqCst);
        let _ = idle_rx.try_recv();

        assert_eq!(
            p_active,
            Some(0),
            "PROF_P must already be committed inactive"
        );
        assert!(
            !pending_after_sync.iter().any(|p| p == PROF_P),
            "run_sync_job PostCommit error must clear committed PROF_P from pending_root_deactivations"
        );
        assert_eq!(
            p_acks_after_sync, 1,
            "run_sync_job PostCommit error must notify deactivation ack sink exactly once"
        );
        assert!(
            !saw_retry,
            "run_sync_job PostCommit error must not retry a confirmed commit; post_hits={}",
            post_hits.load(Ordering::SeqCst)
        );
        assert_eq!(
            post_hits.load(Ordering::SeqCst),
            1,
            "run_sync_job must execute PostCommitPermissionCheck only once (no retry)"
        );
    }
}
