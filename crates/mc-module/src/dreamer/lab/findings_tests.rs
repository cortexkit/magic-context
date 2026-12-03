use super::related_tests::add_related_rows;
use super::*;

fn spec(fixture: &Fixture) -> Value {
    let mut spec = fixture.spec_value();
    spec["history_sessions"] = json!(["session-p"]);
    spec["workspace"] = json!("1");
    spec["twins"] = json!({});
    spec
}

fn finding(id: i64, kind: &str, clause: &str) -> Value {
    json!({"id": id, "kind": kind, "clause": clause})
}

async fn first_message(fixture: &Fixture, spec: Value) -> String {
    fixture.run(spec, Ends::LabTools(vec![])).await;
    fixture.output("request.json")["first_message"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn findings_precede_all_lists_and_later_overlaps_point_to_their_text() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    rusqlite::Connection::open(&fixture.frozen)
        .unwrap()
        .execute("UPDATE memories SET created_at = 2000 WHERE id = 7", [])
        .unwrap();
    let mut spec = spec(&fixture);
    spec["findings"] = json!({"7":[
        finding(4, "contradicts", " \t "),
        finding(2, "same", "  “first\nsecond\r\t\u{7}”  "),
        finding(3, "replaces", "\"run on the macOS build machine\""),
    ]});
    spec["twins"] = json!({"7":[2]});
    spec["related"] = json!({"7":[3]});
    spec["newer"] = json!({"7":[4]});
    let prompt = first_message(&fixture, spec).await;
    let (_, after) = prompt
        .split_once("Invariant sharedterm from the frozen fixture.\n\n")
        .unwrap();
    assert_eq!(
        after.split_once("### Memory 2\n").unwrap().0,
        concat!(
            "What a first reader noticed:\n",
            "- #4 (workspace) (1970-01-03) contradicts\n",
            "  swe:constraints: The workspace's full note.\n",
            "- #2 (in your set) (1970-01-01) same: \"first\\nsecond\\r\\t\\u{7}\"\n",
            "  swe:architecture: Second memory from the frozen fixture.\n",
            "- #3 (1970-01-02) replaces: \"run on the macOS build machine\"\n",
            "  swe:constraints: The project's full note.\nThe second line stays.\n\n",
            "Written at the same moment from the same work:\n",
            "#2 (in your set) (shown under memory 7)\n\n",
            "Related memories:\n#3 (shown under memory 7)\n\n",
            "Newer memories on the same subject:\n",
            "#4 (workspace) (shown under memory 7)\n\n",
        ),
    );
    assert_eq!(
        prompt
            .matches("Second memory from the frozen fixture.")
            .count(),
        2
    );
}

#[tokio::test]
async fn findings_keep_a_second_observation_but_point_to_the_first_full_body() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    let mut spec = spec(&fixture);
    spec["findings"] = json!({
        "7":[finding(3, "same", "«‘inner quotes’»")],
        "2":[finding(3, "replaces", "„different clause“")],
    });
    spec["newer"] = json!({"2":[3]});
    let prompt = first_message(&fixture, spec).await;
    assert!(prompt.contains(
        "- #3 (1970-01-02) same: \"‘inner quotes’\"\n  swe:constraints: The project's full note."
    ));
    assert!(prompt.contains(concat!(
        "- #3 (1970-01-02) replaces: \"different clause\" (shown under memory 7)\n\n",
        "Newer memories on the same subject:\n#3 (shown under memory 7)\n\n",
    )));
    assert_eq!(prompt.matches("The project's full note.").count(), 1);
}

#[tokio::test]
async fn findings_do_not_change_any_bytes_of_the_next_memory_without_findings() {
    async fn message(with_findings: bool) -> String {
        let fixture = Fixture::new();
        add_related_rows(&fixture);
        let mut spec = spec(&fixture);
        spec["related"] = json!({"7":[4],"2":[3,4]});
        if with_findings {
            spec["findings"] = json!({"7":[finding(3, "same", "Only a finding here"), finding(4, "contradicts", "Also related here")]});
        }
        first_message(&fixture, spec).await
    }
    let without = message(false).await;
    let with = message(true).await;
    assert!(with.contains("What a first reader noticed:"));
    let memory_2 = "### Memory 2\n";
    assert_eq!(
        with.split_once(memory_2).unwrap().1,
        without.split_once(memory_2).unwrap().1,
    );
}

#[tokio::test]
async fn findings_keep_the_existing_project_only_merge_rule() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    let mut spec = spec(&fixture);
    spec["findings"] =
        json!({"7":[finding(3, "same", "project"), finding(4, "same", "workspace")]});
    let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
    let merge = |into| {
        json!({
            "id":7, "verdict":"merge", "confidence":80, "into":into,
            "life":"long", "proof":"none", "evidence":[], "note":"duplicate",
            "reasoning":"The survivor already covers the same rule."
        })
    };
    assert_eq!(
        lab.clone()
            .tool("submit", json!({"verdicts":[merge(4)]}))
            .await
            .unwrap_err(),
        "verdicts[0] (id 7): into id 4 is not an active memory of this project",
    );
    assert_eq!(fixture.output("verdicts.json"), json!([]));
    lab.tool("submit", json!({"verdicts":[merge(3)]}))
        .await
        .unwrap();
    assert_eq!(fixture.output("verdicts.json"), json!([merge(3)]));
}

async fn assert_refused(fixture: &Fixture, spec: &Value, expected: &str) {
    assert_eq!(fixture.start(spec).await.err().as_deref(), Some(expected));
    assert!(!fixture.out.exists());
}

#[tokio::test]
async fn findings_require_twins_even_for_an_empty_map() {
    let fixture = Fixture::new();
    let mut spec = fixture.spec_value();
    spec["findings"] = json!({});
    assert_refused(&fixture, &spec, "findings requires twins").await;
}

#[tokio::test]
async fn findings_require_a_judged_parent() {
    let fixture = Fixture::new();
    let mut spec = spec(&fixture);
    spec["findings"] = json!({"9":[]});
    assert_refused(&fixture, &spec, "findings: memory 9 is not in memory_ids").await;
}

#[tokio::test]
async fn findings_refuse_self_references() {
    let fixture = Fixture::new();
    let mut spec = spec(&fixture);
    spec["findings"] = json!({"7":[finding(7, "same", "self")]});
    assert_refused(&fixture, &spec, "findings: memory 7 cannot list itself").await;
}

#[tokio::test]
async fn findings_refuse_duplicate_ids_even_with_a_different_kind() {
    let fixture = Fixture::new();
    let mut spec = spec(&fixture);
    spec["findings"] =
        json!({"7":[finding(2, "same", "first"), finding(2, "contradicts", "second")]});
    assert_refused(&fixture, &spec, "findings: memory 7 lists memory 2 twice").await;
}

#[tokio::test]
async fn findings_refuse_unsupported_kinds() {
    let fixture = Fixture::new();
    let mut spec = spec(&fixture);
    for (kind, literal) in [(json!("related"), "\"related\""), (json!(42), "42")] {
        spec["findings"] = json!({"7":[{"id":2, "kind":kind, "clause":"x"}]});
        assert_refused(&fixture, &spec, &format!("findings: memory 7 lists memory 2 with kind {literal}; expected same, replaces or contradicts")).await;
    }
}

#[tokio::test]
async fn findings_refuse_clauses_over_200_trimmed_characters() {
    let fixture = Fixture::new();
    let mut spec = spec(&fixture);
    let at_limit = "é".repeat(200);
    spec["findings"] = json!({"7":[finding(2, "same", &format!("{at_limit}a"))]});
    assert_refused(
        &fixture,
        &spec,
        "findings: memory 7 lists memory 2 with a clause longer than 200 characters",
    )
    .await;

    spec["findings"] = json!({"7":[finding(2, "same", &format!(" {at_limit}\t "))]});
    let prompt = first_message(&fixture, spec).await;
    assert!(prompt.contains(&format!("same: \"{at_limit}\"\n")));
}

#[tokio::test]
async fn findings_refuse_more_than_eight_distinct_ids() {
    let fixture = Fixture::new();
    let conn = rusqlite::Connection::open(&fixture.frozen).unwrap();
    let ids = (20..=28).collect::<Vec<_>>();
    for id in &ids {
        conn.execute(
            "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (?1, 'project', 'p', 'swe:architecture', 'ARCHITECTURE', ?2, ?2, 1, 1000, 1000, 1000)",
            params![id, format!("A note for memory {id}.")],
        ).unwrap();
    }
    drop(conn);
    let mut spec = spec(&fixture);
    let observations = ids
        .into_iter()
        .map(|id| finding(id, "same", ""))
        .collect::<Vec<_>>();
    spec["findings"] = json!({"7":observations});
    assert_refused(
        &fixture,
        &spec,
        "findings: memory 7 lists 9 findings (at most 8)",
    )
    .await;

    spec["findings"]["7"].as_array_mut().unwrap().pop();
    let prompt = first_message(&fixture, spec).await;
    assert_eq!(
        prompt
            .lines()
            .filter(|line| line.starts_with("- #"))
            .count(),
        8
    );
}

#[tokio::test]
async fn findings_refuse_a_subject_missing_from_the_frozen_store() {
    let fixture = Fixture::new();
    let mut spec = spec(&fixture);
    spec["findings"] = json!({"7":[finding(999, "same", "missing")]});
    assert_refused(
        &fixture,
        &spec,
        "findings memory 999 does not exist in the frozen store for project \"p\" or its workspace",
    )
    .await;
}

#[tokio::test]
async fn findings_refuse_other_projects_and_personal_memories() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    let mut spec = spec(&fixture);
    for id in [9, 6] {
        spec["findings"] = json!({"7":[finding(id, "same", "out of scope")]});
        assert_refused(&fixture, &spec, &format!("findings memory {id} does not exist in the frozen store for project \"p\" or its workspace")).await;
    }
}

#[tokio::test]
async fn findings_refuse_a_memory_from_another_workspace() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    let mut spec = spec(&fixture);
    spec["findings"] = json!({"7":[finding(5, "same", "different workspace")]});
    assert_refused(
        &fixture,
        &spec,
        "findings memory 5 belongs to workspace \"2\", not the spec's workspace \"1\"",
    )
    .await;
}

#[tokio::test]
async fn findings_refuse_workspace_memories_when_no_workspace_was_named() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    let mut spec = spec(&fixture);
    spec.as_object_mut().unwrap().remove("workspace");
    spec["findings"] = json!({"7":[finding(4, "same", "workspace")]});
    assert_refused(
        &fixture,
        &spec,
        "findings memory 4 is at workspace level, but the spec names no workspace",
    )
    .await;
}
