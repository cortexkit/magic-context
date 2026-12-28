/// Record that `run` proposed something for each of `ids`.
pub fn proposed_by(f: &Fixture, run: &str, ids: &[i64]) {
    f.conn
        .execute(
            "INSERT INTO keeper_passes(run_id,project_id,pass_date,project_folder)
             VALUES (?1,?2,?1,'/project')",
            params![run, PROJECT],
        )
        .unwrap();
    f.conn
        .execute(
            "INSERT INTO keeper_sessions(run_id,session_index) VALUES (?1,0)",
            [run],
        )
        .unwrap();
    for (position, id) in ids.iter().enumerate() {
        f.conn
            .execute(
                "INSERT INTO keeper_session_memories(run_id,session_index,memory_id,position,shown,revision)
                 VALUES (?1,0,?2,?3,1,1)",
                params![run, id, position as i64],
            )
            .unwrap();
        f.conn
            .execute(
                "INSERT INTO keeper_receipts(run_id,session_index,memory_id,status) VALUES (?1,0,?2,'proposed')",
                params![run, id],
            )
            .unwrap();
    }
}

use super::*;
/// The memories a night at `date` would give to the keeper.
pub fn due(db: &crate::context_db::ContextDb, date: &str) -> Vec<i64> {
    use crate::dreamer::tasks::keeper::lines::Line;
    let folder = std::env::temp_dir();
    let lines = Lines {
        live: vec![],
        shown: vec![Line {
            name: "main".into(),
            worktree: folder.clone(),
            commit: "fixture".into(),
        }],
    };
    let night = crate::dreamer::tasks::keeper::select::Night {
        run: "night",
        project: PROJECT,
        folder: &folder,
        date: date.parse().unwrap(),
        now: NOW,
        lines: &lines,
        reader: &reader(),
        categories: crate::dreamer::tasks::keeper::gate::coding_categories(),
    };
    crate::dreamer::tasks::keeper::select::candidates(db, &night).unwrap()
}
use crate::memory_writes::{get_memory, normalized_hash, MemoryRow, Writer};

pub const PROJECT: &str = "keeper-project";
pub const NOW: i64 = 1_796_889_600_000;
pub const WRITER: Writer<'_> = Writer {
    harness: "opencode",
    session: "head",
    project: PROJECT,
    authority: None,
    line: None,
};

pub fn date() -> NaiveDate {
    "2026-12-10".parse().unwrap()
}

pub fn policy() -> Policy<'static> {
    Policy {
        today: date(),
        now: NOW,
        lines: None,
    }
}

pub struct Fixture {
    pub _root: tempfile::TempDir,
    pub conn: Connection,
}

impl Default for Fixture {
    fn default() -> Self {
        Self::new()
    }
}

impl Fixture {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("context.db");
        drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
        let conn =
            crate::sqlite_checkpoint::open_context(&path, rusqlite::OpenFlags::default()).unwrap();
        crate::memory_profile::visibility::install_sql(&conn).unwrap();
        Self { _root: root, conn }
    }

    /// A second connection to the store, as the module's own jobs have.
    pub fn db(&self) -> crate::context_db::ContextDb {
        crate::context_db::ContextDb::open(&self._root.path().join("context.db")).unwrap()
    }

    pub fn memory(&self, id: i64, category: &str, content: &str) {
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

    pub fn proposal(&self, id: i64, kind: &str, fields: Value, watched: &[WatchedFile]) -> i64 {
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

    pub fn scalar<T: rusqlite::types::FromSql>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> T {
        self.conn.query_row(sql, params, |r| r.get(0)).unwrap()
    }

    pub fn row(&self, id: i64) -> MemoryRow {
        get_memory(&self.conn, id).unwrap().unwrap()
    }

    pub fn status(&self, number: i64) -> String {
        self.scalar(
            "SELECT status FROM keeper_proposals WHERE proposal_id=?1",
            [number],
        )
    }
}

pub fn reader() -> Reader {
    Reader::for_profile(&crate::memory_profile::bundled_swe().unwrap())
}
