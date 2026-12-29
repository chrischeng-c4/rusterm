//! Core task assignment, report submission, and console review service (#503).

use super::model::{
    AssignRequest, CallerContext, DecisionRecord, DeliveryRecord, ReceiptError, ReviewRequest,
    SubmitReportRequest, TaskRecord,
};
use super::store::ReceiptStore;

pub struct TaskReceiptService<S> {
    store: S,
}

impl<S: ReceiptStore> TaskReceiptService<S> {
    pub fn new(store: S) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn assign_task(
        &self,
        _caller: &CallerContext,
        _req: AssignRequest,
    ) -> Result<TaskRecord, ReceiptError> {
        unimplemented!("batch 1 TDD stub: TaskReceiptService::assign_task")
    }

    pub fn submit_report(
        &self,
        _caller: &CallerContext,
        _req: SubmitReportRequest,
    ) -> Result<DeliveryRecord, ReceiptError> {
        unimplemented!("batch 1 TDD stub: TaskReceiptService::submit_report")
    }

    pub fn review_delivery(
        &self,
        _caller: &CallerContext,
        _req: ReviewRequest,
    ) -> Result<DecisionRecord, ReceiptError> {
        unimplemented!("batch 1 TDD stub: TaskReceiptService::review_delivery")
    }

    pub fn get_task(&self, _profile_id: &str, _task_id: &str) -> Result<TaskRecord, ReceiptError> {
        unimplemented!("batch 1 TDD stub: TaskReceiptService::get_task")
    }

    pub fn list_tasks_for_workspace(
        &self,
        _profile_id: &str,
        _workspace_key: &str,
    ) -> Result<Vec<TaskRecord>, ReceiptError> {
        unimplemented!("batch 1 TDD stub: TaskReceiptService::list_tasks_for_workspace")
    }
}
