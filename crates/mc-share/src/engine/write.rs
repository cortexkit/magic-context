use super::read::{fits, newest_receipts};
use super::*;
use crate::{
    hub::PartName,
    store::{Credit, Snapshot},
    wire::Part,
};

impl Engine {
    pub(super) async fn write(
        &mut self,
        hub: &mut impl Session,
        store: &mut impl Store,
        seal: &impl Seal,
        rt: &mut impl Runtime,
        mut view: View,
    ) -> Result<Activity, Interrupted> {
        if view.blocked() {
            return Ok(Activity::Blocked);
        }
        let snapshot = store.snapshot()?;
        let state = &snapshot.state;
        if view.current.as_ref().map(|current| &current.file) != state.merged.as_ref()
            || state.position.number != view.mailbox.last
        {
            return Ok(Activity::Progress);
        }
        if snapshot
            .carried
            .iter()
            .map(|message| message.bytes.len())
            .sum::<usize>()
            > CARRIED_LIMIT
        {
            return Ok(Activity::Blocked);
        }
        let Some(epoch) = seal.newest_key() else {
            return Ok(Activity::Blocked);
        };
        let line = if state.recovery.is_some() || state.damaged_file || view.current.is_none() {
            id(rt)
        } else {
            state.line.clone().ok_or(Interrupted::Retry)?
        };
        let parts = split_parts(&snapshot)?;
        for attempt in 0..3 {
            let file = FileRef {
                file: id(rt),
                parts: parts.len().try_into().map_err(|_| Interrupted::Retry)?,
            };
            let previous = view.current.as_ref().map(|current| current.file.clone());
            let head = Head {
                line: line.clone(),
                created: view.mailbox.created,
                at: state.position.number,
                at_id: state.position.id.clone(),
                chain: view
                    .current
                    .as_ref()
                    .filter(|current| current.head.line == line)
                    .map_or_else(Vec::new, |current| {
                        std::iter::once(current.file.file.clone())
                            .chain(current.head.chain.iter().take(63).cloned())
                            .collect()
                    }),
                parts: file.parts,
                rows: snapshot.versions.len() as u64,
                previous,
                settled: newest_receipts(
                    view.current
                        .as_ref()
                        .filter(|_| !state.damaged_file)
                        .map_or(&[], |current| current.head.settled.as_slice()),
                    &state.settled,
                ),
                written_at: rt.now_ms(),
                old_stream: view
                    .current
                    .as_ref()
                    .and_then(|current| current.head.old_stream.clone()),
                extra: view
                    .current
                    .as_ref()
                    .map_or_else(Default::default, |current| current.head.extra.clone()),
            };
            let bytes = wire::encode_head(seal, epoch, &file.file, &head)
                .await
                .map_err(|_| Interrupted::Retry)?;
            let result = upload(hub, seal, epoch, &file, &parts).await?;
            if result != Published::Full {
                let purge = collect(hub, |name| {
                    name.file != file.file
                        && head
                            .previous
                            .as_ref()
                            .is_none_or(|previous| name.file != previous.file)
                })
                .await?;
                match cas(hub, &view.token, &bytes).await? {
                    Published::Accepted(number) => {
                        let mut local = store.state()?;
                        local.merging = Some(file.clone());
                        store.apply(Update::State(local))?;
                        for versions in snapshot.versions.chunks(BATCH) {
                            store.apply(Update::Merge {
                                source: Some(Credit::File(file.file.clone())),
                                versions: versions.to_vec(),
                                carried: Vec::new(),
                            })?;
                        }
                        // The file became durable before any local credit or purge.
                        store.apply(Update::ConfirmSettled(head.settled.clone()))?;
                        for batch in snapshot.carried.chunks(BATCH) {
                            store.apply(Update::Merge {
                                source: Some(Credit::File(file.file.clone())),
                                versions: Vec::new(),
                                carried: batch
                                    .iter()
                                    .cloned()
                                    .map(|message| crate::store::RememberedMessage {
                                        message,
                                        source: Some(Credit::File(file.file.clone())),
                                        opened: false,
                                    })
                                    .collect(),
                            })?;
                        }
                        let mut local = store.state()?;
                        local.line = Some(line);
                        local.created = Some(head.created);
                        local.head_seen = Some(crate::store::HeadSeen {
                            created: head.created,
                            line: head.line.clone(),
                            file: file.file.clone(),
                        });
                        local.position = head.position();
                        local.merged = Some(file);
                        local.merging = None;
                        local.recovery = None;
                        local.opaque_rewind = None;
                        local.inaccessible = None;
                        local.damaged_file = false;
                        local.file_full = false;
                        store.apply(Update::State(local))?;
                        purge_parts(hub, purge).await?;
                        let mailbox = hub.mailbox(head.at, RETAIN).await?;
                        if mailbox.created == head.created
                            && mailbox.trim_through > 0
                            && hub
                                .head()
                                .await?
                                .as_ref()
                                .is_some_and(|head| head.number == number && head.bytes == bytes)
                            && fits(hub, &mailbox, &head.position()).await?
                        {
                            hub.purge_mailbox(mailbox.trim_through).await?;
                        }
                        return Ok(Activity::Progress);
                    }
                    Published::Conflict => return Err(Interrupted::Retry),
                    Published::Full => {}
                }
            }

            // The head was definitely not installed. These subjects have never
            // been referenced and belong only to this attempt.
            purge_parts(
                hub,
                (0..file.parts).map(|index| PartName {
                    file: file.file.clone(),
                    index,
                }),
            )
            .await?;
            let cleaned = if attempt == 2 {
                false
            } else if view.token.is_none() {
                bootstrap_cleanup(hub, seal, rt, &mut view, epoch, &line).await?
            } else {
                fence_cleanup(hub, seal, &mut view, attempt != 0).await?
            };
            if !cleaned {
                let mut local = store.state()?;
                local.file_full = true;
                store.apply(Update::State(local))?;
                return Ok(Activity::Blocked);
            }
        }
        Ok(Activity::Blocked)
    }
}

async fn bootstrap_cleanup(
    hub: &mut impl Session,
    seal: &impl Seal,
    rt: &mut impl Runtime,
    view: &mut View,
    epoch: u64,
    line: &str,
) -> Result<bool, Interrupted> {
    let file = FileRef {
        file: id(rt),
        parts: 0,
    };
    let head = Head {
        line: line.to_owned(),
        created: view.mailbox.created,
        at: view.mailbox.first.saturating_sub(1),
        at_id: None,
        chain: Vec::new(),
        parts: 0,
        rows: 0,
        previous: None,
        settled: Vec::new(),
        written_at: rt.now_ms(),
        old_stream: None,
        extra: Default::default(),
    };
    let bytes = wire::encode_head(seal, epoch, &file.file, &head)
        .await
        .map_err(|_| Interrupted::Retry)?;
    // The empty head covers no surviving mailbox messages. It only fences
    // uploads that expected there to be no head when they would commit.
    let list = hub.list_parts().await?;
    match cas(hub, &None, &bytes).await? {
        Published::Accepted(number) => {
            let stored = StoredHead { number, bytes };
            view.token = Some(stored.clone());
            view.current = Some(Current {
                stored,
                file,
                head,
                epoch,
            });
            purge_parts(hub, list).await?;
            Ok(true)
        }
        Published::Full => Ok(false),
        Published::Conflict => Err(Interrupted::Retry),
    }
}

fn split_parts(snapshot: &Snapshot) -> Result<Vec<Part>, Interrupted> {
    let mut parts = Vec::new();
    let mut batch = Part::default();
    let mut len = 0;
    for version in &snapshot.versions {
        let size = serde_json::to_vec(version)
            .map_err(|_| Interrupted::Retry)?
            .len();
        if !batch.versions.is_empty() && len + size > wire::TARGET_PART {
            parts.push(std::mem::take(&mut batch));
            len = 0;
        }
        len += size;
        batch.versions.push(version.clone());
    }
    if !batch.versions.is_empty() {
        parts.push(batch);
    }
    for message in &snapshot.carried {
        parts.push(Part {
            versions: Vec::new(),
            carried: vec![message.clone()],
        });
    }
    Ok(parts)
}

async fn upload(
    hub: &mut impl Session,
    seal: &impl Seal,
    epoch: u64,
    file: &FileRef,
    parts: &[Part],
) -> Result<Published, Interrupted> {
    for (index, part) in parts.iter().enumerate() {
        let index = index as u32;
        let name = PartName {
            file: file.file.clone(),
            index,
        };
        let bytes = wire::encode_part(seal, epoch, file, index, part)
            .await
            .map_err(|_| Interrupted::Retry)?;
        // Leave head room without pretending the observation and upload are
        // atomic. Each racing writer can cross the mark by only one part.
        let space = hub.file_space().await?;
        let reserve = 4_000_000.min(space.capacity / 32);
        if space.capacity.saturating_sub(space.used) < reserve {
            return Ok(Published::Full);
        }
        match hub.upload(&name, &bytes).await? {
            Published::Full => return Ok(Published::Full),
            Published::Conflict => return Err(Interrupted::Retry),
            Published::Accepted(_) => {}
        }
    }
    Ok(Published::Accepted(0))
}

async fn collect(
    hub: &mut impl Session,
    omit: impl Fn(&PartName) -> bool,
) -> Result<Vec<PartName>, Interrupted> {
    Ok(hub.list_parts().await?.into_iter().filter(omit).collect())
}

async fn cas(
    hub: &mut impl Session,
    expected: &Option<StoredHead>,
    bytes: &[u8],
) -> Result<Published, Interrupted> {
    loop {
        match hub
            .replace_head(expected.as_ref().map(|head| head.number), bytes)
            .await
        {
            Ok(result) => return Ok(result),
            Err(crate::hub::Unavailable::SessionOver) => return Err(Interrupted::SessionOver),
            Err(crate::hub::Unavailable::NoAnswer) => {
                let actual = hub.head().await?;
                if actual == *expected {
                    continue;
                }
                if let Some(head) = actual.filter(|head| head.bytes == bytes) {
                    return Ok(Published::Accepted(head.number));
                }
                return Ok(Published::Conflict);
            }
        }
    }
}

async fn purge_parts(
    hub: &mut impl Session,
    list: impl IntoIterator<Item = PartName>,
) -> Result<(), Interrupted> {
    for name in list {
        hub.purge_part(&name).await?;
    }
    Ok(())
}

async fn fence_cleanup(
    hub: &mut impl Session,
    seal: &impl Seal,
    view: &mut View,
    drop_previous: bool,
) -> Result<bool, Interrupted> {
    let Some(current) = &mut view.current else {
        return Ok(false);
    };
    // Keep the previous file until a head without that reference is durable.
    let mut head = current.head.clone();
    if drop_previous {
        head.previous = None;
    }
    let bytes = if drop_previous {
        wire::encode_head(
            seal,
            seal.newest_key().ok_or(Interrupted::Retry)?,
            &current.file.file,
            &head,
        )
        .await
        .map_err(|_| Interrupted::Retry)?
    } else {
        current.stored.bytes.clone()
    };
    let purge = collect(hub, |name| {
        name.file != current.file.file
            && head
                .previous
                .as_ref()
                .is_none_or(|previous| name.file != previous.file)
    })
    .await?;
    match cas(hub, &view.token, &bytes).await? {
        Published::Accepted(number) => {
            let updated = StoredHead { number, bytes };
            current.stored = updated.clone();
            view.token = Some(updated);
            current.head = head;
            purge_parts(hub, purge).await?;
            Ok(true)
        }
        Published::Full => Ok(false),
        Published::Conflict => Err(Interrupted::Retry),
    }
}
