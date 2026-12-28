use super::*;

const ORIGIN: &str = "s2:1-4";
const UNOPENED: &str = "you cited history ref";

async fn fixture_with_history(confirmation: bool) -> (Fixture, Arc<Lab>) {
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    conn.execute("UPDATE memories SET source_session_id='session-p', source_ordinals_json='[[1,4]]', created_at=0, updated_at=86401000 WHERE id=7", []).unwrap();
    index_message(&conn, "session-p", 3, "user", "<system-reminder>secretneedle</system-reminder>\nThe person said publicneedle.\n{\"jsonneedle\":true}\n…,\"tailneedle\":false}", 1000);
    conn.execute("UPDATE memories SET created_at=2000 WHERE id=2", [])
        .unwrap();
    drop(conn);
    let mut spec = fixture.spec_value();
    spec["history_sessions"] = json!(["session-p2", "session-p"]);
    spec["tools"] = json!(["submit", "history_search", "history_read"]);
    spec["confirm_record_removals"] = json!(confirmation);
    let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
    (fixture, lab)
}

async fn call(lab: &Arc<Lab>, name: &str, input: Value) -> Result<String, String> {
    lab.clone().tool(name, input).await
}

async fn save(lab: &Arc<Lab>, entry: Value) -> Result<String, String> {
    call(lab, "submit", json!({"verdicts":[entry]})).await
}

fn keep() -> Value {
    let mut entry = verdict(7, "Still true");
    entry["checked"] = json!("nothing: a standing project preference");
    entry
}

fn history(reference: &str) -> Value {
    json!({"kind":"history", "ref":format!("history:{reference}"), "shows":"The recorded decision."})
}

fn removal_for(id: i64, action: &str, proof: &str) -> Value {
    let mut entry = verdict(id, "No longer needed");
    entry.as_object_mut().unwrap().remove("checked");
    entry["verdict"] = json!(action);
    entry["proof"] = json!(proof);
    entry["reasoning"] = json!("I checked the current state.");
    if action == "rewrite" {
        entry["new_text"] = json!("Corrected text");
    }
    entry
}

#[tokio::test]
async fn lab_submit_done_waits_for_a_refused_replacement() {
    let (fixture, lab) = fixture_with_history(false).await;
    let original = keep();
    let replacement = verdict(7, "The note is more specific now.");
    let last = verdict(2, "Still current.");
    save(&lab, original.clone()).await.unwrap();
    let mut invalid = replacement.clone();
    invalid["checked"] = json!("");
    let reply = call(&lab, "submit", json!({"verdicts":[last, invalid]}))
        .await
        .unwrap();
    assert_eq!(reply, "recorded 1; 0 of 2 still open; refused: verdicts[1] (id 7): checked must not be blank for keep. Send only the refused verdicts again.");
    assert_eq!(fixture.output("verdicts.json"), json!([original, last]));
    assert_eq!(
        save(&lab, replacement.clone()).await.unwrap(),
        "recorded 1; 0 of 2 still open\nreplaced: 7\nEvery verdict is recorded. Answer with the single word done."
    );
    assert_eq!(fixture.output("verdicts.json"), json!([replacement, last]));
}

#[tokio::test]
async fn lab_submit_done_waits_for_last_verdict_confirmation() {
    let (fixture, lab) = fixture_with_history(true).await;
    let done = "Every verdict is recorded. Answer with the single word done.";
    save(&lab, verdict(2, "Still current.")).await.unwrap();
    let mut removal = removal_for(7, "retire", "record");
    let challenge = save(&lab, removal.clone()).await.unwrap();
    assert!(
        challenge.contains("Memory 7 is unconfirmed."),
        "{challenge}"
    );
    assert!(!challenge.contains(done), "{challenge}");
    removal["confirmed"] = json!(true);
    let accepted = save(&lab, removal).await.unwrap();
    assert!(
        accepted.contains("0 of 2 still open") && accepted.ends_with(done),
        "{accepted}"
    );
    assert_eq!(
        fixture.output("verdicts.json")[0]["confirmation"],
        "confirmed"
    );
}

#[tokio::test]
async fn round10_keep_checked_is_required() {
    let (fixture, lab) = fixture_with_history(false).await;
    let mut missing = verdict(7, "Unsubstantiated");
    missing.as_object_mut().unwrap().remove("checked");
    assert_eq!(
        save(&lab, missing).await.unwrap_err(),
        "verdicts[0] (id 7): checked must not be blank for keep"
    );
    let mut entry = keep();
    entry["checked"] = json!(" \t");
    assert_eq!(
        save(&lab, entry).await.unwrap_err(),
        "verdicts[0] (id 7): checked must not be blank for keep"
    );
    assert_eq!(fixture.output("verdicts.json"), json!([]));
}

#[tokio::test]
async fn submit_normalization_checked_is_one_line_and_at_most_600_characters() {
    let (fixture, lab) = fixture_with_history(false).await;
    let at_limit = format!("{} é", "a".repeat(598));
    for (input, expected) in [
        (
            "one\r\ntwo\nthree\rfour".to_owned(),
            "one two three four".to_owned(),
        ),
        (at_limit.clone(), at_limit),
        (
            format!("{} été", "a".repeat(598)),
            format!("{}…", "a".repeat(598)),
        ),
        ("é".repeat(601), format!("{}…", "é".repeat(599))),
    ] {
        let mut entry = keep();
        entry["checked"] = json!(input);
        save(&lab, entry.clone()).await.unwrap();
        entry["checked"] = json!(expected);
        assert_eq!(fixture.output("verdicts.json"), json!([entry]));
    }
}

#[tokio::test]
async fn submit_normalization_accepts_history_refs_in_the_lab() {
    for labelled in [false, true] {
        let fixture = Fixture::new();
        let mut spec = fixture.spec_value();
        spec["history_sessions"] = if labelled {
            json!(["session-p", "session-p2"])
        } else {
            json!(["session-p"])
        };
        spec["tools"] = json!(["submit", "history_read"]);
        let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
        let label = if labelled { "s1:" } else { "" };
        let range = format!("{label}1-4");
        let person = format!("{label}12");
        let cite = |reference: &str| {
            let mut entry = keep();
            entry["evidence"] = json!([{"kind":"history","ref":reference,"shows":"A decision."}]);
            entry
        };
        let error = save(&lab, cite(&range)).await.unwrap_err();
        assert!(
            error.contains(&format!(
                "you cited history ref {range} but did not open it"
            )),
            "{error}"
        );
        let error = save(&lab, cite(&format!("{label}bad-range")))
            .await
            .unwrap_err();
        assert!(
            error.contains("history evidence ref")
                && error.contains("<start>-<end>")
                && error.contains("<number>")
                && !error.contains("history_read"),
            "{error}"
        );
        for reference in [&range, &person] {
            call(&lab, "history_read", json!({"ref":reference}))
                .await
                .unwrap();
            let canonical = format!("history:{reference}");
            for input in [reference, &canonical] {
                save(&lab, cite(input)).await.unwrap();
                assert_eq!(fixture.output("verdicts.json"), json!([cite(&canonical)]));
            }
        }
    }
}

#[tokio::test]
async fn submit_normalization_lab_says_done_only_after_the_last_verdict() {
    let (_fixture, lab) = fixture_with_history(false).await;
    let done = "Every verdict is recorded. Answer with the single word done.";
    let first = save(&lab, keep()).await.unwrap();
    assert!(
        first.contains("1 of 2 still open") && !first.contains(done),
        "{first}"
    );
    let last = save(&lab, verdict(2, "Also current")).await.unwrap();
    assert!(
        last.contains("0 of 2 still open") && last.ends_with(done),
        "{last}"
    );
}

#[tokio::test]
async fn round10_origin_title_and_search_hits_do_not_open_evidence() {
    let (_fixture, lab) = fixture_with_history(false).await;
    let mut entry = keep();
    entry["evidence"] = json!([history(ORIGIN)]);
    let expected = format!("verdicts[0] (id 7): you cited history ref {ORIGIN} but did not open it; read it with history_read and send this verdict again, or remove the citation");
    assert_eq!(save(&lab, entry.clone()).await.unwrap_err(), expected);
    let search = call(
        &lab,
        "history_search",
        json!({"query":"sharedterm","about_memory":7}),
    )
    .await
    .unwrap();
    assert!(!search.contains("(shown before, not opened)"));
    let again = call(
        &lab,
        "history_search",
        json!({"query":"sharedterm","about_memory":7}),
    )
    .await
    .unwrap();
    assert!(
        again.contains(&format!("ref={ORIGIN} (shown before, not opened)")),
        "{again}"
    );
    assert_eq!(save(&lab, entry.clone()).await.unwrap_err(), expected);
    call(&lab, "history_read", json!({"ref":ORIGIN}))
        .await
        .unwrap();
    let error = save(&lab, entry.clone()).await.unwrap_err();
    assert_eq!(error, "verdicts[0] (id 7): the origin shows what was true when the memory was written, not today; cite what you checked for today, or send no evidence and say in checked what you looked at");
    entry["evidence"]
        .as_array_mut()
        .unwrap()
        .push(json!({"kind":"code","ref":"src/example.rs:12","shows":"Still implemented."}));
    save(&lab, entry.clone()).await.unwrap();
    let opened = call(&lab, "history_search", json!({"query":"sharedterm"}))
        .await
        .unwrap();
    assert!(
        opened.contains(&format!("ref={ORIGIN} (you read this)")),
        "{opened}"
    );
    entry["evidence"][0] = history("s2:99-100");
    let error = save(&lab, entry).await.unwrap_err();
    assert!(
        error.contains("s2:99-100")
            && error.contains("no stored summary covers any of these messages"),
        "{error}"
    );
}

#[tokio::test]
async fn round10_record_origin_guard_does_not_stack_with_confirmation() {
    for confirmation in [false, true] {
        let (_fixture, lab) = fixture_with_history(confirmation).await;
        let record = removal_for(7, "retire", "record");
        let rewrite = removal_for(7, "rewrite", "record");
        let expected = format!("verdicts[0] (id 7): read this memory's origin summary ({ORIGIN}) with history_read before you remove or rewrite it on the record");
        assert_eq!(save(&lab, rewrite.clone()).await.unwrap_err(), expected);
        if confirmation {
            let mut cited = record.clone();
            cited["evidence"] = json!([history(ORIGIN)]);
            assert!(save(&lab, cited.clone())
                .await
                .unwrap_err()
                .contains(UNOPENED));
            let printed = save(&lab, record).await.unwrap();
            assert!(
                printed.contains("confirmation evidence")
                    && printed.contains("sharedterm in the summary for session-p."),
                "{printed}"
            );
            cited["confirmed"] = json!(true);
            save(&lab, cited).await.unwrap();
        } else {
            assert_eq!(save(&lab, record.clone()).await.unwrap_err(), expected);
            save(&lab, removal_for(7, "retire", "code")).await.unwrap();
            save(&lab, removal_for(2, "retire", "record"))
                .await
                .unwrap();
            call(&lab, "history_read", json!({"ref":ORIGIN}))
                .await
                .unwrap();
            save(&lab, record).await.unwrap();
        }
        save(&lab, rewrite).await.unwrap();
    }
}

#[tokio::test]
async fn round10_not_found_scope_is_required_and_exclusive() {
    let (_fixture, lab) = fixture_with_history(false).await;
    let mut entry = keep();
    entry["evidence"] = json!([{"kind":"not_found","ref":"Searched all source files","shows":"No callers remain."}]);
    assert_eq!(save(&lab, entry.clone()).await.unwrap_err(), "verdicts[0] (id 7): not_found evidence needs scope: repository, or the path you searched under");
    for scope in ["repository", "src/"] {
        entry["evidence"][0]["scope"] = json!(scope);
        save(&lab, entry.clone()).await.unwrap();
    }
    entry["evidence"][0]["kind"] = json!("file");
    assert_eq!(
        save(&lab, entry).await.unwrap_err(),
        "verdicts[0] (id 7): scope is only allowed for not_found evidence"
    );
}

#[tokio::test]
async fn round10_search_excludes_injected_text_and_reads_scoped_person_refs() {
    let (fixture, lab) = fixture_with_history(false).await;
    for query in ["secretneedle", "jsonneedle", "tailneedle"] {
        let reply = call(&lab, "history_search", json!({"query":query}))
            .await
            .unwrap();
        assert!(!reply.contains("ref=s2:3"), "{reply}");
    }
    let reply = call(&lab, "history_search", json!({"query":"publicneedle"}))
        .await
        .unwrap();
    assert!(
        reply.contains("ref=s2:3") && reply.contains("The person said publicneedle."),
        "{reply}"
    );
    assert!(call(&lab, "history_read", json!({"ref":"3"}))
        .await
        .is_err());
    let mut person_citation = keep();
    person_citation["evidence"] = json!([history("s2:3")]);
    assert!(save(&lab, person_citation.clone())
        .await
        .unwrap_err()
        .contains(UNOPENED));
    let reply = call(&lab, "history_read", json!({"ref":"s2:3"}))
        .await
        .unwrap();
    assert!(reply.starts_with("The person's message s2:3 (1970-01-01T00:00:01+00:00):\nThe person said publicneedle.\n\nThe summary of the work it belongs to follows.\n"), "{reply}");
    assert!(reply.contains(&format!("ref={ORIGIN}")));
    for secret in ["secretneedle", "jsonneedle", "tailneedle"] {
        assert!(!reply.contains(secret));
    }
    save(&lab, person_citation.clone()).await.unwrap();
    assert_eq!(fixture.output("verdicts.json"), json!([person_citation]));
    let mut entry = removal_for(7, "retire", "record");
    entry["evidence"] = json!([history(ORIGIN)]);
    save(&lab, entry).await.unwrap();
    let uncovered = call(&lab, "history_read", json!({"ref":"s2:12"}))
        .await
        .unwrap();
    assert!(
        uncovered.ends_with("No summary covers this message yet."),
        "{uncovered}"
    );
    person_citation["evidence"] = json!([history("s2:12")]);
    save(&lab, person_citation).await.unwrap();
    assert!(call(&lab, "history_read", json!({"ref":"s2:999"}))
        .await
        .unwrap_err()
        .contains("s2:999"));
}

#[tokio::test]
async fn round10_search_refuses_order_marks_age_and_logs_every_search() {
    let (fixture, lab) = fixture_with_history(false).await;
    assert!(lab
        .memories
        .text
        .contains("Created: unknown (last changed 1970-01-02T00:00:01+00:00)"));
    assert_eq!(call(&lab, "history_search", json!({"query":"sharedterm","order":null})).await.unwrap_err(), "order was removed; every result now lists the most relevant hits and, under them, the newest hits that are about the subject");
    assert_eq!(
        call(
            &lab,
            "history_search",
            json!({"query":"sharedterm","about_memory":9})
        )
        .await
        .unwrap_err(),
        "about_memory must name a memory in your set"
    );
    let unchecked_age = call(
        &lab,
        "history_search",
        json!({"query":"sharedterm","about_memory":7}),
    )
    .await
    .unwrap();
    assert!(
        !unchecked_age.contains("(older than the memory)"),
        "{unchecked_age}"
    );
    let older = call(
        &lab,
        "history_search",
        json!({"query":"sharedterm","about_memory":2}),
    )
    .await
    .unwrap();
    assert!(
        older.contains("Most relevant")
            && older.contains("Newest about this")
            && older.contains("none newer than the hits above"),
        "{older}"
    );
    assert!(
        older.contains("ref=s2:12 (older than the memory)"),
        "{older}"
    );
    let lines = fs::read_to_string(fixture.out.join("history-searches.jsonl")).unwrap();
    let rows = lines
        .lines()
        .map(|row| serde_json::from_str::<Value>(row).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 3, "{lines}");
    assert_eq!(rows[0]["person_snapshot"]["rows"], 3);
    assert_eq!(rows[1]["query"], "sharedterm");
    assert_eq!(rows[1]["reranked"]["summaries"], false);
    assert_eq!(rows[1]["not_reranked"]["summaries"], "not_prose");
    assert!(rows[1]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .any(|hit| hit["ref"] == ORIGIN
            && hit["score"].is_null()
            && hit["section"] == "Most relevant"));
}

#[tokio::test]
async fn round10_history_read_opening_begins_at_offset_zero() {
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    conn.execute(
        "UPDATE compartments SET p1=?1 WHERE session_id='session-p'",
        ["é".repeat(17_000)],
    )
    .unwrap();
    drop(conn);
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["history_read", "submit"]);
    spec["history_sessions"] = json!(["session-p"]);
    let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
    let mut entry = removal_for(7, "retire", "code");
    entry["evidence"] = json!([history("1-4")]);
    call(&lab, "history_read", json!({"ref":"1-4","offset":2}))
        .await
        .unwrap();
    assert!(save(&lab, entry.clone())
        .await
        .unwrap_err()
        .contains(UNOPENED));
    let page = call(&lab, "history_read", json!({"ref":"1-4"}))
        .await
        .unwrap();
    assert!(page.contains("Continue this summary"));
    save(&lab, entry).await.unwrap();
    let uncovered = call(&lab, "history_read", json!({"ref":"12"}))
        .await
        .unwrap();
    assert!(
        uncovered.starts_with("The person's message 12 ")
            && uncovered.ends_with("No summary covers this message yet."),
        "{uncovered}"
    );
}

#[tokio::test]
async fn round10_history_read_by_dates_opens_every_returned_body() {
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    conn.execute("INSERT INTO compartments (session_id, harness, sequence, start_message, end_message, title, content, created_at) VALUES ('session-p', 'mock', 2, 5, 8, 'Second summary', 'Second body', 1000)", []).unwrap();
    for n in [3, 6] {
        index_message(&conn, "session-p", n, "user", "Dated fixture message", 1000);
    }
    drop(conn);
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["history_read", "submit"]);
    spec["history_sessions"] = json!(["session-p"]);
    let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
    let response = call(
        &lab,
        "history_read",
        json!({"from":"1970-01-01", "to":"1970-01-01"}),
    )
    .await
    .unwrap();
    assert!(
        response.contains("ref=1-4") && response.contains("Second body"),
        "{response}"
    );
    let mut entry = keep();
    entry["evidence"] = json!([history("1-4"), history("5-8")]);
    save(&lab, entry).await.unwrap();
}

#[test]
fn round10_relevance_floor_default_accepts_old_specs_and_number_overrides_it() {
    let fixture = Fixture::new();
    let mut value = fixture.spec_value();
    assert_eq!(
        serde_json::from_value::<Spec>(value.clone())
            .unwrap()
            .relevance_floor,
        None
    );
    value["relevance_floor"] = json!(-0.3);
    assert_eq!(
        serde_json::from_value::<Spec>(value)
            .unwrap()
            .relevance_floor,
        Some(-0.3)
    );
}
