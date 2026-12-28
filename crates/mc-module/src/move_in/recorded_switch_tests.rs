//! Whole switches as Thalamus recorded them with real OpenCode, Claude Code
//! and Antigravity: the move list, then the new chat's Setup, its notices and
//! the messages it serves on both sides of the border. The recordings were
//! made with a stand-in for this module, so the views they name are replaced
//! by the ones this module makes.

use super::*;
use crate::client::{Child, ClientError, RunnerClient};
use crate::module::Module;
use crate::route::Route;
use crate::routing::Router;
use base64::Engine;
use cortexkit_role_compaction::{
    notice::{NoticeAnswer, NoticeRequest},
    read::{Cursor, Head, ReadPage, ReadRequest, Select},
    setup::SetupRequest,
    view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest},
};
use cortexkit_role_llm_runner::{
    run::{RunResult, RunResultRequest},
    send::{SendReply, SendRequest},
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The runner of the new chat, which answers from the recording.
#[derive(Clone, Default)]
struct Recorded(Arc<Mutex<Chat>>);

#[derive(Default)]
struct Chat {
    entries: BTreeMap<u64, Entry>,
    /// The last message the chat has at this moment.
    newest: u64,
    applied: Option<View>,
    /// What the module asked for, one line per read.
    reads: Vec<String>,
}

impl Recorded {
    fn chat(&self) -> std::sync::MutexGuard<'_, Chat> {
        self.0.lock().unwrap()
    }
}

impl RunnerClient for Recorded {
    async fn read(&self, _: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        let mut chat = self.chat();
        chat.reads.push(serde_json::to_string(&request).unwrap());
        let there = |entry: &&Entry| entry.ordinal <= chat.newest;
        let (after, limit) = match &request.select {
            Select::After {
                after_ordinal,
                limit,
                ..
            } => (
                after_ordinal.unwrap_or(0),
                limit.unwrap_or(u64::MAX) as usize,
            ),
            _ => (0, usize::MAX),
        };
        let selected: Vec<Entry> = chat
            .entries
            .values()
            .filter(there)
            .filter(|entry| match &request.select {
                Select::Mids { mids, .. } => mids.contains(&entry.mid),
                Select::Tags { tags, .. } => entry
                    .parts
                    .iter()
                    .any(|part| part.tag.is_some_and(|tag| tags.contains(&tag))),
                _ => entry.ordinal > after,
            })
            .take(limit)
            .cloned()
            .collect();
        if let (Select::After { .. }, Some(first)) = (&request.select, selected.first()) {
            assert_eq!(
                first.ordinal,
                after + 1,
                "a read of messages that were not recorded"
            );
        }
        let mut head = Head::new();
        head.newest = chat.entries.values().rfind(there).map(cursor);
        head.applied_view = chat.applied.as_ref().map(View::applied);
        Ok(ReadPage::new(selected, head))
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        request: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        self.chat().applied = Some(request.view);
        Ok(ApplyViewAnswer::Accepted)
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        let mut answer = AppliedViewAnswer::new();
        answer.view = self.chat().applied.clone();
        answer.applied_by = Some(crate::MODULE_ID.to_owned());
        Ok(answer)
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        Err(ClientError::new("the recording has no such call"))
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        Err(ClientError::new("the recording has no summarizer"))
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        Err(ClientError::new("the recording has no summarizer"))
    }
}

impl Router for Recorded {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, crate::routing::RouteError> {
        Err(crate::routing::RouteError {
            code: "no_route".into(),
            message: "the recording has no summarizer".into(),
            detail: None,
        })
    }

    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {}
}

fn cursor(entry: &Entry) -> Cursor {
    Cursor::new(entry.ordinal, entry.mid.clone(), entry.digest.clone())
}

fn folder(name: &str) -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/thalamus-switch-calls-v2")
        .join(name)
}

fn json_file(path: PathBuf) -> Value {
    serde_json::from_slice(&std::fs::read(&path).unwrap())
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Every message one folder shows, from the lists, the reads and the notices.
/// A message closed by the next switch is the one the chat held, so the
/// second chat's reads also show messages of the first.
fn recorded_entries(name: &str, session: &str, list: &Value) -> BTreeMap<u64, Entry> {
    let mut found = BTreeMap::<u64, Entry>::new();
    let mut add = |own: bool, entry: Entry| match found.get(&entry.ordinal) {
        Some(known) if own => {
            assert_eq!(
                (&known.mid, &known.digest),
                (&entry.mid, &entry.digest),
                "{name} {session}: message {} reads in two ways",
                entry.ordinal
            );
        }
        Some(_) => {}
        None => {
            found.insert(entry.ordinal, entry);
        }
    };
    let calls = json_file(folder(name).join("provider-got.json"));
    let mut pages = Vec::new();
    for file in std::fs::read_dir(folder(name)).unwrap() {
        let path = file.unwrap().path();
        if path.to_string_lossy().ends_with("session.entries.json") {
            pages.push(json_file(path));
        }
    }
    for own in [true, false] {
        for page in &pages {
            if (page["route"]["session"] == session) != own {
                continue;
            }
            let bytes = serde_json::to_vec(&page["answer"]["result"]).unwrap();
            for entry in crate::transport::decode_session_entries("recorded", &bytes)
                .unwrap()
                .entries
            {
                add(own, entry);
            }
        }
        for call in calls.as_array().unwrap() {
            if own && call["session"] == session && call["method"] == "compaction.notice" {
                for entry in notice(&call["params"]).entries {
                    add(own, entry);
                }
            }
        }
        if own {
            for row in list["messages"].as_array().unwrap() {
                add(own, serde_json::from_value(row["entry"].clone()).unwrap());
            }
        }
    }
    found
}

fn notice(params: &Value) -> NoticeRequest {
    cortexkit_role_compaction::wire::params(params.clone()).unwrap()
}

/// The switch of one folder that starts with the list in `file`, moved here.
fn moved(name: &str, file: &str) -> (ClosedFixture, MoveList, Moved, Value) {
    let page = json_file(folder(name).join(format!("{file}-harness_move.list_page.json")));
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(page["answer"]["result"]["data_base64"].as_str().unwrap())
        .unwrap();
    // The reader takes the bytes as they were recorded.
    MoveList::from_slice(&bytes).unwrap();
    let mut value: Value = serde_json::from_slice(&bytes).unwrap();
    let fixture = source_of_recorded_list(&mut value);
    // Search holds every message of the old chat, as it does when a chat rests.
    fixture
        .context()
        .execute(
            "INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at)
              SELECT session_id, harness, MAX(message_ordinal), 1 FROM message_history_source",
            [],
        )
        .unwrap();
    let list = parse(&value);
    let checked = fixture.check(&list, RUNNER);
    assert!(checked.details.is_empty(), "{name}: {:?}", checked.details);
    let moved = fixture
        .run(&list, RUNNER)
        .unwrap_or_else(|error| panic!("{name} {file}: {error}"));
    (fixture, list, moved, value)
}

#[test]
fn a_recorded_switch_gets_the_view_and_the_numbers_its_runner_expects() {
    for (name, file, install) in [
        ("there-and-back", "008", "009"),
        ("there-and-back", "027", "028"),
        ("without-a-marker", "008", "009"),
        ("without-a-marker", "025", "026"),
        ("to-antigravity", "004", "005"),
        ("from-claude-code", "006", "007"),
        ("from-claude-code", "022", "023"),
    ] {
        let (_fixture, _list, moved, _) = moved(name, file);
        let installed =
            json_file(folder(name).join(format!("{install}-session.install_view.json")));
        let params = &installed["request"]["params"];
        assert_eq!(
            params["tag_checkpoint"], moved.tag_checkpoint,
            "{name} {file}"
        );
        assert_eq!(
            params["view"]["version"], moved.view.version,
            "{name} {file}"
        );
        let recorded = params["view"]["edits"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|edit| edit["through"].as_str());
        assert_eq!(recorded, Some(cut(&moved.view)), "{name} {file}");
    }
}

#[tokio::test]
async fn a_recorded_chat_goes_on_after_its_switch() {
    for (name, file, session, closed, said) in [
        (
            "there-and-back",
            "008",
            "switch-to-claude-code-chat",
            24,
            "SOURCE-PROMPT-23",
        ),
        (
            "there-and-back",
            "027",
            "switch-to-opencode2-chat",
            31,
            "SOURCE-TURN-2",
        ),
        (
            "without-a-marker",
            "008",
            "switch-to-claude-code-chat",
            24,
            "SOURCE-PROMPT-23",
        ),
        (
            "without-a-marker",
            "025",
            "switch-to-opencode2-chat",
            31,
            "SOURCE-TURN-2",
        ),
    ] {
        let label = format!("{name} {session}");
        let (fixture, list, moved, value) = moved(name, file);
        assert_eq!(list.session.session, session);
        let runner = Recorded::default();
        let recorded = recorded_entries(name, session, &value);
        runner.chat().entries = recorded.clone();
        runner.chat().applied = Some(moved.view.clone());
        let module = Module::new(
            runner.clone(),
            crate::pass::Settings::default(),
            Some(fixture.db()),
            Some(Store::open_for_move(&fixture.dir.path().join("sessions.db")).unwrap()),
        );
        let route = Route {
            session: list.session.clone(),
            project: None,
            workdir: None,
            paying_agent: None,
            chat_scope: None,
            agent_id: None,
        };
        let calls = json_file(folder(name).join("provider-got.json"));
        let calls = calls.as_array().unwrap();
        let mut calls = calls.iter().filter(|call| call["session"] == session);

        let call = calls.next().unwrap();
        assert_eq!(call["method"], "compaction.setup");
        let mut setup: SetupRequest =
            cortexkit_role_compaction::wire::params(call["params"].clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&setup.sealed_through).unwrap(),
            value["sealed_through"],
            "{label}: the Setup names another border than the list"
        );
        setup.applied_view = Some(moved.view.applied());
        runner.chat().newest = setup.newest.as_ref().unwrap().ordinal;
        module.setup(route.clone(), setup).unwrap();
        module.idle_foreground(&route.session).await.unwrap();
        let after_setup = runner.chat().reads.len();
        // The answer the chat ends on can still get a reminder on its tool
        // results, so a notice without messages has it read again.
        let read_from = {
            let chat = runner.chat();
            let held = chat.entries.range(..=chat.newest);
            let last_answer = held.rev().find(|(_, entry)| entry.role == Role::Assistant);
            *last_answer.unwrap().0
        };

        for call in calls {
            assert_eq!(call["method"], "compaction.notice");
            let mut notice = notice(&call["params"]);
            let newest = notice.newest.as_ref().unwrap().ordinal;
            runner.chat().newest = newest;
            notice.applied_view = runner.chat().applied.as_ref().map(View::applied);
            notice.events.clear();
            assert_eq!(
                module.notice(&route.session, notice),
                Ok(NoticeAnswer::Received),
                "{label}"
            );
            module.idle_foreground(&route.session).await.unwrap();
        }
        // The notices bring every new message. Only the end is asked for again,
        // also where one says that the newest message is gone for the moment.
        let reads = runner.chat().reads.split_off(after_setup);
        for read in &reads {
            let read: Value = serde_json::from_str(read).unwrap();
            assert!(
                read["select"]["after_ordinal"].as_u64() >= Some(read_from - 1),
                "{label}: {read}"
            );
        }
        assert_eq!(
            cut(runner.chat().applied.as_ref().unwrap()),
            cut(&moved.view),
            "{label}"
        );

        // Each message went into search once, under its own number.
        module.search_idle(&route.session).await.unwrap();
        let newest = runner.chat().newest;
        let indexed: Vec<(u64, String)> = fixture
            .context()
            .prepare(
                "SELECT message_ordinal, message_id FROM message_history_source
                  WHERE message_ordinal > ?1 ORDER BY message_ordinal",
            )
            .unwrap()
            .query_map(
                [value["sealed_through"]["ordinal"].as_i64().unwrap()],
                |row| Ok((row.get::<_, i64>(0)? as u64, row.get(1)?)),
            )
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let expected: Vec<(u64, String)> = recorded
            .values()
            .filter(|entry| {
                entry.ordinal > value["sealed_through"]["ordinal"].as_u64().unwrap()
                    && entry.ordinal <= newest
            })
            .map(|entry| (entry.ordinal, entry.mid.clone()))
            .collect();
        assert_eq!(indexed, expected, "{label}");

        // The agent reads a message from before the switch.
        let read = module
            .tool(&route, "ctx_expand", json!({"message": closed}))
            .await
            .unwrap_or_else(|error| panic!("{label}: {error:?}"));
        assert!(read.to_string().contains(said), "{label}: {read}");
    }
}
