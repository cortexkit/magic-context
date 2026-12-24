//! The sample set `mc-context-states-calls-v1`: the `context.states` answer
//! for a reply that made three calls at once.

use super::fixture_tests::{Fixture, T};
use super::*;
use cortexkit_role_compaction::read::{Role, SessionRef};

#[test]
fn every_call_of_a_reply_is_one_item_on_that_reply() {
    let mut samples = std::collections::BTreeMap::new();
    for (name, session, calls, results) in [
        (
            "states-calls-model-runner",
            SessionRef::new("broca", "broca", "s-calls"),
            ["1", "2", "3"],
            &[
                ("result-1", Role::Assistant),
                ("result-2", Role::Assistant),
                ("result-3", Role::Assistant),
            ][..],
        ),
        (
            "states-calls-claude-code",
            SessionRef::new("thalamus-harness", "claude-code", "s-calls"),
            ["toolu_01A", "toolu_01B", "toolu_01C"],
            &[("results", Role::User)][..],
        ),
    ] {
        let mut replica = Fixture::new().replica();
        replica.update(crate::session::Session::app_sample_calls(
            session.clone(),
            calls,
            results,
        ));
        let ids: Vec<&str> = std::iter::once("calls")
            .chain(results.iter().map(|(mid, _)| *mid))
            .collect();
        let params = json!({"session": session, "message_ids": ids});
        let mut result = replica.read("context.states", &params).unwrap();
        result["as_of_ms"] = json!(T);

        let rows = result["messages"].as_array().unwrap();
        let items: Vec<_> = rows[0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["part_ref"]["part_key"].as_str().unwrap(),
                    item["tokens"].as_u64().unwrap(),
                    item.get("call_tokens").and_then(Value::as_u64),
                    item["state"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            items,
            [
                ("0", 7, None, "live"),
                (calls[0], 1500, Some(10), "live"),
                (calls[1], 900, Some(11), "stamped"),
                (calls[2], 200, Some(8), "live"),
            ],
            "{name}"
        );
        assert_eq!(
            rows[0]["stamped_parts"][0]["part_ref"]["part_key"],
            calls[1]
        );
        // A stamped part's size counts the call and its result.
        assert_eq!(rows[0]["stamped_parts"][0]["size"]["tokens"], 911);
        assert_eq!(rows.len(), ids.len(), "{name}");
        for row in &rows[1..] {
            assert_eq!(row["items"], json!([]), "{name}");
        }

        let sample = json!({
            "name": name,
            "request": {"method": "context.states", "params": params},
            "response": {"result": result},
        });
        let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap());
        samples.insert(format!("{name}.json"), bytes.into_bytes());
    }
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    super::tests::check_samples(&testdata.join("mc-context-states-calls-v1"), samples);
}
