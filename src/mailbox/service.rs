//! Minimal compilable `MailboxService` facade for `#502` RED tests.

use crate::local_store::CancelFlag;

use super::store::MailboxStore;
use super::types::{MailboxError, MailboxRequest, MailboxResponse};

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
        _req: MailboxRequest,
        _cancel: Option<&CancelFlag>,
    ) -> MailboxResponse {
        MailboxResponse::Error(MailboxError::unimplemented(
            "MailboxService::handle_with_cancel is not implemented yet",
        ))
    }
}
