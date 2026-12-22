use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use super::facts::{self, Fact};

pub(super) type Verdicts = BTreeMap<i64, Recorded>;

pub(crate) const SUBMIT_DONE: &str = "Every verdict is recorded. Answer with the single word done.";
const CHECKED_CHARS: usize = 600;

#[derive(Default)]
pub(super) struct State {
    pub verdicts: Verdicts,
    pub facts: Vec<Fact>,
    pub newest_message: Option<chrono::NaiveDate>,
}

pub(crate) enum HistoryRef<'a> {
    Origin(i64),
    Citation(&'a str),
    Fact(&'a str),
}

#[derive(Clone)]
pub(super) struct Recorded {
    value: Value,
    repeated_once: bool,
}

pub(super) struct Submission {
    pub reply: String,
    pub challenges: BTreeMap<i64, Challenge>,
}

pub(super) enum Challenge {
    Evidence,
    Reminder,
}

pub(super) fn submit(
    out: &Path,
    ids: &[i64],
    current: &mut State,
    input: Value,
    confirm_record_removals: bool,
    active: impl Fn(i64) -> Result<bool, String>,
    history: &impl Fn(HistoryRef<'_>) -> Result<(Option<String>, bool), String>,
) -> Result<Submission, String> {
    const NEED_INPUT: &str = "submit needs verdicts, facts, or both";
    let object = input
        .as_object()
        .filter(|fields| {
            fields
                .keys()
                .all(|key| matches!(key.as_str(), "verdicts" | "facts"))
        })
        .ok_or(NEED_INPUT)?;
    let list = |name| match object.get(name) {
        None => Ok(&[][..]),
        Some(value) => value
            .as_array()
            .map(Vec::as_slice)
            .filter(|list| !list.is_empty())
            .ok_or(NEED_INPUT),
    };
    let verdicts = list("verdicts")?;
    let facts = list("facts")?;
    if verdicts.is_empty() && facts.is_empty() {
        return Err(NEED_INPUT.into());
    }
    let mut next = current.verdicts.clone();
    let mut challenges = BTreeMap::new();
    let mut problems = Vec::new();
    let mut replaced = BTreeSet::new();
    for (index, item) in verdicts.iter().enumerate() {
        let mut recorded = item.clone();
        let checked = serde_json::from_value::<Entry>(item.clone())
            .map_err(|e| e.to_string())
            .and_then(|entry| {
                if item.get("reasoning").is_some_and(Value::is_null) {
                    return Err("reasoning must be a string".into());
                }
                if let Some(confirmed) = item.get("confirmed") {
                    if !confirm_record_removals {
                        return Err(
                            "confirmed is only accepted with confirm_record_removals".into()
                        );
                    }
                    if confirmed.is_null() {
                        return Err("confirmed must be a boolean".into());
                    }
                }
                entry.check(ids, item.get("new_text").is_some())?;
                entry.check_evidence(&mut recorded, confirm_record_removals, history)?;
                if let Some(target) = entry.into {
                    if !active(target)? {
                        return Err(format!(
                            "into id {target} is not an active memory of this project"
                        ));
                    }
                }
                Ok(entry)
            });
        match checked {
            Ok(entry) => {
                entry.normalize_checked(&mut recorded);
                let id = entry.id;
                let previous = current.verdicts.get(&id);
                if previous.is_some() {
                    replaced.insert(id);
                }
                let (record, challenge) = if confirm_record_removals {
                    record_removal(previous, recorded, &entry)
                } else {
                    (
                        Recorded {
                            value: recorded,
                            repeated_once: false,
                        },
                        None,
                    )
                };
                next.insert(id, record);
                match challenge {
                    Some(challenge) => {
                        challenges.insert(id, challenge);
                    }
                    None => {
                        challenges.remove(&id);
                    }
                }
            }
            Err(error) => problems.push(format!(
                "verdicts[{index}] (id {}): {error}",
                item.get("id").unwrap_or(&Value::Null)
            )),
        }
    }
    let refused_verdicts = problems.len();
    let saved = verdicts.len() - refused_verdicts;
    let mut next_facts = current.facts.clone();
    for (index, item) in facts.iter().enumerate() {
        let checked = Fact::parse(item).and_then(|mut fact| {
            fact.check(current.newest_message)?;
            if fact.reference.starts_with("history:") {
                let canonical = opened_citation(history, HistoryRef::Fact(&fact.reference))?;
                fact.reference = format!("history:{canonical}");
            }
            Ok(fact)
        });
        match checked {
            Ok(fact) => facts::replace(&mut next_facts, fact),
            Err(error) => problems.push(format!(
                "facts[{index}] ({}): {error}",
                item["subject"].as_str().unwrap_or("null")
            )),
        }
    }
    let refused_facts = problems.len() - refused_verdicts;
    let saved_facts = facts.len() - refused_facts;
    if saved == 0 && saved_facts == 0 {
        return Err(problems.join("; "));
    }
    if saved != 0 {
        write(out, ids, &next)?;
        current.verdicts = next;
    }
    if next_facts != current.facts {
        write_json(out, "facts.json", &next_facts)?;
        current.facts = next_facts;
    }
    let missing = missing(ids, &current.verdicts);
    let mut reply = format!(
        "recorded {}; {} of {} still open",
        saved,
        missing.len(),
        ids.len()
    );
    if !missing.is_empty() && missing.len() <= 20 {
        reply.push_str(&format!(
            "; missing ids: {}",
            missing
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !facts.is_empty() {
        reply.push_str(&format!("; facts recorded: {saved_facts}"));
    }
    if !problems.is_empty() {
        reply.push_str("; refused: ");
        reply.push_str(&problems.join("; "));
        reply.push_str(match (refused_verdicts > 0, refused_facts > 0) {
            (true, true) => ". Send only the refused verdicts and facts again.",
            (false, true) => ". Send only the refused facts again.",
            _ => ". Send only the refused verdicts again.",
        });
    }
    if !replaced.is_empty() {
        let ids = replaced
            .into_iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        reply.push_str(&format!("\nreplaced: {ids}"));
    }
    if missing.is_empty() && problems.is_empty() && challenges.is_empty() {
        reply.push('\n');
        reply.push_str(SUBMIT_DONE);
    }
    Ok(Submission { reply, challenges })
}

fn record_removal(
    previous: Option<&Recorded>,
    mut value: Value,
    entry: &Entry,
) -> (Recorded, Option<Challenge>) {
    let previous_state = previous.and_then(|entry| entry.value["confirmation"].as_str());
    let same = previous.is_some_and(|entry| {
        ["verdict", "proof", "into", "new_text"]
            .into_iter()
            .all(|field| entry.value[field] == value[field])
    });
    let (state, repeated_once, challenge) = match previous_state {
        Some(_) if !same => (Some("changed"), false, None),
        Some("unconfirmed") if entry.confirmed == Some(true) => (Some("confirmed"), false, None),
        Some("unconfirmed") if previous.is_some_and(|record| record.repeated_once) => {
            (Some("repeated"), false, None)
        }
        Some("unconfirmed") => (Some("unconfirmed"), true, Some(Challenge::Reminder)),
        Some(state) => (Some(state), false, None),
        None if entry.record_removal() => (Some("unconfirmed"), false, Some(Challenge::Evidence)),
        None => (None, false, None),
    };
    // The flag is a request to confirm, not proof that a challenge occurred.
    let fields = value.as_object_mut().expect("verdict parsed as an object");
    fields.remove("confirmed");
    if let Some(state) = state {
        fields.insert("confirmation".into(), json!(state));
    }
    (
        Recorded {
            value,
            repeated_once,
        },
        challenge,
    )
}

pub(super) fn missing(ids: &[i64], current: &Verdicts) -> Vec<i64> {
    ids.iter()
        .copied()
        .filter(|id| {
            current
                .get(id)
                .is_none_or(|record| record.value["confirmation"] == "unconfirmed")
        })
        .collect()
}

pub(super) fn write(out: &Path, ids: &[i64], current: &Verdicts) -> Result<(), String> {
    write_json(
        out,
        "verdicts.json",
        &ids.iter()
            .filter_map(|id| current.get(id).map(|record| &record.value))
            .collect::<Vec<_>>(),
    )
}

pub(super) fn write_json(out: &Path, name: &str, value: &impl Serialize) -> Result<(), String> {
    let path = out.join(name);
    let staging = out.join(format!(".{name}.new"));
    let file = File::create_new(&staging).map_err(|e| format!("{}: {e}", staging.display()))?;
    // The previous answer stays valid if the process dies during a write.
    let mut writer = BufWriter::new(file);
    let result = serde_json::to_writer_pretty(&mut writer, value)
        .map_err(|e| e.to_string())
        .and_then(|()| {
            writer
                .write_all(b"\n")
                .and_then(|()| writer.flush())
                .and_then(|()| writer.get_ref().sync_all())
                .map_err(|e| e.to_string())
        });
    drop(writer);
    let result = result.and_then(|()| fs::rename(&staging, &path).map_err(|e| e.to_string()));
    if let Err(error) = result {
        let _ = fs::remove_file(staging);
        return Err(format!("{}: {error}", path.display()));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: i64,
    verdict: Verdict,
    #[serde(rename = "confidence", deserialize_with = "confidence")]
    _confidence: u64,
    into: Option<i64>,
    new_text: Option<String>,
    #[serde(rename = "life")]
    _life: Life,
    proof: Proof,
    evidence: Vec<Evidence>,
    note: String,
    reasoning: Option<String>,
    checked: Option<String>,
    confirmed: Option<bool>,
}

fn confidence<'de, D: Deserializer<'de>>(de: D) -> Result<u64, D::Error> {
    Value::deserialize(de)?
        .as_u64()
        .filter(|n| (1..=100).contains(n))
        .ok_or_else(|| serde::de::Error::custom("confidence must be an integer from 1 to 100"))
}

impl Entry {
    fn check(&self, ids: &[i64], new_text_given: bool) -> Result<(), String> {
        if !ids.contains(&self.id) {
            return Err(format!("memory {} is outside the set", self.id));
        }
        match (self.verdict, self.into) {
            (Verdict::Merge, Some(id)) if id > 0 && id != self.id => {}
            (Verdict::Merge, _) => {
                return Err("into must name a different surviving memory for merge".into())
            }
            (_, None) => {}
            _ => return Err("into is only allowed for merge".into()),
        }
        let text = self.new_text.as_deref();
        match self.verdict {
            Verdict::Shorten | Verdict::Rewrite
                if text.is_none_or(|text| text.trim().is_empty()) =>
            {
                return Err("new_text must not be blank for shorten, rewrite or merge".into());
            }
            Verdict::Merge if new_text_given => {
                if self.into.is_some_and(|id| ids.contains(&id)) {
                    return Err("the surviving memory is in your set; leave new_text out of the merge and change the survivor's text with its own verdict".into());
                }
                let text = text.ok_or("new_text must be a string")?;
                if text.trim().is_empty() {
                    return Err("new_text must not be blank when given".into());
                }
            }
            Verdict::Shorten | Verdict::Rewrite | Verdict::Merge => {}
            _ if text.is_some() => {
                return Err("new_text is only allowed for shorten, rewrite or merge".into());
            }
            _ => {}
        }
        if self.note.contains(['\n', '\r']) {
            return Err("note must be one line".into());
        }
        if matches!(self.verdict, Verdict::Keep)
            && self.checked.as_deref().is_none_or(|s| s.trim().is_empty())
        {
            return Err("checked must not be blank for keep".into());
        }
        if !matches!(self.verdict, Verdict::Keep)
            && self
                .reasoning
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
        {
            return Err("reasoning must not be blank except for keep".into());
        }
        if self
            .reasoning
            .as_ref()
            .is_some_and(|s| s.chars().count() > 1_200)
        {
            return Err("reasoning must be at most 1,200 characters".into());
        }
        Ok(())
    }

    fn normalize_checked(&self, item: &mut Value) {
        let Some(text) = &self.checked else {
            return;
        };
        let mut text = text.replace("\r\n", " ").replace(['\n', '\r'], " ");
        if text.chars().count() > CHECKED_CHARS {
            let (limit, next) = text.char_indices().nth(CHECKED_CHARS - 1).unwrap();
            let prefix = &text[..limit];
            // An unbroken word can exceed the whole budget; cut it at a character boundary.
            let end = if next.is_whitespace() || prefix.ends_with(char::is_whitespace) {
                limit
            } else {
                prefix.rfind(char::is_whitespace).unwrap_or(limit)
            };
            text = format!("{}…", text[..end].trim_end());
        }
        item["checked"] = json!(text);
    }

    fn check_evidence(
        &self,
        item: &mut Value,
        confirm: bool,
        history: &impl Fn(HistoryRef<'_>) -> Result<(Option<String>, bool), String>,
    ) -> Result<(), String> {
        let (origin, origin_opened) = history(HistoryRef::Origin(self.id))?;
        let mut only_origin = !self.evidence.is_empty();
        for (index, evidence) in self.evidence.iter().enumerate() {
            match (evidence.kind, &evidence.scope) {
                (Kind::NotFound, Some(Value::String(scope))) if repository_scope(scope) => {}
                (Kind::NotFound, _) => return Err(
                    "not_found evidence needs scope: repository, or the path you searched under"
                        .into(),
                ),
                (_, Some(_)) => return Err("scope is only allowed for not_found evidence".into()),
                _ => {}
            }
            if matches!(evidence.kind, Kind::History) {
                let canonical =
                    opened_citation(history, HistoryRef::Citation(&evidence.reference))?;
                item["evidence"][index]["ref"] = json!(format!("history:{canonical}"));
                only_origin &= Some(canonical) == origin;
            } else {
                only_origin = false;
            }
        }
        if matches!(self.verdict, Verdict::Keep) && only_origin {
            // An origin describes the memory's past, not whether it is still true.
            return Err("the origin shows what was true when the memory was written, not today; cite what you checked for today, or send no evidence and say in checked what you looked at".into());
        }
        if let Some(reference) = origin.filter(|_| !origin_opened) {
            let requires_origin = (self.record_removal() && !confirm)
                || (matches!(self.proof, Proof::Record)
                    && matches!(self.verdict, Verdict::Rewrite));
            if requires_origin {
                return Err(format!("read this memory's origin summary ({reference}) with history_read before you remove or rewrite it on the record"));
            }
        }
        Ok(())
    }

    fn record_removal(&self) -> bool {
        matches!(self.proof, Proof::Record)
            && matches!(
                self.verdict,
                Verdict::Retire | Verdict::Merge | Verdict::End
            )
    }
}

fn opened_citation(
    history: &impl Fn(HistoryRef<'_>) -> Result<(Option<String>, bool), String>,
    citation: HistoryRef<'_>,
) -> Result<String, String> {
    let (reference, opened) = history(citation)?;
    let reference = reference.expect("resolved history citation");
    if !opened {
        return Err(format!("you cited history ref {reference} but did not open it; read it with history_read and send this verdict again, or remove the citation"));
    }
    Ok(reference)
}

fn repository_scope(scope: &str) -> bool {
    use std::path::Component;
    let scope = scope.trim();
    !scope.is_empty()
        && Path::new(scope)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Verdict {
    Keep,
    Shorten,
    Rewrite,
    Merge,
    End,
    Retire,
    Unsure,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Life {
    Short,
    Long,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Proof {
    Code,
    Record,
    Outside,
    None,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    kind: Kind,
    #[serde(rename = "ref")]
    reference: String,
    #[serde(rename = "shows")]
    _shows: String,
    #[serde(default, deserialize_with = "present_value")]
    scope: Option<Value>,
}

fn present_value<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(de).map(Some)
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    #[serde(alias = "code")]
    File,
    Commit,
    Memory,
    History,
    Doc,
    NotFound,
}

pub(super) fn schema(confirm_record_removals: bool, labelled_history: bool) -> Value {
    let history = if labelled_history {
        "history:s2:165002-165159"
    } else {
        "history:165002-165159"
    };
    let mut schema = json!({
        // At least one of verdicts and facts: the submit handler refuses an empty
        // call. No top-level anyOf, because Anthropic refuses one in a tool schema.
        "type":"object", "additionalProperties":false,
        "properties":{"facts":facts::schema(),"verdicts":{"type":"array","minItems":1,"description":"List of one or more verdict objects to record for lab memories.","items":{
            "type":"object","additionalProperties":false,
            "required":["id","verdict","confidence","life","proof","evidence","note"],
            "properties":{
                "id":{"type":"integer","description":"Numeric ID of the lab memory being reviewed."},
                "verdict":{"type":"string","enum":["keep","shorten","rewrite","merge","end","retire","unsure"],"description":"Decision for the memory, from the listed choices."},
                "confidence":{"type":"integer","minimum":1,"maximum":100,"description":"How sure you are that this verdict is right."},
                "into":{"type":"integer","description":"Surviving memory ID, for merge only. The survivor keeps its own text."},
                "new_text":{"type":"string","description":"Revised text, for shorten and rewrite. For merge, only when the surviving memory is outside your set and its text must change; otherwise leave it out and the survivor keeps its text."},
                "life":{"type":"string","enum":["short","long"],"description":"Expected useful life of the memory, either short or long."},
                "proof":{"type":"string","enum":["code","record","outside","none"],"description":"Type of proof for the decision, from the listed choices."},
                "evidence":{"type":"array","description":"List of evidence objects citing what supports the decision.","items":{
                    "type":"object","additionalProperties":false,"required":["kind","ref","shows"],
                    "properties":{
                        "kind":{"type":"string","enum":["file","code","commit","memory","history","doc","not_found"],"description":"Type of source being cited. `code` and `file` mean the same. Use not_found when the proof is that something does not exist."},
                        "ref":{"type":"string","description":format!("Reference identifying the source, such as a file path, commit ID or memory ID. Cite a summary as {history}, using the ref you were shown after `history:`. Cite one of the person's messages the same way, with the message's ref. Either must be one you opened with history_read. For not_found, the search you ran and where you ran it.")},
                        "shows":{"type":"string","description":"One sentence saying what the cited source shows."},
                        "scope":{"type":"string","description":"For not_found only: `repository` when you searched the whole repository, or the path you searched under."}
                    }
                }},
                "note":{"type":"string","description":"One-line note summarizing the decision."},
                "reasoning":{"type":"string","maxLength":1200,"description":"What you checked, what you found, and what would make this verdict wrong."},
                "checked":{"type":"string","description":format!("For keep: say what you looked at for this memory in this session, or `nothing:` and why nothing needed looking at. Recorded on one line, up to {CHECKED_CHARS} characters.")}
            }
        }}}
    });
    if confirm_record_removals {
        schema["properties"]["verdicts"]["items"]["properties"]["confirmed"] = json!({
            "type":"boolean", "description":"Set to true when resending a removal after the tool asks for confirmation."
        });
    }
    schema
}

pub(crate) fn keeper_schema(labelled_history: bool) -> Value {
    let mut schema = schema(false, labelled_history);
    let item = &mut schema["properties"]["verdicts"]["items"];
    item["required"]
        .as_array_mut()
        .expect("verdict required fields")
        .retain(|field| field != "life");
    let props = item["properties"].as_object_mut().expect("verdict fields");
    props.remove("life");
    props.insert("until".into(), json!({"type":"string","minLength":1,"maxLength":200,"description":"For end only: the event with which the memory stops being true."}));
    props.insert("until_date".into(), json!({"type":"string","pattern":"^[0-9]{4}-[0-9]{2}-[0-9]{2}$","description":"For end only: the last day the memory is true, when the date is known."}));
    schema
}

/// Share the lab's verdict and evidence checks, replacing its lifetime field
/// with the keeper's end condition and optional date.
pub(crate) fn check_keeper(
    item: &mut Value,
    ids: &[i64],
    today: chrono::NaiveDate,
    history: &impl Fn(HistoryRef<'_>) -> Result<(Option<String>, bool), String>,
) -> Result<(), String> {
    let mut fields = item
        .as_object()
        .cloned()
        .ok_or("a verdict must be an object")?;
    let until = fields.remove("until");
    let date = fields.remove("until_date");
    if fields.contains_key("life") || fields.contains_key("confirmed") {
        return Err("a keeper verdict has no life or confirmed field".into());
    }
    fields.insert("life".into(), json!("long"));
    let entry: Entry = serde_json::from_value(fields.into()).map_err(|e| e.to_string())?;
    entry.check(ids, item.get("new_text").is_some())?;
    if matches!(entry.verdict, Verdict::End) {
        until
            .as_ref()
            .and_then(Value::as_str)
            .filter(|text| {
                !text.trim().is_empty()
                    && text.chars().count() <= 200
                    && !text.contains(['\n', '\r'])
            })
            .ok_or("until must be one line of 1 to 200 characters")?;
        if let Some(date) = date {
            let date = date
                .as_str()
                .and_then(facts::date)
                .ok_or("until_date must be YYYY-MM-DD")?;
            if date < today {
                return Err("until_date is before today".into());
            }
        }
    } else if until.is_some() || date.is_some() {
        return Err("until and until_date are only allowed for end".into());
    }
    entry.check_evidence(item, false, history)?;
    entry.normalize_checked(item);
    Ok(())
}
