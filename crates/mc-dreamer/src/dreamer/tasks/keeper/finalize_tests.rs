use super::*;
use crate::dreamer::checkout::{run_git_within, GIT_TIMEOUT};
use crate::dreamer::git_path::canonicalize_for_git;
use crate::dreamer::tasks::keeper::session::{record_revision, recover_started};
use crate::memory_writes::person::{self, Edit, OwnerRef, Target};
use std::cell::Cell;
use std::path::Path;

const PROJECT: &str = "fixture-project";
const NOW: i64 = 1_796_889_600_000;

fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 10).unwrap()
}

fn git(path: &Path, args: &[&str]) {
    run_git_within(path, args, GIT_TIMEOUT).unwrap();
}

struct Fixture {
    root: tempfile::TempDir,
    folder: PathBuf,
    db: ContextDb,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let folder = canonicalize_for_git(root.path()).unwrap().join("project");
        std::fs::create_dir(&folder).unwrap();
        git(&folder, &["init", "-b", "main"]);
        git(&folder, &["config", "user.name", "Keeper test"]);
        git(&folder, &["config", "user.email", "keeper@example.invalid"]);
        git(&folder, &["config", "commit.gpgsign", "false"]);
        std::fs::write(folder.join("proof.txt"), "original proof\n").unwrap();
        git(&folder, &["add", "proof.txt"]);
        git(&folder, &["commit", "-m", "evidence"]);
        let db = ContextDb::create_for_tests(&root.path().join("context.db")).unwrap();
        Self { root, folder, db }
    }

    fn reopen(self) -> Self {
        drop(self.db);
        let db = ContextDb::open(&self.root.path().join("context.db")).unwrap();
        Self { db, ..self }
    }

    fn memory(&self, id: i64, category: &str, text: &str) {
        let tag = category
            .split_once(':')
            .unwrap()
            .1
            .replace('-', "_")
            .to_ascii_uppercase();
        self.db.with_connection(|conn| conn.execute(
            "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
                    first_seen_at,created_at,updated_at,last_seen_at,source_type,importance)
                 VALUES (?1,'project',?2,?3,?4,?5,?6,1,1,1,1,'historian',72)",
            params![id,PROJECT,category,tag,text,normalized_hash(text)],
        )).unwrap();
        assert!(self
            .db
            .with_connection(|conn| history_snapshot(conn, id))
            .unwrap()
            .is_some());
    }

    fn row(&self, id: i64) -> crate::memory_writes::MemoryRow {
        self.db
            .with_connection(|conn| get_memory(conn, id))
            .unwrap()
            .unwrap()
    }

    fn execute(&self, sql: &str, params: impl rusqlite::Params) {
        self.db
            .with_connection(|conn| conn.execute(sql, params))
            .unwrap();
    }

    fn scalar<T: rusqlite::types::FromSql>(&self, sql: &str, params: impl rusqlite::Params) -> T {
        self.db
            .with_connection(|conn| conn.query_row(sql, params, |r| r.get(0)))
            .unwrap()
    }

    fn start(&self, run: i64, verdicts: &[Value]) -> Key {
        let lines = Lines::discover(&self.folder, &[]).unwrap();
        assert_eq!(lines.shown.len(), 1);
        let key = Key {
            run: run.to_string(),
            index: 0,
        };
        atomic(&self.db, |tx| {
            tx.execute("INSERT INTO keeper_passes(run_id,project_id,pass_date,project_folder) VALUES (?1,?2,?3,?4)",
                params![key.run,PROJECT,today().to_string(),self.folder.to_str().unwrap()]).unwrap();
            tx.execute("INSERT INTO keeper_sessions(run_id,session_index,status,shown_lines_json) VALUES (?1,0,'started',?2)",
                params![key.run,json!(lines.shown).to_string()]).unwrap();
            for (position, verdict) in verdicts.iter().enumerate() {
                let id = verdict["id"].as_i64().unwrap();
                let revision = get_memory(tx, id).unwrap().unwrap().revision;
                record_revision(tx, &key, id, revision)?;
                tx.execute("UPDATE keeper_session_memories SET shown=1,position=?3 WHERE run_id=?1 AND session_index=0 AND memory_id=?2",
                    params![key.run,id,position as i64]).unwrap();
                if let Some(target) = verdict["into"].as_i64() {
                    let revision = get_memory(tx, target).unwrap().unwrap().revision;
                    record_revision(tx, &key, target, revision)?;
                }
                tx.execute("INSERT INTO keeper_verdicts(run_id,session_index,memory_id,survivor_id,verdict_json,route_json) VALUES (?1,0,?2,?3,?4,?5)",
                    params![key.run,id,verdict["into"].as_i64(),verdict.to_string(),r#"{"model":"keeper-test"}"#]).unwrap();
            }
            Ok(())
        }).unwrap();
        key
    }

    fn list(&self) -> Vec<(String, Value)> {
        self.db.with_connection(|conn| {
            conn.prepare("SELECT kind,payload_json FROM keeper_list_items ORDER BY item_id")
                .unwrap()
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        serde_json::from_str(&r.get::<_, String>(1)?).unwrap(),
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        })
    }

    fn receipt(&self, key: &Key, id: i64) -> String {
        self.scalar("SELECT status FROM keeper_receipts WHERE run_id=?1 AND session_index=?2 AND memory_id=?3",
            params![key.run,key.index,id])
    }

    fn history_count(&self) -> i64 {
        self.scalar("SELECT count(*) FROM memory_history", [])
    }

    fn finish(&self, key: &Key) {
        self.finish_with(
            key,
            crate::dreamer::engine::Settings::default().apply_min_confidence,
        );
    }

    fn finish_with(&self, key: &Key, apply_min_confidence: u64) {
        static READER: std::sync::LazyLock<Reader> = std::sync::LazyLock::new(|| {
            Reader::for_profile(&crate::memory_profile::bundled_swe().unwrap())
        });
        session(
            &self.db,
            key,
            Policy {
                reader: &READER,
                categories: gate::coding_categories(),
                branches: &[],
                listed: &|_| true,
                today: today(),
                now: NOW,
                apply_min_confidence,
            },
        )
        .unwrap();
    }
}

fn policy(listed: &dyn Fn(&str) -> bool) -> Policy<'_> {
    static READER: std::sync::LazyLock<Reader> = std::sync::LazyLock::new(|| {
        Reader::for_profile(&crate::memory_profile::bundled_swe().unwrap())
    });
    Policy {
        reader: &READER,
        categories: gate::coding_categories(),
        branches: &[],
        listed,
        today: today(),
        now: NOW,
        apply_min_confidence: crate::dreamer::engine::Settings::default().apply_min_confidence,
    }
}

fn verdict(id: i64, kind: &str, confidence: u8) -> Value {
    json!({"id":id,"verdict":kind,"confidence":confidence,"proof":"record",
        "evidence":[{"kind":"memory","ref":"123","shows":"Prior context."}],"note":"Judged."})
}

fn into(id: i64, survivor: i64, confidence: u8) -> Value {
    let mut v = verdict(id, "merge", confidence);
    v["into"] = json!(survivor);
    v
}

fn text(id: i64, kind: &str, confidence: u8, new: &str) -> Value {
    let mut v = verdict(id, kind, confidence);
    v["new_text"] = json!(new);
    v
}

fn end(id: i64, confidence: u8, date: Option<NaiveDate>) -> Value {
    let mut v = verdict(id, "end", confidence);
    v["until"] = json!("Next release is shipped");
    if let Some(date) = date {
        v["until_date"] = json!(date.to_string());
    }
    v
}

#[test]
fn saved_keeper_review_is_not_loaded_after_a_memory_it_saw_is_deleted() {
    let f = Fixture::new();
    let key = saved_review_with_deleted_evidence(&f);
    delete_keeper_evidence(&f.db);
    let f = f.reopen();
    let loaded = atomic(&f.db, |tx| load(tx, &key, &policy(&|_| true))).unwrap();
    assert!(
        loaded.is_none(),
        "do not load the saved verdict text on recovery"
    );
    assert_eq!(
        f.scalar::<i64>("SELECT count(*) FROM keeper_verdicts", []),
        0
    );
    assert_eq!(f.row(1).content, "A surviving architecture rule.");
}

const KEEPER_DELETED: &str = "The Zephyr pilot account is tied to the mint environment.";

fn saved_review_with_deleted_evidence(f: &Fixture) -> Key {
    use crate::attribution::{Attribution, Purpose};
    use cortexkit_role_compaction::read::SessionRef;
    use mc_db::side_chats::{Fence, Scope};

    f.memory(1, "swe:architecture", "A surviving architecture rule.");
    f.memory(2, "swe:architecture", KEEPER_DELETED);
    let key = f.start(87, &[text(1, "rewrite", 100, KEEPER_DELETED)]);
    let scope = Scope::MemoryOwner {
        level: "project",
        id: PROJECT,
    };
    let fence =
        f.db.with_connection(|conn| Fence::capture(conn, &[scope]))
            .unwrap();
    let purpose = Purpose::dream(crate::memory_categories::KEEPER_KIND, Some(PROJECT));
    let child = SessionRef::new("runner", "mock", "mc-dream:keeper-87-0:0.0");
    assert!(Attribution {
        db: &f.db,
        purpose: &purpose,
        deletion_fence: Some(&fence)
    }
    .record(&child));
    key
}

fn delete_keeper_evidence(db: &ContextDb) {
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        assert_eq!(
            tx.execute("DELETE FROM memories WHERE content=?1", [KEEPER_DELETED])
                .unwrap(),
            1
        );
        mc_db::side_chats::deleted(
            &tx,
            &[mc_db::side_chats::Scope::MemoryOwner {
                level: "project",
                id: PROJECT,
            }],
            NOW,
        )
        .unwrap();
        tx.commit().unwrap();
    });
}

#[test]
fn an_already_loaded_keeper_verdict_cannot_copy_deleted_text_at_commit() {
    let f = Fixture::new();
    let key = saved_review_with_deleted_evidence(&f);
    let policy = policy(&|_| true);
    let StoredSession { logical, saved } = atomic(&f.db, |tx| load(tx, &key, &policy))
        .unwrap()
        .unwrap();
    let verdicts = saved.iter().map(|(&id, row)| (id, &row.verdict)).collect();
    let groups = merge::groups(&verdicts);
    assert_eq!(groups.len(), 1);
    delete_keeper_evidence(&f.db);
    let current = Lines::discover(&logical.folder, policy.branches).unwrap();
    let batch = Batch {
        key: &key,
        logical: &logical,
        group: &groups[0],
        saved: &saved,
        current: Some(&current),
        policy: &policy,
    };
    let outcome = batch.transaction(&f.db, &mut |_, _| Ok(()), None).unwrap();
    assert!(matches!(outcome, Outcome::Disabled));
    assert_eq!(f.row(1).content, "A surviving architecture rule.");
    assert_eq!(
        f.scalar::<i64>("SELECT count(*) FROM keeper_receipts", []),
        0
    );
}

#[test]
fn confidence_boundary_records_every_verdict_and_only_changes_write_history() {
    let f = Fixture::new();
    let mut verdicts = Vec::new();
    for (offset, confidence) in [(0, 89), (10, 90)] {
        for id in 1..=8 {
            f.memory(
                id + offset,
                "swe:architecture",
                &format!("Memory text {}.", id + offset),
            );
        }
        verdicts.extend([
            verdict(1 + offset, "retire", confidence),
            into(2 + offset, 8 + offset, confidence),
            text(
                3 + offset,
                "rewrite",
                confidence,
                &format!("Replacement of {} now.", 3 + offset),
            ),
            text(
                4 + offset,
                "shorten",
                confidence,
                &format!("Short {}.", 4 + offset),
            ),
            end(5 + offset, confidence, Some(today())),
            verdict(6 + offset, "keep", confidence),
            verdict(7 + offset, "unsure", confidence),
        ]);
    }
    let key = f.start(61, &verdicts);
    f.finish(&key);
    assert_eq!(f.history_count(), 6);
    assert_eq!(
        f.scalar::<i64>("SELECT count(*) FROM memory_journal", []),
        5
    );
    for id in 1..=7 {
        assert_eq!(
            f.receipt(&key, id),
            if id <= 5 { "proposed" } else { "applied" }
        );
        assert_eq!(f.receipt(&key, id + 10), "applied");
        assert_eq!(f.row(id).revision, 1);
        assert_eq!(f.row(id + 10).revision, if id <= 5 { 2 } else { 1 });
    }
    assert_eq!(f.row(11).status, "archived");
    assert_eq!(f.row(12).superseded_by_memory_id, Some(18));
    assert_eq!(f.row(13).content, "Replacement of 13 now.");
    assert_eq!(
        f.scalar::<i64>("SELECT verified_at FROM memories WHERE id=16", []),
        NOW
    );
    assert_eq!(
        f.scalar::<i64>("SELECT expires_at FROM memories WHERE id=15", []),
        end_of_date_ms(&today().to_string()).unwrap()
    );
    let items = f.list();
    for (kind, expected) in [("proposal", 5), ("change", 5), ("undecided", 2)] {
        assert_eq!(items.iter().filter(|(k, _)| k == kind).count(), expected);
    }
    let change = items
        .iter()
        .find(|(kind, item)| kind == "change" && item["id"] == 15)
        .unwrap();
    assert_eq!(change.1["until"], "Next release is shipped");
    assert_eq!(change.1["decision_key"], "dream-run:61:keeper:0:15");
    assert_eq!(change.1["evidence"]["route"]["model"], "keeper-test");
}

#[test]
fn apply_min_confidence_defaults_to_90() {
    assert_eq!(
        crate::dreamer::engine::Settings::default().apply_min_confidence,
        90
    );
}

#[test]
fn apply_min_confidence_101_proposes_every_row_changing_verdict() {
    let f = Fixture::new();
    for id in 1..=6 {
        f.memory(id, "swe:architecture", &format!("Memory text {id}."));
    }
    let key = f.start(
        63,
        &[
            verdict(1, "retire", 100),
            text(2, "rewrite", 100, "Replacement of 2 now."),
            into(3, 5, 100),
            verdict(4, "keep", 100),
            verdict(6, "unsure", 100),
        ],
    );
    f.finish_with(&key, 101);
    // Every row-changing verdict becomes a proposal, whatever its
    // confidence; keep and unsure still apply.
    for id in [1, 2, 3] {
        assert_eq!(f.receipt(&key, id), "proposed", "{id}");
        assert_eq!(f.row(id).revision, 1);
    }
    for id in [4, 6] {
        assert_eq!(f.receipt(&key, id), "applied", "{id}");
    }
    assert_eq!(f.history_count(), 0);
    let proposals: Vec<Value> = f
        .list()
        .into_iter()
        .filter(|(kind, _)| kind == "proposal")
        .map(|(_, item)| item)
        .collect();
    assert_eq!(proposals.len(), 3);
    for item in proposals {
        assert_eq!(item["reason"], "applying by itself is off");
    }
}

#[test]
fn apply_min_confidence_95_splits_at_the_threshold() {
    let f = Fixture::new();
    for id in 1..=3 {
        f.memory(id, "swe:architecture", &format!("Memory text {id}."));
    }
    let key = f.start(
        64,
        &[
            text(1, "rewrite", 94, "Replacement of 1 now."),
            text(2, "rewrite", 95, "Replacement of 2 now."),
            text(3, "rewrite", 100, "Replacement of 3 now."),
        ],
    );
    f.finish_with(&key, 95);
    assert_eq!(f.receipt(&key, 1), "proposed");
    assert_eq!(f.receipt(&key, 2), "applied");
    assert_eq!(f.receipt(&key, 3), "applied");
    assert_eq!(f.row(1).content, "Memory text 1.");
    assert_eq!(f.row(2).content, "Replacement of 2 now.");
    assert_eq!(f.row(3).content, "Replacement of 3 now.");
    let proposals: Vec<Value> = f
        .list()
        .into_iter()
        .filter(|(kind, _)| kind == "proposal")
        .map(|(_, item)| item)
        .collect();
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0]["id"], 1);
    assert_eq!(proposals[0]["reason"], "confidence below 95");
}

#[test]
fn merge_graph_conflicts_do_not_depend_on_id_order() {
    for (a, b, c) in [(1, 2, 3), (3, 2, 1)] {
        for case in ["two-cycle", "three-cycle", "retire", "chain"] {
            let f = Fixture::new();
            f.memory(a, "swe:architecture", "A");
            f.memory(b, "swe:constraints", "B");
            f.memory(c, "swe:engineering-practice", "C");
            let mut votes = vec![into(a, b, 95)];
            match case {
                "two-cycle" => votes.push(into(b, a, 95)),
                "three-cycle" => votes.extend([into(b, c, 95), into(c, a, 95)]),
                "retire" => votes.push(verdict(b, "retire", 95)),
                "chain" => votes.push(into(b, c, 95)),
                _ => unreachable!(),
            }
            let key = f.start(62, &votes);
            f.finish(&key);
            for vote in votes {
                let id = vote["id"].as_i64().unwrap();
                let applied = case == "chain" && id == b;
                assert_eq!(
                    f.receipt(&key, id),
                    if applied { "applied" } else { "refused" },
                    "{case}/{id}"
                );
                assert_eq!(
                    f.row(id).status,
                    if applied { "archived" } else { "active" },
                    "{case}/{id}"
                );
                let list = f.list();
                assert_eq!(
                    list.iter()
                        .filter(
                            |(kind, item)| kind == if applied { "change" } else { "undecided" }
                                && item["id"] == id
                        )
                        .count(),
                    1
                );
            }
            assert_eq!(f.history_count(), if case == "chain" { 2 } else { 0 });
            if case == "chain" {
                assert_eq!(f.row(b).superseded_by_memory_id, Some(c));
                assert_eq!(f.row(c).content, "C");
                assert_eq!(f.row(c).category_id, "swe:engineering-practice");
            }
        }
    }
}

fn vector(f: &Fixture, id: i64) {
    f.execute("INSERT INTO memory_embeddings(memory_id,model_id,embedding) VALUES (?1,'fixture',X'0000803F')",[id]);
}

pub fn keeper_merge_preserves_survivor_and_the_source_can_be_restored(
    call_memory: fn(
        &mut rusqlite::Connection,
        &crate::memory_writes::Writer<'_>,
        &Value,
    ) -> Result<(), String>,
) {
    let f = Fixture::new();
    f.memory(1, "swe:architecture", "Source text");
    f.memory(2, "swe:constraints", "Survivor text");
    vector(&f, 2);
    f.execute(
        "UPDATE memories SET verified_at=123,shareable=1 WHERE id=2",
        [],
    );
    let key = f.start(63, &[into(1, 2, 95)]);
    f.finish(&key);
    assert_eq!(f.receipt(&key, 1), "applied");
    assert_eq!(f.row(2).content, "Survivor text");
    assert_eq!(f.row(2).category_id, "swe:constraints");
    assert_eq!(f.row(2).merged_from.as_deref(), Some("[1]"));
    assert_eq!(
        f.scalar::<i64>(
            "SELECT count(*) FROM memory_embeddings WHERE memory_id=2",
            []
        ),
        1
    );
    assert_eq!(
        f.scalar::<i64>("SELECT verified_at FROM memories WHERE id=2", []),
        123
    );
    assert_eq!(
        f.scalar::<i64>("SELECT shareable FROM memories WHERE id=2", []),
        1
    );
    assert_eq!(f.list()[0].1["archived_revision"], 2);
    assert_eq!(f.list()[0].1["into"], 2);
    f.db.with_connection(|conn| {
        call_memory(conn, &agent(), &json!({"action":"restore","ids":[1,2]}))
    })
    .unwrap();
    assert_eq!(f.row(1).status, "active");
    assert_eq!(f.row(1).revision, 3);
    assert_eq!(f.row(1).superseded_by_memory_id, None);
    assert_eq!(
        f.scalar::<i64>("SELECT count(*) FROM memory_successor_links", []),
        0
    );
    assert_eq!(f.row(2).merged_from.as_deref(), Some("[1]"));
}

/// On a computer that shares memories, the store raises the revision of a
/// memory that was already sent when it changes. The restore the daily list
/// offers must name the revision the archive really left, for a retired and
/// for a merged memory.
pub fn the_offered_restore_of_a_shared_memory_works_until_it_changes(
    call_memory: fn(
        &mut rusqlite::Connection,
        &crate::memory_writes::Writer<'_>,
        &Value,
    ) -> Result<(), String>,
) {
    for (run, merges) in [(81, false), (82, true)] {
        for changed in [false, true] {
            let f = Fixture::new();
            f.memory(1, "swe:architecture", "Source text");
            f.memory(2, "swe:constraints", "Survivor text");
            f.db.with_connection(|conn| mc_db::replica_writer::test_support::mark_sent(conn));
            let vote = if merges {
                into(1, 2, 95)
            } else {
                verdict(1, "retire", 95)
            };
            let key = f.start(run, &[vote]);
            f.finish(&key);
            assert_eq!(f.receipt(&key, 1), "applied");
            assert_eq!(f.row(1).status, "archived");
            assert_eq!(f.row(1).revision, 2, "one change, one new revision");
            assert_eq!(f.row(2).revision, if merges { 2 } else { 1 });
            let revision = f.list()[0].1["archived_revision"].as_i64().unwrap();
            let call = super::super::proposals::restore_call(1, revision);
            if changed {
                f.execute("UPDATE memories SET importance=10 WHERE id=1", []);
                f.execute("UPDATE memories SET revision=revision+1 WHERE id=1", []);
            }
            let answer =
                f.db.with_connection(|conn| call_memory(conn, &agent(), &call));
            if changed {
                assert!(answer
                    .unwrap_err()
                    .contains("the archived revision differs"));
                assert_eq!(f.row(1).status, "archived");
            } else {
                answer.unwrap();
                assert_eq!(f.row(1).status, "active");
            }
        }
    }
}

#[test]
fn same_day_survivor_and_already_retired_survivor_in_both_id_orders() {
    for (a, b) in [(1, 2), (2, 1)] {
        for merge_first in [true, false] {
            let f = Fixture::new();
            f.memory(a, "swe:architecture", "Source");
            f.memory(b, "swe:constraints", "Survivor");
            let merged = into(a, b, 95);
            let retired = verdict(b, "retire", 95);
            let [first, second] = if merge_first {
                [merged, retired]
            } else {
                [retired, merged]
            };
            let key = f.start(64, &[first]);
            f.finish(&key);
            let key = f.start(65, &[second]);
            if !merge_first {
                // A later search cannot serve the now-archived survivor.
                f.execute(
                    "DELETE FROM keeper_session_memories WHERE run_id='65' AND memory_id=?1",
                    [b],
                );
            }
            f.finish(&key);
            if merge_first {
                assert_eq!(f.receipt(&key, b), "proposed");
                assert_eq!(f.row(a).status, "archived");
                assert_eq!(f.row(b).status, "active");
                assert_eq!(
                    f.list()[1].1["reason"],
                    "memory already survived a merge today"
                );
            } else {
                assert_eq!(f.receipt(&key, a), "refused");
                assert_eq!(f.row(a).status, "active");
                assert_eq!(f.row(b).status, "archived");
                assert_eq!(
                    f.scalar::<String>(
                        "SELECT next_look_date FROM keeper_memory_state WHERE memory_id=?1",
                        [a]
                    ),
                    today().to_string()
                );
            }
        }
    }
}

fn accept(f: &Fixture, proposal: i64) {
    // Exercise the common accept write, not the later tool dispatcher.
    atomic(&f.db, |tx| {
        let (payload, evidence, revision, survivor_revision): (String,String,i64,Option<i64>) = tx.query_row(
            "SELECT payload_json,evidence_json,memory_revision,survivor_revision FROM keeper_proposals WHERE proposal_id=?1 AND status='open'",
            [proposal], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
        ).unwrap();
        let v: Verdict = serde_json::from_str(&payload).unwrap();
        assert_eq!(get_memory(tx,v.id).unwrap().unwrap().revision,revision);
        if let Some(target) = v.into {
            assert_eq!(Some(get_memory(tx,target).unwrap().unwrap().revision),survivor_revision);
        }
        tx.execute("UPDATE keeper_proposals SET status='accepted' WHERE proposal_id=?1",[proposal]).unwrap();
        assert!(write_change(tx, Change {
            verdict:&v, key:&format!("accepted:{proposal}"),project:PROJECT,
            evidence:serde_json::from_str(&evidence).unwrap(), today:today(),now:NOW,writer:Writer::Accept,
        }).unwrap().is_some());
        Ok(())
    }).unwrap();
}

#[test]
fn accepting_merge_text_replaces_the_survivors_text_and_vector() {
    let f = Fixture::new();
    f.memory(1, "swe:architecture", "Source");
    f.memory(2, "swe:constraints", "Survivor");
    vector(&f, 2);
    let mut vote = into(1, 2, 95);
    vote["new_text"] = json!("Change survivor text");
    let key = f.start(66, &[vote]);
    f.finish(&key);
    assert_eq!(f.receipt(&key, 1), "proposed");
    assert_eq!(f.history_count(), 0);
    accept(&f, 1);
    assert_eq!(f.row(1).superseded_by_memory_id, Some(2));
    assert_eq!(f.row(2).content, "Change survivor text");
    assert_eq!(
        f.scalar::<i64>("SELECT count(*) FROM memory_embeddings", []),
        0
    );
    assert_eq!(f.history_count(), 2);
}

/// Another computer saved memory `shown` as well: memory 3 is hidden behind it.
fn hide_copy_behind(f: &Fixture, shown: i64) {
    f.memory(3, "swe:naming", "Copy");
    f.execute(
        "UPDATE memories SET (status, superseded_by_memory_id, category, origin_category, content,
                              normalized_hash) =
             (SELECT 'archived', id, category, origin_category, content, normalized_hash
                FROM memories WHERE id=?1) WHERE id=3",
        [shown],
    );
    f.execute(
        "INSERT INTO replica_derived(local_id,survivor,status) VALUES (3,?1,'active')",
        [shown],
    );
}

#[test]
fn an_accepted_change_takes_hidden_copies_along_but_the_keepers_own_does_not() {
    let with_text = |mut vote: Value| {
        vote["new_text"] = json!("New text");
        vote
    };
    // The memory with a hidden copy, and where that copy then leads.
    for (vote, shown, leads_to) in [
        (text(2, "rewrite", 95, "New text"), 2, Some(2)),
        (with_text(into(1, 2, 95)), 2, Some(2)),
        (into(1, 2, 95), 1, None),
        (verdict(1, "retire", 95), 1, None),
    ] {
        for accepted in [true, false] {
            let f = Fixture::new();
            f.memory(1, "swe:architecture", "Source");
            f.memory(2, "swe:constraints", "Shown text");
            hide_copy_behind(&f, shown);
            let v: Verdict = serde_json::from_value(vote.clone()).unwrap();
            atomic(&f.db, |tx| {
                let change = Change {
                    verdict: &v,
                    key: "one-change",
                    project: PROJECT,
                    evidence: json!({}),
                    today: today(),
                    now: NOW,
                    writer: if accepted {
                        Writer::Accept
                    } else {
                        Writer::Keeper
                    },
                };
                assert!(write_change(tx, change).unwrap().is_some());
                Ok(())
            })
            .unwrap();
            assert_eq!(f.row(shown).revision, 2, "one change, one new revision");
            // As long as it only counts as hidden, the copy comes up again.
            assert_eq!(
                f.scalar::<i64>("SELECT count(*) FROM replica_derived", []),
                i64::from(!accepted),
                "{vote}, accepted {accepted}"
            );
            if accepted {
                assert_eq!(f.row(3).status, "archived");
                assert_eq!(f.row(3).superseded_by_memory_id, leads_to, "{vote}");
            }
        }
    }
}

#[test]
fn fan_in_is_atomic_and_its_proposals_record_post_group_revisions() {
    for (a, b, c) in [(1, 2, 3), (3, 2, 1)] {
        for mode in ["all", "accept_merge", "accept_rewrite"] {
            let mixed = mode != "all";
            let f = Fixture::new();
            f.memory(a, "swe:architecture", "Source A");
            f.memory(b, "swe:constraints", "Old survivor text");
            f.memory(c, "swe:architecture", "Source C");
            let key = f.start(
                67,
                &[
                    into(a, b, 95),
                    into(c, b, if mixed { 89 } else { 95 }),
                    text(
                        b,
                        "rewrite",
                        if mixed { 85 } else { 95 },
                        "New survivor text",
                    ),
                ],
            );
            assert_eq!(
                finish(&f.db, &key, policy(&|_| true), |ids, side| {
                    assert_eq!(ids[0], b);
                    if side == Boundary::AfterCommit {
                        Err("crash".into())
                    } else {
                        Ok(())
                    }
                }),
                Err("crash".into())
            );
            let f = f.reopen();
            f.finish(&key);
            assert_eq!(f.receipt(&key, a), "applied");
            assert_eq!(f.row(a).superseded_by_memory_id, Some(b));
            assert_eq!(f.list().len(), 3);
            if mixed {
                assert_eq!(f.row(b).revision, 2);
                assert_eq!(f.history_count(), 2);
                for id in [b, c] {
                    assert_eq!(f.receipt(&key, id), "proposed");
                }
                let id = if mode == "accept_merge" { c } else { b };
                let proposal = f.scalar(
                    "SELECT proposal_id FROM keeper_proposals WHERE memory_id=?1",
                    [id],
                );
                accept(&f, proposal);
                assert_eq!(
                    f.scalar::<i64>(
                        "SELECT count(*) FROM keeper_proposals WHERE status='superseded'",
                        []
                    ),
                    1
                );
                assert_eq!(
                    f.scalar::<i64>(
                        "SELECT count(*) FROM keeper_proposals WHERE status='accepted'",
                        []
                    ),
                    1
                );
            } else {
                for id in [b, c] {
                    assert_eq!(f.receipt(&key, id), "applied");
                }
                assert_eq!(f.row(c).superseded_by_memory_id, Some(b));
                assert_eq!(f.row(b).revision, 4);
                assert_eq!(f.row(b).content, "New survivor text");
                assert_eq!(f.history_count(), 5);
                assert_eq!(
                    f.scalar::<i64>(
                        "SELECT count(*) FROM memory_history WHERE memory_id=?1",
                        [b]
                    ),
                    3
                );
            }
        }
    }
}

fn agent() -> crate::memory_writes::Writer<'static> {
    crate::memory_writes::Writer {
        harness: "broca",
        session: "keeper-fixture",
        project: PROJECT,
        authority: None,
        line: None,
    }
}

fn owner() -> OwnerRef {
    OwnerRef {
        level: "project".into(),
        owner_id: PROJECT.into(),
    }
}

fn person_edit(f: &Fixture, id: i64) {
    let revision = f.row(id).revision;
    f.db.with_connection(|conn| {
        person::edit(
            conn,
            &owner(),
            Target { id, revision },
            &Edit {
                content: Some(format!("Person edits {id}")),
                ..Edit::default()
            },
        )
    })
    .unwrap();
}

#[test]
fn protection_wins_over_stale_and_repeatable_refusals_defer_the_source() {
    let f = Fixture::new();
    for (id, category) in [
        (1, "swe:architecture"),
        (2, "swe:architecture"),
        (3, "swe:architecture"),
        (4, "swe:architecture"),
        (5, "base:preferences"),
        (6, "swe:architecture"),
    ] {
        f.memory(id, category, &format!("Memory {id}"));
    }
    let key = f.start(
        68,
        &[
            verdict(1, "retire", 95),
            into(2, 3, 95),
            into(4, 5, 95),
            verdict(6, "retire", 95),
        ],
    );
    person_edit(&f, 1);
    person_edit(&f, 3);
    f.execute("UPDATE memories SET revision=revision+1 WHERE id=6", []);
    f.finish(&key);
    for (id, reason) in [
        (1, "protected"),
        (2, "protected survivor"),
        (4, "survivor is outside the keeper's project categories"),
        (6, "no longer active at the observed revision"),
    ] {
        assert_eq!(f.receipt(&key, id), "refused");
        assert!(f.list().iter().any(|(section, item)| section == "undecided"
            && item["id"] == id
            && item["reason"] == reason));
        assert_eq!(f.row(id).status, "active");
    }
    for id in [2, 4] {
        assert_eq!(
            f.scalar::<String>(
                "SELECT next_look_date FROM keeper_memory_state WHERE memory_id=?1",
                [id]
            ),
            today().checked_add_days(Days::new(14)).unwrap().to_string()
        );
        assert_eq!(
            f.scalar::<i64>(
                "SELECT last_revision FROM keeper_memory_state WHERE memory_id=?1",
                [id]
            ),
            f.row(id).revision
        );
    }
}

#[test]
fn changed_conflicting_or_unseen_survivor_never_uses_final_revision_as_observation() {
    for case in ["edited", "conflicting", "unseen"] {
        let f = Fixture::new();
        f.memory(1, "swe:architecture", "Source");
        f.memory(2, "swe:architecture", "Search returned this survivor");
        let key = f.start(69, &[into(1, 2, 95)]);
        if case == "unseen" {
            f.execute("DELETE FROM keeper_session_memories WHERE memory_id=2", []);
        } else {
            f.execute("UPDATE memories SET revision=revision+1 WHERE id=2", []);
            if case == "conflicting" {
                atomic(&f.db, |tx| record_revision(tx, &key, 2, 2)).unwrap();
                // Even if the row again matches the first observation, the
                // two conflicting observations cannot support an apply.
                f.execute("UPDATE memories SET revision=1 WHERE id=2", []);
            }
        }
        f.finish(&key);
        assert_eq!(f.receipt(&key, 1), "refused", "{case}");
        assert_eq!(f.row(1).status, "active");
        assert_eq!(f.history_count(), 0);
    }
}

#[test]
fn proposal_only_text_and_live_line_rules_do_not_hide_hard_errors() {
    let f = Fixture::new();
    git(&f.folder, &["branch", "release"]);
    // A configured live branch with its own tip, but no worktree at that tip.
    std::fs::write(f.folder.join("proof.txt"), "Second tip\n").unwrap();
    git(&f.folder, &["commit", "-am", "second tip"]);
    for id in 1..=8 {
        let (category, text) = match id {
            3 => (
                "swe:project-rules",
                "Always review the active migration plans before editing files.".to_owned(),
            ),
            _ => (
                "swe:architecture",
                format!("Long original memory text number {id}"),
            ),
        };
        f.memory(id, category, &text);
    }
    f.execute(
        "UPDATE memories SET source_branch='main' WHERE id IN (1,2,3,6,7,8)",
        [],
    );
    f.execute("UPDATE memories SET source_branch='release' WHERE id=5", []);
    let key = f.start(
        70,
        &[
            text(1, "rewrite", 95, "Tiny"),
            text(2, "shorten", 95, "Short"),
            text(
                3,
                "rewrite",
                95,
                "The migration runs only when this project starts.",
            ),
            verdict(4, "retire", 95),
            verdict(5, "retire", 95),
            text(6, "shorten", 95, "\u{feff} "),
            text(7, "rewrite", 95, "Long original memory text number 8"),
            text(8, "rewrite", 95, &"Æ".repeat(20_001)),
        ],
    );
    session(
        &f.db,
        &key,
        Policy {
            branches: &["release".into()],
            ..policy(&|_| true)
        },
    )
    .unwrap();
    for (id, status) in [
        (1, "proposed"),
        (2, "applied"),
        (3, "proposed"),
        (4, "proposed"),
        (5, "proposed"),
        (6, "refused"),
        (7, "refused"),
        (8, "refused"),
    ] {
        assert_eq!(f.receipt(&key, id), status, "{id}");
    }
}

#[test]
fn a_new_text_for_a_project_rule_is_a_proposal_in_every_language() {
    let texts = [
        "Always review the active migration plans before editing files.",
        "提交之前必须先运行全部测试，并且不要修改数据库迁移文件。",
        "Vor jedem Release laufen alle Tests, auch die langsamen.",
        "Releases go out on Tuesdays, after the nightly build.",
    ];
    let f = Fixture::new();
    let mut verdicts = Vec::new();
    for (index, content) in texts.iter().enumerate() {
        let id = 2 * index as i64 + 1;
        f.memory(id, "swe:project-rules", content);
        f.memory(id + 1, "swe:architecture", content);
        for id in [id, id + 1] {
            let kind = if index % 2 == 0 { "rewrite" } else { "shorten" };
            verdicts.push(text(id, kind, 100, &format!("{content} (reworded)")));
        }
    }
    f.memory(9, "swe:project-rules", "A rule that nothing needs any more");
    verdicts.push(verdict(9, "retire", 100));
    let key = f.start(91, &verdicts);
    f.finish(&key);
    for (index, content) in texts.iter().enumerate() {
        let id = 2 * index as i64 + 1;
        assert_eq!(f.receipt(&key, id), "proposed", "{content}");
        assert_eq!(f.row(id).content, *content);
        assert_eq!(f.receipt(&key, id + 1), "applied", "{content}");
    }
    assert_eq!(f.receipt(&key, 9), "applied", "only new texts are held");
    assert!(f
        .list()
        .iter()
        .filter(|(kind, _)| kind == "proposal")
        .all(|(_, item)| item["reason"] == "new text for a project rule"));
}

#[test]
fn every_write_check_takes_the_categories_of_the_projects_own_pack() {
    let pack = crate::memory_profile::desk_tests::desk_with_keeper();
    let categories = gate::categories(&pack);
    let f = Fixture::new();
    for (id, category) in [
        (1, "test.desk:places"),
        (2, "test.desk:people"),
        (3, "test.desk:places"),
        (4, "test.desk:people"),
    ] {
        f.memory(id, category, &format!("Desk memory number {id}"));
    }
    let key = f.start(
        90,
        &[
            verdict(1, "retire", 95),
            verdict(2, "retire", 95),
            into(3, 4, 95),
        ],
    );
    session(
        &f.db,
        &key,
        Policy {
            reader: &Reader::for_profile(&pack),
            categories: &categories,
            ..policy(&|_| true)
        },
    )
    .unwrap();
    assert_eq!(f.receipt(&key, 1), "applied");
    assert_eq!(f.receipt(&key, 2), "refused");
    assert_eq!(f.receipt(&key, 3), "refused");
    let reasons: Vec<_> = f
        .list()
        .into_iter()
        .filter(|(kind, _)| kind == "undecided")
        .map(|(_, item)| item["reason"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        reasons,
        [
            Refusal::Stale.reason(),
            Refusal::IneligibleSurvivor.reason()
        ]
    );
    // The keeper keeps no state on a memory that isn't its own to judge.
    assert_eq!(
        f.scalar::<i64>(
            "SELECT count(*) FROM keeper_memory_state WHERE memory_id=2",
            []
        ),
        0
    );
}

#[test]
fn earlier_open_survivor_proposal_is_not_superseded_by_keeper_merge() {
    let f = Fixture::new();
    f.memory(1, "swe:architecture", "Source");
    f.memory(2, "swe:architecture", "Survivor");
    let key = f.start(71, &[text(2, "rewrite", 89, "Text proposed earlier")]);
    f.finish(&key);
    let key = f.start(72, &[into(1, 2, 95)]);
    f.finish(&key);
    assert_eq!(f.receipt(&key, 1), "proposed");
    assert_eq!(
        f.scalar::<i64>(
            "SELECT count(*) FROM keeper_proposals WHERE status='open'",
            []
        ),
        2
    );
    assert_eq!(
        f.scalar::<String>(
            "SELECT status FROM keeper_proposals WHERE proposal_id=1",
            []
        ),
        "open"
    );
    assert_eq!(f.row(1).status, "active");
}

#[test]
fn unrecordable_group_refusal_is_atomic_on_either_side_of_commit() {
    for grouped in [false, true] {
        for boundary in [Boundary::BeforeCommit, Boundary::AfterCommit] {
            let f = Fixture::new();
            f.memory(1, "swe:architecture", "Source");
            f.memory(2, "swe:architecture", "Survivor");
            let votes = if grouped {
                vec![into(1, 2, 95), text(2, "rewrite", 95, "Changed survivor")]
            } else {
                vec![verdict(1, "retire", 95)]
            };
            let key = f.start(73, &votes);
            // Make the source's after-snapshot unrecordable. In the group
            // case, the survivor's earlier rewrite must also roll back.
            f.execute("CREATE TRIGGER break_snapshot AFTER UPDATE OF status ON memories WHEN NEW.id=1 AND NEW.status='archived'
                BEGIN UPDATE memories SET shareable=2 WHERE id=1; END", []);
            let before = [f.row(1), f.row(2)];
            assert_eq!(
                finish(&f.db, &key, policy(&|_| true), |_, side| {
                    if side == boundary {
                        Err("crash".into())
                    } else {
                        Ok(())
                    }
                }),
                Err("crash".into())
            );
            assert_eq!(
                f.list().len(),
                usize::from(boundary == Boundary::AfterCommit)
            );
            assert_eq!([f.row(1), f.row(2)], before);
            assert_eq!(f.history_count(), 0);
            let f = f.reopen();
            f.finish(&key);
            assert_eq!([f.row(1), f.row(2)], before);
            assert_eq!(f.history_count(), 0);
            assert_eq!(
                f.scalar::<i64>("SELECT count(*) FROM memory_journal", []),
                0
            );
            assert_eq!(f.receipt(&key, 1), "refused");
            assert_eq!(f.list().len(), 1);
            assert_eq!(f.list()[0].1["reason"], "unrecordable");
            if grouped {
                assert_eq!(f.receipt(&key, 2), "refused");
                assert_eq!(f.list()[0].1["ids"], json!([2, 1]));
            }
            assert_eq!(
                f.scalar::<String>(
                    "SELECT next_look_date FROM keeper_memory_state WHERE memory_id=1",
                    []
                ),
                today().checked_add_days(Days::new(14)).unwrap().to_string()
            );
        }
    }
}

fn watch(f: &Fixture, key: &Key, change_before_submit: bool) {
    let lines = Lines::discover(&f.folder, &[]).unwrap();
    let mirror =
        super::super::mirror::Mirror::refresh_under(f.root.path(), PROJECT, &lines.shown).unwrap();
    if change_before_submit {
        std::fs::write(f.folder.join("proof.txt"), "changed since refresh\n").unwrap();
    }
    let watched = mirror.watch(&lines.shown, "main/proof.txt:1").unwrap();
    f.execute(
        "UPDATE keeper_verdicts SET watched_files_json=?2 WHERE run_id=?1",
        params![key.run, json!([watched]).to_string()],
    );
}

#[test]
fn restart_from_stored_folder_finalizes_file_evidence_exactly_once() {
    for boundary in [Boundary::BeforeCommit, Boundary::AfterCommit] {
        let f = Fixture::new();
        f.memory(1, "swe:architecture", "Source");
        let key = f.start(74, &[verdict(1, "retire", 95)]);
        watch(&f, &key, false);
        assert_eq!(
            finish(&f.db, &key, policy(&|_| true), |_, side| {
                if side == boundary {
                    Err("crash".into())
                } else {
                    Ok(())
                }
            }),
            Err("crash".into())
        );
        assert_eq!(
            f.history_count(),
            i64::from(boundary == Boundary::AfterCommit)
        );
        let f = f.reopen();
        let stored = recover_started(&f.db).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].key, key);
        f.finish(&stored[0].key);
        assert_eq!(f.history_count(), 1);
        assert_eq!(f.row(1).revision, 2);
        assert_eq!(f.receipt(&key, 1), "applied");
        assert_eq!(f.list().len(), 1);
        assert!(recover_started(&f.db).unwrap().is_empty());
    }
}

#[test]
fn changed_evidence_or_removed_project_folder_preserves_class_three_evidence() {
    for (removed, change_before_submit) in [(false, false), (true, false), (false, true)] {
        let f = Fixture::new();
        f.memory(1, "swe:architecture", "Source");
        let key = f.start(75, &[verdict(1, "retire", 95)]);
        watch(&f, &key, change_before_submit);
        if removed {
            std::fs::remove_dir_all(&f.folder).unwrap();
        } else if !change_before_submit {
            std::fs::write(f.folder.join("proof.txt"), "changed evidence\n").unwrap();
        }
        let f = f.reopen();
        f.finish(&key);
        assert_eq!(f.receipt(&key, 1), "refused");
        assert_eq!(f.row(1).status, "active");
        let watched: Vec<WatchedFile> = serde_json::from_str(&f.scalar::<String>(
            "SELECT watched_files_json FROM keeper_memory_state WHERE memory_id=1",
            [],
        ))
        .unwrap();
        assert_eq!(watched.len(), 1);
        let lines = Lines::discover(&f.folder, &[]).ok();
        assert!(!gate::watched_unchanged(&watched, lines.as_ref()));
        assert_eq!(
            f.list()[0].1["reason"],
            "watched file changed or is missing"
        );
    }
}

#[test]
fn disabling_project_preserves_committed_items_and_closes_remaining_work() {
    for case in ["normal", "between_groups", "recovery"] {
        let f = Fixture::new();
        for id in 1..=3 {
            f.memory(id, "swe:architecture", &format!("Memory {id}"));
        }
        let key = f.start(76, &[verdict(1, "retire", 95), verdict(2, "retire", 95)]);
        f.execute(
            "INSERT INTO keeper_sessions(run_id,session_index) VALUES ('76',1)",
            [],
        );
        f.execute("INSERT INTO keeper_session_memories(run_id,session_index,memory_id,position,reserved) VALUES ('76',1,3,0,1)",[]);
        let f = if case == "recovery" { f.reopen() } else { f };
        let listed = Cell::new(case == "between_groups");
        finish(
            &f.db,
            &key,
            policy(&|project| {
                assert_eq!(project, PROJECT);
                listed.get()
            }),
            |_, side| {
                if side == Boundary::AfterCommit {
                    listed.set(false);
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(f.row(2).status, "active");
        assert_eq!(f.row(3).status, "active");
        assert_eq!(
            f.scalar::<i64>(
                "SELECT count(*) FROM keeper_sessions WHERE status='closed'",
                []
            ),
            2
        );
        assert_eq!(
            f.scalar::<i64>(
                "SELECT count(*) FROM keeper_session_memories WHERE reserved=1",
                []
            ),
            0
        );
        let committed = usize::from(case == "between_groups");
        assert_eq!(f.list().len(), committed);
        assert_eq!(
            f.scalar::<i64>("SELECT count(*) FROM keeper_verdicts", []),
            committed as i64
        );
        assert_eq!(
            f.scalar::<i64>("SELECT count(*) FROM keeper_receipts", []),
            committed as i64
        );
        if committed > 0 {
            assert_eq!(f.receipt(&key, 1), "applied");
            assert_eq!(f.list()[0].1["id"], 1);
            assert_eq!(
                f.scalar::<i64>(
                    "SELECT count(*) FROM keeper_list_items WHERE list_date IS NULL",
                    []
                ),
                1
            );
        }
    }
}

pub fn real_agent_and_apps_undos_force_the_same_kind_to_proposal_without_protection(
    call_memory: fn(
        &mut rusqlite::Connection,
        &crate::memory_writes::Writer<'_>,
        &Value,
    ) -> Result<(), String>,
) {
    for method in ["agent_restore", "single", "run"] {
        let f = Fixture::new();
        f.memory(1, "swe:architecture", "Source");
        let first = f.start(77, &[verdict(1, "retire", 95)]);
        f.finish(&first);
        assert_eq!(f.receipt(&first, 1), "applied");
        f.db.with_connection(|conn| match method {
            "agent_restore" => {
                call_memory(conn, &agent(), &json!({"action":"restore","ids":[1]})).unwrap();
            }
            "single" => {
                let entry = person::entry(conn, 1, 2).unwrap().unwrap();
                person::undo(conn, &owner(), Target { id: 1, revision: 2 }, &entry).unwrap();
            }
            "run" => {
                let plan = person::plan_run_undo(conn, &owner(), 77).unwrap();
                person::undo_run(conn, &owner(), 77, &plan).unwrap();
            }
            _ => unreachable!(),
        });
        let key = f.start(78, &[verdict(1, "retire", 95)]);
        f.finish(&key);
        assert_eq!(f.row(1).status, "active");
        assert_eq!(f.receipt(&key, 1), "proposed", "{method}");
    }
}

pub fn keeper_written_text_and_agent_text_restoration_are_not_rewritten_autonomously(
    call_memory: fn(
        &mut rusqlite::Connection,
        &crate::memory_writes::Writer<'_>,
        &Value,
    ) -> Result<(), String>,
) {
    for restored in [false, true] {
        let f = Fixture::new();
        f.memory(1, "swe:architecture", "Source memory text");
        let key = f.start(79, &[text(1, "rewrite", 95, "First updated text")]);
        f.finish(&key);
        assert_eq!(f.receipt(&key, 1), "applied");
        if restored {
            f.db.with_connection(|conn| {
                call_memory(
                    conn,
                    &agent(),
                    &json!({
                        "action":"update","ids":[1],"content":"Source memory text",
                    }),
                )
            })
            .unwrap();
        }
        let key = f.start(80, &[text(1, "rewrite", 95, "Second updated text")]);
        f.finish(&key);
        assert_eq!(f.receipt(&key, 1), "proposed");
        assert_ne!(f.row(1).content, "Second updated text");
    }
}

#[test]
fn expiry_restores_prior_value_without_clobbering_an_independent_edit() {
    let f = Fixture::new();
    f.memory(1, "swe:architecture", "A memory with independent expiry");
    let original = NOW + 100_000_000;
    f.execute("UPDATE memories SET expires_at=?1 WHERE id=1", [original]);
    let next = today().succ_opt().unwrap();
    let expiry = || f.scalar::<i64>("SELECT expires_at FROM memories WHERE id=1", []);
    for (run, value, dated) in [
        (81, original, true),
        (82, original, false),
        (83, original, false),
        (84, original, true),
        (85, original + 100_000_000, false),
        (86, original + 100_000_000, true),
        (87, original + 100_000_000, false),
    ] {
        if run == 85 {
            f.execute(
                "UPDATE memories SET expires_at=?1,revision=revision+1 WHERE id=1",
                [value],
            );
        }
        let key = f.start(run, &[end(1, 95, dated.then_some(next))]);
        f.finish(&key);
        assert_eq!(f.receipt(&key, 1), "applied");
        assert_eq!(
            expiry(),
            if dated {
                end_of_date_ms(&next.to_string()).unwrap()
            } else {
                value
            }
        );
        let stored = metadata(f.row(1).metadata_json.as_deref());
        assert_eq!(stored.contains_key(PRIOR_EXPIRY), dated);
        assert_eq!(stored["until"]["condition"], "Next release is shipped");
        assert_eq!(
            stored["until"].get("date"),
            dated.then(|| json!(next.to_string())).as_ref()
        );
    }
}
