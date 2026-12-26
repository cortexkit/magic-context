//! Merging a view's edits compares an edit only with the others on the same
//! part. These tests keep the merge as first written, which searched the
//! whole transcript and the whole list of edits for each edit, and check that
//! both build the same view, or refuse the same way, on generated chats.

use super::*;
use cortexkit_role_compaction::part::{Part, PartBody, ToolPart, ToolStatus};
use cortexkit_role_compaction::read::Role;
use cortexkit_role_compaction::rules::EditCost;
use cortexkit_role_compaction::view::{InsertAt, InsertedMessage};
use serde_json::json;
use std::cell::Cell;

thread_local! {
    static LOOKS: Cell<u64> = const { Cell::new(0) };
}

/// An entry or an edit was looked at to find out whether it is the one asked
/// for.
pub(super) fn looked() {
    LOOKS.set(LOOKS.get() + 1);
}

fn looks_of<T>(run: impl FnOnce() -> T) -> (T, u64) {
    let before = LOOKS.get();
    let result = run();
    (result, LOOKS.get() - before)
}

/// [`next_view_with_riders`] with the merge as first written.
fn next_view_searching(
    previous: Option<&View>,
    entries: &[Entry],
    new_ops: Vec<EditOp>,
    policy: ViewPolicy<'_>,
    retire: impl Fn(&EditOp) -> bool,
    riders: RideDrops<'_>,
) -> Result<Option<View>, ViewRefusal> {
    let ViewPolicy {
        rules,
        version,
        built_through,
        new_signed,
        signed_floor,
        cut_anchor,
        force,
    } = policy;
    let previous_edits = previous
        .map(|view| view.edits.as_slice())
        .unwrap_or_default();
    let mut edits = carried_edits(entries, previous_edits, cut_anchor);
    let omitted = OmittedTargets::of(entries);
    edits.retain(|edit| !omitted.forbids(&edit.op));
    let new_ops: Vec<_> = new_ops
        .into_iter()
        .filter(|op| !omitted.forbids(op))
        .collect();
    let proposed = |op: &EditOp| new_ops.iter().any(|new| same_edit(new, op));
    let ordinal_of = |mid: &str| {
        entries
            .iter()
            .find(|entry| {
                looked();
                entry.mid == mid
            })
            .map(|entry| entry.ordinal)
            .or_else(|| cut_anchor.filter(|a| a.mid == mid).map(|a| a.ordinal))
    };
    let new_cut = new_ops.iter().find_map(|op| match op {
        EditOp::Cut { through } => ordinal_of(through),
        _ => None,
    });
    let new_inserts: HashSet<&str> = new_ops
        .iter()
        .filter_map(|op| match op {
            EditOp::Insert { message, .. } => Some(message.id.as_str()),
            _ => None,
        })
        .collect();
    let mut replaced_in_place = false;
    for op in &new_ops {
        let EditOp::Insert { message, .. } = op else {
            continue;
        };
        let carried = edits.iter_mut().find(
            |edit| matches!(&edit.op, EditOp::Insert { message: old, .. } if old.id == message.id),
        );
        if let Some(edit) = carried {
            if edit.op != *op {
                *edit = Edit::new(version, op.clone());
                replaced_in_place = true;
            }
        }
    }
    let newly_edited: HashSet<(&str, &str)> = new_ops.iter().filter_map(part_edit_target).collect();
    let replaced = |edit: &Edit| match &edit.op {
        EditOp::Insert { message, .. } => {
            new_inserts.contains(message.id.as_str()) && !proposed(&edit.op)
        }
        EditOp::Cut { .. } => new_cut.is_some() && !proposed(&edit.op),
        EditOp::Drop { mid, part } => {
            new_cut.is_some_and(|cut| ordinal_of(mid).is_some_and(|ordinal| ordinal <= cut))
                || part.as_deref().is_some_and(|part| {
                    newly_edited.contains(&(mid.as_str(), part)) && !proposed(&edit.op)
                })
        }
        EditOp::Replace { mid, part, .. } => {
            new_cut.is_some_and(|cut| ordinal_of(mid).is_some_and(|ordinal| ordinal <= cut))
                || (newly_edited.contains(&(mid.as_str(), part.as_str())) && !proposed(&edit.op))
        }
        _ => false,
    };
    edits.retain(|edit| !replaced(edit) && !retire(&edit.op));
    let kept_ops: Vec<EditOp> = new_ops
        .iter()
        .filter(|op| match op {
            EditOp::Drop { mid, .. } | EditOp::Replace { mid, .. } => {
                !new_cut.is_some_and(|cut| ordinal_of(mid).is_some_and(|ordinal| ordinal <= cut))
            }
            _ => true,
        })
        .cloned()
        .collect();
    let dropped_some = edits.len() != previous_edits.len();
    let mut added = false;
    for op in kept_ops {
        if edits.iter().any(|edit| same_edit(&edit.op, &op)) {
            continue;
        }
        edits.push(Edit::new(version, op));
        added = true;
    }
    let policy_changed = previous.is_some_and(|previous| {
        previous.built_through.is_some() != built_through.is_some()
            || previous.new_signed != new_signed
    });
    let ordinary_view = force || added || dropped_some || replaced_in_place || policy_changed;
    if !ordinary_view && (!riders.prefix_changes || riders.parts.is_empty()) {
        return Ok(None);
    }
    if !riders.parts.is_empty() {
        let drops: Vec<_> = riders
            .parts
            .iter()
            .filter(|(mid, part)| {
                !omitted.parts.contains(&(mid.as_str(), part.as_str()))
                    && !new_cut
                        .is_some_and(|cut| ordinal_of(mid).is_some_and(|ordinal| ordinal <= cut))
            })
            .collect();
        if drops.is_empty() && !ordinary_view {
            return Ok(None);
        }
        let targets: HashSet<_> = drops
            .iter()
            .map(|(mid, part)| (mid.as_str(), part.as_str()))
            .collect();
        edits.retain(|edit| {
            !part_edit_target(&edit.op).is_some_and(|target| targets.contains(&target))
        });
        edits.extend(drops.into_iter().map(|(mid, part)| {
            Edit::new(
                version,
                EditOp::Drop {
                    mid: mid.clone(),
                    part: Some(part.clone()),
                },
            )
        }));
    }
    let floor = signed_floor
        .as_deref()
        .map_or(rules::Floor::none(), rules::Floor::through);
    loop {
        let invalid = rules::invalid_signed_parts(entries, &edits, rules, floor);
        if invalid.is_empty() {
            break;
        }
        edits.extend(invalid.into_iter().map(|(mid, part)| {
            Edit::new(
                version,
                EditOp::Drop {
                    mid,
                    part: Some(part),
                },
            )
        }));
    }
    // The contract's own sealing and checks, without this module's caches.
    let view = View::seal_with_policy(version, edits, built_through, new_signed);
    view::check_carried(previous, &view)?;
    ValidationCache::default().check(entries, &view, rules, floor, cut_anchor)?;
    Ok(Some(view))
}

/// Which parts of [`EditedParts`]'s list a lane covered, as first written.
fn covered_searching(
    ops: &[EditOp],
    covered: &[crate::lanes::PartKey],
) -> Vec<crate::lanes::PartKey> {
    covered
        .iter()
        .filter(|(mid, part)| {
            ops.iter().any(|op| {
                looked();
                match op {
                    EditOp::Drop { mid: m, part: p } => {
                        m == mid && p.as_ref().is_none_or(|p| p == part)
                    }
                    EditOp::Replace {
                        mid: m, part: p, ..
                    } => m == mid && p == part,
                    _ => false,
                }
            })
        })
        .cloned()
        .collect()
}

/// A fixed stream of numbers (splitmix64), so every run sees the same chats.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % bound
    }
}

/// Message `n`: a person's text, or a reply with signed reasoning, a text and
/// a finished call. Some parts are ones the host never renders.
fn message(n: u64, numbers: &mut Numbers) -> Entry {
    let text = |id: &str| {
        Part::new(
            id,
            PartBody::Text {
                text: format!("message {n} says {id}").into(),
            },
        )
        .with_tag(n * 3)
    };
    if n % 3 == 1 {
        return Entry::new(n, format!("m{n}"), Role::User, 0, vec![text("said")]);
    }
    let mut parts = Vec::new();
    if n.is_multiple_of(2) {
        parts.push(
            Part::new(
                "thought",
                PartBody::Reasoning {
                    text: None,
                    text_bytes: Some(400),
                },
            )
            .with_seal(Seal::Signed),
        );
    }
    parts.push(text("said"));
    let mut call = ToolPart::new(
        format!("call-{n}"),
        "read",
        json!({"path": format!("src/{n}.rs")}),
        ToolStatus::Completed,
    );
    call.output_bytes = Some(4_000);
    parts.push(Part::new("call", PartBody::Tool(call)).with_tag(n * 3 + 1));
    if numbers.below(9) == 0 {
        let mut left_out = text("left out");
        left_out.omitted = true;
        parts.push(left_out);
    }
    Entry::new(n, format!("m{n}"), Role::Assistant, 0, parts)
}

fn head(id: &str, version: u64) -> EditOp {
    EditOp::Insert {
        at: InsertAt::Start,
        message: InsertedMessage::new(id, Role::User, vec![format!("{id} at {version}")]),
    }
}

/// What a pass over `entries` may ask for: a head that sometimes repeats, a
/// cut that sometimes moves, and edits on random parts, repeated ones and
/// ones on messages that are gone among them.
fn proposals(
    entries: &[Entry],
    version: u64,
    count: u64,
    numbers: &mut Numbers,
) -> (Vec<EditOp>, Vec<crate::lanes::PartKey>) {
    let mut ops = Vec::new();
    let pick = |numbers: &mut Numbers| {
        let entry = &entries[numbers.below(entries.len() as u64) as usize];
        let part = &entry.parts[numbers.below(entry.parts.len() as u64) as usize];
        (entry.mid.clone(), part.clone())
    };
    for _ in 0..count {
        let (mid, part) = pick(numbers);
        let replace = |field: &str, value: serde_json::Value| EditOp::Replace {
            mid: mid.clone(),
            part: part.id.clone(),
            field: field.into(),
            value,
            expect: part.digest.clone(),
        };
        match (numbers.below(8), &part.body) {
            (0, _) if numbers.below(10) == 0 => ops.push(EditOp::Drop {
                mid: format!("gone-{}", numbers.below(4)),
                part: Some("said".into()),
            }),
            (1, _) if numbers.below(6) == 0 => ops.push(EditOp::Drop { mid, part: None }),
            (2..=4, PartBody::Tool(_)) => {
                ops.push(replace("output", json!("shorter")));
                if numbers.below(2) == 0 {
                    ops.push(replace("input.path", json!("src")));
                }
            }
            (2..=5, PartBody::Text { .. }) => ops.push(replace(
                "text",
                json!(format!("trimmed {}", numbers.below(2))),
            )),
            _ => ops.push(EditOp::Drop {
                mid,
                part: Some(part.id.clone()),
            }),
        }
        if numbers.below(10) == 0 {
            ops.push(ops[numbers.below(ops.len() as u64) as usize].clone());
        }
    }
    let riders = (0..count / 4)
        .map(|_| pick(numbers))
        .map(|(mid, part)| (mid, part.id))
        .collect();
    if numbers.below(3) > 0 {
        ops.push(head("m0", version - numbers.below(2)));
        ops.push(head("m1", version - numbers.below(2)));
    }
    if numbers.below(3) == 0 {
        let through = numbers.below(entries.len() as u64 / 2 + 1);
        ops.push(EditOp::Cut {
            through: if through == 0 {
                "m0-anchor".into()
            } else {
                format!("m{through}")
            },
        });
    }
    (ops, riders)
}

#[test]
fn a_view_is_the_same_as_when_every_edit_was_searched_for() {
    let anchor = crate::index::CutAnchor {
        ordinal: 0,
        mid: "m0-anchor".into(),
    };
    let (mut views, mut refusals, mut quiet) = (0, 0, 0);
    for seed in 0..60_u64 {
        let mut numbers = Numbers(seed);
        let entries: Vec<Entry> = (1..=60).map(|n| message(n, &mut numbers)).collect();
        let bound = if seed.is_multiple_of(2) {
            SignedParts::None
        } else {
            SignedParts::Bound
        };
        let rules = ProviderRules::new(bound, EditCost::Suffix);
        let mut held: Option<View> = None;
        let mut cache = ValidationCache::default();
        for version in 1..=12_u64 {
            let count = numbers.below(14);
            let (ops, riders) = proposals(&entries, version, count, &mut numbers);
            let policy = || ViewPolicy {
                force: false,
                rules: &rules,
                version,
                built_through: (seed % 4 < 2).then(|| "m60".into()),
                new_signed: (seed % 4 == 1).then(|| "strip".into()),
                signed_floor: (seed.is_multiple_of(5)).then(|| "m20".into()),
                cut_anchor: (seed.is_multiple_of(3)).then_some(&anchor),
            };
            let retire_heads = version == 7;
            let retire = |op: &EditOp| retire_heads && matches!(op, EditOp::Insert { .. });
            let riders = RideDrops {
                parts: &riders,
                prefix_changes: version.is_multiple_of(3),
            };
            let expected = next_view_searching(
                held.as_ref(),
                &entries,
                ops.clone(),
                policy(),
                retire,
                riders,
            );
            let built = next_view_with_riders(
                held.as_ref(),
                &entries,
                ops,
                policy(),
                retire,
                &mut cache,
                riders,
            );
            // Of several faults in one view, the two may meet another one first.
            let same_fault = matches!((&built, &expected), (Err(built), Err(expected))
                if std::mem::discriminant(built) == std::mem::discriminant(expected));
            if !same_fault {
                assert_eq!(built, expected, "seed {seed}, view {version}");
            }
            match built {
                Ok(Some(view)) => {
                    assert!(view.verify());
                    views += 1;
                    held = Some(view);
                }
                Ok(None) => quiet += 1,
                Err(_) => refusals += 1,
            }
        }
    }
    // Every outcome came up, so none of them is compared by name only.
    assert!(
        views > 100 && refusals > 10 && quiet > 0,
        "{views} views, {refusals} refusals, {quiet} without a view"
    );
}

#[test]
fn covered_parts_are_the_same_as_when_every_edit_was_searched_for() {
    for seed in 0..40 {
        let mut numbers = Numbers(1_000 + seed);
        let entries: Vec<Entry> = (1..=40).map(|n| message(n, &mut numbers)).collect();
        let (ops, covered) = proposals(&entries, 2, 60, &mut numbers);
        let edited = EditedParts::of(ops.iter());
        let kept: Vec<_> = covered
            .iter()
            .filter(|(mid, part)| edited.contains(mid, part))
            .cloned()
            .collect();
        assert_eq!(kept, covered_searching(&ops, &covered), "seed {seed}");
    }
}

/// A rebuild of a long chat: 5,000 messages, a view of 350 edits, a pass
/// that moves the cut and proposes 700 more, and 200 optional drops. The old
/// merge looked at an entry or an edit more than a million times; one look
/// at each is enough, plus the few edits that share a part.
#[test]
fn merging_a_long_chats_edits_looks_at_each_entry_and_edit_once() {
    let mut numbers = Numbers(7);
    let entries: Vec<Entry> = (1..=5_000).map(|n| message(n, &mut numbers)).collect();
    let drop_call = |n: u64| EditOp::Drop {
        mid: format!("m{n}"),
        part: Some("call".into()),
    };
    let calls = |from: u64, count: usize| {
        (from..)
            .filter(|n| n % 3 != 1)
            .take(count)
            .map(drop_call)
            .collect::<Vec<_>>()
    };
    let rules = ProviderRules::new(SignedParts::None, EditCost::Suffix);
    let policy = |version| ViewPolicy {
        force: false,
        rules: &rules,
        version,
        built_through: None,
        new_signed: None,
        signed_floor: None,
        cut_anchor: None,
    };
    let mut first = calls(1_000, 348);
    first.extend([head("m0", 1), head("m1", 1)]);
    let carried = next_view_with_riders(
        None,
        &entries,
        first,
        policy(1),
        |_| false,
        &mut ValidationCache::default(),
        RideDrops::default(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(carried.edits.len(), 350);

    let mut ops = calls(2_000, 700);
    ops.extend([
        head("m0", 2),
        head("m1", 2),
        EditOp::Cut {
            through: "m1200".into(),
        },
    ]);
    let riders: Vec<_> = (4_000..)
        .filter(|n| n % 3 != 1)
        .take(200)
        .map(|n| (format!("m{n}"), "said".to_owned()))
        .collect();
    let riders = RideDrops {
        parts: &riders,
        prefix_changes: true,
    };
    let (expected, searched) = looks_of(|| {
        next_view_searching(
            Some(&carried),
            &entries,
            ops.clone(),
            policy(2),
            |_| false,
            riders,
        )
    });
    let proposed = ops.len();
    let (built, looked) = looks_of(|| {
        next_view_with_riders(
            Some(&carried),
            &entries,
            ops,
            policy(2),
            |_| false,
            &mut ValidationCache::default(),
            riders,
        )
    });
    assert_eq!(built, expected);
    let once = (entries.len() + carried.edits.len() + proposed + riders.parts.len()) as u64;
    println!("merge: {looked} looks, {searched} when searching, {once} entries and edits");
    assert!(
        looked <= once,
        "{looked} looks for {once} entries and edits"
    );
    assert!(searched > 200 * once, "the searching merge took {searched}");
}
