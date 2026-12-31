use super::fixture_tests::{Fixture, EMPTY, PROJECT, T};
use super::*;

fn read(replica: &mut Replica, method: &str, params: Value) -> Result<Value, Refusal> {
    replica.read(method, &params)
}

fn ids(page: &Value, list: &str) -> Vec<i64> {
    page[list]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_i64().unwrap())
        .collect()
}

#[test]
fn memory_sharing_stats_has_the_same_computer_state_for_every_owner() {
    let fixture = Fixture::new();
    fixture.context().execute_batch(
        "DELETE FROM replica_outbox;
         INSERT INTO replica_outbox(kind, local_id, revision, base_revision, change, created_at, state, actor) VALUES
            ('memory', 1001, 1, 0, 'create', 0, 'pending', 'test'),
            ('memory', 1002, 1, 0, 'create', 0, 'sending', 'test'),
            ('memory', 1003, 1, 0, 'create', 0, 'published', 'test');",
    ).unwrap();
    let mut replica = fixture.replica();
    let expected = if crate::replica::FEATURE {
        json!({"state":"waiting","reason":"unreachable","waiting_changes":2})
    } else {
        json!({"state":"off","reason":"disabled","waiting_changes":2})
    };
    for params in [
        json!({"level":"project","owner":PROJECT}),
        json!({"level":"workspace","owner":"ws-sample"}),
        json!({"level":"global"}),
    ] {
        let reply = read(&mut replica, "memories.stats", params).unwrap();
        assert_eq!(reply["memory_sharing"], expected);
    }
}

#[cfg(feature = "memory-replica")]
#[test]
fn samples_of_memory_sharing_states() {
    use crate::replica::sharing::State;
    use std::collections::BTreeMap;

    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let context = fixture.context();
    context.execute("DELETE FROM replica_outbox", []).unwrap();
    let method = "memories.stats";
    let params = json!({"level":"global"});
    let mut samples = BTreeMap::new();
    for (name, state, expected) in [
        ("on", State::On, json!({"state":"on","waiting_changes":0})),
        (
            "on",
            State::ChangingFormat,
            json!({"state":"on","waiting_changes":0}),
        ),
        (
            "disabled",
            State::Disabled,
            json!({"state":"off","reason":"disabled","waiting_changes":2}),
        ),
        (
            "not-set-up",
            State::NotSetUp,
            json!({"state":"off","reason":"not_set_up","waiting_changes":2}),
        ),
        (
            "unreachable",
            State::Unreachable,
            json!({"state":"waiting","reason":"unreachable","waiting_changes":2}),
        ),
        (
            "moving",
            State::Moving,
            json!({"state":"waiting","reason":"moving","waiting_changes":2}),
        ),
        (
            "changing-format",
            State::ChangingFormat,
            json!({"state":"waiting","reason":"changing_format","waiting_changes":2}),
        ),
        (
            "hub-outdated",
            State::HubOutdated,
            json!({"state":"waiting","reason":"hub_outdated","waiting_changes":2}),
        ),
    ] {
        if state == State::Disabled {
            context.execute_batch("INSERT INTO replica_outbox(kind, local_id, revision, base_revision, change, created_at, state, actor) VALUES
                ('memory', 1001, 1, 0, 'create', 0, 'pending', 'test'),
                ('memory', 1002, 1, 0, 'create', 0, 'sending', 'test');").unwrap();
        }
        replica.sharing.set(state);
        let mut result = read(&mut replica, method, params.clone()).unwrap();
        assert_eq!(result["memory_sharing"], expected);
        // The API records a wall-clock observation; the sample fixes its date.
        result["as_of_ms"] = json!(1_798_000_000_000_i64);
        let sample = json!({"name":name,"request":{"method":method,"params":params},"response":{"result":result}});
        let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
        if let Some(first) = samples.insert(format!("{name}.json"), bytes.clone()) {
            assert_eq!(
                first, bytes,
                "the two ways to be on have identical app replies"
            );
        }
    }
    assert_eq!(samples.len(), 7);
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/mc-app-read-memory-sharing-v1");
    super::tests::check_samples(&root, samples);
}

#[cfg(feature = "memory-replica")]
#[test]
fn memory_sharing_rollout_headlines_name_the_action_and_the_waiting_count() {
    use crate::replica::sharing::State;

    assert_eq!(
        State::ChangingFormat.headline(1),
        "shared memories are moving to a new form; 1 change waiting to be shared"
    );
    assert_eq!(
        State::ChangingFormat.headline(2),
        "shared memories are moving to a new form; 2 changes waiting to be shared"
    );
    assert_eq!(State::HubOutdated.headline(2), "the hub needs a newer version of CortexKit (run `ck upgrade` on its computer); 2 changes waiting to be shared");
}

// This test puts a real time limit of its own around the read. The read is
// answered from this computer's tables and never contacts the sharing hub, so
// the fixture has no hub attempt and no product deadline to observe; the
// limit only shows that an unreachable hub does not make the read wait.
#[tokio::test]
async fn memory_sharing_stats_uses_the_same_read_deadline_when_the_hub_is_unreachable() {
    use crate::replica::sharing::{Sharing, State};
    use std::time::Duration;

    let fixture = Fixture::new();
    let sharing = Arc::new(Sharing::default());
    let reader = AppRead::with_message_index(
        Some(fixture.dir.path().join("sessions.db")),
        Some(fixture.dir.path().join("context.db")),
        None,
        sharing.clone(),
        Arc::default(),
    );
    // Both calls use the same in-process projection with no hub or bus client
    // to consult. They must answer within the same read deadline.
    let mut before = None;
    for (state, expected) in [(State::On, "on"), (State::Unreachable, "waiting")] {
        sharing.set(state);
        let mut reply = tokio::time::timeout(
            Duration::from_secs(1),
            reader.read("memories.stats", json!({"level":"global"})),
        )
        .await
        .expect("the app read did not wait on the hub")
        .unwrap();
        let sharing = reply
            .as_object_mut()
            .unwrap()
            .remove("memory_sharing")
            .unwrap();
        assert_eq!(sharing["state"], expected);
        reply.as_object_mut().unwrap().remove("as_of_ms");
        let bytes = serde_json::to_vec(&reply).unwrap();
        if let Some(before) = &before {
            assert_eq!(&bytes, before, "existing members stay byte-identical");
        } else {
            before = Some(bytes);
        }
    }
}

#[test]
fn stats_count_the_whole_owner_and_only_the_person_has_pending_observations() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let stats = read(
        &mut replica,
        "memories.stats",
        json!({"level":"project","owner":PROJECT}),
    )
    .unwrap();
    assert_eq!(stats["total"], 8);
    assert_eq!(
        stats["by_category"]["swe:config-values"],
        json!({"active": 1, "permanent": 0, "archived": 1})
    );
    assert_eq!(
        stats["by_category"]["swe:project-rules"],
        json!({"active": 1, "permanent": 1, "archived": 0})
    );
    assert!(stats.get("pending_observations").is_none());
    let global = read(&mut replica, "memories.stats", json!({"level":"global"})).unwrap();
    assert_eq!(global["owner"], "self");
    assert_eq!(global["total"], 2);
    assert_eq!(global["pending_observations"], 3);
    let empty = read(
        &mut replica,
        "memories.stats",
        json!({"level":"project","owner":EMPTY}),
    )
    .unwrap();
    assert_eq!(
        (empty["total"].clone(), empty["by_category"].clone()),
        (json!(0), json!({}))
    );
    for (params, code) in [
        (
            json!({"level":"project","owner":"pj-never"}),
            "project_unknown",
        ),
        (json!({"level":"project"}), "invalid_params"),
        (
            json!({"level":"global","owner":"someone"}),
            "invalid_params",
        ),
        (json!({"level":"agent","owner":"a"}), "invalid_params"),
        (
            json!({"level":"project","owner":PROJECT,"status":"live"}),
            "invalid_params",
        ),
    ] {
        assert_eq!(
            read(&mut replica, "memories.stats", params)
                .unwrap_err()
                .code,
            code
        );
    }
}

#[test]
fn a_project_without_a_session_here_is_known_by_its_memories_only_to_the_memory_reads() {
    let fixture = Fixture::new();
    let stage = crate::memory_levels::agent_staging_key("agent_0000000000000002");
    for (id, owner, status) in [
        (9001, "pj-elsewhere", "active"),
        (9002, "pj-archived-elsewhere", "archived"),
        (9003, stage.as_str(), "active"),
    ] {
        fixture
            .context()
            .execute(
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                   normalized_hash, status, importance, source_type, first_seen_at, created_at,
                   updated_at, last_seen_at)
                 VALUES (?1, 'project', ?2, 'swe:project-rules', 'PROJECT_RULES', 'Shared.',
                   'shared', ?3, 50, 'agent', ?4, ?4, ?4, ?4)",
                params![id, owner, status, T],
            )
            .unwrap();
    }
    let mut replica = fixture.replica();
    let owner = json!({"level": "project", "owner": "pj-elsewhere"});
    let stats = read(&mut replica, "memories.stats", owner.clone()).unwrap();
    assert_eq!(stats["total"], 1);
    assert_eq!(stats["memory_packs"], memory_packs(None));
    let page = read(&mut replica, "memories.page", owner).unwrap();
    assert_eq!(ids(&page, "memories"), [9001]);
    let archived = json!({"level": "project", "owner": "pj-archived-elsewhere"});
    assert_eq!(
        read(&mut replica, "memories.stats", archived).unwrap()["total"],
        1
    );
    let unknown = [
        (
            "memories.stats",
            json!({"level": "project", "owner": stage}),
        ),
        ("dreamer.status", json!({"project": "pj-elsewhere"})),
        ("facts.page", json!({"project": "pj-elsewhere"})),
    ];
    for (method, params) in unknown {
        assert_eq!(
            read(&mut replica, method, params).unwrap_err().code,
            "project_unknown",
            "{method}"
        );
    }
}

#[test]
fn a_page_orders_by_category_importance_and_update_and_continues_after_its_last_row() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let all = read(
        &mut replica,
        "memories.page",
        json!({"level":"project","owner":PROJECT}),
    )
    .unwrap();
    // Live rows only by default: 5 (merged away) and 8 (archived) are left out.
    assert_eq!(ids(&all, "memories"), [2, 6, 3, 4, 7, 1]);
    assert!(all.get("next").is_none());
    assert_eq!(
        (all["level"].clone(), all["owner"].clone()),
        (json!("project"), json!(PROJECT))
    );
    let first = &all["memories"][5];
    assert_eq!(first["cue"], "release from root");
    assert_eq!(first["embedded"], true);
    assert_eq!(first["source"], json!({"type":"agent","session":"s"}));
    assert_eq!(first["revision"], 2);
    assert_eq!(all["memories"][0]["embedded"], false);
    // A sensitive memory is returned with its flag; the apps hide it.
    let sensitive = &all["memories"][4];
    assert_eq!(
        (
            sensitive["sensitive"].clone(),
            sensitive["status"].clone(),
            sensitive["safety_critical"].clone()
        ),
        (json!(true), json!("permanent"), json!(true))
    );
    assert!(all["memories"][1].get("expires_at").is_none());
    assert_eq!(
        all["memories"][0]["expires_at"],
        super::fixture_tests::FUTURE
    );
    // The same list two rows at a time.
    let mut seen = Vec::new();
    let mut params = json!({"level":"project","owner":PROJECT,"limit":2});
    loop {
        let page = read(&mut replica, "memories.page", params.clone()).unwrap();
        seen.extend(ids(&page, "memories"));
        match page.get("next") {
            Some(next) => params["cursor"] = next.clone(),
            None => break,
        }
    }
    assert_eq!(seen, [2, 6, 3, 4, 7, 1]);
    let archived = read(
        &mut replica,
        "memories.page",
        json!({"level":"project","owner":PROJECT,"status":"archived"}),
    )
    .unwrap();
    assert_eq!(ids(&archived, "memories"), [8, 5]);
    let all_statuses = read(
        &mut replica,
        "memories.page",
        json!({"level":"project","owner":PROJECT,"status":"all","category":"swe:config-values"}),
    )
    .unwrap();
    assert_eq!(ids(&all_statuses, "memories"), [6, 5]);
    let empty = read(
        &mut replica,
        "memories.page",
        json!({"level":"project","owner":EMPTY}),
    )
    .unwrap();
    assert_eq!(
        empty,
        json!({"memories": [], "level": "project", "owner": EMPTY, "schema": 1, "op": "memories.page", "as_of_ms": empty["as_of_ms"]})
    );
}

#[test]
fn cursors_belong_to_their_read_and_filters_and_limits_are_bounded() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let page = read(
        &mut replica,
        "memories.page",
        json!({"level":"project","owner":PROJECT,"limit":1}),
    )
    .unwrap();
    let cursor = page["next"].clone();
    for params in [
        json!({"level":"project","owner":PROJECT,"limit":1,"status":"all","cursor":cursor}),
        json!({"level":"global","cursor":cursor}),
        json!({"level":"project","owner":PROJECT,"cursor":"mcc1.not-base64!"}),
        json!({"level":"project","owner":PROJECT,"cursor":"garbage"}),
        json!({"level":"project","owner":PROJECT,"cursor":7}),
    ] {
        assert_eq!(
            read(&mut replica, "memories.page", params)
                .unwrap_err()
                .code,
            "bad_cursor"
        );
    }
    assert_eq!(
        read(
            &mut replica,
            "dreamer.runs",
            json!({"project":PROJECT,"cursor":cursor})
        )
        .unwrap_err()
        .code,
        "bad_cursor"
    );
    for limit in [json!(0), json!(201), json!(-1), json!("2")] {
        assert_eq!(
            read(
                &mut replica,
                "memories.page",
                json!({"level":"project","owner":PROJECT,"limit":limit})
            )
            .unwrap_err()
            .code,
            "invalid_params"
        );
    }
    assert!(read(
        &mut replica,
        "memories.page",
        json!({"level":"project","owner":PROJECT,"limit":200})
    )
    .is_ok());
}

#[test]
fn search_finds_existing_project_and_person_matches() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let found = read(
        &mut replica,
        "memories.page",
        json!({"level":"project","owner":PROJECT,"text":"execute THRESHOLD"}),
    )
    .unwrap();
    assert_eq!(ids(&found, "memories"), [6]);
    // Query syntax the person types is searched for as words.
    let quoted = read(
        &mut replica,
        "memories.page",
        json!({"level":"project","owner":PROJECT,"text":"\"head\" OR NOT"}),
    )
    .unwrap();
    assert_eq!(ids(&quoted, "memories"), Vec::<i64>::new());
    assert_eq!(
        read(
            &mut replica,
            "memories.page",
            json!({"level":"project","owner":PROJECT,"text":"- !"})
        )
        .unwrap_err()
        .code,
        "invalid_params"
    );
    let global = read(
        &mut replica,
        "memories.page",
        json!({"level":"global","text":"istan"}),
    )
    .unwrap();
    assert_eq!(ids(&global, "memories"), [21]);
    assert_eq!(global["memories"][0]["sensitive"], true);
    let person = read(&mut replica, "memories.page", json!({"level":"global"})).unwrap();
    // A memory of the person names the project it came from.
    assert_eq!(person["memories"][1]["source"]["project"], PROJECT);
    assert!(person["memories"][1].get("embedded").is_none());
}

const SEARCH_OWNERS: [(&str, &str); 3] = [
    ("project", EMPTY),
    ("workspace", "ws-search"),
    ("global", "self"),
];

fn seed_search_rows(fixture: &Fixture, contents: &[&str]) {
    let conn = fixture.context();
    for (scope, (level, owner)) in SEARCH_OWNERS.into_iter().enumerate() {
        for (i, content) in contents.iter().enumerate() {
            super::fixture_tests::insert(
                &conn,
                100 + 100 * scope as i64 + i as i64,
                level,
                owner,
                "NAMING",
                content,
                T,
            );
        }
    }
}

fn search_contents(replica: &mut Replica, level: &str, owner: &str, text: &str) -> Vec<String> {
    let result = read(
        replica,
        "memories.page",
        json!({"level":level,"owner":owner,"text":text}),
    )
    .unwrap_or_else(|refusal| panic!("{level} {text:?}: {refusal:?}"));
    result["memories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["content"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn search_matches_partial_words_ignoring_ascii_case_at_every_level() {
    let fixture = Fixture::new();
    seed_search_rows(
        &fixture,
        &["Renew the subscription.", "A separate reminder."],
    );
    let mut replica = fixture.replica();
    // Test global separately from the index-backed levels: its base search
    // already found a single partial word.
    let results = SEARCH_OWNERS.map(|(level, owner)| {
        ["subscri", "SUBSCRI"].map(|text| search_contents(&mut replica, level, owner, text))
    });
    assert_eq!(
        results.map(|queries| queries.map(|contents| contents == ["Renew the subscription."])),
        [[true; 2]; 3]
    );
}

#[test]
fn search_requires_all_words_in_any_order_at_every_level() {
    let fixture = Fixture::new();
    let both = "The subscription renewed. File the receipt.";
    seed_search_rows(
        &fixture,
        &[both, "The subscription failed.", "Save the receipt."],
    );
    let mut replica = fixture.replica();
    for (level, owner) in SEARCH_OWNERS {
        assert_eq!(
            search_contents(&mut replica, level, owner, "receipt\u{2003}subscription"),
            [both],
            "{level}"
        );
    }
}

#[test]
fn search_uses_unicode_lowercase_for_partial_words_at_every_level() {
    let fixture = Fixture::new();
    let samples = "ÜMLAUT ÖLSORTE STRAẞEN ПРИВЕТ İSTANBUL Kısa";
    seed_search_rows(&fixture, &[samples]);
    let lower: String = fixture
        .context()
        .query_row("SELECT lower(?)", [samples], |row| row.get(0))
        .unwrap();
    assert_eq!(lower, "Ümlaut Ölsorte straẞen ПРИВЕТ İstanbul kısa");
    let mut replica = fixture.replica();
    for (level, owner) in SEARCH_OWNERS {
        for text in ["üml", "öls", "straß", "при", "ısa", "isa"] {
            assert_eq!(
                search_contents(&mut replica, level, owner, text),
                [samples],
                "{level} {text:?}"
            );
        }
        assert!(
            search_contents(&mut replica, level, owner, "strass").is_empty(),
            "{level}"
        );
        let expected = if level == "global" {
            vec!["Works in Istanbul.", samples]
        } else {
            vec![samples]
        };
        assert_eq!(
            search_contents(&mut replica, level, owner, "i\u{307}stan"),
            expected,
            "{level}"
        );
    }
}

#[test]
fn search_equates_turkish_i_spellings_in_project_and_global_memories() {
    let fixture = Fixture::new();
    let spellings = [
        "istanbul",
        "İstanbul",
        "ISTANBUL",
        "ıstanbul",
        "i\u{307}stanbul",
    ];
    let rows = [
        "Visit istanbul in June.",
        "Visit İstanbul in July.",
        "Visit ISTANBUL in August.",
        "Visit ıstanbul in September.",
        "Visit i\u{307}stanbul in October.",
        "Visit istambul in May.",
        "IŞIKLAR",
    ];
    seed_search_rows(&fixture, &rows);
    let mut replica = fixture.replica();
    for (level, owner) in [("global", "self"), ("project", EMPTY)] {
        let mut expected = rows[..spellings.len()].to_vec();
        if level == "global" {
            expected.push("Works in Istanbul.");
        }
        expected.sort_unstable();
        for text in spellings {
            let mut found = search_contents(&mut replica, level, owner, text);
            found.sort_unstable();
            assert_eq!(found, expected, "{level} {text:?}");
        }
        assert_eq!(
            search_contents(&mut replica, level, owner, "ışı"),
            ["IŞIKLAR"]
        );
        assert!(search_contents(&mut replica, level, owner, "isik").is_empty());
    }
}

#[test]
fn search_preserves_base_matches() {
    let fixture = Fixture::new();
    let run = "Run the check. It includes a cross-check.";
    let runs = "The check runs daily.";
    seed_search_rows(&fixture, &[run, runs, "A cross project check."]);
    let mut replica = fixture.replica();
    for (level, owner) in SEARCH_OWNERS.into_iter().take(2) {
        for (text, expected) in [
            ("running", &[runs, run][..]),
            ("daily running", &[runs]),
            ("cross-check running", &[run]),
            ("check \"run\"", &[runs, run]),
        ] {
            assert_eq!(
                search_contents(&mut replica, level, owner, text),
                expected,
                "{level} {text:?}"
            );
        }
    }
    for (text, expected) in [("CHECK RUNS", runs), ("cross-check", run)] {
        assert_eq!(
            search_contents(&mut replica, "global", "self", text),
            [expected],
            "{text:?}"
        );
    }
}

#[test]
fn search_combines_index_and_substring_matches_per_word() {
    let fixture = Fixture::new();
    let both = "Run the subscription check.";
    seed_search_rows(&fixture, &[both, "Run the check.", "Save a subscription."]);
    let mut replica = fixture.replica();
    for (level, owner) in SEARCH_OWNERS.into_iter().take(2) {
        for text in ["running subscri", "subscri running"] {
            assert_eq!(
                search_contents(&mut replica, level, owner, text),
                [both],
                "{level} {text:?}"
            );
        }
    }
    assert!(search_contents(&mut replica, "global", "self", "running subscri").is_empty());
}

#[test]
fn search_treats_syntax_as_literal_at_every_level() {
    let fixture = Fixture::new();
    let literal = r#""needle" *needle* %needle% _needle_ -needle NEAR content:"#;
    seed_search_rows(&fixture, &[literal, "xneedlex is not the literal."]);
    let mut replica = fixture.replica();
    for (level, owner) in SEARCH_OWNERS {
        for text in [
            r#""needle""#,
            "*needle*",
            "%needle%",
            "_needle_",
            "-needle",
            "NEAR",
            "content:",
            "' % _ * \" NEAR",
        ] {
            assert_eq!(
                search_contents(&mut replica, level, owner, text),
                [literal],
                "{level} {text:?}"
            );
        }
        for text in ["\"", "*", "%", "_", "'", "- !"] {
            let refusal = read(
                &mut replica,
                "memories.page",
                json!({"level":level,"owner":owner,"text":text}),
            )
            .unwrap_err();
            assert_eq!(refusal.code, "invalid_params", "{level} {text:?}");
            assert_eq!(refusal.detail, Some(json!({"field":"text"})));
        }
    }
}

#[test]
fn search_pages_sparse_matches_before_applying_the_limit() {
    let fixture = Fixture::new();
    let conn = fixture.context();
    for i in 0..96 {
        let content = if i % 17 == 4 {
            format!("Subscription receipt {i}.")
        } else {
            format!("Subscription payment {i}.")
        };
        super::fixture_tests::insert(&conn, 1000 + i, "project", EMPTY, "NAMING", &content, T);
    }
    let mut replica = fixture.replica();
    let mut params = json!({"level":"project","owner":EMPTY,"limit":2,"text":"receip subscri"});
    for (expected, more) in [
        (&[1089, 1072][..], true),
        (&[1055, 1038][..], true),
        (&[1021, 1004][..], false),
    ] {
        let page = read(&mut replica, "memories.page", params.clone()).unwrap();
        assert_eq!(ids(&page, "memories"), expected);
        assert_eq!(page.get("next").is_some(), more, "{page}");
        if more {
            params["cursor"] = page["next"].clone();
        }
    }
    params["text"] = json!("subscri receip");
    assert_eq!(
        read(&mut replica, "memories.page", params)
            .unwrap_err()
            .code,
        "bad_cursor"
    );
}

#[test]
fn search_combines_with_status_and_category() {
    let fixture = Fixture::new();
    seed_search_rows(
        &fixture,
        &[
            "Subscription renews.",
            "Subscription changed.",
            "Subscription failed.",
            "Subscription ended.",
            "Payment failed.",
        ],
    );
    fixture
        .context()
        .execute_batch(
            "UPDATE memories SET status = 'archived' WHERE id IN (101, 102, 103, 104);
         UPDATE memories SET category = 'swe:config-values' WHERE id = 102;",
        )
        .unwrap();
    let mut replica = fixture.replica();
    let result = read(
        &mut replica,
        "memories.page",
        json!({"level":"project","owner":EMPTY,"status":"archived","category":"swe:naming","text":"subscri"}),
    ).unwrap();
    assert_eq!(ids(&result, "memories"), [103, 101]);
}

#[test]
#[ignore = "measures the first page on an owner of 60,000 memories"]
fn search_first_page_cost() {
    measure_search_first_page(
        "ASCII",
        [
            "A subscription receipt now expires. Verify the renewal.",
            "A transaction receipt now expires. Verify the reversal.",
        ],
        "",
        &"Review the records with accounting before filing the report. ".repeat(5),
        [
            "subscri",
            "receipt expires verify subscri",
            "rec exp ver subscri",
        ],
    );
    measure_search_first_page(
        "Turkish",
        [
            "Fatura ödeme tarihi bugün. Doğrula: İstanbul kaydı.",
            "Fatura ödeme tarihi bugün. Doğrula: İzmir kaydı.",
        ],
        &" Kayıtları inceleyin ve raporu dosyalamadan önce muhasebeye danışın.".repeat(3),
        &" ".repeat(300),
        [
            "ıstanb",
            "fatura ödeme doğrula ıstanb",
            "fatu öde doğr ıstanb",
        ],
    );
}

fn measure_search_first_page(
    language: &str,
    [matching, other]: [&str; 2],
    common: &str,
    padding: &str,
    queries: [&str; 3],
) {
    let fixture = Fixture::new();
    let conn = fixture.context();
    conn.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i + 1 FROM n WHERE i < 60000),
              texts(i, paragraph) AS (
                SELECT i, (CASE WHEN i % 120 = 0 THEN ?2 ELSE ?3 END) || ?4
                  FROM n
              )
         INSERT INTO memories (id, level, owner_id, category, origin_category, content,
             normalized_hash, importance, seen_count, first_seen_at, created_at, updated_at,
             last_seen_at, status, verification_status)
         SELECT 1000 + i, 'project', ?1, 'swe:naming', 'NAMING',
                 paragraph || substr(printf('%05d ', i) || ?5, 1, 300 - length(CAST(paragraph AS BLOB))),
                 printf('%05d', i), 50, 1, ?6, ?6, ?6, ?6, 'active', 'unverified'
            FROM texts",
        params![EMPTY, matching, other, common, padding, T],
    )
    .unwrap();
    assert_eq!(conn.query_row(
        "SELECT count(*), avg(length(CAST(content AS BLOB))) FROM memories WHERE level = 'project' AND owner_id = ?",
        [EMPTY], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
    ).unwrap(), (60_000, 300.0));
    let mut replica = fixture.replica();
    for text in queries {
        let request = json!({"level":"project","owner":EMPTY,"text":text,"limit":50});
        let start = std::time::Instant::now();
        let page = read(&mut replica, "memories.page", request).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(ids(&page, "memories").len(), 50);
        assert!(page.get("next").is_some());
        eprintln!(
            "60,000 {language} memories × 300 bytes, first page {text:?}: {:.2} ms",
            elapsed.as_secs_f64() * 1000.0
        );
    }
}

#[test]
fn memory_page_and_get_keep_text_change_dates_after_retrieval() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let request = json!({"level":"project","owner":PROJECT});
    let get = |replica: &mut Replica, id| {
        read(replica, "memories.get", json!({"id":id})).unwrap()["memory"].clone()
    };
    let check = |replica: &mut Replica| {
        let page = read(replica, "memories.page", request.clone()).unwrap();
        let rows = page["memories"].as_array().unwrap();
        let edited_at = json!(T + 100_000);
        for (id, changed) in [(1, &edited_at), (7, &Value::Null)] {
            let row = rows.iter().find(|row| row["id"] == id).unwrap();
            assert_eq!(row.get("text_changed_at"), Some(changed), "page id {id}");
            assert_eq!(
                get(replica, id).get("text_changed_at"),
                Some(changed),
                "get id {id}"
            );
        }
        let row = rows.iter().find(|row| row["id"] == 1).unwrap();
        assert_eq!(row["updated_at"], get(replica, 1)["updated_at"]);
        row["updated_at"].as_i64().unwrap()
    };

    let before = check(&mut replica);
    crate::search::sources::count_retrievals(&mut fixture.context(), &[1]).unwrap();
    assert!(check(&mut replica) > before);
}

#[test]
fn get_names_the_writer_of_each_history_entry() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let get = |replica: &mut Replica, id: i64| {
        read(replica, "memories.get", json!({"id":id})).unwrap()["memory"].clone()
    };
    let agent = get(&mut replica, 1);
    assert_eq!(agent["history"].as_array().unwrap().len(), 1);
    let entry = &agent["history"][0];
    assert_eq!(entry["writer"], "agent");
    assert_eq!(entry["revision"], 2);
    assert_eq!(entry["at"], T + 100_000);
    assert_eq!(entry["reason"], "ctx_memory_update");
    assert_eq!(
        entry["before"],
        "Run the release script from the repository root."
    );
    assert_eq!(
        entry["after"],
        "Run the release script from the repository root, never from a package."
    );
    assert_eq!(agent["embedded"], true);
    assert_eq!(agent["merged_from"], json!([]));
    assert!(agent.get("superseded_by").is_none());
    assert_eq!(get(&mut replica, 2)["history"][0]["writer"], "summary");
    let dreamer = &get(&mut replica, 3)["history"][0];
    assert_eq!(
        (
            dreamer["writer"].clone(),
            dreamer["run_id"].clone(),
            dreamer["task"].clone()
        ),
        (json!("dreamer"), json!(2), json!("swe:classify-memories"))
    );
    assert_eq!(get(&mut replica, 4)["history"][0]["writer"], "person");
    // The plugin's dreamer (Magic Context 0.49 and earlier) recorded its
    // task but no run.
    let verify = &get(&mut replica, 8)["history"][0];
    assert_eq!(
        (verify["writer"].clone(), verify["task"].clone()),
        (json!("dreamer"), json!("verify"))
    );
    assert!(verify.get("run_id").is_none());
    let merged = get(&mut replica, 6);
    assert_eq!(merged["merged_from"], json!([5, 6]));
    assert_eq!(get(&mut replica, 5)["superseded_by"], 6);
    assert_eq!(get(&mut replica, 7)["history"], json!([]));
    assert_eq!(
        read(&mut replica, "memories.get", json!({"id":999}))
            .unwrap_err()
            .code,
        "memory_not_found"
    );
    assert_eq!(
        read(&mut replica, "memories.get", json!({"id":"1"}))
            .unwrap_err()
            .code,
        "invalid_params"
    );
}

#[test]
fn history_the_memory_tool_writes_reads_as_the_agents() {
    let fixture = Fixture::new();
    let db = crate::context_db::ContextDb::open(&fixture.dir.path().join("context.db")).unwrap();
    let who = crate::memory_writes::Writer {
        harness: "opencode2",
        session: "s",
        project: PROJECT,
        authority: None,
        line: None,
    };
    let saved = db
        .with_connection(|conn| {
            crate::memory_writes::save(conn, &who, "NAMING", "Name views by number.")
        })
        .unwrap();
    let id = saved.memory_id.unwrap();
    db.with_connection(|conn| {
        crate::memory_writes::mutate(
            conn,
            &who,
            &crate::memory_writes::Change {
                operation: crate::memory_writes::Operation::Update,
                targets: &[(id, 1)],
                content: Some("Name views by their version number."),
                category: None,
                reason: None,
            },
        )
    })
    .unwrap();
    let mut replica = fixture.replica();
    let memory = read(&mut replica, "memories.get", json!({"id":id})).unwrap()["memory"].clone();
    let entry = &memory["history"][0];
    assert_eq!(
        (
            entry["writer"].clone(),
            entry["before"].clone(),
            entry["after"].clone(),
            entry["revision"].clone()
        ),
        (
            json!("agent"),
            json!("Name views by number."),
            json!("Name views by their version number."),
            json!(2)
        )
    );
}

#[test]
fn observations_page_newest_first_and_leaves_reviewed_ones_out() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let first = read(&mut replica, "observations.page", json!({"limit":2})).unwrap();
    assert_eq!(ids(&first, "observations"), [3, 2]);
    assert_eq!(
        first["observations"][1],
        json!({"id":2,"content":"Reviews diffs before merging.","proposed_category":"swe:engineering-practice","session":"s","project":PROJECT,"created_at":1_700_000_700_000_i64})
    );
    assert!(first["observations"][0].get("project").is_none());
    let second = read(
        &mut replica,
        "observations.page",
        json!({"limit":2,"cursor":first["next"]}),
    )
    .unwrap();
    assert_eq!(ids(&second, "observations"), [1]);
    assert!(second.get("next").is_none());
    assert_eq!(
        read(&mut replica, "observations.page", json!({"level":"global"}))
            .unwrap_err()
            .code,
        "invalid_params"
    );
}

#[test]
fn facts_page_lists_the_queue_in_order_and_leaves_settled_facts_out() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let first = read(
        &mut replica,
        "facts.page",
        json!({"project":PROJECT,"limit":2}),
    )
    .unwrap();
    assert_eq!(ids(&first, "facts"), [1, 2]);
    assert_eq!(
        first["facts"][0],
        json!({"id":1,"content":"The runner retries a refused view once.","category":"CONSTRAINTS","state":"retryable","attempts":1,"reason":"cas_loss","session":super::fixture_tests::head()})
    );
    let second = read(
        &mut replica,
        "facts.page",
        json!({"project":PROJECT,"limit":2,"cursor":first["next"]}),
    )
    .unwrap();
    assert_eq!(ids(&second, "facts"), [3]);
    assert!(second.get("next").is_none());
    assert_eq!(
        read(&mut replica, "facts.page", json!({"project":EMPTY})).unwrap()["facts"],
        json!([])
    );
    assert_eq!(
        read(&mut replica, "facts.page", json!({"project":"pj-never"}))
            .unwrap_err()
            .code,
        "project_unknown"
    );
}

#[test]
fn workspace_head_staging_is_never_an_app_project_fact_queue() {
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let scope = crate::memory_levels::agent_staging_key("agent_0000000000000002");
    let conn = fixture.context();
    conn.execute(
        "INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES
        ('own-pub',?1,'own-chat')",
        [&scope],
    )
    .unwrap();
    conn.execute("INSERT INTO memory_pending_facts(project_path,publication_id,fact_index,category,content) VALUES
        (?1,'own-pub',0,'CONSTRAINTS','A private workspace head fact.')", [&scope]).unwrap();
    replica.session_seen(
        super::fixture_tests::head(),
        scope.clone(),
        "/work/legacy-route".into(),
        "head".into(),
    );
    assert_eq!(
        read(&mut replica, "facts.page", json!({"project":scope}))
            .unwrap_err()
            .code,
        "project_unknown"
    );
}

#[test]
fn facts_page_filters_and_pages_by_the_sessions_page_identity() {
    let fixture = Fixture::new();
    let conn = fixture.context();
    let head = super::fixture_tests::head();
    // Two harnesses can have the same native id. The second turn might have
    // been run by a third chat; only the published first turn names the source.
    let pi = SessionRef::new("pi-runner", "pi", &head.session);
    let other = SessionRef::new("thalamus-harness", "opencode2", "s-empty");
    let unknown = SessionRef::new("thalamus-harness", "opencode2", "s-missing");
    for (publication, project, key, id, first_turn) in [
        ("pub-pi", PROJECT, &pi, 12, true),
        ("pub-other", EMPTY, &other, 13, true),
        ("pub-missing", PROJECT, &unknown, 14, true),
        ("pub-no-first-turn", PROJECT, &head, 15, false),
    ] {
        conn.execute("INSERT INTO memory_publications (publication_id, project_path, source_session_id) VALUES (?1, ?2, ?3)", params![publication, project, key.session]).unwrap();
        conn.execute("INSERT INTO memory_pending_facts (id, project_path, publication_id, fact_index, category, content) VALUES (?1, ?2, ?3, 0, 'NAMING', ?3)", params![id, project, publication]).unwrap();
        conn.execute(
            "INSERT INTO memory_stage_attempts (stage_key, project_path, publication_id, run_attempt,
                  stage, session_id, harness, carrier, state, request_json, started_at)
               VALUES (?1, ?2, ?1, 1, ?3, ?4, ?5, 'historical-carrier', 'published', '{}', 1)",
            params![publication, project, if first_turn { "turn_one" } else { "turn_two" }, key.session, key.harness],
        ).unwrap();
    }
    let mut replica = fixture.replica();
    replica.session_seen(
        pi.clone(),
        PROJECT.into(),
        "/work/sample".into(),
        "head".into(),
    );
    let sessions = read(&mut replica, "sessions.page", json!({"project":PROJECT})).unwrap();
    let page = read(&mut replica, "facts.page", json!({"project":PROJECT})).unwrap();
    assert_eq!(ids(&page, "facts"), [1, 2, 3, 12, 14, 15]);
    for row in page["facts"].as_array().unwrap() {
        let expected = match row["id"].as_i64().unwrap() {
            1..=3 => Some(&head),
            12 => Some(&pi),
            _ => None,
        };
        if let Some(key) = expected {
            let session = sessions["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["session"] == json!(key))
                .unwrap();
            assert_eq!(row["session"], session["session"]);
        } else {
            assert!(row.get("session").is_none());
        }
    }
    for (project, key, expected) in [
        (PROJECT, &head, &[1, 2, 3][..]),
        (PROJECT, &pi, &[12]),
        (EMPTY, &other, &[13]),
    ] {
        let mut cursor = Value::Null;
        for &id in expected {
            let page = read(
                &mut replica,
                "facts.page",
                json!({"project":project,"session":key,"limit":1,"cursor":cursor}),
            )
            .unwrap();
            assert_eq!(ids(&page, "facts"), [id]);
            assert_eq!(page["facts"][0]["session"], json!(key));
            cursor = page["next"].clone();
            if id != *expected.last().unwrap() {
                assert!(cursor.is_string());
            }
        }
        assert!(cursor.is_null());
    }
    for key in [&other, &unknown] {
        let page = read(
            &mut replica,
            "facts.page",
            json!({"project":PROJECT,"session":key}),
        )
        .unwrap();
        assert_eq!(page["facts"], json!([]));
        assert!(page.get("next").is_none());
    }
    let first = read(
        &mut replica,
        "facts.page",
        json!({"project":PROJECT,"session":head,"limit":1}),
    )
    .unwrap();
    let wrong = read(
        &mut replica,
        "facts.page",
        json!({"project":PROJECT,"session":pi,"cursor":first["next"]}),
    )
    .unwrap_err();
    assert_eq!(wrong.code, "bad_cursor");

    let second_runner = SessionRef::new("another-runner", &head.harness, &head.session);
    replica.session_seen(
        second_runner,
        PROJECT.into(),
        "/work/sample".into(),
        "head".into(),
    );
    let page = read(&mut replica, "facts.page", json!({"project":PROJECT})).unwrap();
    assert!(page["facts"][0].get("session").is_none());
    let page = read(
        &mut replica,
        "facts.page",
        json!({"project":PROJECT,"session":head}),
    )
    .unwrap();
    assert_eq!(page["facts"], json!([]));
}

#[test]
fn facts_page_filtered_plan_seeks_only_the_chats_facts() {
    use rusqlite::types::Value as Sql;
    use rusqlite::StatementStatus;
    use std::time::Instant;

    let conn = crate::context_db::ContextDb::fresh_in_memory();
    conn.execute_batch(
        "WITH RECURSIVE pubs(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM pubs WHERE n < 200)
         INSERT INTO memory_publications (publication_id, project_path, source_session_id)
           SELECT 'pub-' || n, 'plan-project', 'chat-' || CASE WHEN n = 200 THEN 1 ELSE n END FROM pubs;
         INSERT INTO memory_stage_attempts (stage_key, project_path, publication_id, run_attempt,
              stage, session_id, harness, carrier, state, request_json, started_at)
           SELECT 'stage-' || publication_id, project_path, publication_id, 1, 'turn_one',
                  source_session_id, 'pi', 'old-carrier', 'published', '{}', 1 FROM memory_publications;
         WITH RECURSIVE facts(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM facts WHERE n < 250)
         INSERT INTO memory_pending_facts (id, project_path, publication_id, fact_index, category, content, state)
           SELECT (n-1)*200 + p.rowid, p.project_path, p.publication_id, n, 'NAMING',
                  'A sample candidate fact.', CASE n%3 WHEN 0 THEN 'retryable'
                                                WHEN 1 THEN 'in_flight' ELSE 'decided_pending' END
             FROM facts CROSS JOIN memory_publications p;",
    ).unwrap();
    let key = SessionRef::new("plan-runner", "pi", "chat-1");
    let mut replica = super::tests::replica(Some(conn));
    replica.session_seen(
        key.clone(),
        "plan-project".into(),
        "/work/plan".into(),
        "head".into(),
    );
    for filtered in [false, true] {
        let query = super::memories::facts_sql(filtered);
        let mut binds = vec![
            Sql::Text("plan-project".into()),
            Sql::Integer(0),
            Sql::Integer(51),
        ];
        if filtered {
            binds.extend([
                Sql::Text(key.session.clone()),
                Sql::Text(key.harness.clone()),
            ]);
        }
        let conn = replica.context.as_ref().unwrap();
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
            .unwrap()
            .query_map(rusqlite::params_from_iter(&binds), |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let steps = {
            let mut statement = conn.prepare(&query).unwrap();
            let rows = statement
                .query_map(rusqlite::params_from_iter(&binds), |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(rows.len(), 51);
            assert_eq!(rows[..2], if filtered { [1, 200] } else { [1, 2] });
            statement.get_status(StatementStatus::VmStep)
        };
        let mut params = json!({"project":"plan-project","limit":50});
        if filtered {
            params["session"] = json!(key);
        }
        let start = Instant::now();
        let page = read(&mut replica, "facts.page", params).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(ids(&page, "facts").len(), 50);
        eprintln!(
            "filtered={filtered}: {elapsed:?} for one 50-row page; {steps} SQLite VM steps\n{}",
            plan.join("\n")
        );
        if filtered {
            assert!(plan.iter().any(|line| line.contains("idx_memory_pending_backlog (project_path=? AND state=? AND publication_id=? AND id>?)")), "{plan:#?}");
            assert!(
                steps < 25_000,
                "{steps} VM steps for the selected chat; {plan:#?}"
            );
        }
    }
}

#[test]
fn a_page_stops_before_its_reply_outgrows_the_frame() {
    let fixture = Fixture::new();
    let conn = fixture.context();
    let long = "x".repeat(100 * 1024);
    for id in 100..110 {
        conn.execute(
            "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                 normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (?1, 'project', ?2, 'swe:naming', 'NAMING', ?3, ?4, 1, 1, 1, 1)",
            params![id, EMPTY, format!("{long}{id}"), format!("hash{id}")],
        )
        .unwrap();
    }
    let mut replica = fixture.replica();
    let mut params = json!({"level":"project","owner":EMPTY});
    let mut seen = 0;
    loop {
        let page = read(&mut replica, "memories.page", params.clone()).unwrap();
        let bytes = result_bytes(page.clone()).len();
        assert!(bytes <= REPLY_BUDGET, "{bytes}");
        let count = page["memories"].as_array().unwrap().len();
        assert!(count > 0 && count < 10);
        seen += count;
        match page.get("next") {
            Some(next) => params["cursor"] = next.clone(),
            None => break,
        }
    }
    assert_eq!(seen, 10);
    conn.execute(
        // The first row in the page's order.
        "UPDATE memories SET content = ?1 WHERE id = 109",
        params!["y".repeat(REPLY_BUDGET)],
    )
    .unwrap();
    assert_eq!(
        read(
            &mut replica,
            "memories.page",
            json!({"level":"project","owner":EMPTY})
        )
        .unwrap_err()
        .code,
        "reply_too_large"
    );
}
