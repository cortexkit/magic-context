//! Admission for the app owner's personal routes, separate from app and
//! managed command admission. Nothing advertises these routes yet.

use super::{
    refusal_outcome, wire, CallMode, Handler, HandlerOutcome, RouteBindRequest, RouteHandle,
    SessionRef,
};
use crate::route::{ChatScope, PERSONAL_OWNER};
use cortexkit_role_compaction::wire::Refusal;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Mutex};
use subc_protocol::{scope::ScopeKind, Principal, RouteTarget};

const STATUS: &str = "chat.status";
const KNOWN: &str = "chat.known";
use crate::management::Management;
use crate::module::chat_erase::{KnownRequest, Request as EraseRequest, METHOD as ERASE};

#[derive(Clone)]
struct PersonalRoute {
    harness: String,
    chat: Option<SessionRef>,
    project: Option<String>,
    /// The chat's folder: its settings say how the chat is managed.
    folder: Option<String>,
}

fn personal_owner(request: &RouteBindRequest) -> Option<PersonalRoute> {
    let scope = request.scope.as_ref()?;
    if !ChatScope::personal_stamp(scope)
        || !matches!(&scope.owner, Principal::Reserved { module_id } if module_id == PERSONAL_OWNER)
        || request.identity.harness.is_empty()
    {
        return None;
    }
    let harness = request.identity.harness.clone();
    let chat = match scope.kind {
        // The housekeeping scope may list and erase deleted chats for its
        // harness, but its bind identity does not grant access to chat status.
        ScopeKind::Ephemeral => None,
        ScopeKind::Head | ScopeKind::Worker if !request.identity.session.is_empty() => Some(
            SessionRef::new(PERSONAL_OWNER, &harness, &request.identity.session),
        ),
        _ => return None,
    };
    Some(PersonalRoute {
        chat,
        harness,
        project: scope.project_id.clone(),
        folder: scope.workdir.clone(),
    })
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
        let mut repeated = params.clone();
        repeated["subject"] = json!({"kind":"session","session":key});
        let admitted =
            window_command("commands.preview", repeated.clone(), key.clone(), None).unwrap();
        assert_eq!(admitted.key(), Some(key.clone()));
        repeated["id"] = json!("dreamer_run_now");
        repeated["args"] = json!({"task":"curate"});
        let project = Some("project".to_owned());
        assert!(
            window_command(
                "commands.preview",
                repeated.clone(),
                key.clone(),
                project.clone()
            )
            .is_err(),
            "a nightly task belongs to the project"
        );
        repeated["subject"] = json!({"kind":"project","project_id":"elsewhere"});
        assert!(window_command(
            "commands.preview",
            repeated.clone(),
            key.clone(),
            project.clone()
        )
        .is_err());
        repeated["subject"] = json!({"kind":"project","project_id":"project"});
        window_command("commands.preview", repeated, key.clone(), project).unwrap();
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
                    folder: None,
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

    #[test]
    fn personal_window_requires_both_the_mark_and_its_stamped_owner() {
        let routes = Routes::default();
        let mut bind = RouteBindRequest::new(
            RouteHandle::detached(1, 1),
            RouteTarget::ManagementSurface {
                module_id: crate::MODULE_ID.into(),
            },
            subc_protocol::BindIdentity::new("opencode2", "fixture-chat"),
        )
        .with_call_mode(CallMode::Classic);
        bind.principal = Some(crate::personal::tests::owner());
        let stamp = crate::personal::tests::stamp(ScopeKind::Head, Some(true));
        bind.scope = Some(stamp.clone());
        assert!(routes.bind(&bind));
        assert_eq!(personal_owner(&bind).unwrap().harness, "opencode2");
        assert_eq!(
            personal_owner(&bind).unwrap().chat.unwrap().session,
            "fixture-chat"
        );

        let mut other = stamp;
        other.owner = Principal::Reserved {
            module_id: "broca".into(),
        };
        bind.scope = Some(other);
        assert!(!routes.bind(&bind));
        bind.scope = Some(crate::personal::tests::stamp(ScopeKind::Head, Some(false)));
        assert!(!routes.bind(&bind));
    }

    fn window_fixture(kind: ScopeKind) -> (tempfile::TempDir, Handler, PersonalRoute) {
        let root = tempfile::tempdir().unwrap();
        let handler = Handler::new(crate::module::Module::new(
            super::super::SubcRunnerClient::new(
                root.path().join("unused.sock"),
                std::sync::Arc::new(crate::child_scopes::ChildScopes::new(crate::MODULE_ID)),
            ),
            crate::pass::Settings::default(),
            Some(
                crate::context_db::ContextDb::create_for_tests(&root.path().join("context.db"))
                    .unwrap(),
            ),
            Some(crate::store::Store::open(&root.path().join("sessions.db")).unwrap()),
        ));
        let mut bind = RouteBindRequest::new(
            RouteHandle::detached(1, 1),
            RouteTarget::ManagementSurface {
                module_id: crate::MODULE_ID.into(),
            },
            subc_protocol::BindIdentity::new("opencode2", "own-housekeeping"),
        )
        .with_call_mode(CallMode::Classic);
        bind.principal = Some(crate::personal::tests::owner());
        let mut stamp = crate::personal::tests::stamp(kind, Some(true));
        stamp.project_id = None;
        bind.scope = Some(stamp);
        assert!(handler.app_window_bound.bind(&bind));
        let route = personal_owner(&bind).unwrap();
        (root, handler, route)
    }

    #[tokio::test]
    async fn personal_ephemeral_housekeeping_routes_get_inventory_but_no_chat_ops() {
        let (_root, handler, route) = window_fixture(ScopeKind::Ephemeral);
        assert!(route.chat.is_none());
        let known = br#"{"method":"chat.known","params":{"harness":"opencode2"}}"#;
        assert_eq!(
            handler
                .window_answer(KNOWN, route.clone(), known)
                .await
                .unwrap()["sessions"],
            json!([])
        );
        let erase = br#"{"method":"chat.erase","params":{"harness":"opencode2","session":"own-housekeeping"}}"#;
        assert_eq!(
            handler
                .window_answer(ERASE, route.clone(), erase)
                .await
                .unwrap()["reason"],
            "absent"
        );
        let status = handler
            .window_answer(STATUS, route, br#"{"method":"chat.status","params":{}}"#)
            .await
            .unwrap_err();
        assert_eq!(status.code, "caller_forbidden");
    }

    #[tokio::test]
    async fn personal_chat_routes_cannot_use_housekeeping_even_with_that_session_name() {
        for kind in [ScopeKind::Head, ScopeKind::Worker] {
            let (_root, handler, route) = window_fixture(kind);
            assert_eq!(route.chat.as_ref().unwrap().session, "own-housekeeping");
            for (method, body) in [
                (KNOWN, br#"{"method":"chat.known","params":{"harness":"opencode2"}}"#.as_slice()),
                (ERASE, br#"{"method":"chat.erase","params":{"harness":"opencode2","session":"own-housekeeping"}}"#.as_slice()),
            ] {
                assert_eq!(handler.window_answer(method, route.clone(), body).await.unwrap_err().code, "caller_forbidden");
            }
        }
    }

    /// The app's window must not show a switched-off chat as looked after.
    #[tokio::test]
    async fn a_chats_status_says_who_shortens_it() {
        use crate::config::{test_support::rewrite_config, Config, Loader};
        use crate::personal::tests::{head_setup, route, stamp};
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("user.jsonc");
        let client = super::super::SubcRunnerClient::new(
            root.path().join("unused.sock"),
            std::sync::Arc::new(crate::child_scopes::ChildScopes::new(crate::MODULE_ID)),
        );
        let context =
            crate::context_db::ContextDb::create_for_tests(&root.path().join("context.db"))
                .unwrap();
        let handler = Handler::new(crate::module::Module::new(
            client,
            Config::Files(Loader::with_user_path(user.clone())),
            Some(context),
            Some(crate::store::Store::open(&root.path().join("sessions.db")).unwrap()),
        ));
        let mut bind = RouteBindRequest::new(
            RouteHandle::detached(1, 1),
            RouteTarget::ManagementSurface {
                module_id: crate::MODULE_ID.into(),
            },
            subc_protocol::BindIdentity::new("opencode2", "own-chat"),
        )
        .with_call_mode(CallMode::Classic);
        bind.principal = Some(crate::personal::tests::owner());
        let folder = root.path().to_str().unwrap().to_owned();
        bind.scope = Some(stamp(ScopeKind::Head, Some(true)).with_workdir(Some(folder)));
        let window = personal_owner(&bind).unwrap();
        let status = async || {
            handler
                .window_answer(
                    STATUS,
                    window.clone(),
                    br#"{"method":"chat.status","params":{}}"#,
                )
                .await
                .unwrap()
        };
        let set_up = |host_can_compact| {
            let mut request = head_setup();
            request.host_can_compact = host_can_compact;
            let chat = route(root.path(), "own-chat", true, ScopeKind::Head);
            handler.module.setup(chat, request).unwrap();
        };

        assert_eq!(status().await["manages"], "context");
        std::fs::create_dir(root.path().join(".cortexkit")).unwrap();
        let project = root.path().join(".cortexkit/magic-context.jsonc");
        rewrite_config(&project, r#"{"enabled":false}"#, 1);
        assert_eq!(status().await["manages"], "nothing");
        rewrite_config(&project, "{}", 2);
        assert_eq!(status().await["manages"], "context");
        rewrite_config(&user, r#"{"enabled":false}"#, 1);
        let off = status().await;
        assert_eq!(off["manages"], "nothing");
        for part in [
            "usage",
            "summaries",
            "queue",
            "memories",
            "notes",
            "nightly",
        ] {
            assert!(off[part].is_null(), "{part}: {off}");
        }

        // A changed setting shows at once. The chat follows with its next message, and
        // the person looks at the window before that.
        rewrite_config(&user, "{}", 2);
        set_up(Some(true));
        rewrite_config(&project, r#"{"enabled":false}"#, 3);
        assert_eq!(status().await["manages"], "nothing");
        rewrite_config(&project, "{}", 4);
        assert_eq!(status().await["manages"], "context");
        rewrite_config(&user, r#"{"compaction":{"enabled":false}}"#, 3);
        let head = status().await;
        assert_eq!(head["manages"], "head");
        assert!(head["summaries"].is_null() && head["queue"].is_null());
        assert!(head["memories"].is_object() && head["notes"].is_object());
        set_up(None);
        assert_eq!(status().await["manages"], "context");
    }

    #[test]
    fn personal_window_refuses_commands_that_would_open_an_approval_card() {
        let key = SessionRef::new(PERSONAL_OWNER, "pi", "fixture-chat");
        let result = window_command(
            "commands.run",
            json!({"id":"project_memory_delete"}),
            key,
            Some("fixture".into()),
        );
        let Err(refusal) = result else {
            panic!("a delete command must ask in the app")
        };
        assert_eq!(refusal.code, "approval_required_in_app");
    }

    #[tokio::test]
    async fn personal_window_commands_refuse_to_restore_unmarked_state() {
        use crate::personal::tests::{route, Runner};
        use subc_protocol::scope::ScopeKind;

        let root = tempfile::tempdir().unwrap();
        let key = route(root.path(), "kept-chat", true, ScopeKind::Head).session;
        let store = crate::store::Store::open(&root.path().join("sessions.db")).unwrap();
        store.save(&key, &crate::store::Durable::default()).unwrap();
        let module = crate::module::Module::new(
            Runner::default(),
            crate::pass::Settings::default(),
            None,
            Some(store),
        );
        for id in ["wrapup", "flush"] {
            let request = window_command(
                "commands.run",
                json!({"id":id,"args":{},"preview_version":"fixture-preview","request_id":"fixture-run",
                    "caller":{"app":"desktop","admission":"operator_app"}}),
                key.clone(),
                None,
            )
            .unwrap();
            let refusal = module.command_on_personal_chat(request).await.unwrap_err();
            assert_eq!(refusal.code, "setup_required");
        }
    }
}

#[cfg(test)]
#[path = "nightly_tests.rs"]
mod nightly_tests;

#[derive(Default)]
pub(super) struct Routes(Mutex<HashMap<u16, (RouteHandle, PersonalRoute)>>);

impl Routes {
    pub(super) fn bind(&self, request: &RouteBindRequest) -> bool {
        let mut routes = self.0.lock().expect("app window routes");
        routes.remove(&request.handle.channel);
        if request.call_mode != CallMode::Classic
            || !matches!(&request.target, RouteTarget::ManagementSurface { module_id } if module_id == crate::MODULE_ID)
            || !matches!(&request.principal, Some(Principal::Reserved { module_id }) if module_id == PERSONAL_OWNER)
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
                let management = self.module.managed_as(&key, route.folder.as_deref());
                if management == Management::Nothing {
                    return Ok(crate::app_read::status::switched_off());
                }
                let mut status = self.module.app_read().chat_status(key).await?;
                if management == Management::HeadOnly {
                    crate::app_read::status::host_compacts(&mut status);
                }
                let personal = self
                    .module
                    .nightly_personal_projects(crate::summary::account_wait::now_ms())
                    .await
                    .ok_or_else(|| Refusal::new(
                        "unavailable",
                        "Magic Context could not read which app owns the project's chats. Try again shortly.",
                        None,
                    ))?;
                if let Some(project) = route.project.filter(|project| personal.contains(project)) {
                    let on = self
                        .module
                        .config()
                        .personal_dreamer()
                        .is_some_and(|settings| settings.runs_for(&project));
                    status["nightly"]["on"] = json!(on);
                }
                Ok(status)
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
                run_window_command(&self.module, method, params, key, route.project).await
            }
            _ => Err(forbidden()),
        }
    }
}

async fn run_window_command<C: crate::client::RunnerClient + crate::routing::Router>(
    module: &crate::module::Module<C>,
    method: &str,
    params: Value,
    key: SessionRef,
    project: Option<String>,
) -> Result<Value, Refusal> {
    let nightly = matches!(
        params["id"].as_str(),
        Some("dreamer_run_now" | "dreamer_run_all")
    );
    let command = params["id"].as_str().unwrap_or_default().to_owned();
    let request = window_command(method, params, key.clone(), project.clone())?;
    let answer = if nightly {
        module
            .command_on_personal_project(request, &key, project.as_deref().ok_or_else(forbidden)?)
            .await
    } else {
        module.command_on_personal_chat(request).await
    };
    answer.map_err(|error| {
        // The app gets one plain sentence, so the real one goes to the log.
        tracing::info!(
            session = %key.session,
            command = %command,
            code = %error.code,
            error = %error.message,
            "ck-mc: a personal chat's command was refused"
        );
        Refusal::new(
            &error.code,
            "Magic Context could not run the chat command.",
            None,
        )
    })
}

fn window_command(
    method: &str,
    mut params: Value,
    key: SessionRef,
    project: Option<String>,
) -> Result<crate::user_commands::Request, Refusal> {
    let subject = match params["id"].as_str() {
        Some("flush" | "wrapup") => json!({"kind":"session", "session":key}),
        Some("dreamer_run_now" | "dreamer_run_all")
            if crate::personal::way(true, crate::personal::Work::Nightly)
                == crate::personal::Way::OwnApp =>
        {
            json!({"kind":"project", "project_id":project.ok_or_else(forbidden)?})
        }
        Some(id) if crate::user_commands::delete_approval::Command::from_id(id).is_some() => {
            return Err(Refusal::new(
                "approval_required_in_app",
                "Ask for approval in the app that owns this chat.",
                None,
            ));
        }
        _ => return Err(forbidden()),
    };
    let fields = params
        .as_object_mut()
        .ok_or_else(|| crate::app_read::invalid("params"))?;
    // The route already names the chat or project. The shared contract requires
    // the member all the same, so a caller may repeat it, but not change it.
    if fields.get("subject").is_some_and(|named| *named != subject) {
        return Err(crate::app_read::invalid("subject"));
    }
    fields.insert("subject".into(), subject);
    let body = serde_json::to_vec(&json!({"method":method, "params":params}))
        .map_err(|_| crate::app_read::invalid("params"))?;
    crate::user_commands::decode(&body)
        .map_err(|error| Refusal::new(&error.code, "Invalid chat command parameters.", None))?
        .ok_or_else(forbidden)
}
