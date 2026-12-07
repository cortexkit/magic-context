use super::*;

#[tokio::test]
async fn serving_upkeep_warns_for_each_old_move_at_most_once_an_hour() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let fence = |source: &str, target: &str, state: &str| {
        let body = serde_json::json!({
            "version": 3, "state": state, "source_runner_entries": true,
            "source_harness": "pi", "source_session": source,
            "harness": "opencode2", "session": target,
            "prepared": {"moved_at": 10_000},
        });
        db.with_connection(|conn| {
            for key in [fence_key("pi", source), fence_key("opencode2", target)] {
                conn.execute(
                    "INSERT OR REPLACE INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
                    params![key, body.to_string()],
                )
                .unwrap();
            }
        });
    };
    fence("first-source", "first-destination", "moving");
    fence("second-source", "second-destination", "moving");
    fence("finished-source", "finished-destination", "moved");
    let mut warnings = Warnings::default();
    let base = Instant::now();
    let tick = async |warnings: &mut Warnings, age_minutes: i64, tick_minutes: u64| {
        crate::test_log::logged_async(warnings.check(
            path.clone(),
            10_000 + age_minutes * 60_000,
            || base + Duration::from_secs(tick_minutes * 60),
        ))
        .await
        .1
    };

    assert!(tick(&mut warnings, 10, 0).await.is_empty());
    let first = tick(&mut warnings, 11, 1).await;
    let lines: Vec<_> = first.lines().collect();
    assert_eq!(lines.len(), 2, "{first}");
    for (line, name) in lines.into_iter().zip(["first", "second"]) {
        assert!(
            line.contains("WARN")
                && line.contains("if it has stopped, send the same move request again"),
            "{line}"
        );
        for field in [
            "source_harness=pi".into(),
            "destination_harness=opencode2".into(),
            format!("source_session={name}-source"),
            format!("destination_session={name}-destination"),
        ] {
            assert!(line.contains(&field), "missing {field} in {line}");
        }
    }
    // A wall-clock correction must not forget a warning already issued.
    assert!(tick(&mut warnings, 5, 2).await.is_empty());
    assert!(tick(&mut warnings, 70, 60).await.is_empty());
    fence("first-source", "first-destination", "moved");
    let later = tick(&mut warnings, 71, 61).await;
    assert_eq!(later.lines().count(), 1, "{later}");
    assert!(
        later.contains("second-source") && later.contains("second-destination"),
        "{later}"
    );
}
