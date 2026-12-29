//! The session keeps every summary's index entry, and full rows only for the
//! summaries newer than every baseline it may still render `m[1]` against.
//! A fold reads the others from `context.db`; a refresh renders the newer
//! ones from memory, byte for byte as before; a read that fails while a view
//! is built keeps the head as shown. Its baselines share one `m[0]` text,
//! after a restart too.

use super::head_bytes_tests::{add_summary, execute, head};
use super::*;

#[tokio::test]
async fn search_uses_the_old_cut_until_the_runner_applies_the_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = head(dir.path());
    session.preset = crate::catalog::Preset::Head;
    let (_, client, _, _, _) = fixture();
    session.db.as_ref().unwrap().with_connection(|conn| {
        crate::search::messages::index(conn, "mock", "s1", session.index.entries()).unwrap();
    });
    let applied = build(&mut session, &settings).unwrap();
    assert_eq!(session.cut, Some(12));

    publish(&mut session, 4, "Newer work on the reader.");
    session.fold_due = true;
    let pending = session.build(&settings, None, false, None).0.unwrap();
    session.accept(pending.clone());
    session.runner_holds(pending.version);
    assert_eq!(session.cut, Some(16));
    assert_eq!(session.applied_copy().unwrap().version, applied.version);
    assert!(session
        .index
        .entries()
        .iter()
        .any(|entry| entry.ordinal == 16));

    let input = serde_json::json!({"query":"m16", "sources":["message"]});
    let before = session
        .tool(&client, &settings, "ctx_search", &input)
        .await
        .unwrap();
    assert!(
        !before.contains("ordinal=16") && before.contains("1 raw-message match is visible"),
        "{before}"
    );
    session.settle_unconfirmed(
        Some(&AppliedView::new(pending.version, pending.checksum)),
        &[],
    );
    let after = session
        .tool(&client, &settings, "ctx_search", &input)
        .await
        .unwrap();
    assert!(
        after.contains("ordinal=16") && !after.contains("already in your context"),
        "{after}"
    );
}

#[tokio::test]
async fn search_counts_spoken_tool_words_as_visible_after_only_its_attachment_is_removed() {
    use cortexkit_role_compaction::part::{
        Attachment, AttachmentItem, FileMedia, ToolPart, ToolStatus,
    };

    let dir = tempfile::tempdir().unwrap();
    let (mut session, client, _, _, settings) = fixture();
    let body = ToolPart::new(
        "say-1",
        "say",
        serde_json::json!({"text":"The wisteria is flowering."}),
        ToolStatus::Completed,
    )
    .with_attachments(vec![Attachment::new(
        "image",
        AttachmentItem::File(FileMedia::inline("image/png", Some(10))),
    )]);
    let entry = Entry::new(
        1,
        "spoken",
        Role::Assistant,
        1,
        vec![Part::new("p", PartBody::Tool(body))],
    );
    let expect = entry.parts[0].digest.clone();
    set_search_transcript(&mut session, dir.path(), [entry, text(2, "next")]);
    let view = session.seal_unchecked(vec![EditOp::Replace {
        mid: "spoken".into(),
        part: "p".into(),
        field: "attachments".into(),
        value: serde_json::json!([]),
        expect,
    }]);
    session.accept(view.clone());
    session.settle_unconfirmed(Some(&AppliedView::new(view.version, view.checksum)), &[]);
    let input = serde_json::json!({"query":"wisteria", "sources":["message"]});
    let answer = session
        .tool(&client, &settings, "ctx_search", &input)
        .await
        .unwrap();
    assert!(
        !answer.contains("ordinal=1") && answer.contains("1 raw-message match is visible"),
        "{answer}"
    );
}

#[tokio::test]
async fn search_finds_a_wholly_dropped_message_but_not_its_visible_neighbor() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, client, _, _, settings) = fixture();
    let removed = assistant_text(1, "Wisteria roots need dry soil.");
    let drop = EditOp::Drop {
        mid: removed.mid.clone(),
        part: None,
    };
    set_search_transcript(
        &mut session,
        dir.path(),
        [removed, text(2, "Wisteria flowers hang from the trellis.")],
    );
    let view = session.seal_unchecked(vec![drop]);
    session.accept(view.clone());
    session.settle_unconfirmed(Some(&AppliedView::new(view.version, view.checksum)), &[]);
    let input = serde_json::json!({"query":"wisteria", "sources":["message"]});
    let answer = session
        .tool(&client, &settings, "ctx_search", &input)
        .await
        .unwrap();
    assert!(
        answer.contains("ordinal=1") && !answer.contains("ordinal=2"),
        "{answer}"
    );
    assert!(
        answer.contains("1 raw-message match is visible"),
        "{answer}"
    );
}

fn set_search_transcript(session: &mut Session, directory: &std::path::Path, entries: [Entry; 2]) {
    let db = ContextDb::create_for_tests(&directory.join("context.db")).unwrap();
    db.with_connection(|conn| {
        crate::search::messages::index(conn, "mock", "s1", &entries).unwrap();
    });
    session.db = Some(Arc::new(db));
    session.index.extend(entries);
}

#[tokio::test]
async fn search_after_a_cut_returns_only_the_dropped_parts_of_a_message() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = head(dir.path());
    session.preset = crate::catalog::Preset::Head;
    let (_, client, _, _, _) = fixture();
    let mut entry = assistant_text(61, "wisteria");
    let mut visible = Part::new(
        "visible",
        PartBody::Text {
            text: "rhododendron".into(),
        },
    );
    visible.tag = Some(63);
    entry.parts.push(visible);
    session.index.extend([entry, text(62, "next")]);
    session.db.as_ref().unwrap().with_connection(|conn| {
        crate::search::messages::index(conn, "mock", "s1", session.index.entries()).unwrap();
    });
    assert_eq!(
        session
            .ctx_reduce(&client, &serde_json::json!({"drop":"61"}))
            .await
            .unwrap(),
        "1 tag stamped."
    );
    let view = session.build(&settings, None, false, None).0.unwrap();
    session.accept(view.clone());
    session.runner_holds(view.version);
    let visible_query = serde_json::json!({"query":"rhododendron", "sources":["message"]});
    let query = serde_json::json!({"query":"wisteria", "sources":["message"]});
    // Until the runner confirms its first view, a request may be rendered
    // with it or without it: only what both show is hidden from a search.
    let both = session
        .tool(&client, &settings, "ctx_search", &visible_query)
        .await
        .unwrap();
    assert!(
        !both.contains("ordinal=61") && both.contains("already in your context"),
        "{both}"
    );
    let dropped = session
        .tool(&client, &settings, "ctx_search", &query)
        .await
        .unwrap();
    assert!(dropped.contains("ordinal=61"), "{dropped}");
    session.settle_unconfirmed(Some(&AppliedView::new(view.version, view.checksum)), &[]);
    assert_eq!(session.cut, Some(12));
    assert!(session.edited(session.cut).covers("wisteria", "p"));

    let dropped = session
        .tool(&client, &settings, "ctx_search", &query)
        .await
        .unwrap();
    assert!(dropped.contains("ordinal=61"), "{dropped}");
    assert!(
        !dropped.contains("rhododendron") && !dropped.contains("already in your context"),
        "{dropped}"
    );

    let empty = std::collections::BTreeMap::new();
    let scope = session.search_scope(&settings, &empty);
    let prepared = session.db.as_ref().unwrap().with_connection(|conn| {
        crate::search::prepare(conn, &mut Default::default(), &scope, &query, Some(10)).unwrap()
    });
    assert_eq!(prepared.candidates().len(), 1);
    assert!(!prepared.candidates()[0].contains("rhododendron"));

    let shown = session
        .tool(&client, &settings, "ctx_search", &visible_query)
        .await
        .unwrap();
    assert!(!shown.contains("ordinal=61"), "{shown}");
    assert!(
        shown.contains("1 raw-message match is visible in the applied view"),
        "{shown}"
    );
    let summarized = session
        .tool(
            &client,
            &settings,
            "ctx_search",
            &serde_json::json!({"query":"m1", "sources":["message"]}),
        )
        .await
        .unwrap();
    assert!(
        summarized.contains("ordinal=1 "),
        "the summary does not contain the raw message: {summarized}"
    );
}

/// A young chat, or a worker that never needed a clean-up, has every message
/// in its requests. A search that returned them would answer with the very
/// question it was asked for.
#[tokio::test]
async fn search_in_a_chat_without_a_view_returns_none_of_its_own_messages() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, client, _, _, settings) = fixture();
    session.index.extend([text(1, "where is the wisteria?")]);
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        crate::search::messages::index(conn, "mock", "s1", session.index.entries()).unwrap();
    });
    session.db = Some(Arc::new(db));
    let query = serde_json::json!({"query":"wisteria", "sources":["message"]});
    let mut found = vec![];
    let unknown: [fn(&mut Session, bool); 5] = [
        |_, _| (),
        |session, on| session.marker_possible = on,
        |session, on| session.latest_unknown = on,
        |session, on| session.suspended = on,
        |session, on| session.tools_only = on,
    ];
    for state in unknown {
        state(&mut session, true);
        let reply = session
            .tool(&client, &settings, "ctx_search", &query)
            .await
            .unwrap();
        state(&mut session, false);
        found.push(reply.contains("ordinal=1"));
    }
    assert_eq!(found, [false, true, true, true, true]);
}

#[tokio::test]
async fn search_suppresses_a_memory_only_after_the_runner_applies_its_head() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, mut settings) = head(dir.path());
    session.preset = crate::catalog::Preset::Head;
    settings.memory_enabled = true;
    settings.memory_budget_tokens = 2000;
    let (_, client, _, _, _) = fixture();
    let query = serde_json::json!({"query":"kebab", "sources":["memory"]});
    let before = session
        .tool(&client, &settings, "ctx_search", &query)
        .await
        .unwrap();
    assert!(before.contains("Files are kebab-case."), "{before}");
    let view = session.build(&settings, None, false, None).0.unwrap();
    let version = view.version;
    let checksum = view.checksum.clone();
    session.accept(view);
    session.runner_holds(version);
    assert!(session.applied_copy().is_none());
    assert!(shown(&session, head::M0_ID).contains("Files are kebab-case."));
    let pending = session
        .tool(&client, &settings, "ctx_search", &query)
        .await
        .unwrap();
    assert!(pending.contains("Files are kebab-case."), "{pending}");
    assert!(!pending.contains("already visible"), "{pending}");

    session.settle_unconfirmed(Some(&AppliedView::new(version, checksum)), &[]);
    let applied = session
        .tool(&client, &settings, "ctx_search", &query)
        .await
        .unwrap();
    assert!(!applied.contains("Files are kebab-case."), "{applied}");
    assert!(applied.contains("already visible"), "{applied}");

    execute(&session, "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,importance,first_seen_at,created_at,updated_at,last_seen_at)
        VALUES(101,'project','own','swe:naming','NAMING','Use wisteria for fixtures.','h101',70,1,1,1,1)");
    publish(&mut session, 4, "Work that landed after the prior view.");
    let next = session.build(&settings, None, false, None).0.unwrap();
    session.accept(next.clone());
    session.runner_holds(next.version);
    let already = session
        .tool(&client, &settings, "ctx_search", &query)
        .await
        .unwrap();
    assert!(
        already.contains("already visible") && !already.contains("Files are kebab-case."),
        "{already}"
    );
    let new_query = serde_json::json!({"query":"wisteria", "sources":["memory"]});
    let new_memory = session
        .tool(&client, &settings, "ctx_search", &new_query)
        .await
        .unwrap();
    assert!(
        new_memory.contains("Use wisteria for fixtures."),
        "{new_memory}"
    );
    session.settle_unconfirmed(Some(&AppliedView::new(next.version, next.checksum)), &[]);
    let new_memory = session
        .tool(&client, &settings, "ctx_search", &new_query)
        .await
        .unwrap();
    assert!(
        !new_memory.contains("Use wisteria for fixtures.")
            && new_memory.contains("already visible"),
        "{new_memory}"
    );
}

#[tokio::test]
async fn search_reports_an_index_owned_by_a_different_harness_without_reading_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, client, _, _, settings) = fixture();
    session.index.extend([text(1, "unrelated")]);
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        let other = [text(1, "other"), text(2, "wisteria contract wording")];
        crate::search::messages::index(conn, "pi", "s1", &other).unwrap();
    });
    session.db = Some(Arc::new(db));
    let query = serde_json::json!({"query":"wisteria", "sources":["message"]});
    for owner in ["pi", "mock"] {
        // The progress record can still name this harness when an old writer
        // mixed source rows from another one into the index.
        session.db.as_ref().unwrap().with_connection(|conn| {
            conn.execute(
                "UPDATE message_history_index SET harness=?1 WHERE session_id='s1'",
                [owner],
            )
            .unwrap();
        });
        let reply = session
            .tool(&client, &settings, "ctx_search", &query)
            .await
            .unwrap();
        assert!(!reply.contains("contract wording"), "{reply}");
        assert!(
            reply.contains("older messages can't be searched for this chat"),
            "{reply}"
        );
    }
}

#[test]
fn indexing_a_chat_does_not_replace_the_rows_owned_by_a_different_harness() {
    let mut conn = ContextDb::fresh_in_memory();
    let append = |conn: &mut rusqlite::Connection, harness: &str, body| {
        crate::search::messages::index(conn, harness, "s1", &[text(1, body)]).unwrap();
    };
    let indexed = |conn: &rusqlite::Connection| {
        conn.query_row("SELECT harness,content FROM message_history_index JOIN message_history_fts USING(session_id) WHERE session_id='s1'", [], |row| Ok((row.get::<_, String>(0)?,row.get::<_,String>(1)?))).unwrap()
    };
    append(&mut conn, "pi", "original words");
    assert_eq!(indexed(&conn), ("pi".into(), "original words".into()));
    append(&mut conn, "mock", "different words");
    assert_eq!(indexed(&conn), ("pi".into(), "original words".into()));
    crate::search::messages::reconcile_for_move_test(
        &mut conn,
        "mock",
        "s1",
        &[text(1, "reconciled words")],
    )
    .unwrap();
    assert_eq!(indexed(&conn), ("pi".into(), "original words".into()));
    crate::search::messages::forget_from(&mut conn, "mock", "s1", 1).unwrap();
    assert_eq!(indexed(&conn), ("pi".into(), "original words".into()));
    append(&mut conn, "pi", "original chat can still write");
    assert_eq!(
        indexed(&conn),
        ("pi".into(), "original chat can still write".into())
    );

    conn.execute(
        "DELETE FROM message_history_index WHERE session_id='s1'",
        [],
    )
    .unwrap();
    append(&mut conn, "mock", "attempted claim of an ownerless row");
    assert_eq!(
        crate::search::messages::index_owner(&conn, "s1").unwrap(),
        None
    );
    assert_eq!(
        conn.query_row(
            "SELECT content FROM message_history_fts WHERE session_id='s1'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "original chat can still write"
    );
}

/// Build a view, accept it, and confirm it as applied.
fn build(session: &mut Session, settings: &Settings) -> Option<View> {
    let (view, _) = session.build(settings, None, false, None);
    if let Some(view) = &view {
        session.accept(view.clone());
        session.settle_unconfirmed(
            Some(&AppliedView::new(view.version, view.checksum.clone())),
            &[],
        );
    }
    view
}

/// The text the latest view inserts as the head message `id`.
fn shown(session: &Session, id: &str) -> String {
    session
        .latest
        .as_ref()
        .unwrap()
        .edits
        .iter()
        .find_map(|edit| match &edit.op {
            EditOp::Insert { message, .. } if message.id == id => Some(message.texts.join("\n")),
            _ => None,
        })
        .unwrap()
}

/// Publish summary `sequence` the way a summarizer run does: stored in
/// `context.db`, then appended to the session's list.
fn publish(session: &mut Session, sequence: i64, body: &str) {
    add_summary(session, sequence, body);
    let row = session
        .db
        .as_ref()
        .unwrap()
        .compartments("mock", "s1")
        .unwrap()
        .into_iter()
        .find(|row| row.sequence == sequence)
        .unwrap();
    session.summaries.extend([row]);
    session.summary_unshown = true;
}

#[test]
fn only_summaries_newer_than_the_baseline_stay_in_memory() {
    let dir = scratch("held-summaries");
    let (mut session, settings) = head(&dir);
    assert_eq!(session.summaries.held(), 3, "loading holds every row");
    build(&mut session, &settings).expect("the first render");
    publish(&mut session, 4, "Newer work on the reader.");
    let revision = session.summaries.revision();
    build(&mut session, &settings).expect("m[1] shows summary 4");
    // The fold's baseline shows 1-3; m[1] shows 4 from memory.
    assert_eq!(session.summaries.len(), 4);
    assert_eq!(session.summaries.held(), 1);
    assert_eq!(
        session.summaries.revision(),
        revision,
        "letting text go changes no summary"
    );
    assert!(shown(&session, head::M1_ID).contains("Summary 4: Newer work on the reader."));

    // A restart restores the baseline, and holds only what it needs.
    let store = crate::store::Store::open(&dir.join("sessions.db")).unwrap();
    store.save(&session.key, &session.durable()).unwrap();
    let (mut restored, _, _, _, _) = fixture();
    restored.db = session.db.clone();
    restored.features.summarizer = true;
    restored.load_summaries();
    assert_eq!(restored.summaries.held(), 4);
    restored.restore(store.load(&session.key).unwrap());
    assert_eq!(restored.summaries.held(), 1);
    drop((session, restored, store));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_refresh_shows_what_it_showed_and_a_fold_reads_older_text_from_context_db() {
    let dir = scratch("held-summaries-bytes");
    let (mut session, settings) = head(&dir);
    build(&mut session, &settings).expect("the first render");
    publish(&mut session, 4, "Newer work on the reader.");
    build(&mut session, &settings).expect("m[1] shows summary 4");
    let m1 = shown(&session, head::M1_ID);
    // The fixture writes message n at n milliseconds after the epoch.
    assert!(m1.contains("## 13-16 · 1970-01-01 · Work 4"), "{m1}");

    // Another writer edits summary 4, which `m[1]` shows, and summary 1,
    // which only `m[0]` shows.
    execute(
        &session,
        "UPDATE compartments SET title='Edited title '||sequence, content='Edited '||sequence,
            p1='Edited '||sequence WHERE sequence IN (1, 4);",
    );
    publish(&mut session, 5, "Newer work on the writer.");
    build(&mut session, &settings).expect("m[1] shows summary 5 too");
    let five = session.summary_rows().unwrap().pop().unwrap();
    // Headed with the days `m[1]` recorded for it.
    let days = session
        .baseline
        .as_ref()
        .unwrap()
        .newer_days
        .as_ref()
        .unwrap()[&5]
        .days()
        .cloned()
        .expect("summary 5's messages have times");
    let mut five = crate::summary::render::DecayRenderCompartment::from(&five);
    five.start_date = Some(days.start);
    five.end_date = Some(days.end);
    let five = crate::summary::render::render_compartment_at_tier(&five, 1);
    assert_eq!(
        shown(&session, head::M1_ID),
        m1.replace(
            "\n</new-compartments>",
            &format!("\n\n{five}\n</new-compartments>")
        ),
        "a refresh keeps what m[1] showed, byte for byte"
    );

    // A fold renders m[0] again: summaries the session no longer holds come
    // from context.db as it is now, the ones m[1] showed as it showed them.
    // The cut let their messages go, and this session has no sessions.db to
    // save their times in (every running session has one), so the fold
    // finds no day for them: m[0] dates from the stores and the messages
    // the session still holds, not from what m[1] showed.
    session.fold_due = true;
    build(&mut session, &settings).expect("a fold");
    let m0 = shown(&session, head::M0_ID);
    assert!(m0.contains("## 1-4 · Edited title 1"), "{m0}");
    assert!(m0.contains("## 13-16 · Work 4"), "{m0}");
    assert!(m0.contains("## 17-20 · Work 5"), "{m0}");
    drop(session);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A fold whose read of `context.db` fails keeps the head as shown, and
/// the next pass reads again.
#[test]
fn a_fold_whose_summaries_cannot_be_read_keeps_the_head_as_shown() {
    let dir = scratch("held-summaries-unreadable");
    let (mut session, settings) = head(&dir);
    build(&mut session, &settings).expect("the first render");
    publish(&mut session, 4, "Newer work on the reader.");
    build(&mut session, &settings).expect("m[1] shows summary 4");
    let (m0, m1) = (shown(&session, head::M0_ID), shown(&session, head::M1_ID));
    // Summaries 1-3 are no longer held, and their table can't be read.
    execute(
        &session,
        "ALTER TABLE compartments RENAME TO compartments_away;",
    );
    session.fold_due = true;
    let (ops, log) = crate::test_log::logged(|| session.render_head(&settings));
    assert!(session.next_baseline.is_none(), "no new baseline");
    let texts: Vec<String> = ops
        .iter()
        .filter_map(|op| match op {
            EditOp::Insert { message, .. } => Some(message.texts.join("\n")),
            _ => None,
        })
        .collect();
    assert_eq!(texts, [m0, m1]);
    assert!(
        log.contains("history head kept as shown session=s1 reason=reading summaries: "),
        "{log}"
    );
    assert!(session.summaries_missing.is_none(), "nothing to reload");

    execute(
        &session,
        "ALTER TABLE compartments_away RENAME TO compartments;",
    );
    build(&mut session, &settings).expect("the fold lands");
    assert!(!session.fold_due);
    assert!(shown(&session, head::M0_ID).contains("## 13-16 · Work 4"));
    drop(session);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Another writer deletes the newest summary after the session let its
/// text go. The session reads its summaries from `context.db` again: the
/// cut moves back to where they now end, the transcript is read again from
/// there, and the next view moves the cut back and folds, keeping the
/// earlier views' edits. It is the one rebuild the deletion causes.
#[test]
fn the_newest_summary_deleted_elsewhere_moves_the_cut_back_and_keeps_earlier_edits() {
    let dir = scratch("held-summaries-newest-deleted");
    let (mut session, settings) = head(&dir);
    build(&mut session, &settings).expect("the first render");
    publish(&mut session, 4, "Newer work on the reader.");
    build(&mut session, &settings).expect("m[1] shows summary 4");
    session.fold_due = true;
    build(&mut session, &settings).expect("a fold takes summary 4 into m[0]");
    assert_eq!(session.cut, Some(16));
    // An earlier edit every later view carries.
    let dropped = EditOp::Drop {
        mid: "m40".into(),
        part: Some("p".into()),
    };
    let view = session.seal_unchecked(vec![dropped.clone()]);
    session.accept(view.clone());
    session.settle_unconfirmed(
        Some(&AppliedView::new(view.version, view.checksum.clone())),
        &[],
    );

    execute(&session, "DELETE FROM compartments WHERE sequence = 4;");
    session.fold_due = true;
    let (view, log) = crate::test_log::logged(|| build(&mut session, &settings));
    assert!(view.is_none(), "the head stays as shown");
    assert!(
        log.contains("history head kept as shown session=s1 reason=summaries [4] are not in mc.db"),
        "{log}"
    );
    // The next build reads the summaries again. The cut moves back past
    // what the index holds, so the transcript is read again first.
    let (view, log) = crate::test_log::logged(|| build(&mut session, &settings));
    assert!(view.is_none());
    assert!(
        log.contains("some summaries are no longer in mc.db; the session reads its summaries from there again session=s1 missing_ids=[4]"),
        "{log}"
    );
    assert_eq!(session.summaries.len(), 3);
    assert_eq!(session.cut, Some(12));
    assert!(!session.index_ready);
    // The transcript from the cut on, as the next notice reads it.
    session
        .index
        .extend((12..=60).map(|n| text(n, &format!("m{n}"))));
    session.index_ready = true;
    let view = build(&mut session, &settings).expect("the view that moves the cut back");
    assert!(
        view.edits.iter().any(|edit| edit.op == dropped),
        "the earlier drop stays"
    );
    assert!(view.edits.iter().any(|edit| edit.op
        == EditOp::Cut {
            through: "m12".into()
        }));
    assert!(!session.fold_due);
    let m0 = shown(&session, head::M0_ID);
    assert!(
        m0.contains("## 9-12 · Work 3") && !m0.contains("Work 4"),
        "{m0}"
    );
    assert!(
        build(&mut session, &settings).is_none(),
        "nothing else rebuilds"
    );
    drop(session);
    std::fs::remove_dir_all(dir).unwrap();
}

/// After a restart, the session's baseline and an unconfirmed view's
/// before-state share one `m[0]` text, as they did before it.
#[test]
fn a_restore_keeps_one_copy_of_the_head_text() {
    let dir = scratch("held-summaries-m0");
    let (mut session, settings) = head(&dir);
    build(&mut session, &settings).expect("the first render");
    publish(&mut session, 4, "Newer work on the reader.");
    // A view that refreshes m[1], not yet confirmed: its before-state keeps
    // the baseline it replaced, with the same m[0].
    let (view, _) = session.build(&settings, None, false, None);
    session.accept(view.expect("m[1] shows summary 4"));
    let before = session.unconfirmed[0].before.baseline.clone().unwrap();
    let current = session.baseline.clone().unwrap();
    assert!(!Arc::ptr_eq(&before, &current));
    assert!(Arc::ptr_eq(&before.m0, &current.m0));

    let store = crate::store::Store::open(&dir.join("sessions.db")).unwrap();
    store.save(&session.key, &session.durable()).unwrap();
    let (mut restored, _, _, _, _) = fixture();
    restored.db = session.db.clone();
    restored.features.summarizer = true;
    restored.load_summaries();
    restored.restore(store.load(&session.key).unwrap());
    let before = restored.unconfirmed[0].before.baseline.clone().unwrap();
    let current = restored.baseline.clone().unwrap();
    assert_eq!(before.m0, current.m0);
    assert!(Arc::ptr_eq(&before.m0, &current.m0), "one copy of m[0]");
    drop((session, restored, store));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A search leaves out the summaries that the model already sees. A view that
/// waits for its confirmation hasn't changed what it sees.
#[test]
fn a_search_goes_by_the_head_that_is_applied() {
    let dir = scratch("held-summaries-search");
    let (mut session, settings) = head(&dir);
    let seen = |session: &Session| {
        let empty = std::collections::BTreeMap::new();
        session.search_scope(&settings, &empty).visible_summaries
    };
    build(&mut session, &settings).expect("the first render");
    let first = seen(&session);
    assert_eq!(first.len(), 3);

    publish(&mut session, 4, "Newer work on the reader.");
    let (view, _) = session.build(&settings, None, false, None);
    let view = view.expect("m[1] shows summary 4");
    session.accept(view.clone());
    assert_eq!(seen(&session), first, "the model doesn't see summary 4 yet");
    session.settle_unconfirmed(
        Some(&AppliedView::new(view.version, view.checksum.clone())),
        &[],
    );
    assert_eq!(seen(&session).len(), 4);

    // Keep summary 1 in full but show only the title of summary 2. Both
    // stored summaries contain the query; only summary 2 should come back.
    let head = Arc::make_mut(session.baseline.as_mut().unwrap());
    let mut items = head.summary_items.to_vec();
    items
        .iter_mut()
        .find(|item| item.compartment_id == "2")
        .unwrap()
        .tier = 5;
    head.summary_items = crate::summary::head::SummaryItems::new(items);
    let empty = std::collections::BTreeMap::new();
    let scope = session.search_scope(&settings, &empty);
    let search = session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            crate::search::prepare(
                conn,
                &mut Default::default(),
                &scope,
                &serde_json::json!({"query": "diagnostics", "sources": ["message"]}),
                Some(10),
            )
        })
        .unwrap();
    assert_eq!(search.results(), 1);
    assert!(
        search.candidates()[0].contains("Work 2"),
        "{:?}",
        search.candidates()
    );
    drop(session);
    std::fs::remove_dir_all(dir).unwrap();
}

/// How long a fold takes to read the text of 3,700 summaries back from
/// `context.db`, about as many as the largest head measured holds, with
/// tiers of the measured average sizes, and to find the days of their
/// headings: the first half of the messages' times from the times saved in
/// `sessions.db`, the rest from the message search index. It prints the times;
/// run it with `--release --ignored --nocapture` for numbers worth
/// comparing.
#[test]
#[ignore = "a measurement; run it explicitly"]
fn a_fold_reads_3700_summaries_back() {
    const SUMMARIES: i64 = 3_700;
    const HOUR: i64 = 3_600_000;
    let dir = scratch("held-summaries-3700");
    let (mut session, _, _, _, settings) = fixture();
    let db = ContextDb::create_for_tests(&dir.join("context.db")).unwrap();
    session.db = Some(Arc::new(db));
    session.features.summarizer = true;
    let store = crate::store::Store::open(&dir.join("sessions.db")).unwrap();
    let saved: Vec<crate::app_read::IndexRow> = (1..=SUMMARIES * 2)
        .map(|n| crate::app_read::IndexRow {
            mid: format!("m{n}"),
            ordinal: n as u64,
            at_ms: (1_772_323_200_000 + n * HOUR) as u64,
        })
        .collect();
    store.save_app_index(&session.key, &saved, None).unwrap();
    session.store = Some(Arc::new(store));
    let words =
        "Traced the notice through the summary due check and kept the cached prefix stable. ";
    session.db.as_ref().unwrap().with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for n in SUMMARIES * 2 + 1..=SUMMARIES * 4 {
            tx.execute(
                "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid, message_time_ms) VALUES ('s1', ?1, ?1, ?2)",
                rusqlite::params![n, 1_772_323_200_000 + n * HOUR],
            )
            .unwrap();
        }
        for sequence in 1..=SUMMARIES {
            let (start, end) = (sequence * 4 - 3, sequence * 4);
            let p1 = format!("{sequence}: {}", words.repeat(28));
            tx.execute(
                "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, p1, p2, p3, p4, importance, created_at, harness) VALUES ('s1', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9, ?10, ?11, ?1, 'mock')",
                rusqlite::params![
                    sequence,
                    start,
                    end,
                    format!("m{start}"),
                    format!("m{end}"),
                    format!("Work {sequence} on the reader and the writer"),
                    p1,
                    words.repeat(10),
                    words.repeat(3),
                    words,
                    30 + sequence * 7 % 50,
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    });
    session.load_summaries();
    // The first render folds every summary into the baseline.
    session.render_head(&settings);
    session.baseline = session.next_baseline.take();
    let from_memory = session.baseline.as_ref().unwrap().m0.clone();
    assert_eq!(session.summaries.held(), SUMMARIES as usize);
    // The next render lets their text go: the baseline shows them all.
    session.fold_due = true;
    let started = std::time::Instant::now();
    session.render_head(&settings);
    let first_fold = started.elapsed();
    assert_eq!(session.summaries.held(), 0);
    let base = session.next_baseline.clone().expect("the fold renders");
    assert_eq!(base.through_sequence, SUMMARIES);
    assert_eq!(base.m0, from_memory, "text read back renders the same m[0]");
    assert!(
        base.m0.contains("## 14797-14800 · 2027-11-07 · Work 3700 "),
        "the newest summary's days are found"
    );

    let median = |mut runs: Vec<std::time::Duration>| {
        runs.sort();
        runs[runs.len() / 2]
    };
    let loads = median(
        (0..7)
            .map(|_| {
                let started = std::time::Instant::now();
                let rows = session.summary_rows().unwrap();
                assert_eq!(rows.len(), SUMMARIES as usize);
                started.elapsed()
            })
            .collect(),
    );
    let folds = median(
        (0..5)
            .map(|_| {
                session.fold_due = true;
                let started = std::time::Instant::now();
                session.render_head(&settings);
                let elapsed = started.elapsed();
                assert_eq!(session.next_baseline.as_ref().unwrap().m0, base.m0);
                elapsed
            })
            .collect(),
    );
    let mut rows = session.summary_rows().unwrap();
    let dates = median(
        (0..7)
            .map(|_| {
                let started = std::time::Instant::now();
                session.date_summaries(&mut rows);
                started.elapsed()
            })
            .collect(),
    );
    assert!(rows.iter().all(|row| row.start_date.is_some()));
    println!(
        "FOLD_LOAD summaries={SUMMARIES} load_median_ms={:.1} dates_median_ms={:.1} fold_median_ms={:.1} first_released_fold_ms={:.1}",
        loads.as_secs_f64() * 1e3,
        dates.as_secs_f64() * 1e3,
        folds.as_secs_f64() * 1e3,
        first_fold.as_secs_f64() * 1e3,
    );
    drop(session);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Having no summaries and not knowing them must not look alike: compared
/// with an unread list, every saved cut and baseline would seem to be ahead
/// of `mc.db`, and would be thrown away.
#[test]
fn a_restore_over_unread_summaries_keeps_the_saved_cut_and_head() {
    let dir = scratch("unread-summaries");
    let (mut session, settings) = head(&dir);
    build(&mut session, &settings).expect("the first render");
    let mut saved = session.durable();
    saved.cut = Some(12);

    let (mut restored, _, _, _, _) = fixture();
    restored.db = session.db.clone();
    restored.features.summarizer = true;
    execute(
        &session,
        "ALTER TABLE compartments RENAME TO compartments_hidden",
    );
    assert!(!restored.load_summaries());
    restored.restore(saved.clone());
    assert!(!restored.summaries_ready());
    assert_eq!(restored.cut, saved.cut);
    assert_eq!(restored.baseline, saved.baseline);
    execute(
        &session,
        "ALTER TABLE compartments_hidden RENAME TO compartments",
    );
    assert!(restored.summaries_ready());
    assert_eq!(restored.summaries.len(), 3);
    assert_eq!(restored.cut, saved.cut);
    assert_eq!(restored.baseline, saved.baseline);

    // Once they are read, a state that is ahead of them is still set right.
    let (mut ahead, _, _, _, _) = fixture();
    ahead.db = session.db.clone();
    assert!(ahead.load_summaries());
    ahead.restore(crate::store::Durable {
        cut: Some(40),
        ..saved
    });
    assert_eq!(ahead.cut, Some(12));
    drop((session, restored, ahead));
    std::fs::remove_dir_all(dir).unwrap();
}
