use serde::Deserialize;
use serde_json::{json, value::RawValue};

use super::{decode_reply, ContextAnswer, ContextReply, ProjectContext, SessionContext};

const SERVED: &str = include_str!("../../../mc-module/testdata/entorhinal-context-v1/served.json");

#[derive(Deserialize)]
struct Exchange<'a> {
    case: Option<&'a str>,
    #[serde(alias = "op")]
    method: Option<&'a str>,
    request_bytes: Option<String>,
    #[serde(borrow)]
    reply: Option<&'a RawValue>,
    reply_bytes: Option<String>,
}

fn round_trip<T: ContextReply>(bytes: &[u8], recorded_refusal: bool) -> Result<(), String> {
    let reply = match decode_reply::<T>(bytes) {
        ContextAnswer::Answer(result) if !recorded_refusal => json!({ "result": result }),
        ContextAnswer::Refused {
            code,
            message,
            detail,
        } if recorded_refusal => json!({ "code": code, "message": message, "detail": detail }),
        other => {
            let reason = match other {
                ContextAnswer::NotAnswering => "reply did not decode",
                ContextAnswer::Refused { .. } => "unexpected refusal",
                ContextAnswer::Answer(_) => "unexpected success",
            };
            return Err(reason.into());
        }
    };
    // The production reader compares JSON values. The recorded replies are
    // compact and key-sorted, so re-encoding that value can also check bytes.
    let encoded = serde_json::to_vec(&reply).unwrap();
    if encoded != bytes {
        return Err(format!("re-encoded as {reply}"));
    }
    Ok(())
}

macro_rules! recording {
    ($set:literal, $file:literal, $count:literal) => {
        (
            $file,
            include_str!(concat!(
                "../../../mc-module/testdata/entorhinal-context-",
                $set,
                "/",
                $file
            )),
            $count,
        )
    };
}

#[test]
fn install_set_context_replies_round_trip() {
    assert_context_round_trips(&[
        recording!("v1", "flow-status.json", 2),
        recording!("v1", "ignored-agent-pins.json", 2),
        recording!("v1", "legacy-project-with-agent-pins.json", 2),
        recording!("v1", "pin-status-projection.json", 13),
        ("served.json", SERVED, 13),
        recording!("v1", "third-party-legacy-pack.json", 1),
    ]);
}

#[test]
fn install_set_context_replies_round_trip_without_document() {
    assert_context_round_trips(&[
        recording!("v1.3", "flow-status.json", 2),
        recording!("v1.3", "ignored-agent-pins.json", 2),
        recording!("v1.3", "legacy-project-with-agent-pins.json", 2),
        recording!("v1.3", "pin-status-projection.json", 13),
        recording!("v1.3", "project.json", 4),
        recording!("v1.3", "served.json", 13),
        recording!("v1.3", "third-party-legacy-pack.json", 1),
    ]);
}

fn assert_context_round_trips(files: &[(&str, &str, usize)]) {
    let mut failures = Vec::new();
    for &(file, contents, count) in files {
        let rows: Vec<Exchange<'_>> = serde_json::from_str(contents).unwrap();
        assert_eq!(rows.len(), count, "{file}");
        for (index, row) in rows.iter().enumerate() {
            let request = row
                .request_bytes
                .as_deref()
                .map(|bytes| serde_json::from_str::<serde_json::Value>(bytes).unwrap());
            let method = row
                .method
                .or_else(|| request.as_ref().and_then(|r| r["method"].as_str()))
                .unwrap();
            let bytes = match (row.reply, row.reply_bytes.as_deref()) {
                (Some(reply), None) => reply.get(),
                (None, Some(reply)) => reply,
                _ => panic!("expected one recorded reply: {file} row {}", index + 1),
            };
            let recorded_refusal = row.case == Some("invalid-status-record");
            let result = match method {
                "context.project" => {
                    round_trip::<ProjectContext>(bytes.as_bytes(), recorded_refusal)
                }
                "context.session" => {
                    round_trip::<SessionContext>(bytes.as_bytes(), recorded_refusal)
                }
                _ => panic!("unexpected method {method}: {file} row {}", index + 1),
            };
            if let Err(reason) = result {
                let case = row.case.unwrap_or("unnamed");
                failures.push(format!(
                    "{file} row {} ({case}, {method}): {reason}",
                    index + 1
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn assert_persona_selects_only_its_agent_pin(case: &str) {
    let rows: Vec<Exchange<'_>> = serde_json::from_str(SERVED).unwrap();
    let reply = |case, method| {
        rows.iter()
            .find(|row| row.case == Some(case) && row.method == Some(method))
            .unwrap_or_else(|| panic!("missing {case} {method} recording"))
            .reply
            .unwrap()
            .get()
            .as_bytes()
    };
    let project = decode_reply::<ProjectContext>(reply("xurl-active", "context.project"));
    assert!(matches!(project, ContextAnswer::Answer(_)));
    let session = decode_reply::<SessionContext>(reply(case, "context.session"));
    assert!(matches!(session, ContextAnswer::Answer(_)));

    let context = crate::memory_profile::resolve(&project, &session, &[]);
    assert_eq!(context.profile.state, "unavailable", "{case}");
    assert!(context.profile.candidates.is_empty());
    let pin = context.profile.pin.as_ref().unwrap();
    assert_eq!(pin["name"], "@cortexkit/agent-pack");
    assert_eq!(pin["role"], "agent");
    assert!(context.needs_resolve());

    let pack = crate::memory_categories::pack_state(Some(&context));
    assert_eq!(pack.state, "unavailable");
    assert_eq!(pack.name, Some("@cortexkit/agent-pack"));
    assert!(pack.reason.is_some());
    let prompts = crate::memory_profile::prompt_profile(Some(&context)).unwrap();
    assert_eq!(prompts.name, "@cortexkit/memory-swe");
}

#[test]
fn root_persona_does_not_count_its_base_pin() {
    assert_persona_selects_only_its_agent_pin("root-persona");
}

#[test]
fn non_root_persona_does_not_count_its_base_pin() {
    assert_persona_selects_only_its_agent_pin("non-root-persona");
}
