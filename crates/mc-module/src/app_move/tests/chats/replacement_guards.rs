use std::time::Duration;

use super::*;

const FIRST_CHAT: &str = "own-opencode2-sample";
const NEW_CHAT: &str = "own-opencode2-new-sample";
const SECOND_MOVE: &str = "replacement";
const PROJECT: &str = "pj-sample";
const EARLIER_TEXT: &str = "copper lantern";
const NEW_TEXT: &str = "silver lantern";
const NOTE: &str = "Inspect the roof";

fn chat(session: &str) -> SessionRef {
    SessionRef::new(personal::RUNNER, "opencode2", session)
}

struct Recopy {
    f: Fixture,
    engine: Arc<Engine>,
    folder: PathBuf,
}

impl Recopy {
    async fn new() -> Self {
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
        session_note(&old, "sample", NOTE, 1);
        old.execute(
            "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
             VALUES ('sample',1,'m1','user',?1)",
            [EARLIER_TEXT],
        )
        .unwrap();
        old.execute(
            "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,
                 source_version,normalized_content_hash,role,updated_at)
             VALUES ('sample','opencode2','m1',1,'v1','copper','user',1)",
            [],
        )
        .unwrap();
        drop(old);
        let engine = f.engine();
        let this = Self { f, engine, folder };
        this.list(FIRST_CHAT);
        this.start(ID).await;
        this.expect_state(ID, "ready").await;
        this.switch(ID).await;

        let old = Connection::open(&this.f.old).unwrap();
        summary(
            &old,
            "opencode2",
            "sample",
            2,
            (2, "m2"),
            (2, "m2"),
            "Later work",
        );
        old.execute(
            "UPDATE message_history_fts SET content=?1 WHERE session_id='sample'",
            [NEW_TEXT],
        )
        .unwrap();
        old.execute("UPDATE message_history_source SET normalized_content_hash='silver' WHERE session_id='sample'", []).unwrap();
        this
    }

    fn list(&self, session: &'static str) {
        let folder = self.folder.to_string_lossy().into_owned();
        responder(&self.f, move |lists, method, params| {
            let reply = lists.answer(method, params, |_, _| (folder.clone(), numbered(3)))?;
            Ok(if method == personal::CHAT_LIST && session != FIRST_CHAT {
                lists.edit(&reply, |result, _| result["session"] = json!(session))
            } else {
                reply
            })
        });
    }

    async fn send(&self, method: &str, id: &str) -> Value {
        request(&self.engine, method, json!({"move_id":id}))
            .await
            .unwrap()
    }

    async fn start(&self, id: &str) {
        request(
            &self.engine,
            "start",
            json!({"move_id":id,"apps":["opencode2","pi"]}),
        )
        .await
        .unwrap();
    }

    async fn expect_state(&self, id: &str, state: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(30), self.engine.resume())
            .await
            .unwrap();
        let status = self.send("status", id).await["move"].clone();
        assert_eq!(status["state"], state, "{status}");
        status
    }

    async fn switch(&self, id: &str) {
        self.send("look_again", id).await;
        assert!(self.expect_state(id, "ready").await["checked_at_ms"].is_number());
        assert_eq!(self.send("switched", id).await["move"]["state"], "switched");
        self.expect_state(id, "switched").await;
    }

    async fn give_up(&self) {
        self.send("give_up", SECOND_MOVE).await;
        self.expect_state(SECOND_MOVE, "given_up").await;
    }
}

fn chat_search(conn: &Connection, session: &str) -> Vec<String> {
    conn.prepare("SELECT content FROM message_history_fts
                  WHERE session_id=?1 AND message_history_fts MATCH 'copper OR silver' ORDER BY rowid")
        .unwrap().query_map([session], |row| row.get(0)).unwrap()
        .collect::<rusqlite::Result<_>>().unwrap()
}

#[tokio::test]
async fn replacement_search_shows_only_the_current_copy_before_and_after_give_up() {
    let m = Recopy::new().await;
    let dest = m.f.dest();
    assert_eq!(chat_search(&dest, FIRST_CHAT), [EARLIER_TEXT]);
    m.start(SECOND_MOVE).await;
    m.expect_state(SECOND_MOVE, "ready").await;
    assert_eq!(chat_search(&dest, FIRST_CHAT), [NEW_TEXT]);
    m.give_up().await;
    assert_eq!(chat_search(&dest, FIRST_CHAT), [EARLIER_TEXT]);
    assert_eq!(count(&dest, "SELECT count(*) FROM message_history_fts WHERE message_history_fts MATCH 'copper OR silver'"), 1);
}

#[tokio::test]
async fn replacement_keeps_note_origins_for_a_later_move_after_a_local_edit() {
    let m = Recopy::new().await;
    m.start(SECOND_MOVE).await;
    m.expect_state(SECOND_MOVE, "ready").await;
    let dest = m.f.dest();
    let provenance = "SELECT count(*) FROM mc_import_origins o JOIN notes n
                      ON n.id=CAST(o.destination_key AS INTEGER)
                      WHERE n.session_id=?1 AND o.namespace=?1 AND o.app_move_id=?2
                          AND o.source_table='app_move_session_notes'";
    let receipts: i64 = dest
        .query_row(provenance, params![FIRST_CHAT, SECOND_MOVE], |r| r.get(0))
        .unwrap();
    assert_eq!(
        receipts, 1,
        "the new note's origin follows its public chat name"
    );
    m.switch(SECOND_MOVE).await;

    let key = chat(FIRST_CHAT);
    let mut opened = m.f.store.read_state(&key).unwrap().unwrap();
    opened.setup_scope = Some(Default::default());
    m.f.store.save(&key, &opened).unwrap();
    dest.execute(
        "UPDATE notes SET content='The roof was repaired' WHERE session_id=?1",
        [FIRST_CHAT],
    )
    .unwrap();
    session_note(
        &Connection::open(&m.f.old).unwrap(),
        "sample",
        "Buy paint",
        2,
    );
    m.start("third_move").await;
    m.expect_state("third_move", "ready").await;
    let notes: Vec<String> = dest
        .prepare("SELECT content FROM notes WHERE session_id=?1 ORDER BY id")
        .unwrap()
        .query_map([FIRST_CHAT], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(notes, ["The roof was repaired", "Buy paint"]);
}

fn project_search(conn: &Connection) -> Vec<String> {
    conn.prepare(
        "SELECT content FROM message_history_fts f JOIN session_projects p USING(session_id)
         WHERE p.project_path=?1 AND message_history_fts MATCH 'copper OR silver' ORDER BY f.rowid",
    )
    .unwrap()
    .query_map([PROJECT], |row| row.get(0))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

#[tokio::test]
async fn replacement_backup_is_outside_the_project_while_both_copies_exist() {
    let m = Recopy::new().await;
    m.start(SECOND_MOVE).await;
    m.expect_state(SECOND_MOVE, "ready").await;
    let dest = m.f.dest();
    assert_eq!(count(&dest, "SELECT count(*) FROM session_projects"), 2);
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM session_projects WHERE project_path='pj-sample'"
        ),
        1
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM compartments c JOIN session_projects p USING(session_id,harness)
             WHERE p.project_path='pj-sample'"
        ),
        2
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM notes WHERE project_path='pj-sample'"
        ),
        1
    );
    assert_eq!(project_search(&dest), [NEW_TEXT]);
    m.give_up().await;
    assert_eq!(project_search(&dest), [EARLIER_TEXT]);
}

#[tokio::test]
async fn restart_fences_both_names_if_restore_closed_a_half_swapped_move() {
    for undo in [false, true] {
        let m = Recopy::new().await;
        m.list(NEW_CHAT);
        if !undo {
            *m.f.fake.interrupted.lock().unwrap() = Some("context_swapped");
        }
        m.start(SECOND_MOVE).await;
        m.expect_state(SECOND_MOVE, if undo { "ready" } else { "failed" })
            .await;
        if undo {
            *m.f.fake.interrupted.lock().unwrap() = Some("context_reverted");
            m.send("give_up", SECOND_MOVE).await;
            m.expect_state(SECOND_MOVE, "failed").await;
        }
        let dest = m.f.dest();
        let expected_phase = if undo { "Back" } else { "Forward" };
        let phase: String = dest
            .query_row(
                "SELECT json_extract(counts,'$.replacement.phase') FROM app_move_units
             WHERE move_id=?1 AND kind='chat'",
                [SECOND_MOVE],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(phase, expected_phase);
        // The restore startup transaction can close an unfinished move before
        // the app-move worker replays its view swap.
        dest.execute(
            "UPDATE app_moves SET state='switched' WHERE move_id=?1",
            [SECOND_MOVE],
        )
        .unwrap();
        assert!(state::open_id(&dest).unwrap().is_none());
        let restarted = Journal::in_memory();
        super::super::super::replacement::restore_holds(&dest, restarted.gate()).unwrap();
        for session in [FIRST_CHAT, NEW_CHAT] {
            assert!(
                restarted.gate().import_held("opencode2", session),
                "{expected_phase}: {session}"
            );
        }
    }
}

#[tokio::test]
async fn setup_after_staging_keeps_the_opened_copy() {
    let m = Recopy::new().await;
    let key = chat(FIRST_CHAT);
    let mut opened = m.f.store.read_state(&key).unwrap().unwrap();
    opened.setup_scope = Some(Default::default());
    opened.version = 42;
    let store = m.f.store.clone();
    let saved = opened.clone();
    let setup_key = key.clone();
    *m.f.fake.before_chat_commit.lock().unwrap() = Some(Box::new(move || {
        // Setup saves the earlier chat, and its worker exits before the
        // swap reserves that chat's name.
        store.save(&setup_key, &saved).unwrap();
    }));
    m.start(SECOND_MOVE).await;
    m.expect_state(SECOND_MOVE, "ready").await;
    assert_eq!(m.f.store.read_state(&key).unwrap().unwrap(), opened);
    assert_eq!(chat_search(&m.f.dest(), FIRST_CHAT), [EARLIER_TEXT]);
    assert_eq!(count(&m.f.dest(), "SELECT count(*) FROM compartments"), 1);
}

#[tokio::test]
async fn reversible_swap_holds_the_previous_name_as_well_as_the_new_name() {
    let m = Recopy::new().await;
    m.list(NEW_CHAT);
    *m.f.fake.interrupted.lock().unwrap() = Some("context_swapped");
    m.start(SECOND_MOVE).await;
    m.expect_state(SECOND_MOVE, "failed").await;
    let gate = m.f.fake.journal.gate();
    assert!(gate.import_held("opencode2", NEW_CHAT));
    assert!(gate.import_held("opencode2", FIRST_CHAT));
    m.give_up().await;
    assert!(!gate.import_held("opencode2", NEW_CHAT));
    assert!(!gate.import_held("opencode2", FIRST_CHAT));
}

#[tokio::test]
async fn give_up_after_a_changed_second_look_restores_the_first_copy() {
    let m = Recopy::new().await;
    let key = chat(FIRST_CHAT);
    let before = m.f.store.read_state(&key).unwrap().unwrap();
    m.start(SECOND_MOVE).await;
    m.expect_state(SECOND_MOVE, "ready").await;
    assert_eq!(chat_search(&m.f.dest(), FIRST_CHAT), [NEW_TEXT]);

    Connection::open(&m.f.old)
        .unwrap()
        .execute(
            "UPDATE compartments SET content='Newest work',p1='Newest work' WHERE sequence=2",
            [],
        )
        .unwrap();
    m.send("look_again", SECOND_MOVE).await;
    m.expect_state(SECOND_MOVE, "ready").await;
    assert_eq!(count(&m.f.dest(), "SELECT count(*) FROM compartments WHERE session_id='own-opencode2-sample' AND content='Newest work'"), 1);

    m.give_up().await;
    assert_eq!(m.f.store.read_state(&key).unwrap().unwrap(), before);
    assert_eq!(chat_search(&m.f.dest(), FIRST_CHAT), [EARLIER_TEXT]);
    assert_eq!(count(&m.f.dest(), "SELECT count(*) FROM compartments"), 1);
}
