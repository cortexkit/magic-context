//! How a second turn ends without its answer: after a restart, a changed pack
//! or a chat that did not come back, and what then happens to its facts.

use super::*;

/// The closing state of a stage an earlier module process left open and
/// unanswered, or whose saved reply can't be used.
pub const RELEASED_AT_RESTART: &str = "released_at_restart";
pub(super) const OUTCOME_UNKNOWN: &str = "outcome_unknown";
pub(super) const CHECK_OUTCOME_UNKNOWN: &str = "check_outcome_unknown";
pub(super) const PAYER_CHANGED: &str = "payer_changed";
pub(super) const TOO_OLD: &str = "too_old";
pub(super) const CHILD_AGE_UNKNOWN: &str = "child_age_unknown";
pub(super) const CARRIER_UNREACHABLE: &str = "carrier_unreachable";

pub(super) const LOST_ANSWER_REASONS: &[&str] = &[
    OUTCOME_UNKNOWN,
    CHECK_OUTCOME_UNKNOWN,
    RELEASED_AT_RESTART,
    PAYER_CHANGED,
    TOO_OLD,
    CHILD_AGE_UNKNOWN,
    CARRIER_UNREACHABLE,
];

pub(super) fn lost_answer(reason: Option<&str>) -> bool {
    reason.is_some_and(|reason| LOST_ANSWER_REASONS.contains(&reason))
}
/// Why the facts of a saved reply went back: its chat did not return in time.
pub(super) const SAVED_REPLY_UNCLAIMED: &str = "saved_reply_unclaimed";
/// The closing state of a stage of this process whose memory pack, or whose
/// pack registry generation or reader, changed before it was settled.
pub const RELEASED_ON_PACK_CHANGE: &str = "released_on_pack_change";

/// Close an open stage whose memory pack changed and charge its held facts.
/// Facts with attempts left return to the backlog; the rest become pending.
/// The child is left alone and a late reply cannot reopen the stage.
pub(super) fn release_changed_pack(
    tx: &Transaction<'_>,
    stage: &str,
) -> rusqlite::Result<Option<Released>> {
    // A stage not yet claimed for sending did not spend any scoring sends.
    tx.execute(
        "UPDATE memory_stage_attempts
         SET request_json = json_set(json_remove(request_json, '$.items'),
                                     '$.itemsHeldForPackChange', json(json_extract(request_json, '$.items')))
         WHERE stage_key = ?1 AND state = 'reserved'
            AND json_type(request_json, '$.items') = 'array'",
        [stage],
    )?;
    close_stage(
        tx,
        stage,
        RELEASED_ON_PACK_CHANGE,
        RELEASED_ON_PACK_CHANGE,
        |_, _| Ok(true),
    )
}

pub(super) fn log_release(session: &str, facts: Released, reason: &str) {
    if facts.retryable != 0 || facts.capped != 0 {
        tracing::info!(target: "mc_module::summary::two_pass::turn_two", %session, retryable_facts = facts.retryable, capped_facts = facts.capped, %reason, "ck-mc: turn two: released held facts");
    }
}

pub(super) fn log_pack_release(carrier: &Carrier, refusal: &str, facts: Released) {
    if let Some(telemetry) = &carrier.telemetry {
        telemetry.pack_rejected(refusal, facts.retryable + facts.capped);
    }
    log_release(&carrier.owner, facts, RELEASED_ON_PACK_CHANGE);
}

/// An outcome whose project equals the stamp its read was made with can close
/// that project's stale stages, even if their owners are quiet. Older project
/// reads cannot release stages.
pub fn release_on_project_pack(
    db: &ContextDb,
    project: &str,
    read: u64,
    context: &crate::memory_profile::MemoryContext,
) -> rusqlite::Result<()> {
    let current = Current::of_context(context, None);
    let mut reads = db.turn_two_pack_reads.lock().expect("project pack reads");
    if reads.get(project).is_some_and(|latest| read < *latest) {
        return Ok(());
    }
    // Even if this release fails, an older answer cannot speak for the project.
    reads.insert(project.to_owned(), read);
    let released = write(db, |tx, _| -> rusqlite::Result<_> {
        let stages = tx
            .prepare_cached(
                "SELECT stage_key, session_id,
                    json_extract(request_json, '$.memoryPack'),
                    json_extract(request_json, '$.memoryPackDigest'),
                    json_extract(request_json, '$.memoryReaderDigest'),
                    json_extract(request_json, '$.visibilityGeneration')
             FROM memory_stage_attempts
             WHERE project_path = ?1 AND stage = ?2 AND carrier LIKE 'ck-mc:%'
               AND state IN ('reserved', 'sending', 'replied')
               AND CASE WHEN json_valid(request_json)
                        THEN json_extract(request_json, '$.visibilityProcess') END = ?3
             ORDER BY started_at, stage_key",
            )?
            .query_map(
                params![project, STAGE, visibility::process_token()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        Expected {
                            name: row.get(2)?,
                            digest: row.get(3)?,
                        },
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut released = Vec::new();
        for (stage, session, expected, reader, generation) in stages {
            let matches = generation.is_some_and(|generation| {
                stamp_refusal(
                    Some(&current),
                    &expected,
                    reader.as_deref(),
                    generation as u64,
                )
                .is_none()
            });
            if !matches {
                if let Some(facts) = release_changed_pack(tx, &stage)? {
                    released.push((session, facts));
                }
            }
        }
        Ok(released)
    })?;
    drop(reads);
    if !released.is_empty() {
        db.changed(mc_db::context_db::Change::project_memories(project));
    }
    for (session, facts) in released {
        log_release(&session, facts, RELEASED_ON_PACK_CHANGE);
    }
    Ok(())
}

/// Release a stage of this process whose memory pack changed
/// ([`RELEASED_ON_PACK_CHANGE`]). `unsent` names where its classification
/// items move when nothing reached a model, so they spend no send (as in
/// [`revoke_in`]).
pub(super) fn release_on_pack_change(
    db: &ContextDb,
    stage: &str,
    session: &str,
    unsent: Option<&str>,
) -> Result<(), String> {
    let released = write(db, |tx, _| {
        if let Some(unsent) = unsent {
            tx.execute(
                "UPDATE memory_stage_attempts
                 SET request_json = json_set(json_remove(request_json, '$.items'),
                                              ?2, json(json_extract(request_json, '$.items')))
                 WHERE stage_key = ?1 AND state IN ('reserved', 'sending', 'released_on_pack_change')
                   AND json_type(request_json, '$.items') = 'array'",
                params![stage, unsent],
            )?;
        }
        release_changed_pack(tx, stage)
    })
    .map_err(|error: rusqlite::Error| error.to_string())?;
    if let Some(facts) = released {
        log_release(session, facts, RELEASED_ON_PACK_CHANGE);
    }
    Ok(())
}

/// Settle the open second turns an earlier process left, keeping saved replies
/// for their chats. An interrupted app question is never billed a second time.
/// No reply is applied here: only a live chat can establish its settings and
/// memory authority ([`take_up`]).
pub fn release_at_restart(conn: &mut Connection) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (released, app_stages, app_facts) = release_at_restart_in(&tx)?;
    tx.commit()?;
    for facts in released {
        log_release(&facts.session, facts.facts, facts.reason);
    }
    if app_stages != 0 {
        tracing::info!(target: "mc_module::summary::two_pass::turn_two", app_stages, app_facts,
            "ck-mc: turn two: held facts after the module restarted during an app question");
    }
    Ok(())
}

/// Hand back the facts of saved replies and payer rests whose chats did not
/// come back in time. Other chats in the project may be waiting for those facts.
pub fn release_unclaimed(db: &ContextDb) -> rusqlite::Result<()> {
    let released = write(db, |tx, _| -> rusqlite::Result<_> {
        let cutoff = unclaimed_before();
        // A younger reply was settled at the start and waits for its chat.
        // Settling it again would charge its facts for the same interruptions.
        release_earlier_stages(
            tx,
            earlier_stages(tx, cutoff)?
                .into_iter()
                .filter(|stage| stage.started_at <= cutoff)
                .collect(),
            cutoff,
        )
    })?;
    for facts in released {
        db.changed(mc_db::context_db::Change::project_memories(&facts.project));
        log_release(&facts.session, facts.facts, facts.reason);
    }
    Ok(())
}

/// The SQL condition on the stage under `alias` that its reply was saved by an
/// earlier module process and not taken up by this one ([`take_up`]). Nobody
/// works on such a stage, so the facts it holds must keep no chat busy.
/// Outside the serving module every saved reply counts as an earlier one's.
pub fn unclaimed_reply(alias: &str) -> String {
    format!(
        "({alias}.stage = '{STAGE}' AND {alias}.state = 'replied' AND {alias}.carrier LIKE 'ck-mc:%'
          AND CASE WHEN json_valid({alias}.request_json)
                   THEN json_extract({alias}.request_json, '$.visibilityProcess') END IS NOT '{}')",
        visibility::process_token()
    )
}

pub(super) fn payer_rest(alias: &str) -> String {
    format!(
        "({alias}.state = 'sending' AND CASE WHEN json_valid({alias}.request_json)
             THEN json_type({alias}.request_json, '$.payerRest') = 'true' END IS TRUE)"
    )
}

/// Sends whose facts can go back without waiting for a runner or a chat.
pub fn unclaimed_turn(alias: &str) -> String {
    format!(
        "({} OR ({alias}.stage = '{STAGE}' AND {alias}.carrier LIKE 'ck-mc:%' AND {}))",
        unclaimed_reply(alias),
        payer_rest(alias)
    )
}

/// The saved replies and rests given up, to log after the transaction commits.
pub struct GivenUp(Vec<EarlierRelease>);

impl GivenUp {
    pub fn log(self) {
        for facts in self.0 {
            log_release(&facts.session, facts.facts, facts.reason);
        }
    }
}

/// The stage, chat and project of every unclaimed turn that holds a fact
/// and that `which` selects: a
/// condition on the held fact `memory_pending_facts f` and its stage
/// `memory_stage_attempts s`, with `params`.
pub fn unclaimed_stages(
    conn: &Connection,
    which: &str,
    params: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<Vec<(String, String, String)>> {
    conn.prepare(&format!(
        "SELECT DISTINCT s.stage_key, s.session_id, s.project_path
         FROM memory_pending_facts f JOIN memory_stage_attempts s ON s.stage_key = f.reserved_stage_key
         WHERE f.state = 'in_flight' AND {} AND ({which}) ORDER BY s.stage_key",
         unclaimed_turn("s")
    ))?
    .query_map(params, |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
    .collect()
}

/// Give up the unclaimed turns `which` selects ([`unclaimed_stages`]), in the
/// transaction of the move or before the deletion that takes a chat away. All
/// facts of such a stage go back to the backlog and none spends an attempt.
pub fn give_up_unclaimed(
    tx: &Transaction<'_>,
    which: &str,
    params: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<GivenUp> {
    let stages = unclaimed_stages(tx, which, params)?;
    give_up(tx, stages)
}

/// [`give_up_unclaimed`] for stages named by key. One that was taken up or
/// closed since it was found is left alone.
pub fn give_up_unclaimed_keys(
    tx: &Transaction<'_>,
    stages: &[String],
) -> rusqlite::Result<GivenUp> {
    let mut find = tx.prepare(&format!(
        "SELECT s.stage_key, s.session_id, s.project_path FROM memory_stage_attempts s
          WHERE s.stage_key = ?1 AND {}",
        unclaimed_turn("s")
    ))?;
    let mut found = Vec::new();
    for stage in stages {
        found.extend(
            find.query_row([stage], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .optional()?,
        );
    }
    give_up(tx, found)
}

/// Close the unclaimed turns, each by its stage, chat and project.
pub(super) fn give_up(
    tx: &Transaction<'_>,
    stages: Vec<(String, String, String)>,
) -> rusqlite::Result<GivenUp> {
    let mut given_up = Vec::new();
    for (stage, session, project) in stages {
        if let Some(facts) = close_stage(
            tx,
            &stage,
            RELEASED_AT_RESTART,
            RELEASED_AT_RESTART,
            |_, _| Ok(false),
        )? {
            given_up.push(EarlierRelease {
                session,
                project,
                facts,
                reason: RELEASED_AT_RESTART,
            });
        }
    }
    Ok(GivenUp(given_up))
}

/// Let the startup rehearsal read the results before rolling back its trial.
#[cfg(any(test, feature = "test-support"))]
pub fn predict_restart_release(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    release_at_restart_in(tx).map(drop)
}

/// The facts one stage of an earlier process let go.
pub(super) struct EarlierRelease {
    session: String,
    project: String,
    facts: Released,
    reason: &'static str,
}

pub(super) const APP_INTERRUPTED: &str = "app_interrupted_at_restart";

pub(super) fn release_at_restart_in(
    tx: &Transaction<'_>,
) -> rusqlite::Result<(Vec<EarlierRelease>, usize, usize)> {
    let (app_stages, app_facts) = settle_interrupted_app_turns(tx)?;
    let cutoff = unclaimed_before();
    let released = release_earlier_stages(tx, earlier_stages(tx, cutoff)?, cutoff)?;
    Ok((released, app_stages, app_facts))
}

pub(super) fn settle_interrupted_app_turns(
    tx: &Transaction<'_>,
) -> rusqlite::Result<(usize, usize)> {
    // A reserved stage has certainly not sent. Once it is armed as 'sending',
    // a crash cannot distinguish the dispatch boundary from a paid question.
    let stages = tx.prepare_cached(
        "SELECT stage_key FROM memory_stage_attempts
          WHERE stage = ?1 AND carrier LIKE 'ck-mc:app:%' AND (
            state = 'sending' OR (state = 'replied' AND (reply_json IS NULL OR NOT json_valid(reply_json)
                OR CASE WHEN json_valid(request_json) THEN json_type(request_json, ?3) END IS NULL))
          ) AND CASE WHEN json_valid(request_json)
                    THEN json_extract(request_json, '$.visibilityProcess') END IS NOT ?2
          ORDER BY stage_key",
    )?.query_map(params![STAGE, visibility::process_token(), format!("$.{PACK_DIGEST}")], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut decided = 0;
    for stage in &stages {
        for fact in reserved_facts_in(tx, stage)? {
            applier::resolve(
                tx,
                &json!([stage, fact.id, APP_INTERRUPTED]).to_string(),
                &fact.project,
                fact.id,
                None,
                STAGE,
                Resolution::Pending,
                APP_INTERRUPTED,
                None,
                None,
            )
            .map_err(|error| match error {
                applier::Error::Store(error) => error,
                applier::Error::ReservationLost => {
                    unreachable!("startup owns the write transaction")
                }
            })?;
            decided += 1;
        }
        tx.execute(
            "UPDATE memory_stage_attempts SET state = ?2 WHERE stage_key = ?1",
            params![stage, APP_INTERRUPTED],
        )?;
    }
    Ok((stages.len(), decided))
}

/// A saved reply whose send started by then is no longer kept for its chat.
/// The harness-switch rehearsal freezes this clock, so that its predicted and
/// its real start decide alike.
pub(super) fn unclaimed_before() -> i64 {
    mc_base::wall_clock::app_read_ms() as i64 - UNREACHABLE_MAX_AGE_MS
}

/// An open stage an earlier module process built.
pub(super) struct EarlierStage {
    key: String,
    session: String,
    project: String,
    started_at: i64,
    /// It holds a reply, and the memory pack the reply can be checked against.
    replied: bool,
    /// The facts that process was working on when it ended ([`IN_WORK`]).
    /// `None` when it was working on none.
    in_work: Option<BTreeSet<i64>>,
}

/// The open stages of earlier processes. A request or reply that can't be read
/// is no reason to fail the module's start: its stage counts as unanswered.
pub(super) fn earlier_stages(
    tx: &Transaction<'_>,
    cutoff: i64,
) -> rusqlite::Result<Vec<EarlierStage>> {
    tx.prepare_cached(&format!(
        "SELECT stage_key, session_id, project_path, started_at,
                state = 'replied' AND reply_json IS NOT NULL
                  AND CASE WHEN json_valid(request_json)
                           THEN json_type(request_json, ?3) IS NOT NULL ELSE 0 END,
                CASE WHEN json_valid(request_json) THEN json_extract(request_json, ?4) END
         FROM memory_stage_attempts s
         WHERE stage = ?1 AND carrier LIKE 'ck-mc:%' AND state IN ('reserved', 'sending', 'replied')
           AND CASE WHEN {} THEN
                 COALESCE(json_extract(request_json, '$.payerWakeAt'), started_at) <= ?5
               ELSE CASE WHEN json_valid(request_json)
                      THEN json_extract(request_json, '$.visibilityProcess') END IS NOT ?2 END
         ORDER BY started_at, stage_key",
        payer_rest("s")
    ))?
    .query_map(
        params![
            STAGE,
            visibility::process_token(),
            format!("$.{PACK_DIGEST}"),
            IN_WORK,
            cutoff,
        ],
        |row| {
            Ok(EarlierStage {
                key: row.get(0)?,
                session: row.get(1)?,
                project: row.get(2)?,
                started_at: row.get(3)?,
                replied: row.get(4)?,
                in_work: row
                    .get::<_, Option<String>>(5)?
                    .and_then(|facts| serde_json::from_str(&facts).ok()),
            })
        },
    )?
    .collect()
}

pub(super) type Interruptions = BTreeMap<String, BTreeMap<String, i64>>;

pub(super) fn release_earlier_stages(
    tx: &Transaction<'_>,
    stages: Vec<EarlierStage>,
    cutoff: i64,
) -> rusqlite::Result<Vec<EarlierRelease>> {
    let mut ids = BTreeMap::<String, BTreeSet<String>>::new();
    for stage in &stages {
        let mut query = tx.prepare_cached(
            "SELECT id, project_path FROM memory_pending_facts
             WHERE state = 'in_flight' AND reserved_stage_key = ?1",
        )?;
        for row in query.query_map([&stage.key], |r| Ok((r.get::<_, i64>(0)?, r.get(1)?)))? {
            let (fact, project) = row?;
            ids.entry(project).or_default().insert(fact.to_string());
        }
    }
    let mut counts = ids
        .into_iter()
        .map(|(project, ids)| Ok((project.clone(), interruptions(tx, &project, &ids)?)))
        .collect::<rusqlite::Result<Interruptions>>()?;
    let mut released = Vec::new();
    for stage in stages {
        released.extend(release_earlier(tx, &stage, cutoff, &counts)?);
        // A stage just released may have carried a fact that is now held
        // by a later stage. That later release counts this interruption too.
        if let Some(project) = counts.get_mut(&stage.project) {
            let mut query = tx.prepare_cached(&format!(
                "SELECT DISTINCT j.key FROM memory_stage_attempts s, {FACT_ATTEMPTS} j
                 WHERE s.stage_key = ?1 AND s.state = ?2 AND typeof(j.key) = 'text'",
            ))?;
            for key in query.query_map(params![stage.key, RELEASED_AT_RESTART], |r| {
                r.get::<_, String>(0)
            })? {
                if let Some(count) = project.get_mut(&key?) {
                    *count += 1;
                }
            }
        }
    }
    Ok(released)
}

pub(super) const FACT_ATTEMPTS: &str = "json_each(CASE WHEN typeof(s.request_json) = 'text'
    AND json_valid(s.request_json) THEN s.request_json ELSE '{}' END, '$.factAttempts')";

/// Count a release and each time another process adopted the saved reply,
/// once per fact the stage carried.
/// Read each project's request history once, even for many interrupted facts.
pub(super) fn interruptions(
    conn: &Connection,
    project: &str,
    ids: &BTreeSet<String>,
) -> rusqlite::Result<BTreeMap<String, i64>> {
    let mut counts: BTreeMap<_, _> = ids.iter().map(|id| (id.clone(), 0)).collect();
    let mut query = conn.prepare_cached(&format!(
        "SELECT fact, SUM(charge) FROM (
            SELECT DISTINCT s.rowid, j.key AS fact,
                   (s.state = ?4) + COALESCE(json_extract(s.request_json, ?5), 0) AS charge
            FROM memory_stage_attempts s, {FACT_ATTEMPTS} j
            WHERE s.project_path = ?1 AND s.stage = ?2
              AND j.key IN (SELECT value FROM json_each(?3))
         ) GROUP BY fact",
    ))?;
    let ids = serde_json::to_string(ids).expect("fact IDs are JSON strings");
    for row in query.query_map(
        params![project, STAGE, ids, RELEASED_AT_RESTART, TAKEN_UP],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )? {
        let (fact, count) = row?;
        counts.insert(fact, count);
    }
    Ok(counts)
}

/// Settle one stage of an earlier process: keep it while its saved reply can
/// still be used, and release it otherwise. Either way a fact that process
/// was working on when it ended, and one interrupted more often than
/// [`FREE_RESTARTS`], spends an attempt. `None` when no fact was let go.
pub(super) fn release_earlier(
    tx: &Transaction<'_>,
    stage: &EarlierStage,
    cutoff: i64,
    counts: &Interruptions,
) -> rusqlite::Result<Option<EarlierRelease>> {
    let costs = |project: &str, fact: i64| -> rusqlite::Result<bool> {
        Ok(stage
            .in_work
            .as_ref()
            .is_some_and(|facts| facts.contains(&fact))
            || counts
                .get(project)
                .and_then(|counts| counts.get(&fact.to_string()))
                .is_some_and(|count| *count >= FREE_RESTARTS))
    };
    let of = |facts: Released, reason: &'static str| EarlierRelease {
        session: stage.session.clone(),
        project: stage.project.clone(),
        facts,
        reason,
    };
    if !stage.replied {
        return Ok(close_stage(
            tx,
            &stage.key,
            RELEASED_AT_RESTART,
            RELEASED_AT_RESTART,
            costs,
        )?
        .map(|facts| of(facts, RELEASED_AT_RESTART)));
    }
    if stage.started_at <= cutoff {
        return Ok(
            close_stage(tx, &stage.key, SAVED_REPLY_UNCLAIMED, "expired", costs)?
                .map(|facts| of(facts, SAVED_REPLY_UNCLAIMED)),
        );
    }
    let mut released = Released::default();
    for fact in reserved_facts_in(tx, &stage.key)? {
        if costs(&fact.project, fact.id)? {
            // A receipt under a decision key of this stage says that the
            // stage settled the fact, so the reply still serves the others
            // ([`reservations_intact`]).
            released.count(&applier::charge(
                tx,
                &decision_key(&fact.project, fact.id, fact.attempts, None, &stage.key),
                &fact.project,
                fact.id,
                RELEASED_AT_RESTART,
            )?);
        }
    }
    if stage.in_work.is_some() {
        if still_reserved(tx, &stage.key)? == 0 {
            // Only the reply's scores could be left, and working on them may
            // be what ended the process.
            close_stage(
                tx,
                &stage.key,
                RELEASED_AT_RESTART,
                RELEASED_AT_RESTART,
                costs,
            )?;
        } else {
            tx.execute(
                "UPDATE memory_stage_attempts SET request_json = json_remove(request_json, ?2)
                 WHERE stage_key = ?1",
                params![stage.key, IN_WORK],
            )?;
        }
    }
    Ok((released.retryable + released.capped > 0).then(|| of(released, RELEASED_AT_RESTART)))
}
