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

/// Time the session tool, not the project-wide lab search. Compare revisions
/// with the same generated history and list of already-visible summaries.
#[test]
#[ignore = "times the session tool over a large generated history"]
fn session_search_with_visible_summaries_cost() {
    const SIZE: Size = Size {
        main_messages: 25_000,
        main_summaries: 1_500,
        small_chats: 16,
        small_messages: 120,
        other_messages: 30_000,
        dims: 512,
    };
    let scratch = tempfile::tempdir().unwrap();
    let db =
        crate::context_db::ContextDb::create_for_tests(&scratch.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        generated::generate(conn, &SIZE);
        conn.execute(
            "INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,project_path,harness,window_index,
                start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
             SELECT compartment_id,session_id,project_path,harness,?1,start_ordinal,end_ordinal,
                chunk_hash,model_id,dims,vector,created_at
             FROM compartment_chunk_embeddings WHERE session_id=?2",
            rusqlite::params![crate::chunk_embedding::SUMMARY_WINDOW as i64, generated::MAIN],
        ).unwrap();
        let visible_summaries: Vec<i64> = (1..=SIZE.main_summaries).step_by(15).collect();
        let vector = generated::query_vector(SIZE.dims);
        let mut scope = crate::search::Scope {
            harness: "mock", session: generated::MAIN, project: Some(PROJECT), workspace: None, agent: None,
            memory_reader: Default::default(), cutoff: i64::MAX, visible_messages: None, visible_summaries,
            seen: &BTreeMap::new(), memory_enabled: false, git_commits_enabled: true, git_repository: Some(true),
            semantic: None,
        };
        let mut inputs = generated::queries(16, &SIZE);
        inputs.extend([serde_json::json!({"query":"when", "sources":["message"]}),
            serde_json::json!({"query":"the tool", "sources":["message"]})]);
        for semantic in [false, true] {
            scope.semantic = semantic.then_some(sources::Semantic {
                vector: &vector, model_id: "model", chunk_model_id: "model",
            });
            let mut coverage = messages::Coverage::default();
            coverage.for_snapshot(1);
            let mut samples = Vec::new();
            for round in 0..4 {
                let start = Instant::now();
                for input in &inputs {
                    let prepared = crate::search::prepare(conn, &mut coverage, &scope, input, None).unwrap();
                    std::hint::black_box(crate::search::render_reply(None, &scope, prepared, ""));
                }
                if round > 0 {
                    samples.push(start.elapsed().as_secs_f64() * 1_000.0 / inputs.len() as f64);
                }
            }
            samples.sort_by(f64::total_cmp);
            println!("session search: semantic={semantic}, {} queries per batch, median batch mean {:.3} ms/query, samples {samples:.3?}", inputs.len(), samples[1]);
        }
    });
}
