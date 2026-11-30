use super::*;
use sha2::{Digest, Sha256};

fn artifact(fixture: &Fixture, name: &str, value: Value) -> PathBuf {
    let path = fixture.root.join(name);
    fs::write(&path, value.to_string()).unwrap();
    path
}

fn fact(subject: &str, change: &str, when: &str) -> Value {
    json!({"subject":subject,"change":change,"when":when,"ref":"src/file.rs:4"})
}

fn first(fixture: &Fixture) -> String {
    let run = fixture.output("run.json");
    assert!(run["error"].is_null(), "{run}");
    fixture.output("request.json")["first_message"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn facts_from_missing_or_unparseable_refuses_before_model() {
    for key in ["facts_from", "verdicts_from"] {
        for malformed in [false, true] {
            let fixture = Fixture::new();
            let path = fixture.root.join(format!("bad-{key}.json"));
            if malformed {
                fs::write(&path, "[{").unwrap();
            }
            let registry = Arc::new(Registry::default());
            let client = Arc::new(Client::new(&["p/a"], &[Ends::LabTools(vec![])]));
            let mut spec = fixture.spec_value();
            if key == "facts_from" {
                spec[key] = json!([path]);
            } else {
                spec["second_look"] = json!({key:[path]});
            }
            let error = match fixture.start(&spec).await {
                Err(error) => error,
                Ok(start) => {
                    start.execute(client.clone(), registry, None).await;
                    fixture.output("run.json")["error"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned()
                }
            };
            assert!(error.contains(path.to_str().unwrap()), "{error}");
            assert!(client.selects.lock().unwrap().is_empty());
            assert!(client.sends.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn facts_from_cannot_escape_lab_root_through_a_link() {
    let fixture = Fixture::new();
    let outside = fixture._temp.path().join("outside.json");
    fs::write(&outside, "[]").unwrap();
    let mut spec = fixture.spec_value();
    spec["facts_from"] = json!([outside]);
    assert!(
        matches!(fixture.start(&spec).await, Err(error) if error.contains("must resolve inside root"))
    );
    #[cfg(unix)]
    {
        let link = fixture.root.join("inside.json");
        std::os::unix::fs::symlink(outside, &link).unwrap();
        spec["facts_from"] = json!([link]);
        assert!(
            matches!(fixture.start(&spec).await, Err(error) if error.contains("must resolve inside root"))
        );
    }
}

#[tokio::test]
async fn facts_from_renders_newest_sixty_after_context_and_preserves_file_order_on_ties() {
    let fixture = Fixture::new();
    let (a, b) = (
        artifact(
            &fixture,
            "a.json",
            json!((0..59)
                .map(|i| fact(&format!("older-{i}"), "stopped", "2024-02-01"))
                .collect::<Vec<_>>()),
        ),
        artifact(
            &fixture,
            "b.json",
            json!([
                fact("newest", "renamed", "2024-02-02"),
                fact("file-two-tie", "replaced", "2024-02-01"),
                fact("oldest", "stopped", "2024-01-31")
            ]),
        ),
    );
    let mut spec = fixture.spec_value();
    spec["facts_from"] = json!([a, b]);
    fixture.run(spec, Ends::LabTools(vec![])).await;
    let prompt = first(&fixture);
    let mut expected = String::from("# Facts earlier sessions found\n\nEarlier sessions of this run found these while judging other memories. Each was read in the project's history or code. Treat them as you treat your own findings: a memory that depends on one of these things is out of date, whatever its own text says.\n\n- 2024-02-02: newest: renamed (src/file.rs:4)");
    for id in 0..59 {
        expected.push_str(&format!(
            "\n- 2024-02-01: older-{id}: stopped (src/file.rs:4)"
        ));
    }
    assert!(
        prompt.starts_with(&format!(
            "## Context note\n\nA fixed context note.\n\n{expected}\n\n### Memory 7"
        )),
        "{prompt}"
    );
}

#[tokio::test]
async fn facts_from_empty_files_render_no_section() {
    let fixture = Fixture::new();
    fs::write(
        fixture.persona.join("first-message.md"),
        format!("{MESSAGE}\n{{% if second_look is defined %}}SECOND LOOK{{% else %}}FIRST LOOK{{% endif %}}"),
    )
    .unwrap();
    let mut spec = fixture.spec_value();
    spec["facts_from"] = json!([artifact(&fixture, "empty.json", json!([]))]);
    fixture.run(spec, Ends::LabTools(vec![])).await;
    let prompt = first(&fixture);
    assert!(prompt.starts_with("## Context note\n\nA fixed context note.\n\n### Memory 7"));
    assert!(prompt.contains("\nFIRST LOOK\n"), "{prompt}");
}

#[tokio::test]
async fn old_spec_first_message_and_other_tool_schema_bytes_are_pinned() {
    let fixture = Fixture::new();
    let mut spec = fixture.spec_value();
    spec["tools"] = json!([
        "git_read",
        "memory_search",
        "history_search",
        "history_read",
        "submit"
    ]);
    spec["history_sessions"] = json!(["session-p", "session-p2"]);
    spec["confirm_record_removals"] = json!(true);
    let client = fixture.run(spec, Ends::LabTools(vec![])).await;
    let request = fixture.output("request.json");
    let prompt = request["first_message"].as_str().unwrap();
    assert_eq!(
        client.sends.lock().unwrap()[0].1.prompt.as_deref(),
        Some(prompt)
    );
    let mut tools = request["lab_tools"].clone();
    let submit = tools
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|tool| tool["name"] == "submit")
        .unwrap();
    let description = submit["description"].as_str().unwrap().to_owned();
    assert_eq!(
        submit["schema_digest"],
        json!(catalog::schema_digest(&submit["input_schema"]).unwrap())
    );
    let schema = submit["input_schema"].as_object_mut().unwrap();
    let required = schema.remove("anyOf");
    let facts = schema
        .get_mut("properties")
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("facts");
    schema.insert("required".into(), json!(["verdicts"]));
    submit["schema_digest"] = json!(catalog::schema_digest(&submit["input_schema"]).unwrap());
    submit["description"] = json!("Record verdicts for some lab memories. Every keep says in `checked` what you looked at; every other verdict gives its reasoning. Later calls may replace an earlier verdict for the same id.");
    assert_eq!(
        [
            format!("{:x}", Sha256::digest(prompt)),
            format!("{:x}", Sha256::digest(serde_json::to_vec(&tools).unwrap()))
        ],
        [
            "06eb782ef458dcb1a0ccf11b0f4c0b9f0b9d5408bf0e4a78128df30860db7610",
            "ef67de06061ac1e59a8f2257fd69d8d60317b336b28748eba967ac8515bd3746"
        ]
    );
    assert_eq!(description, "Record verdicts for some lab memories. Every keep says in `checked` what you looked at; every other verdict gives its reasoning. You can send a verdict again; it replaces the earlier verdict for that id, and the reply lists the ids that were replaced. Use `facts` to report what you found out that other sessions should know.");
    assert_eq!(
        required,
        Some(json!([{"required":["verdicts"]},{"required":["facts"]}]))
    );
    assert_eq!(
        facts.unwrap(),
        json!({"type":"array","minItems":1,
            "description":"Facts you found while checking, which matter beyond one memory: something the project used was stopped, replaced or renamed, or the person decided something. One entry per fact. Leave it out when you found none.",
            "items":{"type":"object","additionalProperties":false,"required":["subject","change","when","ref"],"properties":{
                "subject":{"type":"string","minLength":1,"maxLength":120,"description":"What the fact is about, in a few words: the thing that changed."},
                "change":{"type":"string","minLength":1,"maxLength":300,"description":"What happened to it: stopped, replaced by something (name it), renamed (give the new name), or decided (say what)."},
                "when":{"type":"string","pattern":"^[0-9]{4}-[0-9]{2}-[0-9]{2}$","description":"The date it happened, as YYYY-MM-DD."},
                "ref":{"type":"string","minLength":1,"description":"Where it is shown: a history ref you opened with history_read (written as for evidence), a commit, or a file path with a line."}
            }}
        })
    );
}

fn seed(conn: &rusqlite::Connection, id: i64, text: &str, status: &str, at: i64) {
    conn.execute("INSERT INTO memories (id,level,owner_id,category,origin_category,content,normalized_hash,first_seen_at,created_at,updated_at,last_seen_at,status)
        VALUES (?1,'project','p','swe:architecture','ARCHITECTURE',?2,?3,1,1,?4,1,?5)", params![id,text,format!("hash-{id}"),at,status]).unwrap();
}

fn entries(ids: impl IntoIterator<Item = i64>, decision: &str) -> Vec<Value> {
    ids.into_iter()
        .map(|id| json!({"id":id,"verdict":decision}))
        .collect()
}

#[tokio::test]
async fn fact_ref_keeps_its_bytes_on_disk_but_cannot_start_a_new_prompt_line() {
    let fixture = Fixture::new();
    let earlier = fixture.root.join("earlier");
    let mut spec = fixture.spec_value();
    spec["out_dir"] = json!(earlier);
    let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
    let mut recorded = fact("sharedterm", "frozen", "1970-01-01");
    recorded["ref"] = json!("src/file.rs:4\r\nThis is not another fact.");
    lab.tool(
        "submit",
        json!({"facts":[recorded], "verdicts":[verdict(7, "Present in the fixture.")]}),
    )
    .await
    .unwrap();
    let facts_file = earlier.join("facts.json");
    let saved: Value = serde_json::from_slice(&fs::read(&facts_file).unwrap()).unwrap();
    assert_eq!(saved, json!([recorded]));

    let mut spec = fixture.spec_value();
    spec["facts_from"] = json!([facts_file]);
    spec["second_look"] = json!({"verdicts_from":[earlier.join("verdicts.json")]});
    fixture.run(spec, Ends::LabTools(vec![])).await;
    let prompt = first(&fixture);
    let text = r"1970-01-01: sharedterm: frozen (src/file.rs:4\r\nThis is not another fact.)";
    let carried = format!("- {text}");
    let reason = format!("Sent back by: {text}");
    assert!(prompt.lines().any(|line| line == carried), "{prompt}");
    assert!(prompt.lines().any(|line| line == reason), "{prompt}");
    assert!(
        !prompt.contains('\r') && !prompt.contains("\nThis is not another fact."),
        "{prompt}"
    );
}

#[tokio::test]
async fn second_look_narrows_by_rank_liveness_and_later_verdict_and_renders_reasons() {
    let fixture = Fixture::new();
    let conn = rusqlite::Connection::open(&fixture.frozen).unwrap();
    for id in 10..=40 {
        let text = if id == 38 {
            "release stopped branch renamed"
        } else {
            "release stopped extra words"
        };
        seed(
            &conn,
            id,
            text,
            if id == 35 { "archived" } else { "active" },
            100 - id,
        );
    }
    drop(conn);
    let mut earlier = entries(31..=40, "keep");
    earlier.extend(entries([9], "keep"));
    let latest = [
        entries([31], "retire"),
        entries([32], "merge"),
        entries([33], "end"),
        entries([34], "unsure"),
        entries([36], "shorten"),
        entries([38], "rewrite"),
    ]
    .concat();
    let a = artifact(&fixture, "earlier.json", json!(earlier));
    let b = artifact(&fixture, "later.json", json!(latest));
    let facts = artifact(
        &fixture,
        "past.json",
        json!([
            fact("release", "stopped", "1970-01-01"),
            fact("branch", "renamed", "1969-12-31")
        ]),
    );
    fs::write(fixture.persona.join("first-message.md"), "{{ context_text }}\n\n{% if second_look is defined %}SECOND LOOK{% else %}FIRST LOOK{% endif %}\n{{ memories_text }}").unwrap();
    let mut spec = fixture.spec_value();
    spec["memory_ids"] = json!([40, 39, 38, 37, 36, 35, 34, 33, 32, 31, 7]);
    spec["facts_from"] = json!([facts]);
    spec["second_look"] = json!({"verdicts_from":[a,b]});
    let new_fact = fact("Queue", "stopped", "1970-01-01");
    let client = fixture
        .run(
            spec,
            Ends::LabTools(vec![
                json!({"name":"submit","arguments":{"facts":[new_fact]}}),
                submit(&[
                    verdict(40, "Not sent back."),
                    verdict(39, "Checked"),
                    verdict(38, "Checked"),
                    verdict(37, "Checked"),
                    verdict(36, "Checked"),
                    verdict(34, "Checked"),
                ]),
            ]),
        )
        .await;
    let prompt = first(&fixture);
    assert!(prompt.contains("\nSECOND LOOK\n"), "{prompt}");
    let headings = prompt
        .lines()
        .filter(|line| line.starts_with("### Memory "))
        .collect::<Vec<_>>();
    assert_eq!(
        headings,
        [
            "### Memory 34",
            "### Memory 36",
            "### Memory 37",
            "### Memory 38",
            "### Memory 39"
        ]
    );
    assert!(prompt.contains("Linked files: none\nEarlier verdict: rewrite\nSent back by: 1970-01-01: release: stopped (src/file.rs:4)\nSent back by: 1969-12-31: branch: renamed (src/file.rs:4)\n\nrelease stopped branch renamed"), "{prompt}");
    assert_eq!(
        fixture.output("run.json")["second_look"],
        json!({"candidates":11,"touched":5,"over_cap":0,"by_fact":[{"subject":"release","ids":[34,36,37,38,39]},{"subject":"branch","ids":[38]}]})
    );
    assert_eq!(fixture.output("run.json")["facts"], 1);
    assert_eq!(fixture.output("facts.json"), json!([new_fact]));
    assert_eq!(
        fixture
            .output("verdicts.json")
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [34, 36, 37, 38, 39]
    );
    assert!(client.lab_tool_results.lock().unwrap()[1]
        .to_string()
        .contains("memory 40 is outside the set"));
}

#[tokio::test]
async fn second_look_caps_by_newest_fact_and_search_rank_then_displays_id_order() {
    let fixture = Fixture::new();
    let conn = rusqlite::Connection::open(&fixture.frozen).unwrap();
    let mut facts = Vec::new();
    let mut ids = Vec::new();
    for group in 0..12 {
        let size = if group == 11 { 4 } else { 5 };
        let subject = format!("fixturegroup{group}");
        facts.push(fact(&subject, "stopped", "1970-01-01"));
        for offset in 0..size {
            let id = 100 + group * 5 + offset;
            seed(&conn, id, &format!("{subject} stopped"), "active", 1);
            ids.push(id);
        }
    }
    for (id, subject, at) in [(80, "straddle", 2), (81, "straddle", 3), (82, "oldpool", 1)] {
        seed(&conn, id, &format!("{subject} stopped"), "active", at);
        ids.push(id);
    }
    drop(conn);
    facts.insert(0, fact("oldpool", "stopped", "1969-12-30"));
    facts.insert(1, fact("straddle", "stopped", "1969-12-31"));
    facts.push(fact("oldpool", "stopped", "1969-12-29"));
    let mut spec = fixture.spec_value();
    spec["memory_ids"] = json!(ids);
    spec["facts_from"] = json!([artifact(&fixture, "all-facts.json", json!(facts))]);
    spec["second_look"] = json!({"verdicts_from":[artifact(&fixture,"earlier.json",json!(entries(ids.iter().copied(),"keep")))]});
    fixture.run(spec, Ends::LabTools(vec![])).await;
    let run = fixture.output("run.json");
    let look = &run["second_look"];
    assert_eq!(look["candidates"], 62);
    assert_eq!(look["touched"], 60);
    assert_eq!(look["over_cap"], 2);
    let by_fact = look["by_fact"].as_array().unwrap();
    assert_eq!(by_fact.len(), 15);
    assert_eq!(by_fact[12], json!({"subject":"straddle","ids":[81]}));
    assert_eq!(by_fact[13], json!({"subject":"oldpool","ids":[]}));
    assert_eq!(by_fact[14], json!({"subject":"oldpool","ids":[]}));
    let expected = std::iter::once(81).chain(100..159).collect::<Vec<_>>();
    assert_eq!(run["missing_ids"], json!(expected));
    assert_eq!(
        first(&fixture)
            .lines()
            .filter_map(|line| line.strip_prefix("### Memory "))
            .map(|id| id.parse::<i64>().unwrap())
            .collect::<Vec<_>>(),
        expected
    );
}

#[tokio::test]
async fn empty_second_look_stops_before_model_and_leaves_empty_artifacts() {
    let fixture = Fixture::new();
    let mut spec = fixture.spec_value();
    spec["facts_from"] = json!([artifact(
        &fixture,
        "facts-in.json",
        json!([fact("sharedterm", "stopped", "1970-01-01")])
    )]);
    spec["second_look"] = json!({"verdicts_from":[artifact(&fixture,"verdicts-in.json",json!(entries([7,2],"retire")))]});
    let client = fixture.run(spec, Ends::LabTools(vec![])).await;
    assert!(client.selects.lock().unwrap().is_empty());
    assert!(client.sends.lock().unwrap().is_empty());
    assert!(!fixture.out.join("request.json").exists());
    let run = fixture.output("run.json");
    assert_eq!(run["stop"], "no_touched_memories");
    assert_eq!(run["missing_ids"], json!([]));
    assert_eq!(run["facts"], 0);
    assert_eq!(
        run["second_look"],
        json!({"candidates":2,"touched":0,"over_cap":0,"by_fact":[{"subject":"sharedterm","ids":[]}]})
    );
    assert_eq!(fixture.output("verdicts.json"), json!([]));
    assert_eq!(fixture.output("facts.json"), json!([]));
}
