use std::collections::BTreeMap;

use super::*;
use crate::{
    hub::{Message, PartName},
    store::{Credit, HeadSeen, Recovery, RememberedMessage, State},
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
        let mailbox = hub.mailbox(at, RETAIN).await?;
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
            let changed_ancestry = state
                .head_seen
                .as_ref()
                .zip(observed.as_ref())
                .zip(numbers.as_ref())
                .is_some_and(|((old, new), numbers)| {
                    old.line != new.line
                        || old.created != new.created
                        || (old.file != new.file && !numbers.chain.contains(&old.file))
                });
            let changed_mailbox = state
                .created
                .is_some_and(|created| created != mailbox.created);
            let rewind = changed_ancestry
                || changed_mailbox
                || state.merging.is_some()
                || !position_fits
                || (state.opaque_rewind.as_ref() != Some(&recovery) && !head_fits);
            if rewind {
                reconcile(store, "", 0, true)?;
                state.settled = store.state()?.settled;
                state.line = numbers.as_ref().map(|head| head.line.clone());
                state.merged = None;
                state.merging = None;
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
            store.apply(Update::State(state))?;
            retry_carried(store, seal).await?;
            return Ok(view);
        }

        let reset = ((!head_fits || view.gave_up) && !same_recovery) || !position_fits;
        let changed_line = view
            .current
            .as_ref()
            .is_some_and(|current| state.line.as_deref() != Some(&current.head.line));
        if let Some(current) = &view.current {
            let remerged = state.merged.as_ref() != Some(&current.file)
                || state.merging.is_some()
                || reset
                || changed_line;
            let remerged = remerged
                || (!state.damaged_file
                    && (verify_parts || !all_parts_present(hub, &current.file).await?));
            if remerged {
                state.merging = Some(current.file.clone());
                store.apply(Update::State(state.clone()))?;
                state.damaged_file =
                    merge_file(hub, store, seal, current, reset || changed_line).await?;
                // Batches also add settlement receipts; retain those when saving the cursor.
                state.settled = store.state()?.settled;
                state.merged = Some(current.file.clone());
                state.merging = None;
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
            }
            state.line = Some(current.head.line.clone());
            state.inaccessible = None;
        } else if reset {
            reconcile(store, "", 0, true)?;
            state.settled = store.state()?.settled;
            state.merged = None;
            state.merging = None;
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
        }
        state.created = Some(mailbox.created);
        state.head_seen = observed;
        state.opaque_rewind = None;
        store.apply(Update::State(state))?;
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
            let mailbox = hub.mailbox(0, 0).await?;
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

async fn all_parts_present(hub: &mut impl Session, file: &FileRef) -> Result<bool, Interrupted> {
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
    let remembered = store
        .carried()?
        .iter()
        .any(|entry| entry.message.digest() == digest)
        .then(|| Carried {
            number: message.number,
            id: message.id.clone(),
            since: now,
            bytes: message.bytes.clone(),
            extra: Default::default(),
        });
    let (versions, carried, broken) = match wire::open_message(seal, &message.bytes).await {
        Ok(versions) => (
            versions,
            remembered.map(|message| RememberedMessage {
                message,
                source: Some(Credit::Message(position.number)),
                opened: true,
            }),
            false,
        ),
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
        digest,
        versions,
        carried,
        broken,
    })?;
    Ok(())
}

async fn load_file(
    hub: &mut impl Session,
    seal: &impl Seal,
    file: &FileRef,
) -> Result<(Vec<Version>, Vec<Carried>, bool), Interrupted> {
    let mut result = (Vec::new(), Vec::new(), false);
    for index in 0..file.parts {
        let Some(bytes) = hub
            .part(&PartName {
                file: file.file.clone(),
                index,
            })
            .await?
        else {
            result.2 = true;
            continue;
        };
        match wire::open_part(seal, file, index, &bytes).await {
            Ok(part) => {
                result.0.extend(part.versions);
                result.1.extend(part.carried);
            }
            Err(wire::Error::Unavailable | wire::Error::MissingKey | wire::Error::Unsupported) => {
                return Err(Interrupted::Retry)
            }
            Err(_) => result.2 = true,
        }
    }
    Ok(result)
}

async fn merge_file(
    hub: &mut impl Session,
    store: &mut impl Store,
    seal: &impl Seal,
    current: &Current,
    reset: bool,
) -> Result<bool, Interrupted> {
    let (mut versions, mut carried, damaged) = load_file(hub, seal, &current.file).await?;
    if damaged {
        if hub.head().await?.as_ref() != Some(&current.stored) {
            return Err(Interrupted::Retry);
        }
        if let Some(previous) = &current.head.previous {
            if let Ok((old_versions, old_carried, _)) = load_file(hub, seal, previous).await {
                versions.extend(old_versions);
                carried.extend(old_carried);
            }
        }
    }
    let source = Credit::File(current.file.file.clone());
    for batch in versions.chunks(BATCH) {
        store.apply(Update::Merge {
            source: Some(source.clone()),
            versions: batch.to_vec(),
            carried: Vec::new(),
        })?;
    }
    if !damaged {
        // Inherited receipts precede any newly opened carried messages, so
        // filling the bounded list cannot evict the receipt we just learned.
        store.apply(Update::ConfirmSettled(current.head.settled.clone()))?;
    }
    for message in carried {
        merge_carried(
            store,
            seal,
            RememberedMessage {
                message,
                source: Some(source.clone()),
                opened: false,
            },
            Some(source.clone()),
        )
        .await?;
    }
    reconcile(store, &current.file.file, current.head.at, reset)?;
    Ok(damaged)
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
    let digests: Vec<_> = store
        .carried()?
        .iter()
        .map(|message| message.message.digest())
        .collect();
    for batch in digests.chunks(BATCH) {
        store.apply(Update::Reconcile {
            ids: Vec::new(),
            carried: batch.to_vec(),
            file: file.into(),
            at,
            new_line,
        })?;
    }
    Ok(())
}

async fn retry_carried(store: &mut impl Store, seal: &impl Seal) -> Result<(), Interrupted> {
    let remembered = store.carried()?;
    for message in remembered.into_iter().filter(|message| !message.opened) {
        // Check already revoked unsupported credits before attempting keys.
        // Opening a local envelope does not itself create hub evidence.
        let credit = message.source.clone();
        merge_carried(store, seal, message, credit).await?;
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
        Err(wire::Error::MissingKey | wire::Error::Unsupported) => Vec::new(),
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
