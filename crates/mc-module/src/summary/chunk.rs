//! The text the summarizer reads: the runner's messages as numbered lines,
//! in the format the TypeScript plugin's chunk reader produces.
//!
//! A message's number is the runner's ordinal, which counts from 1. Consecutive messages
//! of the same role merge into one line: `[3-5] A: first / second`. An
//! assistant message with neither text nor words sent through a tool shows its calls instead
//! (`TC: read(src/a.rs)`), and such a line counts as tool-only, a range the
//! summarizer may skip. Reasoning is never shown.
//!
//! A whole `<system-reminder>` message whose body starts with `Inbox:`
//! becomes source-labelled relay lines, never user lines.
//! Other reminders, notices and directives keep their message ordinals but stay hidden, except
//! a user's reply to an explicit ask for a decision, which carries that decision.

mod relayed_wake;
#[cfg(test)]
mod spoken_samples_tests;

use std::sync::OnceLock;

use cortexkit_role_compaction::part::{Part, PartBody, ToolPart, ToolStatus};
use cortexkit_role_compaction::read::{Entry, Role};
use regex::Regex;
use serde_json::Value;

use super::validate::{ChunkLine, HistorianChunk, MessageRange};
use crate::js_text::{truncate_arg, truncate_units};
use crate::spoken::{self, Format};

pub(super) const MAX_COMMITS_PER_BLOCK: usize = 5;
const SYSTEM_DIRECTIVE_PREFIX: &str = "[SYSTEM DIRECTIVE: MAGIC-CONTEXT";

/// What the summarizer is sent, and what its reply is checked against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// `Messages A-B:` followed by the lines.
    pub input: String,
    pub validation: HistorianChunk,
    pub token_estimate: u64,
    /// Messages past the chunk were left out to stay within the budget.
    pub has_more: bool,
    /// Stretches of work that ended in commits: an assistant line with
    /// commit hashes that follows a line of another role, or opens the chunk
    /// (`read-session-chunk.ts`, `commitClusters`).
    pub commit_clusters: u64,
    /// Messages the chunk's lines cover, noise included.
    pub messages: usize,
    /// Each printed line, in order: what a fact's anchor may cite.
    pub printed_blocks: Vec<PrintedBlock>,
    /// At least one line is a message the person sent while the agent was
    /// still working, verified by the runner's frame around it (an entry's
    /// host-frame facts), and is marked as such for the summarizer.
    pub(super) marks_mid_turn: bool,
}

/// A printed block of the chunk. A host-framed entry can print several lines
/// under the same stored ordinal, but they are admitted as one block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintedBlock {
    /// `U`, `A`, or `R` for source-labelled relays, never user evidence.
    pub role: String,
    pub start: u64,
    pub end: u64,
    /// The line's message texts, in order.
    pub parts: Vec<String>,
    /// The byte offset in [`Chunk::input`] where the line ends, so a cut of the
    /// input shows which lines the summarizer saw whole.
    pub text_end: usize,
}

/// How messages become lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lines {
    /// Consecutive messages of one role share a line, and assistant text is
    /// compacted: the ordinary summarizer's chunk.
    Merged,
    /// Every message is a line of its own, and its text is kept as written,
    /// commit hashes in place: the two-pass historian's first turn, whose
    /// facts cite lines as evidence (`singleMessageLines` in the plugin's
    /// `read-session-chunk.ts`).
    PerMessage,
}

struct Block {
    role: char,
    start: u64,
    end: u64,
    parts: Vec<String>,
    lines: Vec<ChunkLine>,
    commit_hashes: Vec<String>,
    tool_only: bool,
    frame_lines: Vec<FrameLine>,
}

struct FrameLine {
    role: char,
    text: String,
    mid_turn: bool,
}

impl Block {
    fn header(&self) -> String {
        self.header_with(&self.commit_hashes)
    }

    /// The line's `[N-M] A:` prefix, listing `commit_hashes` as its commits.
    fn header_with(&self, commit_hashes: &[String]) -> String {
        let range = if self.start == self.end {
            format!("[{}]", self.start)
        } else {
            format!("[{}-{}]", self.start, self.end)
        };
        let commits = if commit_hashes.is_empty() {
            String::new()
        } else {
            format!(" commits: {}", commit_hashes.join(", "))
        };
        format!("{range} {}:{commits} ", self.role)
    }

    fn format(&self, historian: bool) -> String {
        if self.role == 'R' {
            return self
                .parts
                .iter()
                .map(|part| format!("[{}] {part}", self.end))
                .collect::<Vec<_>>()
                .join("\n");
        }
        if !self.frame_lines.is_empty() {
            return self
                .frame_lines
                .iter()
                .map(|line| match line.role {
                    'R' => format!("[{}] {}", self.end, line.text),
                    _ if historian && line.mid_turn => {
                        format!("[{}] U (mid-turn): {}", self.end, line.text)
                    }
                    _ => format!("[{}] U: {}", self.end, line.text),
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
        format!("{}{}", self.header(), self.parts.join(" / "))
    }
}

/// Build the chunk from `entries` (in full detail, oldest first), stopping
/// before a line would take the text past `token_budget` tokens. The first
/// line is always taken, so a chunk is never empty while messages remain.
/// Returns `None` when the entries hold nothing to summarize.
pub fn build(
    entries: &[Entry],
    token_budget: u64,
    counter: crate::count::Counter,
) -> Option<Chunk> {
    build_with(entries, token_budget, Lines::Merged, counter)
}

/// [`build`], with lines formed as `mode` says.
pub fn build_with(
    entries: &[Entry],
    token_budget: u64,
    mode: Lines,
    counter: crate::count::Counter,
) -> Option<Chunk> {
    let build = |entries| build_counted(entries, token_budget, mode, |_, text| counter.count(text));
    let chunk = build(entries)?;
    if mode != Lines::PerMessage || counter.count(&chunk.input) <= token_budget {
        return Some(chunk);
    }
    // Tokenizing each block separately does not count the header or the
    // joins. Keep the original bytes when they fit; otherwise select a
    // whole-block prefix against the actual joined input and header.
    let header_end = chunk.input.split_once("\n\n")?.0.len() + 2;
    let start = chunk.validation.start_index;
    let mut lo = 1;
    let mut hi = chunk.printed_blocks.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let block = &chunk.printed_blocks[mid - 1];
        let end = block.end;
        let body = &chunk.input[header_end..block.text_end];
        if counter.count(&format!("Messages {start}-{end}:\n\n{body}")) <= token_budget {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let end = chunk.printed_blocks[lo - 1].end;
    if end == chunk.validation.end_index {
        // A single oversized first line still makes progress. The caller
        // truncates only that line, never a later advertised message.
        return Some(chunk);
    }
    let mut prefix = build(&entries[..entries.partition_point(|entry| entry.ordinal <= end)])?;
    prefix.has_more = true;
    Some(prefix)
}

/// The newest lines of a transcript, as [`build`] prints them, for a reader
/// that wants to know what the session has been doing lately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Newest {
    /// The lines, oldest first, joined as the chunk joins them, without the
    /// chunk's `Messages A-B:` heading.
    pub text: String,
    /// The first and last message the lines cover.
    pub from: u64,
    pub through: u64,
    /// `text` counted with the caller's counter.
    pub tokens: u64,
    /// The newest line alone was over the budget, so `text` holds only that
    /// line's header, `… ` and the end of its text.
    pub cut: bool,
}

/// What [`newest`] keeps of each line it printed.
struct LineFacts {
    tokens: u64,
    /// The line's length in bytes.
    len: usize,
    /// The prefix the line starts with: `[N-M] A: commits: … ` for a
    /// person's or the model's line, `[N] ` for a relay.
    header: String,
    /// The same prefix without its commit list.
    short_header: String,
}

/// The newest lines of `entries` (oldest first, as the index holds them),
/// as [`build`] prints them: counted back from the newest message, a line
/// at a time, until the next older line would take the text past
/// `token_budget` by `counter`'s count. Older lines are whole or left out.
/// The newest line is always there; when it alone is over the budget, only
/// its header and the last part of its text that fits are kept, with `… `
/// between them, and its commit list is dropped when the full header leaves
/// no room. Returns `None` when the entries hold no line.
///
/// Only the newest messages are printed: the lines are built forward over a
/// window at the end of the entries, which grows until it holds every line
/// the budget takes.
pub fn newest(
    entries: &[Entry],
    token_budget: u64,
    counter: crate::count::Counter,
) -> Option<Newest> {
    let separator = counter.count("\n");
    let mut window = 64usize;
    loop {
        let from = entries.len().saturating_sub(window);
        let whole = from == 0;
        let mut facts: Vec<LineFacts> = Vec::new();
        let chunk = build_counted(&entries[from..], u64::MAX, Lines::Merged, |block, text| {
            let tokens = counter.count(text);
            let (header, short_header) = if block.role == 'R'
                || block
                    .frame_lines
                    .first()
                    .is_some_and(|line| line.role == 'R')
            {
                let header = format!("[{}] ", block.end);
                (header.clone(), header)
            } else {
                (block.header(), block.header_with(&[]))
            };
            facts.push(LineFacts {
                tokens,
                len: text.len(),
                header,
                short_header,
            });
            tokens
        });
        // A window that starts inside the transcript may start inside a line
        // too, so its oldest line may lack its first messages: it is never
        // taken, and the window grows when the lines after it all fit.
        let first = usize::from(!whole);
        let Some(chunk) = chunk.filter(|chunk| chunk.printed_blocks.len() > first) else {
            if whole {
                return None;
            }
            window = window.saturating_mul(4);
            continue;
        };
        let blocks = &chunk.printed_blocks;
        let last = blocks.len() - 1;
        let start_of = |line: usize| blocks[line].text_end - facts[line].len;
        let count_from = |line: usize| counter.count(&chunk.input[start_of(line)..]);
        // Pick the oldest line from the lines' own counts and the separators
        // between them, then settle it with the count of the joined text,
        // which can differ by a few tokens.
        let mut oldest = last;
        let mut estimate = facts[last].tokens;
        while oldest > first {
            let older = estimate + separator + facts[oldest - 1].tokens;
            if older > token_budget {
                break;
            }
            estimate = older;
            oldest -= 1;
        }
        let mut tokens = count_from(oldest);
        if tokens > token_budget {
            while tokens > token_budget && oldest < last {
                oldest += 1;
                tokens = count_from(oldest);
            }
        } else {
            while oldest > first {
                let older = count_from(oldest - 1);
                if older > token_budget {
                    break;
                }
                oldest -= 1;
                tokens = older;
            }
            if oldest == first && !whole {
                window = window.saturating_mul(4);
                continue;
            }
        }
        let line = &chunk.input[start_of(oldest)..];
        if tokens <= token_budget {
            return Some(Newest {
                text: line.to_owned(),
                from: blocks[oldest].start,
                through: blocks[last].end,
                tokens,
                cut: false,
            });
        }
        let (text, tokens) = cut_line(line, &facts[last], token_budget, counter);
        return Some(Newest {
            text,
            from: blocks[last].start,
            through: blocks[last].end,
            tokens,
            cut: true,
        });
    }
}

/// `line` cut to its header, `… ` and the longest end of its text that
/// fits `token_budget`, with the text's count. The header keeps its commit
/// list only when the full header and `… ` fit by themselves.
fn cut_line(
    line: &str,
    facts: &LineFacts,
    token_budget: u64,
    counter: crate::count::Counter,
) -> (String, u64) {
    debug_assert!(line.starts_with(&facts.header));
    let body = &line[facts.header.len()..];
    let mut prefix = format!("{}… ", facts.header);
    if counter.count(&prefix) > token_budget {
        prefix = format!("{}… ", facts.short_header);
    }
    // Where each character starts, plus the end: a cut keeps `body[at..]`.
    let bounds: Vec<usize> = body
        .char_indices()
        .map(|(at, _)| at)
        .chain(std::iter::once(body.len()))
        .collect();
    let fits = |index: usize| {
        counter.count(&format!("{prefix}{}", &body[bounds[index]..])) <= token_budget
    };
    // Search the last few characters a token first, and a longer stretch
    // only when all of those fit.
    let end = bounds.len() - 1;
    let mut span = (token_budget as usize).saturating_mul(4).max(1);
    let keep = loop {
        let low = end.saturating_sub(span);
        // The longest end that fits starts in `low..=high`; an empty end
        // counts as fitting, so the header is never dropped.
        let (mut lo, mut high) = (low, end);
        while lo < high {
            let mid = lo + (high - lo) / 2;
            if fits(mid) {
                high = mid;
            } else {
                lo = mid + 1;
            }
        }
        if high > low || low == 0 {
            break high;
        }
        span = span.saturating_mul(4);
    };
    let text = format!("{prefix}{}", &body[bounds[keep]..]);
    let tokens = counter.count(&text);
    (text, tokens)
}

/// The trigger revisits held history on notices. For models with an exact
/// tokenizer, message counts are cached by digest, attribution and tokenizer
/// family, so a growing assistant turn never re-tokenizes its old text.
/// Headers and separators are added separately: token merges at
/// message joins may differ slightly, which is sufficient for a trigger decision.
/// Estimated models retain their merged-line counts for compatibility.
#[derive(Clone, Default, Debug)]
pub struct CountCache {
    family: Option<Option<cortexkit_tokens::Family>>,
    counts: std::collections::HashMap<(u64, u64, Vec<String>), u64>,
    entry_counts: std::collections::HashMap<(u64, String), Option<u64>>,
    headers: std::collections::HashMap<String, u64>,
    separator: Option<u64>,
    recent_headers: std::collections::VecDeque<(String, u64)>,
    #[cfg(test)]
    pub misses: usize,
    #[cfg(test)]
    pub header_misses: usize,
}

impl CountCache {
    pub(super) fn set_family(&mut self, counter: crate::count::Counter) {
        if self.family != Some(counter.family()) {
            self.counts.clear();
            self.entry_counts.clear();
            self.headers.clear();
            self.separator = None;
            self.recent_headers.clear();
            self.family = Some(counter.family());
        }
    }
    pub(super) fn separator(&mut self, counter: crate::count::Counter) -> u64 {
        *self.separator.get_or_insert_with(|| counter.count(" / "))
    }
    pub fn build(
        &mut self,
        entries: &[Entry],
        budget: u64,
        counter: crate::count::Counter,
    ) -> Option<Chunk> {
        let _timing = crate::notice_cost_timing::span("trigger.count_cache");
        if self.family != Some(counter.family()) {
            self.counts.clear();
            self.entry_counts.clear();
            self.headers.clear();
            self.separator = None;
            self.family = Some(counter.family());
        }
        // Retain only the current scan's lines, so cuts and changing entries
        // cannot leave an ever-growing cache behind in a long session.
        let mut retained = std::collections::HashMap::new();
        let mut retained_entries = std::collections::HashMap::new();
        let mut retained_headers = std::collections::HashMap::new();
        let separator = counter
            .family()
            .map(|_| *self.separator.get_or_insert_with(|| counter.count(" / ")));
        let chunk = build_counted(entries, budget, Lines::Merged, |block, text| {
            let low = entries.partition_point(|entry| entry.ordinal < block.start);
            let high = entries.partition_point(|entry| entry.ordinal <= block.end);
            if let Some(separator) = separator.filter(|_| block.frame_lines.is_empty()) {
                let mut members = 0u64;
                let header = block.header();
                let mut tokens = self.headers.remove(&header).unwrap_or_else(|| {
                    #[cfg(test)]
                    {
                        self.header_misses += 1;
                    }
                    counter.count(&header)
                });
                retained_headers.insert(header, tokens);
                for entry in &entries[low..high] {
                    let key = (entry.ordinal, count_identity(entry));
                    let count = self.entry_counts.remove(&key).unwrap_or_else(|| {
                        render_entry(entry, false).map(|(_, parts, _, _)| {
                            #[cfg(test)]
                            {
                                self.misses += 1;
                            }
                            counter.count(&parts.join(" / "))
                        })
                    });
                    if let Some(count) = count {
                        tokens += count;
                        members += 1;
                    }
                    retained_entries.insert(key, count);
                }
                return tokens + members.saturating_sub(1) * separator;
            }
            let key = (
                block.start,
                block.end,
                entries[low..high].iter().map(count_identity).collect(),
            );
            let count = self.counts.remove(&key).unwrap_or_else(|| {
                #[cfg(test)]
                {
                    self.misses += 1;
                }
                counter.count(text)
            });
            retained.insert(key, count);
            count
        });
        self.counts = retained;
        self.entry_counts = retained_entries;
        self.headers = retained_headers;
        chunk
    }
}

pub(super) fn count_header(
    role: char,
    start: u64,
    end: u64,
    hashes: &[&str],
    counter: crate::count::Counter,
    counts: &mut CountCache,
) -> u64 {
    let block = Block {
        role,
        start,
        end,
        parts: Vec::new(),
        lines: Vec::new(),
        commit_hashes: hashes.iter().map(|hash| (*hash).to_owned()).collect(),
        tool_only: false,
        frame_lines: Vec::new(),
    };
    let header = block.header();
    if let Some((_, count)) = counts
        .recent_headers
        .iter()
        .find(|(held, _)| held == &header)
    {
        return *count;
    }
    #[cfg(test)]
    {
        counts.header_misses += 1;
    }
    let count = counter.count(&header);
    if counts.recent_headers.len() == 8 {
        counts.recent_headers.pop_front();
    }
    counts.recent_headers.push_back((header, count));
    count
}

/// Speaker and host facts change summary text but are outside the wire digest.
/// Include them in the local token-count cache's identity to avoid stale counts.
fn count_identity(entry: &Entry) -> String {
    let mut identity = entry.digest.to_string();
    if let Some(agent) = &entry.speaks_for {
        identity.push_str(&serde_json::to_string(agent).expect("agent attribution serializes"));
    }
    if !entry.host_parts.is_empty() {
        identity.push_str(&serde_json::to_string(&entry.host_parts).expect("host facts serialize"));
    }
    if crate::neutral::has_verified_host_frames(entry) {
        identity
            .push_str(&serde_json::to_string(entry.host_frames()).expect("host frames serialize"));
    }
    identity
}

fn build_counted(
    entries: &[Entry],
    token_budget: u64,
    mode: Lines,
    mut count: impl FnMut(&Block, &str) -> u64,
) -> Option<Chunk> {
    let _timing = crate::notice_cost_timing::span("trigger.build_chunk");
    let per_message = mode == Lines::PerMessage;
    let mut lines: Vec<String> = Vec::new();
    let mut printed: Vec<(char, u64, u64, Vec<String>)> = Vec::new();
    let mut covered: Vec<ChunkLine> = Vec::new();
    let mut present = Vec::new();
    let mut tool_only: Vec<MessageRange> = Vec::new();
    let mut pending_noise: Vec<ChunkLine> = Vec::new();
    let mut current: Option<Block> = None;
    let mut total = 0;
    let mut stopped = false;
    let mut clusters = 0;
    let mut last_role: Option<char> = None;
    let mut marks_mid_turn = false;

    // Appends the current block to the chunk; false when it does not fit.
    let mut flush = |block: Block,
                     lines: &mut Vec<String>,
                     printed: &mut Vec<(char, u64, u64, Vec<String>)>,
                     covered: &mut Vec<ChunkLine>,
                     tool_only: &mut Vec<MessageRange>,
                     total: &mut u64,
                     clusters: &mut u64,
                     last_role: &mut Option<char>|
     -> bool {
        let text = block.format(per_message);
        let tokens = count(&block, &text);
        if *total + tokens > token_budget && *total > 0 {
            return false;
        }
        *total += tokens;
        if block.role == 'A' && !block.commit_hashes.is_empty() && *last_role != Some('A') {
            *clusters += 1;
        }
        *last_role = Some(block.role);
        marks_mid_turn |= per_message && block.frame_lines.iter().any(|line| line.mid_turn);
        lines.push(text);
        printed.push((block.role, block.start, block.end, block.parts.clone()));
        covered.extend(block.lines);
        if block.tool_only {
            match tool_only.last_mut() {
                Some(last) if last.end + 1 == block.start => last.end = block.end,
                _ => tool_only.push(MessageRange {
                    start: block.start,
                    end: block.end,
                }),
            }
        }
        true
    };

    for entry in entries {
        if crate::neutral::is_absent_from_request(entry) {
            continue;
        }
        // Ordinals count from 1, as standalone sessions number messages, so
        // a summary names messages by their ordinal.
        let number = entry.ordinal;
        let framed = render_frames(entry);
        let line = ChunkLine {
            ordinal: number,
            message_id: entry.mid.clone(),
            anchorable: true,
            mid_turn: framed.is_some(),
        };
        let rendered = match &framed {
            None => render_ordinary_entry(entry, per_message),
            Some(lines) if lines.is_empty() => None,
            Some(lines) => {
                let parts = lines
                    .iter()
                    .filter(|line| line.role == 'U')
                    .map(|line| line.text.clone())
                    .collect();
                Some(('U', parts, Vec::new(), true))
            }
        };
        let Some((role, mut parts, commits, narrative)) = rendered else {
            present.push(number);
            match current.as_mut().filter(|_| per_message) {
                // A line of its own keeps the hidden messages after it in
                // its range, as the plugin's reader does.
                Some(block) => {
                    block.end = number;
                    block.lines.push(line);
                }
                None => pending_noise.push(line),
            }
            continue;
        };
        present.push(number);
        if per_message && role != 'R' && framed.is_none() {
            // A message's text is one part, so evidence may quote across its
            // text parts as it reads on the line.
            parts = vec![parts.join(" / ")];
        }
        if let Some(block) = current
            .as_mut()
            .filter(|block| !per_message && framed.is_none() && role != 'R' && block.role == role)
        {
            block.end = number;
            block.parts.extend(parts);
            block.lines.append(&mut pending_noise);
            block.lines.push(line);
            for hash in commits {
                if block.commit_hashes.len() < MAX_COMMITS_PER_BLOCK
                    && !block.commit_hashes.contains(&hash)
                {
                    block.commit_hashes.push(hash);
                }
            }
            block.tool_only &= !narrative;
            continue;
        }
        if let Some(block) = current.take() {
            if !flush(
                block,
                &mut lines,
                &mut printed,
                &mut covered,
                &mut tool_only,
                &mut total,
                &mut clusters,
                &mut last_role,
            ) {
                stopped = true;
                break;
            }
        }
        let mut block_lines = std::mem::take(&mut pending_noise);
        let start = if role == 'R' || framed.is_some() {
            number
        } else {
            block_lines.first().map_or(number, |first| first.ordinal)
        };
        block_lines.push(line);
        current = Some(Block {
            role,
            start,
            end: number,
            parts,
            lines: block_lines,
            commit_hashes: commits,
            tool_only: !narrative,
            frame_lines: framed.unwrap_or_default(),
        });
        // A relay or frame names its own message, not the next same-role entry.
        if (role == 'R'
            || current
                .as_ref()
                .is_some_and(|block| !block.frame_lines.is_empty()))
            && !flush(
                current.take().expect("just opened standalone block"),
                &mut lines,
                &mut printed,
                &mut covered,
                &mut tool_only,
                &mut total,
                &mut clusters,
                &mut last_role,
            )
        {
            stopped = true;
            break;
        }
    }
    if let Some(block) = current.take() {
        if !flush(
            block,
            &mut lines,
            &mut printed,
            &mut covered,
            &mut tool_only,
            &mut total,
            &mut clusters,
            &mut last_role,
        ) {
            stopped = true;
        }
    }
    // Trailing noise is covered once a line before it was taken: it holds
    // nothing to summarize, and leaving it out would make the next chunk
    // start on it.
    if !stopped && !covered.is_empty() {
        covered.append(&mut pending_noise);
    }
    let first = covered.first()?;
    let last = covered.last()?;
    let (start, end) = (first.ordinal, last.ordinal);
    // Coverage keeps every ordinal, but host bookkeeping is not a conversation
    // message for the proactive summary threshold.
    let messages = covered.len()
        - entries
            .iter()
            .filter(|entry| {
                entry.ordinal >= start
                    && entry.ordinal <= end
                    && crate::neutral::is_host_only(entry)
            })
            .count();
    present.retain(|number| *number <= end);
    let text = lines.join("\n");
    let header = format!("Messages {start}-{end}:\n\n");
    let mut offset = header.len();
    let printed_blocks: Vec<PrintedBlock> = printed
        .into_iter()
        .zip(&lines)
        .enumerate()
        .map(|(index, ((role, start, end, parts), line))| {
            offset += line.len() + usize::from(index > 0);
            PrintedBlock {
                role: role.to_string(),
                start,
                end,
                parts,
                text_end: offset,
            }
        })
        .collect();
    let hidden_ordinals = hidden_ordinals(&present, &printed_blocks);
    Some(Chunk {
        input: format!("{header}{text}"),
        validation: HistorianChunk {
            start_index: start,
            end_index: end,
            lines: covered,
            present_ordinals: present,
            hidden_ordinals,
            tool_only_ranges: tool_only,
            completed_tool_arcs: Vec::new(),
        },
        token_estimate: total,
        has_more: stopped,
        commit_clusters: clusters,
        messages,
        printed_blocks,
        marks_mid_turn,
    })
}

fn hidden_ordinals(present: &[u64], printed: &[PrintedBlock]) -> Vec<u64> {
    // Both streams follow the transcript order. Once a block is behind an
    // ordinal, it cannot cover any later ordinal either.
    let mut blocks = printed.iter().peekable();
    present
        .iter()
        .copied()
        .filter(|ordinal| {
            while blocks.peek().is_some_and(|block| block.end < *ordinal) {
                blocks.next();
            }
            blocks.peek().is_none_or(|block| block.start > *ordinal)
        })
        .collect()
}

#[test]
fn historian_visibility_scaling() {
    for size in [1_000, 2_000, 4_000, 8_000] {
        let entries: Vec<_> = (1..=size)
            .map(|ordinal| {
                Entry::new(
                    ordinal,
                    ordinal.to_string(),
                    Role::User,
                    ordinal,
                    vec![cortexkit_role_compaction::part::Part::new(
                        "p",
                        PartBody::Text {
                            text: "word".into(),
                        },
                    )],
                )
            })
            .collect();
        let mut durations = [std::time::Duration::ZERO; 5];
        for elapsed in &mut durations {
            let started = std::time::Instant::now();
            let chunk = build_counted(&entries, u64::MAX, Lines::PerMessage, |_, _| 1).unwrap();
            *elapsed = started.elapsed();
            assert!(chunk.validation.hidden_ordinals.is_empty());
            assert_eq!(chunk.printed_blocks.len(), size as usize);
        }
        durations.sort_unstable();
        eprintln!("{size} messages: median {:?}", durations[2]);
    }
}

#[test]
fn historian_budget_keeps_every_advertised_line_whole() {
    let entries: Vec<_> = (1..=600)
        .map(|ordinal| {
            Entry::new(
                ordinal,
                format!("m{ordinal}"),
                if ordinal % 2 == 1 {
                    Role::User
                } else {
                    Role::Assistant
                },
                ordinal,
                vec![cortexkit_role_compaction::part::Part::new(
                    "p",
                    PartBody::Text {
                        text: "One more sentence about the test fixture and its findings. "
                            .repeat(4)
                            .into(),
                    },
                )],
            )
        })
        .collect();
    for model in [
        None,
        Some("anthropic/claude-opus-5-5"),
        Some("openai/gpt-5"),
    ] {
        let counter = crate::count::Counter::for_model(model);
        for budget in [8_000, 20_000] {
            let chunk = build_with(&entries, budget, Lines::PerMessage, counter).unwrap();
            assert!(chunk.has_more, "fixture must hit the cap for {model:?}");
            assert!(
                counter.count(&chunk.input) <= budget,
                "budget {budget} exceeded for {model:?}: {}",
                counter.count(&chunk.input)
            );
            assert_eq!(
                blocks_sent(&chunk, &chunk.input).len(),
                chunk.printed_blocks.len()
            );
            assert_eq!(
                chunk.printed_blocks.last().unwrap().end,
                chunk.validation.end_index
            );
        }
    }
}

/// The printed blocks of `chunk` whose whole line reached the summarizer in
/// `sent`, which may be [`Chunk::input`] cut to fit the model's window: a line
/// past the cut was not seen, so an anchor naming it can't be evidence
/// (`blocksSentToHistorian` in the plugin's `turn-one-publication.ts`).
pub fn blocks_sent<'a>(chunk: &'a Chunk, sent: &str) -> Vec<&'a PrintedBlock> {
    let common = chunk
        .input
        .bytes()
        .zip(sent.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    chunk
        .printed_blocks
        .iter()
        .filter(|block| block.text_end <= common)
        .collect()
}

/// One message's role letter, line parts, commit hashes and whether it
/// carries narrative (text rather than only tool calls). `None` for noise.
pub(super) fn render_entry(
    entry: &Entry,
    verbatim: bool,
) -> Option<(char, Vec<String>, Vec<String>, bool)> {
    match render_frames(entry) {
        None => render_ordinary_entry(entry, verbatim),
        Some(lines) => (!lines.is_empty()).then(|| {
            (
                'U',
                lines.into_iter().map(|line| line.text).collect(),
                Vec::new(),
                true,
            )
        }),
    }
}

/// Keep ordinary parts on their normal reading path in the gaps between
/// verified frames. Tool results and ordinary system text have no line.
fn render_frames(entry: &Entry) -> Option<Vec<FrameLine>> {
    let mut frames = crate::neutral::carried_host_frames(entry).peekable();
    frames.peek()?;
    let parts: Vec<_> = crate::neutral::carried_parts(entry).collect();
    let mut lines = Vec::new();
    let mut first = 0;
    for (i, part) in parts.iter().enumerate() {
        if !frames.peek().is_some_and(|(id, _)| *id == part.id) {
            continue;
        }
        render_ordinary_siblings(entry, &parts[first..i], &mut lines);
        first = i + 1;
        let (_, words) = frames.next().expect("peeked frame");
        let text = normalize(words);
        if !text.is_empty() {
            lines.push(FrameLine {
                role: 'U',
                text,
                mid_turn: true,
            });
        }
    }
    render_ordinary_siblings(entry, &parts[first..], &mut lines);
    Some(lines)
}

fn render_ordinary_siblings(entry: &Entry, parts: &[&Part], lines: &mut Vec<FrameLine>) {
    if entry.role != Role::User || parts.is_empty() {
        return;
    }
    if let Some((role, parts)) = render_user(
        entry,
        parts
            .iter()
            .copied()
            .filter(|part| crate::neutral::host_part(entry, part).is_none()),
    ) {
        let parts = if role == 'R' {
            parts
        } else {
            vec![parts.join(" / ")]
        };
        lines.extend(parts.into_iter().map(|text| FrameLine {
            role,
            text,
            mid_turn: false,
        }));
    }
}

fn render_ordinary_entry(
    entry: &Entry,
    verbatim: bool,
) -> Option<(char, Vec<String>, Vec<String>, bool)> {
    let _timing = crate::notice_cost_timing::span("trigger.render_entry");
    match entry.role {
        Role::User => render_user(entry, crate::neutral::carried_authored_parts(entry))
            .map(|(role, parts)| (role, parts, Vec::new(), true)),
        Role::Assistant => {
            let mut has_spoken = false;
            let mut texts: Vec<_> = crate::neutral::carried_authored_parts(entry)
                .filter_map(|part| match &part.body {
                    PartBody::Text { text } => Some((normalize(text), text.trim() == "sent")),
                    PartBody::Tool(tool) => {
                        let text = spoken::spoken_text(tool, Format::Transcript)?;
                        has_spoken = true;
                        Some((normalize(&text), false))
                    }
                    _ => None,
                })
                .filter(|(text, _)| !text.is_empty())
                .collect();
            // `sent` acknowledges delivery, but in a reply with other ordinary
            // prose and no spoken parts it can be part of what the agent wrote.
            if has_spoken || texts.iter().all(|(_, ack)| *ack) {
                texts.retain(|(_, ack)| !ack);
            }
            if texts.is_empty() {
                let calls: Vec<String> = crate::neutral::carried_authored_parts(entry)
                    .filter(|part| !crate::neutral::is_reduce_call(part))
                    .filter_map(|part| match &part.body {
                        PartBody::Tool(tool) => Some(call_line(tool)),
                        _ => None,
                    })
                    .collect();
                return (!calls.is_empty())
                    .then(|| ('A', vec![calls.join(" / ")], Vec::new(), false));
            }
            let joined = texts
                .into_iter()
                .map(|(text, _)| text)
                .collect::<Vec<_>>()
                .join(" / ");
            let (compacted, commits) = compact_text_for_summary(&joined);
            // Evidence keeps the hashes in place; the line's prefix still
            // lists them.
            let text = if verbatim { joined } else { compacted };
            Some(('A', vec![text], commits, true))
        }
        // A turn-scoped system entry carries module text, never the user's or
        // the model's words, so the summarizer leaves it out, as it does an
        // entry whose role ck-mc doesn't know.
        _ => None,
    }
}

/// A reminder's transcript lines, including an empty list for notices the
/// transcript omits. `None` leaves ordinary user text to the caller.
pub(crate) fn notice_lines(entry: &Entry) -> Option<Vec<String>> {
    if entry.role != Role::User || crate::neutral::has_verified_host_frames(entry) {
        return None;
    }
    let mut texts = crate::neutral::all_parts(entry).filter_map(|part| match &part.body {
        PartBody::Text { text } if !text.trim().is_empty() => Some(text.trim_start()),
        _ => None,
    });
    if !texts.next()?.starts_with("<system-reminder>") {
        return None;
    }
    Some(
        render_user(entry, crate::neutral::all_parts(entry))
            .map_or_else(Vec::new, |(_, lines)| lines),
    )
}

fn render_user<'a>(
    entry: &Entry,
    parts: impl Iterator<Item = &'a cortexkit_role_compaction::part::Part>,
) -> Option<(char, Vec<String>)> {
    let mut raw_texts: Vec<_> = parts
        .filter_map(|part| match &part.body {
            PartBody::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if let Some(last) = raw_texts.pop() {
        raw_texts.push(crate::pre_user::without_stored_hint(last));
    }
    let whole_text = raw_texts.join("\n");
    if is_relayed_wake(&whole_text) {
        let parts = relayed_wake::lines(&whole_text);
        return (!parts.is_empty()).then_some(('R', parts));
    }
    if let Some(agent) = &entry.speaks_for {
        let text = normalize(&whole_text);
        if text.is_empty() {
            return None;
        }
        // Keep carried words without treating them as the person's decision.
        let line = format!(
            "Message from {}: {text}",
            agent.name.as_deref().unwrap_or("another agent")
        );
        return Some(('R', vec![line.chars().take(1_500).collect()]));
    }
    // Unkept notices are not the person's words, but an answer notice can
    // still carry the person's decision.
    let mut parts: Vec<String> = if crate::neutral::is_unkept_notice(entry) {
        Vec::new()
    } else {
        raw_texts
            .iter()
            .map(|text| normalize(&clean_user_text(text)))
            .filter(|text| !text.is_empty() && !text.starts_with(SYSTEM_DIRECTIVE_PREFIX))
            .collect()
    };
    parts.extend(raw_texts.iter().flat_map(|text| ask_answer_lines(text)));
    (!parts.is_empty()).then_some(('U', parts))
}

/// The line of one call. The reader sees no tool output, so a call that failed,
/// was never run or never got its result says so; without that it reads as work
/// that was done.
fn call_line(tool: &ToolPart) -> String {
    let line = tool_summary(&tool.name, &tool.input.parse());
    match tool.status {
        ToolStatus::Error => format!("{line} (failed)"),
        ToolStatus::Denied => format!("{line} (refused)"),
        ToolStatus::Running => format!("{line} (no result)"),
        _ => line,
    }
}

/// `TC: name(key arg)`, or `TC: <description>` when the call states one. A
/// description can be one the host adds to every call (some add one to each
/// shell call), so it never hides the key argument: both show, as
/// `TC: <description> — <key arg>` ([`with_description`]).
fn tool_summary(name: &str, input: &Value) -> String {
    let key = ["filePath", "path", "pattern", "query"]
        .iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str).map(truncate_arg))
        .or_else(|| {
            ["symbol", "module", "action"]
                .iter()
                .find_map(|key| input.get(*key).and_then(Value::as_str).map(str::to_owned))
        })
        // A shell call's command, on one line: the summarizer never sees tool
        // output, so without it the call says nothing about the work.
        .or_else(|| command_arg(input));
    if let Some(description) = input
        .get("description")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        return format!("TC: {}", with_description(description, key));
    }
    match key {
        Some(key) => format!("TC: {name}({key})"),
        None => format!("TC: {name}"),
    }
}

/// A call's stated description followed by its key argument, as
/// `<description> — <key arg>`; the description alone when the call has no
/// key argument or the key argument repeats it. Every one-line rendering of a
/// tool call (the summarizer's lines, which plain `ctx_expand` shares, and
/// the verbose `ctx_expand` preview) joins the two this way.
pub(crate) fn with_description(description: &str, key: Option<String>) -> String {
    match key {
        Some(key) if key != description => format!("{description} — {key}"),
        _ => description.to_owned(),
    }
}

/// A shell call's command as a key argument: on one line, cut at
/// [`COMMAND_ARG_MAX_UNITS`]. `None` when the call has no command or a blank one.
pub(crate) fn command_arg(input: &Value) -> Option<String> {
    input
        .get("command")
        .and_then(Value::as_str)
        .map(|command| truncate_units(&normalize(command), COMMAND_ARG_MAX_UNITS))
        .filter(|command| !command.is_empty())
}

/// Longest command a `TC:` line keeps, in UTF-16 units like the plugin's
/// `extractKeyArg`. A shell command often opens with `cd <absolute path> &&`,
/// which alone can fill the 60 units other key arguments keep.
const COMMAND_ARG_MAX_UNITS: usize = 200;

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strip injected regions (reminder blocks, directives, and the
/// `<!-- OMO_INTERNAL_INITIATOR -->` comment oh-my-opencode adds to prompts
/// it sends itself) from a user's text. A message the user sent while the
/// agent ran, which older OpenCode wrapped in a reminder, is the user's own
/// words and stays ([`crate::injection::strip`]).
fn clean_user_text(text: &str) -> String {
    crate::injection::strip(text)
        .unwrap_or_else(|| text.trim().to_owned())
        .trim()
        .to_owned()
}

/// The summarizer's newest-prompt check uses this same envelope boundary.
/// `crate::injection::strip` removes through the first closing reminder tag,
/// so nested reminders can otherwise leave relay text looking like a user prompt.
pub(super) fn is_relayed_wake(text: &str) -> bool {
    relayed_wake::is_wake(text)
}

/// One `U (answered "<question>"): <answer>` line per answered parked
/// question in `text`, in order. The notice is matched exactly; anything
/// else stays out, so a changed template can cost the summarizer an answer
/// but never feed it reminder text.
fn ask_answer_lines(text: &str) -> Vec<String> {
    envelope_regex()
        .captures_iter(text)
        .filter_map(|capture| parse_ask_answer(capture.get(1).map_or("", |body| body.as_str())))
        .map(|(question, answer)| format!("U (answered \"{question}\"): {answer}"))
        .collect()
}

fn parse_ask_answer(body: &str) -> Option<(String, String)> {
    let body = body.replace("\r\n", "\n");
    let lines: Vec<&str> = body.split('\n').collect();
    let start = lines.iter().position(|line| !line.is_empty())?;
    let end = lines.iter().rposition(|line| !line.is_empty())?;
    let body = lines[start..=end].join("\n");
    if !answer_header_regex().is_match(&body) || body.contains("The user dismissed this question") {
        return None;
    }
    let framed = answer_trailer_regex().captures(&body)?;
    let content = framed.get(1).map_or("", |value| value.as_str());
    let (question, answer) = content
        .strip_prefix("The user answered your parked question ")
        .and_then(|rest| rest.split_once('.'))
        .and_then(|(ask_id, rest)| {
            (!ask_id.is_empty() && !ask_id.contains(' '))
                .then(|| rest.strip_prefix("\nQuestion: "))
                .flatten()
        })
        .or_else(|| content.strip_prefix("Question: "))
        .and_then(|rest| rest.split_once("\nAnswer: "))?;
    if question.trim().is_empty() || answer.trim().is_empty() {
        return None;
    }
    Some((question.to_owned(), answer.to_owned()))
}

/// Pull commit hashes out of assistant text that talks about committing,
/// merging or rebasing: they move to the line's `commits:` list and leave the
/// text.
fn compact_text_for_summary(text: &str) -> (String, Vec<String>) {
    let found: Vec<_> = if commit_verb_regex().is_match(text) {
        commit_hash_regex()
            .captures_iter(text)
            .map(|capture| (capture.get(0).unwrap(), capture.get(1).unwrap()))
            .filter(|(whole, hash)| {
                names_a_commit(hash.as_str(), &text[..whole.start()], &text[whole.end()..])
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut hashes = Vec::new();
    for (_, hash) in &found {
        let hash = hash.as_str().to_lowercase();
        if hashes.len() < MAX_COMMITS_PER_BLOCK && !hashes.contains(&hash) {
            hashes.push(hash);
        }
    }
    if hashes.is_empty() {
        return (text.to_owned(), hashes);
    }
    let mut stripped = String::with_capacity(text.len());
    let mut rest = 0;
    for (whole, _) in &found {
        stripped.push_str(&text[rest..whole.start()]);
        rest = whole.end();
    }
    stripped.push_str(&text[rest..]);
    for (pattern, replacement) in [
        (r"\(\s*\)", ""),
        (r"\s+,", ","),
        (r",\s*,+", ", "),
        (r"\s{2,}", " "),
        (r"\s+([,.;:])", "$1"),
    ] {
        stripped = Regex::new(pattern)
            .unwrap()
            .replace_all(&stripped, replacement)
            .into_owned();
    }
    let stripped = stripped.trim();
    let text = if stripped.is_empty() {
        text.to_owned()
    } else {
        stripped.to_owned()
    };
    (text, hashes)
}

/// Whether a hash-like word is a commit, going by the text around it. Hex in
/// the name of a file, a branch or an id is part of that name, and a word
/// without a letter is a number. Only ASCII letters join: Chinese and Japanese
/// put no space between a word and the hash after it.
fn names_a_commit(hash: &str, before: &str, after: &str) -> bool {
    let joins = |next: char| next.is_ascii_alphanumeric() || "_-/\\@#".contains(next);
    let mut following = after.chars();
    let joined_after = match following.next() {
        // A full stop ends a sentence unless a name or a range goes on.
        Some('.') => following
            .next()
            .is_some_and(|next| next == '.' || joins(next)),
        Some(next) => joins(next),
        None => false,
    };
    let joined_before = before
        .chars()
        .next_back()
        .is_some_and(|last| last == '.' || joins(last));
    !joined_before && !joined_after && hash.bytes().any(|byte| byte.is_ascii_alphabetic())
}

fn envelope_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<system-reminder>([\s\S]*?)</system-reminder>").unwrap())
}

fn answer_header_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^Inbox [^\n]* notice from user via user_answer \(user_answer\)").unwrap()
    })
}

fn answer_trailer_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\n([\s\S]*?)\nThis ask is now closed; no dismiss is needed\. Continue accordingly\.$",
        )
        .unwrap()
    })
}

/// ASCII word boundaries and case folding, as JavaScript's `\b` and `/i`
/// without the `u` flag in the TypeScript twin.
fn commit_hash_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i-u)`?\b([0-9a-f]{7,12})\b`?").unwrap())
}

fn commit_verb_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i-u)\b(?:commit(?:ted|ting|s)?|cherry-?pick(?:ed|ing|s)?|merge[ds]?|merging|rebas(?:e|ed|es|ing))\b")
            .unwrap()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_role_compaction::read::NoticeOrigin;
    use serde_json::json;

    fn entry(ordinal: u64, role: Role, notice: bool, parts: Vec<PartBody>) -> Entry {
        let parts: Vec<Part> = parts
            .into_iter()
            .enumerate()
            .map(|(index, body)| Part::new(format!("p{ordinal}.{index}"), body))
            .collect();
        let entry = Entry::new(ordinal, format!("m{ordinal}"), role, 0, parts);
        if notice {
            entry.with_notice(NoticeOrigin::new("prefrontal"))
        } else {
            entry
        }
    }

    fn text(text: &str) -> PartBody {
        PartBody::Text { text: text.into() }
    }

    fn call(name: &str, input: Value) -> PartBody {
        PartBody::Tool(ToolPart::new(name, name, input, ToolStatus::Completed))
    }

    #[test]
    fn person_facing_say_is_narrative_even_without_a_result_or_if_refused() {
        let no_result = ToolPart::new(
            "pending",
            "say",
            json!({"text":"I'll check."}),
            ToolStatus::Running,
        );
        let refused = ToolPart::new(
            "refused",
            "say",
            json!({"text":"I'll check."}),
            ToolStatus::Denied,
        )
        .with_output("You are not allowed to speak here. Nothing was sent.");
        for tool in [no_result, refused] {
            let assistant = entry(1, Role::Assistant, false, vec![PartBody::Tool(tool)]);
            let chunk = build(
                std::slice::from_ref(&assistant),
                10_000,
                crate::count::Counter::for_model(None),
            )
            .unwrap();
            assert_eq!(chunk.input, "Messages 1-1:\n\n[1] A: I'll check.");
            assert!(render_entry(&assistant, false).unwrap().3);
        }
    }

    #[test]
    fn a_call_that_did_not_succeed_says_so() {
        let calls = [
            ("done", ToolStatus::Completed),
            ("broken", ToolStatus::Error),
            ("denied", ToolStatus::Denied),
            ("open", ToolStatus::Running),
        ]
        .map(|(id, status)| {
            PartBody::Tool(ToolPart::new(id, "bash", json!({"command": id}), status))
        });
        let assistant = entry(1, Role::Assistant, false, calls.into());
        assert_eq!(
            render_entry(&assistant, false).unwrap().1,
            ["TC: bash(done) / TC: bash(broken) (failed) / TC: bash(denied) (refused) / TC: bash(open) (no result)"]
        );
    }

    #[test]
    fn person_facing_say_preserves_part_order_and_formats_reply_and_media() {
        let quote = "x".repeat(61);
        let path = "p".repeat(61);
        let assistant = entry(
            1,
            Role::Assistant,
            false,
            vec![
                text("Before."),
                call("read", json!({"path":"not narrative"})),
                call(
                    "MCP_Say",
                    json!({"text":"Here\n is the fix.","reply_to":17,
                "quote":quote,"media":[{"path":path,"url":"ignored"},{"url":"https://example.test"},
                    {"artifact_id":"artifact-2"},{"id":"diff-3"},"README.md",{"other":"ignored"}],
                "level":"urgent","key":"build","done":true}),
                ),
                text(" sent \n"),
                text("After."),
                call("say", json!({"text":"Another answer.","reply_to":18})),
            ],
        );
        assert_eq!(render_entry(&assistant, false), Some(('A', vec![format!(
            "Before. / (to §17§ \"{}…\") Here is the fix. [media: {}…, https://example.test, artifact-2, diff-3, README.md] / After. / (to §18§) Another answer.",
            "x".repeat(60), "p".repeat(60)
        )], vec![], true)));
    }

    #[test]
    fn person_facing_sent_without_any_other_words_prints_nothing() {
        let assistant = |parts| entry(1, Role::Assistant, false, parts);
        assert_eq!(
            render_entry(&assistant(vec![text(" sent \n"), text(" ")]), false),
            None
        );
        assert_eq!(
            render_entry(
                &assistant(vec![text("sent"), text("The parcel arrived.")]),
                false
            ),
            Some(('A', vec!["sent / The parcel arrived.".into()], vec![], true))
        );
    }

    #[test]
    fn only_a_hash_that_stands_alone_beside_a_commit_word_is_a_commit() {
        let compact = |text: &str| {
            let (text, hashes) = compact_text_for_summary(text);
            (text, hashes.join(" "))
        };
        for (text, expected, hashes) in [
            (
                "Opened scratch/run-1a2b3c4/report.txt and committed 7654abc.",
                "Opened scratch/run-1a2b3c4/report.txt and committed.",
                "7654abc",
            ),
            (
                "Merged (7654abc), `8765BCD` and 7654abc: done",
                "Merged, and: done",
                "7654abc 8765bcd",
            ),
            ("已 commit 为7654abc。", "已 commit 为。", "7654abc"),
            (
                "Moved 1234567 rows on 20261224, committed abc1234",
                "Moved 1234567 rows on 20261224, committed",
                "abc1234",
            ),
        ] {
            assert_eq!(compact(text), (expected.to_owned(), hashes.to_owned()));
        }
        for unchanged in [
            // Without a commit word a bare hash is just a word.
            "The value is abc1234.",
            "Committed 7654abc..8765bcd to master",
            "Committed logs/1a2b3c4 and 1a2b3c4/logs",
            "Committed 1a2b3c4.log and run.1a2b3c4",
            "Committed as fix-1a2b3c4 and 1a2b3c4-fix",
            "Committed ses_1a2b3c4 and 1a2b3c4_ses",
            "Committed repo@1a2b3c4 and 1a2b3c4@home",
            "Committed the color #1a2b3c4d",
            "Committed C:\\1a2b3c4 and 1a2b3c4\\logs",
        ] {
            assert_eq!(compact(unchanged), (unchanged.to_owned(), String::new()));
        }
    }

    #[test]
    fn person_facing_notify_only_speaks_on_send_and_compacts_commit_hashes() {
        let assistant = |part| entry(1, Role::Assistant, false, vec![part]);
        let sent = assistant(call(
            "notify",
            json!({"action":"send","title":"Patch ready",
            "body":"Committed 1a2b3c4.","severity":"urgent","key":"patch"}),
        ));
        assert_eq!(
            render_entry(&sent, false),
            Some((
                'A',
                vec!["Patch ready Committed.".into()],
                vec!["1a2b3c4".into()],
                true
            ))
        );
        assert_eq!(
            render_entry(&sent, true).unwrap().1,
            ["Patch ready Committed 1a2b3c4."]
        );
        for (name, action, expected) in [
            ("notify", "list", "TC: notify(list)"),
            ("notify", "resolve", "TC: notify(resolve)"),
            ("provider_notify", "send", "TC: provider_notify(send)"),
        ] {
            let ordinary = assistant(call(
                name,
                json!({"action":action,"title":"Not dialogue","resolution":"Closed"}),
            ));
            assert_eq!(
                render_entry(&ordinary, false),
                Some(('A', vec![expected.into()], vec![], false))
            );
        }
    }

    #[test]
    fn kept_notice_reaches_historian_as_the_persons_words() {
        let words = entry(2, Role::User, false, vec![text("Use the stable API.")]);
        let notice = NoticeOrigin::new("core");
        let input = |middle: Entry| {
            build(
                &[
                    entry(1, Role::User, false, vec![text("Fix the bug.")]),
                    middle,
                    entry(3, Role::Assistant, false, vec![text("Done.")]),
                ],
                10_000,
                crate::count::Counter::for_model(None),
            )
            .unwrap()
            .input
        };
        let unkept = words.clone().with_notice(notice.clone());
        assert_eq!(
            input(unkept),
            "Messages 1-3:\n\n[1] U: Fix the bug.\n[2-3] A: Done."
        );
        let kept = words.clone().with_notice(notice.with_keep(true));
        assert_eq!(input(kept.clone()), input(words));
        assert!(super::super::trigger::is_meaningful_user(&kept));
    }

    #[test]
    fn speaks_for_backfill_refreshes_scan_counts_without_a_digest_change() {
        for model in [None, Some("anthropic/claude-opus-5-5")] {
            let counter = crate::count::Counter::for_model(model);
            assert_eq!(counter.family().is_some(), model.is_some());
            let mut cache = CountCache::default();
            let mut relay = entry(1, Role::User, false, vec![text("Read the retry contract.")]);
            let digest = relay.digest.clone();
            cache
                .build(std::slice::from_ref(&relay), 10_000, counter)
                .unwrap();
            let misses = cache.misses;
            relay.speaks_for = Some(
                serde_json::from_value(json!({"agent_id":"lead-agent", "name":"Alfonso"})).unwrap(),
            );
            let actual = cache
                .build(std::slice::from_ref(&relay), 10_000, counter)
                .unwrap();
            assert_eq!(relay.digest, digest);
            assert_eq!(cache.misses, misses + 1);
            let fresh = CountCache::default()
                .build(std::slice::from_ref(&relay), 10_000, counter)
                .unwrap();
            assert_eq!(actual, fresh);
        }
    }

    #[test]
    fn speaks_for_vectors_label_one_bounded_line_never_user_evidence() {
        let vectors: Value =
            serde_json::from_str(include_str!("../../testdata/agent-relays.json")).unwrap();
        for vector in vectors.as_array().unwrap() {
            for notice in [false, true] {
                let mut relay = entry(
                    1,
                    Role::User,
                    notice,
                    vec![text(vector["text"].as_str().unwrap())],
                );
                relay.speaks_for =
                    Some(serde_json::from_value(vector["speaks_for"].clone()).unwrap());
                for mode in [Lines::Merged, Lines::PerMessage] {
                    let chunk = build_with(
                        std::slice::from_ref(&relay),
                        100_000,
                        mode,
                        crate::count::Counter::for_model(None),
                    )
                    .unwrap();
                    assert_eq!(
                        chunk.input,
                        format!("Messages 1-1:\n\n[1] {}", vector["line"].as_str().unwrap()),
                        "{}",
                        vector["name"]
                    );
                    assert!(!chunk.input.contains("U:"));
                }
            }
        }
        let mut long = entry(1, Role::User, false, vec![text(&"é".repeat(2_000))]);
        long.speaks_for = Some(serde_json::from_value(json!({"agent_id":"lead-agent"})).unwrap());
        let (role, lines, _, _) = render_entry(&long, true).unwrap();
        assert_eq!(role, 'R');
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].chars().count(), 1_500);
    }

    #[test]
    fn relayed_wake_vectors_retain_attribution_without_creating_user_evidence() {
        let vectors: Value =
            serde_json::from_str(include_str!("../../testdata/relayed-wakes.json")).unwrap();
        let expand = |value: &str| {
            let mut value = value.to_owned();
            for (key, replacement) in vectors["replacements"].as_object().unwrap() {
                value = value.replace(
                    &format!("{{{{{key}}}}}"),
                    &replacement["text"]
                        .as_str()
                        .unwrap()
                        .repeat(replacement["count"].as_u64().unwrap() as usize),
                );
            }
            value
        };
        for vector in vectors["cases"].as_array().unwrap() {
            let raw = expand(vector["text"].as_str().unwrap());
            let expected: Vec<String> = vector["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|line| expand(line.as_str().unwrap()))
                .collect();
            assert_eq!(relayed_wake::lines(&raw), expected, "{}", vector["name"]);
            for notice in [false, true] {
                if notice && vector["userText"].is_string() {
                    continue;
                }
                for mode in [Lines::Merged, Lines::PerMessage] {
                    let wake = entry(1, Role::User, notice, vec![text(&raw)]);
                    let chunk = build_with(
                        std::slice::from_ref(&wake),
                        100_000,
                        mode,
                        crate::count::Counter::for_model(None),
                    );
                    if let Some(user_text) = vector["userText"].as_str() {
                        assert_eq!(
                            chunk.unwrap().input,
                            format!("Messages 1-1:\n\n[1] U: {user_text}")
                        );
                    } else {
                        assert!(!super::super::trigger::is_meaningful_user(&wake));
                        let mut attributed = wake.clone();
                        attributed.speaks_for = Some(
                            serde_json::from_value(json!({"agent_id":"peer", "name":"Mason"}))
                                .unwrap(),
                        );
                        if is_relayed_wake(&raw) {
                            assert_eq!(
                                render_entry(&attributed, false),
                                render_entry(&wake, false)
                            );
                        }
                        if expected.is_empty() {
                            assert!(chunk.is_none(), "{}", vector["name"]);
                        } else {
                            let chunk = chunk.unwrap();
                            assert_eq!(
                                chunk.input,
                                format!(
                                    "Messages 1-1:\n\n{}",
                                    expected
                                        .iter()
                                        .map(|line| format!("[1] {line}"))
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                )
                            );
                            assert!(chunk.printed_blocks.iter().all(|block| block.role == "R"));
                            assert!(chunk.validation.tool_only_ranges.is_empty());
                        }
                    }
                    if expected.is_empty() {
                        continue;
                    }
                    let followed = build_with(
                        &[
                            wake,
                            entry(
                                2,
                                Role::User,
                                false,
                                vec![text("The real user's decision.")],
                            ),
                        ],
                        100_000,
                        mode,
                        crate::count::Counter::for_model(None),
                    )
                    .unwrap();
                    assert!(followed
                        .input
                        .ends_with("\n[2] U: The real user's decision."));
                    assert_eq!(
                        followed
                            .printed_blocks
                            .iter()
                            .filter(|block| block.role == "U")
                            .flat_map(|block| &block.parts)
                            .collect::<Vec<_>>(),
                        vec!["The real user's decision."]
                    );
                    let surrounded = build_with(
                        &[
                            entry(1, Role::System, false, vec![text("hidden before")]),
                            entry(2, Role::User, notice, vec![text(&raw)]),
                            entry(3, Role::System, false, vec![text("hidden after")]),
                        ],
                        100_000,
                        mode,
                        crate::count::Counter::for_model(None),
                    )
                    .unwrap();
                    assert_eq!(
                        surrounded.input,
                        format!(
                            "Messages 1-3:\n\n{}",
                            expected
                                .iter()
                                .map(|line| format!("[2] {line}"))
                                .collect::<Vec<_>>()
                                .join("\n")
                        )
                    );
                    assert_eq!(
                        (
                            surrounded.printed_blocks[0].start,
                            surrounded.printed_blocks[0].end
                        ),
                        (2, 2)
                    );
                    assert_eq!(surrounded.messages, 3);
                }
            }
        }
    }

    /// A message the user sent while the agent ran, which older OpenCode
    /// wrapped in a reminder, reaches the summarizer; a plain reminder does
    /// not.
    #[test]
    fn the_users_wrapped_message_reaches_the_summarizer() {
        let wrapped = "<system-reminder>\nThe user sent the following message:\nDo not deploy to production.\n\nPlease address this message and continue with your tasks.\n</system-reminder>";
        let entries = [
            entry(1, Role::User, false, vec![text("Start the release.")]),
            entry(2, Role::User, false, vec![text(wrapped)]),
            entry(
                3,
                Role::User,
                false,
                vec![text(
                    "<system-reminder>Spent output.</system-reminder> Go on.",
                )],
            ),
        ];
        let chunk =
            build(&entries, 10_000, crate::count::Counter::for_model(None)).expect("a chunk");
        assert!(
            chunk.input.contains("Do not deploy to production."),
            "{}",
            chunk.input
        );
        assert!(!chunk.input.contains("Spent output."), "{}", chunk.input);
        assert!(chunk.input.contains("Go on."), "{}", chunk.input);
    }

    fn tool(name: &str, input: Value) -> PartBody {
        PartBody::Tool(
            ToolPart::new("c", name, input, ToolStatus::Completed)
                .with_output("done")
                .with_output_bytes(4),
        )
    }

    /// Per-message lines: no merging, hidden messages stay in the range of the
    /// line before them, assistant text keeps its commit hashes in place, and
    /// each printed block knows where its line ends in the input.
    #[test]
    fn per_message_lines_print_each_message_and_record_where_it_ends() {
        let entries = [
            entry(1, Role::User, false, vec![text("Ship it."), text("Today.")]),
            entry(2, Role::User, false, vec![text("And tag it.")]),
            entry(3, Role::User, true, vec![text("a notice")]),
            entry(
                4,
                Role::Assistant,
                false,
                vec![text("Committed abc1234def as the fix.")],
            ),
        ];
        let chunk = build_with(
            &entries,
            10_000,
            Lines::PerMessage,
            crate::count::Counter::for_model(None),
        )
        .expect("a chunk");
        let lines: Vec<&str> = chunk.input.lines().skip(2).collect();
        assert_eq!(
            lines,
            [
                "[1] U: Ship it. / Today.",
                "[2-3] U: And tag it.",
                "[4] A: commits: abc1234def Committed abc1234def as the fix.",
            ]
        );
        let blocks: Vec<(u64, u64, &[String])> = chunk
            .printed_blocks
            .iter()
            .map(|block| (block.start, block.end, block.parts.as_slice()))
            .collect();
        assert_eq!(blocks[0], (1, 1, &["Ship it. / Today.".to_string()][..]));
        assert_eq!(blocks[1].0..=blocks[1].1, 2..=3);
        for (block, line) in chunk.printed_blocks.iter().zip(&lines) {
            assert!(chunk.input[..block.text_end].ends_with(line), "{line}");
        }
        // A cut inside the last line leaves the first two as evidence.
        let cut = &chunk.input[..chunk.printed_blocks[2].text_end - 3];
        let sent: Vec<u64> = blocks_sent(&chunk, cut)
            .iter()
            .map(|block| block.start)
            .collect();
        assert_eq!(sent, [1, 2]);
        // Merged lines are unchanged: a hidden message opens the next line,
        // and assistant text loses its hash.
        let merged =
            build(&entries, 10_000, crate::count::Counter::for_model(None)).expect("a chunk");
        assert!(
            merged.input.ends_with(
                "[1-2] U: Ship it. / Today. / And tag it.\n[3-4] A: commits: abc1234def Committed as the fix."
            ),
            "{}",
            merged.input
        );
    }

    /// A shell call with no description keeps its command, on one line and
    /// cut at 200 UTF-16 units, as the plugin's `extractKeyArg` does, and a
    /// blank command adds nothing.
    #[test]
    fn shell_calls_without_a_description_keep_their_command() {
        assert_eq!(
            tool_summary("shell", &json!({"command": "git status\n  --short"})),
            "TC: shell(git status --short)"
        );
        assert_eq!(
            tool_summary("bash", &json!({"command": "a".repeat(201)})),
            format!("TC: bash({}…)", "a".repeat(200))
        );
        assert_eq!(
            tool_summary("bash", &json!({"command": " \n "})),
            "TC: bash"
        );
    }

    /// A description, which some hosts add to every shell call, leads the line
    /// but never hides the key argument: `TC: <description> — <key arg>`. With
    /// no key argument, or one equal to the description, the description
    /// stands alone; with no description the line is `TC: name(key arg)`.
    #[test]
    fn a_description_keeps_the_key_argument_beside_it() {
        let cases = [
            // Shell: description and a different command, flattened to one line.
            (
                "shell",
                json!({"command": "cat PLAYBOOK.md\n  | head", "description": "Read the playbook"}),
                "TC: Read the playbook — cat PLAYBOOK.md | head",
            ),
            // Shell: a command equal to the description, or a blank one.
            (
                "bash",
                json!({"command": "make", "description": "make"}),
                "TC: make",
            ),
            (
                "bash",
                json!({"command": " \n ", "description": "Build it"}),
                "TC: Build it",
            ),
            // Shell without a description.
            ("bash", json!({"command": "make"}), "TC: bash(make)"),
            // Other tools: the same three cases.
            (
                "read",
                json!({"filePath": "src/index.ts", "description": "Read the entry"}),
                "TC: Read the entry — src/index.ts",
            ),
            (
                "task",
                json!({"prompt": "Look around", "description": "Explore"}),
                "TC: Explore",
            ),
            (
                "read",
                json!({"filePath": "src/index.ts"}),
                "TC: read(src/index.ts)",
            ),
            ("task", json!({"prompt": "Look around"}), "TC: task"),
        ];
        for (name, input, expected) in cases {
            assert_eq!(tool_summary(name, &input), expected, "{input}");
        }
    }

    #[test]
    fn lines_merge_by_role_and_tool_only_messages_show_their_calls() {
        let answer = "<system-reminder>\nInbox 12:00 notice from user via user_answer (user_answer)\nThe user answered your parked question ask_1.\nQuestion: Ship it?\nAnswer: Yes\nThis ask is now closed; no dismiss is needed. Continue accordingly.\n</system-reminder>";
        let entries = vec![
            entry(1, Role::User, false, vec![text("Fix  the\nbug.")]),
            entry(
                2,
                Role::Assistant,
                false,
                vec![tool("read", json!({"filePath": "src/a.rs"}))],
            ),
            entry(
                3,
                Role::Assistant,
                false,
                vec![tool(
                    "bash",
                    json!({"command": "make", "description": "Build it"}),
                )],
            ),
            entry(
                4,
                Role::User,
                true,
                vec![text(
                    "<system-reminder>Context is 70% full.</system-reminder>",
                )],
            ),
            entry(
                5,
                Role::Assistant,
                false,
                vec![text("Committed abc1234 with the fix.")],
            ),
            entry(6, Role::User, true, vec![text(answer)]),
        ];
        let chunk = build(&entries, 10_000, crate::count::Counter::for_model(None)).unwrap();
        assert_eq!(
            chunk.input,
            "Messages 1-6:\n\n[1] U: Fix the bug.\n[2-5] A: commits: abc1234 TC: read(src/a.rs) / TC: Build it — make / Committed with the fix.\n[6] U: U (answered \"Ship it?\"): Yes"
        );
        let validation = &chunk.validation;
        assert_eq!((validation.start_index, validation.end_index), (1, 6));
        assert_eq!(validation.present_ordinals, vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(
            validation
                .lines
                .iter()
                .map(|line| line.ordinal)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5, 6]
        );
        // The reminder at 4 rides with the assistant line; the line has text,
        // so it is not tool-only.
        assert!(validation.tool_only_ranges.is_empty());
        assert!(!chunk.has_more);
    }

    #[test]
    fn each_stretch_of_work_that_ends_in_commits_counts_once() {
        let entries = vec![
            entry(1, Role::User, false, vec![text("Fix the parser.")]),
            entry(
                2,
                Role::Assistant,
                false,
                vec![text("Committed abc1234 with the fix.")],
            ),
            // A second assistant message in the same stretch adds no cluster.
            entry(
                3,
                Role::Assistant,
                false,
                vec![text("Merged def5678 into main.")],
            ),
            entry(4, Role::User, false, vec![text("Now the lexer.")]),
            entry(
                5,
                Role::Assistant,
                false,
                vec![text("Committed 0abc123 for the lexer.")],
            ),
            entry(6, Role::User, false, vec![text("And the docs.")]),
            entry(
                7,
                Role::Assistant,
                false,
                vec![text("Updated the docs, nothing to commit.")],
            ),
            entry(8, Role::User, false, vec![text("Then tests.")]),
            entry(
                9,
                Role::Assistant,
                false,
                vec![text("Committed 9fedcba with the tests.")],
            ),
        ];
        let chunk = build(&entries, 10_000, crate::count::Counter::for_model(None)).unwrap();
        assert_eq!(chunk.commit_clusters, 3, "{}", chunk.input);
        assert_eq!(chunk.messages, 9);
    }

    #[test]
    fn a_line_past_the_budget_ends_the_chunk() {
        let entries = vec![
            entry(1, Role::User, false, vec![text("First.")]),
            entry(2, Role::Assistant, false, vec![text(&"word ".repeat(400))]),
        ];
        let chunk = build(&entries, 50, crate::count::Counter::for_model(None)).unwrap();
        assert_eq!(chunk.validation.end_index, 1);
        assert!(chunk.has_more);
        assert_eq!(chunk.validation.present_ordinals, vec![1]);
    }

    #[test]
    fn only_noise_builds_no_chunk() {
        let entries = vec![entry(
            1,
            Role::User,
            true,
            vec![text("<system-reminder>x</system-reminder>")],
        )];
        assert_eq!(
            build(&entries, 1_000, crate::count::Counter::for_model(None)),
            None
        );
    }
    #[test]
    fn scan_counts_follow_entry_digests_and_counter_families() {
        let exact = crate::count::Counter::for_model(Some("anthropic/claude-opus-5-5"));
        let old = crate::count::Counter::for_model(Some("test/model"));
        let mut cache = CountCache::default();
        let mut entries = vec![
            entry(1, Role::User, false, vec![text("Inspect src/session.rs")]),
            entry(
                2,
                Role::Assistant,
                false,
                vec![text("Read the notice handler.")],
            ),
        ];
        for counter in [exact, old] {
            let expected = cache.build(&entries, 10_000, counter);
            let sent = build(&entries, 10_000, counter);
            assert_eq!(
                expected.as_ref().unwrap().input,
                sent.as_ref().unwrap().input
            );
            if counter.family().is_none() {
                assert_eq!(expected, sent, "estimated scans keep their merged counts");
            } else {
                assert_eq!(
                    expected.as_ref().unwrap().token_estimate,
                    exact.count("[1] U: ")
                        + exact.count("Inspect src/session.rs")
                        + exact.count("[2] A: ")
                        + exact.count("Read the notice handler.")
                );
            }
            let misses = cache.misses;
            assert_eq!(cache.build(&entries, 10_000, counter), expected);
            assert_eq!(cache.misses, misses);
        }
        let before = cache.misses;
        cache.build(&entries, 10_000, exact);
        assert_eq!(
            cache.misses,
            before + 2,
            "a different vocabulary invalidates both entry counts"
        );
        entries[1] = entry(
            2,
            Role::Assistant,
            false,
            vec![text("Changed exact-family content.")],
        );
        let before = cache.misses;
        cache.build(&entries, 10_000, exact);
        assert_eq!(
            cache.misses,
            before + 1,
            "a changed digest invalidates only its entry"
        );
        cache.build(&entries[1..], 10_000, exact);
        assert_eq!(cache.entry_counts.len(), 1);
        cache.build(&entries, 10_000, old);
        entries[1] = entry(
            2,
            Role::Assistant,
            false,
            vec![text("The tool result changed; recheck the boundary.")],
        );
        let misses = cache.misses;
        assert_eq!(
            cache.build(&entries, 10_000, old),
            build(&entries, 10_000, old)
        );
        assert_eq!(cache.misses, misses + 1);
        cache.build(&entries[1..], 10_000, old);
        assert_eq!(
            cache.counts.len(),
            1,
            "pruned entries leave no cached counts"
        );
    }
}
