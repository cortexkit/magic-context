use super::{move_in_request, ContextDb, AFTER_HOST_IMPORT};
use futures_util::FutureExt as _;

#[test]
fn module_start_is_refused_until_host_import_returns() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("context.db");
    ContextDb::create_for_tests(&context).unwrap();
    rusqlite::Connection::open(&context).unwrap().execute_batch(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
         VALUES ('host-chat','opencode2',1,1,2,'first','last','Summary','Content',1);"
    ).unwrap();
    let request = serde_json::from_value(serde_json::json!({
        "session":{"runner":"runner","harness":"opencode2","session":"host-chat"},
        "preset":"head","model":{"provider":"test","model":"m"},
        "context_window": 100000,"output_reserve":1000,"now":10,
        "rules":{"signed_parts":"none","history_edit_cost":"suffix"},
        "newest":{"ordinal":2,"mid":"last","digest":"synthetic"},"before_newest":"first"
    }))
    .unwrap();
    let path = context.clone();
    AFTER_HOST_IMPORT.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            let refused = mc_module::serving_lock::acquire(&path, std::time::Duration::ZERO)
                .now_or_never()
                .unwrap()
                .expect_err("module start cannot take the import's lock");
            assert!(
                refused.contains("it serves these stores, so this one does not"),
                "{refused}"
            );
        }))
    });
    move_in_request(context.clone(), request).unwrap();
    assert!(mc_module::serving_lock::try_acquire(&context).is_ok());
}
