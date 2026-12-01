use super::*;

#[test]
fn archive_reader_accepts_every_legacy_tombstone_shape_and_only_the_new_archive_objects() {
    let a = ARCHIVE;
    let b = BOX;
    let cases: Vec<(&str, String)> = vec![
        ("holder only", r#"{"cut":"c","holder":"h"}"#.into()),
        (
            "holder and box",
            format!(r#"{{"cut":"c","holder":"h","holder_box":"{b}"}}"#),
        ),
        (
            "holder_box null",
            r#"{"cut":"c","holder":"h","holder_box":null}"#.into(),
        ),
        ("holder empty", r#"{"cut":"c","holder":""}"#.into()),
        (
            "holder_box empty string",
            r#"{"cut":"c","holder":"h","holder_box":""}"#.into(),
        ),
        (
            "members reordered",
            format!(r#"{{"holder_box":"{b}","holder":"h","cut":"c"}}"#),
        ),
        ("holder missing", r#"{"cut":"c"}"#.into()),
        ("holder null", r#"{"cut":"c","holder":null}"#.into()),
        ("holder a number", r#"{"cut":"c","holder":5}"#.into()),
        ("cut missing", r#"{"holder":"h"}"#.into()),
        (
            "holder_box a number",
            r#"{"cut":"c","holder":"h","holder_box":5}"#.into(),
        ),
        (
            "unknown member",
            r#"{"cut":"c","holder":"h","extra":1}"#.into(),
        ),
        (
            "camelCase holderBox",
            format!(r#"{{"cut":"c","holder":"h","holderBox":"{b}"}}"#),
        ),
        (
            "duplicate cut",
            r#"{"cut":"c","cut":"d","holder":"h"}"#.into(),
        ),
        (
            "duplicate holder",
            r#"{"cut":"c","holder":"h","holder":"i"}"#.into(),
        ),
        (
            "duplicate holder_box",
            format!(r#"{{"cut":"c","holder":"h","holder_box":"{b}","holder_box":"{b}"}}"#),
        ),
        (
            "archive null",
            r#"{"cut":"c","holder":"h","archive":null}"#.into(),
        ),
        (
            "archive",
            format!(r#"{{"cut":"c","holder":"","archive":"{a}"}}"#),
        ),
        (
            "archive reordered",
            format!(r#"{{"archive":"{a}","cut":"c","holder":""}}"#),
        ),
        (
            "archive with non-empty holder",
            format!(r#"{{"cut":"c","holder":"h","archive":"{a}"}}"#),
        ),
        (
            "archive with holder_box",
            format!(r#"{{"cut":"c","holder":"","holder_box":"{b}","archive":"{a}"}}"#),
        ),
        (
            "archive with holder_box null",
            format!(r#"{{"cut":"c","holder":"","holder_box":null,"archive":"{a}"}}"#),
        ),
        (
            "archive without holder",
            format!(r#"{{"cut":"c","archive":"{a}"}}"#),
        ),
        (
            "archive uppercase",
            format!(
                r#"{{"cut":"c","holder":"","archive":"{}"}}"#,
                a.to_uppercase()
            ),
        ),
        (
            "archive short",
            r#"{"cut":"c","holder":"","archive":"123"}"#.into(),
        ),
        (
            "archive a number",
            r#"{"cut":"c","holder":"","archive":42}"#.into(),
        ),
        (
            "duplicate archive",
            format!(r#"{{"cut":"c","holder":"","archive":"{a}","archive":"{a}"}}"#),
        ),
        ("sequence of two", r#"["c","h"]"#.into()),
        ("sequence of three", format!(r#"["c","h","{b}"]"#)),
        (
            "sequence of four without archive",
            r#"["c","h",null,null]"#.into(),
        ),
        (
            "sequence of four with archive",
            format!(r#"["c","",null,"{a}"]"#),
        ),
        ("released null", "null".into()),
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = journal_file::path(&dir.path().join("context.db"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for (name, released) in cases {
        for moving in ["", r#", "moving":{"cut":"back","state":"staged"}"#] {
            let text = format!(
                r#"{{"format":"{}","sessions":[{{"runner":"{RUNNER}","harness":"{HARNESS}","session":"s","released":{released}{moving}}}]}}"#,
                journal_file::FORMAT,
            );
            let legacy = serde_json::from_str::<LegacyJournal>(&text);
            let parsed = journal_file::parse(text.as_bytes());
            std::fs::write(&path, &text).unwrap();
            let journal = Journal::load(path.clone());
            let gate = journal.gate();
            let new_archive = matches!(
                name,
                "archive" | "archive reordered" | "archive with holder_box null"
            );
            assert_eq!(
                parsed.is_ok(),
                legacy.is_ok() || new_archive,
                "{name}: {text}"
            );
            assert_eq!(
                journal.contents().is_some(),
                parsed.is_ok(),
                "{name}: {text}"
            );

            let Ok(parsed) = parsed else {
                assert_eq!(
                    gate.check(&key("other")).unwrap_err().code,
                    SESSION_MOVING,
                    "{name}"
                );
                continue;
            };
            assert_eq!(gate.check(&key("other")), Ok(()), "{name}");
            if let Ok(legacy) = &legacy {
                assert_eq!(
                    serde_json::to_vec_pretty(&parsed).unwrap(),
                    serde_json::to_vec_pretty(legacy).unwrap(),
                    "{name}"
                );
            } else {
                let bytes = serde_json::to_value(&parsed).unwrap();
                assert_eq!(
                    bytes["sessions"][0]["released"],
                    json!({"cut":"c","holder":"","archive":a}),
                    "{name}"
                );
            }
            let session = key("s");
            if !moving.is_empty() {
                let gated = gate.check(&session).unwrap_err();
                assert_eq!(gated.code, SESSION_MOVING, "{name}");
                assert_eq!(gated.detail, Some(json!({"cut":"back"})), "{name}");
            } else if new_archive {
                let gated = gate.check(&session).unwrap_err();
                assert_eq!(gated.code, SESSION_MOVED, "{name}");
                assert_eq!(gated.detail, Some(json!({"archive":a})), "{name}");
            } else if let Some(tombstone) = &legacy.unwrap().sessions[0].released {
                let gated = gate.check(&session).unwrap_err();
                let detail = tombstone
                    .holder_box
                    .as_ref()
                    .map_or_else(|| json!({}), |b| json!({"holder":b}));
                assert_eq!(gated.code, SESSION_MOVED, "{name}");
                assert_eq!(gated.detail, Some(detail), "{name}");
            } else {
                assert_eq!(gate.check(&session), Ok(()), "{name}");
            }
        }
    }
}
