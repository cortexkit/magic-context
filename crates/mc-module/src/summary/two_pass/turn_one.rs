//! The two-pass historian's first turn: its envelope, the send record kept
//! before it goes out, and the publication that stores its facts as
//! candidates for the second turn. Ported from the plugin's
//! `memory/turn-one-publication.ts`; every table here is shared with the
//! plugin (`context.db` migration 99).

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

use super::stored_text::clear_stage;
use crate::summary::chunk::PrintedBlock;
use crate::summary::reply_object;
use crate::summary::validate::{resolve_fact_anchor, FactCandidate};

/// Appended to the first turn's prompt; the second turn sees it in the
/// conversation (`HISTORIAN_FORMAT_INSTRUCTION`).
pub const FORMAT_INSTRUCTION: &str = r#"Reply with exactly one JSON object with a result object. On turn one use {"result":{"step":"turn_one","xml":"the complete compartment XML"}}. On turn two use {"result":{"step":"turn_two","decisions":[],"scores":[]}} with the decisions and scores described in the system contract. Do not call tools."#;

/// The summary XML of a first-turn reply: one JSON object whose `result`
/// has `step: "turn_one"` and a string `xml`. Unknown fields are ignored;
/// anything else is no reply (`parseEnabledTurnOne`).
pub fn parse_reply(text: &str) -> Option<String> {
    parse_reply_for_model(text, None)
}

pub(in crate::summary) fn parse_reply_for_model(text: &str, model: Option<&str>) -> Option<String> {
    let reply = reply_object::read(text).ok()?;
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

/// The send record kept before a first turn goes out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Send {
    pub publication_id: String,
    pub run_attempt: i64,
    pub stage_key: String,
    /// The chunk's first and last ordinal.
    pub chunk: (u64, u64),
}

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
/// earlier module process is superseded here and the chunk sent again; one
/// in `dispatched` is followed by its run's id instead
/// ([`super::super::follow`]).
pub fn allocate(
    conn: &mut Connection,
    input: &SendInput<'_>,
    now_ms: i64,
) -> rusqlite::Result<Send> {
    allocate_for_owner(conn, input, now_ms, None)
}

pub(in crate::summary) fn allocate_for_owner(
    conn: &mut Connection,
    input: &SendInput<'_>,
    now_ms: i64,
    agent: Option<&str>,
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
pub(crate) struct Dispatch<'a> {
    pub db: &'a crate::context_db::ContextDb,
    pub stage_key: &'a str,
    /// The options the reply will be validated with: part of the identity
    /// of the question that is recorded beside the run's id.
    pub options: crate::summary::validate::ValidateOptions,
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
    /// record as it was, so a later module process sends the chunk again as
    /// before.
    pub(crate) fn record(&self, child: &str, run_id: &str, send_digest: &str, sent: &Sent) {
        if let Err(error) = self.db.with_connection(|conn| {
            dispatched(conn, self.stage_key, child, run_id, send_digest, sent)
        }) {
            tracing::warn!(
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

/// Give up an open send record: the next pass sends its chunk again.
/// Returns whether it was still open.
pub fn supersede(conn: &Connection, stage_key: &str) -> rusqlite::Result<bool> {
    conn.execute(
        &format!(
            "UPDATE memory_stage_attempts SET state = 'superseded', {}
             WHERE stage_key = ?1 AND stage = 'turn_one' AND state IN ('sending', 'dispatched')",
            clear_stage("1")
        ),
        params![stage_key],
    )
    .map(|changed| changed > 0)
}

/// A first turn whose run an earlier module process started and never read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dispatched {
    pub send: Send,
    pub run_id: String,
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
pub fn inherited(conn: &Connection, stage_key: &str) -> rusqlite::Result<Option<Dispatched>> {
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
    if request["moduleRun"].as_str() == Some(module_run()) {
        return Ok(None);
    }
    let (Some(run_id), Some(child), Some(start), Some(end)) = (
        request["runId"].as_str(),
        child,
        request["chunkStart"].as_u64(),
        request["chunkEnd"].as_u64(),
    ) else {
        return Ok(None);
    };
    Ok(Some(Dispatched {
        agent_memory_owner: request["agentMemoryOwner"].as_str().map(str::to_owned),
        send: Send {
            publication_id,
            run_attempt,
            stage_key,
            chunk: (start, end),
        },
        run_id: run_id.to_owned(),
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
    }))
}

/// A random UUID v4 in its canonical text form.
pub(in crate::summary) fn uuid() -> String {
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

/// What a first turn publishes besides its summaries.
#[derive(Clone, Debug)]
pub struct Publication {
    pub send: Send,
    pub project: String,
    pub session: String,
    /// The printed lines the summarizer saw whole.
    pub blocks: Vec<PrintedBlock>,
    /// The facts of the reply, kept as candidates. Empty with memory off,
    /// when the first turn asks for no facts.
    pub candidates: Vec<FactCandidate>,
}

/// What [`commit`] stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Committed {
    pub commit_order: i64,
    pub candidates: usize,
    pub anchored: usize,
    pub blocks: usize,
    dropped_outside_span: usize,
    skipped_unpromotable: usize,
    skipped_existing: usize,
}

impl Committed {
    pub(crate) fn log_facts(&self, publication: &Publication) {
        tracing::info!(
            publication_id = publication.send.publication_id.as_str(),
            run_attempt = publication.send.run_attempt,
            candidate_facts = publication.candidates.len(),
            facts_stored = self.candidates,
            facts_stored_unknown_evidence = self.candidates - self.anchored,
            facts_dropped_outside_span = self.dropped_outside_span,
            facts_skipped_unpromotable = self.skipped_unpromotable,
            facts_skipped_existing = self.skipped_existing,
            "ck-mc: [historian] Stored candidate facts"
        );
    }
}

/// Why a publication can never be committed: trying it again changes nothing.
#[derive(Debug)]
pub(crate) struct Unpublishable(String);

impl std::fmt::Display for Unpublishable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unpublishable {}

/// Commit a first turn's publication inside the transaction that stores its
/// summaries (`compartment_ids` and `ranges`, in reply order): the
/// publication commits exactly once with the next commit order, the send
/// becomes `published`, each new summary is counted once in the activity
/// ledger, and the facts become candidates with the lines they cite. Fails
/// with [`Unpublishable`] when the publication already committed or its send
/// was released, which rolls the summaries back too.
pub fn commit(
    tx: &Transaction<'_>,
    publication: &Publication,
    compartment_ids: &[i64],
    ranges: &[(u64, u64)],
    now_ms: i64,
) -> rusqlite::Result<Committed> {
    let send = &publication.send;
    let state: Option<String> = tx
        .query_row(
            "SELECT state FROM memory_stage_attempts WHERE stage_key = ?1",
            params![send.stage_key],
            |row| row.get(0),
        )
        .optional()?;
    if matches!(state.as_deref(), Some("revoked" | "expired" | "superseded")) {
        return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
            Unpublishable("the first turn's send was released before publication".into()),
        )));
    }
    let changed = tx.execute(
        "UPDATE memory_publications
         SET commit_order = (SELECT COALESCE(MAX(commit_order), 0) + 1 FROM memory_publications),
             committed_at = ?1
         WHERE publication_id = ?2 AND commit_order IS NULL",
        params![now_ms, send.publication_id],
    )?;
    if changed != 1 {
        return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
            Unpublishable(format!(
                "memory publication {} is already committed",
                send.publication_id
            )),
        )));
    }
    let commit_order: i64 = tx.query_row(
        "SELECT commit_order FROM memory_publications WHERE publication_id = ?1",
        params![send.publication_id],
        |row| row.get(0),
    )?;
    tx.execute(
        "UPDATE memory_stage_attempts SET state = 'published' WHERE stage_key = ?1",
        params![send.stage_key],
    )?;
    tx.execute(
        &format!(
            "UPDATE memory_stage_attempts SET state = 'superseded', {}
             WHERE project_path = ?1 AND publication_id = ?2 AND stage = 'turn_one'
               AND state = 'dispatched' AND stage_key IS NOT ?3",
            clear_stage("1")
        ),
        params![publication.project, send.publication_id, send.stage_key],
    )?;
    for id in compartment_ids {
        tx.execute(
            "INSERT OR IGNORE INTO memory_activity_ledger(project_path, publication_id, compartment_id, committed_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![publication.project, send.publication_id, id, now_ms],
        )?;
    }
    let mut committed = Committed {
        commit_order,
        ..Committed::default()
    };
    if ranges.is_empty() {
        return Ok(committed);
    }
    // Summaries are contiguous: a cited range outside their outer bounds
    // points at an unpublished tail, and its fact is dropped.
    let published = (
        ranges.iter().map(|range| range.0).min().unwrap_or(0),
        ranges.iter().map(|range| range.1).max().unwrap_or(0),
    );
    let printed: Vec<(u64, u64)> = publication
        .blocks
        .iter()
        .map(|block| (block.start, block.end))
        .collect();
    for (index, fact) in publication.candidates.iter().enumerate() {
        // No category check here: validation admitted each fact under a
        // fact category of the session's profile.
        if fact.content.trim().is_empty() {
            committed.skipped_unpromotable += 1;
            continue;
        }
        if fact.source_ranges.iter().any(|range| {
            range.start.min(range.end) < published.0 || range.start.max(range.end) > published.1
        }) {
            committed.dropped_outside_span += 1;
            continue;
        }
        let resolved = resolve_fact_anchor(fact, ranges, &printed, send.chunk);
        let compartment = resolved
            .as_ref()
            .and_then(|resolved| compartment_ids.get(resolved.compartment_index as usize - 1));
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO memory_pending_facts
                (project_path, publication_id, fact_index, compartment_id, category, content,
                 anchor_known, state, fact_attempts, reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'retryable', 0, NULL)",
            params![
                publication.project,
                send.publication_id,
                index as i64,
                compartment,
                fact.category,
                fact.content,
                i64::from(resolved.is_some()),
            ],
        )?;
        if inserted != 1 {
            committed.skipped_existing += 1;
            continue;
        }
        committed.candidates += 1;
        let Some(resolved) = resolved else {
            continue;
        };
        committed.anchored += 1;
        let fact_id = tx.last_insert_rowid();
        for range in &fact.source_ranges {
            let selected: Vec<&PrintedBlock> = resolved
                .block_indexes
                .iter()
                .map(|index| &publication.blocks[*index])
                .filter(|block| block.start >= range.start && block.end <= range.end)
                .collect();
            let role = if selected.iter().all(|block| block.role == selected[0].role) {
                selected[0].role.clone()
            } else {
                "mixed".to_owned()
            };
            let parts: Vec<String> = if role == "mixed" {
                selected
                    .iter()
                    .map(|block| {
                        let span = if block.start == block.end {
                            block.start.to_string()
                        } else {
                            format!("{}-{}", block.start, block.end)
                        };
                        format!(
                            "[{span}] {}: {}",
                            block.role,
                            super::join_evidence_parts(&block.parts)
                        )
                    })
                    .collect()
            } else {
                selected
                    .iter()
                    .flat_map(|block| block.parts.clone())
                    .collect()
            };
            committed.blocks += tx.execute(
                "INSERT OR IGNORE INTO memory_fact_blocks
                    (publication_id, source_session_id, start_ordinal, end_ordinal, role, parts_json, joined_text)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    send.publication_id,
                    publication.session,
                    range.start as i64,
                    range.end as i64,
                    role,
                    serde_json::to_string(&parts).expect("strings serialize"),
                    super::join_evidence_parts(&parts),
                ],
            )?;
            let block_id: i64 = tx.query_row(
                "SELECT id FROM memory_fact_blocks
                 WHERE publication_id = ?1 AND start_ordinal = ?2 AND end_ordinal = ?3",
                params![send.publication_id, range.start as i64, range.end as i64],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO memory_fact_block_links(fact_id, block_id) VALUES (?1, ?2)",
                params![fact_id, block_id],
            )?;
        }
    }
    Ok(committed)
}

/// Drop the candidate facts of a session's summaries from `sequence` on, with
/// the evidence only they cite, before a revert deletes those summaries: what
/// the person took back must not become a memory of the project. A fact no
/// line anchors to one summary goes when any summary of its publication does.
/// A fact already sent to a second turn, whose reply decides what becomes of
/// it, goes too: the reply can then write nothing for it, because applying a
/// decision checks that the send still holds the fact. A fact already decided
/// stays, as the memory made from it does. Returns
/// the projects that lost candidates.
pub(crate) fn withdraw(
    tx: &Connection,
    harness: &str,
    session: &str,
    sequence: i64,
) -> rusqlite::Result<Vec<String>> {
    let found: Vec<(i64, String)> = tx
        .prepare(
            "SELECT DISTINCT f.id, f.project_path FROM compartments c
               JOIN memory_activity_ledger l ON l.compartment_id = c.id
               JOIN memory_publications p ON p.publication_id = l.publication_id
                AND p.source_session_id = c.session_id
               JOIN memory_pending_facts f ON f.publication_id = p.publication_id
              WHERE c.session_id = ?1 AND c.harness = ?2 AND c.sequence >= ?3
                AND f.state IN ('retryable', 'in_flight')
                AND (f.compartment_id IS NULL OR f.compartment_id = c.id)",
        )?
        .query_map(params![session, harness, sequence], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let facts = json!(found.iter().map(|(id, _)| id).collect::<Vec<_>>()).to_string();
    let blocks: Vec<i64> = tx
        .prepare(
            "SELECT DISTINCT block_id FROM memory_fact_block_links
              WHERE fact_id IN (SELECT value FROM json_each(?1))",
        )?
        .query_map([&facts], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    tx.execute(
        "DELETE FROM memory_fact_block_links WHERE fact_id IN (SELECT value FROM json_each(?1))",
        [&facts],
    )?;
    tx.execute(
        "DELETE FROM memory_pending_facts WHERE id IN (SELECT value FROM json_each(?1))",
        [&facts],
    )?;
    tx.execute(
        "DELETE FROM memory_fact_blocks WHERE id IN (SELECT value FROM json_each(?1))
          AND NOT EXISTS (SELECT 1 FROM memory_fact_block_links l
                           WHERE l.block_id = memory_fact_blocks.id)",
        [json!(blocks).to_string()],
    )?;
    let mut projects: Vec<String> = found.into_iter().map(|(_, project)| project).collect();
    projects.sort();
    projects.dedup();
    Ok(projects)
}

#[cfg(test)]
#[path = "turn_one_fixture.rs"]
pub(crate) mod fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::summary::validate::FactSourceRange;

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
        let wrong_step = text.replace("turn_one", "turn_two");
        assert!(parse_reply(wrong_step.strip_suffix('}').unwrap()).is_none());
    }

    #[test]
    fn fact_links_never_borrow_a_block_from_another_publication() {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let tx = conn.transaction().unwrap();
        for id in ["first", "second"] {
            tx.execute("INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES (?1,'project','session')", [id]).unwrap();
            let publication = Publication {
                send: Send {
                    publication_id: id.into(),
                    run_attempt: 1,
                    stage_key: id.into(),
                    chunk: (1, 3),
                },
                project: "project".into(),
                session: "session".into(),
                blocks: vec![PrintedBlock {
                    role: "U".into(),
                    start: 2,
                    end: 2,
                    parts: vec![id.into()],
                    text_end: 0,
                }],
                candidates: vec![FactCandidate {
                    category: "architecture".into(),
                    content: "An anchored fact".into(),
                    origin_compartment_index: Some(1),
                    source_ranges: vec![FactSourceRange { start: 2, end: 2 }],
                }],
            };
            assert_eq!(
                commit(&tx, &publication, &[], &[(1, 3)], 1)
                    .unwrap()
                    .anchored,
                1
            );
        }
        let pairs = tx.prepare("SELECT f.publication_id,b.publication_id FROM memory_fact_block_links l
            JOIN memory_pending_facts f ON f.id=l.fact_id JOIN memory_fact_blocks b ON b.id=l.block_id ORDER BY f.publication_id")
            .unwrap().query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(
            pairs,
            [
                ("first".into(), "first".into()),
                ("second".into(), "second".into())
            ],
            "the mover finds links through the block's own publication"
        );
    }
}
