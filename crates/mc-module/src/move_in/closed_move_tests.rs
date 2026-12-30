use super::*;
use cortexkit_role_compaction::{
    part::{Part, PartBody},
    read::{Entry, Role},
    view::Edit,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[path = "closed_first_view_tests.rs"]
mod closed_first_view_tests;

#[path = "closed_rows_tests.rs"]
mod closed_rows_tests;

#[path = "closed_whole_chat_tests.rs"]
mod closed_whole_chat_tests;

#[path = "recorded_switch_tests.rs"]
mod recorded_switch_tests;

const RUNNER: &str = "fixture-source";
const FROM: &str = "opencode2";
const TO: &str = "claude-code";
const SOURCE: &str = "synthetic-source";
const TARGET: &str = "synthetic-target";

struct ClosedFixture {
    dir: tempfile::TempDir,
    store: Store,
}

impl ClosedFixture {
    fn new(total: u64, border: u64, written: u64, applied: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        ContextDb::create_for_tests(&path).unwrap();
        let mut conn = crate::context_db::open_connection(&path, Default::default()).unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute_batch(&format!(
            "CREATE TEMP TABLE n AS WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<{total}) SELECT i FROM seq;
             INSERT INTO tags(session_id,harness,message_id,tag_number,type,status,byte_size)
                 SELECT '{SOURCE}','{FROM}','m'||i,i,'text','dropped',24 FROM n;
             INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
                 SELECT i,'{SOURCE}','m'||i,i,'user','lookup result with ordinary words '||i FROM n;
             INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
                 SELECT '{SOURCE}',i,i,i*1000 FROM n;
             INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
                 SELECT '{SOURCE}','{FROM}','m'||i,i,'stored','original-'||i,'user',123 FROM n;
             INSERT OR REPLACE INTO message_fts_rowid_map_backfill_state(id,completed) VALUES(1,1);
             INSERT INTO notes(content,session_id,harness,anchor_ordinal,created_at,updated_at)
                 VALUES('old note','{SOURCE}','{FROM}',1,1,1),('tail note','{SOURCE}','{FROM}',{total},1,1);
             INSERT INTO compression_depth(session_id,harness,message_ordinal,depth)
                 VALUES('{SOURCE}','{FROM}',1,2);
             INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
                 VALUES('{SOURCE}','{FROM}',1,1,{border},'m1','m{border}','Closed summary','Remember old work','Remember old work',1);"
        )).unwrap();
        if written > border {
            tx.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
                  VALUES(?1,?2,2,?3,?4,?5,?6,'New summary','New work','New work',2)",
                  params![SOURCE, FROM, border as i64+1, written as i64, format!("m{}", border+1), format!("m{written}")]).unwrap();
        }
        tx.commit().unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        store
            .save(
                &SessionRef::new(RUNNER, FROM, SOURCE),
                &crate::store::Durable {
                    version: 8,
                    newest_applied: 7,
                    cut: Some(applied),
                    ..Default::default()
                },
            )
            .unwrap();
        Self { dir, store }
    }

    fn context(&self) -> Connection {
        crate::retire::metadata::test_guard::open(self.dir.path().join("context.db")).unwrap()
    }

    fn db(&self) -> ContextDb {
        ContextDb::open_for_move(&self.dir.path().join("context.db")).unwrap()
    }

    fn check(&self, list: &MoveList, runner: &str) -> crate::move_renumber::RunnerMoveObstacles {
        inspect_move_list(&self.db(), &self.store, list, runner, &config()).unwrap()
    }

    fn run(&self, list: &MoveList, runner: &str) -> Result<Moved, String> {
        move_list_from_runner(self.db(), &self.store, &config(), list, runner)
    }

    /// The chat's rows up to message `through`: its messages and tags under
    /// `stored`, and under its current name `session` what a move renames.
    fn payloads(&self, stored: &str, session: &str, through: u64) -> Vec<Vec<String>> {
        let conn = self.context();
        [
            "SELECT json_array(rowid,message_id,message_ordinal,role,content) FROM message_history_fts WHERE session_id=?1 AND message_ordinal<=?2 ORDER BY message_ordinal",
            "SELECT json_array(rowid,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at) FROM message_history_source WHERE session_id=?1 AND message_ordinal<=?2 ORDER BY message_ordinal",
            "SELECT json_array(rowid,message_ordinal,fts_rowid,message_time_ms) FROM message_fts_rowid_map WHERE session_id=?1 AND message_ordinal<=?2 ORDER BY message_ordinal",
            "SELECT json_array(id,message_id,tag_number,type,status,byte_size) FROM tags WHERE session_id=?1 AND tag_number<=?2 ORDER BY tag_number",
            "SELECT json_array(rowid,depth,message_ordinal) FROM compression_depth WHERE session_id=?1 AND message_ordinal<=?2 ORDER BY message_ordinal",
            "SELECT json_array(id,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at) FROM compartments WHERE session_id=?1 AND end_message<=?2 ORDER BY sequence",
        ].into_iter().enumerate().map(|(index, sql)| {
            let owner = if index < 4 { stored } else { session };
            conn.prepare(sql).unwrap().query_map(params![owner, through as i64], |row| row.get::<_, String>(0))
                .unwrap().collect::<Result<Vec<_>, _>>().unwrap()
        }).collect()
    }
}

fn config() -> Config {
    crate::pass::Settings::default().into()
}

fn entry(n: u64, mid: &str, tag: u64) -> Entry {
    let mut part = Part::new(
        "p",
        PartBody::Text {
            text: "User text".into(),
        },
    );
    part.tag = Some(tag);
    Entry::new(n, mid, Role::User, n * 1000, vec![part.compact()])
}

fn assert_refusal(fixture: &ClosedFixture, value: &Value, code: &str) {
    let conn = fixture.context();
    let metadata_rows = || {
        conn.query_row("SELECT COUNT(*) FROM schema_migrations_meta", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    let before = metadata_rows();
    let list = parse(value);
    let checked = fixture.check(&list, RUNNER);
    assert_eq!(
        checked.counts.get(code),
        Some(&1),
        "{code}: {:?}",
        checked.details
    );
    let error = fixture.run(&list, RUNNER).unwrap_err();
    assert!(error.starts_with(&format!("{code}:")), "{error}");
    assert_eq!(metadata_rows(), before, "refusal left move records");
    assert!(!fixture.store.has_rows(&list.session).unwrap());
}

#[test]
fn closed_move_list_requires_a_known_complete_shape() {
    let baseline = list_json(6, 2, 2);
    assert_eq!(
        parse(&baseline).messages_checksum(),
        service_read(&baseline).unwrap().messages_checksum()
    );
    for (field, replacement, code) in [
        ("list_version", None, "list_unreadable"),
        ("list_version", Some(json!(3)), "list_version_unsupported"),
        ("sealed_through", None, "list_unreadable"),
        ("source_newest", None, "list_unreadable"),
        ("messages", None, "list_unreadable"),
        ("unknown", Some(json!(true)), "list_unreadable"),
        ("before_newest", Some(json!("a")), "list_unreadable"),
    ] {
        let mut bad = baseline.clone();
        let map = bad.as_object_mut().unwrap();
        if let Some(value) = replacement {
            map.insert(field.into(), value);
        } else {
            map.remove(field);
        }
        assert_bad_wire(&bad, code);
    }
    // A newer list in a form this reader can't decode still says so, instead
    // of looking damaged.
    let mut newer = baseline;
    newer["list_version"] = json!(3);
    newer["messages"] = json!("packed");
    assert_bad_wire(&newer, "list_version_unsupported");
}

/// A destination that names no project still belongs to the source chat's:
/// its first view must show that project's docs and memories, not wait for
/// some later rebuild.
#[test]
fn a_move_whose_list_names_no_project_renders_the_source_chats_docs() {
    let project = |dir: &std::path::Path, id: &str, text: &str| {
        let root = dir.join(id);
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("ARCHITECTURE.md"), text).unwrap();
        crate::route::Project {
            id: id.into(),
            root: root.to_str().unwrap().into(),
        }
    };
    for (version_1, named) in [(false, false), (false, true), (true, false)] {
        let written = if version_1 { 5 } else { 3 };
        let fixture = ClosedFixture::new(6, 2, written, 2);
        let own = project(
            fixture.dir.path(),
            "pj-0000000000000001",
            "Docs of the source",
        );
        let other = project(
            fixture.dir.path(),
            "pj-0000000000000002",
            "Docs of the list",
        );
        let key = SessionRef::new(RUNNER, FROM, SOURCE);
        let mut state = fixture.store.load(&key).unwrap();
        state.setup_scope = Some(crate::store::SetupScope {
            workdir: Some(own.root.clone()),
            project: Some(own),
            agent_id: None,
        });
        fixture.store.save(&key, &state).unwrap();
        let mut value = list_json(6, 2, 2);
        if named {
            value["project"] = json!(other);
        }
        if version_1 {
            for name in ["list_version", "sealed_through", "source_newest", "view"] {
                value.as_object_mut().unwrap().remove(name);
            }
            value["messages"] = (1..=6)
                .map(|n| json!({"mid": format!("m{n}"), "entry": n, "source_entry": n}))
                .collect();
        }
        let moved = fixture.run(&parse(&value), RUNNER).unwrap();
        let view = serde_json::to_string(&moved.view).unwrap();
        assert_eq!(view.contains("Docs of the source"), !named, "{view}");
        assert_eq!(view.contains("Docs of the list"), named, "{view}");
    }
}

/// The first view of a moved chat shows the memories the old chat saw: the
/// person's in the categories of the old chat's memory pack, and its
/// workspace's. A list that names another project gets neither from here.
#[test]
fn a_moved_chats_first_view_shows_the_memories_its_old_chat_may_see() {
    use crate::memory_context::ContextAnswer;
    let project = |id: &str| crate::route::Project {
        id: id.into(),
        root: format!("/synthetic/{id}"),
    };
    let (own, other) = (
        project("pj-0000000000000001"),
        project("pj-0000000000000002"),
    );
    let mut context = crate::memory_profile::resolve(
        &ContextAnswer::NotAnswering,
        &ContextAnswer::NotAnswering,
        &[],
    );
    context.project_id = Some(own.id.clone());
    context.workspace_id = Some("ws-own".into());
    for (version_1, named) in [
        (false, None),
        (false, Some(&own)),
        (false, Some(&other)),
        (true, None),
    ] {
        let fixture = ClosedFixture::new(6, 2, if version_1 { 5 } else { 3 }, 2);
        fixture
            .context()
            .execute_batch(
                "WITH m(id,level,owner,category,origin,content) AS (VALUES
                    (1,'global','self','base:preferences','PREFERENCES','Likes short answers.'),
                    (2,'global','self','swe:engineering-practice','ENGINEERING_PRACTICE','Wants evidence from the logs.'),
                    (3,'workspace','ws-own','swe:project-rules','PROJECT_RULES','Every repository keeps a changelog.'),
                    (4,'workspace','ws-other','swe:project-rules','PROJECT_RULES','Not for this workspace.'))
                 INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,importance,
                     source_type,seen_count,retrieval_count,first_seen_at,created_at,updated_at,last_seen_at,status,verification_status)
                 SELECT id,level,owner,category,origin,content,'h'||id,50,'historian',1,0,1,1,1,1,'active','unverified' FROM m;",
            )
            .unwrap();
        let key = SessionRef::new(RUNNER, FROM, SOURCE);
        let mut state = fixture.store.load(&key).unwrap();
        state.setup_scope = Some(crate::store::SetupScope {
            workdir: Some(own.root.clone()),
            project: Some(own.clone()),
            agent_id: None,
        });
        fixture.store.save(&key, &state).unwrap();
        fixture.store.keep_memory_context(&key, context.clone());
        let mut value = list_json(6, 2, 2);
        if let Some(project) = named {
            value["project"] = json!(project);
        }
        if version_1 {
            for name in ["list_version", "sealed_through", "source_newest", "view"] {
                value.as_object_mut().unwrap().remove(name);
            }
            value["messages"] = (1..=6)
                .map(|n| json!({"mid": format!("m{n}"), "entry": n, "source_entry": n}))
                .collect();
        }
        let moved = fixture.run(&parse(&value), RUNNER).unwrap();
        let view = serde_json::to_string(&moved.view).unwrap();
        let same_project = named != Some(&other);
        for (text, shown) in [
            ("Likes short answers.", true),
            ("Wants evidence from the logs.", same_project),
            ("Every repository keeps a changelog.", same_project),
            ("Not for this workspace.", false),
        ] {
            assert_eq!(view.contains(text), shown, "{text}: {view}");
        }
    }
}

/// A workspace-level agent has no project. Its first view shows its own
/// memories and its workspace's, which only the running module can say.
#[test]
fn a_moved_workspace_heads_first_view_shows_its_own_and_its_workspaces_memories() {
    let fixture = ClosedFixture::new(6, 2, 3, 2);
    fixture
        .context()
        .execute_batch(
            "WITH m(id,level,owner,content) AS (VALUES
                (1,'agent','agent_own','My own note.'),
                (2,'agent','agent_other','A note of someone else.'),
                (3,'workspace','ws-own','Every repository keeps a changelog.'))
             INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,importance,
                 source_type,seen_count,retrieval_count,first_seen_at,created_at,updated_at,last_seen_at,status,verification_status)
             SELECT id,level,owner,'swe:project-rules','PROJECT_RULES',content,'h'||id,50,'agent',1,0,1,1,1,1,'active','unverified' FROM m;",
        )
        .unwrap();
    let key = SessionRef::new(RUNNER, FROM, SOURCE);
    let mut state = fixture.store.load(&key).unwrap();
    state.setup_scope = Some(crate::store::SetupScope {
        workdir: Some("/synthetic/home".into()),
        project: None,
        agent_id: Some("agent_own".into()),
    });
    fixture.store.save(&key, &state).unwrap();
    let mut context = crate::memory_profile::resolve(
        &crate::memory_context::ContextAnswer::NotAnswering,
        &crate::memory_context::ContextAnswer::NotAnswering,
        &[],
    );
    context.profile.state = "resolved".into();
    context.project_id = None;
    context.workspace_head = Some(crate::memory_context::WorkspaceHead {
        agent: "agent_own".into(),
        workspace: "ws-own".into(),
    });
    let list = parse(&list_json(6, 2, 2)).with_source_memories(Some(context));
    let view = serde_json::to_string(&fixture.run(&list, RUNNER).unwrap().view).unwrap();
    for (text, shown) in [
        ("My own note.", true),
        ("Every repository keeps a changelog.", true),
        ("A note of someone else.", false),
    ] {
        assert_eq!(view.contains(text), shown, "{text}: {view}");
    }
}

/// The library's own samples, through this module's reader: each good list is
/// read, each broken one is refused with the code its README names.
#[test]
fn closed_move_reads_the_contracts_samples() {
    let folder =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/sealed-history-v1");
    let readme = std::fs::read_to_string(folder.join("README.md")).unwrap();
    let (mut good, mut bad) = (0, 0);
    for line in readme.lines() {
        let Some((name, text)) = line
            .strip_prefix("- `")
            .and_then(|rest| rest.split_once(".json`"))
        else {
            continue;
        };
        let bytes = std::fs::read(folder.join(format!("{name}.json"))).unwrap();
        if name.starts_with("move-") {
            MoveList::from_slice(&bytes).unwrap_or_else(|error| panic!("{name}: {error}"));
            good += 1;
        } else if name.starts_with("bad-") {
            let code = [
                ("ListVersionUnsupported", "list_version_unsupported"),
                ("SourceIncomplete", "source_incomplete"),
                ("MessageIdRepeated", "message_id_repeated"),
                ("", "list_unreadable"),
            ]
            .into_iter()
            .find(|(word, _)| text.contains(word))
            .unwrap()
            .1;
            let error = MoveList::from_slice(&bytes).unwrap_err();
            assert!(error.starts_with(&format!("{code}: ")), "{name}: {error}");
            bad += 1;
        }
    }
    assert_eq!((good, bad), (13, 22));
}

/// Give the fixture's messages, by their numbers, the ids of a recorded chat.
fn name_source_messages(fixture: &ClosedFixture, ids: &BTreeMap<u64, String>) {
    let conn = fixture.context();
    for (ordinal, mid) in ids {
        for (table, column) in [
            ("message_history_fts", "message_id"),
            ("message_history_source", "message_id"),
            ("tags", "message_id"),
            ("compartments", "start_message_id"),
            ("compartments", "end_message_id"),
        ] {
            conn.execute(
                &format!("UPDATE {table} SET {column}=?1 WHERE {column}=?2"),
                params![mid, format!("m{ordinal}")],
            )
            .unwrap();
        }
    }
}

/// The source chat of a recorded list, made from what the list says about it.
/// The list then names this chat as its source.
fn source_of_recorded_list(value: &mut Value) -> ClosedFixture {
    value["source_harness"] = json!(FROM);
    value["source_session"] = json!(SOURCE);
    let border = value["sealed_through"].clone();
    let mut sources = BTreeMap::from([(
        border["ordinal"].as_u64().unwrap(),
        border["mid"].as_str().unwrap().to_owned(),
    )]);
    for row in value["messages"].as_array().unwrap() {
        for source in row["source"].as_array().into_iter().flatten() {
            sources.insert(
                source["ordinal"].as_u64().unwrap(),
                source["mid"].as_str().unwrap().to_owned(),
            );
        }
    }
    let applied = value["view"]["edits"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|edit| edit["through"].as_str())
        .unwrap()
        .to_owned();
    let applied = *sources.iter().find(|(_, mid)| **mid == applied).unwrap().0;
    let border = border["ordinal"].as_u64().unwrap();
    let total = *sources.keys().next_back().unwrap();
    let fixture = ClosedFixture::new(total, border, applied, applied);
    name_source_messages(&fixture, &sources);
    let conn = fixture.context();
    // The fixture numbers every message, but a real chat has some without a
    // number, so its highest number is below that of its newest message.
    conn.execute(
        "DELETE FROM tags WHERE tag_number > ?1",
        [value["tag_floor"].as_i64().unwrap()],
    )
    .unwrap();
    drop(conn);
    let key = SessionRef::new(RUNNER, FROM, SOURCE);
    let mut state = fixture.store.load(&key).unwrap();
    state.newest_applied = value["view"]["version"].as_u64().unwrap();
    fixture.store.save(&key, &state).unwrap();
    fixture
}

/// Lists as Thalamus writes them, one per pair of harnesses. The source chat
/// is made here from what a list says about it. The README beside them
/// explains their numbers.
#[test]
fn closed_move_runs_thalamus_recorded_lists() {
    let folder =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/thalamus-move-list-v2.6");
    for (name, destination_cut) in [
        (
            "opencode2-to-claude-code",
            "95fd115b06c3f9b2edbacbd007a46bf209a0d5f4ef1774fcf4e3ea7fb229b867.m00000000000000000000000000000007",
        ),
        (
            "claude-code-to-opencode2",
            "msg_a46bdbab8825b90b0347a4762d79872c26c065ba226f0adf2597d4a7a19e8b0f",
        ),
        ("opencode2-to-antigravity", "step-00000000-6"),
        ("claude-code-to-antigravity", "step-00000000-6"),
    ] {
        let mut value: Value =
            serde_json::from_slice(&std::fs::read(folder.join(format!("{name}.json"))).unwrap())
                .unwrap();
        let fixture = source_of_recorded_list(&mut value);
        let list = parse(&value);
        let checked = fixture.check(&list, RUNNER);
        assert!(checked.details.is_empty(), "{name}: {:?}", checked.details);
        let moved = fixture
            .run(&list, RUNNER)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(moved.closed, checked.closed, "{name}");
        assert_eq!(moved.tag_checkpoint, 26, "{name}");
        assert_eq!(moved.view.version, 1, "{name}");
        assert_eq!(cut(&moved.view), destination_cut, "{name}");
    }
}

fn service_read(value: &Value) -> Result<MoveList, cortexkit_role_compaction::wire::Refusal> {
    let source = crate::harness_switch::Chat {
        runner: RUNNER.into(),
        harness: FROM.into(),
        session: SOURCE.into(),
    };
    let destination = crate::harness_switch::Chat {
        runner: "fixture-destination".into(),
        harness: TO.into(),
        session: TARGET.into(),
    };
    crate::harness_switch::list::parse(&serde_json::to_vec(value).unwrap(), &source, &destination)
}

fn assert_bad_wire(value: &Value, code: &str) {
    let error = MoveList::from_slice(&serde_json::to_vec(value).unwrap()).unwrap_err();
    assert!(error.starts_with(&format!("{code}:")), "{error}");
    assert_eq!(service_read(value).unwrap_err().code, code, "{error}");
}

#[test]
fn closed_move_wire_refuses_an_empty_source_field() {
    let mut value = list_json(6, 2, 2);
    value["messages"][0]["source"] = json!([]);
    assert_bad_wire(&value, "source_incomplete");
}

#[test]
fn closed_move_wire_refuses_destination_number_gaps() {
    let mut value = list_json(6, 2, 2);
    value["messages"][0]["entry"]["ordinal"] = json!(4);
    assert_bad_wire(&value, "list_unreadable");
}

#[test]
fn closed_move_wire_refuses_a_destination_id_equal_to_the_border() {
    let mut value = list_json(6, 2, 2);
    value["messages"][0]["entry"]["mid"] = json!("m2");
    assert_bad_wire(&value, "message_id_repeated");
}

#[test]
fn closed_move_wire_refuses_two_source_parts_claiming_one_destination() {
    let mut value = list_json(6, 2, 2);
    value["messages"][0]["source"][0]["parts"] =
        json!([{"id":"p","to":["p"]},{"id":"other","to":["p"]}]);
    assert_bad_wire(&value, "list_unreadable");
}

#[test]
fn closed_move_wire_refuses_attachments_pointing_at_message_parts() {
    let mut value = list_json(6, 2, 2);
    value["messages"][0]["source"][0]["parts"][0]["attachments"] = json!([{"id":"a","to":["p"]}]);
    assert_bad_wire(&value, "list_unreadable");
}

#[test]
fn closed_move_wire_refuses_an_unmapped_part_in_a_continuation() {
    let (_, mut value) = split_mixed_cut(false);
    value["messages"][1]["source"][0]["parts"] = json!([{"id":"q","to":[]}]);
    assert_bad_wire(&value, "list_unreadable");
}

#[test]
fn closed_move_wire_accepts_a_row_whose_source_parts_have_no_counterpart() {
    let mut value = list_json(6, 2, 2);
    value["messages"][1]["source"][0]["parts"][0]["to"] = json!([]);
    parse(&value);
}

#[test]
fn closed_move_strictness_leaves_todays_lists_alone() {
    let mut value = list_json(6, 2, 2);
    value["future"] = json!(1);
    assert_bad_wire(&value, "list_unreadable");
    for name in ["list_version", "sealed_through", "source_newest", "view"] {
        value.as_object_mut().unwrap().remove(name);
    }
    value["messages"] = json!([]);
    parse(&value);
}

#[test]
fn closed_move_refuses_bad_view_checksum() {
    let fixture = ClosedFixture::new(6, 2, 3, 2);
    let mut value = list_json(6, 2, 2);
    value["view"]["checksum"] = json!("different");
    assert_refusal(&fixture, &value, "view_mismatch");
}

#[test]
fn closed_move_refuses_a_built_but_unapplied_view() {
    let fixture = ClosedFixture::new(6, 2, 3, 2);
    let mut value = list_json(6, 2, 2);
    value["view"] = json!(source_view(2, 8));
    assert_refusal(&fixture, &value, "view_mismatch");
}

#[test]
fn closed_move_run_rechecks_the_applied_view() {
    let fixture = ClosedFixture::new(6, 2, 3, 2);
    let value = list_json(6, 2, 2);
    let list = parse(&value);
    let checked = fixture.check(&list, RUNNER);
    assert!(checked.details.is_empty(), "{:?}", checked.details);
    let key = SessionRef::new(RUNNER, FROM, SOURCE);
    let mut state = fixture.store.load(&key).unwrap();
    state.newest_applied = state.version;
    fixture.store.save(&key, &state).unwrap();
    let refused = fixture.run(&list, RUNNER).unwrap_err();
    assert!(refused.starts_with("view_mismatch:"), "{refused}");
    assert!(fixture
        .payloads(TARGET, TARGET, 6)
        .iter()
        .all(Vec::is_empty));
}

#[test]
fn closed_move_uses_the_applied_cut_and_restores_drops_from_a_pending_view() {
    let fixture = ClosedFixture::new(6, 2, 4, 2);
    let key = SessionRef::new(RUNNER, FROM, SOURCE);
    let mut state = fixture.store.load(&key).unwrap();
    state.cut = Some(4);
    state.queued.insert(("m4".into(), "p".into()));
    state.unconfirmed.push(serde_json::from_value(json!({
        "view":source_view(4, 8), "covered":[["m5", "p"]], "cut_covered":[["m3", "p"]],
        "before":{"latest":source_view(2, 7),"queued":[],"refused_once":[],"emergency_latched":false,
          "baseline":null,"fold_due":false,"caveman":crate::lanes::CavemanState::default(),"cut":2,"pruned_turns":0}
    })).unwrap());
    fixture.store.save(&key, &state).unwrap();
    assert_eq!(
        state.move_frozen_state(),
        (
            Some(2),
            [
                ("m3".into(), "p".into()),
                ("m4".into(), "p".into()),
                ("m5".into(), "p".into()),
            ]
            .into_iter()
            .collect()
        )
    );
    let list = parse(&list_json(6, 2, 2));
    let checked = fixture.check(&list, RUNNER);
    assert!(checked.details.is_empty(), "{:?}", checked.details);
    assert_eq!(cut(&fixture.run(&list, RUNNER).unwrap().view), "m4");
}

/// The view a harness switch hands over is applied by the freeze itself, and
/// no notice reports that. A list that states this view is taken, and the
/// destination's first view is the one it would be had a notice reported it.
#[test]
fn closed_move_takes_a_handed_over_view_the_freeze_applied() {
    let key = SessionRef::new(RUNNER, FROM, SOURCE);
    let offer = |cut: u64| {
        json!({
            "view":source_view(cut, 8), "covered":[["m5", "p"]],
            "before":{"latest":source_view(2, 7),"queued":[["m5", "p"]],"refused_once":[],"emergency_latched":false,
              "baseline":null,"fold_due":false,"caveman":crate::lanes::CavemanState::default(),"cut":2,"pruned_turns":0}
        })
    };
    let mut value = list_json(6, 4, 4);
    value["view"] = json!(source_view(4, 8));
    let list = parse(&value);
    let views: Vec<_> = [true, false]
        .map(|reported| {
            let fixture = ClosedFixture::new(6, 2, 4, 4);
            let mut state = fixture.store.load(&key).unwrap();
            if reported {
                state.newest_applied = 8;
            } else {
                state
                    .unconfirmed
                    .push(serde_json::from_value(offer(4)).unwrap());
            }
            fixture.store.save(&key, &state).unwrap();
            let checked = fixture.check(&list, RUNNER);
            assert!(checked.details.is_empty(), "{:?}", checked.details);
            fixture.run(&list, RUNNER).unwrap().view
        })
        .into();
    assert_eq!(cut(&views[0]), "m4");
    assert_eq!(views[0].edits, views[1].edits);

    // Another view under the same version is not the one handed over.
    let fixture = ClosedFixture::new(6, 2, 4, 4);
    let mut state = fixture.store.load(&key).unwrap();
    state
        .unconfirmed
        .push(serde_json::from_value(offer(3)).unwrap());
    fixture.store.save(&key, &state).unwrap();
    assert_refusal(&fixture, &value, "view_mismatch");
}

#[test]
fn closed_move_refuses_border_past_applied_cut() {
    let fixture = ClosedFixture::new(6, 3, 3, 2);
    assert_refusal(&fixture, &list_json(6, 3, 2), "border_past_cut");
}

#[test]
fn closed_move_refuses_a_different_stored_border_id() {
    let fixture = ClosedFixture::new(6, 2, 3, 2);
    fixture
        .context()
        .execute(
            "UPDATE compartments SET end_message_id='different' WHERE sequence=1",
            [],
        )
        .unwrap();
    assert_refusal(&fixture, &list_json(6, 2, 2), "border_mismatch");
}

#[test]
fn closed_move_refuses_indexed_id_repeated_in_the_tail() {
    let fixture = ClosedFixture::new(6, 2, 3, 2);
    let mut value = list_json(6, 2, 2);
    value["messages"][0]["entry"]["mid"] = json!("m1");
    assert_refusal(&fixture, &value, "message_id_repeated");
}

#[test]
fn closed_move_refuses_a_missing_final_source_message() {
    let mut value = list_json(6, 2, 2);
    value["messages"][3]
        .as_object_mut()
        .unwrap()
        .remove("source");
    assert_bad_wire(&value, "source_incomplete");
}

#[test]
fn closed_move_refuses_reordered_source_messages() {
    let mut value = list_json(6, 2, 2);
    value["messages"][1]["source"] = json!([source(5)]);
    value["messages"][2]["source"] = json!([source(4)]);
    assert_bad_wire(&value, "source_incomplete");
}

#[test]
fn closed_move_no_view_is_shape_valid_but_does_not_cover_the_border() {
    let fixture = ClosedFixture::new(6, 2, 3, 2);
    let mut value = list_json(6, 2, 2);
    value.as_object_mut().unwrap().remove("view");
    assert_refusal(&fixture, &value, "view_mismatch");
    let key = SessionRef::new(RUNNER, FROM, SOURCE);
    fixture
        .store
        .save(&key, &crate::store::Durable::default())
        .unwrap();
    assert_refusal(&fixture, &value, "border_past_cut");
}

#[test]
fn closed_move_refuses_a_destination_with_no_live_entry() {
    let fixture = ClosedFixture::new(3, 2, 2, 2);
    assert_refusal(&fixture, &list_json(2, 2, 2), "first_view_invalid");
}

#[test]
fn closed_move_keeps_stored_messages_and_moves_back_under_a_fresh_name() {
    let fixture = ClosedFixture::new(6, 2, 3, 2);
    let source = SessionRef::new(RUNNER, FROM, SOURCE);
    let mut source_state = fixture.store.load(&source).unwrap();
    let last_source_send = 1_795_042_320_100;
    source_state.reminder_counter = last_source_send;
    fixture.store.save(&source, &source_state).unwrap();
    let before = fixture.payloads(SOURCE, SOURCE, 2);
    let switched_at = 1_795_042_320_000_u64;
    let mut list = list_json(6, 2, 2);
    list["now"] = json!(switched_at);
    let list = parse(&list);
    let checked = fixture.check(&list, RUNNER);
    assert!(checked.details.is_empty(), "{:?}", checked.details);
    let moved = fixture.run(&list, RUNNER).unwrap();
    assert_eq!(moved.closed, checked.closed);
    assert_eq!(moved.tag_checkpoint, 6);
    assert_eq!(cut(&moved.view), "m3");
    assert_eq!(fixture.payloads(SOURCE, TARGET, 2), before);

    // At the second freeze the destination runner has reported applying its
    // first view. Until it reports that version the mover cannot accept it.
    let mut state = fixture.store.load(&list.session).unwrap();
    assert_eq!(state.reminder_counter, last_source_send + 1);
    // The destination has sent a reminder since the move to it.
    let last_target_send = state.reminder_counter + 1;
    state.reminder_counter = last_target_send;
    state.newest_applied = moved.view.version;
    fixture.store.save(&list.session, &state).unwrap();

    let mut back = list_json(6, 2, 3);
    back["now"] = json!(switched_at + 1);
    back["view"] = json!(moved.view);
    back["source_harness"] = json!(TO);
    back["source_session"] = json!(TARGET);
    back["session"] = json!({"runner":RUNNER,"harness":FROM,"session":SOURCE});
    let refused = fixture
        .run(&parse(&back), &list.session.runner)
        .unwrap_err();
    assert!(refused.starts_with("session_already_moved:"), "{refused}");
    back["session"]["session"] = json!("fresh-source");
    let back = parse(&back);
    let joined = fixture.run(&back, &list.session.runner).unwrap();
    assert_eq!(joined.tag_checkpoint, moved.tag_checkpoint);
    assert_eq!(joined.view.edits, moved.view.edits);
    assert_eq!(
        fixture.store.load(&back.session).unwrap().reminder_counter,
        last_target_send + 1
    );
    assert_eq!(fixture.payloads(SOURCE, "fresh-source", 2), before);
}

#[test]
fn closed_move_maps_split_and_merged_numbers() {
    let fixture = ClosedFixture::new(6, 2, 3, 2);
    fixture
        .context()
        .execute(
            "UPDATE notes SET anchor_ordinal=5 WHERE content='tail note'",
            [],
        )
        .unwrap();
    let mut value = list_json(6, 2, 2);
    value["newest"] = json!(Cursor::new(6, "d6", "digest"));
    value["messages"] = json!([
        row(3, "d3", vec![source(3)]),
        row(4, "d4", vec![source(3)]),
        row(5, "d5", vec![source(4), source(5)]),
        row(6, "d6", vec![source(6)]),
    ]);
    // Two results from the same source message arrive separately and in
    // reverse order, even though their call identifiers happen to match.
    value["messages"][0]["source"][0]["parts"] = json!([
        {"id":"result","to":["new-second"]},
    ]);
    value["messages"][1]["source"][0]["parts"] = json!([{"id":"result","to":["new-first"]}]);
    for (index, id, mid) in [(0, "new-second", "d3"), (1, "new-first", "d4")] {
        use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
        let ordinal = index as u64 + 3;
        let mut part = Part::new(
            id,
            PartBody::Tool(ToolPart::new(
                "same-call",
                "read",
                json!({}),
                ToolStatus::Completed,
            )),
        );
        part.tag = Some(ordinal);
        value["messages"][index]["entry"] = json!(Entry::new(
            ordinal,
            mid,
            Role::Assistant,
            ordinal * 1000,
            vec![part.compact()]
        ));
    }
    let list = parse(&value);
    let rows = list.messages.as_ref().unwrap();
    assert!(!rows[1].added);
    assert_eq!(rows[1].source_entry, Some(None));
    assert_eq!(rows[3].merged_into, Some(5));
    let moved = fixture.run(&list, RUNNER).unwrap();
    assert_eq!(cut(&moved.view), "d4");
    let conn = fixture.context();
    let endpoints = conn.query_row(
        "SELECT start_message,end_message,start_message_id,end_message_id FROM compartments WHERE session_id=?1 AND sequence=2", [TARGET],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)),
    ).unwrap();
    assert_eq!(endpoints, (3, 4, "d3".into(), "d4".into()));
    let anchor = conn
        .query_row(
            "SELECT anchor_ordinal FROM notes WHERE session_id=?1 AND content='tail note'",
            [TARGET],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(anchor, 5);
    // The search rows of the old messages stay until the indexer has read the
    // new ones; `closed_rows_tests` runs it.
    let old: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_history_source WHERE session_id=?1 AND message_ordinal>2",
            [SOURCE],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(old, 4);
}

fn split_mixed_cut(with_tool_result: bool) -> (ClosedFixture, Value) {
    let fixture = ClosedFixture::new(6, 2, 3, 3);
    let mut value = list_json(6, 2, 3);
    let mut continued = source(3);
    continued["parts"] = if with_tool_result {
        json!([])
    } else {
        json!([{"id":"q","to":["q"]}])
    };
    value["messages"] = json!([
        row(3, "d3", vec![source(3)]),
        row(4, "d4", vec![continued, source(4)]),
        row(5, "m5", vec![source(5)]),
        row(6, "m6", vec![source(6)]),
    ]);
    if with_tool_result {
        use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
        let part = Part::new(
            "p",
            PartBody::Tool(ToolPart::new(
                "call",
                "read",
                json!({}),
                ToolStatus::Completed,
            )),
        )
        .compact();
        value["messages"][0]["entry"] =
            json!(Entry::new(3, "d3", Role::Assistant, 3000, vec![part]));
    } else {
        let parts = ["q", "p"].map(|id| {
            Part::new(
                id,
                PartBody::Text {
                    text: "Mixed row".into(),
                },
            )
            .compact()
        });
        value["messages"][1]["entry"] =
            json!(Entry::new(4, "d4", Role::User, 4000, parts.to_vec()));
    }
    (fixture, value)
}

#[test]
fn closed_move_cuts_between_split_pieces_without_a_tool_result() {
    let (fixture, value) = split_mixed_cut(false);
    let list = parse(&value);
    assert_eq!(list.messages.as_ref().unwrap()[2].merged_into, Some(3));
    let moved = fixture.run(&list, RUNNER).unwrap();
    assert_eq!(cut(&moved.view), "d3");
    let end: i64 = fixture
        .context()
        .query_row(
            "SELECT end_message FROM compartments WHERE session_id=?1 AND sequence=2",
            [TARGET],
            |row| row.get(0),
        )
        .unwrap();
    // The rest of the split message shares its entry with a message that has
    // no summary yet, so the summary may not claim that entry.
    assert_eq!(end, 3);
}

#[test]
fn closed_move_does_not_cut_between_a_call_and_its_results() {
    let (fixture, value) = split_mixed_cut(true);
    assert_eq!(
        cut(&fixture.run(&parse(&value), RUNNER).unwrap().view),
        "m2"
    );
}

#[test]
fn closed_move_cut_leaves_a_mixed_middle_row_visible() {
    let fixture = ClosedFixture::new(6, 2, 3, 3);
    let mut value = list_json(6, 2, 3);
    value["newest"] = json!(Cursor::new(5, "m6", "digest"));
    value["messages"] = json!([
        row(3, "d3", vec![source(3), source(4)]),
        row(4, "m5", vec![source(5)]),
        row(5, "m6", vec![source(6)]),
    ]);
    assert_eq!(
        cut(&fixture.run(&parse(&value), RUNNER).unwrap().view),
        "m2"
    );
}

type Range = (i64, i64, String, String);

fn summaries(conn: &Connection, session: &str) -> Vec<Range> {
    conn.prepare(
        "SELECT start_message,end_message,start_message_id,end_message_id FROM compartments
         WHERE session_id=?1 ORDER BY sequence",
    )
    .unwrap()
    .query_map([session], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

/// A chat of ten messages, closed through 2, with a summary of 1-2 and one of
/// each range in `later`. The destination writes `joined` as one message.
fn joined_chat(
    later: &[(u64, u64)],
    joined: std::ops::RangeInclusive<u64>,
) -> (ClosedFixture, Value) {
    let fixture = ClosedFixture::new(10, 2, 2, 2);
    let conn = fixture.context();
    for (i, (first, last)) in later.iter().enumerate() {
        conn.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,'Later summary','Later work','Later work',2)",
            params![SOURCE, FROM, i as i64 + 2, *first as i64, *last as i64, format!("m{first}"), format!("m{last}")],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,harness,project_path,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
         SELECT id,session_id,harness,'project',start_message,end_message,'hash','model',1,zeroblob(4),1 FROM compartments",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE notes SET anchor_ordinal=?1 WHERE content='tail note'",
        [*joined.end() as i64],
    )
    .unwrap();
    {
        use crate::summary::stretch::{fingerprint, summaries, writer_input};
        let last = later.len() as i64 + 1;
        let members = summaries(&conn, FROM, SOURCE, 1, last).unwrap();
        conn.execute(
            "INSERT INTO history_stretches(session_id,harness,stretch_index,first_sequence,last_sequence,first_message,last_message,members,input_tokens,input_fingerprint,created_at,p1,p4,written_at)
             VALUES(?1,?2,0,1,?3,1,?4,?3,100,?5,1,'Paid full stretch','Paid short stretch',1)",
            params![SOURCE, FROM, last, later.last().map_or(2, |range| range.1) as i64, fingerprint(&writer_input(&members))],
        )
        .unwrap();
    }
    let mut value = list_json(10, 2, 2);
    let mut rows = Vec::new();
    let mut from = Vec::new();
    for n in 3..=10 {
        from.push(source(n));
        if joined.contains(&n) && n != *joined.end() {
            continue;
        }
        let ordinal = rows.len() as u64 + 3;
        let mid = if from.len() > 1 {
            "joined".into()
        } else {
            format!("m{n}")
        };
        rows.push(row(ordinal, &mid, std::mem::take(&mut from)));
    }
    value["newest"] = json!(Cursor::new(rows.len() as u64 + 2, "m10", "digest"));
    value["messages"] = json!(rows);
    (fixture, value)
}

/// A summary that claimed the joined message would hide its second half at
/// the next rebuild, and the summarizer would start after it.
#[test]
fn closed_move_summaries_end_before_a_message_joined_with_an_unsummarized_one() {
    let range = |first: i64, last: i64| (first, last, format!("m{first}"), format!("m{last}"));
    for (later, joined, expected) in [
        // It ends in the joined message.
        (vec![(3, 5)], 5..=6, vec![range(3, 4)]),
        // It covers nothing else.
        (vec![(3, 4), (5, 5)], 5..=6, vec![range(3, 4), range(4, 4)]),
        // Several do.
        (
            vec![(3, 3), (4, 5), (6, 6), (7, 7)],
            5..=8,
            vec![range(3, 3), range(4, 4), range(4, 4), range(4, 4)],
        ),
        // The message before is the border.
        (vec![(3, 3), (4, 4)], 3..=5, vec![range(2, 2), range(2, 2)]),
        // Every joined message has a summary: nothing would be lost.
        (
            vec![(3, 5), (6, 7)],
            5..=6,
            vec![
                (3, 5, "m3".into(), "joined".into()),
                (5, 6, "joined".into(), "m7".into()),
            ],
        ),
    ] {
        let what = format!("{later:?} joined {joined:?}");
        let (fixture, value) = joined_chat(&later, joined.clone());
        let whole = later.last().unwrap().1 >= *joined.end();
        let list = parse(&value);
        let checked = fixture.check(&list, RUNNER);
        assert!(checked.details.is_empty(), "{what}: {:?}", checked.details);
        let moved = fixture.run(&list, RUNNER).unwrap();
        assert_eq!(moved.closed, checked.closed, "{what}");
        let conn = fixture.context();
        let mut expected = expected;
        expected.insert(0, range(1, 2));
        let stored = summaries(&conn, TARGET);
        assert_eq!(stored, expected, "{what}");
        let last = stored.last().unwrap();
        // The first view cuts where the last summary ends, so a rebuild with
        // the same summaries hides nothing more.
        assert_eq!(cut(&moved.view), last.3, "{what}");
        let ranges: Vec<_> = stored
            .iter()
            .map(|range| crate::summary::validate::StoredCompartmentRange {
                start_message: range.0 as u64,
                end_message: range.1 as u64,
            })
            .collect();
        assert_eq!(
            crate::summary::validate::validate_stored_compartments(&ranges),
            None,
            "{what}"
        );
        let head = serde_json::to_string(&moved.view).unwrap();
        assert_eq!(
            head.matches("Later work").count(),
            later.len(),
            "{what}: {head}"
        );
        // The stretch over these summaries still belongs to them.
        let (first, end, print): (i64, i64, String) = conn
            .query_row(
                "SELECT first_message,last_message,input_fingerprint FROM history_stretches WHERE session_id=?1",
                [TARGET],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let members =
            crate::summary::stretch::summaries(&conn, TO, TARGET, 1, stored.len() as i64).unwrap();
        assert_eq!((first, end), (1, last.1), "{what}");
        assert_eq!(
            print,
            crate::summary::stretch::fingerprint(&crate::summary::stretch::writer_input(&members)),
            "{what}"
        );
        let apart: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM compartment_chunk_embeddings e JOIN compartments c ON c.id=e.compartment_id
                 WHERE e.start_ordinal<>c.start_message OR e.end_ordinal<>c.end_message",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(apart, 0, "{what}");
        let anchor: i64 = conn
            .query_row(
                "SELECT anchor_ordinal FROM notes WHERE content='tail note' AND session_id=?1",
                [TARGET],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(anchor, *joined.start() as i64, "{what}: the note");

        // Straight back: the next list has the joined message as its own.
        let mut state = fixture.store.load(&list.session).unwrap();
        state.newest_applied = moved.view.version;
        fixture.store.save(&list.session, &state).unwrap();
        let mut back = value.clone();
        back["view"] = json!(moved.view);
        back["source_harness"] = json!(TO);
        back["source_session"] = json!(TARGET);
        back["session"] = json!({"runner":RUNNER,"harness":FROM,"session":"back"});
        back["source_newest"] = json!({"ordinal":value["newest"]["ordinal"],"mid":"m10"});
        for row in back["messages"].as_array_mut().unwrap() {
            let (ordinal, mid) = (row["entry"]["ordinal"].clone(), row["entry"]["mid"].clone());
            let parts: Vec<_> = row["entry"]["parts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|part| json!({"id":part["id"],"to":[part["id"]]}))
                .collect();
            row["source"] = json!([{"ordinal":ordinal,"mid":mid,"parts":parts}]);
        }
        let again = fixture.run(&parse(&back), &list.session.runner).unwrap();
        assert_eq!(summaries(&conn, "back"), stored, "{what}: moved back");
        assert_eq!(cut(&again.view), last.3, "{what}: moved back");
        assert_eq!(
            whole,
            stored.iter().any(|range| range.3 == "joined"),
            "{what}"
        );
    }
}

#[test]
fn closed_move_cut_leaves_a_mixed_final_row_visible() {
    let fixture = ClosedFixture::new(5, 2, 4, 4);
    let mut value = list_json(5, 2, 4);
    value["newest"] = json!(Cursor::new(4, "d4", "digest"));
    value["messages"] = json!([
        row(3, "m3", vec![source(3)]),
        row(4, "d4", vec![source(4), source(5)])
    ]);
    assert_eq!(
        cut(&fixture.run(&parse(&value), RUNNER).unwrap().view),
        "m3"
    );
}

#[test]
fn closed_move_cut_stops_before_a_fully_summarized_final_row() {
    let fixture = ClosedFixture::new(6, 2, 6, 2);
    assert_eq!(
        cut(&fixture
            .run(&parse(&list_json(6, 2, 2)), RUNNER)
            .unwrap()
            .view),
        "m5"
    );
}

#[test]
fn closed_move_floor_allows_a_cut_back_to_the_border_only() {
    let fixture = ClosedFixture::new(6, 2, 4, 2);
    let list = parse(&list_json(6, 2, 2));
    let moved = fixture.run(&list, RUNNER).unwrap();
    assert_eq!(cut(&moved.view), "m4");
    let state = fixture.store.load(&list.session).unwrap();
    let floor = state.move_floor.unwrap();
    assert_eq!((floor.ordinal, floor.mid.as_str()), (2, "m2"));
    assert!(crate::session::test_move_floor_breach(&floor, Some(("m3", Some(3)))).is_none());
    assert!(crate::session::test_move_floor_breach(&floor, Some(("m2", Some(2)))).is_none());
    assert!(crate::session::test_move_floor_breach(&floor, Some(("m1", Some(1)))).is_some());
}

#[test]
fn closed_move_resumes_after_every_commit() {
    let baseline = ClosedFixture::new(6, 2, 3, 2);
    let list = parse(&list_json(6, 2, 2));
    let expected = serde_json::to_vec(&baseline.run(&list, RUNNER).unwrap()).unwrap();
    let payloads = baseline.payloads(SOURCE, TARGET, 6);
    let mut attempts = 0;
    for number in 0..100 {
        let fixture = ClosedFixture::new(6, 2, 3, 2);
        CRASH_AFTER.with_borrow_mut(|n| *n = Some(number));
        let first = fixture.run(&list, RUNNER);
        CRASH_AFTER.with_borrow_mut(|n| *n = None);
        match first {
            Ok(_) => break,
            Err(error) => assert!(
                error.contains("simulated process exit"),
                "#{number}: {error}"
            ),
        }
        attempts += 1;
        let retried = fixture.run(&list, RUNNER).unwrap();
        assert_eq!(
            serde_json::to_vec(&retried).unwrap(),
            expected,
            "after commit {number}"
        );
        assert_eq!(
            fixture.payloads(SOURCE, TARGET, 6),
            payloads,
            "after commit {number}"
        );
    }
    assert!((5..100).contains(&attempts), "checked {attempts} commits");
}

#[test]
fn closed_move_reader_preserves_the_legacy_reply_bytes() {
    let direct = ClosedFixture::new(6, 2, 6, 2);
    let decoded = ClosedFixture::new(6, 2, 6, 2);
    let mut value = list_json(6, 2, 2);
    for field in ["list_version", "sealed_through", "source_newest", "view"] {
        value.as_object_mut().unwrap().remove(field);
    }
    value["messages"] = json!((1..=6)
        .map(|i| json!({"entry":i,"source_entry":i,"mid":format!("m{i}")}))
        .collect::<Vec<_>>());
    let request: MoveRequest = serde_json::from_value(value.clone()).unwrap();
    let moved =
        move_in_from_runner(direct.db(), &direct.store, &config(), &request, RUNNER).unwrap();
    let parsed = decoded.run(&parse(&value), RUNNER).unwrap();
    let bytes = serde_json::to_vec(&parsed).unwrap();
    assert_eq!(bytes, serde_json::to_vec(&moved).unwrap());
    assert!(serde_json::from_slice::<Value>(&bytes)
        .unwrap()
        .get("prompt_tokens")
        .is_none());
    let floor = decoded
        .store
        .load(&request.session)
        .unwrap()
        .move_floor
        .unwrap();
    assert_eq!((floor.ordinal, floor.mid.as_str()), (5, "m5"));
}

/// A switch that left two summaries on the same messages can be followed by
/// one that moves every message, in either form of the list.
#[test]
fn closed_move_carries_summaries_that_share_messages() {
    for closed_list in [false, true] {
        for (start, end) in [(4, 4), (4, 5)] {
            let fixture = ClosedFixture::new(6, 2, 6, 2);
            fixture
                .context()
                .execute_batch(&format!(
                    "UPDATE compartments SET end_message={0}-1,end_message_id='m'||({0}-1) WHERE sequence=2;
                     INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
                       VALUES('{SOURCE}','{FROM}',3,{0},{1},'m{0}','m{1}','One','One','One',2),
                             ('{SOURCE}','{FROM}',4,{0},{1},'m{0}','m{1}','Two','Two','Two',2),
                             ('{SOURCE}','{FROM}',5,{1}+1,6,'m'||({1}+1),'m6','Last','Last','Last',2);",
                    start, end
                ))
                .unwrap();
            let mut value = list_json(6, 2, 2);
            if !closed_list {
                for field in ["list_version", "sealed_through", "source_newest", "view"] {
                    value.as_object_mut().unwrap().remove(field);
                }
                value["messages"] = json!((1..=6)
                    .map(|i| json!({"entry":i,"source_entry":i,"mid":format!("m{i}")}))
                    .collect::<Vec<_>>());
            }
            let list = parse(&value);
            let checked = fixture.check(&list, RUNNER);
            assert!(checked.details.is_empty(), "{:?}", checked.details);
            fixture.run(&list, RUNNER).unwrap();
            let conn = fixture.context();
            let ranges: Vec<(u64, u64)> = conn
                .prepare("SELECT start_message,end_message FROM compartments WHERE session_id=?1 ORDER BY sequence")
                .unwrap()
                .query_map([TARGET], |row| {
                    Ok((crate::store::read_unsigned(row, 0)?, crate::store::read_unsigned(row, 1)?))
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(
                ranges,
                [
                    (1, 2),
                    (3, start - 1),
                    (start, end),
                    (start, end),
                    (end + 1, 6)
                ]
            );
        }
    }
}

#[test]
#[ignore = "generated closed-history timing matrix"]
fn closed_move_lock_measurement() {
    // One move takes a fraction of a second, so single runs mostly show what
    // else the machine does. The rounds take turns between the sizes.
    const ROUNDS: usize = 5;
    let mut times = BTreeMap::<u64, [Vec<Duration>; 3]>::new();
    for round in 0..ROUNDS {
        for total in [2_000, 65_000, 200_000] {
            let border = total - 300;
            let fixture = ClosedFixture::new(total, border, border, border);
            fixture
                .context()
                .execute(
                    "INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at) VALUES (?1,?2,?3,1)",
                    params![SOURCE, FROM, total as i64],
                )
                .unwrap();
            let list = parse(&list_json(total, border, border));
            let start = Instant::now();
            let checked = fixture.check(&list, RUNNER);
            let check = start.elapsed();
            assert!(checked.details.is_empty(), "{:?}", checked.details);
            samples();
            let start = Instant::now();
            let moved = fixture.run(&list, RUNNER).unwrap();
            let run = start.elapsed();
            assert_eq!(moved.tag_checkpoint, total);
            let (phase, longest) = samples().into_iter().max_by_key(|(_, held)| *held).unwrap();
            eprintln!("CLOSED_MOVE round={round} total={total} live=300 check={check:?} run={run:?} longest={longest:?} in {phase}");
            let kept = times.entry(total).or_default();
            for (kept, time) in kept.iter_mut().zip([check, run, longest]) {
                kept.push(time);
            }
        }
    }
    for (total, mut times) in times {
        times.iter_mut().for_each(|times| times.sort_unstable());
        let [check, run, longest] = times;
        eprintln!(
            "CLOSED_MOVE_MEDIAN total={total} check={:?} run={:?} longest lock of all rounds={:?}",
            check[ROUNDS / 2],
            run[ROUNDS / 2],
            longest[ROUNDS - 1]
        );
    }
}

fn source(n: u64) -> Value {
    json!({"ordinal":n,"mid":format!("m{n}"),"parts":[{"id":"p","to":["p"]}]})
}

fn row(dest: u64, mid: &str, mut from: Vec<Value>) -> Value {
    let mut entry = entry(dest, mid, dest);
    if from.len() > 1 {
        entry.parts.clear();
        let mut ids = std::collections::HashSet::new();
        for (index, source) in from.iter_mut().enumerate() {
            for part in source["parts"].as_array_mut().unwrap() {
                for id in part["to"].as_array_mut().unwrap() {
                    let name = id.as_str().unwrap();
                    let name = if ids.insert(name.to_owned()) {
                        name.to_owned()
                    } else {
                        format!("{name}-{index}")
                    };
                    *id = json!(name);
                    let mut part = Part::new(
                        name,
                        PartBody::Text {
                            text: "Merged entry".into(),
                        },
                    );
                    part.tag = entry.parts.is_empty().then_some(dest);
                    entry.parts.push(part.compact());
                }
            }
        }
    }
    if from.is_empty() {
        json!({"entry":entry})
    } else {
        json!({"entry":entry,"source":from})
    }
}

fn source_view(cut: u64, version: u64) -> View {
    View::seal(
        version,
        vec![Edit::new(
            version,
            cortexkit_role_compaction::view::EditOp::Cut {
                through: format!("m{cut}"),
            },
        )],
    )
}

fn list_json(total: u64, border: u64, applied: u64) -> Value {
    let rows = (border + 1..=total)
        .map(|n| row(n, &format!("m{n}"), vec![source(n)]))
        .collect::<Vec<_>>();
    json!({
        "list_version":2, "sealed_through":{"ordinal":border,"mid":format!("m{border}"),"tag_checkpoint":border},
        "source_newest":{"ordinal":total,"mid":format!("m{total}")}, "view":source_view(applied, 7),
        "session":{"runner":"fixture-destination","harness":TO,"session":TARGET},
        "source_harness":FROM,"source_session":SOURCE,"source_runner_entries":true,
        "preset":"head","model":{"provider":"test","model":"model"},
        "context_window":100_000,"output_reserve":1_000,"now":10,
        "rules":{"signed_parts":"none","history_edit_cost":"suffix"},
        "newest":Cursor::new(total, format!("m{total}"), "digest"),"messages":rows,
        // The highest tag of the fixture's chat, also where a test merges the
        // rows that carry it.
        "tag_floor":total,
    })
}

fn parse(value: &Value) -> MoveList {
    MoveList::from_slice(&serde_json::to_vec(value).unwrap()).unwrap()
}

fn cut(view: &View) -> &str {
    view.edits
        .iter()
        .find_map(|edit| match &edit.op {
            cortexkit_role_compaction::view::EditOp::Cut { through } => Some(through.as_str()),
            _ => None,
        })
        .unwrap()
}

/// A list whose source ids disagree with the messages Magic Context knows,
/// and session ids that two chats use.
mod review {
    use super::*;
    use cortexkit_role_compaction::view::EditOp;

    /// A view that cuts at the border and drops the part of message 4.
    fn view_dropping_4() -> Value {
        let cut = source_view(2, 7).edits[0].clone();
        let drop = EditOp::Drop {
            mid: "m4".into(),
            part: Some("p".into()),
        };
        json!(View::seal(7, vec![cut, Edit::new(7, drop)]))
    }

    fn drops(view: &View) -> Vec<&str> {
        view.edits
            .iter()
            .filter_map(|edit| match &edit.op {
                EditOp::Drop { mid, .. } => Some(mid.as_str()),
                _ => None,
            })
            .collect()
    }

    fn progress(fixture: &ClosedFixture) {
        fixture
            .context()
            .execute(
                "INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,dirty_floor_ordinal,updated_at) VALUES(?1,?2,8,0,1)",
                params![SOURCE, FROM],
            )
            .unwrap();
    }

    /// Exchanged ids would send the drop of message 4 to message 5. With the
    /// right ids it follows its message.
    #[test]
    fn exchanged_source_ids_are_refused() {
        let mut value = list_json(6, 2, 2);
        value["view"] = view_dropping_4();
        let fixture = ClosedFixture::new(6, 2, 2, 2);
        let moved = fixture.run(&parse(&value), RUNNER).unwrap();
        assert_eq!(drops(&moved.view), ["m4"]);

        value["messages"][1]["source"][0]["mid"] = json!("m5");
        value["messages"][2]["source"][0]["mid"] = json!("m4");
        let fixture = ClosedFixture::new(6, 2, 2, 2);
        assert_refusal(&fixture, &value, "list_unreadable");
    }

    /// With an unknown id the drop of message 4 would have nothing to land on.
    #[test]
    fn an_unknown_source_id_is_refused() {
        let fixture = ClosedFixture::new(6, 2, 2, 2);
        let mut value = list_json(6, 2, 2);
        value["view"] = view_dropping_4();
        value["messages"][1]["source"][0]["mid"] = json!("not-m4");
        assert_refusal(&fixture, &value, "list_unreadable");
    }

    /// The same for a drop the model asked for and that still waits.
    #[test]
    fn a_waiting_drop_of_an_unlisted_message_is_refused() {
        let fixture = ClosedFixture::new(6, 2, 2, 2);
        let key = SessionRef::new(RUNNER, FROM, SOURCE);
        let mut state = fixture.store.load(&key).unwrap();
        state.queued.insert(("m4".into(), "p".into()));
        fixture.store.save(&key, &state).unwrap();
        let mut value = list_json(6, 2, 2);
        value["messages"][1]["source"][0]["mid"] = json!("not-m4");
        assert_refusal(&fixture, &value, "list_unreadable");
    }

    /// The source's session id also holds another harness's message, at the
    /// same number as one of its own.
    #[test]
    fn a_namesake_of_the_source_refuses_the_switch() {
        let fixture = ClosedFixture::new(8, 2, 3, 2);
        progress(&fixture);
        fixture
            .context()
            .execute(
                "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
                 VALUES(?1,'broca','other-1',1,'d','h','user',1)",
                [SOURCE],
            )
            .unwrap();
        assert_refusal(&fixture, &list_json(8, 2, 2), "target_exists");
    }

    /// A chat that never switched, whose dirty mark was never cleared.
    #[test]
    fn a_standing_mark_in_a_chat_that_never_switched_hides_nothing() {
        let fixture = ClosedFixture::new(8, 2, 3, 2);
        progress(&fixture);
        let conn = fixture.context();
        let found = || {
            let id = crate::storage_name::StorageId::own(SOURCE);
            let mut hits: Vec<i64> = crate::search::messages::app_page(&conn, &id, "lookup", 0, 50)
                .iter()
                .map(|hit| hit.number)
                .collect();
            hits.sort_unstable();
            hits
        };
        assert_eq!(found(), [1, 2, 3, 4, 5, 6, 7, 8]);
        conn.execute("UPDATE message_history_index SET dirty_floor_ordinal=4", [])
            .unwrap();
        assert_eq!(found(), [1, 2, 3, 4, 5, 6, 7, 8]);
    }
}

/// Lists that contradict what the module knows, one check at a time.
mod guards {
    use super::*;

    /// The view names another cut than the one the module saw applied.
    #[test]
    fn a_view_with_another_cut_is_refused() {
        let fixture = ClosedFixture::new(6, 2, 3, 2);
        assert_refusal(&fixture, &list_json(6, 2, 3), "view_mismatch");
    }

    /// A closed message named again as a source, under a new destination id.
    #[test]
    fn a_closed_message_named_as_a_source_is_refused() {
        let fixture = ClosedFixture::new(6, 2, 3, 2);
        let mut value = list_json(6, 2, 2);
        value["messages"][0]["entry"]["mid"] = json!("new");
        value["messages"][0]["source"][0]["mid"] = json!("m1");
        assert_refusal(&fixture, &value, "message_id_repeated");
    }

    /// Message 3 has no summary, the ones after it have: the cut stays before 3.
    #[test]
    fn the_cut_stops_at_a_message_between_summaries() {
        let fixture = ClosedFixture::new(6, 2, 2, 2);
        fixture.context().execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
             VALUES(?1,?2,2,4,5,'m4','m5','Later','Later','Later',2)", params![SOURCE, FROM]).unwrap();
        assert_eq!(
            cut(&fixture
                .run(&parse(&list_json(6, 2, 2)), RUNNER)
                .unwrap()
                .view),
            "m2"
        );
    }

    /// Each place that keeps the border's id is asked by itself.
    #[test]
    fn every_stored_id_at_the_border_is_compared() {
        let key = SessionRef::new(RUNNER, FROM, SOURCE);
        for place in [
            "message_history_source",
            "message_history_fts",
            "app_read_message_index",
            "witness cut",
            "witness next",
        ] {
            let fixture = ClosedFixture::new(6, 2, 3, 2);
            match place {
                "app_read_message_index" => {
                    let conn = Connection::open(fixture.dir.path().join("sessions.db")).unwrap();
                    conn.execute("INSERT INTO app_read_message_index(runner,harness,session,ordinal,message_id,at_ms) VALUES(?1,?2,?3,2,'different',1)", params![RUNNER, FROM, SOURCE]).unwrap();
                }
                "witness cut" | "witness next" => {
                    let mut state = fixture.store.load(&key).unwrap();
                    let (cut_ordinal, next_ordinal) = if place == "witness cut" {
                        (2, 3)
                    } else {
                        (1, 2)
                    };
                    state.summary_witness = serde_json::from_value(json!({"cut_ordinal":cut_ordinal,"cut_mid":"different","next_ordinal":next_ordinal,"next_mid":"different"})).unwrap();
                    fixture.store.save(&key, &state).unwrap();
                }
                table => {
                    fixture
                        .context()
                        .execute(
                            &format!(
                                "UPDATE {table} SET message_id='different' WHERE message_ordinal=2"
                            ),
                            [],
                        )
                        .unwrap();
                }
            }
            assert_refusal(&fixture, &list_json(6, 2, 2), "border_mismatch");
        }
    }

    /// A drop asked for on a call that still runs goes on waiting in the new chat.
    #[test]
    fn a_waiting_drop_that_cannot_land_waits_on() {
        use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
        let fixture = ClosedFixture::new(6, 2, 2, 2);
        let key = SessionRef::new(RUNNER, FROM, SOURCE);
        let mut state = fixture.store.load(&key).unwrap();
        state.queued.insert(("m4".into(), "p".into()));
        fixture.store.save(&key, &state).unwrap();
        let mut value = list_json(6, 2, 2);
        let mut call = Part::new(
            "p",
            PartBody::Tool(ToolPart::new(
                "call",
                "read",
                json!({}),
                ToolStatus::Running,
            )),
        );
        call.tag = Some(4);
        value["messages"][1]["entry"] = json!(Entry::new(
            4,
            "m4",
            Role::Assistant,
            4000,
            vec![call.compact()]
        ));
        let list = parse(&value);
        fixture.run(&list, RUNNER).unwrap();
        assert_eq!(
            fixture.store.load(&list.session).unwrap().queued,
            [("m4".to_owned(), "p".to_owned())].into()
        );
    }
}

/// A move reads the old chat's saved state for its cut, its queued removals
/// and its project, and the new chat's for the reply of a finished move. A
/// store that can't answer is no reason to go on without them, or to call a
/// repeat another move.
#[test]
fn a_move_stops_while_a_saved_state_cannot_be_read() {
    let hide = |fixture: &ClosedFixture, hidden: bool| {
        let (from, to) = if hidden {
            ("sessions", "sessions_hidden")
        } else {
            ("sessions_hidden", "sessions")
        };
        Connection::open(fixture.dir.path().join("sessions.db"))
            .unwrap()
            .execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
            .unwrap();
    };
    let mut version_1 = list_json(6, 2, 2);
    for name in ["list_version", "sealed_through", "source_newest", "view"] {
        version_1.as_object_mut().unwrap().remove(name);
    }
    version_1["messages"] = (1..=6)
        .map(|n| json!({"mid": format!("m{n}"), "entry": n, "source_entry": n}))
        .collect();
    for (value, written) in [(list_json(6, 2, 2), 3), (version_1, 5)] {
        let fixture = ClosedFixture::new(6, 2, written, 2);
        let list = parse(&value);
        hide(&fixture, true);
        let error = fixture.run(&list, RUNNER).unwrap_err();
        assert!(error.starts_with("state_read_failed:"), "{error}");
        hide(&fixture, false);
        let moved = json!(fixture.run(&list, RUNNER).unwrap());

        hide(&fixture, true);
        let error = fixture.run(&list, RUNNER).unwrap_err();
        assert!(error.starts_with("state_read_failed:"), "{error}");
        hide(&fixture, false);
        assert_eq!(json!(fixture.run(&list, RUNNER).unwrap()), moved);
    }
}

#[test]
fn a_damaged_source_state_does_not_move() {
    let fixture = ClosedFixture::new(6, 2, 3, 2);
    Connection::open(fixture.dir.path().join("sessions.db"))
        .unwrap()
        .execute_batch("UPDATE sessions SET state = json_set(state, '$.queued', 7)")
        .unwrap();
    let error = fixture
        .run(&parse(&list_json(6, 2, 2)), RUNNER)
        .unwrap_err();
    assert!(error.starts_with("state_read_failed:"), "{error}");
}
