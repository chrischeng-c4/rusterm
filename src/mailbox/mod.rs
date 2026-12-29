//! Isolated persistent profile mailbox foundation (#502).
//!
//! Kept decoupled from CLI, MCP, GUI, and Hive until wiring is approved.
//! Reading or replying to a letter never implies task takeover, acceptance,
//! completion, or user permission.

pub mod command;
pub mod engine;
pub mod foundation;
pub mod peer;
pub mod rpc;
pub mod service;
pub mod store;
pub mod types;

pub use crate::local_store::{CancelFlag, LockWait};
pub use command::{
    execute_mail_command, mail_help_text, mail_mcp_tool_definitions, parse_mail_cli,
    parse_mail_mcp_call, run_mail_cli, run_mail_mcp_call, ActiveTabContext, CallerAuthority,
    MailAuditRecord, MailCliAction, MailCliRun, MailCommand, MailHelpTopic, MailMcpCallResult,
    MailOp, MailOutcome, MailOutput,
};
pub use engine::{integrity_check_copy, EngineCapabilities, SqlEngine, SqlValue};
pub use foundation::{
    ensure_private_dir, ensure_private_file, exclude_from_backup, is_excluded_from_backup,
    random_id, read_bell_nonce, read_scope_digest, request_fingerprint, ChannelLock, Clock,
    FaultHook, FaultPoint, FormatMarker, FormatStage, ManualClock, SystemClock,
};
pub use service::MailboxService;
pub use store::{MailboxStore, ScopedMailboxStore};
pub use types::{
    AddressInfo, BodyStatus, CallerIdentity, CallerKind, EngineKind, LetterState, LetterSummary,
    LetterView, MailboxConfig, MailboxError, MailboxLimits, MailboxRequest, MailboxResponse,
    OpKind, ReadBatchResult, ReplyResult, RetentionPolicy, RouteInfo, RouteState, SendResult,
    StatusResult, WithdrawResult, CURRENT_SCHEMA_VERSION, CURRENT_WRITER_VERSION,
};
