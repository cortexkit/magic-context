//! A session hands its route's agent to the summary runs it starts, so their
//! child sessions' attribution facts name the agent the summary was for.

use super::*;
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::ModelRef;

fn session(agent_id: Option<&str>) -> Session {
    let route = Route {
        session: SessionRef::new("broca", "pi", "head"),
        project: Some(Project {
            id: "pj-attributed".into(),
            root: "/project".into(),
        }),
        workdir: Some("/project".into()),
        paying_agent: None,
        chat_scope: None,
        agent_id: agent_id.map(str::to_owned),
    };
    let request = SetupRequest::new(
        "attribution-test",
        ModelRef::new("test", "model"),
        100_000,
        0,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        Vec::new(),
        1,
    );
    let features = crate::preset::Features {
        summarizer: true,
        ..crate::preset::Features::NONE
    };
    Session::new(&route, &request, features, None)
}

fn continuation() -> run::Continuation {
    run::Continuation {
        telemetry: None,
        prompts: crate::summary::prompts::SummaryPrompts::bundled(),
        keep_child: false,
        child: crate::client::Child {
            session: SessionRef::new("broca", "pi", "head:mc-summary:child"),
            payer: crate::client::Payer::Unnamed,
            project_root: Some("/project".into()),
        },
        model: ModelRef::new("provider", "model"),
        decision_id: "decision".into(),
        output_tokens: 1_000,
        history: None,
        language: None,
        publication_id: "publication".into(),
    }
}

#[test]
fn the_routes_agent_reaches_both_summary_turns() {
    let settings = Settings::default();
    let mut head = session(Some("agent_alfonso"));
    let request = head.begin_summary(&settings, 0, 1, false, false);
    assert_eq!(request.agent_id.as_deref(), Some("agent_alfonso"));
    assert_eq!(request.project.as_deref(), Some("pj-attributed"));
    let job = head.turn_two_job(&settings, continuation()).unwrap();
    assert_eq!(job.agent_id.as_deref(), Some("agent_alfonso"));

    let mut unnamed = session(None);
    assert_eq!(
        unnamed
            .begin_summary(&settings, 0, 1, false, false)
            .agent_id,
        None
    );
}

#[test]
fn saved_setup_distinguishes_legacy_unscoped_and_every_named_scope() {
    use crate::client::Payer;
    use subc_protocol::scope::{ScopeAttributes, ScopeKind, ScopeStamp};

    let mut before = session(None);
    let original = serde_json::to_value(before.durable()).unwrap();
    assert!(original.get("chat_scope").is_none());
    assert!(original.get("chat_unscoped").is_none());
    assert!(matches!(before.summary_payer(), Payer::UnknownChat(id) if id == "head"));

    let mut route = Route {
        session: before.key.clone(),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    before.remember_chat_scope(&route);
    let persisted = serde_json::to_value(before.durable()).unwrap();
    assert_eq!(persisted["chat_unscoped"], true);
    let mut restarted = session(None);
    restarted.restore(serde_json::from_value(persisted).unwrap());
    assert_eq!(restarted.summary_payer(), Payer::Unnamed);

    for (agent, approved, fallback) in [
        (Some("agent-test"), true, Payer::Unnamed),
        (None, true, Payer::Project("pj-example".into())),
        (None, false, Payer::Unnamed),
    ] {
        let stamp = ScopeStamp::new(
            subc_protocol::Principal::Reserved {
                module_id: "coordination".into(),
            },
            "chat",
            1,
            ScopeKind::Ephemeral,
        )
        .with_project_id(Some("pj-example".into()))
        .with_owner_authorized(approved)
        .with_attributes(ScopeAttributes::default().with_agent_id(agent.map(str::to_owned)));
        route.chat_scope = Some(Arc::new(crate::route::ChatScope::from_stamp(&stamp)));
        before.remember_chat_scope(&route);
        let mut restarted = session(None);
        restarted.restore(before.durable());
        let payer = restarted.summary_payer();
        let Payer::Chat(chat) = &payer else {
            panic!("a stamped chat has a parent")
        };
        assert_eq!(chat.session_id.as_deref(), Some("head"));
        assert_eq!(chat.agent_id.as_deref(), agent);
        assert_eq!(chat.owner_authorized, approved);
        assert_eq!(payer.without_link(), fallback);
    }
}
