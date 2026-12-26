use super::*;

const RANGES: [(u64, u64); 5] = [(1, 1), (2, 3), (4, 4), (5, 5), (6, 6)];

fn exact_endpoints(chat: &SessionRef) -> [(u64, u64, String, String); RANGES.len()] {
    RANGES.map(|(start, end)| (start, end, mid(chat, start), mid(chat, end)))
}

fn seed_runner(path: &Path, chat: &SessionRef, changes: &str) {
    let context = path.join("context.db");
    if !context.exists() {
        ContextDb::create_for_tests(&context).unwrap();
        Store::open(&path.join("sessions.db"))
            .unwrap()
            .save(chat, &crate::store::Durable::default())
            .unwrap();
    }
    let conn = crate::context_db::open_connection(&context, Default::default()).unwrap();
    conn.execute("DELETE FROM compartments", []).unwrap();
    for (index, (start, end, first, last)) in exact_endpoints(chat).into_iter().enumerate() {
        conn.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'Runner summary','Details','Details',1)",
            params![chat.session, chat.harness, index as i64 + 1, start as i64, end as i64, first, last],
        ).unwrap();
    }
    conn.execute_batch(changes).unwrap();
}

fn register_list(lists: &Lists, list: &Value, from: &SessionRef, to: &SessionRef) -> Value {
    let bytes = serde_json::to_vec(list).unwrap();
    let params = json!({
        "switch_id": to.session,
        "source": from,
        "destination": to,
        "list": {"id":"dead-boundary", "bytes":bytes.len(), "sha256":format!("{:x}", Sha256::digest(&bytes)), "messages":NEWEST, "served_by":"source"},
    });
    lists
        .lists
        .lock()
        .unwrap()
        .insert("dead-boundary".into(), bytes);
    params
}

const DEAD_END: &str = "UPDATE compartments SET end_message_id='gone-end' WHERE sequence=2;";
const DEAD_START: &str = "UPDATE compartments SET start_message_id='gone-start' WHERE sequence=3;";

async fn round_trip(changes: &str, dead_endpoints: &[(usize, &str, bool)]) {
    let _serial = SERIAL.lock().await;
    let service_dir = tempfile::tempdir().unwrap();
    let operator_dir = tempfile::tempdir().unwrap();
    let path = service_dir.path();
    let plugin = name("opencode", "from");
    let from = name("broca", "from");
    let away = name("opencode2", "away");
    let returned = name("broca", "returned");
    // Keep the search history of a real import, but use native runner
    // summary ranges so both sides of each interior boundary can be pinned.
    seed_plugin(path, &plugin);
    operator(path, &request(&plugin, &from, false)).unwrap();
    seed_runner(path, &from, changes);
    let mut stale = exact_endpoints(&from);
    for &(index, id, is_end) in dead_endpoints {
        if is_end {
            stale[index].3 = id.into();
        } else {
            stale[index].2 = id.into();
        }
    }
    assert_eq!(endpoints(path, &from), stale);

    for file in ["context.db", "sessions.db"] {
        Connection::open(path.join(file))
            .unwrap()
            .execute(
                "VACUUM INTO ?1",
                [operator_dir.path().join(file).to_str().unwrap()],
            )
            .unwrap();
    }
    for (source, target, moved_sources) in [
        (&from, &away, vec![&from]),
        (&away, &returned, vec![&from, &away]),
    ] {
        let list = request(source, target, true);
        let lists = Arc::new(Lists::default());
        let args = register_list(&lists, &list, source, target);
        let service = Fixture::start(path, &lists);
        let before = stores(path);
        assert_eq!(
            outcome_module(&service, MOVE_CHECK, &args).await.unwrap(),
            json!({"state":"done", "ok":true, "messages":NEWEST, "summaries":RANGES.len(), "hidden_unsummarized":0})
        );
        assert_eq!(stores(path), before, "move.check wrote to a store");
        let done = outcome_module(&service, MOVE_RUN, &args).await.unwrap();
        let direct = operator(operator_dir.path(), &list).unwrap();
        assert_eq!(
            done,
            json!({"state":"done", "view":direct.view, "tag_checkpoint":direct.tag_checkpoint})
        );
        assert_cut(&direct.view, &mid(target, CUT));

        let operator_lists = Arc::new(Lists::default());
        let operator_module = Fixture::start(operator_dir.path(), &operator_lists);
        let req = serde_json::from_value(list).unwrap();
        for dir in [path, operator_dir.path()] {
            assert_eq!(
                endpoints(dir, target),
                exact_endpoints(target),
                "destination ids must come from the transcript before Setup"
            );
            assert!(endpoints(dir, source).is_empty());
            assert_search(dir, target, source == &away);
            assert_saved_cut(dir, target, false);
        }
        setup_moved_chat(&service, &lists, &req, &direct.view).await;
        setup_moved_chat(&operator_module, &operator_lists, &req, &direct.view).await;
        for dir in [path, operator_dir.path()] {
            assert_eq!(endpoints(dir, target), exact_endpoints(target));
            assert_saved_cut(dir, target, true);
        }
        assert_same_stores(path, operator_dir.path(), &moved_sources);
    }
}

#[tokio::test]
async fn dead_boundary_middle_end_heals_and_moves_back_with_exact_ids() {
    round_trip(DEAD_END, &[(1, "gone-end", true)]).await;
}

#[tokio::test]
async fn dead_boundary_middle_start_heals_and_moves_back_with_exact_ids() {
    round_trip(DEAD_START, &[(2, "gone-start", false)]).await;
}

#[tokio::test]
async fn dead_boundaries_in_nonadjacent_summaries_heal_and_move_back_with_exact_ids() {
    round_trip(
        "UPDATE compartments SET end_message_id='gone-end' WHERE sequence=2;
         UPDATE compartments SET start_message_id='gone-start' WHERE sequence=4;",
        &[(1, "gone-end", true), (3, "gone-start", false)],
    )
    .await;
}

#[tokio::test]
async fn dead_boundary_same_request_returns_saved_answer() {
    let _serial = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let from = name("broca", "from");
    let to = name("opencode2", "away");
    seed_runner(path, &from, DEAD_END);
    let lists = Arc::new(Lists::default());
    let args = register_list(&lists, &request(&from, &to, true), &from, &to);
    let service = Fixture::start(path, &lists);
    let checked = outcome_module(&service, MOVE_CHECK, &args).await.unwrap();
    assert_eq!(checked["ok"], true, "{checked}");
    let moved = outcome_module(&service, MOVE_RUN, &args).await.unwrap();
    assert_eq!(moved["state"], "done", "{moved}");
    assert_eq!(endpoints(path, &to), exact_endpoints(&to));
    let after_move = stores(path);
    drop(service);
    let empty_lists = Arc::new(Lists::default());
    let restarted = Fixture::start(path, &empty_lists);
    let retried = outcome_module(&restarted, MOVE_RUN, &args).await.unwrap();
    assert_eq!(result_bytes(&retried), result_bytes(&moved));
    assert_eq!(empty_lists.pages.load(Ordering::SeqCst), 0);
    assert_eq!(stores(path), after_move);
}

async fn refuses(changes: &str, count: u64, first: (u64, &str, u64)) {
    let _serial = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let from = name("broca", "from");
    let to = name("opencode2", "away");
    seed_runner(path, &from, changes);
    let lists = Arc::new(Lists::default());
    let list = request(&from, &to, true);
    let args = register_list(&lists, &list, &from, &to);
    let service = Fixture::start(path, &lists);
    let before = stores(path);
    assert_eq!(
        outcome_module(&service, MOVE_CHECK, &args).await.unwrap(),
        json!({"state":"done", "ok":false, "obstacles":[{"code":"ordinal_mismatch", "count":count}], "hidden_unsummarized":0}),
        "move.check must count the unproven boundaries"
    );
    assert_eq!(
        outcome_module(&service, MOVE_RUN, &args)
            .await
            .unwrap_err()
            .code,
        NOT_CHECKED
    );
    let (sequence, stored, ordinal) = first;
    assert_eq!(
        operator(path, &list).map(|_| ()),
        Err(format!("ordinal_mismatch: summary {sequence} of from stores message {stored} at {ordinal}, but the transcript has from-{ordinal} there")),
        "operator move-in must refuse at the first unproven boundary"
    );
    assert_eq!(stores(path), before, "refusal changed the stores");
}

#[tokio::test]
async fn dead_boundary_refuses_an_id_present_at_another_number() {
    refuses(
        "UPDATE compartments SET end_message_id='from-5' WHERE sequence=2;",
        1,
        (2, "from-5", 3),
    )
    .await;
}

#[tokio::test]
async fn dead_boundary_refuses_when_the_other_boundary_is_off_by_one() {
    refuses(
        "UPDATE compartments SET start_message_id='gone-start',end_message_id='from-3' WHERE sequence=3;",
        2, (3, "gone-start", 4),
    ).await;
}

#[tokio::test]
async fn dead_boundary_refuses_when_the_neighbour_sequence_is_missing() {
    // The range before sequence 3 still exists but is not sequence 2.
    refuses(
        &format!("{DEAD_START} UPDATE compartments SET sequence=0 WHERE sequence=2;"),
        1,
        (3, "gone-start", 4),
    )
    .await;
}

#[tokio::test]
async fn dead_boundary_refuses_when_the_neighbour_is_not_contiguous() {
    refuses(&format!("{DEAD_START} UPDATE compartments SET end_message=4,end_message_id='from-4' WHERE sequence=2;"),
        1, (3, "gone-start", 4),
    ).await;
}

#[tokio::test]
async fn dead_boundary_refuses_when_the_neighbour_facing_id_is_wrong() {
    refuses(
        &format!("{DEAD_START} UPDATE compartments SET end_message_id='from-1' WHERE sequence=2;"),
        2,
        (2, "from-1", 3),
    )
    .await;
}

#[tokio::test]
async fn dead_boundary_refuses_an_owner_end_as_a_neighbour_witness() {
    refuses(
        &format!("{DEAD_START} UPDATE compartments SET end_message_id='from-2' WHERE sequence=2;"),
        2,
        (2, "from-2", 3),
    )
    .await;
}

#[tokio::test]
async fn dead_boundary_refuses_the_newest_summarys_end() {
    refuses(
        "UPDATE compartments SET end_message_id='gone-end' WHERE sequence=5;",
        1,
        (5, "gone-end", 6),
    )
    .await;
}

#[tokio::test]
async fn dead_boundary_refuses_the_oldest_summarys_start() {
    refuses(
        "UPDATE compartments SET start_message_id='gone-start' WHERE sequence=1;",
        1,
        (1, "gone-start", 1),
    )
    .await;
}

#[tokio::test]
async fn dead_boundary_refuses_both_ids_gone() {
    refuses("UPDATE compartments SET start_message_id='gone-start',end_message_id='gone-end' WHERE sequence=3;",
        2, (3, "gone-start", 4),
    ).await;
}

#[tokio::test]
async fn dead_boundary_refuses_mutually_dependent_neighbours() {
    refuses(&format!("{DEAD_END} {DEAD_START}"), 2, (2, "gone-end", 3)).await;
}

#[tokio::test]
async fn dead_boundary_refuses_standalone_plugin_numbering() {
    let _serial = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let plugin = name("opencode", "original");
    let broca = name("broca", "original");
    seed_plugin(path, &plugin);
    Connection::open(path.join("context.db"))
        .unwrap()
        .execute(
            "UPDATE compartments SET end_message_id='gone-end' WHERE sequence=1",
            [],
        )
        .unwrap();
    let lists = Arc::new(Lists::default());
    let list = request(&plugin, &broca, false);
    let args = register_list(&lists, &list, &plugin, &broca);
    let service = Fixture::start(path, &lists);
    let before = stores(path);
    assert_eq!(
        outcome_module(&service, MOVE_CHECK, &args)
            .await
            .unwrap_err()
            .code,
        super::super::list::LIST_UNREADABLE
    );
    assert_eq!(
        outcome_module(&service, MOVE_RUN, &args)
            .await
            .unwrap_err()
            .code,
        NOT_CHECKED
    );
    assert_eq!(operator(path, &list).map(|_| ()), Err("ordinal_mismatch: summary 1 of original stores message gone-end at 2, but the transcript has original-2 there".into()));
    assert_eq!(stores(path), before);
}
