//! A chat of which nothing is closed yet: the list has no border and holds
//! every message.

use super::*;
use cortexkit_role_compaction::view::EditOp;

/// A chat of `total` messages. The source applied `view`, if any, and one
/// summary covers messages 1 to `summarized`, if any.
fn young(total: u64, view: Option<&View>, summarized: Option<u64>) -> (ClosedFixture, Value) {
    let fixture = ClosedFixture::new(total, summarized.unwrap_or(1), 0, 0);
    if summarized.is_none() {
        fixture
            .context()
            .execute("DELETE FROM compartments", [])
            .unwrap();
    }
    fixture
        .context()
        .execute(
            "INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,dirty_floor_ordinal,updated_at) VALUES(?1,?2,?3,0,1)",
            params![SOURCE, FROM, total as i64],
        )
        .unwrap();
    source_state(&fixture, view.map_or(0, |view| view.version), None);
    let mut value = list_json(total, 0, 1);
    value.as_object_mut().unwrap().remove("sealed_through");
    match view {
        Some(view) => value["view"] = json!(view),
        None => {
            value.as_object_mut().unwrap().remove("view");
        }
    }
    (fixture, value)
}

fn source_state(fixture: &ClosedFixture, applied: u64, cut: Option<u64>) {
    let state = crate::store::Durable {
        version: applied + 1,
        newest_applied: applied,
        cut,
        ..Default::default()
    };
    let key = SessionRef::new(RUNNER, FROM, SOURCE);
    fixture.store.save(&key, &state).unwrap();
}

fn dropping(mids: &[&str]) -> View {
    let drop = |mid: &&str| {
        let op = EditOp::Drop {
            mid: (*mid).into(),
            part: Some("p".into()),
        };
        Edit::new(7, op)
    };
    View::seal(7, mids.iter().map(drop).collect())
}

fn dropped(view: &View) -> Vec<&str> {
    let mut names: Vec<&str> = view
        .edits
        .iter()
        .filter_map(|edit| match &edit.op {
            EditOp::Drop { mid, .. } => Some(mid.as_str()),
            _ => None,
        })
        .collect();
    names.sort_unstable();
    names
}

fn cuts(view: &View) -> usize {
    let is_cut = |edit: &&Edit| matches!(edit.op, EditOp::Cut { .. });
    view.edits.iter().filter(is_cut).count()
}

fn fence(fixture: &ClosedFixture) -> Value {
    crate::move_batches::record(&fixture.context(), &fence_key(TO, TARGET))
        .unwrap()
        .unwrap()
}

/// Results the source had already dropped stay dropped, and nothing is cut.
#[test]
fn a_chat_never_summarized_keeps_its_dropped_results() {
    let (fixture, value) = young(6, Some(&dropping(&["m2", "m4"])), None);
    let list = parse(&value);
    let checked = fixture.check(&list, RUNNER);
    assert!(checked.details.is_empty(), "{:?}", checked.details);
    let stored = fixture.payloads(SOURCE, SOURCE, 0);
    let moved = fixture.run(&list, RUNNER).unwrap();
    assert_eq!(moved.closed, checked.closed);
    assert_eq!(moved.view.version, 1);
    assert_eq!(
        (dropped(&moved.view), cuts(&moved.view)),
        (vec!["m2", "m4"], 0)
    );
    assert_eq!(moved.tag_checkpoint, 6);
    assert_eq!(fixture.payloads(SOURCE, TARGET, 0), stored);

    // The new harness has every message, so no later cut comes too early.
    let state = fixture.store.load(&list.session).unwrap();
    assert!(state.move_floor.is_none());
    assert_eq!(fence(&fixture)["move_floor"], Value::Null);
    assert!(fence(&fixture).get("move_floor").is_some());

    // The rows keep the name they are stored under, and the indexer reads
    // the chat again from its first message.
    let conn = fixture.context();
    let progress: (String, i64, i64) = conn
        .query_row(
            "SELECT session_id,last_indexed_ordinal,dirty_floor_ordinal FROM message_history_index",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(progress, (TARGET.to_owned(), 0, 1));
    let notes: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM notes WHERE session_id=?1 AND harness=?2",
            [TARGET, TO],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(notes, 2);
}

/// Lists as Thalamus writes them for a chat that was never summarized: once
/// between two of its harnesses, once from another runner's package, whose
/// harness and chat names are that runner's own words. The two results the
/// source's view leaves out are left out under their new names, and nothing
/// is cut.
#[test]
fn closed_move_runs_thalamus_recorded_lists_of_a_whole_chat() {
    let folder =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/thalamus-move-list-v2.3");
    for (name, harness, chat) in [
        ("young-opencode2-to-claude-code", "opencode2", "s1"),
        (
            "young-broca-to-claude-code",
            "broca",
            "ses_Their own-name:7",
        ),
    ] {
        let bytes = std::fs::read(folder.join(format!("{name}.json"))).unwrap();
        let mut value: Value = serde_json::from_slice(&bytes).unwrap();
        // The list is read under the names it states.
        let word = |member: &Value| member.as_str().unwrap().to_owned();
        assert_eq!(word(&value["source_harness"]), harness, "{name}");
        assert_eq!(word(&value["source_session"]), chat, "{name}");
        let named = |runner: &str, harness: &Value, session: &Value| crate::harness_switch::Chat {
            runner: runner.into(),
            harness: word(harness),
            session: word(session),
        };
        crate::harness_switch::list::parse(
            &bytes,
            &named(RUNNER, &value["source_harness"], &value["source_session"]),
            &named(
                "thalamus-harness",
                &value["session"]["harness"],
                &value["session"]["session"],
            ),
        )
        .unwrap_or_else(|refusal| panic!("{name}: {refusal:?}"));

        let mut ids = BTreeMap::new();
        for row in value["messages"].as_array().unwrap() {
            for source in row["source"].as_array().into_iter().flatten() {
                ids.insert(source["ordinal"].as_u64().unwrap(), word(&source["mid"]));
            }
        }
        assert_eq!(
            ids.keys().copied().collect::<Vec<_>>(),
            (1..=12).collect::<Vec<_>>()
        );
        let view: View = serde_json::from_value(value["view"].clone()).unwrap();
        let (fixture, _) = young(12, Some(&view), None);
        name_source_messages(&fixture, &ids);
        value["source_harness"] = json!(FROM);
        value["source_session"] = json!(SOURCE);

        let list = parse(&value);
        let checked = fixture.check(&list, RUNNER);
        assert!(checked.details.is_empty(), "{name}: {:?}", checked.details);
        let moved = fixture
            .run(&list, RUNNER)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(moved.closed, checked.closed, "{name}");
        assert_eq!(moved.view.version, 1, "{name}");
        assert_eq!(moved.tag_checkpoint, 18, "{name}");
        assert_eq!(cuts(&moved.view), 0, "{name}");
        // Where the list says the two dropped results went.
        let mut expected: Vec<(String, String)> =
            view.edits
                .iter()
                .map(|edit| {
                    let EditOp::Drop {
                        mid,
                        part: Some(part),
                    } = &edit.op
                    else {
                        panic!("{name}: {edit:?}");
                    };
                    value["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find_map(|row| {
                            let to = row["source"].as_array().into_iter().flatten().find_map(
                                |source| {
                                    (source["mid"] == json!(mid))
                                        .then(|| source["parts"].as_array().unwrap())?
                                        .iter()
                                        .find(|named| named["id"] == json!(part))?["to"][0]
                                        .as_str()
                                },
                            )?;
                            Some((word(&row["entry"]["mid"]), to.to_owned()))
                        })
                        .unwrap()
                })
                .collect();
        expected.sort_unstable();
        let mut got: Vec<(String, String)> = moved
            .view
            .edits
            .iter()
            .map(|edit| match &edit.op {
                EditOp::Drop {
                    mid,
                    part: Some(part),
                } => (mid.to_string(), part.to_string()),
                other => panic!("{name}: {other:?}"),
            })
            .collect();
        got.sort_unstable();
        assert_eq!(got.len(), 2, "{name}");
        assert_eq!(got, expected, "{name}");
    }
}

/// The destination can write the messages under other numbers, from the
/// first one on.
#[test]
fn a_whole_chat_takes_the_destinations_numbers() {
    let (fixture, mut value) = young(5, Some(&dropping(&["m4"])), None);
    // Its own first message, then messages 1 and 2 as one.
    value["messages"] = json!([
        row(1, "hello", vec![]),
        row(2, "both", vec![source(1), source(2)]),
        row(3, "c", vec![source(3)]),
        row(4, "d", vec![source(4)]),
        row(5, "e", vec![source(5)]),
    ]);
    value["newest"] = json!(Cursor::new(5, "e", "digest"));
    let moved = fixture.run(&parse(&value), RUNNER).unwrap();
    assert_eq!((dropped(&moved.view), cuts(&moved.view)), (vec!["d"], 0));
    let anchors: Vec<i64> = fixture
        .context()
        .prepare("SELECT anchor_ordinal FROM notes ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(anchors, [2, 5]);
}

#[test]
fn a_chat_without_any_view_moves_too() {
    let (fixture, value) = young(3, None, None);
    let list = parse(&value);
    let checked = fixture.check(&list, RUNNER);
    assert!(checked.details.is_empty(), "{:?}", checked.details);
    let moved = fixture.run(&list, RUNNER).unwrap();
    // No summary, no memories, no documents: a view with nothing in it.
    assert_eq!((moved.view.version, moved.view.edits.len()), (1, 0));
}

/// A summary that was written while the chat stood still shows at once, and
/// the messages before its cut can still come back.
#[test]
fn a_summary_no_view_had_shown_cuts_the_first_view() {
    let (fixture, value) = young(6, None, Some(4));
    let list = parse(&value);
    let moved = fixture.run(&list, RUNNER).unwrap();
    assert_eq!(cut(&moved.view), "m4");
    assert!(moved
        .view
        .edits
        .iter()
        .any(|edit| crate::summary::head::is_head(&edit.op)));
    assert!(fixture
        .store
        .load(&list.session)
        .unwrap()
        .move_floor
        .is_none());
    assert_eq!(fence(&fixture)["move_floor"], Value::Null);
}

/// The next switch of such a chat has a border: by then its view cuts.
#[test]
fn a_whole_chat_can_close_history_at_its_next_switch() {
    let (fixture, value) = young(6, None, Some(4));
    let list = parse(&value);
    let moved = fixture.run(&list, RUNNER).unwrap();
    let mut state = fixture.store.load(&list.session).unwrap();
    state.newest_applied = moved.view.version;
    fixture.store.save(&list.session, &state).unwrap();

    let mut next = list_json(6, 4, 4);
    next["view"] = json!(moved.view);
    next["source_harness"] = json!(TO);
    next["source_session"] = json!(TARGET);
    next["session"] = json!({"runner":RUNNER,"harness":FROM,"session":"next"});
    let next = parse(&next);
    let moved = fixture.run(&next, &list.session.runner).unwrap();
    assert_eq!(cut(&moved.view), "m4");
    let floor = fixture.store.load(&next.session).unwrap().move_floor;
    assert_eq!(floor.map(|floor| floor.ordinal), Some(4));
}

/// A list that leaves out the border of a chat that has one would show its
/// closed messages as lost.
#[test]
fn a_missing_border_is_refused() {
    let (fixture, value) = young(6, Some(&dropping(&["m2"])), None);
    let key = SessionRef::new(RUNNER, FROM, SOURCE);
    let mut state = fixture.store.load(&key).unwrap();
    state.move_floor = Some(crate::session::MoveFloor {
        ordinal: 2,
        mid: "m2".into(),
    });
    fixture.store.save(&key, &state).unwrap();
    assert_refusal(&fixture, &value, "border_mismatch");

    // Magic Context knows of a cut that the listed view doesn't have.
    let (fixture, value) = young(6, Some(&dropping(&["m2"])), None);
    source_state(&fixture, 7, Some(3));
    assert_refusal(&fixture, &value, "view_mismatch");

    // That cut can also be at a message the list doesn't have.
    let (fixture, value) = young(6, Some(&dropping(&["m2"])), None);
    source_state(&fixture, 7, Some(9));
    assert_refusal(&fixture, &value, "view_mismatch");

    // The list shows the cut itself, or names a message number 0.
    let (_, mut value) = young(6, Some(&source_view(3, 7)), None);
    assert_bad_wire(&value, "list_unreadable");
    value.as_object_mut().unwrap().remove("view");
    assert!(service_read(&value).is_ok());
    value["sealed_through"] = json!({"ordinal":0,"mid":"","tag_checkpoint":0});
    assert_bad_wire(&value, "list_unreadable");

    // A border needs the id of its message.
    let mut value = list_json(6, 2, 2);
    assert!(service_read(&value).is_ok());
    value["sealed_through"]["mid"] = json!("");
    assert_bad_wire(&value, "list_unreadable");
}

/// The first message of the destination joins the only summarized message
/// with one that has no summary. No whole message is left for the summary, so
/// the switch stops before anything is written.
#[test]
fn a_summary_without_a_whole_message_stops_the_switch() {
    let (fixture, mut value) = young(3, None, Some(1));
    value["messages"] = json!([
        row(1, "both", vec![source(1), source(2)]),
        row(2, "m3", vec![source(3)]),
    ]);
    value["newest"] = json!(Cursor::new(2, "m3", "digest"));
    let list = parse(&value);
    let before = fixture.payloads(SOURCE, SOURCE, 3);
    let refused = fixture.run(&list, RUNNER).unwrap_err();
    assert!(refused.contains("ordinal_unmapped"), "{refused}");
    assert_eq!(fixture.payloads(SOURCE, SOURCE, 3), before);
    assert!(fixture.store.load(&list.session).is_none());
}

/// An interrupted move of a whole chat ends in the same rows and view.
#[test]
fn a_whole_chat_resumes_after_every_commit() {
    let view = dropping(&["m2"]);
    let (baseline, value) = young(6, Some(&view), None);
    let list = parse(&value);
    let expected = serde_json::to_vec(&baseline.run(&list, RUNNER).unwrap()).unwrap();
    let payloads = baseline.payloads(SOURCE, TARGET, 6);
    let mut attempts = 0;
    for number in 0..100 {
        let (fixture, _) = young(6, Some(&view), None);
        CRASH_AFTER.with_borrow_mut(|n| *n = Some(number));
        let first = fixture.run(&list, RUNNER);
        CRASH_AFTER.with_borrow_mut(|n| *n = None);
        if first.is_ok() {
            break;
        }
        attempts += 1;
        let retried = fixture.run(&list, RUNNER).unwrap();
        assert_eq!(
            serde_json::to_vec(&retried).unwrap(),
            expected,
            "commit {number}"
        );
        assert_eq!(
            fixture.payloads(SOURCE, TARGET, 6),
            payloads,
            "commit {number}"
        );
    }
    assert!((5..100).contains(&attempts), "checked {attempts} commits");
}
