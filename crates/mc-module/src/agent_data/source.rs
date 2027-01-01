//! The source side of a move: `prepare`, `export`, `release`, and `abort`
//! before `release`.
//!
//! `prepare` cuts each session where it stands. It runs on the session's
//! worker, parked between two jobs, so no Setup, notice or summary result
//! of the session runs while it checks, freezes and reads. Per ref:
//!
//! 1. Check `busy` again, and refuse if the session is busy.
//! 2. Freeze the session in the journal, durably, which also sets the gate:
//!    from here on every surface refuses it `session_moving`, and its worker
//!    holds what it is sent.
//! 3. In one short write transaction, reserve the session's waiting facts
//!    under `agent-data:<cutId>`, or refuse `busy` with `facts_in_flight`
//!    when a second-turn send holds one of them. A reply an earlier module
//!    process saved and no chat has taken up since is given up instead: its
//!    facts go back to the backlog and travel. A second turn of any
//!    session of the project takes `retryable` facts of every committed
//!    publication, and the gate cannot stop a turn of another session, so
//!    the move takes the facts out of reach instead. Nothing but this file
//!    lets that reservation go. When the summarizer's second turn takes
//!    facts to send, in ck-mc or in a plugin host, it first writes a stage
//!    row in `memory_stage_attempts` (stage `turn_two`) under a stage key
//!    built from the project, the publication and the attempt number, then
//!    marks each fact it takes `in_flight` with that key in
//!    `reserved_stage_key`. Every path that later lets such a fact go or
//!    decides it (revoking the send, releasing facts it did not use, giving
//!    up an unfinished stage, applying the answer) finds the facts by a key
//!    read from its own stage row or by joining that table on the key. The
//!    move's key, `agent-data:<cutId>`, has no stage row, so none of those
//!    paths ever selects a fact the move reserved.
//! 4. Read the session's rows and the schema version in one read
//!    transaction, and write the snapshot to a private file beside the
//!    journal.
//! 5. Check with Engram's session door that what earlier moves admitted to
//!    the session's stream is covered, and compute the cut's digest over the
//!    stream with this snapshot appended.
//!
//! When any ref is refused, or a later step fails, every session the cut's
//! `prepare` froze, in this attempt or in one a crash cut short, is
//! unfrozen before the reply: its reservation is released first, then
//! the journal stops naming it frozen, then its held jobs run. That order
//! holds everywhere a reservation is let go, so a fact is reserved under a
//! cut only while the journal records a session of that cut frozen or
//! released; a crash between the two writes leaves the session frozen, and
//! the repeated op or an `abort` finishes the work.
//!
//! The ops read and write `mc.db` on a blocking thread over a
//! connection of their own: the module's own connection serves every
//! session, and none of them should wait for a move.

use std::path::{Path, PathBuf};
use std::time::Duration;

use cortexkit_role_agent_data::busy::reason_codes;
use cortexkit_role_agent_data::errors::{
    BusyDetail, BusyRef, Detail, ErrorBody, InvalidStateDetail, ParticipantFailedDetail,
    RefusalCode,
};
use cortexkit_role_agent_data::export::{ExportReply, ExportedItem};
use cortexkit_role_agent_data::prepare::{PrepareReply, PreparedItem};
use cortexkit_role_agent_data::refs::{Ref, Refs};
use cortexkit_role_agent_data::release::{ReleaseReply, ReleaseTarget};
use cortexkit_role_agent_data::step::Step;
use cortexkit_role_agent_data::{EmptyReply, Op};
use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};

use super::busy::{self, HeldFact};
use super::journal::{self, Contents, Cut, Journal, Moving, MovingState, Prepared, Released};
use super::service::{canonical, journal_unreadable, After, Done, Host, Park, Parked};
use super::{crash, door, moved, resolve, snapshot};
use crate::context_db::SCHEMA_VERSION;

/// How long an [`abort`] works on Engram's door in all. Its chats stay frozen
/// meanwhile, so what the door did not take by then waits for the next
/// `prepare`.
const ABORT_DOOR_WAIT: Duration = Duration::from_secs(10);

/// How long a move waits for a `mc.db` lock another host holds. The
/// move runs on a thread of its own, so the wait holds up no session.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The folder of a cut's files, beside the journal.
pub fn cut_folder(context_db: &Path, cut: &str) -> PathBuf {
    journal::folder(context_db).join("cuts").join(cut)
}

/// The snapshot `prepare` wrote for one session of a cut.
pub fn snapshot_file(context_db: &Path, cut: &str, session_ref: &str) -> PathBuf {
    cut_folder(context_db, cut).join(snapshot_name(session_ref))
}

fn snapshot_name(session_ref: &str) -> String {
    format!("{session_ref}.snapshot")
}

pub use crate::run_ends::session_ref;

/// `prepare {refs, cutId}`.
pub(crate) async fn prepare<H: Host>(host: &H, cut: &str, refs: &Refs) -> Result<Done, ErrorBody> {
    let db = host.context_db().ok_or_else(no_store)?;
    if let Some(found) = session_schema_mismatch(host) {
        return Err(prepare_version_mismatch(
            "sessions.db",
            i64::from(found),
            crate::store::SCHEMA_VERSION,
        ));
    }
    let found = context_schema(&db).await?;
    if found != i64::from(SCHEMA_VERSION) {
        return Err(prepare_version_mismatch("mc.db", found, SCHEMA_VERSION));
    }
    let prepared = match cut_each(host, &db, cut, refs).await {
        Ok(prepared) => prepared,
        Err(refusal) => return Err(unfreeze(host, &db, cut, refusal).await),
    };
    let stream = host.stream();
    let items = refs
        .iter()
        .zip(&prepared)
        .map(|(r, (one, format))| {
            PreparedItem::new(
                &r.ref_kind,
                &r.r#ref,
                &one.session_ref,
                &stream,
                one.end,
                &one.digest,
                format,
                true,
            )
        })
        .collect();
    let reply = canonical(&PrepareReply::new(items, Vec::new()));
    let cut = cut.to_owned();
    let prepared: Vec<Prepared> = prepared.into_iter().map(|(one, _)| one).collect();
    Ok(Done {
        reply,
        edit: Box::new(move |contents, _| {
            if let Some(record) = contents.cuts.get_mut(&cut) {
                record.prepared = prepared;
            }
            Ok(())
        }),
        after: Vec::new(),
    })
}

pub(super) fn session_schema_mismatch(host: &impl Host) -> Option<u32> {
    host.sessions_version()
        .filter(|found| *found != crate::store::SCHEMA_VERSION)
}

pub(super) async fn context_schema(db: &Path) -> Result<i64, ErrorBody> {
    blocking(db, |conn| {
        crate::context_db::live_schema_version(conn).map_err(|error| error.to_string())
    })
    .await
}

fn prepare_version_mismatch(store: &str, found: i64, current: u32) -> ErrorBody {
    // Prepare may not answer incompatible_version. A retry on a matching
    // build can go ahead.
    unavailable(format!(
        "incompatible_version: {store} is at schema version {found} and this ck-mc reads version {current}; run the ck-mc built for this {store}, then prepare again"
    ))
}

/// Resolve every ref and refuse the ones that cannot be cut before
/// anything is frozen, then take steps 1 to 5 for each ref in turn.
async fn cut_each<H: Host>(
    host: &H,
    db: &Path,
    cut: &str,
    refs: &Refs,
) -> Result<Vec<(Prepared, String)>, ErrorBody> {
    let mut sessions = Vec::with_capacity(refs.len());
    for r in refs.iter() {
        sessions.push(resolve::session(host, r).await?);
    }
    // mc.db keys a session's rows by harness and session id alone, so
    // two refs naming the same rows would cut them twice.
    for (index, session) in sessions.iter().enumerate() {
        if let Some(earlier) = sessions[..index]
            .iter()
            .position(|earlier| same_rows(earlier, session))
        {
            let (first, second) = (&refs.as_slice()[earlier], &refs.as_slice()[index]);
            return Err(ErrorBody::new(
                RefusalCode::NotExportable,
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
    {
        let contents = host.journal().contents().ok_or_else(journal_unreadable)?;
        for (r, session) in refs.iter().zip(&sessions) {
            if let Some(refusal) = held_elsewhere(&contents, cut, r, session) {
                return Err(refusal);
            }
        }
    }
    // Refuse an inexact integer before freezing even the first ref. The
    // writer checks it again after reservation in case the rows changed.
    let check = sessions.clone();
    blocking(db, move |conn| Ok(snapshot::check_exportable(conn, &check)))
        .await?
        .map_err(snapshot_refusal)?;
    let mut prepared = Vec::with_capacity(refs.len());
    for (r, session) in refs.iter().zip(&sessions) {
        prepared.push(prepare_one(host, db, cut, r, session).await?);
    }
    Ok(prepared)
}

/// Refuse a chat whose earlier history is filed under another name. The
/// contract lists every refusal code there is and has none for it. Another would
/// go out as `unavailable`, which a driver retries. `participant_failed` ends
/// the operation on every step and has a place for this module's own code.
pub(super) fn sealed_history(message: String) -> ErrorBody {
    ErrorBody::with_participant_failed_detail(
        ParticipantFailedDetail::new(snapshot::SEALED_HISTORY),
        message,
    )
}

fn snapshot_refusal(error: snapshot::ReadError) -> ErrorBody {
    match error {
        error @ snapshot::ReadError::InexactInteger { .. } => {
            ErrorBody::new(RefusalCode::NotExportable, error.to_string())
        }
        error @ snapshot::ReadError::LeftBySwitch { .. } => sealed_history(error.to_string()),
        snapshot::ReadError::Store(error) => unavailable(format!("mc.db: {error}")),
        snapshot::ReadError::Sqlite(error) => unavailable(format!("mc.db: {error}")),
    }
}

/// Steps 1 to 5 for one ref. Returns where the cut ends for it, and the
/// format its `prepare` item names.
async fn prepare_one<H: Host>(
    host: &H,
    db: &Path,
    cut: &str,
    r: &Ref,
    session: &SessionRef,
) -> Result<(Prepared, String), ErrorBody> {
    // 1. Stop the session's worker between two jobs, and check busy there.
    // The chat id is claimed against a retire first, before anything of it
    // is read, and stays claimed until the freeze makes the journal hold it:
    // a retire and a move never both start on one chat. A chat id a retire
    // holds is not moved: while it decides, ask again later; once its rows
    // are being deleted or deleted, never.
    let _claim = host
        .journal()
        .gate()
        .claim_for_move(&session.session)
        .map_err(|gated| match gated.code {
            super::gate::SESSION_MOVING => unavailable(format!(
                "{} is held while a retire of its agent decides about it; prepare again later",
                label(session)
            )),
            _ => ErrorBody::new(
                RefusalCode::NotExportable,
                format!(
                    "{} belonged to a retired agent and its data is deleted on this computer; it is not moved",
                    label(session)
                ),
            ),
        })?;
    let mut parked = park(host, r, session).await?;
    check_running(host, r, session, parked.as_ref())?;
    check_facts(db, r, session).await?;
    switch_refusal(host.journal().gate(), r, session)?;
    // 2. First record this move's hold on the chat in `mc.db`, so a
    // competing local move and this freeze are ordered by one SQLite write
    // lock. Reserve and read only after the freeze.
    #[cfg(test)]
    crash::point("prepare ready to freeze").await;
    let at = session.clone();
    let outgoing_cut = cut.to_owned();
    #[cfg(test)]
    let observe_busy = OUTGOING_BUSY
        .try_with(|hook| hook.lock().unwrap().take())
        .ok()
        .flatten();
    match blocking(db, move |conn| {
        #[cfg(test)]
        if let Some(hook) = observe_busy {
            let mut hook = Some(hook);
            conn.busy_handler(Some(move |_| {
                if let Some(hook) = hook.take() {
                    hook();
                    true
                } else {
                    false
                }
            }))
            .map_err(|error| error.to_string())?;
        }
        super::outgoing::claim(conn, &at, &outgoing_cut)
    })
    .await?
    {
        super::outgoing::Claim::Taken => {}
        super::outgoing::Claim::LocalMove => return Err(mover_hold_refusal(r,
            "This chat has an unfinished move to another harness on this computer; preparing it to move can continue once that move is finished.")),
        super::outgoing::Claim::OtherCut => {
            return Err(busy_refusal(
                r,
                CHAT_HELD,
                "Another outgoing cut is preparing this chat.",
            ))
        }
    }
    crash::point("prepare outgoing hold recorded").await;
    if let Err(refusal) = freeze(host.journal(), cut, r, session) {
        clear_outgoing(host.journal(), db, vec![(session.clone(), cut.to_owned())]).await;
        return Err(refusal);
    }
    crash::point("prepare frozen").await;
    // A session with no worker at the check may have got one since, from a
    // Setup admitted just before the freeze. Its worker holds every job it
    // takes from now on; parking it waits for one it already started.
    if parked.is_none() {
        parked = park(host, r, session).await?;
        check_running(host, r, session, parked.as_ref())?;
    }
    // 3. Reserve the waiting facts, or refuse when a send holds one.
    let key = moved::reservation(cut);
    let owner = session.clone();
    if let Err(held) = blocking(db, move |conn| reserve(conn, &owner, &key)).await? {
        busy::log_held_fact(session, &held);
        return Err(held_refusal(r, &held));
    }
    crash::point("prepare reserved").await;
    // 4. The rows and the schema version, read in one transaction.
    let owner = session.clone();
    let owners = host.memory_owners(session);
    let encoded = blocking(db, move |conn| {
        Ok(snapshot::read_checked(conn, &owner, &owners))
    })
    .await?
    .map_err(snapshot_refusal)?;
    let version = encoded.header.schema_version;
    if version != super::formats::WIRE_SCHEMA_VERSION {
        return Err(unavailable(format!("incompatible_version: the snapshot has format {version}, but this build writes format {}", super::formats::WIRE_SCHEMA_VERSION)));
    }
    let session_ref = session_ref(session);
    let file = snapshot_file(db, cut, &session_ref);
    crate::private_permissions::write_file_atomic(&file, &encoded.bytes).map_err(|error| {
        unavailable(format!(
            "the snapshot of {} could not be written to {} ({error})",
            label(session),
            file.display()
        ))
    })?;
    crash::point("prepare snapshot written").await;
    // 5. The cut builds on what earlier moves admitted, once the stream
    // ends in a whole snapshot.
    let refused = |error| door_refusal(Op::Prepare, r, Step::None, error);
    complete_kept(host, db, &session_ref)
        .await
        .map_err(refused)?;
    let mut start = door::offsets(host, &session_ref)
        .await
        .map_err(refused)?
        .durable_offset;
    let digest = match door::digest(host, &session_ref, start, &encoded.bytes).await {
        // The stream holds a snapshot that is cut off, and nobody can
        // complete it any more: a repair of Engram's store or a lost file of
        // an interrupted export leaves it so. Each snapshot in the stream is
        // only a copy for a move, and this chat's rows are in `mc.db`. So the
        // stream starts anew; otherwise the chat could never move again.
        Err(torn) if torn.code == door::TORN => {
            tracing::warn!(
                cut = %cut,
                session = %session.session,
                reason = %torn.message,
                "ck-mc: agent-data: a chat's stream on Engram holds a snapshot that is cut off; it starts anew"
            );
            start = door::start_anew(host, &session_ref).await.map_err(refused)?;
            door::digest(host, &session_ref, start, &encoded.bytes).await
        }
        answer => answer,
    }
    .map_err(refused)?;
    drop(parked);
    let format = format!("{}+context.db/{version}", snapshot::FORMAT);
    Ok((
        Prepared {
            ref_kind: r.ref_kind.clone(),
            reference: r.r#ref.clone(),
            runner: session.runner.clone(),
            harness: session.harness.clone(),
            session: session.session.clone(),
            session_ref,
            start,
            end: start + encoded.bytes.len() as u64,
            digest,
            body: encoded.header.body_sha256,
        },
        format,
    ))
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static OUTGOING_BUSY: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>;
}

/// `export {refs, cutId}`: admit each prepared snapshot to the door, from
/// wherever the door's stream already ends, and record each session's
/// baseline: the snapshot's fingerprint with local project ids removed.
pub(crate) async fn export<H: Host>(
    host: &H,
    cut: &str,
    record: &Cut,
    refs: &Refs,
) -> Result<Done, ErrorBody> {
    let db = host.context_db().ok_or_else(no_store)?;
    let mut items = Vec::with_capacity(refs.len());
    let mut baselines = Vec::with_capacity(refs.len());
    for r in refs.iter() {
        let one = record
            .prepared
            .iter()
            .find(|one| one.ref_kind == r.ref_kind && one.reference == r.r#ref)
            .ok_or_else(|| {
                unavailable(format!(
                    "cut {cut} recorded no snapshot for {}/{}; abort the move",
                    r.ref_kind, r.r#ref
                ))
            })?;
        let file = snapshot_file(&db, cut, &one.session_ref);
        let bytes = std::fs::read(&file).map_err(|error| {
            unavailable(format!(
                "the snapshot prepare wrote to {} cannot be read ({error}); abort the move and prepare it again",
                file.display()
            ))
        })?;
        if !is_prepared(one, &bytes) {
            return Err(unavailable(format!(
                "the snapshot at {} is not the one prepare wrote; abort the move and prepare it again",
                file.display()
            )));
        }
        let baseline = snapshot::export_baseline(&bytes).map_err(|why| {
            unavailable(format!(
                "the prepared snapshot at {} cannot make a comparison baseline ({why})",
                file.display()
            ))
        })?;
        door::admit(host, &one.session_ref, one.start, &bytes)
            .await
            .map_err(|error| door_refusal(Op::Export, r, record.step, error))?;
        crash::point("export admitted").await;
        items.push(ExportedItem::new(&one.session_ref, one.end));
        baselines.push((one.clone(), baseline));
    }
    let names = baselines
        .iter()
        .map(|(one, _)| SessionRef::new(&one.runner, &one.harness, &one.session))
        .collect();
    Ok(Done {
        reply: canonical(&ExportReply::new(items)),
        edit: Box::new(move |contents, _| {
            for (one, baseline) in baselines {
                contents
                    .session_mut(&one.runner, &one.harness, &one.session)
                    .baseline = Some(baseline);
            }
            Ok(())
        }),
        after: vec![After::ClearRestoredBaselines(db, names)],
    })
}

/// Whether `bytes` are the snapshot `prepare` recorded as `one`.
fn is_prepared(one: &Prepared, bytes: &[u8]) -> bool {
    bytes.len() as u64 == one.end - one.start
        && body_digest(bytes).as_deref() == Some(one.body.as_str())
}

/// The snapshots of an aborted cut that may still be on disk to complete
/// their chat's stream ([`abort`]). The door takes a page whole, so only a
/// snapshot of more than one page can be left half admitted.
fn may_be_kept(record: &Cut) -> impl Iterator<Item = &Prepared> {
    record
        .prepared
        .iter()
        .filter(move |one| record.step == Step::Aborted && spans_pages(one))
}

fn spans_pages(one: &Prepared) -> bool {
    one.end - one.start > door::PAGE as u64
}

/// When `one`'s stream ends inside the snapshot of `cut`, admit the rest of
/// it from the file, so the stream ends in a whole snapshot that later cuts
/// can build on. A stream that ends anywhere else needs nothing from this
/// file, and a file that is not that snapshot can't help.
async fn complete_stream<H: Host>(
    host: &H,
    db: &Path,
    cut: &str,
    one: &Prepared,
) -> Result<(), door::DoorError> {
    let bytes = std::fs::read(snapshot_file(db, cut, &one.session_ref)).unwrap_or_default();
    if !is_prepared(one, &bytes) {
        return Ok(());
    }
    let end = door::offsets(host, &one.session_ref).await?.durable_offset;
    if end > one.start && end < one.end {
        door::admit(host, &one.session_ref, one.start, &bytes).await?;
    }
    Ok(())
}

/// Complete the session's stream from a snapshot an earlier [`abort`] kept,
/// and delete the file.
async fn complete_kept<H: Host>(
    host: &H,
    db: &Path,
    session_ref: &str,
) -> Result<(), door::DoorError> {
    let Some(contents) = host.journal().contents() else {
        return Ok(());
    };
    let kept: Vec<(&String, &Prepared)> = contents
        .cuts
        .iter()
        .flat_map(|(cut, record)| may_be_kept(record).map(move |one| (cut, one)))
        .filter(|(_, one)| one.session_ref == session_ref)
        .collect();
    for (cut, one) in kept {
        let file = snapshot_file(db, cut, session_ref);
        if file.exists() {
            complete_stream(host, db, cut, one).await?;
            // A file that stays is looked at again by the next prepare.
            let _ = remove_snapshot(&file);
        }
    }
    Ok(())
}

/// Delete one snapshot, and its cut's folder once that is empty.
fn remove_snapshot(file: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    if let Some(folder) = file.parent() {
        let _ = std::fs::remove_dir(folder);
    }
    Ok(())
}

/// Delete the snapshots kept for an erased chat, under `harness` or, without
/// one, under every harness: they hold the chat's text. Only the journal
/// names them, so one that can't be read is an error: the caller tries again
/// instead of calling the chat deleted while its text may still be here.
pub(crate) fn remove_kept(
    journal: &Journal,
    harness: Option<&str>,
    session: &str,
) -> Result<(), String> {
    let contents = journal
        .contents()
        .ok_or("the move journal can't be read, so the chat's kept snapshots are unknown")?;
    for (cut, record) in &contents.cuts {
        let Some(folder) = journal.cut_folder(cut) else {
            return Ok(());
        };
        for one in may_be_kept(record).filter(|one| {
            one.session == session && harness.is_none_or(|harness| one.harness == harness)
        }) {
            let file = folder.join(snapshot_name(&one.session_ref));
            remove_snapshot(&file).map_err(|error| {
                format!(
                    "the snapshot {} could not be deleted: {error}",
                    file.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Turn the freeze into a tombstone carrying the archive id or the new
/// computer's identity. Every surface then refuses the session, including
/// reads, and its worker state is discarded. Its facts stay reserved, so
/// this machine never decides them again; a move back or restore replaces them.
pub(crate) fn release<H: Host>(
    host: &H,
    cut: &str,
    record: &Cut,
    target: &ReleaseTarget,
) -> Result<Done, ErrorBody> {
    let contents = host.journal().contents().ok_or_else(journal_unreadable)?;
    let sessions: Vec<SessionRef> = record
        .prepared
        .iter()
        .map(|one| SessionRef::new(&one.runner, &one.harness, &one.session))
        .collect();
    for session in &sessions {
        let frozen = contents
            .session(&session.runner, &session.harness, &session.session)
            .and_then(|entry| entry.moving.as_ref())
            .is_some_and(|moving| moving.cut == cut && moving.state == MovingState::Frozen);
        if !frozen {
            return Err(unavailable(format!(
                "session {} is not frozen by cut {cut} as its export left it; the journal was changed by hand",
                label(session)
            )));
        }
    }
    let mut after: Vec<After> = sessions
        .iter()
        .map(|session| After::Forget(session.clone(), cut.to_owned()))
        .collect();
    if let Some(db) = host.context_db() {
        after.push(After::Remove(cut_folder(&db, cut)));
    }
    let tombstone = match target {
        ReleaseTarget::Holder { holder, holder_box } => Released {
            cut: cut.to_owned(),
            holder: holder.clone(),
            holder_box: holder_box.clone(),
            archive: None,
        },
        ReleaseTarget::Archive { archive } => Released {
            cut: cut.to_owned(),
            holder: String::new(),
            holder_box: None,
            archive: Some(archive.clone()),
        },
        _ => {
            return Err(ErrorBody::new(
                RefusalCode::InvalidRequest,
                "Unsupported release target.",
            ))
        }
    };
    Ok(Done {
        reply: canonical(&ReleaseReply::new(true)),
        edit: Box::new(move |contents, _| {
            for session in &sessions {
                let entry =
                    contents.session_mut(&session.runner, &session.harness, &session.session);
                entry.moving = None;
                entry.released = Some(tombstone.clone());
            }
            Ok(())
        }),
        after,
    })
}

/// `abort {refs, cutId}` on the source, or for a cut this machine never
/// saw. The cut's reservation is released before the journal write that
/// unfreezes its sessions and records the cut aborted; the snapshot files
/// are deleted and the held jobs run once that write is durable. A cut
/// never seen here froze nothing, so its abort touches no data.
///
/// An `export` that stopped half way left part of a snapshot at the end of
/// the session's stream, which no later cut could build on. So the rest is
/// admitted first. When the door does not take it, the session is served
/// again all the same, and its snapshot file stays until the session's next
/// `prepare` completes the stream ([`complete_kept`]), until the chat is
/// erased ([`remove_kept`]), or until a start finds the chat gone
/// ([`sweep`]).
pub(crate) async fn abort<H: Host>(host: &H, cut: &str) -> Result<Done, ErrorBody> {
    let contents = host.journal().contents().ok_or_else(journal_unreadable)?;
    let mut frozen = Vec::new();
    for entry in &contents.sessions {
        match &entry.moving {
            Some(moving) if moving.cut == cut && moving.state == MovingState::Frozen => frozen
                .push(SessionRef::new(
                    &entry.runner,
                    &entry.harness,
                    &entry.session,
                )),
            // The service sends a cut `import` started here to the
            // receiver's abort, so a session staged or being installed by
            // a cut at any other step was written into the journal by hand.
            Some(moving) if moving.cut == cut => {
                return Err(unavailable(format!(
                    "session {}/{}/{} is {} by cut {cut}, which this machine did not import; the journal was changed by hand",
                    entry.runner,
                    entry.harness,
                    entry.session,
                    moving.state.describe()
                )))
            }
            _ => {}
        }
    }
    let db = host.context_db();
    // An `export` that was answered admitted every snapshot whole.
    let record = contents
        .cuts
        .get(cut)
        .filter(|record| record.step == Step::Prepared);
    let mut kept = Vec::new();
    if let (Some(db), Some(record)) = (&db, record) {
        let deadline = tokio::time::Instant::now() + ABORT_DOOR_WAIT;
        for one in &record.prepared {
            if !spans_pages(one) {
                continue;
            }
            let code = match tokio::time::timeout_at(deadline, complete_stream(host, db, cut, one))
                .await
            {
                Ok(Ok(())) => continue,
                Ok(Err(error)) => error.code,
                Err(_) => "no_answer_in_time".to_owned(),
            };
            tracing::warn!(
                cut = %cut,
                session = %label(&SessionRef::new(&one.runner, &one.harness, &one.session)),
                code = %code,
                "ck-mc: agent-data cut: aborted before Engram's door said the session's stream ends in a whole snapshot; the snapshot file is kept and the session's next prepare completes the stream"
            );
            kept.push(&one.session_ref);
        }
    }
    if let (Some(db), false) = (&db, frozen.is_empty()) {
        let key = moved::reservation(cut);
        let released = blocking(db, move |conn| release_reservation(conn, &key)).await?;
        crash::point("abort reservation released").await;
        tracing::info!(
            cut = %cut,
            released_count = %released,
            "ck-mc: agent-data cut: aborted; reserved facts are retryable again"
        );
    }
    let mut after = Vec::new();
    if let Some(db) = &db {
        if !frozen.is_empty() {
            after.push(After::ClearOutgoing(
                db.clone(),
                frozen
                    .iter()
                    .cloned()
                    .map(|session| (session, cut.to_owned()))
                    .collect(),
            ));
        }
        if kept.is_empty() {
            after.push(After::Remove(cut_folder(db, cut)));
        } else {
            after.extend(
                record
                    .iter()
                    .flat_map(|record| &record.prepared)
                    .filter(|one| !kept.contains(&&one.session_ref))
                    .map(|one| After::Remove(snapshot_file(db, cut, &one.session_ref))),
            );
        }
    }
    for session in &frozen {
        tracing::info!(
            cut = %cut,
            session = %label(session),
            "ck-mc: session: served again after aborting the agent-data cut; the jobs it held run now"
        );
        after.push(After::Resume(session.clone()));
    }
    let cut = cut.to_owned();
    Ok(Done {
        edit: Box::new(move |contents, _| {
            for session in &frozen {
                lift(contents, session, &cut);
            }
            Ok(())
        }),
        after,
        ..Done::reply(&EmptyReply::new())
    })
}

/// Unfreeze every session a refused `prepare` of `cut` left frozen, this
/// attempt's and any earlier attempt's a crash cut short, and pass its
/// refusal on. `prepare` is a cut's first op on the source, so only it
/// freezes sessions under the cut before a reply is recorded. The
/// reservation is released first, then the journal stops naming the
/// sessions frozen, then their held jobs run. When either write fails the
/// sessions stay frozen, which is safe: a repeat of the same `prepare` or an
/// `abort` lets them go.
async fn unfreeze<H: Host>(host: &H, db: &Path, cut: &str, refusal: ErrorBody) -> ErrorBody {
    let Some(contents) = host.journal().contents() else {
        return refusal;
    };
    let froze = frozen_by(&contents, cut);
    if froze.is_empty() {
        return refusal;
    }
    let names = froze.iter().map(label).collect::<Vec<_>>().join(", ");
    let key = moved::reservation(cut);
    if let Err(error) = blocking(db, move |conn| release_reservation(conn, &key)).await {
        tracing::error!(
            cut = %cut,
            refusal = %refusal.message,
            error = %error.message,
            sessions = %names,
            "ck-mc: prepare for an agent-data cut was refused and its reserved facts could not be released; sessions stay frozen until prepare is sent again or the move is aborted"
        );
        return unavailable(format!(
            "{} The sessions this prepare froze could not be unfrozen ({}); send the same prepare again or abort the move.",
            refusal.message, error.message
        ));
    }
    crash::point("prepare reservation released").await;
    let lifted = host.journal().change(|contents| {
        for session in &froze {
            lift(contents, session, cut);
        }
    });
    if let Err(error) = lifted {
        tracing::error!(
            cut = %cut,
            refusal = %refusal.message,
            sessions = %names,
            %error,
            "ck-mc: prepare for an agent-data cut was refused and the journal could not unfreeze sessions; they stay frozen until prepare is sent again or the move is aborted"
        );
        return unavailable(format!(
            "{} The sessions this prepare froze could not be unfrozen ({error}); send the same prepare again or abort the move.",
            refusal.message
        ));
    }
    crash::point("prepare unfrozen").await;
    clear_outgoing(
        host.journal(),
        db,
        froze
            .iter()
            .cloned()
            .map(|session| (session, cut.to_owned()))
            .collect(),
    )
    .await;
    let _ = std::fs::remove_dir_all(cut_folder(db, cut));
    tracing::info!(
        cut = %cut,
        refusal = %refusal.message,
        sessions = %names,
        "ck-mc: prepare for an agent-data cut was refused; sessions are unfrozen and the jobs held for them run now"
    );
    for session in &froze {
        host.resume(session);
    }
    refusal
}

pub(super) async fn clear_outgoing(journal: &Journal, db: &Path, holds: Vec<(SessionRef, String)>) {
    let Some(contents) = journal.durable_contents() else {
        return;
    };
    if let Err(error) = blocking(db, move |conn| {
        super::outgoing::lift(conn, &contents, holds)
    })
    .await
    {
        tracing::warn!(error = %error.message, "ck-mc: an outgoing chat hold could not be removed; the next module start checks it against the journal");
    }
}

/// The sessions frozen at the source under `cut`.
fn frozen_by(contents: &Contents, cut: &str) -> Vec<SessionRef> {
    contents
        .sessions
        .iter()
        .filter(|entry| {
            entry
                .moving
                .as_ref()
                .is_some_and(|moving| moving.cut == cut && moving.state == MovingState::Frozen)
        })
        .map(|entry| SessionRef::new(&entry.runner, &entry.harness, &entry.session))
        .collect()
}

/// Delete the files of cuts that ended, left behind by a crash between the
/// journal write that ended the cut and their deletion. A cut a session is
/// still frozen, staged or installed under keeps its files, and an aborted
/// one keeps each snapshot its chat's next `prepare` may need ([`abort`])
/// while the chat is still here.
pub fn sweep(context_db: &Path, journal: &Journal) {
    let Some(contents) = journal.contents() else {
        return;
    };
    let Ok(folders) = std::fs::read_dir(journal::folder(context_db).join("cuts")) else {
        return;
    };
    let gone = |one: &Prepared| {
        Connection::open_with_flags(context_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .is_ok_and(|conn| chat_gone(&conn, &one.harness, &one.session))
    };
    for folder in folders.flatten() {
        let cut = folder.file_name().to_string_lossy().into_owned();
        remove_closed_staged(context_db, &contents, &cut);
        let held = contents.sessions.iter().any(|entry| {
            entry
                .moving
                .as_ref()
                .is_some_and(|moving| moving.cut == cut)
        });
        let ended = contents.cuts.get(&cut).is_none_or(|record| {
            matches!(
                record.step,
                Step::Aborted | Step::Released | Step::Activated | Step::None
            )
        });
        if !held && ended {
            let mut waiting = false;
            for one in contents.cuts.get(&cut).into_iter().flat_map(may_be_kept) {
                let file = snapshot_file(context_db, &cut, &one.session_ref);
                if !file.exists() {
                    continue;
                }
                if gone(one) {
                    let _ = std::fs::remove_file(&file);
                } else {
                    waiting = true;
                }
            }
            if waiting {
                continue;
            }
            match std::fs::remove_dir_all(folder.path()) {
                Ok(()) => tracing::info!(
                    cut = %cut,
                    "ck-mc: deleted the files of an agent-data cut that has ended"
                ),
                Err(error) => tracing::warn!(
                    cut = %cut,
                    %error,
                    "ck-mc: the files of an ended agent-data cut could not be deleted; they can be deleted by hand"
                ),
            }
        }
    }
}

/// Whether nothing a snapshot carries is left of the chat here. A store that
/// can't be read answers no.
pub(crate) fn chat_gone(conn: &Connection, harness: &str, session: &str) -> bool {
    snapshot::fingerprint(conn, harness, session).is_ok_and(|left| left.rows == 0)
}

/// Remove the files of every chat of `cut` that a retire closed (being
/// deleted, deleted or parked) while the journal still records it staged:
/// its staged snapshot and its undo image
/// ([`super::receiver::remove_closed_files`]). Such files hold the chat's
/// rows and can never be installed here. The import's edit and the
/// retire's look are ordered so that a staged snapshot never stays
/// (`Journal::under_lock`), and a refused activate removes both files; an
/// undo image can still be left by a crash between its write and a
/// decision made past this process's Gate. Finding any is logged as an
/// error naming the cut, once per chat.
fn remove_closed_staged(context_db: &Path, contents: &Contents, cut: &str) {
    let Some(record) = contents.cuts.get(cut) else {
        return;
    };
    let staged: Vec<&super::journal::Prepared> = record
        .imported
        .iter()
        .filter(|one| {
            contents
                .session(&one.runner, &one.harness, &one.session)
                .and_then(|entry| entry.moving.as_ref())
                .is_some_and(|moving| moving.cut == cut && moving.state == MovingState::Staged)
        })
        .collect();
    if staged.is_empty() {
        return;
    }
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        context_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) else {
        return;
    };
    for one in staged {
        if !crate::retire::rows::closed_chat(&conn, &one.session).unwrap_or(false) {
            continue;
        }
        let removed =
            super::receiver::remove_closed_files(context_db, cut, [one.session_ref.as_str()]);
        if removed > 0 {
            tracing::error!(
                cut = %cut,
                session = %one.session,
                files = removed,
                "ck-mc: files of a chat a retire closed were left by an agent-data cut; they are removed, and the order between the retire and the move was broken"
            );
        }
    }
}

/// Stop the session's worker between two jobs, or learn it has none.
async fn park<H: Host>(
    host: &H,
    r: &Ref,
    session: &SessionRef,
) -> Result<Option<Parked>, ErrorBody> {
    match host.park(session, busy::BUDGET).await {
        Park::NoWorker => Ok(None),
        Park::Parked(parked) => Ok(Some(parked)),
        Park::NoAnswer => Err(busy_refusal(
            r,
            busy::UNKNOWN,
            "The session's worker did not answer in time.",
        )),
    }
}

/// `busy`'s causes that only this process knows: a summarizer run, and a
/// view the parked worker offered and the runner has not confirmed.
fn check_running<H: Host>(
    host: &H,
    r: &Ref,
    session: &SessionRef,
    parked: Option<&Parked>,
) -> Result<(), ErrorBody> {
    if host.historian_running(session) {
        return Err(busy_refusal(
            r,
            reason_codes::HISTORIAN_RUNNING,
            "A summarizer run or its second turn is in flight for this session.",
        ));
    }
    if parked.is_some_and(|parked| parked.view_unconfirmed) {
        return Err(busy_refusal(
            r,
            busy::VIEW_UNCONFIRMED,
            "A view was offered to the runner and is not confirmed yet.",
        ));
    }
    Ok(())
}

async fn check_facts(db: &Path, r: &Ref, session: &SessionRef) -> Result<(), ErrorBody> {
    match busy::facts_in_flight(Some(db.to_owned()), session).await {
        Ok(None) => Ok(()),
        Ok(Some(held)) => {
            busy::log_held_fact(session, &held);
            Err(held_refusal(r, &held))
        }
        Err(error) => Err(busy_refusal(
            r,
            busy::UNKNOWN,
            format!("The session's waiting facts could not be read ({error})."),
        )),
    }
}

fn held_refusal(r: &Ref, held: &HeldFact) -> ErrorBody {
    busy_refusal(
        r,
        busy::FACTS_IN_FLIGHT,
        format!(
            "A second turn holds one of this session's facts (stage {}).",
            held.stage.as_deref().unwrap_or("(no stage key)")
        ),
    )
}

/// What `op` answers for a failed door step, by [`door::answer`]'s table.
/// `step` is the cut's step when the op started, named in `invalid_state`
/// detail or in a permanent fault's diagnostic reason.
fn door_refusal(op: Op, r: &Ref, step: Step, error: door::DoorError) -> ErrorBody {
    let invalid_state = |message: String| {
        ErrorBody::with_typed_detail(Detail::InvalidState(InvalidStateDetail::new(step)), message)
    };
    let said = error.message.trim_end_matches('.');
    match door::answer(op, &error.code) {
        door::Answer::Unavailable => unavailable(error.message),
        door::Answer::UnknownRef => resolve::unknown_ref(
            r,
            &format!("{said}; this machine no longer writes the session's stream on Engram's door"),
        ),
        door::Answer::Handoff => invalid_state(format!(
            "{said}. Another cut of the session's stream waits for its handoff; finish or abort that move first."
        )),
        door::Answer::Fault(fix) => {
            let message = format!(
                "{said}. Fix this on this machine before the session can move: {fix}. The order of the cut's ops is not the cause."
            );
            // On activate the driver holds the cut as a fork for the operator
            // to resolve; on the earlier steps it aborts the move.
            ErrorBody::with_participant_failed_detail(
                ParticipantFailedDetail::new(format!(
                    "session_door:{} at {}",
                    error.code,
                    step.as_str()
                )),
                message,
            )
        }
    }
}

#[cfg(test)]
#[path = "door_tests.rs"]
mod door_tests;

/// The `reason_code` of the `busy` refusal an agent-data move gets for a
/// chat that a harness switch on this computer holds. The contract's set of
/// reason codes is open; `busy` tells the driver to retry later, which is
/// right for a hold that lasts as long as one check or move.
pub(crate) const CHAT_HELD: &str = "chat_held";

/// Refuse `busy` (reason code [`CHAT_HELD`]) when a local move holds
/// the session's chat. Call it under the journal lock.
pub(crate) fn switch_refusal(
    gate: &super::Gate,
    r: &Ref,
    session: &SessionRef,
) -> Result<(), ErrorBody> {
    if gate.switch_held(&session.harness, &session.session) {
        return Err(busy_refusal(
            r,
            CHAT_HELD,
            "a harness switch or legacy import on this computer holds the chat",
        ));
    }
    Ok(())
}

pub(crate) fn busy_refusal(r: &Ref, code: &str, reason: impl Into<String>) -> ErrorBody {
    let reason = reason.into();
    ErrorBody::with_typed_detail(
        Detail::Busy(BusyDetail::new(vec![BusyRef::new(
            &r.ref_kind,
            &r.r#ref,
            &reason,
        )
        .with_reason_code(code)])),
        format!("{}/{} cannot be cut now: {reason}", r.ref_kind, r.r#ref),
    )
}

/// A durable local move holds the chat even if the module that started it
/// stopped. Busy lets the driver try again once its fences are finished.
pub(super) fn mover_hold_refusal(r: &Ref, message: &str) -> ErrorBody {
    ErrorBody::with_typed_detail(
        Detail::Busy(BusyDetail::new(vec![BusyRef::new(
            &r.ref_kind,
            &r.r#ref,
            message,
        )
        .with_reason_code(CHAT_HELD)])),
        message,
    )
}

/// Freeze the session under `cut` in the journal, unless another move
/// holds it. Freezing a session this cut already froze, as a repeat after a
/// crash does, changes nothing.
fn freeze(journal: &Journal, cut: &str, r: &Ref, session: &SessionRef) -> Result<(), ErrorBody> {
    journal
        .change(|contents| {
            if let Some(refusal) = held_elsewhere(contents, cut, r, session) {
                return Err(refusal);
            }
            // Checked under the journal lock, the lock a harness switch takes
            // its hold under, so a switch and this freeze never both win.
            switch_refusal(journal.gate(), r, session)?;
            contents
                .session_mut(&session.runner, &session.harness, &session.session)
                .moving = Some(Moving {
                cut: cut.to_owned(),
                state: MovingState::Frozen,
            });
            Ok(())
        })
        .map_err(|error| {
            unavailable(format!(
                "the freeze of {} could not be recorded ({error})",
                label(session)
            ))
        })?
}

/// Why `cut` may not freeze the session: another move holds its rows (any
/// runner's, since they share them), or it was moved away from here.
fn held_elsewhere(
    contents: &Contents,
    cut: &str,
    r: &Ref,
    session: &SessionRef,
) -> Option<ErrorBody> {
    let step = contents
        .cuts
        .get(cut)
        .map_or(Step::None, |record| record.step);
    for entry in contents
        .sessions
        .iter()
        .filter(|entry| entry.harness == session.harness && entry.session == session.session)
    {
        match (&entry.moving, &entry.released) {
            (Some(moving), _) if moving.cut == cut && moving.state == MovingState::Frozen => {}
            (Some(moving), _) => {
                return Some(ErrorBody::with_typed_detail(
                    Detail::InvalidState(InvalidStateDetail::new(step)),
                    format!(
                        "{}/{} names session {}/{}, which agent-data cut {} holds {}; a session is in one move at a time.",
                        r.ref_kind,
                        r.r#ref,
                        session.harness,
                        session.session,
                        moving.cut,
                        moving.state.describe()
                    ),
                ))
            }
            (None, Some(released)) => {
                return Some(resolve::unknown_ref(
                    r,
                    &format!(
                        "session_moved: cut {} moved the session to {}",
                        released.cut,
                        released.destination()
                    ),
                ))
            }
            (None, None) => {}
        }
    }
    None
}

/// Lift this cut's freeze, keeping any release or real move baseline. A
/// backup's baseline stays in SQLite and does not keep a move entry alive.
fn lift(contents: &mut Contents, session: &SessionRef, cut: &str) {
    contents.sessions.retain_mut(|entry| {
        if entry.runner == session.runner
            && entry.harness == session.harness
            && entry.session == session.session
            && entry
                .moving
                .as_ref()
                .is_some_and(|moving| moving.cut == cut && moving.state == MovingState::Frozen)
        {
            entry.moving = None;
            return entry.released.is_some() || entry.baseline.is_some();
        }
        true
    });
}

/// In one write transaction: refuse when a second-turn send holds one of
/// the session's facts, or else reserve its `retryable` facts under `key`.
/// A saved reply or a payer rest that waits for its chat is given up first,
/// and the facts it held are among those reserved.
/// Facts the key already holds stay as they are, so a repeat after a crash
/// reserves only what the first pass did not.
pub(crate) fn reserve(
    conn: &mut Connection,
    session: &SessionRef,
    key: &str,
) -> Result<Result<usize, HeldFact>, String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    if let Some(held) = busy::held_fact_on(&tx, &session.harness, &session.session)? {
        return Ok(Err(held));
    }
    let given_up = busy::give_up_unclaimed(&tx, &session.harness, &session.session)
        .map_err(|error| error.to_string())?;
    let reserved = tx
        .execute(
            &format!(
                "UPDATE memory_pending_facts SET state = 'in_flight', reserved_stage_key = ?3
                 WHERE state = 'retryable' AND publication_id IN ({})",
                moved::publications()
            ),
            params![session.session, session.harness, key],
        )
        .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())?;
    given_up.log();
    Ok(Ok(reserved))
}

/// Make every fact reserved under `key` `retryable` again. One statement,
/// so it is one transaction, and repeating it changes nothing.
pub(super) fn release_reservation(conn: &Connection, key: &str) -> Result<usize, String> {
    conn.execute(
        "UPDATE memory_pending_facts SET state = 'retryable', reserved_stage_key = NULL
         WHERE state = 'in_flight' AND reserved_stage_key = ?1",
        params![key],
    )
    .map_err(|error| error.to_string())
}

/// Run `work` on a blocking thread over a `mc.db` connection of its
/// own.
pub(crate) async fn blocking<T: Send + 'static>(
    db: &Path,
    work: impl FnOnce(&mut Connection) -> Result<T, String> + Send + 'static,
) -> Result<T, ErrorBody> {
    blocking_store_task(db, move |db| {
        let mut conn = connect(&db)?;
        work(&mut conn)
    })
    .await?
    .map_err(|error| unavailable(format!("mc.db: {error}")))
}

/// Move store work off the executor, including work that needs its own
/// connection flags rather than the move writer's connection.
pub(crate) async fn blocking_store_task<T: Send + 'static>(
    db: &Path,
    work: impl FnOnce(PathBuf) -> T + Send + 'static,
) -> Result<T, ErrorBody> {
    // A test's plan for stopping the op follows its work onto the thread,
    // so the install's commits can be stopped at too.
    #[cfg(test)]
    let plan = crash::current();
    #[cfg(test)]
    let store_work = crash::track_store_work(db);
    let db = db.to_owned();
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        let _store_work = store_work;
        #[cfg(test)]
        let _plan = crash::enter(plan);
        work(db)
    })
    .await
    .map_err(|error| unavailable(format!("a mc.db task of the move stopped: {error}")))
}

/// A connection opened as `ContextDb::open` opens one, foreign keys left
/// off. It syncs every commit, even in WAL mode: a reservation, or its
/// release, must be on disk before the journal records what follows from
/// it, or a power loss could leave facts reserved under a cut the journal
/// says was aborted.
pub(crate) fn connect(db: &Path) -> Result<Connection, String> {
    let conn = crate::sqlite_checkpoint::open_context(
        db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("{}: {error}", db.display()))?;
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|error| error.to_string())?;
    conn.execute_batch("PRAGMA synchronous=FULL")
        .map_err(|error| error.to_string())?;
    #[cfg(test)]
    crate::retire::metadata::test_guard::install_after_lazy_open(&conn);
    Ok(conn)
}

/// The SHA-256 of a snapshot's body, after its header.
pub(crate) fn body_digest(bytes: &[u8]) -> Option<String> {
    let length = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
    let body = bytes.get(4usize.checked_add(length)?..)?;
    Some(snapshot::sha256_hex(body))
}

fn same_rows(a: &SessionRef, b: &SessionRef) -> bool {
    a.harness == b.harness && a.session == b.session
}

pub(crate) fn label(session: &SessionRef) -> String {
    format!("{}/{}/{}", session.runner, session.harness, session.session)
}

pub(crate) fn no_store() -> ErrorBody {
    unavailable("ck-mc has no mc.db here, so it holds no session rows to move.")
}

pub(crate) fn unavailable(message: impl Into<String>) -> ErrorBody {
    ErrorBody::new(RefusalCode::Unavailable, message)
}

#[cfg(test)]
#[path = "source_switch_hold_tests.rs"]
mod switch_hold_tests;
