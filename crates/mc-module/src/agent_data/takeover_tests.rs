use super::crash_tests::stopped_at;
use super::*;
use crate::agent_data::{
    crash::{Mode, Plan},
    restored_baseline,
};
use cortexkit_restore::folder::{Handoff, Restored};
use std::path::Path;

/// Renames a store file of a module that was dropped a moment ago. Its last
/// tasks may still hold a connection, and Windows refuses to rename a file
/// that is open. The sleep lets those tasks end.
async fn rename_closed(from: &Path, to: &Path) {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while let Err(error) = std::fs::rename(from, to) {
        let still_open = cfg!(windows) && error.raw_os_error() == Some(ERROR_SHARING_VIOLATION);
        assert!(
            still_open && std::time::Instant::now() < until,
            "{}: {error}",
            from.display()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

impl Machine {
    /// Place the backup exactly as startup sees it: two stores, no move files.
    async fn take_over(self, undo: Option<&Path>, this_computer: bool) -> Self {
        let Self {
            module,
            shared,
            db,
            dir,
        } = self;
        drop(module);
        crate::agent_data::crash::drain_store_work(&db).await;
        let journal = journal_file::folder(&db);
        if journal.exists() {
            std::fs::remove_dir_all(journal).unwrap();
        }
        // The move fixtures use the old name. The handoff places the module
        // store under mc.db and must not see the same file under both names.
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let old = dir.path().join(format!("context.db{suffix}"));
            if old.exists() {
                rename_closed(&old, &dir.path().join(format!("mc.db{suffix}"))).await;
            }
        }
        let db = dir.path().join("mc.db");
        let mut handoff = Handoff::new(crate::MODULE_ID, vec![]);
        handoff.this_computer = this_computer;
        if let Some(undo) = undo {
            handoff = handoff.with_undo(undo.to_str().unwrap());
        }
        Restored::write(dir.path(), &handoff, 1).unwrap();
        let (context, store) =
            crate::restore::open_at_test(&db, dir.path().join("sessions.db"), 100).unwrap();
        let module = crate::start::start(context, &db, true, |context, journal| {
            Module::with_journal(
                Mover(Arc::clone(&shared)),
                Settings::default(),
                Some(context),
                Some(store),
                journal,
                true,
            )
        })
        .unwrap();
        Self {
            module,
            shared,
            db,
            dir,
        }
    }

    fn backup_baseline(&self, session: &str) -> Option<String> {
        restored_baseline::read(&self.conn(), HARNESS, session).unwrap()
    }

    async fn confirm_restored_view(&self, session: &str) {
        use cortexkit_role_compaction::{
            notice::{Conditions, NoticeRequest},
            part::{Part, PartBody},
            read::{Cursor, Entry, Role},
            view::AppliedView,
        };

        let session = key(session);
        let state = self
            .module
            .inner
            .store
            .as_ref()
            .unwrap()
            .load(&session)
            .unwrap();
        let view = &state
            .unconfirmed
            .last()
            .expect("Setup offered a valid view")
            .view;
        let entry = self
            .shared
            .transcript
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_else(|| {
                Entry::new(
                    1,
                    "m1",
                    Role::User,
                    1,
                    vec![Part::new(
                        "p",
                        PartBody::Text {
                            text: "Continue the chat".into(),
                        },
                    )],
                )
            });
        let conditions = Conditions::new(
            ModelRef::new("test", "model"),
            100_000,
            1000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
        );
        let mut confirm = NoticeRequest::new(1, conditions).with_newest(Cursor::new(
            entry.ordinal,
            entry.mid.clone(),
            entry.digest.clone(),
        ));
        confirm.entries.push(entry);
        confirm.applied_view = Some(AppliedView::new(view.version, view.checksum.clone()));
        self.module.notice(&session, confirm).unwrap();
        self.module.idle(&session).await.unwrap();
    }
}

#[tokio::test]
async fn untouched_restored_chats_are_at_cut_but_new_rows_are_advanced() {
    let names = ["s1", "s2", "released"];
    let (a, b) = machines(&names);
    for session in names {
        seed(&a.conn(), session, PROJECT);
        seed(&b.conn(), session, OTHER_PROJECT);
    }
    b.conn().execute("UPDATE compartments SET title='old backup' WHERE session_id IN ('s1', 's2', 'released')", []).unwrap();
    b.conn().execute_batch(
        "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt, stage, session_id, harness, carrier, state, request_json, started_at)
           VALUES ('interrupted-second-turn', 'git:other', 'pub-s1', 1, 'turn_two', 's1', 'pi', 'ck-mc:previous', 'sending', '{}', 1);
         UPDATE memory_pending_facts SET state='in_flight', reserved_stage_key='interrupted-second-turn'
           WHERE publication_id='pub-s1' AND fact_index=0;
         INSERT INTO context_store_meta VALUES ('restored_baseline:stale', 'stale');"
    ).unwrap();
    let undo = tempfile::tempdir().unwrap();
    Journal::load(journal_file::path(&undo.path().join("mc.db")))
        .change(|contents| {
            let released = contents.session_mut(RUNNER, HARNESS, "released");
            released.released = Some(journal_file::Released {
                cut: "earlier-cut".into(),
                holder: "elsewhere".into(),
                holder_box: None,
                archive: None,
            });
            released.baseline = Some("project-neutral-v1:newer-than-backup".into());
        })
        .unwrap();
    a.send_out(CUT, &["s1", "released"]).await;
    a.send_out(BACK, &["s2"]).await;
    let b = b.take_over(Some(undo.path()), true).await;
    assert!(!b.module.journal().installed_sessions().contains(&key("s1")));
    assert!(b
        .module
        .journal()
        .streamed(&[(HARNESS.into(), "s1".into())])
        .is_empty());
    assert!(b.entry("s1").is_none());
    assert_eq!(b.gate("released"), Err("session_moved"));
    assert_eq!(b.entry("released").unwrap().baseline, None);
    assert_eq!(
        count(
            &b.conn(),
            "SELECT count(*) FROM context_store_meta WHERE key='restored_baseline:stale'"
        ),
        0
    );
    assert_eq!(count(&b.conn(), "SELECT count(*) FROM memory_pending_facts WHERE reserved_stage_key='interrupted-second-turn'"), 0);
    b.module.run_upkeep().await;
    b.conn()
        .execute(
            "UPDATE session_projects SET project_path='git:aliased' WHERE session_id='s1'",
            [],
        )
        .unwrap();
    assert_eq!(
        b.diverged(CUT, &["s1", "released"]).await.unwrap(),
        ["at_cut", "at_cut"]
    );
    assert_eq!(b.diverged(BACK, &["s2"]).await.unwrap(), ["at_cut"]);
    b.conn().execute(
        "INSERT INTO compartments(session_id,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,importance,created_at,harness)
         VALUES ('s2',3,30,39,'m-c','m-d','new here','content','p1',60,101,?1)", [HARNESS],
    ).unwrap();
    assert_eq!(b.diverged(BACK, &["s2"]).await.unwrap(), ["advanced"]);
    b.conn()
        .execute(
            "UPDATE compartments SET title='new here' WHERE session_id='released' AND sequence=2",
            [],
        )
        .unwrap();
    assert_eq!(b.diverged(CUT, &["released"]).await.unwrap(), ["advanced"]);
    b.conn()
        .execute(
            "UPDATE compartments SET title='old backup' WHERE session_id='released' AND sequence=2",
            [],
        )
        .unwrap();
    assert_eq!(
        code(&b.op("import", BACK, &["s2"]).await.unwrap_err()),
        "local_advanced"
    );
    b.op("import", CUT, &["s1", "released"]).await.unwrap();
    b.op("activate", CUT, &["s1", "released"]).await.unwrap();
    for session in ["s1", "released"] {
        assert_eq!(b.fingerprint(session), a.fingerprint(session));
        assert_eq!(b.backup_baseline(session), None);
        assert_eq!(b.gate(session), Ok(()));
    }
    assert!(b.backup_baseline("s2").is_some());
    crate::retire::delete::erase_chat(&mut b.conn(), "s2", HARNESS.to_owned(), None).unwrap();
    assert_eq!(b.backup_baseline("s2"), None);
}

#[tokio::test]
async fn background_text_scrub_keeps_a_quiet_backup_at_cut_until_setup() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    seed(&b.conn(), "s1", PROJECT);
    b.conn()
        .execute(
            "UPDATE memory_stage_attempts SET request_json=?1",
            [r#"{"prompt":"old prompt"}"#],
        )
        .unwrap();
    let undo = tempfile::tempdir().unwrap();
    let path = undo.path().join("mc.db");
    drop(ContextDb::create_for_tests(&path).unwrap());
    let old = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    seed(&old, "ordinary", PROJECT);
    old.execute(
        "UPDATE memory_stage_attempts SET request_json=?1",
        [r#"{"prompt":"ordinary"}"#],
    )
    .unwrap();
    drop(old);
    a.send_out(CUT, &["s1"]).await;
    let b = b.take_over(Some(undo.path()), false).await;
    assert_eq!(b.backup_baseline("ordinary"), None);
    let scrub = || {
        crate::summary::two_pass::stored_text::run_once_for_test(
            &b.db,
            b.module.journal(),
            2_000_000_000_000,
        )
        .unwrap()
    };
    let prompt = |session: &str| {
        b.conn().query_row(
        "SELECT json_extract(request_json, '$.prompt') FROM memory_stage_attempts WHERE session_id=?1", [session], |row| row.get::<_, Option<String>>(0),
    ).unwrap()
    };
    scrub();
    assert_eq!(prompt("s1").as_deref(), Some("old prompt"));
    assert_eq!(prompt("ordinary"), None);
    assert_eq!(b.diverged(CUT, &["s1"]).await.unwrap(), ["at_cut"]);
    b.setup("s1").unwrap();
    b.assert_setup_read("s1").await;
    assert_eq!(b.backup_baseline("s1"), None);
    assert_eq!(b.diverged(CUT, &["s1"]).await.unwrap(), ["advanced"]);
    scrub();
    assert_eq!(prompt("s1"), None);
}

#[tokio::test]
async fn restoring_a_frozen_source_unreserves_its_facts_and_allows_use_and_a_new_cut() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.op("prepare", CUT, &["s1"]).await.unwrap();
    assert_eq!(
        a.conn()
            .query_row(
                "SELECT count(*) FROM memory_pending_facts WHERE reserved_stage_key=?1",
                [crate::agent_data::moved::reservation(CUT)],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
    let a = a.take_over(None, false).await;
    assert_eq!(count(&a.conn(), "SELECT count(*) FROM memory_pending_facts WHERE publication_id='pub-s1' AND state='retryable' AND reserved_stage_key IS NULL"), 1);
    assert_eq!(a.gate("s1"), Ok(()));
    assert_eq!(
        crate::agent_data::outgoing::owner(&a.conn(), HARNESS, "s1").unwrap(),
        None
    );
    a.setup("s1").unwrap();
    a.assert_setup_read("s1").await;
    a.confirm_restored_view("s1").await;
    a.op("prepare", BACK, &["s1"]).await.unwrap();
}

#[tokio::test]
async fn take_over_a_claim_without_applied_batches_unclaims_the_untouched_chat() {
    interrupted_install("activate claimed", false).await;
}

#[tokio::test]
async fn take_over_a_ready_install_without_applied_batches_unclaims_the_untouched_chat() {
    interrupted_install("commit stage/ready", false).await;
}

#[tokio::test]
async fn take_over_a_partial_install_replays_its_batches_and_clears_the_old_view() {
    interrupted_install("commit agent_data/insert/compartments", false).await;
}

#[tokio::test]
async fn take_over_a_partial_install_with_missing_batches_enters_use_without_a_baseline() {
    interrupted_install("commit agent_data/insert/compartments", true).await;
}

async fn interrupted_install(at: &str, missing: bool) {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    seed(&b.conn(), "s1", PROJECT);
    a.conn().execute("UPDATE compartments SET start_message_id='m' || start_message, end_message_id='m' || end_message", []).unwrap();
    b.conn()
        .execute(
            "UPDATE compartments SET title='old local' WHERE session_id='s1'",
            [],
        )
        .unwrap();
    let old = b.marked_fingerprint("s1");
    b.module
        .inner
        .store
        .as_ref()
        .unwrap()
        .save(
            &key("s1"),
            &crate::store::Durable {
                version: 74,
                ..Default::default()
            },
        )
        .unwrap();
    b.module
        .journal()
        .change(|contents| {
            contents.session_mut(RUNNER, HARNESS, "s1").baseline = Some(old.clone());
        })
        .unwrap();
    a.send_out(CUT, &["s1"]).await;
    b.op("import", CUT, &["s1"]).await.unwrap();
    let plan = Plan::at(at, 0, Mode::Crash);
    assert!(stopped_at(&plan, b.op("activate", CUT, &["s1"]))
        .await
        .is_none());
    crate::agent_data::crash::drain_store_work(&b.db).await;
    if missing {
        assert!(
            b.conn()
                .execute(
                    "DELETE FROM schema_migrations_meta WHERE key GLOB (?1 || '*')",
                    [format!(
                        "{}{}",
                        crate::move_batches::BATCH_PREFIX,
                        crate::agent_data::install::KEY_PREFIX
                    )],
                )
                .unwrap()
                > 0
        );
    }
    let b = b.take_over(None, false).await;
    let owner = crate::agent_data::install::owner(&b.conn(), HARNESS, "s1").unwrap();
    assert_eq!(owner, None);
    if missing {
        assert_eq!(b.backup_baseline("s1"), None);
        assert_eq!(count(&b.conn(), "SELECT count(*) FROM memory_pending_facts WHERE reserved_stage_key LIKE 'agent-data:%'"), 0);
        use cortexkit_role_compaction::part::{Part, PartBody};
        use cortexkit_role_compaction::read::{Entry, Role};
        *b.shared.transcript.lock().unwrap() = (1..=40)
            .map(|ordinal| {
                Entry::new(
                    ordinal,
                    format!("m{ordinal}"),
                    Role::User,
                    ordinal,
                    vec![Part::new(
                        "p",
                        PartBody::Text {
                            text: "A recovered message".into(),
                        },
                    )],
                )
            })
            .collect();
        b.setup("s1").unwrap();
        b.assert_setup_read("s1").await;
        assert!(
            b.shared
                .view_offers
                .load(std::sync::atomic::Ordering::Relaxed)
                > 0
        );
        assert!(b.fingerprint("s1").rows > 0);
        b.confirm_restored_view("s1").await;
        b.send_out(BACK, &["s1"]).await;
        return;
    }
    let had_started = at.starts_with("commit agent_data/");
    let expected = if had_started {
        a.marked_fingerprint("s1")
    } else {
        old
    };
    assert_eq!(b.marked_fingerprint("s1"), expected);
    assert_eq!(b.backup_baseline("s1"), Some(expected));
    assert_eq!(
        b.module
            .inner
            .store
            .as_ref()
            .unwrap()
            .load(&key("s1"))
            .is_none(),
        had_started
    );
    assert_eq!(b.diverged(CUT, &["s1"]).await.unwrap(), ["at_cut"]);
}
