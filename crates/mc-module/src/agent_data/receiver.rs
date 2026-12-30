//! The receiver side of a move: `diverged`, `import`, `activate`, and
//! `abort` before `activate`.
//!
//! A session's copy on this machine is the `mc.db` rows the move
//! selects for it ([`snapshot`]), and its baseline is a digest of those rows
//! when last exported, installed, or brought back from a backup. The copy is at the cut
//! when it holds no rows, or when its rows still encode to that baseline.
//! Rows outside the session's selection that hold a key the install would
//! write (another harness's summaries under the same session id, a
//! publication id already here) count as local rows no baseline covers:
//! the install never touches them, so a move must not go ahead over them.
//!
//! A ref names its session by Entorhinal's binding. On a machine a session
//! moves to, Entorhinal binds the ref only when the move is activated,
//! after every participant's `activate`. Until then the ref is a session
//! this machine does not hold yet: `diverged` answers it `at_cut` without
//! reading the cut, and `import` takes the session from the snapshot in the
//! stream the ref leads to ([`resolve::stream`]). `activate` and `abort`
//! work from what `import` recorded, so they never need the binding.
//!
//! `import` reads the cut through Engram's session door, checks it, and
//! stages it in a private file; nothing of it is live until `activate`.
//! `activate` then takes these steps, each for every ref before the next
//! step starts:
//!
//! 1. Check each staged snapshot against the digest `import` recorded.
//! 2. Check divergence again, and refuse `local_advanced` touching nothing
//!    when a copy here changed since.
//! 3. Write an undo image of each session that has rows here.
//! 4. Claim every chat in the context store if no mover or retire owns it.
//!    Then record all refs as being installed, in one journal write. From
//!    here on the install is finished, never undone.
//! 5. Install each snapshot with the write plan `ck-mc move-in` uses
//!    ([`crate::move_batches`]): short transactions that each advance a
//!    saved cursor.
//! 6. Per ref, once every install is done: drop what this process keeps for
//!    the session, clear what `sessions.db` holds for it, and make the facts
//!    the cut holds reserved in its own publications `retryable`. Release
//!    that chat's durable claim only after clearing the runner state.
//! 7. Record every ref activated with its new baseline, and the receipt, in
//!    one journal write.
//! 8. Delete the cut's files. The gate lifts with step 7.
//!
//! On a repeat of `activate` or at startup ([`super::Service::recover`]),
//! first check the claims again, then resume at step 5 from the saved cursor.
//! No activation receipt (the saved record that `activate` succeeded) is
//! written before step 7, so a repeat after a failure finishes the remaining
//! work instead of answering with a success that never completed.
//!
//! Reads and writes of `mc.db` run on a blocking thread over a
//! connection of their own, as on the source.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use cortexkit_role_agent_data::diverged::{DivergedEntry, DivergedReply, DivergedState};
use cortexkit_role_agent_data::errors::{
    digest_mismatch_reason, Detail, DigestMismatchDetail, ErrorBody, IncompatibleVersionDetail,
    InvalidStateDetail, ParticipantFailedDetail, RefusalCode,
};
use cortexkit_role_agent_data::import::{ImportReply, ImportedItem};
use cortexkit_role_agent_data::refs::{Ref, Refs};
use cortexkit_role_agent_data::step::Step;
use cortexkit_role_agent_data::{EmptyReply, Op};
use cortexkit_role_compaction::read::SessionRef;
use serde_json::{json, Value};

use super::door::{self, CutAnswer, DoorError};
use super::journal::{Contents, Cut, Moving, MovingState, Prepared};
use super::service::{canonical, journal_unreadable, After, Done, Host};
use super::snapshot::{self, BaselineForm, Local, Snapshot};
use super::source::{
    blocking, blocking_store_task, busy_refusal, cut_folder, label, no_store, session_ref,
    unavailable,
};
use super::{crash, formats, install, resolve};
use crate::context_db::SCHEMA_VERSION;

/// The undo image's format name.
pub const UNDO_FORMAT: &str = "mc-agent-data-undo/1";

/// The snapshot `import` staged for one session of a cut.
pub fn staged_file(context_db: &Path, cut: &str, session_ref: &str) -> PathBuf {
    cut_folder(context_db, cut).join(format!("{session_ref}.staged"))
}

/// The undo image `activate` wrote for one session of a cut.
pub fn undo_file(context_db: &Path, cut: &str, session_ref: &str) -> PathBuf {
    cut_folder(context_db, cut).join(format!("{session_ref}.undo"))
}

/// One ref's incoming snapshot, read through the door and checked.
struct Incoming {
    session: SessionRef,
    session_ref: String,
    /// Where the snapshot starts and the cut ends the session's stream, and
    /// the digest the cut recorded for the stream up to that end.
    start: u64,
    end: u64,
    digest: String,
    bytes: Vec<u8>,
    snapshot: Snapshot,
}

/// `diverged {refs, cutId}`: per ref, in request order, whether this
/// machine's copy is at the cut. A read: it records nothing.
pub(crate) async fn diverged<H: Host>(
    host: &H,
    cut: &str,
    refs: &Refs,
) -> Result<Vec<u8>, ErrorBody> {
    let db = host.context_db().ok_or_else(no_store)?;
    // Refuse an unreadable journal even for a ref without a local binding.
    host.journal().contents().ok_or_else(journal_unreadable)?;
    let mut entries = Vec::with_capacity(refs.len());
    for r in refs.iter() {
        let Some(session) = lookup(host, r).await? else {
            // A receiver may be installing a ref before Entorhinal has
            // bound it. Its import already identified the local chat.
            let contents = host.journal().contents().ok_or_else(journal_unreadable)?;
            let activating = contents.cuts.iter().any(|(cut, record)| {
                record
                    .imported
                    .iter()
                    .filter(|one| one.ref_kind == r.ref_kind && one.reference == r.r#ref)
                    .any(|one| {
                        contents
                            .session(&one.runner, &one.harness, &one.session)
                            .and_then(|entry| entry.moving.as_ref())
                            .is_some_and(|moving| {
                                &moving.cut == cut && moving.state == MovingState::Activating
                            })
                    })
            });
            // An unbound ref not being installed is still answered without
            // reading the door. Its eventual import checks local rows.
            entries.push(DivergedEntry::new(if activating {
                DivergedState::Unknown
            } else {
                DivergedState::AtCut
            }));
            continue;
        };
        let contents = host.journal().contents().ok_or_else(journal_unreadable)?;
        if being_installed(&contents, &session) {
            entries.push(DivergedEntry::new(DivergedState::Unknown));
            continue;
        }
        let incoming = read(host, &db, Op::Diverged, cut, r, Some(session)).await?;
        #[cfg(test)]
        crash::point("diverged snapshot read").await;
        // The door read can overlap the start of activation.
        let contents = host.journal().contents().ok_or_else(journal_unreadable)?;
        if being_installed(&contents, &incoming.session) {
            entries.push(DivergedEntry::new(DivergedState::Unknown));
            continue;
        }
        let recorded = baseline(&contents, &incoming.session);
        // Diverged does not carry sourceCutId. A closed copy can be replaced
        // by a different archive; count foreign collisions here and let
        // import enforce the exact replacement mode it was asked for.
        let closed = released(&contents, &incoming.session);
        let snapshot = incoming.snapshot;
        let session = incoming.session.clone();
        let state = match blocking(&db, move |conn| {
            let tx = conn.transaction().map_err(|error| error.to_string())?;
            let baseline = comparison_baseline(&tx, &session, recorded)?;
            let form = BaselineForm::of_saved(baseline.as_deref());
            let local = snapshot::local_on(&tx, &snapshot, closed, form)?;
            let state = verdict(&local, baseline.as_deref());
            tx.finish().map_err(|error| error.to_string())?;
            Ok((local, baseline.is_some(), state))
        })
        .await
        {
            Ok((local, recorded, state)) => {
                log_empty_baseline(&local, recorded, cut, &incoming.session);
                state
            }
            Err(error) => {
                tracing::warn!(
                    cut = %cut,
                    session = %label(&incoming.session),
                    error = %error.message,
                    "ck-mc: agent-data cut: local session rows cannot be read; diverged answers unknown"
                );
                DivergedState::Unknown
            }
        };
        entries.push(DivergedEntry::new(state));
    }
    Ok(canonical(&DivergedReply::new(entries)))
}

fn being_installed(contents: &Contents, session: &SessionRef) -> bool {
    contents.sessions.iter().any(|entry| {
        entry.harness == session.harness
            && entry.session == session.session
            && entry
                .moving
                .as_ref()
                .is_some_and(|moving| moving.state == MovingState::Activating)
    })
}

/// Whether a copy here is at the cut. Rows another session holds under a
/// key the install would write are never covered by a baseline. Without a
/// matching baseline, local rows must be treated as this machine's own.
pub(crate) fn verdict(local: &Local, baseline: Option<&str>) -> DivergedState {
    if local.colliding > 0 {
        return DivergedState::Advanced;
    }
    // At cut for an empty selection means nothing local to lose, not that
    // its digest matched. The check above still protects colliding rows.
    if local.fingerprint.rows == 0 || baseline == Some(local.fingerprint.digest.as_str()) {
        DivergedState::AtCut
    } else {
        DivergedState::Advanced
    }
}

fn log_empty_baseline(local: &Local, recorded: bool, cut: &str, session: &SessionRef) {
    if recorded && local.fingerprint.rows == 0 && local.colliding == 0 {
        tracing::info!(%cut, session = %label(session),
            "ck-mc: the session has a recorded move baseline but no local rows to lose");
    }
}

/// The baseline the journal records for the session.
fn baseline(contents: &Contents, session: &SessionRef) -> Option<String> {
    contents
        .session(&session.runner, &session.harness, &session.session)
        .and_then(|entry| entry.baseline.clone())
}

fn comparison_baseline(
    conn: &rusqlite::Connection,
    session: &SessionRef,
    recorded: Option<String>,
) -> Result<Option<String>, String> {
    if recorded.is_some() {
        return Ok(recorded);
    }
    super::restored_baseline::read(conn, &session.harness, &session.session)
        .map_err(|error| error.to_string())
}

/// `import {refs, cutId, sourceCutId?}`: read each ref's snapshot through
/// the door, check it, and stage it in a private file. The reply's journal
/// write records every ref staged, which gates the session until `activate`
/// or `abort`.
///
/// A restore's `source_cut` is compared with the cut that released the
/// session here. A different lineage needs a broader replacement plan and
/// gets a log line. The session itself still comes from the ref or snapshot.
pub(crate) async fn import<H: Host>(
    host: &H,
    cut: &str,
    refs: &Refs,
    source_cut: Option<&str>,
) -> Result<Done, ErrorBody> {
    let db = host.context_db().ok_or_else(no_store)?;
    if let Some(found) = super::source::session_schema_mismatch(host) {
        let current = crate::store::SCHEMA_VERSION;
        return Err(ErrorBody::with_typed_detail(
            Detail::IncompatibleVersion(IncompatibleVersionDetail::new(
                format!("sessions.db/{found}"),
                format!("sessions.db/{current}"),
            )),
            format!(
                "sessions.db is at schema version {found}; this ck-mc writes version {current}."
            ),
        ));
    }
    let result = stage_each(host, &db, cut, refs, source_cut).await;
    if result.is_err() {
        // Nothing is recorded for a refused import, so its files are
        // nobody's: a later import of the cut writes them afresh.
        let _ = std::fs::remove_dir_all(cut_folder(&db, cut));
    }
    let staged = result?;
    let items = staged
        .iter()
        .map(|(one, dropped)| {
            let item = ImportedItem::new(&one.session_ref, one.end, &one.digest);
            if dropped.is_empty() {
                Ok(item)
            } else {
                item.with_dropped(dropped.clone()).map_err(|rule| {
                    unavailable(format!(
                        "the rows session {} left behind cannot be reported ({rule})",
                        label(&SessionRef::new(&one.runner, &one.harness, &one.session))
                    ))
                })
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    let reply = canonical(&ImportReply::new(items));
    let source_cut = source_cut.map(str::to_owned);
    let folder = cut_folder(&db, cut);
    let cut = cut.to_owned();
    let gate = std::sync::Arc::clone(host.journal().gate());
    Ok(Done {
        reply,
        edit: Box::new(move |contents, active| {
            // A retire that set its hold on one of these chats while this
            // import read and staged it is refused here, under the journal
            // lock, before anything is recorded; the order with the retire's
            // look is written at `Journal::under_lock`. The files staged for
            // the cut go, as for any refused import.
            let retired = staged
                .iter()
                .find_map(|(one, _)| retired_refusal_in(&gate, &key(one)));
            // The store's record decides where it and the Gate disagree (a
            // retire decided past this process's Gate): a keyed read per
            // chat, under the journal lock.
            let retired = match retired {
                Some(refusal) => Some(refusal),
                None => closed_in_store(&db, staged.iter().map(|(one, _)| key(one))),
            };
            if let Some(refusal) = retired {
                let _ = std::fs::remove_dir_all(&folder);
                return Err(refusal);
            }
            // Staging reads snapshots from Engram and can overlap other
            // cuts. Check every ref under the journal lock before claiming any.
            let checked = staged.iter().try_for_each(|(one, _)| {
                let session = key(one);
                let r = Ref::new(&one.ref_kind, &one.reference);
                may_stage(contents, &gate, &cut, &r, &session, active)?;
                if contents.session(&one.runner, &one.harness, &one.session) != one.prior.as_ref() {
                    return Err(invalid_state(
                        Step::None,
                        "The session changed while its import was staging.".into(),
                    ));
                }
                Ok(())
            });
            if let Err(refusal) = checked {
                let _ = std::fs::remove_dir_all(&folder);
                return Err(refusal);
            }
            if let Some(source_cut) = &source_cut {
                log_other_release(
                    contents,
                    &cut,
                    source_cut,
                    staged.iter().map(|(one, _)| key(one)),
                );
            }
            let mut imported = Vec::with_capacity(staged.len());
            let mut digests = BTreeMap::new();
            for (one, _) in staged {
                tracing::info!(
                    cut = %cut,
                    runner = %one.runner,
                    harness = %one.harness,
                    session = %one.session,
                    "ck-mc: session: staged by an agent-data cut and refused session_moving until the move is activated or aborted"
                );
                contents
                    .session_mut(&one.runner, &one.harness, &one.session)
                    .moving = Some(Moving {
                    cut: cut.clone(),
                    state: MovingState::Staged,
                });
                digests.insert(one.session_ref.clone(), one.digest_of_file.clone());
                imported.push(one.prepared);
            }
            if let Some(record) = contents.cuts.get_mut(&cut) {
                record.imported = imported;
                record.snapshots = digests;
            }
            Ok(())
        }),
        after: Vec::new(),
    })
}

/// Say, once per recorded restore import, which sessions were released here
/// by another cut than the archive file the restore reads. That happens when
/// an agent was archived twice and the older file is restored. Which file to
/// restore is the person's choice and Entorhinal's check, so the restore
/// goes on: the install replaces the rows here as for any move back.
fn log_other_release(
    contents: &Contents,
    cut: &str,
    source_cut: &str,
    sessions: impl Iterator<Item = SessionRef>,
) {
    for session in sessions {
        let Some(released) = contents
            .session(&session.runner, &session.harness, &session.session)
            .and_then(|entry| entry.released.as_ref())
            .filter(|released| released.cut != source_cut)
        else {
            continue;
        };
        tracing::warn!(
            cut = %cut,
            source_cut = %source_cut,
            released_cut = %released.cut,
            session = %label(&session),
            "ck-mc: session: a restore reads an archive sealed under another cut than the one that released the session here; restoring that file over the rows here"
        );
    }
}

/// A ref `import` staged: what the journal records for it, and the digest
/// of its staging file.
struct Staged {
    prepared: Prepared,
    digest_of_file: String,
    prior: Option<super::journal::SessionEntry>,
}

impl std::ops::Deref for Staged {
    type Target = Prepared;
    fn deref(&self) -> &Prepared {
        &self.prepared
    }
}

/// Resolve and check every ref, then read, check and stage each one's
/// snapshot. Returns each staged ref with the rows its source left out.
async fn stage_each<H: Host>(
    host: &H,
    db: &Path,
    cut: &str,
    refs: &Refs,
    source_cut: Option<&str>,
) -> Result<Vec<(Staged, BTreeMap<String, u64>)>, ErrorBody> {
    // Each ref's session, by Entorhinal's binding or, where Entorhinal
    // binds none here yet, by the cut's snapshot, which is read for it now.
    let mut named = Vec::with_capacity(refs.len());
    for r in refs.iter() {
        named.push(match lookup(host, r).await? {
            Some(session) => (session, None),
            None => {
                let incoming = read(host, db, Op::Import, cut, r, None).await?;
                (incoming.session.clone(), Some(incoming))
            }
        });
    }
    let sessions: Vec<&SessionRef> = named.iter().map(|(session, _)| session).collect();
    for (index, session) in sessions.iter().enumerate() {
        if let Some(earlier) = sessions[..index].iter().position(|earlier| {
            earlier.harness == session.harness && earlier.session == session.session
        }) {
            let (first, second) = (&refs.as_slice()[earlier], &refs.as_slice()[index]);
            return Err(invalid_state(
                Step::None,
                format!(
                    "{}/{} and {}/{} name the same session ({}/{}); a cut carries each session once.",
                    first.ref_kind,
                    first.r#ref,
                    second.ref_kind,
                    second.r#ref,
                    session.harness,
                    session.session
                ),
            ));
        }
    }
    // Closed first: a chat a retire closed gets the permanent refusal
    // whatever else is wrong with its rows, from the store's durable record
    // and from this process's Gate. This read gives the right answer; the
    // journal edit checks again under the journal lock.
    let to_check = sessions
        .iter()
        .map(|session| (*session).clone())
        .collect::<Vec<_>>();
    if let Some(refusal) =
        blocking_store_task(db, move |db| closed_in_store(&db, to_check.into_iter())).await?
    {
        return Err(refusal);
    }
    for session in &sessions {
        if let Some(refusal) = retired_refusal(host, session) {
            return Err(refusal);
        }
    }
    {
        let contents = host.journal().contents().ok_or_else(journal_unreadable)?;
        for (r, session) in refs.iter().zip(&sessions) {
            may_stage(&contents, host.journal().gate(), cut, r, session, &|key| {
                host.active(key)
            })?;
        }
    }
    let mut checked = Vec::with_capacity(refs.len());
    for (r, (session, incoming)) in refs.iter().zip(named) {
        let incoming = match incoming {
            Some(incoming) => incoming,
            None => read(host, db, Op::Import, cut, r, Some(session)).await?,
        };
        #[cfg(test)]
        crash::point("import snapshot read").await;
        let contents = host.journal().contents().ok_or_else(journal_unreadable)?;
        // A competing cut may have started while this one read the door.
        may_stage(
            &contents,
            host.journal().gate(),
            cut,
            r,
            &incoming.session,
            &|key| host.active(key),
        )?;
        let prior = contents
            .session(
                &incoming.session.runner,
                &incoming.session.harness,
                &incoming.session.session,
            )
            .cloned();
        let baseline = baseline(&contents, &incoming.session);
        let mode = replacement(&contents, &incoming.session, source_cut);
        let dropped = incoming.snapshot.header.dropped.clone();
        let body = incoming.snapshot.header.body_sha256.clone();
        check_local(
            db,
            r,
            incoming.snapshot,
            Check {
                baseline,
                mode,
                cut,
                op: Op::Import,
            },
        )
        .await?;
        checked.push((
            Staged {
                prior,
                digest_of_file: snapshot::sha256_hex(&incoming.bytes),
                prepared: Prepared {
                    ref_kind: r.ref_kind.clone(),
                    reference: r.r#ref.clone(),
                    runner: incoming.session.runner.clone(),
                    harness: incoming.session.harness.clone(),
                    session: incoming.session.session.clone(),
                    session_ref: incoming.session_ref,
                    start: incoming.start,
                    end: incoming.end,
                    digest: incoming.digest,
                    body,
                },
            },
            dropped,
            incoming.bytes,
        ));
    }
    // Nothing is written until every ref has passed the read-only trial.
    let mut staged = Vec::with_capacity(checked.len());
    for (one, dropped, bytes) in checked {
        let file = staged_file(db, cut, &one.session_ref);
        crate::private_permissions::write_file_atomic(&file, &bytes).map_err(|error| {
            unavailable(format!(
                "the snapshot of {} could not be staged in {} ({error})",
                label(&key(&one)),
                file.display()
            ))
        })?;
        crash::point("import staged").await;
        staged.push((one, dropped));
    }
    Ok(staged)
}

/// The checks `import` and `activate` make against this machine's rows
/// before anything of the session changes: the copy here is at the cut, and
/// this store can hold every row.
struct Check<'a> {
    baseline: Option<String>,
    mode: install::Mode,
    cut: &'a str,
    op: Op,
}

struct Checked {
    local: Local,
    plan: install::InstallPlan,
    expected: Option<String>,
}

/// Why a snapshot can't be installed over the session's local rows.
enum NotHere {
    /// An unfinished move on this computer is still rewriting the chat.
    Moving,
    /// A harness switch here left this name for the one the chat goes on
    /// under.
    Left,
}

async fn check_local(
    db: &Path,
    r: &Ref,
    snapshot: Snapshot,
    check: Check<'_>,
) -> Result<Checked, ErrorBody> {
    use super::trial::Failure;
    let Check {
        baseline,
        mode,
        cut,
        op,
    } = check;
    let comparison_cut = cut;
    let cut = cut.to_owned();
    let session = SessionRef::new(
        &snapshot.header.runner,
        &snapshot.header.harness,
        &snapshot.header.session,
    );
    let owner = session.clone();
    let version = snapshot.header.schema_version;
    let outcome = blocking(db, move |conn| {
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        if install::mover_holds(&tx, &SessionRef::new(
            &snapshot.header.runner, &snapshot.header.harness, &snapshot.header.session,
        ))? {
            return Ok(Err(NotHere::Moving));
        }
        if snapshot::left_by_switch(&tx, &snapshot.header.harness, &snapshot.header.session)
            .map_err(|error| error.to_string())?
        {
            return Ok(Err(NotHere::Left));
        }
        let baseline = comparison_baseline(&tx, &owner, baseline)?;
        let form = BaselineForm::of_saved(baseline.as_deref());
        let local = snapshot::local_on(&tx, &snapshot, mode.discards_lineage(), form)?;
        let state = verdict(&local, baseline.as_deref());
        let fit = (state == DivergedState::AtCut).then(|| {
            let live = crate::context_db::live_schema_version(&tx).map_err(|error| Failure::Unavailable(error.to_string()))?;
            if live != i64::from(SCHEMA_VERSION) {
                return Err(Failure::Unavailable(format!("the live store is at schema version {live}; this build writes version {SCHEMA_VERSION}")));
            }
            install::check_store(&tx, &snapshot).map_err(Failure::Constraint)?;
            let plan = install::prepare(&tx, &snapshot, &cut, mode).map_err(Failure::Unavailable)?;
            let expected = super::trial::run(&tx, &snapshot, mode, &plan.steps, op == Op::Activate)?;
            Ok((plan, expected))
        });
        tx.finish().map_err(|error| error.to_string())?;
        Ok(Ok((local, baseline.is_some(), state, fit)))
    })
    .await?;
    let (local, recorded, state, fit) = match outcome {
        Ok(checked) => checked,
        Err(NotHere::Moving) => return Err(held_by_mover(r)),
        Err(NotHere::Left) => {
            return Err(super::source::sealed_history(format!(
                "session {} can't be installed over: a harness switch on this computer left that name, and the chat that went on from it still keeps its earlier history under it",
                label(&session)
            )))
        }
    };
    log_empty_baseline(&local, recorded, comparison_cut, &session);
    if state != DivergedState::AtCut {
        tracing::info!(
            cut = comparison_cut, session = %label(&session), ref_kind = %r.ref_kind, reference = %r.r#ref,
            local_rows = local.fingerprint.rows, colliding_rows = local.colliding,
            "ck-mc: agent-data cut: the destination's session rows differ from its comparison baseline"
        );
        return Err(ErrorBody::new(
            RefusalCode::LocalAdvanced,
            "The destination already has summaries or notes that aren't in the chat being moved.",
        ));
    }
    let (plan, expected) = fit
        .expect("an at-cut session ran the trial")
        .map_err(|error| {
            let why = match error {
                Failure::Constraint(why) => why,
                Failure::Unavailable(why) => {
                    return unavailable(format!(
                        "the install trial for session {} could not run ({why})",
                        label(&session)
                    ))
                }
            };
            if op == Op::Activate {
                // The wire contract does not allow incompatible_version here.
                // A schema that accepted the rows at import but rejects them
                // now needs an operator, not repeated automatic activation.
                let reason = format!("mc.db changed since import: {why}");
                return ErrorBody::with_participant_failed_detail(
                    ParticipantFailedDetail::new(&reason),
                    format!("Cannot install session {}: {reason}.", label(&session)),
                );
            }
            incompatible_version(
                version,
                format!(
                    "the snapshot of session {} cannot be installed in this mc.db: {why}",
                    label(&session)
                ),
            )
        })?;
    Ok(Checked {
        local,
        plan,
        expected,
    })
}

/// Resolve a ref on the receiver by Entorhinal's binding, whatever this
/// machine holds of the session. On a machine a session moves to,
/// Entorhinal binds its ref only once the move is activated, after every
/// participant's `activate`, so a ref with no binding here is a session no
/// move brought here yet. That is `None`: the cut names the session
/// ([`identify`]). Any other failure of the lookup is `unavailable`, and may
/// pass on the next attempt.
async fn lookup<H: Host>(host: &H, r: &Ref) -> Result<Option<SessionRef>, ErrorBody> {
    let refusal = match resolve::bound(host, r).await {
        Ok(session) => return Ok(session),
        Err(refusal) => refusal,
    };
    if refusal.code == RefusalCode::UnknownRef {
        Err(unavailable(refusal.message))
    } else {
        Err(refusal)
    }
}

/// Read one ref's snapshot of the cut through the door, and check that this
/// build can install it: the snapshot decodes and checks against the moved
/// list, names the ref's session, and was read at this build's schema
/// version or at an older one whose carried tables have the same shape
/// ([`formats::readable`]), while this machine's `mc.db` is at this
/// build's version. `named` is the
/// session Entorhinal's binding names; without one, the ref leads to the
/// session's stream and the snapshot names the session ([`identify`]).
async fn read<H: Host>(
    host: &H,
    db: &Path,
    op: Op,
    cut: &str,
    r: &Ref,
    named: Option<SessionRef>,
) -> Result<Incoming, ErrorBody> {
    let session_ref = match &named {
        Some(session) => session_ref(session),
        None => resolve::stream(r)
            .ok_or_else(|| unavailable(format!("ck-mc holds no ref of kind {}.", r.ref_kind)))?,
    };
    let stream = door::read_cut(host, &session_ref, cut)
        .await
        .map_err(|error| cut_refusal(op, &error))?;
    let start = snapshot::last_in_stream(&stream.bytes).map_err(|why| {
        ErrorBody::with_typed_detail(
            Detail::IncompatibleVersion(IncompatibleVersionDetail::new(
                "unreadable",
                required(formats::WIRE_SCHEMA_VERSION),
            )),
            format!(
                "Cut {cut} holds no snapshot of session {session_ref} this build can read: {why}."
            ),
        )
    })?;
    let bytes = stream.bytes[start..].to_vec();
    let snapshot = snapshot::decode(&bytes).map_err(|why| {
        ErrorBody::with_typed_detail(
            Detail::IncompatibleVersion(IncompatibleVersionDetail::new(
                found_format(&bytes),
                required(formats::WIRE_SCHEMA_VERSION),
            )),
            format!("The snapshot of session {session_ref} in cut {cut} cannot be installed by this build: {why}."),
        )
    })?;
    let header = &snapshot.header;
    let session = match named {
        Some(session) => session,
        None => identify(cut, r, &session_ref, &snapshot)?,
    };
    if (
        header.runner.as_str(),
        header.harness.as_str(),
        header.session.as_str(),
    ) != (
        session.runner.as_str(),
        session.harness.as_str(),
        session.session.as_str(),
    ) {
        return Err(incompatible(
            &snapshot,
            format!(
                "the snapshot in cut {cut} is of session {}/{}/{}, and {}/{} names session {}",
                header.runner,
                header.harness,
                header.session,
                r.ref_kind,
                r.r#ref,
                label(&session)
            ),
        ));
    }
    let live = blocking(db, |conn| {
        crate::context_db::live_schema_version(conn).map_err(|error| error.to_string())
    })
    .await?;
    let build = formats::WIRE_SCHEMA_VERSION;
    let live = formats::wire_version_for_store(live);
    // An older snapshot, such as one an archive file kept across a store
    // migration, installs while the tables a move carries still have this
    // build's shape ([`formats`]); a newer one never does.
    let older_readable = header.schema_version < build && formats::readable(header.schema_version);
    if header.schema_version < build && !older_readable {
        return Err(ErrorBody::with_typed_detail(
            Detail::IncompatibleVersion(IncompatibleVersionDetail::new(
                required(header.schema_version),
                required(build),
            )),
            format!(
                "The snapshot of session {} was read at context.db schema version {}, and this ck-mc is at version {build}; the tables a move carries have another shape at that version, so this build cannot install it.",
                label(&session),
                header.schema_version
            ),
        ));
    }
    let snapshot_version = if older_readable {
        build
    } else {
        header.schema_version
    };
    // The context.db label refers to the wire schema, not the current file path.
    for (version, whose) in [(build, "this ck-mc"), (live, "context.db here")] {
        if snapshot_version != version {
            return Err(ErrorBody::with_typed_detail(
                Detail::IncompatibleVersion(IncompatibleVersionDetail::new(
                    required(header.schema_version),
                    required(version),
                )),
                format!(
                    "The snapshot of session {} was read at context.db schema version {}, and {whose} is at version {version}; both machines must run the same schema version.",
                    label(&session),
                    header.schema_version
                ),
            ));
        }
    }
    let start = stream.floor + start as u64;
    Ok(Incoming {
        session,
        session_ref,
        start,
        end: stream.end,
        digest: stream.digest,
        bytes,
        snapshot,
    })
}

/// The session a cut's snapshot names, for a ref Entorhinal binds no
/// session under here. The snapshot was read from `stream`, the door stream
/// the ref leads to, and its bytes checked against the end and digest the
/// cut recorded. It is the ref's session only if `stream` is that session's
/// `sessionRef`, and if it runs under the module that owns the ref's kind.
/// Anything else is refused `incompatible_version`.
fn identify(
    cut: &str,
    r: &Ref,
    stream: &str,
    snapshot: &Snapshot,
) -> Result<SessionRef, ErrorBody> {
    let header = &snapshot.header;
    let session = SessionRef::new(&header.runner, &header.harness, &header.session);
    let hashed = session_ref(&session);
    if hashed != stream {
        return Err(incompatible(
            snapshot,
            format!(
                "the snapshot under {}/{} in cut {cut} is of session {}, whose sessionRef is {hashed}, not the ref's {stream}",
                r.ref_kind,
                r.r#ref,
                label(&session)
            ),
        ));
    }
    let owner = resolve::owner(&r.ref_kind).unwrap_or_default();
    if header.runner != owner {
        return Err(incompatible(
            snapshot,
            format!(
                "the snapshot under {}/{} in cut {cut} is of session {}, which runs under {}, not under {owner}, the module that owns {}",
                r.ref_kind,
                r.r#ref,
                label(&session),
                header.runner,
                r.ref_kind
            ),
        ));
    }
    Ok(session)
}

/// The snapshot format and schema version this build installs, or a
/// snapshot carries, as `incompatible_version` names them.
fn required(version: i64) -> String {
    formats::format(version)
}

/// What a snapshot that does not decode says it is, as far as it says.
fn found_format(bytes: &[u8]) -> String {
    let header = bytes.get(..4).and_then(|length| {
        let length = u32::from_be_bytes(length.try_into().ok()?) as usize;
        serde_json::from_slice::<Value>(bytes.get(4..4usize.checked_add(length)?)?).ok()
    });
    match header {
        Some(header) => format!(
            "{}+context.db/{}",
            header["format"].as_str().unwrap_or("unknown"),
            header["schemaVersion"]
        ),
        None => "unreadable".to_owned(),
    }
}

/// `incompatible_version` for a snapshot that decodes but cannot be
/// installed here.
fn incompatible(snapshot: &Snapshot, message: String) -> ErrorBody {
    incompatible_version(snapshot.header.schema_version, message)
}

fn incompatible_version(version: i64, message: String) -> ErrorBody {
    ErrorBody::with_typed_detail(
        Detail::IncompatibleVersion(IncompatibleVersionDetail::new(
            required(version),
            required(formats::WIRE_SCHEMA_VERSION),
        )),
        format!("{message}."),
    )
}

fn invalid_state(step: Step, message: String) -> ErrorBody {
    ErrorBody::with_typed_detail(Detail::InvalidState(InvalidStateDetail::new(step)), message)
}

/// What `op` answers for a failed read of the cut, by the door's table.
/// `diverged` may answer only `cut_not_ready`, `incompatible_version` and
/// `unavailable`, so every other answer is `unavailable` there.
fn cut_refusal(op: Op, error: &DoorError) -> ErrorBody {
    let said = error.message.trim_end_matches('.');
    match door::cut_answer(&error.code) {
        CutAnswer::NotReady => ErrorBody::new(
            RefusalCode::CutNotReady,
            format!("{said}. The cut is not readable through the door yet."),
        ),
        CutAnswer::Mismatch if op == Op::Import => ErrorBody::new(
            RefusalCode::DigestMismatch,
            format!("{said}. The cut's bytes do not check out; import it again only once the cut is sealed anew."),
        ),
        CutAnswer::Fault(fix) if op == Op::Import => ErrorBody::with_participant_failed_detail(
            ParticipantFailedDetail::new(format!("session_door:{} at none", error.code)),
            format!("{said}. Fix this on this machine before the session can move here: {fix}."),
        ),
        CutAnswer::Rejected(reason) if op == Op::Import => ErrorBody::with_participant_failed_detail(
            ParticipantFailedDetail::new(format!("session_door:{} at none", error.code)),
            format!("{said}. {reason}."),
        ),
        CutAnswer::Fault(reason) | CutAnswer::Rejected(reason) => {
            unavailable(format!("{said}. {reason}."))
        }
        CutAnswer::Mismatch | CutAnswer::Unavailable => unavailable(error.message.clone()),
    }
}

/// Refuse a ref whose session another move holds here.
fn held_elsewhere(
    contents: &Contents,
    cut: &str,
    r: &Ref,
    session: &SessionRef,
) -> Result<(), ErrorBody> {
    for entry in contents
        .sessions
        .iter()
        .filter(|entry| entry.harness == session.harness && entry.session == session.session)
    {
        if let Some(moving) = entry.moving.as_ref().filter(|moving| moving.cut != cut) {
            return Err(invalid_state(
                Step::None,
                format!(
                    "{}/{} names session {}/{}, which agent-data cut {} holds {}; a session is in one move at a time.",
                    r.ref_kind,
                    r.r#ref,
                    session.harness,
                    session.session,
                    moving.cut,
                    moving.state.describe()
                ),
            ));
        }
    }
    Ok(())
}

/// Whether `cut` may stage the session: no other cut and no harness switch
/// on this computer holds it, and it does not run here (unless it was
/// released away from here). The last check runs under the journal lock.
fn may_stage(
    contents: &Contents,
    gate: &super::Gate,
    cut: &str,
    r: &Ref,
    session: &SessionRef,
    active: &dyn Fn(&SessionRef) -> bool,
) -> Result<(), ErrorBody> {
    held_elsewhere(contents, cut, r, session)?;
    super::source::switch_refusal(gate, r, session)?;
    if active(session) && !released(contents, session) {
        return Err(busy_refusal(
            r,
            cortexkit_role_agent_data::busy::reason_codes::RUN_ACTIVE,
            "The session runs on this machine; it can be replaced only while it does not.",
        ));
    }
    Ok(())
}

/// Whether the session was released from here to another machine.
fn released(contents: &Contents, session: &SessionRef) -> bool {
    contents
        .session(&session.runner, &session.harness, &session.session)
        .is_some_and(|entry| entry.released.is_some())
}

/// `activate {refs, cutId}`: install every staged snapshot (steps 1-8 of
/// the module doc). `request` is the digest of the request, which step 4
/// records as the activation in progress.
pub(crate) async fn activate<H: Host>(
    host: &H,
    cut: &str,
    record: &Cut,
    request: String,
) -> Result<Done, ErrorBody> {
    let db = host.context_db().ok_or_else(no_store)?;
    if let Some(found) = super::source::session_schema_mismatch(host) {
        return Err(activation_version_mismatch(
            "sessions.db",
            i64::from(found),
            crate::store::SCHEMA_VERSION,
        ));
    }
    let found = super::source::context_schema(&db).await?;
    if found != i64::from(SCHEMA_VERSION) {
        return Err(activation_version_mismatch("mc.db", found, SCHEMA_VERSION));
    }
    let contents = host.journal().contents().ok_or_else(journal_unreadable)?;
    let mut staged = Vec::new();
    let mut activating = Vec::new();
    let source = super::service::restore_source(record);
    let source = source.as_ref().map(|cut| cut.as_str());
    for one in &record.imported {
        match contents
            .session(&one.runner, &one.harness, &one.session)
            .and_then(|entry| entry.moving.as_ref())
        {
            Some(moving) if moving.cut == cut && moving.state == MovingState::Staged => {
                staged.push(one)
            }
            Some(moving) if moving.cut == cut && moving.state == MovingState::Activating => {
                activating.push(one);
            }
            _ => {
                return Err(unavailable(format!(
                    "session {} is not staged by cut {cut} as its import left it; the journal was changed by hand",
                    label(&key(one))
                )))
            }
        }
    }
    let completed = completed_installs(&db, cut, activating).await?;
    let pending = record
        .imported
        .iter()
        .filter(|one| !completed.contains_key(&one.session_ref))
        .collect::<Vec<_>>();
    let refs = ActivateRefs { staged, pending };
    let mut plans = if refs.staged.is_empty() {
        // A previous build could record Activating without excluding a
        // local move. The cut must wait rather than undo, even if its own
        // plan was staged or the context part of that plan already ended.
        match claim_install(&db, cut, &refs.pending).await? {
            Some(install::ClaimRefusal::Mover(index)) => {
                return Err(held_claim(refs.pending[index]))
            }
            Some(install::ClaimRefusal::Retired(session)) => return Err(closed_refusal(&session)),
            None => {}
        }
        BTreeMap::new()
    } else {
        prepare_install(host, &db, cut, record, &refs, &contents, request).await?
    };
    // 5. Every install, before any session's step 6.
    let mut installed = Vec::with_capacity(record.imported.len());
    let mut legacy_key = false;
    for one in &record.imported {
        let session = key(one);
        let fresh = plans.remove(&one.session_ref);
        let expected = fresh.as_ref().and_then(|trial| trial.expected.clone());
        let recorded = baseline(&contents, &session).filter(|saved| {
            matches!(
                BaselineForm::of_saved(Some(saved)),
                BaselineForm::ProjectNeutral
            )
        });
        if let Some(raw) = completed.get(&one.session_ref) {
            installed.push((session, recorded.unwrap_or_else(|| raw.clone())));
            continue;
        }
        // A recovery does not have the original plan in memory. An extra
        // old-key scan is safe and finds any such rows it just installed.
        legacy_key |= fresh.as_ref().is_none_or(|trial| trial.plan.legacy_key);
        let raw = install_one(
            &db,
            cut,
            record,
            one,
            replacement(&contents, &session, source),
            fresh.map(|trial| trial.plan),
            expected.is_none() && recorded.is_none(),
        )
        .await?;
        if let Some(expected) = &expected {
            compare_finished(&db, cut, &session, expected).await?;
        }
        let baseline = expected.or(recorded).unwrap_or(raw);
        installed.push((session, baseline));
    }
    // 6. Per ref: what this process and sessions.db keep for the session, and
    // the facts the cut holds reserved in its own publications.
    for one in refs.pending {
        release_one(host, &db, cut, one).await?;
    }
    let mut after = vec![After::Remove(cut_folder(&db, cut))];
    after.push(After::ClearRestoredBaselines(
        db.clone(),
        installed
            .iter()
            .map(|(session, _)| session.clone())
            .collect(),
    ));
    let returned: Vec<_> = installed
        .iter()
        .filter_map(|(session, _)| {
            let released = contents
                .session(&session.runner, &session.harness, &session.session)?
                .released
                .as_ref()?;
            Some((session.clone(), released.cut.clone()))
        })
        .collect();
    if !returned.is_empty() {
        after.push(After::ClearOutgoing(db.clone(), returned));
    }
    if legacy_key {
        after.push(After::LegacyProjectRows);
    }
    after.extend(
        installed
            .iter()
            .map(|(session, _)| After::Activated(session.clone(), cut.to_owned())),
    );
    let cut = cut.to_owned();
    Ok(Done {
        edit: Box::new(move |contents, _| {
            // 7. Record the expected baseline, after any project re-keying.
            for (session, baseline) in installed {
                let entry =
                    contents.session_mut(&session.runner, &session.harness, &session.session);
                entry.moving = None;
                entry.released = None;
                entry.baseline = Some(baseline);
            }
            if let Some(record) = contents.cuts.get_mut(&cut) {
                record.activate_request = None;
            }
            Ok(())
        }),
        // 8. The staged snapshots and undo images; the gate lifts with the
        // journal write.
        after,
        ..Done::reply(&EmptyReply::new())
    })
}

fn activation_version_mismatch(store: &str, found: i64, current: u32) -> ErrorBody {
    unavailable(format!(
        "incompatible_version: {store} is at schema version {found}; this ck-mc writes version {current}."
    ))
}

async fn compare_finished(
    db: &Path,
    cut: &str,
    session: &SessionRef,
    expected: &str,
) -> Result<(), ErrorBody> {
    let owner = session.clone();
    let actual = blocking(db, move |conn| {
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        Ok(snapshot::fingerprint_for(
            &tx,
            &owner.harness,
            &owner.session,
            BaselineForm::ProjectNeutral,
        )?
        .digest)
    })
    .await?;
    if actual != expected {
        tracing::error!(
            cut = %cut,
            session = %label(session),
            %expected,
            %actual,
            "ck-mc: the installed session differs from its trial; the expected baseline is kept so the next move can detect the change"
        );
    }
    Ok(())
}

fn replacement(contents: &Contents, session: &SessionRef, source: Option<&str>) -> install::Mode {
    let other = source.is_some_and(|source| {
        contents
            .session(&session.runner, &session.harness, &session.session)
            .and_then(|entry| entry.released.as_ref())
            .is_some_and(|released| released.cut != source)
    });
    if other {
        install::Mode::OtherLineage
    } else {
        install::Mode::SameLineage
    }
}

/// Steps 1 to 4 for the refs still staged.
struct ActivateRefs<'a> {
    staged: Vec<&'a Prepared>,
    pending: Vec<&'a Prepared>,
}

async fn prepare_install<H: Host>(
    host: &H,
    db: &Path,
    cut: &str,
    record: &Cut,
    refs: &ActivateRefs<'_>,
    contents: &Contents,
    request: String,
) -> Result<BTreeMap<String, Checked>, ErrorBody> {
    let staged = refs.staged.as_slice();
    // 1–2. Check the staged bytes and local rows for every ref before
    // writing anything. Retain the exact plan that passed its trial.
    let mut plans = BTreeMap::new();
    let source = super::service::restore_source(record);
    let source = source.as_ref().map(|cut| cut.as_str());
    // Closed first: a chat a retire closed gets the permanent refusal
    // whatever else is wrong with its rows (a delete stopped half way would
    // otherwise read as rows that moved on), and the files of every closed
    // chat of the cut go before the answer, because Entorhinal, which drives
    // the move, sends no abort after a refused activate. The store's record
    // of the closed chats is the durable one and the Gate this process's
    // copy, so both are read. This read gives the right answer; the claim
    // below is what decides against a retire landing at the same moment.
    let closed = closed_chats(host, db, staged).await?;
    if !closed.is_empty() {
        return Err(refuse_closed(db, cut, staged, &closed));
    }
    for one in staged {
        let session = key(one);
        // A retire deciding about the chat: ask again later.
        if let Some(refusal) = retired_refusal(host, &session) {
            let closed = closed_chats(host, db, staged).await?;
            if !closed.is_empty() {
                return Err(refuse_closed(db, cut, staged, &closed));
            }
            return Err(refusal);
        }
        let snapshot = staged_snapshot(db, cut, record, one)?;
        let r = Ref::new(&one.ref_kind, &one.reference);
        if host.historian_running(&session) {
            return Err(busy_refusal(
                &r,
                cortexkit_role_agent_data::busy::reason_codes::HISTORIAN_RUNNING,
                "A summarizer run or its second turn is in flight for this session.",
            ));
        }
        let baseline = baseline(contents, &session);
        let mode = replacement(contents, &session, source);
        let checked = check_local(
            db,
            &r,
            snapshot,
            Check {
                baseline,
                mode,
                cut,
                op: Op::Activate,
            },
        )
        .await?;
        plans.insert(one.session_ref.clone(), checked);
    }
    // 3. An undo image of each session with rows here, in either store.
    let mut images = BTreeMap::new();
    for one in staged {
        let local = &plans[&one.session_ref].local;
        let session = key(one);
        let state = host.state_rows(&session).map_err(|error| {
            unavailable(format!(
                "the sessions.db rows of session {} cannot be read for its undo image ({error}); send activate again",
                label(&session)
            ))
        })?;
        let has_state = state.as_object().is_some_and(|tables| !tables.is_empty());
        if local.fingerprint.rows == 0 && !has_state {
            continue;
        }
        let owner = session.clone();
        // A chat the store records closed by a retire is refused for good
        // here, as at the claim below; its rows are not read into an image.
        let rows = blocking(db, move |conn| {
            if crate::retire::rows::closed_chat(conn, &owner.session).map_err(|e| e.to_string())? {
                return Ok(None);
            }
            snapshot::read(conn, &owner).map(Some)
        })
        .await?;
        let Some(rows) = rows else {
            let closed = closed_chats(host, db, staged).await?;
            return Err(refuse_closed(db, cut, staged, &closed));
        };
        let image = canonical(&json!({
            "format": UNDO_FORMAT,
            "cut": cut,
            "runner": session.runner,
            "harness": session.harness,
            "session": session.session,
            "context": door::hex(&rows.bytes),
            "mode3": state,
            "journal": contents.session(&session.runner, &session.harness, &session.session),
        }));
        let file = undo_file(db, cut, &one.session_ref);
        crate::private_permissions::write_file_atomic(&file, &image).map_err(|error| {
            unavailable(format!(
                "the undo image of session {} could not be written to {} ({error}); send activate again",
                label(&session),
                file.display()
            ))
        })?;
        crash::point("activate undo image written").await;
        images.insert(one.session_ref.clone(), snapshot::sha256_hex(&image));
    }
    // Take all the names in the same context write as the hold checks.
    // A retire already closed is permanent and its staged files must go;
    // a local move ends on its own, so keep the snapshot for another try.
    #[cfg(test)]
    if let Ok(plan) = BEFORE_INSTALL_CLAIM.try_with(std::sync::Arc::clone) {
        crash::PLAN
            .scope(plan, crash::point("activate before claim"))
            .await;
    }
    match claim_install(db, cut, &refs.pending).await? {
        Some(install::ClaimRefusal::Retired(at)) => {
            let closed = closed_chats(host, db, staged).await?;
            return Err(if closed.is_empty() {
                closed_refusal(&at)
            } else {
                refuse_closed(db, cut, staged, &closed)
            });
        }
        Some(install::ClaimRefusal::Mover(index)) => {
            // The import is still staged and can be retried. These undo
            // images were only for this refused activation attempt.
            for session_ref in images.keys() {
                let _ = std::fs::remove_file(undo_file(db, cut, session_ref));
            }
            return Err(held_claim(refs.pending[index]));
        }
        None => {}
    }
    // Between the claim and the journal's record of the install, the store
    // names the install as an unfinished plan while the journal still says
    // staged: a retire waits (the chat is staged), a repeat of activate
    // claims again, and an abort clears the claim.
    crash::point("activate claimed").await;
    // 4. One journal write: every ref is being installed. From here on the
    // install is finished, never undone.
    let sessions: Vec<SessionRef> = staged.iter().map(|one| key(one)).collect();
    host.journal()
        .change(|contents| {
            for one in staged {
                let entry = contents.session_mut(&one.runner, &one.harness, &one.session);
                entry.moving = Some(Moving {
                        cut: cut.to_owned(),
                        state: MovingState::Activating,
                    });
                entry.baseline = plans[&one.session_ref].expected.clone();
            }
            if let Some(record) = contents.cuts.get_mut(cut) {
                record.undo_images.extend(images);
                record.activate_request = Some(request);
            }
        })
        .map_err(|error| {
            unavailable(format!(
                "the start of cut {cut}'s install could not be recorded ({error}); nothing was installed, send activate again"
            ))
        })?;
    crash::point("activate installing").await;
    for session in &sessions {
        tracing::info!(
            cut = %cut,
            session = %label(session),
            "ck-mc: session: installation by an agent-data cut is in progress; refusing session_moving until the install is finished by repeating activate or at the next start"
        );
    }
    Ok(plans)
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static BEFORE_INSTALL_CLAIM: std::sync::Arc<crash::Plan>;
}

async fn claim_install(
    db: &Path,
    cut: &str,
    pending: &[&Prepared],
) -> Result<Option<install::ClaimRefusal>, ErrorBody> {
    if pending.is_empty() {
        return Ok(None);
    }
    let cut = cut.to_owned();
    let claims = pending.iter().map(|one| key(one)).collect::<Vec<_>>();
    blocking(db, move |conn| install::claim(conn, &cut, &claims)).await
}

async fn completed_installs(
    db: &Path,
    cut: &str,
    activating: Vec<&Prepared>,
) -> Result<BTreeMap<String, String>, ErrorBody> {
    if activating.is_empty() {
        return Ok(BTreeMap::new());
    }
    let keys = activating
        .into_iter()
        .map(|one| {
            (
                install::key(cut, &one.harness, &one.session),
                one.session_ref.clone(),
                one.body.clone(),
            )
        })
        .collect::<Vec<_>>();
    blocking(db, move |conn| {
        let mut completed = BTreeMap::new();
        for (plan, session_ref, incoming) in keys {
            if let Some(raw) = install::completed(conn, &plan, &incoming)? {
                completed.insert(session_ref, raw);
            }
        }
        Ok(completed)
    })
    .await
}

fn held_claim(one: &Prepared) -> ErrorBody {
    held_by_mover(&Ref::new(&one.ref_kind, &one.reference))
}

pub(crate) fn held_by_mover(r: &Ref) -> ErrorBody {
    // Entorhinal retries busy automatically. A participant failure would
    // leave the install stuck even after the local move ends.
    const MESSAGE: &str = "This chat has an unfinished move to another harness on this computer. The install continues once that move is finished; if it has stopped, send the same move request again.";
    super::source::mover_hold_refusal(r, MESSAGE)
}

/// A staged snapshot, checked against the digest `import` recorded for it.
fn staged_snapshot(
    db: &Path,
    cut: &str,
    record: &Cut,
    one: &Prepared,
) -> Result<Snapshot, ErrorBody> {
    let file = staged_file(db, cut, &one.session_ref);
    let mismatch = |why: String| {
        ErrorBody::with_digest_mismatch_detail(
            DigestMismatchDetail::new(digest_mismatch_reason::STAGING_DIGEST_MISMATCH),
            format!(
                "The snapshot staged for session {} at {} {why}; it is not the one import checked, so it is not installed.",
                label(&key(one)),
                file.display()
            ),
        )
    };
    let bytes =
        std::fs::read(&file).map_err(|error| mismatch(format!("cannot be read ({error})")))?;
    if record.snapshots.get(&one.session_ref) != Some(&snapshot::sha256_hex(&bytes)) {
        return Err(mismatch("does not match its recorded digest".to_owned()));
    }
    snapshot::decode(&bytes).map_err(|why| mismatch(format!("no longer decodes ({why})")))
}

/// Step 5 for one ref: apply what is left of its install's plan, or, when
/// no plan is staged or its staging was cut short, build the plan from the
/// staged snapshot and apply it. A plan already done passes straight
/// through, so its own rows are never judged as changes here.
async fn install_one(
    db: &Path,
    cut: &str,
    record: &Cut,
    one: &Prepared,
    mode: install::Mode,
    planned: Option<install::InstallPlan>,
    needs_raw: bool,
) -> Result<String, ErrorBody> {
    let key = install::key(cut, &one.harness, &one.session);
    let resumed = {
        let key = key.clone();
        blocking(db, move |conn| install::resume(conn, &key)).await?
    };
    if !resumed {
        let prepared = match planned {
            Some(plan) => plan,
            None => {
                // Recovery did not reach a durable plan (or its staging
                // was interrupted). The original snapshot is still intact.
                let snapshot = staged_snapshot(db, cut, record, one)?;
                let cut = cut.to_owned();
                blocking(db, move |conn| {
                    install::prepare_recovery(conn, &snapshot, &cut, mode, needs_raw)
                })
                .await?
            }
        };
        blocking(db, move |conn| prepared.stage(conn)).await?;
    }
    let incoming = one.body.clone();
    blocking(db, move |conn| install::done(conn, &key, &incoming))
        .await?
        .ok_or_else(|| {
            unavailable(format!(
                "the install of session {} for cut {cut} did not finish; send activate again",
                label(&self::key(one))
            ))
        })
}

/// Step 6 for one ref. Each part is safe to repeat: the session is still
/// gated, so nothing has written its `sessions.db` rows since, and the facts
/// a second turn of another session took after an earlier pass are under
/// that turn's key, not the cut's.
async fn release_one<H: Host>(
    host: &H,
    db: &Path,
    cut: &str,
    one: &Prepared,
) -> Result<(), ErrorBody> {
    let session = key(one);
    // First, so no worker of the session writes sessions.db after it is
    // cleared. Context reads prefer a cached project to the installed
    // project link, so a stale one would serve the old project.
    host.reset(&session, cut);
    host.clear_state(&session).map_err(|error| {
        unavailable(format!(
            "sessions.db could not clear the rows of session {} ({error}); its install is done, send activate again to finish the move",
            label(&session)
        ))
    })?;
    crash::point("activate state cleared").await;
    let owner = session.clone();
    let cut_key = cut.to_owned();
    let plan = install::key(cut, &owner.harness, &owner.session);
    let released = blocking(db, move |conn| {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        #[cfg(feature = "context-db-timing")]
        let (started, changes) = (std::time::Instant::now(), tx.total_changes());
        let Some(released) =
            install::release_chat(&tx, &owner.harness, &owner.session, &cut_key, &plan)?
        else {
            return Ok(None);
        };
        tx.commit().map_err(|error| error.to_string())?;
        #[cfg(feature = "context-db-timing")]
        crate::context_db::timing::transaction(
            "install/release",
            conn.total_changes() - changes,
            started.elapsed(),
        );
        Ok(Some(released))
    })
    .await?
    .ok_or_else(|| {
        ErrorBody::with_participant_failed_detail(
            ParticipantFailedDetail::new("the completed install's progress record is missing"),
            format!(
                "Cannot finish installing {}: the completed install's progress record is missing.",
                label(&session)
            ),
        )
    })?;
    crash::point("activate facts released").await;
    tracing::info!(
        cut = %cut,
        session = %label(&session),
        released_count = %released,
        "ck-mc: session: installed by an agent-data cut; its sessions.db rows are cleared and waiting facts are retryable; it is served once the cut is recorded activated"
    );
    Ok(())
}

/// `abort {refs, cutId}` for a cut `import` staged here. Before `activate`
/// records the install, the staged files are deleted and the staged gate is
/// lifted. The cut's record stays, and so do the session's baseline and
/// its tombstone, the journal's note that the session was released from
/// here to another machine: a session released from here before is still
/// refused `session_moved` with the holder it had. Once the install is recorded it is finished,
/// never undone, so the abort is refused.
pub(crate) async fn abort<H: Host>(host: &H, cut: &str, record: &Cut) -> Result<Done, ErrorBody> {
    let db = host.context_db();
    let contents = host.journal().contents().ok_or_else(journal_unreadable)?;
    let mut staged = Vec::new();
    for one in &record.imported {
        let session = key(one);
        match contents
            .session(&session.runner, &session.harness, &session.session)
            .and_then(|entry| entry.moving.as_ref())
        {
            Some(moving) if moving.cut == cut && moving.state == MovingState::Activating => {
                return Err(invalid_state(
                    Step::Imported,
                    format!(
                        "Session {} is being installed by cut {cut}; an install once started is finished, never undone, so send activate again.",
                        label(&session)
                    ),
                ))
            }
            Some(moving) if moving.cut == cut => staged.push(session),
            _ => {}
        }
    }
    let mut after = Vec::new();
    if let Some(db) = &db {
        after.push(After::Remove(cut_folder(db, cut)));
        // An activate that was refused after it claimed the chat (see
        // `install::claim`) left the install named as an unfinished plan;
        // the install will not run, so it is no longer named.
        let keys: Vec<(String, String)> = staged
            .iter()
            .map(|session| {
                (
                    session.session.clone(),
                    install::key(cut, &session.harness, &session.session),
                )
            })
            .collect();
        if !keys.is_empty() {
            blocking(db, move |conn| {
                keys.iter()
                    .try_for_each(|(session, plan)| install::unclaim(conn, session, plan))
            })
            .await?;
        }
    }
    for session in &staged {
        tracing::info!(
            cut = %cut,
            session = %label(session),
            "ck-mc: agent-data cut: aborted before install; the staged snapshot is deleted and the session's rows here are unchanged"
        );
        after.push(After::Resume(session.clone()));
    }
    let cut = cut.to_owned();
    Ok(Done {
        edit: Box::new(move |contents, _| {
            contents.sessions.retain_mut(|entry| {
                let lifted = staged.iter().any(|session| {
                    entry.runner == session.runner
                        && entry.harness == session.harness
                        && entry.session == session.session
                }) && entry
                    .moving
                    .as_ref()
                    .is_some_and(|moving| moving.cut == cut && moving.state == MovingState::Staged);
                if lifted {
                    entry.moving = None;
                    return entry.released.is_some() || entry.baseline.is_some();
                }
                true
            });
            Ok(())
        }),
        after,
        ..Done::reply(&EmptyReply::new())
    })
}

/// The refusal of a move that would install chat id `session` while a
/// retire holds it here: while the retire decides or the chat is being
/// erased, ask again later (`unavailable`); once its data is being deleted
/// or deleted, the chat id is closed on this computer and the move fails.
fn retired_refusal<H: Host>(host: &H, session: &SessionRef) -> Option<ErrorBody> {
    retired_refusal_in(host.journal().gate(), session)
}

/// [`retired_refusal`] by the Gate alone, for a check inside a journal
/// edit, which has no host.
fn retired_refusal_in(gate: &super::gate::Gate, session: &SessionRef) -> Option<ErrorBody> {
    use super::gate::Retired;
    match gate.retired(&session.session)? {
        Retired::Deciding => Some(unavailable(format!(
            "{} is held while a retire of its agent decides about it; import again later",
            label(session)
        ))),
        // An erase holds the chat only until its own attempt ends.
        Retired::Erasing => Some(unavailable(format!(
            "{} is being erased; import again later",
            label(session)
        ))),
        Retired::Deleting | Retired::Deleted => Some(closed_refusal(session)),
    }
}

/// The refusal for the first of `sessions` the store records as closed by a
/// retire, or for a store that cannot be read.
fn closed_in_store(db: &Path, mut sessions: impl Iterator<Item = SessionRef>) -> Option<ErrorBody> {
    let conn = match rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(conn) => conn,
        Err(error) => return Some(unavailable(format!("mc.db: {error}"))),
    };
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    sessions.find_map(
        |session| match crate::retire::rows::closed_chat(&conn, &session.session) {
            Ok(false) => None,
            Ok(true) => Some(closed_refusal(&session)),
            Err(error) => Some(unavailable(format!("mc.db: {error}"))),
        },
    )
}

/// Whether this process's Gate holds chat id `session` closed by a retire:
/// being deleted or deleted.
fn gate_closed(gate: &super::gate::Gate, session: &str) -> bool {
    matches!(
        gate.retired(session),
        Some(super::gate::Retired::Deleting | super::gate::Retired::Deleted)
    )
}

/// The chats of `chats` a retire closed on this computer: those this
/// process's Gate holds closed, and those the store's record names closed.
async fn closed_chats<H: Host>(
    host: &H,
    db: &Path,
    chats: &[&Prepared],
) -> Result<std::collections::BTreeSet<String>, ErrorBody> {
    let gate = host.journal().gate();
    let mut closed: std::collections::BTreeSet<String> = chats
        .iter()
        .filter(|one| gate_closed(gate, &one.session))
        .map(|one| one.session.clone())
        .collect();
    let ids: Vec<String> = chats.iter().map(|one| one.session.clone()).collect();
    let in_store = blocking(db, move |conn| {
        let mut closed = Vec::new();
        for id in ids {
            if crate::retire::rows::closed_chat(conn, &id).map_err(|e| e.to_string())? {
                closed.push(id);
            }
        }
        Ok(closed)
    })
    .await?;
    closed.extend(in_store);
    Ok(closed)
}

/// Refuse a step of `cut` because a retire closed chats of it (`closed`,
/// not empty), after removing the files of every closed chat of the cut
/// ([`remove_closed_files`]).
fn refuse_closed(
    db: &Path,
    cut: &str,
    chats: &[&Prepared],
    closed: &std::collections::BTreeSet<String>,
) -> ErrorBody {
    let closed_chats: Vec<&&Prepared> = chats
        .iter()
        .filter(|one| closed.contains(&one.session))
        .collect();
    remove_closed_files(
        db,
        cut,
        closed_chats.iter().map(|one| one.session_ref.as_str()),
    );
    let first = closed_chats
        .first()
        .expect("a refusal for a closed chat names one");
    closed_refusal(&key(first))
}

/// Remove, for each chat of `cut` named by its session ref, the files of
/// the cut that hold its rows: its staged snapshot (the chat's text as the
/// move carries it) and its undo image (its local rows). Used for chats a
/// retire closed, whose rows can never be installed here, by every
/// refusal of such a chat and by the start's sweep. Only the files of
/// exactly this cut and these chats are touched. Returns how many files
/// were removed; a removal that fails is logged and left to the next
/// start's sweep.
pub(super) fn remove_closed_files<'a>(
    db: &Path,
    cut: &str,
    session_refs: impl IntoIterator<Item = &'a str>,
) -> usize {
    let mut removed = 0;
    for session_ref in session_refs {
        for file in [
            staged_file(db, cut, session_ref),
            undo_file(db, cut, session_ref),
        ] {
            match std::fs::remove_file(&file) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(
                    cut = %cut,
                    file = %file.display(),
                    %error,
                    "ck-mc: a file of a chat a retire closed could not be removed; the next start removes it"
                ),
            }
        }
    }
    removed
}

/// The refusal of a move or restore into chat id `session`, which a retire
/// closed on this computer: its data is being deleted or deleted.
fn closed_refusal(session: &SessionRef) -> ErrorBody {
    ErrorBody::with_participant_failed_detail(
        ParticipantFailedDetail::new("retired: the chat id is closed on this computer"),
        format!(
            "{} belonged to a retired agent whose data was deleted on this computer; it cannot be moved here",
            label(session)
        ),
    )
}

fn key(one: &Prepared) -> SessionRef {
    SessionRef::new(&one.runner, &one.harness, &one.session)
}

#[cfg(test)]
#[path = "receiver_switch_hold_tests.rs"]
mod switch_hold_tests;

#[cfg(test)]
mod cut_refusal_tests {
    use super::*;
    use crate::agent_data::door::table_tests;

    #[test]
    fn door_maintenance_cut_read_refusals_reach_the_driver() {
        let busy = table_tests::busy("session.read");
        for op in [Op::Import, Op::Diverged] {
            assert_eq!(
                serde_json::to_string(&cut_refusal(op, &busy)).unwrap(),
                r#"{"code":"unavailable","message":"Engram's session door refused session.read: busy (A restore is in progress)"}"#,
            );
        }

        let pending = table_tests::recovery_pending("session.read");
        assert_eq!(
            serde_json::to_string(&cut_refusal(Op::Import, &pending)).unwrap(),
            r#"{"code":"participant_failed","message":"Engram's session door refused session.read: restore_recovery_pending (The last restore did not finish). Fix this on this machine before the session can move here: Engram's restore recovery needs operator repair.","detail":{"reason":"session_door:restore_recovery_pending at none"}}"#,
        );
        // The diverged contract does not allow participant_failed; keep the diagnosis.
        assert_eq!(
            serde_json::to_string(&cut_refusal(Op::Diverged, &pending)).unwrap(),
            r#"{"code":"unavailable","message":"Engram's session door refused session.read: restore_recovery_pending (The last restore did not finish). Engram's restore recovery needs operator repair."}"#,
        );
    }
}
