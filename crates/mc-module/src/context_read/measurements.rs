use super::generated_tests::{Generated, HARNESS, SAVED, UNSAVED};
use super::{json, Reader};
use crate::config::{Config, Loader};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

type Timings = BTreeMap<&'static str, Vec<Duration>>;
thread_local! {
    static TIMINGS: RefCell<Option<Timings>> = const { RefCell::new(None) };
    static KNOWN_TABLES: RefCell<Option<Vec<(String, Duration)>>> = const { RefCell::new(None) };
}

pub(super) struct Span(Option<(&'static str, Instant)>);

pub(super) fn span(name: &'static str) -> Span {
    Span(TIMINGS.with_borrow(|timings| timings.as_ref().map(|_| (name, Instant::now()))))
}

pub(super) fn known_table(name: &str, started: Instant) {
    KNOWN_TABLES.with_borrow_mut(|tables| {
        if let Some(tables) = tables {
            tables.push((name.to_owned(), started.elapsed()));
        }
    });
}

pub(super) fn begin_known_tables() {
    KNOWN_TABLES.with_borrow_mut(|tables| *tables = Some(Vec::new()));
}

pub(super) fn finish_known_tables() -> Vec<(String, Duration)> {
    KNOWN_TABLES.with_borrow_mut(|tables| tables.take().unwrap())
}

#[test]
#[ignore = "manual read-only timing with explicitly supplied paths"]
fn live_timing() {
    let paths = [
        "MC_CONTEXT_READ_CONTEXT_DB",
        "MC_CONTEXT_READ_SESSIONS_DB",
        "MC_CONTEXT_READ_CONFIG",
    ]
    .map(|name| {
        std::env::var_os(name)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    });
    let ([Some(context), Some(store), Some(config)], Ok(sessions)) =
        (paths, std::env::var("MC_CONTEXT_READ_SESSIONS"))
    else {
        return;
    };
    let reader = Reader {
        context: Some(context),
        store: Some(store),
        config: Arc::new(Config::Files(Loader::with_user_path(config))),
        projects: Default::default(),
        gate: Default::default(),
        packs: Default::default(),
    };
    for (chat, key) in sessions
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|key| !key.is_empty())
        .enumerate()
    {
        let (harness, session) = key.split_once(':').expect("expected harness:session");
        assert!(
            !harness.is_empty() && !session.is_empty(),
            "expected non-empty harness and session"
        );
        for pass in 1..=2 {
            for (method, variant) in [
                ("context.summaries", None),
                ("context.summaries", Some(16)),
                ("context.memories", None),
            ] {
                let mut params = json!({"session": {"harness": harness, "session": session}, "budget_tokens": 4096});
                if method == "context.memories" {
                    params["purpose"] = json!("bias");
                } else if let Some(newest) = variant {
                    params["newest"] = json!(newest);
                }
                let request =
                    serde_json::to_vec(&json!({"method": method, "params": params})).unwrap();
                begin();
                begin_known_tables();
                let start = Instant::now();
                let reply = reader.read(&request);
                let total = start.elapsed().as_secs_f64() * 1000.0;
                let status = reply.as_ref().err().map_or("ok", |err| err.code.as_str());
                println!(
                    "chat {} pass {pass}: {method} newest={variant:?}: {status}, {total:.3} ms",
                    chat + 1
                );
                for (stage, duration) in finish() {
                    println!("  {stage:<42} {:9.3} ms", duration.as_secs_f64() * 1000.0);
                }
                let mut tables = finish_known_tables();
                tables.sort_unstable_by_key(|(_, elapsed)| std::cmp::Reverse(*elapsed));
                for (table, elapsed) in tables.into_iter().take(3) {
                    println!(
                        "  known: {table:<35} {:9.3} ms",
                        elapsed.as_secs_f64() * 1000.0
                    );
                }
            }
        }
    }
}

fn begin() {
    TIMINGS.with_borrow_mut(|timings| *timings = Some(Timings::new()));
}

fn finish() -> impl Iterator<Item = (&'static str, Duration)> {
    TIMINGS
        .with_borrow_mut(|timings| timings.take().unwrap())
        .into_iter()
        .map(|(stage, durations)| (stage, durations.into_iter().sum()))
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some((name, start)) = self.0 {
            let elapsed = start.elapsed();
            TIMINGS.with_borrow_mut(|timings| {
                timings
                    .as_mut()
                    .unwrap()
                    .entry(name)
                    .or_default()
                    .push(elapsed);
            });
        }
    }
}

#[test]
#[ignore = "manual release-build read-cost measurement"]
fn generated_context_read_cost() {
    let fixture = Generated::new(4_300, 2_000, 550);
    fixture.fill_sessions_store();
    let reader = &fixture.reader;
    let context = super::open(reader.context.as_deref().unwrap()).unwrap();
    let bytes: i64 = context.query_row(
        "SELECT sum(length(content)+length(p1)+length(p2)+length(p3)+length(p4)) FROM compartments WHERE session_id=?1",
        [SAVED], |row| row.get(0),
    ).unwrap();
    let store = super::open(reader.store.as_deref().unwrap()).unwrap();
    let (states, state_bytes): (i64, i64) = store
        .query_row(
            "SELECT count(*),sum(length(state)) FROM sessions",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let (contexts, context_bytes): (i64, i64) = store
        .query_row(
            "SELECT count(*),sum(length(context)) FROM memory_contexts",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    println!("summary text: {bytes} bytes per chat; {states} saved states: {state_bytes} bytes; {contexts} memory contexts: {context_bytes} bytes");

    for (name, session, purpose, newest) in [
        ("memories", SAVED, Some("bias"), None),
        ("summaries saved", SAVED, None, None),
        ("summaries saved newest 16", SAVED, None, Some(16)),
        ("summaries unsaved", UNSAVED, None, None),
    ] {
        let run = || {
            reader
                .query(HARNESS, session, purpose, 4096, newest)
                .unwrap()
        };
        let start = Instant::now();
        let answer = run(); // Warm the database page cache and tokenizer before sampling steady state.
        let first = start.elapsed().as_secs_f64() * 1000.0;
        let field = if purpose.is_some() {
            "memories"
        } else {
            "summaries"
        };
        let count = answer[field].as_array().unwrap().len();
        assert!(count > 0);
        let mut timings = Timings::new();
        for _ in 0..5 {
            begin();
            std::hint::black_box(run());
            for (stage, duration) in finish() {
                timings.entry(stage).or_default().push(duration);
            }
        }
        println!("{name} ({count} items): first {first:.3} ms, median of 5 warmed reads");
        for (stage, mut durations) in timings {
            durations.sort_unstable();
            println!(
                "  {stage:<42} {:9.3} ms",
                durations[durations.len() / 2].as_secs_f64() * 1000.0
            );
        }
    }
}
