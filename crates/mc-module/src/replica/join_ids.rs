//! Where a row stored under any id a fleet join ever named belongs now.
//!
//! Each finished join lists the ids it changed (`old -> new`). A computer
//! can join several fleets over its life, and a later join can bring an id
//! back: in fleet Y a project is `A`, joining fleet X makes it `B`, joining
//! Y again makes it `A` once more. An id is minted once and names one
//! identity for good, so the returning `A` is the same project.
//!
//! So the joins are composed in their sequence order, not followed as a
//! chain: every id any join mentions starts as its own image, and each join
//! in turn sends every id whose image is one of its old ids to that id's
//! new id. An id whose final image is another id is an old id: its rows
//! move to the image and nothing is sent under it. For `A -> B`, `B -> A`
//! that leaves `A` where it is and moves `B` to `A`; for `A -> B`, `B -> C`
//! both move to `C`.

use std::collections::BTreeMap;

use super::join_history::FinishedJoin;
use super::join_status::{IdChange, Kind};

/// A join whose own list can't be applied: an empty id, an id mapped to
/// itself, one old id with two new ids, or mappings that loop within the
/// join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Malformed;

/// Every id that is old after `joins`, with the id its rows belong under
/// now, in id order. The same join given twice counts once.
pub(crate) fn changes<'a>(
    joins: impl IntoIterator<Item = &'a FinishedJoin>,
) -> Result<Vec<IdChange>, Malformed> {
    let mut ordered: Vec<&FinishedJoin> = Vec::new();
    for join in joins {
        if !ordered.contains(&join) {
            ordered.push(join);
        }
    }
    // A stable sort keeps the given order for joins of one sequence number.
    ordered.sort_by_key(|join| join.seq);
    let mut images: BTreeMap<(Kind, String), String> = BTreeMap::new();
    for join in &ordered {
        for pair in &join.id_changes {
            for id in [&pair.old_id, &pair.new_id] {
                images
                    .entry((pair.kind, id.clone()))
                    .or_insert_with(|| id.clone());
            }
        }
    }
    for join in ordered {
        let step = within(join)?;
        for ((kind, _), image) in images.iter_mut() {
            if let Some(next) = step.get(&(*kind, image.as_str())) {
                *image = (*next).to_owned();
            }
        }
    }
    Ok(images
        .into_iter()
        .filter(|((_, id), image)| id != image)
        .map(|((kind, old_id), new_id)| IdChange {
            kind,
            old_id,
            new_id,
        })
        .collect())
}

/// One join's own mapping, each old id taken to the end of any chain the
/// join itself lists (`A -> B` and `B -> C` in one join send `A` to `C`).
fn within(join: &FinishedJoin) -> Result<BTreeMap<(Kind, &str), &str>, Malformed> {
    let mut links: BTreeMap<(Kind, &str), &str> = BTreeMap::new();
    for pair in &join.id_changes {
        if pair.old_id.is_empty() || pair.new_id.is_empty() || pair.old_id == pair.new_id {
            return Err(Malformed);
        }
        if links
            .insert((pair.kind, pair.old_id.as_str()), pair.new_id.as_str())
            .is_some_and(|earlier| earlier != pair.new_id)
        {
            return Err(Malformed);
        }
    }
    links
        .iter()
        .map(|(&(kind, from), &next)| {
            let mut to = next;
            let mut seen = vec![from];
            while let Some(&next) = links.get(&(kind, to)) {
                if seen.contains(&to) {
                    return Err(Malformed);
                }
                seen.push(to);
                to = next;
            }
            if to == from {
                return Err(Malformed);
            }
            Ok(((kind, from), to))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn join(seq: i64, pairs: &[(Kind, &str, &str)]) -> FinishedJoin {
        FinishedJoin {
            seq,
            hub_id: format!("hub-{seq}"),
            done_at_ms: seq * 10,
            id_changes: pairs
                .iter()
                .map(|&(kind, old, new)| IdChange {
                    kind,
                    old_id: old.into(),
                    new_id: new.into(),
                })
                .collect(),
        }
    }

    fn pairs(joins: &[FinishedJoin]) -> Vec<(Kind, String, String)> {
        changes(joins)
            .unwrap()
            .into_iter()
            .map(|pair| (pair.kind, pair.old_id, pair.new_id))
            .collect()
    }

    fn owned(list: &[(Kind, &str, &str)]) -> Vec<(Kind, String, String)> {
        list.iter()
            .map(|&(kind, old, new)| (kind, old.to_owned(), new.to_owned()))
            .collect()
    }

    use Kind::{Agent, Project};

    #[test]
    fn fleet_join_composition_follows_sequence_order_and_allows_a_return() {
        let there = join(1, &[(Project, "A", "B"), (Agent, "h1", "hX")]);
        let back = join(2, &[(Project, "B", "A"), (Agent, "hX", "h1")]);
        let onward = join(3, &[(Project, "A", "C")]);
        assert_eq!(
            pairs(std::slice::from_ref(&there)),
            owned(&[(Project, "A", "B"), (Agent, "h1", "hX")])
        );
        // Given in either order, the sequence decides.
        for history in [
            vec![there.clone(), back.clone()],
            vec![back.clone(), there.clone()],
        ] {
            assert_eq!(
                pairs(&history),
                owned(&[(Project, "B", "A"), (Agent, "hX", "h1")])
            );
        }
        assert_eq!(
            pairs(&[there.clone(), back.clone(), onward]),
            owned(&[
                (Project, "A", "C"),
                (Project, "B", "C"),
                (Agent, "hX", "h1")
            ])
        );
        let chain = join(2, &[(Project, "B", "C")]);
        assert_eq!(
            pairs(&[there.clone(), chain]),
            owned(&[
                (Project, "A", "C"),
                (Project, "B", "C"),
                (Agent, "h1", "hX")
            ])
        );
        assert_eq!(pairs(&[there.clone(), there]).len(), 2);
    }

    #[test]
    fn fleet_join_composition_refuses_a_malformed_entry() {
        for bad in [
            join(1, &[(Project, "A", "A")]),
            join(1, &[(Project, "", "A")]),
            join(1, &[(Project, "A", "B"), (Project, "A", "C")]),
            join(1, &[(Project, "A", "B"), (Project, "B", "A")]),
            join(
                1,
                &[
                    (Project, "A", "B"),
                    (Project, "B", "C"),
                    (Project, "C", "A"),
                ],
            ),
        ] {
            assert_eq!(changes(&[bad]), Err(Malformed));
        }
        // The same pair twice in one entry is no contradiction.
        assert!(changes(&[join(1, &[(Project, "A", "B"), (Project, "A", "B")])]).is_ok());
    }
}
