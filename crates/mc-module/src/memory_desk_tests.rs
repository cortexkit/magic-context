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
        if request["method"] == "context.session" {
            return session_reply(self.domain).map(|reply| Ok(serde_json::to_vec(&reply).unwrap()));
        }
        if request["method"] != "context.project" || self.domain == OFFLINE {
            return None;
        }
        let mut reply = desk_tests::project_reply(self.domain);
        reply["result"]["project_id"] = json!(PROJECT);
        if self.domain == REFUSED[2].1 || self.domain == REFUSED[3].1 {
            let blocked = self.domain == REFUSED[2].1;
            reply["result"]["project_pack"] = json!({
                "state":"set", "project_id":PROJECT, "dependencies":[], "local":false,
                "pack":{"name":"@example/desk", "version":"1.0.0", "manifest_sha256":"a".repeat(64),
                    "archive_sha256":"b".repeat(64), "publisher_fingerprint":"c".repeat(64)},
                "status":{"blocked":blocked,"state":if blocked { "revoked" } else { "available" }}
            });
        }
        Some(Ok(serde_json::to_vec(&reply).unwrap()))
    }
}

/// The four ways a session's memory pack can be refused: the state, a domain
/// no profile serves whose agent's pins give that state, and the sentence a
/// refused write starts with.
pub(crate) const REFUSED: [(&str, &str, &str); 4] = [
    (
        "unresolved",
        "@test/domain-refused-unresolved",
        "This project's category has no memory pack on this computer",
    ),
    (
        "conflict",
        "@test/domain-refused-conflict",
        "More than one memory pack claims this session",
    ),
    (
        "blocked",
        "@test/domain-refused-blocked",
        "This session's memory pack is blocked",
    ),
    (
        "unavailable",
        "@test/domain-refused-unavailable",
        "This session's memory pack is not on this computer",
    ),
];

/// The agent a refused session works for: its pins are what Entorhinal's
/// `context.session` answers.
const AGENT: &str = "agent_0000000000000002";
const OFFLINE: &str = "@test/domain-offline";

/// Entorhinal's recorded `context.session` reply for an agent pinned to a
/// pack, changed so that a project of one of the [`REFUSED`] domains gets
/// that refusal: no pin, two pins naming different packs, a revoked pin,
/// or a pin to a pack this computer doesn't have. `None` for any other
/// domain, as if the agent had no session context.
fn session_reply(domain: &str) -> Option<Value> {
    let state = REFUSED.iter().find(|(_, refused, _)| *refused == domain)?.0;
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-session.json"
    ))
    .unwrap();
    let mut reply = records
        .into_iter()
        .map(|record| record["reply"].clone())
        .find(|reply| {
            reply["result"]["pins"]
                .as_array()
                .is_some_and(|pins| !pins.is_empty())
                && reply["result"]["pins"][0]["status"].is_null()
        })
        .unwrap();
    let mut other = reply["result"]["pins"][0].clone();
    other["name"] = json!("@example/memory-other");
    match state {
        "unresolved" => reply["result"]["pins"] = json!([]),
        "conflict" => reply["result"]["pins"].as_array_mut().unwrap().push(other),
        "blocked" => {
            reply["result"]["pins"][0]["status"] = json!({"blocked": true, "state": "revoked"})
        }
        _ => {}
    }
    Some(reply)
}

/// The memory context Setup reads from Entorhinal for a session of `domain`
/// that works for [`AGENT`], as the module reads it.
pub(crate) async fn context_read_for(domain: &'static str) -> crate::memory_profile::MemoryContext {
    desk_tests::desk();
    crate::memory_context::read(
        &Desk { domain },
        &SessionRef::new("runner", "mock", "refused"),
        "/refused",
        Some(AGENT),
    )
    .await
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
        paying_agent: None,
        chat_scope: None,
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

/// A refused folder choice read through Entorhinal refuses a write with its
/// own sentence, even under a coding category the bundled fallback has.
#[tokio::test]
async fn ctx_memory_in_each_folder_refusal_saves_nothing_and_says_why() {
    for (state, domain, reason) in [REFUSED[0], REFUSED[2], REFUSED[3]] {
        let (dir, module, mut route) = module(domain);
        route.agent_id = Some(AGENT.into());
        let refused = ctx_memory(
            &module,
            &route,
            json!({"action": "write", "category": "ARCHITECTURE", "content": "The desk has two drawers."}),
        )
        .await;
        assert_eq!(
            refused,
            format!("Error: {reason}; memory was not saved."),
            "{state}"
        );
        assert!(filed(&dir).is_empty(), "{state}");
    }
}

/// A stored memory context from before the frozen tag-to-id lookup was
/// kept has no `category_ids`. When its pack choice was refused, a write
/// is still refused: it never falls back to the bundled coding categories.
#[tokio::test]
async fn a_stored_refused_context_without_its_id_lookup_still_saves_nothing() {
    for (state, domain, reason) in REFUSED {
        let mut context = context_read_for(domain).await;
        assert_eq!(context.profile.state, state);
        context.category_ids = None;
        let (dir, _, route) = module(domain);
        let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
        store.keep_memory_context(&route.session, context);
        assert_eq!(
            store
                .memory_context(&route.session)
                .map(|stored| stored.category_ids),
            Some(None),
            "{state}"
        );
        let module = Module::new(
            Desk { domain: OFFLINE },
            crate::pass::Settings::default(),
            Some(ContextDb::open(&dir.path().join("context.db")).unwrap()),
            Some(store),
        );
        let refused = ctx_memory(
            &module,
            &route,
            json!({"action": "write", "category": "ARCHITECTURE", "content": "The desk has two drawers."}),
        )
        .await;
        assert_eq!(
            refused,
            format!("Error: {reason}; memory was not saved."),
            "{state}"
        );
        assert!(filed(&dir).is_empty(), "{state}");
    }
}

#[tokio::test]
async fn a_fresh_folder_answer_replaces_a_stored_agent_pin_without_an_agent_route() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let (_, unavailable, _) = REFUSED[3];
    let mut previous = context_read_for(unavailable).await;
    previous.category_ids = None;
    let (_, domain, reason) = REFUSED[0];
    let (dir, _, route) = module(domain);
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    store.keep_memory_context(&route.session, previous);
    let writes = Arc::new(AtomicUsize::new(0));
    store.count_memory_context_writes(writes.clone());
    let module = Module::new(
        Desk { domain },
        crate::pass::Settings::default(),
        Some(ContextDb::open(&dir.path().join("context.db")).unwrap()),
        Some(store),
    );
    let input =
        json!({"action":"write","category":"ARCHITECTURE","content":"The desk has two drawers."});
    for _ in 0..2 {
        assert_eq!(
            ctx_memory(&module, &route, input.clone()).await,
            format!("Error: {reason}; memory was not saved.")
        );
    }
    assert_eq!(writes.load(Ordering::Relaxed), 1);
    let saved = crate::store::Store::open(&dir.path().join("sessions.db"))
        .unwrap()
        .memory_context(&route.session)
        .unwrap();
    assert_eq!(saved.profile.state, "unresolved");
    assert!(saved.profile.pin.is_none());
    assert!(filed(&dir).is_empty());
}

/// A module whose session `route` has `context` stored as its memory
/// context, as a session set up by an earlier run of the module has.
fn module_with_stored(
    dir: &tempfile::TempDir,
    route: &Route,
    context: crate::memory_profile::MemoryContext,
) -> Module<Desk> {
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    store.keep_memory_context(&route.session, context);
    Module::new(
        Desk { domain: OFFLINE },
        crate::pass::Settings::default(),
        Some(ContextDb::open(&dir.path().join("context.db")).unwrap()),
        Some(store),
    )
}

/// A stored desk context whose pack can't be written with here (its lookup
/// is partial or missing, or the pack it names is gone) refuses a write as a
/// pack that is not on this computer, under a desk category and under a
/// coding one alike. Its prompts render from the desk pack while that pack
/// loads, and from the bundled coding pack once it is gone; neither lets a
/// write through.
#[tokio::test]
async fn a_stored_context_whose_pack_cant_be_written_with_saves_nothing() {
    for (shape, context) in desk_tests::unwritable_contexts() {
        let (dir, _, route) = module(DOMAIN);
        let module = module_with_stored(&dir, &route, context);
        for category in ["PEOPLE", "ARCHITECTURE"] {
            let refused = ctx_memory(
                &module,
                &route,
                json!({"action": "write", "category": category, "content": "Dana keeps the ledger."}),
            )
            .await;
            assert_eq!(
                refused,
                "Error: This session's memory pack is not on this computer; memory was not saved.",
                "{shape} {category}"
            );
        }
        assert!(filed(&dir).is_empty(), "{shape}");
    }
}

/// A coding session's context stored by an older build keeps writing as it
/// always did: one naming the coding pack at the version and digest of its
/// time, and one stored without the tag-to-id lookup. The bundled coding
/// pack is always on this computer, at the version this build ships, and
/// the new row is filed under the id its categories give. The row records
/// the writer it always recorded: the pack the stored context names, at the
/// version and digest it names, or no writer for a context without the
/// lookup.
#[tokio::test]
async fn a_coding_context_stored_by_an_older_build_still_saves() {
    let mut answer = desk_tests::project_reply("@cortexkit/domain-software");
    let coding = crate::memory_profile::resolve(
        &crate::memory_context::ContextAnswer::Answer(
            serde_json::from_value(answer["result"].take()).unwrap(),
        ),
        &crate::memory_context::ContextAnswer::NotAnswering,
        &[],
    );
    let older_digest = "f".repeat(64);
    let mut older_pack = coding.clone();
    older_pack.profile.version = Some("1.0.0".into());
    older_pack.profile.digest = Some(older_digest.clone());
    let mut no_lookup = coding;
    no_lookup.category_ids = None;
    let recorded = Some((
        "@cortexkit/memory-swe".to_owned(),
        "1.0.0".to_owned(),
        older_digest,
    ));
    for (shape, context, recorded) in [
        ("older pack", older_pack, recorded),
        ("no lookup", no_lookup, None),
    ] {
        let (dir, _, route) = module(DOMAIN);
        let module = module_with_stored(&dir, &route, context);
        let saved = ctx_memory(
            &module,
            &route,
            json!({"action": "write", "category": "ARCHITECTURE", "content": "The head is rendered once per fold."}),
        )
        .await;
        assert!(saved.starts_with("Saved memory [ID:"), "{shape}: {saved}");
        let conn = rusqlite::Connection::open(dir.path().join("context.db")).unwrap();
        let row: (String, Option<(String, String, String)>) = conn
            .query_row(
                "SELECT category, origin_profile, origin_profile_version, origin_profile_digest FROM memories",
                [],
                |row| {
                    let name: Option<String> = row.get(1)?;
                    let writer = match name {
                        Some(name) => Some((name, row.get(2)?, row.get(3)?)),
                        None => None,
                    };
                    Ok((row.get(0)?, writer))
                },
            )
            .unwrap();
        assert_eq!(row, ("swe:architecture".to_owned(), recorded), "{shape}");
    }
}

/// Run a first turn for `job` whose reply also carries a fact block and an
/// observation about the person, whatever the request asked for.
pub(crate) async fn first_turn_with_observation(
    db: &ContextDb,
    job: &crate::summary::run::Request,
) -> crate::summary::run::Summarized {
    first_turn_with_observation_and_prompt(db, job).await.0
}

/// As [`first_turn_with_observation`], with the prompt the turn was sent.
pub(crate) async fn first_turn_with_observation_and_prompt(
    db: &ContextDb,
    job: &crate::summary::run::Request,
) -> (crate::summary::run::Summarized, String) {
    let client = Summarizer {
        runner: account_wait_send_tests::Client::new(account_wait_send_tests::Answer::RefuseSend),
        facts: "<facts><ARCHITECTURE>\n* [at_compartment=1 messages=MESSAGES] The desk has two drawers.\n</ARCHITECTURE></facts>\n<user_observations><COMMUNICATION>\n* (origin_compartment=1) The person asks for progress every Friday.\n</COMMUNICATION></user_observations>",
        prompts: Mutex::new(Vec::new()),
        systems: Mutex::new(Vec::new()),
    };
    let summarized = crate::summary::run::run(&client, Some(db), job)
        .await
        .expect("the run succeeds")
        .expect("the run has messages to summarize");
    let prompt = client.prompts.lock().unwrap().last().cloned().unwrap();
    (summarized, prompt)
}

/// Run a first turn for `job` whose reply carries, besides its summary, a
/// fact block, an observation about the person, a primer candidate and an
/// event, whatever the request asked for.
pub(crate) async fn first_turn_with_every_side_channel(
    db: &ContextDb,
    job: &crate::summary::run::Request,
) -> crate::summary::run::Summarized {
    let client = Summarizer {
        runner: account_wait_send_tests::Client::new(account_wait_send_tests::Answer::RefuseSend),
        facts: "<facts><ARCHITECTURE>\n* [at_compartment=1 messages=MESSAGES] The desk has two drawers.\n</ARCHITECTURE></facts>\n<user_observations><COMMUNICATION>\n* (origin_compartment=1) The person asks for progress every Friday.\n</COMMUNICATION></user_observations>\n<primer_candidates><primer at_compartment=\"1\">Which ledger revisions get signed before shipping?</primer></primer_candidates>\n<events><trajectory_correction at_compartment=\"1\"><summary>The owner corrected the ledger workflow.</summary></trajectory_correction></events>",
        prompts: Mutex::new(Vec::new()),
        systems: Mutex::new(Vec::new()),
    };
    crate::summary::run::run(&client, Some(db), job)
        .await
        .expect("the run succeeds")
        .expect("the run has messages to summarize")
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
        user_observations_requested: false,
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

/// Each memory's tag, level, creation time and end, in id order.
fn ends(dir: &tempfile::TempDir) -> Vec<(String, String, i64, Option<i64>)> {
    let conn = rusqlite::Connection::open(dir.path().join("context.db")).unwrap();
    let mut statement = conn
        .prepare("SELECT origin_category, level, created_at, expires_at FROM memories ORDER BY id")
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// A memory the agent saves ends when its category in the desk profile
/// says, at either level: a commitment two weeks after it is written, a
/// person never.
#[tokio::test]
async fn ctx_memory_saves_end_when_their_category_says() {
    let (dir, module, route) = module(DOMAIN);
    for input in [
        json!({"action": "write", "category": "COMMITMENTS", "content": "The council deadline is Friday."}),
        json!({"action": "write", "category": "COMMITMENTS", "level": "workspace", "content": "The forms go to Dana by the end of the month."}),
        json!({"action": "write", "category": "PEOPLE", "content": "Dana Reyes is the user's accountant."}),
    ] {
        let saved = ctx_memory(&module, &route, input).await;
        assert!(saved.starts_with("Saved"), "{saved}");
    }
    let rows = ends(&dir);
    let commitment = |at: usize, level: &str| {
        let (tag, filed, created, expires) = &rows[at];
        assert_eq!((tag.as_str(), filed.as_str()), ("COMMITMENTS", level));
        assert_eq!(*expires, Some(created + COMMITMENT_TTL_MS));
    };
    commitment(0, "project");
    commitment(1, "workspace");
    assert_eq!((rows[2].0.as_str(), rows[2].3), ("PEOPLE", None));
}

/// An agent's merge replaces its sources: the memory it leaves ends with the
/// last of them, and never when one of them never ends. That holds for a new
/// memory and for a source that already holds the merged text and stays.
#[tokio::test]
async fn an_agents_merge_ends_with_the_last_of_its_sources() {
    let merged = |ends: [Option<i64>; 2], keep: bool| async move {
        let (dir, module, route) = module(DOMAIN);
        let texts = ["The forms go to Dana.", "The forms go by Friday."];
        for text in texts {
            let saved = ctx_memory(
                &module,
                &route,
                json!({"action": "write", "category": "COMMITMENTS", "content": text}),
            )
            .await;
            assert!(saved.starts_with("Saved"), "{saved}");
        }
        let conn = crate::sqlite_checkpoint::open_context(
            &dir.path().join("context.db"),
            Default::default(),
        )
        .unwrap();
        for (id, end) in [1, 2].into_iter().zip(ends) {
            conn.execute(
                "UPDATE memories SET expires_at = ?2 WHERE id = ?1",
                rusqlite::params![id, end],
            )
            .unwrap();
        }
        let content = if keep {
            texts[0]
        } else {
            "The forms go to Dana by Friday."
        };
        let reply = ctx_memory(
            &module,
            &route,
            json!({"action": "merge", "ids": [1, 2], "content": content}),
        )
        .await;
        assert!(reply.starts_with("Merged"), "{reply}");
        let survivor: i64 = conn
            .query_row(
                "SELECT superseded_by_memory_id FROM memories WHERE id = 2",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let end: Option<i64> = conn
            .query_row(
                "SELECT expires_at FROM memories WHERE id = ?1",
                [survivor],
                |row| row.get(0),
            )
            .unwrap();
        (survivor, end)
    };
    let (later, sooner) = (4_000_000_000_000, 3_000_000_000_000);
    assert_eq!(
        merged([Some(sooner), Some(later)], false).await,
        (3, Some(later))
    );
    assert_eq!(merged([Some(sooner), None], false).await, (3, None));
    // The first source holds the merged text and survives.
    assert_eq!(
        merged([Some(sooner), Some(later)], true).await,
        (1, Some(later))
    );
    assert_eq!(merged([Some(sooner), None], true).await, (1, None));
}

/// A merge that names no category replaces its sources where they were
/// filed, even under the legacy `mc:unmapped` id the store upgrade gives a
/// row it could not place: a replacement is not a newly authored memory, so
/// it takes no id from the session's categories. Such a row keeps that id
/// until an update or a merge names a category for it.
#[tokio::test]
async fn a_merge_without_a_category_keeps_its_sources_unmapped_id() {
    let (dir, module, route) = module("@cortexkit/domain-software");
    for text in [
        "Use one approval for fixes.",
        "Use two approvals for releases.",
    ] {
        let saved = ctx_memory(
            &module,
            &route,
            json!({"action": "write", "category": "ARCHITECTURE", "content": text}),
        )
        .await;
        assert!(saved.starts_with("Saved memory"), "{saved}");
    }
    let conn = crate::sqlite_checkpoint::open_context(
        &dir.path().join("context.db"),
        rusqlite::OpenFlags::default(),
    )
    .unwrap();
    conn.execute(
        "UPDATE memories SET category = 'mc:unmapped', origin_category = 'OLD_UNRECOGNIZED_TAG'",
        [],
    )
    .unwrap();
    let reply = ctx_memory(
        &module,
        &route,
        json!({"action": "merge", "ids": [1, 2], "content": "Approvals vary between fixes and releases."}),
    )
    .await;
    let merged: (String, String) = conn
        .query_row(
            "SELECT category, origin_category FROM memories WHERE id = 3",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap_or_else(|error| panic!("{reply}: {error}"));
    assert_eq!(
        merged,
        ("mc:unmapped".into(), "OLD_UNRECOGNIZED_TAG".into()),
        "{reply}"
    );
}
