//! What a ride costs in a very long chat: a live index of thousands of
//! messages, hundreds of carried edits, 4,800 summaries and 4,000 memories.
//!
//! [`ride_stages`] prints how long each stage of the build takes, from the
//! ride to the saved state; run it in release mode. The other test rides a
//! smaller chat of the same make and counts work, never time.

use super::*;
use crate::count::BYTES_COUNTED;
use cortexkit_role_compaction::part::{Seal, ToolPart, ToolStatus};
use rusqlite::params;

/// Sizes of a generated chat.
#[derive(Clone, Copy, Debug)]
struct Sizes {
    live: u64,
    /// How many texts of the live window the applied view already drops.
    carried: usize,
    summaries: u64,
    memories: u64,
    window: u64,
    memory_budget: u64,
}

const LONG: Sizes = Sizes {
    live: 5_000,
    carried: 120,
    summaries: 4_800,
    memories: 4_000,
    window: 1_000_000,
    memory_budget: 24_000,
};

/// The messages one summary covers.
const COVERED: u64 = 4;
const MEMORY_BYTES: usize = 250;
const DAY_MS: u64 = 86_400_000;
const STARTED: u64 = 1_700_000_000_000;

/// Prose that never repeats, so a tokenizer finds nothing it just counted.
/// The same seed gives the same text.
fn prose(seed: u64, bytes: usize) -> String {
    const WORDS: [&str; 32] = [
        "the", "build", "keeps", "session", "a", "stable", "prefix", "cache", "when", "worker",
        "returns", "index", "rewrites", "of", "store", "before", "test", "fails", "and", "module",
        "reads", "summary", "without", "lock", "message", "view", "after", "restart", "in",
        "runner", "checks", "is",
    ];
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut text = String::with_capacity(bytes + 16);
    while text.len() < bytes {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        if state.is_multiple_of(11) {
            text.push_str(&format!("`src/part_{}.rs` ", state % 9_973));
        } else {
            text.push_str(WORDS[(state >> 8) as usize % WORDS.len()]);
            text.push(' ');
        }
    }
    text.trim_end().to_owned()
}

fn written_at(ordinal: u64) -> u64 {
    STARTED + ordinal * DAY_MS / 200
}

/// Message `n` of the live window: a person's words once in twelve, else a
/// step with a text. One step in 24 made a call, so the calls the age sweep
/// drops stay in the hundreds, and a few hold signed reasoning.
fn live_message(n: u64) -> Entry {
    let text = |bytes: usize| {
        let mut part = Part::new(
            "text",
            PartBody::Text {
                text: prose(n, bytes).into(),
            },
        );
        part.tag = Some(n * 2);
        part
    };
    let mid = format!("m{n}");
    if n.is_multiple_of(12) {
        return Entry::new(n, mid, Role::User, written_at(n), vec![text(400)]);
    }
    let mut parts = Vec::new();
    if n % 240 == 5 {
        let thought = PartBody::Reasoning {
            text: None,
            text_bytes: Some(900),
        };
        parts.push(Part::new("thought", thought).with_seal(Seal::Signed));
    }
    parts.push(text(160));
    if n % 24 == 6 {
        let mut call = ToolPart::new(
            format!("call-{n}"),
            "bash",
            serde_json::json!({"command": prose(n, 80)}),
            ToolStatus::Completed,
        );
        call.output_bytes = Some(3_000 + n % 7 * 900);
        let mut call = Part::new("call", PartBody::Tool(call));
        call.tag = Some(n * 2 + 1);
        parts.push(call);
    }
    Entry::new(n, mid, Role::Assistant, written_at(n), parts)
}

/// The text of the first step at or after message `n`.
fn step_text(n: u64) -> (String, String) {
    let n = if n.is_multiple_of(12) { n + 1 } else { n };
    (format!("m{n}"), "text".to_owned())
}

/// A head session as it stands before a ride: summaries through the cut, the
/// live window after it, a view with its head, its cut and `carried` drops
/// applied, and every time and memory in the stores.
fn long_chat(dir: &std::path::Path, sizes: Sizes) -> (Session, Settings) {
    const FIRST_MEMORY: i64 = 8_000_000_000;
    let (mut session, _, _, _, mut settings) = fixture();
    settings.memory_budget_tokens = sizes.memory_budget;
    session.features = crate::preset::features(crate::catalog::Preset::Head.as_str()).unwrap();
    session.preset = crate::catalog::Preset::Head;
    session.conditions.model = ModelRef::new("anthropic", "claude-opus-5-5");
    session.conditions.context_window = sizes.window;
    session.conditions.output_reserve = sizes.window / 10;
    session.conditions.rules = ProviderRules::new(SignedParts::None, EditCost::Suffix);
    let db = ContextDb::create_for_tests(&dir.join("mc.db")).unwrap();
    let store = Arc::new(crate::store::Store::open(&dir.join("sessions.db")).unwrap());
    std::fs::write(dir.join("ARCHITECTURE.md"), prose(1, 30_000)).unwrap();
    session.project = Some(Project {
        id: "own".into(),
        root: dir.to_string_lossy().into(),
    });
    let cut = sizes.summaries * COVERED;
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for sequence in 1..=sizes.summaries {
            let (start, end) = ((sequence - 1) * COVERED + 1, sequence * COVERED);
            let text = |slot: u64, bytes| prose(1_000_000 * slot + sequence, bytes);
            tx.execute(
                "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                    start_message_id, end_message_id, title, content, p1, p2, p3, p4, importance, created_at)
                 VALUES ('s1','mock',?1,?2,?3,?4,?5,?6,?7,?7,?8,?9,?10,?11,?1)",
                params![
                    sequence as i64, start as i64, end as i64,
                    format!("m{start}"), format!("m{end}"),
                    text(1, 60), text(2, 1_500), text(3, 700), text(4, 260), text(5, 90),
                    (sequence * 37 % 100 + 1) as i64
                ],
            )
            .unwrap();
        }
        for n in 0..sizes.memories {
            let category = [("swe:project-rules", "PROJECT_RULES"), ("swe:architecture", "ARCHITECTURE"), ("swe:naming", "NAMING")][n as usize % 3];
            tx.execute(
                "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                    normalized_hash, importance, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (?1,'project','own',?2,?3,?4,?5,?6,1,1,1,1)",
                params![
                    FIRST_MEMORY + n as i64, category.0, category.1,
                    prose(9_000_000 + n, MEMORY_BYTES), format!("h{n}"), (n * 31 % 100) as i64
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    });
    write_stretches(&db, sizes.summaries);
    let times: Vec<_> = (1..=cut)
        .map(|n| crate::app_read::IndexRow {
            mid: format!("m{n}"),
            ordinal: n,
            at_ms: written_at(n),
        })
        .collect();
    store.save_app_index(&session.key, &times, None).unwrap();
    session.db = Some(Arc::new(db));
    session.store = Some(store);
    session.load_summaries();
    // The index starts at the message the applied view cuts through.
    session.index = Index::starting_at(cut);
    session
        .index
        .extend((cut..=cut + sizes.live).map(live_message));
    session.index_ready = true;
    session.fold_due = true;
    accept_applied(&mut session, &settings);
    session.queued = (0..sizes.carried as u64)
        .map(|n| step_text(cut + 1 + n * 2))
        .collect();
    accept_applied(&mut session, &settings);
    assert_eq!(session.cut, Some(cut));
    (session, settings)
}

/// One closed stretch with all its texts per hundred summaries.
fn write_stretches(db: &ContextDb, summaries: u64) {
    let rows = db.compartments("mock", "s1").unwrap();
    db.with_connection(|conn| {
        let hundreds = rows.as_chunks::<100>().0;
        for (index, covered) in hundreds.iter().enumerate().take(summaries as usize / 100 - 1) {
            let input = crate::summary::stretch::writer_input(covered);
            let text = |slot: u64, tokens: usize| prose(50_000_000 * slot + index as u64, tokens * 4);
            conn.execute(
                "INSERT INTO history_stretches (session_id, harness, stretch_index, first_sequence,
                    last_sequence, first_message, last_message, members, input_tokens,
                    input_fingerprint, created_at, p1, p2, p3, p4, p1_tokens, p2_tokens, p3_tokens,
                    p4_tokens, model, written_at)
                 VALUES ('s1','mock',?1,?2,?3,?4,?5,100,35000,?6,1,?7,?8,?9,?10,2800,1200,400,120,'m',1)",
                params![
                    index as i64 + 1, covered[0].sequence, covered[99].sequence,
                    covered[0].start_message, covered[99].end_message,
                    crate::summary::stretch::fingerprint(&input),
                    text(1, 2_800), text(2, 1_200), text(3, 400), text(4, 120)
                ],
            )
            .unwrap();
        }
    });
}

fn accept_applied(session: &mut Session, settings: &Settings) -> View {
    let (view, _) = session.build(settings, None, true, None);
    let view = view.expect("a view");
    session.accept(view.clone());
    confirm(session, &view);
    view
}

fn confirm(session: &mut Session, view: &View) {
    session.settle_unconfirmed(
        Some(&AppliedView::new(view.version, view.checksum.clone())),
        &[],
    );
}

/// The runner reports a new tool list before its next request.
fn surface_ride(session: &Session) -> RideRequest {
    let mut conditions = session.conditions.clone();
    // Below every threshold: only the changed tool list lets this rebuild.
    conditions.last_prompt_tokens = Some(conditions.context_window / 3);
    let mut ride = RideRequest::new(vec![RideCause::SurfaceChange], 2_000, conditions);
    ride.applied_view = session
        .latest
        .as_ref()
        .map(|view| AppliedView::new(view.version, view.checksum.clone()));
    ride
}

/// What the worker does with a ride: build, save, answer, log. Returns the
/// view, how long the runner waited, and the stages.
fn ride_and_save(
    session: &mut Session,
    settings: &Settings,
) -> (View, std::time::Duration, String) {
    let ride = surface_ride(session);
    let began = std::time::Instant::now();
    let view = session.ride(settings, &ride).expect("a view");
    let durable = session.durable_with_witness();
    let store = session.store.clone().unwrap();
    store.save(session.key(), &durable).unwrap();
    let waited = began.elapsed();
    let stages = crate::build_timing::stages_of_the_built_view();
    session.refusal_summary(settings);
    confirm(session, &view);
    (view, waited, stages)
}

/// Two more messages in the transcript, and one more text the agent let go,
/// so the next ride has something to land.
fn step(session: &mut Session) {
    let newest = session.index.entries().last().unwrap().ordinal;
    session
        .index
        .extend([live_message(newest + 1), live_message(newest + 2)]);
    session.queued.insert(step_text(newest - 100));
}

const SHORTER: Sizes = Sizes {
    live: 240,
    carried: 20,
    summaries: 400,
    memories: 4_000,
    window: 200_000,
    memory_budget: 4_000,
};

/// A second ride counts the history it joins, and no memory line, summary
/// or stretch that the build before it counted. Counting every memory again
/// alone would take more than the bound allows.
#[test]
fn a_ride_counts_the_texts_that_changed_not_the_whole_history() {
    let dir = scratch("ride-cost");
    let (mut session, settings) = long_chat(&dir, SHORTER);
    step(&mut session);
    BYTES_COUNTED.set(0);
    let (view, _, stages) = ride_and_save(&mut session, &settings);
    let counted = BYTES_COUNTED.get();
    let memories = SHORTER.memories * MEMORY_BYTES as u64;
    println!(
        "{counted} bytes counted for a view of {} edits, {memories} bytes of memories; {stages}",
        view.edits.len()
    );
    assert!(counted < memories, "{counted} bytes counted");
    for stage in [
        "head.memories",
        "head.summaries",
        "head.memory_choice",
        "head.history",
        "build.lanes",
        "view.next",
        "view.checksum",
        "publish.accept",
        "save",
    ] {
        assert!(
            stages.contains(&format!("{stage}=")),
            "{stage} is missing from {stages}"
        );
    }
    drop(session);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A ride whose build took half a second says where the time went, once,
/// after the view was saved, and quotes nothing of the chat.
#[test]
fn a_slow_ride_logs_its_stages_and_no_text() {
    const LINE: &str = "ck-mc slow view build";
    let dir = scratch("ride-log");
    let sizes = Sizes {
        summaries: 200,
        memories: 50,
        ..SHORTER
    };
    let (mut session, settings) = long_chat(&dir, sizes);
    step(&mut session);
    let (_, log) = crate::test_log::logged(|| {
        let ride = surface_ride(&session);
        session.ride(&settings, &ride).expect("a view");
        crate::build_timing::begun_earlier(std::time::Duration::from_millis(700));
        session.refusal_summary(&settings);
        session.refusal_summary(&settings);
    });
    let written: Vec<&str> = log.lines().filter(|line| line.contains(LINE)).collect();
    let [line] = written[..] else {
        panic!("one line for one ride: {log}");
    };
    assert!(line.contains("ride") && line.contains("rest="), "{line}");
    assert!(!line.contains("src/part_"), "{line}");
    drop(session);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Run with `cargo test --release -p mc-module --lib ride_stages -- --ignored --nocapture`.
#[test]
#[ignore = "opt-in wall-clock stages of a ride in a very long chat"]
fn ride_stages() {
    for live in [1_000, 5_000] {
        let dir = scratch("ride-stages");
        let (mut session, settings) = long_chat(&dir, Sizes { live, ..LONG });
        for round in 0..6 {
            if round == 0 {
                // As after a restart: the session keeps no count of its
                // summaries and stretches.
                session.summaries = Default::default();
                session.load_summaries();
                session.head_summaries = None;
            }
            step(&mut session);
            BYTES_COUNTED.set(0);
            let (view, waited, stages) = ride_and_save(&mut session, &settings);
            println!(
                "RIDE live {live} round {round}: {} ms, {} edits, {} view bytes, {} bytes counted; us: {stages}",
                waited.as_millis(),
                view.edits.len(),
                serde_json::to_vec(&view).unwrap().len(),
                BYTES_COUNTED.get(),
            );
        }
        // One appended message while the search worker holds a snapshot.
        let snapshot = session.index.snapshot();
        let newest = session.index.entries().last().unwrap().ordinal;
        let entry = live_message(newest + 1);
        let began = std::time::Instant::now();
        session.index.extend([entry]);
        println!(
            "APPEND live {live}: {:?} with a held snapshot of {} entries",
            began.elapsed(),
            snapshot.len()
        );
        drop(session);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
