use cortexkit_role_compaction::read::SessionRef;

#[test]
fn tools_only_plugin_sessions_cannot_post_activity_marks() {
    let route = crate::route::Route {
        session: SessionRef::new("runner", "opencode2", "plugin-session"),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    let session = crate::session::Session::tools_only(&route, None);
    assert!(!session.search_enabled());
}
