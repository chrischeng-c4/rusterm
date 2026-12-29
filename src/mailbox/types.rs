//! Core types for the single-channel, single-profile mailbox (#502).

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use crate::local_store::EngineKind;
use crate::local_store::StoreError;

pub const CURRENT_SCHEMA_VERSION: u32 = 1;
pub const CURRENT_WRITER_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LetterState {
    Waiting,
    Read,
    Withdrawn,
    Expired,
}

impl LetterState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Read => "read",
            Self::Withdrawn => "withdrawn",
            Self::Expired => "expired",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "waiting" => Some(Self::Waiting),
            "read" => Some(Self::Read),
            "withdrawn" => Some(Self::Withdrawn),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteState {
    Open,
    Closed,
}

impl RouteState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "open" => Some(Self::Open),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    Send,
    Reply,
}

impl OpKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Reply => "reply",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerKind {
    Tab,
    TemporaryTty,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerIdentity {
    pub channel: String,
    pub profile_id: String,
    pub tab_id: String,
    pub kind: CallerKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxLimits {
    pub max_body_bytes: usize,
    pub max_unread_per_tab: usize,
    pub max_sends_per_minute: usize,
    pub max_messages_per_thread: usize,
    pub max_read_batches_per_tab: usize,
}

impl Default for MailboxLimits {
    fn default() -> Self {
        Self {
            max_body_bytes: 64 * 1024,
            max_unread_per_tab: 100,
            max_sends_per_minute: 30,
            max_messages_per_thread: 100,
            max_read_batches_per_tab: 1000,
        }
    }
}

/// Approved retention defaults (`14d` unread, `>=7d` read/active-reply, `30d` metadata).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    pub unread_ttl_ms: i64,
    pub read_after_thread_last_ms: i64,
    pub metadata_retention_ms: i64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        const DAY_MS: i64 = 24 * 60 * 60 * 1000;
        Self {
            unread_ttl_ms: 14 * DAY_MS,
            read_after_thread_last_ms: 7 * DAY_MS,
            metadata_retention_ms: 30 * DAY_MS,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BodyStatus {
    #[default]
    Available,
    Purged,
    MetadataRemoved,
}

#[derive(Clone, Debug)]
pub struct MailboxConfig {
    pub dir: PathBuf,
    pub channel: String,
    pub engine: EngineKind,
    pub limits: MailboxLimits,
    pub retention: RetentionPolicy,
    pub rusqlite_secure_delete: bool,
    pub busy_retry_attempts: usize,
    pub lock_timeout: Duration,
}

impl MailboxConfig {
    pub fn new(dir: PathBuf, channel: impl Into<String>, engine: EngineKind) -> Self {
        Self {
            dir,
            channel: channel.into(),
            engine,
            limits: MailboxLimits::default(),
            retention: RetentionPolicy::default(),
            rusqlite_secure_delete: true,
            busy_retry_attempts: 100,
            lock_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteInfo {
    pub tab_id: String,
    pub profile_id: String,
    pub workspace: String,
    pub name: String,
    pub numeric_session_id: Option<i64>,
    pub state: RouteState,
    pub rev: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bell_warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressInfo {
    pub tab_id: String,
    pub workspace: String,
    pub name: String,
    pub state: RouteState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LetterSummary {
    pub seq: i64,
    pub message_id: String,
    pub thread_id: String,
    pub reply_to_id: Option<String>,
    pub profile_id: String,
    pub from_tab_id: String,
    pub to_tab_id: String,
    pub from_name_snapshot: String,
    pub to_name_snapshot: String,
    pub wants_answer: bool,
    pub state: LetterState,
    pub answered: bool,
    pub reply_count: i64,
    pub body_purged: bool,
    pub created_at_ms: i64,
    pub read_at_ms: Option<i64>,
    pub withdrawn_at_ms: Option<i64>,
    pub expired_at_ms: Option<i64>,
    pub body_purged_at_ms: Option<i64>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LetterView {
    pub summary: LetterSummary,
    pub body_utf8: Option<String>,
    pub body_purged: bool,
    #[serde(default)]
    pub body_status: BodyStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bell_warning: Option<String>,
}

impl fmt::Debug for LetterView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let body_label = match &self.body_utf8 {
            Some(body) => format!("<redacted {} bytes>", body.len()),
            None => "None".to_owned(),
        };
        f.debug_struct("LetterView")
            .field("summary", &self.summary)
            .field("body_utf8", &body_label)
            .field("body_purged", &self.body_purged)
            .field("body_status", &self.body_status)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendResult {
    pub message_id: String,
    pub thread_id: String,
    pub to_tab_id: String,
    pub to_name_snapshot: String,
    pub state: LetterState,
    pub deduplicated: bool,
    pub body_purged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bell_warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyResult {
    pub message_id: String,
    pub thread_id: String,
    pub reply_to_id: String,
    pub to_tab_id: String,
    pub recipient_closed: bool,
    pub state: LetterState,
    pub deduplicated: bool,
    pub body_purged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bell_warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResult {
    pub summary: LetterSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bell_warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WithdrawResult {
    pub message_id: String,
    pub state: LetterState,
    pub already_withdrawn: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bell_warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadBatchResult {
    pub letters: Vec<LetterView>,
    pub replayed: bool,
    pub read_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bell_warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum MailboxError {
    Unimplemented {
        message: String,
    },
    InvalidInput {
        message: String,
    },
    Forbidden {
        message: String,
    },
    NotFound {
        message: String,
    },
    AmbiguousTarget {
        target: String,
        candidates: Vec<RouteInfo>,
    },
    QuotaExceeded {
        limit: String,
        message: String,
    },
    Conflict {
        message: String,
    },
    IncompatibleFormat {
        message: String,
    },
    Corrupt {
        message: String,
    },
    Busy {
        message: String,
    },
    Cancelled {
        message: String,
    },
    OutcomeUnknown {
        message: String,
    },
    PostCommit {
        cause: Box<MailboxError>,
    },
    Unsupported {
        message: String,
    },
    Io {
        message: String,
    },
    Storage {
        message: String,
    },
}

impl MailboxError {
    pub fn unimplemented(message: impl Into<String>) -> Self {
        Self::Unimplemented {
            message: message.into(),
        }
    }
}

impl fmt::Display for MailboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unimplemented { message }
            | Self::InvalidInput { message }
            | Self::Forbidden { message }
            | Self::NotFound { message }
            | Self::Conflict { message }
            | Self::IncompatibleFormat { message }
            | Self::Corrupt { message }
            | Self::Busy { message }
            | Self::Cancelled { message }
            | Self::OutcomeUnknown { message }
            | Self::Unsupported { message }
            | Self::Io { message }
            | Self::Storage { message } => write!(f, "{message}"),
            Self::PostCommit { cause } => {
                write!(f, "committed, but post-commit step failed: {cause}")
            }
            Self::AmbiguousTarget { target, candidates } => {
                let list: Vec<String> = candidates
                    .iter()
                    .map(|c| format!("{}:{} ({})", c.workspace, c.name, c.tab_id))
                    .collect();
                write!(
                    f,
                    "ambiguous target '{target}' ({} matches: {})",
                    candidates.len(),
                    list.join(", ")
                )
            }
            Self::QuotaExceeded { limit, message } => {
                write!(f, "quota exceeded ({limit}): {message}")
            }
        }
    }
}

impl std::error::Error for MailboxError {}

impl From<StoreError> for MailboxError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::Unimplemented(message) => Self::Unimplemented { message },
            StoreError::InvalidInput(message) => Self::InvalidInput { message },
            StoreError::Forbidden(message) => Self::Forbidden { message },
            StoreError::Conflict(message) => Self::Conflict { message },
            StoreError::IncompatibleFormat(message) => Self::IncompatibleFormat { message },
            StoreError::Corrupt(message) => Self::Corrupt { message },
            StoreError::Busy(message) => Self::Busy { message },
            StoreError::Cancelled(message) => Self::Cancelled { message },
            StoreError::OutcomeUnknown(message) => Self::OutcomeUnknown { message },
            StoreError::PostCommit { cause } => Self::PostCommit {
                cause: Box::new((*cause).into()),
            },
            StoreError::Unsupported(message) => Self::Unsupported { message },
            StoreError::Io(message) => Self::Io { message },
            StoreError::Storage(message) => Self::Storage { message },
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MailboxRequest {
    Send {
        caller: CallerIdentity,
        to: String,
        body_utf8: String,
        #[serde(default)]
        wants_answer: bool,
        #[serde(default)]
        key: Option<String>,
    },
    Reply {
        caller: CallerIdentity,
        reply_to_id: String,
        body_utf8: String,
        #[serde(default)]
        wants_answer: bool,
        #[serde(default)]
        key: Option<String>,
    },
    Status {
        caller: CallerIdentity,
        message_id: String,
    },
    Withdraw {
        caller: CallerIdentity,
        message_id: String,
    },
    List {
        caller: CallerIdentity,
        #[serde(default)]
        sent: bool,
        #[serde(default)]
        limit: Option<usize>,
    },
    Read {
        caller: CallerIdentity,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        key: Option<String>,
    },
    Reopen {
        caller: CallerIdentity,
        message_id: String,
    },
    Addresses {
        caller: CallerIdentity,
    },
}

impl fmt::Debug for MailboxRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Send {
                caller,
                to,
                body_utf8,
                wants_answer,
                key,
            } => f
                .debug_struct("Send")
                .field("caller", caller)
                .field("to", to)
                .field(
                    "body_utf8",
                    &format!("<redacted {} bytes>", body_utf8.len()),
                )
                .field("wants_answer", wants_answer)
                .field("key", key)
                .finish(),
            Self::Reply {
                caller,
                reply_to_id,
                body_utf8,
                wants_answer,
                key,
            } => f
                .debug_struct("Reply")
                .field("caller", caller)
                .field("reply_to_id", reply_to_id)
                .field(
                    "body_utf8",
                    &format!("<redacted {} bytes>", body_utf8.len()),
                )
                .field("wants_answer", wants_answer)
                .field("key", key)
                .finish(),
            Self::Status { caller, message_id } => f
                .debug_struct("Status")
                .field("caller", caller)
                .field("message_id", message_id)
                .finish(),
            Self::Withdraw { caller, message_id } => f
                .debug_struct("Withdraw")
                .field("caller", caller)
                .field("message_id", message_id)
                .finish(),
            Self::List {
                caller,
                sent,
                limit,
            } => f
                .debug_struct("List")
                .field("caller", caller)
                .field("sent", sent)
                .field("limit", limit)
                .finish(),
            Self::Read { caller, limit, key } => f
                .debug_struct("Read")
                .field("caller", caller)
                .field("limit", limit)
                .field("key", key)
                .finish(),
            Self::Reopen { caller, message_id } => f
                .debug_struct("Reopen")
                .field("caller", caller)
                .field("message_id", message_id)
                .finish(),
            Self::Addresses { caller } => {
                f.debug_struct("Addresses").field("caller", caller).finish()
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MailboxResponse {
    Send(SendResult),
    Reply(ReplyResult),
    Status(StatusResult),
    Withdraw(WithdrawResult),
    List { letters: Vec<LetterSummary> },
    Read(ReadBatchResult),
    Reopen(LetterView),
    Addresses { addresses: Vec<AddressInfo> },
    Error(MailboxError),
}
