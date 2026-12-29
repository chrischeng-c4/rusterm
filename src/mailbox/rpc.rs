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
