//! The person's commands on memories, observations, the dreamer and notes,
//! through the module's real command entry point (`commands.preview` and
//! `commands.run` from Occipital), on a `context.db` at the module's schema
//! and a `sessions.db` that keeps their answers.

use super::*;

#[path = "user_commands/run_all_tests.rs"]
mod run_all_tests;
use crate::context_db::ContextDb;
use crate::memory_writes::{history_json, history_snapshot, record_history, History};
use cortexkit_role_user_commands as wire;
use rusqlite::{params, Connection};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

#[path = "user_commands_delete_tests.rs"]
mod delete_tests;
#[path = "user_commands_undo_tests.rs"]
mod undo_tests;

const PROJECT: &str = "pj-owner";
const OTHER: &str = "pj-other";

fn occipital() -> subc_protocol::Principal {
    subc_protocol::Principal::Reserved {
        module_id: "occipital".into(),
    }
}

fn project() -> Value {
    json!({"kind": "project", "project_id": PROJECT})
}

fn computer() -> Value {
    json!({"kind": "computer"})
}

fn caller() -> Value {
    json!({"app": "desktop", "admission": "operator_app"})
}

/// A module with `context.db` and `sessions.db` in a folder of its own, and one
/// session of [`PROJECT`] set up, so the app reads (and these commands) know
/// the project.
struct Owner {
    dir: tempfile::TempDir,
    module: crate::module::Module<Client>,
}

impl Owner {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        Self::open(dir)
    }

    fn open(dir: tempfile::TempDir) -> Self {
        let db = ContextDb::open(&dir.path().join("context.db")).unwrap();
        let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
        let module = crate::module::Module::new(
            Client::default(),
            Settings::default(),
            Some(db),
            Some(store),
        );
        module.app_read().session_seen(
            &SessionRef::new("test", "mock", "s1"),
            &crate::route::Project {
                id: PROJECT.into(),
                root: dir.path().display().to_string(),
            },
            "head",
        );
        Self { dir, module }
    }

    /// Stop this module and start another on the same stores, as a restart
    /// of the module process does.
    async fn restart(self) -> Self {
        let Owner { dir, module } = self;
        // The app reader owns its SQLite connections on a separate thread.
        let reader_exit = module.observe_app_reader_exit();
        drop(module);
        reader_exit
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the old app reader must close its stores before reopening");
        let restarted = Self::open(dir);
        // Isolate crash recovery from the new reader's initial SQLite reads.
        assert!(restarted.module.app_read().knows_project(PROJECT).await);
        restarted
    }

    fn conn(&self) -> Connection {
        crate::retire::metadata::test_guard::open(self.dir.path().join("context.db")).unwrap()
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, wire::ErrorBody> {
        self.call_with_check(method, params, &|_, _| Box::pin(async { Ok(()) }))
            .await
    }

    async fn call_with_check(
        &self,
        method: &str,
        params: Value,
        check: &crate::user_commands::delete_approval::FakeCheck,
    ) -> Result<Value, wire::ErrorBody> {
        use crate::user_commands::delete_approval::Check;
        let body = serde_json::to_vec(&json!({"method": method, "params": params})).unwrap();
        self.module
            .command_request_with_check(&occipital(), &body, Check::Fake(check))
            .await
    }

    async fn preview(
        &self,
        id: &str,
        subject: Value,
        args: Value,
    ) -> Result<Value, wire::ErrorBody> {
        self.call(
            "commands.preview",
            json!({"id": id, "subject": subject, "args": args, "caller": caller()}),
        )
        .await
    }

    async fn run(
        &self,
        id: &str,
        subject: Value,
        args: Value,
        version: &str,
        request_id: &str,
    ) -> Result<Value, wire::ErrorBody> {
        self.call(
            "commands.run",
            json!({
                "id": id, "subject": subject, "args": args, "caller": caller(),
                "preview_version": version, "request_id": request_id,
            }),
        )
        .await
    }

    /// Preview a command that must be available, then run it.
    async fn apply(
        &self,
        id: &str,
        subject: Value,
        args: Value,
        request_id: &str,
    ) -> (Value, Value) {
        let preview = self
            .preview(id, subject.clone(), args.clone())
            .await
            .unwrap();
        assert_eq!(preview["available"], true, "{id}: {preview}");
        let version = preview["version"].as_str().unwrap().to_owned();
        let answer = self
            .run(id, subject, args, &version, request_id)
            .await
            .unwrap();
        (preview, answer)
    }

    async fn memory_get(&self, id: i64) -> Value {
        self.module
            .app_request("memories.get", json!({"id": id}))
            .await
            .unwrap()["memory"]
            .clone()
    }
}

/// Insert a live memory as a writer would have left it.
fn memory(
    conn: &Connection,
    level: &str,
    owner: &str,
    category: (&str, &str),
    content: &str,
) -> i64 {
    conn.execute(
        "INSERT INTO memories(level, owner_id, category, origin_category, content, normalized_hash,
                              importance, status, first_seen_at, created_at, updated_at, last_seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 50, 'active', 1, 1, 1, 1)",
        params![
            level,
            owner,
            category.0,
            category.1,
            content,
            crate::memory_writes::normalized_hash(content)
        ],
    )
    .unwrap();
    conn.last_insert_rowid()
}

const ARCHITECTURE: (&str, &str) = ("swe:architecture", "ARCHITECTURE");
const PREFERENCES: (&str, &str) = ("base:preferences", "PREFERENCES");

fn row(conn: &Connection, id: i64) -> Option<(String, String, Option<i64>, String, i64)> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT content, category, importance, status, revision FROM memories WHERE id = ?1",
        [id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )
    .optional()
    .unwrap()
}

fn count(conn: &Connection, sql: &str, id: i64) -> i64 {
    conn.query_row(sql, [id], |row| row.get(0)).unwrap()
}

/// An agent's own update of a project memory, through its writer.
fn agent_update(conn: &mut Connection, id: i64, content: &str) {
    let revision: i64 = conn
        .query_row("SELECT revision FROM memories WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .unwrap();
    crate::memory_writes::mutate(
        conn,
        &crate::memory_writes::Writer {
            harness: "mock",
            session: "s1",
            project: PROJECT,
            authority: None,
            line: None,
        },
        &crate::memory_writes::Change {
            operation: crate::memory_writes::Operation::Update,
            targets: &[(id, revision)],
            content: Some(content),
            category: None,
            reason: None,
        },
    )
    .unwrap();
}

/// A finished dreamer run of the project that raised each memory's
/// importance to 95, recorded the way the dreamer's tasks record theirs: one
/// history decision keyed by the run, and its journal entry.
fn dream_run(conn: &mut Connection, ids: &[i64]) -> i64 {
    dream_run_setting(conn, ids, "importance = 95")
}

/// [`dream_run`] with the columns `set` names, as SQL, written instead.
fn dream_run_setting(conn: &mut Connection, ids: &[i64], set: &str) -> i64 {
    conn.execute(
        "INSERT INTO dream_task_runs(task, kind, level, owner_id, profile, started_at, ended_at, outcome, proposed, applied)
         VALUES ('swe:classify-memories', 'classify-memories', 'project', ?1, '@cortexkit/memory-swe', 10, 20, 'applied', ?2, ?2)",
        params![PROJECT, ids.len() as i64],
    )
    .unwrap();
    let run = conn.last_insert_rowid();
    let tx = conn.transaction().unwrap();
    let (mut before, mut after) = (Vec::new(), Vec::new());
    for id in ids {
        before.push(history_snapshot(&tx, *id).unwrap());
        tx.execute(
            &format!("UPDATE memories SET {set}, revision = revision + 1 WHERE id = ?1"),
            [id],
        )
        .unwrap();
        after.push(history_snapshot(&tx, *id).unwrap());
    }
    let key = format!("dream-run:{run}:0");
    let decision = record_history(
        &tx,
        &History {
            key: &key,
            project: PROJECT,
            writer: "dreamer",
            operation: "classify",
            reason: "classify-memories",
            now: 20,
            before: &before,
            after: &after,
            source_ids: ids,
            survivor_id: None,
            evidence: json!([]),
        },
    )
    .unwrap();
    tx.execute(
        "INSERT INTO memory_journal(project_path, decision_key, operation, receipt_json, applied_at, before_json, after_json)
         VALUES (?1, ?2, 'classify', '{}', 20, ?3, ?3)",
        params![PROJECT, key, history_json(&decision)],
    )
    .unwrap();
    tx.commit().unwrap();
    run
}

#[tokio::test]
async fn describe_declares_every_owner_command_with_its_subject_kind_and_effect() {
    let owner = Owner::new();
    let described: wire::DescribeReply =
        serde_json::from_value(owner.call("commands.describe", json!({})).await.unwrap()).unwrap();
    described.check().unwrap();
    let ids: Vec<&str> = described
        .commands
        .iter()
        .map(|command| command.id.as_str())
        .collect();
    let mut expected = vec!["flush", "wrapup"];
    let per_level: Vec<String> = ["global", "workspace", "project", "agent"]
        .iter()
        .flat_map(|level| {
            ["edit", "archive", "restore", "delete", "undo"]
                .iter()
                .map(move |verb| format!("{level}_memory_{verb}"))
        })
        .collect();
    for id in &per_level {
        expected.push(id);
        if id == "project_memory_undo" {
            expected.push("project_leftovers_delete");
        }
    }
    expected.extend([
        "observation_promote",
        "observation_dismiss",
        "dreamer_run_now",
        "dreamer_run_all",
        "dreamer_undo_run",
        "docs_proposal_dismiss",
        "note_edit",
        "note_dismiss",
        "note_delete",
    ]);
    assert_eq!(ids, expected);
    for command in &described.commands {
        let destroys = command.effects == ["destroys"];
        assert_eq!(
            destroys,
            command.id.ends_with("_delete"),
            "{}: {:?}",
            command.id,
            command.effects
        );
        let kind = match command.id.split('_').next().unwrap() {
            "flush" | "wrapup" => wire::SubjectKind::Session,
            "global" | "observation" => wire::SubjectKind::Computer,
            "workspace" => wire::SubjectKind::Workspace,
            "agent" => wire::SubjectKind::Agent,
            _ => wire::SubjectKind::Project,
        };
        assert_eq!(command.subject, kind, "{}", command.id);
    }
    // Each level's edit offers `keep` first, then only the categories that
    // level may hold, in profile order.
    let edit = described
        .commands
        .iter()
        .find(|command| command.id == "global_memory_edit")
        .unwrap();
    let category = edit.args.iter().find(|arg| arg.key == "category").unwrap();
    let values: Vec<&str> = category
        .options
        .as_ref()
        .unwrap()
        .iter()
        .map(|option| option.value.as_str())
        .collect();
    assert_eq!(
        values,
        [
            "keep",
            "base:communication",
            "base:preferences",
            "base:boundaries",
            "base:working-style",
            "base:identity",
            "swe:engineering-practice",
            "swe:dev-environment"
        ]
    );
    // A command no build declares is still refused by name.
    let refused = owner
        .preview("project_memory_shred", project(), json!({"ids": "1"}))
        .await
        .unwrap_err();
    assert_eq!(refused.code, wire::UNKNOWN_COMMAND);
}

/// The `dreamer_run_now` task choice names each task by the title its row
/// shows in `dreamer.status`, so the two places cannot call one task by two
/// names; the values stay the bare kinds the command takes.
#[tokio::test]
async fn dreamer_run_now_choices_use_the_dreamer_status_titles() {
    let owner = Owner::new();
    let described: wire::DescribeReply =
        serde_json::from_value(owner.call("commands.describe", json!({})).await.unwrap()).unwrap();
    let run_now = described
        .commands
        .iter()
        .find(|command| command.id == "dreamer_run_now")
        .unwrap();
    let task = run_now.args.iter().find(|arg| arg.key == "task").unwrap();
    let options = task.options.as_ref().unwrap();
    let values: Vec<&str> = options.iter().map(|option| option.value.as_str()).collect();
    assert_eq!(
        values,
        [
            "classify-memories",
            "compress-cues",
            "curate",
            "keeper",
            "maintain-docs",
            "map-memories",
            "reflect-events",
            "refresh-primers",
            "verify",
            "verify-broad"
        ]
    );
    for option in options {
        let (title, _) = crate::dreamer::engine::task_words(&option.value)
            .unwrap_or_else(|| panic!("{} has no status title", option.value));
        assert_eq!(option.label, title, "{}", option.value);
    }
    // A kind the status has no title for is spelled out from its name, so
    // its label is never blank.
    assert_eq!(
        crate::user_commands::dreamer::task_title("future-task"),
        "Future task"
    );
}
#[tokio::test]
async fn edit_records_a_person_history_entry_and_undo_restores_the_row() {
    let owner = Owner::new();
    let conn = owner.conn();
    let id = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Views are immutable.",
    );
    let args = json!({"id": id, "content": "Views are immutable once offered.", "category": "swe:constraints", "importance": 70});
    let (preview, answer) = owner
        .apply("project_memory_edit", project(), args, "edit-1")
        .await;
    assert_eq!(preview["table"]["rows"][2]["cells"][1]["value"], 2.0);
    assert_eq!(answer["outcome"], "applied");
    assert_eq!(answer["facts"][1]["label"], "Revision");
    assert_eq!(answer["facts"][1]["value"], 2.0);
    assert_eq!(
        row(&conn, id).unwrap(),
        (
            "Views are immutable once offered.".into(),
            "swe:constraints".into(),
            Some(70),
            "active".into(),
            65_538
        )
    );
    let tag: String = conn
        .query_row(
            "SELECT origin_category FROM memories WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tag, "CONSTRAINTS");
    let read = owner.memory_get(id).await;
    assert_eq!(read["history"][0]["writer"], "person");
    assert_eq!(read["history"][0]["revision"], 65_538);
    assert_eq!(read["history"][0]["before"], "Views are immutable.");
    // A preview with nothing to change says so.
    let same = owner
        .preview(
            "project_memory_edit",
            project(),
            json!({"id": id, "content": "Views are immutable once offered.", "category": "keep"}),
        )
        .await
        .unwrap();
    assert_eq!(same["reason"], "no_change");

    let (_, undone) = owner
        .apply(
            "project_memory_undo",
            project(),
            json!({"id": id, "revision": 65_538}),
            "undo-1",
        )
        .await;
    assert_eq!(undone["outcome"], "applied");
    assert_eq!(undone["facts"][1]["value"], 3.0);
    assert_eq!(
        row(&conn, id).unwrap(),
        (
            "Views are immutable.".into(),
            "swe:architecture".into(),
            Some(50),
            "active".into(),
            131_075
        )
    );
    let read = owner.memory_get(id).await;
    assert_eq!(read["history"][0]["writer"], "person");
    assert_eq!(read["history"][0]["after"], "Views are immutable.");
    let unknown = owner
        .preview(
            "project_memory_undo",
            project(),
            json!({"id": id, "revision": 9}),
        )
        .await
        .unwrap();
    assert_eq!(unknown["reason"], "history_not_found");
}

#[tokio::test]
async fn archive_and_restore_count_what_they_skip_and_round_trip() {
    let owner = Owner::new();
    let conn = owner.conn();
    let a = memory(&conn, "project", PROJECT, ARCHITECTURE, "First rule.");
    let b = memory(&conn, "project", PROJECT, ARCHITECTURE, "Second rule.");
    conn.execute("UPDATE memories SET status = 'archived' WHERE id = ?1", [b])
        .unwrap();
    let ids = json!({"ids": format!("{a}, {b}")});
    let (preview, answer) = owner
        .apply(
            "project_memory_archive",
            project(),
            ids.clone(),
            "archive-1",
        )
        .await;
    assert_eq!(preview["facts"][0]["value"], 1.0);
    assert_eq!(preview["facts"][1]["label"], "Already archived");
    assert_eq!(preview["facts"][1]["value"], 1.0);
    assert_eq!(answer["facts"][0]["value"], 1.0);
    assert_eq!(row(&conn, a).unwrap().3, "archived");
    let again = owner
        .preview("project_memory_archive", project(), ids.clone())
        .await
        .unwrap();
    assert_eq!(again["reason"], "nothing_to_change");
    let (preview, _) = owner
        .apply("project_memory_restore", project(), ids, "restore-1")
        .await;
    assert_eq!(preview["facts"][0]["value"], 2.0);
    assert_eq!(row(&conn, a).unwrap().3, "active");
    assert_eq!(row(&conn, b).unwrap().3, "active");
    assert_eq!(owner.memory_get(a).await["history"][0]["writer"], "person");
}

#[tokio::test]
async fn subjects_must_hold_the_rows_they_name() {
    let owner = Owner::new();
    let conn = owner.conn();
    let mine = memory(&conn, "project", PROJECT, ARCHITECTURE, "Mine.");
    let theirs = memory(&conn, "project", OTHER, ARCHITECTURE, "Theirs.");
    let global = memory(
        &conn,
        "global",
        "self",
        PREFERENCES,
        "Prefers short replies.",
    );
    let unknown = owner
        .preview(
            "project_memory_archive",
            json!({"kind": "project", "project_id": "pj-never-seen"}),
            json!({"ids": mine.to_string()}),
        )
        .await
        .unwrap_err();
    assert_eq!(unknown.code, wire::UNKNOWN_SUBJECT);
    // No session of this project was set up here. Its memories came from
    // another of the person's computers, and only they can be acted on.
    let other = json!({"kind": "project", "project_id": OTHER});
    let shared = memory(&conn, "project", OTHER, ARCHITECTURE, "Shared.");
    owner
        .apply(
            "project_memory_archive",
            other.clone(),
            json!({"ids": shared.to_string()}),
            "archive-shared",
        )
        .await;
    assert_eq!(row(&conn, shared).unwrap().3, "archived");
    let refused = owner
        .preview("dreamer_run_now", other, json!({"task": "keeper"}))
        .await
        .unwrap_err();
    assert_eq!(refused.code, wire::UNKNOWN_SUBJECT);
    // What an agent staged is no project's memory.
    let stage = crate::memory_levels::agent_staging_key("agent_0000000000000002");
    let staged = memory(&conn, "project", &stage, ARCHITECTURE, "Staged.");
    let refused = owner
        .preview(
            "project_memory_archive",
            json!({"kind": "project", "project_id": stage}),
            json!({"ids": staged.to_string()}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, wire::UNKNOWN_SUBJECT);
    let refused = owner
        .preview(
            "agent_memory_archive",
            json!({"kind": "agent", "agent_id": "ag-none"}),
            json!({"ids": "1"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, wire::UNKNOWN_SUBJECT);
    let refused = owner
        .preview(
            "project_memory_archive",
            project(),
            json!({"ids": format!("{mine},{theirs},{global}")}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, wire::INVALID_PARAMS);
    assert_eq!(
        refused.detail.as_ref().unwrap()["ids"],
        json!([theirs, global])
    );
    assert!(
        refused.message.contains(&theirs.to_string()),
        "{}",
        refused.message
    );
    let refused = owner
        .run(
            "project_memory_delete",
            project(),
            json!({"ids": theirs.to_string()}),
            "any",
            "delete-theirs",
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, wire::INVALID_PARAMS);
    assert!(row(&conn, theirs).is_some());
    // The person's own memories are the computer's.
    let (_, answer) = owner
        .apply(
            "global_memory_archive",
            computer(),
            json!({"ids": global.to_string()}),
            "g1",
        )
        .await;
    assert_eq!(answer["outcome"], "applied");
    // A workspace or agent is known by its memories.
    let workspace = memory(&conn, "workspace", "ws-1", ARCHITECTURE, "Shared rule.");
    let (_, answer) = owner
        .apply(
            "workspace_memory_archive",
            json!({"kind": "workspace", "workspace_id": "ws-1"}),
            json!({"ids": workspace.to_string()}),
            "w1",
        )
        .await;
    assert_eq!(answer["outcome"], "applied");
    // A category the level may not hold is refused before the person confirms.
    let refused = owner
        .preview(
            "project_memory_edit",
            project(),
            json!({"id": mine, "category": "base:identity"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, wire::INVALID_PARAMS);
    // Ids are a comma-separated list of 1 to 200 distinct positive ids.
    for ids in [
        "",
        "0",
        "1,1",
        "a",
        &(1..=201)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(","),
    ] {
        let refused = owner
            .preview("project_memory_archive", project(), json!({"ids": ids}))
            .await
            .unwrap_err();
        assert_eq!(
            refused.detail.as_ref().unwrap()["field"],
            "args.ids",
            "{ids}"
        );
    }
}

#[tokio::test]
async fn a_preview_moves_only_with_its_rows_and_a_stale_run_changes_nothing() {
    let owner = Owner::new();
    let mut conn = owner.conn();
    let target = memory(&conn, "project", PROJECT, ARCHITECTURE, "Target.");
    let bystander = memory(&conn, "project", PROJECT, ARCHITECTURE, "Bystander.");
    let args = json!({"ids": target.to_string()});
    let first = owner
        .preview("project_memory_archive", project(), args.clone())
        .await
        .unwrap();
    agent_update(&mut conn, bystander, "Bystander, edited.");
    conn.execute(
        "UPDATE memories SET seen_count = 9, retrieval_count = 4, last_seen_at = 99 WHERE id = ?1",
        [target],
    )
    .unwrap();
    let second = owner
        .preview("project_memory_archive", project(), args.clone())
        .await
        .unwrap();
    assert_eq!(first["version"], second["version"]);
    agent_update(&mut conn, target, "Target, edited.");
    let third = owner
        .preview("project_memory_archive", project(), args.clone())
        .await
        .unwrap();
    assert_ne!(first["version"], third["version"]);
    let stale = owner
        .run(
            "project_memory_archive",
            project(),
            args,
            first["version"].as_str().unwrap(),
            "stale-1",
        )
        .await
        .unwrap();
    assert_eq!(stale["outcome"], "preview_stale");
    assert_eq!(row(&conn, target).unwrap().3, "active");
}

#[tokio::test]
async fn a_retried_request_after_a_restart_replays_its_answer_without_acting_again() {
    let owner = Owner::new();
    let conn = owner.conn();
    let id = memory(&conn, "project", PROJECT, ARCHITECTURE, "Replayed.");
    let args = json!({"id": id, "importance": 80});
    let preview = owner
        .preview("project_memory_edit", project(), args.clone())
        .await
        .unwrap();
    let version = preview["version"].as_str().unwrap().to_owned();
    let first = owner
        .run(
            "project_memory_edit",
            project(),
            args.clone(),
            &version,
            "once-1",
        )
        .await
        .unwrap();
    assert_eq!(first["outcome"], "applied");
    drop(conn);
    let owner = owner.restart().await;
    let conn = owner.conn();
    let again = owner
        .run(
            "project_memory_edit",
            project(),
            args.clone(),
            &version,
            "once-1",
        )
        .await
        .unwrap();
    assert_eq!(again, first);
    assert_eq!(row(&conn, id).unwrap().4, 65_538, "the edit ran once");
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM memory_history WHERE memory_id = ?1",
            id
        ),
        1
    );
    // A new request id with the old preview is a new run, refused as stale.
    let fresh = owner
        .run(
            "project_memory_edit",
            project(),
            args.clone(),
            &version,
            "once-2",
        )
        .await
        .unwrap();
    assert_eq!(fresh["outcome"], "preview_stale");
    // The same id with another body is a conflict.
    let conflict = owner
        .run(
            "project_memory_edit",
            project(),
            json!({"id": id, "importance": 81}),
            &version,
            "once-1",
        )
        .await
        .unwrap();
    assert_eq!(conflict["outcome"], "request_conflict");
    // The same id on another subject is a different run.
    let global = memory(
        &conn,
        "global",
        "self",
        PREFERENCES,
        "Prefers short replies.",
    );
    let (_, other) = owner
        .apply(
            "global_memory_archive",
            computer(),
            json!({"ids": global.to_string()}),
            "once-1",
        )
        .await;
    assert_eq!(other["outcome"], "applied");
    // Answers older than a day are gone.
    let store = Connection::open(owner.dir.path().join("sessions.db")).unwrap();
    store
        .execute(
            "UPDATE owner_command_answers SET stored_at = stored_at - 86400001",
            [],
        )
        .unwrap();
    let expired = owner
        .run("project_memory_edit", project(), args, &version, "once-1")
        .await
        .unwrap();
    assert_eq!(expired["outcome"], "preview_stale");
}

#[tokio::test]
async fn delete_removes_the_memory_and_everything_derived_from_its_text() {
    let owner = Owner::new();
    let mut conn = owner.conn();
    let id = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Secret marker zebra.",
    );
    let kept = memory(&conn, "project", PROJECT, ARCHITECTURE, "Kept marker.");
    agent_update(&mut conn, id, "Secret marker zebra, revised.");
    let run = dream_run(&mut conn, &[id, kept]);
    conn.execute(
        "INSERT INTO memory_embeddings(memory_id, embedding, model_id) VALUES (?1, x'00', 'model')",
        [id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_clause_evidence(memory_id, revision, clause_ordinal, text_hash, evidence_json)
         VALUES (?1, 3, 0, 'h', '{\"quote\":\"Secret marker zebra\"}')",
        [id],
    )
    .unwrap();
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH 'zebra' AND ?1 > 0",
            1
        ),
        1
    );
    let (preview, answer) = owner
        .apply(
            "project_memory_delete",
            project(),
            json!({"ids": id.to_string()}),
            "delete-1",
        )
        .await;
    assert_eq!(preview["facts"][1]["label"], "History entries");
    assert_eq!(preview["facts"][1]["value"], 2.0);
    assert_eq!(answer["facts"][0]["value"], 1.0);
    assert!(row(&conn, id).is_none());
    for table in [
        "memory_history",
        "memory_embeddings",
        "memory_clause_evidence",
        "memory_classification_items",
        "memory_applied_rows",
    ] {
        assert_eq!(
            count(
                &conn,
                &format!("SELECT COUNT(*) FROM {table} WHERE memory_id = ?1"),
                id
            ),
            0,
            "{table}"
        );
    }
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH 'zebra' AND ?1 > 0",
            1
        ),
        0
    );
    let leaks: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memory_journal
              WHERE instr(COALESCE(before_json, '') || COALESCE(after_json, '') || receipt_json, 'zebra') > 0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(leaks, 0, "no journal row keeps the deleted text");
    // The dreamer run still names the memory it changed, by id only.
    let read = owner
        .module
        .app_request("dreamer.run", json!({"id": run}))
        .await
        .unwrap();
    assert_eq!(read["run"]["changed_memory_ids"], json!([id, kept]));
    assert_eq!(read["run"]["changes"]["written"], 2);
    assert!(row(&conn, kept).is_some());
    let gone = owner
        .module
        .app_request("memories.get", json!({"id": id}))
        .await;
    assert_eq!(gone.unwrap_err().code, "memory_not_found");
}

#[tokio::test]
async fn undo_run_reverts_the_run_and_names_a_memory_changed_after_it() {
    let owner = Owner::new();
    let mut conn = owner.conn();
    let a = memory(&conn, "project", PROJECT, ARCHITECTURE, "Run changed me.");
    let b = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Run changed me too.",
    );
    let run = dream_run(&mut conn, &[a, b]);
    agent_update(&mut conn, b, "Then an agent changed me.");
    let args = json!({"run_id": run});
    let (preview, answer) = owner
        .apply("dreamer_undo_run", project(), args.clone(), "undo-run-1")
        .await;
    assert_eq!(preview["facts"][0]["value"], 1.0);
    assert_eq!(preview["facts"][1]["value"], 1.0);
    assert_eq!(
        preview["table"]["rows"][1],
        json!({"label": format!("Memory {b} changed after the run"), "cells": [{"state": "stale"}]})
    );
    assert_eq!(answer["outcome"], "applied");
    assert_eq!(
        answer["facts"][2]["label"],
        format!("Memory {b} changed after the run")
    );
    assert_eq!(answer["facts"][2]["state"], "stale");
    assert_eq!(row(&conn, a).unwrap().2, Some(50));
    assert_eq!(row(&conn, a).unwrap().4, 65_539);
    let b_now = row(&conn, b).unwrap();
    assert_eq!(b_now.0, "Then an agent changed me.");
    assert_eq!(b_now.2, Some(95));
    assert_eq!(owner.memory_get(a).await["history"][0]["writer"], "person");
    let again = owner
        .preview("dreamer_undo_run", project(), args)
        .await
        .unwrap();
    assert_eq!(again["reason"], "nothing_to_undo");
    let other = owner
        .preview("dreamer_undo_run", project(), json!({"run_id": run + 10}))
        .await
        .unwrap_err();
    assert_eq!(other.detail.unwrap()["ids"], json!([run + 10]));
}

#[tokio::test]
async fn run_undo_counts_restored_rows_not_planned_rows() {
    let owner = Owner::new();
    let mut conn = owner.conn();
    let restored = memory(&conn, "project", PROJECT, ARCHITECTURE, "Restore my score.");
    let unchanged = memory(&conn, "project", PROJECT, ARCHITECTURE, "Keep my score.");
    let edited = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Keep my later edit.",
    );
    // Classification recorded a revision but left this memory's importance unchanged.
    conn.execute(
        "UPDATE memories SET importance = 95 WHERE id = ?1",
        [unchanged],
    )
    .unwrap();
    let run = dream_run(&mut conn, &[restored, unchanged, edited]);
    agent_update(&mut conn, edited, "This edit came after classification.");
    let unchanged_before = row(&conn, unchanged).unwrap();
    let edited_before = row(&conn, edited).unwrap();

    let (preview, answer) = owner
        .apply(
            "dreamer_undo_run",
            project(),
            json!({"run_id": run}),
            "undo-count",
        )
        .await;

    assert_eq!(preview["facts"][0]["value"], 2.0);
    assert_eq!(preview["facts"][1]["value"], 1.0);
    assert_eq!(answer["outcome"], "applied");
    assert_eq!(answer["facts"][0]["label"], "Memories restored");
    assert_eq!(answer["facts"][0]["value"], 1.0);
    assert_eq!(row(&conn, restored).unwrap().2, Some(50));
    assert_eq!(row(&conn, unchanged).unwrap(), unchanged_before);
    assert_eq!(row(&conn, edited).unwrap(), edited_before);
}

#[tokio::test]
async fn undo_run_puts_back_the_mappings_a_map_run_wrote() {
    use crate::dreamer::tasks::map_memories::{
        mapping_rows, put_mapping, record_mappings, MappingRow,
    };
    let owner = Owner::new();
    let mut conn = owner.conn();
    let a = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Mapped by the run.",
    );
    let b = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Mapped before the run too.",
    );
    conn.execute(
        "INSERT INTO memory_verifications(memory_id, file_path, verified_at, mapped_at, mapping_origin)
         VALUES (?1, 'src/old.rs', 3, 2, 'mapper')",
        [b],
    )
    .unwrap();
    // A finished map run that mapped both to one file, recorded by the map
    // task's own journal writer.
    conn.execute(
        "INSERT INTO dream_task_runs(task, kind, level, owner_id, profile, started_at, ended_at, outcome, proposed, applied)
         VALUES ('swe:map-memories', 'map-memories', 'project', ?1, '@cortexkit/memory-swe', 10, 20, 'applied', 2, 2)",
        [PROJECT],
    )
    .unwrap();
    let run = conn.last_insert_rowid();
    let tx = conn.transaction().unwrap();
    let mut changes = Vec::new();
    for id in [a, b] {
        let before = mapping_rows(&tx, id).unwrap();
        let after = vec![MappingRow {
            file_path: "src/new.rs".into(),
            mapping_origin: "mapper".into(),
            verified_at: 0,
            mapped_at: 20,
        }];
        put_mapping(&tx, id, &after).unwrap();
        changes.push((id, before, after));
    }
    record_mappings(
        &tx,
        PROJECT,
        &format!("dream-run:{run}:map-memories:0"),
        &changes,
        20,
    )
    .unwrap();
    tx.commit().unwrap();

    let args = json!({"run_id": run});
    let (preview, answer) = owner
        .apply("dreamer_undo_run", project(), args.clone(), "undo-map-1")
        .await;
    assert_eq!(
        preview["effect"],
        format!("Reverts 2 mappings of dreamer run {run} as one undo.")
    );
    let labels = |facts: &Value| -> Vec<(String, f64)> {
        facts
            .as_array()
            .unwrap()
            .iter()
            .map(|fact| {
                (
                    fact["label"].as_str().unwrap().to_owned(),
                    fact["value"].as_f64().unwrap(),
                )
            })
            .collect()
    };
    let counts = vec![
        ("Memories restored".to_owned(), 0.0),
        ("Mappings restored".to_owned(), 2.0),
        ("Left alone".to_owned(), 0.0),
    ];
    assert_eq!(labels(&preview["facts"]), counts);
    assert_eq!(
        preview["table"]["rows"],
        json!([
            {"label": format!("Mapping of memory {a}"), "cells": [{"state": "ready"}]},
            {"label": format!("Mapping of memory {b}"), "cells": [{"state": "ready"}]},
        ])
    );
    assert_eq!(answer["outcome"], "applied");
    assert_eq!(labels(&answer["facts"]), counts);
    // a had no mapping before the run; b gets its old file back as it was.
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM memory_verifications WHERE memory_id = ?1",
            a
        ),
        0
    );
    let restored: (String, i64, i64) = conn
        .query_row(
            "SELECT file_path, verified_at, mapped_at FROM memory_verifications WHERE memory_id = ?1",
            [b],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(restored, ("src/old.rs".to_owned(), 3, 2));
    // The mappings travel with their memories at the new revisions.
    assert_eq!(row(&conn, a).unwrap().4, 65_538);
    assert_eq!(row(&conn, b).unwrap().4, 65_538);
    let again = owner
        .preview("dreamer_undo_run", project(), args)
        .await
        .unwrap();
    assert_eq!(again["reason"], "nothing_to_undo");
}

#[tokio::test]
async fn observations_promote_to_a_global_memory_or_leave_review() {
    let owner = Owner::new();
    let conn = owner.conn();
    for content in ["Likes terse answers.", "Works late.", "Uses vim."] {
        conn.execute(
            "INSERT INTO memory_observations(content, proposed_category, session_id, project_id, created_at)
             VALUES (?1, 'base:preferences', 's1', ?2, 5)",
            params![content, PROJECT],
        )
        .unwrap();
    }
    let (_, answer) = owner
        .apply(
            "observation_promote",
            computer(),
            json!({"id": 1, "category": "base:preferences"}),
            "promote-1",
        )
        .await;
    let memory_id = answer["facts"][1]["value"].as_f64().unwrap() as i64;
    let (content, category, _, status, revision) = row(&conn, memory_id).unwrap();
    assert_eq!(revision, 65_537);
    assert_eq!(
        (content.as_str(), category.as_str(), status.as_str()),
        ("Likes terse answers.", "base:preferences", "active")
    );
    let read = owner.memory_get(memory_id).await;
    assert_eq!(read["level"], "global");
    assert_eq!(read["history"][0]["writer"], "person");
    let again = owner
        .preview(
            "observation_promote",
            computer(),
            json!({"id": 1, "category": "base:preferences"}),
        )
        .await
        .unwrap();
    assert_eq!(again["reason"], "already_reviewed");
    let (preview, answer) = owner
        .apply(
            "observation_dismiss",
            computer(),
            json!({"ids": "1,2,3"}),
            "dismiss-1",
        )
        .await;
    assert_eq!(preview["facts"][0]["value"], 2.0);
    assert_eq!(answer["facts"][0]["value"], 2.0);
    let pending: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memory_observations WHERE consumed_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending, 0);
    let missing = owner
        .preview("observation_dismiss", computer(), json!({"ids": "9"}))
        .await
        .unwrap_err();
    assert_eq!(missing.detail.unwrap()["ids"], json!([9]));
}

fn note(conn: &Connection, project: &str, content: &str) -> i64 {
    conn.execute(
        "INSERT INTO notes(type, status, content, session_id, harness, project_path, created_at, updated_at)
         VALUES ('session', 'active', ?1, 's1', 'mock', ?2, 5, 5)",
        params![content, project],
    )
    .unwrap();
    conn.last_insert_rowid()
}

#[tokio::test]
async fn notes_are_edited_dismissed_and_deleted_within_their_project() {
    let owner = Owner::new();
    let conn = owner.conn();
    let a = note(&conn, PROJECT, "Check the fold.");
    let b = note(&conn, PROJECT, "Ask about caching.");
    let theirs = note(&conn, OTHER, "Not this project's.");
    owner
        .apply(
            "note_edit",
            project(),
            json!({"id": a, "content": "Check the fold twice."}),
            "n1",
        )
        .await;
    let text: String = conn
        .query_row("SELECT content FROM notes WHERE id = ?1", [a], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(text, "Check the fold twice.");
    owner
        .apply(
            "note_dismiss",
            project(),
            json!({"ids": format!("{a},{b}")}),
            "n2",
        )
        .await;
    let dismissed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM notes WHERE status = 'dismissed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(dismissed, 2);
    owner
        .apply(
            "note_delete",
            project(),
            json!({"ids": b.to_string()}),
            "n3",
        )
        .await;
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM notes WHERE id = ?1", b),
        0
    );
    let refused = owner
        .preview("note_delete", project(), json!({"ids": theirs.to_string()}))
        .await
        .unwrap_err();
    assert_eq!(refused.detail.unwrap()["ids"], json!([theirs]));
}

/// A move that freezes a note's chat after the command has read the note,
/// and before it writes, leaves the note as the move found it.
#[tokio::test]
async fn a_note_command_does_not_write_into_a_chat_a_move_just_froze() {
    use crate::agent_data::journal::{Cut, Moving, MovingState};
    use cortexkit_role_agent_data::step::Step;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};

    for (id, key) in [("note_edit", "id"), ("note_dismiss", "ids")] {
        let owner = Owner::new();
        let conn = owner.conn();
        let row = note(&conn, PROJECT, "Check the fold.");
        let args = if key == "id" {
            json!({"id": row, "content": "Check the fold twice."})
        } else {
            json!({"ids": row.to_string()})
        };
        let preview = owner.preview(id, project(), args.clone()).await.unwrap();
        assert_eq!(preview["available"], true, "{id}: {preview}");
        let journal = Arc::clone(owner.module.journal());
        let mut freeze = Some(move || {
            journal
                .change(|contents| {
                    contents.cuts.insert(
                        "move-out".into(),
                        Cut {
                            step: Step::Prepared,
                            ..Cut::default()
                        },
                    );
                    contents.session_mut("test", "mock", "s1").moving = Some(Moving {
                        cut: "move-out".into(),
                        state: MovingState::Frozen,
                    });
                })
                .unwrap();
        });
        let (froze, frozen) = std::sync::mpsc::channel();
        owner
            .module
            .context_store()
            .unwrap()
            .with_connection(|conn| {
                conn.authorizer(Some(move |context: AuthContext<'_>| {
                    if matches!(
                        context.action,
                        AuthAction::Transaction {
                            operation: TransactionOperation::Begin
                        }
                    ) {
                        if let Some(freeze) = freeze.take() {
                            freeze();
                            froze.send(()).unwrap();
                        }
                    }
                    Authorization::Allow
                }))
            })
            .unwrap();
        let answer = owner
            .run(
                id,
                project(),
                args,
                preview["version"].as_str().unwrap(),
                "during-a-move",
            )
            .await
            .unwrap();
        frozen.try_recv().expect("the move came between");
        assert_eq!(answer["outcome"], "preview_stale", "{id}: {answer}");
        let left: (String, String, i64) = conn
            .query_row(
                "SELECT content, status, updated_at FROM notes WHERE id = ?1",
                [row],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(left, ("Check the fold.".into(), "active".into(), 5), "{id}");
    }
}

/// An import brings a project's notes before a chat of the project is set up
/// here. The person can already change them; the dreamer, which such a
/// project doesn't have yet, still doesn't know it.
#[tokio::test]
async fn an_imported_projects_notes_can_be_changed_before_its_first_chat() {
    let owner = Owner::new();
    let conn = owner.conn();
    let other = json!({"kind": "project", "project_id": OTHER});
    let unknown = owner
        .preview("note_dismiss", other.clone(), json!({"ids": "1"}))
        .await
        .unwrap_err();
    assert_eq!(unknown.code, wire::UNKNOWN_SUBJECT);

    let imported = note(&conn, OTHER, "From the old store.");
    owner
        .apply(
            "note_dismiss",
            other.clone(),
            json!({"ids": imported.to_string()}),
            "n1",
        )
        .await;
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM notes WHERE status = 'dismissed' AND id = ?1",
            imported
        ),
        1
    );
    let dreamer = owner
        .preview("dreamer_run_now", other, json!({"task": "keeper"}))
        .await
        .unwrap_err();
    assert_eq!(dreamer.code, wire::UNKNOWN_SUBJECT);
}

/// Show the module's dreamer the project, as a session's Setup does, with
/// its schedule rows at a fixed due time so previews don't follow the clock.
fn dreamer_sees_the_project(owner: &Owner) {
    let db = ContextDb::open(&owner.dir.path().join("context.db")).unwrap();
    let engine = owner
        .module
        .dreamer_engine()
        .expect("a dreamer with context.db");
    engine.see_project(
        &db,
        PROJECT,
        &owner.dir.path().display().to_string(),
        Arc::new(crate::memory_profile::bundled_swe().unwrap()),
        // The recorded samples predate the keeper running by default, and none
        // of them is about the keeper, so the keeper stays off here.
        &crate::dreamer::engine::Settings {
            keeper_projects: Some(Vec::new()),
            ..Default::default()
        },
        1,
    );
    owner
        .conn()
        .execute(
            "UPDATE dream_schedules SET next_due_at = 4102444800000 WHERE owner_id = ?1",
            [PROJECT],
        )
        .unwrap();
}

fn watch_dreamer_unlock(owner: &Owner) -> tokio::task::JoinHandle<()> {
    use rusqlite::hooks::Action;
    let (deleted, release) = std::sync::mpsc::channel();
    owner
        .module
        .context_store()
        .unwrap()
        .with_connection(|conn| {
            conn.update_hook(Some(move |action: Action, _: &str, table: &str, _: i64| {
                if action == Action::SQLITE_DELETE && table == "dream_locks" {
                    let _ = deleted.send(());
                }
            }))
            .unwrap();
        });
    tokio::task::spawn_blocking(move || {
        release
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the completed dreamer run must delete its owner's lock");
    })
}

async fn run_ended(owner: &Owner, run: i64, unlocked: tokio::task::JoinHandle<()>) -> String {
    unlocked.await.unwrap();
    // The hook runs inside the DELETE. Read through the same shared
    // writer's mutex so its statement finishes before inspecting the rows.
    owner
        .module
        .context_store()
        .unwrap()
        .with_connection(|conn| {
            let held: i64 = conn
                .query_row("SELECT COUNT(*) FROM dream_locks", [], |row| row.get(0))
                .unwrap();
            assert_eq!(held, 0, "the completed run's lock was not released");
            conn.query_row(
                "SELECT outcome FROM dream_task_runs WHERE id = ?1 AND ended_at IS NOT NULL",
                [run],
                |row| row.get(0),
            )
            .expect("the run outcome must be durable before its owner is unlocked")
        })
}

#[tokio::test]
async fn dreamer_run_now_starts_a_counted_run_unless_the_lock_is_held() {
    let owner = Owner::new();
    let conn = owner.conn();
    let args = json!({"task": "classify-memories"});
    let unseen = owner
        .preview("dreamer_run_now", project(), args.clone())
        .await
        .unwrap();
    assert_eq!(unseen["reason"], "project_not_seen");
    dreamer_sees_the_project(&owner);
    conn.execute(
        "INSERT INTO dream_locks(level, owner_id, holder, task, acquired_at, expires_at)
         VALUES ('project', ?1, 'ck-mc:other', 'swe:curate', 1, 4102444800000)",
        [PROJECT],
    )
    .unwrap();
    let locked = owner
        .preview("dreamer_run_now", project(), args.clone())
        .await
        .unwrap();
    assert_eq!(locked["available"], false);
    assert_eq!(locked["reason"], "locked");
    conn.execute("DELETE FROM dream_locks", []).unwrap();
    // The preview names the task by the title `dreamer.status` shows for it.
    let shorten = owner
        .preview(
            "dreamer_run_now",
            project(),
            json!({"task": "compress-cues"}),
        )
        .await
        .unwrap();
    assert_eq!(
        shorten["effect"],
        "Runs the task \"Write notes for the picture of memories\" for this project now; it counts as the task's scheduled run.",
        "{shorten}"
    );
    let unlocked = watch_dreamer_unlock(&owner);
    let (preview, answer) = owner
        .apply("dreamer_run_now", project(), args.clone(), "now-1")
        .await;
    assert_ne!(preview["version"], locked["version"]);
    assert_eq!(
        preview["effect"],
        "Runs the task \"Rate how important memories are\" for this project now; it counts as the task's scheduled run."
    );
    assert_eq!(answer["outcome"], "started");
    let run = answer["facts"][0]["value"].as_f64().unwrap() as i64;
    // No memory needs classifying, so the run has nothing to do; it settles
    // the task's schedule as a scheduled run would.
    assert_eq!(run_ended(&owner, run, unlocked).await, "nothing_to_do");
    let (status, last_run_at, failures): (String, Option<i64>, i64) = conn
        .query_row(
            "SELECT last_status, last_run_at, failures FROM dream_schedules
              WHERE owner_id = ?1 AND task = 'swe:classify-memories'",
            [PROJECT],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "nothing_to_do");
    assert!(last_run_at.is_some());
    assert_eq!(failures, 0);
    // The old preview names the run that is now done: a repeat is stale.
    let stale = owner
        .run(
            "dreamer_run_now",
            project(),
            args,
            preview["version"].as_str().unwrap(),
            "now-2",
        )
        .await
        .unwrap();
    assert_eq!(stale["outcome"], "preview_stale");
}

#[tokio::test(start_paused = true)]
async fn restart_retry_run_now_preview_and_reply_explain_the_remaining_budget() {
    let owner = Owner::new();
    dreamer_sees_the_project(&owner);
    let conn = owner.conn();
    let (schedule, due): (String, i64) = conn
        .query_row(
            "SELECT schedule, next_due_at FROM dream_schedules
         WHERE owner_id = ?1 AND task = 'swe:classify-memories'",
            [PROJECT],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let journal = json!([{"scheduled_run": {
        "schedule": schedule, "due_at": due - 120_000, "predecessor": null,
        "holder": "older-writer", "resume_at": due, "disposition": "retry_scheduled",
    }}])
    .to_string();
    conn.execute(
        "INSERT INTO dream_task_runs(task, kind, level, owner_id, profile, started_at,
                                    ended_at, outcome, input_tokens, batches_json)
         VALUES ('swe:classify-memories', 'classify-memories', 'project', ?1, 'swe', 1,
                 2, 'interrupted', 20, ?2)",
        params![PROJECT, journal],
    )
    .unwrap();
    let prior = conn.last_insert_rowid();
    let args = json!({"task": "classify-memories"});
    let preview = owner
        .preview("dreamer_run_now", project(), args.clone())
        .await
        .unwrap();
    let wording = "Continues the interrupted task using its remaining budget.";
    assert_eq!(preview["effect"], wording);

    // The fingerprint must cover the retry marker, not only the run ID and slot.
    conn.execute("UPDATE dream_task_runs SET batches_json = json_remove(batches_json, '$[0].scheduled_run.resume_at') WHERE id = ?1", [prior]).unwrap();
    let stale = owner
        .run(
            "dreamer_run_now",
            project(),
            args.clone(),
            preview["version"].as_str().unwrap(),
            "changed-retry",
        )
        .await
        .unwrap();
    assert_eq!(stale["outcome"], "preview_stale");
    conn.execute(
        "UPDATE dream_task_runs SET batches_json = ?2 WHERE id = ?1",
        params![prior, journal],
    )
    .unwrap();
    let unlocked = watch_dreamer_unlock(&owner);
    let (preview, answer) = owner
        .apply("dreamer_run_now", project(), args, "retry-now")
        .await;
    assert_eq!(preview["effect"], wording);
    assert_eq!(answer["outcome"], "started");
    assert_eq!(answer["facts"][1]["label"], wording);
    let run = answer["facts"][0]["value"].as_f64().unwrap() as i64;
    assert_eq!(run_ended(&owner, run, unlocked).await, "nothing_to_do");
}

/// The wire bodies apps can build against, from these handlers on a
/// synthetic store, as the bytes a sample file holds: every sample of
/// `mc-user-commands-samples-v4`, recorded from the current code. The
/// newest sample set records them; older sets keep the bytes they were
/// tagged with.
async fn real_handler_samples() -> BTreeMap<String, String> {
    let owner = Owner::new();
    let mut conn = owner.conn();
    let edit = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Views are immutable once offered.",
    );
    let archive = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "The cut moves only on a rebuild.",
    );
    let restore = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Folds re-tier summaries.",
    );
    conn.execute(
        "UPDATE memories SET status = 'archived' WHERE id = ?1",
        [restore],
    )
    .unwrap();
    let delete = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "The 0.49 transform ran in the host.",
    );
    let undo = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Summaries publish without a rebuild.",
    );
    agent_update(
        &mut conn,
        undo,
        "Summaries publish without forcing a rebuild.",
    );
    let global = memory(
        &conn,
        "global",
        "self",
        PREFERENCES,
        "Prefers short answers.",
    );
    let workspace = memory(&conn, "workspace", "ws-1", ARCHITECTURE, "Shared rule.");
    let agent = memory(
        &conn,
        "agent",
        "ag-1",
        ("base:communication", "COMMUNICATION"),
        "Answers in English.",
    );
    let restored = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Classified by the dreamer.",
    );
    let left = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Classified, then edited.",
    );
    let run = dream_run(&mut conn, &[restored, left]);
    agent_update(&mut conn, left, "Classified, then edited by an agent.");
    for content in ["Likes terse answers.", "Works late."] {
        conn.execute(
            "INSERT INTO memory_observations(content, proposed_category, session_id, project_id, created_at)
             VALUES (?1, 'base:preferences', 's1', ?2, 5)",
            params![content, PROJECT],
        )
        .unwrap();
    }
    let proposal = docs_proposal(&mut conn, PROJECT, "/nonexistent/pj-owner");
    let note_edit = note(&conn, PROJECT, "Check the fold.");
    let note_dismiss = note(&conn, PROJECT, "Ask about caching.");
    let note_delete = note(&conn, PROJECT, "Old reminder.");

    let mut samples: BTreeMap<String, Value> = BTreeMap::new();
    samples.insert(
        "describe.json".into(),
        owner.call("commands.describe", json!({})).await.unwrap(),
    );
    let cases: Vec<(&str, Value, Value)> = vec![
        (
            "project_memory_edit",
            project(),
            json!({"id": edit, "content": "Views are immutable once the runner has them.", "importance": 80}),
        ),
        (
            "project_memory_archive",
            project(),
            json!({"ids": archive.to_string()}),
        ),
        (
            "project_memory_restore",
            project(),
            json!({"ids": restore.to_string()}),
        ),
        (
            "project_memory_delete",
            project(),
            json!({"ids": delete.to_string()}),
        ),
        (
            "project_memory_undo",
            project(),
            json!({"id": undo, "revision": 2}),
        ),
        (
            "global_memory_edit",
            computer(),
            json!({"id": global, "category": "base:communication"}),
        ),
        (
            "workspace_memory_archive",
            json!({"kind": "workspace", "workspace_id": "ws-1"}),
            json!({"ids": workspace.to_string()}),
        ),
        (
            "agent_memory_delete",
            json!({"kind": "agent", "agent_id": "ag-1"}),
            json!({"ids": agent.to_string()}),
        ),
        (
            "observation_promote",
            computer(),
            json!({"id": 1, "category": "base:preferences"}),
        ),
        ("observation_dismiss", computer(), json!({"ids": "2"})),
        ("dreamer_undo_run", project(), json!({"run_id": run})),
        (
            "docs_proposal_dismiss",
            project(),
            json!({"proposal_id": proposal}),
        ),
        (
            "note_edit",
            project(),
            json!({"id": note_edit, "content": "Check the fold twice."}),
        ),
        (
            "note_dismiss",
            project(),
            json!({"ids": note_dismiss.to_string()}),
        ),
        (
            "note_delete",
            project(),
            json!({"ids": note_delete.to_string()}),
        ),
    ];
    for (id, subject, args) in cases {
        let name = id.replace('_', "-");
        let (preview, answer) = owner
            .apply(id, subject, args, &format!("sample-{name}"))
            .await;
        samples.insert(format!("{name}-preview.json"), preview);
        samples.insert(format!("{name}-run.json"), answer);
    }
    dreamer_sees_the_project(&owner);
    conn.execute(
        "INSERT INTO dream_locks(level, owner_id, holder, task, acquired_at, expires_at)
         VALUES ('project', ?1, 'ck-mc:other', 'swe:curate', 1, 4102444800000)",
        [PROJECT],
    )
    .unwrap();
    let task = json!({"task": "classify-memories"});
    samples.insert(
        "dreamer-run-now-preview-locked.json".into(),
        owner
            .preview("dreamer_run_now", project(), task.clone())
            .await
            .unwrap(),
    );
    conn.execute("DELETE FROM dream_locks", []).unwrap();
    let unlocked = watch_dreamer_unlock(&owner);
    let (preview, answer) = owner
        .apply("dreamer_run_now", project(), task, "sample-dreamer-run-now")
        .await;
    let started = answer["facts"][0]["value"].as_f64().unwrap() as i64;
    run_ended(&owner, started, unlocked).await;
    samples.insert("dreamer-run-now-preview.json".into(), preview);
    samples.insert("dreamer-run-now-run.json".into(), answer);
    let to_value = |error: wire::ErrorBody| serde_json::to_value(error).unwrap();
    samples.insert(
        "unknown-subject.json".into(),
        to_value(
            owner
                .preview(
                    "project_memory_archive",
                    json!({"kind": "project", "project_id": "pj-never-seen"}),
                    json!({"ids": archive.to_string()}),
                )
                .await
                .unwrap_err(),
        ),
    );
    samples.insert(
        "not-in-subject.json".into(),
        to_value(
            owner
                .preview(
                    "workspace_memory_archive",
                    json!({"kind": "workspace", "workspace_id": "ws-1"}),
                    json!({"ids": format!("{workspace},{edit}")}),
                )
                .await
                .unwrap_err(),
        ),
    );
    let stale_args = json!({"ids": archive.to_string()});
    let old = owner
        .preview("project_memory_restore", project(), stale_args.clone())
        .await
        .unwrap();
    owner
        .apply(
            "project_memory_restore",
            project(),
            stale_args.clone(),
            "sample-restore-again",
        )
        .await;
    samples.insert(
        "preview-stale.json".into(),
        owner
            .run(
                "project_memory_restore",
                project(),
                stale_args,
                old["version"].as_str().unwrap(),
                "sample-stale",
            )
            .await
            .unwrap(),
    );
    samples
        .into_iter()
        .map(|(name, body)| {
            let bytes = format!("{}\n", serde_json::to_string_pretty(&body).unwrap());
            (name, bytes)
        })
        .collect()
}

/// Compare `samples` with the files in `dir` and its `SHA256SUMS`, which
/// covers every sample. With `MC_UPDATE_USER_COMMAND_SAMPLES` set, first
/// write the samples whose bytes differ and the sums.
fn check_sample_dir(dir: &std::path::Path, samples: &BTreeMap<String, String>) {
    let update = std::env::var_os("MC_UPDATE_USER_COMMAND_SAMPLES").is_some();
    check_sample_bytes(dir, samples, update);
}

fn check_sample_bytes(dir: &std::path::Path, samples: &BTreeMap<String, String>, update: bool) {
    use sha2::{Digest, Sha256};
    if update {
        std::fs::create_dir_all(dir).unwrap();
    }
    let mut sums = String::new();
    for (name, bytes) in samples {
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(bytes.as_bytes())));
        if update && std::fs::read_to_string(dir.join(name)).ok().as_ref() != Some(bytes) {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(dir.join(name)).unwrap_or_default(),
            *bytes,
            "{name}"
        );
    }
    if update {
        std::fs::write(dir.join("SHA256SUMS"), &sums).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("SHA256SUMS")).unwrap_or_default(),
        sums
    );
    let files: std::collections::BTreeSet<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".json"))
        .collect();
    assert_eq!(files, samples.keys().cloned().collect());
}

/// Store a pending docs-upkeep proposal of `project` read in `checkout`, as
/// the docs task does: one change to `ARCHITECTURE.md`, based on `# A\n`.
fn docs_proposal(conn: &mut Connection, project: &str, checkout: &str) -> i64 {
    use crate::docs_proposals::{insert, DocumentResult, NewProposal, SectionChange};
    let tx = conn.transaction().unwrap();
    let stored = insert(
        &tx,
        &NewProposal {
            project: project.into(),
            run_id: None,
            checkout: checkout.into(),
            base_commit: "0123456789abcdef0123456789abcdef01234567".into(),
            created_at: 1_700_000_000_000,
            documents: vec![
                DocumentResult {
                    name: "ARCHITECTURE.md",
                    base: Some("# A\n".into()),
                    result: Some("# A\nB.\n".into()),
                    diff:
                        "--- a/ARCHITECTURE.md\n+++ b/ARCHITECTURE.md\n@@ -1 +1,2 @@\n # A\n+B.\n"
                            .into(),
                },
                DocumentResult {
                    name: "STRUCTURE.md",
                    base: None,
                    result: None,
                    diff: String::new(),
                },
            ],
            changes: vec![SectionChange {
                file: "ARCHITECTURE.md".into(),
                action: "replace".into(),
                heading: "# A".into(),
                text: "# A\nB.".into(),
                reason: "The code says B.".into(),
            }],
            dropped: Vec::new(),
        },
    )
    .unwrap();
    tx.commit().unwrap();
    stored.id
}

fn docs_status(conn: &Connection, id: i64) -> String {
    conn.query_row(
        "SELECT status FROM docs_proposals WHERE id = ?1",
        [id],
        |row| row.get(0),
    )
    .unwrap()
}

#[tokio::test]
async fn docs_proposal_dismiss_sets_the_pending_proposal_aside() {
    let owner = Owner::new();
    let mut conn = owner.conn();
    let checkout = tempfile::tempdir().unwrap();
    std::fs::write(checkout.path().join("ARCHITECTURE.md"), "# A\n").unwrap();
    let id = docs_proposal(&mut conn, PROJECT, checkout.path().to_str().unwrap());
    let copy = crate::docs_proposals::file::write(checkout.path(), id, "# Docs update proposal\n")
        .unwrap();
    let args = json!({"proposal_id": id});
    let (preview, answer) = owner
        .apply(
            "docs_proposal_dismiss",
            project(),
            args.clone(),
            "dismiss-docs",
        )
        .await;
    // The preview names the proposal.
    let effect = preview["effect"].as_str().unwrap();
    assert!(
        effect
            == format!(
                "Sets docs proposal {id} aside (1 change to ARCHITECTURE.md); the documents stay as they are."
            ),
        "{effect}"
    );
    assert_eq!(answer["outcome"], "applied", "{answer}");
    assert_eq!(docs_status(&conn, id), "dismissed");
    assert!(!copy.exists(), "the markdown copy goes with it");
    // Nothing is left to dismiss.
    let again = owner
        .preview("docs_proposal_dismiss", project(), args)
        .await
        .unwrap();
    assert_eq!(again["available"], false);
    assert_eq!(again["reason"], "nothing_to_change");
}

#[tokio::test]
async fn docs_proposal_dismiss_offers_only_a_pending_proposal_of_its_project() {
    let owner = Owner::new();
    let mut conn = owner.conn();
    // Applied by hand since: reading it finds it applied, nothing to dismiss.
    let checkout = tempfile::tempdir().unwrap();
    std::fs::write(checkout.path().join("ARCHITECTURE.md"), "# A\nB.\n").unwrap();
    let applied = docs_proposal(&mut conn, PROJECT, checkout.path().to_str().unwrap());
    let preview = owner
        .preview(
            "docs_proposal_dismiss",
            project(),
            json!({"proposal_id": applied}),
        )
        .await
        .unwrap();
    assert_eq!(preview["available"], false);
    assert_eq!(docs_status(&conn, applied), "applied");
    // Another project's proposal is not this project's to dismiss.
    let other = docs_proposal(&mut conn, OTHER, "/nonexistent/other");
    let refused = owner
        .preview(
            "docs_proposal_dismiss",
            project(),
            json!({"proposal_id": other}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, wire::INVALID_PARAMS);
    assert_eq!(refused.detail.unwrap()["field"], "args.proposal_id");
    // A project the app reads don't know is no subject.
    let refused = owner
        .preview(
            "docs_proposal_dismiss",
            json!({"kind": "project", "project_id": OTHER}),
            json!({"proposal_id": other}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, wire::UNKNOWN_SUBJECT);
    assert_eq!(docs_status(&conn, other), "pending");
}

#[tokio::test]
async fn an_owner_edit_and_delete_each_wake_the_project_with_a_higher_revision() {
    let owner = Owner::new();
    let conn = owner.conn();
    let id = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Secret marker zebra.",
    );
    let test_bus = crate::bus::tests::TestBus::new();
    let db = Arc::clone(owner.module.context_store().unwrap());
    let wakes = Arc::new(crate::memory_changed::MemoryWakes::default());
    let mut publisher = crate::memory_changed::publisher_for(&db, test_bus.bus(), &wakes);
    let project_owner = crate::memory_changed::Owner::of("project", PROJECT).unwrap();

    let (_, answer) = owner
        .apply(
            "project_memory_edit",
            project(),
            json!({"id": id, "content": "Secret marker zebra, revised.", "category": "keep"}),
            "edit-1",
        )
        .await;
    assert_eq!(answer["outcome"], "applied");
    let edited = publisher.round(&db, wakes.take()).await;
    assert_eq!(edited.len(), 1, "{edited:?}");
    assert_eq!(edited[0].owner, project_owner);

    let (_, answer) = owner
        .apply(
            "project_memory_delete",
            project(),
            json!({"ids": id.to_string()}),
            "delete-1",
        )
        .await;
    assert_eq!(answer["facts"][0]["value"], 1.0);
    let deleted = publisher.round(&db, wakes.take()).await;
    assert_eq!(deleted.len(), 1, "{deleted:?}");
    assert_eq!(deleted[0].owner, project_owner);
    assert!(deleted[0].revision > edited[0].revision);
    assert_eq!(
        test_bus
            .notices()
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>(),
        [
            format!("project:{PROJECT}:{}", edited[0].revision),
            format!("project:{PROJECT}:{}", deleted[0].revision),
        ]
    );
    assert!(!crate::memory_changed::tests::carried(&test_bus).contains("zebra"));
}

/// Every row of `memories`, column by column, to compare the store before
/// and after a command.
fn memory_rows(conn: &Connection) -> BTreeMap<i64, Vec<rusqlite::types::Value>> {
    let mut statement = conn.prepare("SELECT * FROM memories ORDER BY id").unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>("id")?,
                (0..columns)
                    .map(|index| row.get(index))
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// A project memory whose row holds a value undo history can't record (a
/// scope no writer uses), so an archive leaves it as it is.
fn unrecordable(conn: &Connection, content: &str) -> i64 {
    let id = memory(conn, "project", PROJECT, ARCHITECTURE, content);
    conn.execute("UPDATE memories SET scope = 'galaxy' WHERE id = ?1", [id])
        .unwrap();
    id
}

/// An archive run answer, decoded and checked by the user-commands
/// contract's own reply type, so a shape the contract refuses fails here.
fn contract_reply(answer: &Value) -> wire::RunReply {
    let reply: wire::RunReply = serde_json::from_value(answer.clone()).unwrap();
    reply.check().unwrap();
    reply
}

#[tokio::test]
async fn archive_handler_counts_one_and_two_memories() {
    for (count, noun) in [(1, "memory"), (2, "memories")] {
        let owner = Owner::new();
        let conn = owner.conn();
        let ids = (0..count)
            .map(|index| {
                memory(
                    &conn,
                    "project",
                    PROJECT,
                    ARCHITECTURE,
                    &format!("Rule {index}."),
                )
            })
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let (preview, answer) = owner
            .apply(
                "project_memory_archive",
                project(),
                json!({"ids": ids}),
                "noun-count",
            )
            .await;
        assert_eq!(preview["facts"][0]["value"], json!(count as f64));
        assert_eq!(preview["facts"][0]["noun"], noun);
        assert_eq!(answer["facts"][0]["value"], json!(count as f64));
        assert_eq!(answer["facts"][0]["noun"], noun);
    }
}

#[tokio::test]
async fn an_archive_answer_names_each_memory_it_left_as_it_is_in_the_order_sent() {
    let owner = Owner::new();
    let conn = owner.conn();
    let live = memory(&conn, "project", PROJECT, ARCHITECTURE, "First rule.");
    let archived = memory(&conn, "project", PROJECT, ARCHITECTURE, "Second rule.");
    conn.execute(
        "UPDATE memories SET status = 'archived' WHERE id = ?1",
        [archived],
    )
    .unwrap();
    let odd = unrecordable(&conn, "Third rule.");
    let other_live = memory(&conn, "project", PROJECT, ARCHITECTURE, "Fourth rule.");
    let before = memory_rows(&conn);
    let ids = json!({"ids": format!("{odd},{live},{archived},{other_live}")});
    let (preview, answer) = owner
        .apply("project_memory_archive", project(), ids, "archive-mixed")
        .await;
    // The preview counts what the answer names, from the same list.
    assert_eq!(
        preview["facts"],
        json!([
            {"label": "Memories", "value": 2.0, "unit": "count", "noun": "memories"},
            {"label": "Already archived", "value": 1.0, "unit": "count", "noun": "memory"},
            {"label": "History can't record", "value": 1.0, "unit": "count", "noun": "memory"},
        ])
    );
    contract_reply(&answer);
    assert_eq!(
        answer,
        json!({"outcome": "applied", "facts": [
            {"label": "Memories archived", "value": 2.0, "unit": "count", "noun": "memories"},
            {"label": format!("Memory {odd}: history can't record"), "state": "unavailable"},
            {"label": format!("Memory {archived}: already archived"), "state": "off"},
        ]})
    );
    // Exactly the two live, recordable memories changed; the two left as
    // they are kept every column.
    let after = memory_rows(&conn);
    let changed: Vec<i64> = before
        .keys()
        .filter(|id| before[id] != after[id])
        .copied()
        .collect();
    assert_eq!(changed, [live, other_live]);
    assert_eq!(row(&conn, live).unwrap().3, "archived");
    assert_eq!(row(&conn, other_live).unwrap().3, "archived");
    for id in [odd, archived] {
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM memory_history WHERE memory_id = ?1",
                id
            ),
            0
        );
    }
}

#[tokio::test]
async fn an_archive_answer_names_at_most_what_the_contract_allows() {
    let owner = Owner::new();
    let conn = owner.conn();
    let live = memory(&conn, "project", PROJECT, ARCHITECTURE, "The live rule.");
    let archived: Vec<i64> = (0..20)
        .map(|index| {
            let id = memory(
                &conn,
                "project",
                PROJECT,
                ARCHITECTURE,
                &format!("Archived rule {index}."),
            );
            conn.execute(
                "UPDATE memories SET status = 'archived' WHERE id = ?1",
                [id],
            )
            .unwrap();
            id
        })
        .collect();
    let ids: Vec<String> = std::iter::once(live)
        .chain(archived.iter().copied())
        .map(|id| id.to_string())
        .collect();
    let (_, answer) = owner
        .apply(
            "project_memory_archive",
            project(),
            json!({"ids": ids.join(",")}),
            "archive-capped",
        )
        .await;
    let reply = contract_reply(&answer);
    let facts = reply.facts.unwrap();
    // The count, fourteen named memories in the order sent, and one count
    // of the rest: sixteen, the contract's most.
    assert_eq!(facts.len(), 16);
    assert_eq!(answer["facts"][0]["label"], "Memories archived");
    for (index, id) in archived.iter().take(14).enumerate() {
        assert_eq!(
            answer["facts"][index + 1]["label"],
            format!("Memory {id}: already archived")
        );
    }
    assert_eq!(
        answer["facts"][15],
        json!({"label": "More unchanged", "value": 6.0, "unit": "count", "noun": "memories"})
    );
}

#[tokio::test]
async fn a_restore_answer_still_counts_only_what_it_restored() {
    let owner = Owner::new();
    let conn = owner.conn();
    let live = memory(&conn, "project", PROJECT, ARCHITECTURE, "Live rule.");
    let archived = memory(&conn, "project", PROJECT, ARCHITECTURE, "Archived rule.");
    conn.execute(
        "UPDATE memories SET status = 'archived' WHERE id = ?1",
        [archived],
    )
    .unwrap();
    let (preview, answer) = owner
        .apply(
            "project_memory_restore",
            project(),
            json!({"ids": format!("{live},{archived}")}),
            "restore-mixed",
        )
        .await;
    assert_eq!(preview["facts"][1]["label"], "Not archived");
    assert_eq!(
        answer,
        json!({"outcome": "applied", "facts": [
            {"label": "Memories restored", "value": 1.0, "unit": "count", "noun": "memory"},
        ]})
    );
}

/// Two archive answers that name the memories they left as they are, as the
/// bytes a sample file holds: a mixed batch, and one with more than the
/// answer has room to name.
async fn archive_left_alone_samples() -> BTreeMap<String, String> {
    let owner = Owner::new();
    let conn = owner.conn();
    let live = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Views are immutable.",
    );
    let archived = memory(&conn, "project", PROJECT, ARCHITECTURE, "Folds re-tier.");
    conn.execute(
        "UPDATE memories SET status = 'archived' WHERE id = ?1",
        [archived],
    )
    .unwrap();
    let odd = unrecordable(&conn, "The cut moves on a rebuild.");
    let (_, mixed) = owner
        .apply(
            "project_memory_archive",
            project(),
            json!({"ids": format!("{live},{archived},{odd}")}),
            "sample-archive-mixed",
        )
        .await;
    let first = memory(
        &conn,
        "project",
        PROJECT,
        ARCHITECTURE,
        "Summaries publish.",
    );
    let mut ids = vec![first.to_string()];
    for index in 0..18 {
        let id = memory(
            &conn,
            "project",
            PROJECT,
            ARCHITECTURE,
            &format!("Archived rule {index}."),
        );
        conn.execute(
            "UPDATE memories SET status = 'archived' WHERE id = ?1",
            [id],
        )
        .unwrap();
        ids.push(id.to_string());
    }
    let (_, capped) = owner
        .apply(
            "project_memory_archive",
            project(),
            json!({"ids": ids.join(",")}),
            "sample-archive-capped",
        )
        .await;
    let mut samples = BTreeMap::new();
    for (name, body) in [
        ("project-memory-archive-mixed-run.json", mixed),
        ("project-memory-archive-capped-run.json", capped),
    ] {
        contract_reply(&body);
        let bytes = format!("{}\n", serde_json::to_string_pretty(&body).unwrap());
        samples.insert(name.to_owned(), bytes);
    }
    samples
}

/// The samples a tagged set holds, read back from its folder: every file
/// its `SHA256SUMS` names, as recorded.
fn recorded_samples(dir: &std::path::Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(dir.join("SHA256SUMS"))
        .unwrap()
        .lines()
        .map(|line| {
            let (_, name) = line.split_once("  ").unwrap();
            (
                name.to_owned(),
                std::fs::read_to_string(dir.join(name)).unwrap(),
            )
        })
        .collect()
}

/// The v5 samples retain every v4 body and add two archive answers.
#[test]
fn owner_commands_check_frozen_v5_samples() {
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let dir = testdata.join("mc-user-commands-samples-v5");
    let samples = recorded_samples(&dir);
    let mut expected = recorded_samples(&testdata.join("mc-user-commands-samples-v4"));
    for name in [
        "project-memory-archive-mixed-run.json",
        "project-memory-archive-capped-run.json",
    ] {
        expected.insert(name.into(), samples[name].clone());
    }
    assert_eq!(samples, expected);
    check_sample_bytes(&dir, &samples, false);
}

/// The v6 samples are frozen for released app versions. Check their file
/// list and hashes; the live replies are pinned in v12.
#[test]
fn owner_commands_check_frozen_v6_samples() {
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let dir = testdata.join("mc-user-commands-samples-v6");
    let samples = recorded_samples(&dir);
    let v5 = recorded_samples(&testdata.join("mc-user-commands-samples-v5"));
    assert_eq!(
        samples.keys().collect::<Vec<_>>(),
        v5.keys().collect::<Vec<_>>(),
        "v6 keeps every v5 case"
    );
    check_sample_bytes(&dir, &samples, false);
}

#[test]
fn owner_commands_check_frozen_v7_samples() {
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let dir = testdata.join("mc-user-commands-samples-v7");
    let samples = recorded_samples(&dir);
    for (name, bytes) in recorded_samples(&testdata.join("mc-user-commands-samples-v6")) {
        if name != "describe.json" {
            assert_eq!(samples[&name], bytes, "{name}");
        }
    }
    check_sample_bytes(&dir, &samples, false);
}

#[test]
fn owner_commands_check_frozen_session_samples() {
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    for (folder, names) in [
        (
            "mc-user-commands-samples-v1",
            &[
                "describe.json",
                "flush-preview-available.json",
                "flush-preview-not-managed.json",
                "flush-preview-nothing-to-land.json",
                "flush-preview-queued-in-recent-tail.json",
                "flush-preview-summary-running.json",
                "flush-preview-thinking-hold.json",
                "flush-run.json",
                "status-preview-not-managed.json",
                "status-preview.json",
                "wrapup-preview-available.json",
                "wrapup-preview-unavailable.json",
                "wrapup-run.json",
            ][..],
        ),
        (
            "mc-user-commands-flush-memory-v1",
            &[
                "flush-preview-first-head-and-drops.json",
                "flush-preview-first-head.json",
                "flush-preview-memory-changes-and-drops.json",
                "flush-preview-memory-changes.json",
                "wrapup-run-no-safe-boundary.json",
            ][..],
        ),
    ] {
        let dir = testdata.join(folder);
        let samples = recorded_samples(&dir);
        assert_eq!(
            samples.keys().map(String::as_str).collect::<Vec<_>>(),
            names
        );
        check_sample_bytes(&dir, &samples, false);
    }
}

#[tokio::test(start_paused = true)]
async fn owner_commands_record_v14_samples() {
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    // Generate each reply from its current handler, then check below that no
    // case of the released set before is missing.
    let previous = recorded_samples(&testdata.join("mc-user-commands-samples-v13"));
    let mut samples = BTreeMap::new();
    let mut handler_samples = real_handler_samples().await;
    handler_samples.extend(archive_left_alone_samples().await);
    let v6 = recorded_samples(&testdata.join("mc-user-commands-samples-v6"));
    assert_eq!(
        handler_samples.keys().collect::<Vec<_>>(),
        v6.keys().collect::<Vec<_>>()
    );
    samples.extend(handler_samples);
    samples.extend(delete_tests::approval_samples().await);
    samples.extend(super::session_handler_samples().await);
    samples.extend(super::memory_changes::flush_memory_samples().await);
    samples.extend(not_ready_sample().await);
    let owner = Owner::new();
    let described = owner.call("commands.describe", json!({})).await.unwrap();
    // The full declaration now lives with the leftovers samples. Keep
    // regenerating the earlier list without adding the later command to it.
    let mut original_list: wire::DescribeReply = serde_json::from_value(described).unwrap();
    original_list.commands.retain(|command| {
        !matches!(
            command.id.as_str(),
            crate::user_commands::leftovers::ID | crate::user_commands::dreamer::RUN_ALL
        )
    });
    let described =
        serde_json::to_value(wire::DescribeReply::new(original_list.commands).unwrap()).unwrap();
    let refusal = super::status_refusal().await;
    for (name, body) in [
        ("describe.json", described),
        ("status-unknown-command.json", refusal),
    ] {
        samples.insert(
            name.into(),
            format!("{}\n", serde_json::to_string_pretty(&body).unwrap()),
        );
    }
    for (name, preview) in super::wrapup::preview_state_samples().await {
        let body = serde_json::to_value(preview).unwrap();
        let bytes = format!("{}\n", serde_json::to_string_pretty(&body).unwrap());
        assert!(samples.insert(name.into(), bytes).is_none(), "{name}");
    }
    for (name, body) in crate::dreamer_joined_tests::keeper_proposals_tests::answer_samples() {
        let bytes = format!("{}\n", serde_json::to_string_pretty(&body).unwrap());
        assert!(samples.insert(name.into(), bytes).is_none(), "{name}");
    }
    let (name, bytes) = personal_wrapup_sample().await;
    assert!(samples.insert(name, bytes).is_none());
    assert_eq!(
        samples.keys().collect::<Vec<_>>(),
        previous.keys().collect::<Vec<_>>()
    );
    // The set differs from the one before only where a nightly task is named.
    let changed: Vec<_> = samples
        .iter()
        .filter(|(name, bytes)| previous[*name] != **bytes)
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(changed, ["describe.json", "dreamer-run-now-preview.json"]);
    let dir = std::env::var_os("MC_USER_COMMAND_SAMPLES_V14_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| testdata.join("mc-user-commands-samples-v14"));
    check_sample_dir(&dir, &samples);
}

/// What a personal chat's wrap-up preview says about its summaries.
async fn personal_wrapup_sample() -> (String, String) {
    let (mut session, client, settings) = super::wrapup::ready();
    session.chat_scope = Some(crate::route::ChatScope::from_stamp(
        &crate::personal::tests::stamp(subc_protocol::scope::ScopeKind::Head, Some(true)),
    ));
    let preview = super::wrapup::preview_keep(&mut session, &client, &settings, None).await;
    assert!(preview.available);
    let body = serde_json::to_value(preview).unwrap();
    (
        "wrapup-preview-personal.json".into(),
        format!("{}\n", serde_json::to_string_pretty(&body).unwrap()),
    )
}

async fn not_ready_sample() -> BTreeMap<String, String> {
    let mut samples = BTreeMap::new();
    // A chat in memory whose transcript read has not succeeded yet, run
    // against the preview it showed then.
    let (mut session, client, settings) = super::wrapup::ready();
    session.index_ready = false;
    let preview = super::wrapup::preview_keep(&mut session, &client, &settings, None).await;
    assert_eq!(preview.reason.as_deref(), Some("not_managed"));
    let run = cortexkit_role_user_commands::ModuleRunRequest::new(
        super::wrapup::request(&session, None),
        preview.version,
        "not-ready",
    );
    let reply = session.command_run(&client, &settings, &run).await.unwrap();
    let body = serde_json::to_value(reply).unwrap();
    assert_eq!(body["outcome"], "not_ready");
    samples.insert(
        "wrapup-run-not-ready.json".into(),
        format!("{}\n", serde_json::to_string_pretty(&body).unwrap()),
    );
    samples
}

#[test]
fn owner_commands_check_frozen_v8_to_v13_samples() {
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    for version in [8, 9, 10] {
        let dir = testdata.join(format!("mc-user-commands-samples-v{version}"));
        let samples = recorded_samples(&dir);
        let previous =
            recorded_samples(&testdata.join(format!("mc-user-commands-samples-v{}", version - 1)));
        assert!(previous.keys().all(|name| samples.contains_key(name)));
        let added = match version {
            8 => 1,
            9 => 8,
            _ => 2,
        };
        assert_eq!(samples.len(), previous.len() + added);
        check_sample_bytes(&dir, &samples, false);
    }
    let dir = testdata.join("mc-user-commands-samples-v11");
    let samples = recorded_samples(&dir);
    assert_eq!(samples.len(), 70);
    check_sample_bytes(&dir, &samples, false);
    // v12 adds two flush previews, and v13 only a personal chat's wrap-up.
    let v12 = testdata.join("mc-user-commands-samples-v12");
    let v12_samples = recorded_samples(&v12);
    assert!(samples.keys().all(|name| v12_samples.contains_key(name)));
    assert_eq!(v12_samples.len(), 72);
    check_sample_bytes(&v12, &v12_samples, false);
    let v13 = testdata.join("mc-user-commands-samples-v13");
    let v13_samples = recorded_samples(&v13);
    for (name, bytes) in &v12_samples {
        assert_eq!(&v13_samples[name], bytes, "{name}");
    }
    assert_eq!(v13_samples.len(), 73);
    check_sample_bytes(&v13, &v13_samples, false);
}
