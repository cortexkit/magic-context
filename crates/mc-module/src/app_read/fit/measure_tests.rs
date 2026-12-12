use super::*;
use std::mem::size_of_val;
use std::time::Instant;

#[test]
#[ignore = "reports fit costs on a large temporary store"]
fn fit_cost_at_sixty_thousand_candidates() {
    use crate::app_read::fixture_tests::{insert, PROJECT, T};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
    let mut conn = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    let tx = conn.transaction().unwrap();
    let content = "Keep the request independent of the application state. Read the stored record on the replica and use the exact model counter for each rendered line. The selected rows share one budget across the project, profile, and workspace. Leave enough room to preserve the most important constraints.";
    for id in 1..=60_000 {
        let text = format!("{id:05}: {content}");
        insert(&tx, id, "project", PROJECT, "CONSTRAINTS", &text, T);
        if id > 59_985 {
            tx.execute(
                "UPDATE memories SET mural_cue=?2,mural_cue_hash=?3 WHERE id=?1",
                params![
                    id,
                    format!("Fit cue {id}"),
                    crate::mural::content_hash(&text)
                ],
            )
            .unwrap();
        }
    }
    tx.commit().unwrap();
    for (name, model) in [
        ("estimate", None),
        ("exact", Some("anthropic/claude-opus-5-5")),
    ] {
        let counter = Counter::for_model(model);
        let request = Request {
            project: PROJECT.into(),
            session: None,
            context: None,
            model: model.map(Into::into),
            counter,
            memory: true,
            mural: Mural::ModelUnknown,
            chosen_at_ms: None,
            tokens: 20_000,
            source: "override",
            profile_tokens: 4_000,
            limit: 200,
            keyset: Keyset::new(METHOD, &Value::Null),
            after: None,
        };
        let first = Instant::now();
        let rows = StoredRows::read(&path, &request.shape(), T).unwrap();
        let sql = first.elapsed();
        let stage = rows.rank(None, counter, T as u64, || true).unwrap();
        let stage1 = first.elapsed();
        let second = Instant::now();
        let reply = request.answer(Some(&stage), T as u64).unwrap();
        let stage2 = second.elapsed();
        let bytes = size_of_val(&stage)
            + stage.ranked.heap_bytes()
            + stage.text.capacity() * size_of::<(i64, String)>()
            + stage.text.values().map(String::capacity).sum::<usize>()
            + stage.candidates.capacity() * size_of::<Candidate>()
            + stage
                .candidates
                .iter()
                .map(|row| {
                    row.category.capacity()
                        + row.source_project.as_ref().map_or(0, String::capacity)
                })
                .sum::<usize>()
            + stage.mural.capacity() * size_of::<crate::mural::Entry>()
            + stage
                .mural
                .iter()
                .map(|entry| entry.category.capacity() + entry.cue.capacity())
                .sum::<usize>();
        println!("{name} family={:?} rows={} bytes_per_row={} stage1={stage1:?} (SQL {sql:?}) stage2={stage2:?} result_bytes={bytes} counts={}", counter.family(), stage.candidates.len(), content.len() + 7, reply["counts"]);
    }
}
