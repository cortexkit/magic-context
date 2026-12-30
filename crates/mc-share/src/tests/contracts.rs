use super::{
    courses::{body, drain, entropy, fixture_successor, hub, message, open_head, Node},
    memory_hub::MemoryHub,
    run, Keys, SimTime,
};
use crate::{
    hub::{PartName, Published, Session},
    store::{Credit, MemoryStore, ReadEntry, RememberedMessage, Store, Update},
    wire::{self, Carried, FileRef},
    Activity, Change, Lease, Rank, Runtime,
};

fn future_form(bytes: &mut [u8]) {
    let offset = bytes
        .windows(5)
        .position(|bytes| bytes == b"\"v\":1")
        .unwrap();
    bytes[offset + 4] = b'2';
}

#[test]
fn ranks_sort_bytewise_without_signed_integer_columns() {
    let mut time = SimTime::seed(43);
    let mut ranks = vec![Rank::default(), Rank::DELETED];
    for index in 0..128 {
        let bytes = std::array::from_fn(|_| time.draw(256) as u8);
        let mut rank = Rank::from_sortable(bytes);
        assert_eq!(rank.to_sortable(), bytes);
        for component in 0..8 {
            let mut prefix = rank.to_sortable();
            prefix[component * 8..].fill(0);
            prefix[component * 8] = if index % 2 == 0 { 0x7f } else { 0x80 };
            rank = Rank::from_sortable(prefix);
            ranks.push(rank);
        }
    }
    let mut bytes: Vec<_> = ranks.iter().copied().map(Rank::to_sortable).collect();
    ranks.sort_unstable();
    bytes.sort_unstable();
    assert_eq!(
        bytes
            .into_iter()
            .map(Rank::from_sortable)
            .collect::<Vec<_>>(),
        ranks
    );
    assert_eq!(Rank::DELETED.to_sortable(), [0xff; 64]);
    for change in [
        Change::Person,
        Change::Agent,
        Change::Removal,
        Change::Move,
        Change::Nightly {
            at_move: u64::MAX,
            lease: Lease::default(),
        },
        Change::Automatic,
    ] {
        assert_eq!(
            Rank::DELETED.advance(change, time.clock, entropy(time.random())),
            None
        );
    }
}

#[test]
fn newer_head_is_not_given_up_and_newer_mail_is_not_broken() {
    let mut hub = hub();
    let mut time = SimTime::seed(44);
    let mut writer = Node::new("writer", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut writer]);
    let mut future = run(wire::encode_message(
        &writer.keys,
        1,
        &[body("x", Rank::default(), "future", &[])],
    ))
    .unwrap();
    future_form(&mut future);
    assert!(matches!(
        run(hub.publish("fixture", "future", &future)),
        Ok(Published::Accepted(_))
    ));
    writer.keys.0.insert(2);
    drain(&mut hub, &mut time, &mut [&mut writer]);
    let (file, head) = open_head(&hub, &writer.keys);
    let name = PartName {
        file: file.clone(),
        index: 0,
    };
    let bytes = &hub.files.parts[&name].1;
    let part = run(wire::open_part(
        &writer.keys,
        &FileRef {
            file,
            parts: head.parts,
        },
        0,
        bytes,
    ))
    .unwrap();
    assert_eq!(part.carried[0].bytes, future);
    assert!(!writer.store.state().unwrap().broken_message);
    future_form(&mut hub.files.head.as_mut().unwrap().bytes);
    let expected = hub.files.head.clone();
    let mut reader = Node::new("reader", Keys::new([1, 2]));
    drain(&mut hub, &mut time, &mut [&mut reader]);
    time.clock += 45 * 24 * 60 * 60 * 1000;
    drain(&mut hub, &mut time, &mut [&mut reader]);
    assert_eq!(hub.files.head, expected);
    assert!(reader.store.state().unwrap().merged.is_none());
}

#[test]
fn head_capacity_includes_maximal_ancestry_and_random_receipts() {
    let mut hub = hub();
    let mut time = SimTime::seed(45);
    let mut a = Node::new("a", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut a]);
    let (_, mut head) = open_head(&hub, &a.keys);
    head.chain = (0..64).map(|_| format!("{:032x}", time.random())).collect();
    head.settled = (0..1000)
        .map(|_| wire::digest(&time.random().to_be_bytes()))
        .collect();
    head.parts = u32::MAX;
    head.rows = u64::MAX;
    let file = format!("{:032x}", time.random());
    let bytes = run(wire::encode_head(&a.keys, 1, &file, &head)).unwrap();
    assert!(
        bytes.len() < wire::HEAD_RESERVE,
        "sealed head needs {} bytes",
        bytes.len()
    );
    assert_eq!(run(wire::open_head(&a.keys, &bytes)).unwrap(), (file, head));
}

#[test]
fn health_is_counted_without_opening_and_over_limit_blocks_a_full_set() {
    let mut hub = hub();
    let mut time = SimTime::seed(46);
    let mut a = Node::new("a", Keys::new([1]));
    a.put(body("private", Rank::default(), "local", &[]), false);
    let mut bytes = run(wire::encode_message(&Keys::new([2]), 2, &[])).unwrap();
    bytes.resize(wire::MAX_MESSAGE, 0);
    for n in 0..41 {
        *bytes.last_mut().unwrap() = n;
        a.store
            .apply(Update::Merge {
                source: None,
                versions: Vec::new(),
                carried: vec![RememberedMessage {
                    message: Carried {
                        number: u64::from(n),
                        id: n.to_string(),
                        since: time.clock,
                        bytes: bytes.clone(),
                        extra: Default::default(),
                    },
                    source: None,
                    opened: false,
                }],
            })
            .unwrap();
    }
    let before = crate::health(&mut a.store, time.clock).unwrap();
    assert_eq!(
        (before.private_rows, before.carried, before.carried_bytes),
        (1, 41, wire::MAX_MESSAGE * 41)
    );
    assert!(before.carry_limit && !before.old_carried);
    time.clock += 24 * 60 * 60 * 1000;
    assert!(crate::health(&mut a.store, time.clock).unwrap().old_carried);
    assert_eq!(a.step(&mut hub, &mut time), Activity::Progress);
    assert_eq!(a.step(&mut hub, &mut time), Activity::Blocked);
    assert_eq!(hub.uploads, 0);
    assert!(hub.files.head.is_none());
}

#[test]
fn only_owned_rows_in_the_fleet_may_leave() {
    let keys = Keys::new([1]);
    let row = body("x", Rank::default(), "allowed only in fleet", &[]);
    assert!(!run(crate::may_leave(&keys, &row, false, true)).unwrap());
    assert!(!run(crate::may_leave(&keys, &row, true, false)).unwrap());
    assert!(run(crate::may_leave(&keys, &row, true, true)).unwrap());
}

#[test]
fn unknown_head_fields_survive_but_receipts_from_a_damaged_file_do_not() {
    let mut hub = hub();
    let mut time = SimTime::seed(47);
    let mut a = Node::new("a", Keys::new([1]));
    a.put(
        body("x", Rank::default(), "witness needs a part", &[]),
        true,
    );
    drain(&mut hub, &mut time, &mut [&mut a]);
    let (file, mut head) = open_head(&hub, &a.keys);
    let expected = hub.files.head.as_ref().map(|stored| stored.number);
    let receipt = wire::digest(b"received elsewhere");
    let old_stream = serde_json::json!({"read_through":17});
    let extra = serde_json::json!({"another_writer": true});
    head.settled.push(receipt.clone());
    head.old_stream = Some(old_stream.clone());
    head.extra.insert("future".into(), extra.clone());
    let bytes = run(wire::encode_head(&a.keys, 1, &file, &head)).unwrap();
    run(hub.replace_head(expected, &bytes)).unwrap();
    hub.files.parts.remove(&PartName { file, index: 0 });
    drain(&mut hub, &mut time, &mut [&mut a]);
    let (_, repaired) = open_head(&hub, &a.keys);
    assert_eq!(repaired.old_stream, Some(old_stream));
    assert_eq!(repaired.extra.get("future"), Some(&extra));
    assert!(!repaired.settled.contains(&receipt));
}

#[test]
fn suffix_size_and_key_change_each_schedule_an_elective_wait() {
    for reason in 0..3 {
        let mut hub = hub();
        let mut time = SimTime::seed(48);
        let mut a = Node::new(
            "a",
            if reason == 2 {
                Keys::new([1, 2])
            } else {
                Keys::new([1])
            },
        );
        drain(&mut hub, &mut time, &mut [&mut a]);
        let old = hub.files.head.clone();
        if reason == 1 {
            a.keys.0.insert(2);
        } else {
            message(
                &mut hub,
                &Keys::new([1]),
                "half",
                &body("x", Rank::default(), "partly occupied", &[]),
            );
            if reason == 0 {
                hub.box_capacity = hub.mailbox.messages[&1].bytes.len() * 2 - 1;
            }
        }
        a.engine.check_now();
        let Activity::WaitUntil(wake) = (0..20)
            .map(|_| a.step(&mut hub, &mut time))
            .find(|activity| *activity != Activity::Progress)
            .expect("must finish a turn")
        else {
            panic!("elective write did not wait");
        };
        assert!(wake > time.clock && wake <= time.clock + 600_000);
        assert_eq!(hub.files.head, old);
        time.clock = wake;
        drain(&mut hub, &mut time, &mut [&mut a]);
        assert_ne!(hub.files.head, old);
    }
}

#[test]
fn a_refusal_cannot_purge_through_a_head_with_an_authentication_failure() {
    fn damage(hub: &mut MemoryHub) {
        let file = open_head(hub, &Keys::new([1, 2])).0;
        let (_, bytes) = hub
            .files
            .parts
            .get_mut(&PartName { file, index: 0 })
            .unwrap();
        *bytes.last_mut().unwrap() ^= 1;
    }
    let mut hub = hub();
    let mut time = SimTime::seed(49);
    let mut a = Node::new("a", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut a]);
    let x = body(
        "x",
        Rank::default(),
        "covered message is the remaining public copy",
        &[],
    );
    let covered = message(&mut hub, &a.keys, "covered", &x);
    a.keys.0.insert(2);
    drain(&mut hub, &mut time, &mut [&mut a]);
    assert_eq!(open_head(&hub, &a.keys).1.at, covered);
    hub.box_capacity = hub.mailbox.messages[&covered].bytes.len();
    hub.before_publish = Some(damage);
    a.put(body("y", Rank::default(), "would force a purge", &[]), true);
    for _ in 0..10 {
        a.step(&mut hub, &mut time);
        if hub.before_publish.is_none() {
            break;
        }
    }
    assert!(hub.before_publish.is_none());
    assert!(hub.mailbox_purges.is_empty());
    assert!(hub.mailbox.messages.contains_key(&covered));
    assert!(a.store.state().unwrap().damaged_file);
}

#[test]
fn trimming_leaves_the_concurrent_suffix_and_three_mb_of_the_covered_prefix() {
    fn publish_concurrent(hub: &mut MemoryHub) {
        message(
            hub,
            &Keys::new([2]),
            "concurrent",
            &body("late", Rank::default(), "arrives after CAS", &[]),
        );
    }
    let mut hub = MemoryHub::new(1, 8_000_000, 16_000_000);
    let mut time = SimTime::seed(50);
    let mut writer = Node::new("writer", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut writer]);
    let noise: String = (0..150_000)
        .map(|_| char::from(b' ' + time.draw(90) as u8))
        .collect();
    let row = body("bulk", Rank::default(), &noise, &[]);
    let bytes = run(wire::encode_message(&writer.keys, 1, &[row])).unwrap();
    let n = 3_000_000 / bytes.len() + 4;
    for index in 0..n {
        assert!(matches!(
            run(hub.publish("fixture", &index.to_string(), &bytes)),
            Ok(Published::Accepted(_))
        ));
    }
    writer.keys.0.insert(2);
    hub.after_head = Some(publish_concurrent);
    drain(&mut hub, &mut time, &mut [&mut writer]);
    let (_, head) = open_head(&hub, &writer.keys);
    assert_eq!(head.at, n as u64);
    assert_eq!(hub.mailbox.messages[&(head.at + 1)].id, "concurrent");
    assert_eq!(hub.mailbox_purges.len(), 1);
    let retained: usize = hub
        .mailbox
        .messages
        .range(..=head.at)
        .map(|(_, msg)| msg.bytes.len())
        .sum();
    assert!((3_000_000..3_000_000 + bytes.len()).contains(&retained));
}

#[test]
fn first_cas_conflict_cleans_own_upload_but_cannot_apply_its_old_purge_list() {
    fn competing_cas(hub: &mut MemoryHub) {
        assert!(hub.files.parts.keys().any(|name| name.file == "orphan"));
        let stored = hub.files.head.clone().unwrap();
        assert!(matches!(
            run(hub.replace_head(Some(stored.number), &stored.bytes)),
            Ok(Published::Accepted(_))
        ));
    }
    let mut hub = hub();
    let mut time = SimTime::seed(51);
    let mut a = Node::new("a", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut a]);
    let orphan = PartName {
        file: "orphan".into(),
        index: 0,
    };
    run(hub.upload(&orphan, &[])).unwrap();
    a.keys.0.insert(2);
    a.put(body("x", Rank::default(), "losing attempt", &[]), true);
    hub.before_replace = Some(competing_cas);
    for _ in 0..20 {
        if let Activity::WaitUntil(wake) = a.step(&mut hub, &mut time) {
            time.clock = wake;
        }
        if hub.before_replace.is_none() {
            break;
        }
    }
    assert!(hub.before_replace.is_none());
    assert_eq!(hub.files.parts.keys().collect::<Vec<_>>(), vec![&orphan]);
}

#[test]
fn an_upload_stops_at_the_reserve_even_when_the_next_part_fits() {
    let mut hub = MemoryHub::new(1, 80_000, 64 * 1024);
    let mut time = SimTime::seed(54);
    let mut a = Node::new("a", Keys::new([1]));
    let orphan = PartName {
        file: "existing-orphan".into(),
        index: 0,
    };
    let use_bytes = hub.file_capacity - 1_024;
    run(hub.upload(&orphan, &vec![0; use_bytes])).unwrap();
    a.put(
        body(
            "x",
            Rank::default(),
            "part fits but the slack is reserved",
            &[],
        ),
        true,
    );
    drain(&mut hub, &mut time, &mut [&mut a]);
    let heads: Vec<_> = hub
        .accepted
        .iter()
        .filter_map(|event| match event {
            super::memory_hub::Accepted::Head(stored) => {
                Some(run(wire::open_head(&a.keys, &stored.bytes)).unwrap().1)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        heads.iter().map(|head| head.parts).collect::<Vec<_>>(),
        vec![0, 1]
    );
    assert_eq!(hub.uploads, 2);
}

#[test]
fn installing_a_read_cut_does_not_credit_edits_made_during_the_upload() {
    use super::{memory_hub::ScheduledHub, scheduler::Replica};
    use std::{
        sync::{Arc, Mutex},
        task::Poll,
    };

    let shared = ScheduledHub(Arc::new(Mutex::new(hub())));
    let mut time = SimTime::seed(55);
    let mut a = Replica::new("a", Keys::new([1]));
    let old = body("x", Rank::default(), "part already sealed", &[]);
    let rank = old
        .rank()
        .advance(Change::Person, time.clock, entropy(time.random()))
        .unwrap();
    let new = body("x", rank, "local edit during upload", &["missing"]);
    a.put(old, true);
    for _ in 0..100 {
        let _ = a.poll(&shared, &mut time);
        if shared.0.lock().unwrap().uploads != 0 {
            break;
        }
    }
    assert_eq!(shared.0.lock().unwrap().uploads, 1);
    assert!(a.in_flight());
    a.put(new.clone(), true);
    for _ in 0..100 {
        if let Poll::Ready(result) = a.poll(&shared, &mut time) {
            assert_eq!(result, Activity::Progress);
            break;
        }
    }
    assert!(!a.in_flight());
    assert!(shared.0.lock().unwrap().files.head.is_some());
    assert_eq!(a.store.pending(1).unwrap(), vec![new]);
}

#[test]
fn a_file_only_restore_rereads_the_suffix_inherited_from_the_lost_file() {
    file_only_restore(false);
}

#[test]
fn a_file_only_restore_rereads_even_a_logged_suffix_when_its_receipt_is_lost() {
    file_only_restore(true);
}

fn file_only_restore(read_while_opaque: bool) {
    let mut hub = hub();
    let mut time = SimTime::seed(56);
    let mut a = Node::new("a", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut a]);
    let backup = hub.files.clone();
    let original = body("x", Rank::default(), "encountered first in a full set", &[]);
    let number = message(&mut hub, &Keys::new([2]), "original", &original);
    let digest = wire::digest(&hub.mailbox.messages[&number].bytes);

    let mut c = Node::new("c", Keys::new([1]));
    if read_while_opaque {
        drain(&mut hub, &mut time, &mut [&mut c]);
        assert_eq!(c.store.carried().unwrap().len(), 1);
    }
    let mut b = Node::new("b", Keys::new([1, 2]));
    drain(&mut hub, &mut time, &mut [&mut b]);
    assert!(open_head(&hub, &b.keys).1.settled.contains(&digest));
    c.keys.0.insert(2);
    drain(&mut hub, &mut time, &mut [&mut c]);
    assert_eq!(c.store.state().unwrap().position.number, number);
    assert_eq!(
        c.store.mailbox_log(1, 0, 3_000_000).unwrap().suffix_bytes > 0,
        read_while_opaque
    );
    assert!(c.store.carried().unwrap().is_empty());

    hub.restore_files(backup);
    c.keys.0.insert(3);
    c.engine.check_now();
    let checked = (0..3)
        .map(|_| c.step(&mut hub, &mut time))
        .find(|activity| *activity == Activity::Progress);
    assert_eq!(checked, Some(Activity::Progress));
    assert_eq!(c.store.state().unwrap().position.number, 0);
    drain(&mut hub, &mut time, &mut [&mut c]);
    assert!(open_head(&hub, &c.keys).1.settled.contains(&digest));
    assert!(c.has(&original));
}

#[test]
fn a_stop_while_crediting_an_install_cannot_leave_credits_after_rollback() {
    use super::{memory_hub::ScheduledHub, scheduler::Replica};
    use std::{
        sync::{Arc, Mutex},
        task::Poll,
    };

    let mut hub = hub();
    let mut time = SimTime::seed(58);
    let mut initial = Node::new("writer", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut initial]);
    let base = hub.files.clone();
    let base_file = initial.store.state().unwrap().merged;
    let shared = ScheduledHub(Arc::new(Mutex::new(hub)));
    let mut writer = Replica::new("writer", Keys::new([1, 2]));
    *writer.store.0.borrow_mut() = initial.store;
    let x = body(
        "x",
        Rank::default(),
        "locally credited before the stop",
        &["missing"],
    );
    time.clock = (0..150)
        .find_map(|_| match writer.poll(&shared, &mut time) {
            Poll::Ready(Activity::WaitUntil(wake)) => Some(wake),
            _ => None,
        })
        .expect("key rotation schedules an elective write");
    writer.put(x.clone(), true);

    for _ in 0..250 {
        let _ = writer.poll(&shared, &mut time);
        if shared.0.lock().unwrap().files.head != base.head {
            break;
        }
    }
    let (installed, _) = open_head(&shared.0.lock().unwrap(), &writer.keys);
    assert_ne!(Some(&installed), base_file.as_ref().map(|file| &file.file));
    assert!(writer.in_flight());
    assert!(shared.0.lock().unwrap().mailbox.messages.is_empty());
    writer.store.0.borrow_mut().interrupt_after = Some(2);
    assert_eq!(
        writer.poll(&shared, &mut time),
        Poll::Ready(Activity::Retry)
    );
    assert_eq!(
        writer.store.0.borrow().rows["x"].credit,
        Some(Credit::File(installed))
    );
    assert_eq!(writer.store.state().unwrap().merged, base_file);

    writer.stop();
    shared.0.lock().unwrap().restore_files(base);
    let checked = (0..100).find_map(|_| match writer.poll(&shared, &mut time) {
        Poll::Ready(activity) => Some(activity),
        Poll::Pending => None,
    });
    assert_eq!(checked, Some(Activity::Progress));
    assert_eq!(writer.store.pending(1).unwrap(), vec![x]);
}

#[test]
fn retention_keeps_the_threshold_message_even_with_gaps_in_the_reader_log() {
    let mut store = MemoryStore::default();
    for (number, bytes, key_epoch) in [(2, 7, 1), (4, 8, 2), (7, 12, 3)] {
        let mut state = store.state().unwrap();
        state.position.number = number - 1;
        store.apply(Update::State(state)).unwrap();
        store
            .apply(Update::Read {
                position: wire::Position {
                    number,
                    id: Some(number.to_string()),
                },
                entry: ReadEntry {
                    bytes,
                    key_epoch: Some(key_epoch),
                },
                digest: number.to_string(),
                versions: Vec::new(),
                carried: None,
                broken: false,
            })
            .unwrap();
    }
    let log = store.mailbox_log(1, 5, 10).unwrap();
    assert_eq!(log.retain_from, Some(2));
    assert_eq!((log.suffix_bytes, log.suffix_key), (12, Some(3)));
    assert_eq!(store.mailbox_log(3, 5, 10).unwrap().retain_from, None);
}

#[test]
fn an_unidentifiable_head_cannot_confirm_credits_from_an_unfinished_merge() {
    let mut hub = hub();
    let mut time = SimTime::seed(59);
    let mut initial = Node::new("initial", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut initial]);
    let mut unknown = hub.files.clone();
    future_form(&mut unknown.head.as_mut().unwrap().bytes);

    let x = body(
        "x",
        Rank::default(),
        "learned only from an interrupted merge",
        &[],
    );
    fixture_successor(&mut hub, "readable", 1, vec![x.clone()]);
    let readable = hub.files.clone();
    hub.restore_files(unknown.clone());
    let mut a = Node::new("a", Keys::new([1]));
    drain(&mut hub, &mut time, &mut [&mut a]);
    assert!(a.store.state().unwrap().opaque_rewind.is_some());

    hub.restore_files(readable);
    a.stop();
    a.store.interrupt_after = Some(2);
    assert_eq!(a.step(&mut hub, &mut time), Activity::Retry);
    assert_eq!(
        a.store.rows["x"].credit,
        Some(Credit::File("readable".into()))
    );

    hub.restore_files(unknown);
    a.stop();
    assert_eq!(a.step(&mut hub, &mut time), Activity::Progress);
    assert_eq!(a.store.pending(1).unwrap(), vec![x]);
}
