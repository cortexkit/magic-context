//! Rebase already-served reductions onto a moved transcript's compact tail.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use cortexkit_compaction_view::{render, rules::Floor};
use cortexkit_role_compaction::{
    part::{Part, PartBody, Seal, ToolPart},
    read::{Entry, Role},
    rules::ProviderRules,
    view::{Edit, EditOp, InsertAt, View, ViewRefusal},
};
use serde_json::Value;

use super::closed::{sources, CarriedEdits, Closed, MoveRow, QueuedDrops, SourceAttachment};
use crate::index::Index;
use crate::lanes::{self, Edited, PartKey, Shape};
use crate::{calibration::LocalMass, count::Counter, neutral, tokens};

#[derive(Clone, Copy)]
struct Target<'a> {
    entry: &'a Entry,
    part: &'a Part,
}

impl<'a> Target<'a> {
    fn key(self) -> (u64, &'a str) {
        (self.entry.ordinal, self.part.id.as_str())
    }

    fn edit_key(self) -> (&'a str, &'a str) {
        (self.entry.mid.as_str(), self.part.id.as_str())
    }
}

#[derive(Default)]
struct MappedPart<'a> {
    targets: Vec<Target<'a>>,
    attachments: Vec<&'a SourceAttachment>,
}

type SourceMap<'a> = HashMap<&'a str, HashMap<&'a str, MappedPart<'a>>>;

fn unmatched(mid: &str, part: &str) -> String {
    format!(
        "source_incomplete: source message {mid:?} is listed without its part {part:?}, which an edit names"
    )
}

fn source_map(kept: &[MoveRow]) -> Result<SourceMap<'_>, String> {
    let mut map = SourceMap::new();
    for row in kept {
        if row.source.is_none() {
            continue;
        }
        let parts: HashMap<_, _> = row.entry.parts.iter().map(|p| (p.id.as_str(), p)).collect();
        for source in sources(row) {
            let message = map.entry(source.mid.as_str()).or_default();
            for part in &source.parts {
                // A source part can contribute to several rows. An empty map
                // in one row cannot erase counterparts found in another.
                let mapped = message.entry(part.id.as_str()).or_default();
                mapped.attachments.extend(part.attachments.iter().flatten());
                for id in &part.to {
                    let dest = parts.get(id.as_str()).ok_or_else(|| {
                        format!(
                            "source_incomplete: source message {:?}, part {:?} maps to missing part {id:?} in {:?}",
                            source.mid, part.id, row.entry.mid
                        )
                    })?;
                    if neutral::carries_part(dest)
                        && !mapped
                            .targets
                            .iter()
                            .rev()
                            .take_while(|target| target.entry.ordinal == row.entry.ordinal)
                            .any(|target| target.part.id == *id)
                    {
                        mapped.targets.push(Target {
                            entry: &row.entry,
                            part: dest,
                        });
                    }
                }
            }
        }
    }
    Ok(map)
}

/// The new parts of part `part` of source message `mid`, or none when the
/// message isn't listed: every message after the border is, so that one was
/// undone, or is closed by now, and an edit of it has nothing left to edit.
/// A listed message without the part is an error, because the list promises
/// to name every part.
fn mapped_part<'a>(
    map: &'a SourceMap<'_>,
    mid: &str,
    part: &str,
) -> Result<Option<&'a MappedPart<'a>>, String> {
    map.get(mid)
        .map(|message| message.get(part).ok_or_else(|| unmatched(mid, part)))
        .transpose()
}

fn drop_part(entry: &Entry, part: &Part) -> EditOp {
    EditOp::Drop {
        mid: entry.mid.clone(),
        part: Some(part.id.clone()),
    }
}

/// What keeps the source's hidden history hidden where the destination joined
/// it with messages that are still visible.
#[derive(Default)]
struct Hidden<'a> {
    drops: BTreeMap<(u64, &'a str), EditOp>,
    /// Parts the request ends on. They must stay, so they only lose their
    /// content.
    cleared: BTreeMap<(u64, &'a str), Vec<EditOp>>,
}

/// The last source message that the applied view hides.
fn applied_cut(closed: &Closed) -> Result<u64, String> {
    let mid = view_cut(&closed.view)?;
    Ok(mid
        .and_then(|mid| {
            closed
                .kept
                .iter()
                .flat_map(sources)
                .find(|source| source.mid == mid)
        })
        .map_or(closed.border.ordinal, |source| source.ordinal))
}

/// Find the parts after the new cut that come from messages the source's view
/// had cut away. The new cut stops before a message that also holds visible
/// history, and the cut messages have no edits of their own left in the view:
/// shown again, they would come back with everything that was ever dropped
/// from them. A summary covers them, so they go whole and leave no
/// placeholder.
fn hidden_parts<'a>(
    closed: &'a Closed,
    map: &SourceMap<'a>,
    cut: u64,
) -> Result<Hidden<'a>, String> {
    let applied = applied_cut(closed)?;
    let mut hidden = Hidden::default();
    for row in closed.kept.iter().filter(|row| row.entry.ordinal > cut) {
        // A source part without a counterpart can be text that the
        // destination joined with its neighbour's, because a list can name
        // only one owner of a part. Text beside visible history whose own
        // place is not named stays, or that history could be lost with it.
        let unnamed = sources(row).iter().any(|source| {
            source.ordinal > applied && source.parts.iter().any(|part| part.to.is_empty())
        });
        for source in sources(row).iter().filter(|s| s.ordinal <= applied) {
            for part in &source.parts {
                for target in map[source.mid.as_str()][part.id.as_str()]
                    .targets
                    .iter()
                    .filter(|target| target.entry.ordinal == row.entry.ordinal)
                {
                    if unnamed && matches!(target.part.body, PartBody::Text { .. }) {
                        continue;
                    }
                    hidden
                        .drops
                        .insert(target.key(), drop_part(target.entry, target.part));
                }
            }
        }
    }
    keep_final_turn(closed, &mut hidden);
    Ok(hidden)
}

/// The message a request ends on keeps its last call, and without a call at
/// least one part (compaction contract PR6).
fn keep_final_turn<'a>(closed: &'a Closed, hidden: &mut Hidden<'a>) {
    let ends = |system: bool| {
        closed
            .kept
            .iter()
            .map(|row| &row.entry)
            .rev()
            .find(move |entry| {
                (system || entry.role != Role::System) && neutral::has_carried_parts(entry)
            })
    };
    for entry in [ends(true), ends(false)].into_iter().flatten() {
        let call = neutral::carried_parts(entry)
            .rev()
            .find(|part| matches!(part.body, PartBody::Tool(_)));
        let part = match call {
            Some(call) => call,
            None => {
                let gone = |part: &Part| {
                    hidden
                        .drops
                        .contains_key(&(entry.ordinal, part.id.as_str()))
                };
                if !neutral::carried_parts(entry).all(gone) {
                    continue;
                }
                let Some(last) = neutral::carried_parts(entry).next_back() else {
                    continue;
                };
                last
            }
        };
        let key = (entry.ordinal, part.id.as_str());
        let Some((key, _)) = hidden.drops.remove_entry(&key) else {
            continue;
        };
        // A sealed or unnumbered part can't be replaced: it stays as it is.
        let Some(tag) = part.tag.filter(|_| part.seal.is_none()) else {
            continue;
        };
        let replace = |field: &str, value: Value| EditOp::Replace {
            mid: entry.mid.clone(),
            part: part.id.clone(),
            field: field.into(),
            value,
            expect: part.digest.clone(),
        };
        let placeholder = Value::String(lanes::placeholder(tag));
        let edits = match &part.body {
            PartBody::Tool(tool) if neutral::is_finished(&tool.status) => {
                let mut edits = vec![replace("output", placeholder)];
                if !tool.attachments().is_empty() {
                    edits.push(replace("attachments", Value::Array(Vec::new())));
                }
                edits
            }
            PartBody::Text { .. } | PartBody::File(_) => vec![replace("text", placeholder)],
            _ => continue,
        };
        hidden.cleared.insert(key, edits);
    }
}

/// Resolve drops first, so a dropped part never receives a replacement, even
/// when the destination cannot replay its seal. The drops the model asked
/// for come last, on top of the view's edits, as a rebuild lands them.
pub(crate) fn carry(
    closed: &Closed,
    cut: u64,
    queued: &QueuedDrops,
) -> Result<CarriedEdits, String> {
    let map = source_map(&closed.kept)?;
    let Hidden { mut drops, cleared } = hidden_parts(closed, &map, cut)?;
    let mut whole = BTreeSet::new();
    let mut replacements = Vec::new();
    let mut carried = CarriedEdits::default();

    for edit in &closed.view.edits {
        match &edit.op {
            EditOp::Drop { mid, part: None } => {
                let Some(message) = map.get(mid.as_str()) else {
                    continue;
                };
                whole.insert(mid.as_str());
                for target in message
                    .values()
                    .flat_map(|part| &part.targets)
                    .filter(|t| t.entry.ordinal > cut)
                {
                    drops.insert(target.key(), drop_part(target.entry, target.part));
                }
            }
            EditOp::Drop {
                mid,
                part: Some(part),
            } => {
                for target in mapped_part(&map, mid, part)?
                    .into_iter()
                    .flat_map(|mapped| &mapped.targets)
                    .filter(|t| t.entry.ordinal > cut)
                {
                    drops.insert(target.key(), drop_part(target.entry, target.part));
                }
            }
            EditOp::Replace {
                mid,
                part,
                field,
                value,
                ..
            } => {
                if let Some(mapped) = mapped_part(&map, mid, part)? {
                    replacements.push((mid, part, mapped, field, value));
                }
            }
            // The new view has its own head and cut.
            EditOp::Insert { .. } | EditOp::Cut { .. } => {}
            _ => return Err("unsupported_edit: the source view has an unknown edit".into()),
        }
    }

    for row in closed.kept.iter().filter(|r| r.entry.ordinal > cut) {
        for part in neutral::carried_parts(&row.entry) {
            if matches!(part.body, PartBody::Reasoning { .. }) && part.seal == Seal::Signed {
                // The new head changes the bytes this signature covers.
                drops.insert(
                    (row.entry.ordinal, part.id.as_str()),
                    drop_part(&row.entry, part),
                );
            }
        }
    }

    // A part the source had dropped goes with that drop, not with a placeholder.
    let cleared: BTreeMap<_, _> = cleared
        .into_iter()
        .filter(|(key, _)| !drops.contains_key(key))
        .collect();
    let whole_dest: BTreeMap<_, _> = closed
        .kept
        .iter()
        .filter(|row| {
            row.entry.ordinal > cut
                && row.source.is_some()
                && sources(row)
                    .iter()
                    .all(|source| whole.contains(source.mid.as_str()))
        })
        .map(|row| {
            (
                row.entry.ordinal,
                EditOp::Drop {
                    mid: row.entry.mid.clone(),
                    part: None,
                },
            )
        })
        .collect();
    let mut ops = BTreeMap::new();
    let mut restored = BTreeSet::new();
    for (mid, part, mapped, field, value) in replacements {
        let dropped = |t: &Target<'_>| {
            whole_dest.contains_key(&t.entry.ordinal)
                || drops.contains_key(&t.key())
                || cleared.contains_key(&t.key())
        };
        if !mapped
            .targets
            .iter()
            .any(|t| t.entry.ordinal > cut && !dropped(t))
        {
            continue;
        }
        let Some((target, value)) = rebase_replacement(mapped, field, value) else {
            restored.insert((mid.as_str(), part.as_str()));
            continue;
        };
        let key = (
            target.entry.ordinal,
            Some(target.part.id.as_str()),
            field.as_str(),
        );
        let op = EditOp::Replace {
            mid: target.entry.mid.clone(),
            part: target.part.id.clone(),
            field: field.clone(),
            value,
            expect: target.part.digest.clone(),
        };
        if ops.insert(key, op.clone()).is_some_and(|prior| prior != op) {
            return Err(format!("conflict: incompatible source replacements of {field:?} on message {:?}, part {:?}", target.entry.mid, target.part.id));
        }
    }
    for ((ordinal, part), edits) in &cleared {
        if whole_dest.contains_key(ordinal) {
            continue;
        }
        for edit in edits {
            let EditOp::Replace { field, .. } = edit else {
                continue;
            };
            ops.insert((*ordinal, Some(*part), field.as_str()), edit.clone());
        }
    }
    ops.extend(
        drops
            .into_iter()
            .filter(|((ordinal, _), _)| !whole_dest.contains_key(ordinal))
            .map(|((ordinal, part), op)| ((ordinal, Some(part), ""), op)),
    );
    ops.extend(
        whole_dest
            .into_iter()
            .map(|(ordinal, op)| ((ordinal, None, ""), op)),
    );
    carried.ops = ops.into_values().collect();
    land_queued(closed, cut, queued, &map, &mut carried)?;
    let edited: BTreeSet<_> = carried.ops.iter().filter_map(part_edit).collect();
    let restored = restored
        .into_iter()
        .filter(|&(mid, part)| {
            map[mid][part]
                .targets
                .iter()
                .any(|t| t.entry.ordinal > cut && !edited.contains(&t.edit_key()))
        })
        .count();
    carried.restored = restored as u64;
    Ok(carried)
}

/// The message and part an edit of one part names.
fn part_edit(op: &EditOp) -> Option<(&str, &str)> {
    match op {
        EditOp::Drop {
            mid,
            part: Some(part),
        }
        | EditOp::Replace { mid, part, .. } => Some((mid, part)),
        _ => None,
    }
}

/// Land the drops the model asked for that no view carries yet, in the shape
/// a rebuild gives them: a text leaves its `[dropped §N§]`, and a call keeps
/// its arguments or goes with its result. One that can't land yet, such as
/// on a running call, goes on waiting in the new chat.
fn land_queued(
    closed: &Closed,
    cut: u64,
    queued: &QueuedDrops,
    map: &SourceMap<'_>,
    carried: &mut CarriedEdits,
) -> Result<(), String> {
    let mut asked = Vec::new();
    for (mid, part) in queued {
        if let Some(mapped) = mapped_part(map, mid, part)? {
            let targets: Vec<PartKey> = mapped
                .targets
                .iter()
                .filter(|target| target.entry.ordinal > cut)
                .map(|target| (target.entry.mid.clone(), target.part.id.clone()))
                .collect();
            asked.push(targets);
        }
    }
    if asked.iter().all(Vec::is_empty) {
        return Ok(());
    }
    let mut index = Index::starting_at(cut + 1);
    index.extend(
        closed
            .kept
            .iter()
            .map(|row| row.entry.clone())
            .filter(|entry| entry.ordinal > cut),
    );
    let ops = std::mem::take(&mut carried.ops);
    let view = View::seal(1, ops.into_iter().map(|op| Edit::new(1, op)).collect());
    let edited = Edited::of(Some(&view), &index, None);
    let wanted: Vec<_> = asked
        .iter()
        .flatten()
        .map(|key| (key.clone(), Shape::Requested))
        .collect();
    let (dropped, covered) = lanes::drop_ops(
        &lanes::Context {
            index: &index,
            edited: &edited,
            protected_tools: &BTreeMap::new(),
            keep_first_message: false,
            signed_floor: None,
        },
        &wanted,
    );
    let covered: BTreeSet<_> = covered.into_iter().collect();
    carried.queued_applied = asked
        .iter()
        .filter(|targets| targets.iter().any(|key| covered.contains(key)))
        .count() as u64;
    carried.waiting = asked
        .into_iter()
        .flatten()
        .filter(|key| !covered.contains(key))
        .collect();
    // A drop replaces what only trimmed its part, as in a rebuilt view.
    let newly: BTreeSet<_> = dropped.iter().filter_map(part_edit).collect();
    let mut ops: Vec<EditOp> = view
        .edits
        .into_iter()
        .map(|edit| edit.op)
        .filter(|op| part_edit(op).is_none_or(|key| !newly.contains(&key)))
        .chain(dropped.iter().cloned())
        .collect();
    let ordinals: HashMap<&str, u64> = index
        .entries()
        .iter()
        .map(|entry| (entry.mid.as_str(), entry.ordinal))
        .collect();
    ops.sort_by_key(|op| {
        let (mid, part, field) = match op {
            EditOp::Replace {
                mid, part, field, ..
            } => (mid, Some(part.clone()), field.clone()),
            EditOp::Drop { mid, part } => (mid, part.clone(), String::new()),
            _ => unreachable!("the mover carries drops and replacements"),
        };
        (ordinals.get(mid.as_str()).copied(), part, field)
    });
    carried.ops = ops;
    Ok(())
}

fn rebase_replacement<'a>(
    mapped: &MappedPart<'a>,
    field: &str,
    value: &Value,
) -> Option<(Target<'a>, Value)> {
    // A replacement can substitute one field, not distribute the value
    // across multiple visible parts. A native tool part owns its call and
    // result even if the host stored the result in another row. Never pair
    // by call id: the host may reuse it on a later call.
    let [target] = mapped.targets.as_slice() else {
        return None;
    };
    let value = match (&target.part.body, field) {
        (PartBody::Text { .. } | PartBody::File(_), "text") => value.clone(),
        (PartBody::Tool(tool), "attachments") => map_attachments(tool, &mapped.attachments, value)?,
        (PartBody::Tool(_), "output" | "delivered") => value.clone(),
        (PartBody::Tool(_), field) if field.starts_with("input.") => value.clone(),
        _ => return None,
    };
    Some((*target, value))
}

fn map_attachments(tool: &ToolPart, mapping: &[&SourceAttachment], value: &Value) -> Option<Value> {
    let mut kept = Vec::new();
    let mut keep = |mapped: &str| {
        if !tool
            .attachments()
            .iter()
            .any(|attachment| attachment.id == mapped)
        {
            return None;
        }
        if !kept
            .iter()
            .any(|value: &Value| value.as_str() == Some(mapped))
        {
            kept.push(Value::String(mapped.to_owned()));
        }
        Some(())
    };
    for id in value.as_array()? {
        let id = id.as_str()?;
        let changed = mapping.iter().filter(|attachment| attachment.id == id);
        if changed.clone().next().is_none() {
            keep(id)?;
        } else {
            let mut ids = changed.flat_map(|attachment| &attachment.to).peekable();
            ids.peek()?;
            for mapped in ids {
                keep(mapped)?;
            }
        }
    }
    Some(Value::Array(kept))
}

fn view_cut(view: &View) -> Result<Option<&str>, String> {
    let mut cuts = view.edits.iter().filter_map(|edit| match &edit.op {
        EditOp::Cut { through } => Some(through.as_str()),
        _ => None,
    });
    let cut = cuts.next();
    if cuts.next().is_some() {
        return Err("duplicate_cut: the destination view has multiple cuts".into());
    }
    Ok(cut)
}

fn with_cut_anchor(kept: &[MoveRow], cut: Option<(u64, &str)>) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::with_capacity(kept.len() + 1);
    if let Some((ordinal, mid)) = cut {
        if ordinal == 0 || mid.is_empty() {
            return Err(
                "invalid_cut: the destination cut needs a positive ordinal and message id".into(),
            );
        }
        if kept
            .first()
            .is_none_or(|first| ordinal < first.entry.ordinal)
        {
            // The closed border itself is not in the list. Its identity
            // locates the cut but none of its content can enter the plan.
            entries.push(Entry::new(ordinal, mid, Role::User, 0, Vec::new()));
        } else if !kept
            .iter()
            .any(|row| row.entry.ordinal == ordinal && row.entry.mid == mid)
        {
            return Err(format!(
                "invalid_cut: no destination entry {mid:?} at {ordinal}"
            ));
        }
    }
    entries.extend(kept.iter().map(|row| row.entry.clone()));
    Ok(entries)
}

/// Verify the first view against the same compact transcript and provider
/// rules the destination will use. The source runner's permission to omit
/// signed parts through an earlier message does not apply to the new request.
pub(crate) fn check_view(
    view: &View,
    kept: &[MoveRow],
    cut: Option<(u64, &str)>,
    rules: &ProviderRules,
) -> Result<(), String> {
    if view.version == 0 {
        return Err("invalid_version: the destination view's version is zero".into());
    }
    if view_cut(view)? != cut.map(|(_, mid)| mid) {
        return Err("cut_mismatch: the destination view names a different cut".into());
    }
    let entries = with_cut_anchor(kept, cut)?;
    let positions: HashMap<_, _> = entries
        .iter()
        .map(|e| (e.mid.as_str(), e.ordinal))
        .collect();
    if let Some(anchor) = view.built_through.as_deref() {
        if !positions.contains_key(anchor) {
            return Err(format!(
                "missing_anchor: the destination view was built through unknown message {anchor:?}"
            ));
        }
    }
    if view
        .new_signed
        .as_deref()
        .is_some_and(|policy| policy != "strip" || view.built_through.is_none())
    {
        return Err(
            "unsupported_signed_policy: the destination view has no supported signing policy"
                .into(),
        );
    }
    for edit in &view.edits {
        if edit.since == 0 || edit.since > view.version {
            return Err(
                "bad_since: an edit's version is outside the destination view's history".into(),
            );
        }
        let target = match &edit.op {
            EditOp::Drop { mid, .. } | EditOp::Replace { mid, .. } => Some(mid),
            EditOp::Insert { at, message } => {
                if message.id.is_empty() {
                    return Err("invalid_insert_id: an inserted message has no id".into());
                }
                match at {
                    InsertAt::Before(mid) => Some(mid),
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(mid) = target {
            if cut.is_some_and(|(cut, _)| positions.get(mid.as_str()).is_some_and(|n| *n <= cut)) {
                return Err(format!(
                    "edit_before_cut: the destination view edits hidden message {mid:?}"
                ));
            }
        }
    }
    render::plan_view(&entries, view, rules, Floor::none())
        .map(|_| ())
        .map_err(plan_refusal)
}

fn plan_refusal(refusal: ViewRefusal) -> String {
    let code = match refusal {
        ViewRefusal::BadChecksum => "invalid_checksum",
        ViewRefusal::UnknownAnchor { .. } => "missing_anchor",
        ViewRefusal::UnknownMessage { .. } | ViewRefusal::UnknownPart { .. } => "missing_target",
        ViewRefusal::StalePart { .. } => "stale_replacement",
        ViewRefusal::Rule(_) => "provider_rule",
        ViewRefusal::BadField { .. } => "bad_field",
        ViewRefusal::Conflict { .. } => "conflict",
        ViewRefusal::RunningTool { .. } => "running_tool",
        ViewRefusal::OmittedPart { .. } => "omitted_part",
        ViewRefusal::ForeignTag { .. } => "foreign_tag",
        ViewRefusal::TaggedInsert { .. } => "tagged_insert",
        ViewRefusal::DuplicateInsert { .. } => "duplicate_insert",
        _ => "invalid_edit",
    };
    format!("{code}: destination view refused: {refusal:?}")
}

/// Count the messages of an already checked first view. Use runner counts
/// for stored parts and the destination counter for module-authored text,
/// just as the live request sizer does. Tool and system surfaces are not part
/// of the move list and are not included.
pub(crate) fn prompt_tokens(view: &View, kept: &[MoveRow], cut: u64, counter: Counter) -> u64 {
    let Ok(boundary) = view_cut(view) else {
        return u64::MAX;
    };
    let Ok(entries) = with_cut_anchor(kept, boundary.map(|mid| (cut, mid))) else {
        return u64::MAX;
    };
    // The first view explicitly drops reasoning whose signature cannot be
    // replayed, so no additional signed parts are omitted at render time.
    let Ok(plan) = render::plan(&entries, &view.edits) else {
        return u64::MAX;
    };
    let count_text = |text: &str| {
        counter.calibration().provider_mass(
            LocalMass {
                prose: counter.count(text) as f64,
                ..LocalMass::default()
            },
            false,
        ) as u64
    };
    let by_ordinal: HashMap<_, _> = entries.iter().map(|entry| (entry.ordinal, entry)).collect();
    plan.items
        .into_iter()
        .map(|item| match item {
            render::PlanItem::Insert { texts, images, .. } => {
                texts.iter().map(|text| count_text(text.as_str())).fold(
                    (images.len() as u64).saturating_mul(tokens::IMAGE_TOKENS),
                    u64::saturating_add,
                )
            }
            render::PlanItem::Entry { ordinal, parts, .. } => {
                let entry = by_ordinal[&ordinal];
                let stored: HashMap<_, _> = entry
                    .parts
                    .iter()
                    .map(|part| (part.id.as_str(), part))
                    .collect();
                parts
                    .iter()
                    .map(|part| part_cost(stored[part.id.as_str()], part, &count_text))
                    .fold(0, u64::saturating_add)
            }
        })
        .fold(0, u64::saturating_add)
}

fn part_cost(part: &Part, planned: &render::PlanPart, count_text: &impl Fn(&str) -> u64) -> u64 {
    let replacement = |field: &str| {
        planned
            .replace
            .iter()
            .find(|r| r.field == field)
            .map(|r| &r.value)
    };
    let base = tokens::part(part);
    if let Some(text) = replacement("text").and_then(Value::as_str) {
        return count_text(text);
    }
    let PartBody::Tool(tool) = &part.body else {
        return base;
    };
    if planned.replace.is_empty() {
        return base;
    }
    let result = tokens::tool_result(part, tool);
    let call = base.saturating_sub(result);
    let (removed_input, new_input) = planned
        .replace
        .iter()
        .filter_map(|replace| {
            let key = replace.field.strip_prefix("input.")?;
            let original = tool.input.get(key)?;
            Some((
                count_text(original.as_str()?),
                count_text(replace.value.as_str()?),
            ))
        })
        .fold((0u64, 0u64), |(removed, new), (old, value)| {
            (removed.saturating_add(old), new.saturating_add(value))
        });
    let call = call.saturating_sub(removed_input).saturating_add(new_input);
    let kept = replacement("attachments").and_then(Value::as_array);
    let (removed_media, kept_media) =
        tool.attachments()
            .iter()
            .fold((0u64, 0u64), |(removed, retained), attachment| {
                let cost = tokens::attachment(&attachment.item);
                if kept.is_none_or(|ids| ids.iter().any(|id| id.as_str() == Some(&attachment.id))) {
                    (removed, retained.saturating_add(cost))
                } else {
                    (removed.saturating_add(cost), retained)
                }
            });
    let ride_cost = |ride: &cortexkit_role_compaction::part::Delivered| {
        ride.tokens
            .map_or_else(|| tokens::bytes(ride.text_bytes), |tokens| tokens.count)
    };
    let cost = if let Some(output) = replacement("output").and_then(Value::as_str) {
        // A replaced output keeps unfiltered attachments and an explicit
        // `delivered` selection, as recorded by the plan.
        planned
            .rides
            .iter()
            .map(|ride| ride_cost(&ride.delivered))
            .fold(
                count_text(output).saturating_add(kept_media),
                u64::saturating_add,
            )
    } else {
        let removed_rides = tool
            .delivered()
            .unwrap_or_default()
            .iter()
            .enumerate()
            .filter(|(index, _)| !planned.rides.iter().any(|ride| ride.index == *index as u64))
            .map(|(_, ride)| ride_cost(ride))
            .fold(0, u64::saturating_add);
        result.saturating_sub(removed_media.saturating_add(removed_rides))
    };
    call.saturating_add(cost)
}

#[cfg(test)]
mod tests;
