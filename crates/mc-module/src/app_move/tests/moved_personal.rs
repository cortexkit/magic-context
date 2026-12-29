use super::*;
use crate::config::pass_settings::Settings;
use crate::module::Module;
use cortexkit_role_routing::{
    report::ReportRequest,
    select::{SelectAnswer, SelectRequest},
};
use subc_protocol::scope::ScopeKind;

const MOVED: &str = "own-opencode2-sample";

async fn unopened_move() -> (Fixture, PathBuf, Vec<Entry>) {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    summary(
        &old,
        "opencode2",
        "sample",
        1,
        (1, "m1"),
        (2, "m2"),
        "The mover's prepared summary",
    );
    tag(
        &old,
        "opencode2",
        "sample",
        20,
        "text",
        "m4:p0",
        None,
        "dropped",
        Some("full"),
    );
    drop(old);
    let path = folder.clone();
    responder(&f, move |lists, method, params| {
        lists.answer(method, params, |_, _| {
            let mut rows = numbered(4);
            rows[3]["numbers"] = json!([{"part":0,"number":21}]);
            rows[3]["parts"] = json!([{"part":"m4:0","edit_id":"edited","kind":"text"}]);
            (path.to_string_lossy().into(), rows)
        })
    });
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");
    let entries = vec![
        entry(1, "m1", vec![text("t", 1)]),
        entry(2, "m2", vec![text("t", 2)]),
        entry(3, "m3", vec![text("t", 3)]),
        entry(4, "m4", vec![text("edited", 21), text("kept", 22)]),
    ];
    (f, folder, entries)
}

impl crate::routing::Router for SetupProbe {
    async fn select(&self, _: SelectRequest) -> Result<SelectAnswer, crate::routing::RouteError> {
        panic!("a moved chat needs no model during Setup")
    }

    async fn report(&self, _: ReportRequest) {
        panic!("a moved chat spends nothing during Setup")
    }
}

fn module(f: &Fixture, entries: Vec<Entry>) -> Module<SetupProbe> {
    Module::new(
        SetupProbe {
            entries,
            ..SetupProbe::default()
        },
        Settings::default(),
        Some(ContextDb::open(&f.db.path).unwrap()),
        Some(crate::store::Store::open(&f.store.path).unwrap()),
    )
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn app_move_first_view_keeps_prepared_edits_without_a_scope_change() {
    use tracing::instrument::WithSubscriber;

    let (f, folder, entries) = unopened_move().await;
    let route = crate::personal::tests::route(&folder, MOVED, true, ScopeKind::Head);
    let mut setup = crate::personal::tests::setup("head");
    setup.view_in_setup = Some(true);
    setup.newest = entries.last().map(cursor);
    let features = crate::preset::features("head").unwrap();
    let mut session = Session::new(&route, &setup, features, Some(f.db.clone()));
    session.take_summaries(f.db.readable_summaries("opencode2", MOVED).unwrap());
    session.restore(f.store.read_state(&route.session).unwrap().unwrap());
    let probe = SetupProbe {
        entries,
        first_allowed: 2,
        ..SetupProbe::default()
    };
    let errors = Log::default();
    let writer = errors.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .with_writer(move || writer.clone())
        .finish();
    session
        .setup(&probe, &Settings::default(), &route, &setup, features)
        .with_subscriber(subscriber)
        .await;
    let views = probe.views.lock().unwrap();
    let [view] = views.as_slice() else {
        panic!("expected one prepared view")
    };
    assert!(view.edits.iter().any(|edit| matches!(&edit.op, EditOp::Drop { mid, part: Some(part) } if mid == "m4" && part == "edited")));
    let errors = errors.0.lock().unwrap();
    assert!(errors.is_empty(), "{}", String::from_utf8_lossy(&errors));
}

#[tokio::test]
async fn app_move_unopened_personal_chat_can_supply_a_fork() {
    let (f, folder, entries) = unopened_move().await;
    let route = crate::personal::tests::route(&folder, "app-move-fork", true, ScopeKind::Head);
    let mut setup = crate::personal::tests::setup("head");
    let boundary = entries.last().unwrap();
    setup.newest = Some(cursor(boundary));
    setup.forked_from = Some(cortexkit_role_compaction::setup::ForkedFrom::new(
        "opencode2",
        MOVED,
        cursor(boundary),
        &boundary.mid,
    ));
    let module = module(&f, entries);
    let key = route.session.clone();
    module.setup(route, setup).unwrap();
    module.idle(&key).await.unwrap();
    let rows = f.db.compartments("opencode2", "app-move-fork").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].end_message, 2);
}

#[tokio::test]
async fn app_move_unopened_personal_chat_is_known_and_erasable() {
    let (f, _, entries) = unopened_move().await;
    let module = module(&f, entries);
    let page = || serde_json::from_value(json!({"harness":"opencode2","limit":50})).unwrap();
    let known = module.known_chats(page()).await.unwrap();
    assert_eq!(known["sessions"], json!([MOVED]));
    let request = serde_json::from_value(json!({"harness":"opencode2","session":MOVED})).unwrap();
    assert_eq!(
        module.erase_personal_chat(request).await.unwrap(),
        json!({"erased":true})
    );
    assert_eq!(
        module.known_chats(page()).await.unwrap()["sessions"],
        json!([])
    );
    assert!(f.db.compartments("opencode2", MOVED).unwrap().is_empty());
    assert!(f
        .store
        .read_state(&SessionRef::new(personal::RUNNER, "opencode2", MOVED))
        .unwrap()
        .is_none());
}
