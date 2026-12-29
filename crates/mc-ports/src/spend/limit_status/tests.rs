use super::*;
use serde_json::json;

#[test]
fn recorded_status_replies_show_whether_the_refusal_still_holds() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../mc-module/testdata/spend-limit-room-v1-pretag");
    let mut count = 0;
    for entry in dir.read_dir().unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let vector: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let limit = SpendLimit::deserialize(&vector["refused_by"]).unwrap();
        let status = Status::from_reply(&serde_json::to_vec(&vector["reply"]).unwrap());
        assert_eq!(
            !status.releases(&refused_limit(&limit)),
            vector["limit_still_holds"].as_bool().unwrap(),
            "{}",
            path.display(),
        );
        count += 1;
    }
    assert!(count >= 8);
}

fn project() -> Limit {
    Limit {
        scope: "project".into(),
        id: Some("work".into()),
        period: "day".into(),
        resets_at_ms: 100,
        room_nanos: 2,
    }
}

fn status(project: Value) -> Status {
    Status::Reply(json!({
        "overall": {"day": {"resets_at_ms": 100, "priced_nanos": 0, "held_nanos": 0, "estimated_nanos": 0}},
        "project": project,
    }))
}

#[test]
fn project_requires_more_room_not_a_different_split_of_the_same_spend() {
    let reply = |reset, priced, held, estimated| {
        status(json!({
            "work": {
                "day": {"resets_at_ms": reset, "limit_nanos": 10,
                        "priced_nanos": priced, "held_nanos": held, "estimated_nanos": estimated},
            },
        }))
    };
    let limit = project();
    assert!(!reply(100, 8, 0, 0).releases(&limit));
    assert!(!reply(100, 1, 3, 4).releases(&limit));
    assert!(reply(100, 1, 3, 3).releases(&limit));
    assert!(reply(101, 1, 3, 4).releases(&limit));
    assert!(status(json!({"another_project": {}})).releases(&limit));
    assert!(!reply(100, u64::MAX, 1, 1).releases(&limit));
}

#[test]
fn only_definite_absence_releases_without_a_readable_status() {
    let limit = project();
    for bytes in [
        &b"not json"[..],
        b"{}",
        br#"{"error":{"code":"refused"}}"#,
        br#"{"result":{"project":{}}}"#,
        br#"{"result":{"overall":{},"project":{}}}"#,
    ] {
        assert!(!Status::from_reply(bytes).releases(&limit));
    }
    for amount in [json!(-1), json!(1.5), json!("0")] {
        assert!(!status(json!({"work":{"day": {
            "resets_at_ms": 101, "limit_nanos": 100, "priced_nanos": amount,
            "estimated_nanos": 0, "held_nanos": 0,
        }}}))
        .releases(&limit));
    }
    assert!(!status(json!({})).releases(&Limit {
        scope: "other".into(),
        ..project()
    }));
    assert!(!status(json!({})).releases(&Limit {
        period: "other".into(),
        ..project()
    }));
    assert!(Status::TrackerAbsent.releases(&limit));
}

/// A refused run can be larger than the whole limit. The default for all
/// agents then gives no more room than before, although nothing is spent.
#[test]
fn an_agent_without_a_row_has_the_default_limit() {
    let reply = |default: Value| {
        Status::Reply(json!({
            "overall": {"day": {"resets_at_ms": 100, "priced_nanos": 0, "held_nanos": 0, "estimated_nanos": 0}},
            "alfonso": {},
            "alfonso_default": default,
        }))
    };
    let limit = Limit {
        scope: "alfonso".into(),
        ..project()
    };
    assert!(!reply(json!({"day_nanos": 2})).releases(&limit));
    assert!(reply(json!({"day_nanos": 3})).releases(&limit));
    assert!(reply(json!({"month_nanos": 2})).releases(&limit));
    assert!(!reply(json!({"day_nanos": "3"})).releases(&limit));
}
