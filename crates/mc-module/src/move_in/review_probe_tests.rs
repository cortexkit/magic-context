use super::*;
use serde_json::json;

const RUNNER: &str = "thalamus-harness";
const SRC: &str = "src";
const DST: &str = "dst";

struct Fx(tempfile::TempDir);

impl Fx {
    fn new() -> Self {
        let fx = Self(tempfile::tempdir().unwrap());
        ContextDb::create_for_tests(&fx.path("context.db")).unwrap();
        Store::open(&fx.path("sessions.db"))
            .unwrap()
            .save(
                &SessionRef::new(RUNNER, "opencode2", SRC),
                &crate::store::Durable {
                    version: 3,
                    preset: Some("head".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        fx
    }
    fn path(&self, name: &str) -> std::path::PathBuf {
        self.0.path().join(name)
    }
    fn conn(&self) -> Connection {
        Connection::open(self.path("context.db")).unwrap()
    }
    fn run(&self, request: &MoveRequest) -> Result<Moved, String> {
        let (db, store) = if request.translates_ids() {
            (
                ContextDb::open_for_move(&self.path("context.db"))?,
                Store::open_for_move(&self.path("sessions.db"))?,
            )
        } else {
            (
                ContextDb::open(&self.path("context.db"))?,
                Store::open(&self.path("sessions.db"))?,
            )
        };
        move_in(
            db,
            &store,
            &crate::pass::Settings::default().into(),
            request,
        )
    }
    fn summary(&self, seq: i64, start: i64, end: i64, content: &str) {
        self.conn().execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,p2,created_at)
             VALUES (?1,'opencode2',?2,?3,?4,?5,?6,?7,?8,?8,?8,1)",
            params![SRC, seq, start, end, format!("s{start}"), format!("s{end}"), format!("Summary {seq}"), content],
        ).unwrap();
    }
    fn search_rows(&self, words: &[&str], backfill_done: bool) {
        let conn = self.conn();
        for (i, word) in words.iter().enumerate() {
            let n = i as i64 + 1;
            conn.execute(
                "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
                 VALUES (?1,'opencode2',?2,?3,'digest','hash','user',1)",
                params![SRC, format!("s{n}"), n],
            ).unwrap();
            conn.execute(
                "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content) VALUES (?1,?2,?3,?4,'user',?5)",
                params![100 + n, SRC, format!("s{n}"), n, format!("{word} text of message {n}")],
            ).unwrap();
            conn.execute(
                "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms) VALUES (?1,?2,?3,1)",
                params![SRC, n, 100 + n],
            ).unwrap();
        }
        if backfill_done {
            conn.execute("INSERT OR REPLACE INTO message_fts_rowid_map_backfill_state(id, watermark_rowid, completed) VALUES (1, 0, 1)", []).unwrap();
        }
    }
}

/// Source rows 1..9 (ids s1..s9), destination entries 1..8:
/// s1 -> d1; s2 (calls) -> d2 + added results d3; s3 -> d4 (person, carrying
/// s4's merged text); s4 merged away; s5 left out (an OpenCode-only row);
/// s6 (calls) -> d5; s7 (person, merged with s6's results) -> d6; s8 -> d7;
/// s9 -> d7.2 (repeated-id suffix, newest).
fn translated(now: i64) -> MoveRequest {
    serde_json::from_value(json!({
        "session": {"runner": RUNNER, "harness": "claude-code", "session": DST},
        "source_harness": "opencode2", "source_session": SRC, "source_runner_entries": true,
        "preset": "head", "model": {"provider": "test", "model": "model"},
        "context_window": 100000, "output_reserve": 1000,
        "rules": {"signed_parts": "none", "history_edit_cost": "suffix"},
        "now": now, "tag_floor": 0,
        "newest": {"ordinal": 8, "mid": "d7.2", "digest": "synthetic"},
        "messages": [
            {"source_mid": "s1", "source_entry": 1, "mid": "d1", "entry": 1},
            {"source_mid": "s2", "source_entry": 2, "mid": "d2", "entry": 2},
            {"source_entry": null, "mid": "d3", "entry": 3, "added": true},
            {"source_mid": "s3", "source_entry": 3, "mid": "d4", "entry": 4},
            {"source_mid": "s4", "source_entry": 4, "mid": "s4", "entry": null},
            {"source_mid": "s5", "source_entry": 5, "mid": "s5", "entry": null},
            {"source_mid": "s6", "source_entry": 6, "mid": "d5", "entry": 5},
            {"source_mid": "s7", "source_entry": 7, "mid": "d6", "entry": 6},
            {"source_mid": "s8", "source_entry": 8, "mid": "d7", "entry": 7},
            {"source_mid": "s9", "source_entry": 9, "mid": "d7.2", "entry": 8}
        ]
    }))
    .unwrap()
}

/// The same chat moved with unchanged ids (no source_mid anywhere).
fn same_id() -> MoveRequest {
    let mut list = serde_json::to_value(translated(10).messages.unwrap()).unwrap();
    for row in list.as_array_mut().unwrap() {
        if let Some(mid) = row.as_object_mut().unwrap().remove("source_mid") {
            row["mid"] = mid;
        }
    }
    list[2]["mid"] = "s2-results".into();
    let mut req = translated(10);
    req.messages = serde_json::from_value(list).unwrap();
    req.newest = Cursor::new(8, "s9", "synthetic");
    req
}

const WORDS: [&str; 9] = [
    "apple", "banana", "cherry", "damson", "elder", "figtree", "grape", "hazel", "iris",
];

// A completed backfill does not prevent newer writes from leaving FTS rows
// behind when the index replaces the corresponding map record.
#[test]
fn probe_g2_unmapped_search_row_after_backfill() {
    for translated_ids in [true, false] {
        let fx = Fx::new();
        for (i, (start, end)) in [(1, 2), (3, 3), (4, 6), (7, 9)].iter().enumerate() {
            fx.summary(i as i64 + 1, *start, *end, "Body");
        }
        fx.search_rows(&WORDS, true);
        fx.conn().execute(
            "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content) VALUES (99,?1,'s3',3,'user','superseded text')",
            [SRC],
        ).unwrap();
        // The orphan for s3 is superseded; s8's orphan is its only FTS row.
        fx.conn()
            .execute(
                "DELETE FROM message_fts_rowid_map WHERE session_id=?1 AND fts_rowid=108",
                [SRC],
            )
            .unwrap();
        let req = if translated_ids {
            translated(10)
        } else {
            same_id()
        };
        let report = crate::move_in::inspect_runner_list(
            &ContextDb::open_for_move(&fx.path("context.db")).unwrap(),
            &Store::open_for_move(&fx.path("sessions.db")).unwrap(),
            &req,
        )
        .unwrap();
        assert!(report.details.is_empty(), "{:?}", report.details);
        assert_eq!(report.unmapped_search_rows, 2);
        CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("runner/state_save"));
        assert_eq!(
            fx.run(&req).unwrap_err(),
            "simulated process exit after commit"
        );
        let first = fx
            .run(&req)
            .expect("an index row without a map must not strand the move");
        let retry = fx.run(&req).unwrap();
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&retry).unwrap()
        );
        let conn = fx.conn();
        let count = |sql| conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();
        assert_eq!(
            count("SELECT count(*) FROM message_history_fts WHERE session_id='src'"),
            0
        );
        assert_eq!(count("SELECT count(*) FROM message_history_fts WHERE message_history_fts MATCH 'superseded'"), 0);
        assert_eq!(count("SELECT count(*) FROM message_history_fts f JOIN message_fts_rowid_map m ON m.fts_rowid=f.rowid WHERE message_history_fts MATCH 'hazel' AND f.session_id='dst'"), 1);
    }
}
