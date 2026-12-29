//! The installer has its own local service and gets no app or chat privileges.

use subc_protocol::manifest::ProviderRole;

use super::*;
use crate::app_move::{Engine, OPS, SERVICE_ID};

pub(super) fn provider() -> ProviderRole {
    ProviderRole::InternalService {
        service_id: SERVICE_ID.into(),
        transport: subc_protocol::manifest::InternalTransport::Bulk,
        agent_facing: false,
        operations: OPS.into_iter().map(str::to_owned).collect(),
    }
}

pub(super) struct Routes {
    engine: Option<Arc<Engine>>,
    bound: Mutex<HashMap<u16, RouteHandle>>,
}

impl Routes {
    pub fn new(module: Module<SubcRunnerClient>) -> Self {
        Self {
            engine: Engine::for_module(module),
            bound: Mutex::default(),
        }
    }

    fn is_bound(&self, channel: u16) -> bool {
        self.bound
            .lock()
            .expect("app move routes")
            .contains_key(&channel)
    }

    pub async fn answer(&self, channel: u16, body: &[u8]) -> Option<HandlerOutcome> {
        if !self.is_bound(channel) {
            return None;
        }
        let answer = match &self.engine {
            Some(engine) => engine.handle(body).await,
            None => Err(Refusal::new(
                "store_unavailable",
                "Magic Context storage is not available.",
                None,
            )),
        };
        Some(answer.map_or_else(refusal_outcome, HandlerOutcome::Response))
    }

    pub fn bind(&self, request: &RouteBindRequest) -> Option<BindDecision> {
        let mut bound = self.bound.lock().expect("app move routes");
        bound.remove(&request.handle.channel);
        let RouteTarget::InternalService {
            module_id,
            service_id,
        } = &request.target
        else {
            return None;
        };
        if service_id != SERVICE_ID {
            return None;
        }
        if module_id != crate::MODULE_ID || !crate::restore::local_installer_route(request) {
            return Some(BindDecision::reject(
                "caller_forbidden",
                "Only a local installer can move this data.",
            ));
        }
        bound.insert(request.handle.channel, request.handle);
        Some(BindDecision::accept())
    }

    pub fn gone(&self, handle: &RouteHandle) {
        self.bound
            .lock()
            .expect("app move routes")
            .retain(|_, bound| bound != handle);
    }

    pub fn clear(&self) {
        self.bound.lock().expect("app move routes").clear();
    }
}

impl Handler {
    /// Begin recovery only after the daemon has registered this module.
    pub fn app_move_recovery(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let engine = self.app_move.engine.clone();
        async move {
            if let Some(engine) = engine {
                engine.resume().await;
            }
        }
    }
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;
