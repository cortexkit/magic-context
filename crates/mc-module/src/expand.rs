//! `ctx_expand`: show again what the model no longer sees, read from the
//! runner in full. The argument rules, budget and output are the TypeScript
//! tool's (`packages/plugin/src/tools/ctx-expand`), so an agent reads the
//! same in both.
//!
//! A message number is the runner's ordinal, which counts from 1 like the
//! numbering summary headings and `ctx_search` hits use. A tag number names
//! one part of a message: a text block, a reasoning block, or a tool call
//! with its result.

use std::sync::OnceLock;

use cortexkit_role_compaction::part::{AttachmentItem, Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role, SessionRef};
use regex::Regex;
use serde_json::Value;

use crate::reads::{self, EntryReader};
use crate::summary::chunk;
use crate::tool_output;

/// The most a range answer shows, in tokens.
pub const TOKEN_BUDGET: u64 = 15_000;
const DISPLAY_LINE_BYTES: usize = 8_192;

const TAG_INPUT_ERROR: &str = "Error: tag must be one positive integer: 12, \"12\", \"§12§\", \"§12\", \"tag 12\", or \"[dropped §12§]\" (surrounding whitespace is allowed).";

#[derive(Debug, PartialEq, Eq)]
pub enum Mode {
    Tag(u64),
    Message(u64),
    Range { start: u64, end: u64, verbose: bool },
}

fn integer(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|f| f.fract() == 0.0)
            .map(|f| f as i64)
    })
}

fn present(value: Option<&Value>) -> bool {
    value.is_some_and(|value| !value.is_null())
}

/// `12`, `"12"`, `"§12§"`, `"§12"`, `"tag 12"` or `"[dropped §12§]"`.
fn parse_tag(value: &Value) -> Result<u64, String> {
    static FORMS: OnceLock<Regex> = OnceLock::new();
    let number = match value {
        Value::Number(_) => integer(Some(value)).filter(|n| *n > 0).map(|n| n as u64),
        Value::String(text) => FORMS
            .get_or_init(|| {
                Regex::new(r"^(?:([0-9]+)|§([0-9]+)§?|tag\s+([0-9]+)|\[dropped\s+§([0-9]+)§\])$")
                    .expect("tag forms")
            })
            .captures(text.trim())
            .and_then(|captures| {
                captures
                    .iter()
                    .skip(1)
                    .flatten()
                    .next()
                    .map(|m| m.as_str().to_owned())
            })
            .and_then(|digits| digits.parse::<u64>().ok())
            .filter(|n| *n > 0),
        _ => None,
    };
    number.ok_or_else(|| TAG_INPUT_ERROR.to_owned())
}

/// Which of the three forms a call asks for. Tools whose schema makes every
/// field required fill the unused ones with `0` or `false`; those fillers
/// never decide the form.
pub fn mode(input: &Value) -> Result<Mode, String> {
    let tag = input.get("tag");
    let is_filler_tag = matches!(tag, Some(Value::Number(n)) if n.as_i64() == Some(0))
        || matches!(tag, Some(Value::String(s)) if s.is_empty());
    let message_field = input.get("message");
    let start_field = input.get("start");
    if present(tag) && !(is_filler_tag && (message_field.is_some() || start_field.is_some())) {
        let tag = parse_tag(tag.expect("present"))?;
        let others = [message_field, start_field, input.get("end")];
        if others
            .iter()
            .any(|value| present(*value) && integer(*value) != Some(0))
        {
            return Err("Error: use tag alone, without message or start/end.".into());
        }
        return Ok(Mode::Tag(tag));
    }
    let message = integer(message_field);
    let start = integer(start_field);
    let end = integer(input.get("end"));
    let message_valid = message.is_some_and(|m| m >= 1);
    let range_valid = matches!((start, end), (Some(s), Some(e)) if s >= 1 && e >= s);
    let range_named = range_valid && !(start == Some(0) && end == Some(0));
    if message_valid && !range_named {
        return Ok(Mode::Message(message.expect("valid") as u64));
    }
    if present(message_field) && !message_valid && !range_named {
        return Err("Error: message must be a positive integer.".into());
    }
    if let (true, Some(start), Some(end)) = (range_valid, start, end) {
        return Ok(Mode::Range {
            start: start as u64,
            end: end as u64,
            verbose: input.get("verbose").and_then(Value::as_bool) == Some(true),
        });
    }
    Err("Error: provide either message=<ordinal>, or start and end (positive integers, start <= end).".into())
}

fn role_label(entry: &Entry) -> String {
    if crate::neutral::has_verified_host_frames(entry) {
        return "host-framed message".to_owned();
    }
    if !entry.host_parts.is_empty() && crate::neutral::authored_parts(entry).next().is_none() {
        return "H (host)".to_owned();
    }
    if let Some(agent) = &entry.speaks_for {
        return format!(
            "R (agent: {})",
            agent.name.as_deref().unwrap_or(&agent.agent_id)
        );
    }
    match entry.role {
        Role::Assistant => "A (assistant)",
        Role::User => "U (user)",
        Role::System => "S (system)",
        _ => "? (other)",
    }
    .to_owned()
}

fn recovered_part(
    entry: &Entry,
    part: &Part,
    preview: Option<crate::count::Counter>,
) -> Option<String> {
    use crate::neutral::OMITTED_PART_LABEL;

    let omitted = !crate::neutral::carries_part(part);
    let label = |text| {
        if omitted {
            format!("{OMITTED_PART_LABEL}\n{text}")
        } else {
            text
        }
    };
    let rendered = match preview {
        Some(counter) => render_part_preview(&part.body, counter),
        None => render_part_full(&part.body),
    };
    let rendered = match rendered {
        Some(rendered) => rendered,
        // Recovery does not expose reasoning text, even when it was unsent.
        None if omitted => return Some(OMITTED_PART_LABEL.into()),
        None => return None,
    };
    if let Some((_, words)) =
        crate::neutral::verified_host_frames(entry).find(|(id, _)| *id == part.id)
    {
        let words = match preview {
            Some(_) => truncate(words, 200),
            None => words.to_owned(),
        };
        return Some(label(format!(
            "[stored text, including host wrapper]\n{rendered}\n[person's mid-turn words]\n{words}"
        )));
    }
    Some(label(match crate::neutral::host_part(entry, part) {
        Some(fact) => format!("{}\n{rendered}", crate::neutral::host_label(fact)),
        None => rendered,
    }))
}

fn truncate(value: &str, max: usize) -> String {
    let text = value.trim();
    match text.char_indices().nth(max) {
        None => text.to_owned(),
        Some((cut, _)) => format!("{}…", &text[..cut]),
    }
}

/// The words that best say what a tool call was about: its key argument, or a
/// shell call's command, joined after its description when it states one
/// ([`chunk::with_description`]), as the summarizer's lines show a call.
fn key_arg(input: &Value) -> String {
    let key = [
        "filePath", "path", "pattern", "query", "symbol", "module", "action",
    ]
    .into_iter()
    .find_map(|key| match input.get(key) {
        Some(Value::String(value)) => Some(truncate(value, 60)).filter(|value| !value.is_empty()),
        _ => None,
    })
    .or_else(|| chunk::command_arg(input));
    let description = match input.get("description") {
        Some(Value::String(description)) => truncate(description, 60),
        _ => String::new(),
    };
    if description.is_empty() {
        key.unwrap_or_default()
    } else {
        chunk::with_description(&description, key)
    }
}

fn attachments_line(names: Vec<String>) -> Option<String> {
    (!names.is_empty()).then(|| {
        format!(
            "  attachments (not kept; ask the user to attach them again if needed): {}",
            names.join(", ")
        )
    })
}

/// One part in full. Reasoning is never shown.
fn render_part_full(body: &PartBody) -> Option<String> {
    match body {
        PartBody::Text { text } => (!text.trim().is_empty()).then(|| format!("  [text]\n{text}")),
        PartBody::Tool(tool) => {
            let mut lines = vec![format!("  [tool: {} #{}]", tool.name, tool.call_id)];
            if let Some(Value::String(title)) = tool.input.get("description") {
                if !title.trim().is_empty() {
                    lines.push(format!("  description: {}", title.trim()));
                }
            }
            lines.push(format!("  input: {}", tool.input.as_str()));
            match (&tool.output, crate::neutral::is_finished(&tool.status)) {
                (Some(output), _) => lines.push(format!("  output:\n{output}")),
                (None, false) => lines.push("  output: (still running)".into()),
                (None, true) => {}
            }
            lines.extend(attachments_line(
                tool.attachments()
                    .iter()
                    .map(|attachment| match &attachment.item {
                        AttachmentItem::File(file) => {
                            file.name.clone().unwrap_or_else(|| file.mime.clone())
                        }
                        AttachmentItem::Opaque(opaque) => opaque.provider_kind.clone(),
                        _ => "attachment".to_owned(),
                    })
                    .collect(),
            ));
            Some(lines.join("\n"))
        }
        PartBody::File(file) => Some(format!(
            "  [{}] {} (not kept; ask the user to attach it again if needed)",
            if file.is_image() { "image" } else { "file" },
            file.name.clone().unwrap_or_else(|| file.mime.clone())
        )),
        // Neither is text anyone wrote: reasoning is never shown, and a
        // provider's own item has no text to show.
        PartBody::Reasoning { .. } | PartBody::Opaque(_) => None,
        // Kinds the contract may add later are not shown.
        _ => None,
    }
}

/// One preview line per part, for the verbose range form.
fn render_part_preview(body: &PartBody, counter: crate::count::Counter) -> Option<String> {
    match body {
        PartBody::Text { text } => {
            let text = truncate(text, 200);
            (!text.is_empty()).then(|| format!("    • {text}"))
        }
        PartBody::Tool(tool) => {
            let arg = key_arg(&tool.input.parse());
            let head = if arg.is_empty() {
                tool.name.clone()
            } else {
                format!("{}({arg})", tool.name)
            };
            Some(match &tool.output {
                Some(output) => {
                    format!("    • tool {head} → output ~{} tok", counter.count(output))
                }
                None => format!("    • tool {head}"),
            })
        }
        PartBody::File(file) if file.is_image() => Some("    • [image]".into()),
        PartBody::File(_) => Some("    • [file]".into()),
        // Reasoning and provider bookkeeping have no recoverable text.
        _ => None,
    }
}

fn only_tool_results(entry: &Entry) -> bool {
    entry.role == Role::User
        && !entry.parts.is_empty()
        && crate::neutral::all_parts(entry)
            .all(|part| matches!(&part.body, PartBody::Tool(tool) if tool.output.is_some()))
}

fn recovery_label(entry: &Entry) -> String {
    if only_tool_results(entry) {
        "tool results".into()
    } else {
        role_label(entry)
    }
}

fn preview_parts(entry: &Entry, counter: crate::count::Counter) -> Vec<String> {
    if only_tool_results(entry) {
        return Vec::new();
    }
    let notice = chunk::notice_lines(entry);
    let mut parts: Vec<_> = crate::neutral::all_parts(entry)
        .filter(|part| match &part.body {
            PartBody::Text { text } => {
                notice.is_none() && !(entry.role == Role::Assistant && text.trim() == "sent")
            }
            PartBody::Tool(_) => !crate::neutral::is_reduce_call(part),
            PartBody::File(_) => true,
            // In particular, do not list omitted reasoning as unsent content.
            _ => false,
        })
        .filter_map(|part| recovered_part(entry, part, Some(counter)))
        .collect();
    if let Some(lines) = notice {
        parts.splice(0..0, lines.into_iter().map(|line| format!("    • {line}")));
    }
    parts
}

/// Run a call. `last_summarized` is the number of the last message the
/// session's summaries cover: messages after it are still in view, so a
/// range never shows them again. A tag call naming a number in
/// `numbers_unknown` is answered without asking the runner again.
pub async fn run<C: EntryReader>(
    client: &C,
    session: &SessionRef,
    limits: reads::Limits,
    input: &Value,
    last_summarized: Option<u64>,
    counter: crate::count::Counter,
    numbers_unknown: NumbersUnknown<'_>,
) -> Result<String, String> {
    let mode = mode(input)?;
    let offset = match input.get("offset") {
        None => 0,
        Some(value) => {
            if matches!(mode, Mode::Range { .. }) || input["verbose"].as_bool() == Some(true) {
                return Err("Error: offset requires tag or message without verbose.".into());
            }
            value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or("Error: offset must be a non-negative integer.")?
        }
    };
    match mode {
        Mode::Tag(tag) => by_tag(client, session, limits, tag, offset, numbers_unknown).await,
        Mode::Message(number) => by_message(client, session, limits, number, offset).await,
        Mode::Range {
            start,
            end,
            verbose,
        } => {
            if let Some(last) = last_summarized {
                if start > last {
                    return Ok(format!(
                        "Range {start}-{end} is entirely within the live tail (after the last compacted message {last}); those messages are already visible in context."
                    ));
                }
            }
            let end_clamped = last_summarized.map_or(end, |last| end.min(last));
            if verbose {
                verbose_range(client, session, limits, start, end_clamped, counter).await
            } else {
                range(client, session, limits, start, end, end_clamped, counter).await
            }
        }
    }
}

/// What a session knows about tag numbers the runner can't place
/// (`numbers_unknown`): the numbers it refused so far, which a new refusal
/// adds to, and whether the session's summaries reach that history, which
/// the error then points to.
pub struct NumbersUnknown<'a> {
    pub refused: &'a mut std::collections::BTreeSet<u64>,
    pub summarized: bool,
}

async fn by_tag<C: EntryReader>(
    client: &C,
    session: &SessionRef,
    limits: reads::Limits,
    tag: u64,
    offset: usize,
    numbers: NumbersUnknown<'_>,
) -> Result<String, String> {
    if numbers.refused.contains(&tag) {
        return Err(reads::numbers_unknown_error(&[tag], numbers.summarized));
    }
    let entries = match reads::by_tags_placed(client, session, vec![tag], limits).await {
        Ok(entries) => entries,
        Err(reads::TagsRead::NumbersUnknown(refused)) => {
            numbers.refused.extend(refused);
            return Err(reads::numbers_unknown_error(&[tag], numbers.summarized));
        }
        Err(reads::TagsRead::Failed(error)) => return Err(error),
    };
    let part = entries
        .iter()
        .flat_map(|entry| crate::neutral::carried_parts(entry).map(move |part| (entry, part)))
        .find(|(_, part)| part.tag == Some(tag));
    Ok(match part {
        None => format!(
            "no tag {tag} in this session; if {tag} came from a <session-history> heading or a ctx_search hit, it is an ordinal: use message={tag}"
        ),
        Some((entry, part)) => single_item(
            &recovered_part(entry, part, None).unwrap_or_default(),
            offset,
            &format!("tag={tag}"),
        ),
    })
}

async fn by_message<C: EntryReader>(
    client: &C,
    session: &SessionRef,
    limits: reads::Limits,
    number: u64,
    offset: usize,
) -> Result<String, String> {
    // Ordinals count from 1, so a message's number is its ordinal.
    let entries = reads::full_range(
        client,
        session,
        number,
        number + 1,
        limits,
        reads::Purpose::Expand,
        |_| true,
    )
    .await?;
    let Some(entry) = entries.into_iter().find(|entry| entry.ordinal == number) else {
        return Ok(format!(
            "No message at ordinal {number} in this session's stored history — it was deleted (session prune/revert) or the ordinal is wrong, so it can't be recovered. Re-run the tool if you still need the data."
        ));
    };
    Ok(single_item(
        &full_message(&entry),
        offset,
        &format!("message={number}"),
    ))
}

fn full_message(entry: &Entry) -> String {
    let rendered: Vec<String> = crate::neutral::all_parts(entry)
        .filter_map(|part| recovered_part(entry, part, None))
        .collect();
    let mut lines = vec![
        format!("[{}] {} — full recovery:", entry.ordinal, role_label(entry)),
        String::new(),
    ];
    if rendered.is_empty() {
        lines.push(
            "  (no recoverable content — message had only structural/reasoning parts)".into(),
        );
    } else {
        lines.extend(rendered);
    }
    lines.join("\n")
}

fn display_lines(text: &str) -> String {
    let mut display = String::new();
    for mut line in text.split_inclusive('\n') {
        while line.strip_suffix('\n').unwrap_or(line).len() > DISPLAY_LINE_BYTES {
            let cut = line.floor_char_boundary(DISPLAY_LINE_BYTES);
            display.push_str(&line[..cut]);
            display.push('\n');
            line = &line[cut..];
        }
        display.push_str(line);
    }
    display
}

fn single_item(text: &str, offset: usize, selector: &str) -> String {
    use cortexkit_role_tool_provider::result::text_lines;
    let display = display_lines(text);
    let start = if offset == 0 {
        0
    } else if let Some((at, _)) = display.match_indices('\n').nth(offset - 1) {
        at + 1
    } else {
        display.len()
    };
    let rest = &display[start..];
    if offset > 0 && rest.is_empty() {
        return format!("No more display lines for {selector} at offset {offset}.");
    }
    if tool_output::fits(rest) {
        return rest.to_owned();
    }
    let footer = |offset| format!("Continue with ctx_expand({selector}, offset={offset})");
    let end = tool_output::prefix_end("", rest, &footer(text_lines(&display)));
    // Even an entirely JSON-escaped display line fits under the byte limit.
    let end = rest[..end].rfind('\n').expect("one display line fits") + 1;
    format!(
        "{}{footer}",
        &rest[..end],
        footer = footer(offset + text_lines(&rest[..end]))
    )
}

async fn range<C: EntryReader>(
    client: &C,
    session: &SessionRef,
    limits: reads::Limits,
    start: u64,
    asked_end: u64,
    end: u64,
    counter: crate::count::Counter,
) -> Result<String, String> {
    // The chunk stops at the budget; the read stops once it has read more
    // text than the budget could show.
    let byte_cap = TOKEN_BUDGET * 8;
    let (entries, hit_read_budget) =
        read_range(client, session, limits, start, end, byte_cap).await?;
    // The summary formatter skips host text and parts the model never saw.
    // A range containing either uses per-part recovery so neither is lost.
    if entries.iter().any(|entry| {
        !entry.host_parts.is_empty()
            || crate::neutral::has_verified_host_frames(entry)
            || crate::neutral::all_parts(entry).any(|part| !crate::neutral::carries_part(part))
    }) {
        return Ok(recovery_blocks(
            &entries,
            start,
            end,
            counter,
            false,
            hit_read_budget,
        ));
    }
    let Some(mut chunk) = chunk::build(&entries, TOKEN_BUDGET, counter) else {
        return Ok(format!(
            "No messages found in range {start}-{asked_end}. The range may be outside this session's history."
        ));
    };
    // Measure the rendered page, including its heading and continuation.
    if !tool_output::fits(&chunk_page(&chunk, end)) {
        let mut low = entries
            .iter()
            .position(|entry| {
                chunk::build(std::slice::from_ref(entry), TOKEN_BUDGET, counter).is_some()
            })
            .unwrap_or(0)
            + 1;
        let mut high = entries.len();
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            if chunk::build(&entries[..mid], TOKEN_BUDGET, counter)
                .is_some_and(|candidate| tool_output::fits(&chunk_page(&candidate, end)))
            {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        chunk = chunk::build(&entries[..low], TOKEN_BUDGET, counter).expect("recoverable prefix");
        if !tool_output::fits(&chunk_page(&chunk, end)) {
            return Ok(recovery_blocks(
                &entries,
                start,
                end,
                counter,
                false,
                hit_read_budget,
            ));
        }
    }
    Ok(chunk_page(&chunk, end))
}

fn chunk_page(chunk: &chunk::Chunk, end: u64) -> String {
    let shown_end = chunk.validation.end_index;
    let lines = chunk.input.split_once('\n').map_or("", |(_, rest)| rest);
    let mut out = format!(
        "Messages {}-{shown_end} ({} messages, ~{} tokens):\n\n{lines}",
        chunk.validation.start_index,
        shown_end - chunk.validation.start_index + 1,
        chunk.token_estimate
    );
    if shown_end < end {
        out.push_str(&range_footer(shown_end, end, false));
    }
    out
}

fn range_footer(last: u64, end: u64, preview: bool) -> String {
    let mode = if preview { " verbose=true" } else { "" };
    format!(
        "\n\nTruncated at message {last}. Call again with start={} end={end}{mode} for more.",
        last + 1
    )
}

async fn verbose_range<C: EntryReader>(
    client: &C,
    session: &SessionRef,
    limits: reads::Limits,
    start: u64,
    end: u64,
    counter: crate::count::Counter,
) -> Result<String, String> {
    let (entries, hit_read_budget) =
        read_range(client, session, limits, start, end, TOKEN_BUDGET * 8).await?;
    Ok(recovery_blocks(
        &entries,
        start,
        end,
        counter,
        true,
        hit_read_budget,
    ))
}

async fn read_range<C: EntryReader>(
    client: &C,
    session: &SessionRef,
    limits: reads::Limits,
    start: u64,
    end: u64,
    byte_cap: u64,
) -> Result<(Vec<Entry>, bool), String> {
    let mut hit_read_budget = false;
    let entries = reads::full_range(
        client,
        session,
        start,
        end + 1,
        limits,
        reads::Purpose::Expand,
        |read| {
            hit_read_budget = read.iter().map(entry_bytes).sum::<u64>() > byte_cap;
            hit_read_budget
        },
    )
    .await?;
    Ok((entries, hit_read_budget))
}

fn recovery_blocks(
    entries: &[Entry],
    start: u64,
    end: u64,
    counter: crate::count::Counter,
    preview: bool,
    hit_read_budget: bool,
) -> String {
    if entries.is_empty() {
        return format!(
            "No messages found in range {start}-{end}. The range may be outside this session's history."
        );
    }
    let mut body = String::new();
    let mut used = 0;
    let mut last = start - 1;
    let mut truncated = false;
    for entry in entries {
        let number = entry.ordinal;
        let parts = if preview {
            preview_parts(entry, counter)
        } else {
            crate::neutral::all_parts(entry)
                .filter(|part| !crate::neutral::is_reduce_call(part))
                .filter_map(|part| recovered_part(entry, part, None))
                .collect()
        };
        if parts.is_empty()
            && (preview || crate::neutral::all_parts(entry).any(crate::neutral::is_reduce_call))
        {
            last = number;
            continue;
        }
        let header = format!("[{number}] {}", recovery_label(entry));
        let block = if parts.is_empty() {
            header
        } else {
            format!("{header}\n{}", parts.join("\n"))
        };
        let cost = counter.count(&block);
        let previous_len = body.len();
        if previous_len != 0 {
            body.push_str("\n\n");
        }
        body.push_str(&block);
        let page_fits = tool_output::fits(&recovery_page(
            start,
            number,
            end,
            preview,
            number < end,
            &body,
        ));
        if previous_len != 0 && (used + cost > TOKEN_BUDGET || !page_fits) {
            body.truncate(previous_len);
            truncated = true;
            break;
        }
        if !page_fits {
            // A range cursor skips whole messages. Point at the single-item
            // reader before advancing past a message that cannot fit here.
            let notice = format!(
                "\n\nThis message does not fit here. Read it with ctx_expand(message={number})."
            );
            let heading = recovery_heading(start, number, preview);
            let footer = if number < end {
                notice.clone() + &range_footer(number, end, preview)
            } else {
                notice.clone()
            };
            let block = display_lines(&block);
            let cut = tool_output::prefix_end(&heading, &block, &footer);
            let cut = block[..cut].rfind('\n').unwrap_or(cut);
            body.clear();
            body.push_str(&block[..cut]);
            body.push_str(&notice);
            last = number;
            truncated = number < end;
            break;
        }
        used += cost;
        last = number;
    }
    recovery_page(
        start,
        last,
        end,
        preview,
        truncated || (hit_read_budget && last < end),
        &body,
    )
}

fn recovery_heading(start: u64, last: u64, preview: bool) -> String {
    if preview {
        format!("Messages {start}-{last} (verbose). Entries with nothing to show are left out. Recover any ordinal in this range, listed or not, with ctx_expand(message=<ordinal>):\n\n")
    } else {
        format!("Messages {start}-{last} (full recovery). Recover any one in full with ctx_expand(message=<ordinal>):\n\n")
    }
}

fn recovery_page(start: u64, last: u64, end: u64, preview: bool, more: bool, body: &str) -> String {
    let body = if body.is_empty() {
        "No entries to list."
    } else {
        body
    };
    let mut out = recovery_heading(start, last, preview);
    out.push_str(body);
    if more {
        out.push_str(&range_footer(last, end, preview));
    }
    out
}

fn entry_bytes(entry: &Entry) -> u64 {
    crate::neutral::all_parts(entry)
        .map(|part| match &part.body {
            PartBody::Text { text } => text.len() as u64,
            PartBody::Tool(tool) => {
                tool.output.as_ref().map_or(0, |output| output.len() as u64) + 64
            }
            _ => 16,
        })
        .sum()
}

#[cfg(test)]
#[path = "expand_tests.rs"]
mod listing_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn speaks_for_expansion_labels_the_agent_instead_of_the_person() {
        let mut entry = cortexkit_role_compaction::read::Entry::new(
            1,
            "relay",
            cortexkit_role_compaction::read::Role::User,
            0,
            vec![],
        );
        entry.speaks_for = Some(
            serde_json::from_value(serde_json::json!({"agent_id":"peer", "name":"Mason"})).unwrap(),
        );
        assert_eq!(super::role_label(&entry), "R (agent: Mason)");
        entry.speaks_for.as_mut().unwrap().name = None;
        assert_eq!(super::role_label(&entry), "R (agent: peer)");
    }
    use super::*;
    use serde_json::json;

    #[test]
    fn the_three_forms_and_their_fillers() {
        assert_eq!(mode(&json!({"tag": "§12§"})), Ok(Mode::Tag(12)));
        assert_eq!(mode(&json!({"tag": "[dropped §7§]"})), Ok(Mode::Tag(7)));
        assert_eq!(mode(&json!({"tag": 0, "message": 5})), Ok(Mode::Message(5)));
        assert_eq!(
            mode(&json!({"message": 5, "start": 0, "end": 0})),
            Ok(Mode::Message(5))
        );
        assert_eq!(
            mode(&json!({"start": 3, "end": 9, "message": 0, "verbose": true})),
            Ok(Mode::Range {
                start: 3,
                end: 9,
                verbose: true
            })
        );
        assert!(mode(&json!({"tag": 12, "message": 3})).is_err());
        assert!(mode(&json!({"tag": "12 13"})).is_err());
        assert!(mode(&json!({"start": 9, "end": 3})).is_err());
        assert!(mode(&json!({"message": -1})).is_err());
    }

    #[test]
    fn detached_summary_coordinates_are_not_raw_expand_addresses() {
        assert!(mode(&json!({"message": 0})).is_err());
        assert!(mode(&json!({"start": 0, "end": 0})).is_err());
    }
}
