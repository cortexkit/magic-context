//! The runner's transcript: entries in full form, ordinals counted from 1,
//! and tag numbers counted from the compaction marker's checkpoint. A part's
//! number is the checkpoint plus its position among the numbered parts on the
//! transcript ([`is_numbered`]: text, and tool results the model provider did
//! not produce itself; never reasoning, files, opaque items or system text).
//! Numbers are contiguous: after a revert, counting continues from what
//! remains, so the model never sees a gap at the newest message it could
//! pattern-match into a jump. Only the runner counts; it hands each part's
//! number to the compaction provider in reads and notices.

use cortexkit_compaction_view::tags::is_numbered;
use cortexkit_role_compaction::part::{Attachment, Delivered, Part, PartBody, Seal, ToolStatus};
use cortexkit_role_compaction::read::{
    entry_digest, Cursor, Detail, Entry, NoticeOrigin, Role, Select, StepUsage,
};
use cortexkit_role_compaction::view::AppliedView;
use cortexkit_role_compaction::wire::Refusal;
use cortexkit_role_compaction::SealedThrough;

#[derive(Clone, Debug)]
pub struct Transcript {
    entries: Vec<Entry>,
    /// The number before the first numbered part: the checkpoint the
    /// session's compaction marker carries.
    checkpoint: u64,
    /// Message ids come from the host and are never reused, revert or not.
    next_mid: u64,
    /// The compaction markers written so far (compaction contract M1), oldest first.
    markers: Vec<Marker>,
}

/// A host compaction marker: the last message it covers, and its checkpoint
/// (compaction contract T2), the highest number before the first message it keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Marker {
    pub through_ordinal: u64,
    pub checkpoint: u64,
}

impl Transcript {
    /// A new transcript counting from `checkpoint`, so its first number is
    /// `checkpoint + 1`. A session moved in from a host that ran Magic Context
    /// as its own plugin (OpenCode or Pi without a runner) gets that plugin's
    /// highest number as its checkpoint, so new numbers stay above every
    /// number its model has already seen.
    pub fn new(checkpoint: u64) -> Self {
        Self {
            entries: Vec::new(),
            checkpoint,
            next_mid: 1,
            markers: Vec::new(),
        }
    }

    /// A transcript that already holds `entries`, whose numbers go up to
    /// `checkpoint` or less. The next number is `checkpoint + 1`, also when
    /// the entries hold fewer numbered parts than that.
    pub fn with_entries(entries: Vec<Entry>, checkpoint: u64) -> Self {
        let numbered = entries
            .iter()
            .flat_map(|entry| &entry.parts)
            .filter(|part| part.tag.is_some())
            .count() as u64;
        let newest_mid = entries
            .iter()
            .filter_map(|entry| entry.mid.strip_prefix("msg")?.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        Self {
            checkpoint: checkpoint
                .checked_sub(numbered)
                .expect("the checkpoint is at least the number of numbered parts"),
            next_mid: newest_mid.max(entries.len() as u64) + 1,
            entries,
            markers: Vec::new(),
        }
    }

    /// Name the parts of every entry through `ordinal` by their positions,
    /// and return the last of those entries with the highest number so far.
    pub(crate) fn seal(&mut self, ordinal: u64) -> SealedThrough {
        let mut checkpoint = 0;
        for entry in &mut self.entries[..ordinal as usize] {
            for (position, part) in entry.parts.iter_mut().enumerate() {
                part.id = position.to_string();
                checkpoint = checkpoint.max(part.tag.unwrap_or(0));
            }
            entry.digest = entry_digest(entry.role.clone(), entry.notice.as_ref(), &entry.parts);
        }
        let last = &self.entries[ordinal as usize - 1];
        SealedThrough::new(last.ordinal, last.mid.clone(), checkpoint)
    }

    /// Write a compaction marker covering every message through `mid`, as a
    /// runner does once a view with a cut applies (compaction contract M1). Numbers stay as they
    /// were: they are contiguous, so counting from the marker's checkpoint
    /// over the messages it keeps gives the same numbers (compaction contract T2). `None` when the
    /// message is not in the transcript or a marker already covers it.
    pub fn write_marker(&mut self, mid: &str) -> Option<Marker> {
        let through = self.entries.iter().position(|entry| entry.mid == mid)?;
        let through_ordinal = self.entries[through].ordinal;
        if self
            .markers
            .last()
            .is_some_and(|marker| marker.through_ordinal >= through_ordinal)
        {
            return None;
        }
        let checkpoint = self.entries[..=through]
            .iter()
            .flat_map(|entry| &entry.parts)
            .filter_map(|part| part.tag)
            .max()
            .unwrap_or(self.checkpoint);
        let marker = Marker {
            through_ordinal,
            checkpoint,
        };
        self.markers.push(marker.clone());
        Some(marker)
    }

    /// The markers written, oldest first.
    pub fn markers(&self) -> &[Marker] {
        &self.markers
    }

    /// The number the next numbered part gets.
    fn next_tag(&self) -> u64 {
        let numbered = self
            .entries
            .iter()
            .flat_map(|entry| &entry.parts)
            .filter(|part| part.tag.is_some())
            .count() as u64;
        self.checkpoint + numbered + 1
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Store carried agent words with attribution fixed at write time. The
    /// runner decides separately whether a provider may see that metadata.
    pub fn append_relay(
        &mut self,
        text: &str,
        agent: cortexkit_role_compaction::read::SpeaksFor,
        notice: Option<NoticeOrigin>,
        written_at: u64,
    ) {
        self.append(
            Role::User,
            notice,
            vec![(Seal::None, PartBody::Text { text: text.into() })],
            None,
            None,
            written_at,
        );
        self.entries.last_mut().expect("just pushed").speaks_for = Some(agent);
    }

    pub fn cursor(&self) -> Option<Cursor> {
        self.entries
            .last()
            .map(|entry| Cursor::new(entry.ordinal, entry.mid.clone(), entry.digest.clone()))
    }

    /// Store a message. Numbered parts ([`is_numbered`]) get the next numbers
    /// in order.
    pub fn append(
        &mut self,
        role: Role,
        notice: Option<NoticeOrigin>,
        bodies: Vec<(Seal, PartBody)>,
        usage: Option<StepUsage>,
        generated_under: Option<AppliedView>,
        written_at: u64,
    ) -> &Entry {
        let mid = format!("msg{:05}", self.next_mid);
        self.next_mid += 1;
        let mut next_tag = self.next_tag();
        let parts: Vec<Part> = bodies
            .into_iter()
            .enumerate()
            .map(|(index, (seal, body))| {
                let mut part = part(format!("{mid}:p{index}"), None, seal, body);
                part.tag = is_numbered(&role, &part).then(|| {
                    next_tag += 1;
                    next_tag - 1
                });
                part
            })
            .collect();
        let mut entry = Entry::new(self.entries.len() as u64 + 1, mid, role, written_at, parts);
        if let Some(notice) = notice {
            entry = entry.with_notice(notice);
        }
        entry.usage = usage;
        entry.generated_under = generated_under;
        self.entries.push(entry);
        self.entries.last().expect("just pushed")
    }

    /// Store a text message without a tag number: a message from before a
    /// move, which the move's first view already cuts.
    pub fn append_unnumbered(&mut self, role: Role, text: &str, written_at: u64) -> &Entry {
        let mid = format!("msg{:05}", self.next_mid);
        self.next_mid += 1;
        let parts = vec![Part::new(
            format!("{mid}:p0"),
            PartBody::Text { text: text.into() },
        )];
        self.entries.push(Entry::new(
            self.entries.len() as u64 + 1,
            mid,
            role,
            written_at,
            parts,
        ));
        self.entries.last().expect("just pushed")
    }

    /// Append explicitly scripted parts, assigning tag numbers as for a
    /// model reply. The provider's Setup decides whether the test can
    /// mark parts as omitted.
    pub(crate) fn append_recorded(
        &mut self,
        role: Role,
        mut parts: Vec<Part>,
        omission_declared: bool,
        written_at: u64,
    ) {
        let mid = format!("msg{:05}", self.next_mid);
        self.next_mid += 1;
        let mut next_tag = self.next_tag();
        for part in &mut parts {
            part.omitted &= omission_declared;
            if part.omitted {
                part.tokens = None;
            }
            part.digest =
                cortexkit_role_compaction::part::body_digest(part.seal.clone(), &part.body);
            part.tag = is_numbered(&role, part).then(|| {
                let next = next_tag;
                next_tag += 1;
                next
            });
        }
        self.entries.push(Entry::new(
            self.entries.len() as u64 + 1,
            mid,
            role,
            written_at,
            parts,
        ));
    }

    /// Finalize an unexecuted call, then recount only the affected suffix.
    /// The undeclared path keeps the original number and settles normally.
    pub(crate) fn settle_omitted(
        &mut self,
        call_id: &str,
        omission_declared: bool,
        rendered: impl Fn(&str, &str) -> bool,
    ) -> Result<u64, String> {
        let (entry, at) = self
            .entries
            .iter()
            .enumerate()
            .find_map(|(i, entry)| {
                entry.parts.iter().position(|part| {
                matches!(&part.body, PartBody::Tool(tool) if tool.call_id == call_id)
            }).map(|at| (i, at))
            })
            .ok_or_else(|| format!("no stored tool call {call_id}"))?;
        let part = &self.entries[entry].parts[at];
        let PartBody::Tool(mut tool) = part.body.clone() else {
            unreachable!("matched a tool")
        };
        if tool.status != ToolStatus::Running || part.omitted {
            return Err(format!("stored tool call {call_id} is not running"));
        }
        if omission_declared
            && self.entries[entry..]
                .iter()
                .enumerate()
                .any(|(offset, row)| {
                    row.parts[if offset == 0 { at } else { 0 }..]
                        .iter()
                        .any(|part| rendered(&row.mid, &part.id))
                })
        {
            return Err(format!(
                "cannot omit {call_id}: its number or a later number was already rendered"
            ));
        }
        tool.status = ToolStatus::Error;
        let lost_number = omission_declared && part.tag.is_some();
        let tag = part.tag.filter(|_| !omission_declared);
        let mut settled = self::part(
            part.id.clone(),
            tag,
            part.seal.clone(),
            PartBody::Tool(tool),
        );
        settled.omitted = omission_declared;
        self.entries[entry].parts[at] = settled;
        for (offset, row) in self.entries[entry..].iter_mut().enumerate() {
            if lost_number {
                for part in &mut row.parts[if offset == 0 { at + 1 } else { 0 }..] {
                    part.tag = part.tag.map(|tag| tag - 1);
                }
            }
            row.digest = entry_digest(row.role.clone(), row.notice.as_ref(), &row.parts);
        }
        Ok(self.entries[entry].ordinal)
    }

    /// Record a tool's result on the newest message, the only one that may
    /// still change, with any text delivered after it.
    pub fn complete_tool(
        &mut self,
        call_id: &str,
        status: ToolStatus,
        output: String,
        attachments: Vec<Attachment>,
        delivered: Vec<Delivered>,
    ) -> Result<(), String> {
        let newest = self.entries.len().saturating_sub(1);
        self.complete_from(newest, call_id, status, output, attachments, delivered)
            .map(|_| ())
    }

    /// Record the result of a call that was still running when newer
    /// messages came. Returns the ordinal of its message.
    pub(crate) fn finish_call(&mut self, call_id: &str, output: String) -> Result<u64, String> {
        let (attachments, delivered) = (Vec::new(), Vec::new());
        self.complete_from(
            0,
            call_id,
            ToolStatus::Completed,
            output,
            attachments,
            delivered,
        )
    }

    /// Record the result of a running call on one of the messages from
    /// position `from` on, and return the ordinal of its message.
    fn complete_from(
        &mut self,
        from: usize,
        call_id: &str,
        status: ToolStatus,
        output: String,
        attachments: Vec<Attachment>,
        delivered: Vec<Delivered>,
    ) -> Result<u64, String> {
        let is_call =
            |part: &Part| matches!(&part.body, PartBody::Tool(tool) if tool.call_id == call_id);
        let entry = self.entries[from..]
            .iter_mut()
            .find(|entry| entry.parts.iter().any(is_call))
            .ok_or_else(|| format!("no tool call {call_id} on a message that may change"))?;
        let part = entry
            .parts
            .iter_mut()
            .find(|part| is_call(part))
            .expect("just found");
        let PartBody::Tool(mut tool) = part.body.clone() else {
            unreachable!("matched a tool part");
        };
        if tool.status != ToolStatus::Running {
            return Err(format!("tool call {call_id} already finished"));
        }
        tool.status = status;
        tool.output_bytes = Some(output.len() as u64);
        tool.output = Some(output.into());
        tool.set_attachments(attachments);
        tool.set_delivered(delivered);
        *part = self::part(
            part.id.clone(),
            part.tag,
            part.seal.clone(),
            PartBody::Tool(tool),
        );
        entry.digest = entry_digest(entry.role.clone(), entry.notice.as_ref(), &entry.parts);
        Ok(entry.ordinal)
    }

    /// Remove every entry from `ordinal` on. Their numbers become free, and
    /// the next numbered part takes the first of them.
    /// Remove every message from `ordinal` on. A marker covering any of them
    /// goes too, and the one before it applies again (compaction contract T3).
    pub fn revert_to(&mut self, ordinal: u64) {
        self.entries.truncate(ordinal.saturating_sub(1) as usize);
        self.markers
            .retain(|marker| marker.through_ordinal < ordinal);
    }

    /// Serve a `session.entries` read: matching entries, and where to
    /// continue when they did not fit.
    pub fn read(
        &self,
        select: &Select,
        detail: Detail,
        max_bytes: Option<u64>,
    ) -> Result<(Vec<Entry>, Option<u64>), Refusal> {
        let candidates: Vec<&Entry> = match select {
            Select::After { after_ordinal, .. } => self
                .entries
                .iter()
                .filter(|entry| after_ordinal.is_none_or(|after| entry.ordinal > after))
                .collect(),
            Select::Mids { mids } => self
                .entries
                .iter()
                .filter(|entry| mids.contains(&entry.mid))
                .collect(),
            Select::Tags { tags } => self
                .entries
                .iter()
                .filter(|entry| {
                    entry
                        .parts
                        .iter()
                        .any(|part| part.tag.is_some_and(|tag| tags.contains(&tag)))
                })
                .collect(),
            // W1.5: a selector the runner doesn't know is refused naming it.
            _ => return Err(Refusal::invalid_params("select", "unknown entry selector")),
        };
        let limit = match select {
            Select::After { limit, .. } => limit.map(|limit| limit as usize),
            _ => None,
        };
        let mut page = Vec::new();
        let mut bytes = 0u64;
        for entry in &candidates {
            let shaped = match detail {
                Detail::Full => (*entry).clone(),
                Detail::Compact => {
                    let mut compact = (*entry).clone();
                    compact.parts = entry.parts.iter().map(Part::compact).collect();
                    compact
                }
            };
            let size = serde_json::to_vec(&shaped)
                .expect("entries serialize")
                .len() as u64;
            let full = limit.is_some_and(|limit| page.len() >= limit)
                || (!page.is_empty() && max_bytes.is_some_and(|max| bytes + size > max));
            if full {
                let next_after = match select {
                    Select::After { .. } => page.last().map(|last: &Entry| last.ordinal),
                    _ => None,
                };
                return Ok((page, next_after));
            }
            bytes += size;
            page.push(shaped);
        }
        Ok((page, None))
    }
}

/// A part with its number and seal, its checksum computed over the seal.
pub fn part(id: impl Into<String>, tag: Option<u64>, seal: Seal, body: PartBody) -> Part {
    let mut part = Part::new(id, body).with_seal(seal);
    part.tag = tag;
    part
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_role_compaction::part::ToolPart;
    use serde_json::json;

    fn text(value: &str) -> (Seal, PartBody) {
        (Seal::None, PartBody::Text { text: value.into() })
    }

    fn tool(call_id: &str) -> (Seal, PartBody) {
        (
            Seal::None,
            PartBody::Tool(ToolPart::new(
                call_id,
                "read",
                json!({"path": "a.rs"}),
                ToolStatus::Running,
            )),
        )
    }

    #[test]
    fn numbers_count_from_the_checkpoint_and_continue_after_a_revert() {
        let mut transcript = Transcript::new(99);
        transcript.append(Role::User, None, vec![text("hi")], None, None, 1);
        let reasoning = (
            Seal::Signed,
            PartBody::Reasoning {
                text: Some("hmm".into()),
                text_bytes: Some(3),
            },
        );
        let entry = transcript.append(
            Role::Assistant,
            None,
            vec![reasoning, text("ok"), tool("c1")],
            None,
            None,
            2,
        );
        let tags: Vec<_> = entry.parts.iter().map(|part| part.tag).collect();
        assert_eq!(tags, [None, Some(101), Some(102)]);
        transcript.revert_to(2);
        let entry = transcript.append(Role::Assistant, None, vec![text("again")], None, None, 3);
        assert_eq!(entry.parts[0].tag, Some(101));
        assert_eq!(entry.ordinal, 2);
        assert_eq!(entry.mid, "msg00003");
    }

    #[test]
    fn a_tool_result_updates_the_newest_message_and_its_checksums() {
        let mut transcript = Transcript::new(0);
        transcript.append(Role::Assistant, None, vec![tool("c1")], None, None, 1);
        let before = transcript.entries()[0].clone();
        transcript
            .complete_tool(
                "c1",
                ToolStatus::Completed,
                "fn main() {}".into(),
                vec![],
                vec![],
            )
            .unwrap();
        let after = &transcript.entries()[0];
        assert_eq!(after.parts[0].tag, before.parts[0].tag);
        assert_ne!(after.parts[0].digest, before.parts[0].digest);
        assert_ne!(after.digest, before.digest);
        assert!(transcript
            .complete_tool("c1", ToolStatus::Completed, "again".into(), vec![], vec![])
            .is_err());
    }

    #[test]
    fn reads_page_by_size_and_compact_reads_drop_output_text() {
        let mut transcript = Transcript::new(0);
        for index in 0..5 {
            transcript.append(
                Role::User,
                None,
                vec![text(&"x".repeat(100))],
                None,
                None,
                index,
            );
        }
        let (page, next) = transcript
            .read(
                &Select::After {
                    after_ordinal: None,
                    limit: None,
                },
                Detail::Full,
                Some(700),
            )
            .unwrap();
        assert!(page.len() < 5 && !page.is_empty());
        assert_eq!(next, Some(page.last().unwrap().ordinal));

        transcript.append(Role::Assistant, None, vec![tool("c1")], None, None, 9);
        transcript
            .complete_tool(
                "c1",
                ToolStatus::Completed,
                "big output".into(),
                vec![],
                vec![],
            )
            .unwrap();
        let (page, _) = transcript
            .read(&Select::Tags { tags: vec![6] }, Detail::Compact, None)
            .unwrap();
        let PartBody::Tool(tool) = &page[0].parts[0].body else {
            panic!()
        };
        assert_eq!(
            (tool.output.as_deref(), tool.output_bytes),
            (None, Some(10))
        );
        assert_eq!(
            page[0].parts[0].digest,
            transcript.entries()[5].parts[0].digest
        );
    }
}
