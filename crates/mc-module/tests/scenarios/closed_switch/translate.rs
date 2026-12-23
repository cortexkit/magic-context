//! Two translators between harnesses that store the same chat differently.
//! Each writes the messages after the border anew and says, part by part,
//! what became of every one of them.
//!
//! The first harness keeps a reply with its calls and their results in one
//! message. The second one starts a new message at a reply's first call,
//! stores the results of the calls in a message of their own, and writes
//! neighbouring messages of one side that hold nothing but text as one.
//! Neither harness knows the ids of the other.

use cortexkit_role_compaction::move_list::{
    EntryRef, MoveRow, SourceAttachment, SourceEntry, SourcePart,
};
use cortexkit_role_compaction::part::{body_digest, Attachment, Part, PartBody};
use cortexkit_role_compaction::read::{entry_digest, Entry, Role};

/// One new message: the parts it takes from each old one, both by position.
type Plan = Vec<(usize, Vec<usize>)>;

/// The messages after the border as the new harness stores them.
#[derive(Clone)]
pub struct Translated {
    pub entries: Vec<Entry>,
    /// The move list's `messages`.
    pub rows: Vec<MoveRow>,
}

/// From the harness that stores a reply as one message to the one that
/// splits it.
pub fn split_replies(old: &[Entry], border: u64) -> Translated {
    let mut plans: Vec<Plan> = Vec::new();
    let mut at = 0;
    while at < old.len() {
        let entry = &old[at];
        let calls: Vec<usize> = positions(entry, is_tool);
        let words: Vec<usize> = positions(entry, |part| !is_tool(part));
        if !calls.is_empty() {
            if !words.is_empty() {
                plans.push(vec![(at, words)]);
            }
            plans.push(vec![(at, calls)]);
            plans.push(vec![(at, Vec::new())]);
        } else if old
            .get(at + 1)
            .is_some_and(|next| only_text(entry) && only_text(next) && next.role == entry.role)
        {
            plans.push(vec![
                (at, words),
                (at + 1, positions(&old[at + 1], |_| true)),
            ]);
            at += 1;
        } else {
            plans.push(vec![(at, words)]);
        }
        at += 1;
    }
    write(old, &plans, border, "b")
}

/// Back to a harness of the first kind. It joins what the other one split
/// and splits what that one joined.
pub fn join_replies(old: &[Entry], border: u64) -> Translated {
    let mut plans: Vec<Plan> = Vec::new();
    let mut at = 0;
    while at < old.len() {
        let entry = &old[at];
        let parts = positions(entry, |_| true);
        let calls_follow = |next: &Entry| {
            next.role == Role::Assistant && !next.parts.is_empty() && next.parts.iter().all(is_tool)
        };
        let mut plan = vec![(at, parts.clone())];
        if entry.role == Role::Assistant && !parts.is_empty() {
            if !entry.parts.iter().any(is_tool) && old.get(at + 1).is_some_and(calls_follow) {
                at += 1;
                plan.push((at, positions(&old[at], |_| true)));
            }
            if old[at].parts.iter().any(is_tool)
                && old.get(at + 1).is_some_and(|next| next.parts.is_empty())
            {
                at += 1;
                plan.push((at, Vec::new()));
            }
        }
        if plan.len() == 1 && only_text(entry) && parts.len() > 1 {
            plans.extend(parts.into_iter().map(|part| vec![(at, vec![part])]));
        } else {
            plans.push(plan);
        }
        at += 1;
    }
    write(old, &plans, border, "c")
}

fn is_tool(part: &Part) -> bool {
    matches!(part.body, PartBody::Tool(_))
}

fn only_text(entry: &Entry) -> bool {
    entry.notice.is_none()
        && matches!(entry.role, Role::User | Role::Assistant)
        && !entry.parts.is_empty()
        && entry
            .parts
            .iter()
            .all(|part| matches!(part.body, PartBody::Text { .. }))
}

fn positions(entry: &Entry, wanted: impl Fn(&Part) -> bool) -> Vec<usize> {
    (0..entry.parts.len())
        .filter(|&at| wanted(&entry.parts[at]))
        .collect()
}

fn write(old: &[Entry], plans: &[Plan], border: u64, harness: &str) -> Translated {
    let mut ids = 0;
    let mut id = |kind: &str| {
        ids += 1;
        // No id repeats in a chat, also when it comes back to a harness.
        format!("{harness}{border}-{kind}-{ids}")
    };
    let mut entries = Vec::new();
    let mut rows = Vec::new();
    for plan in plans {
        let first = &old[plan[0].0];
        // A message that only holds results belongs to the person's side.
        let role = if plan.iter().all(|(_, parts)| parts.is_empty()) {
            Role::User
        } else {
            first.role.clone()
        };
        let mut entry = first.clone();
        entry.ordinal = border + entries.len() as u64 + 1;
        entry.mid = id("message");
        entry.role = role;
        entry.parts = Vec::new();
        // These name requests and views of the old runner.
        entry.usage = None;
        entry.generated_under = None;
        let mut source = Vec::new();
        for (from, taken) in plan {
            let from = &old[*from];
            let mut parts = Vec::new();
            for &at in taken {
                let mut part = from.parts[at].clone();
                let old_id = std::mem::replace(&mut part.id, id("part"));
                let mut row = SourcePart::new(old_id, vec![part.id.clone()]);
                if let PartBody::Tool(tool) = &mut part.body {
                    tool.call_id = id("call");
                    let attachments: Vec<Attachment> = tool
                        .attachments()
                        .iter()
                        .map(|old| Attachment::new(id("attachment"), old.item.clone()))
                        .collect();
                    if !attachments.is_empty() {
                        row.attachments = Some(
                            tool.attachments()
                                .iter()
                                .zip(&attachments)
                                .map(|(old, new)| {
                                    SourceAttachment::new(&old.id, vec![new.id.clone()])
                                })
                                .collect(),
                        );
                        tool.set_attachments(attachments);
                    }
                }
                part.digest = body_digest(part.seal.clone(), &part.body);
                entry.parts.push(part);
                parts.push(row);
            }
            source.push(SourceEntry::new(
                EntryRef::new(from.ordinal, &from.mid),
                parts,
            ));
        }
        entry.digest = entry_digest(entry.role.clone(), entry.notice.as_ref(), &entry.parts);
        let mut compact = entry.clone();
        compact.parts = entry.parts.iter().map(Part::compact).collect();
        rows.push(MoveRow::new(compact, Some(source)));
        entries.push(entry);
    }
    Translated { entries, rows }
}

/// The words of the message that [`join_marked`] joins with the next one.
pub const JOINED: &str = "JOIN-A";

/// Every message on its own, except the one that holds [`JOINED`]: the new
/// harness writes it and the next one as one message.
pub fn join_marked(old: &[Entry], border: u64) -> Translated {
    let mut plans: Vec<Plan> = Vec::new();
    let mut joins = false;
    for (at, entry) in old.iter().enumerate() {
        let one = (at, positions(entry, |_| true));
        if joins {
            plans.last_mut().unwrap().push(one);
        } else {
            plans.push(vec![one]);
        }
        joins = serde_json::to_string(&entry.parts)
            .unwrap()
            .contains(JOINED);
    }
    write(old, &plans, border, "j")
}
