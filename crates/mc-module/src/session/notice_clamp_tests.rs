use super::shared_prefix;
use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role};

fn entry(ordinal: u64, id: u64, tag: u64) -> Entry {
    let mut part = Part::new(
        "p",
        PartBody::Text {
            text: "message".into(),
        },
    );
    part.tag = Some(tag);
    Entry::new(ordinal, format!("m{id}"), Role::User, 0, vec![part])
}

fn old_shared_prefix(entries: &[Entry], before: &[(u64, String)]) -> usize {
    entries
        .iter()
        .take_while(|entry| {
            before
                .iter()
                .any(|(n, id)| *n == entry.ordinal && *id == entry.mid)
        })
        .count()
}

fn coordinates(entries: &[Entry]) -> Vec<(u64, String)> {
    entries.iter().map(|e| (e.ordinal, e.mid.clone())).collect()
}

fn check(entries: &[Entry], before: &[(u64, String)]) {
    let actual = shared_prefix(entries, before);
    let expected = old_shared_prefix(entries, before);
    let clamp = |count: usize, bookmark: u64| {
        let last = entries[..count]
            .iter()
            .flat_map(crate::neutral::carried_parts)
            .filter_map(|part| part.tag)
            .max()
            .unwrap_or(0);
        bookmark.min(last)
    };
    for bookmark in [0, 1, 25, 50, u64::MAX] {
        assert_eq!(clamp(actual, bookmark), clamp(expected, bookmark));
    }
    assert_eq!(actual, expected);
}

#[test]
fn divergence_clamp_matches_old_lookup() {
    let fixed = [entry(4, 1, 10), entry(4, 2, 20), entry(5, 3, 30)];
    check(&[], &[]);
    check(&fixed, &[]);
    check(&[], &coordinates(&fixed));
    check(&fixed, &[(4, "unrelated".into())]);
    check(&fixed, &[(4, "m2".into()), (4, "m1".into())]);
    check(&fixed, &[(4, "m1".into()), (5, "m3".into())]);

    let mut state = 81_u64;
    let mut next = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        state >> 32
    };
    for _ in 0..1024 {
        let len = next() % 80;
        let base = next() % 10 + 1;
        let mut entries = Vec::new();
        let mut before = Vec::new();
        for i in 0..len {
            let e = entry(base + i / 2, i, 2 + next() % 80);
            if next() % 5 != 0 {
                before.push((e.ordinal, e.mid.clone()));
            }
            if next() % 5 != 0 {
                entries.push(e);
            }
        }
        before.reverse();
        check(&entries, &before);
    }
}

#[test]
#[ignore = "manual timing on a 30,000-entry shared window"]
fn divergence_clamp_cost_probe() {
    let entries: Vec<_> = (1..=30_000).map(|i| entry(i, i, i)).collect();
    let before = coordinates(&entries);
    for _ in 0..3 {
        let start = std::time::Instant::now();
        let shared = shared_prefix(&entries, &before);
        let bound = entries[..shared]
            .iter()
            .flat_map(crate::neutral::carried_parts)
            .filter_map(|part| part.tag)
            .max();
        let elapsed = start.elapsed();
        assert_eq!(bound, Some(30_000));
        eprintln!(
            "divergence-clamp rows={} elapsed_ms={:.3}",
            entries.len(),
            elapsed.as_secs_f64() * 1_000.0
        );
    }
}
