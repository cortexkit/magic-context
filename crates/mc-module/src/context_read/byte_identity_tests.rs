use super::generated_tests::{Generated, HARNESS, SAVED, UNSAVED};
use super::*;

// The original selection, kept separate from the optimized selector. For a
// saved head it still reads every source row, not just the head's sequences.
fn original(
    reader: &Reader,
    session: &str,
    purpose: Option<&str>,
    budget: u64,
    newest: Option<u64>,
) -> Reply {
    let (mut snapshot, _) = reader.snapshot(HARNESS, session, purpose, newest)?;
    if purpose.is_none() && newest.is_none() && snapshot.shown_summaries.is_some() {
        let conn = open(reader.context.as_deref().unwrap())?;
        snapshot.summaries =
            ContextDb::read_compartments(&conn, HARNESS, session).map_err(|_| unavailable())?;
    }
    let counter = Counter::for_model(snapshot.model.as_deref());
    let settings = reader.config.resolve_for_project(
        snapshot.config_root.as_deref(),
        snapshot.project.as_ref().map(|project| project.id.as_str()),
        snapshot.model.as_deref().unwrap_or(""),
        snapshot.usable,
    );
    let mut answer = counted_by(counter);
    if let Some(purpose) = purpose {
        let memories =
            if purpose != "front" && settings.memory_enabled && snapshot.project.is_some() {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |time| time.as_millis() as i64);
                let chosen = crate::head_memories::choose(
                    &snapshot.memories,
                    &crate::head_memories::classes_for(None),
                    counter,
                    &crate::head_memories::budget(budget, 0),
                    now,
                );
                chosen
                    .ids
                    .iter()
                    .filter_map(|id| snapshot.memories.iter().find(|row| row.id == *id))
                    .collect()
            } else {
                Vec::new()
            };
        answer["memories"] = Value::Array(memories.into_iter().map(|row| {
            json!({"id": row.id, "category": row.tag, "text": row.content, "tokens": counter.count(&row.content)})
        }).collect());
        return Ok(answer);
    }
    let folded = (newest.is_none() && snapshot.shown_summaries.is_none()).then(|| {
        let history_budget = (snapshot.usable as f64 * settings.execute_threshold_percentage
            / 100.0
            * settings.history_budget_percentage) as u64;
        head::fold(
            &head::Inputs {
                counter,
                summaries: &snapshot.summaries,
                docs: "",
                rows: &[],
                classes: &HashMap::new(),
                categories: crate::memory_categories::Categories::bundled(),
                guide_at: None,
                now_ms: 0,
                gone: &[],
                history_budget_tokens: history_budget,
                history_local_budget_tokens: render::history_local_budget(
                    history_budget as f64,
                    snapshot.model.as_deref(),
                ) as u64,
                memory_budget_tokens: 0,
                profile_budget_tokens: 0,
            },
            None,
        )
    });
    let items = snapshot.shown_summaries.as_deref().or_else(|| {
        folded
            .as_ref()
            .map(|baseline| baseline.summary_items.as_ref())
    });
    let by_sequence = items.map(|_| {
        snapshot
            .summaries
            .iter()
            .map(|summary| (summary.sequence, summary))
            .collect::<HashMap<_, _>>()
    });
    let count = items.map_or(snapshot.summaries.len(), |items| items.len());
    let mut used = 0;
    let mut summaries = Vec::new();
    for index in (0..count).rev() {
        let (summary, tier) = if let Some((items, by_sequence)) = items.zip(by_sequence.as_ref()) {
            let item = &items[index];
            let Some(summary) = item
                .compartment_id
                .parse()
                .ok()
                .and_then(|id| by_sequence.get(&id))
            else {
                continue;
            };
            (*summary, item.tier)
        } else {
            (&snapshot.summaries[index], 1)
        };
        let text = render::render_compartment_at_tier(
            &render::DecayRenderCompartment::from(summary),
            tier,
        );
        let tokens = counter.count(&text);
        if used + tokens > budget {
            break;
        }
        used += tokens;
        summaries.push(json!({"id": summary.sequence.to_string(), "start": summary.start_message, "end": summary.end_message, "title": summary.title, "text": text, "tokens": tokens}));
    }
    answer["summaries"] = Value::Array(summaries);
    Ok(answer)
}

#[test]
fn generated_context_read_is_byte_identical() {
    let fixture = Generated::new(72, 96, 42);
    let reader = &fixture.reader;
    let db = crate::sqlite_checkpoint::open_context(
        reader.context.as_deref().unwrap(),
        Default::default(),
    )
    .unwrap();
    let store = Connection::open(reader.store.as_deref().unwrap()).unwrap();
    db.execute_batch(
        "UPDATE memories SET authority='policy', safety_critical=1 WHERE id IN (5,8);
        UPDATE memories SET overrides_memory_id=4 WHERE id=20;
        UPDATE memories SET expires_at=1 WHERE id=38;",
    )
    .unwrap();
    // The attribution is ordered independently of the current rows and can
    // name sequences not found in the store.
    store
        .execute_batch(
            "UPDATE sessions SET state=json_insert(state,
        '$.baseline.summary_items[#]',json_object('compartment_id','0002','tier',4,'tokens',4),
        '$.baseline.summary_items[#]',json_object('compartment_id','missing','tier',1,'tokens',1),
        '$.baseline.summary_items[#]',json_object('compartment_id','90','tier',1,'tokens',1))",
        )
        .unwrap();
    assert_eq!(
        original(reader, SAVED, None, 300, None).unwrap()["summaries"][0]["id"],
        "2"
    );
    assert!(
        original(reader, SAVED, Some("bias"), 4096, None).unwrap()["memories"]
            .as_array()
            .unwrap()
            .len()
            > 5
    );
    for (state, edit) in [
        ("original", ""),
        ("edited", "DELETE FROM compartments WHERE sequence IN (31,69,71);
            UPDATE compartments SET p1='A revised tier after saving the head.' WHERE sequence=70;
            UPDATE memories SET content='Revised wording for the same memory.' WHERE id=31;
            UPDATE memories SET status='archived' WHERE id=62;"),
        ("different counter", "UPDATE session_meta SET last_observed_model_key='test/estimated' WHERE session_id='unsaved';"),
    ] {
        db.execute_batch(edit).unwrap();
        for session in [SAVED, UNSAVED] {
            for budget in [1, 300, 4096, 32768] {
                for (purpose, newest) in [
                    (Some("bias"), None),
                    (Some("front"), None),
                    (None, None),
                    (None, Some(3)),
                    (None, Some(16)),
                ] {
                    let expected = original(reader, session, purpose, budget, newest).unwrap();
                    let actual = reader
                        .query(HARNESS, session, purpose, budget, newest)
                        .unwrap();
                    let encode = |value: &Value| serde_json::to_vec(value).unwrap();
                    assert!(encode(&actual) == encode(&expected), "answer bytes differ: state={state} session={session} purpose={purpose:?} newest={newest:?} budget={budget}");
                }
            }
        }
    }

    db.execute("DELETE FROM session_projects WHERE session_id=?1", [SAVED])
        .unwrap();
    let assert_refusal = |session, purpose, code| {
        let expected = original(reader, session, purpose, 4096, None).unwrap_err();
        assert_eq!(expected.code, code);
        let actual = reader
            .query(HARNESS, session, purpose, 4096, None)
            .unwrap_err();
        assert_eq!(
            serde_json::to_vec(&actual).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
    };
    assert_refusal(SAVED, Some("bias"), "project_pending");
    store
        .execute("UPDATE sessions SET state='not JSON'", [])
        .unwrap();
    for (session, purpose, code) in [
        ("unknown", None, "unknown_session"),
        (SAVED, None, "store_unavailable"),
        (SAVED, Some("bias"), "store_unavailable"),
    ] {
        assert_refusal(session, purpose, code);
    }
}

#[test]
fn runnerless_context_read_refuses_ambiguous_saved_rows() {
    let fixture = Generated::new(8, 8, 4);
    let reader = &fixture.reader;
    let store = Connection::open(reader.store.as_deref().unwrap()).unwrap();
    store.execute(
        "INSERT INTO sessions SELECT 'another', harness, session, state FROM sessions WHERE session=?1",
        [SAVED],
    ).unwrap();
    assert_eq!(
        reader.saved_runners(HARNESS, SAVED).unwrap(),
        ["another", "test"]
    );
    assert_eq!(
        reader
            .query(HARNESS, SAVED, None, 4096, None)
            .unwrap_err()
            .code,
        "store_unavailable"
    );

    store.execute(
        "INSERT INTO memory_contexts SELECT 'another', harness, session, context FROM memory_contexts WHERE session=?1",
        [UNSAVED],
    ).unwrap();
    assert!(reader.query(HARNESS, UNSAVED, None, 4096, None).is_ok());
    assert_eq!(
        reader
            .query(HARNESS, UNSAVED, Some("bias"), 4096, None)
            .unwrap_err()
            .code,
        "store_unavailable"
    );
}

/// A saved head shows a few of a chat's summaries, and only those are read,
/// also once `ANALYZE` has recorded how many summaries chats have.
#[test]
fn a_saved_head_reads_only_the_summaries_it_names() {
    let fixture = Generated::new(600, 0, 40);
    let reader = &fixture.reader;
    let path = reader.context.as_deref().unwrap();
    crate::sqlite_checkpoint::open_context(path, Default::default())
        .unwrap()
        .execute_batch(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 900)
             INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                title, content, created_at)
             SELECT 'short-' || (x / 2), 'opencode', x % 2, 1, 2, 'title', 'content', 0 FROM n;
             ANALYZE;",
        )
        .unwrap();
    let size = |rows: &[StoredCompartment]| -> usize {
        rows.iter()
            .map(|row| {
                let tiers =
                    [&row.p2, &row.p3, &row.p4].map(|tier| tier.as_ref().map_or(0, |t| t.len()));
                row.content.len() + tiers.iter().sum::<usize>()
            })
            .sum()
    };
    let read = |session: &str, newest| {
        let (snapshot, _) = reader.snapshot(HARNESS, session, None, newest).unwrap();
        (snapshot.summaries.len(), size(&snapshot.summaries))
    };
    let (rows, bytes) = read(SAVED, None);
    let (all, all_bytes) = read(UNSAVED, None);
    assert_eq!((rows, all), (40, 600));
    assert!(bytes * 10 < all_bytes, "{bytes} of {all_bytes} bytes");
    assert_eq!(read(SAVED, Some(16)).0, 16);

    let conn = open(path).unwrap();
    let plan: Vec<String> = conn
        .prepare(
            "EXPLAIN QUERY PLAN SELECT content FROM compartments
              WHERE session_id = ?1 AND harness = ?2
                AND sequence IN (SELECT value FROM json_each(?3)) ORDER BY sequence",
        )
        .unwrap()
        .query_map(params![SAVED, HARNESS, "[560,561]"], |row| row.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        plan.iter().any(|step| step.starts_with(
            "SEARCH compartments USING INDEX sqlite_autoindex_compartments_1 (session_id=?"
        )),
        "{plan:#?}"
    );
}
