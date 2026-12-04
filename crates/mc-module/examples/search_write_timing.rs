//! Run the production indexer or mover on a closed copy of the store.

#[cfg(not(feature = "context-db-timing"))]
fn main() -> Result<(), &'static str> {
    Err("build the search_write_timing example with --features context-db-timing")
}

#[cfg(feature = "context-db-timing")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use cortexkit_role_compaction::read::Entry;
    use mc_module::{
        context_db::ContextDb,
        move_in::{move_in, MoveRequest},
        pass::Settings,
        search::messages,
        search_write_timing,
        store::Store,
    };
    use std::{io, path::Path};

    const USAGE: &str = "search_write_timing append|reconcile /absolute/store-copy HARNESS SESSION < entries.json\nsearch_write_timing move /absolute/store-copy < move-request.json";
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let (path, index) = match args.as_slice() {
        [verb, dir, harness, session] if matches!(verb.as_str(), "append" | "reconcile") => {
            (dir, Some((verb, harness, session)))
        }
        [verb, dir] if verb == "move" => (dir, None),
        _ => return Err(USAGE.into()),
    };
    let dir = Path::new(path);
    if !dir.is_absolute() || !dir.join("context.db").is_file() {
        return Err(
            "pass an absolute path to a closed, disposable store copy with context.db".into(),
        );
    }
    let db = ContextDb::open_for_move(&dir.join("context.db"))?;
    let recorder = search_write_timing::record();
    if let Some((verb, harness, session)) = index {
        let entries: Vec<Entry> = serde_json::from_reader(io::stdin().lock())?;
        db.with_connection(|conn| {
            if verb == "reconcile" {
                messages::reconcile_for_timing(conn, harness, session, &entries)
            } else {
                messages::index(conn, harness, session, &entries)
            }
        })?;
    } else {
        let state = dir.join("sessions.db");
        if !state.is_file() {
            return Err("the move copy must also contain sessions.db".into());
        }
        let request: MoveRequest = serde_json::from_reader(io::stdin().lock())?;
        move_in(
            db,
            &Store::open_for_move(&state)?,
            &Settings::default().into(),
            &request,
        )?;
    }
    println!("phase\trows\ttext_bytes\thold_ms\tthread_cpu_ms");
    for sample in recorder.take() {
        let cpu = sample.cpu.map_or("n/a".into(), |cpu| {
            format!("{:.3}", cpu.as_secs_f64() * 1000.0)
        });
        println!(
            "{}\t{}\t{}\t{:.3}\t{}",
            sample.phase,
            sample.rows,
            sample.text_bytes,
            sample.held.as_secs_f64() * 1000.0,
            cpu
        );
    }
    Ok(())
}
