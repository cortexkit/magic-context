use super::generated_history::{self as generated, Size, PROJECT};
use super::*;

const LARGE: Size = Size {
    main_messages: 230_000,
    main_summaries: 15_000,
    small_chats: 300,
    small_messages: 120,
    other_messages: 400_000,
    dims: 1024,
};

/// Prints where the time of a search goes on a store of the size a busy
/// project has. Run it with a release build.
#[test]
#[ignore = "a measurement on a large generated store"]
fn history_search_cost() {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let started = Instant::now();
    db.with_connection(|conn| generated::generate(conn, &LARGE));
    println!(
        "generated {} MB in {:?}",
        std::fs::metadata(&path).unwrap().len() / 1_000_000,
        started.elapsed()
    );
    let conn = Connection::open(&path).unwrap();
    let started = Instant::now();
    let history = History::for_keeper(&conn, PROJECT).unwrap();
    println!("scope {:?}", started.elapsed());
    let vector = generated::query_vector(LARGE.dims);
    let semantic = sources::Semantic {
        vector: &vector,
        model_id: "model",
        chunk_model_id: "model",
    };
    let mut coverage = messages::Coverage::default();
    coverage.for_snapshot(1);
    println!("resident {} MB before the first search", resident_mb());
    let mut copy = HistoryCopy::default();
    let mut totals = Vec::new();
    for input in generated::queries(24, &LARGE) {
        let started = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(600);
        let stop = Stop {
            deadline,
            message: "timed out",
        };
        copy.sync(&conn, &history, stop).unwrap();
        let level = started.elapsed();
        let mut timing = HistorySearchTiming::new(deadline);
        copy.search(stop, |copy| {
            history.prepare_for_keeper(
                &conn,
                &input,
                Some(semantic),
                copy,
                &mut coverage,
                &mut timing,
            )
        })
        .unwrap()
        .render(&history.scope, None, false, None, |_| "", "disabled");
        println!(
            "total {:?} copy {level:?} words {:?} vectors {:?} {:?} bytes {input}",
            started.elapsed(),
            timing.fts,
            timing.vector,
            copy.bytes(),
        );
        totals.push(started.elapsed());
    }
    let held = resident_mb();
    drop(copy);
    println!("resident {held} MB, {} MB without the copy", resident_mb());
    println!("first {:?}", totals.remove(0));
    totals.sort_unstable();
    println!(
        "later: median {:?}, slowest {:?}",
        totals[totals.len() / 2],
        totals.last().unwrap()
    );
}

/// The process's memory, where the system says it.
fn resident_mb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| {
            line.strip_prefix("VmRSS:")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(0)
        / 1_024
}
