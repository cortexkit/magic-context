//! The two-pass historian's first turn: its envelope, the send record kept
//! before it goes out, and the publication that stores its facts as
//! candidates for the second turn. Ported from the plugin's
//! `memory/turn-one-publication.ts`; every table here is shared with the
//! plugin (`context.db` migration 99).

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use super::stored_text_sql::clear_stage;
use crate::summary::reply_object;

/// Appended to the first turn's prompt; the second turn sees it in the
/// conversation (`HISTORIAN_FORMAT_INSTRUCTION`).
pub const FORMAT_INSTRUCTION: &str = r#"Reply with exactly one JSON object with a result object. On turn one use {"result":{"step":"turn_one","xml":"the complete compartment XML"}}. On turn two use {"result":{"step":"turn_two","decisions":[],"scores":[]}} with the decisions and scores described in the system contract. Do not call tools."#;

/// The summary XML of a first-turn reply: one JSON object whose `result`
/// has `step: "turn_one"` and a string `xml`. Unknown fields are ignored. A
/// reply that is the XML without the object counts too
/// ([`reply_object::bare_xml`]); anything else is no reply.
pub fn parse_reply(text: &str) -> Option<String> {
    parse_reply_for_model(text, None)
}

pub fn parse_reply_for_model(text: &str, model: Option<&str>) -> Option<String> {
    let Ok(reply) = reply_object::read(text) else {
        return reply_object::bare_xml(text, model).map(str::to_owned);
    };
    let result = reply.fields.get("result")?;
    if result.get("step")?.as_str()? != "turn_one" {
        return None;
    }
    let xml = result.get("xml")?.as_str()?;
    // When the JSON was cut short, require the XML's own end marker before
    // handing it to the ordinary XML validator.
    if reply.missing_braces && !xml.trim_end().ends_with("</output>") {
        return None;
    }
    reply.log_recovery(model);
    Some(xml.to_owned())
}

/// The lane a send record names in its `request_json`. The plugin's
/// records also name a dormant lane for its one-turn summarizer; ck-mc runs
/// only the two-turn historian, whose facts become candidates for the second
/// turn.
const LANE: &str = "enabled";

pub use crate::context_db::first_turn::{commit, Committed, Publication, Send};

/// What a send record names.
pub struct SendInput<'a> {
    pub project: &'a str,
    pub session: &'a str,
    pub harness: &'a str,
    pub carrier: &'a str,
    pub chunk: (u64, u64),
    /// The model and routing decision the turn runs on, which the second
    /// turn and its checks reuse.
    pub model: Value,
    pub child: &'a str,
    /// What a later module process needs to use the run's answer without
    /// sending the prompt again.
    pub shape: &'a Shape,
}

/// How a first turn was built and asked, kept in its send record so that a
/// module process started after the send can use the run's answer exactly
/// as the process that sent it would have ([`super::super::follow`]).
/// Numbers, names and a digest only: the record never holds chat text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shape {
    /// The token budget the chunk's text was cut to.
    pub chunk_tokens: u64,
    /// Messages past the chunk were left out to stay within the budget.
    pub has_more: bool,
    /// The validation options the reply is checked with.
    pub emergency: bool,
    pub force_keep_last_compartment: bool,
    pub memory_enabled: bool,
    pub auto_promote: bool,
    /// The route the model was picked on, which names the token counter.
    pub route_key: String,
    /// The harness the child session runs under.
    pub child_harness: String,
    pub context_window: u64,
    pub output_tokens: u64,
    pub service_tier: Option<String>,
    /// The system prompt and the first-turn prompt, counted: the second
    /// turn fits its prompt beside them.
    pub system_tokens: u64,
    pub prompt_tokens: u64,
    /// The memory pack whose prompts the turn ran with.
    pub memory_pack: Option<String>,
    pub memory_pack_digest: Option<String>,
    /// A digest of the chunk's messages (ordinal, id and content digest of
    /// each), so a later process can tell the same messages from changed ones.
    pub source_digest: String,
    /// The first ordinal of the protected tail when the turn was built: the
    /// messages were read up to it and the prompt was fitted with it, so a
    /// later process rebuilds the same prompt from the same range.
    pub until: u64,
    /// The run was started by "Summarize history" (the wrap-up): a
    /// publication from it counts as that wrap-up's run, as for the run that
    /// was sent.
    pub wrapup: bool,
    /// The floor lift the run spent when it started, if it spent one: a run
    /// a later process gives up gives it back.
    pub floor_lift: Option<FloorLift>,
    pub payer: crate::client::Payer,
}

/// A floor lift a run spent: the mark it took (an ordinal and a message
/// id), and the id of the prompt the floor was lifted for before the run.
/// Ids only, no text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FloorLift {
    pub mark: Option<(u64, String)>,
    pub lifted_before: Option<String>,
}

impl FloorLift {
    fn value(&self) -> Value {
        json!({"mark": self.mark, "liftedBefore": self.lifted_before})
    }

    fn read(value: &Value) -> Option<Self> {
        let mark = match &value["mark"] {
            Value::Null => None,
            mark => Some((mark[0].as_u64()?, mark[1].as_str()?.to_owned())),
        };
        let lifted_before = match &value["liftedBefore"] {
            Value::Null => None,
            before => Some(before.as_str()?.to_owned()),
        };
        Some(Self {
            mark,
            lifted_before,
        })
    }
}

impl Shape {
    pub(in crate::summary) fn write(&self, request: &mut Value) {
        let fields = json!({
            "chunkTokens": self.chunk_tokens,
            "hasMore": self.has_more,
            "emergency": self.emergency,
            "forceKeepLastCompartment": self.force_keep_last_compartment,
            "memoryEnabled": self.memory_enabled,
            "autoPromote": self.auto_promote,
            "routeKey": self.route_key,
            "childHarness": self.child_harness,
            "contextWindow": self.context_window,
            "outputTokens": self.output_tokens,
            "serviceTier": self.service_tier,
            "systemTokens": self.system_tokens,
            "promptTokens": self.prompt_tokens,
            "memoryPack": self.memory_pack,
            "sourceDigest": self.source_digest,
            "until": self.until,
            "wrapup": self.wrapup,
            "floorLift": self.floor_lift.as_ref().map(FloorLift::value),
            "moduleRun": module_run(),
        });
        if let (Some(request), Value::Object(fields)) = (request.as_object_mut(), fields) {
            request.extend(fields);
            if !self.payer.is_unnamed() {
                request.insert("payer".into(), json!(self.payer));
            }
            if let Some(digest) = &self.memory_pack_digest {
                request.insert(super::pack_authority::PACK_DIGEST.into(), json!(digest));
            }
        }
    }

    pub(in crate::summary) fn read(request: &Value) -> Option<Self> {
        let number = |key: &str| request.get(key)?.as_u64();
        let flag = |key: &str| request.get(key)?.as_bool();
        let text = |key: &str| request.get(key)?.as_str().map(str::to_owned);
        Some(Self {
            payer: request.get("payer").map_or_else(
                || Some(crate::client::Payer::Unnamed),
                |payer| serde_json::from_value(payer.clone()).ok(),
            )?,
            chunk_tokens: number("chunkTokens")?,
            has_more: flag("hasMore")?,
            emergency: flag("emergency")?,
            force_keep_last_compartment: flag("forceKeepLastCompartment")?,
            memory_enabled: flag("memoryEnabled")?,
            auto_promote: flag("autoPromote")?,
            route_key: text("routeKey")?,
            child_harness: text("childHarness")?,
            context_window: number("contextWindow")?,
            output_tokens: number("outputTokens")?,
            service_tier: text("serviceTier"),
            system_tokens: number("systemTokens")?,
            prompt_tokens: number("promptTokens")?,
            memory_pack: text("memoryPack"),
            memory_pack_digest: request
                .get(super::pack_authority::PACK_DIGEST)
                .map(|value| value.as_str().unwrap_or_default().to_owned()),
            source_digest: text("sourceDigest")?,
            until: number("until")?,
            wrapup: flag("wrapup")?,
            // Present in every record this build writes: `null` when the run
            // spent no lift.
            floor_lift: match request.get("floorLift")? {
                Value::Null => None,
                lift => Some(FloorLift::read(lift)?),
            },
        })
    }
}

/// This module process's id, written into every send record it keeps, so a
/// later process can tell records it inherited from records of its own runs.
pub(in crate::summary) fn module_run() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(uuid)
}

/// The digest [`Shape::source_digest`] keeps for `entries` from `from`
/// through `through`.
pub(in crate::summary) fn source_digest(
    entries: &[cortexkit_role_compaction::read::Entry],
    from: u64,
    through: u64,
) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    for entry in entries
        .iter()
        .filter(|entry| (from..=through).contains(&entry.ordinal))
    {
        digest.update(
            json!([entry.ordinal, entry.mid, entry.digest])
                .to_string()
                .as_bytes(),
        );
        digest.update(b"\n");
    }
    format!("{:x}", digest.finalize())
}

/// Keep the send record before the first turn goes out, in one transaction:
/// the session's uncommitted publication is reused, so one chunk publishes
/// under one id however many sends it takes; `run_attempt` is its highest
/// plus one; older sends of it that never published are superseded.
///
/// The record stays `sending` until the runner names the send's run
/// ([`Dispatch::record`]), then `dispatched`. A record in `sending` from an
/// earlier process holds new automatic sends until the chat has new work.
/// A `dispatched` record can be followed by its run's id instead.
pub fn allocate(
    conn: &mut Connection,
    input: &SendInput<'_>,
    now_ms: i64,
) -> rusqlite::Result<Send> {
    allocate_for_owner(conn, input, now_ms, None, None)
}

pub(in crate::summary) fn allocate_for_owner(
    conn: &mut Connection,
    input: &SendInput<'_>,
    now_ms: i64,
    agent: Option<&str>,
    newest_at_send: Option<u64>,
) -> rusqlite::Result<Send> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        &format!(
            "UPDATE memory_stage_attempts SET state = 'superseded', {}
             WHERE project_path = ?1 AND session_id = ?2 AND harness = ?3 AND carrier = ?4
                AND stage = 'turn_one' AND state IN ('dispatched', 'sending', 'replied')
                AND (?5 IS NULL OR json_extract(request_json, '$.agentMemoryOwner') = ?5)",
            clear_stage("1")
        ),
        params![
            input.project,
            input.session,
            input.harness,
            input.carrier,
            agent
        ],
    )?;
    let reusable: Option<String> = tx
        .query_row(
            "SELECT p.publication_id FROM memory_publications p
             WHERE p.project_path = ?1 AND p.source_session_id = ?2 AND p.commit_order IS NULL
               AND EXISTS (SELECT 1 FROM memory_stage_attempts s
                           WHERE s.publication_id = p.publication_id AND s.stage = 'turn_one'
                              AND s.session_id = p.source_session_id AND s.harness = ?3
                              AND (?4 IS NULL OR json_extract(s.request_json, '$.agentMemoryOwner') = ?4))
             ORDER BY p.rowid DESC LIMIT 1",
            params![input.project, input.session, input.harness, agent],
            |row| row.get(0),
        )
        .optional()?;
    let publication_id = match reusable {
        Some(id) => id,
        None => {
            let id = uuid();
            tx.execute(
                "INSERT INTO memory_publications(publication_id, project_path, source_session_id)
                 VALUES (?1, ?2, ?3)",
                params![id, input.project, input.session],
            )?;
            id
        }
    };
    let run_attempt: i64 = tx.query_row(
        "SELECT COALESCE(MAX(run_attempt), 0) + 1 FROM memory_stage_attempts
         WHERE project_path = ?1 AND publication_id = ?2 AND stage = 'turn_one'",
        params![input.project, publication_id],
        |row| row.get(0),
    )?;
    let stage_key = json!([input.project, publication_id, run_attempt, "turn_one"]).to_string();
    let mut request = json!({
        "lane": LANE,
        "chunkStart": input.chunk.0,
        "chunkEnd": input.chunk.1,
        "model": input.model,
    });
    input.shape.write(&mut request);
    if let Some(newest) = newest_at_send {
        request["newestAtSend"] = json!(newest);
    }
    if let Some(agent) = agent {
        // Distinguish new agent work from any project registered under the
        // same string before the registry reserved the agent namespace.
        request["agentMemoryOwner"] = json!(agent);
    }
    tx.execute(
        "INSERT INTO memory_stage_attempts
            (stage_key, project_path, publication_id, run_attempt, stage, session_id, harness,
             carrier, state, request_json, child_session_id, started_at)
         VALUES (?1, ?2, ?3, ?4, 'turn_one', ?5, ?6, ?7, 'sending', ?8, ?9, ?10)",
        params![
            stage_key,
            input.project,
            publication_id,
            run_attempt,
            input.session,
            input.harness,
            input.carrier,
            request.to_string(),
            input.child,
            now_ms,
        ],
    )?;
    tx.commit()?;
    Ok(Send {
        publication_id,
        run_attempt,
        stage_key,
        chunk: input.chunk,
    })
}

/// Where a first turn's send record is kept, so the run's id is written
/// into it as soon as the runner names the run.
#[derive(Clone, Copy)]
pub struct Dispatch<'a> {
    pub db: &'a crate::context_db::ContextDb,
    pub stage_key: &'a str,
    /// The options the reply will be validated with: part of the identity
    /// of the question that is recorded beside the run's id.
    pub options: crate::summary::validate::ValidateOptions,
    pub newest_at_send: u64,
}

/// What a first turn's send carried that a later process cannot build again
/// from the store: the sampling temperature it was sent with (`None` when it
/// carried none, because the runner declared none), and whether it was a
/// resend after a proven non-delivery, which leaves out the creation-only
/// tool list. Kept with the run's id, so a follower rebuilds the same send
/// without asking the runner.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sent {
    pub temperature: Option<serde_json::Number>,
    pub tools_removed: bool,
}

impl Dispatch<'_> {
    /// Record that the runner named `run_id` for the send in `child`, with
    /// `send_digest`, the identity of what was sent
    /// ([`crate::summary::run::send_identity`]), and what the send carried
    /// (`sent`). One single-row update; a failure is logged and leaves the
    /// record as it was, so a later module process cannot follow this run.
    pub(crate) fn record(
        &self,
        child: &str,
        send_id: &str,
        run_id: Option<&str>,
        send_digest: &str,
        sent: &Sent,
    ) {
        if let Err(error) = self.db.with_connection(|conn| {
            let tx = conn.unchecked_transaction()?;
            dispatched(
                &tx,
                self.stage_key,
                child,
                run_id.unwrap_or_default(),
                send_digest,
                sent,
            )?;
            tx.execute(
                "UPDATE memory_stage_attempts
                 SET request_json = json_set(request_json, '$.sendId', ?2, '$.newestAtSend', json(?3))
                 WHERE stage_key = ?1 AND state = 'dispatched'",
                params![self.stage_key, send_id, self.newest_at_send.to_string()],
            )?;
            tx.commit()
        }) {
            tracing::warn!(target: "mc_module::summary::two_pass::turn_one",
                stage = %self.stage_key,
                %error,
                "ck-mc: historian: recording a first turn's run id failed"
            );
        }
    }
}

/// The runner named `run_id` for the send of `stage_key` in `child`: keep
/// both, with the identity of what was sent and what it carried, and mark
/// the send `dispatched`. A retry in another child names a new run, which
/// replaces the one before it.
pub fn dispatched(
    conn: &Connection,
    stage_key: &str,
    child: &str,
    run_id: &str,
    send_digest: &str,
    sent: &Sent,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE memory_stage_attempts
         SET state = 'dispatched', child_session_id = ?2,
             request_json = json_set(request_json, '$.runId', ?3, '$.sendDigest', ?4,
                                     '$.sentTemperature', json(?5), '$.toolsRemoved', json(?6))
         WHERE stage_key = ?1 AND stage = 'turn_one' AND state IN ('sending', 'dispatched')",
        params![
            stage_key,
            child,
            run_id,
            send_digest,
            json!(sent.temperature).to_string(),
            json!(sent.tools_removed).to_string(),
        ],
    )
}

pub use crate::context_db::first_turn::supersede;

/// Close the send and save its gate together, before another process can read it.
pub(in crate::summary) fn lose(
    conn: &Connection,
    stage: &str,
    gate: &crate::summary::payer::Gate,
) -> rusqlite::Result<bool> {
    let tx = conn.unchecked_transaction()?;
    let closed = lose_in(&tx, stage, gate)?;
    tx.commit()?;
    Ok(closed)
}

fn lose_in(
    tx: &rusqlite::Transaction<'_>,
    stage: &str,
    gate: &crate::summary::payer::Gate,
) -> rusqlite::Result<bool> {
    if !supersede(tx, stage)? {
        return Ok(false);
    }
    tx.execute(
        "UPDATE memory_stage_attempts
         SET request_json = json_set(CASE WHEN json_valid(request_json) THEN request_json ELSE '{}' END,
                                    '$.payerGate', json(?2)) WHERE stage_key = ?1",
        params![
            stage,
            serde_json::to_string(gate).expect("summary gate serializes")
        ],
    )?;
    Ok(true)
}

pub(in crate::summary) fn lower_lost(
    conn: &mut Connection,
    stage: &str,
    gate: &crate::summary::payer::Gate,
    newest: u64,
) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if !lose_in(&tx, stage, gate)? {
        // Notice writes can finish out of order. Never raise a saved boundary.
        tx.execute(
            "UPDATE memory_stage_attempts
             SET request_json = json_set(request_json, '$.payerGate.newest', json(?2))
             WHERE stage_key = ?1 AND json_valid(request_json)
               AND json_extract(request_json, '$.payerGate.state') = 'lost'
               AND json_extract(request_json, '$.payerGate.newest') > CAST(?2 AS NUMERIC)",
            params![stage, newest.to_string()],
        )?;
    }
    tx.commit()
}

pub(in crate::summary) fn lost_gate(request: &Value) -> crate::summary::payer::Gate {
    crate::summary::payer::Gate::Lost {
        // Older builds stored the newest message ordinal only after the runner
        // named the run. Fall back to a boundary the older record actually kept.
        newest: request["newestAtSend"]
            .as_u64()
            .or_else(|| request["until"].as_u64())
            .or_else(|| request["chunkEnd"].as_u64())
            .unwrap_or_default(),
        by_person: request["wrapup"].as_bool().unwrap_or_default(),
    }
}

/// A first turn whose run an earlier module process started and never read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dispatched {
    pub send: Send,
    pub run_id: String,
    pub send_id: Option<String>,
    pub newest_at_send: u64,
    pub wrapup: bool,
    /// The identity of what was sent, written with the run's id; `None` in a
    /// record that lacks it.
    pub send_digest: Option<String>,
    /// What the send carried ([`Sent`]); `None` in a record that lacks it.
    pub sent: Option<Sent>,
    pub child: String,
    pub started_at: i64,
    /// The model and routing decision it ran on, as [`SendInput::model`].
    pub model: Value,
    /// `None` when the record lacks a field recovery needs.
    pub shape: Option<Shape>,
    /// The memory pack the record names, as the second turn reads it.
    pub memory_pack: Option<String>,
    pub agent_memory_owner: Option<String>,
    /// Recovery passes already started for it.
    pub visits: i64,
}

/// The first turns left open in `dispatched` by ck-mc, as `(session,
/// harness, carrier, stage_key)`, oldest first. Read once when a module
/// process starts, so a session's Setup never scans the table: a record a
/// process writes after this read is its own and never followed by it.
pub fn open_at_start(conn: &Connection) -> rusqlite::Result<Vec<(String, String, String, String)>> {
    conn.prepare(
        "SELECT session_id, harness, carrier, stage_key FROM memory_stage_attempts
         WHERE stage = 'turn_one' AND state = 'dispatched' AND carrier LIKE 'ck-mc:%'
         ORDER BY started_at, rowid",
    )?
    .query_map([], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })?
    .collect()
}

/// The first turn `stage_key` names, while it is still `dispatched` and was
/// sent by another module process than this one.
pub(in crate::summary) enum Open {
    Dispatched(Box<Dispatched>),
    Incomplete(crate::summary::payer::Gate),
}

pub fn inherited(conn: &Connection, stage_key: &str) -> rusqlite::Result<Option<Dispatched>> {
    Ok(match open_record(conn, stage_key)? {
        Some(Open::Dispatched(record)) => Some(*record),
        _ => None,
    })
}

pub(in crate::summary) fn open_record(
    conn: &Connection,
    stage_key: &str,
) -> rusqlite::Result<Option<Open>> {
    let row: Option<(String, String, i64, Option<String>, i64, String)> = conn
        .query_row(
            "SELECT stage_key, publication_id, run_attempt, child_session_id, started_at, request_json
             FROM memory_stage_attempts
             WHERE stage_key = ?1 AND stage = 'turn_one' AND state = 'dispatched'",
            params![stage_key],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((stage_key, publication_id, run_attempt, child, started_at, request)) = row else {
        return Ok(None);
    };
    let request: Value = serde_json::from_str(&request).unwrap_or(Value::Null);
    if request["moduleRun"].as_str() == Some(module_run())
        && request["payerGate"]["state"] != "resting"
    {
        return Ok(None);
    }
    let (Some(run_id), Some(child), Some(start), Some(end)) = (
        request["runId"].as_str(),
        child,
        request["chunkStart"].as_u64(),
        request["chunkEnd"].as_u64(),
    ) else {
        return Ok(Some(Open::Incomplete(lost_gate(&request))));
    };
    Ok(Some(Open::Dispatched(Box::new(Dispatched {
        agent_memory_owner: request["agentMemoryOwner"].as_str().map(str::to_owned),
        send: Send {
            publication_id,
            run_attempt,
            stage_key,
            chunk: (start, end),
        },
        run_id: run_id.to_owned(),
        send_id: request["sendId"].as_str().map(str::to_owned),
        newest_at_send: request["newestAtSend"].as_u64().unwrap_or(end),
        wrapup: request["wrapup"].as_bool().unwrap_or_default(),
        send_digest: request
            .get("sendDigest")
            .and_then(Value::as_str)
            .map(str::to_owned),
        sent: match (
            request.get("sentTemperature"),
            request["toolsRemoved"].as_bool(),
        ) {
            (Some(Value::Null), Some(tools_removed)) => Some(Sent {
                temperature: None,
                tools_removed,
            }),
            (Some(Value::Number(temperature)), Some(tools_removed)) => Some(Sent {
                temperature: Some(temperature.clone()),
                tools_removed,
            }),
            _ => None,
        },
        child,
        started_at,
        model: request["model"].clone(),
        shape: Shape::read(&request),
        memory_pack: request
            .get("memoryPack")
            .and_then(Value::as_str)
            .map(str::to_owned),
        visits: request["recoveryVisits"].as_i64().unwrap_or(0),
    }))))
}

/// A random UUID v4 in its canonical text form.
pub fn uuid() -> String {
    let bytes: [u8; 16] = rand_bytes();
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-4{}-{:x}{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        (bytes[8] & 0x3) | 0x8,
        &hex[17..20],
        &hex[20..32]
    )
}

fn rand_bytes() -> [u8; 16] {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seed = format!(
        "{}:{:?}:{}",
        std::process::id(),
        std::time::SystemTime::now(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let digest = Sha256::digest(seed.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes
}

#[cfg(any(test, feature = "test-support"))]
#[path = "turn_one_fixture.rs"]
pub mod fixture;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_brace_repair_requires_the_xml_end_marker() {
        let incomplete_xml = json!({"result":{"step":"turn_one","xml":"<output/>"}}).to_string();
        assert_eq!(parse_reply(&incomplete_xml).as_deref(), Some("<output/>"));
        assert!(parse_reply(incomplete_xml.strip_suffix('}').unwrap()).is_none());

        let complete_xml = "<output></output> \n";
        let text = json!({"result":{"step":"turn_one","xml": complete_xml}}).to_string();
        assert_eq!(
            parse_reply(text.strip_suffix("}}").unwrap()).as_deref(),
            Some(complete_xml)
        );
        assert!(parse_reply(&format!("{{}}{text}")).is_none());
        // The XML alone counts too, without the text around it.
        assert_eq!(
            parse_reply(complete_xml).as_deref(),
            Some(complete_xml.trim_end())
        );
        let wrong_step = text.replace("turn_one", "turn_two");
        assert!(parse_reply(wrong_step.strip_suffix('}').unwrap()).is_none());
    }

    /// A small local model's real answer, with a made-up person's chat.
    #[test]
    fn a_recorded_reply_of_bare_xml_is_a_summary() {
        let text = include_str!("../../../testdata/turn-one-bare-xml.txt");
        let xml = parse_reply(text).unwrap();
        let output = crate::summary::validate::parse_compartment_output(&xml).unwrap();
        let ranges: Vec<_> = output
            .compartments
            .iter()
            .map(|compartment| (compartment.start_message, compartment.end_message))
            .collect();
        assert_eq!(ranges, [(29, 64)]);
    }
}
