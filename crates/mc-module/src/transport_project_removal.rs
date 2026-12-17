//! Project-removal reads on the operator app route.

use super::*;

impl Handler {
    pub(super) async fn project_removal_read(
        &self,
        method: &str,
        params: &Value,
    ) -> Result<Value, Refusal> {
        use crate::app_read::project_removal::{computer_unavailable, Request};
        let request = Request::parse(method, params)?;
        #[cfg(test)]
        if let Some(inputs) = &self.removal_inputs {
            let receipt = match &request {
                Request::Status(id) => inputs.receipts.lock().unwrap().get(id).cloned(),
                Request::Review(_) => None,
            };
            return self
                .module
                .project_removal_read(
                    request,
                    inputs.computer.clone(),
                    receipt,
                    inputs.now.load(std::sync::atomic::Ordering::Relaxed),
                )
                .await;
        }
        let computer = self
            .bus
            .as_ref()
            .ok_or_else(computer_unavailable)?
            .box_id()
            .await
            .map_err(|_| computer_unavailable())?;
        let receipt = match &request {
            Request::Status(id) => {
                crate::app_read::project_removal::receipt::read_one(self.module.runner_client(), id)
                    .await
                    .map_err(|why| crate::app_read::error("receipt_unavailable", why))?
                    .map(|receipt| {
                        use crate::app_read::project_removal::{ReceiptEntry, Selection};
                        receipt
                            .owners
                            .into_iter()
                            .map(|owner| ReceiptEntry {
                                component: owner.module,
                                computer: owner.computer,
                                review_digest: owner.review_digest,
                                shared_with: owner.shared_with.unwrap_or_default(),
                                groups: owner
                                    .selected
                                    .into_iter()
                                    .map(|group| Selection {
                                        group,
                                        scope: owner.scope,
                                    })
                                    .collect(),
                            })
                            .collect()
                    })
            }
            Request::Review(_) => None,
        };
        self.module
            .project_removal_read(request, computer, receipt, crate::memory_writes::now_ms())
            .await
    }
}
