use crate::context_db::ContextDb;
use crate::summary::stretch::{cut_fixture::*, cut_with};
use crate::summary::validate::ValidatedCompartment;

#[test]
fn a_later_move_carries_detached_history_and_the_stretch_over_mapped_rows() {
    use crate::{
        move_in::{inspect_runner_list, move_in, MoveRequest},
        pass::Settings,
        store::Store,
    };
    use serde_json::json;

    let (temp, db) = store();
    let mut summaries = (1..=16)
        .map(|sequence| ValidatedCompartment {
            start_message: 0,
            end_message: 0,
            ..row(sequence, &"Detached text ".repeat(300))
        })
        .collect::<Vec<_>>();
    summaries.extend((1..=3).map(|n| ValidatedCompartment {
        start_message: n,
        end_message: n,
        start_message_id: format!("m{n}"),
        end_message_id: format!("m{n}"),
        ..row(16 + n, "Mapped summary body")
    }));
    db.append_compartments("oh-my-pi", SESSION, &summaries, 1)
        .unwrap();
    cut_with(&db, "oh-my-pi", SESSION, 2, 2, |input| {
        input.matches("## ").count() as u64
    })
    .unwrap();
    let stretches = crate::summary::stretch::history_stretches(&db, "oh-my-pi", SESSION).unwrap();
    assert_eq!(stretches.len(), 1);
    let cut = &stretches[0];
    assert_eq!(
        (cut.first_sequence, cut.last_sequence, cut.members),
        (17, 18, 2)
    );
    assert_eq!((cut.first_message, cut.last_message), (1, 2));

    let request: MoveRequest = serde_json::from_value(json!({
        "session":{"runner":"runner","harness":"pi","session":"moved"},
        "source_harness":"oh-my-pi","source_session":SESSION,"source_runner_entries":true,
        "preset":"head","model":{"provider":"test","model":"test"},
        "context_window":110000,"output_reserve":10000,
        "rules":cortexkit_role_compaction::rules::ProviderRules::new(
            cortexkit_role_compaction::rules::SignedParts::None,
            cortexkit_role_compaction::rules::EditCost::Suffix),
        "now":10,"newest":{"ordinal":4,"mid":"m4","digest":"tip"},
        "messages":(1..=4).map(|n| json!({"entry":n,"source_entry":n,"mid":format!("m{n}")})).collect::<Vec<_>>()
    })).unwrap();
    let state = Store::open(&temp.path().join("sessions.db")).unwrap();
    let report = inspect_runner_list(&db, &state, &request).unwrap();
    assert!(report.details.is_empty(), "{:?}", report.details);
    move_in(db, &state, &Settings::default().into(), &request).unwrap();
    let db = ContextDb::open(&temp.path().join("context.db")).unwrap();
    assert_eq!(
        crate::summary::stretch::history_stretches(&db, "pi", "moved").unwrap(),
        stretches
    );
    let moved = db.compartments("pi", "moved").unwrap();
    assert_eq!(moved.len(), 19);
    assert!(moved[..16]
        .iter()
        .all(|row| row.start_message == 0 && row.end_message == 0));
}
