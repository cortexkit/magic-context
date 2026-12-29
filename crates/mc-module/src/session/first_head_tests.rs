//! When a chat gets its first history head: after its first reply, once it
//! has something to show, and again when that view didn't arrive.

use super::*;

/// Give `session` a project in `dir` with a document its head shows.
pub(super) fn with_docs(session: &mut Session, dir: &std::path::Path) {
    std::fs::write(dir.join("ARCHITECTURE.md"), "The layers.").unwrap();
    session.project = Some(Project {
        id: "own".into(),
        root: dir.to_string_lossy().into(),
    });
}

/// A view with the history head as it is rendered now, even one that shows
/// nothing, for tests about a chat that already has its head.
pub(super) fn shown_head(session: &mut Session, settings: &Settings) -> View {
    let ops = session.render_head(settings);
    session
        .seal(ops, &[])
        .expect("the head makes the first view")
}

/// A chat whose first turn has a reply, with an empty store and a project
/// folder that holds no document.
fn replied(dir: &std::path::Path) -> (Session, Client, Settings) {
    let (mut session, client, _, _, settings) = fixture();
    session.features.summarizer = true;
    session.project = Some(Project {
        id: "own".into(),
        root: dir.to_string_lossy().into(),
    });
    session.db = Some(Arc::new(
        ContextDb::create_for_tests(&dir.join("context.db")).unwrap(),
    ));
    let mut reply = text(2, "reply");
    reply.role = Role::Assistant;
    let entries = vec![text(1, "task"), reply];
    session.index.extend(entries.clone());
    *client.entries.lock().unwrap() = entries;
    (session, client, settings)
}

fn save_memory(session: &Session, level: &str) {
    let (owner, category, tag) = if level == "global" {
        ("self", "mc:user-unsorted", "USER_MEMORY")
    } else {
        ("own", "swe:project-rules", "PROJECT_RULES")
    };
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.execute(
                "INSERT INTO memories(level, owner_id, category, origin_category, content,
                     normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status)
                 VALUES (?1, ?2, ?3, ?4, 'Ship small commits.', 'h', 1, 1, 1, 1, 'active')",
                [level, owner, category, tag],
            )
        })
        .unwrap();
}

/// A notice from a runner that applies no view.
async fn next(session: &mut Session, client: &Client, settings: &Settings, seq: u64) -> usize {
    let newest = client.entries.lock().unwrap().last().map(cursor);
    let request = notice(session, seq, newest);
    session.notice(client, settings, request).await;
    client.offered.lock().unwrap().len()
}

fn m0(view: &View) -> Option<String> {
    view.edits.iter().find_map(|edit| match &edit.op {
        EditOp::Insert { message, .. } if message.id == head::M0_ID => {
            Some(message.texts.join("\n"))
        }
        _ => None,
    })
}

/// The runner refuses the first view because the transcript moved on. The
/// chat still has no head, so the next notice offers one again.
#[tokio::test]
async fn a_first_head_that_did_not_arrive_is_offered_with_the_next_notice() {
    for refused in [true, false] {
        let dir = scratch_dir("first-head-again");
        let (mut session, client, settings) = replied(dir.path());
        with_docs(&mut session, dir.path());
        *client.refusal.lock().unwrap() = Some(final_turn_refusal());
        *client.refuse.lock().unwrap() = refused;
        *client.fail_apply.lock().unwrap() = !refused;
        assert_eq!(next(&mut session, &client, &settings, 1).await, 1);
        assert!(session.latest.is_none());
        *client.refuse.lock().unwrap() = false;
        *client.fail_apply.lock().unwrap() = false;
        assert_eq!(next(&mut session, &client, &settings, 2).await, 2);
        let latest = session.latest.as_ref().expect("the runner took the head");
        assert_eq!(latest.version, 2, "no number is used twice");
        assert!(m0(latest).unwrap().contains("The layers."));
        assert_eq!(next(&mut session, &client, &settings, 3).await, 2);
    }
}

/// Documents the person switched off are nothing to show, so they make no
/// head. Switched on again, the next notice brings them.
#[tokio::test]
async fn switched_off_documents_make_no_first_head() {
    let dir = scratch_dir("first-head-docs-off");
    let (mut session, client, mut settings) = replied(dir.path());
    with_docs(&mut session, dir.path());
    settings.project_docs_enabled = false;
    assert_eq!(next(&mut session, &client, &settings, 1).await, 0);
    settings.project_docs_enabled = true;
    assert_eq!(next(&mut session, &client, &settings, 2).await, 1);
    assert!(m0(session.latest.as_ref().unwrap())
        .unwrap()
        .contains("The layers."));
}

/// A runner that refuses every view gets three, not one per notice.
#[tokio::test]
async fn a_first_head_the_runner_keeps_refusing_is_tried_three_times() {
    let dir = scratch_dir("first-head-refused");
    let (mut session, client, settings) = replied(dir.path());
    with_docs(&mut session, dir.path());
    *client.refuse.lock().unwrap() = true;
    for seq in 1..=6 {
        next(&mut session, &client, &settings, seq).await;
    }
    assert_eq!(client.offered.lock().unwrap().len(), 3);
}

/// A head without anything in it would only rewrite the provider's cache. The
/// chat goes on without a view, and the first memory, profile line or
/// document brings the head at the next notice.
#[tokio::test]
async fn a_chat_with_nothing_to_show_gets_its_head_with_the_first_thing_to_show() {
    for what in ["memory", "profile", "document"] {
        let dir = scratch_dir("first-head-empty");
        let (mut session, client, settings) = replied(dir.path());
        for seq in 1..=2 {
            assert_eq!(next(&mut session, &client, &settings, seq).await, 0);
        }
        match what {
            "memory" => save_memory(&session, "project"),
            "profile" => save_memory(&session, "global"),
            _ => with_docs(&mut session, dir.path()),
        }
        assert_eq!(next(&mut session, &client, &settings, 3).await, 1, "{what}");
        let shown = m0(session.latest.as_ref().unwrap()).unwrap();
        let expected = if what == "document" {
            "The layers."
        } else {
            "Ship small commits."
        };
        assert!(shown.contains(expected), "{what}: {shown}");
    }
}

/// A project's first memory needs a category, too. So a chat that may save one
/// gets the names of the categories after its first reply, and a later notice
/// sends no second head.
#[tokio::test]
async fn a_new_projects_chat_is_told_the_categories_after_its_first_reply() {
    let dir = scratch_dir("first-head-categories");
    let (mut session, client, settings) = replied(dir.path());
    let reply = client.entries.lock().unwrap().pop().unwrap();
    session.index = Index::default();
    session.set_memory_context(super::pack_follow_head_tests::coding_context());
    assert_eq!(next(&mut session, &client, &settings, 1).await, 0);
    client.entries.lock().unwrap().push(reply);
    assert_eq!(next(&mut session, &client, &settings, 2).await, 1);
    let view = session.latest.clone().unwrap();
    let shown = m0(&view).unwrap();
    let guide = session.memory_categories().guide().unwrap();
    assert!(
        shown.contains(&format!("<project-memory>\n{guide}\n</project-memory>")),
        "{shown}"
    );
    let newest = client.entries.lock().unwrap().last().map(cursor);
    let mut shown = notice(&session, 3, newest);
    shown.applied_view = Some(view.applied());
    session.notice(&client, &settings, shown).await;
    assert_eq!(client.offered.lock().unwrap().len(), 1);
}

/// A failed read of the memories doesn't say that there are none: the next
/// notice asks again, although nothing changed in between.
#[tokio::test]
async fn memories_that_could_not_be_read_are_asked_for_again() {
    let dir = scratch_dir("first-head-unread");
    let (mut session, client, settings) = replied(dir.path());
    save_memory(&session, "project");
    let rename = |session: &Session, from: &str, to: &str| {
        let sql = format!("ALTER TABLE memories RENAME COLUMN {from} TO {to};");
        let db = session.db.as_ref().unwrap();
        db.with_connection(|conn| conn.execute_batch(&sql)).unwrap();
    };
    rename(&session, "status", "status_away");
    assert_eq!(next(&mut session, &client, &settings, 1).await, 0);
    rename(&session, "status_away", "status");
    assert_eq!(next(&mut session, &client, &settings, 2).await, 1);
}

/// A runner sets a chat up with its first message in the transcript already.
/// With nothing to show, neither that Setup nor the first reply sends a view.
#[tokio::test]
async fn a_setup_with_a_message_and_nothing_to_show_offers_no_view() {
    let dir = scratch_dir("first-head-setup");
    let (mut session, client, settings) = replied(dir.path());
    let reply = client.entries.lock().unwrap().pop().unwrap();
    session.index = Index::default();
    let (_, _, mut route, mut setup, _) = fixture();
    route.project = session.project.clone();
    setup.newest = client.entries.lock().unwrap().last().map(cursor);
    let features = session.features;
    session
        .setup(&client, &settings, &route, &setup, features)
        .await;
    assert!(session.index_ready);
    assert!(client.offered.lock().unwrap().is_empty());
    client.entries.lock().unwrap().push(reply);
    assert_eq!(next(&mut session, &client, &settings, 1).await, 0);
}

#[tokio::test]
async fn first_view_in_setup_skips_a_loading_pack_but_the_first_reply_can_offer_the_head() {
    let dir = scratch_dir("first-head-loading-pack");
    let (mut session, client, settings) = replied(dir.path());
    with_docs(&mut session, dir.path());
    let reply = client.entries.lock().unwrap().pop().unwrap();
    session.index = Index::default();
    let mut context = super::pack_follow_head_tests::coding_context();
    context.loading = true;
    session.set_memory_context(context);
    let (_, _, mut route, mut setup, _) = fixture();
    route.project = session.project.clone();
    setup.newest = client.entries.lock().unwrap().last().map(cursor);
    setup.view_in_setup = Some(true);
    let features = session.features;
    session
        .setup(&client, &settings, &route, &setup, features)
        .await;
    assert!(session.index_ready);
    assert!(client.offered.lock().unwrap().is_empty());

    session.set_memory_context(super::pack_follow_head_tests::coding_context());
    client.entries.lock().unwrap().push(reply);
    assert_eq!(next(&mut session, &client, &settings, 1).await, 1);
    let shown = m0(session.latest.as_ref().unwrap()).unwrap();
    assert!(shown.contains("The layers."), "{shown}");
}

/// The messages before the index may hold an answer, so a chat that is read
/// from the middle isn't taken for a new one. And each refused view counts,
/// whether a Setup or a notice offered it.
#[tokio::test]
async fn first_view_in_setup_is_only_for_a_whole_new_chat_with_tries_left() {
    for (start, tries, offered) in [(3, 0, 0), (1, pressure::FIRST_HEAD_TRIES, 0), (1, 0, 1)] {
        let dir = scratch_dir("first-head-partial-index");
        let (mut session, client, settings) = replied(dir.path());
        with_docs(&mut session, dir.path());
        let questions = vec![text(1, "one"), text(2, "two"), text(3, "three")];
        *client.entries.lock().unwrap() = questions;
        session.index = Index::starting_at(start);
        session.first_view_tries = tries;
        let (_, _, mut route, mut setup, _) = fixture();
        route.project = session.project.clone();
        setup.newest = client.entries.lock().unwrap().last().map(cursor);
        setup.view_in_setup = Some(true);
        let features = session.features;
        session
            .setup(&client, &settings, &route, &setup, features)
            .await;
        assert!(session.index_ready);
        assert_eq!(session.index.start(), start);
        assert_eq!(
            client.offered.lock().unwrap().len(),
            offered,
            "{start} {tries}"
        );
    }
}

/// Work that lands before there is anything to show goes out without a head,
/// and the head's first fold then holds what came first.
#[tokio::test]
async fn a_rebuild_with_nothing_to_show_lands_its_work_without_a_head() {
    let dir = scratch_dir("first-head-drop");
    let (mut session, _, settings) = replied(dir.path());
    session.index.extend([text(3, "more")]);
    session.queued.insert(("task".into(), "p".into()));
    let (view, _) = session.build(&settings, None, false, None);
    let view = view.expect("the queued drop lands");
    assert!(!view.edits.iter().any(|edit| head::is_head(&edit.op)));
    session.accept(view.clone());
    session.settle_unconfirmed(Some(&view.applied()), &[]);
    assert!(
        session.build(&settings, None, false, None).0.is_none(),
        "the empty head came with a later rebuild"
    );
    save_memory(&session, "project");
    let (view, _) = session.build(&settings, None, false, None);
    let shown = m0(&view.expect("the memory makes a head")).unwrap();
    assert!(shown.contains("Ship small commits."), "{shown}");
}

/// Every notice of a chat without a view asks whether there is something to
/// show. The documents are read again only after they changed.
#[test]
fn a_chat_with_nothing_to_show_reads_its_documents_once() {
    let dir = scratch_dir("first-head-reads");
    let (mut session, _, settings) = replied(dir.path());
    let doc = dir.path().join("ARCHITECTURE.md");
    // A document the head can't show, because it isn't text.
    std::fs::write(&doc, [0xff, 0xfe]).unwrap();
    let reads = std::rc::Rc::new(std::cell::Cell::new(0));
    let observed = reads.clone();
    crate::project_docs::test_support::with_hook(
        move |_| observed.set(observed.get() + 1),
        || {
            for _ in 0..3 {
                assert!(!session.rebuild_permitted(&settings));
            }
            assert_eq!(reads.get(), 1);
            std::fs::write(&doc, "The layers.").unwrap();
            assert!(session.rebuild_permitted(&settings));
            assert_eq!(reads.get(), 2);
        },
    );
}

/// The memory numbers a chat brought from another computer.
fn old_numbers(session: &Session) -> String {
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.query_row(
                "SELECT memories FROM session_moved_numbers WHERE session_id = ?1 AND harness = ?2",
                [&session.key.session, &session.key.harness],
                |row| row.get(0),
            )
        })
        .unwrap()
}

/// A new head gives the numbers in it their meaning here, once the runner
/// says that the model reads it.
#[tokio::test]
async fn a_confirmed_head_settles_the_old_numbers_of_the_memories_in_it() {
    let dir = scratch_dir("first-head-moved");
    let (mut session, _, settings) = replied(dir.path());
    save_memory(&session, "project");
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.execute(
                "INSERT INTO session_moved_numbers VALUES (?1, ?2, '[[1,null],[2,null]]', '[]')",
                [&session.key.session, &session.key.harness],
            )
        })
        .unwrap();
    let (view, _) = session.build(&settings, None, false, None);
    let view = view.expect("the memory makes a head");
    assert!(m0(&view).unwrap().contains("#1: Ship small commits."));
    session.accept(view.clone());
    assert_eq!(
        old_numbers(&session),
        "[[1,null],[2,null]]",
        "the model may still read the old head"
    );
    session.settle_unconfirmed(Some(&view.applied()), &[]);
    assert_eq!(old_numbers(&session), "[[2,null]]");
}

/// Two heads are on their way and the runner confirms the first. Only the
/// numbers in that one are settled: the model hasn't read the second yet.
#[tokio::test]
async fn a_head_still_on_its_way_settles_no_old_number() {
    let dir = scratch_dir("first-head-two");
    let (mut session, _, settings) = replied(dir.path());
    save_memory(&session, "project");
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.execute(
                "INSERT INTO session_moved_numbers
                 VALUES (?1, ?2, '[[1,null],[2,null],[3,null]]', '[]')",
                [&session.key.session, &session.key.harness],
            )
        })
        .unwrap();
    let first = session.build(&settings, None, false, None).0.unwrap();
    session.accept(first.clone());
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.execute(
                "INSERT INTO memories(level, owner_id, category, origin_category, content,
                     normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status)
                 SELECT level, owner_id, category, origin_category, 'Write plain words.',
                     'h2', 2, 2, 2, 2, status FROM memories",
                [],
            )
        })
        .unwrap();
    session.head_stale = true;
    session.fold_due = true;
    let second = session.build(&settings, None, true, None).0.unwrap();
    assert!(m0(&second).unwrap().contains("#2: Write plain words."));
    session.accept(second.clone());

    session.settle_unconfirmed(Some(&first.applied()), &[]);
    assert_eq!(old_numbers(&session), "[[2,null],[3,null]]");
    session.settle_unconfirmed(Some(&second.applied()), &[]);
    assert_eq!(old_numbers(&session), "[[3,null]]");
}
