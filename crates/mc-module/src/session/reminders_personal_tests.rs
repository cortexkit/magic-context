use super::*;

#[tokio::test]
async fn personal_clock_send_never_starts_a_turn() {
    use crate::personal::tests::{route, setup, Runner};
    use subc_protocol::scope::ScopeKind;

    let root = tempfile::tempdir().unwrap();
    let route = route(root.path(), "clock", true, ScopeKind::Head);
    let mut session = Session::new(&route, &setup("head"), Features::NONE, None);
    session.remember_chat_scope(&route);
    let client = Runner::default();
    assert!(session
        .dispatch_clock_note(&client, vec![Mode::IdleStart], 100, 200)
        .await
        .is_none());
    assert!(session
        .dispatch_clock_note(&client, vec![Mode::IdleStart, Mode::ToolResult], 100, 200)
        .await
        .is_some());
    let sent = client.sends.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].delivery_order().unwrap().unwrap().modes,
        [Mode::ToolResult]
    );
}
