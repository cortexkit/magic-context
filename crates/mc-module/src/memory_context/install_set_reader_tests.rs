use serde::Deserialize;
use serde_json::{json, value::RawValue};

use super::{decode_reply, ContextAnswer, ContextReply, ProjectContext, SessionContext};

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

#[test]
fn install_set_context_replies_round_trip() {
    const FILES: [(&str, &str, usize); 6] = {
        macro_rules! recording {
            ($file:literal, $count:literal) => {
                (
                    $file,
                    include_str!(concat!("../../testdata/entorhinal-context-v1/", $file)),
                    $count,
                )
            };
        }
        [
            recording!("flow-status.json", 2),
            recording!("ignored-agent-pins.json", 2),
            recording!("legacy-project-with-agent-pins.json", 2),
            recording!("pin-status-projection.json", 13),
            recording!("served.json", 13),
            recording!("third-party-legacy-pack.json", 1),
        ]
    };
    let mut failures = Vec::new();
    for (file, contents, count) in FILES {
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
