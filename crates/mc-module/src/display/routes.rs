use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

use subc_client_rs::RouteHandle;

#[derive(Clone, Default)]
pub(crate) struct RouteLease(Arc<AtomicBool>);

impl RouteLease {
    pub(crate) fn is_live(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

struct Binding {
    handle: RouteHandle,
    lease: RouteLease,
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.lease.0.store(false, Ordering::Release);
    }
}

#[derive(Default)]
pub(super) struct Routes(Mutex<HashMap<u16, Binding>>);

impl Routes {
    pub(super) fn rebind(&self, handle: RouteHandle, eligible: bool) {
        let mut routes = self.0.lock().expect("display routes");
        // Even a replacement with no display privileges revokes the old one.
        routes.remove(&handle.channel);
        if eligible {
            routes.insert(
                handle.channel,
                Binding {
                    handle,
                    lease: RouteLease::default(),
                },
            );
        }
    }

    pub(super) fn bound(&self, handle: RouteHandle) {
        if let Some(binding) = self.0.lock().expect("display routes").get(&handle.channel) {
            if binding.handle == handle {
                binding.lease.0.store(true, Ordering::Release);
            }
        }
    }

    pub(super) fn gone(&self, handle: RouteHandle) {
        let mut routes = self.0.lock().expect("display routes");
        if routes
            .get(&handle.channel)
            .is_some_and(|binding| binding.handle == handle)
        {
            routes.remove(&handle.channel);
        }
    }

    pub(super) fn invalidate(&self) {
        self.0.lock().expect("display routes").clear();
    }

    pub(super) fn lease(&self, handle: RouteHandle) -> Option<RouteLease> {
        let routes = self.0.try_lock().ok()?;
        let binding = routes.get(&handle.channel)?;
        (binding.handle == handle && binding.lease.is_live()).then(|| binding.lease.clone())
    }
}
