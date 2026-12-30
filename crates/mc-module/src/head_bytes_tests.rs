//! The history head, the views that carry it, the apps' token breakdown and
//! the saved session state, byte for byte, across the states a head goes
//! through: its first render, a rebuild with nothing new, newer summaries in
//! `m[1]`, a reverted summary, memory changes, a fold, a refold forced by a
//! large `m[1]`, and a restart from the store.
//!
//! The bytes are compared with `testdata/head-bytes-df3a14aa.json`. Build
//! df3a14aa, the last one that copied every summary's attribution on every
//! step, wrote that file by running this test with `MC_HEAD_BYTES_OUT` set
//! to its path. Sharing that attribution between steps must change none of
//! these bytes. A later change meant to change them writes the file again
//! the same way and says why in its commit.

use super::*;
use cortexkit_role_compaction::view::View;

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/testdata/head-bytes-df3a14aa.json"
);
const FOLD_CLOCK: i64 = 1_700_000_000_000;

/// One summary over messages `4k-3..=4k`, with every detail tier.
pub(super) fn add_summary(session: &Session, sequence: i64, body: &str) {
    let (start, end) = (sequence * 4 - 3, sequence * 4);
    session.db.as_ref().unwrap().with_connection(|conn| {
        conn.execute(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, p1, p2, p3, p4, importance, created_at, harness) VALUES ('s1', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9, ?10, ?11, ?1, 'mock')",
            rusqlite::params![
                sequence,
                start,
                end,
                format!("m{start}"),
                format!("m{end}"),
                format!("Work {sequence}"),
                format!("Summary {sequence}: {body}"),
                format!("Shorter {sequence}: {}", &body[..body.len().min(80)]),
                format!("Brief {sequence}"),
                format!("Cue {sequence}"),
                30 + sequence * 7 % 50,
            ],
        )
        .map_err(|error| error.to_string())
    })
    .unwrap();
}

pub(super) fn execute(session: &Session, sql: &str) {
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| conn.execute_batch(sql).map_err(|error| error.to_string()))
        .unwrap();
}

/// A head session with a project, three memories, a profile line, three
/// summaries and sixty messages.
pub(super) fn head(dir: &std::path::Path) -> (Session, Settings) {
    // The recorded fixture starts with a zero reminder counter. Freeze its
    // construction clock; the history head does not depend on reminder IDs.
    crate::wall_clock::set_test_now(Some(0));
    let (mut session, _, _, _, settings) = fixture();
    crate::wall_clock::set_test_now(None);
    let db = ContextDb::create_for_tests(&dir.join("context.db")).unwrap();
    session.db = Some(Arc::new(db));
    session.features.summarizer = true;
    std::fs::write(
        dir.join("ARCHITECTURE.md"),
        "# Architecture\n\nThe layers.\n",
    )
    .unwrap();
    session.project = Some(Project {
        id: "own".into(),
        root: dir.to_string_lossy().into(),
    });
    execute(
        &session,
        "INSERT INTO memories(id,level, owner_id,category, origin_category,content,normalized_hash,importance,first_seen_at,created_at,updated_at,last_seen_at) VALUES
            (1,'project', 'own','swe:project-rules', 'PROJECT_RULES','Run the gate before every delivery.','h1',80,1,1,1,1),
            (2,'project', 'own','swe:architecture', 'ARCHITECTURE','The store keeps one row per session.','h2',70,1,1,1,1),
            (3,'project', 'own','swe:naming', 'NAMING','Files are kebab-case.','h3',60,1,1,1,1);
         INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
            first_seen_at, created_at, updated_at, last_seen_at, status, metadata_json)
            VALUES (100, 'global', 'self', 'mc:user-unsorted', 'USER_MEMORY', 'Prefers short answers',
            'h-user', 1, 1, 1, 1, 'active', json_object('user_memory_id', 1, 'promoted_at', 1));",
    );
    for sequence in 1..=3 {
        add_summary(
            &session,
            sequence,
            &"We read the parser and kept its diagnostics stable. ".repeat(3),
        );
    }
    session.load_summaries();
    session
        .index
        .extend((1..=60).map(|n| text(n, &format!("m{n}"))));
    session.index_ready = true;
    (session, settings)
}

/// What one state publishes and saves, each as the bytes it is written as.
fn record(
    name: &str,
    session: &mut Session,
    settings: &Settings,
    store: &crate::store::Store,
    dir: &std::path::Path,
) -> Value {
    let clock_required = session
        .baseline
        .as_ref()
        .is_none_or(|baseline| baseline.chosen_at_ms.is_some());
    let (view, _) =
        Session::at_fold_time(FOLD_CLOCK, || session.build(settings, None, false, None));
    if let Some(view) = &view {
        session.accept(view.clone());
        session.settle_unconfirmed(
            Some(&AppliedView::new(view.version, view.checksum.clone())),
            &[],
        );
    }
    let update = session.app_update();
    let mut durable = session.durable();
    store.save(&session.key, &durable).unwrap();
    let mut stored = stored(dir);
    assert!(durable.unconfirmed.is_empty());
    let baseline = Arc::make_mut(durable.baseline.as_mut().unwrap());
    let chosen_at_ms = baseline.chosen_at_ms.take();
    if clock_required || chosen_at_ms.is_some() {
        assert_eq!(chosen_at_ms, Some(FOLD_CLOCK));
    }
    let baseline = serde_json::to_string(&durable.baseline).unwrap();
    let encode =
        |state: &crate::store::Durable| crate::store_text::encode(state, &mut Default::default()).0;
    let without_time = encode(&durable);
    Arc::make_mut(durable.baseline.as_mut().unwrap()).chosen_at_ms = chosen_at_ms;
    assert_eq!(&*encode(&durable), stored["state"].as_str().unwrap());
    assert_eq!(durable.baseline, session.baseline);
    stored["state"] = serde_json::json!(without_time);
    serde_json::json!({
        "state": name,
        "view": view.as_ref().map(|view| serde_json::to_string(view).unwrap()),
        "baseline": baseline,
        "header": serde_json::to_string(&*update.header).unwrap(),
        "stored": stored,
    })
}

/// The session's saved state and the history text it refers to, as the
/// store holds them.
fn stored(dir: &std::path::Path) -> Value {
    let conn = rusqlite::Connection::open(dir.join("sessions.db")).unwrap();
    let state: String = conn
        .query_row("SELECT state FROM sessions WHERE session='s1'", [], |row| {
            row.get(0)
        })
        .unwrap();
    let mut texts = conn
        .prepare("SELECT id, text FROM state_texts ORDER BY id")
        .unwrap();
    let texts: Vec<(String, String)> = texts
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    serde_json::json!({"state": state, "texts": texts})
}

/// The states up to a restart: the session that was saved, its settings and
/// what each state published.
fn states_until_restart(
    dir: &std::path::Path,
    store: &crate::store::Store,
) -> (Session, Settings, Vec<Value>) {
    let (mut session, settings) = head(dir);
    let mut states = vec![record("first render", &mut session, &settings, store, dir)];
    states.push(record("nothing new", &mut session, &settings, store, dir));

    add_summary(&session, 4, "Newer work on the reader.");
    add_summary(&session, 5, "Newer work on the writer.");
    session.load_summaries();
    session.summary_unshown = true;
    states.push(record(
        "newer summaries",
        &mut session,
        &settings,
        store,
        dir,
    ));
    add_summary(&session, 6, "The newest work, reverted next.");
    session.load_summaries();
    session.summary_unshown = true;
    states.push(record(
        "one more newer summary",
        &mut session,
        &settings,
        store,
        dir,
    ));
    session.forget_summaries_from(21);
    states.push(record(
        "a summary in m[1] reverted",
        &mut session,
        &settings,
        store,
        dir,
    ));

    execute(
        &session,
        "UPDATE memories SET content='The store keeps one row per session, and its history text apart.' WHERE id=2;
         UPDATE memories SET status='archived' WHERE id=3;
         INSERT INTO memories(id,level, owner_id,category, origin_category,content,normalized_hash,importance,first_seen_at,created_at,updated_at,last_seen_at)
            VALUES (4,'project', 'own','swe:constraints', 'CONSTRAINTS','Never open the live stores.','h4',90,2,2,2,2);",
    );
    session.head_stale = true;
    states.push(record(
        "memory changes",
        &mut session,
        &settings,
        store,
        dir,
    ));

    session.fold_due = true;
    states.push(record("fold", &mut session, &settings, store, dir));
    add_summary(&session, 6, "Work after the fold.");
    session.load_summaries();
    session.summary_unshown = true;
    states.push(record(
        "newer summary after the fold",
        &mut session,
        &settings,
        store,
        dir,
    ));

    // Newer summaries this large outgrow `m[1]`'s share of `m[0]`: the
    // rebuild folds instead.
    for sequence in 7..=9 {
        add_summary(
            &session,
            sequence,
            &"A long stretch of work that the refold takes into m[0]. ".repeat(60),
        );
    }
    session.load_summaries();
    session.summary_unshown = true;
    states.push(record(
        "refold for a large m[1]",
        &mut session,
        &settings,
        store,
        dir,
    ));
    (session, settings, states)
}

/// A restart: a new session takes the saved state and the view the runner
/// holds, then shows a newer summary and a memory change.
fn states_after_restart(
    session: &Session,
    latest: Option<View>,
    settings: &Settings,
    store: &crate::store::Store,
    dir: &std::path::Path,
) -> (Session, Vec<Value>) {
    let (mut restored, _, _, _, _) = fixture();
    restored.db = session.db.clone();
    restored.features.summarizer = true;
    restored.project = session.project.clone();
    // Summaries load first, as a restart does: state ahead of them is distrusted.
    restored.load_summaries();
    restored.restore(store.load(&session.key).unwrap());
    restored.latest = latest;
    restored.latest_unknown = false;
    restored.index.extend(session.index.entries().to_vec());
    restored.index_ready = true;
    add_summary(&restored, 10, "Work after the restart.");
    restored.load_summaries();
    restored.summary_unshown = true;
    let mut states = vec![record(
        "newer summary after a restart",
        &mut restored,
        settings,
        store,
        dir,
    )];
    execute(
        &restored,
        "UPDATE memories SET content='Run the gate before every delivery, on Linux.' WHERE id=1;",
    );
    restored.head_stale = true;
    states.push(record(
        "memory change after a restart",
        &mut restored,
        settings,
        store,
        dir,
    ));
    (restored, states)
}

#[test]
fn head_bytes_match_the_build_before_summary_attribution_was_shared() {
    let dir = scratch("head-bytes");
    let store = crate::store::Store::open(&dir.join("sessions.db")).unwrap();
    let (session, settings, mut states) = states_until_restart(&dir, &store);
    let (restored, after) =
        states_after_restart(&session, session.latest.clone(), &settings, &store, &dir);
    states.extend(after);

    if let Some(path) = std::env::var_os("MC_HEAD_BYTES_OUT") {
        std::fs::write(path, serde_json::to_string_pretty(&states).unwrap()).unwrap();
        drop((session, restored, store));
        std::fs::remove_dir_all(dir).unwrap();
        return;
    }
    let golden: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(GOLDEN).unwrap()).unwrap();
    assert_eq!(golden.len(), states.len());
    for (before, now) in golden.iter().zip(&states) {
        assert_eq!(before["state"], now["state"]);
        for field in ["view", "baseline", "header", "stored"] {
            assert_eq!(
                before[field], now[field],
                "{}: {field} is not what the earlier build wrote",
                now["state"]
            );
        }
    }

    // State the earlier build saved loads here as the same session state,
    // and saves as the same bytes.
    let last = &golden.last().unwrap()["stored"];
    let copy = dir.join("earlier.db");
    let earlier = crate::store::Store::open(&copy).unwrap();
    drop(earlier);
    write_stored(&copy, last);
    let earlier = crate::store::Store::open(&copy).unwrap();
    let loaded = earlier.load(&restored.key).unwrap();
    let mut with_time = loaded.clone();
    Arc::make_mut(with_time.baseline.as_mut().unwrap()).chosen_at_ms = Some(FOLD_CLOCK);
    assert_eq!(with_time, restored.durable());
    let again = dir.join("again.db");
    crate::store::Store::open(&again)
        .unwrap()
        .save(&restored.key, &loaded)
        .unwrap();
    let saved: String = rusqlite::Connection::open(&again)
        .unwrap()
        .query_row("SELECT state FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(saved, last["state"].as_str().unwrap());
    drop((session, restored, store, earlier));
    std::fs::remove_dir_all(dir).unwrap();
}

/// Put `stored` (a state's saved session and its history texts, as
/// [`stored`] reads them) into the store at `path`, in place of what it holds.
fn write_stored(path: &std::path::Path, stored: &Value) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch("DELETE FROM sessions; DELETE FROM state_texts;")
        .unwrap();
    conn.execute(
        "INSERT INTO sessions (runner, harness, session, state) VALUES ('test', 'mock', 's1', ?1)",
        [stored["state"].as_str().unwrap()],
    )
    .unwrap();
    for text in stored["texts"].as_array().unwrap() {
        conn.execute(
            "INSERT INTO state_texts (id, text) VALUES (?1, ?2)",
            [text[0].as_str().unwrap(), text[1].as_str().unwrap()],
        )
        .unwrap();
    }
}

/// A baseline saved by the build that rendered history with the decay curve
/// keeps its bytes under the history line until something folds it: the
/// line runs only at a fold, and no format change makes a session fold.
/// `testdata/head-bytes-before-line.json` holds what that build saved just
/// before a restart and what it published after it. The same session here
/// restores that saved state and must publish and save exactly the same
/// bytes for a newer summary and for a memory change, neither of which folds.
#[test]
fn a_baseline_from_the_decay_curve_build_replays_byte_identical_until_a_fold() {
    let before: Vec<Value> =
        serde_json::from_str(include_str!("../testdata/head-bytes-before-line.json")).unwrap();
    assert_eq!(before[0]["state"], "refold for a large m[1]");
    let dir = scratch("head-bytes-before-line");
    let store = crate::store::Store::open(&dir.join("sessions.db")).unwrap();
    let (session, settings, _) = states_until_restart(&dir, &store);
    write_stored(&dir.join("sessions.db"), &before[0]["stored"]);
    let latest: View = serde_json::from_str(before[0]["view"].as_str().unwrap()).unwrap();
    let (restored, after) = states_after_restart(&session, Some(latest), &settings, &store, &dir);
    assert_eq!(after.len(), 2);
    for (earlier, now) in before[1..].iter().zip(&after) {
        assert_eq!(earlier["state"], now["state"]);
        for field in ["view", "baseline", "header", "stored"] {
            assert_eq!(
                earlier[field], now[field],
                "{}: {field} is not what the decay curve build wrote",
                now["state"]
            );
        }
    }

    // These few summaries render the same under the curve and the line. A
    // baseline whose history the line would render otherwise keeps its
    // bytes as well: only a fold renders the history again.
    let mut restored = restored;
    let rows: Vec<crate::summary::render::DecayRenderCompartment> = restored
        .summary_rows()
        .unwrap()
        .iter()
        .map(Into::into)
        .collect();
    let (curve, _) =
        crate::summary::render_before_line::render(&rows, 600.0, mc_tokenizer::estimate_tokens);
    let history = |m0: &str| {
        let start = m0.find("<session-history>").unwrap();
        let end = m0.find("</session-history>").unwrap();
        m0[start..end].to_owned()
    };
    let mut baseline = (**restored.baseline.as_ref().unwrap()).clone();
    let block = format!("<session-history>\n{curve}\n");
    let m0 = baseline.m0.replace(&history(&baseline.m0), &block);
    assert_ne!(*baseline.m0, *m0);
    baseline.m0 = m0.as_str().into();
    restored.baseline = Some(Arc::new(baseline));
    add_summary(&restored, 11, "Work after a baseline the curve rendered.");
    restored.load_summaries();
    restored.summary_unshown = true;
    record("newer summary", &mut restored, &settings, &store, &dir);
    assert_eq!(&*restored.baseline.as_ref().unwrap().m0, m0.as_str());
    restored.head_stale = true;
    record("head rebuilt", &mut restored, &settings, &store, &dir);
    assert_eq!(&*restored.baseline.as_ref().unwrap().m0, m0.as_str());
    restored.fold_due = true;
    record("fold", &mut restored, &settings, &store, &dir);
    assert_ne!(history(&restored.baseline.as_ref().unwrap().m0), block);
    drop((restored, session, store));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_baseline_with_group_counts_replays_byte_identical_until_a_fold() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let path = dir.join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let (mut session, mut settings) = head(dir);
    settings.history_budget_percentage = 0.005;
    for sequence in 4..=48 {
        add_summary(
            &session,
            sequence,
            "We read the parser and kept its diagnostics stable.",
        );
    }
    let entries = || {
        (1..=200).map(|n| {
            let mut entry = text(n, &format!("m{n}"));
            entry.written_at = 1_772_323_200_000 + n;
            entry
        })
    };
    session.load_summaries();

    // Capture the saved baseline and the runner's view from a build whose
    // day headings still include counts.
    if let Some(path) = std::env::var_os("MC_HEAD_BYTES_WITH_COUNTS_OUT") {
        session.index = crate::index::Index::starting_at(1);
        session.index.extend(entries());
        let state = record(
            "baseline with day counts",
            &mut session,
            &settings,
            &store,
            dir,
        );
        assert!(session
            .baseline
            .as_ref()
            .unwrap()
            .m0
            .contains(" summaries\n- "));
        std::fs::write(path, serde_json::to_string_pretty(&state).unwrap()).unwrap();
        return;
    }
    let old: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/head-bytes-with-group-counts.json"
        ))
        .unwrap(),
    )
    .unwrap();
    write_stored(&path, &old["stored"]);
    session.restore(store.load(&session.key).unwrap());
    session.latest = Some(serde_json::from_str(old["view"].as_str().unwrap()).unwrap());
    session.latest_unknown = false;
    // Restore the fixture's dated transcript so a later fold can date every summary.
    session.index = crate::index::Index::starting_at(1);
    session.index.extend(entries());
    session.index_ready = true;

    let old_m0 = session.baseline.as_ref().unwrap().m0.clone();
    assert!(old_m0.contains(" summaries\n- "));
    assert!(!session.head_shape_changed(&settings));
    let replayed = record("no rebuild", &mut session, &settings, &store, dir);
    assert!(replayed["view"].is_null());
    assert_eq!(replayed["baseline"], old["baseline"]);
    assert_eq!(
        serde_json::to_string(session.latest.as_ref().unwrap()).unwrap(),
        old["view"].as_str().unwrap()
    );

    session.fold_due = true;
    let folded = record("fold", &mut session, &settings, &store, dir);
    let new_m0 = &session.baseline.as_ref().unwrap().m0;
    assert!(
        new_m0
            .lines()
            .zip(new_m0.lines().skip(1))
            .any(|(heading, first)| {
                heading.starts_with("## ")
                    && heading.ends_with(" · 2026-03-01")
                    && first.starts_with("- ")
            }),
        "the fold must render a day heading without a count: {new_m0}"
    );
    assert!(!new_m0.contains(" summaries\n- "));
    assert!(folded["view"].is_string());
}

/// Captured on the integration revision immediately before the stretch store
/// (f5c471da89). Vary pressure enough to cover no history, title groups and
/// full bodies, rather than only comparing two executions of the same renderer.
#[test]
fn no_text_history_matches_the_integration_bytes_at_six_budgets() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let (mut session, mut settings) = head(dir.path());
    for sequence in 4..=24 {
        add_summary(
            &session,
            sequence,
            &"We chose a parser that preserves malformed source and reports it without guessing. "
                .repeat(2 + sequence as usize % 5),
        );
    }
    execute(
        &session,
        "UPDATE compartments SET importance=95 WHERE sequence=1",
    );
    session.load_summaries();
    let mut blocks = Vec::new();
    for budget_share in [0.00004, 0.0004, 0.001, 0.0025, 0.006, 0.04] {
        session.index = crate::index::Index::starting_at(1);
        session.index.extend((1..=100).map(|n| {
            let mut entry = text(n, &format!("m{n}"));
            entry.written_at = 1_772_323_200_000 + (n / 32) * 86_400_000 + n;
            entry
        }));
        settings.history_budget_percentage = budget_share;
        session.fold_due = true;
        record("no-text fold", &mut session, &settings, &store, dir.path());
        let m0 = &session.baseline.as_ref().unwrap().m0;
        let block = crate::summary::render::extract_m0_block(m0, "session-history").unwrap();
        blocks.push(block);
    }
    if let Some(path) = std::env::var_os("MC_NO_STRETCH_TEXT_BYTES_OUT") {
        std::fs::write(path, serde_json::to_string_pretty(&blocks).unwrap() + "\n").unwrap();
        return;
    }
    let pinned: Vec<String> = serde_json::from_str(include_str!(
        "summary/stretch/print/no-text-history-f5c471da89.json"
    ))
    .unwrap();
    // The pinned bytes predate the line that opens a block starting after
    // message 1. That line is added after the budget fit, so each block is
    // the pinned block with the line inserted when it starts later, and the
    // pinned block exactly otherwise: the empty block, and the two blocks
    // starting at message 1. Those two come from folds after folds that
    // showed the line, so a fold that brings message 1 back drops it.
    let older = |last: u32| {
        format!("<session-history>\nMessages 1-{last} are older than this history and are not shown. ctx_search finds them; ctx_expand(start, end) opens a range.\n")
    };
    let expected: Vec<String> = pinned
        .iter()
        .zip([None, Some(92), Some(80), Some(48), None, None])
        .map(|(block, last)| match last {
            Some(last) => block.replacen("<session-history>\n", &older(last), 1),
            None => block.clone(),
        })
        .collect();
    assert_eq!(expected.len(), 6);
    assert!(expected[1].starts_with(&format!("{}## 93-96 ", older(92))));
    assert!(expected[2].starts_with(&format!("{}## 81-84 ", older(80))));
    assert!(expected[3].starts_with(&format!("{}## 49-56 ", older(48))));
    assert!(expected[4].starts_with("<session-history>\n## 1-28 "));
    assert!(expected[5].starts_with("<session-history>\n## 1-4 "));
    assert_eq!(blocks, expected);
}

fn add_history_stretches(session: &Session, first: usize, last: usize) {
    let summaries = session.summary_rows().unwrap();
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            for index in first..=last {
                let input = crate::summary::stretch::writer_input(&summaries[index - 1..index]);
                conn.execute(
                    "INSERT INTO history_stretches (session_id, harness, stretch_index,
                    first_sequence, last_sequence, first_message, last_message, members,
                    input_tokens, input_fingerprint, created_at)
                 VALUES ('s1', 'mock', ?1, ?1, ?1, 4 * ?1 - 3, 4 * ?1, 1, 35000, ?2, 1)",
                    rusqlite::params![index as i64, crate::summary::stretch::fingerprint(&input)],
                )
                .map_err(|error| error.to_string())?;
            }
            Ok::<_, String>(())
        })
        .unwrap();
}

fn stretch_session(dir: &std::path::Path) -> (Session, Settings) {
    let (mut session, mut settings) = head(dir);
    settings.memory_enabled = false;
    settings.history_budget_percentage = 0.06;
    for sequence in 4..=144 {
        add_summary(
            &session,
            sequence,
            &"Recent work earns the history budget. ".repeat(16),
        );
    }
    execute(
        &session,
        "UPDATE compartments SET importance=1 WHERE sequence<=28;
         UPDATE compartments SET importance=95 WHERE sequence=1;
         UPDATE compartments SET importance=80, p2=p1, p3=p1, p4=p1 WHERE sequence>28;",
    );
    session.load_summaries();
    session.index = crate::index::Index::starting_at(1);
    session
        .index
        .extend((1..=580).map(|n| text(n, &format!("m{n}"))));
    (session, settings)
}

fn fold_test_head(session: &mut Session, settings: &Settings) -> Arc<Baseline> {
    session.fold_due = true;
    session.render_head(settings);
    let folded = session.next_baseline.take().unwrap();
    session.baseline = Some(folded.clone());
    session.fold_due = false;
    folded
}

#[test]
fn project_docs_use_the_same_fold_trigger_as_memory() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, mut settings) = head(dir.path());
    let start = fold_test_head(&mut session, &settings);
    assert!(start.m0.contains("<project-docs>"));
    assert!(!session.head_shape_changed(&settings));

    settings.project_docs_enabled = false;
    assert!(session.head_shape_changed(&settings));
    let off = fold_test_head(&mut session, &settings);
    assert!(!off.m0.contains("<project-docs>"));
    assert!(off.m0.contains("<project-memory"));
    assert!(!session.head_shape_changed(&settings));

    settings.project_docs_enabled = true;
    assert!(session.head_shape_changed(&settings));
    let on = fold_test_head(&mut session, &settings);
    assert!(on.m0.contains("<project-docs>"));
    assert!(!session.head_shape_changed(&settings));
}

fn printed_head_texts(baseline: &Baseline) -> usize {
    baseline.m0.matches("Stretch narrative").count()
}

#[test]
fn a_full_fold_stops_before_the_first_stretch_with_changed_input() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = stretch_session(dir.path());
    add_history_stretches(&session, 1, 3);
    execute(&session, "UPDATE history_stretches SET p2='Stale narrative', p4='Stale cue' WHERE stretch_index >= 2;
        UPDATE history_stretches SET p2='Valid narrative', p4='Valid cue' WHERE stretch_index = 1");
    let first = fold_test_head(&mut session, &settings);
    assert_eq!(first.printed_stretches.len(), 3);
    assert!(first.m0.contains("Stale"));

    execute(
        &session,
        "UPDATE compartments SET p2='Changed input', importance=95 WHERE sequence=2",
    );
    session.load_summaries();
    let rebuilt = fold_test_head(&mut session, &settings);
    assert!(
        !rebuilt.m0.contains("Stale"),
        "a fold printed text whose covered summary had changed"
    );
    assert_eq!(rebuilt.printed_stretches.len(), 1);
    assert!(rebuilt.m0.contains("Valid"));
    assert!(rebuilt
        .summary_items
        .iter()
        .any(|item| item.compartment_id == "2"));
    let stored =
        crate::summary::stretch::history_stretches(session.db.as_ref().unwrap(), "mock", "s1")
            .unwrap();
    assert_eq!(stored.len(), 3, "the fold must not delete stretch rows");
}

#[test]
fn stretch_first_fill_revert_and_restart_follow_the_frozen_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let (mut session, settings) = stretch_session(dir.path());
    add_history_stretches(&session, 1, 3);
    let without = fold_test_head(&mut session, &settings);
    execute(&session, "UPDATE history_stretches SET p2='Fuller Stretch narrative', p4='Stretch narrative' WHERE stretch_index <= 2");
    assert_eq!(fold_test_head(&mut session, &settings).m0, without.m0);
    execute(&session, "UPDATE history_stretches SET p2='Fuller Stretch narrative', p4='Stretch narrative' WHERE stretch_index = 3");
    let filled = fold_test_head(&mut session, &settings);
    assert_eq!(printed_head_texts(&filled), 3);
    assert!(!filled.m0.contains("## 1-4 · Work 1"));
    assert!(filled.printed_once);
    assert_eq!(filled.printed_stretches.len(), 3);
    assert!(filled
        .summary_items
        .iter()
        .all(|item| { item.compartment_id.parse::<i64>().unwrap() > 3 }));

    add_history_stretches(&session, 4, 4);
    let extended = fold_test_head(&mut session, &settings);
    assert_eq!(printed_head_texts(&extended), 3);
    assert_eq!(extended.m0, filled.m0);
    store.save(&session.key, &session.durable()).unwrap();
    let (mut restarted, _, _, _, _) = fixture();
    restarted.db = session.db.clone();
    restarted.project = session.project.clone();
    restarted.features.summarizer = true;
    restarted.load_summaries();
    restarted.restore(store.load(&session.key).unwrap());
    restarted.index.extend(session.index.entries().to_vec());
    restarted.index_ready = true;
    assert_eq!(restarted.baseline.as_ref().unwrap(), &extended);
    assert_eq!(fold_test_head(&mut restarted, &settings), extended);

    // All stretch rows survive this revert, including the one still waiting for text.
    session.forget_summaries_from(573);
    assert!(session.baseline.is_none());
    assert_eq!(
        printed_head_texts(&fold_test_head(&mut session, &settings)),
        0
    );
    execute(&session, "UPDATE history_stretches SET p2='Fuller Stretch narrative', p4='Stretch narrative' WHERE stretch_index = 4");
    assert_eq!(
        printed_head_texts(&fold_test_head(&mut session, &settings)),
        4
    );
    execute(&session, "UPDATE history_stretches SET p2=NULL, p4=NULL");
    let cleared = fold_test_head(&mut session, &settings);
    assert_eq!(printed_head_texts(&cleared), 0);
    assert!(!cleared.printed_once);
    assert!(cleared.printed_stretches.is_empty());
}

#[test]
fn a_stretch_read_error_keeps_the_applied_head_and_its_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let (mut session, settings) = stretch_session(dir.path());
    add_history_stretches(&session, 1, 3);
    execute(
        &session,
        "UPDATE history_stretches SET p2='Fuller Stretch narrative', p4='Stretch narrative'",
    );
    record("first fold", &mut session, &settings, &store, dir.path());
    let held = session.baseline.clone();
    assert!(held.as_ref().unwrap().printed_once);
    let expected: Vec<_> = session
        .latest
        .as_ref()
        .unwrap()
        .edits
        .iter()
        .filter(|edit| crate::summary::head::is_head(&edit.op))
        .map(|edit| edit.op.clone())
        .collect();
    assert!(!expected.is_empty());
    execute(&session, "DROP TABLE history_stretches");
    session.render_flushed_head_for_test(&settings);
    let delta = session.next_baseline.take().unwrap();
    assert!(delta.printed_once);
    assert!(Arc::ptr_eq(
        &delta.printed_stretches,
        &held.as_ref().unwrap().printed_stretches,
    ));
    session.fold_due = true;
    assert_eq!(session.render_head(&settings), expected);
    assert!(session.next_baseline.is_none());
    assert_eq!(session.baseline, held);
}

#[test]
fn a_head_without_a_context_db_handle_still_folds_its_held_summaries() {
    let dir = tempfile::tempdir().unwrap();
    let (mut attached, mut settings) = head(dir.path());
    settings.memory_enabled = false;
    let (mut detached, _, _, _, _) = fixture();
    detached.features.summarizer = true;
    detached.project = attached.project.clone();
    detached.summaries.replace(attached.summary_rows().unwrap());
    detached.index.extend(attached.index.entries().to_vec());
    assert!(detached.db.is_none());
    let expected = fold_test_head(&mut attached, &settings);
    assert!(expected.m0.contains("Work 3"));
    assert_eq!(fold_test_head(&mut detached, &settings), expected);
}
