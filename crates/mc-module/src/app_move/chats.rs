//! Move a chat in place, keeping its app identity separate from hosted imports.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cortexkit_role_compaction::{read::SessionRef, wire::Refusal};
use rusqlite::{params, Connection};

use crate::agent_data::gate::import_holds::{ImportClaim, ImportGuard};
use crate::import::wire::{Destination, Source};
use crate::import::{
    chat_copy, copies::PreparedCopy, list::ImportList, positions, run, tags, view,
};
use crate::session::{MoveFloor, PreparedView};
use crate::store::{Durable, Store};

use super::engine::{blocking, Backend};
use super::personal::{self, Answer};
use super::replacement::{self, Phase, Replacement};
use super::state;
use super::units::{self, ChatReceipt, Key, Unit};
use crate::import::session_note_origins::{self, Retire, Writer as NoteReceipts};

pub(super) fn key(target: &Destination) -> SessionRef {
    SessionRef::new(&target.runner, &target.harness, &target.session)
}

struct Plan {
    source: Source,
    listed: personal::Listed,
    list: ImportList,
    prefix: Option<(usize, u64)>,
    project: Option<String>,
    floor: u64,
}

enum InstallError {
    NeedParts,
    Refused(Refusal),
    Work(Refusal),
}

impl From<rusqlite::Error> for InstallError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Work(super::database(error))
    }
}

pub(super) async fn give_up(
    path: &Path,
    id: &str,
    store: Arc<Store>,
    backend: Arc<dyn Backend>,
) -> Result<u64, Refusal> {
    let service = backend.as_ref();
    let (lookup, move_id) = (path.to_owned(), id.to_owned());
    let units = blocking(move || units::chat_targets(&state::read(&lookup)?, &move_id)).await?;
    let mut pending = Vec::new();
    let mut opened_count = 0;
    for mut unit in units {
        if unit.info.replacement.is_some() {
            replacement::rollback_replacement(path, id, &store, &mut unit, backend.clone()).await?;
            continue;
        }
        if let Some(earlier) = unit.info.earlier_chat.clone() {
            if let Some(receipt) = &unit.receipt {
                let mark = receipt.old_rows_mark.as_ref().unwrap_or(&unit.mark).clone();
                let receipt = state::encode(receipt).map_err(super::database)?;
                let (path, id) = (path.to_owned(), id.to_owned());
                blocking(move || {
                    let mut conn = state::work_writer(&path)?;
                    session_note_origins::retire(
                        &mut conn,
                        unit.target
                            .as_deref()
                            .ok_or(rusqlite::Error::InvalidQuery)?,
                        Retire::Reassign {
                            owner: &id,
                            earlier: &earlier.move_id,
                        },
                    )?;
                    let tx =
                        conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                    // The newer copy is already installed. Leave it in place,
                    // with the same cleanup owner it had before this move.
                    tx.execute(
                        "UPDATE app_move_units SET target=?4,saved_result=?5,old_rows_mark=?6
                         WHERE move_id=?1 AND kind='chat' AND app=?2 AND source_key=?3",
                        params![
                            earlier.move_id,
                            unit.key.app,
                            unit.key.source,
                            unit.target,
                            receipt,
                            mark
                        ],
                    )?;
                    unit.target = None;
                    unit.receipt = None;
                    unit.info.earlier_chat = None;
                    units::put(&tx, &id, &unit)?;
                    tx.commit()
                })
                .await?;
                continue;
            }
            if unit.state != "copying" {
                // A kept chat never entered the copying path.
                continue;
            }
        }
        let Some(target) = recorded(&unit) else {
            continue;
        };
        if unit.reason.as_deref() == Some("opened") {
            forget_note_receipts(path, id, &target.session).await?;
            opened_count += 1;
            continue;
        }
        if unit.reason.as_deref() != Some("give_up_list") {
            let mut guard = match hold(service, id, &unit, &target) {
                Ok(guard) => guard,
                Err(error) if error.code == "already_open" => {
                    forget_note_receipts(path, id, &target.session).await?;
                    unit.reason = Some("opened".into());
                    save(path, id, unit).await?;
                    opened_count += 1;
                    continue;
                }
                Err(error) => return Err(error),
            };
            unit.state = "copying".into();
            save(path, id, unit.clone()).await?;
            guard.preserve = true;
            let (path_buf, store, copied) = (path.to_owned(), store.clone(), target.clone());
            let interrupted = unit
                .info
                .earlier_chat
                .clone()
                .map(|earlier| (earlier, unit.key.clone()));
            let cleared = tokio::task::spawn_blocking(move || {
                if opened(&store, &copied)? {
                    return Ok(false);
                }
                if let Some((earlier, key)) = interrupted {
                    // This copy has no finished receipt. Forget the earlier
                    // baseline before clearing it so a later move reads the
                    // chat from the start rather than keeping a partial copy.
                    state::work_writer(&path_buf).map_err(super::database)?.execute(
                        "UPDATE app_move_units SET state='left',reason='moved_before',target=NULL,saved_result=NULL
                         WHERE move_id=?1 AND kind='chat' AND app=?2 AND source_key=?3",
                        params![earlier.move_id, key.app, key.source],
                    ).map_err(super::database)?;
                }
                clear(&path_buf, &store, &copied)?;
                Ok::<_, Refusal>(true)
            })
            .await
            .map_err(super::internal)??;
            unit.info.earlier_chat = None;
            unit.reason = Some(if cleared { "give_up_list" } else { "opened" }.into());
            unit.state = "left".into();
            if !cleared {
                forget_note_receipts(path, id, &target.session).await?;
            }
            save(path, id, unit.clone()).await?;
            guard.preserve = false;
            if !cleared {
                opened_count += 1;
                continue;
            }
            service.removed(&key(&target));
        }
        pending.push(unit);
    }
    for batch in pending.chunks_mut(1_000) {
        let sessions: Vec<_> = batch
            .iter()
            .filter_map(|unit| unit.target.clone())
            .collect();
        let kept = match personal::drop_lists(service, &sessions).await {
            Ok(result) => result
                .kept
                .into_iter()
                .map(|kept| kept.session)
                .collect::<std::collections::BTreeSet<_>>(),
            Err(error) => {
                tracing::warn!(code=%error.code, chats=sessions.len(), "ck-mc: could not release offline move chat lists");
                Default::default()
            }
        };
        let (lookup, move_id) = (path.to_owned(), id.to_owned());
        let mut batch = batch.to_vec();
        for unit in &mut batch {
            if unit
                .target
                .as_ref()
                .is_some_and(|target| kept.contains(target))
            {
                unit.reason = Some("opened".into());
                opened_count += 1;
            } else {
                unit.target = None;
                unit.receipt = None;
                unit.reason = None;
            }
        }
        blocking(move || {
            let mut conn = state::work_writer(&lookup)?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            for unit in &batch {
                units::put(&tx, &move_id, unit)?;
            }
            tx.commit()
        })
        .await?;
    }
    Ok(opened_count)
}

#[allow(clippy::too_many_arguments)]
async fn install(
    path: &Path,
    id: &str,
    store: &Arc<Store>,
    unit: &mut Unit,
    snapshot: &Arc<PreparedCopy>,
    plan: Plan,
    mut guard: Held,
    service: Arc<dyn Backend>,
) -> Result<(), InstallError> {
    let (path, store, id, mut staged, snapshot) = (
        path.to_owned(),
        store.clone(),
        id.to_owned(),
        unit.clone(),
        snapshot.clone(),
    );
    let target = plan.listed.target();
    let chat = key(&target);
    let staged = tokio::task::spawn_blocking(move || {
        let old = snapshot
            .open()
            .map_err(run::wire_refusal)
            .map_err(InstallError::Work)?;
        let native = staged
            .info
            .location
            .as_deref()
            .map(Path::new)
            .filter(|path| path.is_absolute());
        let positions = positions::plan(Some(&old), &plan.source, &plan.list, native)
            .map_err(run::wire_refusal)
            .map_err(InstallError::Refused)?;
        let cut = positions.cut();
        let cut_entry = cut.map_or(0, |(entry, _)| entry);
        if let Some((prefix, _)) = plan.prefix {
            if positions.rows[..prefix]
                .iter()
                .any(|row| row.entry.is_some_and(|entry| entry > cut_entry))
            {
                return Err(InstallError::NeedParts);
            }
        }
        let mut tags = tags::build_with_prefix(
            Some(&old),
            &plan.source,
            &positions,
            plan.floor,
            plan.prefix,
        )
        .map_err(run::wire_refusal)
        .map_err(InstallError::Refused)?;
        if tags.tag_checkpoint != plan.listed.tag_highest {
            return Err(InstallError::Refused(Refusal::new(
                "numbers_mismatch",
                "The parts do not reach the runner's tag checkpoint.",
                None,
            )));
        }
        let queued = chat_copy::queued_drops(Some(&old), &plan.source, &tags)?;
        tags.leave_unaddressable_drops(&positions, &queued);
        let (ops, queued_drops_applied) = view::tail_edits(&positions, &tags, &queued, cut_entry)
            .map_err(|error| {
            InstallError::Refused(Refusal::new("list_mismatch", error.message, error.detail))
        })?;
        let mut prepared = Durable {
            marker_possible: true,
            chat_scope: Some(crate::route::ChatScope::personal_before_setup(
                plan.project.clone(),
            )),
            move_floor: cut.map(|(ordinal, mid)| MoveFloor {
                ordinal,
                mid: mid.to_owned(),
            }),
            ..Default::default()
        };
        PreparedView {
            ops,
            frozen: false,
            tries: 0,
        }
        .save_for(&mut prepared, cut.map(|(entry, _)| entry));

        let began = recorded(&staged).or_else(|| earlier(&staged));
        if opened(&store, &target).map_err(InstallError::Work)?
            || began
                .as_ref()
                .filter(|old| old.session != target.session)
                .map(|old| opened(&store, old))
                .transpose()
                .map_err(InstallError::Work)?
                .unwrap_or(false)
        {
            return Err(InstallError::Refused(Refusal::new(
                "already_open",
                "The chat has already had Setup.",
                None,
            )));
        }
        let mut writer = state::work_writer(&path)?;
        if began
            .as_ref()
            .is_none_or(|old| old.session != target.session)
        {
            run::require_vacant(&writer, &store, &target, None).map_err(InstallError::Refused)?;
        }
        // A replacement is copied under its own name. While that copy is
        // incomplete, Setup can still use the earlier chat.
        let exchange = earlier(&staged)
            .map(|old| Replacement::new(&writer, old.session, target.session.clone()))
            .transpose()?;
        if exchange.is_some() {
            std::mem::replace(&mut guard, Held { guard: None, preserve: false }).done();
        }
        let mut write_target = target.clone();
        if let Some(exchange) = &exchange {
            write_target.session.clone_from(&exchange.staging);
            staged.info.replacement = Some(exchange.clone());
        }
        let write_chat = key(&write_target);
        // Mark the target for recovery before any partial rows go in.
        // If copying stops here, the runner's source version could still
        // match the old receipt even though the destination is incomplete.
        staged.state = "copying".into();
        if staged.target.is_none() {
            staged.target = began.as_ref().map(|old| old.session.clone());
        }
        staged.receipt = None;
        units::put(&writer, &id, &staged)?;
        if exchange.is_none() {
            guard.preserve = true;
            if let Some(old) = &began {
                clear(&path, &store, old).map_err(InstallError::Work)?;
            }
        }
        staged.target = Some(target.session.clone());
        units::put(&writer, &id, &staged)?;
        if let Some(guard) = &guard.guard {
            guard.recorded();
        }
        #[cfg(test)]
        service
            .chat_checkpoint("target")
            .map_err(InstallError::Work)?;
        // The destination is personal even before Setup. Publish the mark
        // before any copied chat evidence can be seen by background readers.
        store
            .save_held(&write_chat, &Durable {
                chat_scope: prepared.chat_scope.clone(),
                ..Durable::default()
            })
            .map_err(|error| InstallError::Work(super::internal(error)))?;
        let mut receipt = ChatReceipt {
            source_version: plan.listed.source_version.clone(),
            list_id: plan.listed.list_id().to_owned(),
            session_ref: target.session_ref.clone(),
            summaries_left_out: positions.summaries_left_out,
            summaries: positions.summaries.len() as u64,
            messages: staged.info.messages,
            notes: 0,
            dismissed_notes: 0,
            tail_messages: positions
                .rows
                .iter()
                .filter(|row| row.entry.is_some_and(|entry| entry > cut_entry))
                .count() as u64,
            queued_drops_applied,
            tags_left_out: tags.tags_left_out,
            tags_unresolved: tags.tags_unresolved,
            tag_checkpoint: tags.tag_checkpoint,
            old_rows_mark: Some(staged.mark.clone()),
        };
        let private_project = exchange.as_ref().and(plan.project.as_deref()).map(replacement::private_project);
        chat_copy::copy_to(
            &mut writer,
            Some(&old),
            chat_copy::CopyChat {
                source: &plan.source,
                target: &write_target,
                project: private_project.as_deref().or(plan.project.as_deref()),
                note_receipts: Some(NoteReceipts::new(
                    &write_target.session, &id, &staged.key.source,
                )),
            },
            &positions,
            &tags,
            state::now(),
        )?;
        (receipt.notes, receipt.dismissed_notes) = writer.query_row(
            "SELECT count(*) FILTER (WHERE status<>'dismissed'),count(*) FILTER (WHERE status='dismissed')
             FROM notes WHERE session_id=?1 AND harness=?2 AND type='session'",
            params![write_target.session, write_target.harness],
            |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)),
        )?;
        #[cfg(test)]
        service.chat_checkpoint("context_copied").map_err(InstallError::Work)?;
        store
            .save_held(&write_chat, &prepared)
            .map_err(|error| InstallError::Work(super::internal(error)))?;
        #[cfg(test)]
        service
            .chat_checkpoint("state")
            .map_err(InstallError::Work)?;
        #[cfg(test)]
        service
            .chat_checkpoint("before_checkpoint")
            .map_err(InstallError::Work)?;
        staged.receipt = Some(receipt);
        staged.info.old_rows_changed = false;
        if let Some(exchange) = &exchange {
            let mut claim = staged.clone();
            claim.target = None;
            claim.state = "waiting".into();
            guard = match hold(service.as_ref(), &id, &claim, &target) {
                Ok(guard) => guard,
                Err(error) if error.code == "already_open" => {
                    clear(&path, &store, &write_target).map_err(InstallError::Work)?;
                    staged.info.replacement = None;
                    staged.target = None;
                    staged.receipt = None;
                    units::put(&writer, &id, &staged)?;
                    return Err(InstallError::Refused(error));
                }
                Err(error) => return Err(InstallError::Work(error)),
            };
            let before = earlier(&staged).expect("earlier chat");
            if opened(&store, &before).map_err(InstallError::Work)? || opened(&store, &target).map_err(InstallError::Work)? {
                clear(&path, &store, &write_target).map_err(InstallError::Work)?;
                staged.info.replacement = None;
                staged.target = None;
                staged.receipt = None;
                units::put(&writer, &id, &staged)?;
                return Err(InstallError::Refused(Refusal::new("already_open", "The chat has already had Setup.", None)));
            }
            if before.session != target.session {
                run::require_vacant(&writer, &store, &target, None).map_err(InstallError::Work)?;
            }
            exchange.forward(&mut writer, &id, &mut staged)?;
            guard.preserve = true;
            if let Some(guard) = &guard.guard { guard.recorded_replacement(); }
            #[cfg(test)]
            service.chat_checkpoint("context_swapped").map_err(InstallError::Work)?;
            replacement::finish_replacement(&mut writer, &store, &id, &mut staged, service.as_ref())
                .map_err(InstallError::Work)?;
            // Until the switch, abandoning the move can put the first copy back. Don't
            // admit Setup that would make the replacement in use just yet.
            return Ok(staged);
        }
        staged.state = "done".into();
        units::put(&writer, &id, &staged)?;
        if let Some(old) = &began {
            service.removed(&key(old));
        }
        service.installed(&chat);
        guard.done();
        Ok::<_, InstallError>(staged)
    })
    .await
    .map_err(|error| InstallError::Work(super::internal(error)))??;
    *unit = staged;
    Ok(())
}

pub(super) fn recorded(unit: &Unit) -> Option<Destination> {
    let session = unit
        .target
        .as_ref()
        .filter(|target| *target != &unit.key.source)?;
    Some(Destination {
        runner: personal::RUNNER.into(),
        harness: unit.key.app.clone(),
        session: session.clone(),
        session_ref: unit
            .receipt
            .as_ref()
            .map(|r| r.session_ref.clone())
            .unwrap_or_default(),
    })
}

fn earlier(unit: &Unit) -> Option<Destination> {
    Some(Destination {
        runner: personal::RUNNER.into(),
        harness: unit.key.app.clone(),
        session: unit.info.earlier_chat.as_ref()?.target.clone(),
        session_ref: String::new(),
    })
}

pub(super) fn hold_name(key: &Key) -> (String, String) {
    // A hosted import and an in-place copy may read the same old chat.
    (format!("app_move/{}", key.app), key.source.clone())
}

// Holding the old target keeps Setup from racing its replacement. Once a
// batch can have changed its rows, preserve the hold until recovery.
pub(super) struct Held {
    guard: Option<ImportGuard>,
    pub(super) preserve: bool,
}

impl Held {
    pub(super) fn done(mut self) {
        self.preserve = false;
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if !self.preserve {
            if let Some(guard) = self.guard.take() {
                guard.done();
            }
        }
    }
}

pub(super) fn hold(
    service: &dyn Backend,
    id: &str,
    unit: &Unit,
    target: &Destination,
) -> Result<Held, Refusal> {
    service
        .hold(
            hold_name(&unit.key),
            id,
            ImportClaim {
                durable: recorded(unit)
                    .or_else(|| earlier(unit))
                    .map(|target| target.session),
                requested: target.session.clone(),
            },
        )
        .map(|guard| Held {
            guard,
            preserve: unit.state == "copying",
        })
}

fn opened(store: &Store, target: &Destination) -> Result<bool, Refusal> {
    Ok(store
        .read_state(&key(target))
        .map_err(super::internal)?
        .is_some_and(|saved| saved.setup_scope.is_some()))
}

pub(super) fn clear(path: &Path, store: &Store, target: &Destination) -> Result<(), Refusal> {
    chat_copy::clear_partial_move(
        &mut state::work_writer(path).map_err(super::database)?,
        target,
    )
    .map_err(super::database)?;
    store.clear_session(&key(target)).map_err(super::internal)
}

async fn forget_note_receipts(path: &Path, id: &str, target: &str) -> Result<(), Refusal> {
    let (path, id, target) = (path.to_owned(), id.to_owned(), target.to_owned());
    blocking(move || {
        session_note_origins::retire(
            &mut state::work_writer(&path)?,
            &target,
            Retire::Forget { owner: &id },
        )
    })
    .await
}

async fn save(path: &Path, id: &str, unit: Unit) -> Result<(), Refusal> {
    let (path, id) = (path.to_owned(), id.to_owned());
    blocking(move || units::put(&state::work_writer(&path)?, &id, &unit)).await
}

async fn leave(
    path: &Path,
    store: Arc<Store>,
    id: &str,
    mut unit: Unit,
    service: &dyn Backend,
    error: Refusal,
) -> Result<(), Refusal> {
    let (mut reason, detail) = match error.code.as_str() {
        "internal" => return Err(error),
        // No chat stays behind for these. The next try goes on with this one.
        code if personal::passes(code) || personal::whole_app(code) => return Err(error),
        "already_open" => ("already_open", None),
        "not_in_app" => ("not_in_app", None),
        "other_app" => ("other_app", None),
        "subagent" => ("subagent", None),
        "cannot_read" => ("cannot_read", unit.info.unsupported.clone()),
        "unsupported" => (
            "cannot_read",
            Some(
                error
                    .detail
                    .as_ref()
                    .and_then(|d| d.get("code"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unsupported")
                    .to_owned(),
            ),
        ),
        _ => ("cannot_read", Some(error.code.clone())),
    };
    let mut held = None;
    if let Some(target) =
        recorded(&unit).filter(|_| reason != "already_open" || unit.state == "copying")
    {
        let guard = match hold(service, id, &unit, &target) {
            Ok(guard) => guard,
            Err(error) if error.code == "already_open" => {
                unit.reason = Some("already_open".into());
                unit.state = "left".into();
                return save(path, id, unit).await;
            }
            Err(error) => return Err(error),
        };
        held = Some(guard);
        if reason != "already_open" {
            unit.info.unsupported.clone_from(&detail);
            unit.reason = Some(reason.into());
            unit.state = "copying".into();
            save(path, id, unit.clone()).await?;
            if let Some(held) = &mut held {
                held.preserve = true;
            }
            let copied = target.clone();
            let path_buf = path.to_owned();
            let cleared = tokio::task::spawn_blocking(move || {
                if opened(&store, &copied)? {
                    return Ok(false);
                }
                clear(&path_buf, &store, &copied)?;
                Ok::<_, Refusal>(true)
            })
            .await
            .map_err(super::internal)??;
            if cleared {
                unit.receipt = None;
                service.removed(&key(&target));
            } else {
                reason = "already_open";
            }
        }
    }
    if reason == "cannot_read" {
        tracing::info!(app=%unit.key.app, session=%unit.key.source, code=%error.code,
            cause=?error.detail, error=%error.message, "ck-mc: app move could not place a chat");
    }
    unit.reason = Some(reason.into());
    unit.info.unsupported = detail;
    unit.state = "left".into();
    if unit.info.vanished && unit.target.is_none() {
        let (path, id, key) = (path.to_owned(), id.to_owned(), unit.key);
        return blocking(move || units::delete(&state::work_writer(&path)?, &id, &key)).await;
    }
    save(path, id, unit).await?;
    if let Some(held) = &mut held {
        held.preserve = false;
    }
    Ok(())
}

fn move_inputs(old: &Connection, source: &Source) -> rusqlite::Result<(u64, Vec<String>)> {
    let floor = tags::highest_tag(old, &source.session)?;
    let mut statement = old.prepare(
        "SELECT end_message_id FROM compartments WHERE session_id=?1
          AND (harness=?2 OR (?2='opencode2' AND harness='opencode'))
          AND end_message_id <> '' GROUP BY end_message_id
          ORDER BY max(created_at) DESC,max(id) DESC LIMIT 6",
    )?;
    let anchors = statement
        .query_map(params![source.session, source.harness], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok((floor, anchors))
}

pub(super) async fn copy(
    path: &Path,
    store: Arc<Store>,
    id: &str,
    mut unit: Unit,
    snapshot: Arc<PreparedCopy>,
    backend: Arc<dyn Backend>,
) -> Result<(), Refusal> {
    let service = backend.as_ref();
    let started = Instant::now();
    if let Some(exchange) = &unit.info.replacement {
        if exchange.phase == Phase::Forward {
            return replacement::recover_replacement(path, id, &store, unit, backend).await;
        }
        replacement::rollback_replacement(path, id, &store, &mut unit, backend.clone()).await?;
    }
    if let Some(target) = earlier(&unit) {
        let store = store.clone();
        let held_target = target.clone();
        let was_opened = tokio::task::spawn_blocking(move || opened(&store, &held_target))
            .await
            .map_err(super::internal)??;
        if was_opened
            || unit
                .info
                .earlier_chat
                .as_ref()
                .is_some_and(|earlier| earlier.old_rows_mark == unit.mark)
        {
            return keep_earlier(path, id, unit, snapshot, target).await;
        }
    }
    if let Some(reason) = unit.reason.clone() {
        return leave(
            path,
            store,
            id,
            unit,
            service,
            Refusal::new(&reason, "The chat was not listed for moving.", None),
        )
        .await;
    }
    let source = Source {
        harness: unit.key.app.clone(),
        session: unit.key.source.clone(),
    };
    let (floor, anchors) = {
        let (snapshot, source) = (snapshot.clone(), source.clone());
        tokio::task::spawn_blocking(move || {
            let old = snapshot.open().map_err(run::wire_refusal)?;
            move_inputs(&old, &source).map_err(super::database)
        })
        .await
        .map_err(super::internal)??
    };
    let mut known = unit
        .receipt
        .as_ref()
        .filter(|_| unit.state != "copying")
        .map(|receipt| receipt.source_version.clone());
    let mut boundaries = anchors
        .iter()
        .map(|mid| Some(mid.as_str()))
        .chain(std::iter::once(None));
    let mut boundary = boundaries.next().flatten();
    let mut changed_tries = 0;
    loop {
        let offered = personal::request(
            service,
            &personal::Source {
                harness: &source.harness,
                session: &source.session,
                location: unit.info.location.as_deref(),
            },
            floor,
            boundary,
            known.as_deref(),
        )
        .await;
        let listed = match offered {
            Ok(Answer::Unchanged) if unit.info.old_rows_changed => {
                known = None;
                continue;
            }
            Ok(Answer::Unchanged) => {
                unit.state = "done".into();
                return save(path, id, unit).await;
            }
            Ok(Answer::Listed(listed)) => listed,
            Err(error) if error.code == "not_on_path" && boundary.is_some() => {
                boundary = boundaries.next().flatten();
                continue;
            }
            Err(error) if error.code == "source_changed" && changed_tries < 2 => {
                changed_tries += 1;
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            Err(error) if error.code == "already_open" && earlier(&unit).is_some() => {
                let target = earlier(&unit).expect("earlier chat");
                return keep_earlier(path, id, unit, snapshot, target).await;
            }
            Err(error) => return leave(path, store, id, unit, service, error).await,
        };
        let (list, prefix) = match personal::read(service, &listed, boundary).await {
            Ok(list) => list,
            Err(error) if error.code == "source_changed" && changed_tries < 2 => {
                changed_tries += 1;
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            Err(error) if error.code == "already_open" && earlier(&unit).is_some() => {
                let target = earlier(&unit).expect("earlier chat");
                return keep_earlier(path, id, unit, snapshot, target).await;
            }
            Err(error) => return leave(path, store, id, unit, service, error).await,
        };
        if source.harness == "pi" && list.messages.iter().any(|row| row.pi.is_none()) {
            if boundary.is_some() {
                // Older lists omit the Pi journal entry types before the
                // first message with parts. Fetch them rather than guessing.
                boundary = None;
                known = None;
                continue;
            }
            return leave(
                path,
                store,
                id,
                unit,
                service,
                Refusal::new(
                    "list_mismatch",
                    "A Pi row is missing its journal entry type.",
                    None,
                ),
            )
            .await;
        }
        if unit.info.ensured_folder.as_deref() != Some(&listed.folder) {
            unit.info.ensured_folder = Some(listed.folder.clone());
            unit.info.project = None;
        }
        let project;
        (unit, project) = super::projects::for_chat(path, id, unit, service).await?;
        let target = listed.target();
        let guard = match hold(service, id, &unit, &target) {
            Ok(guard) => guard,
            Err(error) if error.code == "already_open" && earlier(&unit).is_some() => {
                let target = earlier(&unit).expect("earlier chat");
                return keep_earlier(path, id, unit, snapshot, target).await;
            }
            Err(error) => return leave(path, store, id, unit, service, error).await,
        };
        let plan = Plan {
            source: source.clone(),
            listed,
            list,
            prefix,
            project,
            floor,
        };
        let result = install(
            path,
            id,
            &store,
            &mut unit,
            &snapshot,
            plan,
            guard,
            backend.clone(),
        )
        .await;
        match result {
            Ok(()) => {
                tracing::info!(app=%unit.key.app, session=%unit.key.source, elapsed_ms=started.elapsed().as_millis(), "ck-mc: moved chat in place");
                return Ok(());
            }
            Err(InstallError::NeedParts) if boundary.is_some() => {
                boundary = None;
                known = None;
            }
            Err(InstallError::NeedParts) => {
                unreachable!("a list without a parts boundary omits no prefix")
            }
            Err(InstallError::Refused(error))
                if error.code == "already_open" && earlier(&unit).is_some() =>
            {
                let target = earlier(&unit).expect("earlier chat");
                return keep_earlier(path, id, unit, snapshot, target).await;
            }
            Err(InstallError::Refused(error)) => {
                return leave(path, store, id, unit, service, error).await
            }
            Err(InstallError::Work(error)) => return Err(error),
        }
    }
}

async fn keep_earlier(
    path: &Path,
    id: &str,
    mut unit: Unit,
    snapshot: Arc<PreparedCopy>,
    target: Destination,
) -> Result<(), Refusal> {
    let (path, id) = (path.to_owned(), id.to_owned());
    tokio::task::spawn_blocking(move || {
        let old = snapshot.open().map_err(run::wire_refusal)?;
        let mut dest = state::work_writer(&path).map_err(super::database)?;
        super::chat_notes::bring(&old, &mut dest, &id, &unit.key, &target.session)
            .map_err(super::database)?;
        unit.state = "done".into();
        unit.reason = Some("moved_before".into());
        unit.target = None;
        unit.receipt = None;
        unit.info.switched_target = Some(target.session);
        units::put(&dest, &id, &unit).map_err(super::database)
    })
    .await
    .map_err(super::internal)?
}
