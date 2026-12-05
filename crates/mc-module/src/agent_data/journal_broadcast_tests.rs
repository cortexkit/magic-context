//! The journal's transitions tell the gate's followers only after the
//! journal's lock is released: a follower woken by a change never finds the
//! journal still locked by the change that woke it.

use std::sync::{Arc, Mutex, Weak};

use cortexkit_role_compaction::read::SessionRef;

use super::{Imports, Journal, Released};
use crate::agent_data::gate::SwitchKind;

/// Records, for each change the gate tells, whether the journal's lock was
/// free at that moment. `activated_imports` answers `Busy` exactly when the
/// lock is held, by any thread, this one included.
fn watch_lock(journal: &Arc<Journal>) -> Arc<Mutex<Vec<bool>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let weak: Weak<Journal> = Arc::downgrade(journal);
    let record = Arc::clone(&seen);
    journal.gate().on_tell.set(move || {
        if let Some(journal) = weak.upgrade() {
            let free = !matches!(journal.activated_imports(), Imports::Busy);
            record.lock().unwrap().push(free);
        }
    });
    seen
}

#[test]
fn every_journal_transition_tells_its_change_after_the_lock_is_released() {
    let journal = Arc::new(Journal::in_memory());
    // A follower, so the gate builds and sends its changes.
    let mut changes = journal.gate().subscribe_changes();
    let seen = watch_lock(&journal);
    let names = vec![("opencode".to_owned(), "a".to_owned())];
    let to = SessionRef::new("runner", "claude-code", "b");

    let guard = journal
        .hold_for_switch(&names, SwitchKind::Check, &to)
        .expect("nothing holds the chat");
    journal.upgrade_switch(&guard);
    journal
        .change(|contents| {
            contents.session_mut("runner", "pi", "c").released = Some(Released {
                cut: "cut-1".into(),
                holder: "author".into(),
                holder_box: None,
                archive: None,
            });
        })
        .unwrap();

    assert_eq!(
        *seen.lock().unwrap(),
        vec![true, true, true],
        "hold, upgrade and journal change each told once, with the lock free"
    );
    // Each told a change, of the names it changed.
    for expected in [&names, &names] {
        let change = changes.try_recv().unwrap();
        assert!(
            change.concerns(&expected[0].0, &expected[0].1),
            "{change:?}"
        );
    }
    assert!(changes.try_recv().unwrap().concerns("pi", "c"));
    drop(guard);
}
