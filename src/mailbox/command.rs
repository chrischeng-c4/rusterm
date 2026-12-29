//! Minimal compilable CLI/MCP command interface skeleton for `#502` RED tests.
//!
//! No CLI/MCP wiring or storage execution is implemented yet; unimplemented
//! actions return `MailboxError::Unimplemented`.

use std::fmt;
use std::io::{Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::local_store::CancelFlag;

use super::store::MailboxStore;
use super::types::{
    LetterSummary, LetterView, MailboxError, ReadBatchResult, ReplyResult, SendResult,
    StatusResult, WithdrawResult,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveTabContext {
    pub channel: String,
    pub profile_id: String,
    pub tab_id: String,
    pub workspace: String,
    pub name: String,
    pub numeric_session_id: Option<i64>,
    pub open: bool,
    pub temporary_tty: bool,
}

pub trait CallerAuthority {
    fn resolve_active_caller(&self) -> Result<ActiveTabContext, MailboxError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailOp {
    Send,
    List,
    Read,
    Show,
    Status,
    Reply,
    Withdraw,
}

impl MailOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::List => "list",
            Self::Read => "read",
            Self::Show => "show",
            Self::Status => "status",
            Self::Reply => "reply",
            Self::Withdraw => "withdraw",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailOutcome {
    Done,
    NotDone,
    Unknown,
}

impl MailOutcome {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Done => 0,
            Self::NotDone => 1,
            Self::Unknown => 3,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum MailCommand {
    Send {
        to: String,
        body_utf8: String,
        wants_answer: bool,
        key: Option<String>,
    },
    List {
        sent: bool,
        limit: Option<usize>,
    },
    Read {
        limit: Option<usize>,
        key: Option<String>,
    },
    Show {
        message_id: String,
    },
    Status {
        message_id: String,
    },
    Reply {
        reply_to_id: String,
        body_utf8: String,
        wants_answer: bool,
        key: Option<String>,
    },
    Withdraw {
        message_id: String,
    },
}

impl MailCommand {
    pub fn op(&self) -> MailOp {
        match self {
            Self::Send { .. } => MailOp::Send,
            Self::List { .. } => MailOp::List,
            Self::Read { .. } => MailOp::Read,
            Self::Show { .. } => MailOp::Show,
            Self::Status { .. } => MailOp::Status,
            Self::Reply { .. } => MailOp::Reply,
            Self::Withdraw { .. } => MailOp::Withdraw,
        }
    }
}

impl fmt::Debug for MailCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Send {
                to,
                body_utf8,
                wants_answer,
                key,
            } => f
                .debug_struct("Send")
                .field("to", to)
                .field(
                    "body_utf8",
                    &format!("<redacted {} bytes>", body_utf8.len()),
                )
                .field("wants_answer", wants_answer)
                .field("key", key)
                .finish(),
            Self::List { sent, limit } => f
                .debug_struct("List")
                .field("sent", sent)
                .field("limit", limit)
                .finish(),
            Self::Read { limit, key } => f
                .debug_struct("Read")
                .field("limit", limit)
                .field("key", key)
                .finish(),
            Self::Show { message_id } => f
                .debug_struct("Show")
                .field("message_id", message_id)
                .finish(),
            Self::Status { message_id } => f
                .debug_struct("Status")
                .field("message_id", message_id)
                .finish(),
            Self::Reply {
                reply_to_id,
                body_utf8,
                wants_answer,
                key,
            } => f
                .debug_struct("Reply")
                .field("reply_to_id", reply_to_id)
                .field(
                    "body_utf8",
                    &format!("<redacted {} bytes>", body_utf8.len()),
                )
                .field("wants_answer", wants_answer)
                .field("key", key)
                .finish(),
            Self::Withdraw { message_id } => f
                .debug_struct("Withdraw")
                .field("message_id", message_id)
                .finish(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MailOutput {
    Send(SendResult),
    List { letters: Vec<LetterSummary> },
    Read(ReadBatchResult),
    Show(LetterView),
    Status(StatusResult),
    Reply(ReplyResult),
    Withdraw(WithdrawResult),
}

impl fmt::Debug for MailOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MailOutput")
            .field("kind", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailAuditRecord {
    pub op: MailOp,
    pub ok: bool,
    pub outcome: MailOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_tab_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replayed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deduplicated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bell_warning: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailHelpTopic {
    Main,
    Send,
    List,
    Read,
    Show,
    Status,
    Reply,
    Withdraw,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MailCliAction {
    Help(MailHelpTopic),
    Run { command: MailCommand, json: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailCliRun {
    pub exit_code: i32,
    pub outcome: MailOutcome,
    pub audit: Option<MailAuditRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailMcpCallResult {
    pub content_json: Value,
    pub is_error: bool,
    pub outcome: MailOutcome,
    pub audit: MailAuditRecord,
}

pub fn mail_help_text(_topic: MailHelpTopic) -> &'static str {
    "unimplemented"
}

pub fn mail_mcp_tool_definitions() -> Value {
    Value::Array(Vec::new())
}

pub fn parse_mail_cli(
    _args: &[String],
    _stdin: &mut dyn Read,
    _stdin_is_tty: bool,
    _max_body_bytes: usize,
) -> Result<MailCliAction, MailboxError> {
    Err(MailboxError::unimplemented(
        "mailbox::parse_mail_cli is not implemented yet",
    ))
}

pub fn parse_mail_mcp_call(
    _tool_name: &str,
    _args: &Map<String, Value>,
    _max_body_bytes: usize,
) -> Result<MailCommand, MailboxError> {
    Err(MailboxError::unimplemented(
        "mailbox::parse_mail_mcp_call is not implemented yet",
    ))
}

pub fn execute_mail_command(
    _store: &MailboxStore,
    _authority: &dyn CallerAuthority,
    command: &MailCommand,
    _cancel: Option<&CancelFlag>,
) -> (Result<MailOutput, MailboxError>, MailAuditRecord) {
    let err = MailboxError::unimplemented("mailbox::execute_mail_command is not implemented yet");
    let audit = MailAuditRecord {
        op: command.op(),
        ok: false,
        outcome: MailOutcome::NotDone,
        error_code: Some("unimplemented".into()),
        message_id: None,
        thread_id: None,
        to_tab_id: None,
        count: None,
        replayed: None,
        deduplicated: None,
        body_bytes: None,
        bell_warning: None,
    };
    (Err(err), audit)
}

#[allow(clippy::too_many_arguments)]
pub fn run_mail_cli(
    _store: &MailboxStore,
    _authority: &dyn CallerAuthority,
    _args: &[String],
    _stdin: &mut dyn Read,
    _stdin_is_tty: bool,
    _cancel: Option<&CancelFlag>,
    _stdout: &mut dyn Write,
    _stderr: &mut dyn Write,
) -> MailCliRun {
    MailCliRun {
        exit_code: MailOutcome::NotDone.exit_code(),
        outcome: MailOutcome::NotDone,
        audit: Some(MailAuditRecord {
            op: MailOp::Send,
            ok: false,
            outcome: MailOutcome::NotDone,
            error_code: Some("unimplemented".into()),
            message_id: None,
            thread_id: None,
            to_tab_id: None,
            count: None,
            replayed: None,
            deduplicated: None,
            body_bytes: None,
            bell_warning: None,
        }),
    }
}

pub fn run_mail_mcp_call(
    _store: &MailboxStore,
    _authority: &dyn CallerAuthority,
    _tool_name: &str,
    _args: &Map<String, Value>,
    _cancel: Option<&CancelFlag>,
) -> MailMcpCallResult {
    MailMcpCallResult {
        content_json: Value::Null,
        is_error: true,
        outcome: MailOutcome::NotDone,
        audit: MailAuditRecord {
            op: MailOp::Send,
            ok: false,
            outcome: MailOutcome::NotDone,
            error_code: Some("unimplemented".into()),
            message_id: None,
            thread_id: None,
            to_tab_id: None,
            count: None,
            replayed: None,
            deduplicated: None,
            body_bytes: None,
            bell_warning: None,
        },
    }
}
