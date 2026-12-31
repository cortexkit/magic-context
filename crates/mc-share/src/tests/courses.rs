use serde_json::{json, Map};

pub(crate) use super::body;
pub(super) use super::entropy;

use super::{
    memory_hub::{Answer, MailboxImage, MemoryHub},
    run, Keys, SimTime,
};
use crate::{
    hub::{Hub, PartName, Published, Session, Unavailable},
    store::{Credit, MemoryStore, Store},
    wire::{self, Carried, FileRef, Part, Seal},
    *,
};

mod age;

pub(crate) struct Node {
    pub(crate) engine: Engine,
    pub(crate) store: MemoryStore,
    pub(crate) keys: Keys,
    pub(super) name: String,
}

impl Node {
    pub(crate) fn new(name: &str, keys: Keys) -> Self {
        Self {
            engine: Engine::new(name.to_owned()),
            store: MemoryStore::default(),
            keys,
            name: name.to_owned(),
        }
    }

    pub(super) fn stop(&mut self) {
        self.engine = Engine::new(self.name.clone());
    }

    pub(super) fn step(&mut self, hub: &mut MemoryHub, time: &mut SimTime) -> Activity {
        hub.now = time.clock.unsigned_abs();
        if let Some(activity) =
            super::try_run(self.engine.step(hub, &mut self.store, &self.keys, time))
        {
            activity
        } else {
            self.stop();
            Activity::Retry
        }
    }

    pub(crate) fn put(&mut self, row: Version, export: bool) {
        let expected = self
            .store
            .rows
            .get(row.id())
            .and_then(|row| row.winner())
            .map(Version::rank);
        assert!(self.store.commit_local(expected, row, export).unwrap());
    }

    pub(super) fn has(&self, row: &Version) -> bool {
        self.store
            .rows
            .get(row.id())
            .and_then(|row| row.shared.as_ref())
            == Some(row)
    }
}

fn rank(old: Rank, change: Change, clock_ms: i64, random: u128) -> Rank {
    old.advance(change, clock_ms, entropy(random)).unwrap()
}

pub(crate) fn hub() -> MemoryHub {
    MemoryHub::new(1, 80_000, 512 * 1024)
}

pub(crate) fn drain(hub: &mut MemoryHub, time: &mut SimTime, nodes: &mut [&mut Node]) {
    for node in &mut *nodes {
        node.engine.check_now();
    }
    let mut verified_cut = None;
    for _ in 0..400 {
        let mut rest = true;
        for node in &mut *nodes {
            match node.step(hub, time) {
                Activity::WaitUntil(after) => {
                    time.clock = time.clock.max(after);
                    rest = false;
                }
                Activity::Retry | Activity::Progress => rest = false,
                Activity::Idle | Activity::Blocked => {}
            }
        }
        if rest {
            let cut = hub.accepted.len();
            if verified_cut == Some(cut) {
                return;
            }
            verified_cut = Some(cut);
            for node in &mut *nodes {
                node.engine.check_now();
            }
        }
    }
    panic!(
        "the course did not rest: hub at operation {}",
        hub.operations
    );
}

pub(crate) fn message(hub: &mut MemoryHub, keys: &Keys, id: &str, version: &Version) -> u64 {
    let bytes = run(wire::encode_message(
        keys,
        keys.newest_key().unwrap(),
        std::slice::from_ref(version),
    ))
    .unwrap();
    match run(hub.publish("fixture", id, &bytes)).unwrap() {
        Published::Accepted(number) => number,
        response => panic!("fixture publish returned {response:?}"),
    }
}

pub(super) fn open_head(hub: &MemoryHub, keys: &Keys) -> (String, wire::Head) {
    run(wire::open_head(
        keys,
        &hub.files.head.as_ref().unwrap().bytes,
    ))
    .unwrap()
}

#[test]
fn beta1_probe_a_quiet_mailbox_covers_an_edit_before_the_public_two_week_limit() {
    let mut hub = hub();
    let mut time = SimTime::seed(11);
    let mut node = Node::new("writer", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut node]);
    let (_, initial_head) = open_head(&hub, &node.keys);

    let mut sent = Vec::new();
    for day in 1..=30 {
        time.clock += 24 * 60 * 60 * 1000;
        if [1, 4, 9, 12].contains(&day) {
            node.put(
                body(
                    &format!("edit-{day}"),
                    Rank::default(),
                    "Use the green folder.",
                    &[],
                ),
                true,
            );
            drain(&mut hub, &mut time, &mut [&mut node]);
            let sequence = run(hub.mailbox()).unwrap().last;
            assert!(sequence > initial_head.at);
            assert!(run(hub.message(sequence)).unwrap().is_some());
            sent.push((day, sequence));
        }
        drain(&mut hub, &mut time, &mut [&mut node]);
        for &(sent_day, sequence) in &sent {
            if day == sent_day + 14 {
                let (_, head) = open_head(&hub, &node.keys);
                assert!(
                    head.at >= sequence,
                    "edit {sequence} is still uncovered after two weeks"
                );
                assert!(
                    run(hub.message(sequence)).unwrap().is_none(),
                    "edit {sequence} is still in the mailbox after two weeks"
                );
            }
        }
    }
}

#[test]
fn a_slow_clock_keeps_entropy_and_advances_logical_milliseconds() {
    let clock = SimTime::seed(1).clock;
    let fast = rank(Rank::default(), Change::Automatic, clock + 18_000_000, 0);
    let b = fast
        .advance(
            Change::Automatic,
            clock,
            Entropy {
                actor: 0,
                last: 42,
                tie: 3,
            },
        )
        .unwrap();
    let c = fast
        .advance(
            Change::Automatic,
            clock,
            Entropy {
                actor: 0,
                last: 42,
                tie: 4,
            },
        )
        .unwrap();
    assert_eq!(fast.last.millis() + 1, b.last.millis());
    assert_eq!(b.last, c.last);
    assert!(fast < b && b < c);
    let oldest_clock = rank(Rank::default(), Change::Person, 0, 0);
    let future_clock = rank(Rank::default(), Change::Person, 7_258_118_400_000, 0);
    assert_eq!(1_767_225_600_000, oldest_clock.person.millis());
    assert_eq!(4_133_980_799_999, future_clock.person.millis());
    assert!(rank(future_clock, Change::Person, 0, 0) > future_clock);
}

#[test]
fn actor_prefix_and_lease_win_before_ordinary_edits() {
    let base = Rank::default();
    let t = SimTime::seed(2).clock;
    let human_a = rank(base, Change::Person, t, 0);
    let human_b = rank(base, Change::Person, t + 1, 0);
    assert!(rank(human_a, Change::Automatic, t + 5_000, 0) < human_b);
    let agent = rank(base, Change::Agent, t, 0);
    let removal = rank(base, Change::Removal, t + 50_000, 0);
    assert!(agent > removal && human_a > agent);
    let older = Lease {
        created: 3,
        number: 10,
    };
    let newer = Lease {
        created: 4,
        number: 1,
    };
    let night = |lease| Change::Nightly { at_move: 0, lease };
    let old = rank(base, night(older), t + 50_000, 0);
    let new = rank(base, night(newer), t, 0);
    assert!(old < new);
    let built_on_new = rank(new, night(older), t + 100_000, 0);
    assert!(built_on_new > new);
    assert_eq!(
        (built_on_new.lease_created, built_on_new.lease_number),
        (newer.created, newer.number)
    );
    assert!(rank(old, Change::Move, t, 0) > new);
    assert!(Rank::DELETED > human_b);
    assert!(Rank::DELETED
        .advance(Change::Person, t, entropy(0))
        .is_none());
}

#[test]
fn a_move_resets_the_lease_and_a_nightly_commit_checks_its_exact_read_rank() {
    let time = SimTime::seed(33).clock;
    let old = Lease {
        created: 1,
        number: 50,
    };
    let new = Lease {
        created: 1,
        number: 3,
    };
    let first = rank(
        Rank::default(),
        Change::Nightly {
            at_move: 0,
            lease: old,
        },
        time,
        0,
    );
    let moved = rank(first, Change::Move, time, 0);
    assert!(moved > first);
    assert_eq!((moved.lease_created, moved.lease_number), (0, 0));
    let late = rank(
        moved,
        Change::Nightly {
            at_move: moved.moves,
            lease: new,
        },
        time,
        0,
    );
    assert!(late > moved);
    assert!(moved
        .advance(
            Change::Nightly {
                at_move: 0,
                lease: old
            },
            time,
            entropy(0)
        )
        .is_none());
    let moved_by_run = rank(
        first,
        Change::NightlyMove {
            at_move: first.moves,
            lease: old,
        },
        time,
        0,
    );
    assert_eq!((moved_by_run.moves, moved_by_run.lease_number), (1, 50));
    let mut store = MemoryStore::default();
    assert!(store
        .commit_local(None, body("x", first, "read by run", &[]), true)
        .unwrap());
    assert!(store
        .commit_local(Some(first), body("x", moved, "moved meanwhile", &[]), true)
        .unwrap());
    assert!(!store
        .commit_local(Some(first), body("x", late, "wrong base", &[]), true)
        .unwrap());
    assert_eq!(store.rows["x"].winner().unwrap().rank(), moved);
}

#[test]
fn two_streams_are_bounded_by_bytes_and_sequence_never_resets_on_purge() {
    let mut hub = MemoryHub::new(1, 5, 512);
    let send = |hub: &mut MemoryHub, id| run(hub.publish("one", id, &[1, 2, 3])).unwrap();
    assert_eq!(send(&mut hub, "id"), Published::Accepted(1));
    assert_eq!(send(&mut hub, "id"), Published::Accepted(1));
    assert_eq!(send(&mut hub, "new"), Published::Full);
    run(hub.purge_mailbox(1)).unwrap();
    let empty = run(hub.mailbox()).unwrap();
    assert_eq!((empty.first, empty.last), (2, 1));
    hub.now += 120_000;
    assert_eq!(send(&mut hub, "id"), Published::Accepted(2));
}

#[test]
fn unknown_members_and_unresolved_links_pass_through_a_file() {
    let keys = Keys::new([1]);
    let mut wire_json =
        serde_json::to_value(body("r", Rank::default(), "many", &["unknown", "z"])).unwrap();
    wire_json["next_program"] = json!({"test": 55});
    wire_json["rank"]["hint"] = json!("ext");
    wire_json["content"]["extra"] = json!(["a", "b"]);
    let version = serde_json::from_value::<Version>(wire_json.clone()).unwrap();
    let bytes = run(wire::encode_message(&keys, 1, &[version])).unwrap();
    let versions = run(wire::open_message(&keys, &bytes)).unwrap();
    let file = FileRef {
        file: "file".into(),
        parts: 2,
    };
    let part = run(wire::encode_part(
        &keys,
        1,
        &file.file,
        0,
        &Part {
            versions,
            carried: Vec::new(),
        },
    ))
    .unwrap();
    assert_eq!(
        run(wire::open_part(&keys, &file, 1, &part)),
        Err(wire::Error::Broken)
    );
    let parsed = run(wire::open_part(&keys, &file, 0, &part)).unwrap();
    assert_eq!(
        serde_json::to_value(&parsed.versions[0]).unwrap(),
        wire_json
    );
    let mut future = bytes;
    let offset = future
        .windows(5)
        .position(|bytes| bytes == b"\"v\":1")
        .unwrap();
    future[offset + 4] = b'9';
    assert_eq!(
        run(wire::open_message(&keys, &future)),
        Err(wire::Error::Unsupported)
    );
}

#[test]
fn largest_mailbox_envelope_fits_opaque_in_one_part() {
    let mut time = SimTime::seed(7);
    let bytes: Vec<_> = (0..wire::MAX_MESSAGE)
        .map(|_| time.draw(256) as u8)
        .collect();
    let message = Carried {
        number: u64::MAX,
        id: "f".repeat(32),
        since: i64::MAX,
        bytes,
        extra: Map::new(),
    };
    let part = Part {
        versions: Vec::new(),
        carried: vec![message],
    };
    let file = FileRef {
        file: "f".repeat(32),
        parts: 1,
    };
    let keys = Keys::new([1]);
    let bytes = run(wire::encode_part(&keys, 1, &file.file, 0, &part)).unwrap();
    assert!(bytes.len() + wire::MAX_SEAL_GROWTH < wire::MAX_PART);
    assert_eq!(run(wire::open_part(&keys, &file, 0, &bytes)).unwrap(), part);
}

#[test]
fn lost_head_ack_keeps_parts_and_sets_credit_without_echo() {
    let mut hub = hub();
    hub.cas_answers.push_back(Answer::Lost);
    let mut time = SimTime::seed(3);
    let mut a = Node::new("a", Keys::new([1]));
    let r = body("r", Rank::default(), "file-only", &["missing"]);
    a.put(r.clone(), true);
    assert_eq!(a.step(&mut hub, &mut time), Activity::Progress);
    assert_eq!(a.step(&mut hub, &mut time), Activity::Progress);
    assert!(a.store.pending(10).unwrap().is_empty());
    assert!(hub.mailbox.messages.is_empty());
    let (file, head) = open_head(&hub, &a.keys);
    assert_eq!(
        a.store.state().unwrap().merged,
        Some(FileRef {
            file: file.clone(),
            parts: head.parts
        })
    );
    assert!(hub.files.parts.contains_key(&PartName { file, index: 0 }));
    assert_eq!(
        hub.uploads, 1,
        "an unclear CAS must resolve before reupload"
    );
    assert_eq!(head.rows, 1);
    let mut b = Node::new("b", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert!(b.has(&r));
}

#[test]
fn a_lost_cas_answer_keeps_the_file_referenced_by_its_successor() {
    fn advance_and_damage(hub: &mut MemoryHub) {
        let keys = Keys::new([1]);
        let (file, head) = open_head(hub, &keys);
        let name = PartName {
            file: file.clone(),
            index: 0,
        };
        let part = run(wire::open_part(
            &keys,
            &FileRef {
                file,
                parts: head.parts,
            },
            0,
            &hub.files.parts[&name].1,
        ))
        .unwrap();
        fixture_successor(hub, "successor", 1, part.versions);
        hub.files
            .parts
            .remove(&PartName {
                file: "successor".into(),
                index: 0,
            })
            .unwrap();
    }

    let mut hub = hub();
    let mut time = SimTime::seed(57);
    let mut a = Node::new("a", Keys::new([1]));
    let x = body(
        "x",
        Rank::default(),
        "survives only in previous",
        &["missing"],
    );
    a.put(x.clone(), true);
    assert_eq!(a.step(&mut hub, &mut time), Activity::Progress);
    hub.cas_answers.push_back(Answer::Lost);
    hub.after_head = Some(advance_and_damage);
    assert_eq!(a.step(&mut hub, &mut time), Activity::Retry);
    assert!(hub.mailbox.messages.is_empty());
    let (file, head) = open_head(&hub, &a.keys);
    assert_eq!(file, "successor");
    let previous = head.previous.unwrap();
    assert!(hub.files.parts.contains_key(&PartName {
        file: previous.file,
        index: 0
    }));

    let mut b = Node::new("b", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert!(b.has(&x));
}

#[test]
fn carried_survives_sender_loss_and_late_older_key() {
    let mut hub = hub();
    let mut time = SimTime::seed(4);
    let mut b = Node::new("b", Keys::new([3]));
    let r = body("r", Rank::default(), "unknown key", &["missing"]);
    let number = message(&mut hub, &Keys::new([2]), "original", &r);
    let original = hub.mailbox.messages[&number].bytes.clone();
    drain(&mut hub, &mut time, &mut [&mut b]);
    let (_, head) = open_head(&hub, &b.keys);
    assert_eq!(head.at, number);
    run(hub.purge_mailbox(head.at)).unwrap();
    assert_eq!(b.store.carried().unwrap()[0].message.bytes, original);
    let mut c = Node::new("c", Keys::new([2, 3]));
    drain(&mut hub, &mut time, &mut [&mut c]);
    assert!(c.has(&r));
    let (_, head) = open_head(&hub, &c.keys);
    assert!(head.settled.contains(&wire::digest(&original)));
    b.keys.0.insert(2);
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert!(b.has(&r));
    assert!(b.store.carried().unwrap().is_empty());
}

#[test]
fn same_created_backup_revokes_suffix_credit_under_private_overlay() {
    let mut hub = hub();
    let mut time = SimTime::seed(5);
    let mut a = Node::new("a", Keys::new([1]));
    let mut b = Node::new("b", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut a, &mut b]);
    let old_line = open_head(&hub, &a.keys).1.line;
    let old_mailbox = hub.mailbox.clone();
    let old_files = hub.files.clone();
    let shared = body("r", Rank::default(), "public", &[]);
    a.put(shared.clone(), true);
    hub.publish_answers.push_back(Answer::Lost);
    drain(&mut hub, &mut time, &mut [&mut a]);
    assert!(matches!(a.store.rows["r"].credit, Some(Credit::Message(1))));
    let private = body(
        "r",
        rank(shared.rank(), Change::Person, time.clock, 8),
        "private",
        &[],
    );
    a.put(private.clone(), false);
    hub.restore_mailbox(old_mailbox);
    hub.restore_files(old_files);
    a.stop();
    drain(&mut hub, &mut time, &mut [&mut a, &mut b]);
    assert_ne!(open_head(&hub, &a.keys).1.line, old_line);
    assert!(a.has(&shared));
    assert!(b.has(&shared));
    assert_eq!(a.store.rows["r"].winner(), Some(&private));
    assert_eq!(b.store.rows["r"].winner(), Some(&shared));
}

#[test]
fn removal_scope_is_replaced_not_unioned_and_delete_is_final() {
    let mut hub = hub();
    let mut time = SimTime::seed(6);
    let t = time.clock;
    let mut a = Node::new("a", Keys::new([1]));
    let mut b = Node::new("b", Keys::new([1]));
    let first = Version::new(
        "r".into(),
        rank(Rank::default(), Change::Removal, t, 0),
        Content::Removed {
            computers: vec!["a".into()],
            extra: Map::new(),
        },
    )
    .unwrap();
    let second = Version::new(
        "r".into(),
        rank(first.rank(), Change::Removal, t, 0),
        Content::Removed {
            computers: vec!["b".into()],
            extra: Map::new(),
        },
    )
    .unwrap();
    a.put(first, true);
    b.put(second.clone(), true);
    drain(&mut hub, &mut time, &mut [&mut a, &mut b]);
    assert!(a.has(&second) && b.has(&second));
    let delete = Version::deleted("r".into());
    a.put(delete.clone(), true);
    b.put(
        body(
            "r",
            rank(second.rank(), Change::Person, t + 5_000, 0),
            "still live",
            &[],
        ),
        true,
    );
    drain(&mut hub, &mut time, &mut [&mut a, &mut b]);
    assert!(a.has(&delete) && b.has(&delete));
}

#[test]
fn a_reader_shared_by_copies_cannot_skip_a_contiguous_message() {
    let mut hub = hub();
    let mut time = SimTime::seed(10);
    let mut a = Node::new("same", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut a]);
    let x = body("x", Rank::default(), "first", &["y"]);
    let y = body("y", Rank::default(), "second", &[]);
    message(&mut hub, &a.keys, "x-1", &x);
    message(&mut hub, &a.keys, "y-2", &y);
    // Let another copy consume number 1 under this reader's name.
    assert_eq!(run(hub.next("same", 1, true)).unwrap().unwrap().number, 1);
    a.step(&mut hub, &mut time);
    assert!(a.has(&x));
    assert_eq!(a.store.state().unwrap().position.number, 1);
    drain(&mut hub, &mut time, &mut [&mut a]);
    assert!(a.has(&y));
}

#[test]
fn a_late_older_key_rewrites_the_same_head_without_other_traffic() {
    let mut hub = hub();
    let mut time = SimTime::seed(11);
    let r = body("r", Rank::default(), "late", &[]);
    let number = message(&mut hub, &Keys::new([2]), "late", &r);
    let digest = wire::digest(&hub.mailbox.messages[&number].bytes);
    let mut b = Node::new("b", Keys::new([3]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    let (old_file, _) = open_head(&hub, &b.keys);
    run(hub.purge_mailbox(number)).unwrap();
    b.keys.0.insert(2);
    drain(&mut hub, &mut time, &mut [&mut b]);
    let (new_file, new_head) = open_head(&hub, &b.keys);
    assert_ne!(old_file, new_file);
    assert!(b.has(&r));
    assert!(new_head.settled.contains(&digest));
    assert!(b.store.carried().unwrap().is_empty());
}

#[test]
fn checkpoint_from_the_fork_does_not_strand_the_original_edit() {
    for purge in [false, true] {
        let mut hub = hub();
        let mut time = SimTime::seed(12);
        let mut a = Node::new("a", Keys::new([1, 2]));
        let mut b = Node::new("b", Keys::new([1, 2]));
        drain(&mut hub, &mut time, &mut [&mut a, &mut b]);
        let cut = hub.mailbox.clone();
        let x = body("x", Rank::default(), "lost from hub", &[]);
        a.put(x.clone(), true);
        drain(&mut hub, &mut time, &mut [&mut a]);
        assert_eq!(a.store.state().unwrap().position.number, 1);
        hub.restore_mailbox(cut);
        let fork = body("y", Rank::default(), "new number 1", &[]);
        let at = message(&mut hub, &Keys::new([1]), "fork", &fork);
        // The new head is still on the same line: only A knew about X.
        drain(&mut hub, &mut time, &mut [&mut b]);
        let before = open_head(&hub, &a.keys).1;
        assert_eq!(before.at, at);
        if purge {
            run(hub.purge_mailbox(at)).unwrap();
        }
        a.stop();
        drain(&mut hub, &mut time, &mut [&mut a, &mut b]);
        assert!(a.has(&fork) && b.has(&x));
    }
}

#[test]
fn unreachable_part_is_recovered_from_previous_and_does_not_hide_links() {
    let mut hub = hub();
    let mut time = SimTime::seed(13);
    let mut a = Node::new("a", Keys::new([1]));
    let r = body("r", Rank::default(), "previous", &["unresolved"]);
    a.put(r.clone(), true);
    drain(&mut hub, &mut time, &mut [&mut a]);
    a.keys.0.insert(2);
    drain(&mut hub, &mut time, &mut [&mut a]);
    let (file, head) = open_head(&hub, &a.keys);
    assert!(head.previous.is_some());
    hub.files.parts.remove(&PartName {
        file: file.clone(),
        index: 0,
    });
    let mut b = Node::new("b", Keys::new([1, 2]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert!(b.has(&r));
    let (repaired, _) = open_head(&hub, &b.keys);
    assert_ne!(file, repaired);
}

#[test]
fn a_damaged_checkpoint_does_not_skip_its_surviving_mailbox_prefix() {
    let mut hub = hub();
    let mut time = SimTime::seed(29);
    let mut a = Node::new("a", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut a]);
    let x = body("x", Rank::default(), "only mailbox copy left", &["unknown"]);
    let number = message(&mut hub, &a.keys, "x-1", &x);
    a.keys.0.insert(2);
    drain(&mut hub, &mut time, &mut [&mut a]);
    let (damaged, head) = open_head(&hub, &a.keys);
    assert_eq!(head.at, number);
    assert!(head.previous.is_some());
    let mut b = Node::new("b", Keys::new([1, 2]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert_eq!(b.store.state().unwrap().position.number, number);
    assert_eq!(b.store.mailbox_log(number, 0, 0).unwrap().suffix_bytes, 0);
    hub.files.parts.remove(&PartName {
        file: damaged,
        index: 0,
    });
    b.engine.check_now();
    assert_eq!(b.step(&mut hub, &mut time), Activity::Progress);
    assert_eq!(b.store.state().unwrap().position.number, number - 1);
    assert_eq!(b.step(&mut hub, &mut time), Activity::Progress);
    assert_eq!(b.store.state().unwrap().position.number, number);
    assert_eq!(
        b.store.mailbox_log(number, 0, 0).unwrap().suffix_bytes,
        hub.mailbox.messages[&number].bytes.len()
    );
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert!(b.has(&x));
}

#[test]
fn a_repair_that_cannot_read_the_whole_parent_changes_line() {
    let mut hub = hub();
    let mut time = SimTime::seed(35);
    let mut a = Node::new("a", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut a]);
    let r = body("x", Rank::default(), "only A retains this", &[]);
    fixture_successor(&mut hub, "damaged", 1, vec![r.clone()]);
    drain(&mut hub, &mut time, &mut [&mut a]);
    let old_line = open_head(&hub, &a.keys).1.line;
    assert!(a.has(&r));
    hub.files.parts.remove(&PartName {
        file: "damaged".into(),
        index: 0,
    });
    let mut b = Node::new("b", Keys::new([1, 2]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert!(!b.has(&r));
    assert_ne!(open_head(&hub, &b.keys).1.line, old_line);
    drain(&mut hub, &mut time, &mut [&mut a, &mut b]);
    assert!(b.has(&r));
}

#[test]
fn hourly_check_detects_a_missing_part_even_if_the_file_was_already_merged() {
    let mut hub = hub();
    let mut time = SimTime::seed(36);
    let mut a = Node::new("a", Keys::new([1]));
    let r = body("x", Rank::default(), "merged", &[]);
    a.put(r.clone(), true);
    drain(&mut hub, &mut time, &mut [&mut a]);
    let (file, head) = open_head(&hub, &a.keys);
    hub.files.parts.remove(&PartName { file, index: 0 });
    time.clock += 60 * 60 * 1000;
    drain(&mut hub, &mut time, &mut [&mut a]);
    assert_ne!(open_head(&hub, &a.keys).1.line, head.line);
    let mut b = Node::new("b", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert!(b.has(&r));
}

#[test]
fn quota_cleanup_fences_orphans_but_keeps_current_parts() {
    let mut hub = hub();
    let mut time = SimTime::seed(14);
    let mut a = Node::new("a", Keys::new([1]));
    let r = body("r", Rank::default(), "keep current", &["target"]);
    a.put(r.clone(), true);
    drain(&mut hub, &mut time, &mut [&mut a]);
    let (old, _) = open_head(&hub, &a.keys);
    let orphan = PartName {
        file: "orphan".into(),
        index: 0,
    };
    run(hub.upload(&orphan, &vec![0; 1_800])).unwrap();
    hub.file_capacity = hub
        .files
        .parts
        .values()
        .map(|(_, bytes)| bytes.len())
        .sum::<usize>()
        + hub.files.head.as_ref().unwrap().bytes.len()
        + 8;
    let before = hub.files.head.as_ref().unwrap().number;
    a.keys.0.insert(2);
    drain(&mut hub, &mut time, &mut [&mut a]);
    let (_, head) = open_head(&hub, &a.keys);
    assert_eq!(head.previous.as_ref().unwrap().file, old);
    assert!(hub.files.head.as_ref().unwrap().number > before + 1);
    assert!(!hub.files.parts.contains_key(&orphan));
    assert!(hub.files.parts.contains_key(&PartName {
        file: old,
        index: 0
    }));
}

#[test]
fn three_interrupted_first_uploads_can_be_fenced_without_a_head() {
    let mut hub = hub();
    let mut time = SimTime::seed(30);
    let mut a = Node::new("a", Keys::new([1]));
    let noise: String = (0..4096)
        .map(|_| char::from(b' ' + time.draw(90) as u8))
        .collect();
    let row = body("x", Rank::default(), &noise, &["missing"]);
    a.put(row.clone(), true);
    for _ in 0..3 {
        // The publish boundary after an uploaded part but before any head
        // is the persistent image of a stopped first writer.
        let file = FileRef {
            file: format!("{:032x}", time.random()),
            parts: 1,
        };
        let part = Part {
            versions: vec![row.clone()],
            carried: Vec::new(),
        };
        let bytes = run(wire::encode_part(&a.keys, 1, &file.file, 0, &part)).unwrap();
        assert!(matches!(
            run(hub.upload(
                &PartName {
                    file: file.file,
                    index: 0
                },
                &bytes
            )),
            Ok(Published::Accepted(_))
        ));
    }
    assert!(hub.files.head.is_none());
    assert_eq!(hub.files.parts.len(), 3);
    hub.file_capacity = hub
        .files
        .parts
        .values()
        .map(|(_, bytes)| bytes.len())
        .sum::<usize>()
        + 800;
    // Keep an actual mailbox message during the empty fencing write.
    let mailbox_row = body("m", Rank::default(), "not covered by the fence", &[]);
    let number = message(&mut hub, &a.keys, "mail", &mailbox_row);
    drain(&mut hub, &mut time, &mut [&mut a]);
    let heads = hub
        .accepted
        .iter()
        .filter_map(|event| match event {
            super::memory_hub::Accepted::Head(stored) => {
                Some(run(wire::open_head(&a.keys, &stored.bytes)).unwrap().1)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(heads.len(), 2);
    assert_eq!(
        (heads[0].parts, heads[0].rows, heads[0].at),
        (0, 0, number - 1)
    );
    assert_eq!((heads[1].rows, heads[1].at), (2, number));
    assert!(hub.mailbox.messages.contains_key(&number));
    assert_eq!(hub.files.parts.len(), 1);
    let mut b = Node::new("b", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert!(b.has(&row) && b.has(&mailbox_row));
}

#[test]
fn six_racing_parts_can_land_after_a_space_read_and_leave_room_for_the_head() {
    fn races(hub: &mut MemoryHub) {
        for index in 0..6 {
            let name = PartName {
                file: format!("racing-{index}"),
                index: 0,
            };
            assert!(matches!(
                run(hub.upload(&name, &[0; 256])),
                Ok(Published::Accepted(_))
            ));
        }
    }

    let mut hub = MemoryHub::new(1, 80_000, 64 * 1024);
    let orphan = PartName {
        file: "old-orphan".into(),
        index: 0,
    };
    let reserve = hub.file_capacity / 32;
    let bytes = vec![0; hub.file_capacity - reserve];
    assert!(matches!(
        run(hub.upload(&orphan, &bytes)),
        Ok(Published::Accepted(_))
    ));
    hub.after_file_space = Some(races);
    let mut time = SimTime::seed(34);
    let mut a = Node::new("a", Keys::new([1]));
    let row = body(
        "x",
        Rank::default(),
        "part fits in the scaled reservation",
        &[],
    );
    a.put(row.clone(), true);
    drain(&mut hub, &mut time, &mut [&mut a]);
    assert_eq!(open_head(&hub, &a.keys).1.rows, 1);
    assert_eq!(hub.files.parts.len(), 1);
    assert!(hub.files.head.as_ref().unwrap().number > 7);
    assert!(a.has(&row));
}

#[test]
fn a_stop_after_each_hub_call_still_bootstraps_a_file_only_row() {
    for boundary in 1..=28 {
        let mut hub = hub();
        let mut time = SimTime::seed(15);
        let mut a = Node::new("a", Keys::new([1]));
        let r = body("r", Rank::default(), "recoverable", &["not here"]);
        a.put(r.clone(), true);
        hub.pause_after = Some(boundary);
        drain(&mut hub, &mut time, &mut [&mut a]);
        let mut b = Node::new("b", Keys::new([1]));
        drain(&mut hub, &mut time, &mut [&mut b]);
        assert!(b.has(&r), "stop after operation {boundary}");
    }
}

fn restored_branch() -> (
    MemoryHub,
    super::memory_hub::MailboxImage,
    super::memory_hub::FileImage,
    Keys,
) {
    let mut hub = hub();
    let mut time = SimTime::seed(16);
    let keys = Keys::new([1]);
    let mut a = Node::new("a", keys.clone());
    drain(&mut hub, &mut time, &mut [&mut a]);
    let empty = hub.mailbox.clone();
    let files = hub.files.clone();
    message(
        &mut hub,
        &keys,
        "x-1",
        &body("x", Rank::default(), "only in backup", &[]),
    );
    let saved = hub.mailbox.clone();
    hub.restore_mailbox(empty);
    message(
        &mut hub,
        &keys,
        "y-1",
        &body("y", Rank::default(), "other branch", &[]),
    );
    (hub, saved, files, keys)
}

#[test]
fn expired_session_purge_cannot_erase_the_only_restored_copy() {
    let (mut hub, mailbox, files, keys) = restored_branch();
    let mut writer = Node::new("writer", Keys::new([1, 2]));
    drain(&mut hub, &mut SimTime::seed(17), &mut [&mut writer]);
    let (_, head) = open_head(&hub, &writer.keys);
    assert_eq!((head.at, head.at_id.as_deref()), (1, Some("y-1")));
    let stopped = run(hub.connect()).unwrap();
    hub.restore_mailbox(mailbox);
    hub.restore_files(files);
    assert_eq!(
        run(hub.session(stopped).purge_mailbox(head.at)),
        Err(Unavailable::SessionOver)
    );
    let raw = run(hub.message(1)).unwrap().unwrap();
    assert_eq!(raw.id, "x-1");
    assert!(run(wire::open_message(&keys, &raw.bytes)).is_ok());
}

#[test]
fn expired_session_cas_cannot_reuse_a_restored_head_number() {
    let (mut hub, mailbox, files, keys) = restored_branch();
    let expected = hub.files.head.as_ref().map(|head| head.number);
    let (_, mut head) = open_head(&hub, &keys);
    head.at = 1;
    head.at_id = Some("y-1".into());
    head.parts = 1;
    head.rows = 1;
    let file = FileRef {
        file: "stalled-upload".into(),
        parts: 1,
    };
    let y = body("y", Rank::default(), "other branch", &[]);
    let part = run(wire::encode_part(
        &keys,
        1,
        &file.file,
        0,
        &Part {
            versions: vec![y],
            carried: Vec::new(),
        },
    ))
    .unwrap();
    run(hub.upload(
        &PartName {
            file: file.file.clone(),
            index: 0,
        },
        &part,
    ))
    .unwrap();
    let new_head = run(wire::encode_head(&keys, 1, &file.file, &head)).unwrap();
    let stopped = run(hub.connect()).unwrap();
    hub.restore_mailbox(mailbox);
    hub.restore_files(files);
    assert_eq!(expected, hub.files.head.as_ref().map(|head| head.number));
    assert_eq!(
        run(hub.session(stopped).replace_head(expected, &new_head)),
        Err(Unavailable::SessionOver)
    );
    assert_ne!(open_head(&hub, &keys).0, file.file);
    assert_eq!(hub.mailbox.messages[&1].id, "x-1");
}

#[test]
fn a_full_set_larger_than_one_session_resumes_from_its_proved_parts() {
    let (mut hub, keys, mut time, file, _) = short_session_file();
    let mut reader = Node::new("reader", keys);
    for index in 0..file.parts {
        // A new connection and runner have only the already committed store.
        // No real time passes, and no session serves more than one file part.
        hub.part_read_budget = Some(1);
        reader.stop();
        let activity = reader.step(&mut hub, &mut time);
        assert_eq!(
            activity,
            Activity::Progress,
            "accepted part {index} should reset a retry pause"
        );
        let credited = reader
            .store
            .rows
            .values()
            .filter(|row| {
                matches!(
                    &row.credit, Some(Credit::File(id)) if id == &file.file,
                )
            })
            .count();
        assert_eq!(
            credited,
            index as usize + 1,
            "only the parts this computer opened can credit a row"
        );
    }
    let state = reader.store.state().unwrap();
    assert_eq!(state.merged, Some(file));
    assert_eq!(state.merging, None);
}

#[test]
fn a_replaced_head_cannot_reuse_the_progress_of_its_old_bytes() {
    let (mut hub, keys, mut time, file, mut head) = short_session_file();
    let mut reader = Node::new("reader", keys.clone());
    hub.part_read_budget = Some(1);
    assert_eq!(reader.step(&mut hub, &mut time), Activity::Progress);
    assert!(reader.store.rows.contains_key("row-0"));
    assert!(!reader.store.rows.contains_key("row-1"));

    // A restore can reuse the stream sequence and file name. The later
    // authenticated head is not evidence that we finished part zero of it.
    head.written_at += 1;
    hub.files.head.as_mut().unwrap().bytes =
        run(wire::encode_head(&keys, 1, &file.file, &head)).unwrap();
    hub.part_read_budget = Some(1);
    reader.stop();
    assert_eq!(reader.step(&mut hub, &mut time), Activity::Progress);
    assert!(
        !reader.store.rows.contains_key("row-1"),
        "the session must reread the first part after a different head"
    );
}

fn short_session_file() -> (MemoryHub, Keys, SimTime, FileRef, wire::Head) {
    let mut hub = hub();
    let keys = Keys::new([1]);
    let mut time = SimTime::seed(617);
    let mut source = Node::new("writer", keys.clone());
    drain(&mut hub, &mut time, &mut [&mut source]);
    let (_, mut head) = open_head(&hub, &keys);
    let file = FileRef {
        file: "many-short-sessions".into(),
        parts: 4,
    };
    head.parts = file.parts;
    head.rows = u64::from(file.parts);
    let expected = hub.files.head.as_ref().map(|head| head.number);
    for index in 0..file.parts {
        let version = body(
            &format!("row-{index}"),
            Rank::default(),
            "part from hub",
            &[],
        );
        let part = run(wire::encode_part(
            &keys,
            1,
            &file.file,
            index,
            &Part {
                versions: vec![version],
                carried: Vec::new(),
            },
        ))
        .unwrap();
        assert!(matches!(
            run(hub.upload(
                &PartName {
                    file: file.file.clone(),
                    index
                },
                &part
            ))
            .unwrap(),
            Published::Accepted(_)
        ));
    }
    let encoded = run(wire::encode_head(&keys, 1, &file.file, &head)).unwrap();
    assert!(matches!(
        run(hub.replace_head(expected, &encoded)).unwrap(),
        Published::Accepted(_)
    ));
    (hub, keys, time, file, head)
}

#[test]
fn inaccessible_head_stays_unmerged_and_can_be_read_on_key_arrival() {
    let mut hub = hub();
    let mut time = SimTime::seed(18);
    let mut a = Node::new("a", Keys::new([1]));
    let r = body("r", Rank::default(), "under key one", &["pending"]);
    a.put(r.clone(), true);
    drain(&mut hub, &mut time, &mut [&mut a]);
    let (old_file, _) = open_head(&hub, &a.keys);
    let mut b = Node::new("b", Keys::new([2]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert!(b.store.state().unwrap().merged.is_none());
    time.clock += 24 * 60 * 60 * 1000;
    assert!(
        health(&mut b.store, time.clock)
            .unwrap()
            .old_inaccessible_head
    );
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert_eq!(open_head(&hub, &a.keys).0, old_file);
    b.keys.0.insert(1);
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert!(b.has(&r));
    assert!(
        !health(&mut b.store, time.clock)
            .unwrap()
            .old_inaccessible_head
    );
    assert_ne!(open_head(&hub, &b.keys).0, old_file);
}

#[test]
fn an_opaque_head_is_given_up_only_after_thirty_days() {
    let mut hub = hub();
    let mut time = SimTime::seed(32);
    let mut a = Node::new("a", Keys::new([1]));
    a.put(
        body(
            "old",
            Rank::default(),
            "unavailable until the key returns",
            &[],
        ),
        true,
    );
    drain(&mut hub, &mut time, &mut [&mut a]);
    let (old_file, old_head) = open_head(&hub, &a.keys);

    let mut b = Node::new("b", Keys::new([2]));
    let x = body("x", Rank::default(), "new, locally readable", &[]);
    b.put(x.clone(), true);
    drain(&mut hub, &mut time, &mut [&mut b]);
    time.clock += 29 * 24 * 60 * 60 * 1000;
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert_eq!(open_head(&hub, &a.keys).0, old_file);
    time.clock += 24 * 60 * 60 * 1000;
    drain(&mut hub, &mut time, &mut [&mut b]);
    let head = open_head(&hub, &b.keys).1;
    assert_ne!(head.line, old_head.line);
    assert!(head.chain.is_empty());
    let mut c = Node::new("c", Keys::new([2]));
    drain(&mut hub, &mut time, &mut [&mut c]);
    assert!(c.has(&x));
}

#[test]
fn cleanup_never_collects_an_upload_started_while_the_head_answer_is_late() {
    fn start_successor(hub: &mut MemoryHub) {
        let name = PartName {
            file: "successor".into(),
            index: 0,
        };
        assert!(matches!(
            run(hub.upload(&name, b"upload started")),
            Ok(Published::Accepted(_))
        ));
    }

    let mut hub = hub();
    let mut time = SimTime::seed(19);
    let mut a = Node::new("a", Keys::new([1]));
    let r = body("r", Rank::default(), "part", &[]);
    a.put(r, true);
    hub.after_head = Some(start_successor);
    drain(&mut hub, &mut time, &mut [&mut a]);
    assert!(hub.files.parts.contains_key(&PartName {
        file: "successor".into(),
        index: 0
    }));
}

#[test]
fn missing_a_settlement_receipt_can_recarry_once_and_then_rest() {
    let mut hub = hub();
    let mut time = SimTime::seed(20);
    let r = body("r", Rank::default(), "carried once more", &[]);
    let number = message(&mut hub, &Keys::new([2]), "original", &r);
    let digest = wire::digest(&hub.mailbox.messages[&number].bytes);
    let mut b = Node::new("b", Keys::new([3]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    run(hub.purge_mailbox(number)).unwrap();
    let mut c = Node::new("c", Keys::new([2, 3]));
    drain(&mut hub, &mut time, &mut [&mut c]);
    let (parent, mut head) = open_head(&hub, &c.keys);
    assert!(head.settled.contains(&digest));

    // Model B sleeping past enough writing to push its receipt out of the
    // bounded list. X is already durably stored as a version in this successor.
    let file = FileRef {
        file: "newer-receipts".into(),
        parts: 1,
    };
    head.previous = Some(FileRef {
        file: parent,
        parts: head.parts,
    });
    head.parts = 1;
    head.settled = (0..1_000).map(|id| format!("newer-{id}")).collect();
    let part = Part {
        versions: vec![r.clone()],
        carried: Vec::new(),
    };
    let bytes = run(wire::encode_part(&c.keys, 3, &file.file, 0, &part)).unwrap();
    run(hub.upload(
        &PartName {
            file: file.file.clone(),
            index: 0,
        },
        &bytes,
    ))
    .unwrap();
    let bytes = run(wire::encode_head(&c.keys, 3, &file.file, &head)).unwrap();
    let expected = hub.files.head.as_ref().map(|head| head.number);
    run(hub.replace_head(expected, &bytes)).unwrap();

    drain(&mut hub, &mut time, &mut [&mut b]);
    assert!(hub
        .mailbox
        .messages
        .values()
        .any(|message| wire::digest(&message.bytes) == digest));
    assert!(!open_head(&hub, &c.keys).1.settled.contains(&digest));
    c.engine.check_now();
    c.step(&mut hub, &mut time);
    c.step(&mut hub, &mut time);
    assert!(c.store.opened(&digest).unwrap());
    // The ordinary mailbox can now carry it for as long as needed. A writer
    // sealing under a newer key checkpoints the decoded body and receipt.
    let spare = body(
        "new-row",
        Rank::default(),
        "an older key triggers rotation",
        &[],
    );
    c.keys.0.insert(4);
    message(&mut hub, &Keys::new([4]), "rotation-trigger", &spare);
    b.keys.0.insert(4);
    drain(&mut hub, &mut time, &mut [&mut c, &mut b]);
    let (settled, head) = open_head(&hub, &c.keys);
    assert_ne!(settled, file.file);
    assert!(head.settled.contains(&digest));
    assert!(b.has(&r));
    assert!(b.store.carried().unwrap().is_empty());
    drain(&mut hub, &mut time, &mut [&mut c, &mut b]);
    assert_eq!(open_head(&hub, &c.keys).0, settled);
}

#[test]
fn opening_a_local_carried_copy_after_restore_does_not_invent_credit() {
    let mut hub = hub();
    let mut time = SimTime::seed(21);
    let mut a = Node::new("a", Keys::new([3]));
    drain(&mut hub, &mut time, &mut [&mut a]);
    let older_box = hub.mailbox.clone();
    let r = body(
        "r",
        Rank::default(),
        "only local ciphertext after restore",
        &[],
    );
    message(&mut hub, &Keys::new([2]), "opaque", &r);
    a.step(&mut hub, &mut time);
    assert_eq!(a.store.carried().unwrap().len(), 1);
    hub.restore_mailbox(older_box);
    let fork = body("fork", Rank::default(), "same number", &[]);
    let at = message(&mut hub, &Keys::new([1]), "fork", &fork);
    let mut b = Node::new("b", Keys::new([1, 3]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert_eq!(open_head(&hub, &b.keys).1.at, at);
    run(hub.purge_mailbox(at)).unwrap();
    a.keys.0.insert(2);
    drain(&mut hub, &mut time, &mut [&mut a, &mut b]);
    assert!(a.has(&r) && b.has(&r));
}

pub(super) fn fixture_successor(
    hub: &mut MemoryHub,
    file: &str,
    epoch: u64,
    versions: Vec<Version>,
) {
    let keys = Keys::new([1, 2, 3]);
    let (parent, mut head) = open_head(hub, &keys);
    head.chain.insert(0, parent.clone());
    head.chain.truncate(64);
    head.previous = Some(FileRef {
        file: parent,
        parts: head.parts,
    });
    head.rows = versions.len() as u64;
    head.parts = u32::from(!versions.is_empty());
    if head.parts != 0 {
        let file_ref = FileRef {
            file: file.into(),
            parts: 1,
        };
        let part = Part {
            versions,
            carried: Vec::new(),
        };
        let bytes = run(wire::encode_part(&keys, epoch, &file_ref.file, 0, &part)).unwrap();
        assert!(matches!(
            run(hub.upload(
                &PartName {
                    file: file.into(),
                    index: 0
                },
                &bytes
            )),
            Ok(Published::Accepted(_))
        ));
    }
    let bytes = run(wire::encode_head(&keys, epoch, file, &head)).unwrap();
    let expected = hub.files.head.as_ref().map(|head| head.number);
    assert!(matches!(
        run(hub.replace_head(expected, &bytes)),
        Ok(Published::Accepted(_))
    ));
}

#[test]
fn opaque_head_at_unchanged_position_cannot_hide_a_restored_fork() {
    for advance in [false, true] {
        let mut hub = hub();
        let mut time = SimTime::seed(22);
        let mut c = Node::new("c", Keys::new([2]));
        drain(&mut hub, &mut time, &mut [&mut c]);
        let original = open_head(&hub, &c.keys).1;
        let mailbox = hub.mailbox.clone();
        let files = hub.files.clone();
        let x = body("x", Rank::default(), "previous branch only", &[]);
        fixture_successor(&mut hub, "file-on-former-branch", 3, vec![x.clone()]);
        let mut b = Node::new("b", Keys::new([3]));
        drain(&mut hub, &mut time, &mut [&mut b]);
        assert!(b.has(&x));
        assert!(matches!(b.store.rows["x"].credit, Some(Credit::File(_))));
        assert_eq!(b.store.state().unwrap().position.number, 0);

        hub.restore_mailbox(mailbox);
        hub.restore_files(files);
        if advance {
            fixture_successor(&mut hub, "new-branch-child", 2, Vec::new());
            fixture_successor(&mut hub, "new-branch-grandchild", 2, Vec::new());
        }
        let (_, new) = open_head(&hub, &c.keys);
        assert_eq!(
            (&new.line, new.created, new.at),
            (&original.line, original.created, original.at)
        );
        drain(&mut hub, &mut time, &mut [&mut b]);
        assert!(
            hub.mailbox.messages.values().any(|message| {
                run(wire::open_message(&b.keys, &message.bytes))
                    .is_ok_and(|versions| versions.contains(&x))
            }),
            "advanced restored branch: {advance}"
        );
        c.keys.0.insert(3);
        drain(&mut hub, &mut time, &mut [&mut c, &mut b]);
        assert!(c.has(&x));
    }
}

#[test]
fn ordinary_opaque_successors_keep_credits_without_resending() {
    let mut hub = hub();
    let mut time = SimTime::seed(23);
    let mut a = Node::new("a", Keys::new([1]));
    let x = body("x", Rank::default(), "covered", &[]);
    a.put(x.clone(), true);
    drain(&mut hub, &mut time, &mut [&mut a]);
    let old_credit = a.store.rows["x"].credit.clone();
    for next in 0..15 {
        fixture_successor(&mut hub, &format!("opaque-{next}"), 2, vec![x.clone()]);
        drain(&mut hub, &mut time, &mut [&mut a]);
        assert_eq!(a.store.rows["x"].credit, old_credit);
        assert!(hub.mailbox.messages.is_empty());
    }
}

/// A computer that has read `rows` from the mailbox, and seen a full set it
/// has no key for. Then only the full-set stream is put back to the image
/// from before both. Also returns the mailbox without the last row.
fn put_back_below_the_mailbox(
    rows: &[Version],
    time: &mut SimTime,
) -> (MemoryHub, Node, MailboxImage) {
    let mut hub = MemoryHub::new(1, 8_000_000, 8_000_000);
    let mut a = Node::new("a", Keys::new([1]));
    drain(&mut hub, time, &mut [&mut a]);
    let files = hub.files.clone();
    let (last, earlier) = rows.split_last().unwrap();
    for row in earlier {
        a.put(row.clone(), true);
    }
    drain(&mut hub, time, &mut [&mut a]);
    let mailbox = hub.mailbox.clone();
    a.put(last.clone(), true);
    drain(&mut hub, time, &mut [&mut a]);
    fixture_successor(&mut hub, "without-a-key-here", 2, Vec::new());
    drain(&mut hub, time, &mut [&mut a]);
    assert!(a
        .store
        .rows
        .values()
        .all(|row| matches!(row.credit, Some(Credit::Message(_)))));
    hub.restore_files(files);
    (hub, a, mailbox)
}

fn step_until(
    hub: &mut MemoryHub,
    node: &mut Node,
    time: &mut SimTime,
    position: impl Fn(u64) -> bool,
) {
    for _ in 0..50 {
        if position(node.store.state().unwrap().position.number) {
            return;
        }
        node.step(hub, time);
    }
    panic!("the reader never got to that position");
}

#[test]
fn a_mailbox_put_back_while_it_is_reread_cannot_keep_the_credit_of_a_lost_message() {
    let mut time = SimTime::seed(33);
    let first = body("first", Rank::default(), "still in the mailbox", &[]);
    let edit = body("edit", Rank::default(), "only in the lost message", &[]);
    let (mut hub, mut a, mailbox) = put_back_below_the_mailbox(&[first, edit.clone()], &mut time);
    // Its position is a message that the older mailbox has, too. Nothing but
    // the missing credit can show that the one after it is gone.
    step_until(&mut hub, &mut a, &mut time, |number| number == 1);
    hub.restore_mailbox(mailbox);
    drain(&mut hub, &mut time, &mut [&mut a]);
    assert!(hub.mailbox.messages.values().any(|message| {
        run(wire::open_message(&a.keys, &message.bytes))
            .is_ok_and(|versions| versions.contains(&edit))
    }));
}

#[test]
fn rereading_an_intact_mailbox_sends_nothing_again() {
    let mut time = SimTime::seed(34);
    let rows: Vec<_> = (0..1_000)
        .map(|n| body(&format!("row-{n:04}"), Rank::default(), "sent once", &[]))
        .collect();
    let (mut hub, mut a, _) = put_back_below_the_mailbox(&rows, &mut time);
    let accepted = hub.accepted.len();
    assert!(hub.mailbox.messages.len() > 3);

    // It went back, and no row counts as sent until it is read again.
    step_until(&mut hub, &mut a, &mut time, |number| number == 0);
    assert_eq!(a.store.pending(rows.len()).unwrap().len(), rows.len());
    // A new start in the middle must not send the rest either.
    step_until(&mut hub, &mut a, &mut time, |number| number == 2);
    assert!(a.store.has_pending().unwrap());
    a.stop();
    drain(&mut hub, &mut time, &mut [&mut a]);
    assert!(!a.store.has_pending().unwrap());
    assert_eq!(hub.accepted.len(), accepted);
}

#[test]
fn a_partial_file_merge_cannot_leave_unwitnessed_credit_on_an_opaque_fork() {
    let mut hub = hub();
    let mut time = SimTime::seed(31);
    let mut a = Node::new("a", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut a]);
    let parent = hub.files.clone();
    let x = body("x", Rank::default(), "partly merged", &["pending"]);
    fixture_successor(&mut hub, "partly-merged-file", 1, vec![x.clone()]);
    a.store.interrupt_after = Some(2);
    a.engine.check_now();
    assert_eq!(a.step(&mut hub, &mut time), Activity::Retry);
    assert!(a.has(&x));
    assert!(a.store.state().unwrap().merging.is_some());

    hub.restore_files(parent);
    fixture_successor(
        &mut hub,
        "opaque-from-last-complete-ancestor",
        2,
        Vec::new(),
    );
    drain(&mut hub, &mut time, &mut [&mut a]);
    let mut b = Node::new("b", Keys::new([1, 2]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert!(b.has(&x));
}

#[test]
fn a_new_mailbox_revokes_a_zero_cursor_credit_even_with_an_opaque_head() {
    let mut hub = hub();
    let mut time = SimTime::seed(24);
    let mut a = Node::new("a", Keys::new([1]));
    let x = body("x", Rank::default(), "only old-key store", &[]);
    a.put(x.clone(), true);
    drain(&mut hub, &mut time, &mut [&mut a]);
    assert!(matches!(a.store.rows["x"].credit, Some(Credit::File(_))));
    assert_eq!(a.store.state().unwrap().position.number, 0);
    let empty = MemoryHub::new(77, hub.box_capacity, hub.file_capacity);
    hub.restore_mailbox(empty.mailbox);
    hub.restore_files(empty.files);
    let mut b = Node::new("b", Keys::new([1, 2]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    drain(&mut hub, &mut time, &mut [&mut a, &mut b]);
    assert!(b.has(&x));
}

#[test]
fn clear_head_numbers_and_ancestry_are_authenticated() {
    let mut hub = hub();
    let mut time = SimTime::seed(25);
    let mut a = Node::new("a", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut a]);
    fixture_successor(&mut hub, "opaque", 2, Vec::new());
    let mut bytes = hub.files.head.unwrap().bytes;
    let numbers = wire::header(&bytes).unwrap().head_numbers().unwrap();
    assert_eq!(numbers.at, 0);
    assert_eq!(numbers.chain.len(), 1);
    assert_eq!(
        run(wire::open_head(&a.keys, &bytes)),
        Err(wire::Error::MissingKey)
    );
    let at = bytes
        .windows(6)
        .position(|bytes| bytes == b"\"at\":0")
        .unwrap();
    bytes[at + 5] = b'1';
    assert_eq!(
        run(wire::open_head(&Keys::new([2]), &bytes)),
        Err(wire::Error::Broken)
    );
}

#[test]
fn a_reopened_session_does_not_repeat_the_old_mailbox_witness() {
    fn publish_first(hub: &mut MemoryHub) {
        message(
            hub,
            &Keys::new([1]),
            "x",
            &body("x", Rank::default(), "forked away", &[]),
        );
    }

    let mut hub = hub();
    let mut time = SimTime::seed(26);
    let mut c = Node::new("c", Keys::new([1]));
    let mut a = Node::new("a", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut c, &mut a]);
    let backup = hub.mailbox.clone();
    let y = body("y", Rank::default(), "retried", &[]);
    c.put(y.clone(), true);
    hub.before_publish = Some(publish_first);
    hub.publish_answers.push_back(Answer::Lost);
    assert_eq!(c.step(&mut hub, &mut time), Activity::Retry);
    assert_eq!(c.store.state().unwrap().position.number, 0);
    let witness = hub.mailbox.messages[&2].id.clone();
    drain(&mut hub, &mut time, &mut [&mut a]);
    let x = a.store.rows["x"].shared.clone().unwrap();
    assert_eq!(a.store.state().unwrap().position.id, Some(witness.clone()));

    hub.restore_mailbox(backup);
    message(
        &mut hub,
        &c.keys,
        "z",
        &body("z", Rank::default(), "replacement", &[]),
    );
    drain(&mut hub, &mut time, &mut [&mut c]);
    assert_ne!(hub.mailbox.messages[&2].id, witness);
    drain(&mut hub, &mut time, &mut [&mut a, &mut c]);
    assert!(a.has(&y) && c.has(&x));
}

#[test]
fn an_opaque_reader_forwards_its_only_copy_after_the_hub_is_restored() {
    let mut hub = hub();
    let mut time = SimTime::seed(27);
    let mut b = Node::new("b", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    let mailbox = hub.mailbox.clone();
    let files = hub.files.clone();
    let x = Version::deleted("x".into());
    let number = message(&mut hub, &Keys::new([2]), "first-attempt", &x);
    let bytes = hub.mailbox.messages[&number].bytes.clone();
    b.step(&mut hub, &mut time);
    assert_eq!(b.store.carried().unwrap()[0].message.bytes, bytes);
    hub.restore_mailbox(mailbox);
    hub.restore_files(files);
    fixture_successor(&mut hub, "new-key", 2, Vec::new());

    drain(&mut hub, &mut time, &mut [&mut b]);
    let forwarded = hub.mailbox.messages.values().next().unwrap();
    assert_ne!(forwarded.id, "first-attempt");
    assert_eq!(forwarded.bytes, bytes);
    let mut c = Node::new("c", Keys::new([1, 2]));
    drain(&mut hub, &mut time, &mut [&mut c]);
    assert!(c.has(&x));
}

#[test]
fn a_broken_copy_cannot_settle_the_good_content_with_the_same_publication_id() {
    let mut hub = hub();
    let mut time = SimTime::seed(28);
    let mut a = Node::new("a", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut a]);
    let mailbox = hub.mailbox.clone();
    let files = hub.files.clone();
    let x = body("x", Rank::default(), "intact sealed body", &[]);
    let number = message(&mut hub, &Keys::new([2]), "old-id", &x);
    let original = hub.mailbox.messages[&number].bytes.clone();
    a.step(&mut hub, &mut time);
    assert_eq!(a.store.carried().unwrap()[0].message.bytes, original);

    hub.restore_mailbox(mailbox);
    hub.restore_files(files);
    let mut damaged = original.clone();
    *damaged.last_mut().unwrap() ^= 1;
    assert_eq!(
        run(hub.publish("fixture", "old-id", &damaged)),
        Ok(Published::Accepted(1))
    );
    let mut writer = Node::new("writer", Keys::new([1, 2]));
    drain(&mut hub, &mut time, &mut [&mut writer]);
    let (_, head) = open_head(&hub, &writer.keys);
    assert!(
        health(&mut writer.store, time.clock)
            .unwrap()
            .broken_message
    );
    assert!(head.settled.contains(&wire::digest(&damaged)));
    assert!(!head.settled.contains(&wire::digest(&original)));
    run(hub.purge_mailbox(head.at)).unwrap();
    a.keys.0.insert(2);
    drain(&mut hub, &mut time, &mut [&mut a, &mut writer]);
    assert!(writer.has(&x));
}
