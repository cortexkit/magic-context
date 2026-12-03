use super::*;

fn assert_resume_after_finalization(setup: bool) {
    let fixture = std::rc::Rc::new(Fixture::new());
    fixture.carry_rows();
    let req = request(FORWARD);
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("runner/state_save"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));

    let first = std::rc::Rc::new(RefCell::new(None));
    let output = first.clone();
    let first_fixture = fixture.clone();
    runner::BETWEEN_RESUME_READS.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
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
        }));
    });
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
    assert_resume_after_finalization(false);
}

#[test]
fn rerun_after_finisher_and_setup_leaves_both_stores_byte_identical() {
    assert_resume_after_finalization(true);
}
