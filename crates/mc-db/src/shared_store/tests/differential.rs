use mc_share::{
    store::{ReadEntry, Snapshot},
    wire::{Part, Position},
};

use super::{
    faults::{mail, opaque},
    *,
};

fn snapshot(store: &mut impl Store) -> (Snapshot, Vec<Part>) {
    let mut cut = store.snapshot().unwrap();
    let mut parts = Vec::new();
    while let Some(part) = cut.next_part().unwrap() {
        parts.push(part);
    }
    (cut.metadata(), parts)
}

fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
    *state ^ (*state >> 29)
}

#[test]
fn generated_trait_calls_match_memory_call_by_call() {
    let row_ids: Vec<_> = ["", "alpha", "big", "delta", "x\0y", "ü"]
        .map(str::to_owned)
        .into();
    let blobs = [vec![0, 3, 12], vec![255, 7], vec![3; 400], vec![1; 1024]];
    let digests: Vec<_> = blobs
        .iter()
        .map(|bytes| mc_share::wire::digest(bytes))
        .collect();
    let numbers = [
        0,
        1,
        25,
        255,
        256,
        257,
        505,
        511,
        512,
        800,
        i64::MAX as u64,
        1 << 63,
        u64::MAX,
    ];
    let dir = tempfile::tempdir().unwrap();
    drop(fresh(&database(&dir)));
    for seed in 0..64 {
        let mut rng = seed;
        let mut sqlite = Disk::copy(&database(&dir), false);
        let mut memory = MemoryStore::default();
        for step in 0..96 {
            let id = &row_ids[next(&mut rng) as usize % row_ids.len()];
            let i = next(&mut rng) as usize % blobs.len();
            let digest = &digests[i];
            let number = numbers[next(&mut rng) as usize % numbers.len()];
            let variant = next(&mut rng) % 12;
            let context = format!("seed={seed}, step={step}, variant={variant}");
            let distinct = next(&mut rng) % 3;
            let new_version = version(id, next(&mut rng) % 9);
            let source = match distinct {
                0 => None,
                1 => Some(Credit::Message(number)),
                _ => Some(Credit::File("included".into())),
            };
            let mut opaque = opaque(number, blobs[i].clone());
            opaque.opened = next(&mut rng).is_multiple_of(9);
            opaque.source = source.clone();
            let update = match variant {
                0 | 1 => {
                    let expected = if distinct == 0 {
                        Some(Rank::DELETED)
                    } else {
                        memory.rows.get(id).and_then(Row::winner).map(Version::rank)
                    };
                    let export = variant == 0;
                    assert_eq!(
                        sqlite.commit_local(expected, new_version.clone(), export),
                        memory.commit_local(expected, new_version, export),
                        "{context}"
                    );
                    None
                }
                2 => Some(Update::Merge {
                    source,
                    versions: vec![new_version, version("other", distinct)],
                    carried: vec![opaque],
                }),
                3 | 4 => {
                    let mut update = mail(
                        number,
                        digest,
                        vec![new_version],
                        (variant == 4).then_some(opaque),
                    );
                    if let Update::Read { entry, broken, .. } = &mut update {
                        *broken = distinct == 2;
                        *entry = ReadEntry {
                            bytes: next(&mut rng) as usize % 150,
                            key_epoch: (distinct != 0).then_some(number),
                        };
                    }
                    Some(update)
                }
                5 => Some(Update::Reconcile {
                    ids: row_ids.clone(),
                    carried: digests.clone(),
                    file: "included".into(),
                    at: number,
                    new_line: distinct == 0,
                }),
                6 => Some(Update::CreditSnapshot {
                    ids: row_ids.clone(),
                    change: next(&mut rng) % 21,
                    file: "included".into(),
                }),
                7 => Some(Update::CreditCarried {
                    digests: vec![digest.clone()],
                    file: "included".into(),
                }),
                8 => Some(Update::ConfirmSettled(vec![digest.clone()])),
                9 => Some(Update::Rewind(State {
                    line: Some("line".into()),
                    ..State::default()
                })),
                10 => Some(Update::PruneLog(number)),
                _ => Some(Update::State(State {
                    position: Position {
                        number,
                        id: Some("reset".into()),
                    },
                    file_full: distinct == 1,
                    ..State::default()
                })),
            };
            if let Some(update) = update {
                assert_eq!(
                    sqlite.apply(update.clone()),
                    memory.apply(update),
                    "{context}"
                );
            }
            let after = match distinct {
                0 => None,
                1 => Some(id.as_str()),
                _ => Some(""),
            };
            let after_digest = (distinct != 0).then_some(digest.as_str());
            let take = next(&mut rng) as usize % 8;
            let first = numbers[next(&mut rng) as usize % numbers.len()];
            let retain = next(&mut rng) as usize % 300;
            assert_eq!(sqlite.state(), memory.state(), "{context}");
            assert_eq!(sqlite.rows(), memory.rows, "{context}");
            assert_eq!(
                sqlite.row_ids(after, take),
                memory.row_ids(after, take),
                "{context}"
            );
            assert_eq!(sqlite.has_pending(), memory.has_pending(), "{context}");
            assert_eq!(sqlite.pending(take), memory.pending(take), "{context}");
            assert_eq!(sqlite.opened(digest), memory.opened(digest), "{context}");
            assert_eq!(sqlite.next_carried(), memory.next_carried(), "{context}");
            assert_eq!(
                sqlite.unopened(after_digest, take),
                memory.unopened(after_digest, take),
                "{context}"
            );
            assert_eq!(
                sqlite.carried_ids(after_digest, take),
                memory.carried_ids(after_digest, take),
                "{context}"
            );
            assert_eq!(
                sqlite.carried_totals(),
                memory.carried_totals(),
                "{context}"
            );
            assert_eq!(
                sqlite.file_has_opened("included"),
                memory.file_has_opened("included"),
                "{context}"
            );
            assert_eq!(
                sqlite.mailbox_log(first, number, retain),
                memory.mailbox_log(first, number, retain),
                "{context}"
            );
            assert_eq!(sqlite.private_count(), memory.private_count(), "{context}");
            assert_eq!(snapshot(&mut sqlite), snapshot(&mut memory), "{context}");
        }
    }
}

#[test]
fn snapshot_part_boundaries_and_unknown_members_match_the_reference() {
    let dir = tempfile::tempdir().unwrap();
    let mut sqlite = fresh(&database(&dir));
    let mut memory = MemoryStore::default();
    for i in 0..12 {
        let v = version(&format!("row-{i:02}"), i);
        let mut value = serde_json::to_value(v).unwrap();
        value["rank"]["future"] = serde_json::json!(["not interpreted", 3]);
        value["future"] = serde_json::json!(0.9999999999999999_f64);
        value["content"]["long"] = serde_json::json!("abcé\u{0000}".repeat(2000));
        let v: Version = serde_json::from_value(value).unwrap();
        sqlite.commit_local(None, v.clone(), true).unwrap();
        memory.commit_local(None, v, true).unwrap();
    }
    let expected = snapshot(&mut memory);
    assert!(expected.1.len() > 2);
    assert_eq!(snapshot(&mut sqlite), expected);
}
