use super::*;

fn assert_resume_after_finalization(setup: bool, at_save: bool) {
    let fixture = std::rc::Rc::new(Fixture::new());
    fixture.carry_rows();
    let req = request(FORWARD);
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("runner/state_save"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));

    let first = std::rc::Rc::new(RefCell::new(None));
    let output = first.clone();
    let first_fixture = fixture.clone();
    let finish = Box::new(move || {
        let fixture = first_fixture;
        let req = request(FORWARD);
        let first_reply = fixture.run(&req).unwrap();
        if setup {
            let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
            let db = ContextDb::open_for_move(&fixture.path("context.db")).unwrap();
            let setup = SetupRequest::new(
                req.preset.clone(),
                req.model.clone(),
                req.context_window,
                req.output_reserve,
                req.rules.clone(),
                Vec::new(),
                req.now,
            )
            .with_newest(req.newest.clone());
            let route = Route {
                session: req.session.clone(),
                project: None,
                workdir: None,
                paying_agent: None,
                chat_scope: None,
                agent_id: None,
            };
            let mut session = Session::new(
                &route,
                &setup,
                preset::features(&req.preset).unwrap(),
                Some(Arc::new(db)),
            );
            let saved = store.load(&req.session).unwrap();
            assert!(saved.move_reply.is_some());
            session.restore(saved);
            let mut serving = session.durable();
            assert!(serving.move_reply.is_none());
            serving.version += 1;
            store.save(&req.session, &serving).unwrap();
        }
        *output.borrow_mut() = Some((first_reply, fixture.bytes()));
    });
    if at_save {
        runner::BEFORE_RUNNER_STATE_SAVE.with_borrow_mut(|hook| *hook = Some(finish));
    } else {
        runner::BETWEEN_RESUME_READS.with_borrow_mut(|hook| *hook = Some(finish));
    }
    let second = fixture.run(&req);
    let (first, before) = first
        .borrow_mut()
        .take()
        .expect("second mover did not reach the resume read");
    if setup {
        assert!(
            fixture.bytes() == before,
            "rerun overwrote the serving session's state"
        );
        let expected = fixture.run(&req).unwrap_err();
        assert!(expected.starts_with("session_already_moved:"));
        assert_eq!(second.unwrap_err(), expected);
    } else {
        let second = second.expect("rerun did not return the first finisher's reply");
        assert_eq!(
            serde_json::to_vec(&second).unwrap(),
            serde_json::to_vec(&first).unwrap()
        );
    }
    assert!(
        fixture.bytes() == before,
        "rerun changed a store after another mover finished"
    );
}

#[test]
fn review4_rerun_that_sees_the_first_finisher_between_its_reads() {
    assert_resume_after_finalization(false, false);
}

#[test]
fn rerun_after_finisher_and_setup_leaves_both_stores_byte_identical() {
    assert_resume_after_finalization(true, false);
}

#[test]
fn closing_r30_finisher_and_setup_after_the_second_read() {
    assert_resume_after_finalization(true, true);
}

#[test]
fn competing_saves_before_setup_leave_one_copy_of_the_prepared_state() {
    assert_resume_after_finalization(false, true);
}

fn saved_move_state(checksum: &str) -> Durable {
    Durable {
        version: 3,
        move_reply: Some(crate::store::MoveReplyReceipt {
            checksum: checksum.into(),
            reply: "{}".into(),
        }),
        ..Default::default()
    }
}

#[test]
fn conditional_move_save_does_not_replace_a_different_receipt() {
    let fixture = Fixture::new();
    let target = request(FORWARD).session;
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    store.save(&target, &saved_move_state("different")).unwrap();
    let before = fixture.bytes();
    assert!(!store
        .save_for_move(&target, &saved_move_state("ours"))
        .unwrap());
    assert!(fixture.bytes() == before);
}

#[test]
fn conditional_move_save_checks_the_database_even_with_a_cached_receipt() {
    let fixture = Fixture::new();
    let target = request(FORWARD).session;
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    let prepared = saved_move_state("ours");
    assert!(store.save_for_move(&target, &prepared).unwrap());
    Store::open_for_move(&fixture.path("sessions.db"))
        .unwrap()
        .save(
            &target,
            &Durable {
                version: 4,
                ..Default::default()
            },
        )
        .unwrap();
    let before = fixture.bytes();
    assert!(!store.save_for_move(&target, &prepared).unwrap());
    assert!(fixture.bytes() == before);
}
