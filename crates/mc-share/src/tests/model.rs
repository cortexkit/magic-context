use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    task::Poll,
    time::Instant,
};

use super::{
    body, entropy,
    memory_hub::{Accepted, Answer, MemoryHub, ScheduledHub},
    run,
    scheduler::Replica,
    Keys, SimTime,
};
#[cfg(test)]
use crate::store::MemoryStore;
use crate::{
    hub::PartName,
    store::{RememberedMessage, Row, Store},
    wire::{self, FileRef},
    Activity, Change, Lease, Rank, Runtime, Version,
};

type Versions = BTreeMap<String, Version>;

/// A store and its test-only power, backup and inspection controls. Inspect
/// retained entries directly so a mistake in the engine cannot hide itself.
pub trait ModelStore: Store + 'static {
    type Backup;

    fn rows(&self) -> BTreeMap<String, Row>;
    fn carried(&self) -> Vec<RememberedMessage>;
    fn winner_rank(&self, id: &str) -> Option<Rank> {
        self.rows().get(id).and_then(Row::winner).map(Version::rank)
    }
    fn backup(&self) -> Self::Backup;
    fn restore(&mut self, backup: &Self::Backup);
    fn fork(&self) -> Self;
    fn cut_after(&mut self, updates: usize, before_commit: bool);
}

#[cfg(test)]
impl ModelStore for MemoryStore {
    type Backup = Self;

    fn rows(&self) -> BTreeMap<String, Row> {
        self.rows.clone()
    }

    fn carried(&self) -> Vec<RememberedMessage> {
        self.carried().unwrap()
    }

    fn winner_rank(&self, id: &str) -> Option<Rank> {
        self.rows.get(id).and_then(Row::winner).map(Version::rank)
    }

    fn backup(&self) -> Self {
        self.clone()
    }

    fn restore(&mut self, backup: &Self) {
        *self = backup.clone();
    }

    fn fork(&self) -> Self {
        self.clone()
    }

    fn cut_after(&mut self, updates: usize, before_commit: bool) {
        self.interrupt_after = Some(updates);
        self.interrupt_before_commit = before_commit;
    }
}

// The observer is separate from the store's credits and the engine's claims
// about coverage. It reads raw mailbox and file bytes after each hub operation.
thread_local! {
    static OBSERVER: RefCell<Oracle> = RefCell::new(Oracle::default());
}

#[derive(Default)]
struct Oracle {
    seed: u64,
    trace: Vec<String>,
    private: Vec<Version>,
    messages: BTreeMap<String, (Vec<u8>, Vec<Version>)>,
    processed: usize,
    accepted: Versions,
    survivors: Versions,
    rank_contents: BTreeMap<(String, Rank), Version>,
    recovering: bool,
    damage: BTreeMap<String, Versions>,
    signature: Option<(usize, usize, Option<u64>)>,
    checks: u64,
}

fn keys() -> Keys {
    Keys::new([1, 2, 3])
}

fn merge(out: &mut Versions, version: Version, seed: u64) {
    match out.get(version.id()) {
        Some(old) if old.rank() > version.rank() => {}
        Some(old) if old.rank() == version.rank() => {
            assert_eq!(
                old, &version,
                "seed {seed}: equal rank must keep the whole content"
            );
        }
        _ => {
            out.insert(version.id().to_owned(), version);
        }
    }
}

fn parts(hub: &MemoryHub, file: &FileRef, all: &Keys) -> Vec<wire::Part> {
    (0..file.parts)
        .filter_map(|index| {
            let (_, bytes) = hub.files.parts.get(&PartName {
                file: file.file.clone(),
                index,
            })?;
            run(wire::open_part(all, file, index, bytes)).ok()
        })
        .collect()
}

fn head(hub: &MemoryHub, all: &Keys) -> Option<(FileRef, wire::Head)> {
    let head = hub.files.head.as_ref()?;
    let (file, head) = run(wire::open_head(all, &head.bytes)).ok()?;
    Some((
        FileRef {
            file,
            parts: head.parts,
        },
        head,
    ))
}

impl Oracle {
    fn file(&self, hub: &MemoryHub, file: &FileRef, all: &Keys, out: &mut Versions) {
        for part in parts(hub, file, all) {
            for version in part.versions {
                merge(out, version, self.seed);
            }
            for opaque in part.carried {
                let (sent, _) = self.messages.get(&opaque.id).unwrap_or_else(|| {
                    panic!(
                        "seed {}: carried an unknown publication {}",
                        self.seed, opaque.id
                    )
                });
                assert_eq!(
                    opaque.bytes, *sent,
                    "seed {}: changed a carried envelope",
                    self.seed
                );
                for version in run(wire::open_message(all, &opaque.bytes)).unwrap_or_default() {
                    merge(out, version, self.seed);
                }
            }
        }
    }

    fn raw(&self, hub: &MemoryHub, previous: bool) -> Versions {
        let mut versions = Versions::new();
        let all = keys();
        for message in hub.mailbox.messages.values() {
            let Some((bytes, decoded)) = self.messages.get(&message.id) else {
                for version in run(wire::open_message(&all, &message.bytes)).unwrap_or_default() {
                    merge(&mut versions, version, self.seed);
                }
                continue;
            };
            assert_eq!(
                &message.bytes, bytes,
                "seed {}: changed a mailbox envelope",
                self.seed
            );
            for version in decoded {
                merge(&mut versions, version.clone(), self.seed);
            }
        }
        if let Some((file, head)) = head(hub, &all) {
            self.file(hub, &file, &all, &mut versions);
            if let Some(previous) = head.previous.filter(|_| previous) {
                self.file(hub, &previous, &all, &mut versions);
            }
        }
        versions
    }

    fn see(&mut self, hub: &MemoryHub) {
        for event in &hub.accepted[self.processed..] {
            let incoming = match event {
                Accepted::Message(message) => {
                    let decoded =
                        run(wire::open_message(&keys(), &message.bytes)).unwrap_or_default();
                    self.messages
                        .insert(message.id.clone(), (message.bytes.clone(), decoded.clone()));
                    decoded
                }
                Accepted::Head(stored) => {
                    assert_eq!(hub.files.head.as_ref(), Some(stored));
                    let mut incoming = Versions::new();
                    if let Some((file, _)) = head(hub, &keys()) {
                        self.file(hub, &file, &keys(), &mut incoming);
                    }
                    incoming.into_values().collect()
                }
            };
            for version in incoming {
                assert!(
                    !self.private.contains(&version),
                    "seed {}: private version reached the hub",
                    self.seed
                );
                self.observe_rank(&version);
                merge(&mut self.accepted, version, self.seed);
            }
        }
        self.processed = hub.accepted.len();
        self.checks += 1;

        // A read or failed publication with the same raw streams cannot
        // change the coverage result of the preceding operation.
        let signature = (
            hub.mailbox.messages.len(),
            hub.files.parts.len(),
            hub.files.head.as_ref().map(|head| head.number),
        );
        if self.signature != Some(signature) {
            if self.recovering {
                let raw = self.raw(hub, false);
                self.recovering =
                    !self
                        .survivors
                        .iter()
                        .chain(&self.accepted)
                        .all(|(id, version)| {
                            raw.get(id)
                                .is_some_and(|present| present.rank() >= version.rank())
                        });
            } else {
                self.coverage(hub, true);
            }
        }
        self.signature = Some(signature);
    }

    fn coverage(&self, hub: &MemoryHub, allow_damage: bool) {
        let raw = self.raw(hub, false);
        for (id, version) in &self.accepted {
            assert!(
                raw.get(id)
                    .is_some_and(|present| present.rank() >= version.rank())
                    || (allow_damage
                        && self.damage.values().any(|rows| {
                            rows.get(id)
                                .is_some_and(|lost| lost.rank() >= version.rank())
                        })),
                "seed {}: accepted rank not covered for {id}; {:?}",
                self.seed,
                self.trace
            );
        }
    }

    fn damage(
        &mut self,
        hub: &MemoryHub,
        file: &FileRef,
        part: wire::Part,
        nodes: &[Replica<impl ModelStore>],
    ) {
        // Only ranks from the physically removed part may be temporarily
        // absent. Other accepted ranks keep the per-request coverage check.
        let rows = self.damage.entry(file.file.clone()).or_default();
        for version in part
            .versions
            .into_iter()
            .chain(part.carried.into_iter().flat_map(|message| {
                run(wire::open_message(&keys(), &message.bytes)).unwrap_or_default()
            }))
        {
            merge(rows, version, self.seed);
        }
        self.rebase(hub, nodes, false);
    }

    fn rebase<S: ModelStore>(&mut self, hub: &MemoryHub, nodes: &[Replica<S>], hub_changed: bool) {
        let raw = self.raw(hub, true);
        self.accepted = raw.clone();
        self.survivors = raw;
        self.signature = None;
        self.recovering |= hub_changed;
        for node in nodes {
            self.include_store(&*node.store.0.borrow());
        }
    }

    fn include_store(&mut self, store: &impl ModelStore) {
        for version in store.rows().into_values().filter_map(|row| row.shared) {
            merge(&mut self.survivors, version, self.seed);
        }
        for carried in store.carried() {
            for version in
                run(wire::open_message(&keys(), &carried.message.bytes)).unwrap_or_default()
            {
                merge(&mut self.survivors, version, self.seed);
            }
        }
    }

    fn observe_rank(&mut self, version: &Version) {
        let key = (version.id().to_owned(), version.rank());
        if let Some(old) = self.rank_contents.get(&key) {
            assert_eq!(
                old, version,
                "seed {}: different full contents at the same rank",
                self.seed
            );
        } else {
            self.rank_contents.insert(key, version.clone());
        }
    }

    fn finish<S: ModelStore>(&mut self, hub: &MemoryHub, nodes: &mut [Replica<S>]) {
        for node in nodes.iter() {
            self.include_store(&*node.store.0.borrow());
        }
        for version in self.accepted.values() {
            merge(&mut self.survivors, version.clone(), self.seed);
        }
        let all_cursors = nodes
            .iter_mut()
            .map(|node| {
                let state = node.store.state().unwrap();
                let credits = node
                    .store
                    .0
                    .borrow()
                    .rows()
                    .into_iter()
                    .map(|(id, row)| (id, row.credit))
                    .collect::<BTreeMap<_, _>>();
                (
                    node.name.clone(),
                    state.position,
                    state.merged,
                    state.inaccessible,
                    credits,
                )
            })
            .collect::<Vec<_>>();
        let mut in_use: BTreeSet<_> = hub
            .mailbox
            .messages
            .values()
            .filter_map(|msg| wire::header(&msg.bytes).ok().map(|hdr| hdr.key_epoch))
            .collect();
        if let Some(head) = &hub.files.head {
            if let Ok(header) = wire::header(&head.bytes) {
                in_use.insert(header.key_epoch);
            }
        }
        if let Some((file, _)) = head(hub, &keys()) {
            for msg in parts(hub, &file, &keys())
                .into_iter()
                .flat_map(|part| part.carried)
            {
                if let Ok(header) = wire::header(&msg.bytes) {
                    in_use.insert(header.key_epoch);
                }
            }
        }
        let visible = head(hub, &keys()).map(|(file, head)| {
            let carried: BTreeSet<_> = parts(hub, &file, &keys())
                .into_iter()
                .flat_map(|part| part.carried)
                .map(|message| message.digest())
                .collect();
            (head, carried)
        });
        for node in nodes {
            for entry in node
                .store
                .0
                .borrow()
                .carried()
                .into_iter()
                .filter(|entry| !entry.opened)
            {
                let digest = entry.message.digest();
                let (sent, _) = self
                    .messages
                    .get(&entry.message.id)
                    .expect("a carried copy came from a publication");
                assert_eq!(
                    &entry.message.bytes, sent,
                    "seed {}: local carried bytes changed",
                    self.seed
                );
                let at = visible.as_ref().map_or(0, |(head, _)| head.at);
                let raw_suffix = hub
                    .mailbox
                    .messages
                    .range(at.saturating_add(1)..)
                    .any(|(_, message)| message.bytes == entry.message.bytes);
                assert!(
                    raw_suffix
                        || visible
                            .as_ref()
                            .is_some_and(|(head, carried)| carried.contains(&digest)
                                || head.settled.contains(&digest)),
                    "seed {}: {} has opaque {digest} credited to {:?}, original {}; live mailbox {:?}; head {visible:?}; cursors {all_cursors:?}; {:?}",
                    self.seed,
                    node.name,
                    entry.source,
                    entry.message.number,
                    hub.mailbox.messages.values().map(|message| (message.number, wire::digest(&message.bytes))).collect::<Vec<_>>(),
                    self.trace
                );
            }
            if in_use.is_subset(&node.keys.0) {
                let rows = node.store.0.borrow().rows();
                let actual = rows
                    .iter()
                    .filter_map(|(id, row)| row.shared.clone().map(|version| (id.clone(), version)))
                    .collect::<Versions>();
                assert_eq!(
                    actual, self.survivors,
                    "seed {}: {} did not converge; {:?}; cursors: {all_cursors:?}; stream head: {:?}",
                    self.seed, node.name, self.trace, head(hub, &keys()).map(|(file, head)| (file, head.at))
                );
                assert!(
                    node.store.pending(1).unwrap().is_empty(),
                    "seed {}: {} still has sends",
                    self.seed,
                    node.name
                );
                for (id, row) in &rows {
                    if self
                        .survivors
                        .get(id)
                        .is_some_and(|v| v.content().is_deleted())
                    {
                        assert!(
                            row.winner().is_some_and(|v| v.content().is_deleted()),
                            "seed {}: delete came back",
                            self.seed
                        );
                    }
                }
            }
        }
        self.coverage(hub, false);
        let raw = self.raw(hub, false);
        for (id, version) in &self.survivors {
            assert!(
                raw.get(id)
                    .is_some_and(|present| present.rank() >= version.rank()),
                "seed {}: surviving rank not on hub at rest for {id}; {:?}",
                self.seed,
                self.trace
            );
        }
        if !self.damage.is_empty() {
            let (file, _) = head(hub, &keys()).expect("damage recovery installs a full set");
            let mut rows = Versions::new();
            self.file(hub, &file, &keys(), &mut rows);
            for (id, version) in &self.survivors {
                assert!(
                    rows.get(id)
                        .is_some_and(|present| present.rank() >= version.rank()),
                    "seed {}: recovered full set lacks {id}; {:?}",
                    self.seed,
                    self.trace
                );
            }
        }
    }
}

fn observed(hub: &MemoryHub) {
    OBSERVER.with_borrow_mut(|oracle| oracle.see(hub));
}

fn action(detail: String) {
    OBSERVER.with_borrow_mut(|oracle| oracle.trace.push(detail));
}

fn one<S: ModelStore>(
    seed: u64,
    new_store: &impl Fn() -> S,
    before_commit: bool,
    allow_damage: bool,
) -> bool {
    OBSERVER.with_borrow_mut(|oracle| {
        *oracle = Oracle {
            seed,
            ..Default::default()
        }
    });
    let mut time = SimTime::seed(seed);
    let mut hub = MemoryHub::new(
        seed % 800 + 1,
        (20 + time.draw(41)) as usize * 230,
        2_000_000,
    );
    hub.observe = Some(observed);
    let mut previous_box = hub.mailbox.clone();
    let mut previous_files = hub.files.clone();
    let shared = ScheduledHub(Arc::new(Mutex::new(hub)));
    let mut nodes: Vec<_> = (0..2 + time.draw(4))
        .map(|index| Replica::with_store(&format!("n{index}"), Keys::new([1]), new_store()))
        .collect();
    let mut backups = nodes
        .iter()
        .map(|node| node.store.0.borrow().backup())
        .collect::<Vec<_>>();
    let mut newest = 1;
    let mut offline_until = vec![0; nodes.len()];

    for step in 0..(12 + time.draw(15)) {
        let node_count = nodes.len();
        let choose = time.draw(node_count as u64) as usize;
        let node = &mut nodes[choose];
        let mut hub = shared.0.lock().unwrap();
        match time.draw(30) {
            0 => {
                action(format!("{step}: save mailbox"));
                previous_box = hub.mailbox.clone();
            }
            1 => {
                action(format!("{step}: save files"));
                previous_files = hub.files.clone();
            }
            2 => {
                action(format!("{step}: restore mailbox"));
                hub.restore_mailbox(previous_box.clone());
                OBSERVER.with_borrow_mut(|oracle| oracle.rebase(&hub, &nodes, true));
            }
            3 => {
                action(format!("{step}: restore files"));
                hub.restore_files(previous_files.clone());
                OBSERVER.with_borrow_mut(|oracle| oracle.rebase(&hub, &nodes, true));
            }
            4 => {
                action(format!("{step}: restore local {choose}"));
                node.stop();
                node.store.0.borrow_mut().restore(&backups[choose]);
                OBSERVER.with_borrow_mut(|oracle| oracle.rebase(&hub, &nodes, false));
            }
            5 => {
                action(format!("{step}: save local {choose}"));
                backups[choose] = node.store.0.borrow().backup();
            }
            6 => {
                action(format!(
                    "{step}: stop local {choose}, in flight={}",
                    node.in_flight()
                ));
                node.stop();
                node.store
                    .0
                    .borrow_mut()
                    .cut_after(1 + time.draw(6) as usize, before_commit);
            }
            7 => {
                action(format!("{step}: give key 2 to {choose}"));
                newest = 2;
                node.keys.0.insert(2);
                node.check_now();
            }
            8 => {
                action(format!("{step}: recreate both streams"));
                hub.disconnect();
                let mut new = MemoryHub::new(
                    hub.mailbox.created + 1_000,
                    hub.box_capacity,
                    hub.file_capacity,
                );
                std::mem::swap(&mut new.mailbox, &mut hub.mailbox);
                std::mem::swap(&mut new.files, &mut hub.files);
                OBSERVER.with_borrow_mut(|oracle| oracle.rebase(&hub, &nodes, true));
            }
            9 => {
                hub.publish_answers.push_back(Answer::Lost);
                hub.disconnect();
            }
            10 => hub.cas_answers.push_back(Answer::RefuseToAnswer),
            11 => {
                action(format!("{step}: copy store {choose}"));
                if node_count < 5 {
                    let copy = Replica::with_store(
                        &node.name,
                        node.keys.clone(),
                        node.store.0.borrow().fork(),
                    );
                    backups.push(copy.store.0.borrow().backup());
                    offline_until.push(0);
                    nodes.push(copy);
                }
            }
            12 => {
                offline_until[choose] = step + 1 + time.draw(10);
                action(format!(
                    "{step}: {choose} offline through {}",
                    offline_until[choose]
                ));
            }
            13 if node_count > 2 => {
                action(format!("{step}: {choose} store lost"));
                nodes.swap_remove(choose);
                backups.swap_remove(choose);
                offline_until.swap_remove(choose);
                OBSERVER.with_borrow_mut(|oracle| oracle.rebase(&hub, &nodes, false));
            }
            14 if allow_damage => {
                if let Some((file, head)) =
                    head(&hub, &keys()).filter(|(_, head)| head.previous.is_some())
                {
                    let name = PartName {
                        file: file.file.clone(),
                        index: 0,
                    };
                    if let Some((_, bytes)) = hub.files.parts.remove(&name) {
                        let part =
                            run(wire::open_part(&keys(), &file, name.index, &bytes)).unwrap();
                        action(format!("{step}: damage current part at {}", head.at));
                        OBSERVER.with_borrow_mut(|oracle| oracle.damage(&hub, &file, part, &nodes));
                        for node in &mut nodes {
                            node.check_now();
                        }
                    }
                }
            }
            15 => {
                action(format!("{step}: move hub without restoring streams"));
                hub.disconnect();
            }
            _ => {
                let row = format!("r{}", time.draw(7));
                let base = node.store.0.borrow().winner_rank(&row).unwrap_or_default();
                let change = match time.draw(10) {
                    0..=2 => Change::Person,
                    3..=4 => Change::Agent,
                    5 => Change::Removal,
                    6 => Change::Move,
                    7 => Change::Nightly {
                        at_move: base.moves,
                        lease: Lease {
                            created: hub.mailbox.created,
                            number: time.draw(20),
                        },
                    },
                    8 => Change::Delete,
                    _ => Change::Automatic,
                };
                let clock = time.clock + (time.draw(11) as i64 - 5) * 3_600_000;
                let bits = entropy(time.random());
                if let Some(rank) = base.advance(change, clock, bits) {
                    let version = match change {
                        Change::Delete => Version::deleted(row.clone()),
                        Change::Removal => Version::new(
                            row.clone(),
                            rank,
                            crate::Content::Removed {
                                computers: vec![node.name.clone()],
                                extra: Default::default(),
                            },
                        )
                        .unwrap(),
                        _ => body(
                            &row,
                            rank,
                            &format!("{seed}/{choose}/{step}"),
                            &["missing", "r0"],
                        ),
                    };
                    if matches!(change, Change::Person | Change::Agent) {
                        let other = base
                            .advance(Change::Automatic, clock + 10_800_000, bits)
                            .unwrap();
                        assert!(rank > other, "seed {seed}: an unseen automatic edit won");
                    }
                    let export = change == Change::Delete || time.draw(9) != 0;
                    if !export {
                        OBSERVER.with_borrow_mut(|oracle| oracle.private.push(version.clone()));
                    }
                    OBSERVER.with_borrow_mut(|oracle| oracle.observe_rank(&version));
                    action(format!(
                        "{step}: {choose} {change:?} {row}, export={export}"
                    ));
                    node.put(version, export);
                }
            }
        }
        time.clock += time.draw(600_000) as i64;
        // The request schedule also crosses retention ages, not just the
        // short gaps between requests on an active computer.
        if seed.wrapping_add(step).is_multiple_of(11) {
            time.clock += 8 * 86_400_000;
        }
        hub.now = time.clock.unsigned_abs();
        drop(hub);
        for _ in 0..(8 + time.draw(24)) {
            let choose = time.draw(nodes.len() as u64) as usize;
            if step >= offline_until[choose] {
                if let Poll::Ready(activity) = nodes[choose].poll(&shared, &mut time) {
                    action(format!("{step}: tick {choose} {activity:?}"));
                }
            }
        }
    }

    let damaged = OBSERVER.with_borrow(|oracle| !oracle.damage.is_empty());
    if damaged {
        for node in &mut nodes {
            node.keys.0.insert(2);
        }
    }
    nodes[0].keys.0.insert(2);
    if newest == 1 {
        nodes[1].keys.0.insert(2);
    }
    for node in &mut nodes {
        node.check_now();
    }
    let mut verified_cut = None;
    for _ in 0..250 {
        let mut rest = true;
        let mut unfinished: Vec<_> = (0..nodes.len()).collect();
        while !unfinished.is_empty() {
            let slot = time.draw(unfinished.len() as u64) as usize;
            let index = unfinished[slot];
            let Poll::Ready(activity) = nodes[index].poll(&shared, &mut time) else {
                continue;
            };
            unfinished.swap_remove(slot);
            match activity {
                Activity::Progress | Activity::Retry => rest = false,
                Activity::WaitUntil(after) => {
                    time.clock = time.clock.max(after);
                    shared.0.lock().unwrap().now = time.clock.unsigned_abs();
                    rest = false;
                }
                Activity::Idle | Activity::Blocked => {}
            }
        }
        if rest {
            let mut hub = shared.0.lock().unwrap();
            let cut = hub.accepted.len();
            if verified_cut == Some(cut)
                && nodes
                    .iter_mut()
                    .all(|node| node.store.pending(1).unwrap().is_empty())
            {
                if damaged {
                    if let Some((_, head)) = head(&hub, &keys()) {
                        if hub
                            .mailbox
                            .messages
                            .last_key_value()
                            .is_some_and(|(last, _)| *last > head.at)
                        {
                            // Prove the repaired full set, not just a copy left
                            // in the short mailbox suffix.
                            time.clock = time
                                .clock
                                .max(head.written_at.saturating_add(7 * 86_400_000));
                            hub.now = time.clock.unsigned_abs();
                            for node in &mut nodes {
                                node.check_now();
                            }
                            verified_cut = None;
                            continue;
                        }
                    }
                }
                OBSERVER.with_borrow_mut(|oracle| oracle.finish(&hub, &mut nodes));
                return damaged;
            }
            // Require a second idle round at the same accepted cut after
            // every reader has had a chance to check. A stop during that
            // check is progress toward a retry, not evidence of rest.
            if verified_cut != Some(cut) {
                for node in &mut nodes {
                    node.check_now();
                }
                verified_cut = Some(cut);
            }
        }
    }
    let pending = nodes
        .iter_mut()
        .map(|node| {
            (
                node.name.clone(),
                node.store.state().unwrap(),
                node.store.pending(10).unwrap(),
            )
        })
        .collect::<Vec<_>>();
    OBSERVER.with_borrow(|oracle| {
        panic!(
            "seed {seed}: did not rest; {:?}; pending: {pending:?}",
            oracle.trace
        )
    })
}

/// Run the same interleaving and reference checks over any durable store.
pub fn run_generated<S: ModelStore>(
    first: u64,
    count: u64,
    workers: u64,
    new_store: impl Fn() -> S + Sync,
) {
    schedule(first, count, workers, new_store, false, true);
}

/// Also test an uncommitted cut without altering the established schedules.
/// Even seeds cut before commit; odd seeds cut after commit but before the answer.
pub fn run_generated_mixed<S: ModelStore>(
    first: u64,
    count: u64,
    workers: u64,
    new_store: impl Fn() -> S + Sync,
) {
    schedule(first, count, workers, new_store, true, true);
}

fn schedule<S: ModelStore>(
    first: u64,
    count: u64,
    workers: u64,
    new_store: impl Fn() -> S + Sync,
    mixed: bool,
    allow_damage: bool,
) {
    assert!(workers > 0);
    let started = Instant::now();
    eprintln!("mc-share generated runs: seed {first}, count {count}, workers {workers}");
    let damaged: u64 = std::thread::scope(|scope| {
        let new_store = &new_store;
        (0..workers)
            .map(|worker| {
                scope.spawn(move || {
                    let mut damaged = 0;
                    for offset in (worker..count).step_by(workers as usize) {
                        let seed = first.wrapping_add(offset);
                        damaged += u64::from(one(
                            seed,
                            new_store,
                            mixed && seed.is_multiple_of(2),
                            allow_damage,
                        ));
                    }
                    damaged
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .sum()
    });
    eprintln!(
        "mc-share generated runs: {count} completed ({} without part damage, {damaged} with part damage) in {:.2?}",
        count - damaged,
        started.elapsed()
    );
}

#[test]
fn generated_courses() {
    run_generated(0, 512, 1, MemoryStore::default);
}

#[test]
#[ignore = "long reproducible differential run"]
fn long_generated_courses() {
    let param = |name, default| {
        std::env::var(name).map_or(default, |value| value.parse::<u64>().expect(name))
    };
    run_generated(
        param("MC_SHARE_SEED", 0),
        param("MC_SHARE_RUNS", 300_000),
        param(
            "MC_SHARE_WORKERS",
            std::thread::available_parallelism().map_or(1, |n| n.get() as u64),
        ),
        MemoryStore::default,
    );
}

#[test]
#[ignore = "long reproducible run with no external part damage"]
fn long_undamaged_courses() {
    let param = |name, default| {
        std::env::var(name).map_or(default, |value| value.parse::<u64>().expect(name))
    };
    schedule(
        param("MC_SHARE_SEED", 0),
        param("MC_SHARE_RUNS", 300_000),
        param("MC_SHARE_WORKERS", 1),
        MemoryStore::default,
        true,
        false,
    );
}

#[test]
#[ignore = "manual exploration of both transaction cut boundaries"]
fn mixed_transaction_cut_courses() {
    let param =
        |name, default| std::env::var(name).map_or(default, |v| v.parse::<u64>().expect(name));
    run_generated_mixed(
        param("MC_SHARE_SEED", 0),
        param("MC_SHARE_RUNS", 8_000),
        param(
            "MC_SHARE_WORKERS",
            std::thread::available_parallelism().map_or(1, |n| n.get() as u64),
        ),
        MemoryStore::default,
    );
}
