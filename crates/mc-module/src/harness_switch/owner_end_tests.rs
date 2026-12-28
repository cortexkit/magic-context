use super::*;
use crate::context_db::ContextDb;
use crate::move_in::{move_in, MoveRequest, Moved};
use crate::move_renumber::HostMessage;
use crate::store::Store;
use cortexkit_role_compaction::read::{Cursor, Entry, Head, Role, Select};
use cortexkit_role_compaction::view::{EditOp, View};
use rusqlite::params;

#[path = "dead_boundary_tests.rs"]
mod dead_boundary_tests;

const NEWEST: u64 = 7;
const CUT: u64 = 6;
const TEXT_ROWS: [u64; 5] = [1, 2, 4, 5, 7];

fn name(harness: &str, session: &str) -> SessionRef {
    SessionRef::new("fixture-runner", harness, session)
}

fn mid(session: &SessionRef, ordinal: u64) -> String {
    format!("{}-{ordinal}", session.session)
}

fn request(from: &SessionRef, to: &SessionRef, runner_source: bool) -> Value {
    let setup = setup_request();
    let messages = (1..=NEWEST)
        .map(|ordinal| HostMessage {
            mid: mid(to, ordinal),
            entry: Some(ordinal),
            source_entry: runner_source.then_some(Some(ordinal)),
            source_mid: runner_source.then(|| mid(from, ordinal)),
            merged_into: None,
            added: !runner_source && !TEXT_ROWS.contains(&ordinal),
            finished_summary: false,
            numbers: Vec::new(),
            pi: None,
            parts: Vec::new(),
            source_parts: None,
        })
        .collect::<Vec<_>>();
    json!({
        "session": to,
        "source_harness": from.harness,
        "source_session": runner_source.then_some(&from.session),
        "source_runner_entries": runner_source,
        "model": setup.model,
        "context_window": setup.context_window,
        "output_reserve": setup.output_reserve,
        "rules": setup.rules,
        "preset": setup.preset,
        "now": setup.now,
        "newest": Cursor::new(NEWEST, mid(to, NEWEST), "tail-digest"),
        "messages": messages,
    })
}

fn operator(path: &Path, list: &Value) -> Result<Moved, String> {
    move_in(
        ContextDb::open_for_move(&path.join("context.db")).unwrap(),
        &Store::open_for_move(&path.join("sessions.db")).unwrap(),
        &crate::pass::Settings::default().into(),
        &serde_json::from_value(list.clone()).unwrap(),
    )
}

fn seed_plugin(path: &Path, plugin: &SessionRef) {
    ContextDb::create_for_tests(&path.join("context.db")).unwrap();
    Store::open(&path.join("sessions.db")).unwrap();
    let conn =
        crate::context_db::open_connection(&path.join("context.db"), Default::default()).unwrap();
    for (sequence, start, end, first, last) in [(1, 1, 2, 1, 2), (2, 3, 4, 4, 5), (3, 5, 5, 7, 7)] {
        conn.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'Carried summary','Details','Details',1)",
            params![plugin.session, plugin.harness, sequence, start, end, mid(plugin, first), mid(plugin, last)],
        ).unwrap();
    }
    // The plugin indexes the five messages with content, not the two results
    // entries that do not yet exist as standalone rows.
    for (i, ordinal) in TEXT_ROWS.into_iter().enumerate() {
        let plugin_ordinal = i as i64 + 1;
        let message = mid(plugin, ordinal);
        let role = if [2, 5].contains(&ordinal) {
            "assistant"
        } else {
            "user"
        };
        conn.execute(
            "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
             VALUES (?1,?2,?3,?4,'digest','hash',?5,1)",
            params![plugin.session, plugin.harness, message, plugin_ordinal, role],
        ).unwrap();
        conn.execute(
            "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content) VALUES (?1,?2,?3,?1,?4,?5)",
            params![plugin_ordinal, plugin.session, message, role, text(ordinal)],
        ).unwrap();
        conn.execute(
            "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms) VALUES (?1,?2,?2,?3)",
            params![plugin.session, plugin_ordinal, ordinal as i64],
        ).unwrap();
    }
}

fn text(ordinal: u64) -> String {
    format!("Fixture message {ordinal}")
}

fn endpoints(path: &Path, chat: &SessionRef) -> Vec<(u64, u64, String, String)> {
    Connection::open(path.join("context.db")).unwrap().prepare(
        "SELECT start_message,end_message,start_message_id,end_message_id FROM compartments WHERE session_id=?1 AND harness=?2 ORDER BY sequence",
    ).unwrap().query_map(params![chat.session, chat.harness], |row| Ok((crate::store::read_unsigned(row, 0)?, crate::store::read_unsigned(row, 1)?, row.get(2)?, row.get(3)?)))
    .unwrap().collect::<Result<_, _>>().unwrap()
}

fn stores(path: &Path) -> Vec<String> {
    ["context.db", "sessions.db"]
        .into_iter()
        .flat_map(|file| dump(&path.join(file)))
        .collect()
}

#[test]
fn legacy_owner_end_refuses_standalone_plugin_numbering() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = name("opencode", "original");
    let broca = name("broca", "original");
    seed_plugin(dir.path(), &plugin);
    Connection::open(dir.path().join("context.db"))
        .unwrap()
        .execute(
            "UPDATE compartments SET end_message_id='original-1' WHERE sequence=1",
            [],
        )
        .unwrap();
    let before = stores(dir.path());
    let error = operator(dir.path(), &request(&plugin, &broca, false)).unwrap_err();
    assert_eq!(error, "ordinal_mismatch: summary 1 of original stores message original-1 at 2, but the transcript has original-2 there");
    assert_eq!(stores(dir.path()), before);
}

fn assert_search(path: &Path, chat: &SessionRef, indexed_by_runner: bool) {
    let conn = Connection::open(path.join("context.db")).unwrap();
    let rows: Vec<(u64, String, String)> = conn.prepare(
        "SELECT f.message_ordinal, f.message_id, f.content FROM message_history_fts f
         JOIN message_fts_rowid_map m ON m.session_id=f.session_id AND m.message_ordinal=f.message_ordinal AND m.fts_rowid=f.rowid
         JOIN message_history_source s ON s.session_id=f.session_id AND s.message_ordinal=f.message_ordinal AND s.message_id=f.message_id AND s.harness=?1
         WHERE f.session_id=?2 ORDER BY f.message_ordinal",
    ).unwrap().query_map(params![chat.harness, chat.session], |row| Ok((crate::store::read_unsigned(row, 0)?, row.get(1)?, row.get(2)?)))
    .unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(
        rows,
        TEXT_ROWS.map(|ordinal| (ordinal, mid(chat, ordinal), text(ordinal)))
    );
    for table in ["message_fts_rowid_map", "message_history_fts"] {
        let count: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            count,
            TEXT_ROWS.len() as i64,
            "extra, lost, or dangling rows in {table}"
        );
    }
    let sources: Vec<(u64, String, String, String)> = conn.prepare(
        "SELECT message_ordinal,message_id,harness,session_id FROM message_history_source ORDER BY message_ordinal",
    ).unwrap().query_map([], |row| Ok((crate::store::read_unsigned(row, 0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
    .unwrap().collect::<Result<_, _>>().unwrap();
    // The runner records source identity even for an empty result entry,
    // but that entry has no searchable content or FTS pointer.
    let expected: Vec<_> = (1..=NEWEST)
        .filter(|ordinal| indexed_by_runner || TEXT_ROWS.contains(ordinal))
        .map(|ordinal| {
            (
                ordinal,
                mid(chat, ordinal),
                chat.harness.clone(),
                chat.session.clone(),
            )
        })
        .collect();
    assert_eq!(sources, expected);
}

fn assert_cut(view: &View, expected: &str) {
    let cuts: Vec<_> = view
        .edits
        .iter()
        .filter_map(|edit| match &edit.op {
            EditOp::Cut { through } => Some(through.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(cuts, [expected]);
}

fn assert_saved_cut(path: &Path, chat: &SessionRef, witnessed: bool) {
    let state = Store::open_for_move(&path.join("sessions.db"))
        .unwrap()
        .load(chat)
        .unwrap();
    assert_eq!(state.cut, Some(CUT));
    let floor = state.move_floor.unwrap();
    assert_eq!((floor.ordinal, floor.mid), (CUT, mid(chat, CUT)));
    if witnessed {
        let w = state
            .summary_witness
            .expect("Setup should persist the cut witness");
        assert_eq!(
            (w.cut_ordinal, w.cut_mid, w.next_ordinal, w.next_mid),
            (CUT, mid(chat, CUT), NEWEST, mid(chat, NEWEST))
        );
    } else {
        assert!(
            state.summary_witness.is_none(),
            "the mover has not read the destination index"
        );
    }
}

async fn setup_moved_chat(module: &Module<Runner>, lists: &Lists, req: &MoveRequest, view: &View) {
    use cortexkit_role_compaction::part::{Part, PartBody};

    let entries: Vec<_> = (1..=NEWEST)
        .map(|ordinal| {
            let parts = if TEXT_ROWS.contains(&ordinal) {
                vec![Part::new(
                    "text",
                    PartBody::Text {
                        text: text(ordinal).into(),
                    },
                )]
            } else {
                Vec::new()
            };
            let role = if [1, 4, 7].contains(&ordinal) {
                Role::User
            } else {
                Role::Assistant
            };
            let mut entry = Entry::new(ordinal, mid(&req.session, ordinal), role, ordinal, parts);
            entry.numbers_unknown = ordinal <= CUT;
            entry
        })
        .collect();
    let newest = entries.last().unwrap();
    let mut head = Head::new();
    head.newest = Some(Cursor::new(
        NEWEST,
        newest.mid.clone(),
        newest.digest.clone(),
    ));
    *lists.transcript.lock().unwrap() = Some(ReadPage::new(entries.clone(), head.clone()));
    *lists.applied.lock().unwrap() = Some(view.clone());
    // The Setup first checks the latest summary by id, before it reads the
    // transcript by ordinal. Supply that named read and check what it asked.
    lists
        .read_answers
        .lock()
        .unwrap()
        .push_back(Ok(ReadPage::new(
            vec![entries[(CUT - 1) as usize].clone()],
            head.clone(),
        )));
    lists.read_requests.lock().unwrap().clear();
    let mut setup = setup_request().with_newest(head.newest.unwrap());
    setup.applied_view = Some(view.applied());
    module.setup(route(req.session.clone()), setup).unwrap();
    module.idle(&req.session).await.unwrap();
    module.search_idle(&req.session).await.unwrap();
    let requests = lists.read_requests.lock().unwrap();
    assert!(
        matches!(&requests[0].select, Select::Mids { mids } if mids == &[mid(&req.session, CUT)]),
        "{requests:?}"
    );
    for offered in lists.offered.lock().unwrap().drain(..) {
        assert_cut(&offered, &mid(&req.session, CUT));
    }
}

fn assert_same_stores(service: &Path, operator: &Path, moved_sources: &[&SessionRef]) {
    let service_keys: Vec<_> = moved_sources
        .iter()
        .map(|chat| {
            format!(
                "schema_migrations_meta: Text({:?}) | ",
                record_key(&chat.harness, &chat.session).as_bytes()
            )
        })
        .collect();
    let mut left = stores(service);
    // Only the service saves a record so a repeated move.run can return
    // the same answer without reading the runner's list again.
    left.retain(|row| !service_keys.iter().any(|key| row.starts_with(key)));
    let mut right = stores(operator);
    // Setup can index on either path. Its wall-clock timestamps differ;
    // retain every other column, including search positions and hashes.
    for rows in [&mut left, &mut right] {
        for row in rows.iter_mut() {
            let timestamp = if row.starts_with("message_history_index: ") {
                3
            } else if row.starts_with("message_history_source: ") {
                7
            } else {
                continue;
            };
            let mut columns: Vec<_> = row.split(" | ").collect();
            columns[timestamp] = "<indexing time>";
            *row = columns.join(" | ");
        }
    }
    left.sort_unstable();
    right.sort_unstable();
    assert_eq!(left, right);
}

#[tokio::test]
async fn legacy_owner_ends_survive_a_round_trip() {
    let _serial = SERIAL.lock().await;
    let service_dir = tempfile::tempdir().unwrap();
    let operator_dir = tempfile::tempdir().unwrap();
    let plugin = name("opencode", "original");
    let broca = name("broca", "original");
    let away = name("opencode2", "away");
    let returned = name("broca", "returned");
    seed_plugin(service_dir.path(), &plugin);
    let context = service_dir.path().join("context.db");
    let conn = crate::context_db::open_connection(&context, Default::default()).unwrap();
    // Split the first plugin range so the import writes a one-caller summary
    // between an exact first summary and the remaining summaries.
    conn.execute_batch(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
         SELECT session_id,harness,0,1,1,start_message_id,start_message_id,title,content,p1,created_at FROM compartments WHERE sequence=1;
         UPDATE compartments SET start_message=2,start_message_id=end_message_id WHERE sequence=1;",
    ).unwrap();
    let first = operator(service_dir.path(), &request(&plugin, &broca, false)).unwrap();
    assert_eq!(
        endpoints(service_dir.path(), &broca),
        [
            (1, 1, mid(&broca, 1), mid(&broca, 1)),
            (2, 3, mid(&broca, 2), mid(&broca, 2)),
            (4, 6, mid(&broca, 4), mid(&broca, 5)),
            (7, 7, mid(&broca, 7), mid(&broca, 7)),
        ]
    );
    assert_cut(&first.view, &mid(&broca, CUT));
    assert_saved_cut(service_dir.path(), &broca, false);
    assert_search(service_dir.path(), &broca, false);

    // The standalone import needs the closing summary. Remove it to expose
    // a raw tail and show that the last imported owner end cannot move.
    conn.execute("DELETE FROM compartments WHERE sequence=3", [])
        .unwrap();
    let list = request(&broca, &away, true);
    let lists = Arc::new(Lists::default());
    let args = owner_end_check(&lists, &list, &broca, &away);
    let before = stores(service_dir.path());
    let service = Fixture::start(service_dir.path(), &lists);
    assert_eq!(
        settle_module(&service, MOVE_CHECK, &args).await.unwrap(),
        json!({"state":"done", "ok":false, "obstacles":[{"code":"ordinal_mismatch", "count":1}], "hidden_unsummarized":0})
    );
    assert_eq!(operator(service_dir.path(), &list).unwrap_err(), "ordinal_mismatch: summary 2 of original stores message original-5 at 6, but the transcript has original-6 there. The chat's newest summary was stored in an older form. The chat can move once it has a newer summary.");
    assert_eq!(stores(service_dir.path()), before);
    drop(service);

    // Model an exact newer summary. Only the imported middle summary now
    // needs the exception; the summary after it provides the exact start.
    conn.execute(
        "UPDATE compartments SET end_message_id=?1 WHERE sequence=2",
        [mid(&broca, CUT)],
    )
    .unwrap();
    drop(conn);
    for file in ["context.db", "sessions.db"] {
        Connection::open(service_dir.path().join(file))
            .unwrap()
            .execute(
                "VACUUM INTO ?1",
                [operator_dir.path().join(file).to_str().unwrap()],
            )
            .unwrap();
    }

    for (from, to, sources) in [
        (&broca, &away, vec![&broca]),
        (&away, &returned, vec![&broca, &away]),
    ] {
        let list = request(from, to, true);
        let lists = Arc::new(Lists::default());
        let args = owner_end_check(&lists, &list, from, to);
        let service = Fixture::start(service_dir.path(), &lists);
        let before = stores(service_dir.path());
        assert_eq!(
            settle_module(&service, MOVE_CHECK, &args).await.unwrap(),
            json!({"state":"done", "ok":true, "messages":NEWEST, "summaries":3, "hidden_unsummarized":0})
        );
        assert_eq!(
            stores(service_dir.path()),
            before,
            "move.check wrote to a store"
        );
        let done = settle_module(&service, MOVE_RUN, &args).await.unwrap();
        let direct = operator(operator_dir.path(), &list).unwrap();
        assert_eq!(
            done,
            json!({"state":"done", "view":direct.view, "tag_checkpoint":direct.tag_checkpoint})
        );
        assert_cut(&direct.view, &mid(to, CUT));
        assert_same_stores(service_dir.path(), operator_dir.path(), &sources);
        for path in [service_dir.path(), operator_dir.path()] {
            // Each transcript maps the same seven messages in order. The
            // summaries must still cover rows 1, 2–3 and 4–6, including both
            // individually numbered results rows, now with exact endpoint ids.
            assert_eq!(
                endpoints(path, to),
                [
                    (1, 1, mid(to, 1), mid(to, 1)),
                    (2, 3, mid(to, 2), mid(to, 3)),
                    (4, 6, mid(to, 4), mid(to, 6))
                ]
            );
            assert!(endpoints(path, from).is_empty());
            let mut conn =
                crate::context_db::open_connection(&path.join("context.db"), Default::default())
                    .unwrap();
            for (chat, found) in [(to, true), (from, false)] {
                let result = crate::search::run(
                    &mut conn,
                    &crate::search::Scope {
                        harness: &chat.harness,
                        session: &chat.session,
                        project: None,
                        workspace: None,
                        agent: None,
                        memory_reader: Default::default(),
                        cutoff: i64::MAX,
                        visible_messages: None,
                        visible_summaries: Vec::new(),
                        seen: &Default::default(),
                        memory_enabled: false,
                        git_commits_enabled: false,
                        git_repository: None,
                        semantic: None,
                    },
                    &json!({"query":"Carried summary", "sources":["message"]}),
                )
                .unwrap();
                assert_eq!(
                    result.contains("match=fts title=Carried summary"),
                    found,
                    "{result}"
                );
            }
            assert_search(path, to, from == &away);
            assert_saved_cut(path, to, false);
        }

        let operator_lists = Arc::new(Lists::default());
        let operator_module = Fixture::start(operator_dir.path(), &operator_lists);
        let req = serde_json::from_value(list).unwrap();
        setup_moved_chat(&service, &lists, &req, &direct.view).await;
        setup_moved_chat(&operator_module, &operator_lists, &req, &direct.view).await;
        for path in [service_dir.path(), operator_dir.path()] {
            assert_eq!(
                endpoints(path, to),
                [
                    (1, 1, mid(to, 1), mid(to, 1)),
                    (2, 3, mid(to, 2), mid(to, 3)),
                    (4, 6, mid(to, 4), mid(to, 6))
                ]
            );
            assert_saved_cut(path, to, true);
        }
    }
}

fn owner_end_check(lists: &Lists, list: &Value, from: &SessionRef, to: &SessionRef) -> Value {
    let bytes = serde_json::to_vec(list).unwrap();
    let args = json!({
        "switch_id": to.session,
        "source": from,
        "destination": to,
        "list": {"id":"owner-end", "bytes":bytes.len(), "sha256":format!("{:x}", Sha256::digest(&bytes)), "messages":list["messages"].as_array().unwrap().len(), "served_by":"source"},
    });
    lists
        .lists
        .lock()
        .unwrap()
        .insert("owner-end".into(), bytes);
    args
}

#[test]
fn legacy_owner_end_keeps_native_runner_endpoints_exact() {
    let dir = tempfile::tempdir().unwrap();
    let broca = name("broca", "native");
    let away = name("opencode2", "away");
    ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    Store::open(&dir.path().join("sessions.db")).unwrap();
    let conn =
        crate::context_db::open_connection(&dir.path().join("context.db"), Default::default())
            .unwrap();
    for (sequence, start, end) in [(1, 1, 5), (2, 6, 6)] {
        conn.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'Native summary','Details','Details',1)",
            params![broca.session, broca.harness, sequence, start as i64, end as i64, mid(&broca, start), mid(&broca, end)],
        ).unwrap();
    }
    let moved = operator(dir.path(), &request(&broca, &away, true)).unwrap();
    assert_eq!(
        endpoints(dir.path(), &away),
        [
            (1, 5, mid(&away, 1), mid(&away, 5)),
            (6, 6, mid(&away, 6), mid(&away, 6))
        ]
    );
    assert_cut(&moved.view, &mid(&away, CUT));
}

const OMITTED: [u64; 2] = [12048, 12142];
const FIRST_SOURCE: u64 = 12043;
const LAST_SOURCE: u64 = 12171;

fn omitted_search_fixture(path: &Path, from: &SessionRef, to: &SessionRef) -> Value {
    let context = path.join("context.db");
    ContextDb::create_for_tests(&context).unwrap();
    Store::open(&path.join("sessions.db"))
        .unwrap()
        .save(from, &crate::store::Durable::default())
        .unwrap();
    let conn = crate::context_db::open_connection(&context, Default::default()).unwrap();
    for (sequence, start, end) in [(1, FIRST_SOURCE, 12139), (2, 12140, 12170)] {
        conn.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'Carried summary','Details','Details',1)",
            params![from.session, from.harness, sequence, start as i64, end as i64, mid(from, start), mid(from, end)],
        ).unwrap();
    }
    for ordinal in [12047, 12048, 12140, 12142, 12170, 12171] {
        conn.execute(
            "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
             VALUES (?1,?2,?3,?4,'digest','hash','user',1)",
            params![from.session, from.harness, mid(from, ordinal), ordinal as i64],
        ).unwrap();
        // Source ordinal 12142 has metadata but no FTS row or rowid-map entry.
        if ordinal != 12142 {
            conn.execute(
                "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content) VALUES (?1,?2,?3,?1,'user',?4)",
                params![ordinal as i64, from.session, mid(from, ordinal), text(ordinal)],
            ).unwrap();
            conn.execute(
                "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms) VALUES (?1,?2,?2,?2)",
                params![from.session, ordinal as i64],
            ).unwrap();
        }
    }
    let messages: Vec<_> = (FIRST_SOURCE..=LAST_SOURCE)
        .filter(|ordinal| !OMITTED.contains(ordinal))
        .enumerate()
        .map(|(index, source)| {
            json!({"entry":index + 1, "mid":mid(to, source), "source_entry":source, "source_mid":mid(from, source)})
        })
        .collect();
    let mut list = request(from, to, true);
    list["newest"] = json!(Cursor::new(
        messages.len() as u64,
        mid(to, LAST_SOURCE),
        "tail-digest"
    ));
    list["messages"] = json!(messages);
    list
}

#[tokio::test]
async fn omitted_search_rows_drop_on_move_check_and_run() {
    let _serial = SERIAL.lock().await;
    check_omitted_search_rows(false).await;
}

#[tokio::test]
async fn omitted_search_rows_drop_stale_ids_but_displaced_text_can_move_by_id() {
    let _serial = SERIAL.lock().await;
    check_omitted_search_rows(true).await;
}

async fn check_omitted_search_rows(stale_ids: bool) {
    let dir = tempfile::tempdir().unwrap();
    let from = name("opencode2", "source");
    let to = name("broca", "destination");
    let list = omitted_search_fixture(dir.path(), &from, &to);
    let conn = Connection::open(dir.path().join("context.db")).unwrap();
    if stale_ids {
        // The mapped FTS row's omitted ordinal takes precedence over its stale id.
        // Row 12049 has no map entry, so its message id decides where it goes.
        conn.execute_batch(
            "UPDATE message_history_source SET message_id='source-12143' WHERE message_ordinal=12142;
             UPDATE message_history_fts SET message_id='source-12049' WHERE rowid=12048;
             INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
             VALUES (12049,'source','source-12049',12048,'user','Fixture message 12049');",
        ).unwrap();
    }
    let lists = Arc::new(Lists::default());
    let args = owner_end_check(&lists, &list, &from, &to);
    let service = Fixture::start(dir.path(), &lists);
    let before = stores(dir.path());
    assert_eq!(
        settle_module(&service, MOVE_CHECK, &args).await.unwrap(),
        json!({"state":"done", "ok":true, "messages":127, "summaries":2, "hidden_unsummarized":0})
    );
    assert_eq!(stores(dir.path()), before);
    let done = settle_module(&service, MOVE_RUN, &args).await.unwrap();
    assert_eq!(done["state"], "done");
    assert_eq!(
        endpoints(dir.path(), &to),
        [
            (1, 96, mid(&to, 12043), mid(&to, 12139)),
            (97, 126, mid(&to, 12140), mid(&to, 12170)),
        ]
    );

    // Scan each complete table, not a join that would miss orphan rows.
    let rows = |query: &str| -> Vec<String> {
        conn.prepare(query)
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let kept = [(12047, 5), (12140, 97), (12170, 126), (12171, 127)];
    assert_eq!(rows("SELECT json_array(session_id,harness,message_id,message_ordinal) FROM message_history_source ORDER BY message_ordinal"),
        kept.map(|(source, entry)| json!([to.session, to.harness, mid(&to, source), entry]).to_string()));
    let mut fts = kept
        .map(|(source, entry)| {
            json!([source, to.session, mid(&to, source), entry, text(source)]).to_string()
        })
        .to_vec();
    let mut map = kept
        .map(|(source, entry)| json!([to.session, entry, source, source]).to_string())
        .to_vec();
    if stale_ids {
        fts.insert(
            1,
            json!([12049, to.session, mid(&to, 12049), 6, text(12049)]).to_string(),
        );
        map.insert(1, json!([to.session, 6, 12049, null]).to_string());
    }
    assert_eq!(rows("SELECT json_array(rowid,session_id,message_id,message_ordinal,content) FROM message_history_fts ORDER BY message_ordinal"), fts);
    assert_eq!(rows("SELECT json_array(session_id,message_ordinal,fts_rowid,message_time_ms) FROM message_fts_rowid_map ORDER BY message_ordinal"), map);
}

#[tokio::test]
async fn omitted_search_rows_do_not_relax_other_move_guards() {
    let _serial = SERIAL.lock().await;
    for (extra, code, message) in [
        ("INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('source',12042,99)",
         "ordinal_unmapped", "message_fts_rowid_map"),
        ("INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('source',12172,99)",
         "ordinal_unmapped", "message_fts_rowid_map"),
        ("INSERT INTO notes(session_id,harness,content,anchor_ordinal,created_at,updated_at) VALUES ('source','opencode2','note',12048,1,1)",
         "ordinal_unmapped", "note anchor"),
        ("INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at) VALUES ('source','opencode2',12142,1)",
         "ordinal_unmapped", "search progress"),
        ("", "session_id_kept", "keeping the session id requires the same message ids at the same positions"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let from = name("opencode2", "source");
        let to = name("broca", if extra.is_empty() { "source" } else { "destination" });
        let mut list = omitted_search_fixture(dir.path(), &from, &to);
        if extra.is_empty() {
            // Start the shared-key list at 1 so the refusal is for its gap,
            // not for an offset at the start of the source map.
            list = request(&from, &to, true);
            let rows = list["messages"].as_array_mut().unwrap();
            rows.remove(1);
            for (index, row) in rows.iter_mut().enumerate() {
                row["entry"] = json!(index + 1);
            }
            list["newest"] = json!(Cursor::new(NEWEST - 1, mid(&to, NEWEST), "tail-digest"));
        }
        Connection::open(dir.path().join("context.db")).unwrap().execute_batch(extra).unwrap();
        let lists = Arc::new(Lists::default());
        let args = owner_end_check(&lists, &list, &from, &to);
        let service = Fixture::start(dir.path(), &lists);
        let before = stores(dir.path());
        let check = settle_module(&service, MOVE_CHECK, &args).await.unwrap();
        assert_eq!(check["ok"], false, "{message}");
        assert_eq!(check["obstacles"], json!([{"code":code,"count":1}]), "{message}");
        // The service only runs checked lists. Exercise the mover directly
        // to make sure it independently refuses the same stored position.
        let refusal = operator(dir.path(), &list).unwrap_err();
        assert!(refusal.contains(message), "{refusal}");
        assert_eq!(stores(dir.path()), before, "{message}");
    }
}
