use super::*;
use crate::child_scopes::ChildScopes;
use subc_protocol::scope::{ScopeAttributes, ScopeKind, ScopeStamp};

fn scope(epoch: u64, personal: bool) -> ChatScope {
    let mut attributes = ScopeAttributes::new();
    attributes.personal = personal.then_some(true);
    ChatScope::from_stamp(
        &ScopeStamp::new(
            Principal::Reserved {
                module_id: crate::route::PERSONAL_OWNER.into(),
            },
            "chat-scope",
            epoch,
            ScopeKind::Head,
        )
        .with_attributes(attributes),
    )
}

#[tokio::test]
async fn calls_about_a_personal_chat_name_the_scope_of_its_newest_setup() {
    let dir = tempfile::tempdir().unwrap();
    let named = Arc::new(Mutex::new(Vec::new()));
    let seen = named.clone();
    let mut client = SubcRunnerClient::new(
        dir.path().join("no-connection"),
        Arc::new(ChildScopes::new("test")),
    );
    client.test_runner_send = Some(Box::new(move |session, scope| {
        seen.lock().unwrap().push((
            session.session.clone(),
            scope.map(|scope| (scope.scope_ref, scope.scope_epoch)),
        ));
        Ok(SendReply::new("active"))
    }));
    // The dreamer and the search use clients of their own on this connection.
    let other =
        SubcRunnerClient::over(client.shared_consumer(), Arc::new(ChildScopes::new("test")));
    let chat = SessionRef::new(crate::route::PERSONAL_OWNER, "opencode2", "own");
    let agent = SessionRef::new("runner", "opencode2", "own");
    let send = async || {
        for session in [&chat, &agent] {
            client
                .send(session, SendRequest::new("text", "id"))
                .await
                .unwrap();
        }
    };
    send().await;
    other.runner_scope(&chat, Some(&scope(1, true)));
    other.runner_scope(&agent, Some(&scope(1, false)));
    send().await;
    other.runner_scope(&chat, Some(&scope(2, true)));
    send().await;
    // Moved here and not opened yet: there is no scope to name.
    other.runner_scope(&chat, Some(&ChatScope::personal_before_setup(None)));
    send().await;
    let own = |scope: Option<u64>| {
        (
            "own".to_owned(),
            scope.map(|epoch| ("chat-scope".to_owned(), Some(epoch))),
        )
    };
    assert_eq!(
        *named.lock().unwrap(),
        [None, None, Some(1), None, Some(2), None, None, None].map(own)
    );
}

#[test]
fn the_runner_route_is_opened_under_the_named_scope() {
    let selector = ScopeSelector::new(
        Principal::Reserved {
            module_id: crate::route::PERSONAL_OWNER.into(),
        },
        "chat-scope",
        Some(7),
    );
    for role in [COMPACTION_RUNNER_ROLE, LLM_RUNNER_ROLE] {
        let options = runner_options(role, Some(selector.clone()));
        assert_eq!(options.scope.as_ref(), Some(&selector));
        assert_eq!(options.role_versions.unwrap()[role.0], role.1);
        assert_eq!(runner_options(role, None).scope, None);
    }
}

/// Every caller up to a chat's worker embeds this future once for each place
/// it calls from. With the SDK's own inside, a debug build of the worker needed
/// more than the 8 MiB of stack that its threads have.
#[test]
fn a_call_to_a_runner_is_a_small_future() {
    let client = SubcRunnerClient::new(
        "unused-connection".into(),
        Arc::new(crate::child_scopes::ChildScopes::new("size")),
    );
    let session = SessionRef::new("runner", "host", "chat");
    let params = json!({});
    let call = client.call_raw(&session, LLM_RUNNER_ROLE, ops::SESSION_SEND, &params, None);
    let size = std::mem::size_of_val(&call);
    assert!(size < 16 * 1024, "{size} bytes");
}
