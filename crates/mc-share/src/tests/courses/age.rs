use std::collections::BTreeSet;

use super::*;
use crate::tests::memory_hub::Accepted;

const DAY: i64 = 86_400_000;

fn files(hub: &MemoryHub, keys: &Keys) -> usize {
    hub.accepted
        .iter()
        .filter_map(|record| match record {
            Accepted::Head(head) => Some(run(wire::open_head(keys, &head.bytes)).unwrap().0),
            _ => None,
        })
        .collect::<BTreeSet<_>>()
        .len()
}

fn turn_pair(hub: &mut MemoryHub, time: &mut SimTime, nodes: &mut [Node; 2], skew: i64) {
    let mut idle = false;
    for _ in 0..3000 {
        let mut quiet = true;
        for (index, node) in nodes.iter_mut().enumerate() {
            let offset = if index == 0 { skew } else { 0 };
            let wall = time.clock;
            hub.now = wall as u64;
            time.clock += offset;
            let result = run(node.engine.step(hub, &mut node.store, &node.keys, time));
            time.clock = wall;
            match result {
                Activity::Idle => {}
                Activity::WaitUntil(after) => {
                    time.clock = time.clock.max(after - offset);
                    quiet = false;
                }
                Activity::Progress | Activity::Retry => quiet = false,
                Activity::Blocked => panic!("the open fleet should not be blocked"),
            }
        }
        if idle && quiet {
            return;
        }
        idle = quiet;
    }
    panic!("the daily course did not rest");
}

#[test]
fn daily_edits_expire_with_rotation_bursts_and_skewed_clocks() {
    for (skew, rotate, burst) in [
        (0, false, false),
        (0, true, false),
        (0, false, true),
        (30 * DAY, false, false),
        (-30 * DAY, false, false),
    ] {
        let mut hub = MemoryHub::new(1, 8 << 20, 128 << 20);
        let mut time = SimTime::seed(15);
        let mut nodes = [
            Node::new("a", Keys::new([1])),
            Node::new("b", Keys::new([1])),
        ];
        turn_pair(&mut hub, &mut time, &mut nodes, skew);
        let mut wanted = Vec::new();
        for day in 1..=60 {
            time.clock += DAY;
            if rotate && day % 5 == 0 {
                for node in &mut nodes {
                    node.keys.0.insert(1 + day / 5);
                    node.engine.check_now();
                }
            }
            let daily = body(
                &format!("day-{day}"),
                Rank::default(),
                "Use the green folder.",
                &[],
            );
            nodes[(day % 2) as usize].put(daily.clone(), true);
            wanted.push(daily);
            if burst && day == 3 {
                let mut bits = 1u64;
                for index in 0..200 {
                    let text: String = (0..32_768)
                        .map(|_| {
                            bits ^= bits << 13;
                            bits ^= bits >> 7;
                            bits ^= bits << 17;
                            char::from(33 + (bits % 90) as u8)
                        })
                        .collect();
                    let row = body(&format!("burst-{index}"), Rank::default(), &text, &[]);
                    nodes[0].put(row.clone(), true);
                    wanted.push(row);
                }
            }
            turn_pair(&mut hub, &mut time, &mut nodes, skew);
            let oldest = run(hub.mailbox()).unwrap().first_at;
            assert!(oldest.is_none_or(|at| time.clock - at <= 14 * DAY), "an old message survived on day {day}: {oldest:?}, skew {skew}, rotate {rotate}, burst {burst}");
            assert!(wanted.iter().all(|row| nodes.iter().all(|n| n.has(row))));
        }
        let count = files(&hub, &nodes[0].keys);
        eprintln!("60 days: skew {skew}ms, rotation {rotate}, burst {burst}, {count} files");
        assert!((8..=if rotate { 15 } else { 12 }).contains(&count));
        if burst {
            let total: usize = hub
                .accepted
                .iter()
                .filter_map(|item| match item {
                    Accepted::Message(message) => Some(message.bytes.len()),
                    _ => None,
                })
                .sum();
            assert!(
                total >= 4 << 20,
                "the burst must cross half of the 8 MiB mailbox: {total}"
            );
        }
    }
}

fn two_files() -> (MemoryHub, SimTime, Node, Version, Version) {
    let mut hub = hub();
    let mut time = SimTime::seed(17);
    let mut writer = Node::new("writer", Keys::new([1]));
    let first = body("first", Rank::default(), "First shared memory.", &[]);
    let second = body("second", Rank::default(), "Second shared memory.", &[]);
    writer.put(first.clone(), true);
    drain(&mut hub, &mut time, &mut [&mut writer]);
    writer.put(second.clone(), true);
    drain(&mut hub, &mut time, &mut [&mut writer]);
    time.clock += 7 * DAY;
    drain(&mut hub, &mut time, &mut [&mut writer]);
    assert!(open_head(&hub, &writer.keys).1.previous.is_some());
    (hub, time, writer, first, second)
}

pub(crate) fn file_covers_two_mail_arrivals() -> (MemoryHub, SimTime, Node) {
    let mut hub = hub();
    let mut time = SimTime::seed(17);
    let mut writer = Node::new("writer", Keys::new([1]));
    writer.put(
        body("first", Rank::default(), "First shared memory.", &[]),
        true,
    );
    drain(&mut hub, &mut time, &mut [&mut writer]);
    for (days, id) in [(1, "second"), (2, "third")] {
        time.clock += days * DAY;
        writer.put(body(id, Rank::default(), "New shared memory.", &[]), true);
        drain(&mut hub, &mut time, &mut [&mut writer]);
    }
    time.clock += 4 * DAY;
    drain(&mut hub, &mut time, &mut [&mut writer]);
    let (_, head) = open_head(&hub, &writer.keys);
    assert_eq!(head.at, 2);
    assert!(head.previous.is_some());
    (hub, time, writer)
}

#[test]
fn one_quiet_week_lists_parts_only_at_hourly_checks() {
    let (mut hub, mut time, mut writer, _, _) = two_files();
    time.clock += 8 * DAY;
    drain(&mut hub, &mut time, &mut [&mut writer]);
    let token = hub.files.head.as_ref().unwrap().number;
    assert!(open_head(&hub, &writer.keys).1.previous.is_none());
    let lists = hub.part_lists;
    let requests = hub.operations;
    for _ in 0..7 * 24 * 4 {
        time.clock += DAY / (24 * 4);
        match writer.step(&mut hub, &mut time) {
            Activity::Progress => assert_eq!(writer.step(&mut hub, &mut time), Activity::Idle),
            Activity::Idle => {}
            other => panic!("a quiet hub should be idle, not {other:?}"),
        }
    }
    // The regular and idle-transition checks each list the current parts;
    // the age check adds only one list each hour, not one for every wake.
    assert_eq!(hub.part_lists - lists, 3 * 7 * 24);
    assert_eq!(hub.files.head.as_ref().unwrap().number, token);
    eprintln!(
        "quiet week: {} requests, {} part lists, no head update",
        hub.operations - requests,
        hub.part_lists - lists
    );
}

#[test]
fn an_elective_full_set_delays_age_cleanup_even_during_its_random_pause() {
    let (mut hub, mut time, mut writer, _, _) = two_files();
    let (file, head) = open_head(&hub, &writer.keys);
    let previous = head.previous.as_ref().unwrap();
    let part = PartName {
        file: previous.file.clone(),
        index: 0,
    };
    run(hub.purge_mailbox(head.at)).unwrap();
    let token = hub.files.head.as_ref().unwrap().number;
    time.clock += 8 * DAY;
    writer.keys.0.insert(2);
    writer.engine.check_now();
    assert_eq!(writer.step(&mut hub, &mut time), Activity::Progress);
    assert!(matches!(
        writer.step(&mut hub, &mut time),
        Activity::WaitUntil(_)
    ));
    assert_eq!(hub.files.head.as_ref().unwrap().number, token);
    assert!(hub.files.parts.contains_key(&part));
    assert_eq!(open_head(&hub, &writer.keys).0, file);
}

#[test]
fn aged_parts_cleanup_keeps_exactly_the_current_file_and_a_late_reader_catches_up() {
    let (mut hub, mut time, mut writer, first, second) = two_files();
    let (file, before) = open_head(&hub, &writer.keys);
    let token = hub.files.head.as_ref().unwrap().number;
    time.clock += 7 * DAY;
    drain(&mut hub, &mut time, &mut [&mut writer]);
    let (after_id, after) = open_head(&hub, &writer.keys);
    let mut expected = before;
    expected.previous = None;
    assert_eq!((after_id, after), (file.clone(), expected.clone()));
    let cleared = hub.files.head.as_ref().unwrap().number;
    assert_ne!(cleared, token);
    assert!(hub.files.parts.keys().all(|part| part.file == file));
    assert_eq!(hub.mailbox_purges, [expected.at]);
    assert_eq!(writer.store.state().unwrap().position, expected.position());
    time.clock += 6 * DAY;
    let mut sleepy = Node::new("sleepy", writer.keys.clone());
    drain(&mut hub, &mut time, &mut [&mut writer, &mut sleepy]);
    assert!(sleepy.has(&first) && sleepy.has(&second));
    assert_eq!(hub.files.head.as_ref().unwrap().number, cleared);
    assert_eq!(files(&hub, &writer.keys), 2);
    assert_eq!(hub.mailbox_purges, [expected.at]);
}

#[test]
fn a_missing_part_without_previous_repairs_from_the_surviving_store() {
    let (mut hub, mut time, mut writer, first, second) = two_files();
    time.clock += 7 * DAY;
    drain(&mut hub, &mut time, &mut [&mut writer]);
    let (file, head) = open_head(&hub, &writer.keys);
    assert!(head.previous.is_none());
    hub.files
        .parts
        .remove(&PartName { file, index: 0 })
        .unwrap();
    let mut peer = Node::new("peer", writer.keys.clone());
    drain(&mut hub, &mut time, &mut [&mut writer, &mut peer]);
    assert_ne!(head.line, open_head(&hub, &writer.keys).1.line);
    assert!(peer.has(&first) && peer.has(&second));
}

#[test]
fn a_fresh_session_reopens_a_restored_part_under_the_same_head() {
    let (mut hub, mut time, writer, first, second) = two_files();
    let (file, head) = open_head(&hub, &writer.keys);
    let image = hub.files.clone();
    hub.files
        .parts
        .remove(&PartName {
            file: file.clone(),
            index: 0,
        })
        .unwrap();

    let mut reader = Node::new("reader", writer.keys.clone());
    assert_eq!(reader.step(&mut hub, &mut time), Activity::Progress);
    assert!(reader.store.state().unwrap().damaged_file);
    assert!(reader.has(&first));
    assert!(!reader.has(&second));

    hub.restore_files(image);
    assert_eq!(reader.step(&mut hub, &mut time), Activity::Retry);
    assert_eq!(reader.step(&mut hub, &mut time), Activity::Progress);
    assert!(reader.has(&second));
    assert!(!reader.store.state().unwrap().damaged_file);
    assert_eq!(open_head(&hub, &writer.keys), (file, head));
}

#[test]
fn expired_mail_uses_a_young_head_without_a_cas_but_not_a_damaged_part() {
    for damage in [false, true] {
        let (mut hub, mut time, mut writer, _, second) = two_files();
        let (file, head) = open_head(&hub, &writer.keys);
        let token = hub.files.head.as_ref().unwrap().number;
        // The mail predates the head by seven days, so it expires first.
        time.clock += 6 * DAY;
        assert!(time.clock - head.written_at < 7 * DAY);
        if damage {
            let part = hub
                .files
                .parts
                .get_mut(&PartName {
                    file: file.clone(),
                    index: 0,
                })
                .unwrap();
            part.1 = b"damaged part contents".to_vec();
            // Observe the next installed head before any cleanup can use it.
            hub.after_head = Some(|hub| assert!(hub.mailbox_purges.is_empty()));
        }
        drain(&mut hub, &mut time, &mut [&mut writer]);
        if damage {
            assert_ne!(open_head(&hub, &writer.keys).1.line, head.line);
            assert!(writer.has(&second));
        } else {
            assert_eq!(hub.files.head.as_ref().unwrap().number, token);
        }
        assert_eq!(hub.mailbox_purges, [head.at]);
    }
}

#[test]
fn a_recovery_reader_restarts_at_the_new_first_message_after_expiry() {
    let (mut hub, mut time, mut cleaner, first, second) = two_files();
    let (_, head) = open_head(&hub, &cleaner.keys);
    let mut reader = Node::new("restored-reader", cleaner.keys.clone());
    reader.store = cleaner.store.clone();
    let mut cursor = reader.store.state().unwrap();
    // The restored reader's sequence matches, but its old message does not.
    cursor.position.id = Some("restored-from-a-different-mailbox".into());
    reader
        .store
        .apply(crate::store::Update::State(cursor))
        .unwrap();
    assert_eq!(reader.step(&mut hub, &mut time), Activity::Progress);
    let rewound = reader.store.state().unwrap();
    assert!(rewound.recovery.is_some());
    assert_eq!(rewound.position.number, 0);

    time.clock += 6 * DAY;
    drain(&mut hub, &mut time, &mut [&mut cleaner]);
    assert_eq!(run(hub.mailbox()).unwrap().first, head.at + 1);
    assert_eq!(open_head(&hub, &cleaner.keys).1, head);

    let local = body(
        "restored-local",
        Rank::default(),
        "Change waiting to be shared.",
        &[],
    );
    reader.put(local.clone(), true);
    drain(&mut hub, &mut time, &mut [&mut reader, &mut cleaner]);
    assert!(reader.has(&first) && reader.has(&second) && cleaner.has(&local));
    assert_ne!(open_head(&hub, &cleaner.keys).1.line, head.line);
}

#[test]
fn a_reader_in_the_middle_of_the_current_file_survives_age_cleanup() {
    let (mut hub, keys, mut time, file, _) = short_session_file();
    let orphan = PartName {
        file: "unfinished-old-upload".into(),
        index: 0,
    };
    run(hub.upload(&orphan, b"unfinished part")).unwrap();
    let mut reader = Node::new("reader", keys.clone());
    hub.part_read_budget = Some(1);
    assert_eq!(reader.step(&mut hub, &mut time), Activity::Progress);
    assert_eq!(
        reader
            .store
            .state()
            .unwrap()
            .merge_progress
            .unwrap()
            .next_part,
        1
    );
    hub.part_read_budget = None;

    let mut cleaner = Node::new("cleaner", keys);
    time.clock += 8 * DAY;
    drain(&mut hub, &mut time, &mut [&mut cleaner]);
    assert!(!hub.files.parts.contains_key(&orphan));
    assert_eq!(open_head(&hub, &cleaner.keys).0, file.file);
    drain(&mut hub, &mut time, &mut [&mut reader]);
    assert_eq!(reader.store.rows.len(), file.parts as usize);
    assert_eq!(reader.store.state().unwrap().merged, Some(file));
}

#[test]
fn age_cleanup_fences_a_concurrent_upload_and_the_writer_can_restart() {
    let (mut hub, mut time, mut cleaner, first, second) = two_files();
    let (current, old_head) = open_head(&hub, &cleaner.keys);
    let expected = hub.files.head.as_ref().map(|head| head.number);
    let upload = PartName {
        file: "racing-upload".into(),
        index: 0,
    };
    let edit = body(
        "racing-edit",
        Rank::default(),
        "Writer resumes after the fence.",
        &[],
    );
    let part = run(wire::encode_part(
        &cleaner.keys,
        1,
        &upload.file,
        0,
        &Part {
            versions: vec![first.clone(), second.clone(), edit.clone()],
            carried: Vec::new(),
        },
    ))
    .unwrap();
    assert!(matches!(
        run(hub.upload(&upload, &part)).unwrap(),
        Published::Accepted(_)
    ));
    time.clock += 7 * DAY;
    drain(&mut hub, &mut time, &mut [&mut cleaner]);
    let head = wire::Head {
        previous: Some(FileRef {
            file: current,
            parts: old_head.parts,
        }),
        rows: 3,
        ..old_head
    };
    let proposed = run(wire::encode_head(&cleaner.keys, 1, &upload.file, &head)).unwrap();
    assert_eq!(
        run(hub.replace_head(expected, &proposed)).unwrap(),
        Published::Conflict
    );
    assert!(!hub.files.parts.contains_key(&upload));

    cleaner.keys.0.insert(2);
    let mut writer = Node::new("writer", cleaner.keys.clone());
    writer.put(edit.clone(), true);
    drain(&mut hub, &mut time, &mut [&mut writer, &mut cleaner]);
    assert!(writer.has(&first) && writer.has(&second) && cleaner.has(&edit));
    let (file, head) = open_head(&hub, &writer.keys);
    assert_ne!(file, upload.file);
    assert!(hub.files.parts.keys().all(
        |part| part.file == file || head.previous.as_ref().is_some_and(|p| p.file == part.file)
    ));
}

#[test]
fn a_stop_at_each_age_cleanup_request_still_leaves_a_way_to_finish() {
    let fixture = || {
        let (mut hub, mut time, mut writer, _, _) = two_files();
        // The mailbox prefix through head.at is already gone. Once the head
        // no longer names a previous file, only the part list shows remaining work.
        let (_, head) = open_head(&hub, &writer.keys);
        run(hub.purge_mailbox(head.at)).unwrap();
        time.clock += 8 * DAY;
        writer.engine.check_now();
        (hub, time, writer)
    };
    let (mut hub, mut time, mut writer) = fixture();
    let start = hub.operations;
    drain(&mut hub, &mut time, &mut [&mut writer]);
    let calls = hub.operations - start;
    for stop in 1..=calls {
        let (mut hub, mut time, mut writer) = fixture();
        let (file, _) = open_head(&hub, &writer.keys);
        hub.pause_after = Some(hub.operations + stop);
        drain(&mut hub, &mut time, &mut [&mut writer]);
        time.clock += 3_600_000;
        drain(&mut hub, &mut time, &mut [&mut writer]);
        let (after, head) = open_head(&hub, &writer.keys);
        assert_eq!(after, file, "stop after operation {stop}");
        assert!(head.previous.is_none());
        assert!(hub.files.parts.keys().all(|part| part.file == file));
    }
}
