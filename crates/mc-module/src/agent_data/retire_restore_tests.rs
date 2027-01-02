//! A retire and a restore (or move-in) of the same chat on one computer.
//! The retire holds the chat first and then looks for a move under the move
//! journal's lock; an import's journal edit checks the retire's hold under
//! that lock (`Journal::under_lock`). These tests force each order, and
//! check what a refused step leaves on disk: the staged snapshot of a chat
//! a retire closed is the chat's text, and it never stays.

use super::*;
use crate::agent_data::crash::{self, Mode, Plan};
use crate::agent_data::gate::Retired;
use crate::retire::tests::support_tests::nothing_listed;
use crate::retire::{Done, Retire};
use std::collections::BTreeSet;
use std::time::Duration;

const AGENT: &str = "agent-retired-restore";

/// Record the chat as started under the retired agent, as Setup does.
fn stamp(machine: &Machine, session: &str) {
    machine
        .conn()
        .execute(
            "INSERT INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
             VALUES (?1, ?2, ?3, ?4, 'head', 1)",
            rusqlite::params![RUNNER, HARNESS, session, AGENT],
        )
        .unwrap();
}

/// A retire's delete of the chat over the module's own retire host: the
/// hold, the look for a move, the drain, the decision and the delete.
async fn retire(machine: &Machine, session: &str) -> Done {
    let retire = Retire::new(nothing_listed(), machine.module.retire_host().unwrap());
    let named = BTreeSet::from([AGENT.to_owned()]);
    retire.delete_chat(AGENT, session, &named).await.unwrap()
}

/// The rows the chat holds in the tables `seed` fills.
fn chat_rows(machine: &Machine, session: &str) -> i64 {
    ["compartments", "notes", "session_projects"]
        .iter()
        .map(|table| {
            machine
                .conn()
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE session_id = ?1"),
                    [session],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
        })
        .sum()
}

/// Every file under the agent-data cut folders, and whether it holds the
/// seeded note's text.
fn cut_files(machine: &Machine) -> Vec<(String, bool)> {
    let root = source::cut_folder(&machine.db, "x")
        .parent()
        .unwrap()
        .to_owned();
    let mut found = Vec::new();
    let Ok(cuts) = std::fs::read_dir(&root) else {
        return found;
    };
    for cut in cuts.flatten() {
        for file in std::fs::read_dir(cut.path()).unwrap().flatten() {
            let bytes = std::fs::read(file.path()).unwrap();
            let text = bytes.windows(6).any(|window| window == b"a note");
            found.push((
                format!(
                    "{}/{}",
                    cut.file_name().to_string_lossy(),
                    file.file_name().to_string_lossy()
                ),
                text,
            ));
        }
    }
    found.sort();
    found
}

/// The refusal a step gets for a chat a retire closed here.
fn assert_closed_refusal(refusal: &ErrorBody) {
    assert_eq!(code(refusal), "participant_failed", "{refusal:?}");
    assert!(
        refusal.message.contains("belonged to a retired agent"),
        "{refusal:?}"
    );
}

/// An archived chat, stamped for the retired agent, with its archive file
/// sealed for a restore under RESTORE.
async fn archived_stamped() -> Machine {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    stamp(&a, "s1");
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    a
}

/// The import is past its own retire check (reading the archive, or with
/// its snapshot already staged) when the retire holds the chat, finds no
/// move holding it and deletes it. The import's journal edit then finds the
/// retire's hold: it refuses as a retired chat is refused, removes what it
/// staged and records nothing. The driver's abort is then accepted, and a
/// restart leaves nothing.
#[tokio::test]
async fn an_import_past_its_retire_check_is_refused_when_the_retire_holds_first() {
    for point in ["import snapshot read", "import staged"] {
        let a = archived_stamped().await;
        let plan = Plan::at(point, 0, Mode::Pause);
        let (imported, done) = tokio::join!(
            crash::PLAN.scope(
                Arc::clone(&plan),
                a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
            ),
            async {
                plan.reached().await;
                let done = retire(&a, "s1").await;
                plan.go_on();
                done
            }
        );
        assert_eq!(done, Done::Deleted, "{point}");
        assert_eq!(chat_rows(&a, "s1"), 0, "{point}");
        assert_closed_refusal(&imported.unwrap_err());
        assert_eq!(a.moving("s1"), None, "{point}: nothing is recorded staged");
        assert!(
            !a.module
                .journal()
                .contents()
                .unwrap()
                .cuts
                .contains_key(RESTORE),
            "{point}: the refused import records no cut"
        );
        assert_eq!(cut_files(&a), Vec::new(), "{point}");
        a.restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap();
        let a = a.restart().await;
        assert_eq!(cut_files(&a), Vec::new(), "{point}");
        assert_eq!(chat_rows(&a, "s1"), 0, "{point}");
    }
}

/// The import's edit records the chat staged before the retire looks: the
/// retire sees the move, leaves the chat whole and waits. Once the restore
/// is activated or aborted, the next retire deletes the chat whole and no
/// file is left.
#[tokio::test]
async fn a_staged_import_makes_the_retire_wait_and_a_later_round_deletes_it() {
    for finish in ["activate", "abort"] {
        let a = archived_stamped().await;
        a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap();
        let rows = chat_rows(&a, "s1");
        assert_eq!(retire(&a, "s1").await, Done::Later, "{finish}");
        assert_eq!(chat_rows(&a, "s1"), rows, "{finish}: the chat is whole");
        a.restore(finish, RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap();
        assert_eq!(retire(&a, "s1").await, Done::Deleted, "{finish}");
        assert_eq!(chat_rows(&a, "s1"), 0, "{finish}");
        assert_eq!(cut_files(&a), Vec::new(), "{finish}");
    }
}

/// The two locks the order uses are always taken journal first, Gate
/// second. A journal edit that holds the journal lock and reads the Gate
/// (as the import's edit reads the retire's hold) and a retire that holds
/// the chat and then looks through the journal lock both finish, in the
/// order that would deadlock if the look held a Gate lock while it waited
/// for the journal.
// The edit delays its Gate read so the look can attempt the journal lock, but
// the look can only signal before the synchronous lock attempt.
#[test]
fn the_retires_look_and_a_journal_edit_reading_the_gate_never_deadlock() {
    let journal = Arc::new(Journal::in_memory());
    let (edit_in, look_waiting) = (
        Arc::new(std::sync::Barrier::new(2)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let editor = {
        let (journal, edit_in, look_waiting, done_tx) = (
            Arc::clone(&journal),
            Arc::clone(&edit_in),
            Arc::clone(&look_waiting),
            done_tx.clone(),
        );
        std::thread::spawn(move || {
            journal
                .change(|_| {
                    edit_in.wait();
                    // Let the retire take its hold and block on the journal.
                    while !look_waiting.load(std::sync::atomic::Ordering::SeqCst) {
                        std::thread::yield_now();
                    }
                    std::thread::sleep(Duration::from_millis(50));
                    journal.gate().retired("s1")
                })
                .unwrap();
            done_tx.send("edit").unwrap();
        })
    };
    let looker = {
        let journal = Arc::clone(&journal);
        std::thread::spawn(move || {
            edit_in.wait();
            assert!(journal.gate().try_hold_deciding("s1"));
            look_waiting.store(true, std::sync::atomic::Ordering::SeqCst);
            let frozen = journal.under_lock(|| journal.gate().check_moves_session("s1").is_err());
            assert!(!frozen);
            done_tx.send("look").unwrap();
        })
    };
    let mut finished = Vec::new();
    for _ in 0..2 {
        finished.push(
            done_rx
                .recv_timeout(Duration::from_secs(120))
                .expect("the look and the edit both finish"),
        );
    }
    finished.sort_unstable();
    assert_eq!(finished, ["edit", "look"]);
    editor.join().unwrap();
    looker.join().unwrap();
}

/// The retire's look waits for a journal edit in progress: an edit that
/// found no retire hold and records the chat staged is finished, and the
/// Gate rebuilt, before the look reads the Gate, so the look sees the move
/// and the retire waits. Without the lock the look would read the Gate
/// before the edit's rebuild and see no move.
// The edit holds the journal open for a fixed time because no signal shows
// that the look has reached the journal wait while the edit still owns it.
#[test]
fn the_retires_look_sees_the_move_an_edit_in_progress_records() {
    let journal = Arc::new(Journal::in_memory());
    let edit_in = Arc::new(std::sync::Barrier::new(2));
    let editor = {
        let (journal, edit_in) = (Arc::clone(&journal), Arc::clone(&edit_in));
        std::thread::spawn(move || {
            journal
                .change(|contents| {
                    assert!(journal.gate().retired("s1").is_none());
                    edit_in.wait();
                    std::thread::sleep(Duration::from_millis(100));
                    contents.session_mut(RUNNER, HARNESS, "s1").moving =
                        Some(crate::agent_data::journal::Moving {
                            cut: RESTORE.into(),
                            state: MovingState::Staged,
                        });
                })
                .unwrap();
        })
    };
    edit_in.wait();
    assert!(journal.gate().try_hold_deciding("s1"));
    let look = journal.under_lock(|| {
        journal
            .gate()
            .check_moves_session("s1")
            .map_err(|gated| gated.code)
    });
    editor.join().unwrap();
    assert_eq!(look, Err(SESSION_MOVING));
}

/// A chat closed by a retire while the journal still records its restore
/// staged (built by hand: the order above prevents it) loses its staged
/// snapshot at the next start, which logs one error naming the cut.
#[tokio::test]
async fn the_start_removes_a_staged_snapshot_of_a_chat_a_retire_closed() {
    let a = archived_stamped().await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert!(cut_files(&a)
        .iter()
        .any(|(name, text)| name.ends_with(".staged") && *text));
    crate::retire::rows::begin_delete(&a.conn(), "s1", AGENT, 5).unwrap();
    let (a, log) = crate::test_log::logged_async(a.restart()).await;
    assert!(
        !cut_files(&a)
            .iter()
            .any(|(name, _)| name.ends_with(".staged")),
        "{:?}",
        cut_files(&a)
    );
    let line = "files of a chat a retire closed were left by an agent-data cut";
    assert_eq!(log.matches(line).count(), 1, "{log}");
    assert!(log.contains(RESTORE), "{log}");
}

/// `activate` of a restore whose chat a retire has closed since the import
/// is refused as a retired chat is refused. Its staged snapshot is removed
/// at once, since the driver holds a refused activate for an operator and
/// sends no abort; the journal keeps the chat staged, from where the
/// abort that may still come is accepted with the file already gone. A
/// restart then leaves nothing. Without the refusal the install would
/// start and stop at the plan's own check, stuck being installed, with the
/// text kept and every abort refused.
#[tokio::test]
async fn an_activate_of_a_retired_chat_is_refused_and_its_staged_text_removed() {
    let a = archived_stamped().await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    // The retire's decision as the store and the Gate record it after a
    // restart: the chat is being deleted.
    crate::retire::rows::begin_delete(&a.conn(), "s1", AGENT, 5).unwrap();
    a.module
        .journal()
        .gate()
        .hold_retired("s1", Retired::Deleting);
    let refused = a
        .restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_closed_refusal(&refused);
    assert_eq!(
        a.moving("s1"),
        Some((RESTORE.into(), MovingState::Staged)),
        "abort stays possible"
    );
    assert!(
        !cut_files(&a).iter().any(|(_, text)| *text),
        "no file holds the chat's text: {:?}",
        cut_files(&a)
    );
    // A repeat gets the same answer.
    assert_closed_refusal(
        &a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap_err(),
    );
    a.restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(a.moving("s1"), None);
    let a = a.restart().await;
    assert_eq!(cut_files(&a), Vec::new());
}

/// More summaries than one install batch, so an install can stop between
/// two of its commits.
fn many_summaries(machine: &Machine) {
    for sequence in 3..=122 {
        machine
            .conn()
            .execute(
                "INSERT INTO compartments(session_id, sequence, start_message, end_message, start_message_id, end_message_id,
                    title, content, p1, importance, created_at, harness)
                 VALUES ('s1', ?1, ?2, ?3, 'm-a', 'm-b', ?4, 'content', 'p1', 60, 100, ?5)",
                params![sequence, sequence * 10, sequence * 10 + 9, format!("summary {sequence}"), HARNESS],
            )
            .unwrap();
    }
}

/// An install cut by a crash between two of its commits names its chat id
/// in the store: a decision made past the Gate (as by a second process)
/// leaves the chat stored for the unfinished plan; and once the chat is
/// closed in the store all the same, the install's next batch refuses
/// before it writes a row into it.
#[tokio::test]
async fn a_half_finished_install_names_its_chat_to_a_retire_and_checks_it_closed() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    many_summaries(&a);
    stamp(&a, "s1");
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let plan = Plan::at("commit agent_data/insert/compartments", 0, Mode::Crash);
    let stopped = tokio::select! {
        biased;
        _ = crash::PLAN.scope(Arc::clone(&plan), a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])) => plan.stopped(),
        () = plan.reached() => true,
    };
    assert!(stopped);
    let a = a.into_image().await.machine();
    let to_mark = || crate::retire::deciding::ToMark {
        session: "s1".into(),
        agent: AGENT.into(),
        named: BTreeSet::from([AGENT.to_owned()]),
        holders: Vec::new(),
    };
    let marked = crate::retire::deciding::mark(
        &mut a.conn(),
        vec![to_mark()],
        &[],
        None,
        crate::retire::now_ms(),
    )
    .unwrap();
    assert_eq!(
        marked,
        vec![(
            "s1".to_owned(),
            Done::LeftStored(crate::retire::deciding::MOVE_UNFINISHED)
        )]
    );
    // Closed in the store anyway (a record the Gate of this process does
    // not hold): the resumed install writes nothing into the chat.
    let rows = chat_rows(&a, "s1");
    crate::retire::rows::begin_delete(&a.conn(), "s1", AGENT, 5).unwrap();
    let resumed = a
        .restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_eq!(
        resumed.code,
        cortexkit_role_agent_data::errors::RefusalCode::ParticipantFailed
    );
    assert!(resumed.message.contains("retir"), "{resumed:?}");
    assert_eq!(chat_rows(&a, "s1"), rows);
}

/// A retire's decision made past this process's Gate (as by another
/// process: the store records the chat closed, the Gate holds nothing).
fn decide_past_the_gate(machine: &Machine) -> Vec<(String, Done)> {
    crate::retire::deciding::mark(
        &mut machine.conn(),
        vec![crate::retire::deciding::ToMark {
            session: "s1".into(),
            agent: AGENT.into(),
            named: BTreeSet::from([AGENT.to_owned()]),
            holders: Vec::new(),
        }],
        &[],
        None,
        crate::retire::now_ms(),
    )
    .unwrap()
}

/// Whether the store names an unfinished plan for chat `s1`.
fn plan_named(machine: &Machine) -> bool {
    !crate::retire::rows::unfinished_plans(&machine.conn(), "s1")
        .unwrap()
        .is_empty()
}

/// The store records the chat closed while this process's Gate does not
/// hold it. The store decides: `activate` answers the retired refusal (not a
/// retry), removes the staged snapshot before it answers, and leaves the
/// chat staged; the abort that follows is accepted and leaves no plan
/// named, and a restart in the real order leaves nothing.
#[tokio::test]
async fn an_activate_of_a_chat_the_store_records_closed_is_refused_for_good() {
    let a = archived_stamped().await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(
        decide_past_the_gate(&a),
        vec![("s1".to_owned(), Done::Deleted)]
    );
    assert_eq!(a.module.journal().gate().retired("s1"), None);
    let refused = a
        .restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_closed_refusal(&refused);
    assert_eq!(a.moving("s1"), Some((RESTORE.into(), MovingState::Staged)));
    assert!(
        !cut_files(&a).iter().any(|(_, text)| *text),
        "{:?}",
        cut_files(&a)
    );
    assert!(!plan_named(&a));
    a.restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert!(!plan_named(&a));
    let a = a.restart().await;
    assert_eq!(cut_files(&a), Vec::new());
}

/// A retire's decision past the Gate that lands after activate read the
/// chat's rows for its undo image and before its claim: the claim, one
/// transaction with its check, finds the chat closed and refuses for good;
/// the staged snapshot and the undo image go before the answer, the chat
/// stays staged, and the abort that follows is accepted.
#[tokio::test]
async fn a_decision_before_activates_claim_is_refused_with_its_files_removed() {
    let a = archived_stamped().await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let plan = Plan::at("activate undo image written", 0, Mode::Pause);
    let (activated, marked) = tokio::join!(
        crash::PLAN.scope(
            Arc::clone(&plan),
            a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        ),
        async {
            plan.reached().await;
            let marked = decide_past_the_gate(&a);
            plan.go_on();
            marked
        }
    );
    assert_eq!(marked, vec![("s1".to_owned(), Done::Deleted)]);
    assert_closed_refusal(&activated.unwrap_err());
    assert_eq!(a.moving("s1"), Some((RESTORE.into(), MovingState::Staged)));
    assert!(
        !cut_files(&a).iter().any(|(_, text)| *text),
        "{:?}",
        cut_files(&a)
    );
    assert!(!plan_named(&a));
    a.restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(cut_files(&a), Vec::new());
}

/// A retire's decision past the Gate that lands right after activate's
/// claim (here, once the install is recorded and before its plan is
/// staged): the decision sees the install as an unfinished plan and leaves
/// the chat stored; the install finishes, and a later round deletes the
/// chat.
#[tokio::test]
async fn a_decision_right_after_activates_claim_sees_the_install_and_leaves_the_chat() {
    let a = archived_stamped().await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let plan = Plan::at("activate installing", 0, Mode::Pause);
    let (activated, marked) = tokio::join!(
        crash::PLAN.scope(
            Arc::clone(&plan),
            a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        ),
        async {
            plan.reached().await;
            let marked = decide_past_the_gate(&a);
            plan.go_on();
            marked
        }
    );
    assert_eq!(
        marked,
        vec![(
            "s1".to_owned(),
            Done::LeftStored(crate::retire::deciding::MOVE_UNFINISHED)
        )]
    );
    activated.unwrap();
    assert!(chat_rows(&a, "s1") > 0);
    assert!(!plan_named(&a), "the finished install is no longer named");
    assert_eq!(retire(&a, "s1").await, Done::Deleted);
    assert_eq!(chat_rows(&a, "s1"), 0);
    assert_eq!(cut_files(&a), Vec::new());
}

/// An import of a chat the store records closed while this process's Gate
/// does not hold it gets the same refusal, and nothing is staged.
#[tokio::test]
async fn an_import_of_a_chat_the_store_records_closed_is_refused() {
    let a = archived_stamped().await;
    assert_eq!(
        decide_past_the_gate(&a),
        vec![("s1".to_owned(), Done::Deleted)]
    );
    let refused = a
        .restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_closed_refusal(&refused);
    assert_eq!(a.moving("s1"), None);
    assert_eq!(cut_files(&a), Vec::new());
}

// Several chats of a cut, a half-deleted chat, the window after the claim,
// and the order the import edit's check of the hold exists for.

const OTHER_RUNNER: &str = "other-runner";

/// Two chats of the retired agent, archived in one cut, each sealed for a
/// restore under RESTORE.
async fn two_archived_stamped() -> Machine {
    let (a, _) = machines(&["s1", "s2"]);
    for session in ["s1", "s2"] {
        seed(&a.conn(), session, PROJECT);
        stamp(&a, session);
    }
    a.archive(ARCHIVED, &["s1", "s2"]).await;
    for session in ["s1", "s2"] {
        restore_file(&a.shared, ARCHIVED, RESTORE, session);
    }
    a
}

fn staged_text_left(machine: &Machine) -> Vec<String> {
    cut_files(machine)
        .into_iter()
        .filter(|(name, text)| name.ends_with(".staged") && *text)
        .map(|(name, _)| name)
        .collect()
}

/// A two-chat restore whose chats a retire closed (as the Gate holds
/// them after a restart, and the store records them). The refusal removes
/// the staged snapshot of every closed chat of the cut, not only the
/// first's, and a repeat gets the same refusal.
#[tokio::test]
async fn p2a_two_chat_activate_refused_by_the_gate_leaves_no_staged_text() {
    let a = two_archived_stamped().await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap();
    for session in ["s1", "s2"] {
        crate::retire::rows::begin_delete(&a.conn(), session, AGENT, 5).unwrap();
        a.module
            .journal()
            .gate()
            .hold_retired(session, Retired::Deleting);
    }
    let refused = a
        .restore("activate", RESTORE, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap_err();
    eprintln!("P2a refusal: {refused:?}");
    eprintln!("P2a files after the refused activate: {:?}", cut_files(&a));
    let again = a
        .restore("activate", RESTORE, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap_err();
    eprintln!("P2a repeat refusal: {again:?}");
    eprintln!("P2a files after the repeat: {:?}", cut_files(&a));
    assert_closed_refusal(&refused);
    assert_closed_refusal(&again);
    assert_eq!(
        staged_text_left(&a),
        Vec::<String>::new(),
        "no staged file of a closed chat stays after the refusal"
    );
}

/// The same past the Gate (the store records both chats closed, the
/// Gate holds neither): the store decides.
#[tokio::test]
async fn p2b_two_chat_activate_refused_by_the_store_leaves_no_staged_text() {
    let a = two_archived_stamped().await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap();
    let marked = crate::retire::deciding::mark(
        &mut a.conn(),
        ["s1", "s2"]
            .iter()
            .map(|session| crate::retire::deciding::ToMark {
                session: (*session).into(),
                agent: AGENT.into(),
                named: BTreeSet::from([AGENT.to_owned()]),
                holders: Vec::new(),
            })
            .collect(),
        &[],
        None,
        crate::retire::now_ms(),
    )
    .unwrap();
    eprintln!("P2b marked: {marked:?}");
    let refused = a
        .restore("activate", RESTORE, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap_err();
    eprintln!("P2b refusal: {refused:?}");
    eprintln!("P2b files after the refused activate: {:?}", cut_files(&a));
    assert_closed_refusal(&refused);
    assert_eq!(staged_text_left(&a), Vec::<String>::new());
}

/// The archived chat's tombstone is under one runner and the restore
/// stages it under another (Entorhinal binds the ref to a new runner). A
/// retire never deletes a chat while a restore of it is half done: either
/// the import under the other runner is refused (a ref's runner must own
/// its kind), or the retire answers Later.
#[tokio::test]
async fn p1_a_restore_staged_under_another_runner_makes_the_retire_wait() {
    let a = archived_stamped().await;
    // Entorhinal now binds the ref under another runner; the door carries
    // the archive's bytes under that runner's stream.
    {
        let mut bindings = a.shared.bindings.lock().unwrap();
        let binding = bindings.get_mut("s1").unwrap();
        binding["runner"] = json!(OTHER_RUNNER);
    }
    {
        let old = source::session_ref(&key("s1"));
        let new = source::session_ref(&SessionRef::new(OTHER_RUNNER, HARNESS, "s1"));
        let mut door = a.shared.door.lock().unwrap();
        let stream = door.streams.get(&old).cloned().unwrap_or_default();
        door.streams.insert(new.clone(), stream);
        let sealed = door.sealed[&(ARCHIVED.to_owned(), old)].clone();
        door.sealed.insert((RESTORE.to_owned(), new), sealed);
    }
    let imported = a.restore("import", RESTORE, Some(ARCHIVED), &["s1"]).await;
    eprintln!("P1 import: {imported:?}");
    let contents = a.module.journal().contents().unwrap();
    eprintln!(
        "P1 journal sessions: {:?}",
        contents
            .sessions
            .iter()
            .map(|entry| (
                entry.runner.clone(),
                entry.session.clone(),
                entry.moving.as_ref().map(|m| (m.cut.clone(), m.state)),
                entry.released.is_some()
            ))
            .collect::<Vec<_>>()
    );
    if imported.is_err() {
        eprintln!("P1: the import under another runner is refused; nothing staged");
        return;
    }
    eprintln!(
        "P1 look: {:?}",
        a.module
            .journal()
            .gate()
            .check_moves_session("s1")
            .map_err(|gated| gated.code)
    );
    let done = retire(&a, "s1").await;
    eprintln!("P1 retire: {done:?}; rows {}", chat_rows(&a, "s1"));
    eprintln!("P1 files: {:?}", cut_files(&a));
    assert_eq!(done, Done::Later, "a staged restore makes the retire wait");
    assert_eq!(staged_text_left(&a).len(), 1);
}

/// Past the Gate, a retire's delete that stopped half way (store
/// `deleting`, part of the chat's rows gone): activate answers the
/// permanent retired refusal and removes the staged file (the store
/// decides, and is read before the local rows), not `local_advanced`.
#[tokio::test]
async fn p8_activate_of_a_half_deleted_chat_past_the_gate_is_refused_as_retired() {
    let a = archived_stamped().await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(
        decide_past_the_gate(&a),
        vec![("s1".to_owned(), Done::Deleted)]
    );
    // The delete removed some of the chat's rows, then stopped.
    let gone = a
        .conn()
        .execute("DELETE FROM notes WHERE session_id = 's1'", [])
        .unwrap();
    eprintln!(
        "P8 removed {gone} note rows; rows left {}",
        chat_rows(&a, "s1")
    );
    let refused = a
        .restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    eprintln!("P8 refusal: {refused:?}");
    eprintln!("P8 files: {:?}", cut_files(&a));
    assert_closed_refusal(&refused);
    assert_eq!(staged_text_left(&a), Vec::<String>::new());
}

/// The same for a fresh import past the Gate of a half-deleted chat.
#[tokio::test]
async fn p8b_import_of_a_half_deleted_chat_past_the_gate_is_refused_as_retired() {
    let a = archived_stamped().await;
    assert_eq!(
        decide_past_the_gate(&a),
        vec![("s1".to_owned(), Done::Deleted)]
    );
    a.conn()
        .execute("DELETE FROM notes WHERE session_id = 's1'", [])
        .unwrap();
    let refused = a
        .restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    eprintln!("P8b refusal: {refused:?}");
    eprintln!("P8b files: {:?}", cut_files(&a));
    assert_closed_refusal(&refused);
    assert_eq!(cut_files(&a), Vec::new());
}

/// activate's claim is a store write before the journal records the
/// install. If the journal write then fails (here: the journal file can't
/// be replaced), the store keeps the claim while the journal says staged;
/// a restart keeps both, a retire meanwhile waits, and an abort clears
/// the claim.
#[tokio::test]
async fn p9_a_claim_left_by_a_failed_journal_write() {
    let a = archived_stamped().await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let before = dump(&a.conn());
    let path = journal_file::path(&a.db);
    let saved = std::fs::read(&path).unwrap();
    // Make the claim run, then the journal write fail: during a pause at the
    // undo image the journal file is replaced by a non-empty folder, so the
    // rename that replaces it fails (also when the tests run as root).
    let plan = Plan::at("activate undo image written", 0, Mode::Pause);
    let (activated, ()) = tokio::join!(
        crash::PLAN.scope(
            Arc::clone(&plan),
            a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        ),
        async {
            plan.reached().await;
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("x"), b"x").unwrap();
            plan.go_on();
        }
    );
    std::fs::remove_dir_all(&path).unwrap();
    std::fs::write(&path, &saved).unwrap();
    assert!(activated.is_err(), "{activated:?}");
    assert_eq!(a.moving("s1"), Some((RESTORE.into(), MovingState::Staged)));
    assert!(
        plan_named(&a),
        "the claim stays while the journal says staged"
    );
    let after = dump(&a.conn());
    let changed: Vec<_> = after.iter().filter(|row| !before.contains(row)).collect();
    eprintln!("store rows added by the refused activate: {changed:?}");
    let a = a.restart().await;
    assert_eq!(a.moving("s1"), Some((RESTORE.into(), MovingState::Staged)));
    assert!(plan_named(&a));
    assert_eq!(retire(&a, "s1").await, Done::Later);
    a.restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(a.moving("s1"), None);
    assert!(!plan_named(&a));
    assert_eq!(cut_files(&a), Vec::new());
}

/// activate wrote the undo image (the chat's local rows), then the
/// process stopped; a retire's decision past the Gate closed the chat. After
/// a restart in the real order the Gate holds the chat closed, and the
/// driver's repeat of activate is refused. The start removes the closed
/// chat's staged snapshot and its undo image, which holds the chat's local
/// rows, and the refusal removes any file still left: no abort follows.
#[tokio::test]
async fn p10_an_undo_image_of_a_closed_chat_left_after_a_crash() {
    let a = archived_stamped().await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let plan = Plan::at("activate undo image written", 0, Mode::Crash);
    let stopped = tokio::select! {
        biased;
        _ = crash::PLAN.scope(Arc::clone(&plan), a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])) => plan.stopped(),
        () = plan.reached() => true,
    };
    assert!(stopped);
    let before = cut_files(&a);
    assert!(before.iter().any(|(name, _)| name.ends_with(".undo")));
    assert!(before.iter().any(|(name, _)| name.ends_with(".staged")));
    assert_eq!(
        decide_past_the_gate(&a),
        vec![("s1".to_owned(), Done::Deleted)]
    );
    let a = a.restart().await;
    // Activate may never be called again, so start must remove both files on its own.
    let after_start = cut_files(&a);
    assert!(
        after_start.is_empty(),
        "start left files of a closed chat before any activate: {after_start:?}"
    );
    eprintln!("P10 gate: {:?}", a.module.journal().gate().retired("s1"));
    let refused = a
        .restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    eprintln!("P10 refusal: {refused:?}");
    let left = cut_files(&a);
    eprintln!("P10 files after the refused activate: {left:?}");
    let undo =
        crate::agent_data::receiver::undo_file(&a.db, RESTORE, &source::session_ref(&key("s1")));
    let bytes = std::fs::read(&undo).unwrap_or_default();
    eprintln!(
        "P10 the undo image holds the seeded note's text (hex-encoded): {}",
        bytes.windows(12).any(|window| window == b"61206e6f7465")
    );
    assert_closed_refusal(&refused);
    assert!(
        !left.iter().any(|(name, _)| name.ends_with(".undo")),
        "the undo image of a closed chat stays: {left:?}"
    );
}

/// The interleaving the import edit's check of the retire's hold
/// exists for: the retire holds the chat and looks (no move yet), the
/// import's edit then runs, and only then does the retire decide. The
/// test above where the whole retire finishes before the edit has the
/// store's record refuse the import as well; here only the Gate hold can
/// stop the edit.
#[tokio::test]
async fn p11_an_import_edit_between_the_retires_look_and_its_decision() {
    let a = archived_stamped().await;
    let plan = Plan::at("import staged", 0, Mode::Pause);
    let (imported, ()) = tokio::join!(
        crash::PLAN.scope(
            Arc::clone(&plan),
            a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        ),
        async {
            plan.reached().await;
            // The retire's hold and its look, as `delete_chat` makes them.
            let journal = a.module.journal();
            assert!(journal.gate().try_hold_deciding("s1"));
            let frozen = journal.under_lock(|| {
                matches!(journal.gate().check_moves_session("s1"),
                    Err(gated) if gated.code != SESSION_MOVED)
            });
            assert!(!frozen, "no move holds the chat yet");
            // The import's edit runs now, before the decision.
            plan.go_on();
        }
    );
    eprintln!("P11 import: {imported:?}");
    eprintln!("P11 moving: {:?}", a.moving("s1"));
    // The decision and the delete's hold, as `delete_chat` makes them.
    let marked = decide_past_the_gate(&a);
    a.module
        .journal()
        .gate()
        .hold_retired("s1", Retired::Deleting);
    eprintln!("P11 decision: {marked:?}; files {:?}", cut_files(&a));
    assert!(imported.is_err(), "the import is refused: {imported:?}");
    assert_eq!(a.moving("s1"), None);
    assert_eq!(cut_files(&a), Vec::new());
}

/// While a retire decides about a staged chat, `activate` is asked to come
/// again later and keeps the chat's files: the retire may still leave the
/// chat stored. Once the retire lets go, the same activate installs it.
#[tokio::test]
async fn an_activate_while_a_retire_decides_is_asked_again_later_and_keeps_its_files() {
    let a = archived_stamped().await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let gate = a.module.journal().gate();
    assert!(gate.try_hold_deciding("s1"));
    let refused = a
        .restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "unavailable", "{refused:?}");
    assert!(refused.message.contains("decides"), "{refused:?}");
    assert_eq!(a.moving("s1"), Some((RESTORE.into(), MovingState::Staged)));
    assert!(cut_files(&a)
        .iter()
        .any(|(name, text)| name.ends_with(".staged") && *text));
    assert!(!plan_named(&a));
    gate.release_retired("s1");
    a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert!(chat_rows(&a, "s1") > 0);
}

/// An abort with no claim to remove reads the store and writes nothing, so
/// it succeeds while another connection holds the store's write lock.
#[tokio::test]
async fn an_abort_with_no_claim_succeeds_while_another_connection_holds_the_write_lock() {
    let a = archived_stamped().await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let holder = a.conn();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let aborted = a.restore("abort", RESTORE, Some(ARCHIVED), &["s1"]).await;
    holder.execute_batch("ROLLBACK").unwrap();
    aborted.unwrap();
    assert_eq!(a.moving("s1"), None);
    assert_eq!(cut_files(&a), Vec::new());
}

/// A retire's decision past this process's Gate that lands while the
/// import reads and stages the archive, after the import's first look at
/// the store: the import's journal edit reads the store's record again,
/// under the journal lock, and refuses for good; nothing is recorded and
/// nothing stays on disk.
#[tokio::test]
async fn an_import_whose_chat_the_store_closes_while_it_stages_is_refused() {
    let a = archived_stamped().await;
    let plan = Plan::at("import staged", 0, Mode::Pause);
    let (imported, marked) = tokio::join!(
        crash::PLAN.scope(
            Arc::clone(&plan),
            a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        ),
        async {
            plan.reached().await;
            let marked = decide_past_the_gate(&a);
            plan.go_on();
            marked
        }
    );
    assert_eq!(marked, vec![("s1".to_owned(), Done::Deleted)]);
    assert_closed_refusal(&imported.unwrap_err());
    assert_eq!(a.moving("s1"), None);
    assert_eq!(cut_files(&a), Vec::new());
}
