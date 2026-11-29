//! A session whose memory profile is not the coding one: the test profile
//! `@test/memory-desk` ([`crate::memory_profile::desk_tests`]), with the
//! fact categories people, commitments and places. Each test goes through
//! the entry point its area serves a session by: the `ctx_memory` tool of
//! the module, the summarizer's run, the fit of its prompt, and the second
//! turn's admission. The head and the mural are in
//! `memory_desk_head_tests.rs`, next to the session they render for.

use std::sync::Mutex;

use cortexkit_role_compaction::read::{Head, ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{states, FinalMessage, RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{RouteRef, RunnerRef, SelectAnswer, SelectRequest};
use serde_json::{json, Value};

use crate::client::{Child, ClientError, EntorhinalRefusal, RunnerClient};
use crate::context_db::{ContextDb, StoredMemory};
use crate::memory_categories::Categories;
use crate::memory_levels::Authority;
use crate::memory_profile::desk_tests::{self, COMMITMENT_TTL_MS, DOMAIN};
use crate::module::Module;
use crate::route::{Project, Route};
use crate::routing::{self, Router};
use crate::summary::prompts::SummaryPrompts;
use crate::summary::run::account_wait_send_tests;

const PROJECT: &str = "pj-desk";

/// A runner whose Entorhinal places every folder in a project of
/// `domain`. It has no transcript and runs no summarizer.
#[derive(Clone)]
struct Desk {
    domain: &'static str,
}

impl RunnerClient for Desk {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        Ok(ReadPage::new(vec![], Head::new()))
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        Ok(ApplyViewAnswer::Accepted)
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        Ok(AppliedViewAnswer::default())
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        Err(ClientError::new("no reminders here"))
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        Err(ClientError::new("no summarizer here"))
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        Err(ClientError::new("no summarizer here"))
    }

    async fn entorhinal_call(
        &self,
        _: &SessionRef,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
        let request: Value = serde_json::from_slice(&body).unwrap();
        (request["method"] == "context.project")
            .then(|| Ok(serde_json::to_vec(&desk_tests::project_reply(self.domain)).unwrap()))
    }
}

impl Router for Desk {
    async fn select(&self, _: SelectRequest) -> Result<SelectAnswer, routing::RouteError> {
        unreachable!("a session that only calls tools runs no summarizer")
    }

    async fn report(&self, _: ReportRequest) {}
}

/// A module over a fresh store, whose sessions are placed in a project of
/// `domain`, and the route of a session in it that only calls tools.
fn module(domain: &'static str) -> (tempfile::TempDir, Module<Desk>, Route) {
    desk_tests::desk();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(ContextDb::create_for_tests(&path).unwrap());
    let module = Module::new(
        Desk { domain },
        crate::pass::Settings::default(),
        Some(ContextDb::open(&path).unwrap()),
        None,
    );
    let folder = dir.path().display().to_string();
    let route = Route {
        session: SessionRef::new("runner", "mock", "desk"),
        project: Some(Project {
            id: PROJECT.into(),
            root: folder.clone(),
        }),
        workdir: Some(folder),
        agent_id: None,
    };
    (dir, module, route)
}

/// Each memory's category id, tag, writing profile and level, by text.
fn filed(dir: &tempfile::TempDir) -> Vec<(String, String, String, Option<String>, String)> {
    let conn = rusqlite::Connection::open(dir.path().join("context.db")).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT content, category, origin_category, origin_profile, level FROM memories ORDER BY id",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// What the module's `ctx_memory` answers `input` with: its reply, or the
/// refusal it hands back as a tool error.
async fn ctx_memory(module: &Module<Desk>, route: &Route, input: Value) -> String {
    match module.tool(route, "ctx_memory", input).await {
        Ok(reply) => reply,
        Err(crate::module::ModuleError::Tool(refusal)) => refusal,
        Err(other) => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn ctx_memory_files_a_desk_sessions_memories_under_the_desk_categories() {
    let (dir, module, route) = module(DOMAIN);
    let tool = |input: Value| ctx_memory(&module, &route, input);

    let saved = tool(json!({"action": "write", "category": "PEOPLE", "content": "Dana Reyes is the user's accountant."}))
        .await;
    assert!(saved.starts_with("Saved memory [ID:"), "{saved}");

    // A coding category is not one of this project's: the refusal names
    // the profile's three, in its order.
    let refused = tool(json!({"action": "write", "category": "ARCHITECTURE", "content": "The desk has two drawers."}))
        .await;
    assert_eq!(
        refused,
        "Error: \"ARCHITECTURE\" is not one of this project's memory categories (PEOPLE, COMMITMENTS, PLACES); memory was not saved."
    );

    // The profile files people at the project level only; commitments may
    // also be filed for the workspace.
    let level = tool(json!({"action": "write", "category": "PEOPLE", "level": "workspace", "content": "Sam is the user's brother."}))
        .await;
    assert_eq!(
        level,
        "Error: This session's memory profile does not allow PEOPLE memories at the workspace level."
    );
    let workspace = tool(json!({"action": "write", "category": "COMMITMENTS", "level": "workspace", "content": "The forms go to Dana by the end of the month."}))
        .await;
    assert!(
        workspace.starts_with("Saved workspace memory [ID:"),
        "{workspace}"
    );

    let desk = Some("@test/memory-desk".to_owned());
    assert_eq!(
        filed(&dir),
        [
            (
                "Dana Reyes is the user's accountant.".to_owned(),
                "test.desk:people".to_owned(),
                "PEOPLE".to_owned(),
                desk.clone(),
                "project".to_owned()
            ),
            (
                "The forms go to Dana by the end of the month.".to_owned(),
                "test.desk:commitments".to_owned(),
                "COMMITMENTS".to_owned(),
                desk,
                "workspace".to_owned()
            ),
        ]
    );
}

/// The desk profile is installed but serves only its own domain: a project
/// of a domain no installed profile serves writes nothing.
#[tokio::test]
async fn ctx_memory_in_a_domain_no_profile_serves_saves_nothing_and_says_why() {
    let (dir, module, route) = module("@test/domain-nobody-serves");
    let refused = ctx_memory(
        &module,
        &route,
        json!({"action": "write", "category": "PEOPLE", "content": "Dana Reyes is the user's accountant."}),
    )
    .await;
    assert_eq!(
        refused,
        "Error: This project's category has no memory pack on this computer; memory was not saved."
    );
    assert!(filed(&dir).is_empty());
}

/// A runner that answers the summarizer's first turn with a summary of
/// what it was sent, plus `facts`. It keeps each send's prompt and system
/// text.
struct Summarizer {
    runner: account_wait_send_tests::Client,
    facts: &'static str,
    prompts: Mutex<Vec<String>>,
    systems: Mutex<Vec<String>>,
}

impl RunnerClient for Summarizer {
    async fn read(
        &self,
        session: &SessionRef,
        request: ReadRequest,
    ) -> Result<ReadPage, ClientError> {
        self.runner.read(session, request).await
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        unreachable!()
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        unreachable!()
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!()
    }

    async fn send_child(&self, _: &Child, request: SendRequest) -> Result<SendReply, ClientError> {
        self.prompts
            .lock()
            .unwrap()
            .push(request.prompt.clone().unwrap_or_default());
        self.systems.lock().unwrap().push(
            request.runner_params["system"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        );
        let mut reply = SendReply::new(states::ACTIVE);
        reply.run_id = Some("run".into());
        Ok(reply)
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        let prompt = self
            .prompts
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default();
        let summary = mc_mock_runner::child::summarize(&prompt);
        // Anchor every fact to the first summary's messages.
        let first = summary
            .split_once("<compartment start=\"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(start, _)| start.to_owned())
            .unwrap();
        let facts = self.facts.replace("MESSAGES", &format!("{first}-{first}"));
        let xml = summary.replace("<meta>", &format!("{facts}\n<meta>"));
        let mut result = RunResult::new("run", states::COMPLETED);
        result.final_message = Some(FinalMessage {
            ordinal: 1,
            mid: "answer".into(),
            text: mc_mock_runner::child::turn_one_reply(&xml),
        });
        Ok(result)
    }
}

impl Router for Summarizer {
    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, routing::RouteError> {
        let route = RouteRef::new("test", "model");
        let runner = RunnerRef::new(
            request.runners.unwrap_or_default()[0].clone(),
            route.clone(),
        );
        Ok(SelectAnswer::new(
            "decision",
            route,
            runner,
            400_000,
            32_000,
            u64::MAX,
            "test",
        ))
    }

    async fn report(&self, request: ReportRequest) {
        self.runner.report(request).await;
    }
}

const REPLY_FACTS: &str = "<facts>
<PEOPLE>
* [at_compartment=1 messages=MESSAGES] Dana Reyes is the user's accountant.
</PEOPLE>
<ARCHITECTURE>
* [at_compartment=1 messages=MESSAGES] The desk has two drawers.
* [at_compartment=1 messages=MESSAGES] The lamp stands on the left.
</ARCHITECTURE>
</facts>";

/// What one summarizer run in German does for a session with `context`.
struct Run {
    /// The facts it admits, each with its tag.
    facts: Vec<(String, String)>,
    /// The fact blocks and the facts it dropped.
    dropped: (usize, usize),
    /// The language directive of the first turn's system text.
    directive: String,
}

async fn summarized(context: Option<crate::memory_profile::MemoryContext>) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let client = Summarizer {
        runner: account_wait_send_tests::Client::new(account_wait_send_tests::Answer::RefuseSend),
        facts: REPLY_FACTS,
        prompts: Mutex::new(Vec::new()),
        systems: Mutex::new(Vec::new()),
    };
    let mut job = account_wait_send_tests::job();
    job.project = Some(PROJECT.into());
    job.memory_enabled = true;
    job.auto_promote = true;
    job.language = Some("de".into());
    job.memory_context = context;
    let summarized = crate::summary::run::run(&client, Some(&db), &job)
        .await
        .expect("the run succeeds")
        .expect("the run has messages to summarize");
    let system = client.systems.lock().unwrap().last().cloned().unwrap();
    // The second turn builds its system text from the prompts the first
    // turn ran with, so it carries the same directive.
    let continuation = summarized
        .continuation
        .as_ref()
        .expect("memory on with a store calls for a second turn");
    assert_eq!(
        crate::summary::run::two_pass_system(
            &continuation.prompts.system,
            Some("de"),
            &continuation.prompts.categories,
        ),
        system
    );
    let directive = system
        .split_once("## Output language")
        .expect("a language directive")
        .1
        .to_owned();
    let validated = summarized.validated;
    Run {
        facts: validated
            .facts
            .iter()
            .map(|fact| (fact.category.clone(), fact.content.clone()))
            .collect(),
        dropped: (validated.dropped_fact_blocks, validated.dropped_facts),
        directive,
    }
}

#[tokio::test]
async fn the_summarizer_admits_a_desk_sessions_fact_blocks_and_drops_the_coding_ones() {
    let desk = summarized(Some(desk_tests::context())).await;
    assert_eq!(
        desk.facts,
        [(
            "PEOPLE".to_owned(),
            "Dana Reyes is the user's accountant.".to_owned()
        )]
    );
    assert_eq!(desk.dropped, (1, 2));
    // The language directive keeps the desk tags in English, and names no
    // coding tag.
    assert!(
        desk.directive.contains(
            "must remain English when used:\nPEOPLE, COMMITMENTS, PLACES;\ncausal_incident"
        ),
        "{}",
        desk.directive
    );
    for coding in Categories::bundled().facts() {
        assert!(
            !desk.directive.contains(&coding.tag),
            "{}: {}",
            coding.tag,
            desk.directive
        );
    }

    // The same reply in a coding session keeps the other block, and its
    // directive names the coding tags.
    let coding = summarized(None).await;
    assert_eq!(
        coding
            .facts
            .iter()
            .map(|(tag, _)| tag.as_str())
            .collect::<Vec<_>>(),
        ["ARCHITECTURE", "ARCHITECTURE"]
    );
    assert_eq!(coding.dropped, (1, 1));
    assert!(coding
        .directive
        .contains("must remain English when used:\nPROJECT_RULES, ARCHITECTURE, CONSTRAINTS, CONFIG_VALUES, NAMING;\n"));
}

/// The memory block of the summarizer's prompt shows a desk session's
/// memories in the profile's order, and leaves out a memory under a tag
/// the profile does not know.
#[test]
fn the_summarizers_memory_block_lists_the_desk_categories_in_the_profiles_order() {
    let prompts = SummaryPrompts::for_context(Some(&desk_tests::context())).unwrap();
    let memory = |id: i64, tag: &str| StoredMemory {
        id,
        project_path: PROJECT.into(),
        category: tag.into(),
        content: format!("A memory under {tag}."),
        importance: Some(50),
        status: "active".into(),
        ..StoredMemory::default()
    };
    let memories = [
        memory(1, "PLACES"),
        memory(2, "ARCHITECTURE"),
        memory(3, "COMMITMENTS"),
        memory(4, "PEOPLE"),
    ];
    let fitted = crate::summary::fit::fit(&crate::summary::fit::Input {
        session_id: "desk",
        chunk_start: 1,
        last_ordinal: 4,
        references: &[],
        memories: &memories,
        memory_enabled: true,
        anchored_facts: false,
        system_prompt: "",
        prompts: &prompts,
        windows: &[crate::summary::fit::Window {
            context_window: 200_000,
            counter: crate::count::Counter::for_model(None),
        }],
        output_cap: 1_000,
        requested_chunk_tokens: 10_000,
    })
    .unwrap();
    assert_eq!(
        fitted.project_memory,
        "<project-memory>\n<PEOPLE>\n- A memory under PEOPLE.\n</PEOPLE>\n<COMMITMENTS>\n- A memory under COMMITMENTS.\n</COMMITMENTS>\n<PLACES>\n- A memory under PLACES.\n</PLACES>\n</project-memory>"
    );
}

/// A commitment the second turn admits ends when the desk profile says; a
/// person never does.
#[test]
fn a_promoted_commitment_expires_when_the_desk_profile_says() {
    let authority = Authority::from_context(&desk_tests::context()).unwrap();
    assert_eq!(
        authority.categories,
        Categories::of_context(&desk_tests::context())
    );
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    let mut admit = |tag: &str, content: &str| -> (String, Option<i64>) {
        let key = format!("desk:{content}");
        let receipt = crate::summary::two_pass::applier::admit(
            &mut conn,
            &crate::summary::two_pass::applier::Admission {
                key: &key,
                operation: "new",
                project: PROJECT,
                category: tag,
                content,
                source_session: "s1",
                memory_enabled: true,
                auto_promote: true,
                conflict_target: None,
                fact_id: 1,
                reservation: None,
                authority: Some(&authority),
                owner: None,
                expires: None,
                line: None,
            },
        )
        .unwrap();
        assert_eq!(receipt.state, "applied", "{receipt:?}");
        conn.query_row(
            "SELECT category, expires_at FROM memories WHERE content = ?1",
            [content],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };
    let before = crate::memory_writes::now_ms();
    let (id, expires) = admit(
        "COMMITMENTS",
        "The forms go to Dana by the end of the month.",
    );
    let after = crate::memory_writes::now_ms();
    assert_eq!(id, "test.desk:commitments");
    let expires = expires.expect("a commitment ends");
    assert!(
        (before + COMMITMENT_TTL_MS..=after + COMMITMENT_TTL_MS).contains(&expires),
        "{expires}"
    );
    assert_eq!(
        admit("PEOPLE", "Dana Reyes is the user's accountant."),
        ("test.desk:people".to_owned(), None)
    );
}
