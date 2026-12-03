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
                .recv_timeout(Duration::from_secs(10))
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
    let line = "a staged snapshot of a chat a retire closed was left by an agent-data cut";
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
    assert!(resumed.message.contains("session_retired"), "{resumed:?}");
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
