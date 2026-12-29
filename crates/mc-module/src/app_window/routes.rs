//! Admission for the app owner's personal routes, separate from app and
//! managed command admission. Nothing advertises these routes yet.

use super::{
    refusal_outcome, wire, CallMode, Handler, HandlerOutcome, RouteBindRequest, RouteHandle,
    SessionRef,
};
use cortexkit_role_compaction::wire::Refusal;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Mutex};
use subc_protocol::Principal;

const STATUS: &str = "chat.status";
const KNOWN: &str = "chat.known";
use crate::module::chat_erase::{KnownRequest, Request as EraseRequest, METHOD as ERASE};

#[derive(Clone)]
struct PersonalRoute {
    harness: String,
    chat: Option<SessionRef>,
    project: Option<String>,
}

fn personal_owner(_request: &RouteBindRequest) -> Option<PersonalRoute> {
    // The current protocol cannot attest a personal scope. In particular a
    // harness's principal alone says nothing about whose chat it is serving.
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_window_admits_no_unmarked_unknown_or_managed_route() {
        let routes = Routes::default();
        for principal in [
            None,
            Some(Principal::Direct),
            Some(Principal::Reserved {
                module_id: "prefrontal".into(),
            }),
            Some(Principal::Reserved {
                module_id: "thalamus-harness".into(),
            }),
        ] {
            let mut request = RouteBindRequest::new(
                subc_client_rs::RouteHandle::detached(1, 1),
                subc_protocol::RouteTarget::ManagementSurface {
                    module_id: crate::MODULE_ID.into(),
                },
                subc_protocol::BindIdentity::new("opencode2", "chat"),
            )
            .with_call_mode(CallMode::Classic);
            request.principal = principal;
            assert!(!routes.bind(&request));
            assert!(routes.0.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn app_window_commands_cannot_name_another_subject() {
        let key = SessionRef::new("thalamus-harness", "opencode2", "bound-chat");
        let params = json!({"id":"flush", "args":{}, "caller":{"app":"desktop", "admission":"operator_app"}});
        let admitted =
            window_command("commands.preview", params.clone(), key.clone(), None).unwrap();
        assert_eq!(admitted.key(), Some(key.clone()));
        let mut other = params.clone();
        other["subject"] = json!({"kind":"session","session":{"runner":"broca","harness":"pi","session":"elsewhere"}});
        assert!(window_command("commands.preview", other, key.clone(), None).is_err());
        let mut delete = params;
        delete["id"] = json!("project_memory_delete");
        assert!(window_command("commands.preview", delete, key, Some("project".into())).is_err());
    }

    #[tokio::test]
    async fn app_window_inventory_route_refuses_the_other_harness() {
        let dir = tempfile::tempdir().unwrap();
        let handler = Handler::new(crate::module::Module::new(
            super::super::SubcRunnerClient::new(
                dir.path().join("unused.sock"),
                std::sync::Arc::new(crate::child_scopes::ChildScopes::new("test")),
            ),
            crate::pass::Settings::default(),
            Some(
                crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db"))
                    .unwrap(),
            ),
            Some(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap()),
        ));
        let handle = RouteHandle::detached(1, 1);
        // Simulate an inventory route whose personal owner the daemon verified.
        handler.app_window_bound.0.lock().unwrap().insert(
            handle.channel,
            (
                handle,
                PersonalRoute {
                    harness: "opencode2".into(),
                    chat: None,
                    project: None,
                },
            ),
        );
        for (method, own, other) in [
            (
                KNOWN,
                json!({"harness":"opencode2"}),
                json!({"harness":"pi"}),
            ),
            (
                ERASE,
                json!({"harness":"opencode2","session":"gone"}),
                json!({"harness":"pi","session":"gone"}),
            ),
        ] {
            let body =
                |params| serde_json::to_vec(&json!({"method":method,"params":params})).unwrap();
            assert!(
                matches!(
                    handler.app_window_request(handle.channel, &body(own)).await,
                    Some(HandlerOutcome::Response(_))
                ),
                "{method} must accept its own harness"
            );
            let answer = handler
                .app_window_request(handle.channel, &body(other))
                .await;
            assert!(
                matches!(answer, Some(HandlerOutcome::Error { ref code, .. }) if code == "caller_forbidden"),
                "{method} must refuse the other harness"
            );
        }
    }
}

#[derive(Default)]
pub(super) struct Routes(Mutex<HashMap<u16, (RouteHandle, PersonalRoute)>>);

impl Routes {
    pub(super) fn bind(&self, request: &RouteBindRequest) -> bool {
        let mut routes = self.0.lock().expect("app window routes");
        routes.remove(&request.handle.channel);
        if request.call_mode != CallMode::Classic
            || !matches!(&request.principal, Some(Principal::Reserved { module_id }) if module_id == "thalamus-harness")
        {
            return false;
        }
        let Some(owner) = personal_owner(request) else {
            return false;
        };
        routes.insert(request.handle.channel, (request.handle, owner));
        true
    }

    pub(super) fn gone(&self, handle: &RouteHandle) {
        let mut routes = self.0.lock().expect("app window routes");
        if routes
            .get(&handle.channel)
            .is_some_and(|(bound, _)| bound == handle)
        {
            routes.remove(&handle.channel);
        }
    }

    pub(super) fn clear(&self) {
        self.0.lock().expect("app window routes").clear();
    }
}

fn forbidden() -> Refusal {
    Refusal::new(
        "caller_forbidden",
        "Only the owner of a personal chat may use this route.",
        None,
    )
}

impl Handler {
    pub(super) async fn app_window_request(
        &self,
        channel: u16,
        body: &[u8],
    ) -> Option<HandlerOutcome> {
        let method = crate::user_commands::method(body);
        let method = method.as_deref();
        let route = self
            .app_window_bound
            .0
            .lock()
            .expect("app window routes")
            .get(&channel)
            .map(|(_, owner)| owner.clone());
        let answer = match (method, route) {
            (Some(STATUS | KNOWN), None) => Err(forbidden()),
            (_, None) => return None,
            (Some(method), Some(route)) => self.window_answer(method, route, body).await,
            (None, Some(_)) => Err(crate::app_read::invalid("request")),
        };
        Some(answer.map_or_else(refusal_outcome, |result| {
            HandlerOutcome::Response(crate::app_read::result_bytes(result))
        }))
    }

    async fn window_answer(
        &self,
        method: &str,
        route: PersonalRoute,
        body: &[u8],
    ) -> Result<Value, Refusal> {
        let (_, params) = wire::decode(body).map_err(|_| crate::app_read::invalid("request"))?;
        match (method, route.chat) {
            (STATUS, Some(key)) => {
                crate::app_read::object(&params, &[])?;
                self.module.app_read().chat_status(key).await
            }
            (KNOWN, None) => {
                let request: KnownRequest =
                    wire::params(params).map_err(|_| crate::app_read::invalid("params"))?;
                if !request.for_harness(&route.harness) {
                    return Err(forbidden());
                }
                self.module.known_chats(request).await
            }
            (ERASE, None) => {
                let request: EraseRequest =
                    wire::params(params).map_err(|_| crate::app_read::invalid("params"))?;
                if !request.for_harness(&route.harness) {
                    return Err(forbidden());
                }
                self.module.erase_personal_chat(request).await
            }
            ("commands.preview" | "commands.run", Some(key)) => {
                let request = window_command(method, params, key, route.project)?;
                self.module
                    .command_on_bound_subject(
                        request,
                        crate::user_commands::delete_approval::Check::NoRoute,
                        std::future::ready(None),
                    )
                    .await
                    .map_err(|error| {
                        Refusal::new(
                            &error.code,
                            "Magic Context could not run the chat command.",
                            None,
                        )
                    })
            }
            _ => Err(forbidden()),
        }
    }
}

fn window_command(
    method: &str,
    mut params: Value,
    key: SessionRef,
    project: Option<String>,
) -> Result<crate::user_commands::Request, Refusal> {
    let subject = match params["id"].as_str() {
        Some("flush" | "wrapup") => json!({"kind":"session", "session":key}),
        Some("dreamer_run_now" | "dreamer_run_all") => {
            let project = project.ok_or_else(forbidden)?;
            json!({"kind":"project", "project_id":project})
        }
        _ => return Err(forbidden()),
    };
    let fields = params
        .as_object_mut()
        .ok_or_else(|| crate::app_read::invalid("params"))?;
    if fields.insert("subject".into(), subject).is_some() {
        return Err(crate::app_read::invalid("subject"));
    }
    let body = serde_json::to_vec(&json!({"method":method, "params":params}))
        .map_err(|_| crate::app_read::invalid("params"))?;
    crate::user_commands::decode(&body)
        .map_err(|error| Refusal::new(&error.code, "Invalid chat command parameters.", None))?
        .ok_or_else(forbidden)
}
