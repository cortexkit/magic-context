use super::*;
use crate::memory_categories::pack_state_tests::{context, reports, PROJECT};
use crate::session::Session;

fn read_meta(replica: &mut Replica) -> Value {
    let method = "session_data.read";
    let reply = replica
        .read(method, &tests::request(json!({"section":"meta"})))
        .unwrap();
    serde_json::from_slice(&reply_bytes(method, reply).unwrap()).unwrap()
}

#[test]
fn session_meta_reports_all_pack_states_live_and_from_a_cold_checkpoint() {
    for (state, expected) in reports() {
        let expected = json!({"project":expected});
        let context = context(state, PROJECT);
        let mut live = tests::replica(None);
        let mut session = Session::app_sample_session();
        session.set_memory_context(context.clone());
        live.update(session.app_update());
        let live_reply = read_meta(&mut live);
        assert_eq!(
            live_reply["result"]["row"]["memory_packs"], expected,
            "live {state}"
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = crate::store::Store::open(&path).unwrap();
        store.keep_memory_context(&tests::key(), context);
        // A checkpoint made before meta reported `memory_packs`.
        tests::save_fixture(&store, &Session::app_sample_snapshot(), None);
        let mut cold = tests::replica(None);
        cold.snapshots.clear();
        cold.store =
            Some(Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap());
        cold.load();
        let cold_reply = read_meta(&mut cold);
        assert_eq!(
            cold_reply["result"]["row"]["memory_packs"], expected,
            "cold {state}"
        );
        assert_eq!(
            read_meta(&mut cold)["result"]["row"]["memory_packs"],
            expected
        );
        assert_eq!(
            cold.cache.loads, 1,
            "warm meta should reuse the loaded checkpoint"
        );
    }
}

#[test]
fn session_meta_reason_is_the_reason_ctx_memory_gives_for_both_actions() {
    let mut conn = Connection::open_in_memory().unwrap();
    let key = tests::key();
    for (state, _) in reports()
        .into_iter()
        .filter(|(state, _)| *state != "chosen")
    {
        let context = context(state, PROJECT);
        let mut replica = tests::replica(None);
        let mut session = Session::app_sample_session();
        session.set_memory_context(context.clone());
        replica.update(session.app_update());
        let reply = read_meta(&mut replica);
        let reason = reply["result"]["row"]["memory_packs"]["project"]["reason"]
            .as_str()
            .unwrap();
        let authority = crate::memory_levels::Authority::from_context(&context);
        let writer = crate::memory_writes::Writer {
            harness: &key.harness,
            session: &key.session,
            project: PROJECT,
            authority: authority.as_ref(),
            line: None,
        };
        for (action, outcome) in [
            ("write", "memory was not saved"),
            ("update", "nothing was changed"),
        ] {
            let input =
                json!({"action":action,"category":"project-rules","content":"test fact","ids":[1]});
            assert_eq!(
                crate::memory_tool::run(&mut conn, &writer, &input).unwrap_err(),
                format!("Error: {reason}; {outcome}."),
                "{state}: {action}"
            );
        }
    }
}

#[test]
fn project_stats_reports_the_latest_resolved_pack_not_the_first_session() {
    let fixture = fixture_tests::Fixture::new();
    let store = crate::store::Store::open(&fixture.dir.path().join("sessions.db")).unwrap();
    let project = fixture_tests::PROJECT;
    let no_context = SessionRef::new("runner", "harness", "000-no-context");
    let method = "memories.stats";
    let params = json!({"level":"project","owner":project});
    for (i, (state, expected)) in reports().into_iter().enumerate() {
        // The newest context sorts after older ones, and a session
        // without a context sorts before them all.
        let key = SessionRef::new("runner", "harness", format!("s-{i:04}"));
        store.keep_memory_context(&key, context(state, project));
        store.keep_memory_context(
            &SessionRef::new("runner", "harness", format!("other-{i}")),
            context("conflict", "pj-other"),
        );
        let mut replica = fixture.replica();
        replica.session_seen(
            no_context.clone(),
            project.into(),
            "/work/sample".into(),
            "head".into(),
        );
        let result = replica.read(method, &params).unwrap();
        let reply: Value = serde_json::from_slice(&reply_bytes(method, result).unwrap()).unwrap();
        assert_eq!(
            reply["result"]["memory_packs"],
            json!({"project":expected}),
            "{state}"
        );
    }
    for params in [
        json!({"level":"global"}),
        json!({"level":"workspace","owner":"sample-workspace"}),
    ] {
        let reply = fixture.replica().read(method, &params).unwrap();
        assert!(reply.get("memory_packs").is_none());
    }
}
