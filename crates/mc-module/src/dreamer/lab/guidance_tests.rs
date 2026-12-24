use super::*;
use cortexkit_role_tool_provider::catalog::{system_text_digest, SystemTextAnswer};

const GUIDANCE: &str = "  Use `read` for a file.\n\nUse `aft_search` to find café.  \n";

fn scripted_reader(client: &mut Client, names: Option<&[&str]>) {
    available_sidekick(client);
    client.lab_guidance_missing = names.is_none();
    let mut catalog = sidekick_catalog(&[], &["read", "aft_search"]);
    catalog.tools[0].capabilities = vec!["code.read/v1".into()];
    if let Some(names) = names {
        catalog.system_text = Some(
            SystemTextAnswer::new(system_text_digest(GUIDANCE), "a".repeat(64))
                .with_text(GUIDANCE)
                .with_tool_names(names.iter().copied())
                .with_composition_digest("b".repeat(64)),
        );
    }
    client
        .lab_catalogs
        .as_mut()
        .unwrap()
        .insert(("aft", Some("reader")), Ok(catalog));
}

#[tokio::test]
async fn lab_uses_provider_guidance_verbatim_and_records_digests() {
    let fixture = Fixture::new();
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["reader", "sidekick"]);
    let fact =
        "[AFT]{{ tool_guidance.aft }}[/AFT][prefrontal]{{ tool_guidance.prefrontal }}[/prefrontal]";
    fs::write(
        fixture.persona.join("PERSONA.md"),
        format!("{SYSTEM}\n{fact}"),
    )
    .unwrap();
    fs::write(
        fixture.persona.join("first-message.md"),
        format!("{MESSAGE}\n{fact}"),
    )
    .unwrap();
    let client = fixture
        .run_with(spec, Ends::LabTools(vec![]), |client| {
            scripted_reader(client, Some(&["read", "aft_search"]));
        })
        .await;
    let run = fixture.output("run.json");
    assert_eq!(run["stop"], "model_finished", "{run}");
    let request = fixture.output("request.json");
    for field in ["first_message", "system_text"] {
        assert!(
            request[field].as_str().unwrap().contains(&format!(
                "[AFT]{GUIDANCE}[/AFT][prefrontal]Reader guidance from the fixture.[/prefrontal]"
            )),
            "{request}"
        );
    }
    assert_eq!(
        request["tool_guidance_digests"],
        json!({"aft":{
            "item_digest":system_text_digest(GUIDANCE),"preflight_digest":"a".repeat(64),"composition_digest":"b".repeat(64)
        },"prefrontal":{
            "item_digest":system_text_digest("Reader guidance from the fixture."),"preflight_digest":"a".repeat(64),"composition_digest":null
        }})
    );
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert_eq!(
        *client.lab_guidance_requests.lock().unwrap(),
        [
            ("aft".into(), "reader".into()),
            ("prefrontal".into(), "sidekick".into())
        ]
    );
    assert_eq!(
        sends[0].1.plan.as_ref().unwrap()["system_text_items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

/// Each provider's guidance must reach the model, in either text; a slot that
/// is missing or that a condition leaves out refuses the run before its send.
#[tokio::test]
async fn lab_refuses_a_persona_that_leaves_out_an_offered_providers_guidance() {
    const AFT: &str = "{{ tool_guidance.aft }}";
    const SIDEKICK: &str = "{{ tool_guidance.prefrontal }}";
    let hidden = format!("{{% if tools.git_read %}}{SIDEKICK}{{% endif %}}");
    for (system, first, missing) in [
        (AFT, SIDEKICK, &[][..]),
        ("", AFT, &[SIDEKICK]),
        (SIDEKICK, "", &[AFT]),
        (AFT, hidden.as_str(), &[SIDEKICK]),
        ("", "", &[AFT, SIDEKICK]),
    ] {
        let fixture = Fixture::new();
        let mut spec = fixture.spec_value();
        spec["tools"] = json!(["reader", "sidekick"]);
        for (file, slots) in [("PERSONA.md", system), ("first-message.md", first)] {
            let template = if file == "PERSONA.md" {
                SYSTEM
            } else {
                MESSAGE
            };
            let template = template.replace(AFT, "").replace(SIDEKICK, "");
            fs::write(fixture.persona.join(file), format!("{template}\n{slots}")).unwrap();
        }
        let client = fixture
            .run_with(spec, Ends::LabTools(vec![]), |client| {
                scripted_reader(client, Some(&["read", "aft_search"]));
            })
            .await;
        let run = fixture.output("run.json");
        let sends = client.sends.lock().unwrap().len();
        if missing.is_empty() {
            assert_eq!(
                (&run["stop"], sends),
                (&json!("model_finished"), 1),
                "{run}"
            );
            continue;
        }
        assert_eq!((&run["stop"], sends), (&json!("refusal"), 0), "{run}");
        let error = run["error"].as_str().unwrap();
        for slot in [AFT, SIDEKICK] {
            assert_eq!(error.contains(slot), missing.contains(&slot), "{run}");
        }
    }
}

#[tokio::test]
async fn lab_refuses_missing_or_mismatched_reader_guidance_before_send() {
    for (names, expected) in [
        (
            None,
            "aft reader catalog did not return system_text.text guidance",
        ),
        (
            Some(&["read", "shell"][..]),
            "missing: [\"aft_search\"]; unexpected: [\"shell\"]",
        ),
    ] {
        let fixture = Fixture::new();
        let mut spec = fixture.spec_value();
        spec["tools"] = json!(["reader"]);
        let client = fixture
            .run_with(spec, Ends::LabTools(vec![]), |client| {
                scripted_reader(client, names);
            })
            .await;
        let run = fixture.output("run.json");
        assert_eq!(run["stop"], "refusal", "{run}");
        assert!(run["error"].as_str().unwrap().contains(expected), "{run}");
        assert!(client.sends.lock().unwrap().is_empty());
    }
}
