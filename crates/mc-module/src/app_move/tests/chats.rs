use cortexkit_role_compaction::part::{Part, PartBody, ToolPart, ToolStatus};
use cortexkit_role_compaction::read::{
    Cursor, Entry, Head, ReadPage, ReadRequest, Role, Select, SessionRef,
};
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
use cortexkit_role_compaction::view::{
    AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest, EditOp, View,
};
use cortexkit_role_llm_runner::{
    run::{RunResult, RunResultRequest},
    send::{SendReply, SendRequest},
};

use crate::client::{Child, RunnerClient};
use crate::route::Route;
use crate::session::Session;

use super::*;

mod missing_guards;
#[path = "moved_personal.rs"]
mod moved_personal;
mod replacement_guards;

macro_rules! recorded {
    ($name:literal) => {
        include_bytes!(concat!("../../../testdata/own-chat-list-v1/", $name))
    };
}

fn summary(
    old: &Connection,
    app: &str,
    chat: &str,
    seq: i64,
    start: (i64, &str),
    end: (i64, &str),
    body: &str,
) {
    old.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,p2,p3,p4,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,'Colour choices',?8,?8,'A short recap','Brief','Tiny',?3)",
        params![chat,app,seq,start.0,end.0,start.1,end.1,body]).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn tag(
    old: &Connection,
    app: &str,
    chat: &str,
    number: i64,
    part_type: &str,
    mid: &str,
    tool_owner: Option<&str>,
    status: &str,
    drop_mode: Option<&str>,
) {
    old.execute("INSERT INTO tags(harness,session_id,tag_number,type,message_id,tool_owner_message_id,status,drop_mode) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![app,chat,number,part_type,mid,tool_owner,status,drop_mode]).unwrap();
}

#[derive(Default)]
struct SetupProbe {
    entries: Vec<Entry>,
    first_allowed: u64,
    views: Mutex<Vec<View>>,
    refusals: usize,
}

impl RunnerClient for SetupProbe {
    async fn read(&self, _: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        let rows: Vec<_> = match request.select {
            Select::After {
                after_ordinal,
                limit,
                ..
            } => {
                let after = after_ordinal.unwrap_or_default();
                assert!(
                    after + 1 >= self.first_allowed,
                    "read before cut: after {after}"
                );
                self.entries
                    .iter()
                    .filter(|row| row.ordinal > after)
                    .take(limit.unwrap_or(u64::MAX) as usize)
                    .cloned()
                    .collect()
            }
            Select::Mids { mids, .. } => self
                .entries
                .iter()
                .filter(|row| mids.contains(&row.mid))
                .cloned()
                .collect(),
            _ => panic!("unexpected Setup selector"),
        };
        assert!(rows.iter().all(|row| row.ordinal >= self.first_allowed));
        let mut head = Head::new();
        head.newest = self.entries.last().map(cursor);
        Ok(ReadPage::new(rows, head))
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        request: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        let mut views = self.views.lock().unwrap();
        views.push(request.view);
        if views.len() <= self.refusals {
            Ok(ApplyViewAnswer::Refused {
                refusal: cortexkit_role_compaction::view::ViewRefusal::UnsupportedEdit { index: 0 },
            })
        } else {
            Ok(ApplyViewAnswer::Accepted)
        }
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        Ok(AppliedViewAnswer::new())
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        panic!("a copied chat should not ask for a new summary at Setup")
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        panic!("a copied chat should not ask for a new summary at Setup")
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        unreachable!()
    }
}

fn cursor(entry: &Entry) -> Cursor {
    Cursor::new(entry.ordinal, entry.mid.clone(), entry.digest.clone())
}

fn entry(ordinal: u64, mid: &str, parts: Vec<Part>) -> Entry {
    let role = if ordinal.is_multiple_of(2) {
        Role::Assistant
    } else {
        Role::User
    };
    Entry::new(ordinal, mid, role, ordinal, parts)
}

fn text(id: &str, number: u64) -> Part {
    Part::new(
        id,
        PartBody::Text {
            text: "A synthetic message".into(),
        },
    )
    .with_tag(number)
}

async fn setup(f: &Fixture, key: SessionRef, probe: &SetupProbe, window: u64) -> Session {
    let route = Route {
        session: key.clone(),
        project: None,
        agent_id: None,
        paying_agent: None,
        workdir: None,
        // The app opens every chat with the personal mark; without it the
        // chat would count as an agent's, and its prepared view is dropped.
        chat_scope: Some(Arc::new(crate::route::ChatScope::personal_before_setup(
            None,
        ))),
    };
    let mut setup = SetupRequest::new(
        "head",
        ModelRef::new("test", "window"),
        window,
        512,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    );
    setup.view_in_setup = Some(true);
    setup.newest = probe.entries.last().map(cursor);
    let features = crate::preset::features("head").unwrap();
    let settings = crate::config::pass_settings::Settings::default();
    let mut session = Session::new(&route, &setup, features, Some(f.db.clone()));
    session.take_summaries(f.db.readable_summaries(&key.harness, &key.session).unwrap());
    session.restore(f.store.read_state(&key).unwrap().unwrap());
    session
        .setup(probe, &settings, &route, &setup, features)
        .await;
    session
}

fn recorded_call(
    app: &str,
    method: &str,
    params: &Value,
    sealed: &lists::SealedList,
) -> Result<Vec<u8>, ClientError> {
    if method == personal::CHAT_LIST {
        let (request, reply): (&[u8], &[u8]) = if app == "pi" {
            (
                recorded!("pi.first.request.json"),
                recorded!("pi.first.reply.json"),
            )
        } else {
            (
                recorded!("opencode2.first.request.json"),
                recorded!("opencode2.first.reply.json"),
            )
        };
        let checked: Value = serde_json::from_slice(request).unwrap();
        for field in ["session", "harness"] {
            assert_eq!(params["source"][field], checked["params"]["source"][field]);
        }
        assert!(params["source"]["location"].is_string());
        for field in ["parts_from", "tag_floor"] {
            assert_eq!(params[field], checked["params"][field]);
        }
        if app == "pi" {
            sealed.use_recorded(reply, recorded!("pi.first.list.json"));
        }
        return Ok(reply.to_vec());
    }
    if app == "opencode2" && method == crate::harness_switch::list::LIST_PAGE {
        let (request, reply): (&[u8], &[u8]) = if params["offset"] == 0 {
            (
                recorded!("opencode2.page-1.request.json"),
                recorded!("opencode2.page-1.reply.json"),
            )
        } else {
            (
                recorded!("opencode2.page-2.request.json"),
                recorded!("opencode2.page-2.reply.json"),
            )
        };
        let expected: Value = serde_json::from_slice(request).unwrap();
        assert_eq!(expected["params"]["list_id"], params["list_id"]);
        assert_eq!(expected["params"]["offset"], params["offset"]);
        assert!(expected["params"]["limit"].as_u64() <= params["limit"].as_u64());
        return Ok(reply.to_vec());
    }
    sealed.answer(method, params, |_, _| unreachable!())
}

fn recorded_entries(body: &[u8]) -> Vec<Entry> {
    let (list, _) = crate::import::list::parse_personal(body).unwrap();
    list.messages
        .into_iter()
        .map(|message| {
            let parts = message
                .parts
                .into_iter()
                .enumerate()
                .map(|(i, part)| {
                    let body = match part.kind.as_str() {
                        "reasoning" => PartBody::Reasoning {
                            text: None,
                            text_bytes: None,
                        },
                        "tool_call" => PartBody::Tool(
                            ToolPart::new(
                                part.call_id.unwrap(),
                                "read",
                                json!({}),
                                ToolStatus::Completed,
                            )
                            .with_output_bytes(50),
                        ),
                        _ => PartBody::Text {
                            text: "A synthetic message".into(),
                        },
                    };
                    let mut raw = Part::new(part.edit_id.unwrap(), body);
                    if let Some(digest) = part.digest {
                        raw.digest = digest;
                    }
                    if let Some(number) = message.numbers.iter().find(|number| number.part == i) {
                        raw = raw.with_tag(number.number);
                    }
                    raw
                })
                .collect();
            entry(message.entry.unwrap(), &message.mid, parts)
        })
        .collect()
}

#[tokio::test]
async fn recorded_lists_replay_second_look_receipts_and_page_refusals() {
    let f = Fixture::new();
    for (request, reply, list) in [
        (
            recorded!("opencode2.again-unchanged.request.json").as_slice(),
            recorded!("opencode2.again-unchanged.reply.json").as_slice(),
            None,
        ),
        (
            recorded!("opencode2.again-changed.request.json").as_slice(),
            recorded!("opencode2.again-changed.reply.json").as_slice(),
            Some(recorded!("opencode2.again-changed.list.json").as_slice()),
        ),
    ] {
        let expected = serde_json::from_slice::<Value>(request).unwrap()["params"].clone();
        responder(&f, move |sealed, method, params| {
            if method == personal::CHAT_LIST {
                assert_eq!(params, &expected);
                if let Some(list) = list {
                    sealed.use_recorded(reply, list);
                }
                return Ok(reply.to_vec());
            }
            sealed.answer(method, params, |_, _| unreachable!())
        });
        let request: Value = serde_json::from_slice(request).unwrap();
        let params = &request["params"];
        let app = &params["source"];
        let source = personal::Source {
            harness: app["harness"].as_str().unwrap(),
            session: app["session"].as_str().unwrap(),
            location: app["location"].as_str(),
        };
        let from = params["parts_from"].as_str();
        let answer = personal::request(
            f.fake.as_ref(),
            &source,
            params["tag_floor"].as_u64().unwrap(),
            from,
            params["known_version"].as_str(),
        )
        .await
        .unwrap();
        match (list, answer) {
            (None, personal::Answer::Unchanged) => (),
            (Some(recorded_list), personal::Answer::Listed(listed)) => {
                let (list, prefix) = personal::read(f.fake.as_ref(), &listed, from)
                    .await
                    .unwrap();
                let raw: Value = serde_json::from_slice(recorded_list).unwrap();
                assert_eq!(list.messages.len(), 8);
                assert_eq!(prefix, Some((4, raw["numbers_before"].as_u64().unwrap())));
                let refused = serde_json::from_slice::<Vec<Value>>(recorded!("refusals.json"))
                    .unwrap()
                    .pop()
                    .unwrap();
                responder(&f, move |_, method, _| {
                    assert_eq!(method, refused["method"]);
                    Err(ClientError::refused(
                        refused["reply"]["code"].as_str().unwrap(),
                        "Fixture list was released",
                    ))
                });
                let refused = personal::read(f.fake.as_ref(), &listed, from)
                    .await
                    .unwrap_err();
                assert_eq!(refused.code, "list_gone");
            }
            _ => panic!("a versioned receipt took the wrong path"),
        }
    }
}

#[tokio::test]
async fn recorded_lists_replay_both_apps_and_renders_the_prepared_head_for_the_setup_window() {
    for (app, request, reply, list) in [
        (
            "opencode2",
            recorded!("opencode2.first.request.json").as_slice(),
            recorded!("opencode2.first.reply.json").as_slice(),
            recorded!("opencode2.first.list.json").as_slice(),
        ),
        (
            "pi",
            recorded!("pi.first.request.json").as_slice(),
            recorded!("pi.first.reply.json").as_slice(),
            recorded!("pi.first.list.json").as_slice(),
        ),
    ] {
        let req: Value = serde_json::from_slice(request).unwrap();
        let reply: Value = serde_json::from_slice(reply).unwrap();
        let source = req["params"]["source"]["session"].as_str().unwrap();
        let target = reply["result"]["session"].as_str().unwrap();
        let entries = recorded_entries(list);
        let (first, cut, tail) = (&entries[0].mid, &entries[4].mid, &entries[5].mid);
        // What the chat's newest answer holds differs between the two apps.
        let raw: Value = serde_json::from_slice(list).unwrap();
        let answer = &raw["messages"][5];
        let (parts, numbers) = (
            answer["parts"].as_array().unwrap(),
            answer["numbers"].as_array().unwrap(),
        );
        let part_of = |kind: &str| parts.iter().position(|part| part["kind"] == kind);
        let edit_id = |part: usize| parts[part]["edit_id"].as_str().unwrap().to_owned();
        let number_of = |part: usize| {
            numbers
                .iter()
                .find(|number| number["part"] == part)
                .unwrap()["number"]
                .as_u64()
                .unwrap()
        };
        let text = part_of("text").unwrap();
        let call = part_of("tool_call");
        let f = Fixture::new();
        let old = f.legacy();
        let folder = f.folder("colours");
        f.bind(&old, app, source, &folder, &directory_key(&folder));
        summary(
            &old,
            app,
            source,
            1,
            (1, first),
            (5, cut),
            &"FULL COLOUR DETAIL ".repeat(900),
        );
        tag(
            &old,
            app,
            source,
            4820,
            "text",
            &format!("{first}:p0"),
            None,
            "dropped",
            Some("full"),
        );
        // The highest old number is the floor that the recorded call names.
        let highest = req["params"]["tag_floor"].as_i64().unwrap();
        if let Some(call) = call {
            tag(
                &old,
                app,
                source,
                highest,
                "tool",
                parts[call]["call_id"].as_str().unwrap(),
                Some(tail),
                "dropped",
                Some("skeleton_real"),
            );
        } else {
            let summarized = &entries[1].mid;
            tag(
                &old,
                app,
                source,
                highest,
                "text",
                &format!("{summarized}:p0"),
                None,
                "active",
                None,
            );
        }
        // Pi counted only a message's texts, OpenCode every part of it.
        let text_index = if app == "pi" { 0 } else { text };
        tag(
            &old,
            app,
            source,
            4800,
            "text",
            &format!("{tail}:p{text_index}"),
            None,
            "active",
            None,
        );
        old.execute("INSERT INTO pending_ops(session_id,harness,tag_id,operation) VALUES (?1,?2,4800,'drop')", params![source,app]).unwrap();
        for status in ["active", "dismissed"] {
            old.execute("INSERT INTO notes(session_id,harness,type,status,content,created_at,updated_at,anchor_ordinal) VALUES (?1,?2,'session',?3,'Remember the colours',1,1,6)", params![source,app,status]).unwrap();
        }
        old.execute("UPDATE notes SET anchor_ordinal=1,anchor_block_id=?1 WHERE session_id=?2 AND status='dismissed'",
            params![format!("{first}#0"), source]).unwrap();
        drop(old);
        let sealed = lists::SealedList::default();
        *f.fake.personal.lock().unwrap() = Some(Arc::new(move |method, params| {
            recorded_call(app, method, params, &sealed)
        }));
        let engine = f.engine();
        start(&engine).await;
        let result = run(&engine).await;
        assert_eq!(result["state"], "ready", "{app}: {result}");
        assert_eq!(tally(&result, "summary"), (1, 1, 0));
        assert_eq!(tally(&result, "note"), (1, 1, 0));
        assert_eq!(tally(&result, "dismissed_note"), (1, 1, 0));
        assert_eq!(result["chats"], json!({"done":1,"total":1}));
        let read = entries.len() + 5;
        assert_eq!(result["messages"], json!({"done":read,"total":read}));
        let kept: Vec<_> = std::iter::once(text).chain(call).map(number_of).collect();
        for number in &kept {
            assert_eq!(
                count(
                    &f.dest(),
                    &format!("SELECT count(*) FROM tags WHERE tag_number = {number}")
                ),
                1,
                "{app}: {number}"
            );
        }
        assert_eq!(
            count(
                &f.dest(),
                &format!(
                    "SELECT count(*) FROM tags WHERE tag_number <= {}",
                    raw["numbers_before"]
                )
            ),
            0
        );
        assert_eq!(
            count(
                &f.dest(),
                "SELECT count(*) FROM notes WHERE project_path IS NULL AND (anchor_ordinal=6 OR (anchor_ordinal=1 AND anchor_block_id IS NULL))"
            ),
            2
        );
        assert_eq!(count(&f.dest(), "SELECT count(*) FROM session_projects"), 0);
        assert_eq!(count(&f.dest(), "SELECT json_extract(saved_result, '$.tags_unresolved') FROM app_move_units WHERE kind='chat'"), 0);
        assert_eq!(count(&f.dest(), "SELECT json_extract(saved_result, '$.tag_checkpoint') FROM app_move_units WHERE kind='chat'"), reply["result"]["tag_highest"].as_i64().unwrap());
        let key = SessionRef::new(personal::RUNNER, app, target);
        let state = f.store.read_state(&key).unwrap().unwrap();
        assert!(state.baseline.is_none());
        assert_eq!(state.cut, Some(5));
        assert_eq!(state.move_floor.as_ref().unwrap().mid, *cut);
        for window in [4_096, 100_000] {
            let probe = SetupProbe {
                entries: entries.clone(),
                first_allowed: 5,
                ..Default::default()
            };
            let session = setup(&f, key.clone(), &probe, window).await;
            let views = probe.views.lock().unwrap();
            assert_eq!(views.len(), 1, "{app}/{window}");
            let ops: Vec<_> = views[0].edits.iter().map(|edit| &edit.op).collect();
            assert!(ops
                .iter()
                .any(|op| matches!(op, EditOp::Cut { through } if through == cut)));
            let dropped = |part: usize| {
                let id = edit_id(part);
                ops.iter().any(|op| matches!(op, EditOp::Drop { mid, part: Some(part) } if mid == tail && *part == id))
            };
            assert!(dropped(text), "{app}: the queued drop");
            for (part, listed) in parts.iter().enumerate() {
                if listed["signed"] == true {
                    assert!(dropped(part), "{app}: signed thinking behind a new head");
                }
            }
            if let Some(call) = call {
                let (id, body) = (
                    edit_id(call),
                    format!("[dropped \u{a7}{}\u{a7}]", number_of(call)),
                );
                assert!(ops.iter().any(|op| matches!(op, EditOp::Replace { mid, part, value, .. } if mid == tail && *part == id && *value == json!(body))));
            }
            assert_eq!(
                format!("{ops:?}").contains("FULL COLOUR DETAIL"),
                window == 100_000,
                "{app}/{window}"
            );
            assert!(session.durable().prepared_view.is_none());
        }
    }
}

fn one_chat(f: &Fixture) -> (Connection, PathBuf) {
    let old = f.legacy();
    let folder = f.folder("sample");
    f.bind(
        &old,
        "opencode2",
        "sample",
        &folder,
        &directory_key(&folder),
    );
    (old, folder)
}

#[tokio::test]
async fn second_look_brings_summary_edited_in_place() {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    summary(
        &old,
        "opencode2",
        "sample",
        1,
        (1, "m1"),
        (1, "m1"),
        "Original summary",
    );
    drop(old);
    responder(&f, move |lists, method, params| {
        lists.answer(method, params, |_, _| {
            (folder.to_string_lossy().into(), numbered(3))
        })
    });
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");
    let old = Connection::open(&f.old).unwrap();
    old.execute(
        "UPDATE compartments SET p1='Corrected tier' WHERE session_id='sample'",
        [],
    )
    .unwrap();
    drop(old);

    ask(&engine, "look_again").await;
    let completed = run(&engine).await;
    assert_eq!(completed["state"], "ready", "{completed}");
    assert_eq!(tally(&completed, "summary"), (1, 1, 0));
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM compartments WHERE p1='Corrected tier'"
        ),
        1,
        "the account says the summary was moved but the corrected text never arrived"
    );
}

#[tokio::test]
async fn copied_counts_do_not_close_a_chat_account_when_a_destination_row_is_missing() {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    summary(
        &old,
        "opencode2",
        "sample",
        1,
        (1, "m1"),
        (1, "m1"),
        "Summary in the account",
    );
    drop(old);
    responder(&f, move |lists, method, params| {
        lists.answer(method, params, |_, _| {
            (folder.to_string_lossy().into(), numbered(2))
        })
    });
    let engine = f.engine();
    start(&engine).await;
    advance_to(&f, &engine, "checking").await;
    assert_eq!(count(&f.dest(), "SELECT json_extract(saved_result, '$.summaries') FROM app_move_units WHERE kind='chat'"), 1);
    f.dest()
        .execute(
            "DELETE FROM compartments WHERE session_id='own-opencode2-sample'",
            [],
        )
        .unwrap();
    let failed = run(&engine).await;
    assert_eq!(failed["state"], "failed", "{failed}");
    assert_eq!(failed["problem"]["code"], "account_open");
    assert_eq!(tally(&failed, "summary"), (1, 0, 0));
}

#[tokio::test]
async fn not_on_path_uses_one_older_summary_then_falls_back_to_all_parts_after_five_older_ends() {
    for (available, expected, stored) in [
        (5, vec!["m6", "m5"], 5),
        (0, vec!["m6", "m5", "m4", "m3", "m2", "m1", "whole"], 0),
    ] {
        let f = Fixture::new();
        let (old, folder) = one_chat(&f);
        for i in 1..=6 {
            let mid = format!("m{i}");
            summary(
                &old,
                "opencode2",
                "sample",
                i,
                (i, &mid),
                (i, &mid),
                "A synthetic summary",
            );
        }
        drop(old);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let observed = asked.clone();
        responder(&f, move |lists, method, params| {
            if method == personal::CHAT_LIST {
                observed
                    .lock()
                    .unwrap()
                    .push(params["parts_from"].as_str().unwrap_or("whole").to_owned());
            }
            lists.answer(method, params, |_, _| {
                (folder.to_string_lossy().into(), numbered(available))
            })
        });
        let engine = f.engine();
        start(&engine).await;
        let ready = run(&engine).await;
        assert_eq!(ready["state"], "ready", "{ready}");
        assert_eq!(tally(&ready, "summary"), (6, stored, 6 - stored));
        assert_eq!(*asked.lock().unwrap(), expected);
    }
}

#[tokio::test]
async fn a_refusal_leaves_only_its_chat_and_transient_failures_are_retried() {
    let f = Fixture::new();
    let old = f.legacy();
    let folder = f.folder("refusals");
    let expected = [
        ("already_open", "already_open", ""),
        ("not_in_app", "not_in_app", ""),
        ("unsupported", "cannot_read", "unproven_version"),
        ("source_changed", "cannot_read", "source_changed"),
        ("invalid", "cannot_read", "list_mismatch"),
    ];
    for source in expected.iter().map(|(source, _, _)| *source).chain([
        "busy",
        "not_ready",
        "transient",
        "personal_chat_unavailable",
        "absent_service",
        "good",
    ]) {
        f.bind(&old, "opencode2", source, &folder, &directory_key(&folder));
        summary(
            &old,
            "opencode2",
            source,
            1,
            (1, "m1"),
            (1, "m1"),
            "Summary survives only for a good chat",
        );
        old.execute("INSERT INTO notes(session_id,harness,type,content,created_at,updated_at) VALUES (?1,'opencode2','session','Note',1,1)", [source]).unwrap();
    }
    drop(old);
    let attempts = Arc::new(Mutex::new(BTreeMap::new()));
    let calls = attempts.clone();
    responder(&f, move |lists, method, params| {
        if method == personal::CHAT_LIST {
            let source = params["source"]["session"].as_str().unwrap();
            let mut calls = calls.lock().unwrap();
            let count = calls.entry(source.to_owned()).or_insert(0_u32);
            *count += 1;
            match source {
                "already_open" | "not_in_app" | "source_changed" => {
                    return Err(ClientError::refused(source, "Synthetic refusal"))
                }
                "unsupported" => {
                    let mut error = ClientError::refused(source, "Synthetic refusal");
                    error.detail = Some(json!({"code":"unproven_version"}));
                    return Err(error);
                }
                "busy" | "not_ready" | "transient" | "personal_chat_unavailable" if *count == 1 => {
                    return Err(ClientError::refused(source, "Synthetic transient refusal"))
                }
                "absent_service" if *count == 1 => {
                    return Err(ClientError::new("Synthetic service outage"))
                }
                _ => (),
            }
        }
        lists.answer(method, params, |_, source| {
            let mut rows = numbered(3);
            if source == "invalid" {
                rows[1]["entry"] = json!(1);
            }
            (folder.to_string_lossy().into(), rows)
        })
    });
    let engine = f.engine();
    request(
        &engine,
        "start",
        json!({"move_id":ID,"apps":["opencode2"],"after_switch":true}),
    )
    .await
    .unwrap();
    let result = run(&engine).await;
    assert_eq!(result["state"], "ready", "{result}");
    for kind in ["chat", "summary", "note"] {
        assert_eq!(tally(&result, kind), (11, 6, 5));
    }
    assert_eq!(result["chats"], json!({"done": 11, "total": 11, "left": 3}));
    let report = ask(&engine, "report").await;
    for (source, reason, detail) in expected {
        let name = format!("Chat {source}");
        let entry = report["left"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == name && row["kind"] == "chat")
            .unwrap();
        assert_eq!(entry["reason"], reason);
        assert_eq!(entry["detail_code"].as_str().unwrap_or(""), detail);
    }
    let calls = attempts.lock().unwrap();
    assert_eq!(calls["source_changed"], 3);
    assert_eq!(calls["busy"], 2);
    assert_eq!(calls["not_ready"], 2);
    assert_eq!(calls["transient"], 2);
    assert_eq!(calls["personal_chat_unavailable"], 2);
    assert_eq!(calls["absent_service"], 2);
}

#[tokio::test]
async fn a_refusal_of_the_whole_app_stops_the_move_and_leaves_no_chat_behind() {
    for code in [
        "personal_chats_off",
        "personal_store_unavailable",
        "personal_app_unsupported",
        "personal_plugin_unavailable",
        "unknown_method",
        "unknown_op",
    ] {
        let f = Fixture::new();
        let old = f.legacy();
        let folder = f.folder("two-chats");
        for source in ["first", "second"] {
            f.bind(&old, "opencode2", source, &folder, &directory_key(&folder));
            summary(&old, "opencode2", source, 1, (1, "m1"), (1, "m1"), "Kept");
        }
        drop(old);
        let refusing = Arc::new(AtomicBool::new(true));
        let off = refusing.clone();
        responder(&f, move |lists, method, params| {
            if off.load(Ordering::SeqCst) {
                return Err(ClientError::refused(code, "Synthetic refusal"));
            }
            lists.answer(method, params, |_, _| {
                (folder.to_string_lossy().into(), numbered(3))
            })
        });
        let engine = f.engine();
        start(&engine).await;
        let stopped = run(&engine).await;
        assert_eq!(stopped["state"], "failed", "{stopped}");
        assert_eq!(stopped["problem"]["code"], code);
        assert_eq!(stopped["chats"], json!({"done": 0, "total": 2}));

        refusing.store(false, Ordering::SeqCst);
        start(&engine).await;
        let ready = run(&engine).await;
        assert_eq!(ready["state"], "ready", "{ready}");
        assert_eq!(tally(&ready, "chat"), (2, 2, 0));
        assert_eq!(ready["chats"], json!({"done": 2, "total": 2}));
    }
}

#[tokio::test]
async fn interruption_after_target_partial_rows_state_or_before_checkpoint_replays_whole_chat() {
    for at in [
        "no interruption",
        "target",
        "rows",
        "state",
        "before_checkpoint",
    ] {
        let f = Fixture::new();
        let (old, folder) = one_chat(&f);
        summary(
            &old,
            "opencode2",
            "sample",
            1,
            (1, "m1"),
            (1, "m1"),
            "A stable summary",
        );
        tag(
            &old,
            "opencode2",
            "sample",
            10,
            "text",
            "m2:p0",
            None,
            "active",
            None,
        );
        drop(old);
        responder(&f, move |lists, method, params| {
            lists.answer(method, params, |_, _| {
                let mut rows = numbered(2);
                rows[1]["parts"] = json!([{"part":"m2:0","kind":"text","edit_id":"0"}]);
                rows[1]["numbers"] = json!([{"part":0,"number":11}]);
                (folder.to_string_lossy().into(), rows)
            })
        });
        if at == "rows" {
            f.dest().execute_batch("CREATE TRIGGER stop_mid_chat BEFORE INSERT ON tags WHEN NEW.session_id='own-opencode2-sample' BEGIN SELECT RAISE(ABORT,'interrupted'); END;").unwrap();
        } else if at != "no interruption" {
            *f.fake.interrupted.lock().unwrap() = Some(at);
        }
        let engine = f.engine();
        start(&engine).await;
        let mut result = run(&engine).await;
        let key = SessionRef::new(personal::RUNNER, "opencode2", "own-opencode2-sample");
        if at != "no interruption" {
            assert_eq!(result["state"], "failed", "{at}: {result}");
            assert_eq!(count(&f.dest(), "SELECT count(*) FROM app_move_units WHERE target='own-opencode2-sample' AND state='copying'"), 1);
            assert_eq!(
                count(&f.dest(), "SELECT count(*) FROM compartments"),
                i64::from(at != "target")
            );
            let saved = f.store.read_state(&key).unwrap();
            assert_eq!(
                saved
                    .as_ref()
                    .and_then(|state| state.chat_scope.as_ref())
                    .is_some_and(|scope| scope.personal),
                at != "target"
            );
            assert_eq!(
                saved.is_some_and(|state| state.prepared_view.is_some()),
                matches!(at, "state" | "before_checkpoint")
            );
            // Nobody else may write the half-copied chat.
            let refused = f
                .store
                .save(&key, &crate::store::Durable::default())
                .unwrap_err();
            assert!(refused.starts_with(crate::store::SAVE_FENCED), "{refused}");
            if at == "rows" {
                f.dest()
                    .execute_batch("DROP TRIGGER stop_mid_chat")
                    .unwrap();
            }
            drop(engine);
            let engine = f.engine();
            start(&engine).await;
            result = run(&engine).await;
        }
        assert_eq!(result["state"], "ready", "{at}: {result}");
        assert_eq!(tally(&result, "summary"), (1, 1, 0));
        assert_eq!(
            count(
                &f.dest(),
                "SELECT count(*) FROM compartments WHERE end_message_id='m1'"
            ),
            1
        );
        assert_eq!(
            count(&f.dest(), "SELECT count(*) FROM tags WHERE tag_number=11"),
            1
        );
        let saved = f.store.read_state(&key).unwrap().unwrap();
        assert_eq!(saved.cut, Some(1));
        f.store.save(&key, &saved).unwrap();
    }
}

#[tokio::test]
async fn second_look_recopies_new_summaries_and_undos_but_keeps_an_unchanged_version() {
    let f = Fixture::new();
    let old = f.legacy();
    let folder = f.folder("second-look");
    for chat in ["more-history", "undo", "unchanged", "no-call"] {
        f.bind(&old, "opencode2", chat, &folder, &directory_key(&folder));
        summary(
            &old,
            "opencode2",
            chat,
            1,
            (1, "m1"),
            (1, "m1"),
            "Summary one",
        );
    }
    summary(
        &old,
        "opencode2",
        "undo",
        2,
        (2, "m2"),
        (3, "m3"),
        "An undone summary",
    );
    drop(old);
    let undo = Arc::new(AtomicBool::new(false));
    let changed = undo.clone();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    responder(&f, move |lists, method, params| {
        if method == personal::CHAT_LIST {
            seen.lock().unwrap().push(params.clone());
        }
        lists.answer(method, params, |_, chat| {
            let mut rows = numbered(4);
            if chat == "undo" && changed.load(Ordering::SeqCst) {
                rows[2]["mid"] = json!("m3-replacement");
                rows[3]["mid"] = json!("m4-replacement");
            }
            (folder.to_string_lossy().into(), rows)
        })
    });
    let engine = f.engine();
    start(&engine).await;
    let first = run(&engine).await;
    assert_eq!(first["state"], "ready", "{first}");
    let first_id = |chat: &str| {
        f.dest()
            .query_row(
                "SELECT id FROM compartments WHERE session_id=?1 AND sequence=1",
                [format!("own-opencode2-{chat}")],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
    };
    let (more_id, undo_id, unchanged_id, no_call_id) = (
        first_id("more-history"),
        first_id("undo"),
        first_id("unchanged"),
        first_id("no-call"),
    );
    calls.lock().unwrap().clear();
    undo.store(true, Ordering::SeqCst);
    for row in f.fake.chats.lock().unwrap().get_mut("opencode2").unwrap() {
        if matches!(row["session"].as_str().unwrap(), "undo" | "unchanged") {
            row["updated_at_ms"] = json!(100);
        }
    }
    assert_eq!(ask(&engine, "look_again").await["move"]["state"], "running");
    let second = run(&engine).await;
    assert_eq!(second["state"], "ready", "{second}");
    assert_eq!(tally(&second, "summary"), (5, 4, 1));
    assert_eq!(first_id("more-history"), more_id);
    assert_ne!(first_id("undo"), undo_id);
    assert_eq!(first_id("unchanged"), unchanged_id);
    assert_eq!(first_id("no-call"), no_call_id);
    {
        let mut calls = calls.lock().unwrap();
        assert!(!calls
            .iter()
            .any(|params| params["source"]["session"] == "no-call"));
        assert_eq!(
            calls
                .iter()
                .filter(|params| params["source"]["session"] == "unchanged"
                    && params["known_version"].is_string())
                .count(),
            1
        );
        calls.clear();
    }
    let old = Connection::open(&f.old).unwrap();
    summary(
        &old,
        "opencode2",
        "more-history",
        2,
        (2, "m2"),
        (2, "m2"),
        "A newly saved summary",
    );
    drop(old);
    ask(&engine, "look_again").await;
    let last = run(&engine).await;
    assert_eq!(last["state"], "ready", "{last}");
    assert_eq!(tally(&last, "summary"), (6, 5, 1));
    assert_ne!(first_id("more-history"), more_id);
    let calls = calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|params| params["source"]["session"] == "more-history")
            .map(|params| params["known_version"].is_string())
            .collect::<Vec<_>>(),
        vec![true, false]
    );
}

#[tokio::test]
async fn refused_personal_first_view_gives_up_the_prepared_edits_but_keeps_the_summary() {
    use cortexkit_role_compaction::notice::{Conditions, NoticeRequest};
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    summary(
        &old,
        "opencode2",
        "sample",
        1,
        (1, "m1"),
        (2, "m2"),
        "Keep this summary after retries",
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
    responder(&f, move |lists, method, params| {
        lists.answer(method, params, |_, _| {
            let mut rows = numbered(4);
            rows[3]["numbers"] = json!([{"part":0,"number":21}]);
            rows[3]["parts"] = json!([{"part":"m4:0","edit_id":"edited","kind":"text"}]);
            (folder.to_string_lossy().into(), rows)
        })
    });
    let engine = f.engine();
    start(&engine).await;
    let status = run(&engine).await;
    assert_eq!(status["state"], "ready", "{status}");
    let probe = SetupProbe {
        entries: vec![
            entry(1, "m1", vec![text("t", 1)]),
            entry(2, "m2", vec![text("t", 2)]),
            entry(3, "m3", vec![text("t", 3)]),
            entry(4, "m4", vec![text("edited", 21), text("kept", 22)]),
        ],
        first_allowed: 2,
        refusals: 3,
        ..Default::default()
    };
    let mut session = setup(
        &f,
        SessionRef::new(personal::RUNNER, "opencode2", "own-opencode2-sample"),
        &probe,
        100_000,
    )
    .await;
    let settings = crate::config::pass_settings::Settings::default();
    for seq in 1..=4 {
        let mut notice = NoticeRequest::new(
            seq,
            Conditions::new(
                ModelRef::new("test", "window"),
                100_000,
                512,
                ProviderRules::new(SignedParts::None, EditCost::Suffix),
            ),
        );
        notice.newest = probe.entries.last().map(cursor);
        assert!(session.notice(&probe, &settings, notice).await.is_none());
    }
    let views = probe.views.lock().unwrap();
    let has_prepared_drop = |view: &View| {
        view.edits.iter().any(|edit| matches!(&edit.op, EditOp::Drop { mid, part: Some(part) } if mid == "m4" && part == "edited"))
    };
    assert_eq!(views.len(), 4);
    assert!(views[..3].iter().all(has_prepared_drop));
    assert!(!has_prepared_drop(&views[3]));
    assert!(format!("{:?}", views[3].edits).contains("Keep this summary after retries"));
    assert!(session.durable().prepared_view.is_none());
}

#[tokio::test]
async fn opencode1_and_opencode2_summaries_go_to_one_personal_chat() {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    Connection::open(&f.fake.db).unwrap().execute_batch("CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER,data TEXT);
       INSERT INTO message VALUES ('m1','sample',1,'{}'),('m2','sample',2,'{}'),('m3','sample',3,'{}');").unwrap();
    summary(
        &old,
        "opencode",
        "sample",
        1,
        (1, "m1"),
        (1, "m1"),
        "From OpenCode 1",
    );
    summary(
        &old,
        "opencode2",
        "sample",
        2,
        (2, "m2"),
        (3, "m3"),
        "From OpenCode 2",
    );
    tag(
        &old, "opencode", "sample", 45, "text", "m1:p0", None, "active", None,
    );
    tag(
        &old,
        "opencode2",
        "sample",
        28,
        "text",
        "m2:p0",
        None,
        "active",
        None,
    );
    drop(old);
    responder(&f, move |lists, method, params| {
        if method == personal::CHAT_LIST {
            assert_eq!(params["tag_floor"], 45);
        }
        lists.answer(method, params, |_, _| {
            (folder.to_string_lossy().into(), numbered(3))
        })
    });
    let engine = f.engine();
    start(&engine).await;
    let status = run(&engine).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(tally(&status, "summary"), (2, 2, 0));
    let rows =
        f.db.compartments("opencode2", "own-opencode2-sample")
            .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.end_message).collect::<Vec<_>>(),
        vec![1, 3]
    );
}

#[tokio::test]
async fn give_up_removes_personal_rows_state_and_search_but_not_the_hosted_import_or_an_opened_chat(
) {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    f.bind(
        &old,
        "opencode2",
        "opened",
        &folder,
        &directory_key(&folder),
    );
    for (chat, body) in [
        ("sample", "An independently imported summary"),
        ("opened", "Someone opened this chat"),
    ] {
        summary(&old, "opencode2", chat, 1, (1, "m1"), (1, "m1"), body);
        old.execute("INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES (?1,'m1',1,'user',?2)", params![chat,body]).unwrap();
        session_note(&old, chat, "A note kept beside the summary.", 1);
    }
    let copy_source = crate::import::wire::Source {
        harness: "opencode2".into(),
        session: "sample".into(),
    };
    let copy_target = crate::import::wire::Destination {
        harness: "opencode2".into(),
        runner: "runner".into(),
        session: "hosted-copy".into(),
        session_ref: "hosted-ref".into(),
    };
    let list = crate::import::list::ImportList {
        messages: serde_json::from_value(json!(numbered(3))).unwrap(),
        tag_floor: Some(0),
        newest: Some(crate::import::list::ListNewest {
            ordinal: 3,
            mid: "m3".into(),
            digest: None,
        }),
    };
    let positions = crate::import::positions::plan(Some(&old), &copy_source, &list, None).unwrap();
    let tags = crate::import::tags::build(Some(&old), &copy_source, &positions, 0).unwrap();
    crate::import::chat_copy::copy(
        &mut f.dest(),
        Some(&old),
        &crate::import::wire::RunParams {
            import_id: "hosted-import".into(),
            source: copy_source.clone(),
            destination: copy_target,
            project_id: "hosted-project".into(),
            agent_id: "fixture-agent".into(),
            list: crate::import::wire::ListRef {
                served_by: crate::import::wire::ServedBy::Destination,
                id: "hosted-list".into(),
                messages: 3,
                bytes: 0,
                sha256: "0".repeat(64),
            },
            floor: 0,
        },
        &positions,
        &tags,
        1,
    )
    .unwrap();
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM notes WHERE session_id='hosted-copy'"
        ),
        1
    );
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM mc_import_origins WHERE source_table='app_move_session_notes'"
        ),
        0
    );
    let hosted = SessionRef::new("runner", "opencode2", "hosted-copy");
    let hosted_state = crate::store::Durable {
        version: 5,
        cut: Some(1),
        ..Default::default()
    };
    f.store.save(&hosted, &hosted_state).unwrap();
    drop(old);
    let released = Arc::new(Mutex::new(Vec::new()));
    let seen = released.clone();
    responder(&f, move |lists, method, params| {
        if method == personal::CHAT_LIST_DROP {
            seen.lock().unwrap().push(params["sessions"].clone());
        }
        lists.answer(method, params, |_, _| {
            (folder.to_string_lossy().into(), numbered(3))
        })
    });
    let engine = f.engine();
    start(&engine).await;
    let status = run(&engine).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM mc_import_origins WHERE source_table='app_move_session_notes'"
        ),
        2
    );
    let opened = SessionRef::new(personal::RUNNER, "opencode2", "own-opencode2-opened");
    let mut opened_state = f.store.read_state(&opened).unwrap().unwrap();
    opened_state.setup_scope = Some(Default::default());
    f.store.save(&opened, &opened_state).unwrap();
    ask(&engine, "give_up").await;
    let status = run(&engine).await;
    assert_eq!(status["state"], "given_up", "{status}");
    assert!(status["left"]
        .as_array()
        .unwrap()
        .contains(&json!({"kind":"chat","reason":"opened","count":1})));
    assert_eq!(count(&f.dest(), "SELECT count(*) FROM compartments"), 2);
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM notes WHERE session_id IN ('hosted-copy','own-opencode2-opened')"
        ),
        2
    );
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM notes WHERE session_id='own-opencode2-sample'"
        ),
        0
    );
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM mc_import_origins WHERE source_table='app_move_session_notes'"
        ),
        0
    );
    assert_eq!(
        count(&f.dest(), "SELECT count(*) FROM message_history_fts"),
        2
    );
    assert_eq!(count(&f.dest(), "SELECT count(*) FROM compartments WHERE session_id IN ('hosted-copy','own-opencode2-opened')"), 2);
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM message_history_fts WHERE session_id='own-opencode2-sample'"
        ),
        0
    );
    assert_eq!(f.store.read_state(&hosted).unwrap().unwrap(), hosted_state);
    assert_eq!(f.store.read_state(&opened).unwrap().unwrap(), opened_state);
    assert!(f
        .store
        .read_state(&SessionRef::new(
            personal::RUNNER,
            "opencode2",
            "own-opencode2-sample"
        ))
        .unwrap()
        .is_none());
    assert_eq!(*released.lock().unwrap(), [json!(["own-opencode2-sample"])]);
}

#[tokio::test]
async fn after_switch_accounts_for_a_previously_moved_chat_without_owning_or_touching_it() {
    keep_used_chat(true).await;
}

#[tokio::test]
async fn already_open_from_the_runner_keeps_earlier_chat_even_without_after_switch() {
    keep_used_chat(false).await;
}

async fn keep_used_chat(local_setup: bool) {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    summary(
        &old,
        "opencode2",
        "sample",
        1,
        (1, "m1"),
        (1, "m1"),
        "Summary moved before switching",
    );
    old.execute("INSERT INTO notes(session_id,harness,type,content,created_at,updated_at) VALUES ('sample','opencode2','session','Note moved before switching',1,1)", []).unwrap();
    drop(old);
    responder(&f, move |lists, method, params| {
        lists.answer(method, params, |_, _| {
            (folder.to_string_lossy().into(), numbered(3))
        })
    });
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");
    ask(&engine, "look_again").await;
    assert_eq!(run(&engine).await["state"], "ready");
    assert_eq!(ask(&engine, "switched").await["move"]["state"], "switched");
    let key = SessionRef::new(personal::RUNNER, "opencode2", "own-opencode2-sample");
    let mut stored = f.store.read_state(&key).unwrap().unwrap();
    assert!(stored.setup_scope.is_none());
    if local_setup {
        stored.setup_scope = Some(Default::default());
        f.store.save(&key, &stored).unwrap();
    }
    let rows = |table: &str| {
        let db = f.dest();
        let mut sql = db
            .prepare(&format!(
                "SELECT * FROM {table} WHERE session_id='own-opencode2-sample' ORDER BY rowid"
            ))
            .unwrap();
        sql.query_map([], |row| {
            (0..row.as_ref().column_count())
                .map(|i| row.get::<_, rusqlite::types::Value>(i))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    };
    let (summaries, notes, projects) = (
        rows("compartments"),
        rows("notes"),
        rows("session_projects"),
    );
    let old = Connection::open(&f.old).unwrap();
    summary(
        &old,
        "opencode2",
        "sample",
        2,
        (2, "m2"),
        (2, "m2"),
        "Later old-store summary",
    );
    old.execute("INSERT INTO notes(session_id,harness,type,content,created_at,updated_at,anchor_ordinal,anchor_block_id) VALUES ('sample','opencode2','session','Later old-store note',2,2,2,'m2#0')", []).unwrap();
    drop(old);
    responder(&f, move |_, method, _| {
        assert!(
            !local_setup,
            "the chat's saved Setup already proved it was opened: {method}"
        );
        assert_eq!(method, personal::CHAT_LIST);
        Err(ClientError::refused(
            "already_open",
            "The plugin has already opened the chat.",
        ))
    });
    let second = "mv_after_switch";
    request(
        &engine,
        "start",
        json!({"move_id":second,"apps":["opencode2"],"after_switch":local_setup}),
    )
    .await
    .unwrap();
    engine.resume().await;
    let status = request(&engine, "status", json!({"move_id":second}))
        .await
        .unwrap()["move"]
        .clone();
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(tally(&status, "chat"), (1, 1, 0));
    assert_eq!(tally(&status, "summary"), (2, 1, 1));
    assert_eq!(tally(&status, "note"), (2, 2, 0));
    assert_eq!(count(&f.dest(), "SELECT count(*) FROM app_move_units WHERE move_id='mv_after_switch' AND kind='chat' AND state='done' AND reason='moved_before' AND target IS NULL"), 1);
    assert!(status["left"]
        .as_array()
        .unwrap()
        .contains(&json!({"reason":"moved_before","kind":"summary","count":1})));
    let untouched = || {
        assert_eq!(rows("compartments"), summaries);
        assert_eq!(rows("session_projects"), projects);
        assert_eq!(f.store.read_state(&key).unwrap().unwrap(), stored);
    };
    untouched();
    assert_eq!(rows("notes").len(), 2);
    assert_eq!(rows("notes")[0], notes[0]);
    assert_eq!(count(&f.dest(), "SELECT count(*) FROM notes WHERE content='Later old-store note' AND anchor_ordinal IS NULL AND anchor_block_id IS NULL"), 1);
    request(&engine, "give_up", json!({"move_id":second}))
        .await
        .unwrap();
    engine.resume().await;
    let status = request(&engine, "status", json!({"move_id":second}))
        .await
        .unwrap();
    assert_eq!(status["move"]["state"], "given_up", "{status}");
    untouched();
    assert_eq!(rows("notes"), notes);
}

#[tokio::test]
async fn unopened_chat_is_only_taken_again_when_its_old_rows_changed() {
    use std::sync::atomic::AtomicUsize;

    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    summary(
        &old,
        "opencode2",
        "sample",
        1,
        (1, "m1"),
        (1, "m1"),
        "The earlier note of the work",
    );
    session_note(&old, "sample", "Unedited work note", 1);
    session_note(&old, "sample", "Early draft", 2);
    drop(old);
    let lists_requested = Arc::new(AtomicUsize::new(0));
    responder(&f, {
        let lists_requested = lists_requested.clone();
        move |lists, method, params| {
            if method == personal::CHAT_LIST {
                lists_requested.fetch_add(1, Ordering::SeqCst);
            }
            lists.answer(method, params, |_, _| {
                (folder.to_string_lossy().into(), numbered(3))
            })
        }
    });
    let engine = f.engine();
    for (id, changed) in [(ID, true), ("same_chat", false), ("changed_chat", true)] {
        let before = lists_requested.load(Ordering::SeqCst);
        if id == "changed_chat" {
            let old = Connection::open(&f.old).unwrap();
            summary(
                &old,
                "opencode2",
                "sample",
                2,
                (2, "m2"),
                (2, "m2"),
                "The newer work",
            );
            old.execute(
                "UPDATE notes SET content='Better draft',updated_at=3 WHERE content='Early draft'",
                [],
            )
            .unwrap();
        }
        request(&engine, "start", json!({"move_id":id,"apps":["opencode2"]}))
            .await
            .unwrap();
        engine.resume().await;
        let status = request(&engine, "status", json!({"move_id":id}))
            .await
            .unwrap()["move"]
            .clone();
        assert_eq!(status["state"], "ready", "{status}");
        assert_eq!(lists_requested.load(Ordering::SeqCst) > before, changed);
        if id == ID {
            ask(&engine, "look_again").await;
            assert!(run(&engine).await["checked_at_ms"].is_number());
            ask(&engine, "switched").await;
        } else {
            request(&engine, "give_up", json!({"move_id":id}))
                .await
                .unwrap();
            engine.resume().await;
        }
    }
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM compartments WHERE session_id='own-opencode2-sample'"
        ),
        1
    );
    assert_eq!(count(&f.dest(), "SELECT count(*) FROM app_move_units WHERE move_id='mv_synthetic' AND kind='chat' AND target='own-opencode2-sample' AND json_extract(saved_result,'$.summaries')=1"), 1);
    let dest = f.dest();
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM notes WHERE content IN ('Unedited work note','Early draft')"
        ),
        2
    );
    assert_eq!(count(&dest, "SELECT count(*) FROM notes"), 2);
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM mc_import_origins WHERE source_table='app_move_session_notes'"
        ),
        2
    );
    assert_eq!(count(&dest, "SELECT count(*) FROM mc_import_origins WHERE source_table='app_move_session_notes' AND app_move_id='mv_synthetic'"), 2);
}

fn session_note(old: &Connection, chat: &str, content: &str, at: i64) {
    old.execute(
        "INSERT INTO notes(session_id,harness,type,content,created_at,updated_at)
                 VALUES (?1,'opencode2','session',?2,?3,?3)",
        params![chat, content, at],
    )
    .unwrap();
}

#[tokio::test]
async fn second_move_respects_local_deletion_and_edit_of_first_move_session_notes() {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    session_note(&old, "sample", "Retire this scrap of paper", 1);
    session_note(&old, "sample", "The shed is locked at noon", 2);
    drop(old);
    responder(&f, move |lists, method, params| {
        lists.answer(method, params, |_, _| {
            (folder.to_string_lossy().into(), numbered(3))
        })
    });
    let engine = f.engine();
    start(&engine).await;
    let first = run(&engine).await;
    assert_eq!(first["state"], "ready", "{first}");
    assert_eq!(tally(&first, "note"), (2, 2, 0));
    ask(&engine, "look_again").await;
    assert!(run(&engine).await["checked_at_ms"].is_number());
    ask(&engine, "switched").await;
    let key = SessionRef::new(personal::RUNNER, "opencode2", "own-opencode2-sample");
    let mut stored = f.store.read_state(&key).unwrap().unwrap();
    stored.setup_scope = Some(Default::default());
    f.store.save(&key, &stored).unwrap();
    request(
        &engine,
        "went_back",
        json!({"move_id":ID,"apps":["opencode2","pi"]}),
    )
    .await
    .unwrap();

    let dest = f.dest();
    assert_eq!(
        dest.execute(
            "DELETE FROM notes WHERE content='Retire this scrap of paper'",
            []
        )
        .unwrap(),
        1
    );
    assert_eq!(dest.execute("UPDATE notes SET content='The shed is locked at dusk' WHERE content='The shed is locked at noon'", []).unwrap(), 1);
    let old = Connection::open(&f.old).unwrap();
    session_note(&old, "sample", "A new key is in the cupboard", 3);
    drop(old);
    request(
        &engine,
        "start",
        json!({"move_id":"return","apps":["opencode2","pi"]}),
    )
    .await
    .unwrap();
    engine.resume().await;
    let status = request(&engine, "status", json!({"move_id":"return"}))
        .await
        .unwrap()["move"]
        .clone();
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(tally(&status, "note"), (3, 1, 2));
    assert!(
        status["left"]
            .as_array()
            .unwrap()
            .contains(&json!({"kind":"note","reason":"moved_before","count":2})),
        "{status}"
    );
    let notes: String = dest.query_row("SELECT group_concat(content, '; ') FROM (SELECT content FROM notes ORDER BY created_at)", [], |r| r.get(0)).unwrap();
    assert_eq!(
        notes,
        "The shed is locked at dusk; A new key is in the cupboard"
    );
    assert_eq!(count(&dest, "SELECT count(*) FROM mc_import_origins WHERE source_table='app_move_session_notes' AND app_move_id='mv_synthetic'"), 2);
    assert_eq!(count(&dest, "SELECT count(*) FROM mc_import_origins WHERE source_table='app_move_session_notes' AND app_move_id='return'"), 1);
}

#[tokio::test]
async fn giving_up_a_recopy_keeps_the_earlier_chat_at_every_checkpoint() {
    for stop in [
        Some("target"),
        Some("context_copied"),
        Some("state"),
        Some("before_checkpoint"),
        Some("context_swapped"),
        Some("sessions_swapped"),
        None,
    ] {
        Box::pin(give_up_recopy_at(stop, None)).await;
    }
    for stop in ["context_reverted", "sessions_reverted"] {
        Box::pin(give_up_recopy_at(None, Some(stop))).await;
    }
}

async fn give_up_recopy_at(stop: Option<&'static str>, undo_stop: Option<&'static str>) {
    let f = Fixture::new();
    let (old, folder) = one_chat(&f);
    summary(
        &old,
        "opencode2",
        "sample",
        1,
        (1, "m1"),
        (1, "m1"),
        "Earlier work",
    );
    session_note(&old, "sample", "Keep an eye on the roof", 1);
    old.execute(
        "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
                 VALUES ('sample',1,'m1','user','original indexed text')",
        [],
    )
    .unwrap();
    drop(old);
    let released = Arc::new(Mutex::new(Vec::new()));
    responder(&f, {
        let released = released.clone();
        move |lists, method, params| {
            if method == personal::CHAT_LIST_DROP {
                released.lock().unwrap().push(params["sessions"].clone());
            }
            lists.answer(method, params, |_, _| {
                (folder.to_string_lossy().into(), numbered(3))
            })
        }
    });
    let engine = f.engine();
    start(&engine).await;
    assert_eq!(run(&engine).await["state"], "ready");
    ask(&engine, "look_again").await;
    assert!(run(&engine).await["checked_at_ms"].is_number());
    ask(&engine, "switched").await;
    let key = SessionRef::new(personal::RUNNER, "opencode2", "own-opencode2-sample");
    let before = serde_json::to_value(f.store.read_state(&key).unwrap().unwrap()).unwrap();
    assert_eq!(before["move_floor"]["mid"], "m1");

    let old = Connection::open(&f.old).unwrap();
    summary(
        &old,
        "opencode2",
        "sample",
        2,
        (2, "m2"),
        (2, "m2"),
        "More work in the old plugin",
    );
    old.execute(
        "UPDATE message_history_fts SET content='new indexed text' WHERE session_id='sample'",
        [],
    )
    .unwrap();
    drop(old);
    let run_move = |id| {
        let engine = &engine;
        async move {
            request(
                engine,
                "start",
                json!({"move_id":id,"apps":["opencode2","pi"]}),
            )
            .await
            .unwrap();
            engine.resume().await;
            request(engine, "status", json!({"move_id":id}))
                .await
                .unwrap()["move"]
                .clone()
        }
    };
    *f.fake.interrupted.lock().unwrap() = stop;
    let second = run_move("interrupted").await;
    assert_eq!(
        second["state"],
        if stop.is_some() { "failed" } else { "ready" },
        "{stop:?}: {second}"
    );
    let dest = f.dest();
    let swapped = matches!(stop, Some("context_swapped" | "sessions_swapped") | None);
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM compartments WHERE session_id='own-opencode2-sample'"
        ),
        if swapped { 2 } else { 1 },
        "{stop:?}"
    );
    assert_eq!(
        f.fake.journal.gate().import_held("opencode2", &key.session),
        swapped,
        "{stop:?}"
    );
    let restarted = Journal::in_memory();
    super::super::replacement::restore_holds(&dest, restarted.gate()).unwrap();
    assert_eq!(
        restarted.gate().import_held("opencode2", &key.session),
        swapped,
        "{stop:?}"
    );
    let floor = serde_json::to_value(f.store.read_state(&key).unwrap().unwrap()).unwrap();
    assert_eq!(
        floor["move_floor"]["mid"],
        if matches!(stop, Some("sessions_swapped") | None) {
            "m2"
        } else {
            "m1"
        }
    );
    if stop == Some("context_swapped") {
        // The worker can repair the saved view even before the installer
        // retries its failed move or asks to give it up.
        engine.resume().await;
        let floor = serde_json::to_value(f.store.read_state(&key).unwrap().unwrap()).unwrap();
        assert_eq!(floor["move_floor"]["mid"], "m2");
        assert!(f.fake.journal.gate().import_held("opencode2", &key.session));
    }

    *f.fake.interrupted.lock().unwrap() = undo_stop;
    request(&engine, "give_up", json!({"move_id":"interrupted"}))
        .await
        .unwrap();
    engine.resume().await;
    if let Some(undo_stop) = undo_stop {
        let failed = request(&engine, "status", json!({"move_id":"interrupted"}))
            .await
            .unwrap();
        assert_eq!(failed["move"]["state"], "failed", "{failed}");
        assert!(f.fake.journal.gate().import_held("opencode2", &key.session));
        let restarted = Journal::in_memory();
        super::super::replacement::restore_holds(&dest, restarted.gate()).unwrap();
        assert!(restarted.gate().import_held("opencode2", &key.session));
        let floor = serde_json::to_value(f.store.read_state(&key).unwrap().unwrap()).unwrap();
        assert_eq!(
            floor["move_floor"]["mid"],
            if undo_stop == "context_reverted" {
                "m2"
            } else {
                "m1"
            }
        );
        request(&engine, "give_up", json!({"move_id":"interrupted"}))
            .await
            .unwrap();
        engine.resume().await;
    }
    let gave_up = request(&engine, "status", json!({"move_id":"interrupted"}))
        .await
        .unwrap();
    assert_eq!(gave_up["move"]["state"], "given_up", "{gave_up}");
    assert!(released.lock().unwrap().is_empty());
    assert_eq!(count(&dest, "SELECT count(*) FROM compartments"), 1);
    assert_eq!(count(&dest, "SELECT count(*) FROM notes"), 1);
    assert_eq!(count(&dest, "SELECT count(*) FROM message_history_fts WHERE session_id='own-opencode2-sample' AND content='original indexed text'"), 1);
    assert_eq!(count(&dest, "SELECT count(*) FROM message_history_fts"), 1);
    assert_eq!(
        count(&dest, "SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM mc_import_origins WHERE source_table='app_move_session_notes'"
        ),
        1
    );
    assert_eq!(
        serde_json::to_value(f.store.read_state(&key).unwrap().unwrap()).unwrap(),
        before
    );
    assert!(!f.fake.journal.gate().import_held("opencode2", &key.session));
    assert_eq!(super::super::units::switched_chats(&dest).unwrap().len(), 1);

    let third = run_move("copy_whole_again").await;
    assert_eq!(third["state"], "ready", "{third}");
    assert_eq!(tally(&third, "summary"), (2, 2, 0));
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM compartments WHERE session_id='own-opencode2-sample'"
        ),
        2
    );
    if stop.is_none() && undo_stop.is_none() {
        request(&engine, "look_again", json!({"move_id":"copy_whole_again"}))
            .await
            .unwrap();
        engine.resume().await;
        request(&engine, "switched", json!({"move_id":"copy_whole_again"}))
            .await
            .unwrap();
        engine.resume().await;
        assert!(!f.fake.journal.gate().import_held("opencode2", &key.session));
        assert_eq!(count(&dest, "SELECT count(*) FROM compartments"), 2);
        assert_eq!(count(&dest, "SELECT count(*) FROM notes"), 1);
    }
}

fn numbered(through: u64) -> Vec<Value> {
    (1..=through)
        .map(|i| json!({"mid":format!("m{i}"),"entry":i}))
        .collect()
}

fn responder(
    f: &Fixture,
    handler: impl Fn(&lists::SealedList, &str, &Value) -> Result<Vec<u8>, ClientError>
        + Send
        + Sync
        + 'static,
) {
    let sealed = lists::SealedList::default();
    *f.fake.personal.lock().unwrap() = Some(Arc::new(move |method, params| {
        handler(&sealed, method, params)
    }));
}

#[tokio::test]
async fn moved_chat_setup_starts_at_the_saved_cut_in_a_100000_message_chat() {
    let f = Fixture::new();
    let old = f.legacy();
    let folder = f.folder("long");
    f.bind(&old, "opencode2", "long", &folder, &directory_key(&folder));
    summary(
        &old,
        "opencode2",
        "long",
        1,
        (1, "m1"),
        (90_000, "m90000"),
        "Older summary",
    );
    summary(
        &old,
        "opencode2",
        "long",
        2,
        (90_001, "m90001"),
        (99_995, "m99995"),
        "Newest summary",
    );
    drop(old);
    responder(&f, move |lists, method, params| {
        lists.answer(method, params, |_, _| {
            (folder.to_string_lossy().into(), numbered(100_000))
        })
    });
    let engine = f.engine();
    start(&engine).await;
    let status = run(&engine).await;
    assert_eq!(status["state"], "ready", "{status}");
    assert_eq!(tally(&status, "summary"), (2, 2, 0));
    let entries = (1..=100_000)
        .map(|i| entry(i, &format!("m{i}"), vec![text("t", i)]))
        .collect();
    let probe = SetupProbe {
        entries,
        first_allowed: 99_995,
        ..Default::default()
    };
    let session = setup(
        &f,
        SessionRef::new(personal::RUNNER, "opencode2", "own-opencode2-long"),
        &probe,
        100_000,
    )
    .await;
    assert!(session.durable().prepared_view.is_none());
    assert_eq!(probe.views.lock().unwrap().len(), 1);
}
