//! Shared CLI/MCP command parsing, validation, authoritative caller resolution,
//! redaction, and non-body audit records for the single-profile mailbox (`#502`).
//!
//! Kept isolated inside `src/mailbox/` until `src/cli.rs` and `src/mcp.rs` wiring.

use std::fmt;
use std::io::{Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::local_store::{CancelFlag, LockWait};

use super::store::MailboxStore;
use super::types::{
    CallerIdentity, CallerKind, LetterSummary, LetterView, MailboxError, ReadBatchResult,
    ReplyResult, SendResult, StatusResult, WithdrawResult,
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

    /// Optional live recipient check run inside the `mail.send` transaction
    /// *only after* the idempotency ledger check misses. Returns the pinned
    /// stable `tab_id` UUID so raw names are never re-resolved against a stale
    /// database row.
    fn verify_send_target(&self) -> Result<Option<String>, MailboxError> {
        Ok(None)
    }

    /// Optional live open/closed check for `mail.reply`'s `recipient_closed`
    /// field, queried inside the actual reply transaction (including replay).
    fn is_recipient_closed(&self, _profile_id: &str, _tab_id: &str) -> Option<bool> {
        None
    }

    /// Optional foreground commit observer invoked only on the user operation
    /// transaction immediately before `COMMIT` and after confirmed commit.
    fn commit_observer(&self) -> Option<&crate::local_store::handle::CommitObserver<'_>> {
        None
    }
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
    List {
        letters: Vec<LetterSummary>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bell_warning: Option<String>,
    },
    Read(ReadBatchResult),
    Show(LetterView),
    Status(StatusResult),
    Reply(ReplyResult),
    Withdraw(WithdrawResult),
}

fn redacted_letter_view_debug(f: &mut fmt::Formatter<'_>, view: &LetterView) -> fmt::Result {
    let body_label = match &view.body_utf8 {
        Some(body) => format!("<redacted {} bytes>", body.len()),
        None => "None".to_owned(),
    };
    f.debug_struct("LetterView")
        .field("summary", &view.summary)
        .field("body_utf8", &body_label)
        .field("body_purged", &view.body_purged)
        .field("body_status", &view.body_status)
        .finish()
}

struct RedactedView<'a>(&'a LetterView);

impl fmt::Debug for RedactedView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        redacted_letter_view_debug(f, self.0)
    }
}

impl fmt::Debug for MailOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Send(r) => f.debug_tuple("Send").field(r).finish(),
            Self::List {
                letters,
                bell_warning,
            } => f
                .debug_struct("List")
                .field("letters", letters)
                .field("bell_warning", bell_warning)
                .finish(),
            Self::Read(batch) => {
                let views: Vec<RedactedView<'_>> = batch.letters.iter().map(RedactedView).collect();
                f.debug_struct("Read")
                    .field("letters", &views)
                    .field("replayed", &batch.replayed)
                    .field("read_key", &batch.read_key)
                    .field("bell_warning", &batch.bell_warning)
                    .finish()
            }
            Self::Show(view) => f.debug_tuple("Show").field(&RedactedView(view)).finish(),
            Self::Status(r) => f.debug_tuple("Status").field(r).finish(),
            Self::Reply(r) => f.debug_tuple("Reply").field(r).finish(),
            Self::Withdraw(r) => f.debug_tuple("Withdraw").field(r).finish(),
        }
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

#[derive(Clone, PartialEq, Eq)]
pub struct MailMcpCallResult {
    pub content_json: Value,
    pub is_error: bool,
    pub outcome: MailOutcome,
    pub audit: MailAuditRecord,
}

fn redact_json_bodies(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if (k == "body_utf8" || k == "body") && v.is_string() {
                    let len = v.as_str().map_or(0, str::len);
                    out.insert(k.clone(), Value::String(format!("<redacted {len} bytes>")));
                } else {
                    out.insert(k.clone(), redact_json_bodies(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_json_bodies).collect()),
        other => other.clone(),
    }
}

impl fmt::Debug for MailMcpCallResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MailMcpCallResult")
            .field("content_json", &redact_json_bodies(&self.content_json))
            .field("is_error", &self.is_error)
            .field("outcome", &self.outcome)
            .field("audit", &self.audit)
            .finish()
    }
}

fn invalid(message: impl Into<String>) -> MailboxError {
    MailboxError::InvalidInput {
        message: message.into(),
    }
}

fn outcome_of_error(err: &MailboxError) -> MailOutcome {
    match err {
        MailboxError::PostCommit { .. } => MailOutcome::Done,
        MailboxError::OutcomeUnknown { .. } => MailOutcome::Unknown,
        _ => MailOutcome::NotDone,
    }
}

fn exit_code_of_error(err: &MailboxError) -> i32 {
    match err {
        MailboxError::PostCommit { .. } => 1,
        MailboxError::OutcomeUnknown { .. } => 3,
        _ => 1,
    }
}

fn error_code(err: &MailboxError) -> &'static str {
    match err {
        MailboxError::Unimplemented { .. } => "unimplemented",
        MailboxError::InvalidInput { .. } => "invalid_input",
        MailboxError::Forbidden { .. } => "forbidden",
        MailboxError::NotFound { .. } => "not_found",
        MailboxError::AmbiguousTarget { .. } => "ambiguous_target",
        MailboxError::QuotaExceeded { .. } => "quota_exceeded",
        MailboxError::Conflict { .. } => "conflict",
        MailboxError::IncompatibleFormat { .. } => "incompatible_format",
        MailboxError::Corrupt { .. } => "corrupt",
        MailboxError::Busy { .. } => "busy",
        MailboxError::Cancelled { .. } => "cancelled",
        MailboxError::OutcomeUnknown { .. } => "outcome_unknown",
        MailboxError::PostCommit { .. } => "post_commit_error",
        MailboxError::Unsupported { .. } => "unsupported",
        MailboxError::Io { .. } => "io",
        MailboxError::Storage { .. } => "storage",
    }
}

fn error_json(err: &MailboxError) -> Value {
    let outcome = outcome_of_error(err);
    let outcome_str = match outcome {
        MailOutcome::Done => "done",
        MailOutcome::NotDone => "not_done",
        MailOutcome::Unknown => "unknown",
    };
    let mut obj = match serde_json::to_value(err) {
        Ok(Value::Object(map)) => map,
        _ => {
            let mut map = Map::new();
            map.insert("code".into(), Value::String(error_code(err).into()));
            map.insert("message".into(), Value::String(err.to_string()));
            map
        }
    };
    obj.insert("code".into(), Value::String(error_code(err).into()));
    if matches!(err, MailboxError::PostCommit { .. }) {
        obj.insert("message".into(), Value::String(err.to_string()));
    }
    obj.insert("outcome".into(), Value::String(outcome_str.into()));
    Value::Object(obj)
}

fn is_caller_spoof_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--from" | "--caller" | "--profile" | "--tab-id" | "--channel" | "--as"
    )
}

fn is_body_flag(flag: &str) -> bool {
    matches!(flag, "--body" | "--message" | "-m")
}

fn flag_name(arg: &str) -> &str {
    arg.split_once('=').map_or(arg, |(name, _)| name)
}

fn take_cli_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, MailboxError> {
    if let Some((_, val)) = args[*idx].split_once('=') {
        *idx += 1;
        return Ok(val.to_owned());
    }
    let next = args
        .get(*idx + 1)
        .filter(|v| !v.starts_with('-'))
        .ok_or_else(|| invalid(format!("missing value for flag '{flag}'")))?;
    *idx += 2;
    Ok(next.clone())
}

fn parse_limit(raw: &str, flag: &str, max: usize) -> Result<usize, MailboxError> {
    let n = raw
        .parse::<usize>()
        .map_err(|_| invalid(format!("'{flag}' must be an integer between 1 and {max}")))?;
    if n == 0 || n > max {
        return Err(invalid(format!(
            "'{flag}' must be between 1 and {max}, got {n}"
        )));
    }
    Ok(n)
}

fn read_body_from_stdin(
    stdin: &mut dyn Read,
    stdin_is_tty: bool,
    max_body_bytes: usize,
) -> Result<String, MailboxError> {
    if stdin_is_tty {
        return Err(invalid(
            "mail body must be piped via stdin (interactive TTY refused)",
        ));
    }
    let limit = (max_body_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    stdin
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| MailboxError::Io {
            message: format!("failed to read mail body from stdin: {e}"),
        })?;
    if buf.len() > max_body_bytes {
        return Err(MailboxError::QuotaExceeded {
            limit: "max_body_bytes".into(),
            message: format!("body exceeds configured limit of {max_body_bytes} bytes"),
        });
    }
    if buf.is_empty() {
        return Err(invalid("mail body from stdin must not be empty"));
    }
    String::from_utf8(buf).map_err(|_| invalid("mail body must be valid UTF-8"))
}

fn validate_non_empty_field(label: &str, raw: &str) -> Result<(), MailboxError> {
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(invalid(format!(
            "{label} must be non-empty and contain no NUL"
        )));
    }
    Ok(())
}

pub fn mail_help_text(topic: MailHelpTopic) -> &'static str {
    match topic {
        MailHelpTopic::Main => concat!(
            "Usage: mail <subcommand> [options]\n",
            "\n",
            "Subcommands:\n",
            "  send <to> [--wants-answer] [--key <k>] [--json]     Read UTF-8 body from stdin and leave a letter.\n",
            "  list [--sent] [--limit <n>] [--json]                List metadata summaries without bodies.\n",
            "  read [--limit <n>] [--key <k>] [--json]             Claim unread letters (or replay a keyed batch).\n",
            "  show <message-id> [--json]                          Reopen an eligible letter and show its body.\n",
            "  status <message-id> [--json]                        Show metadata and reply state without body.\n",
            "  reply <message-id> [--wants-answer] [--key <k>] [--json]\n",
            "                                                      Read UTF-8 reply body from stdin.\n",
            "  withdraw <message-id> [--json]                      Withdraw an unread letter sent by this tab.\n",
            "\n",
            "Caller identity comes solely from the active ", crate::names::app!(), " tab; self-claimed caller flags are refused.\n",
            "Quotas and retention follow the configured store policy.\n",
            "Exit codes: 0 done, 1 not done, 3 outcome unknown.\n",
        ),
        MailHelpTopic::Send => {
            "Usage: mail send <to> [--wants-answer] [--key <k>] [--json]\n\
             Reads UTF-8 body strictly from stdin (interactive TTY and body flags are refused).\n\
             Body size follows the configured store limit. Exit codes: 0 done, 1 not done, 3 unknown.\n"
        }
        MailHelpTopic::List => {
            "Usage: mail list [--sent] [--limit <1..1000>] [--json]\n\
             Lists metadata summaries without body text.\n"
        }
        MailHelpTopic::Read => {
            "Usage: mail read [--limit <1..100>] [--key <k>] [--json]\n\
             Claims unread letters ordered by sequence, or replays the exact batch for --key.\n"
        }
        MailHelpTopic::Show => {
            "Usage: mail show <message-id> [--json]\n\
             Reopens an already-read letter (or sender-sent letter) subject to configured retention.\n"
        }
        MailHelpTopic::Status => {
            "Usage: mail status <message-id> [--json]\n\
             Returns metadata and distinct reply state without body text.\n"
        }
        MailHelpTopic::Reply => {
            "Usage: mail reply <message-id> [--wants-answer] [--key <k>] [--json]\n\
             Reads UTF-8 reply body strictly from stdin. Replies target the original sender.\n"
        }
        MailHelpTopic::Withdraw => {
            "Usage: mail withdraw <message-id> [--json]\n\
             Withdraws an unread letter sent by the active tab.\n"
        }
    }
}

pub fn parse_mail_cli(
    args: &[String],
    stdin: &mut dyn Read,
    stdin_is_tty: bool,
    max_body_bytes: usize,
) -> Result<MailCliAction, MailboxError> {
    let Some(first) = args.first() else {
        return Ok(MailCliAction::Help(MailHelpTopic::Main));
    };
    let rest = &args[1..];
    match first.as_str() {
        "help" | "--help" | "-h" => Ok(MailCliAction::Help(MailHelpTopic::Main)),
        "send" => parse_cli_send(rest, stdin, stdin_is_tty, max_body_bytes),
        "list" => parse_cli_list(rest),
        "read" => parse_cli_read(rest),
        "show" => parse_cli_single_id(rest, MailHelpTopic::Show, |id| MailCommand::Show {
            message_id: id,
        }),
        "status" => parse_cli_single_id(rest, MailHelpTopic::Status, |id| MailCommand::Status {
            message_id: id,
        }),
        "reply" => parse_cli_reply(rest, stdin, stdin_is_tty, max_body_bytes),
        "withdraw" => parse_cli_single_id(rest, MailHelpTopic::Withdraw, |id| {
            MailCommand::Withdraw { message_id: id }
        }),
        other => Err(invalid(format!("unknown mail subcommand '{other}'"))),
    }
}

fn parse_cli_send(
    args: &[String],
    stdin: &mut dyn Read,
    stdin_is_tty: bool,
    max_body_bytes: usize,
) -> Result<MailCliAction, MailboxError> {
    let mut to: Option<String> = None;
    let mut wants_answer = false;
    let mut key: Option<String> = None;
    let mut json = false;
    let mut end_of_flags = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        if !end_of_flags && arg.starts_with('-') {
            let name = flag_name(arg);
            if matches!(name, "--help" | "-h") {
                return Ok(MailCliAction::Help(MailHelpTopic::Send));
            }
            if arg == "--" {
                end_of_flags = true;
                i += 1;
                continue;
            }
            if is_caller_spoof_flag(name) {
                return Err(invalid(format!(
                    "caller flag '{name}' is not allowed; identity comes from the active tab"
                )));
            }
            if is_body_flag(name) {
                return Err(invalid(
                    "mail body flags are not allowed; pipe UTF-8 body via stdin",
                ));
            }
            match name {
                "--wants-answer" if arg == name => {
                    wants_answer = true;
                    i += 1;
                    continue;
                }
                "--json" if arg == name => {
                    json = true;
                    i += 1;
                    continue;
                }
                "--key" => {
                    if key.is_some() {
                        return Err(invalid("duplicate '--key' flag"));
                    }
                    let val = take_cli_value(args, &mut i, "--key")?;
                    validate_non_empty_field("key", &val)?;
                    key = Some(val);
                    continue;
                }
                _ => {
                    return Err(invalid(format!("unknown flag '{name}' for 'mail send'")));
                }
            }
        }
        if to.is_some() {
            return Err(invalid(
                "unexpected extra positional argument for 'mail send'; pipe body via stdin",
            ));
        }
        validate_non_empty_field("to", arg)?;
        to = Some(arg.to_owned());
        i += 1;
    }

    let to = to.ok_or_else(|| invalid("missing required recipient <to> for 'mail send'"))?;
    let body_utf8 = read_body_from_stdin(stdin, stdin_is_tty, max_body_bytes)?;
    Ok(MailCliAction::Run {
        command: MailCommand::Send {
            to,
            body_utf8,
            wants_answer,
            key,
        },
        json,
    })
}

fn parse_cli_reply(
    args: &[String],
    stdin: &mut dyn Read,
    stdin_is_tty: bool,
    max_body_bytes: usize,
) -> Result<MailCliAction, MailboxError> {
    let mut reply_to_id: Option<String> = None;
    let mut wants_answer = false;
    let mut key: Option<String> = None;
    let mut json = false;
    let mut end_of_flags = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        if !end_of_flags && arg.starts_with('-') {
            let name = flag_name(arg);
            if matches!(name, "--help" | "-h") {
                return Ok(MailCliAction::Help(MailHelpTopic::Reply));
            }
            if arg == "--" {
                end_of_flags = true;
                i += 1;
                continue;
            }
            if is_caller_spoof_flag(name) {
                return Err(invalid(format!(
                    "caller flag '{name}' is not allowed; identity comes from the active tab"
                )));
            }
            if is_body_flag(name) {
                return Err(invalid(
                    "mail body flags are not allowed; pipe UTF-8 body via stdin",
                ));
            }
            match name {
                "--wants-answer" if arg == name => {
                    wants_answer = true;
                    i += 1;
                    continue;
                }
                "--json" if arg == name => {
                    json = true;
                    i += 1;
                    continue;
                }
                "--key" => {
                    if key.is_some() {
                        return Err(invalid("duplicate '--key' flag"));
                    }
                    let val = take_cli_value(args, &mut i, "--key")?;
                    validate_non_empty_field("key", &val)?;
                    key = Some(val);
                    continue;
                }
                _ => {
                    return Err(invalid(format!("unknown flag '{name}' for 'mail reply'")));
                }
            }
        }
        if reply_to_id.is_some() {
            return Err(invalid(
                "unexpected extra positional argument for 'mail reply'; pipe body via stdin",
            ));
        }
        validate_non_empty_field("message_id", arg)?;
        reply_to_id = Some(arg.to_owned());
        i += 1;
    }

    let reply_to_id =
        reply_to_id.ok_or_else(|| invalid("missing required <message-id> for 'mail reply'"))?;
    let body_utf8 = read_body_from_stdin(stdin, stdin_is_tty, max_body_bytes)?;
    Ok(MailCliAction::Run {
        command: MailCommand::Reply {
            reply_to_id,
            body_utf8,
            wants_answer,
            key,
        },
        json,
    })
}

fn parse_cli_list(args: &[String]) -> Result<MailCliAction, MailboxError> {
    let mut sent = false;
    let mut limit: Option<usize> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        let name = flag_name(arg);
        if matches!(name, "--help" | "-h") {
            return Ok(MailCliAction::Help(MailHelpTopic::List));
        }
        if is_caller_spoof_flag(name) {
            return Err(invalid(format!(
                "caller flag '{name}' is not allowed; identity comes from the active tab"
            )));
        }
        match name {
            "--sent" if arg == name => {
                sent = true;
                i += 1;
            }
            "--json" if arg == name => {
                json = true;
                i += 1;
            }
            "--limit" => {
                if limit.is_some() {
                    return Err(invalid("duplicate '--limit' flag"));
                }
                let raw = take_cli_value(args, &mut i, "--limit")?;
                limit = Some(parse_limit(&raw, "--limit", 1000)?);
            }
            _ => {
                return Err(invalid(format!(
                    "unexpected argument '{name}' for 'mail list'"
                )));
            }
        }
    }

    Ok(MailCliAction::Run {
        command: MailCommand::List { sent, limit },
        json,
    })
}

fn parse_cli_read(args: &[String]) -> Result<MailCliAction, MailboxError> {
    let mut limit: Option<usize> = None;
    let mut key: Option<String> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        let name = flag_name(arg);
        if matches!(name, "--help" | "-h") {
            return Ok(MailCliAction::Help(MailHelpTopic::Read));
        }
        if is_caller_spoof_flag(name) {
            return Err(invalid(format!(
                "caller flag '{name}' is not allowed; identity comes from the active tab"
            )));
        }
        match name {
            "--json" if arg == name => {
                json = true;
                i += 1;
            }
            "--limit" => {
                if limit.is_some() {
                    return Err(invalid("duplicate '--limit' flag"));
                }
                let raw = take_cli_value(args, &mut i, "--limit")?;
                limit = Some(parse_limit(&raw, "--limit", 100)?);
            }
            "--key" => {
                if key.is_some() {
                    return Err(invalid("duplicate '--key' flag"));
                }
                let val = take_cli_value(args, &mut i, "--key")?;
                validate_non_empty_field("key", &val)?;
                key = Some(val);
            }
            _ => {
                return Err(invalid(format!(
                    "unexpected argument '{name}' for 'mail read'"
                )));
            }
        }
    }

    Ok(MailCliAction::Run {
        command: MailCommand::Read { limit, key },
        json,
    })
}

fn parse_cli_single_id(
    args: &[String],
    topic: MailHelpTopic,
    build: impl FnOnce(String) -> MailCommand,
) -> Result<MailCliAction, MailboxError> {
    let mut message_id: Option<String> = None;
    let mut json = false;
    let mut end_of_flags = false;

    for arg in args {
        if !end_of_flags && arg.starts_with('-') {
            let name = flag_name(arg);
            if matches!(name, "--help" | "-h") {
                return Ok(MailCliAction::Help(topic));
            }
            if arg == "--" {
                end_of_flags = true;
                continue;
            }
            if is_caller_spoof_flag(name) {
                return Err(invalid(format!(
                    "caller flag '{name}' is not allowed; identity comes from the active tab"
                )));
            }
            if arg == "--json" {
                json = true;
                continue;
            }
            return Err(invalid(format!("unknown flag '{name}'")));
        }
        if message_id.is_some() {
            return Err(invalid("unexpected extra positional argument"));
        }
        validate_non_empty_field("message_id", arg)?;
        message_id = Some(arg.clone());
    }

    let message_id = message_id.ok_or_else(|| invalid("missing required <message-id>"))?;
    Ok(MailCliAction::Run {
        command: build(message_id),
        json,
    })
}

fn caller_from_authority(
    store: &MailboxStore,
    authority: &dyn CallerAuthority,
) -> Result<CallerIdentity, MailboxError> {
    let ctx = authority.resolve_active_caller()?;
    if ctx.channel != store.config().channel {
        return Err(MailboxError::Forbidden {
            message: "active tab channel does not match mailbox channel".into(),
        });
    }
    if ctx.temporary_tty {
        return Err(MailboxError::Forbidden {
            message: "temporary TTY tabs cannot use the mailbox".into(),
        });
    }
    if !ctx.open {
        return Err(MailboxError::Forbidden {
            message: "calling tab is closed".into(),
        });
    }
    Ok(CallerIdentity {
        channel: ctx.channel,
        profile_id: ctx.profile_id,
        tab_id: ctx.tab_id,
        kind: CallerKind::Tab,
    })
}

fn audit_for_ok(command: &MailCommand, output: &MailOutput) -> MailAuditRecord {
    let mut rec = MailAuditRecord {
        op: command.op(),
        ok: true,
        outcome: MailOutcome::Done,
        error_code: None,
        message_id: None,
        thread_id: None,
        to_tab_id: None,
        count: None,
        replayed: None,
        deduplicated: None,
        body_bytes: None,
        bell_warning: None,
    };
    match output {
        MailOutput::Send(r) => {
            rec.message_id = Some(r.message_id.clone());
            rec.thread_id = Some(r.thread_id.clone());
            rec.to_tab_id = Some(r.to_tab_id.clone());
            rec.deduplicated = Some(r.deduplicated);
            rec.bell_warning = r.bell_warning.clone();
            if let MailCommand::Send { body_utf8, .. } = command {
                rec.body_bytes = Some(body_utf8.len());
            }
        }
        MailOutput::Reply(r) => {
            rec.message_id = Some(r.message_id.clone());
            rec.thread_id = Some(r.thread_id.clone());
            rec.to_tab_id = Some(r.to_tab_id.clone());
            rec.deduplicated = Some(r.deduplicated);
            rec.bell_warning = r.bell_warning.clone();
            if let MailCommand::Reply { body_utf8, .. } = command {
                rec.body_bytes = Some(body_utf8.len());
            }
        }
        MailOutput::List {
            letters,
            bell_warning,
        } => {
            rec.count = Some(letters.len());
            rec.bell_warning = bell_warning.clone();
        }
        MailOutput::Read(batch) => {
            rec.count = Some(batch.letters.len());
            rec.replayed = Some(batch.replayed);
            rec.body_bytes = Some(
                batch
                    .letters
                    .iter()
                    .filter_map(|l| l.body_utf8.as_ref().map(String::len))
                    .sum(),
            );
            rec.bell_warning = batch.bell_warning.clone();
        }
        MailOutput::Show(view) => {
            rec.message_id = Some(view.summary.message_id.clone());
            rec.thread_id = Some(view.summary.thread_id.clone());
            rec.body_bytes = view.body_utf8.as_ref().map(String::len);
            rec.bell_warning = view.bell_warning.clone();
        }
        MailOutput::Status(r) => {
            rec.message_id = Some(r.summary.message_id.clone());
            rec.thread_id = Some(r.summary.thread_id.clone());
            rec.bell_warning = r.bell_warning.clone();
        }
        MailOutput::Withdraw(r) => {
            rec.message_id = Some(r.message_id.clone());
            rec.bell_warning = r.bell_warning.clone();
        }
    }
    rec
}

fn audit_for_err(op: MailOp, err: &MailboxError) -> MailAuditRecord {
    MailAuditRecord {
        op,
        ok: false,
        outcome: outcome_of_error(err),
        error_code: Some(error_code(err).into()),
        message_id: None,
        thread_id: None,
        to_tab_id: None,
        count: None,
        replayed: None,
        deduplicated: None,
        body_bytes: None,
        bell_warning: None,
    }
}

pub fn execute_mail_command(
    store: &MailboxStore,
    authority: &dyn CallerAuthority,
    command: &MailCommand,
    cancel: Option<&CancelFlag>,
) -> (Result<MailOutput, MailboxError>, MailAuditRecord) {
    let caller = match caller_from_authority(store, authority) {
        Ok(c) => c,
        Err(err) => {
            let audit = audit_for_err(command.op(), &err);
            return (Err(err), audit);
        }
    };
    let mut wait = LockWait::with_timeout(store.config().lock_timeout);
    if let Some(flag) = cancel {
        wait = wait.with_cancel(flag.clone());
    }
    let caller_check = |expected: &CallerIdentity| -> Result<(), MailboxError> {
        let live = caller_from_authority(store, authority)?;
        if live.channel != expected.channel
            || live.profile_id != expected.profile_id
            || live.tab_id != expected.tab_id
            || live.kind != expected.kind
        {
            return Err(MailboxError::Forbidden {
                message: "caller identity changed while waiting for mailbox lock".into(),
            });
        }
        Ok(())
    };
    let target_check = || authority.verify_send_target();
    let recipient_closed =
        |profile_id: &str, tab_id: &str| authority.is_recipient_closed(profile_id, tab_id);
    let mut scoped = store
        .with_request_wait(wait)
        .with_caller_check(&caller_check)
        .with_target_check(&target_check)
        .with_recipient_closed(&recipient_closed);
    if let Some(observer) = authority.commit_observer() {
        scoped = scoped.with_commit_observer(observer);
    }
    let result = match command {
        MailCommand::Send {
            to,
            body_utf8,
            wants_answer,
            key,
        } => scoped
            .send(&caller, to, body_utf8, *wants_answer, key.as_deref())
            .map(MailOutput::Send),
        MailCommand::List { sent, limit } => {
            scoped
                .list_with_bell(&caller, *sent, *limit)
                .map(|(letters, bell_warning)| MailOutput::List {
                    letters,
                    bell_warning,
                })
        }
        MailCommand::Read { limit, key } => scoped
            .read(&caller, *limit, key.as_deref())
            .map(MailOutput::Read),
        MailCommand::Show { message_id } => {
            scoped.reopen(&caller, message_id).map(MailOutput::Show)
        }
        MailCommand::Status { message_id } => {
            scoped.status(&caller, message_id).map(MailOutput::Status)
        }
        MailCommand::Reply {
            reply_to_id,
            body_utf8,
            wants_answer,
            key,
        } => scoped
            .reply(
                &caller,
                reply_to_id,
                body_utf8,
                *wants_answer,
                key.as_deref(),
            )
            .map(MailOutput::Reply),
        MailCommand::Withdraw { message_id } => scoped
            .withdraw(&caller, message_id)
            .map(MailOutput::Withdraw),
    };
    match result {
        Ok(output) => {
            let audit = audit_for_ok(command, &output);
            (Ok(output), audit)
        }
        Err(err) => {
            let audit = audit_for_err(command.op(), &err);
            (Err(err), audit)
        }
    }
}

fn escape_human_text(raw: &str, preserve_newlines: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let keep = ch == '\t' || (preserve_newlines && ch == '\n');
        if ch.is_control() && !keep {
            out.push_str(&format!("\\u{{{:x}}}", ch as u32));
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn format_human_output(output: &MailOutput) -> String {
    match output {
        MailOutput::Send(r) => format!(
            "sent {} (thread {}, to {}, state {}, deduplicated={})\n",
            escape_human_text(&r.message_id, false),
            escape_human_text(&r.thread_id, false),
            escape_human_text(&r.to_tab_id, false),
            r.state.as_str(),
            r.deduplicated
        ),
        MailOutput::Reply(r) => format!(
            "replied {} (reply_to {}, thread {}, to {}, recipient_closed={}, deduplicated={})\n",
            escape_human_text(&r.message_id, false),
            escape_human_text(&r.reply_to_id, false),
            escape_human_text(&r.thread_id, false),
            escape_human_text(&r.to_tab_id, false),
            r.recipient_closed,
            r.deduplicated
        ),
        MailOutput::Status(r) => format!(
            "{} state={} answered={} replies={} body_purged={}\n",
            escape_human_text(&r.summary.message_id, false),
            r.summary.state.as_str(),
            r.summary.answered,
            r.summary.reply_count,
            r.summary.body_purged
        ),
        MailOutput::Withdraw(r) => format!(
            "{} state={} already_withdrawn={}\n",
            escape_human_text(&r.message_id, false),
            r.state.as_str(),
            r.already_withdrawn
        ),
        MailOutput::List { letters, .. } => {
            if letters.is_empty() {
                return "no messages\n".to_owned();
            }
            let mut out = String::new();
            for l in letters {
                out.push_str(&format!(
                    "{} [{}] from={} to={} answered={}\n",
                    escape_human_text(&l.message_id, false),
                    l.state.as_str(),
                    escape_human_text(&l.from_name_snapshot, false),
                    escape_human_text(&l.to_name_snapshot, false),
                    l.answered
                ));
            }
            out
        }
        MailOutput::Read(batch) => {
            if batch.letters.is_empty() {
                return "no unread messages\n".to_owned();
            }
            let mut out = String::new();
            for v in &batch.letters {
                out.push_str(&format!(
                    "--- {} ({}) ---\n",
                    escape_human_text(&v.summary.message_id, false),
                    v.summary.state.as_str()
                ));
                if let Some(body) = &v.body_utf8 {
                    let safe = escape_human_text(body, true);
                    out.push_str(&safe);
                    if !safe.ends_with('\n') {
                        out.push('\n');
                    }
                } else {
                    out.push_str(&format!("[body {:?}]\n", v.body_status));
                }
            }
            out
        }
        MailOutput::Show(v) => {
            let mut out = format!(
                "--- {} ({}) ---\n",
                escape_human_text(&v.summary.message_id, false),
                v.summary.state.as_str()
            );
            if let Some(body) = &v.body_utf8 {
                let safe = escape_human_text(body, true);
                out.push_str(&safe);
                if !safe.ends_with('\n') {
                    out.push('\n');
                }
            } else {
                out.push_str(&format!("[body {:?}]\n", v.body_status));
            }
            out
        }
    }
}

pub(crate) fn output_bell_warning(output: &MailOutput) -> Option<&str> {
    match output {
        MailOutput::Send(r) => r.bell_warning.as_deref(),
        MailOutput::Reply(r) => r.bell_warning.as_deref(),
        MailOutput::Read(r) => r.bell_warning.as_deref(),
        MailOutput::Status(r) => r.bell_warning.as_deref(),
        MailOutput::Withdraw(r) => r.bell_warning.as_deref(),
        MailOutput::List { bell_warning, .. } => bell_warning.as_deref(),
        MailOutput::Show(view) => view.bell_warning.as_deref(),
    }
}

fn write_and_flush(stdout: &mut dyn Write, text: &str, trailing_nl: bool) -> std::io::Result<()> {
    stdout.write_all(text.as_bytes())?;
    if trailing_nl {
        stdout.write_all(b"\n")?;
    }
    stdout.flush()
}

#[allow(clippy::too_many_arguments)]
pub fn run_mail_cli(
    store: &MailboxStore,
    authority: &dyn CallerAuthority,
    args: &[String],
    stdin: &mut dyn Read,
    stdin_is_tty: bool,
    cancel: Option<&CancelFlag>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> MailCliRun {
    let max_body = store.config().limits.max_body_bytes;
    let action = match parse_mail_cli(args, stdin, stdin_is_tty, max_body) {
        Ok(a) => a,
        Err(err) => {
            let outcome = outcome_of_error(&err);
            let _ = writeln!(stderr, "mail: {err}");
            return MailCliRun {
                exit_code: exit_code_of_error(&err),
                outcome,
                audit: None,
            };
        }
    };
    let (command, json) = match action {
        MailCliAction::Help(topic) => {
            if let Err(err) = write_and_flush(stdout, mail_help_text(topic), false) {
                let _ = writeln!(stderr, "mail: output error: {err}");
                return MailCliRun {
                    exit_code: MailOutcome::NotDone.exit_code(),
                    outcome: MailOutcome::NotDone,
                    audit: None,
                };
            }
            return MailCliRun {
                exit_code: 0,
                outcome: MailOutcome::Done,
                audit: None,
            };
        }
        MailCliAction::Run { command, json } => (command, json),
    };
    let (result, mut audit) = execute_mail_command(store, authority, &command, cancel);
    match result {
        Ok(output) => {
            let write_res = if json {
                serde_json::to_string(&output)
                    .map_err(|e| std::io::Error::other(format!("serialize output: {e}")))
                    .and_then(|line| write_and_flush(stdout, &line, true))
            } else {
                write_and_flush(stdout, &format_human_output(&output), false)
            };
            if let Err(err) = write_res {
                let _ = writeln!(stderr, "mail: committed, but output error: {err}");
                // The operation already committed (`audit.outcome == MailOutcome::Done`).
                // Preserve that real outcome with a non-zero exit code and never re-run.
                audit.ok = false;
                audit.outcome = MailOutcome::Done;
                audit.error_code = Some("output_error".into());
                return MailCliRun {
                    exit_code: 1,
                    outcome: MailOutcome::Done,
                    audit: Some(audit),
                };
            }
            if !json {
                if let Some(warning) = output_bell_warning(&output) {
                    let _ = writeln!(stderr, "mail: warning: bell notification failed: {warning}");
                }
            }
            MailCliRun {
                exit_code: MailOutcome::Done.exit_code(),
                outcome: MailOutcome::Done,
                audit: Some(audit),
            }
        }
        Err(err) => {
            let outcome = outcome_of_error(&err);
            let _ = writeln!(stderr, "mail: {err}");
            if json && matches!(outcome, MailOutcome::Unknown | MailOutcome::Done) {
                if let Ok(line) = serde_json::to_string(&error_json(&err)) {
                    let _ = write_and_flush(stdout, &line, true);
                }
            }
            MailCliRun {
                exit_code: exit_code_of_error(&err),
                outcome,
                audit: Some(audit),
            }
        }
    }
}

pub fn mail_mcp_tool_definitions() -> Value {
    serde_json::json!([
        {
            "name": "rusterm_mail_send",
            "description": "Leave a persistent letter for a known tab in the active tab's profile and channel. Body size and quotas follow the configured store policy.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to": { "type": "string", "description": "Destination tab UUID or unambiguous name." },
                    "body": { "type": "string", "description": "UTF-8 letter body." },
                    "wants_answer": { "type": "boolean", "description": "Indicate that a reply is expected." },
                    "key": { "type": "string", "description": "Optional idempotency key scoped to the active tab." }
                },
                "required": ["to", "body"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_mail_list",
            "description": "List letter metadata summaries for the active tab without returning letter bodies.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sent": { "type": "boolean", "description": "List sent letters instead of inbox letters." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "Maximum number of summaries to return." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_mail_read",
            "description": "Claim unread letters for the active tab in sequence order, or replay the exact batch for a previously used key. Retention follows the configured store policy.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Maximum number of unread letters to claim." },
                    "key": { "type": "string", "description": "Optional read batch idempotency key." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_mail_show",
            "description": "Reopen an eligible letter for the active tab subject to the configured retention policy.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message_id": { "type": "string", "description": "Identifier of the letter to reopen." }
                },
                "required": ["message_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_mail_status",
            "description": "Check metadata and reply status of a letter without returning its body.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message_id": { "type": "string", "description": "Identifier of the letter to inspect." }
                },
                "required": ["message_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_mail_reply",
            "description": "Reply to a letter already read by the active tab. Target is derived from the original letter. Quotas follow the configured store policy.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "reply_to_id": { "type": "string", "description": "Identifier of the read letter to reply to." },
                    "body": { "type": "string", "description": "UTF-8 reply body." },
                    "wants_answer": { "type": "boolean", "description": "Indicate that a further reply is expected." },
                    "key": { "type": "string", "description": "Optional idempotency key scoped to the active tab." }
                },
                "required": ["reply_to_id", "body"],
                "additionalProperties": false
            }
        },
        {
            "name": "rusterm_mail_withdraw",
            "description": "Withdraw an unread letter previously sent by the active tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message_id": { "type": "string", "description": "Identifier of the unread letter to withdraw." }
                },
                "required": ["message_id"],
                "additionalProperties": false
            }
        }
    ])
}

fn check_allowed_keys(args: &Map<String, Value>, allowed: &[&str]) -> Result<(), MailboxError> {
    for key in args.keys() {
        if matches!(
            key.as_str(),
            "_caller" | "caller" | "from" | "from_tab_id" | "profile_id" | "channel"
        ) {
            return Err(invalid(format!(
                "caller field '{key}' is not allowed; identity comes from the active tab"
            )));
        }
        if !allowed.contains(&key.as_str()) {
            return Err(invalid(format!("unknown argument '{key}'")));
        }
    }
    Ok(())
}

fn req_str(args: &Map<String, Value>, key: &str) -> Result<String, MailboxError> {
    let val = args
        .get(key)
        .ok_or_else(|| invalid(format!("missing required argument '{key}'")))?;
    let s = val
        .as_str()
        .ok_or_else(|| invalid(format!("argument '{key}' must be a string")))?;
    validate_non_empty_field(key, s)?;
    Ok(s.to_owned())
}

fn req_body(args: &Map<String, Value>, max_body_bytes: usize) -> Result<String, MailboxError> {
    let val = args
        .get("body")
        .ok_or_else(|| invalid("missing required argument 'body'"))?;
    let s = val
        .as_str()
        .ok_or_else(|| invalid("argument 'body' must be a string"))?;
    if s.is_empty() {
        return Err(invalid("argument 'body' must not be empty"));
    }
    if s.len() > max_body_bytes {
        return Err(MailboxError::QuotaExceeded {
            limit: "max_body_bytes".into(),
            message: format!("body exceeds configured limit of {max_body_bytes} bytes"),
        });
    }
    Ok(s.to_owned())
}

fn opt_str(args: &Map<String, Value>, key: &str) -> Result<Option<String>, MailboxError> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let s = val
        .as_str()
        .ok_or_else(|| invalid(format!("argument '{key}' must be a string")))?;
    validate_non_empty_field(key, s)?;
    Ok(Some(s.to_owned()))
}

fn opt_bool(args: &Map<String, Value>, key: &str) -> Result<bool, MailboxError> {
    let Some(val) = args.get(key) else {
        return Ok(false);
    };
    val.as_bool()
        .ok_or_else(|| invalid(format!("argument '{key}' must be a boolean")))
}

fn opt_limit(
    args: &Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<usize>, MailboxError> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let n = val.as_u64().ok_or_else(|| {
        invalid(format!(
            "argument '{key}' must be an integer between 1 and {max}"
        ))
    })?;
    if n == 0 || n > max as u64 {
        return Err(invalid(format!(
            "argument '{key}' must be between 1 and {max}, got {n}"
        )));
    }
    Ok(Some(n as usize))
}

fn tool_op(tool_name: &str) -> MailOp {
    match tool_name {
        "rusterm_mail_send" => MailOp::Send,
        "rusterm_mail_list" => MailOp::List,
        "rusterm_mail_read" => MailOp::Read,
        "rusterm_mail_show" => MailOp::Show,
        "rusterm_mail_status" => MailOp::Status,
        "rusterm_mail_reply" => MailOp::Reply,
        "rusterm_mail_withdraw" => MailOp::Withdraw,
        _ => MailOp::Send,
    }
}

pub fn parse_mail_mcp_call(
    tool_name: &str,
    arguments: &Map<String, Value>,
    max_body_bytes: usize,
) -> Result<MailCommand, MailboxError> {
    match tool_name {
        "rusterm_mail_send" => {
            check_allowed_keys(arguments, &["to", "body", "wants_answer", "key"])?;
            let to = req_str(arguments, "to")?;
            let body_utf8 = req_body(arguments, max_body_bytes)?;
            let wants_answer = opt_bool(arguments, "wants_answer")?;
            let key = opt_str(arguments, "key")?;
            Ok(MailCommand::Send {
                to,
                body_utf8,
                wants_answer,
                key,
            })
        }
        "rusterm_mail_list" => {
            check_allowed_keys(arguments, &["sent", "limit"])?;
            let sent = opt_bool(arguments, "sent")?;
            let limit = opt_limit(arguments, "limit", 1000)?;
            Ok(MailCommand::List { sent, limit })
        }
        "rusterm_mail_read" => {
            check_allowed_keys(arguments, &["limit", "key"])?;
            let limit = opt_limit(arguments, "limit", 100)?;
            let key = opt_str(arguments, "key")?;
            Ok(MailCommand::Read { limit, key })
        }
        "rusterm_mail_show" => {
            check_allowed_keys(arguments, &["message_id"])?;
            let message_id = req_str(arguments, "message_id")?;
            Ok(MailCommand::Show { message_id })
        }
        "rusterm_mail_status" => {
            check_allowed_keys(arguments, &["message_id"])?;
            let message_id = req_str(arguments, "message_id")?;
            Ok(MailCommand::Status { message_id })
        }
        "rusterm_mail_reply" => {
            check_allowed_keys(arguments, &["reply_to_id", "body", "wants_answer", "key"])?;
            let reply_to_id = req_str(arguments, "reply_to_id")?;
            let body_utf8 = req_body(arguments, max_body_bytes)?;
            let wants_answer = opt_bool(arguments, "wants_answer")?;
            let key = opt_str(arguments, "key")?;
            Ok(MailCommand::Reply {
                reply_to_id,
                body_utf8,
                wants_answer,
                key,
            })
        }
        "rusterm_mail_withdraw" => {
            check_allowed_keys(arguments, &["message_id"])?;
            let message_id = req_str(arguments, "message_id")?;
            Ok(MailCommand::Withdraw { message_id })
        }
        other => Err(invalid(format!("unknown mail MCP tool '{other}'"))),
    }
}

pub fn run_mail_mcp_call(
    store: &MailboxStore,
    authority: &dyn CallerAuthority,
    tool_name: &str,
    arguments: &Map<String, Value>,
    cancel: Option<&CancelFlag>,
) -> MailMcpCallResult {
    let max_body = store.config().limits.max_body_bytes;
    let command = match parse_mail_mcp_call(tool_name, arguments, max_body) {
        Ok(cmd) => cmd,
        Err(err) => {
            let outcome = outcome_of_error(&err);
            return MailMcpCallResult {
                content_json: error_json(&err),
                is_error: true,
                outcome,
                audit: audit_for_err(tool_op(tool_name), &err),
            };
        }
    };
    let (result, audit) = execute_mail_command(store, authority, &command, cancel);
    match result {
        Ok(output) => {
            let content_json = serde_json::to_value(&output).unwrap_or(Value::Null);
            MailMcpCallResult {
                content_json,
                is_error: false,
                outcome: MailOutcome::Done,
                audit,
            }
        }
        Err(err) => {
            let outcome = outcome_of_error(&err);
            MailMcpCallResult {
                content_json: error_json(&err),
                is_error: true,
                outcome,
                audit,
            }
        }
    }
}
