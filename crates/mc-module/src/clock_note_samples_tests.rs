use crate::clock_note::*;
use cortexkit_role_llm_runner::delivery_order::{render, template_digest};
use serde_json::{json, Value};
/// The sample set `mc-clock-note-samples-v1`: the `session.send` that
/// carries a clock note, for a runner that takes `turn_system` and for one
/// that doesn't, and ck-mc's `role.describe` reply with the clock template in
/// its `reminder_templates`. Regenerate deliberately from the workspace
/// root: `MC_REGENERATE_CLOCK_NOTE_SAMPLES=1 cargo test --locked -p
/// mc-module --lib clock_note::tests::samples_v1 -- --exact`. Set the
/// variable to an output directory instead of `1` for a read-only checkout.
#[test]
fn samples_v1() {
    use cortexkit_role_llm_runner::delivery_order::DeliveryOrder;
    use cortexkit_role_llm_runner::send::SendRequest;
    use sha2::Digest;

    let pretty = |value: &Value| format!("{}\n", serde_json::to_string_pretty(value).unwrap());
    // 2026-11-18T22:52:00Z, the time in the llm-runner contract's datetime-slot
    // sample (cortexkit-role-llm-runner 0.8.62).
    let now_ms = 1_795_042_320_000;
    let send = |name: &str, turn_system: bool| {
        let request = SendRequest::template(
            "mc.clock_note:counter:7",
            &DeliveryOrder::new(delivery(turn_system))
                .with_dedupe_key(KIND)
                .with_expires_at_ms(now_ms + DEFAULT_INTERVAL_MS)
                .with_template(note(now_ms)),
        );
        let body = cortexkit_role_compaction::wire::encode(
            cortexkit_role_llm_runner::ops::SESSION_SEND,
            &request,
        );
        let wire: Value = serde_json::from_slice(&body).unwrap();
        let rendered = render(
            &crate::nudges::templates(),
            request
                .delivery_order()
                .unwrap()
                .unwrap()
                .template
                .as_ref()
                .unwrap(),
            |_| None,
        )
        .unwrap();
        assert_eq!(rendered, "Now: Wed 18 Nov 22:52Z");
        pretty(&json!({"name": name, "request": wire, "rendered": rendered}))
    };
    let mut describe: Value =
        serde_json::from_slice(&crate::catalog::role_describe_bytes().unwrap()).unwrap();
    // The build's own version line changes with every build.
    describe["implementation_version"] = json!("ck-mc (normalized)");
    let listed = describe["reminder_templates"]["templates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == TEMPLATE)
        .cloned()
        .expect("the catalog lists the clock template");
    assert_eq!(
        listed,
        json!({
            "id": TEMPLATE,
            "digest": template_digest(&template()),
            "delivery": ["turn_system", "tool_result"],
        })
    );
    assert!(describe["reminder_templates"]["sender"]["templates"]
        .as_array()
        .unwrap()
        .contains(&serde_json::to_value(template()).unwrap()));
    let samples = std::collections::BTreeMap::from([
        (
            "session-send-turn-system.json",
            send("session-send-turn-system", true),
        ),
        (
            "session-send-tool-result.json",
            send("session-send-tool-result", false),
        ),
        ("role-describe.json", pretty(&describe)),
    ]);

    let mut root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-clock-note-samples-v1");
    let output = std::env::var_os("MC_REGENERATE_CLOCK_NOTE_SAMPLES");
    let regenerate = output.is_some();
    if let Some(output) = output.filter(|value| value != "1") {
        root = output.into();
    }
    if regenerate {
        std::fs::create_dir_all(&root).unwrap();
    }
    let mut sums = String::new();
    for (name, text) in &samples {
        sums.push_str(&format!("{:x}  {name}\n", sha2::Sha256::digest(text)));
        if regenerate {
            std::fs::write(root.join(name), text).unwrap();
        }
        assert_eq!(
            &std::fs::read_to_string(root.join(name))
                .unwrap_or_else(|_| panic!("missing sample {name}")),
            text,
            "stale {name}"
        );
    }
    if regenerate {
        std::fs::write(root.join("SHA256SUMS"), &sums).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(root.join("SHA256SUMS")).unwrap(),
        sums,
        "stale sample checksums"
    );
    for entry in std::fs::read_dir(&root).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(
            name == "README.md" || name == "SHA256SUMS" || samples.contains_key(name.as_str()),
            "unexpected file {name}"
        );
    }
}
