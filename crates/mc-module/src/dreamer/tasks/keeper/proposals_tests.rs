use super::super::page;
use super::*;
use crate::catalog::{self, Surface};
use crate::dreamer::git_path::canonicalize_for_git;
use crate::memory_tool::{self, Reply};
use crate::memory_writes::{get_memory, immediate, normalized_hash, person, MemoryRow, Writer};

pub(crate) const PROJECT: &str = "keeper-project";
const NOW: i64 = 1_796_889_600_000;
pub(crate) const WRITER: Writer<'_> = Writer {
    harness: "opencode",
    session: "head",
    project: PROJECT,
    authority: None,
    line: None,
};

fn date() -> NaiveDate {
    "2026-12-10".parse().unwrap()
}

fn policy() -> Policy<'static> {
    Policy {
        today: date(),
        now: NOW,
        lines: None,
    }
}

pub(crate) struct Fixture {
    _root: tempfile::TempDir,
    pub(crate) conn: Connection,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("context.db");
        drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
        let conn =
            crate::sqlite_checkpoint::open_context(&path, rusqlite::OpenFlags::default()).unwrap();
        crate::memory_profile::visibility::install_sql(&conn).unwrap();
        Self { _root: root, conn }
    }

    /// A second connection to the store, as the module's own jobs have.
    pub(crate) fn db(&self) -> crate::context_db::ContextDb {
        crate::context_db::ContextDb::open(&self._root.path().join("context.db")).unwrap()
    }

    pub(crate) fn memory(&self, id: i64, category: &str, content: &str) {
        let tag = category
            .split_once(':')
            .unwrap()
            .1
            .replace('-', "_")
            .to_uppercase();
        self.conn.execute(
            "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
               first_seen_at,created_at,updated_at,last_seen_at,source_type,importance)
             VALUES (?1,'project',?2,?3,?4,?5,?6,1,1,1,1,'historian',72)",
            params![id, PROJECT, category, tag, content, normalized_hash(content)],
        ).unwrap();
    }

    pub(crate) fn proposal(
        &self,
        id: i64,
        kind: &str,
        fields: Value,
        watched: &[WatchedFile],
    ) -> i64 {
        let mut payload = json!({"id": id,"verdict": kind,"confidence":89,"note":"Judged."});
        payload
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let survivor = payload["into"].as_i64();
        let watched = json!(watched).to_string();
        self.conn.execute(
            "INSERT INTO keeper_memory_state(memory_id,project_id,next_look_date,interval_days,
                    last_verdict,last_confidence,last_revision,watched_files_json)
               VALUES (?1,?2,'2026-12-24',14,?3,89,?4,?5)
               ON CONFLICT(memory_id) DO UPDATE SET last_revision=excluded.last_revision,
                   last_verdict=excluded.last_verdict,watched_files_json=excluded.watched_files_json",
            params![id, PROJECT, kind, self.row(id).revision, watched],
        ).unwrap();
        self.scalar(
            "INSERT INTO keeper_proposals(project_id,memory_id,memory_revision,survivor_id,survivor_revision,
               verdict_kind,payload_json,evidence_json,watched_files_json) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
               RETURNING proposal_id",
            params![PROJECT, id, self.row(id).revision, survivor, survivor.map(|id|self.row(id).revision),
                kind,payload.to_string(),r#"{"proof":"file","evidence":[{"ref":"main/proof.txt"}]}"#,watched],
        )
    }

    pub(crate) fn scalar<T: rusqlite::types::FromSql>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> T {
        self.conn.query_row(sql, params, |r| r.get(0)).unwrap()
    }

    pub(crate) fn row(&self, id: i64) -> MemoryRow {
        get_memory(&self.conn, id).unwrap().unwrap()
    }

    pub(crate) fn status(&self, number: i64) -> String {
        self.scalar(
            "SELECT status FROM keeper_proposals WHERE proposal_id=?1",
            [number],
        )
    }

    pub(crate) fn call(&mut self, input: Value) -> Result<Reply, String> {
        memory_tool::call_with_keeper(
            &mut self.conn,
            &WRITER,
            &input,
            None,
            &reader(),
            Some(&policy()),
        )
    }
}

pub(crate) fn reader() -> Reader {
    Reader::for_profile(&crate::memory_profile::bundled_swe().unwrap())
}

// Validate the memory tool's argument types and its allowed and required
// properties. Refuse an unfamiliar type rather than skipping it.
fn matches_schema(schema: &Value, value: &Value) -> bool {
    if schema
        .get("enum")
        .is_some_and(|options| !options.as_array().unwrap().contains(value))
    {
        return false;
    }
    match (schema["type"].as_str(), value) {
        (Some("object"), Value::Object(props)) => {
            schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .all(|key| props.contains_key(key.as_str().unwrap()))
                && props.iter().all(|(key, value)| {
                    schema["properties"]
                        .get(key)
                        .map_or(schema["additionalProperties"] != false, |property| {
                            matches_schema(property, value)
                        })
                })
        }
        (Some("array"), Value::Array(values)) => values
            .iter()
            .all(|value| matches_schema(&schema["items"], value)),
        (Some("number"), Value::Number(_)) | (Some("string"), Value::String(_)) => true,
        _ => false,
    }
}

pub(crate) fn validate_printed(input: &Value) {
    let tool = catalog::definition().tool("ctx_memory").unwrap();
    for surface in [Surface::Full, Surface::Light] {
        let schema = catalog::input_schema(tool, surface).unwrap();
        assert!(matches_schema(&schema, input), "{surface:?}: {input}");
        let mut missing = input.clone();
        missing.as_object_mut().unwrap().remove("content");
        assert!(!matches_schema(&schema, &missing));
    }
}

#[test]
fn printed_calls_apply_store_decline_and_restore_without_rewriting_arguments() {
    let mut f = Fixture::new();
    f.memory(
        1,
        "swe:project-rules",
        "Always exercise all configured integration fixtures before every release.",
    );
    f.memory(
        2,
        "swe:architecture",
        "An old boundary has several paragraphs and is missing implementation details.",
    );
    f.memory(3, "swe:architecture", "Decline this suggestion.");
    f.memory(4, "swe:architecture", "Can be retired and restored.");
    let one = f.proposal(
        1,
        "rewrite",
        json!({"new_text":"Keep the release checks."}),
        &[],
    );
    let two = f.proposal(2, "rewrite", json!({"new_text":"New boundary."}), &[]);
    let three = f.proposal(3, "rewrite", json!({"new_text":"Don't write this."}), &[]);
    let four = f.proposal(4, "retire", json!({}), &[]);

    for input in [
        accept_call(1, one),
        accept_call(2, two),
        keep_call(3, three),
        accept_call(4, four),
    ] {
        validate_printed(&input);
        f.call(input).unwrap();
    }
    assert_eq!(f.row(1).content, "Keep the release checks.");
    assert_eq!(f.row(2).content, "New boundary.");
    assert_eq!(f.row(3).content, "Decline this suggestion.");
    assert_eq!(f.row(3).revision, 1);
    assert_eq!(f.status(three), "declined");
    assert_eq!(
        f.scalar::<i64>("SELECT verified_at FROM memories WHERE id=3", []),
        NOW
    );
    assert_eq!(
        f.scalar::<String>(
            "SELECT next_look_date FROM keeper_memory_state WHERE memory_id=3",
            []
        ),
        "2026-12-24"
    );
    assert_eq!(f.row(4).status, "archived");
    let restore = restore_call(4, f.row(4).revision);
    validate_printed(&restore);
    f.call(restore).unwrap();
    assert_eq!(f.row(4).status, "active");

    let history: String = f.scalar(
        "SELECT after_json FROM memory_journal WHERE decision_key=?1",
        [format!("keeper-accept:{one}")],
    );
    let history: Value = serde_json::from_str(&history).unwrap();
    assert_eq!(history["writer"], "ctx_memory");
    assert_eq!(history["evidence"]["proposal_id"], one);
    assert_eq!(history["evidence"]["accepted_with_edit"], false);
}

pub(crate) fn answer_samples() -> [(&'static str, Value); 2] {
    let mut f = Fixture::new();
    f.memory(1, "swe:architecture", "An old boundary has moved.");
    f.memory(2, "swe:architecture", "This boundary still applies.");
    let accept = f.proposal(
        1,
        "rewrite",
        json!({"new_text":"Use the new boundary."}),
        &[],
    );
    let decline = f.proposal(2, "retire", json!({}), &[]);
    [
        ("keeper-accept.json", accept_call(1, accept)),
        ("keeper-keep.json", keep_call(2, decline)),
    ]
    .map(|(name, input)| {
        validate_printed(&input);
        let reply = f.call(input.clone()).unwrap();
        (name, json!({"arguments": input, "reply": reply.text}))
    })
}

/// `accept` and `keep` name a memory by its number too, and a chat that came
/// from another computer can hold an old one.
#[test]
fn answers_to_a_proposal_follow_what_a_moved_chat_means_by_a_number() {
    let moved = |taken: bool| {
        let f = Fixture::new();
        f.memory(91, "swe:architecture", "The API listens on port 8080.");
        if taken {
            f.memory(57, "swe:architecture", "Requests are retried twice.");
        }
        f.conn
            .execute(
                "UPDATE memories SET global_id = 'there.m57' WHERE id = 91",
                [],
            )
            .unwrap();
        f.conn
            .execute(
                r#"INSERT INTO session_moved_numbers VALUES ('head', 'opencode', '[[57,"there.m57"]]', '[]')"#,
                [],
            )
            .unwrap();
        let number = f.proposal(91, "rewrite", json!({"new_text":"The port is 8080."}), &[]);
        (f, number)
    };
    let left = |f: &Fixture| f.scalar::<i64>("SELECT count(*) FROM session_moved_numbers", []);

    let (mut f, number) = moved(false);
    let reply = f.call(accept_call(57, number)).unwrap();
    assert_eq!(f.row(91).content, "The port is 8080.");
    assert!(
        reply
            .text
            .ends_with(" Before this chat moved to this computer, 57 was the number of memory 91."),
        "{}",
        reply.text
    );
    let (mut f, number) = moved(false);
    f.call(keep_call(57, number)).unwrap();
    assert_eq!(f.status(number), "declined");

    for call in [accept_call, keep_call] {
        let (mut f, number) = moved(true);
        let refused = f.call(call(57, number)).unwrap_err();
        assert!(
            refused.starts_with("Nothing was changed. 57 means two memories in this chat"),
            "{refused}"
        );
        assert_eq!(f.status(number), "open");
        assert_eq!((f.row(57).revision, f.row(91).revision), (1, 1));
        assert_eq!(left(&f), 0);
        f.call(call(91, number)).unwrap();
        assert_ne!(f.status(number), "open");
    }

    // The page of open proposals shows their memories with their numbers.
    let (mut f, _) = moved(true);
    f.conn
        .execute(
            r#"UPDATE session_moved_numbers SET memories = '[[57,"there.m57"],[91,null]]'"#,
            [],
        )
        .unwrap();
    let page = f.call(page::read_call()).unwrap().text;
    assert!(page.contains("91"), "{page}");
    assert_eq!(
        f.scalar::<String>("SELECT memories FROM session_moved_numbers", []),
        r#"[[57,"there.m57"]]"#
    );
}

#[test]
fn edited_merge_checks_hard_text_rules_without_changing_either_row_on_refusal() {
    let mut f = Fixture::new();
    f.memory(1, "swe:architecture", "Source history.");
    f.memory(2, "swe:architecture", "Survivor history.");
    f.memory(3, "swe:architecture", "A duplicate fact.");
    let number = f.proposal(
        1,
        "merge",
        json!({"into":2,"new_text":"Use stored text."}),
        &[],
    );
    for (text, error) in [
        (" \t\n".to_owned(), "1 to 20,000"),
        ("x".repeat(20_001), "1 to 20,000"),
        ("  A DUPLICATE  FACT. ".to_owned(), "live as ID 3"),
    ] {
        let mut input = accept_call(1, number);
        input["content"] = json!(text);
        assert!(f.call(input).unwrap_err().contains(error));
        assert_eq!(f.status(number), "open");
        assert_eq!(f.row(1).revision, 1);
        assert_eq!(f.row(2).revision, 1);
        assert_eq!(f.row(1).status, "active");
        assert_eq!(f.row(2).content, "Survivor history.");
    }
    let other = f.proposal(2, "rewrite", json!({"new_text":"Later text."}), &[]);
    let mut input = accept_call(1, number);
    input["content"] = json!("  Agent's edited survivor text.  ");
    let reply = f.call(input).unwrap();
    assert!(reply.text.contains("with edited text"));
    assert_eq!(f.status(number), "accepted");
    assert_eq!(f.status(other), "superseded");
    assert_eq!(f.row(1).superseded_by_memory_id, Some(2));
    assert_eq!(f.row(2).content, "Agent's edited survivor text.");
    assert_eq!(
        f.scalar::<i64>(
            "SELECT json_extract(after_json,'$.evidence.accepted_with_edit') FROM memory_journal",
            []
        ),
        1
    );
}

#[test]
fn only_the_current_proposal_number_can_be_answered() {
    let mut f = Fixture::new();
    f.memory(1, "swe:architecture", "Still live.");
    let old = f.proposal(1, "retire", json!({}), &[]);
    f.call(keep_call(1, old)).unwrap();
    let open = f.proposal(1, "retire", json!({}), &[]);
    for input in [
        accept_call(1, old),
        keep_call(1, old),
        json!({"action":"keep","content":"","category":"","ids":[1]}),
    ] {
        assert!(f.call(input).is_err());
    }
    for ids in [
        json!([1, 0]),
        json!([1, -7]),
        json!([1.5, open]),
        json!([1, 9.223372036854776e18]),
        json!([1, open, old]),
    ] {
        let mut input = accept_call(1, open);
        input["ids"] = ids;
        assert!(f.call(input).unwrap_err().contains("positive integer"));
    }
    assert_eq!(f.status(old), "declined");
    assert_eq!(f.status(open), "open");
    assert_eq!(f.row(1).revision, 1);
}

#[test]
fn standalone_keep_refuses_outside_the_keepers_eligible_project_rows() {
    let mut f = Fixture::new();
    for id in 1..=6 {
        let category = if id == 2 {
            "base:preferences"
        } else {
            "swe:architecture"
        };
        f.memory(id, category, &format!("Memory {id}."));
    }
    f.conn
        .execute_batch(
            "UPDATE memories SET level='workspace',owner_id='workspace' WHERE id=1;
         UPDATE memories SET safety_critical=1 WHERE id=3;
         UPDATE memories SET status='archived' WHERE id=4;
         UPDATE memories SET owner_id='another-project' WHERE id=5;",
        )
        .unwrap();
    let standalone = |id| json!({"action":"keep","content":"","category":"","ids":[id]});
    let before = f.conn.total_changes();
    for id in 1..=5 {
        assert!(f
            .call(standalone(id))
            .unwrap_err()
            .contains("not an active, unprotected"));
    }
    assert_eq!(f.conn.total_changes(), before);
    assert_eq!(
        f.scalar::<i64>("SELECT COUNT(*) FROM keeper_memory_state", []),
        0
    );
    assert_eq!(
        f.scalar::<i64>("SELECT COUNT(verified_at) FROM memories", []),
        0
    );

    for days in [14, 28, 56, 112, 180, 180] {
        f.call(standalone(6)).unwrap();
        assert_eq!(
            f.scalar::<i64>(
                "SELECT interval_days FROM keeper_memory_state WHERE memory_id=6",
                []
            ),
            days
        );
    }
    assert_eq!(f.row(6).revision, 1);
    assert_eq!(
        f.scalar::<i64>("SELECT COUNT(*) FROM memory_history", []),
        0
    );
}

#[test]
fn get_shows_the_full_open_payload_and_other_computers_cannot_answer() {
    let mut f = Fixture::new();
    f.memory(1, "swe:architecture", "Old text.");
    let number = f.proposal(
        1,
        "end",
        json!({"until":"Verified by hand.","until_date":"2026-12-10"}),
        &[],
    );
    let view = f.call(json!({"action":"get", "ids":[1]})).unwrap();
    let expected = format!(
        "Open keeper proposal #{number} for memory #1 (end):

FIELD      | VALUE
-----------+------
confidence | 89
proof      | file
note       | Judged.
until      | Verified by hand.
until_date | 2026-12-10
accept     | {}
keep       | {}

Evidence:

KIND | REF            | SHOWS
-----+----------------+------
-    | main/proof.txt | -",
        accept_call(1, number),
        keep_call(1, number),
    );
    assert!(view.text.contains(&expected), "{}", view.text);
    let before = f.conn.total_changes();
    for call in [accept_call(1, number), keep_call(1, number)] {
        assert_eq!(
            memory_tool::run(&mut f.conn, &WRITER, &call).unwrap_err(),
            OTHER_COMPUTER
        );
    }
    assert_eq!(f.conn.total_changes(), before);
    assert_eq!(f.status(number), "open");
}

#[test]
fn get_shows_the_proposed_text_cited_evidence_and_answer_calls_after_the_memory() {
    let mut f = Fixture::new();
    f.memory(
        1,
        "swe:project-rules",
        "Run every integration fixture by hand.",
    );
    let number = f.proposal(
        1,
        "rewrite",
        json!({"new_text":"The release job runs\n  every fixture.","reasoning":"The CI job replaced the manual list."}),
        &[],
    );
    let evidence = json!({"id":1,"verdict":"rewrite","confidence":89,"note":"Judged.","proof":"code",
        "evidence":[{"kind":"file","ref":"ci/release.yml:12","shows":"The release job runs every fixture."},
                    {"kind":"memory","ref":"19","shows":"Prior context."}],
        "route":{"model":"keeper-model"}});
    f.conn
        .execute(
            "UPDATE keeper_proposals SET evidence_json=?2 WHERE proposal_id=?1",
            params![number, evidence.to_string()],
        )
        .unwrap();
    let view = f.call(json!({"action":"get", "ids":[1]})).unwrap();
    let accept = accept_call(1, number);
    let keep = keep_call(1, number);
    for (call, action) in [(&accept, "accept"), (&keep, "keep")] {
        assert_eq!(call["action"], action);
        assert_eq!(call["ids"], json!([1, number]));
    }
    let expected = format!(
        "Open keeper proposal #{number} for memory #1 (rewrite):

FIELD      | VALUE
-----------+------
confidence | 89
proof      | code
note       | Judged.
new_text   | The release job runs every fixture.
reasoning  | The CI job replaced the manual list.
accept     | {accept}
keep       | {keep}

Evidence:

KIND   | REF               | SHOWS
-------+-------------------+------
file   | ci/release.yml:12 | The release job runs every fixture.
memory | 19                | Prior context."
    );
    assert!(
        view.text.starts_with("Found 1 active memory:"),
        "{}",
        view.text
    );
    assert!(
        view.text.ends_with(&format!("\n\n{expected}")),
        "{}",
        view.text
    );
}

#[test]
fn ends_with_accepts_on_the_date_but_expires_on_its_reevaluation() {
    let mut f = Fixture::new();
    for id in 1..=3 {
        f.memory(id, "swe:architecture", &format!("Condition {id}."));
    }
    let undated = f.proposal(1, "end", json!({"until":"When released"}), &[]);
    let dated = f.proposal(
        2,
        "end",
        json!({"until":"Until release day","until_date":date().to_string()}),
        &[],
    );
    let expired = f.proposal(
        3,
        "end",
        json!({"until":"Until release day","until_date":date().to_string()}),
        &[],
    );
    let mut bad = accept_call(1, undated);
    bad["content"] = json!("some edit");
    assert!(f
        .call(bad)
        .unwrap_err()
        .contains("cannot be accepted with edited text"));
    assert_eq!(f.status(undated), "open");
    for (id, number) in [(1, undated), (2, dated)] {
        f.call(accept_call(id, number)).unwrap();
        assert_eq!(f.status(number), "accepted");
        assert_eq!(f.row(id).content, format!("Condition {id}."));
    }
    assert_eq!(
        f.scalar::<String>(
            "SELECT json_extract(metadata_json,'$.until.condition') FROM memories WHERE id=1",
            []
        ),
        "When released"
    );
    assert_eq!(
        f.scalar::<i64>("SELECT expires_at FROM memories WHERE id=2", []),
        end_of_date_ms("2026-12-10").unwrap()
    );
    let next_week = Policy {
        today: date() + chrono::Days::new(7),
        now: NOW + 7 * 86_400_000,
        lines: None,
    };
    let refused = memory_tool::call_with_keeper(
        &mut f.conn,
        &WRITER,
        &accept_call(3, expired),
        None,
        &reader(),
        Some(&next_week),
    );
    assert!(refused
        .unwrap_err()
        .contains("until_date has already passed"));
    assert_eq!(f.status(expired), "superseded");
    assert_eq!(f.row(3).revision, 1);
    assert_eq!(
        f.scalar::<i64>(
            "SELECT last_revision FROM keeper_memory_state WHERE memory_id=3",
            []
        ),
        0
    );
}

#[test]
fn revisions_and_status_close_source_and_survivor_proposals_for_all_writers() {
    for (action, survivor) in [
        ("update", false),
        ("person", false),
        ("archive", false),
        ("update", true),
        ("archive", true),
        ("status-only", true),
    ] {
        let mut f = Fixture::new();
        f.memory(1, "swe:architecture", "Source history.");
        f.memory(2, "swe:architecture", "Survivor history.");
        let number = f.proposal(1, "merge", json!({"into":2}), &[]);
        let target = if survivor { 2 } else { 1 };
        match action {
            "person" => {
                person::edit(
                    &mut f.conn,
                    &person::OwnerRef {
                        level: "project".into(),
                        owner_id: PROJECT.into(),
                    },
                    person::Target {
                        id: target,
                        revision: 1,
                    },
                    &person::Edit {
                        content: Some("Person's edit.".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            "status-only" => {
                f.conn
                    .execute(
                        "UPDATE memories SET status='archived' WHERE id=?1",
                        [target],
                    )
                    .unwrap();
            }
            _ => {
                f.call(json!({"action":action, "content":"Agent's change.", "category":"", "ids":[target]})).unwrap();
            }
        }
        assert_eq!(
            f.status(number),
            "superseded",
            "{action}, survivor={survivor}"
        );
        let row = gate::row(&f.conn, PROJECT, 1, &reader()).unwrap().unwrap();
        assert!(!row.open_proposal);
        assert_eq!(row.protected, action == "person");
        assert_eq!(row.active(PROJECT, NOW), action != "archive" || survivor);
        assert_eq!(
            f.scalar::<i64>(
                "SELECT last_revision FROM keeper_memory_state WHERE memory_id=1",
                []
            ),
            0
        );
    }
}

#[test]
fn ordinary_writes_with_no_proposals_do_not_write_keeper_state() {
    let mut f = Fixture::new();
    f.memory(1, "swe:architecture", "First old text.");
    f.memory(2, "swe:architecture", "Second old text.");
    let update = |id| json!({"action":"update", "content":format!("New text for {id}."), "category":"", "ids":[id]});
    let before = f.conn.total_changes();
    memory_tool::run(&mut f.conn, &WRITER, &update(1)).unwrap();
    let with_trigger = f.conn.total_changes() - before;
    f.conn
        .execute_batch("DROP TRIGGER memories_keeper_supersede")
        .unwrap();
    let before = f.conn.total_changes();
    memory_tool::run(&mut f.conn, &WRITER, &update(2)).unwrap();
    assert_eq!(with_trigger, f.conn.total_changes() - before);
    assert_eq!(
        f.scalar::<i64>("SELECT COUNT(*) FROM keeper_memory_state", []),
        0
    );
}

#[test]
fn watched_file_changes_close_the_proposal_at_accept_or_at_the_nightly_check() {
    use crate::dreamer::tasks::keeper::lines::Line;
    for nightly in [false, true] {
        let mut f = Fixture::new();
        f.memory(1, "swe:architecture", "Supported by a file.");
        let path = f._root.path().join("proof.txt");
        std::fs::write(&path, "original bytes").unwrap();
        let lines = Lines {
            live: Vec::new(),
            shown: vec![Line {
                name: "main".into(),
                worktree: canonicalize_for_git(f._root.path()).unwrap(),
                commit: "abc".into(),
            }],
        };
        use sha2::{Digest, Sha256};
        let watched = WatchedFile {
            line: "main".into(),
            path: "proof.txt".into(),
            sha256: format!("{:x}", Sha256::digest(b"original bytes")),
        };
        assert!(watched.unchanged(&lines.shown));
        let number = f.proposal(1, "retire", json!({}), &[watched]);
        recheck_watches(&f.db(), PROJECT, Some(&lines), &reader()).unwrap();
        assert_eq!(f.status(number), "open");
        assert!(
            gate::row(&f.conn, PROJECT, 1, &reader())
                .unwrap()
                .unwrap()
                .open_proposal
        );
        std::fs::write(path, "changed bytes").unwrap();
        if nightly {
            recheck_watches(&f.db(), PROJECT, Some(&lines), &reader()).unwrap();
        } else {
            let policy = Policy {
                lines: Some(&lines),
                ..policy()
            };
            let error = memory_tool::call_with_keeper(
                &mut f.conn,
                &WRITER,
                &accept_call(1, number),
                None,
                &reader(),
                Some(&policy),
            )
            .unwrap_err();
            assert!(error.contains("watched file changed"));
        }
        assert_eq!(f.status(number), "superseded");
        assert_eq!(f.row(1).revision, 1);
        let watched: String = f.scalar(
            "SELECT watched_files_json FROM keeper_memory_state WHERE memory_id=1",
            [],
        );
        let files: Vec<WatchedFile> = serde_json::from_str(&watched).unwrap();
        assert!(!gate::watched_unchanged(&files, Some(&lines)));
    }
}

/// The nightly check reads the files while others can write, writes nothing
/// when no file changed, and leaves alone what changed while it looked.
#[test]
fn the_nightly_check_takes_the_store_only_to_close_what_is_still_open() {
    use super::super::mirror::BEFORE_CHECK;
    use crate::dreamer::tasks::keeper::lines::Line;
    use sha2::{Digest, Sha256};
    let f = Fixture::new();
    let lines = Lines {
        live: Vec::new(),
        shown: vec![Line {
            name: "main".into(),
            worktree: canonicalize_for_git(f._root.path()).unwrap(),
            commit: "abc".into(),
        }],
    };
    let file = |name: &str| WatchedFile {
        line: "main".into(),
        path: name.into(),
        sha256: format!("{:x}", Sha256::digest("original")),
    };
    let numbers: Vec<i64> = (1..=4)
        .map(|id| {
            let name = format!("proof-{id}.txt");
            std::fs::write(f._root.path().join(&name), "original").unwrap();
            f.memory(id, "swe:architecture", &format!("Memory text {id}."));
            f.proposal(id, "retire", json!({}), &[file(&name)])
        })
        .collect();
    let db = f.db();
    let work = db.with_connection(crate::sql_work::SqlWork::watch);
    recheck_watches(&db, PROJECT, Some(&lines), &reader()).unwrap();
    let quiet = work.take();
    assert_eq!(quiet.running("BEGIN"), 0, "{:?}", quiet.statements);
    assert_eq!(quiet.statements.len(), 1, "{:?}", quiet.statements);

    // Three files changed. Meanwhile the first proposal is declined and the
    // second gets a new look with the file as it is now.
    for id in 1..=3 {
        std::fs::write(f._root.path().join(format!("proof-{id}.txt")), "changed").unwrap();
    }
    let other = f.db();
    other
        .with_connection(|conn| conn.busy_timeout(std::time::Duration::ZERO))
        .unwrap();
    let mut meanwhile = Some(format!(
        "UPDATE keeper_proposals SET status='declined' WHERE proposal_id={};
         UPDATE keeper_proposals SET watched_files_json='[]' WHERE proposal_id={};",
        numbers[0], numbers[1]
    ));
    BEFORE_CHECK.set(Some(Box::new(move || {
        if let Some(sql) = meanwhile.take() {
            other
                .with_connection(|conn| conn.execute_batch(&sql))
                .expect("the store is free");
        }
    })));
    recheck_watches(&db, PROJECT, Some(&lines), &reader()).unwrap();
    BEFORE_CHECK.set(None);
    let statuses: Vec<String> = numbers.iter().map(|number| f.status(*number)).collect();
    assert_eq!(statuses, ["declined", "open", "superseded", "open"]);
}

#[test]
fn plain_merge_commits_the_successor_link_without_editing_the_survivor() {
    for session in ["head", "another-session"] {
        let mut f = Fixture::new();
        f.memory(1, "swe:architecture", "Source history.");
        f.memory(2, "swe:constraints", "Survivor history.");
        let number = f.proposal(1, "merge", json!({"into":2}), &[]);
        let input = accept_call(1, number);
        let mut edited = input.clone();
        edited["content"] = json!("Change survivor.");
        assert!(f
            .call(edited)
            .unwrap_err()
            .contains("cannot be accepted with edited text"));
        let who = Writer { session, ..WRITER };
        memory_tool::call_with_keeper(&mut f.conn, &who, &input, None, &reader(), Some(&policy()))
            .unwrap();
        assert_eq!(f.status(number), "accepted");
        assert_eq!(f.row(1).superseded_by_memory_id, Some(2));
        assert_eq!(f.row(2).content, "Survivor history.");
        assert_eq!(
            f.scalar::<i64>("SELECT count(*) FROM memory_successor_links", []),
            1
        );
    }
}

#[tokio::test]
async fn project_settings_admit_the_printed_call_from_the_head_or_another_session() {
    use crate::config::{Config, Loader, ToolOptions};
    use crate::context_db::ContextDb;
    use crate::route::{Project, Route};
    use crate::session::Session;
    use crate::tool_timing::ToolTiming;
    use cortexkit_role_compaction::read::SessionRef;
    use std::sync::Arc;

    let f = Fixture::new();
    let root = f._root.path();
    let db = Arc::new(ContextDb::open(&root.join("context.db")).unwrap());
    let client = crate::transport::SubcRunnerClient::new(
        root.join("no-daemon.json"),
        Arc::new(crate::child_scopes::ChildScopes::new("keeper-test")),
    );
    let path = root.join("user.jsonc");
    let load = |projects: &[&str], paused: bool| {
        std::fs::write(
            &path,
            json!({"dreamer":{"disable":paused,"tasks":{"keeper":{"projects":projects}}}})
                .to_string(),
        )
        .unwrap();
        let config = Config::Files(Loader::with_user_path(path.clone()));
        assert_eq!(config.dreamer().is_none(), paused);
        config.keeper_tool_settings()
    };
    let local = load(&[PROJECT], false);
    let remote = load(&["other-project"], false);
    let paused = load(&[PROJECT], true);
    let pass = crate::pass::Settings::default();
    for (id, session, settings) in [
        (31, "head", &local),
        (58, "another-session", &local),
        (65, "automatic-jobs-paused", &paused),
    ] {
        f.memory(id, "swe:architecture", &format!("Memory {id}."));
        let number = f.proposal(
            id,
            "rewrite",
            json!({"new_text":format!("New text for {id}.")}),
            &[],
        );
        let route = Route {
            session: SessionRef::new("test", "mock", session),
            project: Some(Project {
                id: PROJECT.into(),
                root: root.to_str().unwrap().into(),
            }),
            workdir: None,
            agent_id: None,
        };
        let mut session = Session::tools_only(&route, Some(Arc::clone(&db)));
        let mut timing = ToolTiming::new(std::time::Instant::now());
        let input = keep_call(id, number);
        let off = ToolOptions {
            fork: false,
            dreamer: Some(&remote),
        };
        assert_eq!(
            session
                .tool_timed(&client, &pass, "ctx_memory", &input, off, &mut timing)
                .await
                .unwrap_err(),
            OTHER_COMPUTER
        );
        assert_eq!(f.status(number), "open");

        let list = page::read_call();
        validate_printed(&list);
        for (dreamer, expected) in [
            (&remote, Err(OTHER_COMPUTER.to_owned())),
            (settings, Ok(format!("ids [{id}, {number}]: rewrite"))),
        ] {
            let options = ToolOptions {
                fork: false,
                dreamer: Some(dreamer),
            };
            let answer = session
                .tool_timed(&client, &pass, "ctx_memory", &list, options, &mut timing)
                .await;
            match expected {
                Ok(shown) => assert!(answer.unwrap().contains(&shown)),
                refused => assert_eq!(answer, refused),
            }
        }

        let input = accept_call(id, number);
        let on = ToolOptions {
            fork: false,
            dreamer: Some(settings),
        };
        validate_printed(&input);
        session
            .tool_timed(&client, &pass, "ctx_memory", &input, on, &mut timing)
            .await
            .unwrap();
        assert_eq!(f.status(number), "accepted");
        assert_eq!(f.row(id).content, format!("New text for {id}."));
    }
}

#[tokio::test]
async fn keeper_answers_with_no_keeper_list_follow_the_dreamer_projects() {
    use crate::config::ToolOptions;
    use crate::context_db::ContextDb;
    use crate::dreamer::engine::Settings;
    use crate::route::{Project, Route};
    use crate::session::Session;
    use crate::tool_timing::ToolTiming;
    use cortexkit_role_compaction::read::SessionRef;
    use std::sync::Arc;

    let f = Fixture::new();
    let root = f._root.path();
    let db = Arc::new(ContextDb::open(&root.join("context.db")).unwrap());
    let client = crate::transport::SubcRunnerClient::new(
        root.join("no-daemon.json"),
        Arc::new(crate::child_scopes::ChildScopes::new("keeper-test")),
    );
    let route = Route {
        session: SessionRef::new("test", "mock", "head"),
        project: Some(Project {
            id: PROJECT.into(),
            root: root.to_str().unwrap().into(),
        }),
        workdir: None,
        agent_id: None,
    };
    let mut session = Session::tools_only(&route, Some(db));
    let on = Settings {
        projects: Some([PROJECT.into()].into()),
        ..Settings::default()
    };
    let off = Settings {
        projects: Some(["another-project".into()].into()),
        ..Settings::default()
    };
    let pass = crate::pass::Settings::default();
    let mut timing = ToolTiming::new(std::time::Instant::now());
    for (id, input_for, expected) in [
        (1, accept_call as fn(i64, i64) -> Value, "accepted"),
        (2, keep_call, "declined"),
    ] {
        f.memory(id, "swe:architecture", &format!("Memory {id}."));
        let number = f.proposal(id, "rewrite", json!({"new_text":"New text."}), &[]);
        let input = input_for(id, number);
        let options = |settings| ToolOptions {
            fork: false,
            dreamer: Some(settings),
        };
        assert_eq!(
            session
                .tool_timed(
                    &client,
                    &pass,
                    "ctx_memory",
                    &input,
                    options(&off),
                    &mut timing
                )
                .await
                .unwrap_err(),
            OTHER_COMPUTER
        );
        assert_eq!(f.status(number), "open");
        session
            .tool_timed(
                &client,
                &pass,
                "ctx_memory",
                &input,
                options(&on),
                &mut timing,
            )
            .await
            .unwrap();
        assert_eq!(f.status(number), expected);
    }
}

/// The memories a night at `date` would give to the keeper.
fn due(db: &crate::context_db::ContextDb, date: &str) -> Vec<i64> {
    use super::super::lines::Line;
    let folder = std::env::temp_dir();
    let lines = Lines {
        live: vec![],
        shown: vec![Line {
            name: "main".into(),
            worktree: folder.clone(),
            commit: "fixture".into(),
        }],
    };
    let night = super::super::select::Night {
        run: "night",
        project: PROJECT,
        folder: &folder,
        date: date.parse().unwrap(),
        now: NOW,
        lines: &lines,
        reader: &reader(),
        categories: gate::coding_categories(),
    };
    super::super::select::candidates(db, &night).unwrap()
}

#[test]
fn after_a_change_of_the_pack_a_proposal_can_be_declined_but_not_accepted() {
    let mut pack = crate::memory_profile::bundled_swe().unwrap();
    let keeper = pack.body["tasks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|task| task["kind"] == "keeper")
        .unwrap();
    // The pack still has the category; its keeper no longer reviews it.
    keeper["categories"] = json!(["swe:naming"]);
    let categories = Categories::of_profile(&pack);
    let reader = Reader::for_profile(&pack);
    let access = Access {
        reader: &reader,
        categories: &categories,
    };
    let mut f = Fixture::new();
    f.memory(
        1,
        "swe:architecture",
        "Its category left the keeper's task.",
    );
    f.memory(2, "swe:naming", "Its category stayed.");
    let [left, stayed] = [1, 2].map(|id| f.proposal(id, "retire", json!({}), &[]));

    let refused = "Error: Memory 1 is not an active, unprotected keeper memory of this project.";
    assert_eq!(
        accept(
            immediate(&mut f.conn).unwrap(),
            PROJECT,
            1,
            left,
            "",
            &policy(),
            access
        )
        .unwrap_err(),
        refused
    );
    // Without a proposal, `keep` is a verdict of the keeper's own kind.
    assert_eq!(
        keep(
            immediate(&mut f.conn).unwrap(),
            PROJECT,
            1,
            None,
            &policy(),
            access
        )
        .unwrap_err(),
        refused
    );
    assert_eq!(f.status(left), "open");
    keep(
        immediate(&mut f.conn).unwrap(),
        PROJECT,
        1,
        Some(left),
        &policy(),
        access,
    )
    .unwrap();
    assert_eq!(f.status(left), "declined");
    assert_eq!(f.row(1).status, "active");

    accept(
        immediate(&mut f.conn).unwrap(),
        PROJECT,
        2,
        stayed,
        "",
        &policy(),
        access,
    )
    .unwrap();
    assert_eq!(f.status(stayed), "accepted");
}

#[test]
fn keeping_a_memory_on_a_computer_that_shares_it_is_no_change_of_its_text() {
    let mut f = Fixture::new();
    f.memory(1, "swe:architecture", "This boundary still applies.");
    crate::replica::test_support::mark_sent(&f.conn);
    let number = f.proposal(1, "retire", json!({}), &[]);
    let confirm = json!({"action":"keep","content":"","category":"","ids":[1]});
    for (input, next) in [
        (keep_call(1, number), "2026-12-24"),
        (confirm, "2027-01-07"),
    ] {
        let before = f.row(1).revision;
        f.call(input).unwrap();
        // What sharing sends rises by one revision, and the keeper's record
        // follows it. Behind it, the next interval would start over.
        assert_eq!(f.row(1).revision, before + 1);
        assert_eq!(
            f.scalar::<i64>(
                "SELECT last_revision FROM keeper_memory_state WHERE memory_id=1",
                []
            ),
            before + 1
        );
        assert_eq!(
            f.scalar::<String>(
                "SELECT next_look_date FROM keeper_memory_state WHERE memory_id=1",
                []
            ),
            next
        );
        crate::replica::test_support::mark_sent(&f.conn);
    }
    assert!(due(&f.db(), "2027-01-06").is_empty());
    assert_eq!(due(&f.db(), "2027-01-07"), [1]);
}

#[tokio::test]
async fn a_kept_memory_is_left_alone_by_the_keeper_of_every_computer_until_its_text_changes() {
    use crate::replica::hub::InMemoryHub;
    use crate::replica::test_support::{memory, Computer};
    let hub = InMemoryHub::new();
    let (here, other) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    let id = memory(&here, PROJECT, "The parser rejects empty input.");
    here.sync().await;
    other.sync().await;
    let there: i64 = other.value("SELECT id FROM memories");
    let call = |computer: &Computer, input: Value| {
        computer.db.with_connection(|conn| {
            memory_tool::call_with_keeper(conn, &WRITER, &input, None, &reader(), Some(&policy()))
                .unwrap();
        });
    };
    assert_eq!(due(&other.db, "2026-12-11"), [there]);

    call(
        &here,
        json!({"action":"keep","content":"","category":"","ids":[id]}),
    );
    here.sync().await;
    other.sync().await;
    for (db, id) in [(&here.db, id), (&other.db, there)] {
        assert!(due(db, "2026-12-23").is_empty());
        assert_eq!(due(db, "2026-12-24"), [id]);
    }

    call(
        &other,
        json!({"action":"update","content":"The parser accepts empty input.","ids":[there]}),
    );
    other.sync().await;
    here.sync().await;
    for (db, id) in [(&here.db, id), (&other.db, there)] {
        assert_eq!(due(db, "2026-12-11"), [id]);
    }
}
