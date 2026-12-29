use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use cortexkit_restore::run::METHOD_RESTORE_HERE;
use cortexkit_role_compaction::wire::Refusal;
use subc_client_rs::{CallMode, RouteBindRequest, RouteHandle};
use subc_protocol::Principal;

/// Local restore calls can count rows but do not get the app's read privileges.
#[derive(Default)]
pub(crate) struct HereRoutes(Mutex<HashMap<u16, Bound>>);

/// Local programs are admitted by the daemon's direct principal, not by a
/// harness name asserted by the caller.
pub(crate) fn local_installer_route(request: &RouteBindRequest) -> bool {
    matches!(request.principal, Some(Principal::Direct))
        && request.scope.is_none()
        && request.call_mode == CallMode::Classic
}

struct Bound {
    handle: RouteHandle,
    /// Why the route gets nothing but the count, when no other admission let
    /// it in. A bind does not say which method follows, so an app that would
    /// have been refused at the bind hears the reason with its first request.
    otherwise: Option<Refusal>,
}

impl HereRoutes {
    /// The caller has already checked that this is our management surface.
    pub(crate) fn bind(&self, request: &RouteBindRequest) -> bool {
        if !local_installer_route(request) {
            return false;
        }
        self.0.lock().expect("restore inventory routes").insert(
            request.handle.channel,
            Bound {
                handle: request.handle,
                otherwise: None,
            },
        );
        true
    }

    /// Answer the route's other requests with `refusal`.
    pub(crate) fn refuse_others(&self, channel: u16, refusal: Refusal) {
        if let Some(bound) = self
            .0
            .lock()
            .expect("restore inventory routes")
            .get_mut(&channel)
        {
            bound.otherwise = Some(refusal);
        }
    }

    pub(crate) async fn answer(
        &self,
        channel: u16,
        body: &[u8],
        paths: impl FnOnce() -> Option<(PathBuf, PathBuf)>,
    ) -> Option<Result<Vec<u8>, Refusal>> {
        let otherwise = self
            .0
            .lock()
            .expect("restore inventory routes")
            .get(&channel)?
            .otherwise
            .clone();
        if crate::user_commands::method(body).as_deref() == Some(METHOD_RESTORE_HERE) {
            Some(super::here::query(paths(), body).await)
        } else {
            otherwise.map(Err)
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
            .retain(|_, bound| bound.handle != *handle);
    }

    pub(crate) fn clear(&self) {
        self.0.lock().expect("restore inventory routes").clear();
    }
}
