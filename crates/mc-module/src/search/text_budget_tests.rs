use super::{reconcile_tests::stored_index, *};
use cortexkit_role_compaction::part::Part;
use std::cell::Cell;

thread_local! {
    static IGNORE_RECONCILE_CLOCK: Cell<bool> = const { Cell::new(false) };
}

struct IgnoreReconcileClock;

impl IgnoreReconcileClock {
    fn start() -> Self {
        assert!(!IGNORE_RECONCILE_CLOCK.replace(true));
        Self
    }
}

impl Drop for IgnoreReconcileClock {
    fn drop(&mut self) {
        IGNORE_RECONCILE_CLOCK.set(false);
    }
}

pub(super) fn ignore_reconcile_clock() -> bool {
    IGNORE_RECONCILE_CLOCK.get()
}

fn entries(sizes: &[usize]) -> Vec<Entry> {
    sizes
        .iter()
        .enumerate()
        .map(|(i, &size)| {
            // The text is two bytes per scalar. SQL length(text) would undercount it.
            assert_eq!(size % 2, 0);
            let ordinal = i as u64 + 1;
            Entry::new(
                ordinal,
                format!("m{ordinal}"),
                Role::User,
                ordinal,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: "é".repeat(size / 2).into(),
                    },
                )],
            )
        })
        .collect()
}

#[test]
fn append_caps_indexed_text_and_preserves_the_uncapped_search_rows() {
    for (sizes, expected) in [
        (vec![140_000; 4], vec![(1, 140_000); 4]),
        (
            vec![90_000, 175_000, 320_000, 80_000, 100, 160_000],
            vec![(1, 90_000), (1, 175_000), (1, 320_000), (3, 240_100)],
        ),
        (vec![131_072, 131_072, 2], vec![(2, 262_144), (1, 2)]),
    ] {
        let mut capped = crate::context_db::ContextDb::fresh_in_memory();
        let mut uncapped = crate::context_db::ContextDb::fresh_in_memory();
        let entries = entries(&sizes);
        let recorder = crate::search_write_timing::record();
        index(&mut capped, "mock", "s", &entries).unwrap();
        let transactions = recorder
            .take()
            .into_iter()
            .map(|sample| (sample.rows, sample.text_bytes))
            .collect::<Vec<_>>();
        assert_eq!(transactions, expected, "append text budget");
        drop(recorder);
        index_batches(
            &mut uncapped,
            &IndexGeneration::default(),
            "mock",
            "s",
            &entries,
            usize::MAX,
        )
        .unwrap();
        assert_eq!(stored_index(&capped), stored_index(&uncapped));
    }
}

#[test]
fn reconcile_caps_indexed_text_and_preserves_the_uncapped_search_rows() {
    let sizes = [140_000, 140_000, 300_000, 110_000, 110_000, 110_000];
    let original = entries(&[10; 6]);
    let changed = entries(&sizes);
    let _clock = IgnoreReconcileClock::start();
    let mut capped = crate::context_db::ContextDb::fresh_in_memory();
    let mut uncapped = crate::context_db::ContextDb::fresh_in_memory();
    for conn in [&mut capped, &mut uncapped] {
        index(conn, "mock", "s", &original).unwrap();
    }
    let recorder = crate::search_write_timing::record();
    reconcile(
        &mut capped,
        &IndexGeneration::default(),
        "mock",
        "s",
        &changed,
    )
    .unwrap();
    let transactions = recorder.take();
    assert_eq!(
        transactions.iter().map(|tx| tx.rows).sum::<usize>(),
        sizes.len()
    );
    assert_eq!(
        transactions.iter().map(|tx| tx.text_bytes).sum::<usize>(),
        sizes.iter().sum::<usize>()
    );
    assert!(
        transactions
            .iter()
            .all(|tx| tx.text_bytes <= INDEX_TEXT_BYTES
                || (tx.rows == 1 && tx.text_bytes == 300_000)),
        "reconcile text budget: {transactions:?}"
    );
    drop(recorder);
    reconcile_batches(
        &mut uncapped,
        &IndexGeneration::default(),
        "mock",
        "s",
        &changed,
        usize::MAX,
    )
    .unwrap();
    assert_eq!(stored_index(&capped), stored_index(&uncapped));
}
