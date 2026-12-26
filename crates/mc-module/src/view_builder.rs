//! Building the next view. A view is cumulative: it repeats every edit of the
//! previous one that still names a message in the transcript, with that
//! edit's original `since`, and adds the new edits with its own version. A
//! new edit replaces a carried one it supersedes: an inserted message with
//! the same id, and the cut, along with every edit on a message the new cut
//! removes. Then
//! it adds whatever the provider rules require because of the new edits (a
//! signed reasoning part whose history changed must go too), and checks the
//! result with the same functions the runner will use, so ck-mc never
//! publishes a view the runner would refuse.

use cortexkit_role_compaction::read::Entry;
use cortexkit_role_compaction::rules::ProviderRules;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use cortexkit_compaction_view::render::{self as view, edits_for_transcript};
use cortexkit_compaction_view::rules;
use cortexkit_role_compaction::part::Seal;
use cortexkit_role_compaction::rules::SignedParts;
use cortexkit_role_compaction::view::{Edit, EditOp, View, ViewRefusal};

/// Positive certificates for inserted payloads. The full planner still checks
/// IDs, anchors, conflicts, cuts and transcript targets on every build; only
/// immutable text/image validation is reused after an exact payload match.
///
/// The three caches keep one shared copy of each edit they hold
/// ([`ValidationCache::shared`]): the history head is usually among them,
/// and it is the largest text a session holds.
#[derive(Clone, Default)]
pub(crate) struct ValidationCache {
    inserts: Vec<Arc<Edit>>,
    hash_prefix: Vec<(Arc<Edit>, sha2::Sha256)>,
    hash_anchor: Option<String>,
    wire_sizes: Vec<(Arc<Edit>, usize)>,
}

impl ValidationCache {
    pub(crate) fn prime(&mut self, entries: &[Entry], view: &View) {
        self.inserts = view
            .edits
            .iter()
            .filter(|e| matches!(e.op, EditOp::Insert { .. }))
            .filter(|e| view::plan(entries, std::slice::from_ref(e)).is_ok())
            .map(|e| self.shared(e))
            .collect();
        self.seal(
            view.version,
            view.edits.clone(),
            view.built_through.clone(),
            view.new_signed.clone(),
        );
        self.encoded_size(view);
    }

    /// The copy of `edit` a cache already holds, or a new one.
    fn shared(&self, edit: &Edit) -> Arc<Edit> {
        self.inserts
            .iter()
            .chain(self.hash_prefix.iter().map(|(kept, _)| kept))
            .chain(self.wire_sizes.iter().map(|(kept, _)| kept))
            .find(|kept| ***kept == *edit)
            .cloned()
            .unwrap_or_else(|| Arc::new(edit.clone()))
    }

    /// RFC 8785 orders the policy anchor before edits, then the signed policy
    /// and version. Reuse
    /// SHA-256 state only for an exact unchanged leading edit sequence; encode
    /// changed edits and the version through the same pinned JCS serializer.
    /// This produces the contract's checksum without hashing old history again.
    fn seal(
        &mut self,
        version: u64,
        edits: Vec<Edit>,
        built_through: Option<String>,
        new_signed: Option<String>,
    ) -> View {
        use sha2::{Digest, Sha256};
        let _timing = crate::build_timing::stage("view.checksum");
        let mut hash = Sha256::new();
        if self.hash_anchor != built_through {
            self.hash_prefix.clear();
            self.hash_anchor = built_through.clone();
        }
        hash.update(b"{");
        if let Some(anchor) = &built_through {
            hash.update(b"\"built_through\":");
            hash.update(serde_jcs::to_vec(anchor).expect("canonical anchor"));
            hash.update(b",");
        }
        hash.update(b"\"edits\":[");
        let mut unchanged = true;
        let mut prefix = Vec::new();
        for (index, edit) in edits.iter().enumerate() {
            if index > 0 {
                hash.update(b",");
            }
            if unchanged
                && self
                    .hash_prefix
                    .get(index)
                    .is_some_and(|(old, _)| **old == *edit)
            {
                hash = self.hash_prefix[index].1.clone();
            } else {
                unchanged = false;
                let value = serde_json::to_value(edit).expect("edit value");
                hash.update(serde_jcs::to_vec(&value).expect("canonical edit"));
            }
            // Cache hashes for up to four leading edits to bound memory even
            // for a long cumulative edit list.
            if index < 4 {
                prefix.push((self.shared(edit), hash.clone()));
            }
        }
        hash.update(b"]");
        if let Some(policy) = &new_signed {
            hash.update(b",\"new_signed\":");
            hash.update(serde_jcs::to_vec(policy).expect("canonical signed policy"));
        }
        hash.update(b",\"version\":");
        hash.update(serde_jcs::to_vec(&serde_json::json!(version)).expect("canonical version"));
        hash.update(b"}");
        let mut view = View::seal(version, vec![]);
        view.checksum = cortexkit_role_compaction::Digest::from_bytes(hash.finalize().into());
        view.edits = edits;
        view.built_through = built_through;
        view.new_signed = new_signed;
        self.hash_prefix = prefix;
        view
    }

    pub(crate) fn encoded_size(&mut self, view: &View) -> usize {
        let mut header =
            serde_json::json!({"version":view.version,"checksum":view.checksum,"edits":[]});
        if let Some(anchor) = &view.built_through {
            header["built_through"] = serde_json::json!(anchor);
        }
        if let Some(policy) = &view.new_signed {
            header["new_signed"] = serde_json::json!(policy);
        }
        let mut size = serde_json::to_vec(&header).expect("view header").len();
        let mut next = Vec::new();
        for (index, edit) in view.edits.iter().enumerate() {
            let bytes = self
                .wire_sizes
                .iter()
                .find(|(old, _)| **old == *edit)
                .map(|(_, size)| *size)
                .unwrap_or_else(|| serde_json::to_vec(edit).expect("edit bytes").len());
            size = size
                .saturating_add(bytes)
                .saturating_add(usize::from(index > 0));
            if index < 4 {
                next.push((self.shared(edit), bytes));
            }
        }
        self.wire_sizes = next;
        size
    }

    fn check(
        &mut self,
        entries: &[Entry],
        candidate: &View,
        rules: &ProviderRules,
        floor: rules::Floor<'_>,
        cut_anchor: Option<&crate::index::CutAnchor>,
    ) -> Result<(), ViewRefusal> {
        let edits = &candidate.edits;
        #[cfg(all(feature = "notice-cost-timing", target_os = "linux"))]
        {
            crate::notice_cost_timing::observe("view.held_entries", entries.len() as u64);
            crate::notice_cost_timing::observe("view.edit_count", edits.len() as u64);
            crate::notice_cost_timing::observe(
                "view.max_text_bytes",
                entries
                    .iter()
                    .flat_map(crate::neutral::carried_parts)
                    .filter_map(|p| match &p.body {
                        cortexkit_role_compaction::part::PartBody::Text { text } => {
                            Some(text.len() as u64)
                        }
                        _ => None,
                    })
                    .max()
                    .unwrap_or(0),
            );
        }
        let mut bounded = edits.to_vec();
        for edit in &mut bounded {
            if self.inserts.iter().any(|kept| kept.op == edit.op) {
                let _timing = crate::notice_cost_timing::span("view.cached_payload");
                if let EditOp::Insert { message, .. } = &mut edit.op {
                    message.texts.clear();
                    message.images.clear();
                }
            } else if matches!(edit.op, EditOp::Insert { .. }) {
                let _timing = crate::notice_cost_timing::span("view.new_payload");
            }
        }
        let targets: HashSet<&str> = edits
            .iter()
            .filter_map(|e| match &e.op {
                EditOp::Drop { mid, .. } | EditOp::Replace { mid, .. } => Some(mid.as_str()),
                EditOp::Cut { through } => Some(through.as_str()),
                EditOp::Insert {
                    at: cortexkit_role_compaction::view::InsertAt::Before(mid),
                    ..
                } => Some(mid.as_str()),
                _ => None,
            })
            .collect();
        let cut = edits
            .iter()
            .filter_map(|e| match &e.op {
                EditOp::Cut { through } => entries
                    .iter()
                    .find(|e| &e.mid == through)
                    .map(|e| e.ordinal)
                    .or_else(|| {
                        cut_anchor
                            .filter(|anchor| &anchor.mid == through)
                            .map(|anchor| anchor.ordinal)
                    }),
                _ => None,
            })
            .max();
        // Planning renders every untouched part and hashes its cloned body,
        // even though this provider discards the plan. Structural validation
        // only needs named targets/anchors, the entire cut prefix (running
        // calls there veto a cut), and the entry the request ends on: the
        // check that a view never removes the request's final turn looks for
        // the newest entry with parts, so a projection without it would
        // judge some earlier entry to be the end. All edits remain,
        // preserving duplicate-ID and cross-edit checks. The provider's
        // binding rules need three more: every entry with a bound part, the
        // entry the view says it was built through (bound parts generated
        // after it are judged against this view), and the signed floor's
        // entry, without which the floor covers nothing. A trailing system
        // note also protects the newest non-system turn.
        let final_turn = entries
            .iter()
            .rev()
            .find(|e| crate::neutral::has_carried_parts(e))
            .map(|e| e.ordinal);
        let final_non_system = entries
            .iter()
            .rev()
            .find(|e| {
                crate::neutral::has_carried_parts(e)
                    && e.role != cortexkit_role_compaction::read::Role::System
            })
            .map(|e| e.ordinal);
        let mut touched: Vec<_> = entries
            .iter()
            .filter(|e| {
                targets.contains(e.mid.as_str())
                    || cut.is_some_and(|cut| e.ordinal <= cut)
                    || Some(e.ordinal) == final_turn
                    || Some(e.ordinal) == final_non_system
                    || candidate.built_through.as_ref() == Some(&e.mid)
                    || floor.mid() == Some(e.mid.as_str())
                    || crate::neutral::carried_parts(e).any(|part| {
                        part.seal == Seal::Signed
                            || (rules.signed_parts != SignedParts::None
                                && part.seal == Seal::Encrypted)
                    })
            })
            .cloned()
            .collect();
        // The planner finds a cut's message among the entries it is given. A
        // cut through the anchored cut message gets an entry with that id
        // and no parts: nothing in it can run, be signed, or end the request,
        // which is true of the cut the runner already applies there.
        if let Some(anchor) = cut_anchor.filter(|anchor| targets.contains(anchor.mid.as_str())) {
            touched.insert(
                0,
                Entry::new(
                    anchor.ordinal,
                    anchor.mid.clone(),
                    cortexkit_role_compaction::read::Role::User,
                    0,
                    Vec::new(),
                ),
            );
        }
        {
            let _timing = crate::notice_cost_timing::span("view.bounded_plan");
            let bounded = View::seal_with_policy(
                candidate.version,
                bounded,
                candidate.built_through.clone(),
                candidate.new_signed.clone(),
            );
            if bounded.built_through.is_some() || bounded.new_signed.is_some() {
                view::plan_view(&touched, &bounded, rules, floor)?;
            } else {
                // An unflagged runner plans explicit edits only; no signed
                // part may rely on render-time stripping to make them valid.
                view::plan(&touched, &bounded.edits)?;
                rules::check(&touched, &bounded.edits, rules, floor).map_err(ViewRefusal::Rule)?;
            }
        }
        self.inserts = edits
            .iter()
            .filter(|e| matches!(e.op, EditOp::Insert { .. }))
            .map(|e| self.shared(e))
            .collect();
        Ok(())
    }
}

/// The next view, or `None` when it would change nothing: no new edit, and
/// nothing of the previous view left out. Carried edits for which `retire`
/// holds are left out, such as a history head with no summaries left to show.
pub fn next_view(
    previous: Option<&View>,
    entries: &[Entry],
    new_ops: Vec<EditOp>,
    rules: &ProviderRules,
    version: u64,
    retire: impl Fn(&EditOp) -> bool,
) -> Result<Option<View>, ViewRefusal> {
    next_view_cached(
        previous,
        entries,
        new_ops,
        ViewPolicy {
            rules,
            version,
            built_through: None,
            new_signed: None,
            signed_floor: None,
            cut_anchor: None,
            force: false,
        },
        retire,
        &mut ValidationCache::default(),
    )
}

pub(crate) struct ViewPolicy<'a> {
    /// A runner serving its no-view fallback needs a fresh version even when
    /// the repaired edits are identical to the accepted view.
    pub force: bool,
    pub rules: &'a ProviderRules,
    pub version: u64,
    pub built_through: Option<String>,
    pub new_signed: Option<String>,
    /// The entry id of the runner's signed floor, if it has one. After a
    /// tool-set change on a model that binds reasoning to the request prefix,
    /// the runner strips bound parts at or before that entry from every
    /// request. They need no drop, so every binding check gets the floor.
    pub signed_floor: Option<String>,
    /// The cut message when the index holds it only by its anchor
    /// ([`crate::index::CutAnchor`]): a cut through it, carried or new, ends
    /// at it, and it holds nothing a view could edit.
    pub cut_anchor: Option<&'a crate::index::CutAnchor>,
}

pub(crate) fn next_view_cached(
    previous: Option<&View>,
    entries: &[Entry],
    new_ops: Vec<EditOp>,
    policy: ViewPolicy<'_>,
    retire: impl Fn(&EditOp) -> bool,
    validation: &mut ValidationCache,
) -> Result<Option<View>, ViewRefusal> {
    next_view_with_riders(
        previous,
        entries,
        new_ops,
        policy,
        retire,
        validation,
        RideDrops::default(),
    )
}

#[derive(Clone, Copy, Default)]
pub(crate) struct RideDrops<'a> {
    pub parts: &'a [crate::lanes::PartKey],
    pub prefix_changes: bool,
}

fn part_edit_target(op: &EditOp) -> Option<(&str, &str)> {
    match op {
        EditOp::Drop {
            mid,
            part: Some(part),
        }
        | EditOp::Replace { mid, part, .. } => Some((mid.as_str(), part.as_str())),
        _ => None,
    }
}

/// The parts that edits new in view `version` drop.
pub(crate) fn dropped_at(edits: &[Edit], version: u64) -> HashSet<(&str, &str)> {
    edits
        .iter()
        .filter(|edit| edit.since == version && matches!(edit.op, EditOp::Drop { .. }))
        .filter_map(|edit| part_edit_target(&edit.op))
        .collect()
}

/// The parts a list of edits drops or replaces, whole messages included.
pub(crate) struct EditedParts<'a> {
    parts: HashSet<(&'a str, &'a str)>,
    messages: HashSet<&'a str>,
}

impl<'a> EditedParts<'a> {
    pub(crate) fn of(ops: impl Iterator<Item = &'a EditOp>) -> Self {
        let (mut parts, mut messages) = (HashSet::new(), HashSet::new());
        for op in ops {
            #[cfg(test)]
            merge_tests::looked();
            if let EditOp::Drop { mid, part: None } = op {
                messages.insert(mid.as_str());
            }
            parts.extend(part_edit_target(op));
        }
        Self { parts, messages }
    }

    pub(crate) fn contains(&self, mid: &str, part: &str) -> bool {
        self.messages.contains(mid) || self.parts.contains(&(mid, part))
    }
}

/// What an edit changes. Two equal edits always change the same thing, so an
/// edit is only ever compared with the others that share its target: a view
/// of a long chat carries hundreds of edits, and comparing each new one with
/// all of them would grow with their product.
#[derive(PartialEq, Eq, Hash)]
enum Target<'a> {
    Part(&'a str, &'a str),
    Message(&'a str),
    Insert(&'a str),
    Cut,
    Other,
}

fn target(op: &EditOp) -> Target<'_> {
    match op {
        EditOp::Drop { mid, part: None } => Target::Message(mid),
        EditOp::Insert { message, .. } => Target::Insert(&message.id),
        EditOp::Cut { .. } => Target::Cut,
        _ => part_edit_target(op).map_or(Target::Other, |(mid, part)| Target::Part(mid, part)),
    }
}

/// Edits by [`Target`]. The target alone never makes two edits the same: a
/// dropped tool result can need one edit for its output and one for its
/// attachments.
#[derive(Default)]
struct ByTarget<'a>(HashMap<Target<'a>, Vec<&'a EditOp>>);

impl<'a> ByTarget<'a> {
    fn of(ops: impl IntoIterator<Item = &'a EditOp>) -> Self {
        let mut held = Self::default();
        for op in ops {
            held.0.entry(target(op)).or_default().push(op);
        }
        held
    }

    fn contains(&self, op: &EditOp) -> bool {
        self.0
            .get(&target(op))
            .is_some_and(|held| held.iter().any(|held| same_edit(held, op)))
    }

    /// Whether `op` was not held yet; it is from now on.
    fn insert(&mut self, op: &'a EditOp) -> bool {
        let held = self.0.entry(target(op)).or_default();
        let new = !held.iter().any(|held| same_edit(held, op));
        if new {
            held.push(op);
        }
        new
    }
}

fn same_edit(a: &EditOp, b: &EditOp) -> bool {
    #[cfg(test)]
    merge_tests::looked();
    a == b
}

/// Stored identities the host never renders. Cut and insert anchors still
/// use their transcript positions; only drops and replacements are barred.
#[derive(Default)]
pub(crate) struct OmittedTargets<'a> {
    parts: HashSet<(&'a str, &'a str)>,
    entries: HashSet<&'a str>,
}

impl<'a> OmittedTargets<'a> {
    pub(crate) fn of(entries: &'a [Entry]) -> Self {
        let mut targets = Self::default();
        for entry in entries {
            let mut carried = false;
            let mut omitted = false;
            for part in crate::neutral::all_parts(entry) {
                if crate::neutral::carries_part(part) {
                    carried = true;
                } else {
                    omitted = true;
                    targets.parts.insert((entry.mid.as_str(), part.id.as_str()));
                }
            }
            if omitted && !carried {
                targets.entries.insert(entry.mid.as_str());
            }
        }
        targets
    }

    pub(crate) fn forbids(&self, op: &EditOp) -> bool {
        match op {
            EditOp::Drop { mid, part: None } => self.entries.contains(mid.as_str()),
            _ => part_edit_target(op).is_some_and(|target| self.parts.contains(&target)),
        }
    }
}

pub(crate) fn next_view_with_riders(
    previous: Option<&View>,
    entries: &[Entry],
    new_ops: Vec<EditOp>,
    policy: ViewPolicy<'_>,
    retire: impl Fn(&EditOp) -> bool,
    validation: &mut ValidationCache,
    riders: RideDrops<'_>,
) -> Result<Option<View>, ViewRefusal> {
    let _timing = crate::build_timing::stage("view.next");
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
    // Only a new cut asks where messages sit, and it asks for every edit's.
    let mut ordinals: HashMap<&str, u64> = HashMap::new();
    if new_ops.iter().any(|op| matches!(op, EditOp::Cut { .. })) {
        for entry in entries {
            #[cfg(test)]
            merge_tests::looked();
            ordinals.entry(&entry.mid).or_insert(entry.ordinal);
        }
        if let Some(anchor) = cut_anchor {
            ordinals.entry(&anchor.mid).or_insert(anchor.ordinal);
        }
    }
    let new_cut = new_ops.iter().find_map(|op| match op {
        EditOp::Cut { through } => ordinals.get(through.as_str()).copied(),
        _ => None,
    });
    let newly_cut = |mid: &str| {
        new_cut.is_some_and(|cut| ordinals.get(mid).is_some_and(|ordinal| *ordinal <= cut))
    };
    let new_inserts: HashSet<&str> = new_ops
        .iter()
        .filter_map(|op| match op {
            EditOp::Insert { message, .. } => Some(message.id.as_str()),
            _ => None,
        })
        .collect();
    // A changed inserted message keeps its place among the inserts, so the
    // history head's two messages stay in order (`m[0]` before `m[1]`) when
    // only one of them changes. Appending it instead would move it behind
    // the other and rewrite the whole request.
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
    // A part that new edits change loses its earlier edits: a drop of a
    // part an earlier view only trimmed replaces the trimming.
    let newly_edited: HashSet<(&str, &str)> = new_ops.iter().filter_map(part_edit_target).collect();
    let proposed = ByTarget::of(&new_ops);
    let replaced = |edit: &Edit| match &edit.op {
        EditOp::Insert { message, .. } => {
            new_inserts.contains(message.id.as_str()) && !proposed.contains(&edit.op)
        }
        EditOp::Cut { .. } => new_cut.is_some() && !proposed.contains(&edit.op),
        EditOp::Drop { mid, part } => {
            newly_cut(mid)
                || part.as_deref().is_some_and(|part| {
                    newly_edited.contains(&(mid.as_str(), part)) && !proposed.contains(&edit.op)
                })
        }
        EditOp::Replace { mid, part, .. } => {
            newly_cut(mid)
                || (newly_edited.contains(&(mid.as_str(), part.as_str()))
                    && !proposed.contains(&edit.op))
        }
        // ck-mc never builds an op the contract doesn't define.
        _ => false,
    };
    edits.retain(|edit| !replaced(edit) && !retire(&edit.op));
    let new_ops: Vec<EditOp> = new_ops
        .into_iter()
        .filter(|op| match op {
            EditOp::Drop { mid, .. } | EditOp::Replace { mid, .. } => !newly_cut(mid),
            _ => true,
        })
        .collect();
    let dropped_some = edits.len() != previous_edits.len();
    // Which new edits the view does not have yet, neither carried nor asked
    // for earlier in this list.
    let mut held = ByTarget::of(edits.iter().map(|edit| &edit.op));
    let missing: Vec<bool> = new_ops.iter().map(|op| held.insert(op)).collect();
    let added = missing.contains(&true);
    edits.extend(
        new_ops
            .into_iter()
            .zip(missing)
            .filter(|(_, missing)| *missing)
            .map(|(op, _)| Edit::new(version, op)),
    );
    let policy_changed = previous.is_some_and(|previous| {
        previous.built_through.is_some() != built_through.is_some()
            || previous.new_signed != new_signed
    });
    let ordinary_view = force || added || dropped_some || replaced_in_place || policy_changed;
    // Decide whether the ordinary view changes first, after pruning stale
    // edits and comparing the head. Optional drops cannot pay for a rewrite.
    if !ordinary_view && (!riders.prefix_changes || riders.parts.is_empty()) {
        return Ok(None);
    }
    if !riders.parts.is_empty() {
        let drops: Vec<_> = riders
            .parts
            .iter()
            .filter(|(mid, part)| {
                !omitted.parts.contains(&(mid.as_str(), part.as_str())) && !newly_cut(mid)
            })
            .collect();
        if drops.is_empty() && !ordinary_view {
            return Ok(None);
        }
        // Replacing a carried trimming edit with a whole drop follows the
        // same rule as ordinary edits. Earlier lanes already had first pick.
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
    {
        let _timing = crate::build_timing::stage("view.signed_parts");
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
    }
    let view = validation.seal(version, edits, built_through, new_signed);
    let _timing = crate::build_timing::stage("view.check");
    {
        let _timing = crate::notice_cost_timing::span("view.check_carried");
        view::check_carried(previous, &view)?;
    }
    {
        let _timing = crate::notice_cost_timing::span("view.plan");
        // The view was sealed immediately above. Planning performs every edit
        // and transcript check that apply performs, without constructing and
        // hashing rendered message parts that this provider would discard.
        validation.check(entries, &view, rules, floor, cut_anchor)?;
    }
    Ok(Some(view))
}

/// The previous view's edits that still name a message in the transcript
/// ([`edits_for_transcript`]). A cut through the cut message held only by its
/// anchor still names it; nothing else may name the anchor.
fn carried_edits(
    entries: &[Entry],
    previous: &[Edit],
    cut_anchor: Option<&crate::index::CutAnchor>,
) -> Vec<Edit> {
    let Some(anchor) = cut_anchor else {
        return edits_for_transcript(entries, previous);
    };
    let kept = edits_for_transcript(entries, previous);
    let mut kept = kept.into_iter().peekable();
    // `edits_for_transcript` keeps the order; put the anchored cut back in
    // its place among the edits it kept.
    let mut carried = Vec::with_capacity(previous.len());
    for edit in previous {
        if kept.peek() == Some(edit) {
            carried.push(kept.next().expect("peeked"));
        } else if matches!(&edit.op, EditOp::Cut { through } if *through == anchor.mid) {
            carried.push(edit.clone());
        }
    }
    carried
}

#[cfg(test)]
#[path = "view_builder_merge_tests.rs"]
mod merge_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_role_compaction::part::{Part, PartBody};
    use cortexkit_role_compaction::read::Role;
    use cortexkit_role_compaction::rules::{EditCost, RuleBreak};
    use serde_json::json;

    #[test]
    fn bounded_validation_checks_kept_encrypted_parts_not_named_by_an_edit() {
        let text = |id| Part::new(id, PartBody::Text { text: "ok".into() });
        let entries = [
            Entry::new(1, "start", Role::User, 1, vec![text("t1"), text("t2")]),
            Entry::new(
                2,
                "reasoning",
                Role::Assistant,
                2,
                vec![Part::new(
                    "r",
                    PartBody::Reasoning {
                        text: None,
                        text_bytes: None,
                    },
                )
                .with_seal(Seal::Encrypted)],
            ),
            Entry::new(3, "tail", Role::User, 3, vec![text("t3")]),
        ];
        let proposed = View::seal(
            1,
            vec![Edit::new(
                1,
                EditOp::Drop {
                    mid: "start".into(),
                    part: Some("t1".into()),
                },
            )],
        );
        assert_eq!(
            ValidationCache::default().check(
                &entries,
                &proposed,
                &ProviderRules::new(SignedParts::Bound, EditCost::Suffix),
                rules::Floor::none(),
                None,
            ),
            Err(ViewRefusal::Rule(RuleBreak::SignedPartInvalid {
                mid: "reasoning".into(),
                part: "r".into(),
            })),
        );
    }

    /// The caches share one copy of each edit they hold, the history head
    /// among them, and keep it across builds that leave the edit as it was.
    #[test]
    fn the_caches_share_one_copy_of_each_edit() {
        let mut cache = ValidationCache::default();
        let edits = vec![
            Edit::new(1, insert("m0", &"history ".repeat(10_000))),
            Edit::new(1, insert("m1", "delta")),
        ];
        let view = cache.seal(1, edits.clone(), None, None);
        cache.encoded_size(&view);
        cache.prime(&[], &view);
        let head = cache.hash_prefix[0].0.clone();
        assert_eq!(*head, edits[0]);
        assert!(Arc::ptr_eq(&cache.wire_sizes[0].0, &head));
        assert_eq!(cache.inserts.len(), 2);
        assert!(Arc::ptr_eq(&cache.inserts[0], &head));
        let next = cache.seal(2, edits, None, None);
        cache.encoded_size(&next);
        assert!(Arc::ptr_eq(&cache.hash_prefix[0].0, &head));
        assert!(Arc::ptr_eq(&cache.wire_sizes[0].0, &head));
    }

    #[test]
    fn cached_sealing_and_size_match_contract_bytes_on_every_change() {
        let mut cache = ValidationCache::default();
        for version in [1, 2, 10, 9_007_199_254_740_993, u64::MAX] {
            for suffix in ["same", "changed", "same"] {
                let mut edits = vec![
                    Edit::new(
                        1,
                        insert("m0", &"history \"\\\n 雪 §quoted§ ".repeat(12_000)),
                    ),
                    Edit::new(1, insert("m1", "delta")),
                ];
                edits.push(Edit::new(version,EditOp::Replace {mid:"target".into(),part:"part".into(),field:"input.options".into(),value:json!({"z":1e21,"a":-0.0,"fraction":1.25,"unicode":"\u{1f600}","suffix":suffix}),expect:"digest".into()}));
                let reference = View::seal(version, edits.clone());
                let next = cache.seal(version, edits, None, None);
                assert_eq!(
                    serde_json::to_vec(&next).unwrap(),
                    serde_json::to_vec(&reference).unwrap()
                );
                assert_eq!(
                    cache.encoded_size(&next),
                    serde_json::to_vec(&reference).unwrap().len()
                );
            }
        }
    }

    #[test]
    fn contract_update_cached_policy_checksum_matches_contract() {
        let mut cache = ValidationCache::default();
        for anchor in [None, Some("m2"), Some("m2"), Some("new-branch"), None] {
            for strip in [None, Some("strip"), None] {
                let edits = vec![Edit::new(1, insert("m0", "history"))];
                let expected = View::seal_with_policy(
                    3,
                    edits.clone(),
                    anchor.map(str::to_owned),
                    strip.map(str::to_owned),
                );
                let actual = cache.seal(
                    3,
                    edits,
                    anchor.map(str::to_owned),
                    strip.map(str::to_owned),
                );
                assert_eq!(actual, expected);
                assert_eq!(
                    cache.encoded_size(&actual),
                    serde_json::to_vec(&expected).unwrap().len()
                );
            }
        }
    }

    fn insert(id: &str, text: &str) -> EditOp {
        EditOp::Insert {
            at: cortexkit_role_compaction::view::InsertAt::Start,
            message: cortexkit_role_compaction::view::InsertedMessage::new(
                id,
                Role::User,
                vec![text.into()],
            ),
        }
    }

    fn insert_ids(view: &View) -> Vec<String> {
        view.edits
            .iter()
            .filter_map(|edit| match &edit.op {
                EditOp::Insert { message, .. } => Some(message.id.clone()),
                _ => None,
            })
            .collect()
    }

    /// When only the first of two inserted messages changes, it keeps its
    /// place: the history head stays `m[0]` then `m[1]`.
    #[test]
    fn a_changed_insert_keeps_its_place_among_the_inserts() {
        let rules = ProviderRules::new(SignedParts::None, EditCost::Suffix);
        let first = next_view(
            None,
            &[],
            vec![insert("m0", "baseline"), insert("m1", "nothing new")],
            &rules,
            1,
            |_| false,
        )
        .unwrap()
        .unwrap();
        let second = next_view(
            Some(&first),
            &[],
            vec![
                insert("m0", "baseline, folded"),
                insert("m1", "nothing new"),
            ],
            &rules,
            2,
            |_| false,
        )
        .unwrap()
        .expect("a changed m[0] is a new view");
        assert_eq!(insert_ids(&second), ["m0", "m1"]);
        assert_eq!(second.edits[0].since, 2);
        assert_eq!(second.edits[1].since, 1);
    }

    /// ck-mc checks a view with the runner's own functions before it
    /// publishes, so a lane that asks for an edit the contract forbids gets a
    /// refusal here, not a view the runner would refuse.
    #[test]
    fn a_view_the_runner_would_refuse_is_never_built() {
        let reasoning = Part::new(
            "r1",
            PartBody::Reasoning {
                text: None,
                text_bytes: Some(40),
            },
        )
        .with_seal(Seal::Encrypted);
        let entry = Entry::new(1, "m1", Role::Assistant, 0, vec![reasoning.clone()]);
        // A later message, so dropping m1's only part leaves the request a
        // turn to end on.
        let later = Entry::new(
            2,
            "m2",
            Role::User,
            0,
            vec![Part::new(
                "t",
                PartBody::Text {
                    text: "next".into(),
                },
            )],
        );
        let rules = ProviderRules::new(SignedParts::None, EditCost::Suffix);
        // A sealed part can be dropped but never replaced.
        let replace = EditOp::Replace {
            mid: "m1".into(),
            part: "r1".into(),
            field: "text".into(),
            value: json!("shorter"),
            expect: reasoning.digest.clone(),
        };
        assert!(next_view(
            None,
            std::slice::from_ref(&entry),
            vec![replace],
            &rules,
            1,
            |_| false
        )
        .is_err());
        let drop = EditOp::Drop {
            mid: "m1".into(),
            part: Some("r1".into()),
        };
        assert!(matches!(
            next_view(None, &[entry, later], vec![drop], &rules, 1, |_| false),
            Ok(Some(_))
        ));
    }

    fn text_entry(ordinal: u64, role: Role) -> Entry {
        Entry::new(
            ordinal,
            format!("m{ordinal}"),
            role,
            0,
            vec![Part::new(
                "t",
                PartBody::Text {
                    text: format!("message {ordinal}").into(),
                },
            )],
        )
    }

    /// The view check plans only the entries a view names, the cut prefix,
    /// and the entry the request ends on. Without that last one, a cut far
    /// from the end looked like a cut through the final turn, and every
    /// history view was refused.
    #[test]
    fn the_bounded_check_judges_the_final_turn_by_the_whole_transcript() {
        let rules = ProviderRules::new(SignedParts::None, EditCost::Suffix);
        let mut entries: Vec<Entry> = (1..=6)
            .map(|n| {
                text_entry(
                    n,
                    if n % 2 == 1 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                )
            })
            .collect();
        // A message with no parts after the end, as a step the runner has
        // opened but not filled.
        entries.push(Entry::new(7, "m7", Role::Assistant, 0, vec![]));
        let cut = |through: &str| EditOp::Cut {
            through: through.into(),
        };
        let mut cache = ValidationCache::default();
        let early = next_view_cached(
            None,
            &entries,
            vec![cut("m2")],
            ViewPolicy {
                rules: &rules,
                version: 1,
                built_through: entries.last().map(|e| e.mid.clone()),
                new_signed: None,
                signed_floor: None,
                force: false,
                cut_anchor: None,
            },
            |_| false,
            &mut cache,
        );
        assert!(matches!(early, Ok(Some(_))), "{early:?}");
        // A cut through the newest message with parts is still refused, even
        // with the empty message after it.
        let through_end = next_view_cached(
            None,
            &entries,
            vec![cut("m6")],
            ViewPolicy {
                rules: &rules,
                version: 1,
                built_through: entries.last().map(|e| e.mid.clone()),
                new_signed: None,
                signed_floor: None,
                force: false,
                cut_anchor: None,
            },
            |_| false,
            &mut cache,
        );
        assert!(
            matches!(
                through_end,
                Err(ViewRefusal::Rule(
                    cortexkit_role_compaction::rules::RuleBreak::FinalTurnRemoved { .. }
                ))
            ),
            "{through_end:?}"
        );
    }

    fn signed(id: &str) -> Part {
        Part::new(
            id,
            PartBody::Reasoning {
                text: None,
                text_bytes: Some(400),
            },
        )
        .with_seal(Seal::Signed)
    }

    fn said(id: &str) -> Part {
        Part::new(
            id,
            PartBody::Text {
                text: format!("text {id}").into(),
            },
        )
    }

    fn drop_part(mid: &str, part: &str) -> EditOp {
        EditOp::Drop {
            mid: mid.into(),
            part: Some(part.into()),
        }
    }

    /// The parts a view drops, as `mid/part`.
    fn dropped(view: &View) -> Vec<String> {
        view.edits
            .iter()
            .filter_map(|edit| match &edit.op {
                EditOp::Drop {
                    mid,
                    part: Some(part),
                } => Some(format!("{mid}/{part}")),
                _ => None,
            })
            .collect()
    }

    /// Build a view of `ops` under `floor`, unanchored or anchored at the
    /// newest entry with the `strip` policy.
    fn floor_view(
        entries: &[Entry],
        ops: Vec<EditOp>,
        anchored: bool,
        floor: Option<&str>,
    ) -> Result<Option<View>, ViewRefusal> {
        let rules = ProviderRules::new(SignedParts::Bound, EditCost::Suffix);
        next_view_cached(
            None,
            entries,
            ops,
            ViewPolicy {
                rules: &rules,
                version: 1,
                built_through: anchored
                    .then(|| entries.last().map(|entry| entry.mid.clone()))
                    .flatten(),
                new_signed: anchored.then(|| "strip".into()),
                signed_floor: floor.map(str::to_owned),
                force: false,
                cut_anchor: None,
            },
            |_| false,
            &mut ValidationCache::default(),
        )
    }

    /// After a tool-set change the runner strips the signed reasoning at or
    /// before its floor, so an edit before the floor invalidates nothing
    /// there: the view draws no drop for it, and a final turn whose only
    /// part is that reasoning is not judged removed.
    #[test]
    fn an_edit_before_the_signed_floor_draws_no_drop_for_reasoning_the_runner_strips() {
        let entries = vec![
            Entry::new(1, "m1", Role::User, 0, vec![said("t1")]),
            Entry::new(2, "m2", Role::Assistant, 0, vec![signed("r2"), said("t2")]),
            Entry::new(3, "m3", Role::User, 0, vec![said("t3")]),
            // The newest entry, where the runner put the floor: its only
            // part is signed reasoning.
            Entry::new(4, "m4", Role::Assistant, 0, vec![signed("r4")]),
        ];
        for anchored in [false, true] {
            // Without the floor, dropping m2's text invalidates m4's
            // reasoning, and dropping that removes the final turn.
            let refused = floor_view(&entries, vec![drop_part("m2", "t2")], anchored, None);
            assert!(
                matches!(
                    refused,
                    Err(ViewRefusal::Rule(
                        cortexkit_role_compaction::rules::RuleBreak::FinalTurnRemoved { .. }
                    ))
                ),
                "anchored {anchored}: {refused:?}"
            );
            let view = floor_view(&entries, vec![drop_part("m2", "t2")], anchored, Some("m4"))
                .unwrap_or_else(|refusal| panic!("anchored {anchored}: {refusal:?}"))
                .expect("a view");
            assert_eq!(dropped(&view), ["m2/t2"], "anchored {anchored}");
        }
    }

    /// Signed reasoning after the floor was generated after the strip and
    /// still binds to everything before it: an edit before the floor
    /// invalidates it, and it gets its drop as before.
    #[test]
    fn an_edit_before_the_signed_floor_still_invalidates_reasoning_after_it() {
        let entries = vec![
            Entry::new(1, "m1", Role::User, 0, vec![said("t1")]),
            Entry::new(2, "m2", Role::Assistant, 0, vec![signed("r2"), said("t2")]),
            Entry::new(3, "m3", Role::User, 0, vec![said("t3")]),
            Entry::new(4, "m4", Role::Assistant, 0, vec![signed("r4"), said("t4")]),
            Entry::new(5, "m5", Role::User, 0, vec![said("t5")]),
            Entry::new(6, "m6", Role::Assistant, 0, vec![signed("r6"), said("t6")]),
            Entry::new(7, "m7", Role::User, 0, vec![said("t7")]),
        ];
        for anchored in [false, true] {
            let built = |floor: Option<&str>| {
                let view = floor_view(&entries, vec![drop_part("m2", "t2")], anchored, floor)
                    .unwrap_or_else(|refusal| panic!("anchored {anchored}: {refusal:?}"))
                    .expect("a view");
                dropped(&view)
            };
            assert_eq!(built(None), ["m2/t2", "m4/r4", "m6/r6"]);
            assert_eq!(built(Some("m4")), ["m2/t2", "m6/r6"]);
            // A floor at an entry with no signed part of its own, which no
            // edit names, still covers the reasoning before it.
            assert_eq!(built(Some("m5")), ["m2/t2", "m6/r6"]);
            // A floor naming no entry held here covers nothing.
            assert_eq!(built(Some("gone")), ["m2/t2", "m4/r4", "m6/r6"]);
        }
    }
    #[test]
    fn cached_insert_checks_match_full_apply_on_valid_and_invalid_views() {
        use cortexkit_role_compaction::read::Role;
        use cortexkit_role_compaction::view::{InsertAt, InsertedMessage};
        let mut entries = vec![Entry::new(1, "m1", Role::User, 0, vec![])];
        entries.push(Entry::new(
            2,
            "m2",
            Role::Assistant,
            0,
            vec![Part::new(
                "p2",
                PartBody::Tool(cortexkit_role_compaction::part::ToolPart::new(
                    "call",
                    "read",
                    json!({"path":"a.rs"}),
                    cortexkit_role_compaction::part::ToolStatus::Running,
                )),
            )],
        ));
        entries.push(Entry::new(
            3,
            "m3",
            Role::User,
            0,
            vec![Part::new(
                "p3",
                PartBody::Text {
                    text: "original reference §9§".into(),
                },
            )
            .with_tag(3)],
        ));
        let head = Edit::new(
            1,
            EditOp::Insert {
                at: InsertAt::Start,
                message: InsertedMessage::new(
                    "m0",
                    Role::User,
                    vec!["unchanged history ".repeat(12_000)],
                ),
            },
        );
        let before = View::seal(1, vec![head.clone()]);
        let mut cache = ValidationCache::default();
        cache.prime(&entries, &before);
        let mut cases = vec![vec![head.clone()], vec![head.clone(), head.clone()]];
        for (at, text, role) in [
            (InsertAt::Start, "a new valid head", Role::User),
            (InsertAt::Start, "invalid §99§ inserted tag", Role::User),
            (
                InsertAt::Before("missing".into()),
                "unknown anchor",
                Role::User,
            ),
            (
                InsertAt::Start,
                "unknown role",
                Role::Unknown("new-role".into()),
            ),
        ] {
            cases.push(vec![
                head.clone(),
                Edit::new(
                    2,
                    EditOp::Insert {
                        at,
                        message: InsertedMessage::new("delta", role, vec![text.into()]),
                    },
                ),
            ]);
        }
        cases.push(vec![
            head,
            Edit::new(
                2,
                EditOp::Drop {
                    mid: "missing".into(),
                    part: None,
                },
            ),
        ]);
        for op in [
            EditOp::Cut {
                through: "m1".into(),
            },
            EditOp::Cut {
                through: "m2".into(),
            },
            EditOp::Drop {
                mid: "m2".into(),
                part: Some("p2".into()),
            },
            EditOp::Replace {
                mid: "m3".into(),
                part: "p3".into(),
                field: "text".into(),
                value: json!("own §3§ and original §9§"),
                expect: entries[2].parts[0].digest.clone(),
            },
            EditOp::Replace {
                mid: "m3".into(),
                part: "p3".into(),
                field: "text".into(),
                value: json!("foreign §7§"),
                expect: entries[2].parts[0].digest.clone(),
            },
        ] {
            cases.push(vec![Edit::new(2, op)]);
        }
        for edits in cases {
            let view = View::seal(2, edits);
            assert_eq!(
                cache.check(
                    &entries,
                    &view,
                    &ProviderRules::new(SignedParts::None, EditCost::Suffix),
                    rules::Floor::none(),
                    None,
                ),
                view::apply(&entries, &view).map(|_| ())
            );
        }
    }
}
