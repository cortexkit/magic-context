use super::*;

const MEMORY_7: &str = concat!(
    "### Memory 7\nCategory: swe:architecture\nCreated: 1970-01-01T00:00:01+00:00\n",
    "Writer: summarizer\nImportance: 72\nLast confirmed: 1970-01-01T00:00:02+00:00\n",
    "Linked files: src/example.rs\n\nInvariant sharedterm from the frozen fixture.\n\n",
);
const MEMORY_2: &str = concat!(
    "### Memory 2\nCategory: swe:architecture\nCreated: 1970-01-01T00:00:01+00:00\n",
    "Writer: agent\nImportance: 72\nLast confirmed: 1970-01-01T00:00:02+00:00\n",
    "Linked files: none\n\nSecond memory from the frozen fixture.\n\n",
);

fn scoped_spec(fixture: &Fixture) -> Value {
    let mut spec = fixture.spec_value();
    spec["history_sessions"] = json!(["session-p"]);
    spec
}

#[tokio::test]
async fn no_related_keeps_the_first_message_byte_for_byte() {
    let fixture = Fixture::new();
    fixture
        .run(scoped_spec(&fixture), Ends::LabTools(vec![]))
        .await;
    assert_eq!(fixture.output("request.json")["first_message"], format!(
        "## Context note\n\nA fixed context note.\n\n{MEMORY_7}{MEMORY_2}\nCall `submit` with the verdicts. Git is available."
    ));
}

fn add_related_rows(fixture: &Fixture) {
    let conn = rusqlite::Connection::open(&fixture.frozen).unwrap();
    conn.execute_batch(
        "INSERT INTO workspaces (id, name, created_at, updated_at) VALUES (1, 'Own', 1, 1), (2, 'Outside', 1, 1);
         INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
            VALUES (1, 'p', 'Project', '/p', 1), (2, 'secret', 'Other', '/other', 1);",
    ).unwrap();
    for (id, level, owner, at, content) in [
        (
            3,
            "project",
            "p",
            86_401_000,
            "The project's full note.\nThe second line stays.",
        ),
        (
            4,
            "workspace",
            "1",
            172_801_000,
            "The workspace's full note.",
        ),
        (5, "workspace", "2", 1000, "A different workspace's note."),
        (6, "global", "self", 1000, "A personal memory."),
    ] {
        conn.execute(
            "INSERT INTO memories (id, level, owner_id, category, origin_category, content, normalized_hash,
                first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (?1, ?2, ?3, 'swe:constraints', 'CONSTRAINTS', ?5, ?5, 1, ?4, ?4, ?4)",
            params![id, level, owner, at, content],
        ).unwrap();
    }
}

#[tokio::test]
async fn related_render_in_spec_order_with_one_full_text_and_a_pointer() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    let conn = rusqlite::Connection::open(&fixture.frozen).unwrap();
    for id in 10..=67 {
        conn.execute(
            "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (?1, 'project', 'p', 'swe:architecture', 'ARCHITECTURE', ?2, ?2, 1, ?3, ?3, ?3)",
            params![id, format!("Judged memory {id}"), id * 86_400_000_i64],
        ).unwrap();
    }
    drop(conn);
    let ids: Vec<_> = [7].into_iter().chain((10..=67).rev()).chain([2]).collect();
    let mut spec = scoped_spec(&fixture);
    spec["memory_ids"] = json!(ids);
    spec["related"] = json!({"7":[4,3],"2":[3]});
    spec["workspace"] = json!("1");
    fixture.run(spec, Ends::LabTools(vec![])).await;
    let request = fixture.output("request.json");
    let prompt = request["first_message"].as_str().unwrap();
    let printed_ids: Vec<_> = prompt
        .lines()
        .filter_map(|line| line.strip_prefix("### Memory "))
        .map(|id| id.parse::<i64>().unwrap())
        .collect();
    assert_eq!(printed_ids, ids);
    let first_block = prompt.split_once("### Memory 67\n").unwrap().0;
    assert!(first_block.ends_with(&format!("{MEMORY_7}Related memories outside your set:\n#4 swe:constraints (1970-01-03): The workspace's full note.\n#3 swe:constraints (1970-01-02): The project's full note.\nThe second line stays.\n\n")), "{first_block}");
    assert!(
        prompt.contains(&format!(
            "{MEMORY_2}Related memories outside your set:\n#3 (shown under memory 7)\n"
        )),
        "{prompt}"
    );
    assert_eq!(prompt.matches("The project's full note.").count(), 1);
}

#[tokio::test]
async fn related_rejects_bad_judged_keys_out_of_scope_rows_and_lists_over_eight() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    for (related, explanation) in [
        (json!({"3":[4]}), "memory 3 is not in memory_ids"),
        (json!({"7":[2]}), "memory 2 is in memory_ids"),
        (json!({"7":[999]}), "related memory 999"),
        (json!({"7":[9]}), "related memory 9"),
        (
            json!({"7":[5]}),
            "workspace \"2\", not the spec's workspace \"1\"",
        ),
        (json!({"7":[6]}), "related memory 6"),
        (
            json!({"7":[3,3,3,3,3,3,3,3,4]}),
            "memory 7 lists 9 related memories",
        ),
    ] {
        let mut spec = scoped_spec(&fixture);
        spec["related"] = related;
        spec["workspace"] = json!("1");
        let error = fixture
            .start(&spec)
            .await
            .err()
            .expect("refused before reserving output");
        assert!(error.contains(explanation), "{error}");
        assert!(!fixture.out.exists());
    }
}

#[tokio::test]
async fn related_is_not_in_the_set_the_submit_tool_can_judge() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    let mut spec = scoped_spec(&fixture);
    spec["related"] = json!({"7":[3]});
    let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
    let error = lab
        .tool(
            "submit",
            json!({"verdicts":[verdict(3,"Not part of the set")]}),
        )
        .await
        .unwrap_err();
    assert!(error.contains("memory 3 is outside the set"), "{error}");
    assert_eq!(fixture.output("verdicts.json"), json!([]));
}

#[tokio::test]
async fn related_without_twins_keeps_the_legacy_first_message_byte_for_byte() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    let mut spec = scoped_spec(&fixture);
    spec["related"] = json!({"7":[4,3],"2":[3]});
    spec["workspace"] = json!("1");
    fixture.run(spec, Ends::LabTools(vec![])).await;
    assert_eq!(
        fixture.output("request.json")["first_message"],
        format!(
            "## Context note\n\nA fixed context note.\n\n{MEMORY_7}Related memories outside your set:\n#4 swe:constraints (1970-01-03): The workspace's full note.\n#3 swe:constraints (1970-01-02): The project's full note.\nThe second line stays.\n\n{MEMORY_2}Related memories outside your set:\n#3 (shown under memory 7)\n\n\nCall `submit` with the verdicts. Git is available."
        )
    );
}

#[tokio::test]
async fn twins_and_related_render_full_text_markers_and_pointers() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    let mut spec = scoped_spec(&fixture);
    spec["workspace"] = json!("1");
    spec["twins"] = json!({"7":[4],"2":[7]});
    spec["related"] = json!({"7":[3,2],"2":[3,4]});
    fixture.run(spec, Ends::LabTools(vec![])).await;
    let prompt = fixture.output("request.json")["first_message"]
        .as_str()
        .unwrap()
        .to_owned();
    let expected = format!(
        "{MEMORY_7}Written at the same moment from the same work:\n#4 (workspace) swe:constraints: The workspace's full note.\n\nRelated memories:\n#3 swe:constraints (1970-01-02): The project's full note.\nThe second line stays.\n#2 (in your set) swe:architecture (1970-01-01): Second memory from the frozen fixture.\n\n{MEMORY_2}Written at the same moment from the same work:\n#7 (in your set) swe:architecture: Invariant sharedterm from the frozen fixture.\n\nRelated memories:\n#3 (shown under memory 7)\n#4 (workspace) swe:constraints (1970-01-03): The workspace's full note.\n\n"
    );
    assert!(prompt.contains(&expected), "{prompt}");
    assert_eq!(prompt.matches("The workspace's full note.").count(), 2);
    assert_eq!(
        prompt
            .matches("Second memory from the frozen fixture.")
            .count(),
        2
    );
}

#[tokio::test]
async fn an_empty_twins_map_selects_the_new_related_header_without_empty_blocks() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    let mut spec = scoped_spec(&fixture);
    spec["twins"] = json!({});
    spec["related"] = json!({"7":[3]});
    fixture.run(spec, Ends::LabTools(vec![])).await;
    assert_eq!(
        fixture.output("request.json")["first_message"],
        format!(
            "## Context note\n\nA fixed context note.\n\n{MEMORY_7}Related memories:\n#3 swe:constraints (1970-01-02): The project's full note.\nThe second line stays.\n\n{MEMORY_2}\nCall `submit` with the verdicts. Git is available."
        )
    );
}

#[tokio::test]
async fn twins_reject_bad_judged_keys_and_lists_over_eight() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    for (twins, explanation) in [
        (json!({"3":[4]}), "twins: memory 3 is not in memory_ids"),
        (
            json!({"7":[3,3,3,3,3,3,3,3,4]}),
            "twins: memory 7 lists 9 twin memories (at most 8)",
        ),
    ] {
        let mut spec = scoped_spec(&fixture);
        spec["twins"] = twins;
        spec["workspace"] = json!("1");
        let error = fixture
            .start(&spec)
            .await
            .err()
            .expect("refused before reserving output");
        assert!(error.contains(explanation), "{error}");
        assert!(!fixture.out.exists());
    }
}

#[tokio::test]
async fn related_rejects_its_own_memory_id_when_twins_are_present() {
    let fixture = Fixture::new();
    let mut spec = scoped_spec(&fixture);
    spec["twins"] = json!({});
    spec["related"] = json!({"7":[7]});
    let error = fixture
        .start(&spec)
        .await
        .err()
        .expect("refused before reserving output");
    assert!(
        error.contains("related: memory 7 cannot list itself"),
        "{error}"
    );
    assert!(!fixture.out.exists());
}

#[tokio::test]
async fn twins_reject_their_own_memory_id() {
    let fixture = Fixture::new();
    let mut spec = scoped_spec(&fixture);
    spec["twins"] = json!({"7":[7]});
    let error = fixture
        .start(&spec)
        .await
        .err()
        .expect("refused before reserving output");
    assert!(
        error.contains("twins: memory 7 cannot list itself"),
        "{error}"
    );
    assert!(!fixture.out.exists());
}

#[tokio::test]
async fn one_memory_cannot_list_the_same_id_as_related_and_twin() {
    let fixture = Fixture::new();
    add_related_rows(&fixture);
    let mut spec = scoped_spec(&fixture);
    spec["twins"] = json!({"7":[3]});
    spec["related"] = json!({"7":[3]});
    let error = fixture
        .start(&spec)
        .await
        .err()
        .expect("refused before reserving output");
    assert!(
        error.contains("memory 7 lists memory 3 as both related and twin"),
        "{error}"
    );
    assert!(!fixture.out.exists());
}

#[tokio::test]
async fn an_empty_workspace_is_refused_when_the_spec_is_loaded() {
    let fixture = Fixture::new();
    let mut spec = scoped_spec(&fixture);
    spec["workspace"] = json!("");
    let error = fixture
        .start(&spec)
        .await
        .err()
        .expect("refused before reserving output");
    assert!(error.contains("workspace must not be empty"), "{error}");
    assert!(!fixture.out.exists());
}

#[tokio::test]
async fn workspace_related_and_twins_require_a_workspace_in_the_spec() {
    for kind in ["related", "twins"] {
        let fixture = Fixture::new();
        add_related_rows(&fixture);
        let mut spec = scoped_spec(&fixture);
        spec[kind] = json!({"7":[4]});
        let error = fixture
            .start(&spec)
            .await
            .err()
            .expect("refused before reserving output");
        assert!(error.contains("spec names no workspace"), "{error}");
        assert!(!fixture.out.exists());
    }
}
