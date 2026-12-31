use super::*;

#[tokio::test]
async fn personal_mark_is_visible_before_the_worker_can_write_at_setup() {
    let temp = tempfile::tempdir().unwrap();
    let client =
        mc_ports::own_app::test_support::Owner::new(|method, _| panic!("unexpected call {method}"));
    let module = Module::new(client, crate::pass::Settings::default(), None, None);
    let route = crate::personal::tests::route(
        temp.path(),
        "new-personal",
        true,
        subc_protocol::scope::ScopeKind::Head,
    );
    let result = std::rc::Rc::new(std::cell::Cell::new(None));
    PERSONAL_MARK_BEFORE_SETUP.set(Some(result.clone()));
    module
        .queue_setup(route, crate::personal::tests::setup("head"))
        .unwrap();
    assert_eq!(result.get(), Some(true));
}
