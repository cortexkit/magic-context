//! Count request-wide media from the indexed parts, and choose a batch of old
//! answered items on an already-authorized rebuild.

use super::{is_inline_image, Context, Images, PartKey, IMAGE_STRIPPED};
use crate::neutral::{
    carried_parts, first_request_entry, is_finished, protects_from_automatic_reclaim,
};
use cortexkit_role_compaction::media::{MediaKind, MediaLimit, MediaLimits, MediaOver};
use cortexkit_role_compaction::part::{
    AttachmentItem, FileMedia, OutputFormat, Part, PartBody, Seal, ToolPart, Transport,
};
use cortexkit_role_compaction::read::{Entry, Role};
use cortexkit_role_compaction::view::EditOp;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const TRIGGER_PERCENT: u64 = 75;
const TARGET_PERCENT: u64 = 50;
const FILE_STRIPPED: &str = "[file stripped]";

pub(super) fn is_inline_document(file: &FileMedia) -> bool {
    file.transport == Transport::Inline
        && !file.is_image()
        && !file.mime.starts_with("audio/")
        && !file.mime.starts_with("video/")
}

pub(super) fn can_replace_output(tool: &ToolPart) -> bool {
    tool.output_bytes.is_some() && !matches!(tool.output_format, OutputFormat::Unknown(_))
}

fn media_kind(file: &FileMedia) -> Option<MediaKind> {
    if is_inline_image(file) {
        Some(MediaKind::Image)
    } else if is_inline_document(file) {
        Some(MediaKind::Document)
    } else {
        None
    }
}

fn replace(entry: &Entry, part: &Part, field: &str, value: Value) -> EditOp {
    EditOp::Replace {
        mid: entry.mid.clone(),
        part: part.id.clone(),
        field: field.into(),
        value,
        expect: part.digest.clone(),
    }
}

pub(super) fn strip_file(entry: &Entry, part: &Part, placeholder: &str) -> EditOp {
    replace(entry, part, "text", json!(placeholder))
}

pub(super) enum Output<'a> {
    Original {
        tag: u64,
        text: &'a str,
    },
    /// A carried replacement already owns the prefix and any earlier lines.
    Carried(&'a str),
}

pub(super) fn strip_attachments(
    entry: &Entry,
    part: &Part,
    output: Output<'_>,
    kept: Vec<&str>,
    placeholders: impl IntoIterator<Item = &'static str>,
) -> [EditOp; 2] {
    let (tag, text) = match output {
        Output::Original { tag, text } => (Some(tag), text),
        Output::Carried(text) => (None, text),
    };
    let mut output = tag.map_or_else(String::new, |tag| format!("§{tag}§ "));
    output.push_str(text);
    let mut newline = !text.is_empty();
    for line in placeholders {
        if newline {
            output.push('\n');
        }
        output.push_str(line);
        newline = true;
    }
    [
        replace(entry, part, "output", json!(output)),
        replace(entry, part, "attachments", json!(kept)),
    ]
}

#[derive(Default)]
struct PartEdit<'a> {
    dropped: bool,
    replaced_text: bool,
    attachments: Option<HashSet<&'a str>>,
    output: Option<&'a str>,
    other_replacements: Vec<&'a EditOp>,
}

impl PartEdit<'_> {
    fn serves_attachment(&self, id: &str) -> bool {
        self.attachments
            .as_ref()
            .is_none_or(|kept| kept.contains(id))
    }
}

/// Edits affecting visible media, plus replacements to carry if we edit the
/// same tool result again.
#[derive(Default)]
struct Projection<'a> {
    cut: Option<u64>,
    messages: HashSet<&'a str>,
    parts: HashMap<&'a str, HashMap<&'a str, PartEdit<'a>>>,
}

impl<'a> Projection<'a> {
    fn of(context: &Context<'_>, ops: impl IntoIterator<Item = &'a EditOp>) -> Self {
        let mut projection = Self::default();
        for op in ops {
            match op {
                EditOp::Cut { through } => {
                    projection.cut = context.index.ordinal_of(through);
                }
                EditOp::Drop { mid, part: None } => {
                    projection.messages.insert(mid);
                }
                EditOp::Drop {
                    mid,
                    part: Some(part),
                } => {
                    projection
                        .parts
                        .entry(mid)
                        .or_default()
                        .entry(part)
                        .or_default()
                        .dropped = true;
                }
                EditOp::Replace {
                    mid,
                    part,
                    field,
                    value,
                    ..
                } => {
                    let edit = projection
                        .parts
                        .entry(mid)
                        .or_default()
                        .entry(part)
                        .or_default();
                    match field.as_str() {
                        "text" => edit.replaced_text = true,
                        "output" => edit.output = value.as_str(),
                        "attachments" => {
                            edit.attachments = value
                                .as_array()
                                .map(|kept| kept.iter().filter_map(Value::as_str).collect());
                        }
                        _ => edit.other_replacements.push(op),
                    }
                }
                _ => {}
            }
        }
        projection
    }

    fn serves_entry(&self, entry: &Entry) -> bool {
        self.cut.is_none_or(|cut| entry.ordinal > cut)
            && !self.messages.contains(entry.mid.as_str())
    }

    fn edit(&self, entry: &Entry, part: &Part) -> &PartEdit<'a> {
        static UNEDITED: PartEdit<'static> = PartEdit {
            dropped: false,
            replaced_text: false,
            attachments: None,
            output: None,
            other_replacements: Vec::new(),
        };
        self.parts
            .get(entry.mid.as_str())
            .and_then(|parts| parts.get(part.id.as_str()))
            .unwrap_or(&UNEDITED)
    }
}

#[derive(Clone, Copy, Default)]
struct Totals {
    count: u64,
    all: u64,
    bytes: u64,
    longest_edge: u64,
}

impl Totals {
    fn add(&mut self, units: Units, is_counted: bool, file: &FileMedia) {
        self.count += u64::from(is_counted);
        self.all += 1;
        self.bytes = self.bytes.saturating_add(units.bytes.unwrap_or(0));
        if units.kind == MediaKind::Image {
            self.longest_edge = self
                .longest_edge
                .max(file.width.max(file.height).unwrap_or(0));
        }
    }
}

#[derive(Clone, Copy)]
struct Units {
    kind: MediaKind,
    bytes: Option<u64>,
}

impl Units {
    fn placeholder(self) -> &'static str {
        if self.kind == MediaKind::Image {
            IMAGE_STRIPPED
        } else {
            FILE_STRIPPED
        }
    }
}

struct Candidate<'a> {
    entry: &'a Entry,
    part: &'a Part,
    attachment: Option<&'a str>,
    units: Units,
}

#[derive(Clone, Copy)]
struct Bound {
    limit: &'static str,
    counted: u64,
    target: u64,
    remaining: u64,
}

impl Bound {
    fn new(
        limit: &'static str,
        cap: Option<u64>,
        report: Option<&MediaOver>,
        now: u64,
        projected: u64,
    ) -> Option<Self> {
        let cap = report.and_then(|report| report.value).or(cap)?;
        let counted = report
            .and_then(|report| report.actual)
            .map_or(projected, |actual| {
                actual.saturating_sub(now.saturating_sub(projected))
            });
        let trigger = cap.saturating_mul(TRIGGER_PERCENT) / 100;
        let target = (cap.saturating_mul(TARGET_PERCENT) / 100).max(1);
        (counted > target && (report.is_some() || counted >= trigger)).then_some(Self {
            limit,
            counted,
            target,
            remaining: counted.saturating_sub(target),
        })
    }
}

#[derive(Default)]
pub(crate) struct Plan {
    pub(crate) ops: Vec<EditOp>,
    pub(crate) parts: Vec<PartKey>,
    bounds: Vec<Bound>,
    removed: Vec<(usize, u64, usize)>,
    on_ride: bool,
}

impl Plan {
    pub(crate) fn log(&self, session: &str, ride: bool, kept: impl Fn(&PartKey) -> bool) {
        let (items, bytes, without_size) = self
            .parts
            .iter()
            .zip(&self.removed)
            .filter(|(key, _)| kept(key))
            .fold(
                (0, 0u64, 0),
                |(items, bytes, without_size), (_, (count, size, missing))| {
                    (
                        items + count,
                        bytes.saturating_add(*size),
                        without_size + missing,
                    )
                },
            );
        if items == 0 {
            return;
        }
        let limits: Vec<_> = self
            .bounds
            .iter()
            .map(|limit| (limit.limit, limit.counted, limit.target))
            .collect();
        tracing::info!(
            session, limits_counted_target = ?limits, items_removed = items,
            bytes_removed = bytes, unsized_removed = without_size,
            ride, media_over_limit = self.on_ride,
            "ck-mc: session: removed old media in a planned batch"
        );
    }
}

pub(crate) fn has_limits(media: Option<&MediaLimits>) -> bool {
    media.is_some_and(|media| {
        media.count.is_some()
            || media.request_bytes.is_some()
            || media
                .long_edge_above
                .as_ref()
                .is_some_and(|limits| !limits.is_empty())
    })
}

/// Whether an entry carries a tool result with images or other files.
pub(crate) fn in_tool_result(entry: &Entry) -> bool {
    carried_parts(entry)
        .any(|part| matches!(&part.body, PartBody::Tool(tool) if !tool.attachments().is_empty()))
}

/// Whether the media that `served` leaves in the request have reached the
/// point from which a rebuild removes a batch of them.
pub(crate) fn nears_limit<'edit>(
    index: &super::Index,
    limits: &MediaLimits,
    served: impl IntoIterator<Item = &'edit EditOp>,
) -> bool {
    if !has_limits(Some(limits)) {
        return false;
    }
    let context = Context {
        index,
        edited: &super::Edited::default(),
        protected_tools: &Default::default(),
        keep_first_message: false,
        signed_floor: None,
    };
    let images = Images {
        outputs: &Default::default(),
        watermark: 0,
        cutoff: None,
        over_limit: false,
        skip: &[],
    };
    let nothing = std::iter::empty();
    !plan(
        &context,
        &images,
        Some(limits),
        None,
        served,
        nothing,
        |_, _| true,
    )
    .bounds
    .is_empty()
}

pub(crate) fn can_plan(limits: Option<&MediaLimits>, ride: Option<&[MediaOver]>) -> bool {
    has_limits(limits) || ride.is_some_and(|reports| reports.iter().any(|r| r.value.is_some()))
}

pub(crate) fn plan<'entry, 'edit>(
    context: &Context<'entry>,
    images: &Images<'_>,
    limits: Option<&MediaLimits>,
    ride: Option<&[MediaOver]>,
    served: impl IntoIterator<Item = &'edit EditOp>,
    next: impl IntoIterator<Item = &'edit EditOp>,
    excluded: impl Fn(&Entry, &Part) -> bool,
) -> Plan {
    let _timing = crate::notice_cost_timing::span("lanes.media_limits");
    let on_ride = ride.is_some();
    let current = Projection::of(context, served);
    let next = Projection::of(context, next);
    let report = |limit| ride.unwrap_or_default().iter().find(|r| r.limit == limit);
    let count = limits.and_then(|limits| limits.count.as_ref());
    let counted_kind = |kind: MediaKind| {
        count
            .and_then(|count| count.kinds.as_ref())
            .is_none_or(|kinds| kinds.contains(&kind))
    };
    let entries = context.index.entries();
    let first = context
        .keep_first_message
        .then(|| first_request_entry(entries))
        .flatten();
    let mut protected_tools = context.protected_tools.clone();
    let mut before = Totals::default();
    let mut after = Totals::default();
    let mut candidates = Vec::new();
    let mut answered = false;
    let mut next_tag = None;
    // Walk the held parts once, newest first to track answers, tag age and
    // protected tools. Only the small list of eligible media is visited again.
    for entry in entries.iter().rev() {
        let start = candidates.len();
        let was_answered = answered;
        let was_served = current.serves_entry(entry);
        let will_serve = was_served && next.serves_entry(entry);
        let eligible_entry = was_answered
            && will_serve
            && first.is_none_or(|first| first.mid != entry.mid)
            && !protects_from_automatic_reclaim(entry);
        let mut own_tag = None;
        for part in carried_parts(entry).rev() {
            own_tag = own_tag.max(part.tag);
            let current_edit = current.edit(entry, part);
            let next_edit = next.edit(entry, part);
            let now = was_served && !current_edit.dropped;
            let projected = now && will_serve && !next_edit.dropped;
            answered |= projected && entry.role == Role::Assistant;
            let protected_tool = match &part.body {
                PartBody::Tool(tool) => super::protects_tool(&tool.name, &mut protected_tools),
                _ => false,
            };
            if !now {
                continue;
            }
            let can_strip = || {
                eligible_entry
                    && part.seal == Seal::None
                    && !protected_tool
                    && !images
                        .skip
                        .iter()
                        .any(|(mid, id)| mid == &entry.mid && id == &part.id)
                    && !excluded(entry, part)
            };
            let mut item = |file: &FileMedia,
                            attachment: Option<&'entry str>,
                            remains: bool,
                            eligible: bool| {
                let Some(kind) = media_kind(file) else { return };
                let units = Units {
                    kind,
                    bytes: file.size.map(|bytes| bytes.div_ceil(3) * 4),
                };
                before.add(units, counted_kind(kind), file);
                if remains {
                    after.add(units, counted_kind(kind), file);
                    if eligible {
                        candidates.push(Candidate {
                            entry,
                            part,
                            attachment,
                            units,
                        });
                    }
                }
            };
            match &part.body {
                PartBody::File(file) if entry.role == Role::User && !current_edit.replaced_text => {
                    item(
                        file,
                        None,
                        projected && !next_edit.replaced_text,
                        can_strip(),
                    );
                }
                PartBody::Tool(tool)
                    if entry.role == Role::Assistant && is_finished(&tool.status) =>
                {
                    let eligible = !tool.provider_executed
                        && can_replace_output(tool)
                        && can_strip()
                        && (current_edit.output.is_some()
                            || (part.tag.is_some()
                                && images
                                    .outputs
                                    .contains_key(&(entry.mid.clone(), part.id.clone()))));
                    for attachment in tool.attachments().iter().rev() {
                        if let AttachmentItem::File(file) = &attachment.item {
                            if current_edit.serves_attachment(&attachment.id) {
                                item(
                                    file,
                                    Some(&attachment.id),
                                    projected && next_edit.serves_attachment(&attachment.id),
                                    eligible,
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        next_tag = own_tag.or(next_tag);
        if !on_ride
            && images
                .cutoff
                .is_some_and(|cutoff| next_tag.is_none_or(|tag| tag >= cutoff))
        {
            candidates.truncate(start);
        }
    }

    // A stricter long-edge rule matters as soon as a served image exceeds its
    // pixel limit. Use the smallest applicable count cap, even before the
    // request reaches it.
    let edge_cap = limits
        .and_then(|limits| limits.long_edge_above.as_ref())
        .and_then(|edges| edges.iter().find(|edge| after.longest_edge > edge.px))
        .map(|edge| edge.above);
    let mut count_bound = Bound::new(
        "count",
        count.map(|count| count.max),
        report(MediaLimit::Count),
        before.count,
        after.count,
    );
    let mut edge_bound = Bound::new(
        "long_edge_above",
        edge_cap,
        report(MediaLimit::LongEdgeAbove),
        before.all,
        after.all,
    );
    let mut bytes_bound = Bound::new(
        "request_bytes",
        limits.and_then(|limits| limits.request_bytes),
        report(MediaLimit::RequestBytes),
        before.bytes,
        after.bytes,
    );
    if count_bound.is_none() && edge_bound.is_none() && bytes_bound.is_none() {
        return Plan::default();
    }
    let mut plan = Plan {
        bounds: [count_bound, edge_bound, bytes_bound]
            .into_iter()
            .flatten()
            .collect(),
        on_ride,
        ..Plan::default()
    };
    let active = |bound: Option<Bound>| bound.is_some_and(|bound| bound.remaining > 0);
    let credit = |bound: &mut Option<Bound>, units| {
        if let Some(bound) = bound {
            bound.remaining = bound.remaining.saturating_sub(units);
        }
    };
    candidates.reverse();
    let mut selected: Vec<_> = candidates
        .iter()
        .map(|item| {
            let counted = counted_kind(item.units.kind);
            if !(active(edge_bound)
                || (active(count_bound) && counted)
                || (active(bytes_bound) && item.units.bytes.is_some_and(|bytes| bytes > 0)))
            {
                return false;
            }
            credit(&mut count_bound, u64::from(counted));
            credit(&mut edge_bound, 1);
            credit(&mut bytes_bound, item.units.bytes.unwrap_or(0));
            true
        })
        .collect();
    // Unknown sizes contribute zero to the estimate. On a byte-limit ride,
    // remove eligible unsized items only if sized removals fell short.
    if report(MediaLimit::RequestBytes).is_some() && active(bytes_bound) {
        for (remove, item) in selected.iter_mut().zip(&candidates) {
            *remove |= item.units.bytes.is_none();
        }
    }
    let selected: Vec<_> = candidates
        .into_iter()
        .zip(selected)
        .filter_map(|(item, remove)| remove.then_some(item))
        .collect();

    for items in selected.chunk_by(|a, b| a.entry.mid == b.entry.mid && a.part.id == b.part.id) {
        let Candidate {
            entry,
            part,
            attachment,
            units,
        } = items[0];
        if attachment.is_none() {
            plan.ops.push(strip_file(entry, part, units.placeholder()));
        } else if let PartBody::Tool(tool) = &part.body {
            let current_edit = current.edit(entry, part);
            let key = (entry.mid.clone(), part.id.clone());
            let output = current_edit.output.map_or_else(
                || Output::Original {
                    tag: part.tag.expect("selected tool result has a tag"),
                    text: images.outputs[&key].as_str(),
                },
                Output::Carried,
            );
            let removed: HashSet<_> = items.iter().filter_map(|item| item.attachment).collect();
            let kept = tool
                .attachments()
                .iter()
                .map(|attachment| attachment.id.as_str())
                .filter(|id| current_edit.serves_attachment(id) && !removed.contains(id))
                .collect();
            plan.ops.extend(strip_attachments(
                entry,
                part,
                output,
                kept,
                items.iter().map(|item| item.units.placeholder()),
            ));
            // The view builder replaces earlier edits to this part as a
            // group. Keep any unrelated field edit it still serves.
            plan.ops.extend(
                current_edit
                    .other_replacements
                    .iter()
                    .map(|op| (*op).clone()),
            );
        }
        plan.parts.push((entry.mid.clone(), part.id.clone()));
        let sizes = items.iter().map(|item| item.units.bytes);
        let bytes = sizes.clone().flatten().fold(0, u64::saturating_add);
        let without_size = sizes.filter(Option::is_none).count();
        plan.removed.push((items.len(), bytes, without_size));
    }
    plan
}
