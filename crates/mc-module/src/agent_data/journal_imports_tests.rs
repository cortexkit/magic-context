//! The move journal's read of the sessions activated imports installed,
//! which a retire uses to find a moved chat that was never opened here.

use cortexkit_role_agent_data::step::Step;

use super::{Cut, Import, Imports, Journal, Prepared};

fn prepared(reference: &str, session: &str) -> Prepared {
    Prepared {
        ref_kind: "pi-session".into(),
        reference: reference.into(),
        runner: "thalamus".into(),
        harness: "pi".into(),
        session: session.into(),
        session_ref: format!("sref-{session}"),
        start: 0,
        end: 10,
        digest: "d".repeat(64),
        body: "b".repeat(64),
    }
}

fn with_cut(journal: &Journal, cut: &str, step: Step, imported: Vec<Prepared>) {
    journal
        .change(|contents| {
            contents.cuts.insert(
                cut.into(),
                Cut {
                    step,
                    imported,
                    ..Cut::default()
                },
            );
        })
        .unwrap();
}

fn import(reference: &str, session: &str) -> Import {
    Import {
        ref_kind: "pi-session".into(),
        reference: reference.into(),
        runner: "thalamus".into(),
        harness: "pi".into(),
        session: session.into(),
    }
}

/// An activated import is listed with its ref and session.
#[test]
fn an_activated_import_names_its_ref_and_session() {
    let journal = Journal::in_memory();
    with_cut(
        &journal,
        "cut-1",
        Step::Activated,
        vec![prepared("ref-1", "ses_1")],
    );
    assert_eq!(
        journal.activated_imports(),
        Imports::Read(vec![import("ref-1", "ses_1")])
    );
}

/// An aborted import installed nothing: it is not listed.
#[test]
fn an_aborted_import_is_not_listed() {
    let journal = Journal::in_memory();
    with_cut(
        &journal,
        "cut-1",
        Step::Aborted,
        vec![prepared("ref-1", "ses_1")],
    );
    assert_eq!(journal.activated_imports(), Imports::Read(Vec::new()));
}

/// An import staged and not activated installed nothing: it is not listed.
#[test]
fn a_staged_import_that_was_never_activated_is_not_listed() {
    let journal = Journal::in_memory();
    with_cut(
        &journal,
        "cut-1",
        Step::Imported,
        vec![prepared("ref-1", "ses_1")],
    );
    assert_eq!(journal.activated_imports(), Imports::Read(Vec::new()));
}

/// The same ref imported twice (moved in, away, and in again) is listed for
/// each activated import.
#[test]
fn a_ref_imported_twice_is_listed_for_each_activated_import() {
    let journal = Journal::in_memory();
    with_cut(
        &journal,
        "cut-1",
        Step::Activated,
        vec![prepared("ref-1", "ses_1")],
    );
    with_cut(
        &journal,
        "cut-2",
        Step::Activated,
        vec![prepared("ref-1", "ses_1")],
    );
    assert_eq!(
        journal.activated_imports(),
        Imports::Read(vec![import("ref-1", "ses_1"), import("ref-1", "ses_1")])
    );
}

/// While a change is being written the read does not wait and does not see
/// half of it: it answers busy.
#[test]
fn a_read_while_a_change_is_written_is_busy() {
    let journal = Journal::in_memory();
    let seen = journal.change(|_| journal.activated_imports()).unwrap();
    assert_eq!(seen, Imports::Busy);
}

/// A journal that can't be read is reported, never read as empty.
#[test]
fn an_unreadable_journal_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.json");
    std::fs::write(&path, b"{not json").unwrap();
    let journal = Journal::load(path);
    assert!(matches!(
        journal.activated_imports(),
        Imports::Unreadable(_)
    ));
}
