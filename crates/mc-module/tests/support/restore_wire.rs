//! The first start after `ck restore`, under a real daemon: the module
//! registers, brings the stores in, and only then takes requests.

use cortexkit_restore::folder::{Handoff, Restored, RestoredStatus};

use super::*;

const KEPT: &str = "Written here after the backup was made.";

fn memories(data: &Path) -> Vec<String> {
    let db = rusqlite::Connection::open_with_flags(
        data.join("mc.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let mut read = db.prepare("SELECT content FROM memories").unwrap();
    let rows = read.query_map([], |row| row.get(0)).unwrap();
    rows.map(Result::unwrap).collect()
}

/// The daemon of this test doesn't know the restore run. That names no lost
/// Fonso, so everything that was only here is kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the daemon and mock runner binaries; run through scripts/wire-gate.sh"]
async fn a_module_serves_after_it_took_over_restored_stores() {
    let home = Root(std::env::temp_dir().join(format!(
        "mc-restore-wire-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )));
    let data = home.0.join("data/cortexkit/magic-context");
    let undo = home.0.join("undo");
    for folder in [&data, &undo] {
        fs::create_dir_all(folder).unwrap();
        mc_module::context_db::ContextDb::create_for_tests(&folder.join("mc.db")).unwrap();
        drop(mc_module::store::Store::open(&folder.join("sessions.db")).unwrap());
    }
    let db = rusqlite::Connection::open(undo.join("mc.db")).unwrap();
    // The search index's triggers call it. It changes only Chinese, Japanese
    // and Korean text, and this memory has none.
    db.create_scalar_function(
        "mc_cjk_split",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8,
        |call| call.get::<String>(0),
    )
    .unwrap();
    db.execute(
        "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                normalized_hash, importance, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (1, 'project', 'pj-restore', 'swe:architecture', 'ARCHITECTURE', ?1,
                'only-here', 65, 1, 2, 3, 3)",
        [KEPT],
    )
    .unwrap();
    drop(db);
    let handoff = Handoff::new(PROVIDER, vec![])
        .with_restore_run("rr_wire")
        .with_undo(undo.to_str().unwrap());
    Restored::write(&data, &handoff, 1).unwrap();
    assert!(memories(&data).is_empty());

    let stack = start_stack_with(
        Path::new(env!("CARGO_BIN_EXE_ck-mc")),
        Some(&home.0.join("data")),
        None,
        false,
    );
    let request = PlayRequest {
        config: config("worker"),
        steps: vec![
            Step::User {
                text: "Review the module.".into(),
            },
            answer(),
        ],
    };
    let report = play(&stack, &request).await;
    assert!(report.model_errors.is_empty(), "{:?}", report.model_errors);
    assert!(report.refusals.is_empty(), "{:?}", report.refusals);
    assert!(report.call_errors.is_empty(), "{:?}", report.call_errors);
    assert_eq!(Restored::status(&data).unwrap(), RestoredStatus::TakenOver);
    assert_eq!(memories(&data), [KEPT]);
}
