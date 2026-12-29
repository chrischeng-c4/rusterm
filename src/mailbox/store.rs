//! Minimal compilable `MailboxStore` interface skeleton for `#502` RED tests.
//!
//! No storage logic is implemented yet; operations return `MailboxError::Unimplemented`.

use std::sync::Arc;

use crate::local_store::{CancelFlag, Clock, EngineCapabilities};

use super::foundation::FaultHook;
use super::types::{
    AddressInfo, CallerIdentity, LetterSummary, LetterView, MailboxConfig, MailboxError,
    ReadBatchResult, ReplyResult, RouteInfo, SendResult, StatusResult, WithdrawResult,
};

#[derive(Clone)]
pub struct MailboxStore {
    _private: (),
}

impl MailboxStore {
    pub fn init_new(_config: MailboxConfig, _clock: Arc<dyn Clock>) -> Result<Self, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::init_new is not implemented yet",
        ))
    }

    pub fn open_existing(
        _config: MailboxConfig,
        _clock: Arc<dyn Clock>,
    ) -> Result<Self, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::open_existing is not implemented yet",
        ))
    }

    pub fn with_fault_hook(&self, _hook: FaultHook) -> Self {
        Self { _private: () }
    }

    pub fn with_request_cancel(&self, _cancel: CancelFlag) -> ScopedMailboxStore<'_> {
        ScopedMailboxStore { store: self }
    }

    pub fn probe_capabilities(&self) -> Result<EngineCapabilities, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::probe_capabilities is not implemented yet",
        ))
    }

    pub fn register_route(
        &self,
        _profile_id: &str,
        _tab_id: &str,
        _workspace: &str,
        _name: &str,
        _numeric_session_id: Option<i64>,
    ) -> Result<RouteInfo, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::register_route is not implemented yet",
        ))
    }

    pub fn rename_route(
        &self,
        _profile_id: &str,
        _tab_id: &str,
        _workspace: &str,
        _new_name: &str,
    ) -> Result<RouteInfo, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::rename_route is not implemented yet",
        ))
    }

    pub fn close_route(&self, _profile_id: &str, _tab_id: &str) -> Result<RouteInfo, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::close_route is not implemented yet",
        ))
    }

    pub fn send(
        &self,
        _caller: &CallerIdentity,
        _to: &str,
        _body_utf8: &str,
        _wants_answer: bool,
        _key: Option<&str>,
    ) -> Result<SendResult, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::send is not implemented yet",
        ))
    }

    pub fn reply(
        &self,
        _caller: &CallerIdentity,
        _reply_to_id: &str,
        _body_utf8: &str,
        _wants_answer: bool,
        _key: Option<&str>,
    ) -> Result<ReplyResult, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::reply is not implemented yet",
        ))
    }

    pub fn status(
        &self,
        _caller: &CallerIdentity,
        _message_id: &str,
    ) -> Result<StatusResult, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::status is not implemented yet",
        ))
    }

    pub fn withdraw(
        &self,
        _caller: &CallerIdentity,
        _message_id: &str,
    ) -> Result<WithdrawResult, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::withdraw is not implemented yet",
        ))
    }

    pub fn list(
        &self,
        _caller: &CallerIdentity,
        _sent: bool,
        _limit: Option<usize>,
    ) -> Result<Vec<LetterSummary>, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::list is not implemented yet",
        ))
    }

    pub fn read(
        &self,
        _caller: &CallerIdentity,
        _limit: Option<usize>,
        _key: Option<&str>,
    ) -> Result<ReadBatchResult, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::read is not implemented yet",
        ))
    }

    pub fn reopen(
        &self,
        _caller: &CallerIdentity,
        _message_id: &str,
    ) -> Result<LetterView, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::reopen is not implemented yet",
        ))
    }

    pub fn addresses(&self, _caller: &CallerIdentity) -> Result<Vec<AddressInfo>, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::addresses is not implemented yet",
        ))
    }

    pub fn raw_table_count(&self, _table: &str) -> Result<i64, MailboxError> {
        Err(MailboxError::unimplemented(
            "MailboxStore::raw_table_count is not implemented yet",
        ))
    }
}

pub struct ScopedMailboxStore<'a> {
    store: &'a MailboxStore,
}

impl ScopedMailboxStore<'_> {
    pub fn send(
        &self,
        caller: &CallerIdentity,
        to: &str,
        body_utf8: &str,
        wants_answer: bool,
        key: Option<&str>,
    ) -> Result<SendResult, MailboxError> {
        self.store.send(caller, to, body_utf8, wants_answer, key)
    }

    pub fn reply(
        &self,
        caller: &CallerIdentity,
        reply_to_id: &str,
        body_utf8: &str,
        wants_answer: bool,
        key: Option<&str>,
    ) -> Result<ReplyResult, MailboxError> {
        self.store
            .reply(caller, reply_to_id, body_utf8, wants_answer, key)
    }

    pub fn status(
        &self,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<StatusResult, MailboxError> {
        self.store.status(caller, message_id)
    }

    pub fn withdraw(
        &self,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<WithdrawResult, MailboxError> {
        self.store.withdraw(caller, message_id)
    }

    pub fn list(
        &self,
        caller: &CallerIdentity,
        sent: bool,
        limit: Option<usize>,
    ) -> Result<Vec<LetterSummary>, MailboxError> {
        self.store.list(caller, sent, limit)
    }

    pub fn read(
        &self,
        caller: &CallerIdentity,
        limit: Option<usize>,
        key: Option<&str>,
    ) -> Result<ReadBatchResult, MailboxError> {
        self.store.read(caller, limit, key)
    }

    pub fn reopen(
        &self,
        caller: &CallerIdentity,
        message_id: &str,
    ) -> Result<LetterView, MailboxError> {
        self.store.reopen(caller, message_id)
    }

    pub fn addresses(&self, caller: &CallerIdentity) -> Result<Vec<AddressInfo>, MailboxError> {
        self.store.addresses(caller)
    }
}
