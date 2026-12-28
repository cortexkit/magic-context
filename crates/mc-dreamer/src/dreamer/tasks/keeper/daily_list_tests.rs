use super::*;

const PROJECT: &str = "fixture:list";

fn date(day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, day).unwrap()
}

fn store() -> (tempfile::TempDir, ContextDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    (dir, db)
}

fn queue(db: &ContextDb, day: u32, kind: &str, item: Value) {
    db.with_connection(|conn| conn.execute(
        "INSERT INTO keeper_list_items(project_id,pass_date,kind,payload_json) VALUES (?1,?2,?3,?4)",
        params![PROJECT, date(day).to_string(), kind, item.to_string()],
    )).unwrap();
}

fn proposal(db: &ContextDb, day: u32, id: i64, mut item: Value) -> i64 {
    let number: i64 = db.with_connection(|conn| conn.query_row(
        "INSERT INTO keeper_proposals(project_id,memory_id,memory_revision,verdict_kind,payload_json,evidence_json)
         VALUES (?1,?2,1,?3,'{}','{}') RETURNING proposal_id",
        params![PROJECT,id,item["verdict"].as_str()], |row| row.get(0),
    )).unwrap();
    item["id"] = json!(id);
    item["proposal_id"] = json!(number);
    queue(db, day, "proposal", item);
    number
}

fn event_on(db: &ContextDb, day: u32) -> Option<Event> {
    db.with_connection(|conn| by_key(conn, &format!("{PROJECT}:{}", date(day))))
        .unwrap()
}

fn body(db: &ContextDb, day: u32) -> Value {
    let event = event_on(db, day).expect("sealed body");
    assert!(event.body.len() <= 24 * 1024);
    assert_eq!(event.digest, docs_proposals::sha256(event.body.as_bytes()));
    serde_json::from_str(&event.body).unwrap()
}

fn pass(db: &ContextDb, day: u32, status: &str) {
    db.with_connection(|conn| conn.execute(
        "INSERT INTO keeper_passes(run_id,project_id,pass_date,project_folder,status) VALUES (?1,?2,?1,'/fixture',?3)",
        params![date(day).to_string(),PROJECT,status],
    )).unwrap();
}

/// The fields Automations' keeper-list flow reads from every item, with the
/// JSON type each must keep.
fn assert_flow_fields(item: &Value, kind: &str) {
    assert!(item["id"].is_i64(), "{item}");
    assert!(item["verdict"].is_string(), "{item}");
    assert!(item["confidence"].is_i64(), "{item}");
    assert!(item["note"].is_string(), "{item}");
    match kind {
        "proposal" => {
            assert!(item["proposal_id"].is_i64(), "{item}");
            assert!(item["calls"]["accept"].is_object(), "{item}");
            assert!(item["calls"]["decline"].is_object(), "{item}");
        }
        _ => assert!(item["calls"]["restore"].is_object(), "{item}"),
    }
    for dropped in ["old_text", "new_text", "evidence"] {
        assert!(item.get(dropped).is_none(), "{dropped} in {item}");
    }
}

#[test]
fn daily_list_carries_short_fields_and_prints_exact_calls_in_their_parts() {
    let (_dir, db) = store();
    let until = "The deployment is finished";
    let cited = json!([{"kind":"memory","ref":"19","shows":"the rollout"}]);
    let proposed = json!({"id":4,"verdict":"end","confidence":88,"note":"Rollout ends.","proof":"record","evidence":cited});
    let number = proposal(
        &db,
        10,
        4,
        json!({
            "verdict":"end","confidence":88,"reason":"below 90","until":until,"until_date":"2026-12-24",
            "old_text":"The old rollout","new_text":null,"evidence":proposed,
        }),
    );
    let applied = |id: i64, note: &str| json!({"id":id,"note":note,"proof":"record","evidence":cited,"route":{"model":"m"},"local_date":"2026-12-10"});
    queue(
        &db,
        10,
        "change",
        json!({
            "id":5,"verdict":"end","confidence":96,"reason":"automation takes over","until":until,
            "until_date":"2026-12-24","decision_key":"ends","old_text":"The feature check is manual","new_text":null,
            "evidence":applied(5, "automation takes over"),
        }),
    );
    queue(
        &db,
        10,
        "change",
        json!({
            "id":6,"verdict":"merge","confidence":97,"reason":"duplicate","into":19,"decision_key":"merges",
            "old_text":"Surviving rule","new_text":null,"evidence":applied(6, "duplicate"),"archived_revision":27,
        }),
    );
    let unsure = json!({"id":9,"verdict":"unsure","confidence":65,"reason":"no reliable proof"});
    queue(&db, 10, "undecided", unsure.clone());
    seal(&db, PROJECT, date(10), true).unwrap();
    let body = body(&db, 10);
    assert_eq!(body["project_id"], PROJECT);
    assert_eq!(body["list_date"], "2026-12-10");
    let proposal = &body["proposals"][0];
    let end = &body["changes"][0];
    for item in [proposal, end] {
        assert_eq!(item["until"], until);
        assert_eq!(item["until_date"], "2026-12-24");
    }
    assert_eq!(
        proposal,
        &json!({
            "id":4,"proposal_id":number,"verdict":"end","confidence":88,"reason":"below 90",
            "note":"Rollout ends.","proof":"record","until":until,"until_date":"2026-12-24",
            "calls":{
                "accept":{"action":"accept","content":"","category":"","ids":[4,number]},
                "decline":{"action":"keep","content":"","category":"","ids":[4,number]},
            },
        })
    );
    assert_flow_fields(proposal, "proposal");
    assert_eq!(end["decision_key"], "ends");
    assert_eq!(end["note"], "automation takes over");
    assert_eq!(end["local_date"], "2026-12-10");
    assert!(end.get("calls").is_none());
    assert!(end.get("proof").is_none());
    let merge = &body["changes"][1];
    assert_eq!(
        merge,
        &json!({
            "id":6,"verdict":"merge","confidence":97,"reason":"duplicate","note":"duplicate","into":19,
            "decision_key":"merges","local_date":"2026-12-10","archived_revision":27,
            "calls":{"restore":{"action":"restore","content":"","category":"","ids":[6,27]}},
        })
    );
    assert_flow_fields(merge, "change");
    assert_eq!(body["could_not_decide"], json!([unsure]));
}

/// About 1.5 KB of text per proposal, shaped like the keeper's own records.
fn realistic_proposal(db: &ContextDb, id: i64) -> i64 {
    let sentence = "The release workflow runs the integration fixtures on every tag and blocks publishing until they pass. ";
    let old_text = sentence.repeat(6);
    let new_text = sentence.repeat(5);
    let note = "The workflow now runs every fixture itself, so the manual checklist in this rule is out of date.";
    let evidence = json!({
        "id":id,"verdict":"rewrite","confidence":86,"note":note,"proof":"code",
        "evidence":[
            {"kind":"file","ref":"main/.github/workflows/release.yml:42","shows":sentence.repeat(2)},
            {"kind":"memory","ref":"1187","shows":"An older rule already records that the workflow owns the fixtures."},
        ],
        "route":{"model":"keeper-model"},
    });
    proposal(
        db,
        10,
        id,
        json!({
            "verdict":"rewrite","confidence":86,"reason":"confidence below 90",
            "old_text":old_text,"new_text":new_text,"evidence":evidence,
        }),
    )
}

#[test]
fn daily_list_carries_sixty_of_a_hundred_realistic_proposals() {
    let (_dir, db) = store();
    for id in 1..=100 {
        realistic_proposal(&db, 1000 + id);
    }
    let stored: usize = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT length(payload_json) FROM keeper_list_items LIMIT 1",
                [],
                |row| row.get::<_, i64>(0),
            )
        })
        .unwrap() as usize;
    assert!(stored > 1500, "each stored item carries its full payload");
    seal(&db, PROJECT, date(10), true).unwrap();
    let body = body(&db, 10);
    let listed = body["proposals"].as_array().unwrap();
    assert!(listed.len() >= 60, "only {} proposals fit", listed.len());
    for (offset, item) in listed.iter().enumerate() {
        assert_eq!(item["id"], 1001 + offset as i64);
        assert_flow_fields(item, "proposal");
    }
}

#[test]
fn daily_list_caps_the_whole_body_without_leapfrogging_an_older_item() {
    let (_dir, db) = store();
    proposal(
        &db,
        10,
        1,
        json!({"verdict":"rewrite","reason":"p".repeat(10_000)}),
    );
    queue(
        &db,
        10,
        "undecided",
        json!({"id":2,"reason":"u".repeat(5000)}),
    );
    queue(
        &db,
        10,
        "change",
        json!({"id":3,"reason":"c".repeat(12_000)}),
    );
    queue(
        &db,
        10,
        "undecided",
        json!({"id":4,"reason":"would fit but must wait"}),
    );
    seal(&db, PROJECT, date(10), true).unwrap();
    let first = body(&db, 10);
    assert_eq!(first["proposals"][0]["id"], 1);
    assert_eq!(first["could_not_decide"].as_array().unwrap().len(), 1);
    assert_eq!(first["could_not_decide"][0]["id"], 2);
    assert_eq!(first["changes"], json!([]));
    queue(&db, 11, "change", json!({"id":5,"old_text":"a new item"}));
    seal(&db, PROJECT, date(11), true).unwrap();
    let next = body(&db, 11);
    assert_eq!(next["changes"][0]["id"], 3);
    assert_eq!(next["changes"][1]["id"], 5);
    assert_eq!(next["could_not_decide"][0]["id"], 4);
}

#[test]
fn daily_list_trims_utf8_and_counts_json_escaping_without_cutting_calls_or_conditions() {
    let (_dir, db) = store();
    let note = "€".repeat(20_000);
    let reason = "\u{0}\"".repeat(12_000);
    let evidence = json!({"note":note,"proof":"code","evidence":[{"shows":"📄".repeat(20_000)}]});
    let until = "漏".repeat(200);
    let number = proposal(
        &db,
        10,
        100,
        json!({"verdict":"rewrite","reason":reason,
        "old_text":"漢".repeat(12_000),"new_text":"€".repeat(20_000),"evidence":evidence}),
    );
    seal(&db, PROJECT, date(10), true).unwrap();
    let shown = body(&db, 10);
    let item = &shown["proposals"][0];
    for (field, full) in [("note", note), ("reason", reason)] {
        let excerpt = item[field].as_str().unwrap();
        assert!(
            !excerpt.is_empty() && excerpt.len() < full.len() && full.starts_with(excerpt),
            "{field}"
        );
    }
    for dropped in ["old_text", "new_text", "evidence", "evidence_excerpt"] {
        assert!(item.get(dropped).is_none(), "{dropped}");
    }
    assert_eq!(item["truncated"], "See ctx_memory get for memory 100");
    assert_eq!(item["id"], 100);
    assert_eq!(item["proof"], "code");
    assert_eq!(item["calls"]["accept"]["ids"], json!([100, number]));
    let end = proposal(
        &db,
        11,
        101,
        json!({"verdict":"end","evidence":{"note":"é".repeat(20_000)},
        "until":until,"until_date":"2026-12-24"}),
    );
    seal(&db, PROJECT, date(11), true).unwrap();
    let ended = body(&db, 11);
    let item = &ended["proposals"][0];
    assert_eq!(item["until"], until);
    assert_eq!(item["until_date"], "2026-12-24");
    assert_eq!(item["calls"]["decline"]["ids"], json!([101, end]));
    assert!(item["truncated"].is_string());
}

#[test]
fn daily_list_seals_an_unfinished_pass_at_rollover_and_never_reopens_it() {
    for ready in [false, true] {
        let (dir, db) = store();
        pass(&db, 10, "open");
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO keeper_sessions(run_id,session_index,status) VALUES (?1,0,'started')",
                [date(10).to_string()],
            )
        })
        .unwrap();
        if ready {
            queue(&db, 10, "change", json!({"id":1,"reason":"first change"}));
        }
        on_tick(&db, date(10), |_| true).unwrap();
        assert!(event_on(&db, 10).is_none());
        seal_earlier(&db, PROJECT, date(11)).unwrap();
        let sealed = event_on(&db, 10).map(|event| (event.body, event.digest));
        assert_eq!(sealed.is_some(), ready);
        drop(db);
        let db = ContextDb::open(&dir.path().join("context.db")).unwrap();
        pass(&db, 11, "finalized");
        queue(&db, 11, "change", json!({"id":3,"reason":"new date"}));
        queue(
            &db,
            10,
            "change",
            json!({"id":2,"reason":"late finalization"}),
        );
        db.with_connection(|conn| conn.execute_batch(
            "UPDATE keeper_sessions SET status='finalized'; UPDATE keeper_passes SET status='finalized';",
        )).unwrap();
        on_tick(&db, date(11), |_| true).unwrap();
        assert_eq!(
            event_on(&db, 10).map(|event| (event.body, event.digest)),
            sealed
        );
        assert_eq!(
            body(&db, 11)["changes"],
            json!([
                {"id":2,"reason":"late finalization"},{"id":3,"reason":"new date"},
            ])
        );
        seal_earlier(&db, PROJECT, date(12)).unwrap();
        pass(&db, 12, "finalized");
        on_tick(&db, date(12), |_| true).unwrap();
        assert!(event_on(&db, 12).is_none());
    }
}

#[test]
fn daily_list_reasks_seven_days_after_first_inclusion_not_after_proposal_creation() {
    let (_dir, db) = store();
    queue(
        &db,
        10,
        "change",
        json!({"id":1,"reason":"a".repeat(24_300)}),
    );
    let number = proposal(
        &db,
        10,
        2,
        json!({"verdict":"retire","reason":"not sure it ended"}),
    );
    let last = || {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT last_listed_date FROM keeper_proposals WHERE proposal_id=?1",
                [number],
                |row| row.get::<_, Option<String>>(0),
            )
        })
        .unwrap()
    };
    seal(&db, PROJECT, date(10), true).unwrap();
    assert_eq!(body(&db, 10)["proposals"], json!([]));
    assert_eq!(last(), None);
    seal(&db, PROJECT, date(11), true).unwrap();
    assert_eq!(last().as_deref(), Some("2026-12-11"));
    let original = body(&db, 11)["proposals"][0].clone();
    for day in [17, 18, 19] {
        pass(&db, day, "finalized");
        on_tick(&db, date(day), |_| true).unwrap();
        if day == 18 {
            assert_eq!(body(&db, day)["proposals"], json!([original]));
            assert_eq!(last().as_deref(), Some("2026-12-18"));
        } else {
            assert!(event_on(&db, day).is_none());
        }
    }
}

#[test]
fn daily_list_drains_removed_project_commits_on_consecutive_dates_across_restart() {
    let (dir, db) = store();
    for id in [1, 2] {
        queue(
            &db,
            10,
            "change",
            json!({"id":id,"reason":"a".repeat(24_000)}),
        );
    }
    queue(&db, 10, "undecided", json!({"id":3,"reason":"unsure"}));
    proposal(
        &db,
        10,
        4,
        json!({"verdict":"retire","reason":"not sure it ended"}),
    );
    on_tick(&db, date(11), |_| false).unwrap();
    assert_eq!(body(&db, 11)["changes"][0]["id"], 1);
    assert_eq!(body(&db, 11)["proposals"], json!([]));
    drop(db);
    let db = ContextDb::open(&dir.path().join("context.db")).unwrap();
    on_tick(&db, date(11), |_| false).unwrap();
    on_tick(&db, date(12), |_| false).unwrap();
    assert_eq!(body(&db, 12)["changes"][0]["id"], 2);
    assert_eq!(body(&db, 12)["could_not_decide"][0]["id"], 3);
    assert_eq!(body(&db, 12)["proposals"], json!([]));
    on_tick(&db, date(13), |_| false).unwrap();
    assert!(event_on(&db, 13).is_none());
    db.with_connection(|conn| conn.query_row(
        "SELECT (SELECT COUNT(*) FROM keeper_passes), (SELECT last_listed_date FROM keeper_proposals)", [],
        |r| Ok((r.get::<_,i64>(0)?,r.get::<_,Option<String>>(1)?)),
    )).map(|(passes,last)| assert_eq!((passes,last),(0,None))).unwrap();
}

#[test]
fn daily_list_acknowledges_only_the_sent_bytes() {
    let (_dir, db) = store();
    queue(&db, 10, "undecided", json!({"id":1,"reason":"unsure"}));
    seal(&db, PROJECT, date(10), true).unwrap();
    let mut sent = event_on(&db, 10).unwrap();
    sent.body.push(' ');
    db.with_connection(|conn| mark_published(conn, &sent))
        .unwrap();
    assert_eq!(event_on(&db, 10).unwrap().publication_state, "pending");
    let sent = event_on(&db, 10).unwrap();
    db.with_connection(|conn| mark_published(conn, &sent))
        .unwrap();
    let published = event_on(&db, 10).unwrap();
    assert_eq!(published.publication_state, "published");
    assert_eq!((published.body, published.digest), (sent.body, sent.digest));
}

fn ids(part: &Value) -> Vec<i64> {
    part.as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_i64().unwrap())
        .collect()
}

#[test]
fn daily_list_puts_the_newest_review_first_and_repeats_last_without_moving_other_items() {
    let (_dir, db) = store();
    let retire = || json!({"verdict":"retire","reason":"no longer true"});
    // Reviewed on two dates and first listed on one: asked again, they keep
    // the order they were listed in, not the newest review's first.
    proposal(&db, 1, 50, retire());
    proposal(&db, 2, 51, retire());
    seal(&db, PROJECT, date(2), true).unwrap();
    for day in [8, 9, 10] {
        let id = i64::from(day) * 10;
        proposal(&db, day, id, retire());
        queue(&db, day, "change", json!({"id":id + 1,"reason":"a change"}));
        proposal(&db, day, id + 2, retire());
        queue(
            &db,
            day,
            "undecided",
            json!({"id":id + 3,"reason":"unsure"}),
        );
    }
    seal(&db, PROJECT, date(10), true).unwrap();
    let body = body(&db, 10);
    assert_eq!(ids(&body["proposals"]), [100, 102, 90, 92, 80, 82, 50, 51]);
    assert_eq!(ids(&body["changes"]), [81, 91, 101]);
    assert_eq!(ids(&body["could_not_decide"]), [83, 93, 103]);
}

#[test]
fn a_backlog_of_proposals_neither_hides_the_newest_nor_changes_the_room_for_changes() {
    let (_dir, db) = store();
    let filler = |size: usize| json!({"verdict":"retire","reason":"p".repeat(size)});
    proposal(&db, 8, 1, filler(9_000));
    queue(&db, 8, "change", json!({"id":2,"reason":"c".repeat(4_000)}));
    proposal(&db, 9, 3, filler(9_000));
    queue(&db, 9, "undecided", json!({"id":4,"reason":"too late"}));
    proposal(&db, 10, 5, filler(9_000));
    seal(&db, PROJECT, date(10), true).unwrap();
    let body = body(&db, 10);
    assert_eq!(ids(&body["proposals"]), [5, 3]);
    assert_eq!(ids(&body["changes"]), [2]);
    assert_eq!(ids(&body["could_not_decide"]), [4]);
    assert_eq!(body["open"]["count"], 3);
}

pub fn daily_list_counts_all_open_proposals_and_prints_the_call_that_reads_them(
    validate_printed: fn(&Value),
) {
    let (_dir, db) = store();
    for id in 1..=100 {
        realistic_proposal(&db, id);
    }
    db.with_connection(|conn| {
        conn.execute_batch(
            "UPDATE keeper_proposals SET status='declined' WHERE proposal_id=100;
             INSERT INTO keeper_proposals(project_id,memory_id,memory_revision,verdict_kind,payload_json,evidence_json)
                VALUES ('another-project',900,1,'retire','{}','{}');",
        )
    })
    .unwrap();
    seal(&db, PROJECT, date(10), true).unwrap();
    let body = body(&db, 10);
    assert!(body["proposals"].as_array().unwrap().len() < 99);
    let read = json!({"action":"list","category":"keeper-proposals","content":"","ids":[]});
    assert_eq!(body["open"], json!({"count":99,"read":read}));
    validate_printed(&body["open"]["read"]);

    // A project the keeper stopped running for still gets its changes, but
    // nobody there can read or answer its proposals.
    queue(&db, 11, "change", json!({"id":7,"reason":"late"}));
    seal(&db, PROJECT, date(11), false).unwrap();
    assert!(self::body(&db, 11).get("open").is_none());
}

/// The two sample bodies in `testdata/keeper/daily-list-open-v1`, made by the
/// same code that seals a project's list. Set `MC_KEEPER_LIST_SAMPLES_OUT` to
/// a folder to write them again.
#[test]
fn daily_list_open_samples_are_current() {
    let (_dir, more) = store();
    for id in 1..=100 {
        realistic_proposal(&more, 1000 + id);
    }
    let (_dir, none) = store();
    queue(
        &none,
        10,
        "change",
        json!({
            "id":6,"verdict":"merge","confidence":97,"reason":"duplicate","into":19,"decision_key":"merges",
            "old_text":"Surviving rule","new_text":null,"archived_revision":27,
            "evidence":{"id":6,"note":"Both say the same.","local_date":"2026-12-10"},
        }),
    );
    queue(
        &none,
        10,
        "undecided",
        json!({"id":9,"verdict":"unsure","confidence":65,"reason":"no reliable proof"}),
    );
    let out = std::env::var_os("MC_KEEPER_LIST_SAMPLES_OUT").map(std::path::PathBuf::from);
    let folder = out.clone().unwrap_or_else(|| {
        std::path::Path::new(env!("MC_MODULE_MANIFEST_DIR"))
            .join("testdata/keeper/daily-list-open-v1")
    });
    let mut sums = String::new();
    let mut files = Vec::new();
    for (name, db) in [
        ("more-open-than-listed.json", more),
        ("none-open.json", none),
    ] {
        seal(&db, PROJECT, date(10), true).unwrap();
        let event = event_on(&db, 10).unwrap();
        sums.push_str(&format!("{}  {name}\n", event.digest));
        files.push((name, event.body));
    }
    let listed: Value = serde_json::from_str(&files[0].1).unwrap();
    assert!(
        listed["open"]["count"].as_u64().unwrap() as usize
            > listed["proposals"].as_array().unwrap().len()
    );
    assert!(!files[1].1.contains("\"open\""));
    files.push(("SHA256SUMS", sums));
    for (name, text) in files {
        let path = folder.join(name);
        if out.is_some() {
            std::fs::write(&path, &text).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{name}");
    }
}
