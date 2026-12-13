//! Reminders to call `ctx_reduce`, ported from the plugin's two nudge
//! channels (`ctx-reduce-nudge.ts`, `docs/architecture/nudges.md`).
//!
//! Both read one measurement of what the model sees after the history head:
//! `T`, the content mass that counts (conversation, notices, tool calls and
//! results, files), and `U`, the mass the model is encouraged to stamp: tools,
//! files and notices that are tagged, neither dropped nor queued, and outside
//! the protected tail. The share `U/T` picks a band:
//!
//! | Band      | When                                            |
//! |-----------|-------------------------------------------------|
//! | quiet     | `T < 60k`, `U < 25k`, or `U/T < 0.20`           |
//! | gentle    | `U/T ≥ 0.20`                                    |
//! | firm      | `U/T ≥ 0.40`                                    |
//! | urgent    | `U/T ≥ 0.60`                                    |
//! | ceiling   | urgent, `U/T ≥ 0.75` and `U ≥ 50k`              |
//!
//! Channel 1 rides the next tool result and so never costs a turn of its own:
//! once when the band rises, and again within a band only after `U` has grown
//! by `max(25k, 8% of T)` and five turns by a person have passed. Channel 2,
//! the ceiling, goes once per cycle as a notice message before the next
//! request.
//!
//! Each reminder is a plan template send (compaction contract SR1): a runner stores
//! a send without a template as if the person had typed it. The templates
//! hold the wording with slots for integers and part references only. The
//! runner turns each reference to a suggested tool, file or notice into its
//! visible tag.
//!
//! Two rules keep a reminder from being caused by ck-mc itself:
//! - a pass that published a view fires nothing. Removing content lowers `T`
//!   and can raise `U/T`; that pass records the band it left, so only growth
//!   after it can fire.
//! - after the model calls `ctx_reduce`, Channel 1 waits until `U` has grown
//!   by the same amount, or the band rises above where it was.

use std::collections::BTreeSet;

use std::collections::BTreeMap;
use std::sync::LazyLock;

use cortexkit_role_compaction::part::PartBody;
use cortexkit_role_compaction::read::Entry;
use cortexkit_role_llm_runner::delivery_order::{
    template_digest, Mode, PartRef, PlanSender, Slot, Template, TemplateUse,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::lanes::{self, Context, PartKey};
use crate::reduce::{self, Stamp};
use crate::tokens;

const MIN_TAIL_TOKENS: u64 = 60_000;
const FLOOR_TOKENS: u64 = 25_000;
const REFIRE_FLOOR_TOKENS: u64 = 25_000;
const GENTLE: f64 = 0.2;
const FIRM: f64 = 0.4;
const URGENT: f64 = 0.6;
const CEILING_SHARE: f64 = 0.75;
const CEILING_FLOOR_TOKENS: u64 = 50_000;
/// Turns by a person between two same-band reminders.
const REFIRE_TURN_GAP: u64 = 5;
/// Minimum result weight for a tool hint, or reclaimable weight for any
/// other hint.
const HINT_MIN_TOKENS: u64 = 250;
const HINT_COUNT: usize = 4;
/// Coordination and control tools: poor suggestions for a reduction, though
/// they still count as reclaimable. Person-facing tools are excluded from
/// both the hints and the count by `protected_tool_parts`.
const HINT_EXCLUDED_TOOLS: [&str; 8] = [
    "ask",
    "bash_kill",
    "bash_status",
    "board",
    "task",
    "todoread",
    "todowrite",
    "work",
];

/// The kinds of `ctx_reduce` reminder: each send's `dedupe_key`, so a
/// newer reminder replaces a queued one of its kind, and its `send_id` prefix.
pub const REMINDER_KIND: &str = "mc.reduce.reminder";
pub const CEILING_KIND: &str = "mc.reduce.ceiling";
/// The kind and template of the request to call `ctx_keep`.
pub const KEEP_KIND: &str = "mc.ctx_keep";
pub const KEEP_TEMPLATE: &str = "mc.ctx_keep.v1";

/// The largest value an integer slot takes. Larger counts are clamped, so a
/// send never carries a value its slot refuses.
const SLOT_MAX: i64 = 100_000_000;

/// The reminder bodies, with `{summary}` for the counts and tokens.
const BODIES: [(&str, &str); 5] = [
    (
        "gentle",
        "Housekeeping: {summary} are reclaimable. In your next batch, add one ctx_reduce that names the ones you no longer need.",
    ),
    (
        "firm",
        "{summary} are reclaimable. Make a ctx_reduce pass now over what you've already used, then continue.",
    ),
    (
        "urgent",
        "{summary} are still unstamped. Call ctx_reduce now, before your next tool call, on everything you've already used.",
    ),
    (
        "again",
        "Still unstamped: {summary}. Stamp the ones you've used with ctx_reduce now.",
    ),
    (
        "ceiling",
        "Your next step: call ctx_reduce on what you've already used. Reclaimable: {summary}. Then continue your task.",
    ),
];
// Frozen v2 bodies: runners may still hold a v2 plan, so these texts and
// their templates stay published unchanged while BODIES moves to v3.
const V2_BODIES: [(&str, &str); 5] = [
    (
        "gentle",
        "Housekeeping: {summary} are reclaimable. Stamp each one with ctx_reduce as soon as you've taken what you need from it; don't wait for the task to finish.",
    ),
    (
        "firm",
        "{summary} are reclaimable. Make a ctx_reduce pass now over what you've already used, then continue.",
    ),
    (
        "urgent",
        "{summary} are still unstamped. Call ctx_reduce now, before your next tool call, on everything you've already used.",
    ),
    (
        "again",
        "Still unstamped: {summary}. Stamp the ones you've used with ctx_reduce now.",
    ),
    (
        "ceiling",
        "Your next step: call ctx_reduce on what you've already used. Reclaimable: {summary}. Then continue your task.",
    ),
];

const NOTICE_EXPLANATION: &str = " A notice is a system-reminder block you have acted on: a room digest, a worker's result, a peer message.";

// Text and slots must not change while a runner can still hold a v1 plan.
const V1_BODIES: [(&str, &str); 5] = [
    (
        "gentle",
        "Housekeeping: {summary} are reclaimable. Stamp each output with ctx_reduce as soon as you've taken what you need from it; don't wait for the task to finish.",
    ),
    (
        "firm",
        "{summary} are reclaimable. Make a ctx_reduce pass now over the outputs you've already used, then continue.",
    ),
    (
        "urgent",
        "{summary} are still unstamped. Call ctx_reduce now, before your next tool call, on every output you've already used.",
    ),
    (
        "again",
        "Still unstamped: {summary}. Stamp the ones you've used with ctx_reduce now.",
    ),
    (
        "ceiling",
        "Your next step: call ctx_reduce on the outputs you've already used ({summary}). Then continue your task.",
    ),
];

fn reduce_templates_v1() -> Vec<Template> {
    let integer = |min| Slot::Integer { min, max: SLOT_MAX };
    let mut templates = Vec::new();
    for (kind, body) in V1_BODIES {
        for count in ["zero", "one", "many"] {
            for hints in 0..=HINT_COUNT {
                let mut slots = BTreeMap::from([("tokens_k".to_owned(), integer(0))]);
                let outputs = match count {
                    "zero" => "spent tool outputs",
                    "one" => "1 spent tool output",
                    _ => {
                        slots.insert("count".into(), integer(2));
                        "{count} spent tool outputs"
                    }
                };
                let summary = format!("{outputs} (~{{tokens_k}}k tokens)");
                let mut text =
                    format!("<system-reminder>\n{}", body.replace("{summary}", &summary));
                if hints > 0 {
                    let names: Vec<String> = (0..hints).map(|i| format!("{{tag{i}}}")).collect();
                    text.push_str(&format!("\noldest reclaimable: {}.", names.join(" · ")));
                    for i in 0..hints {
                        slots.insert(format!("tag{i}"), Slot::PartTag);
                    }
                }
                text.push_str("\n</system-reminder>");
                templates.push(Template::new(
                    format!("mc.ctx_reduce.{kind}.{count}.h{hints}.v1"),
                    text,
                    slots,
                ));
            }
        }
    }
    templates
}

/// The frozen v2 reduce templates, kept for runners holding a v2 plan.
fn reduce_templates_v2() -> Vec<Template> {
    let integer = |min| Slot::Integer { min, max: SLOT_MAX };
    let mut templates = Vec::new();
    for (kind, body) in V2_BODIES {
        for variant in ["n0", "n1"] {
            for hints in 0..=HINT_COUNT {
                let mut slots = BTreeMap::from([
                    ("count".to_owned(), integer(0)),
                    ("tokens_k".to_owned(), integer(0)),
                ]);
                let summary = if variant == "n1" {
                    slots.insert("notices".into(), integer(0));
                    "~{tokens_k}k tokens (outputs: {count} · notices: {notices})"
                } else {
                    "~{tokens_k}k tokens (outputs: {count})"
                };
                let mut text = format!("<system-reminder>\n{}", body.replace("{summary}", summary));
                if variant == "n1" {
                    text.push_str(NOTICE_EXPLANATION);
                }
                if hints > 0 {
                    let names: Vec<String> = (0..hints).map(|i| format!("{{tag{i}}}")).collect();
                    text.push_str(&format!(
                        "\nreclaimable, for example: {}.",
                        names.join(" · ")
                    ));
                    for i in 0..hints {
                        slots.insert(format!("tag{i}"), Slot::PartTag);
                    }
                }
                text.push_str("\n</system-reminder>");
                templates.push(Template::new(
                    format!("mc.ctx_reduce.{kind}.{variant}.h{hints}.v2"),
                    text,
                    slots,
                ));
            }
        }
    }
    templates
}

/// Every template ck-mc sends, for the plan's `senders` entry.
pub fn templates() -> Vec<Template> {
    let integer = |min| Slot::Integer { min, max: SLOT_MAX };
    let mut templates = Vec::new();
    for (kind, body) in BODIES {
        for variant in ["n0", "n1"] {
            for hints in 0..=HINT_COUNT {
                let mut slots = BTreeMap::from([
                    ("count".to_owned(), integer(0)),
                    ("tokens_k".to_owned(), integer(0)),
                ]);
                let summary = if variant == "n1" {
                    slots.insert("notices".into(), integer(0));
                    "~{tokens_k}k tokens (outputs: {count} · notices: {notices})"
                } else {
                    "~{tokens_k}k tokens (outputs: {count})"
                };
                let mut text = format!("<system-reminder>\n{}", body.replace("{summary}", summary));
                if variant == "n1" {
                    text.push_str(NOTICE_EXPLANATION);
                }
                if hints > 0 {
                    let names: Vec<String> = (0..hints).map(|i| format!("{{tag{i}}}")).collect();
                    text.push_str(&format!(
                        "\nreclaimable, for example: {}.",
                        names.join(" · ")
                    ));
                    for i in 0..hints {
                        slots.insert(format!("tag{i}"), Slot::PartTag);
                    }
                }
                text.push_str("\n</system-reminder>");
                templates.push(Template::new(
                    format!("mc.ctx_reduce.{kind}.{variant}.h{hints}.v3"),
                    text,
                    slots,
                ));
            }
        }
    }
    templates.push(Template::new(
        KEEP_TEMPLATE,
        "<system-reminder>\nYour context is {usage}% full, and dropping old tool output freed only {freed} tokens. \
         Call ctx_keep now. In `tags`, list the tags you still need, most important first. \
         In `note`, write a few lines on where you are and what comes next. \
         Everything else before that call, except messages from the person, is then removed.\n</system-reminder>",
        BTreeMap::from([
            ("usage".to_owned(), Slot::Percentage),
            ("freed".to_owned(), integer(0)),
        ]),
    ));
    templates.extend(reduce_templates_v2());
    templates.extend(reduce_templates_v1());
    // The clock note rides the same sender entry. Its datetime slot needs a
    // runner declaring `template_datetime`; core leaves it out of the plans
    // of runners that don't (see `crate::clock_note`).
    templates.push(crate::clock_note::template());
    templates
}

/// The plan `senders` entry that admits ck-mc's sends and its templates.
pub fn plan_sender() -> PlanSender {
    PlanSender::new("magic-context").with_templates(templates())
}

/// Prefer a clearing system note only when this runner names the mode. The
/// fallback is a steer for the ceiling and `ctx_keep`, else a tool-result ride.
/// Plain turn_system persists in later requests and is never a reminder mode.
pub fn delivery(template_id: &str, turn_system_cleared: bool) -> Vec<Mode> {
    let fallback =
        if template_id == KEEP_TEMPLATE || template_id.starts_with("mc.ctx_reduce.ceiling.") {
            Mode::Steer
        } else {
            Mode::ToolResult
        };
    if turn_system_cleared {
        vec![Mode::TurnSystemCleared, fallback]
    } else {
        vec![fallback]
    }
}

/// The template list core checks before it admits ck-mc as a plan sender:
/// each template's id, its digest and all modes ck-mc may use. Actual sends
/// narrow this admission list to the modes the receiving runner declares.
pub fn template_catalog() -> Vec<Value> {
    templates()
        .iter()
        .map(|template| {
            let delivery = if template.id == crate::clock_note::TEMPLATE {
                crate::clock_note::delivery(true)
            } else {
                delivery(&template.id, true)
            };
            json!({
                "id": template.id,
                "digest": template_digest(template),
                "delivery": delivery,
            })
        })
        .collect()
}

/// One `<id> <digest>` line per published template, sorted by id. The
/// placement script compares this list between the live and the new build.
pub fn template_report() -> Vec<String> {
    let mut lines: Vec<_> = template_catalog()
        .iter()
        .map(|entry| {
            let id = entry["id"].as_str().expect("template id");
            let digest = entry["digest"].as_str().expect("template digest");
            format!("{id} {digest}")
        })
        .collect();
    lines.sort_unstable();
    lines
}

/// A use of the template `id` with `slots`.
fn template_use(id: &str, slots: Map<String, Value>) -> TemplateUse {
    static DIGESTS: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
        templates()
            .into_iter()
            .map(|template| {
                let digest = template_digest(&template);
                (template.id, digest)
            })
            .collect()
    });
    TemplateUse::new(id, &DIGESTS[id], slots)
}

/// The request to call `ctx_keep`: `usage` percent full, `freed` tokens.
pub fn keep_request(usage: f64, freed: u64) -> TemplateUse {
    template_use(
        KEEP_TEMPLATE,
        Map::from_iter([
            (
                "usage".to_owned(),
                json!(usage.round().clamp(0.0, 100.0) as i64),
            ),
            ("freed".to_owned(), json!(freed.min(SLOT_MAX as u64))),
        ]),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Gentle,
    Firm,
    Urgent,
}

/// The visible token weight `T`, reclaimable weight `U`, its counts of tool
/// outputs and standalone files versus notice text parts, and hint parts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Measurement {
    pub t: u64,
    pub u: u64,
    pub outputs: usize,
    pub notices: usize,
    pub hints: Vec<PartRef>,
}

impl Measurement {
    fn share(&self) -> f64 {
        (self.u as f64 / self.t.max(1) as f64).clamp(0.0, 1.0)
    }

    /// The Channel 1 band; `None` is quiet.
    pub fn level(&self) -> Option<Level> {
        if self.t < MIN_TAIL_TOKENS || self.u < FLOOR_TOKENS {
            return None;
        }
        let share = self.share();
        if share >= URGENT {
            Some(Level::Urgent)
        } else if share >= FIRM {
            Some(Level::Firm)
        } else if share >= GENTLE {
            Some(Level::Gentle)
        } else {
            None
        }
    }

    /// Whether the ceiling reminder applies.
    pub fn at_ceiling(&self) -> bool {
        self.level() == Some(Level::Urgent)
            && self.u >= CEILING_FLOOR_TOKENS
            && self.share() >= CEILING_SHARE
    }
}

/// Measure what the model sees. `protected_from` is the lowest tag of the
/// protected tail, `queued` the parts the model already asked to drop, and
/// `covered_through` the last ordinal covered by the cut or a published summary.
pub fn measure(
    context: &Context,
    protected_from: Option<u64>,
    queued: &BTreeSet<PartKey>,
    covered_through: Option<u64>,
) -> Measurement {
    let _timing = crate::notice_cost_timing::span("nudges.measure");
    let protected_tools = lanes::protected_tool_parts(context.index, context.protected_tools);
    let stamp_room = lanes::StampRoom::new(context.index);
    let first = context
        .keep_first_message
        .then(|| {
            crate::neutral::first_request_entry(context.index.entries()).map(|e| e.mid.as_str())
        })
        .flatten();
    let mut measurement = Measurement::default();
    let mut tool_hints: Vec<(u8, u64, PartRef)> = Vec::new();
    let mut other_hints: Vec<(u64, u64, PartRef)> = Vec::new();
    for entry in context.index.entries() {
        let protected_entry = crate::neutral::protects_from_automatic_reclaim(entry);
        for part in crate::neutral::carried_authored_parts(entry) {
            let covered = context.edited.covers(&entry.mid, &part.id);
            if covered {
                continue;
            }
            let (weight, tool) = match &part.body {
                PartBody::Text { .. } | PartBody::File(_) => (tokens::part(part), None),
                PartBody::Tool(tool) => (tokens::part(part), Some(tool)),
                _ => continue,
            };
            measurement.t += weight;
            // The conversation takes up space, but only unkept notices count
            // as text the model could reclaim with ctx_reduce.
            if protected_entry
                || (matches!(&part.body, PartBody::Text { .. }) && entry.notice.is_none())
            {
                continue;
            }
            let Some(tag) = part.tag else {
                continue;
            };
            if protected_from.is_some_and(|from| tag >= from) {
                continue;
            }
            let Stamp::Queue(key) =
                reduce::classify_stamp(entry, part, covered_through, first, covered, queued)
            else {
                continue;
            };
            if protected_tools.contains(&key) {
                continue;
            }
            let reclaimable = stamp_room.tokens(entry, part, tag, weight);
            if reclaimable == 0 {
                continue;
            }
            measurement.u += reclaimable;
            if let Some(tool) = tool {
                measurement.outputs += 1;
                let name = lanes::normalize_tool_name(&tool.name);
                if tokens::tool_result(part, tool) >= HINT_MIN_TOKENS
                    && !name.starts_with("ctx_")
                    && !HINT_EXCLUDED_TOOLS.contains(&name.as_str())
                {
                    tool_hints.push((
                        lanes::emergency_tier(&tool.name),
                        tag,
                        PartRef::new(key.0, key.1),
                    ));
                }
            } else {
                if matches!(&part.body, PartBody::File(_)) {
                    measurement.outputs += 1;
                } else {
                    measurement.notices += 1;
                }
                if reclaimable >= HINT_MIN_TOKENS {
                    other_hints.push((reclaimable, tag, PartRef::new(key.0, key.1)));
                }
            }
        }
    }
    // Miscellaneous tools first, then edits and searches, then navigation;
    // oldest first within each.
    tool_hints.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    if tool_hints.len() < HINT_COUNT {
        other_hints.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    }
    measurement.hints = tool_hints
        .into_iter()
        .map(|(_, _, part)| part)
        .chain(other_hints.into_iter().map(|(_, _, part)| part))
        .take(HINT_COUNT)
        .collect();
    measurement
}

/// What the reminders remember between passes, so their cadence survives a
/// ck-mc restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// The band last observed, quiet as `None`.
    pub last_level: Option<Level>,
    /// `U` when the band was last observed or a reminder went out.
    pub last_u: u64,
    /// Turns by a person when the last Channel 1 reminder went out.
    pub last_fire_turn: Option<u64>,
    /// The model called `ctx_reduce`; the next measurement starts its grace.
    pub grace_pending: bool,
    /// `U` right after the model's last `ctx_reduce`, while its grace lasts.
    pub grace_u: Option<u64>,
    /// The band before that `ctx_reduce`.
    pub grace_level: Option<Level>,
    /// The ceiling reminder went out in this cycle.
    pub ceiling_sent: bool,
}

/// The cadence an ordinary reminder advances when it fires.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Cadence {
    last_level: Option<Level>,
    last_u: u64,
    last_fire_turn: Option<u64>,
}

/// What a pass sends.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reminders {
    /// A reminder to ride the next tool result.
    pub tool_result: Option<&'static str>,
    /// A reminder to store as a notice message before the next request.
    pub ceiling: Option<&'static str>,
}

fn rank(level: Option<Level>) -> u8 {
    match level {
        None => 0,
        Some(Level::Gentle) => 1,
        Some(Level::Firm) => 2,
        Some(Level::Urgent) => 3,
    }
}

fn refire_tokens(t: u64) -> u64 {
    ((0.08 * t as f64).round() as u64).max(REFIRE_FLOOR_TOKENS)
}

impl State {
    pub(crate) fn cadence(&self) -> Cadence {
        Cadence {
            last_level: self.last_level,
            last_u: self.last_u,
            last_fire_turn: self.last_fire_turn,
        }
    }

    pub(crate) fn restore_cadence(&mut self, cadence: Cadence) {
        self.last_level = cadence.last_level;
        self.last_u = cadence.last_u;
        self.last_fire_turn = cadence.last_fire_turn;
    }

    /// The model called `ctx_reduce`.
    pub fn reduced(&mut self) {
        self.grace_pending = true;
        self.grace_level = self.last_level;
    }

    /// Decide this pass's reminders. `rebuilt` says the pass published a
    /// view; `turns` counts the messages a person wrote so far; `cut_moved`
    /// says a new summary now covers more of the history.
    pub fn decide(
        &mut self,
        measurement: &Measurement,
        rebuilt: bool,
        turns: u64,
        cut_moved: bool,
    ) -> Reminders {
        let mut reminders = Reminders::default();
        let level = measurement.level();
        // The ceiling's cycle ends when a summary covers more history, or
        // when what the model could drop has collapsed.
        if self.ceiling_sent && (cut_moved || (rebuilt && measurement.u < FLOOR_TOKENS)) {
            self.ceiling_sent = false;
        }
        if self.grace_pending {
            // `U` already leaves out what the model asked to drop.
            self.grace_pending = false;
            self.grace_u = Some(measurement.u);
            return reminders;
        }
        if rebuilt {
            self.last_level = level;
            self.last_u = measurement.u;
            return reminders;
        }
        if !self.ceiling_sent && measurement.at_ceiling() {
            reminders.ceiling = Some("ceiling");
        }
        let threshold = refire_tokens(measurement.t);
        if let Some(grace_u) = self.grace_u {
            let regrown = measurement.u.saturating_sub(grace_u) >= threshold;
            if !regrown && rank(level) <= rank(self.grace_level) {
                return reminders;
            }
            // The grace is over; the usual rules decide, against the band
            // and `U` from before the reduce, as the plugin does.
            self.grace_u = None;
            self.grace_level = None;
        }
        let Some(level) = level else {
            self.last_level = None;
            self.last_u = 0;
            return reminders;
        };
        if rank(Some(level)) < rank(self.last_level) {
            self.last_level = Some(level);
            self.last_u = measurement.u;
            return reminders;
        }
        let crossed = rank(Some(level)) > rank(self.last_level);
        let grown = measurement.u.saturating_sub(self.last_u) >= threshold;
        let turns_passed = self
            .last_fire_turn
            .is_none_or(|last| last > turns || turns - last >= REFIRE_TURN_GAP);
        if !crossed && !(grown && turns_passed) {
            return reminders;
        }
        // When the ceiling reminder goes on the same pass it says it all; a
        // second reminder in the same step would only repeat it.
        if reminders.ceiling.is_none() {
            let kind = match (crossed, level) {
                (false, _) => "again",
                (true, Level::Gentle) => "gentle",
                (true, Level::Firm) => "firm",
                (true, Level::Urgent) => "urgent",
            };
            reminders.tool_result = Some(kind);
        }
        self.last_level = Some(level);
        self.last_u = measurement.u;
        self.last_fire_turn = Some(turns);
        reminders
    }
}

/// Non-notice user inputs, including instructions from another agent, for the
/// reminder cadence. Whose words they carry does not change the turn count.
pub fn person_turns(entries: &[Entry]) -> u64 {
    entries
        .iter()
        .filter(|entry| lanes::starts_user_turn(entry))
        .count() as u64
}

/// Slots both versions carry with the same values and limits.
fn shared_reminder_slots(measurement: &Measurement) -> (Map<String, Value>, usize) {
    let mut slots = Map::from_iter([(
        "tokens_k".to_owned(),
        json!(((measurement.u as f64 / 1_000.0).round() as i64).min(SLOT_MAX)),
    )]);
    let hints = measurement.hints.len().min(HINT_COUNT);
    for (i, part) in measurement.hints.iter().take(hints).enumerate() {
        slots.insert(
            format!("tag{i}"),
            serde_json::to_value(part).expect("part references serialize"),
        );
    }
    (slots, hints)
}

/// The reminder of `kind` (one of [`BODIES`]) for this measurement.
pub(crate) fn reminder(kind: &str, measurement: &Measurement) -> TemplateUse {
    let (mut slots, hints) = shared_reminder_slots(measurement);
    slots.insert(
        "count".into(),
        json!(measurement.outputs.min(SLOT_MAX as usize)),
    );
    let variant = if measurement.notices == 0 {
        "n0"
    } else {
        slots.insert(
            "notices".into(),
            json!(measurement.notices.min(SLOT_MAX as usize)),
        );
        "n1"
    };
    template_use(
        &format!("mc.ctx_reduce.{kind}.{variant}.h{hints}.v3"),
        slots,
    )
}

/// The same reminder for a runner still holding a v2 plan.
pub(crate) fn reminder_v2(kind: &str, measurement: &Measurement) -> TemplateUse {
    let (mut slots, hints) = shared_reminder_slots(measurement);
    slots.insert(
        "count".into(),
        json!(measurement.outputs.min(SLOT_MAX as usize)),
    );
    let variant = if measurement.notices == 0 {
        "n0"
    } else {
        slots.insert(
            "notices".into(),
            json!(measurement.notices.min(SLOT_MAX as usize)),
        );
        "n1"
    };
    template_use(
        &format!("mc.ctx_reduce.{kind}.{variant}.h{hints}.v2"),
        slots,
    )
}

/// The same reminder as an older runner plan renders it.
pub(crate) fn reminder_v1(kind: &str, measurement: &Measurement) -> TemplateUse {
    let (mut slots, hints) = shared_reminder_slots(measurement);
    let variant = match measurement.outputs {
        0 => "zero",
        1 => "one",
        outputs => {
            slots.insert("count".into(), json!(outputs.min(SLOT_MAX as usize)));
            "many"
        }
    };
    template_use(
        &format!("mc.ctx_reduce.{kind}.{variant}.h{hints}.v1"),
        slots,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_role_compaction::part::{FileMedia, Seal, ToolPart, ToolStatus};
    use cortexkit_role_compaction::read::NoticeOrigin;
    use cortexkit_role_compaction::read::Role;
    use cortexkit_role_compaction::tokens::PartTokens;

    fn counted_entry(number: u64, role: Role, body: PartBody, count: PartTokens) -> Entry {
        let mut part = crate::neutral::part("p", Some(number), Seal::None, body);
        part.tokens = Some(count);
        Entry::new(number, format!("m{number}"), role, 0, vec![part])
    }

    fn counted_text(number: u64, role: Role, text: &str, count: u64) -> Entry {
        counted_entry(
            number,
            role,
            PartBody::Text { text: text.into() },
            PartTokens::count(count),
        )
    }

    fn counted_tool(number: u64, name: &str, output: u64) -> Entry {
        counted_entry(
            number,
            Role::Assistant,
            PartBody::Tool(ToolPart::new("c", name, json!({}), ToolStatus::Completed)),
            PartTokens::tool(10, output),
        )
    }

    fn counted_file(number: u64, count: u64) -> Entry {
        counted_entry(
            number,
            Role::User,
            PartBody::File(FileMedia::inline("text/plain", None)),
            PartTokens::count(count),
        )
    }

    fn counted_notice(number: u64, count: u64) -> Entry {
        counted_text(number, Role::User, "Peer update", count)
            .with_notice(NoticeOrigin::new("peer"))
    }

    fn measure_entries(entries: Vec<Entry>, edited: &lanes::Edited) -> Measurement {
        let mut index = crate::index::Index::default();
        index.extend_counted(entries, Some("test"));
        measure(
            &Context {
                index: &index,
                edited,
                protected_tools: &BTreeMap::new(),
                keep_first_message: true,
                signed_floor: None,
            },
            None,
            &BTreeSet::new(),
            None,
        )
    }

    #[test]
    fn conversation_heavy_tail_is_quiet_after_its_tools_are_reduced() {
        let entries = vec![
            counted_text(1, Role::User, "Initial task", 20_000),
            counted_tool(2, "read", 40_000),
            counted_text(
                3,
                Role::User,
                "<system-reminder>Quoted text</system-reminder>",
                25_000,
            ),
            counted_text(4, Role::Assistant, "My progress so far", 20_000),
        ];
        let edited = lanes::Edited::default().including(&[("m2".into(), "p".into())]);
        let measurement = measure_entries(entries, &edited);

        assert_eq!(measurement.t, 65_000);
        assert_eq!(measurement.level(), None);
        assert_eq!(measurement.u, 0);
        assert_eq!(measurement.outputs, 0);
        assert!(measurement.hints.is_empty());
    }

    #[test]
    fn reminders_name_notices_when_the_substantial_tool_outputs_are_stamped() {
        let entries = vec![
            counted_text(1, Role::User, "Initial task", 24_000),
            counted_tool(2, "read", 30_000),
            counted_tool(3, "bash", 26_000),
            counted_tool(4, "ctx_reduce", 40),
            counted_tool(5, "ctx_reduce", 40),
            counted_tool(6, "ctx_reduce", 40),
            counted_notice(7, 17_000),
            counted_notice(8, 22_000),
            counted_notice(9, 17_000),
        ];
        let edited = lanes::Edited::default()
            .including(&[("m2".into(), "p".into()), ("m3".into(), "p".into())]);
        let measurement = measure_entries(entries, &edited);
        let send = State::default().decide(&measurement, false, 1, false);
        let template = reminder(
            send.tool_result
                .expect("the notices raise an urgent reminder"),
            &measurement,
        );
        let actual =
            cortexkit_role_llm_runner::delivery_order::render(&templates(), &template, |part| {
                [(8, "m8"), (7, "m7"), (9, "m9")]
                    .into_iter()
                    .find_map(|(tag, mid)| (part == &PartRef::new(mid, "p")).then_some(tag))
            })
            .unwrap();
        assert_eq!(measurement.t, 80_150);
        assert_eq!(
            actual,
            "<system-reminder>\n~56k tokens (outputs: 0 · notices: 3) are still unstamped. Call ctx_reduce now, before your next tool call, on everything you've already used. A notice is a system-reminder block you have acted on: a room digest, a worker's result, a peer message.\nreclaimable, for example: §8§ · §7§ · §9§.\n</system-reminder>"
        );
        assert_eq!(measurement.u, 56_000);
        assert_eq!(measurement.outputs, 0);
    }

    #[test]
    fn a_ctx_reduce_call_alone_never_raises_a_band() {
        let measurement = measure_entries(
            vec![
                counted_text(1, Role::User, "Task", 100),
                counted_tool(2, "ctx_reduce", 65_000),
            ],
            &lanes::Edited::default(),
        );
        assert_eq!(measurement.t, 65_110);
        assert_eq!(measurement.level(), None);
        assert!(!measurement.at_ceiling());
        assert_eq!(measurement.u, 0);
    }

    #[test]
    fn every_reclaimable_token_belongs_to_a_counted_output_or_notice() {
        let task = counted_text(1, Role::User, "Initial task", 20_000);
        let cases = [
            (counted_tool(2, "read", 800), 1, 0, 800),
            (counted_file(3, 900), 1, 0, 900),
            (counted_notice(4, 1_000), 0, 1, 1_000),
            (counted_notice(5, 249), 0, 1, 249),
            (counted_tool(6, "ctx_reduce", 60), 0, 0, 0),
            (counted_tool(7, "edit", 250), 1, 0, 250),
            (counted_tool(8, "task", 400), 1, 0, 400),
            (counted_file(9, 1_000), 1, 0, 1_000),
            (counted_notice(10, 250), 0, 1, 250),
        ];
        for (entry, outputs, notices, reclaimable) in &cases {
            let mut isolated = entry.clone();
            isolated.ordinal = 2;
            let measured = measure_entries(vec![task.clone(), isolated], &lanes::Edited::default());
            assert_eq!(measured.u, *reclaimable, "{}", entry.mid);
            assert_eq!(measured.outputs, *outputs, "{}", entry.mid);
            assert_eq!(measured.notices, *notices, "{}", entry.mid);
        }
        let totals = measure_entries(
            std::iter::once(task)
                .chain(cases.iter().map(|(entry, ..)| entry.clone()))
                .collect(),
            &lanes::Edited::default(),
        );
        assert_eq!(totals.outputs, 5);
        assert_eq!(totals.notices, 3);
        assert_eq!(totals.u, 4_849);
        assert_eq!(
            totals.hints,
            [
                PartRef::new("m7", "p"),
                PartRef::new("m2", "p"),
                PartRef::new("m4", "p"),
                PartRef::new("m9", "p"),
            ]
        );
        let floor = measure_entries(
            vec![
                counted_text(1, Role::User, "Task", 100),
                counted_notice(2, 249),
                counted_notice(3, 250),
            ],
            &lanes::Edited::default(),
        );
        assert_eq!(floor.hints, [PartRef::new("m3", "p")]);
    }

    #[test]
    fn plain_transcript_keeps_its_bands_and_decision_sequence() {
        let transcript = [
            counted_text(1, Role::User, "Initial task", 50_000),
            counted_file(2, 30_000),
            counted_tool(3, "read", 15_000),
            counted_tool(4, "read", 40_000),
            counted_tool(5, "read", 100_000),
        ];
        let mut state = State::default();
        let cases = [
            (1, 0, None, None, None),
            (2, 30_000, Some(Level::Gentle), Some("gentle"), None),
            (3, 45_000, Some(Level::Firm), Some("firm"), None),
            (4, 85_000, Some(Level::Urgent), Some("urgent"), None),
            (5, 185_000, Some(Level::Urgent), None, Some("ceiling")),
            (5, 185_000, Some(Level::Urgent), None, None),
        ];
        for (len, u, level, tool_result, ceiling) in cases {
            let measurement =
                measure_entries(transcript[..len].to_vec(), &lanes::Edited::default());
            assert_eq!(measurement.u, u);
            assert_eq!(measurement.level(), level);
            let sends = state.decide(&measurement, false, 1, false);
            assert_eq!(sends.tool_result, tool_result);
            assert_eq!(sends.ceiling, ceiling);
            if sends.ceiling.is_some() {
                state.ceiling_sent = true;
            }
        }
    }

    #[test]
    fn reminders_render_zero_one_and_many_counts_without_plural_forms() {
        for outputs in [0, 1, 12] {
            let measurement = Measurement {
                outputs,
                ..Default::default()
            };
            let template = reminder("gentle", &measurement);
            assert_eq!(template.id, "mc.ctx_reduce.gentle.n0.h0.v3");
            assert_eq!(text(Some(template)), format!(
                "<system-reminder>\nHousekeeping: ~0k tokens (outputs: {outputs}) are reclaimable. In your next batch, add one ctx_reduce that names the ones you no longer need.\n</system-reminder>"
            ));
        }
        for notices in [1, 12] {
            let entries = std::iter::once(counted_text(1, Role::User, "Task", 100))
                .chain((2..2 + notices).map(|n| counted_notice(n, 100)))
                .collect();
            let measurement = measure_entries(entries, &lanes::Edited::default());
            let template = reminder("gentle", &measurement);
            assert_eq!(template.id, "mc.ctx_reduce.gentle.n1.h0.v3");
            assert_eq!(text(Some(template)), format!(
                "<system-reminder>\nHousekeeping: ~{}k tokens (outputs: 0 · notices: {notices}) are reclaimable. In your next batch, add one ctx_reduce that names the ones you no longer need. A notice is a system-reminder block you have acted on: a room digest, a worker's result, a peer message.\n</system-reminder>",
                notices * 100 / 1000
            ));
        }
    }

    #[test]
    fn a_tool_heavy_tail_still_counts_and_names_spent_outputs() {
        let entries = vec![
            counted_text(1, Role::User, "Initial task", 5_000),
            counted_tool(2, "read", 42_000),
            counted_tool(3, "read", 21_000),
        ];
        let measurement = measure_entries(entries, &lanes::Edited::default());

        assert_eq!(measurement.t, 68_020);
        assert_eq!(measurement.u, 63_000);
        assert_eq!(measurement.level(), Some(Level::Urgent));
        assert!(measurement.at_ceiling());
        assert_eq!(measurement.outputs, 2);
        assert_eq!(
            measurement.hints,
            [PartRef::new("m2", "p"), PartRef::new("m3", "p")]
        );
    }

    #[test]
    fn person_facing_tools_count_toward_context_but_not_reclaimable_outputs_or_hints() {
        let say = counted_entry(
            2,
            Role::Assistant,
            PartBody::Tool(ToolPart::new(
                "say-call",
                "say",
                json!({"text":"Progress report. ".repeat(4_000)}),
                ToolStatus::Completed,
            )),
            PartTokens::tool(40_000, 10),
        );
        let entries = vec![
            counted_text(1, Role::User, "Initial task", 5_000),
            say,
            counted_tool(3, "MCP_Notify", 26_000),
            counted_tool(4, "read", 32_000),
        ];
        let measurement = measure_entries(entries, &lanes::Edited::default());
        assert_eq!(measurement.t, 103_030);
        assert_eq!(measurement.hints, [PartRef::new("m4", "p")]);
        assert_eq!(measurement.u, 32_000);
        assert_eq!(measurement.outputs, 1);
    }

    #[test]
    fn a_runner_marked_notice_counts_but_is_not_named_as_a_tool_output() {
        let entries = vec![
            counted_text(1, Role::User, "Initial task", 20_000),
            counted_text(2, Role::User, "Peer update", 40_000)
                .with_notice(NoticeOrigin::new("peer")),
        ];
        let measurement = measure_entries(entries, &lanes::Edited::default());

        assert_eq!(measurement.t, 60_000);
        assert_eq!(measurement.u, 40_000);
        assert_eq!(measurement.level(), Some(Level::Urgent));
        assert_eq!(measurement.outputs, 0);
        assert_eq!(measurement.notices, 1);
        assert_eq!(measurement.hints, [PartRef::new("m2", "p")]);
    }

    #[test]
    fn kept_notice_counts_toward_context_but_not_reclaimable_weight() {
        let entries = vec![
            counted_text(1, Role::User, "Initial task", 100),
            counted_text(2, Role::User, "Owner words", 40_000)
                .with_notice(NoticeOrigin::new("core").with_keep(true)),
            counted_text(3, Role::User, "Peer update", 200).with_notice(NoticeOrigin::new("peer")),
        ];
        let measurement = measure_entries(entries, &lanes::Edited::default());
        assert_eq!(measurement.t, 40_300);
        assert_eq!(measurement.u, 200);
        assert_eq!(measurement.level(), None);
    }

    #[test]
    fn reminder_excludes_running_calls_and_input_that_a_stamp_cannot_remove() {
        let tool = |n, name, status, input, output| {
            counted_entry(
                n,
                Role::Assistant,
                PartBody::Tool(ToolPart::new(format!("c{n}"), name, json!({}), status)),
                PartTokens::tool(input, output),
            )
        };
        let mut entries = vec![
            counted_text(1, Role::User, "Task", 1_000),
            tool(2, "read", ToolStatus::Completed, 5_000, 50),
        ];
        entries.extend((3..=23).map(|n| tool(n, "read", ToolStatus::Completed, 0, 0)));
        entries.extend([
            tool(24, "read", ToolStatus::Completed, 55_000, 10),
            tool(25, "read", ToolStatus::Running, 56_000, 0),
            counted_text(26, Role::User, "Peer note", 200).with_notice(NoticeOrigin::new("peer")),
            tool(27, "read", ToolStatus::Completed, 57_000, 15),
        ]);
        let measurement = measure_entries(entries, &lanes::Edited::default());
        assert_eq!(measurement.t, 174_275);
        assert_eq!(
            measurement.u, 5_275,
            "old whole call, recent and final results, and the notice"
        );
        assert!(
            measurement.hints.is_empty(),
            "none has a substantial output"
        );
        assert!(!measurement.at_ceiling());
    }

    #[test]
    fn reminder_cadence_counts_user_inputs_not_user_role_frames() {
        let entries = [
            counted_text(1, Role::User, "Task", 50),
            Entry::new(2, "empty", Role::User, 0, vec![]),
            counted_entry(
                3,
                Role::User,
                PartBody::Tool(ToolPart::new("c", "read", json!({}), ToolStatus::Completed)),
                PartTokens::tool(0, 100),
            ),
            counted_text(4, Role::User, "Peer update", 100).with_notice(NoticeOrigin::new("peer")),
            counted_text(5, Role::User, "Worker brief", 100),
        ];
        assert_eq!(person_turns(&entries), 2);
    }

    fn at(u: u64, t: u64) -> Measurement {
        Measurement {
            t,
            u,
            outputs: 3,
            notices: 0,
            hints: vec![PartRef::new("m4", "p1")],
        }
    }

    /// A reminder as the runner renders it, with the hint numbered 12.
    fn text(reminder: Option<TemplateUse>) -> String {
        let reminder = reminder.expect("a reminder");
        cortexkit_role_llm_runner::delivery_order::render(&templates(), &reminder, |_| Some(12))
            .expect("every reminder renders from its plan template")
    }

    #[test]
    fn published_v1_reduce_templates_match_the_frozen_id_and_digest_list() {
        let mut actual: Vec<_> = templates()
            .iter()
            .filter(|t| t.id.starts_with("mc.ctx_reduce.") && t.id.ends_with(".v1"))
            .map(|t| format!("{} {}", t.id, template_digest(t)))
            .collect();
        actual.sort_unstable();
        let pinned = include_str!("../testdata/reduce-reminder-v1-pins.txt");
        assert_eq!(pinned.lines().count(), 75);
        assert_eq!(
            actual.len(),
            75,
            "all historical reduce templates are published"
        );
        assert_eq!(actual.join("\n") + "\n", pinned);
    }

    #[test]
    fn every_v3_reduce_reminder_has_renderable_v2_and_v1_counterparts() {
        use cortexkit_role_llm_runner::delivery_order::render;

        let old_plan: Vec<_> = templates()
            .into_iter()
            .filter(|t| t.id.starts_with("mc.ctx_reduce.") && t.id.ends_with(".v1"))
            .collect();
        let v2_plan: Vec<_> = templates()
            .iter()
            .filter(|t| t.id.starts_with("mc.ctx_reduce.") && t.id.ends_with(".v2"))
            .cloned()
            .collect();
        for kind in ["gentle", "firm", "urgent", "again", "ceiling"] {
            for notices in [0, 3] {
                for (outputs, count, text) in [
                    (0, "zero", "spent tool outputs"),
                    (1, "one", "1 spent tool output"),
                    (7, "many", "7 spent tool outputs"),
                ] {
                    for hints in 0..=4 {
                        let measurement = Measurement {
                            t: 100_000,
                            u: 42_500,
                            outputs,
                            notices,
                            hints: (0..hints)
                                .map(|i| PartRef::new("message", format!("part-{i}")))
                                .collect(),
                        };
                        let v3 = reminder(kind, &measurement);
                        let v2 = reminder_v2(kind, &measurement);
                        let v1 = reminder_v1(kind, &measurement);
                        assert_eq!(
                            v3.id,
                            format!(
                                "mc.ctx_reduce.{kind}.{variant}.h{hints}.v3",
                                variant = if notices == 0 { "n0" } else { "n1" }
                            )
                        );
                        assert_eq!(
                            v2.id,
                            format!(
                                "mc.ctx_reduce.{kind}.{variant}.h{hints}.v2",
                                variant = if notices == 0 { "n0" } else { "n1" }
                            )
                        );
                        assert_eq!(v1.id, format!("mc.ctx_reduce.{kind}.{count}.h{hints}.v1"));
                        assert_eq!(v1.slots["tokens_k"], v3.slots["tokens_k"]);
                        assert_eq!(v2.slots["tokens_k"], v3.slots["tokens_k"]);
                        assert!(!v1.slots.contains_key("notices"));
                        for i in 0..hints {
                            assert_eq!(v1.slots[&format!("tag{i}")], v3.slots[&format!("tag{i}")]);
                            assert_eq!(v2.slots[&format!("tag{i}")], v3.slots[&format!("tag{i}")]);
                        }
                        let rendered = render(&old_plan, &v1, |_| Some(12)).unwrap();
                        assert!(
                            rendered.contains(&format!("{text} (~43k tokens)")),
                            "{rendered}"
                        );
                        assert_eq!(rendered.matches("§12§").count(), hints);
                        // The frozen v2 form still renders on a v2 plan.
                        let rendered_v2 = render(&v2_plan, &v2, |_| Some(12)).unwrap();
                        assert_eq!(rendered_v2.matches("§12§").count(), hints);
                    }
                }
            }
        }
    }

    #[test]
    fn every_template_is_a_valid_plan_template() {
        let sender = plan_sender();
        let Value::Object(plan) = json!({"senders": [sender]}) else {
            unreachable!("an object literal");
        };
        cortexkit_role_llm_runner::delivery_order::check_plan(
            &plan,
            &[
                cortexkit_role_llm_runner::capabilities::DELIVERY_ORDER,
                cortexkit_role_llm_runner::capabilities::TEMPLATE_DATETIME,
            ],
        )
        .expect("the plan accepts ck-mc's sender entry");
        // The clock note's datetime slot makes a runner without
        // `template_datetime` refuse the whole entry, which is why core must
        // leave that template out of such a runner's plan.
        assert_eq!(
            cortexkit_role_llm_runner::delivery_order::check_plan(
                &plan,
                &[cortexkit_role_llm_runner::capabilities::DELIVERY_ORDER],
            ),
            Err(cortexkit_role_llm_runner::delivery_order::PLAN_SENDERS_FIELD)
        );
        let mut without_clock = plan_sender();
        without_clock
            .templates
            .retain(|template| template.id != crate::clock_note::TEMPLATE);
        let Value::Object(filtered) = json!({"senders": [without_clock]}) else {
            unreachable!("an object literal");
        };
        cortexkit_role_llm_runner::delivery_order::check_plan(
            &filtered,
            &[cortexkit_role_llm_runner::capabilities::DELIVERY_ORDER],
        )
        .expect("without the clock template the entry needs no datetime support");
        let ids: BTreeSet<_> = sender
            .templates
            .iter()
            .map(|template| &template.id)
            .collect();
        assert_eq!(ids.len(), sender.templates.len(), "template ids are unique");
        let keep = cortexkit_role_llm_runner::delivery_order::render(
            &templates(),
            &keep_request(81.4, 1_200),
            |_| None,
        )
        .unwrap();
        assert!(keep.starts_with("<system-reminder>\nYour context is 81% full, and dropping old tool output freed only 1200 tokens. Call ctx_keep now."), "{keep}");
    }

    #[test]
    fn bands_follow_the_plugin() {
        assert_eq!(at(20_000, 100_000).level(), None);
        assert_eq!(at(30_000, 50_000).level(), None);
        assert_eq!(at(30_000, 100_000).level(), Some(Level::Gentle));
        assert_eq!(at(45_000, 100_000).level(), Some(Level::Firm));
        assert_eq!(at(65_000, 100_000).level(), Some(Level::Urgent));
        assert!(!at(65_000, 100_000).at_ceiling());
        assert!(at(80_000, 100_000).at_ceiling());
    }

    #[test]
    fn a_rising_band_fires_once_and_regrowth_needs_turns() {
        let mut state = State::default();
        let first = state.decide(&at(30_000, 100_000), false, 1, false);
        assert!(text(
            first
                .tool_result
                .map(|kind| reminder(kind, &at(30_000, 100_000)))
        )
        .contains("Housekeeping: ~30k tokens (outputs: 3) are reclaimable."));
        assert_eq!(
            state.decide(&at(31_000, 100_000), false, 1, false),
            Reminders::default()
        );
        // Grown enough within the band, but too few turns since the last one.
        assert_eq!(
            state.decide(&at(56_000, 200_000), false, 3, false),
            Reminders::default()
        );
        let again = state.decide(&at(56_000, 200_000), false, 6, false);
        assert!(text(
            again
                .tool_result
                .map(|kind| reminder(kind, &at(56_000, 200_000)))
        )
        .contains("Still unstamped"));
    }

    #[test]
    fn a_rebuild_never_fires_what_it_caused() {
        let mut state = State::default();
        state.decide(&at(30_000, 100_000), false, 1, false);
        // The rebuild removed 40k of other content: the share jumps to urgent.
        assert_eq!(
            state.decide(&at(30_000, 60_000), true, 1, false),
            Reminders::default()
        );
        // The next pass sees the same band and no growth.
        assert_eq!(
            state.decide(&at(31_000, 61_000), false, 1, false),
            Reminders::default()
        );
    }

    #[test]
    fn a_reduce_starts_a_grace_until_regrowth() {
        let mut state = State::default();
        state.decide(&at(45_000, 100_000), false, 1, false);
        state.reduced();
        assert_eq!(
            state.decide(&at(20_000, 100_000), false, 1, false),
            Reminders::default()
        );
        assert_eq!(
            state.decide(&at(40_000, 120_000), false, 9, false),
            Reminders::default()
        );
        let after = state.decide(&at(75_000, 125_000), false, 9, false);
        assert!(text(
            after
                .tool_result
                .map(|kind| reminder(kind, &at(75_000, 125_000)))
        )
        .contains("Call ctx_reduce now"));
    }

    #[test]
    fn the_ceiling_goes_once_per_cycle() {
        let mut state = State::default();
        let first = state.decide(&at(80_000, 100_000), false, 1, false);
        assert_eq!(
            text(first.ceiling.map(|kind| reminder(kind, &at(80_000, 100_000)))),
            "<system-reminder>\nYour next step: call ctx_reduce on what you've already used. Reclaimable: ~80k tokens (outputs: 3). Then continue your task.\nreclaimable, for example: §12§.\n</system-reminder>"
        );
        assert_eq!(first.tool_result, None);
        state.ceiling_sent = true;
        assert_eq!(
            state.decide(&at(90_000, 110_000), false, 9, false).ceiling,
            None
        );
        state.decide(&at(10_000, 40_000), true, 9, false);
        assert!(state
            .decide(&at(80_000, 100_000), false, 9, false)
            .ceiling
            .is_some());
    }
}
