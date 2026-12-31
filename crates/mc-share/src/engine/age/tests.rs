use super::*;
use crate::{
    hub::PartName,
    store::Update,
    tests::{
        courses::{age::file_covers_two_mail_arrivals, body, message, Node},
        run, Keys, MemoryHub,
    },
    Rank,
};

struct Fixture {
    hub: MemoryHub,
    node: Node,
    now: i64,
    observed: View,
}

impl Fixture {
    fn new() -> Self {
        let (mut hub, time, mut node) = file_covers_two_mail_arrivals();
        let now = time.now_ms() + MAX_FILE_AGE;
        let observed = run(node
            .engine
            .check(&mut hub, &mut node.store, &node.keys, now, false))
        .unwrap();
        Self {
            hub,
            node,
            now,
            observed,
        }
    }

    fn expire(&mut self, mailbox: Mailbox) -> bool {
        run(self.node.engine.expire_mail(
            &mut self.hub,
            &mut self.node.store,
            &self.node.keys,
            self.now,
            &self.observed,
            &mailbox,
        ))
        .unwrap()
    }

    fn clear(&mut self) -> bool {
        run(self.node.engine.clear_aged(
            &mut self.hub,
            &mut self.node.store,
            &self.node.keys,
            self.now,
            &self.observed,
            &self.observed.mailbox,
        ))
        .unwrap()
    }

    fn current(&self) -> &Current {
        self.observed.current.as_ref().unwrap()
    }

    fn live_head(&mut self) -> StoredHead {
        run(self.hub.head()).unwrap().unwrap()
    }

    fn previous_part(&self) -> PartName {
        PartName {
            file: self.current().head.previous.as_ref().unwrap().file.clone(),
            index: 0,
        }
    }

    fn assert_both_messages_present(&mut self) {
        for number in [1, 2] {
            assert!(
                run(self.hub.message(number)).unwrap().is_some(),
                "message {number} was cleared"
            );
        }
    }

    fn assert_previous_intact(&mut self, original: StoredHead) {
        let previous = self.previous_part();
        assert_eq!(self.live_head(), original, "the head must not be fenced");
        assert!(run(self.hub.part(&previous)).unwrap().is_some());
    }
}

#[test]
fn expire_mail_does_not_open_a_file_for_a_different_mailbox() {
    let mut f = Fixture::new();
    let seen = f.observed.mailbox;
    assert!(f.current().mail_due(f.now, &seen));
    let wrong = Mailbox {
        created: seen.created + 1,
        ..seen
    };
    assert!(!f.expire(wrong));
    f.assert_both_messages_present();
}

#[test]
fn expire_mail_rechecks_the_exact_head_before_using_its_cut() {
    let mut f = Fixture::new();
    let old = f.live_head();
    assert!(matches!(
        run(f.hub.replace_head(Some(old.number), &old.bytes)).unwrap(),
        Published::Accepted(_)
    ));
    assert!(f.expire(f.observed.mailbox));
    f.assert_both_messages_present();
    f.observed = f.node.engine.view.clone().unwrap();
    assert!(f.expire(f.observed.mailbox));
    assert_eq!(run(f.hub.mailbox()).unwrap().first, 3);
}

#[test]
fn expire_mail_leaves_young_mail_after_another_reader_clears_the_oldest() {
    let mut f = Fixture::new();
    let seen = f.observed.mailbox;
    assert!(f.current().mail_due(f.now, &seen));
    run(f.hub.purge_mailbox(1)).unwrap();
    let fresh = run(f.hub.mailbox()).unwrap();
    assert_eq!(fresh.first, 2);
    assert!(f.now - fresh.first_at.unwrap() < MAX_COVERED_MAIL_AGE);
    assert!(f.expire(seen));
    assert!(run(f.hub.message(2)).unwrap().is_some());
}

#[test]
fn expire_mail_checks_for_part_loss_even_after_opening_the_part() {
    let mut f = Fixture::new();
    f.hub.after_part_read = Some(|hub, name| run(hub.purge_part(name)).unwrap());
    assert!(f.expire(f.observed.mailbox));
    assert!(!run(f.hub.list_parts())
        .unwrap()
        .iter()
        .any(|name| name.file == f.current().file.file));
    assert!(
        !f.node.store.state().unwrap().damaged_file,
        "the verification already received intact bytes"
    );
    f.assert_both_messages_present();
}

#[test]
fn clear_aged_drops_a_previous_reference_even_if_its_parts_are_already_gone() {
    let mut f = Fixture::new();
    let previous = f.previous_part();
    run(f.hub.purge_part(&previous)).unwrap();
    let original = f.live_head();
    assert!(f.clear());
    let changed = f.live_head();
    assert_ne!(original.number, changed.number);
    let (id, head) = run(wire::open_head(&f.node.keys, &changed.bytes)).unwrap();
    assert_eq!(id, f.current().file.file);
    assert!(head.previous.is_none());
}

#[test]
fn clear_aged_cannot_delete_parts_after_another_head_wins() {
    let mut f = Fixture::new();
    let original = f.live_head();
    assert!(matches!(
        run(f.hub.replace_head(Some(original.number), &original.bytes)).unwrap(),
        Published::Accepted(_)
    ));
    let winner = f.live_head();
    assert_ne!(original.number, winner.number);
    assert!(f.clear());
    f.assert_previous_intact(winner);
}

#[test]
fn clear_aged_opens_the_current_parts_and_leaves_previous_if_one_is_broken() {
    let mut f = Fixture::new();
    let original = f.live_head();
    let part = PartName {
        file: f.current().file.file.clone(),
        index: 0,
    };
    run(f.hub.purge_part(&part)).unwrap();
    assert!(matches!(
        run(f.hub.upload(&part, b"unreadable part")).unwrap(),
        Published::Accepted(_)
    ));
    assert!(f.clear());
    assert!(
        f.node.store.state().unwrap().damaged_file,
        "presence alone does not verify a part"
    );
    f.assert_previous_intact(original);
}

#[test]
fn clear_aged_leaves_previous_when_the_final_check_enters_recovery() {
    let mut f = Fixture::new();
    let original = f.live_head();
    let mut state = f.node.store.state().unwrap();
    assert_eq!(state.position.number, f.current().head.at);
    state.position.id = Some("cursor-from-before-a-restore".into());
    f.node.store.apply(Update::State(state)).unwrap();
    assert!(f.clear());
    let state = f.node.store.state().unwrap();
    assert!(state.recovery.is_some());
    assert!(!state.damaged_file);
    f.assert_previous_intact(original);
}

#[test]
fn clear_aged_keeps_new_mail_but_need_not_keep_the_previous_file_for_it() {
    let mut f = Fixture::new();
    let original = f.live_head();
    let keys: &Keys = &f.node.keys;
    let number = message(
        &mut f.hub,
        keys,
        "concurrent-edit",
        &body("new", Rank::default(), "Use the green folder.", &[]),
    );
    assert!(number > f.observed.mailbox.last);
    assert!(f.clear());
    let changed = f.live_head();
    assert_ne!(original.number, changed.number);
    assert!(run(f.hub.message(number)).unwrap().is_some());
    assert!(run(wire::open_head(&f.node.keys, &changed.bytes))
        .unwrap()
        .1
        .previous
        .is_none());
}
