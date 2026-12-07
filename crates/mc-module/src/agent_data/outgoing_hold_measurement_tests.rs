use super::*;
use crate::{context_db::ContextDb, move_in::MoveRequest, store::Store};
use serde_json::json;

#[test]
#[ignore = "release-build write-hold measurement at two metadata sizes"]
fn measure_keyed_chat_holds() {
    for size in [120_000i64, 400_000] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        ContextDb::create_for_tests(&path).unwrap();
        let mut conn = crate::agent_data::source::connect(&path).unwrap();
        conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < ?1)
             INSERT INTO schema_migrations_meta(key,value) SELECT ?2 || i,'[]' FROM n",
            params![size, "retire_plan:unrelated-"],
        )
        .unwrap();
        let at = SessionRef::new("runner", "pi", "s1");
        let install = crate::agent_data::install::key("cut", &at.harness, &at.session);
        let timing = crate::context_db::timing::transactions();
        for _ in 0..200 {
            assert!(
                crate::agent_data::install::claim(&mut conn, "cut", std::slice::from_ref(&at))
                    .unwrap()
                    .is_none()
            );
            crate::retire::rows::unname_plan(&conn, std::slice::from_ref(&at.session), &install)
                .unwrap();
            assert!(matches!(
                claim(&mut conn, &at, "cut").unwrap(),
                Claim::Taken
            ));
            conn.execute(
                "DELETE FROM schema_migrations_meta WHERE key=?1",
                [key(&at.harness, &at.session)],
            )
            .unwrap();
        }
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        for sample in 0..20 {
            let request: MoveRequest = serde_json::from_value(json!({
                "source_harness":"opencode2", "source_session":format!("from-{sample}"),
                "session":{"runner":"runner","harness":"pi","session":format!("to-{sample}")},
                "source_runner_entries":true,"preset":"head","model":{"provider":"test","model":"m"},
                "rules":{"signed_parts":"none","history_edit_cost":"suffix"},"context_window":100_000,"output_reserve":1_000,"now":10,
                "newest":{"ordinal":1,"mid":"first","digest":"synthetic"},
                "messages":[{"mid":"first","entry":1,"source_entry":1}]
            })).unwrap();
            crate::move_in::move_in(
                ContextDb::open_for_move(&path).unwrap(),
                &store,
                &crate::pass::Settings::default().into(),
                &request,
            )
            .unwrap();
        }
        let measured = timing.take();
        for phase in ["install/claim", "prepare/outgoing_hold", "stage/ready"] {
            let mut times: Vec<_> = measured
                .iter()
                .filter(|sample| sample.phase == phase)
                .map(|sample| sample.sample.elapsed.as_secs_f64() * 1000.)
                .collect();
            times.sort_by(f64::total_cmp);
            let n = times.len();
            eprintln!("HOLD_TIMING metadata={size} phase={phase} n={n} median_ms={:.3} p95_ms={:.3} max_ms={:.3}", times[n / 2], times[n*95/100], times[n-1]);
        }
        for (name, sql, args) in [
            (
                "mover hold",
                crate::agent_data::install::MOVER_HOLD_QUERY,
                vec![
                    crate::move_in::fence_key("pi", "s1"),
                    crate::retire::rows::plan_key("s1"),
                    crate::move_in::RUNNER_PROGRESS_PREFIX.into(),
                ],
            ),
            ("outgoing owner", OWNER_QUERY, vec![key("pi", "s1")]),
        ] {
            let plan = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(rusqlite::params_from_iter(args), |row| {
                    row.get::<_, String>(3)
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            eprintln!("HOLD_PLAN {name}: {plan:?}");
        }
    }
}
