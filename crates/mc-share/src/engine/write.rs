use super::read::newest_receipts;
use super::*;
use crate::{hub::PartName, store::SnapshotReader};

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
        let state = store.state()?;
        if view.current.as_ref().map(|current| &current.file) != state.merged.as_ref()
            || state.position.number != view.mailbox.last
        {
            return Ok(Activity::Progress);
        }
        if store.carried_totals()?.bytes > CARRIED_LIMIT {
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
        let file_id = id(rt);
        let mut parts = Vec::new();
        let mut digests = Vec::new();
        let mut rows = 0;
        let snapshot = {
            let mut reader = store.snapshot()?;
            let snapshot = reader.metadata();
            while let Some(part) = reader.next_part()? {
                rows += part.versions.len() as u64;
                digests.extend(part.carried.iter().map(wire::Carried::digest));
                let index = parts.len().try_into().map_err(|_| Interrupted::Retry)?;
                parts.push(
                    wire::encode_part(seal, epoch, &file_id, index, &part)
                        .await
                        .map_err(|_| Interrupted::Retry)?,
                );
            }
            snapshot
        };
        let state = &snapshot.state;
        let file = FileRef {
            file: file_id,
            parts: parts.len().try_into().map_err(|_| Interrupted::Retry)?,
        };
        for attempt in 0..3 {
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
                rows,
                previous,
                settled: newest_receipts(
                    view.current
                        .as_ref()
                        .filter(|_| !state.damaged_file)
                        .map_or(&[], |current| current.head.settled.as_slice()),
                    &snapshot.settled,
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
            let result = upload(hub, &file, &parts).await?;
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
                    (Published::Accepted(number), _) => {
                        let mut local = store.state()?;
                        local.merging = Some(file.clone());
                        store.apply(Update::State(local))?;
                        let mut after = None;
                        loop {
                            let ids = store.row_ids(after.as_deref(), BATCH)?;
                            let Some(end) = ids.last() else { break };
                            after = Some(end.clone());
                            store.apply(Update::CreditSnapshot {
                                ids,
                                change: snapshot.change,
                                file: file.file.clone(),
                            })?;
                        }
                        // The file became durable before any local credit or purge.
                        store.apply(Update::ConfirmSettled(head.settled.clone()))?;
                        for batch in digests.chunks(BATCH) {
                            store.apply(Update::CreditCarried {
                                digests: batch.to_vec(),
                                file: file.file.clone(),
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
                        let mailbox = hub.mailbox().await?;
                        let trim = store
                            .mailbox_log(mailbox.first, head.at, RETAIN)?
                            .trim_through;
                        // Sessions fence sequence reuse. Within this session
                        // a trim calculated from this head refers to the same messages.
                        if mailbox.created == head.created
                            && trim > 0
                            && hub
                                .head()
                                .await?
                                .as_ref()
                                .is_some_and(|head| head.number == number && head.bytes == bytes)
                        {
                            hub.purge_mailbox(trim).await?;
                        }
                        return Ok(Activity::Progress);
                    }
                    (Published::Conflict, clear) => {
                        if clear {
                            discard_upload(hub, &file).await?;
                        }
                        return Err(Interrupted::Retry);
                    }
                    (Published::Full, false) => return Err(Interrupted::Retry),
                    (Published::Full, true) => {}
                }
            }

            // The head was definitely not installed. These subjects have never
            // been referenced and belong only to this attempt.
            discard_upload(hub, &file).await?;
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
    match cas(hub, &None, &bytes).await?.0 {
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

async fn upload(
    hub: &mut impl Session,
    file: &FileRef,
    parts: &[Vec<u8>],
) -> Result<Published, Interrupted> {
    for (index, bytes) in parts.iter().enumerate() {
        let index = index as u32;
        let name = PartName {
            file: file.file.clone(),
            index,
        };
        // Leave head room without pretending the observation and upload are
        // atomic. Each racing writer can cross the mark by only one part.
        let space = hub.file_space().await?;
        let reserve = 4_000_000.min(space.capacity / 32);
        if space.capacity.saturating_sub(space.used) < reserve {
            return Ok(Published::Full);
        }
        match hub.upload(&name, bytes).await? {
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
) -> Result<(Published, bool), Interrupted> {
    let mut clear = true;
    loop {
        match hub
            .replace_head(expected.as_ref().map(|head| head.number), bytes)
            .await
        {
            Ok(result) => return Ok((result, clear)),
            Err(crate::hub::Unavailable::SessionOver) => return Err(Interrupted::SessionOver),
            Err(crate::hub::Unavailable::NoAnswer) => {
                clear = false;
                let actual = hub.head().await?;
                if actual == *expected {
                    continue;
                }
                if let Some(head) = actual.filter(|head| head.bytes == bytes) {
                    return Ok((Published::Accepted(head.number), clear));
                }
                return Ok((Published::Conflict, clear));
            }
        }
    }
}

async fn discard_upload(hub: &mut impl Session, file: &FileRef) -> Result<(), Interrupted> {
    purge_parts(
        hub,
        (0..file.parts).map(|index| PartName {
            file: file.file.clone(),
            index,
        }),
    )
    .await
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
        wire::encode_head(seal, current.epoch, &current.file.file, &head)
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
    match cas(hub, &view.token, &bytes).await?.0 {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        hub::Hub,
        store::MemoryStore,
        tests::{
            courses::{body, drain, hub, message, Node},
            run, Keys, SimTime,
        },
        Rank,
    };

    #[test]
    fn write_will_not_promote_a_view_ahead_of_the_durable_reader_or_merge() {
        let mut hub = hub();
        let mut time = SimTime::seed(53);
        let mut writer = Node::new("writer", Keys::new([1]));
        writer.put(
            body("previous", Rank::default(), "committed parent", &[]),
            true,
        );
        drain(&mut hub, &mut time, &mut [&mut writer]);
        let token = hub.files.head.clone().unwrap();
        let (id, head) = run(wire::open_head(&writer.keys, &token.bytes)).unwrap();
        let file = FileRef {
            file: id,
            parts: head.parts,
        };
        let current = Current {
            stored: token.clone(),
            file,
            head,
            epoch: 1,
        };
        let x = body("x", Rank::default(), "published after last read", &[]);
        let last = message(&mut hub, &writer.keys, "suffix", &x);
        let mailbox = run(hub.mailbox()).unwrap();
        let view = View {
            current: Some(current),
            token: Some(token.clone()),
            mailbox,
            gave_up: false,
        };
        let session_id = run(hub.connect()).unwrap();
        let uploaded = hub.uploads;
        let mut session = hub.session(session_id);
        assert_eq!(
            run(writer.engine.write(
                &mut session,
                &mut writer.store,
                &writer.keys,
                &mut time,
                view.clone()
            ))
            .unwrap(),
            Activity::Progress
        );
        let mut unmerged = MemoryStore::default();
        let mut cursor = unmerged.state().unwrap();
        cursor.line = view
            .current
            .as_ref()
            .map(|current| current.head.line.clone());
        cursor.position = wire::Position {
            number: last,
            id: Some("suffix".into()),
        };
        unmerged.apply(Update::State(cursor)).unwrap();
        assert_eq!(
            run(writer
                .engine
                .write(&mut session, &mut unmerged, &writer.keys, &mut time, view))
            .unwrap(),
            Activity::Progress
        );
        assert_eq!(hub.uploads, uploaded);
        assert_eq!(hub.files.head, Some(token));
    }
}
