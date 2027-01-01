use std::sync::atomic::{AtomicUsize, Ordering};

use cortexkit_role_compaction::{view::View, wire::Refusal as WireRefusal};
use serde_json::json;

use super::super::{
    list::{ImportList, ListNewest},
    project,
    run::{FirstView, RunEngine, RunList},
    wire::{Cause, ProjectDone, ProjectParams, RunParams, StoreUnavailableCause},
};
use super::*;
use crate::{
    agent_data::Journal,
    legacy_projects::key,
    move_renumber::HostMessage,
    store::{Durable, Store},
};

const LEGACY: &str = include_str!("../../testdata/context-schema-95.sql");
const MINUTE: Duration = Duration::from_secs(60);

type Hook = Box<dyn Fn() + Send + Sync>;

/// Counts the preparations, and can hold one until a test lets it go on.
#[derive(Default)]
pub(super) struct Probe {
    preparations: AtomicUsize,
    hook: Mutex<Option<Hook>>,
}

impl Probe {
    pub(super) fn preparing(&self) {
        self.preparations.fetch_add(1, Ordering::SeqCst);
        if let Some(hook) = &*lock(&self.hook) {
            hook();
        }
    }
}

impl Copies {
    fn preparations(&self) -> usize {
        self.0.probe.preparations.load(Ordering::SeqCst)
    }

    /// A timer that is due gives up the kept copy before it waits for
    /// anything, so a few turns of the runtime show whether one was.
    async fn let_the_timer_run(&self) {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    fn at_each_preparation(&self, hook: impl Fn() + Send + Sync + 'static) {
        *lock(&self.0.probe.hook) = Some(Box::new(hook));
    }

    /// Hold every preparation until another operation waits for it. The wait
    /// ends after a while, so a rule that broke fails the count below it
    /// instead of hanging the test.
    fn hold_until_shared(&self) {
        let shared = Arc::downgrade(&self.0);
        self.at_each_preparation(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                // The state and the leading operation hold the attempt too.
                let waiting = shared.upgrade().is_some_and(|shared| {
                    shared
                        .lock()
                        .preparing
                        .as_ref()
                        .is_some_and(|attempt| Arc::strong_count(attempt) > 2)
                });
                if waiting {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
    }
}

/// An old store with a memory for each of two project folders and two
/// summarized chats.
struct Old {
    dir: tempfile::TempDir,
    folders: [PathBuf; 2],
}

impl Old {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let folders = ["project-a", "project-b"].map(|name| dir.path().join(name));
        let old = Self { dir, folders };
        old.writer()
            .execute_batch(&LEGACY.replace(":applied_at", "0"))
            .unwrap();
        for (index, folder) in old.folders.iter().enumerate() {
            std::fs::create_dir(folder).unwrap();
            old.remember(index, &format!("memory of project {index}"));
            let db = old.writer();
            for (sequence, mid) in [(1, "m1"), (2, "m2")] {
                db.execute(
                    "INSERT INTO compartments(session_id, harness, sequence, start_message, end_message,
                        start_message_id, end_message_id, title, content, created_at)
                     VALUES (?1, 'opencode2', ?2, ?2, ?2, ?3, ?3, 'title', ?4, 1)",
                    rusqlite::params![
                        format!("chat-{index}"),
                        sequence,
                        mid,
                        format!("summary {sequence} of chat {index}")
                    ],
                )
                .unwrap();
            }
        }
        old
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("context.db")
    }

    fn writer(&self) -> Connection {
        crate::retire::metadata::test_guard::open(self.path()).unwrap()
    }

    fn remember(&self, project: usize, text: &str) {
        remember(&self.writer(), &self.folders[project], text);
    }

    fn module(&self, name: &str) -> Machine {
        let dir = self.dir.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        let module = Arc::new(ContextDb::create_for_tests(&dir.join("mc.db")).unwrap());
        drop(Store::open(&dir.join("sessions.db")).unwrap());
        Machine {
            old: self.path(),
            folders: self.folders.clone(),
            dir,
            module,
        }
    }
}

fn remember(db: &Connection, folder: &Path, text: &str) {
    db.execute(
        "INSERT INTO memories(project_path, category, content, normalized_hash,
            first_seen_at, created_at, updated_at, last_seen_at)
         VALUES (?1, 'CONSTRAINTS', ?2, ?2, 1, 1, 1, 1)",
        [key::directory_key(folder).as_str(), text],
    )
    .unwrap();
}

/// A module store that imports from the old one.
struct Machine {
    old: PathBuf,
    folders: [PathBuf; 2],
    dir: PathBuf,
    module: Arc<ContextDb>,
}

impl Machine {
    fn take(&self, copies: &Copies, import: &str) -> PreparedCopy {
        copies
            .take(import, &self.old, &self.module)
            .unwrap()
            .unwrap()
    }

    async fn project(
        &self,
        copies: &Copies,
        import: &str,
        index: usize,
    ) -> Result<ProjectDone, WireRefusal> {
        project::project(
            ProjectParams {
                project_id: format!("pj-{index}"),
                import_id: import.into(),
                folders: vec![self.folders[index].display().to_string()],
                old_projects: Vec::new(),
            },
            &self.old,
            self.module.clone(),
            copies,
        )
        .await
    }

    /// Import a chat from a list of its first `messages` messages.
    async fn chat(
        &self,
        copies: &Copies,
        import: &str,
        index: usize,
        messages: u64,
        view: fn() -> Result<FirstView, WireRefusal>,
    ) -> Result<serde_json::Value, WireRefusal> {
        let engine = Arc::new(RunEngine {
            old_store_path: self.old.clone(),
            module: self.module.clone(),
            session_store: self.dir.join("sessions.db"),
            journal: Arc::new(Journal::in_memory()),
            copies: copies.clone(),
        });
        let request: RunParams = serde_json::from_value(json!({
            "import_id": import, "project_id": format!("pj-{index}"), "agent_id": "agent",
            "source": {"harness": "opencode2", "session": format!("chat-{index}")},
            "destination": {"harness": "pi", "session": format!("target-{index}"),
                            "runner": "thalamus", "session_ref": "opaque"},
            "list": {"served_by": "destination", "id": "list", "messages": messages,
                     "bytes": 0, "sha256": "0".repeat(64)},
            "floor": 1000,
        }))
        .unwrap();
        let rows: Vec<HostMessage> = (1..=messages)
            .map(|n| serde_json::from_value(json!({"mid": format!("m{n}"), "entry": n})).unwrap())
            .collect();
        let list = RunList {
            list: ImportList {
                newest: Some(ListNewest {
                    ordinal: messages,
                    mid: format!("m{messages}"),
                    digest: None,
                }),
                messages: rows,
                tag_floor: None,
            },
            opencode_db: None,
        };
        engine
            .run(
                request,
                "digest".into(),
                || async { Ok(list) },
                move |_| view(),
            )
            .await
            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
    }

    fn texts(&self, sql: &str) -> Vec<String> {
        self.module.with_connection(|db| {
            db.prepare(sql)
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        })
    }

    fn memories(&self) -> Vec<String> {
        self.texts("SELECT content FROM memories ORDER BY content")
    }

    fn summaries(&self) -> Vec<String> {
        self.texts("SELECT content FROM compartments ORDER BY content")
    }

    fn copies_on_disk(&self) -> usize {
        std::fs::read_dir(&self.dir)
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_str().unwrap().starts_with("mc-import-snapshot-")
            })
            .count()
    }

    /// The timer removes the file on a blocking thread, so give it real time.
    async fn wait_for_copies_on_disk(&self, wanted: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while self.copies_on_disk() != wanted {
            assert!(
                std::time::Instant::now() < deadline,
                "{} copies on disk, expected {wanted}",
                self.copies_on_disk()
            );
            tokio::task::yield_now().await;
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn first_view() -> Result<FirstView, WireRefusal> {
    Ok(FirstView {
        view: View::seal(1, vec![]),
        durable: Durable {
            version: 1,
            ..Durable::default()
        },
        queued_drops_applied: 0,
    })
}

#[tokio::test(start_paused = true)]
async fn one_import_prepares_one_copy_with_the_results_of_a_copy_each() {
    let old = Old::new();
    let (together, apart) = (old.module("together"), old.module("apart"));
    let shared = Copies::default();
    let mut replies = Vec::new();
    for index in [0, 1] {
        let one = together.project(&shared, "import", index).await.unwrap();
        let other = apart
            .project(&Copies::default(), "import", index)
            .await
            .unwrap();
        assert_eq!(one.memories, 1);
        assert_eq!(json!(one), json!(other));
        replies.push(index);
    }
    for index in replies {
        let one = together.chat(&shared, "import", index, 2, first_view).await;
        let other = apart
            .chat(&Copies::default(), "import", index, 2, first_view)
            .await;
        let one = one.unwrap();
        assert_eq!(one["result"]["done"]["summaries"], 2);
        assert_eq!(one, other.unwrap());
    }
    assert_eq!(shared.preparations(), 1);

    assert_eq!(together.memories().len(), 2);
    assert_eq!(together.summaries().len(), 4);
    together.module.with_connection(|conn| {
        use crate::move_in::tests::{summary_word_hits, summary_word_integrity};
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM compartments WHERE words_key IS NULL",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            4
        );
        let chats = conn
            .prepare("SELECT DISTINCT harness,session_id FROM compartments")
            .unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        for (harness, session) in chats {
            assert_eq!(summary_word_hits(conn, &harness, &session, "summary"), 2);
        }
        summary_word_integrity(conn);
    });
    for sql in [
        "SELECT json_array(id, level, owner_id, category, content, status, created_at) FROM memories ORDER BY id",
        "SELECT json_array(id, session_id, harness, sequence, start_message, end_message,
             start_message_id, end_message_id, title, content, created_at) FROM compartments ORDER BY id",
        "SELECT json_array(session_id, version, rewrite_version, seeded)
           FROM compartment_history_versions ORDER BY session_id",
        "SELECT json_array(namespace, source_table, source_key, destination_key, import_id)
           FROM mc_import_origins ORDER BY 1",
        "SELECT json_array(source_session, destination_session, state, import_id)
           FROM mc_import_records ORDER BY source_session",
    ] {
        let rows = together.texts(sql);
        assert!(!rows.is_empty(), "{sql}");
        assert_eq!(rows, apart.texts(sql), "{sql}");
    }
}

/// The check for damage looks only at the tables that an import reads. An
/// import that finds nothing else in its copy proves that the list is whole.
#[tokio::test]
async fn an_import_reads_no_table_that_the_copy_was_not_checked_for() {
    let old = Old::new();
    let db = old.writer();
    let project = key::directory_key(&old.folders[0]);
    db.execute(
        "INSERT INTO memory_verifications(memory_id, file_path, verified_at)
         SELECT id, 'src/lib.rs', 1 FROM memories WHERE project_path=?1",
        [project.as_str()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO notes(content, project_path, type, created_at, updated_at)
         VALUES ('a note', ?1, 'smart', 1, 1)",
        [project.as_str()],
    )
    .unwrap();
    drop(db);
    let machine = old.module("module");
    let mut copy = snapshot::take(&machine.old, &machine.module)
        .unwrap()
        .unwrap();
    let conn = copy.connection();
    conn.pragma_update(None, "foreign_keys", false).unwrap();
    let others: Vec<(String, String)> = conn
        .prepare(
            "SELECT type, name FROM pragma_table_list
              WHERE schema='main' AND name NOT LIKE 'sqlite_%' AND type IN ('table','virtual','view')",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    for (kind, name) in others {
        // The search index reads its text from its checked content table.
        if name == "message_history_fts" || snapshot::READ_TABLES.contains(&name.as_str()) {
            continue;
        }
        let kind = if kind == "view" { "VIEW" } else { "TABLE" };
        conn.execute_batch(&format!("DROP {kind} \"{name}\""))
            .unwrap();
    }

    let copies = Copies::default();
    copies.0.lock().kept = Some(Kept {
        file: Arc::new(copy.into_file().unwrap()),
        stores: Stores {
            move_sources: false,
            old: machine.old.clone(),
            module: machine.module.path.clone(),
        },
        import_id: "import".into(),
        prepared: Instant::now(),
        source: None,
        users: 0,
        idle: None,
        runtime: None,
    });
    let done = machine.project(&copies, "import", 0).await.unwrap();
    assert_eq!((done.memories, done.notes), (1, 1));
    let chat = machine.chat(&copies, "import", 0, 2, first_view).await;
    assert_eq!(chat.unwrap()["result"]["done"]["summaries"], 2);
    assert_eq!(copies.preparations(), 0, "both read the reduced copy");
}

#[tokio::test]
async fn two_operations_at_once_wait_for_one_preparation() {
    let old = Old::new();
    let machine = old.module("module");
    let copies = Copies::default();
    copies.hold_until_shared();
    let (project, chat) = tokio::join!(
        machine.project(&copies, "import", 0),
        machine.chat(&copies, "import", 1, 2, first_view)
    );
    assert_eq!(project.unwrap().memories, 1);
    assert_eq!(chat.unwrap()["result"]["done"]["summaries"], 2);
    assert_eq!(copies.preparations(), 1);
}

#[tokio::test]
async fn a_copy_of_one_store_never_serves_another_store() {
    let (one, other) = (Old::new(), Old::new());
    other.remember(0, "only in the other store");
    let copies = Copies::default();
    let first = one.module("module").project(&copies, "import", 0).await;
    assert_eq!(first.unwrap().memories, 1);
    let second = other.module("module").project(&copies, "import", 0).await;
    assert_eq!(second.unwrap().memories, 2);
}

#[tokio::test(start_paused = true)]
async fn another_import_sees_what_the_old_store_gained() {
    // A plugin that is still running keeps its writes in the WAL; one that
    // stopped has moved them into the main file.
    for running in [true, false] {
        let old = Old::new();
        let machine = old.module("module");
        let writer = old.writer();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        // The running plugin's WAL is there before the first copy already, so
        // only its size and time tell of the later write.
        remember(&writer, &old.folders[1], "written into the WAL");
        let writer = running.then_some(writer);
        let copies = Copies::default();
        let first = machine.project(&copies, "first", 0).await.unwrap();
        assert_eq!(first.memories, 1);

        let second_connection = old.writer();
        remember(&second_connection, &old.folders[0], "learned later");
        drop(second_connection);
        let second = machine.project(&copies, "second", 0).await.unwrap();
        assert_eq!(second.memories, 1, "running: {running}");
        assert_eq!(second.already_present.memories, 1);
        assert_eq!(copies.preparations(), 2);
        assert_eq!(machine.memories(), ["learned later", "memory of project 0"]);
        assert_eq!(machine.copies_on_disk(), 1, "the outdated copy goes");

        // The chats of other imports read the store as it is then, too.
        for (chat, import) in ["third", "fourth"].into_iter().enumerate() {
            old.remember(0, &format!("learned before the {import} import"));
            let done = machine.chat(&copies, import, chat, 2, first_view).await;
            assert_eq!(done.unwrap()["result"]["done"]["summaries"], 2);
            assert_eq!(copies.preparations(), 3 + chat);
        }
        drop(writer);
    }
}

#[tokio::test(start_paused = true)]
async fn one_import_keeps_its_copy_of_a_changing_store_for_fifteen_minutes() {
    let old = Old::new();
    let machine = old.module("module");
    let copies = Copies::default();
    // In use throughout, so the copy cannot go for want of users.
    let first = machine.take(&copies, "import");
    old.remember(0, "learned later");
    tokio::time::advance(15 * MINUTE).await;
    assert_eq!(machine.take(&copies, "import").path(), first.path());
    assert_eq!(copies.preparations(), 1);

    tokio::time::advance(Duration::from_millis(1)).await;
    let second = machine.take(&copies, "import");
    assert_eq!(copies.preparations(), 2);
    let count = |copy: &PreparedCopy| -> i64 {
        copy.open()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM memories WHERE content = 'learned later'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!((count(&first), count(&second)), (0, 1));

    // The outdated copy stays for its user, and only for its user.
    assert_eq!(machine.copies_on_disk(), 2);
    drop(first);
    assert_eq!(machine.copies_on_disk(), 1);
    assert_eq!(count(&second), 1);
}

#[tokio::test]
async fn a_write_during_a_preparation_counts_as_a_change() {
    let old = Old::new();
    let machine = old.module("module");
    let copies = Copies::default();
    let (path, folder, written) = (old.path(), old.folders[0].clone(), AtomicUsize::new(0));
    copies.at_each_preparation(move || {
        let writer = crate::retire::metadata::test_guard::open(&path).unwrap();
        let text = format!(
            "learned meanwhile {}",
            written.fetch_add(1, Ordering::SeqCst)
        );
        remember(&writer, &folder, &text);
    });
    let _first = machine.take(&copies, "first");
    let _second = machine.take(&copies, "second");
    assert_eq!(copies.preparations(), 2);
}

#[tokio::test]
async fn two_copies_never_need_room_at_the_same_time() {
    let old = Old::new();
    let machine = Arc::new(old.module("module"));
    let copies = Copies::default();
    let seen = Arc::new(Mutex::new(Vec::new()));
    copies.at_each_preparation({
        let (machine, seen) = (Arc::clone(&machine), Arc::clone(&seen));
        move || lock(&seen).push(machine.copies_on_disk())
    });
    drop(machine.take(&copies, "first"));
    old.remember(0, "learned later");
    drop(machine.take(&copies, "second"));
    assert_eq!(*lock(&seen), [0, 0]);
}

#[tokio::test(start_paused = true)]
async fn an_unchanged_store_serves_another_import_from_the_same_copy() {
    for mode in ["DELETE", "WAL"] {
        for open in [true, false] {
            let old = Old::new();
            let machine = old.module("module");
            let writer = old.writer();
            writer.pragma_update(None, "journal_mode", mode).unwrap();
            remember(&writer, &old.folders[0], "before the copy");
            let writer = open.then_some(writer);
            let copies = Copies::default();
            let first = machine.take(&copies, "first");
            tokio::time::advance(60 * MINUTE).await;
            let second = machine.take(&copies, "second");
            assert_eq!(second.path(), first.path(), "{mode}, open: {open}");
            assert_eq!(copies.preparations(), 1);
            drop(writer);
        }
    }
}

#[tokio::test]
async fn a_failed_preparation_refuses_everyone_waiting_and_is_tried_again() {
    let old = Old::new();
    let machine = old.module("module");
    let good = std::fs::read(old.path()).unwrap();
    std::fs::write(old.path(), "not SQLite").unwrap();
    let copies = Copies::default();

    // Alone, the refusal is the one a preparation gives today.
    let refusal = copies
        .take("import", &machine.old, &machine.module)
        .unwrap_err();
    assert!(matches!(
        refusal,
        Refusal::StoreUnavailable {
            detail: Cause {
                cause: StoreUnavailableCause::Unreadable
            },
            ..
        }
    ));
    assert_eq!(copies.preparations(), 1);

    copies.hold_until_shared();
    let (project, chat) = tokio::join!(
        machine.project(&copies, "import", 0),
        machine.chat(&copies, "import", 1, 2, first_view)
    );
    for refusal in [project.unwrap_err(), chat.unwrap_err()] {
        assert_eq!(refusal.code, "store_unavailable");
        assert_eq!(refusal.detail, Some(json!({"cause": "unreadable"})));
    }
    assert_eq!(copies.preparations(), 2);
    assert_eq!(machine.copies_on_disk(), 0);
    *lock(&copies.0.probe.hook) = None;

    std::fs::write(old.path(), good).unwrap();
    let done = machine.project(&copies, "import", 0).await.unwrap();
    assert_eq!(done.memories, 1);
    assert_eq!(copies.preparations(), 3);
}

#[tokio::test]
async fn a_preparation_that_panics_does_not_leave_the_next_one_waiting() {
    let old = Old::new();
    let machine = old.module("module");
    let copies = Copies::default();
    *lock(&copies.0.probe.hook) = Some(Box::new(|| panic!("stopped by the test")));
    let failed = machine.project(&copies, "import", 0).await.unwrap_err();
    assert_eq!(failed.code, "internal");
    *lock(&copies.0.probe.hook) = None;
    assert_eq!(
        machine
            .project(&copies, "import", 0)
            .await
            .unwrap()
            .memories,
        1
    );
}

#[tokio::test]
async fn no_old_store_is_nothing_to_import_and_keeps_no_copy() {
    let old = Old::new();
    let machine = old.module("module");
    std::fs::remove_file(old.path()).unwrap();
    let copies = Copies::default();
    assert!(copies
        .take("import", &machine.old, &machine.module)
        .unwrap()
        .is_none());
    assert_eq!(machine.copies_on_disk(), 0);
}

#[tokio::test(start_paused = true)]
async fn the_copy_goes_five_minutes_after_its_last_use_and_never_during_one() {
    let old = Old::new();
    let machine = old.module("module");
    let copies = Copies::default();
    let first = machine.take(&copies, "import");
    let second = machine.take(&copies, "import");
    drop(first);
    tokio::time::advance(60 * MINUTE).await;
    copies.let_the_timer_run().await;
    assert!(copies.0.lock().kept.is_some(), "somebody still uses it");
    assert_eq!(machine.copies_on_disk(), 1);
    drop(second);

    // Another use restarts the wait.
    tokio::time::advance(4 * MINUTE).await;
    drop(machine.take(&copies, "another"));
    assert_eq!(copies.preparations(), 1);
    tokio::time::advance(4 * MINUTE).await;
    copies.let_the_timer_run().await;
    assert!(copies.0.lock().kept.is_some(), "four minutes are not five");
    assert_eq!(machine.copies_on_disk(), 1);
    tokio::time::advance(MINUTE).await;
    machine.wait_for_copies_on_disk(0).await;

    drop(machine.take(&copies, "import"));
    assert_eq!(copies.preparations(), 2);
}

#[tokio::test]
async fn the_copy_goes_with_its_owner_and_with_its_last_user() {
    let old = Old::new();
    let machine = old.module("module");
    let copies = Copies::default();
    drop(machine.take(&copies, "import"));
    assert_eq!(machine.copies_on_disk(), 1);
    drop(copies);
    assert_eq!(machine.copies_on_disk(), 0);

    let copies = Copies::default();
    let used = machine.take(&copies, "import");
    drop(copies);
    assert_eq!(machine.copies_on_disk(), 1);
    assert!(used.open().is_ok());
    drop(used);
    assert_eq!(machine.copies_on_disk(), 0);
}

#[test]
fn without_a_runtime_for_the_timer_the_copy_goes_with_its_last_user() {
    let old = Old::new();
    let machine = old.module("module");
    let copies = Copies::default();
    let first = machine.take(&copies, "import");
    let second = machine.take(&copies, "import");
    drop(first);
    assert_eq!(machine.copies_on_disk(), 1);
    drop(second);
    assert_eq!(machine.copies_on_disk(), 0);
}

#[tokio::test]
async fn no_user_can_write_into_the_copy() {
    let old = Old::new();
    let machine = old.module("module");
    let copies = Copies::default();
    let copy = machine.take(&copies, "import");
    let before = std::fs::read(copy.path()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = copy.path().metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let read_only = |result: rusqlite::Result<usize>| {
        assert_eq!(
            result.unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::ReadOnly)
        );
    };
    read_only(copy.open().unwrap().execute("DELETE FROM memories", []));
    // `import.project` attaches the copy to a connection that writes mc.db.
    machine.module.with_connection(|db| {
        db.execute(
            "ATTACH DATABASE ?1 AS import_source",
            [copy.read_only_uri().unwrap()],
        )
        .unwrap();
        read_only(db.execute("DELETE FROM import_source.memories", []));
        assert_eq!(
            db.query_row("SELECT count(*) FROM import_source.memories", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        db.execute_batch("DETACH DATABASE import_source").unwrap();
    });
    assert_eq!(std::fs::read(copy.path()).unwrap(), before);
}

#[tokio::test]
async fn a_longer_list_gets_the_summaries_a_shorter_one_left_out_of_the_same_copy() {
    let old = Old::new();
    let machine = old.module("module");
    let copies = Copies::default();
    // The first run copies one summary and leaves the other out, then stops
    // before it is complete, so the chat can be imported again.
    let stopped = machine
        .chat(&copies, "import", 0, 1, || {
            Err(WireRefusal::new("internal", "stopped by the test", None))
        })
        .await
        .unwrap_err();
    assert_eq!(stopped.message, "stopped by the test");
    assert_eq!(machine.summaries(), ["summary 1 of chat 0"]);

    let done = machine
        .chat(&copies, "import", 0, 2, first_view)
        .await
        .unwrap();
    assert_eq!(done["result"]["done"]["summaries"], 2);
    assert_eq!(done["result"]["done"]["summaries_left_out"], 0);
    assert_eq!(
        machine.summaries(),
        ["summary 1 of chat 0", "summary 2 of chat 0"]
    );
    assert_eq!(copies.preparations(), 1);
}

#[test]
fn a_preparation_logs_its_cost_once_and_no_migration_of_mc_db() {
    let old = Old::new();
    // A vector without its commit makes one of the migrations report it.
    let db = old.writer();
    db.pragma_update(None, "foreign_keys", false).unwrap();
    db.execute(
        "INSERT INTO git_commit_embeddings(sha, embedding, model_id, created_at)
         VALUES ('gone', X'00', 'model', 1)",
        [],
    )
    .unwrap();
    drop(db);
    let machine = old.module("module");
    for had_wal in [false, true] {
        let writer = old.writer();
        if had_wal {
            writer.pragma_update(None, "journal_mode", "WAL").unwrap();
            remember(&writer, &old.folders[0], "in the WAL");
        }
        let (copy, logs) = crate::test_log::logged(|| {
            Copies::default()
                .take("import", &machine.old, &machine.module)
                .unwrap()
                .unwrap()
        });
        let bytes = copy.path().metadata().unwrap().len();
        let lines: Vec<_> = logs
            .lines()
            .filter(|line| line.contains("ck-mc: prepared a copy of the old store for imports"))
            .collect();
        assert_eq!(lines.len(), 1, "{logs}");
        for field in [
            format!("bytes={bytes}"),
            "copy_ms=".into(),
            "check_ms=".into(),
            "upgrade_ms=".into(),
            format!("had_wal={had_wal}"),
        ] {
            assert!(lines[0].contains(&field), "missing {field}: {}", lines[0]);
        }
        assert!(!logs.contains("mc.db"), "{logs}");
        assert_eq!(
            logs.matches("ck-mc: upgraded the import copy of the old store")
                .count(),
            1,
            "{logs}"
        );
    }
}
