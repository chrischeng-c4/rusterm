//! Protocol-neutral service facade over `MailboxStore`.

use crate::local_store::CancelFlag;

use super::store::MailboxStore;
use super::types::{MailboxError, MailboxRequest, MailboxResponse};

/// Entry point shared by CLI, MCP, and headless tests.
pub struct MailboxService {
    store: MailboxStore,
}

impl MailboxService {
    pub fn new(store: MailboxStore) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &MailboxStore {
        &self.store
    }

    pub fn handle(&self, req: MailboxRequest) -> MailboxResponse {
        self.handle_with_cancel(req, None)
    }

    pub fn handle_with_cancel(
        &self,
        req: MailboxRequest,
        cancel: Option<&CancelFlag>,
    ) -> MailboxResponse {
        let scoped = cancel.map(|c| self.store.with_request_cancel(c.clone()));
        match req {
            MailboxRequest::Send {
                caller,
                to,
                body_utf8,
                wants_answer,
                key,
            } => {
                let res = match &scoped {
                    Some(s) => s.send(&caller, &to, &body_utf8, wants_answer, key.as_deref()),
                    None => self
                        .store
                        .send(&caller, &to, &body_utf8, wants_answer, key.as_deref()),
                };
                match res {
                    Ok(res) => MailboxResponse::Send(res),
                    Err(err) => MailboxResponse::Error(err),
                }
            }
            MailboxRequest::Reply {
                caller,
                reply_to_id,
                body_utf8,
                wants_answer,
                key,
            } => {
                let res = match &scoped {
                    Some(s) => s.reply(
                        &caller,
                        &reply_to_id,
                        &body_utf8,
                        wants_answer,
                        key.as_deref(),
                    ),
                    None => self.store.reply(
                        &caller,
                        &reply_to_id,
                        &body_utf8,
                        wants_answer,
                        key.as_deref(),
                    ),
                };
                match res {
                    Ok(res) => MailboxResponse::Reply(res),
                    Err(err) => MailboxResponse::Error(err),
                }
            }
            MailboxRequest::Status { caller, message_id } => {
                let res = match &scoped {
                    Some(s) => s.status(&caller, &message_id),
                    None => self.store.status(&caller, &message_id),
                };
                match res {
                    Ok(res) => MailboxResponse::Status(res),
                    Err(err) => MailboxResponse::Error(err),
                }
            }
            MailboxRequest::Withdraw { caller, message_id } => {
                let res = match &scoped {
                    Some(s) => s.withdraw(&caller, &message_id),
                    None => self.store.withdraw(&caller, &message_id),
                };
                match res {
                    Ok(res) => MailboxResponse::Withdraw(res),
                    Err(err) => MailboxResponse::Error(err),
                }
            }
            MailboxRequest::List {
                caller,
                sent,
                limit,
            } => {
                let res = match &scoped {
                    Some(s) => s.list(&caller, sent, limit),
                    None => self.store.list(&caller, sent, limit),
                };
                match res {
                    Ok(letters) => MailboxResponse::List { letters },
                    Err(err) => MailboxResponse::Error(err),
                }
            }
            MailboxRequest::Read { caller, limit, key } => {
                let res = match &scoped {
                    Some(s) => s.read(&caller, limit, key.as_deref()),
                    None => self.store.read(&caller, limit, key.as_deref()),
                };
                match res {
                    Ok(res) => MailboxResponse::Read(res),
                    Err(err) => MailboxResponse::Error(err),
                }
            }
            MailboxRequest::Reopen { caller, message_id } => {
                let res = match &scoped {
                    Some(s) => s.reopen(&caller, &message_id),
                    None => self.store.reopen(&caller, &message_id),
                };
                match res {
                    Ok(view) => MailboxResponse::Reopen(view),
                    Err(err) => MailboxResponse::Error(err),
                }
            }
            MailboxRequest::Addresses { caller } => {
                let res = match &scoped {
                    Some(s) => s.addresses(&caller),
                    None => self.store.addresses(&caller),
                };
                match res {
                    Ok(addresses) => MailboxResponse::Addresses { addresses },
                    Err(err) => MailboxResponse::Error(err),
                }
            }
        }
    }

    pub fn handle_json(&self, input: &str) -> String {
        let resp = match serde_json::from_str::<MailboxRequest>(input) {
            Ok(req) => self.handle(req),
            Err(err) => MailboxResponse::Error(MailboxError::InvalidInput {
                message: format!(
                    "invalid mailbox request json at line {} column {}",
                    err.line(),
                    err.column()
                ),
            }),
        };
        serde_json::to_string(&resp)
            .unwrap_or_else(|_| "{\"kind\":\"error\",\"code\":\"internal\"}".to_owned())
    }
}
