use super::*;
use serde_json::json;

pub(crate) const PROJECT: &str = "pj-pack-report";

pub(crate) fn context(state: &str, project: &str) -> MemoryContext {
    let profile = match state {
        "chosen" => json!({"state":"resolved","name":"@cortexkit/memory-swe","version":"1.1.0"}),
        "blocked" | "unavailable" => {
            json!({"state":state,"pin":{"name":"example-pack","version":"2.0.0"}})
        }
        _ => json!({"state":state}),
    };
    serde_json::from_value(json!({"profile":profile,"project_id":project,"stamp":null})).unwrap()
}

pub(crate) fn reports() -> [(&'static str, Value); 5] {
    [
        (
            "chosen",
            json!({"state":"chosen","name":"@cortexkit/memory-swe","version":"1.2.1"}),
        ),
        (
            "unresolved",
            json!({"state":"unresolved","reason":"This project's category has no memory pack on this computer"}),
        ),
        (
            "conflict",
            json!({"state":"conflict","reason":"More than one memory pack claims this session"}),
        ),
        (
            "blocked",
            json!({"state":"blocked","name":"example-pack","version":"2.0.0","reason":"This session's memory pack is blocked"}),
        ),
        (
            "unavailable",
            json!({"state":"unavailable","name":"example-pack","version":"2.0.0","reason":"This session's memory pack is not on this computer"}),
        ),
    ]
}

#[test]
fn pack_state_describes_the_usable_pack_or_the_original_refusal() {
    let [(_, chosen), ..] = reports();
    assert_eq!(serde_json::to_value(pack_state(None)).unwrap(), chosen);
    for (state, expected) in reports() {
        let context = context(state, PROJECT);
        assert_eq!(
            serde_json::to_value(pack_state(Some(&context))).unwrap(),
            expected,
            "{state}"
        );
        assert_eq!(
            Categories::of_context(&context).refused(),
            expected["reason"].as_str(),
            "{state}"
        );
    }
    let mut from_fallback = context("chosen", PROJECT);
    from_fallback.profile.state = "entorhinal_not_answering".into();
    from_fallback.profile.version = Some("1.0.0".into());
    assert_eq!(
        serde_json::to_value(pack_state(Some(&from_fallback))).unwrap(),
        chosen
    );

    let mut no_longer_installed = context("chosen", PROJECT);
    no_longer_installed.profile.name = Some("example-pack".into());
    no_longer_installed.profile.version = Some("2.0.0".into());
    assert_eq!(
        serde_json::to_value(pack_state(Some(&no_longer_installed))).unwrap(),
        reports()[4].1
    );
}
