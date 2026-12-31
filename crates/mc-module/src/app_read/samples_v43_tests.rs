//! The tagged sample set `mc-app-read-samples-v43`: the v42 set with the
//! titles and descriptions that nightly tasks have in Settings. No member is
//! added, removed or moved.
//!
//! Regenerate deliberately from the workspace root:
//! `MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib
//! app_read::samples_v43_tests::samples_v43 -- --exact`.

use super::fixture_tests::{Fixture, T};
use super::*;

/// `status` without the words of its tasks: what must not change.
fn without_words(status: &Value) -> Value {
    let mut status = status.clone();
    for task in status["tasks"].as_array_mut().unwrap() {
        let task = task.as_object_mut().unwrap();
        task.remove("title");
        task.remove("description");
    }
    status
}

#[test]
fn samples_v43() {
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = super::tests::tagged_json_samples(&testdata.join("mc-app-read-samples-v42"));
    let fixture = Fixture::new();
    let mut replica = fixture.replica();
    let mut changed = Vec::new();
    for (name, bytes) in &mut samples {
        let mut sample: Value = serde_json::from_slice(bytes).unwrap();
        // Only a task with a title has words that can change.
        let named = sample["request"]["method"] == "dreamer.status"
            && sample["response"]["result"]["tasks"]
                .as_array()
                .is_some_and(|tasks| tasks.iter().any(|task| task.get("title").is_some()));
        if !named {
            continue;
        }
        let mut result = replica
            .read("dreamer.status", &sample["request"]["params"])
            .unwrap();
        result["as_of_ms"] = json!(T);
        let before = &sample["response"]["result"];
        assert_eq!(without_words(&result), without_words(before), "{name}");
        sample["response"]["result"] = result;
        let new = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
        if new != *bytes {
            *bytes = new;
            changed.push(name.clone());
        }
    }
    assert_eq!(changed, ["dreamer-status.json"]);
    super::tests::check_tagged_samples(&testdata, "v43", samples);
}
