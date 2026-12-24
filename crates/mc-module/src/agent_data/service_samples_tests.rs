//! Service-only examples for states that do not require a daemon.

use super::*;

use crate::agent_data::sample_files as files;

async fn capture(
    samples: &mut files::Samples,
    service: &Service,
    host: &Stand,
    name: &str,
    op: &str,
    params: Value,
) -> Value {
    let name = format!("service-{name}");
    let method = format!("agent_data.{op}");
    let body = samples.request(&name, &method, params);
    match service
        .handle(host, ENTORHINAL, &serde_json::to_vec(&body).unwrap())
        .await
    {
        Ok(bytes) => {
            let value = serde_json::from_slice(&bytes).unwrap();
            samples.reply(&name, op, &value);
            value
        }
        Err(error) => {
            let value = serde_json::to_value(error).unwrap();
            samples.refusal(&name, &value);
            value
        }
    }
}

#[tokio::test]
async fn agent_data_samples_v1_service() {
    let mut samples = files::Samples::default();
    let (_directory, host) = Stand::with_store();
    let service = Service::new(true);
    // The v3 files record the 0.4.0 wire. This build's describe differs from
    // that reply only by `formats`, which mc-agent-data-archive-v1.2 records.
    let body = samples.request(
        "service-describe-runner",
        contract::ops::DESCRIBE,
        json!({}),
    );
    let mut reply: Value = serde_json::from_slice(
        &service
            .handle(&host, ENTORHINAL, &serde_json::to_vec(&body).unwrap())
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(reply.as_object_mut().unwrap().remove("formats").is_some());
    samples.reply("service-describe-runner", "describe", &reply);
    host.historian.lock().unwrap().insert(pi("sample-head"));
    host.bind(
        "pi-session",
        "sample-head",
        Some("thalamus-harness"),
        "pi",
        "sample-head",
    );
    capture(
        &mut samples,
        &service,
        &host,
        "busy-historian",
        "busy",
        busy_request(&["sample-head"]),
    )
    .await;
    host.historian.lock().unwrap().clear();
    *host.probe.lock().unwrap() = Probe::Answered {
        view_unconfirmed: true,
    };
    capture(
        &mut samples,
        &service,
        &host,
        "busy-view",
        "busy",
        busy_request(&["sample-head"]),
    )
    .await;
    *host.probe.lock().unwrap() = Probe::NoAnswer;
    capture(
        &mut samples,
        &service,
        &host,
        "busy-unknown",
        "busy",
        busy_request(&["sample-head"]),
    )
    .await;
    for step in Step::ALL {
        seed(&host.journal, CUT, step, &["sample-head"]);
        capture(
            &mut samples,
            &service,
            &host,
            &format!("status-{}", step.as_str()),
            "status",
            cut_params(CUT, &["sample-head"]),
        )
        .await;
    }
    capture(
        &mut samples,
        &Service::new(false),
        &host,
        "moves-off-defensive",
        "describe",
        json!({}),
    )
    .await;
    let body = samples.request(
        "service-caller-forbidden",
        contract::ops::DESCRIBE,
        json!({}),
    );
    let error = service
        .handle(&host, "reserved:broca", &serde_json::to_vec(&body).unwrap())
        .await
        .unwrap_err();
    samples.refusal(
        "service-caller-forbidden",
        &serde_json::to_value(error).unwrap(),
    );
    let error = service
        .handle(
            &host,
            ENTORHINAL,
            br#"{"method":"agent_data.describe","params":{},"extra":true}"#,
        )
        .await
        .unwrap_err();
    samples.refusal(
        "service-invalid-request",
        &serde_json::to_value(error).unwrap(),
    );
    capture(
        &mut samples,
        &service,
        &host,
        "unknown-ref",
        "busy",
        busy_request(&["missing"]),
    )
    .await;
    capture(
        &mut samples,
        &service,
        &host,
        "cut-unknown",
        "export",
        cut_params(OTHER_CUT, &["sample-head"]),
    )
    .await;
    capture(
        &mut samples,
        &service,
        &host,
        "abort",
        "abort",
        cut_params(OTHER_CUT, &["sample-head"]),
    )
    .await;
    capture(
        &mut samples,
        &service,
        &host,
        "id-reused",
        "abort",
        cut_params(OTHER_CUT, &["other-head"]),
    )
    .await;
    samples.finish("service-");
}

/// `describe` with `formats`, for `mc-agent-data-archive-v1.2`: the main
/// sample with both runner owners ready, which declares every ref kind the
/// archive and restore samples name, and the Broca-only reply beside it.
#[tokio::test]
async fn agent_data_archive_samples_v1_describe() {
    let mut samples = files::Samples::default();
    let (_directory, host) = Stand::with_store();
    let service = Service::new(true);
    let ours = participant("magic-context");
    for (name, catalog, kinds) in [
        (
            "describe-formats",
            vec![
                participant("broca"),
                participant("thalamus-harness"),
                ours.clone(),
            ],
            json!([
                "broca-session",
                "opencode2-session",
                "pi-session",
                "claude-code-session",
                "antigravity-session"
            ]),
        ),
        (
            "describe-formats-broca-only",
            vec![participant("broca"), ours.clone()],
            json!(["broca-session"]),
        ),
    ] {
        *host.catalog.lock().unwrap() = Ok(catalog);
        let reply = capture(&mut samples, &service, &host, name, "describe", json!({})).await;
        assert_eq!(reply["ref_kinds"], kinds, "{name}");
    }
    samples.finish_in(
        "testdata/mc-agent-data-archive-v1.2",
        &["service-"],
        &["service-", "archive-", "restore-"],
    );
}

/// The archive set is one setup: every ref kind a request of the set names
/// is one the main describe sample declares and gives a written format, so
/// the set never shows a computer moving data of a kind it did not
/// advertise.
#[test]
fn agent_data_archive_samples_v1_request_ref_kinds_are_declared() {
    fn collect(value: &Value, kinds: &mut Vec<String>) {
        match value {
            Value::Object(members) => {
                for (key, member) in members {
                    match (key.as_str(), member) {
                        ("ref_kind", Value::String(kind)) => kinds.push(kind.clone()),
                        _ => collect(member, kinds),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| collect(item, kinds)),
            _ => {}
        }
    }
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/mc-agent-data-archive-v1.2");
    let read = |name: &str| -> Value {
        serde_json::from_slice(&std::fs::read(dir.join(name)).unwrap()).unwrap()
    };
    let describe = read("service-describe-formats-reply.json");
    let declared = describe["ref_kinds"].as_array().unwrap();
    let writes = describe["formats"]["writes"].as_object().unwrap();
    let mut named = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if !name.ends_with("-request.json") {
            continue;
        }
        let mut kinds = Vec::new();
        collect(&read(&name)["params"], &mut kinds);
        for kind in kinds {
            assert!(
                declared.contains(&json!(kind)),
                "{name} names ref kind {kind}, which the describe sample does not declare"
            );
            assert!(
                writes.contains_key(&kind),
                "{name} names ref kind {kind}, for which the describe sample writes no format"
            );
            named.push(kind);
        }
    }
    // A set whose requests named no kind would pass the loop above without
    // checking anything.
    assert!(named.iter().any(|kind| kind == "pi-session"), "{named:?}");
}
