//! A person's settings switch Magic Context on and off for their own chats,
//! also for a chat whose app is opened again without a new Setup.

use super::tests::{database, head_setup, route, Runner};
use crate::config::{test_support::rewrite_config, Config, Loader};
use crate::management::Management;
use crate::module::Module;
use cortexkit_role_compaction::{
    notice::{Conditions, NoticeAnswer, NoticeRequest},
    setup::{SetupAnswer, SetupRequest},
};
use serde_json::{json, Value};
use subc_protocol::scope::ScopeKind;

const OFF: &str = r#"{"enabled":false}"#;
const ON: &str = "{}";

struct Fixture {
    dir: tempfile::TempDir,
    module: Module<Runner>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".cortexkit")).unwrap();
        let config = Config::Files(Loader::with_user_path(dir.path().join("user.jsonc")));
        let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
        let module = Module::new(Runner::default(), config, None, Some(store));
        Self { dir, module }
    }

    fn project(&self, text: &str, tick: u64) {
        let path = self.dir.path().join(".cortexkit/magic-context.jsonc");
        rewrite_config(&path, text, tick);
    }

    fn own_chats(&self, choice: &str, tick: u64) {
        rewrite_config(
            &self.dir.path().join("user.jsonc"),
            &json!({"own_chats": {"manage": choice}}).to_string(),
            tick,
        );
    }

    fn setup(&self, chat: &str, personal: bool, host_can_compact: Option<bool>) -> SetupAnswer {
        let mut request = head_setup();
        request.host_can_compact = host_can_compact;
        let route = route(self.dir.path(), chat, personal, ScopeKind::Head);
        self.module.setup(route, request).unwrap()
    }

    fn notice(&self, chat: &str, seq: u64) -> NoticeAnswer {
        let route = route(self.dir.path(), chat, true, ScopeKind::Head);
        let notice = NoticeRequest::new(seq, conditions(&head_setup()));
        self.module.notice(&route.session, notice).unwrap()
    }

    async fn catalog(&self, chat: &str, personal: bool) -> (Vec<String>, String) {
        let route = route(self.dir.path(), chat, personal, ScopeKind::Head);
        let root = self.dir.path().to_str();
        let arguments = json!({"preset":"head","params":{"compacting":true},
            "system_text":{"preset":"head","params":{"compacting":true}}});
        let bytes = self
            .module
            .catalog_for_route(&route, root, Some("pj-lakeside"), &arguments)
            .await
            .unwrap();
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        let tools = answer["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect();
        let text = answer["system_text"]["text"].as_str().unwrap().to_owned();
        (tools, text)
    }
}

fn conditions(setup: &SetupRequest) -> Conditions {
    Conditions::new(
        setup.model.clone(),
        setup.context_window,
        setup.output_reserve,
        setup.rules.clone(),
    )
}

#[tokio::test]
async fn a_changed_switch_asks_for_one_new_setup() {
    let fixture = Fixture::new();
    fixture.project(ON, 1);
    assert_eq!(fixture.setup("own", true, Some(true)), SetupAnswer::Ready);
    assert_eq!(fixture.notice("own", 1), NoticeAnswer::Received);

    fixture.project(OFF, 2);
    assert_eq!(fixture.notice("own", 2), NoticeAnswer::SetupRequired);
    assert_eq!(
        fixture.setup("own", true, Some(true)),
        SetupAnswer::HostCompacts { head: false }
    );
    assert_eq!(fixture.notice("own", 1), NoticeAnswer::Received);

    fixture.project(ON, 3);
    assert_eq!(fixture.notice("own", 2), NoticeAnswer::SetupRequired);
    assert_eq!(fixture.setup("own", true, Some(true)), SetupAnswer::Ready);
    assert_eq!(fixture.notice("own", 1), NoticeAnswer::Received);
}

#[tokio::test]
async fn own_chats_mode_changes_the_window_and_tools_now_and_the_chat_on_its_next_message() {
    let fixture = Fixture::new();
    let root = fixture.dir.path().to_str();
    let personal = route(fixture.dir.path(), "own", true, ScopeKind::Head);
    fixture.own_chats("all", 1);
    assert_eq!(fixture.setup("own", true, Some(true)), SetupAnswer::Ready);
    assert_eq!(fixture.notice("own", 1), NoticeAnswer::Received);

    for (tick, choice, management, setup, memory, reduce) in [
        (
            2,
            "memories",
            Management::HeadOnly,
            SetupAnswer::HostCompacts { head: true },
            true,
            false,
        ),
        (
            3,
            "nothing",
            Management::Nothing,
            SetupAnswer::HostCompacts { head: false },
            false,
            false,
        ),
        (
            4,
            "all",
            Management::Managed,
            SetupAnswer::Ready,
            true,
            true,
        ),
    ] {
        fixture.own_chats(choice, tick);
        assert_eq!(
            fixture.module.managed_as(&personal.session, root),
            management
        );
        let (tools, _) = fixture.catalog("own", true).await;
        assert_eq!(tools.iter().any(|name| name == "ctx_memory"), memory);
        assert_eq!(tools.iter().any(|name| name == "ctx_reduce"), reduce);
        if management == Management::Nothing {
            assert!(tools.is_empty());
        }
        assert_eq!(fixture.notice("own", 2), NoticeAnswer::SetupRequired);
        assert_eq!(fixture.setup("own", true, Some(true)), setup);
        assert_eq!(fixture.notice("own", 1), NoticeAnswer::Received);
    }
}

/// `host_compacts` is only for an app that offered to compact. Asking such an
/// app for a Setup again with every message would never end.
#[tokio::test]
async fn an_app_that_cannot_compact_is_asked_once() {
    let fixture = Fixture::new();
    fixture.project(ON, 1);
    assert_eq!(fixture.setup("own", true, None), SetupAnswer::Ready);
    fixture.project(OFF, 2);
    assert_eq!(fixture.notice("own", 1), NoticeAnswer::SetupRequired);
    assert_eq!(fixture.setup("own", true, None), SetupAnswer::Ready);
    assert_eq!(fixture.notice("own", 1), NoticeAnswer::Received);

    fixture.project(ON, 3);
    rewrite_config(
        &fixture.dir.path().join("user.jsonc"),
        r#"{"compaction":{"enabled":false}}"#,
        1,
    );
    assert_eq!(fixture.notice("own", 2), NoticeAnswer::SetupRequired);
    assert_eq!(fixture.setup("own", true, Some(false)), SetupAnswer::Ready);
    assert_eq!(fixture.notice("own", 1), NoticeAnswer::Received);
}

#[tokio::test]
async fn an_agents_chat_ignores_the_switch_in_the_folder() {
    let fixture = Fixture::new();
    fixture.project(ON, 1);
    assert_eq!(
        fixture.setup("agent", false, Some(true)),
        SetupAnswer::Ready
    );
    fixture.project(OFF, 2);
    assert_eq!(fixture.notice("agent", 1), NoticeAnswer::Received);
}

#[tokio::test]
async fn an_agents_chat_ignores_own_chats_in_the_persons_settings() {
    let fixture = Fixture::new();
    fixture.own_chats("nothing", 1);
    assert_eq!(
        fixture.setup("agent", false, Some(true)),
        SetupAnswer::Ready
    );
    fixture.own_chats("memories", 2);
    assert_eq!(fixture.notice("agent", 1), NoticeAnswer::Received);
    assert_eq!(
        fixture.setup("agent", false, Some(true)),
        SetupAnswer::Ready
    );
    let (tools, _) = fixture.catalog("agent", false).await;
    assert!(tools.iter().any(|name| name == "ctx_reduce"));
}

#[tokio::test]
async fn the_tools_follow_the_folders_file_at_once() {
    let fixture = Fixture::new();
    let catalog = async || fixture.catalog("own", true).await;
    fixture.project(ON, 1);
    let (tools, text) = catalog().await;
    assert!(tools.contains(&"ctx_memory".to_owned()));
    assert!(tools.contains(&"ctx_reduce".to_owned()));
    assert!(text.contains("ctx_memory"));

    fixture.project(r#"{"memory":{"enabled":false}}"#, 2);
    let (tools, text) = catalog().await;
    assert!(!tools.contains(&"ctx_memory".to_owned()));
    assert!(tools.contains(&"ctx_reduce".to_owned()));
    assert!(!text.contains("ctx_memory"));

    fixture.project(OFF, 3);
    assert_eq!(catalog().await, (Vec::new(), String::new()));
}

#[tokio::test]
async fn a_changed_tool_list_is_logged_once() {
    let fixture = Fixture::new();
    fixture.project(ON, 1);
    fixture.setup("own", true, Some(true));
    let personal = route(fixture.dir.path(), "own", true, ScopeKind::Head);
    let root = fixture.dir.path().to_str();
    let arguments = json!({"preset":"head","params":{"compacting":true}});
    let line = "tool.catalog: answered for a person's own chat";
    let ask = async || {
        let answer =
            fixture
                .module
                .catalog_for_route(&personal, root, Some("pj-lakeside"), &arguments);
        let (answer, log) = crate::test_log::logged_async(answer).await;
        answer.unwrap();
        log.matches(line).count()
    };
    assert_eq!((ask().await, ask().await), (1, 0));
    fixture.project(OFF, 2);
    assert_eq!((ask().await, ask().await), (1, 0));
}

/// The first request already follows the file: a chat in a project with memory
/// off must not start with that project's memories.
#[tokio::test]
async fn a_new_chats_first_view_follows_the_folders_file() {
    for (file, shown) in [("{}", true), (r#"{"memory":{"enabled":false}}"#, false)] {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let text = "The lakeside build runs at noon.";
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO memories(level,owner_id,category,origin_category,content,normalized_hash,
                     first_seen_at,created_at,updated_at,last_seen_at)
                 VALUES ('project','pj-lakeside','swe:architecture','ARCHITECTURE',?1,?2,1,1,1,1)",
                rusqlite::params![text, crate::memory_writes::normalized_hash(text)],
            )
            .unwrap();
        });
        std::fs::create_dir(dir.path().join(".cortexkit")).unwrap();
        rewrite_config(&dir.path().join(".cortexkit/magic-context.jsonc"), file, 1);
        let runner = Runner::default();
        let views = runner.views.clone();
        let module = Module::new(
            runner,
            Config::Files(Loader::with_user_path(dir.path().join("user.jsonc"))),
            Some(db),
            Some(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap()),
        );
        let route = route(dir.path(), "first", true, ScopeKind::Head);
        let chat = route.session.clone();
        module.setup(route, head_setup()).unwrap();
        module.idle_foreground(&chat).await.unwrap();
        let sent = json!(*views.lock().unwrap()).to_string();
        assert_eq!(sent.contains("lakeside build"), shown, "{file}: {sent}");
    }
}
