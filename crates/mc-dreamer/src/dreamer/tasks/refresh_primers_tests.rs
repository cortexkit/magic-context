use cortexkit_role_compaction::setup::ModelRef;

use super::promote::tests::{insert_candidate, insert_primer};
use super::promote::Candidate;
use super::*;
use crate::context_db::ContextDb;
use crate::memory_profile::prompt_profile;

const PROJECT: &str = "pj-primers";
const DAY: i64 = 24 * 60 * 60 * 1000;

fn primer(id: i64) -> Primer {
    Primer {
        id,
        project: PROJECT.into(),
        question: format!("How does part {id} work?"),
        embedding: None,
        model: None,
        answer: "It works.".into(),
        support: 2,
        last_observed_at: Some(100),
        answer_refreshed_at: Some(200),
        sources: Vec::new(),
        created_at: 50,
        updated_at: 200,
        revision: 1,
    }
}

fn candidate(id: i64, time: i64) -> Candidate {
    Candidate {
        id,
        project: PROJECT.into(),
        harness: "opencode".into(),
        session: "ses-1".into(),
        question: "How do leases expire".into(),
        normalized: "how do leases expire".into(),
        compartment_start: Some(10),
        compartment_end: Some(20),
        start_message_id: format!("m{id}a"),
        end_message_id: format!("m{id}b"),
        source_time: time,
        embedding: None,
        model: None,
    }
}

struct Store {
    dir: tempfile::TempDir,
    db: ContextDb,
}

fn store() -> Store {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    std::fs::create_dir_all(dir.path().join("project")).unwrap();
    Store { dir, db }
}

impl Store {
    fn compartment(&self, session: &str, start: i64, title: &str, p1: Option<&str>, content: &str) {
        self.db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO compartments(session_id, sequence, start_message, end_message, title, content, p1, created_at, harness)
                 VALUES (?1, ?2, ?2, ?2, ?3, ?4, ?5, 1, 'opencode')",
                params![session, start, title, content, p1],
            )
            .unwrap();
        });
    }

    fn with_context<T>(&self, body: impl FnOnce(&TaskContext<'_>) -> T) -> T {
        let profile = prompt_profile(None).unwrap();
        let declaration = profile.body["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["kind"] == KIND)
            .unwrap()
            .clone();
        let owner = Owner::Project {
            id: PROJECT.into(),
            root: self.dir.path().join("project").to_str().unwrap().to_owned(),
        };
        body(&TaskContext {
            db: (&self.db).into(),
            owner: &owner,
            profile: &profile,
            declaration: &declaration,
            workspace: None,
            guidance: None,
            branches: &[],
        })
    }

    /// Plan a run without an embedding provider as the engine does: its
    /// promotion is written first, then the primers to refresh are chosen.
    fn plan(&self) -> Vec<RefreshBatch> {
        self.with_context(|context| {
            let plan = RefreshPrimers.promote_by_text(context).unwrap();
            crate::dreamer::task::write_planned_for_tests(&self.db, plan.write, plan.after_write);
            RefreshPrimers.refresh_batches(context).unwrap()
        })
    }

    fn write(
        &self,
        batch: &RefreshBatch,
        answer: &str,
        has_tool_result: bool,
        now: i64,
    ) -> Applied {
        self.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            let applied = batch.write(&tx, answer, has_tool_result, now).unwrap();
            tx.commit().unwrap();
            applied
        })
    }

    fn stored(&self, id: i64) -> (String, Option<i64>, i64) {
        self.db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT answer, answer_refreshed_at, updated_at FROM primers WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
            })
            .unwrap()
    }
}

// --- Which primers a run refreshes ---

#[test]
fn managed_refresh_omits_personal_questions_and_summary_orientation() {
    use crate::dreamer::chat_filter::{Sources, CHAT_SOURCES};

    let store = store();
    store.compartment(
        "ses-1",
        10,
        "Managed work",
        Some("The bronze telescope points north."),
        "",
    );
    store.compartment(
        "private",
        10,
        "Personal work",
        Some("The blue umbrella is a secret."),
        "",
    );
    let now = now_ms();
    store.db.with_connection(|conn| {
        insert_candidate(conn, &candidate(1, now));
        insert_candidate(
            conn,
            &Candidate {
                session: "private".into(),
                ..candidate(2, now)
            },
        );
        for id in 1..=2 {
            insert_primer(
                conn,
                &Primer {
                    sources: vec![id],
                    answer_refreshed_at: None,
                    ..primer(id)
                },
                "active",
            );
        }
    });
    let keys = [("opencode".into(), "private".into())]
        .into_iter()
        .collect();
    CHAT_SOURCES.sync_scope(Sources::from_chats(Some(keys), false), || {
        store.with_context(|context| {
            let batches = RefreshPrimers.refresh_batches(context).unwrap();
            let [batch] = batches.as_slice() else {
                panic!("expected one managed refresh")
            };
            assert!(batch.message.contains("The bronze telescope points north."));
            assert!(!batch.message.contains("The blue umbrella is a secret."));
            assert_eq!(batch.primer.id, 1);
        });
    });
}

#[test]
fn a_run_refreshes_stale_primers_least_recently_refreshed_first_at_most_five() {
    let primers = vec![
        // Fresh: answered and not asked again since.
        primer(1),
        // Asked again since its refresh.
        Primer {
            last_observed_at: Some(300),
            answer_refreshed_at: Some(250),
            ..primer(2)
        },
        // An empty answer, refreshed at 400.
        Primer {
            answer: "  ".into(),
            answer_refreshed_at: Some(400),
            last_observed_at: Some(10),
            ..primer(3)
        },
        // Never refreshed: before every refreshed one, then by observation.
        Primer {
            answer_refreshed_at: None,
            last_observed_at: Some(90),
            ..primer(4)
        },
        Primer {
            answer_refreshed_at: None,
            last_observed_at: None,
            created_at: 40,
            ..primer(5)
        },
        Primer {
            answer_refreshed_at: None,
            last_observed_at: Some(90),
            ..primer(6)
        },
        Primer {
            answer: String::new(),
            answer_refreshed_at: Some(500),
            ..primer(7)
        },
    ];
    assert!(!stale(&primers[0]));
    let chosen: Vec<i64> = select(&primers, &HashMap::new(), PER_RUN)
        .iter()
        .map(|primer| primer.id)
        .collect();
    assert_eq!(chosen, vec![5, 4, 6, 2, 3]);
}

#[test]
fn primers_whose_latest_try_saved_nothing_go_last_in_the_order_of_their_tries() {
    let refreshed = |id: i64, at: Option<i64>| Primer {
        last_observed_at: Some(1_000),
        answer_refreshed_at: at,
        ..primer(id)
    };
    let primers = vec![
        refreshed(1, None),
        refreshed(2, Some(100)),
        refreshed(3, Some(200)),
        // Tried without success at 400, then saved at 500.
        refreshed(4, Some(500)),
        refreshed(5, Some(600)),
    ];
    let tried = |ended_at: i64, place: usize| UnsavedTry { ended_at, place };
    let unsaved = HashMap::from([(1, tried(700, 2)), (2, tried(700, 1)), (4, tried(400, 0))]);
    let chosen = |limit: usize| -> Vec<i64> {
        select(&primers, &unsaved, limit)
            .iter()
            .map(|primer| primer.id)
            .collect()
    };
    assert_eq!(chosen(PER_RUN), vec![3, 4, 5, 2, 1]);
    // The whole list is put in order before the run's few are taken.
    assert_eq!(chosen(3), vec![3, 4, 5]);
}

// --- The message ---

#[test]
fn session_candidates_are_not_used_for_primers() {
    let store = store();
    store.compartment("ses-1", 10, "Old work", Some("Normal history."), "old");
    store.compartment(
        "quick-chat",
        10,
        "Quick chat",
        Some("Private quick chat."),
        "private",
    );
    store.db.with_connection(|conn| {
        let ordinary = candidate(1, 1000);
        let clean = Candidate {
            session: "quick-chat".into(),
            ..candidate(2, 2000)
        };
        insert_candidate(conn, &ordinary);
        insert_candidate(conn, &clean);
        conn.execute(
            "INSERT INTO session_meta(harness,session_id,is_subagent) VALUES (?1,?2,?3)",
            params![
                clean.harness,
                clean.session,
                crate::preset::HistorySource::CleanSlate.column_value()
            ],
        )
        .unwrap();
        let candidates = promote::candidates_for_promotion(conn, &ordinary.project, 3000).unwrap();
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.id)
                .collect::<Vec<_>>(),
            [1]
        );
        let primer = Primer {
            sources: vec![1, 2],
            ..primer(1)
        };
        assert_eq!(
            orientation(conn, &primer).unwrap().as_deref(),
            Some("Old work\nNormal history.")
        );
    });
}

#[test]
fn the_orientation_is_the_newest_source_candidates_summary() {
    let store = store();
    store.db.with_connection(|conn| {
        insert_candidate(conn, &candidate(1, 1_000));
        insert_candidate(
            conn,
            &Candidate {
                compartment_start: Some(30),
                session: "ses-2".into(),
                ..candidate(2, 5_000)
            },
        );
        // Newer, but recorded under another project: never read.
        insert_candidate(
            conn,
            &Candidate {
                project: "pj-other".into(),
                compartment_start: Some(40),
                ..candidate(3, 9_000)
            },
        );
    });
    store.compartment("ses-1", 10, "Old work", Some("The old summary."), "old");
    store.compartment(
        "ses-2",
        30,
        "Lease work",
        Some("  "),
        "Leases expire after the heartbeat stops.",
    );
    store.compartment("ses-1", 40, "Other project", Some("Not this one."), "x");
    let with_sources = |sources: Vec<i64>| Primer {
        sources,
        ..primer(1)
    };
    store.db.with_connection(|conn| {
        assert_eq!(
            orientation(conn, &with_sources(vec![1, 2, 3])).unwrap(),
            Some("Lease work\nLeases expire after the heartbeat stops.".into()),
            "the newest candidate of the project; its text when its P1 is empty"
        );
        assert_eq!(
            orientation(conn, &with_sources(vec![1])).unwrap(),
            Some("Old work\nThe old summary.".into())
        );
        // A pruned candidate, or one whose summary is gone, orients nothing.
        assert_eq!(orientation(conn, &with_sources(vec![99])).unwrap(), None);
        conn.execute("DELETE FROM compartments WHERE title = 'Lease work'", [])
            .unwrap();
        assert_eq!(orientation(conn, &with_sources(vec![2])).unwrap(), None);
    });
}

#[test]
fn the_message_fills_the_input_frame_byte_for_byte() {
    let store = store();
    store.db.with_connection(|conn| {
        insert_candidate(conn, &candidate(1, now_ms() - 3 * DAY));
        insert_primer(
            conn,
            &Primer {
                answer: String::new(),
                answer_refreshed_at: None,
                question: "How do leases expire?".into(),
                sources: vec![1],
                ..primer(1)
            },
            "active",
        );
    });
    store.compartment(
        "ses-1",
        10,
        "Lease work",
        Some("Leases expire after the heartbeat stops."),
        "x",
    );
    let batches = store.plan();
    assert_eq!(batches.len(), 1);
    assert_eq!(
        batches[0].message(),
        "## Refresh the answer to a standing question\n\n**Project:** pj-primers\n\n<question>\nHow do leases expire?\n</question>\n\n<current-answer>\nnone yet\n</current-answer>\n\n<orientation>\nThe summary of the work in which this question last came up. It shows where to look, not what is true now.\nLease work\nLeases expire after the heartbeat stops.\n</orientation>"
    );
    assert!(batches[0]
        .system
        .contains("{\"answer\": \"How it works now, as markdown text.\"}"));
    // An answered primer shows its answer; without a summary, none.
    let text = input(
        &Primer {
            answer: " It works. ".into(),
            ..primer(2)
        },
        None,
    );
    assert!(text.contains("<current-answer>\nIt works.\n</current-answer>"));
    assert!(text.ends_with("not what is true now.\nnone\n</orientation>"));
}

// --- The reply ---

#[test]
fn the_answer_is_read_from_the_object_with_or_without_a_fence() {
    assert_eq!(
        parse_answer("{\"answer\": \"  It works.  \"}").unwrap(),
        "It works."
    );
    assert_eq!(
        parse_answer("Here it is:\n```json\n{\"answer\": \"Fenced.\"}\n```").unwrap(),
        "Fenced."
    );
    assert_eq!(
        parse_answer("{\"answer\": \"Call it:\\n```rust\\nrun()\\n```\"}").unwrap(),
        "Call it:\n```rust\nrun()\n```",
        "a fence inside the answer is part of it"
    );
    assert_eq!(parse_answer("{\"answer\": \"\"}").unwrap(), "");
    assert_eq!(parse_answer("{\"answer\": 4}").unwrap(), "");
    assert!(parse_answer("I could not find it.").is_err());
    assert!(parse_answer("{not json}").is_err());
}

#[test]
fn the_stored_answer_stays_without_a_tool_result_or_an_answer_and_when_too_long() {
    let store = store();
    store
        .db
        .with_connection(|conn| insert_primer(conn, &primer(1), "active"));
    let batch = RefreshBatch {
        primer: primer(1),
        system: String::new(),
        message: String::new(),
        allowed: true,
    };
    let kept = |has_tool_result: bool, answer: &str, reason: &str, kind: Kind| {
        let applied = store.write(&batch, answer, has_tool_result, 900);
        assert_eq!(
            (applied.proposed, applied.applied, applied.dropped_texts()),
            (
                1,
                0,
                vec![format!("primer 1: {reason}; the stored answer stays")]
            )
        );
        assert_eq!(applied.dropped[0].kind(), Some(kind));
        assert_eq!(store.stored(1), ("It works.".into(), Some(200), 200));
    };
    kept(
        false,
        "It works differently now.",
        "the run returned no confirmed successful tool result",
        Kind::Unproven,
    );
    kept(true, "", "the answer is empty", Kind::UnsuitableText);
    let refused = RefreshBatch {
        allowed: false,
        primer: primer(1),
        system: String::new(),
        message: String::new(),
    };
    let applied = store.write(&refused, "It works differently now.", true, 900);
    assert_eq!(
        applied.dropped_texts(),
        vec![
            "primer 1: the task's declaration does not allow set-primer-answer; the stored answer stays"
                .to_owned()
        ]
    );
    kept(
        true,
        &"x".repeat(MAX_ANSWER + 1),
        "the answer is longer than 20000 characters (20001)",
        Kind::UnsuitableText,
    );
    let applied = store.write(&batch, "It works differently now.", true, 900);
    assert_eq!((applied.applied, applied.dropped.len()), (1, 0));
    assert_eq!(
        store.stored(1),
        ("It works differently now.".into(), Some(900), 900)
    );
}

pub fn a_primer_changed_after_the_run_read_it_is_not_overwritten(
    assert_run_dropped_kinds: fn(
        &rusqlite::Connection,
        &str,
        &crate::dreamer::task::Applied,
        &[Option<&str>],
    ),
) {
    let store = store();
    store.db.with_connection(|conn| {
        insert_primer(conn, &primer(1), "active");
        conn.execute("UPDATE primers SET updated_at = 300 WHERE id = 1", [])
            .unwrap();
    });
    let batch = RefreshBatch {
        primer: primer(1),
        system: String::new(),
        message: String::new(),
        allowed: true,
    };
    let applied = store.write(&batch, "A new answer.", true, 900);
    assert_eq!(
        applied.dropped_texts(),
        vec!["primer 1: it changed after the run read it".to_owned()]
    );
    store.db.with_connection(|conn| {
        assert_run_dropped_kinds(conn, KIND, &applied, &[Some("changed")]);
    });
    assert_eq!(store.stored(1).0, "It works.");
}

#[test]
fn a_shared_primer_revision_change_fences_an_answer_even_with_the_same_clock() {
    let store = store();
    store.db.with_connection(|conn| {
        insert_primer(conn, &primer(1), "active");
        let tx = conn.transaction().unwrap();
        mc_db::shared_changes::install(&tx).unwrap();
        tx.execute(
            "UPDATE primers SET total_support = 9, revision = revision + 1 WHERE id = 1",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
    });
    let batch = RefreshBatch {
        primer: primer(1),
        system: String::new(),
        message: String::new(),
        allowed: true,
    };
    let applied = store.write(&batch, "A new answer.", true, 900);
    assert_eq!(
        applied.dropped_texts(),
        ["primer 1: it changed after the run read it"]
    );
    assert_eq!(store.stored(1).0, "It works.");
}

#[test]
fn an_accepted_reply_holds_a_json_object_and_apply_uses_the_runs_tool_evidence() {
    let store = store();
    store
        .db
        .with_connection(|conn| insert_primer(conn, &primer(1), "active"));
    let batch = RefreshBatch {
        primer: primer(1),
        system: String::new(),
        message: String::new(),
        allowed: true,
    };
    assert!(batch.accepts("I could not read the code.").is_err());
    assert!(batch.accepts("{\"answer\": \"\"}").is_ok());
    let reply = |has_tool_result: bool| TaskReply {
        text: "{\"answer\": \"Read from the code.\"}".into(),
        model: ModelRef::new("p", "m"),
        runner: "r".into(),
        child: "mc-dream:3.0:0.0".into(),
        usage: None,
        steps: None,
        has_tool_result,
    };
    let applied = store.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        let applied = batch.apply(&tx, &reply(false), 3).unwrap();
        tx.commit().unwrap();
        applied
    });
    assert_eq!(applied.applied, 0);
    let applied = store.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        let applied = batch.apply(&tx, &reply(true), 3).unwrap();
        tx.commit().unwrap();
        applied
    });
    assert_eq!(applied.applied, 1);
    assert_eq!(store.stored(1).0, "Read from the code.");
}

// --- A whole run ---

#[path = "refresh_evidence_tests.rs"]
mod evidence;

#[test]
fn a_run_promotes_first_then_refreshes_what_it_promoted() {
    let store = store();
    let now = now_ms();
    store.db.with_connection(|conn| {
        insert_candidate(conn, &candidate(1, now - 20 * DAY));
        insert_candidate(conn, &candidate(2, now - 10 * DAY));
    });
    let batches = store.plan();
    assert_eq!(batches.len(), 1, "the new primer has no answer yet");
    assert!(
        batches[0].allowed,
        "the bundled declaration allows writing answers"
    );
    assert_eq!(batches[0].primer.question, "How do leases expire?");
    assert_eq!(batches[0].primer.sources, vec![1, 2]);
}

#[test]
fn a_run_with_nothing_to_refresh_still_promotes_and_sends_nothing() {
    let store = store();
    let now = now_ms();
    store.db.with_connection(|conn| {
        insert_candidate(conn, &candidate(1, now - 20 * DAY));
        insert_candidate(conn, &candidate(2, now - 10 * DAY));
        // Answered after it was last observed: fresh.
        insert_primer(
            conn,
            &Primer {
                question: "How do leases expire?".into(),
                sources: vec![1],
                last_observed_at: Some(now - 20 * DAY),
                answer_refreshed_at: Some(now - 15 * DAY),
                ..primer(1)
            },
            "active",
        );
    });
    // The second candidate is a new observation of the primer: its support
    // grows, and it is stale again.
    let batches = store.plan();
    assert_eq!(batches.len(), 1);
    let (support, observed): (i64, i64) = store
        .db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT total_support, last_observed_at FROM primers WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .unwrap();
    assert_eq!((support, observed), (2, now - 10 * DAY));
    // Once refreshed after that, nothing is left to send, and no primer is
    // promoted twice.
    store.db.with_connection(|conn| {
        conn.execute(
            "UPDATE primers SET answer_refreshed_at = ?1 WHERE id = 1",
            [now],
        )
        .unwrap();
    });
    assert!(store.plan().is_empty());
    let primers: i64 = store
        .db
        .with_connection(|conn| {
            conn.query_row("SELECT count(*) FROM primers", [], |row| row.get(0))
        })
        .unwrap();
    assert_eq!(primers, 1);
}

/// A refreshed answer is captured for the user's other computers: one
/// outbox row for the primer, its revision raised once
/// ([`crate::replica`]).
#[test]
fn a_refreshed_answer_queues_one_outbox_row_for_the_primer() {
    use mc_db::replica_writer::test_support::{assert_changes_captured, mark_sent, state};
    let store = store();
    store
        .db
        .with_connection(|conn| insert_primer(conn, &primer(1), "active"));
    let batch = RefreshBatch {
        primer: primer(1),
        system: String::new(),
        message: String::new(),
        allowed: true,
    };
    let before = store.db.with_connection(|conn| {
        mark_sent(conn);
        state(conn)
    });
    let applied = store.write(&batch, "It works differently now.", true, 900);
    assert_eq!(applied.applied, 1);
    let changed = store
        .db
        .with_connection(|conn| assert_changes_captured(conn, &before));
    assert_eq!(changed, ["primer:1"]);
}
