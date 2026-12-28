use super::*;

fn fact(subject: &str, change: &str, when: &str, reference: &str) -> Value {
    json!({"subject":subject,"change":change,"when":when,"ref":reference})
}

fn sample() -> Value {
    fact("Queue", "stopped", "1970-01-01", "abc123")
}

async fn send(lab: &Arc<Lab>, input: Value) -> Result<String, String> {
    lab.clone().tool("submit", input).await
}

async fn submit_lab(fixture: &Fixture) -> Arc<Lab> {
    Arc::new(Lab::load(fixture.start(&fixture.spec_value()).await.unwrap(), None).unwrap())
}

#[tokio::test]
async fn facts_file_starts_as_an_empty_json_list() {
    let fixture = Fixture::new();
    let _start = fixture.start(&fixture.spec_value()).await.unwrap();
    assert_eq!(fs::read(fixture.out.join("facts.json")).unwrap(), b"[]\n");
}

#[tokio::test]
async fn facts_only_submit_keeps_the_verdict_file_unchanged() {
    let fixture = Fixture::new();
    let lab = submit_lab(&fixture).await;
    assert_eq!(
        send(&lab, json!({})).await.unwrap_err(),
        "submit needs verdicts, facts, or both"
    );
    assert!(send(&lab, json!({"facts":[sample()],"unknown":true}))
        .await
        .is_err());
    assert_eq!(
        send(&lab, json!({"facts":[sample()]})).await.unwrap(),
        "recorded 0; 2 of 2 still open; missing ids: 7, 2; facts recorded: 1"
    );
    assert_eq!(fixture.output("facts.json"), json!([sample()]));
    assert_eq!(fixture.output("verdicts.json"), json!([]));
}

#[tokio::test]
async fn facts_refusals_keep_valid_verdicts_and_other_facts_and_defer_submit_done() {
    let fixture = Fixture::new();
    let lab = submit_lab(&fixture).await;
    let good = verdict(7, "It still holds.");
    let bad = verdict(99, "Not in this batch.");
    let refused = fact("Flag", "renamed", "1970-01-01", " ");
    assert_eq!(send(&lab, json!({"verdicts":[good,bad],"facts":[refused,sample()]})).await.unwrap(),
        "recorded 1; 1 of 2 still open; missing ids: 2; facts recorded: 1; refused: verdicts[1] (id 99): memory 99 is outside the set; facts[0] (Flag): ref must not be blank. Send only the refused verdicts and facts again.");
    assert_eq!(fixture.output("verdicts.json"), json!([good]));
    assert_eq!(fixture.output("facts.json"), json!([sample()]));
    assert_eq!(
        send(&lab, json!({"verdicts":[bad],"facts":[refused]}))
            .await
            .unwrap_err(),
        "verdicts[0] (id 99): memory 99 is outside the set; facts[0] (Flag): ref must not be blank"
    );
    let second = verdict(2, "Also true.");
    assert_eq!(send(&lab, json!({"verdicts":[second],"facts":[refused]})).await.unwrap(),
        "recorded 1; 0 of 2 still open; facts recorded: 0; refused: facts[0] (Flag): ref must not be blank. Send only the refused facts again.");
    let corrected = fact("Flag", "renamed", "1970-01-01", "def456");
    assert_eq!(
        send(&lab, json!({"facts":[corrected]})).await.unwrap(),
        "recorded 0; 0 of 2 still open; facts recorded: 1\nEvery verdict is recorded. Answer with the single word done."
    );
    assert_eq!(fixture.output("facts.json"), json!([sample(), corrected]));
}

#[tokio::test]
async fn facts_subject_and_change_admit_the_bound_but_not_blank_or_multiline() {
    let fixture = Fixture::new();
    let lab = submit_lab(&fixture).await;
    for (field, limit) in [("subject", 120), ("change", 300)] {
        for invalid in [
            " \t".to_owned(),
            "two\nlines".to_owned(),
            "two\rlines".to_owned(),
            "é".repeat(limit + 1),
        ] {
            let mut input = sample();
            input[field] = json!(invalid);
            let prefix = input["subject"].as_str().unwrap();
            assert_eq!(
                send(&lab, json!({"facts":[input]})).await.unwrap_err(),
                format!(
                    "facts[0] ({prefix}): {field} must be one line of at most {limit} characters"
                )
            );
        }
        let mut input = sample();
        input[field] = json!("é".repeat(limit));
        send(&lab, json!({"facts":[input]})).await.unwrap();
        assert!(fixture
            .output("facts.json")
            .as_array()
            .unwrap()
            .contains(&input));
    }
}

#[tokio::test]
async fn facts_when_requires_a_calendar_date_with_fixed_width_and_bounds() {
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    index_message(
        &conn,
        "session-p",
        13,
        "assistant",
        "The last message.",
        1_709_164_800_000,
    );
    drop(conn);
    let lab = submit_lab(&fixture).await;
    for date in [
        "2024-2-29",
        "2024-02-9",
        "2023-02-29",
        "2024-02-29 ",
        "2024/02/29",
    ] {
        assert_eq!(
            send(
                &lab,
                json!({"facts":[fact("Queue","stopped",date,"abc123")]})
            )
            .await
            .unwrap_err(),
            "facts[0] (Queue): when must be a date written as YYYY-MM-DD"
        );
    }
    assert_eq!(
        send(
            &lab,
            json!({"facts":[fact("Queue","stopped","2024-03-01","abc123")]})
        )
        .await
        .unwrap_err(),
        "facts[0] (Queue): when is after the newest message in the history"
    );
    send(
        &lab,
        json!({"facts":[fact("Queue","stopped","2024-02-29","abc123")]}),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn facts_when_has_no_upper_bound_without_dated_messages() {
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    conn.execute("UPDATE message_fts_rowid_map SET message_time_ms=0", [])
        .unwrap();
    drop(conn);
    let lab = submit_lab(&fixture).await;
    send(
        &lab,
        json!({"facts":[fact("Queue","stopped","2099-12-31","x")]}),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn facts_history_ref_must_be_opened_not_only_shown() {
    let fixture = Fixture::new();
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["submit", "history_read", "history_search"]);
    spec["history_sessions"] = json!(["session-p"]);
    let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
    let search = lab
        .clone()
        .tool("history_search", json!({"query":"sharedterm"}))
        .await
        .unwrap();
    assert!(
        search.contains("ref=1-4") && search.contains("ref=12"),
        "{search}"
    );
    for reference in ["1-4", "12"] {
        let input =
            json!({"facts":[fact("Queue","stopped","1970-01-01",&format!("history:{reference}"))]});
        assert_eq!(send(&lab, input.clone()).await.unwrap_err(), format!(
            "facts[0] (Queue): you cited history ref {reference} but did not open it; read it with history_read and send this verdict again, or remove the citation"));
        lab.clone()
            .tool("history_read", json!({"ref":reference}))
            .await
            .unwrap();
        send(&lab, input.clone()).await.unwrap();
        assert_eq!(fixture.output("facts.json"), input["facts"]);
    }
    let invalid = send(
        &lab,
        json!({"facts":[fact("Queue","stopped","1970-01-01","history:99-100")]}),
    )
    .await
    .unwrap_err();
    assert!(
        invalid.starts_with("facts[0] (Queue): ") && invalid.contains("99-100"),
        "{invalid}"
    );
}

#[tokio::test]
async fn facts_replace_by_trimmed_case_insensitive_subject_in_first_acceptance_order() {
    let fixture = Fixture::new();
    let lab = submit_lab(&fixture).await;
    let queue = fact(" QuEuE ", "stopped", "1970-01-01", " abc123 ");
    let flag = fact("Flag", "renamed", "1970-01-01", "src/file.rs:3");
    send(&lab, json!({"facts":[queue,flag]})).await.unwrap();
    assert_eq!(fixture.output("facts.json"), json!([queue, flag]));
    let replacement = fact("queue", "restarted", "1970-01-01", "abc124");
    send(&lab, json!({"facts":[replacement]})).await.unwrap();
    assert_eq!(fixture.output("facts.json"), json!([replacement, flag]));
}

pub async fn facts_run_reports_the_final_distinct_count(install: fn(&mut Client)) {
    let fixture = Fixture::new().with_transport(install);
    let replacement = fact("queue", "restarted", "1970-01-01", "abc124");
    fixture
        .run(
            fixture.spec_value(),
            Ends::LabTools(vec![
                json!({"name":"submit","arguments":{"facts":[sample()]}}),
                json!({"name":"submit","arguments":{"facts":[replacement]}}),
            ]),
        )
        .await;
    let run = fixture.output("run.json");
    assert_eq!(run["facts"], 1);
    assert!(run.get("second_look").is_none());
    assert_eq!(fixture.output("facts.json"), json!([replacement]));
}
