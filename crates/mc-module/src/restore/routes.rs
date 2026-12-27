use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use cortexkit_restore::run::METHOD_RESTORE_HERE;
use cortexkit_role_compaction::wire::Refusal;
use subc_client_rs::{CallMode, RouteBindRequest, RouteHandle};
use subc_protocol::Principal;

/// Local restore calls can count rows but do not get the app's read privileges.
#[derive(Default)]
pub(crate) struct HereRoutes(Mutex<HashMap<u16, RouteHandle>>);

impl HereRoutes {
    /// The caller has already checked that this is our management surface.
    pub(crate) fn bind(&self, request: &RouteBindRequest) -> bool {
        if !matches!(request.principal, Some(Principal::Direct))
            || request.scope.is_some()
            || request.call_mode != CallMode::Classic
        {
            return false;
        }
        self.0
            .lock()
            .expect("restore inventory routes")
            .insert(request.handle.channel, request.handle);
        true
    }

    pub(crate) async fn answer(
        &self,
        channel: u16,
        body: &[u8],
        paths: impl FnOnce() -> Option<(PathBuf, PathBuf)>,
    ) -> Option<Result<Vec<u8>, Refusal>> {
        let bound = self
            .0
            .lock()
            .expect("restore inventory routes")
            .contains_key(&channel);
        if bound && crate::user_commands::method(body).as_deref() == Some(METHOD_RESTORE_HERE) {
            Some(super::here::query(paths(), body).await)
        } else {
            None
        }
    }

    pub(crate) fn rebind(&self, channel: u16) {
        self.0
            .lock()
            .expect("restore inventory routes")
            .remove(&channel);
    }

    pub(crate) fn gone(&self, handle: &RouteHandle) {
        self.0
            .lock()
            .expect("restore inventory routes")
            .retain(|_, bound| bound != handle);
    }

    pub(crate) fn clear(&self) {
        self.0.lock().expect("restore inventory routes").clear();
    }
}
