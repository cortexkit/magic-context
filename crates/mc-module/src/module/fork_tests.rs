use super::*;
use cortexkit_role_compaction::{
    part::{Part, PartBody},
    read::{Entry, Role},
    view::{Edit, InsertedMessage},
};

fn entries(prefix: &str) -> Vec<Entry> {
    (1..=4)
        .map(|ordinal| {
            Entry::new(
                ordinal,
                format!("{prefix}-{ordinal}"),
                if ordinal % 2 == 0 {
                    Role::Assistant
                } else {
                    Role::User
                },
                ordinal,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: format!("message {ordinal}").into(),
                    },
                )
                .with_tag(ordinal)],
            )
        })
        .collect()
}

fn mids(through: u64) -> BTreeMap<u64, (String, String)> {
    (1..=through)
        .map(|ordinal| {
            (
                ordinal,
                (format!("origin-{ordinal}"), format!("fork-{ordinal}")),
            )
        })
        .collect()
}

#[test]
fn fork_first_request_keeps_the_shared_frozen_head_byte_for_byte() {
    let view = View::seal(
        8,
        vec![
            Edit::new(
                1,
                EditOp::Insert {
                    at: InsertAt::Start,
                    message: InsertedMessage::new(
                        "mc-m0",
                        Role::User,
                        vec!["frozen summary\nwith its original formatting".into()],
                    ),
                },
            ),
            Edit::new(
                8,
                EditOp::Cut {
                    through: "origin-1".into(),
                },
            ),
            Edit::new(
                8,
                EditOp::Drop {
                    mid: "origin-2".into(),
                    part: None,
                },
            ),
        ],
    );
    let saved = crate::store::Durable {
        cut: Some(1),
        ..Default::default()
    };
    let state = prepare_state(
        saved,
        Some(&view),
        &mids(4),
        4,
        &Default::default(),
        None,
        true,
    );
    let fork = state.prepared_view.unwrap();
    assert!(fork.frozen);
    let fork_view = View::seal(1, fork.ops.into_iter().map(|op| Edit::new(1, op)).collect());
    let prompt = |key, view| {
        let rendered = cortexkit_compaction_view::render::apply(&entries(key), view).unwrap();
        serde_json::to_vec(
            &rendered
                .into_iter()
                .map(|entry| {
                    let texts: Vec<_> = entry
                        .parts
                        .iter()
                        .filter_map(|part| entry.wire_text(part))
                        .collect();
                    (entry.role, texts)
                })
                .collect::<Vec<_>>(),
        )
        .unwrap()
    };
    let original = prompt("origin", &view);
    assert!(String::from_utf8_lossy(&original).contains("frozen summary"));
    assert_eq!(prompt("fork", &fork_view), original);
}

#[test]
fn fork_does_not_keep_an_edit_or_queued_drop_from_the_unshared_suffix() {
    let view = View::seal(
        2,
        vec![
            Edit::new(
                2,
                EditOp::Drop {
                    mid: "origin-2".into(),
                    part: Some("p".into()),
                },
            ),
            Edit::new(
                2,
                EditOp::Drop {
                    mid: "origin-4".into(),
                    part: Some("p".into()),
                },
            ),
            Edit::new(
                2,
                EditOp::Cut {
                    through: "origin-3".into(),
                },
            ),
        ],
    );
    let saved = crate::store::Durable {
        cut: Some(3),
        queued: [
            ("origin-1".into(), "p".into()),
            ("origin-3".into(), "p".into()),
        ]
        .into(),
        wrapup_retry: Some(Default::default()),
        ..Default::default()
    };
    let child = prepare_state(
        saved,
        Some(&view),
        &mids(2),
        2,
        &Default::default(),
        None,
        true,
    );
    assert_eq!(child.queued, [("fork-1".into(), "p".into())].into());
    assert!(child.wrapup_retry.is_none());
    let view = child.prepared_view.unwrap();
    assert!(!view.frozen);
    assert!(matches!(view.ops.as_slice(), [EditOp::Drop { mid, .. }] if mid == "fork-2"));
}
