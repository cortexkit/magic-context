use std::collections::BTreeMap;

use super::*;
use crate::{
    hub::{Message, PartName},
    store::{Credit, FileMergeProgress, HeadSeen, Recovery, RememberedMessage, State},
    wire::{Carried, Position},
};

impl Engine {
    pub(super) async fn check(
        &mut self,
        hub: &mut impl Session,
        store: &mut impl Store,
        seal: &impl Seal,
        now: i64,
        verify_parts: bool,
    ) -> Result<View, Interrupted> {
        let token = hub.head().await?;
        let public = token
            .as_ref()
            .and_then(|stored| wire::header(&stored.bytes).ok());
        let numbers = public.as_ref().and_then(wire::Header::head_numbers);
        let file = public.as_ref().and_then(|header| header.file.clone());
        let mut state = store.state()?;
        let mut gave_up = false;
        let current = if let Some(stored) = &token {
            match wire::open_head(seal, &stored.bytes).await {
                Ok((file, head)) => Some(Current {
                    file: FileRef {
                        file,
                        parts: head.parts,
                    },
                    head,
                    epoch: wire::header(&stored.bytes)
                        .map_err(|_| Interrupted::Retry)?
                        .key_epoch,
                    stored: stored.clone(),
                }),
                Err(wire::Error::Unavailable) => return Err(Interrupted::Retry),
                Err(error) => {
                    let file = file.clone().unwrap_or_else(|| stored.number.to_string());
                    if let Some((_, since)) =
                        state.inaccessible.as_ref().filter(|(old, _)| *old == file)
                    {
                        gave_up = error == wire::Error::MissingKey
                            && now.saturating_sub(*since) >= 30 * DAY;
                    } else {
                        state.inaccessible = Some((file, now));
                    }
                    None
                }
            }
        } else {
            None
        };
        let at = numbers.as_ref().map_or(0, |numbers| numbers.at);
        let mailbox = hub.mailbox().await?;
        let view = View {
            current,
            token,
            mailbox,
            gave_up,
        };
        let recovery = Recovery {
            head: file.clone(),
            created: mailbox.created,
        };
        let same_recovery = state.recovery.as_ref() == Some(&recovery);
        let observed = file.zip(numbers.as_ref()).map(|(file, numbers)| HeadSeen {
            created: mailbox.created,
            line: numbers.line.clone(),
            file,
        });
        let changed_ancestry = observed
            .as_ref()
            .zip(numbers.as_ref())
            // Without public coordinates, an unfinished merge cannot
            // prove that any of its file credits apply to this head.
            .map_or(state.merging.is_some(), |(new, numbers)| {
                let contains =
                    |file: &str| new.file == file || numbers.chain.iter().any(|id| id == file);
                state.head_seen.as_ref().is_some_and(|old| {
                    old.line != new.line || old.created != new.created || !contains(&old.file)
                }) || state
                    .merging
                    .as_ref()
                    .is_some_and(|old| !contains(&old.file))
            });
        let (head_fits, position_fits) = if let Some(head) = &numbers {
            let head_fits =
                head.created == mailbox.created && fits(hub, &mailbox, &head.position()).await?;
            let position_fits = (state.line.as_ref().is_some_and(|line| line != &head.line)
                && !same_recovery)
                || (state.position.number <= head.at && state.position.number < mailbox.first)
                || fits(hub, &mailbox, &state.position).await?;
            (head_fits, position_fits)
        } else {
            (
                false,
                !same_recovery || fits(hub, &mailbox, &state.position).await?,
            )
        };
        if view.blocked() {
            // An opaque file is not merged. Its clear coordinates and ancestry
            // are enough to avoid trusting credits from a different branch.
            let changed_mailbox = state
                .created
                .is_some_and(|created| created != mailbox.created);
            let rewind = changed_ancestry
                || changed_mailbox
                || !position_fits
                || (state.opaque_rewind.as_ref() != Some(&recovery) && !head_fits);
            if rewind {
                reconcile(store, "", 0, true)?;
                state.line = numbers.as_ref().map(|head| head.line.clone());
                state.merged = None;
                state.merging = None;
                state.merge_progress = None;
                state.recovery = None;
                state.opaque_rewind = Some(recovery);
                self.flight = None;
            }
            if rewind || state.position.number < mailbox.first.saturating_sub(1) {
                state.position = Position {
                    number: mailbox.first.saturating_sub(1),
                    id: None,
                };
                self.restart_reader = true;
            }
            state.created = Some(mailbox.created);
            state.head_seen = observed;
            save_cursor(store, state, rewind, mailbox.first)?;
            retry_carried(store, seal).await?;
            return Ok(view);
        }

        let reset = ((!head_fits || view.gave_up) && !same_recovery) || !position_fits;
        let changed_line = view
            .current
            .as_ref()
            .is_some_and(|current| state.line.as_deref() != Some(&current.head.line));
        let mut reread_suffix = false;
        if let Some(current) = &view.current {
            let remerged = state.merged.as_ref() != Some(&current.file)
                || state.merging.is_some()
                || reset
                || changed_line
                // A restored hub can have the same head and a repaired part.
                || (state.damaged_file && self.view.is_none());
            let remerged = remerged
                || (!state.damaged_file
                    && (verify_parts || !all_parts_present(hub, &current.file).await?));
            if remerged {
                state.damaged_file = self
                    .merge_file(hub, store, seal, &view, &mut state, reset || changed_line)
                    .await?;
                state.merged = Some(current.file.clone());
                state.merging = None;
                state.merge_progress = None;
            }
            if state.damaged_file && remerged && state.position.number >= mailbox.first {
                // A damaged checkpoint is no longer a substitute for its
                // covered prefix; recover any surviving mailbox copies too.
                state.position = Position {
                    number: mailbox.first.saturating_sub(1),
                    id: None,
                };
                self.restart_reader = true;
            } else if !same_recovery
                && !state.damaged_file
                && (changed_line || state.position.number < at)
            {
                state.position = current.head.position();
                self.restart_reader = true;
            } else if !reset
                && !state.damaged_file
                && state.position.number > at
                && changed_ancestry
            {
                // Reread this branch's suffix: even a complete byte log
                // cannot restore receipts learned from a file on another branch.
                state.position = current.head.position();
                self.restart_reader = true;
                reread_suffix = true;
                // The position was the only witness for the messages after the
                // file. If the mailbox is put back again before they are all
                // reread, nothing else would show that their credit is gone.
                reconcile(store, &current.file.file, at, true)?;
            }
            state.line = Some(current.head.line.clone());
            state.inaccessible = None;
        } else if reset {
            reconcile(store, "", 0, true)?;
            state.merged = None;
            state.merging = None;
            state.merge_progress = None;
            state.line = None;
            state.damaged_file = false;
        }

        if reset {
            state.recovery = Some(recovery);
            state.position = Position {
                number: mailbox.first.saturating_sub(1),
                id: None,
            };
            self.restart_reader = true;
            self.flight = None;
        } else if changed_line {
            state.recovery = None;
            self.flight = None;
        } else if same_recovery && state.position.number < mailbox.first.saturating_sub(1) {
            // Another computer can trim earlier messages while this one is
            // still replaying recovery. Resume at the first surviving message.
            state.position = Position {
                number: mailbox.first.saturating_sub(1),
                id: None,
            };
            self.restart_reader = true;
        }
        state.created = Some(mailbox.created);
        state.head_seen = observed;
        state.opaque_rewind = None;
        let forget = reset
            || reread_suffix
            || changed_line
            || (state.damaged_file && state.position.number < mailbox.first);
        save_cursor(store, state, forget, mailbox.first)?;
        retry_carried(store, seal).await?;
        Ok(view)
    }

    pub(super) async fn read_once(
        &mut self,
        hub: &mut impl Session,
        store: &mut impl Store,
        seal: &impl Seal,
        now: i64,
    ) -> Result<bool, Interrupted> {
        let expected = store.state()?.position.number.saturating_add(1);
        let restart = std::mem::take(&mut self.restart_reader);
        let received = hub.next(&self.box_id, expected, restart).await?;
        let message = if let Some(message) = received.filter(|message| message.number == expected) {
            message
        } else if let Some(message) = hub.message(expected).await? {
            self.restart_reader = true;
            message
        } else {
            let mailbox = hub.mailbox().await?;
            if mailbox.last >= expected || mailbox.last.saturating_add(1) < expected {
                self.check_now();
                return Ok(true);
            }
            return Ok(false);
        };
        apply_message(store, seal, message, now).await?;
        Ok(true)
    }
}

fn save_cursor(
    store: &mut impl Store,
    state: State,
    forget: bool,
    first: u64,
) -> Result<(), Interrupted> {
    store.apply(if forget {
        Update::Rewind(state)
    } else {
        Update::State(state)
    })?;
    store.apply(Update::PruneLog(first))?;
    Ok(())
}

pub(super) async fn all_parts_present(
    hub: &mut impl Session,
    file: &FileRef,
) -> Result<bool, Interrupted> {
    if file.parts == 0 {
        return Ok(true);
    }
    let listed = hub.list_parts().await?;
    Ok(listed
        .iter()
        .filter(|name| name.file == file.file && name.index < file.parts)
        .count()
        == file.parts as usize)
}

pub(super) async fn fits(
    hub: &mut impl Session,
    mailbox: &Mailbox,
    position: &Position,
) -> Result<bool, Interrupted> {
    if position.number > mailbox.last {
        return Ok(false);
    }
    if position.number < mailbox.first {
        return Ok(position.number == mailbox.first.saturating_sub(1));
    }
    let message = hub.message(position.number).await?;
    Ok(message.is_some_and(|message| position.id.as_ref() == Some(&message.id)))
}

async fn apply_message(
    store: &mut impl Store,
    seal: &impl Seal,
    message: Message,
    now: i64,
) -> Result<(), Interrupted> {
    let position = Position {
        number: message.number,
        id: Some(message.id.clone()),
    };
    let digest = wire::digest(&message.bytes);
    let entry = crate::store::ReadEntry {
        bytes: message.bytes.len(),
        key_epoch: wire::header(&message.bytes)
            .ok()
            .map(|header| header.key_epoch),
    };
    let (versions, carried, broken) = match wire::open_message(seal, &message.bytes).await {
        Ok(versions) => (versions, None, false),
        Err(wire::Error::MissingKey | wire::Error::Unsupported) => (
            Vec::new(),
            Some(RememberedMessage {
                source: Some(Credit::Message(message.number)),
                message: Carried {
                    number: message.number,
                    id: message.id,
                    since: now,
                    bytes: message.bytes,
                    extra: Default::default(),
                },
                opened: false,
            }),
            false,
        ),
        Err(wire::Error::Unavailable) => return Err(Interrupted::Retry),
        Err(_) => (Vec::new(), None, true),
    };
    store.apply(Update::Read {
        position,
        entry,
        digest,
        versions,
        carried,
        broken,
    })?;
    Ok(())
}

async fn load_part(
    hub: &mut impl Session,
    store: &mut impl Store,
    seal: &impl Seal,
    file: &FileRef,
    index: u32,
    source: Option<Credit>,
) -> Result<bool, Interrupted> {
    let Some(bytes) = hub
        .part(&PartName {
            file: file.file.clone(),
            index,
        })
        .await
        .map_err(|error| match error {
            crate::hub::Unavailable::NoAnswer => {
                Interrupted::Reason("the hub did not return a part of the full set")
            }
            crate::hub::Unavailable::SessionOver => Interrupted::SessionOver,
        })?
    else {
        return Ok(true);
    };
    match wire::open_part(seal, file, index, &bytes).await {
        Ok(part) => {
            // Validate the part before projecting its first chunk, even
            // when it needs more than one write transaction.
            if !part.versions.is_empty() {
                store
                    .apply(Update::Merge {
                        source: source.clone(),
                        versions: part.versions,
                        carried: Vec::new(),
                    })
                    .map_err(|_| {
                        Interrupted::Reason(
                            "the local store did not finish merging a part of the full set",
                        )
                    })?;
            }
            for message in part.carried {
                merge_carried(
                    store,
                    seal,
                    RememberedMessage {
                        message,
                        source: source.clone(),
                        opened: false,
                    },
                    source.clone(),
                )
                .await?;
            }
            Ok(false)
        }
        Err(wire::Error::MissingKey | wire::Error::Unsupported) if source.is_none() => Ok(true),
        Err(wire::Error::Unavailable | wire::Error::MissingKey | wire::Error::Unsupported) => Err(
            Interrupted::Reason("a part of the full set could not be opened yet"),
        ),
        Err(_) => Ok(true),
    }
}

impl Engine {
    async fn merge_file(
        &mut self,
        hub: &mut impl Session,
        store: &mut impl Store,
        seal: &impl Seal,
        view: &View,
        state: &mut State,
        reset: bool,
    ) -> Result<bool, Interrupted> {
        let current = view
            .current
            .as_ref()
            .expect("only a readable head is merged");
        let mut progress = FileMergeProgress {
            mailbox_created: view.mailbox.created,
            head_number: current.stored.number,
            head_digest: wire::digest(&current.stored.bytes),
            next_part: 0,
            damaged: false,
        };
        if let Some(old) = state.merge_progress.as_ref().filter(|old| {
            state.merging.as_ref() == Some(&current.file)
                && old.mailbox_created == progress.mailbox_created
                && old.head_number == progress.head_number
                && old.head_digest == progress.head_digest
                && old.next_part <= current.file.parts
        }) {
            progress = old.clone();
        } else {
            state.merging = Some(current.file.clone());
            state.merge_progress = Some(progress.clone());
            store.apply(Update::State(state.clone()))?;
        }

        let source = Some(Credit::File(current.file.file.clone()));
        for index in progress.next_part..current.file.parts {
            progress.damaged |=
                load_part(hub, store, seal, &current.file, index, source.clone()).await?;
            // A restart may repeat at most the interrupted part. Persist its
            // result only after all its versions and carried copies commit.
            progress.next_part = index + 1;
            state.merge_progress = Some(progress.clone());
            let saved = store.apply(Update::State(state.clone()));
            // A post-commit pause can be interrupted even though the cursor
            // is durable. A failed BEGIN, on the other hand, made no progress.
            self.merge_advanced |= saved.is_ok()
                || store
                    .state()
                    .ok()
                    .and_then(|state| state.merge_progress)
                    .as_ref()
                    == Some(&progress);
            saved?;
        }
        if progress.damaged {
            if hub.head().await?.as_ref() != Some(&current.stored) {
                return Err(Interrupted::Retry);
            }
            if let Some(previous) = &current.head.previous {
                for index in 0..previous.parts {
                    load_part(hub, store, seal, previous, index, None).await?;
                }
            }
        } else {
            store.apply(Update::ConfirmSettled(current.head.settled.clone()))?;
        }
        reconcile(store, &current.file.file, current.head.at, reset)?;
        Ok(progress.damaged)
    }
}

pub(super) fn reconcile(
    store: &mut impl Store,
    file: &str,
    at: u64,
    new_line: bool,
) -> Result<(), Interrupted> {
    let mut last = None::<String>;
    loop {
        let ids = store.row_ids(last.as_deref(), BATCH)?;
        let Some(end) = ids.last() else { break };
        last = Some(end.clone());
        store.apply(Update::Reconcile {
            ids,
            carried: Vec::new(),
            file: file.to_owned(),
            at,
            new_line,
        })?;
    }
    last = None;
    loop {
        let digests = store.carried_ids(last.as_deref(), BATCH)?;
        let Some(end) = digests.last() else { break };
        last = Some(end.clone());
        store.apply(Update::Reconcile {
            ids: Vec::new(),
            carried: digests,
            file: file.into(),
            at,
            new_line,
        })?;
    }
    Ok(())
}

async fn retry_carried(store: &mut impl Store, seal: &impl Seal) -> Result<(), Interrupted> {
    let mut after = None;
    loop {
        let batch = store.unopened(after.as_deref(), 8)?;
        let Some((end, _)) = batch.last() else { break };
        after = Some(end.clone());
        for (_, message) in batch {
            // Opening a local envelope does not itself record a hub observation.
            let credit = message.source.clone();
            merge_carried(store, seal, message, credit).await?;
        }
    }
    Ok(())
}

async fn merge_carried(
    store: &mut impl Store,
    seal: &impl Seal,
    mut entry: RememberedMessage,
    credit: Option<Credit>,
) -> Result<(), Interrupted> {
    let versions = match wire::open_message(seal, &entry.message.bytes).await {
        Ok(versions) => {
            entry.opened = true;
            versions
        }
        Err(wire::Error::Unavailable) => return Err(Interrupted::Retry),
        Err(wire::Error::MissingKey | wire::Error::Unsupported) => {
            entry.opened |= store.opened(&entry.message.digest())?;
            Vec::new()
        }
        Err(_) => {
            let mut state: State = store.state()?;
            state.broken_message = true;
            store.apply(Update::State(state))?;
            entry.opened = true;
            Vec::new()
        }
    };
    store.apply(Update::Merge {
        source: credit,
        versions,
        carried: vec![entry],
    })?;
    Ok(())
}

pub(super) fn newest_receipts(old: &[String], new: &[String]) -> Vec<String> {
    let mut sequence = BTreeMap::new();
    for (index, id) in old.iter().chain(new).enumerate() {
        sequence.insert(id, index);
    }
    let mut entries: Vec<_> = sequence.into_iter().collect();
    entries.sort_unstable_by_key(|(_, index)| *index);
    let skip = entries.len().saturating_sub(1_000);
    entries
        .into_iter()
        .skip(skip)
        .map(|(id, _)| id.clone())
        .collect()
}
