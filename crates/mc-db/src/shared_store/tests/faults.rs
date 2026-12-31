use mc_share::{
    store::ReadEntry,
    wire::{Carried, Position},
};

use super::*;

pub(super) fn mail(
    number: u64,
    digest: &str,
    versions: Vec<Version>,
    carried: Option<RememberedMessage>,
) -> Update {
    Update::Read {
        position: Position {
            number,
            id: Some(format!("msg-{number}")),
        },
        entry: ReadEntry {
            bytes: 42,
            key_epoch: Some(3),
        },
        digest: digest.into(),
        versions,
        carried,
        broken: false,
    }
}

pub(super) fn opaque(number: u64, bytes: Vec<u8>) -> RememberedMessage {
    RememberedMessage {
        message: Carried {
            id: format!("msg-{number}"),
            number,
            bytes,
            since: (number as i64).wrapping_neg(),
            extra: serde_json::from_str(r#"{"future":{"member":[3,4]}}"#).unwrap(),
        },
        source: None,
        opened: false,
    }
}

#[test]
fn an_arrival_replaces_a_damaged_version_and_the_cursor_goes_on() {
    for sql in [
        "UPDATE shared_rows SET shared_rank = ?1 WHERE id = 'z-damaged'",
        "UPDATE shared_rows SET shared_body = CAST(?1 || substr(shared_body, 9) AS BLOB) WHERE id = 'z-damaged'",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = hook_store(&database(&dir)).with_winner_hook(Project { refuse: None, refuse_finish: false });
        store.set_batch_rows(1);
        store.apply(mail(1, "first", vec![version("z-damaged", 1)], None)).unwrap();
        store.db.with_connection(|conn| {
            let bad_rank = version("z-damaged", 99).rank().to_sortable();
            let bad_size = 1000_u64.to_be_bytes();
            let value: &[u8] = if sql.contains("SET shared_rank") { &bad_rank } else { &bad_size };
            assert_eq!(conn.execute(sql, [value]).unwrap(), 1);
        });
        let arrived = version("z-damaged", 2);
        store.apply(mail(2, "second", vec![version("healthy", 2), arrived.clone()], None)).unwrap();
        assert_eq!(store.state().unwrap().position.number, 2);
        assert_eq!(store.row_ids(None, 10).unwrap(), ["healthy", "z-damaged"]);
        assert!(store.opened("second").unwrap());
        store.db.with_connection(|conn| {
            assert_eq!(super::super::records::get_row(conn, "z-damaged").unwrap().shared, Some(arrived));
            let rank: [u8; 64] = conn.query_row("SELECT shared_rank FROM shared_rows WHERE id = 'z-damaged'", [], |r| r.get(0)).unwrap();
            assert_eq!(rank, version("z-damaged", 2).rank().to_sortable());
        });
    }
}

#[test]
fn reconcile_revokes_only_unsupported_credit_below_the_cut() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = fresh(&database(&dir));
    store
        .apply(mail(8, "eight", vec![version("stale", 4)], None))
        .unwrap();
    store
        .apply(mail(10, "ten", vec![version("suffix", 5)], None))
        .unwrap();
    store
        .apply(Update::Merge {
            source: Some(Credit::File("keep".into())),
            versions: vec![version("file", 1)],
            carried: vec![],
        })
        .unwrap();
    assert!(!store.has_pending().unwrap());
    let ids = store.row_ids(None, 10).unwrap();
    store
        .apply(Update::Reconcile {
            ids: ids.clone(),
            carried: vec![],
            file: "keep".into(),
            at: 9,
            new_line: false,
        })
        .unwrap();
    assert_eq!(store.pending(10).unwrap(), [version("stale", 4)]);
    store
        .apply(Update::Reconcile {
            ids,
            carried: vec![],
            file: "keep".into(),
            at: 9,
            new_line: true,
        })
        .unwrap();
    assert_eq!(
        store.pending(10).unwrap(),
        [version("stale", 4), version("suffix", 5)]
    );
}

#[test]
fn shared_changes_after_a_cut_cannot_get_credit_from_that_cut() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = fresh(&database(&dir));
    let old = version("local", 2);
    assert!(store.commit_local(None, old.clone(), true).unwrap());
    let change = store.snapshot().unwrap().metadata().change;
    assert_eq!(change, 1);
    let new = version("local", 3);
    assert!(store
        .commit_local(Some(old.rank()), new.clone(), true)
        .unwrap());
    store
        .apply(Update::Merge {
            source: None,
            versions: vec![version("incoming", 1)],
            carried: vec![],
        })
        .unwrap();
    assert_eq!(store.snapshot().unwrap().metadata().change, 3);
    store
        .apply(Update::CreditSnapshot {
            ids: vec!["local".into(), "incoming".into()],
            change,
            file: "cut".into(),
        })
        .unwrap();
    assert_eq!(store.pending(10).unwrap(), [version("incoming", 1), new]);
}

#[test]
fn private_changes_do_not_advance_the_cut_or_prevent_shared_credit() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = fresh(&database(&dir));
    let shared = version("under", 1);
    assert!(store.commit_local(None, shared.clone(), true).unwrap());
    let change = store.snapshot().unwrap().metadata().change;
    assert!(store
        .commit_local(Some(shared.rank()), version("under", 2), false)
        .unwrap());
    assert!(store
        .commit_local(None, version("private-only", 4), false)
        .unwrap());
    assert_eq!(store.snapshot().unwrap().metadata().change, change);
    store
        .apply(Update::CreditSnapshot {
            ids: vec!["under".into(), "private-only".into()],
            change,
            file: "cut".into(),
        })
        .unwrap();
    assert!(!store.has_pending().unwrap());
    assert_eq!(store.private_count().unwrap(), 2);
}

#[test]
fn snapshot_includes_shared_version_under_private_overlay_not_the_winner() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = fresh(&database(&dir));
    let shared = version("both", 1);
    store.commit_local(None, shared.clone(), true).unwrap();
    store
        .commit_local(Some(shared.rank()), version("both", 2), false)
        .unwrap();
    store
        .commit_local(None, version("only-private", 3), false)
        .unwrap();
    let mut cut = store.snapshot().unwrap();
    assert_eq!(cut.next_part().unwrap().unwrap().versions, [shared]);
    assert!(cut.next_part().unwrap().is_none());
}

#[test]
fn snapshot_pins_rows_state_receipts_and_carried_before_the_first_part() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let mut store = fresh(&path);
    let original = version("row", 1);
    store
        .apply(mail(1, "old-receipt", vec![original.clone()], None))
        .unwrap();
    let mut writer = open(&path);
    let mut cut = store.snapshot().unwrap();
    writer
        .apply(mail(
            2,
            "new-receipt",
            vec![version("row", 2), version("later", 3)],
            None,
        ))
        .unwrap();
    writer
        .apply(Update::Merge {
            source: None,
            versions: vec![],
            carried: vec![opaque(3, vec![1, 2, 3])],
        })
        .unwrap();
    let meta = cut.metadata();
    assert_eq!(meta.state.position.number, 1);
    assert_eq!(meta.settled, ["old-receipt"]);
    assert_eq!(meta.change, 1);
    assert_eq!(cut.next_part().unwrap().unwrap().versions, [original]);
    assert!(cut.next_part().unwrap().is_none());
    assert_eq!(writer.state().unwrap().position.number, 2);
}

#[test]
fn losing_the_connection_cannot_save_the_read_cursor_without_its_rows() {
    let mut disk = Disk::new();
    let old = version("row", 1);
    disk.apply(mail(1, "one", vec![old.clone()], None)).unwrap();
    let update = mail(2, "two", vec![version("row", 2), version("late", 1)], None);
    disk.cut_after(1, true);
    assert_eq!(disk.apply(update.clone()), Err(Unavailable));
    assert_eq!(disk.state().unwrap().position.number, 1);
    assert_eq!(disk.rows().into_keys().collect::<Vec<_>>(), ["row"]);
    assert_eq!(disk.rows()["row"].winner(), Some(&old));
    assert!(!disk.opened("two").unwrap());
    assert_eq!(disk.mailbox_log(1, 1, 5).unwrap().suffix_bytes, 0);
    disk.apply(update).unwrap();
    assert_eq!(disk.state().unwrap().position.number, 2);
    assert!(disk.opened("two").unwrap());
    assert_eq!(disk.rows()["row"].winner(), Some(&version("row", 2)));
    assert_eq!(disk.rows()["late"].winner(), Some(&version("late", 1)));
}

#[test]
fn restoring_a_file_does_not_pick_up_the_replaced_files_wal() {
    let mut disk = Disk::new();
    let backup = disk.backup();
    disk.apply(mail(1, "new", vec![version("row", 1)], None))
        .unwrap();
    // The adapter caches the read-only connection after the cut has ended.
    drop(disk.snapshot().unwrap());
    assert_eq!(disk.state().unwrap().position.number, 1);
    disk.restore(&backup);
    assert_eq!(disk.state().unwrap(), State::default());
    assert!(disk.row_ids(None, 1).unwrap().is_empty());
    assert!(!disk.opened("new").unwrap());
}

#[test]
fn receipts_keep_the_newest_thousand_in_order_including_a_reopened_digest() {
    let mut disk = Disk::new();
    for number in 0..1002 {
        disk.apply(mail(number + 1, &format!("digest-{number}"), vec![], None))
            .unwrap();
    }
    disk.apply(mail(1003, "digest-2", vec![], None)).unwrap();
    let expected = (3..1002)
        .map(|n| format!("digest-{n}"))
        .chain(["digest-2".into()])
        .collect::<Vec<_>>();
    let copy = disk.backup();
    disk.restore(&copy);
    assert_eq!(disk.snapshot().unwrap().metadata().settled, expected);
    assert!(!disk.opened("digest-1").unwrap());
    assert!(disk.opened("digest-2").unwrap());
}

#[test]
fn carried_message_retains_every_byte_through_mailbox_snapshot_and_copy() {
    let mut disk = Disk::new();
    let entry = opaque(u64::MAX, (0..1000).map(|n| (n % 256) as u8).collect());
    let digest = entry.message.digest();
    disk.apply(mail(1, &digest, vec![], Some(entry.clone())))
        .unwrap();
    let mut copy = disk.fork();
    assert_eq!(copy.next_carried().unwrap(), Some(entry.clone()));
    let mut read = copy.snapshot().unwrap();
    assert_eq!(read.next_part().unwrap().unwrap().carried, [entry.message]);
    assert!(read.next_part().unwrap().is_none());
}

#[test]
fn rewind_removes_individual_and_summarized_log_witnesses() {
    let mut disk = Disk::new();
    for number in [1, 256, 511, 512, 2048] {
        disk.apply(mail(number, "same", vec![], None)).unwrap();
    }
    assert_eq!(
        disk.mailbox_log(0, 511, 44).unwrap(),
        MailboxLog {
            suffix_bytes: 84,
            suffix_key: Some(3),
            retain_from: Some(256)
        }
    );
    disk.apply(Update::Rewind(State::default())).unwrap();
    assert_eq!(disk.mailbox_log(0, 511, 10).unwrap(), MailboxLog::default());
    disk.apply(mail(1, "one", vec![], None)).unwrap();
    assert_eq!(disk.mailbox_log(0, 0, 0).unwrap().suffix_bytes, 42);
}

struct Project {
    refuse: Option<&'static str>,
    refuse_finish: bool,
}

impl WinnerHook for Project {
    fn changed(
        &self,
        tx: &Transaction<'_>,
        old: Option<&Version>,
        new: Option<&Version>,
    ) -> rusqlite::Result<()> {
        let new = new.expect("this update never deletes an id from the store");
        let old_tie = old.map(|version| i64::try_from(version.rank().tie).unwrap());
        tx.execute(
            "INSERT INTO hook_events VALUES (?1, ?2, ?3)",
            params![new.id(), old_tie, i64::try_from(new.rank().tie).unwrap()],
        )?;
        if self.refuse == Some(new.id()) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(())
    }

    fn finish(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        tx.execute(
            "INSERT INTO hook_events VALUES ('finished', NULL, NULL)",
            [],
        )?;
        if self.refuse_finish {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(())
    }
}

fn hook_store(path: &Path) -> SqliteStore {
    let store = fresh(path);
    store
        .db
        .with_connection(|conn| {
            conn.execute_batch(
                "CREATE TABLE hook_events(id TEXT NOT NULL, old_rank INTEGER, new_rank INTEGER)",
            )
        })
        .unwrap();
    store
}

fn hook_events(store: &SqliteStore) -> Vec<(String, Option<i64>, Option<i64>)> {
    store.db.with_connection(|conn| {
        conn.prepare("SELECT id,old_rank,new_rank FROM hook_events ORDER BY rowid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    })
}

#[test]
fn hook_refusal_rolls_back_rows_metadata_and_projection_at_either_boundary() {
    for (refuse, refuse_finish) in [(Some("later"), false), (None, true)] {
        let dir = tempfile::tempdir().unwrap();
        let path = database(&dir);
        let mut store = hook_store(&path).with_winner_hook(Project {
            refuse,
            refuse_finish,
        });
        let old = version("row", 1);
        store.commit_local(None, old.clone(), true).unwrap();
        assert_eq!(
            store.apply(mail(
                42,
                "receipt",
                vec![version("row", 2), version("later", 3)],
                None
            )),
            Err(Unavailable)
        );
        drop(store);
        let mut store = open(&path);
        assert!(hook_events(&store).is_empty());
        assert_eq!(store.state().unwrap(), State::default());
        assert_eq!(store.pending(10).unwrap(), [old]);
        assert!(!store.opened("receipt").unwrap());
        assert_eq!(store.mailbox_log(0, 0, 0).unwrap(), MailboxLog::default());
    }
}

#[test]
fn refusal_in_the_second_chunk_keeps_the_first_but_not_the_receipt_or_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let mut store = hook_store(&path).with_winner_hook(Project {
        refuse: Some("second"),
        refuse_finish: false,
    });
    store.set_batch_rows(1);
    let update = mail(
        1,
        "receipt",
        vec![version("first", 1), version("second", 2)],
        None,
    );
    assert_eq!(store.apply(update.clone()), Err(Unavailable));
    assert_eq!(store.row_ids(None, 10).unwrap(), ["first"]);
    assert_eq!(store.state().unwrap().position.number, 0);
    assert!(!store.opened("receipt").unwrap());
    assert_eq!(store.mailbox_log(0, 0, 0).unwrap(), MailboxLog::default());
    drop(store);

    let mut store = open(&path).with_winner_hook(Project {
        refuse: None,
        refuse_finish: false,
    });
    store.set_batch_rows(1);
    store.apply(update).unwrap();
    assert_eq!(store.row_ids(None, 10).unwrap(), ["first", "second"]);
    assert_eq!(store.state().unwrap().position.number, 1);
    assert!(store.opened("receipt").unwrap());
    let ids = hook_events(&store)
        .into_iter()
        .map(|event| event.0)
        .collect::<Vec<_>>();
    assert_eq!(ids, ["first", "finished", "finished", "second", "finished"]);
}

#[test]
fn winner_hook_skips_local_edits_and_incoming_credit_or_hidden_changes() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = hook_store(&database(&dir)).with_winner_hook(Project {
        refuse: None,
        refuse_finish: false,
    });
    let private = version("row", 3);
    store.commit_local(None, private.clone(), false).unwrap();
    assert!(hook_events(&store).is_empty());
    store
        .apply(mail(1, "one", vec![version("row", 1)], None))
        .unwrap();
    store
        .apply(mail(2, "two", vec![version("row", 4)], None))
        .unwrap();
    store
        .apply(mail(3, "three", vec![version("row", 4)], None))
        .unwrap();
    assert_eq!(
        hook_events(&store),
        [
            ("finished".into(), None, None),
            ("row".into(), Some(3), Some(4)),
            ("finished".into(), None, None),
            ("finished".into(), None, None),
        ]
    );
}

#[test]
fn rereading_the_same_proved_file_row_makes_no_sqlite_writes() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = hook_store(&database(&dir)).with_winner_hook(Project {
        refuse: None,
        refuse_finish: false,
    });
    let part = Update::Merge {
        source: Some(Credit::File("the-same-proved-part".into())),
        versions: vec![version("row", 1)],
        carried: vec![],
    };
    store.apply(part.clone()).unwrap();
    let changes = |store: &SqliteStore| store.db.with_connection(|conn| conn.total_changes());
    let before = changes(&store);
    store.apply(part).unwrap();
    assert_eq!(changes(&store), before);
}

#[test]
fn winner_hook_sees_the_final_winner_of_its_id_and_earlier_ids_in_order() {
    struct FinalRows(Project);

    impl WinnerHook for FinalRows {
        fn changed(
            &self,
            tx: &Transaction<'_>,
            old: Option<&Version>,
            new: Option<&Version>,
        ) -> rusqlite::Result<()> {
            let z = version("z", 4);
            assert_eq!(get_row(tx, "z")?.winner(), new.filter(|v| v.id() == z.id()));
            assert_eq!(get_row(tx, "row")?.winner(), Some(&version("row", 3)));
            self.0.changed(tx, old, new)
        }

        fn finish(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
            self.0.finish(tx)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let mut store = hook_store(&database(&dir)).with_winner_hook(FinalRows(Project {
        refuse: None,
        refuse_finish: false,
    }));
    store.commit_local(None, version("row", 1), true).unwrap();
    store
        .apply(mail(
            1,
            "one",
            vec![version("row", 2), version("z", 4), version("row", 3)],
            None,
        ))
        .unwrap();
    assert_eq!(
        hook_events(&store),
        [
            ("row".into(), Some(1), Some(3)),
            ("z".into(), None, Some(4)),
            ("finished".into(), None, None),
        ]
    );
    assert_eq!(store.snapshot().unwrap().metadata().change, 4);
}

#[test]
fn a_stale_or_equal_second_version_does_not_report_another_winner() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = hook_store(&database(&dir)).with_winner_hook(Project {
        refuse: None,
        refuse_finish: false,
    });
    store.commit_local(None, version("row", 1), true).unwrap();
    store
        .apply(Update::Merge {
            source: None,
            versions: vec![version("row", 3), version("row", 2), version("row", 3)],
            carried: vec![],
        })
        .unwrap();
    assert_eq!(
        hook_events(&store),
        [
            ("row".into(), Some(1), Some(3)),
            ("finished".into(), None, None)
        ]
    );
    assert_eq!(store.snapshot().unwrap().metadata().change, 2);
}

#[test]
fn a_busy_writer_refuses_the_whole_update_and_the_same_update_can_retry() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let mut store = fresh(&path);
    let mut other = Connection::open(&path).unwrap();
    let lock = WriteBegin::Try.immediate(&mut other).unwrap();
    let update = mail(1, "one", vec![version("row", 2)], None);
    assert_eq!(store.apply(update.clone()), Err(Unavailable));
    assert_eq!(store.state().unwrap(), State::default());
    drop(lock);
    store.apply(update).unwrap();
    assert_eq!(store.state().unwrap().position.number, 1);
}
