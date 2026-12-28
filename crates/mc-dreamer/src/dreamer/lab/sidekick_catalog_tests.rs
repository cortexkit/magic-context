use super::*;
use sha2::{Digest, Sha256};

const SAMPLES: &str = concat!(
    env!("MC_MODULE_MANIFEST_DIR"),
    "/testdata/module-sidekick-catalog-v2"
);
const CATALOG_DIGEST: &str = "52b9a7c836bbe534f5d21b11f49b931bf59fbabf569cc5c1bf97f129207076be";

fn sample(name: &str) -> Vec<u8> {
    fs::read(Path::new(SAMPLES).join(name)).unwrap()
}

fn recorded_sidekick_reply() -> Value {
    serde_json::from_slice(&sample("catalog-reply.json")).unwrap()
}

#[test]
fn module_sidekick_catalog_checksums() {
    let sums = String::from_utf8(sample("SHA256SUMS")).unwrap();
    let mut listed = BTreeSet::from(["SHA256SUMS".to_owned()]);
    for line in sums.lines() {
        let (sha, name) = line.split_once("  ").unwrap();
        assert!(
            listed.insert(name.to_owned()),
            "duplicate checksum for {name}"
        );
        assert_eq!(format!("{:x}", Sha256::digest(sample(name))), sha, "{name}");
    }
    let files = fs::read_dir(SAMPLES)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(listed, files);
}

pub fn module_sidekick_catalog_decodes_both_recorded_replies(
    decode: fn(&[u8]) -> Result<CatalogAnswer, crate::client::ClientError>,
) {
    for name in [
        "catalog-reply.json",
        "catalog-without-default-root-reply.json",
    ] {
        let bytes = sample(name);
        let wire: Value = serde_json::from_slice(&bytes).unwrap();
        let catalog = decode(&bytes).unwrap();
        assert_eq!(catalog.tools.len(), 1, "{name}");
        assert_eq!(catalog.tools[0].name, "sidekick", "{name}");
        let guidance = catalog.system_text.unwrap();
        assert_eq!(
            guidance.text.as_deref(),
            wire["system_text"]["text"].as_str(),
            "{name}"
        );
        assert_eq!(guidance.tool_names.unwrap(), ["sidekick"], "{name}");
        assert_eq!(
            guidance.item_digest,
            catalog::system_text_digest(guidance.text.as_deref().unwrap()),
            "{name}"
        );
        assert!(!guidance.preflight_digest.is_empty(), "{name}");
        assert_eq!(catalog.catalog_digest, CATALOG_DIGEST, "{name}");
    }
}

fn scripted_sidekick(client: &mut Client, answer: Value) {
    available_sidekick(client);
    client.lab_sidekick_answer = Some(Ok(serde_json::to_vec(&answer).unwrap()));
}

fn sidekick_spec(fixture: &Fixture) -> Value {
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["sidekick"]);
    spec
}

pub async fn sidekick_lab_sends_verbatim_guidance_and_records_catalog_facts(
    install: fn(&mut Client),
) {
    let fixture = Fixture::new().with_transport(install);
    fs::write(
        fixture.persona.join("first-message.md"),
        "Before guidance\n\n{{ tool_guidance.prefrontal }}\n\nAfter guidance\n",
    )
    .unwrap();
    let answer = recorded_sidekick_reply();
    let text = answer["system_text"]["text"].as_str().unwrap();
    let client = fixture
        .run_with(sidekick_spec(&fixture), Ends::LabTools(vec![]), |client| {
            available_sidekick(client);
            client.lab_sidekick_answer = Some(Ok(sample("catalog-reply.json")));
        })
        .await;
    let expected = format!(
        "Before guidance\n\n{text}\n\nAfter guidance\n\nHistory session labels:\ns1: mock\ns2: mock"
    );
    assert_eq!(
        fixture.output("request.json")["first_message"]
            .as_str()
            .unwrap(),
        expected
    );
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].1.prompt.as_deref(), Some(expected.as_str()));
    let run = fixture.output("run.json");
    assert_eq!(run["sidekick_catalog_digest"], CATALOG_DIGEST);
    assert_eq!(run["sidekick_guidance_bytes"], text.len());
}

async fn assert_guidance_refusal(install: fn(&mut Client), answer: Value, expected: &str) {
    let fixture = Fixture::new().with_transport(install);
    let client = fixture
        .run_with(sidekick_spec(&fixture), Ends::LabTools(vec![]), |client| {
            scripted_sidekick(client, answer);
        })
        .await;
    let run = fixture.output("run.json");
    assert_eq!(run["stop"], "refusal", "{run}");
    assert!(run["error"].as_str().unwrap().contains(expected), "{run}");
    assert!(client.sends.lock().unwrap().is_empty());
}

pub async fn sidekick_lab_refuses_missing_system_text(install: fn(&mut Client)) {
    let mut answer = recorded_sidekick_reply();
    answer.as_object_mut().unwrap().remove("system_text");
    assert_guidance_refusal(install, answer, "did not return system_text guidance").await;
}

pub async fn sidekick_lab_refuses_empty_guidance_text(install: fn(&mut Client)) {
    let mut answer = recorded_sidekick_reply();
    answer["system_text"]["text"] = json!("");
    answer["system_text"]["item_digest"] = json!(catalog::system_text_digest(""));
    assert_guidance_refusal(install, answer, "system_text.text guidance is empty").await;
}

pub async fn sidekick_lab_refuses_nonmatching_guidance_names(install: fn(&mut Client)) {
    for names in [json!(["read"]), json!(["sidekick", "sidekick"])] {
        let mut answer = recorded_sidekick_reply();
        answer["system_text"]["tool_names"] = names;
        assert_guidance_refusal(
            install,
            answer,
            "system_text.tool_names differs from the served tool",
        )
        .await;
    }
}

pub async fn sidekick_lab_refuses_mismatching_item_digest(install: fn(&mut Client)) {
    let mut answer = recorded_sidekick_reply();
    answer["system_text"]["item_digest"] = json!("0".repeat(64));
    assert_guidance_refusal(
        install,
        answer,
        "system_text.item_digest does not match its text",
    )
    .await;
}

pub async fn sidekick_lab_refuses_a_reply_missing_item_digest(install: fn(&mut Client)) {
    let mut answer = recorded_sidekick_reply();
    answer["system_text"]
        .as_object_mut()
        .unwrap()
        .remove("item_digest");
    assert_guidance_refusal(install, answer, "missing field `item_digest`").await;
}

pub async fn sidekick_lab_refuses_every_recorded_default_root_error_verbatim(
    install: fn(&mut Client),
    decode_refusal: fn(&[u8]) -> crate::client::ClientError,
) {
    for name in [
        "catalog-refusal-no-project.json",
        "catalog-refusal-outside-project.json",
        "catalog-refusal-relative-root.json",
        "catalog-refusal-wrong-preset.json",
    ] {
        let bytes = sample(name);
        let wire: Value = serde_json::from_slice(&bytes).unwrap();
        let fixture = Fixture::new().with_transport(install);
        let client = fixture
            .run_with(sidekick_spec(&fixture), Ends::LabTools(vec![]), |client| {
                available_sidekick(client);
                client.lab_sidekick_answer = Some(Err(decode_refusal(&bytes)));
            })
            .await;
        let run = fixture.output("run.json");
        assert_eq!(run["stop"], "refusal", "{name}: {run}");
        assert_eq!(run["error"], wire["message"], "{name}");
        assert!(client.sends.lock().unwrap().is_empty(), "{name}");
        assert_eq!(
            *client.asked.lock().unwrap(),
            [
                ("prefrontal".into(), None),
                ("prefrontal".into(), Some("sidekick".into())),
            ],
            "{name}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sidekick_lab_default_root_uses_the_resolved_session_binding() {
    let fixture = Fixture::new();
    // The lab refuses a checkout that is itself a symlink, but accepts a
    // checkout reached through a symlink to its parent directory.
    let alias = fixture._temp.path().join("alias");
    std::os::unix::fs::symlink(&fixture.root, &alias).unwrap();
    let mut spec = sidekick_spec(&fixture);
    spec["checkouts"]["0.50"] = json!(alias.join("0.50"));
    let client = fixture
        .run_with(spec, Ends::LabTools(vec![]), available_sidekick)
        .await;
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    let (child, sent) = &sends[0];
    assert_eq!(child.project_root.as_deref(), fixture.checkout.to_str());
    assert_eq!(
        sent.plan.as_ref().unwrap()["tool_items"][0]["params"]["default_root"],
        json!(child.project_root)
    );
    assert_eq!(
        client.lab_sidekick_requests.lock().unwrap()[0].params["default_root"],
        json!(child.project_root)
    );
}

async fn assert_catalog_request(multiple: bool) {
    let fixture = Fixture::new();
    let mut spec = sidekick_spec(&fixture);
    let expected: Value = if multiple {
        let second = fixture.root.join("second");
        fs::create_dir(&second).unwrap();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .current_dir(&second)
            .status()
            .unwrap()
            .success());
        spec["checkouts"]["second"] = json!(second);
        serde_json::from_slice(&sample("catalog-without-default-root-request.json")).unwrap()
    } else {
        let mut expected: Value = serde_json::from_slice(&sample("catalog-request.json")).unwrap();
        expected["arguments"]["params"]["default_root"] = json!(fixture.checkout);
        expected
    };
    let client = fixture
        .run_with(spec, Ends::LabTools(vec![]), available_sidekick)
        .await;
    let requests = client.lab_sidekick_requests.lock().unwrap();
    let [request] = requests.as_slice() else {
        panic!("expected one paired Sidekick request, got {requests:?}");
    };
    assert_eq!(
        json!({"name":"tool.catalog", "arguments":request}),
        expected
    );
    assert_eq!(
        *client.asked.lock().unwrap(),
        [
            ("prefrontal".into(), None),
            ("prefrontal".into(), Some("sidekick".into()))
        ]
    );
    let sends = client.sends.lock().unwrap();
    let (_, sent) = &sends[0];
    assert_eq!(
        sent.plan.as_ref().unwrap()["tool_items"][0]["params"],
        json!(request.params)
    );
}

#[tokio::test]
async fn sidekick_lab_one_checkout_matches_catalog_request_and_plan_params() {
    assert_catalog_request(false).await;
}

#[tokio::test]
async fn sidekick_lab_two_checkouts_match_catalog_request_and_plan_params() {
    assert_catalog_request(true).await;
}
