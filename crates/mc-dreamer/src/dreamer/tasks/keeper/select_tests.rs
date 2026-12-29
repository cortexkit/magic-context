use std::fs;

use chrono::{Days, TimeZone};
use serde_json::{json, Value};

use super::*;
use crate::dreamer::checkout::{run_git_within, GIT_TIMEOUT};
use crate::dreamer::tasks::keeper::{finalize, lines::Line, mirror::Mirror};
use crate::memory_writes::{get_memory, normalized_hash};

const PROJECT: &str = "keeper-selection-test";

fn day(n: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, n).unwrap()
}

fn noon(date: NaiveDate) -> i64 {
    chrono::Local
        .from_local_datetime(&date.and_hms_opt(12, 0, 0).unwrap())
        .unwrap()
        .timestamp_millis()
}

struct Fixture {
    db: ContextDb,
    dir: tempfile::TempDir,
    reader: Reader,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        Self {
            db,
            dir,
            reader: Reader::for_profile(&crate::memory_profile::bundled_swe().unwrap()),
        }
    }

    fn sql(&self, sql: &str, values: impl rusqlite::Params) {
        self.db
            .with_connection(|conn| conn.execute(sql, values))
            .unwrap();
    }

    fn memory(&self, id: i64, created: i64) {
        let text = format!("Project memory {id} uses a branch alias");
        self.sql("INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
                   source_type,created_at,updated_at,first_seen_at,last_seen_at)
                 VALUES (?1,'project',?2,'swe:engineering-practice','ENGINEERING_PRACTICE',?3,?4,'historian',?5,?5,?5,?5)",
                 params![id, PROJECT, text, normalized_hash(&text), created]);
    }

    fn state(
        &self,
        id: i64,
        verdict: &str,
        revision: i64,
        due: NaiveDate,
        watches: &[WatchedFile],
    ) {
        self.sql("INSERT INTO keeper_memory_state(memory_id,project_id,last_verdict,last_revision,next_look_date,interval_days,watched_files_json)
                  VALUES (?1,?2,?3,?4,?5,14,?6)",
                 params![id, PROJECT, verdict, revision, due.to_string(), json!(watches).to_string()]);
    }

    /// Somebody other than the keeper rewrote the memory's text.
    fn rewritten(&self, id: i64) {
        self.sql(
            "INSERT INTO memory_history(memory_id,revision,previous_text,after_text,applied_at,reason,
                 evidence_json,source_ids_json,decision_key)
             SELECT id,revision,'An earlier text',content,1,'test','[]','[]','test:'||id FROM memories WHERE id=?1",
            [id],
        );
        self.sql("UPDATE memories SET revision=revision+1 WHERE id=?1", [id]);
    }

    fn lines(&self) -> Lines {
        Lines {
            live: vec![],
            shown: vec![Line {
                name: "main".into(),
                worktree: self.dir.path().into(),
                commit: "fixture".into(),
            }],
        }
    }

    fn night<'a>(&'a self, run: &'a str, date: NaiveDate, lines: &'a Lines) -> Night<'a> {
        Night {
            reader: &self.reader,
            categories: gate::coding_categories(),
            run,
            project: PROJECT,
            folder: self.dir.path(),
            date,
            now: noon(date),
            lines,
        }
    }

    fn ranked(&self, date: NaiveDate, lines: &Lines) -> Vec<i64> {
        ranked(&self.db, &self.night("unused", date, lines)).unwrap()
    }
}

#[test]
fn the_keeper_does_not_plan_candidates_for_the_summary_only_key() {
    use crate::memory_levels::SUMMARY_ONLY_STAGE_KEY;
    let f = Fixture::new();
    let lines = f.lines();
    let mut night = f.night("check-scope", day(10), &lines);
    f.memory(1, noon(day(1)));
    f.sql(
        "UPDATE memories SET owner_id = ?1 WHERE id = 1",
        [SUMMARY_ONLY_STAGE_KEY],
    );
    night.project = SUMMARY_ONLY_STAGE_KEY;
    assert!(plan(&f.db, &night, vec![1]).unwrap().is_empty());
    f.sql("UPDATE memories SET owner_id = ?1 WHERE id = 1", [PROJECT]);
    night.project = PROJECT;
    assert_eq!(plan(&f.db, &night, vec![1]).unwrap().len(), 1);
}

#[test]
fn all_five_classes_order_contiguously_and_exclusions_do_not_use_slots() {
    let f = Fixture::new();
    for (id, created) in [
        (1, 50),
        (2, 50),
        (3, 10),
        (4, 1),
        (5, 1),
        (6, 50),
        (7, 100),
        (8, 1),
        (9, 1),
        (10, 1),
        (11, 1),
        (12, 1),
        (13, 1),
        (14, 1),
        (15, 1),
        (16, 1),
        (17, 1),
        (18, 1),
    ] {
        f.memory(id, created);
    }
    f.state(4, "keep", 1, day(30), &[]);
    f.state(
        5,
        "keep",
        1,
        day(30),
        &[WatchedFile {
            line: "main".into(),
            path: "missing".into(),
            sha256: "old".into(),
        }],
    );
    f.state(6, "shorten", 1, day(30), &[]);
    f.state(7, "keep", 1, day(8), &[]);
    f.state(8, "keep", 1, day(9), &[]);
    f.state(17, "keep", 0, day(30), &[]);
    f.rewritten(4);
    // Other nightly tasks and memory sharing raise a revision over the same text.
    f.state(18, "keep", 1, day(30), &[]);
    f.sql(
        "UPDATE memories SET revision=2,importance=90 WHERE id=18",
        [],
    );
    f.sql("UPDATE memories SET safety_critical=1 WHERE id=9", []);
    f.sql(
        "UPDATE memories SET category='base:constraints' WHERE id=10",
        [],
    );
    f.sql(
        "UPDATE memories SET level='workspace',owner_id='work' WHERE id=11",
        [],
    );
    f.sql("UPDATE memories SET status='archived' WHERE id=12", []);
    f.sql(
        "UPDATE memories SET expires_at=?1 WHERE id=13",
        [noon(day(10))],
    );
    f.sql("INSERT INTO keeper_proposals(project_id,memory_id,memory_revision,verdict_kind,payload_json,evidence_json)
           VALUES (?1,14,1,'rewrite','{}','[]')", [PROJECT]);
    f.state(15, "keep", 1, day(30), &[]);
    f.sql(
        "UPDATE keeper_memory_state SET too_large_revision=1,last_verdict=NULL WHERE memory_id=15",
        [],
    );
    session::reserve(&f.db, "reserved", PROJECT, f.dir.path(), day(10), [16]).unwrap();
    let lines = f.lines();
    let plans = choose_and_plan(&f.db, &f.night("ordered", day(10), &lines)).unwrap();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].ids, [3, 1, 2, 4, 17, 5, 6, 7, 8]);
    f.sql("UPDATE memories SET source_type='person' WHERE id=1", []);
    let remaining =
        f.db.with_connection(|conn| {
            eligible_ids(
                conn,
                PROJECT,
                noon(day(10)),
                &plans[0].ids,
                gate::coding_categories(),
                &f.reader,
            )
        })
        .unwrap();
    assert_eq!(remaining, HashSet::from([3, 2, 4, 17, 5, 6, 7, 8]));
    f.rewritten(15);
    assert_eq!(f.ranked(day(10), &lines), [15]);
}

#[test]
fn the_selection_takes_the_categories_of_the_projects_own_pack() {
    use crate::memory_profile::desk_tests;
    let f = Fixture::new();
    for (id, category) in [
        (1, "swe:architecture"),
        (2, "test.desk:places"),
        (3, "test.desk:people"),
    ] {
        f.memory(id, 1);
        f.sql(
            "UPDATE memories SET category=?2 WHERE id=?1",
            params![id, category],
        );
    }
    let lines = f.lines();
    for (pack, chosen) in [
        (crate::memory_profile::bundled_swe().unwrap(), vec![1]),
        (desk_tests::desk_with_keeper(), vec![2]),
        // Without a keeper task there is no review.
        (desk_tests::desk(), vec![]),
    ] {
        let (reader, categories) = (Reader::for_profile(&pack), gate::categories(&pack));
        let night = Night {
            reader: &reader,
            categories: &categories,
            ..f.night("pack", day(10), &lines)
        };
        assert_eq!(ranked(&f.db, &night).unwrap(), chosen, "{}", pack.name);
        // The recheck just before a session shows its memories.
        let shown =
            f.db.with_connection(|conn| {
                eligible_ids(
                    conn,
                    PROJECT,
                    noon(day(10)),
                    &[1, 2, 3],
                    &categories,
                    &reader,
                )
            })
            .unwrap();
        assert_eq!(shown, HashSet::from_iter(chosen), "{}", pack.name);
    }
}

#[test]
fn only_a_text_that_somebody_else_wrote_makes_a_memory_due_early() {
    let f = Fixture::new();
    f.memory(1, 1);
    f.state(1, "keep", 1, day(30), &[]);
    let write = |writer, key: &str, verdict: Value| {
        f.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            let verdict = serde_json::from_value(verdict).unwrap();
            finalize::write_change(
                &tx,
                finalize::Change {
                    verdict: &verdict,
                    key,
                    project: PROJECT,
                    evidence: json!({}),
                    today: day(10),
                    now: noon(day(10)),
                    writer,
                },
            )
            .unwrap()
            .unwrap();
            tx.commit().unwrap();
        });
    };
    let end =
        || json!({"id":1,"verdict":"end","confidence":95,"note":"temporary","until":"Upgrade"});
    let rewrite = |text: &str| json!({"id":1,"verdict":"rewrite","confidence":95,"note":"shorter","new_text":text});
    write(finalize::Writer::Keeper, "keeper-end", end());
    write(
        finalize::Writer::Keeper,
        "keeper-text",
        rewrite("The keeper's text."),
    );
    write(finalize::Writer::Accept, "accepted-end", end());
    assert!(f.ranked(day(10), &f.lines()).is_empty());
    write(
        finalize::Writer::Accept,
        "accepted-text",
        rewrite("An accepted text."),
    );
    write(finalize::Writer::Keeper, "keeper-later", end());
    assert_eq!(f.ranked(day(10), &f.lines()), [1]);
}

#[test]
fn plan_cuts_130_memories_in_order_and_zero_lines_never_reserve() {
    let f = Fixture::new();
    for id in 1..=130 {
        f.memory(id, 130 - id)
    }
    let none = Lines {
        live: vec![],
        shown: vec![],
    };
    assert!(choose_and_plan(&f.db, &f.night("no-line", day(10), &none))
        .unwrap()
        .is_empty());
    let plans = choose_and_plan(&f.db, &f.night("thirteen-dozen", day(10), &f.lines())).unwrap();
    assert_eq!(
        plans.iter().map(|plan| plan.ids.len()).collect::<Vec<_>>(),
        [44, 43, 43]
    );
    assert_eq!(
        plans
            .into_iter()
            .flat_map(|plan| plan.ids)
            .collect::<Vec<_>>(),
        (1..=130).rev().collect::<Vec<_>>()
    );
}

fn git(path: &Path, args: &[&str]) {
    run_git_within(path, args, GIT_TIMEOUT).unwrap();
}

fn repository(root: &Path, name: &str) -> std::path::PathBuf {
    let path = root.join(name);
    fs::create_dir(&path).unwrap();
    git(&path, &["init", "-b", "main"]);
    git(&path, &["config", "user.name", "Keeper test"]);
    git(&path, &["config", "user.email", "keeper@example.invalid"]);
    git(&path, &["config", "commit.gpgsign", "false"]);
    path
}

fn commit(path: &Path) {
    git(path, &["add", "--all"]);
    git(path, &["commit", "-m", "test evidence"]);
}

#[test]
fn nightly_watches_compare_whole_files_including_submodules() {
    let f = Fixture::new();
    let worktree = repository(f.dir.path(), "project");
    let submodule = repository(f.dir.path(), "module");
    fs::write(submodule.join("symbol"), "first\nold implementation\n").unwrap();
    commit(&submodule);
    fs::write(worktree.join("missing"), "deleted after refresh").unwrap();
    fs::write(
        worktree.join("unchanged"),
        "read only line 1\nuntouched line 2\n",
    )
    .unwrap();
    commit(&worktree);
    git(
        &worktree,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            submodule.to_str().unwrap(),
            "lib",
        ],
    );
    commit(&worktree);
    let lines = Lines::discover(&worktree, &[]).unwrap();
    let mirror = Mirror::refresh_under(&f.dir.path().join("cache"), PROJECT, &lines.shown).unwrap();
    for (id, path) in [
        (1, "main/lib/symbol:1"),
        (2, "main/missing"),
        (3, "main/unchanged:1"),
    ] {
        f.memory(id, id);
        f.state(
            id,
            "keep",
            1,
            day(30),
            &[mirror.watch(&lines.shown, path).unwrap()],
        );
    }
    assert!(f.ranked(day(10), &lines).is_empty());
    fs::write(worktree.join("lib/symbol"), "first\nnew implementation\n").unwrap();
    fs::remove_file(worktree.join("missing")).unwrap();
    assert_eq!(f.ranked(day(11), &lines), [1, 2]);
    let missing_line = Lines {
        live: lines.live,
        shown: vec![],
    };
    assert_eq!(f.ranked(day(11), &missing_line), [1, 2, 3]);
}

#[test]
fn finalization_keeps_backoff_and_the_end_condition_across_verdicts() {
    let f = Fixture::new();
    f.memory(1, 1);
    let folder = repository(f.dir.path(), "project");
    fs::write(folder.join("tracked"), "fixture evidence").unwrap();
    commit(&folder);
    let lines = Lines::discover(&folder, &[]).unwrap();
    let judge = |index, date: NaiveDate, verdict: Value, days| {
        let run = format!("test-judgement-{index}");
        f.sql("INSERT INTO keeper_passes (run_id,project_id,pass_date,project_folder) VALUES (?1,?2,?3,?4)",
            params![run, PROJECT, date.to_string(), folder.to_str().unwrap()]);
        f.sql("INSERT INTO keeper_sessions (run_id,session_index,status,shown_lines_json) VALUES (?1,0,'started',?2)", params![run, json!(lines.shown).to_string()]);
        f.sql("INSERT INTO keeper_session_memories (run_id,session_index,memory_id,revision,position,shown)
               SELECT ?1,0,id,revision,0,1 FROM memories WHERE id=1", [&run]);
        f.sql("INSERT INTO keeper_verdicts (run_id,session_index,memory_id,verdict_json,route_json) VALUES (?1,0,1,?2,'{}')",
            params![run, verdict.to_string()]);
        finalize::session(
            &f.db,
            &session::Key { run, index: 0 },
            finalize::Policy {
                branches: &[],
                listed: &|_| true,
                today: date,
                now: noon(date),
                reader: &f.reader,
                categories: gate::coding_categories(),
                apply_min_confidence: crate::dreamer::engine::Settings::default()
                    .apply_min_confidence,
            },
        )
        .unwrap();
        let next = date.checked_add_days(Days::new(days)).unwrap();
        f.db.with_connection(|conn| {
            let actual: (String, i64) = conn.query_row("SELECT next_look_date,interval_days FROM keeper_memory_state WHERE memory_id=1", [],
                |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
            assert_eq!(actual, (next.to_string(), days as i64));
        });
        next
    };
    let payload = |kind| json!({"id":1,"verdict":kind,"note":"Judged.","confidence":95,"proof":"record","evidence":[{"kind":"memory","ref":"123","shows":"Prior context."}]});
    let mut date = day(10);
    for (index, days) in [14, 28, 56, 112, 180, 180].into_iter().enumerate() {
        date = judge(index, date, payload("keep"), days);
    }
    date = judge(6, date, payload("unsure"), 14);
    date = judge(7, date, payload("keep"), 14);
    let mut end = payload("end");
    end["until"] = json!("The next version ships");
    date = judge(8, date, end, 30);
    date = judge(9, date, payload("keep"), 30);
    date = judge(10, date, payload("unsure"), 30);
    let mut rewrite = payload("rewrite");
    rewrite["new_text"] =
        json!("Use the alias configured for this branch rather than the version number");
    date = judge(11, date, rewrite, 30);
    let condition = || {
        f.db.with_connection(|conn| {
            let row = get_memory(conn, 1).unwrap().unwrap();
            let stored: Value = serde_json::from_str(&row.metadata_json.unwrap()).unwrap();
            stored["until"]["condition"].clone()
        })
    };
    assert_eq!(condition(), "The next version ships");
    let mut replaced = payload("end");
    replaced["until"] = json!("The alias is removed");
    judge(12, date, replaced, 30);
    assert_eq!(condition(), "The alias is removed");
}

#[test]
fn ranked_search_displays_replicated_condition_without_rewriting_match_text() {
    use crate::search::sources::{search_memories, MemoryOwners};
    let f = Fixture::new();
    f.memory(1, 1);
    let search = |query| {
        f.db.with_connection(|conn| {
            search_memories(
                conn,
                MemoryOwners {
                    project: Some(PROJECT),
                    workspace: None,
                    agent: None,
                    reader: &f.reader,
                },
                query,
                5,
                &Default::default(),
                None,
                None,
                None,
            )
            .0
        })
    };
    let before = search("branch alias");
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].content, "Project memory 1 uses a branch alias");
    f.sql(
        "UPDATE memories SET metadata_json=?1 WHERE id=1",
        [r#"{"until":{"condition":"The release ships"}}"#],
    );
    let after = search("branch alias");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].score, before[0].score);
    assert_eq!(
        after[0].content,
        "Project memory 1 uses a branch alias\nuntil: The release ships"
    );
}

#[test]
fn keeper_expiry_includes_the_named_local_day_and_accept_restores_the_prior_value() {
    let f = Fixture::new();
    f.memory(1, 1);
    let midnight = chrono::Local
        .with_ymd_and_hms(2026, 12, 11, 0, 0, 0)
        .earliest()
        .unwrap()
        .timestamp_millis();
    let prior = noon(day(30));
    f.sql("UPDATE memories SET expires_at=?1 WHERE id=1", [prior]);
    let writer = |key: &str, date: Option<NaiveDate>, writer| {
        f.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            let verdict = gate::Verdict {
                id: 1,
                kind: gate::Kind::End,
                confidence: 95,
                note: "Temporary rule".into(),
                into: None,
                new_text: None,
                until: Some(key.to_owned()),
                until_date: date,
            };
            finalize::write_change(
                &tx,
                finalize::Change {
                    verdict: &verdict,
                    key,
                    project: PROJECT,
                    evidence: json!({}),
                    today: day(10),
                    now: noon(day(10)),
                    writer,
                },
            )
            .unwrap()
            .unwrap();
            tx.commit().unwrap();
        });
    };
    let row = || {
        f.db.with_connection(|conn| gate::row(conn, PROJECT, 1, &f.reader).unwrap().unwrap())
    };
    writer("dated", Some(day(10)), finalize::Writer::Keeper);
    assert_eq!(row().expires_at, Some(midnight));
    assert!(row().active(PROJECT, midnight - 1));
    assert!(!row().active(PROJECT, midnight));
    writer("accepted-undated", None, finalize::Writer::Accept);
    assert_eq!(row().expires_at, Some(prior));
    let metadata: Value = serde_json::from_str(&row().memory.metadata_json.unwrap()).unwrap();
    assert_eq!(metadata, json!({"until":{"condition":"accepted-undated"}}));
}
