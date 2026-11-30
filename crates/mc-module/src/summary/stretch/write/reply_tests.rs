use super::reply::{parse, ReplyError};

const FIRST: i64 = 5_000;
const LAST: i64 = 6_000;

fn reply(p1: &str) -> String {
    format!("preamble\n=== P1 ===\n {p1} \n=== P2 ===\n second \n=== P3 ===\n third \n=== P4 ===\n fourth \n")
}

#[test]
fn first_reply_requires_all_four_exact_markers_and_trims_bodies() {
    let good = reply("first");
    assert_eq!(
        parse(&good, FIRST, LAST).unwrap().finish(None).unwrap(),
        ["first", "second", "third", "fourth"].map(|s| Some(s.to_owned()))
    );
    for bad in [
        good.replace("=== P2 ===\n", ""),
        good.replace("=== P2 ===", "=== P2 ===\ntext\n=== P2 ==="),
        good.replace("=== P2 ===", " === P2 ==="),
        good.replace("=== P2 ===", "=== P3 ===").replacen(
            "=== P3 ===\n third",
            "=== P2 ===\n third",
            1,
        ),
        good.replace("second", "\t"),
    ] {
        assert_eq!(
            parse(&bad, FIRST, LAST).unwrap_err(),
            ReplyError::Markers,
            "{bad}"
        );
    }
}

#[test]
fn citations_enforce_inclusive_borders_but_ignore_dates_versions_and_counts() {
    for body in [
        "5000-6000, 6000-6000; slices 1-4, 2026-11-28, 5001-6001-02, v5.5001-6001.2",
        "ranges `5000-5004` and (5004-6000)",
        "preamble-like inline === P1 ===",
    ] {
        assert!(parse(&reply(body), FIRST, LAST).is_ok(), "{body}");
    }
    for body in [
        "4999-5000",
        "5501-5500",
        "5500-6001",
        "6001-6002",
        "18446744073709551616-18446744073709551616",
        "x4999-5000 y5000-6000",
        "5000-5100;5200-6001",
    ] {
        assert_eq!(
            parse(&reply(body), FIRST, LAST).unwrap_err(),
            ReplyError::Citation,
            "{body}"
        );
    }
    // A citation in an over-limit form is rejected before the length check.
    let over_with_bad_range = format!("{} 4999-5000", "x".repeat(3400));
    assert_eq!(
        parse(&reply(&over_with_bad_range), FIRST, LAST).unwrap_err(),
        ReplyError::Citation
    );
}

#[test]
fn the_prompts_example_range_is_rejected_outside_the_stretch() {
    let system = crate::memory_profile::stretch_prompts().0;
    assert!(system.contains("like (1200-4800)"));
    assert_eq!(
        parse(&reply("The parser changed. (1200-4800)"), FIRST, LAST).unwrap_err(),
        ReplyError::Citation
    );
    assert_eq!(
        parse(&reply("The parser changed. ( 4800-4999 )"), FIRST, LAST).unwrap_err(),
        ReplyError::Citation
    );
    assert!(parse(&reply("The parser changed. (5000-6000)"), FIRST, LAST).is_ok());
}

#[test]
fn one_shorten_instruction_uses_character_lengths_and_keeps_only_named_rewrites() {
    let within = "🐈".repeat(3000);
    let within_reply = reply(&within);
    let initial = parse(&within_reply, FIRST, LAST).unwrap();
    assert_eq!(initial.over_instruction(), None);
    assert_eq!(
        initial.finish(None).unwrap()[0].as_deref(),
        Some(within.as_str())
    );

    let over = "🐈".repeat(3400);
    let over_reply = reply(&over);
    let initial = || parse(&over_reply, FIRST, LAST).unwrap();
    assert_eq!(
        initial().over_instruction().as_deref(),
        Some("P1 is 3,400 characters; the limit is 2,800.")
    );
    let shortened = initial().finish(Some("=== P2 ===\n ignored 5000-9999 \n=== P1 ===\n short 5000-6000 \n=== P2 ===\n ignored again")).unwrap();
    assert_eq!(
        shortened,
        ["short 5000-6000", "second", "third", "fourth"].map(|s| Some(s.to_owned()))
    );
    for rewrite in [
        None,
        Some("=== P2 ===\nnever requested"),
        Some("=== P1 ===\nfirst\n=== P1 ===\nsecond"),
        Some("=== P1 ===\n  "),
        Some("=== P1 ===\n5000-6001"),
        Some(&format!("=== P1 ===\n{over}")),
    ] {
        assert_eq!(
            initial().finish(rewrite).unwrap(),
            [
                None,
                Some("second".into()),
                Some("third".into()),
                Some("fourth".into())
            ]
        );
    }
}

#[test]
fn text_requires_p4_and_at_least_one_longer_form_after_shortening() {
    let good = reply("first");
    let p4_over = good.replace("fourth", &"x".repeat(141));
    assert_eq!(
        parse(&p4_over, FIRST, LAST).unwrap().finish(None),
        Err(ReplyError::RequiredForms)
    );
    let no_longer = good
        .replace("first", &"x".repeat(3001))
        .replace("second", &"x".repeat(1301))
        .replace("third", &"x".repeat(451));
    let initial = parse(&no_longer, FIRST, LAST).unwrap();
    assert_eq!(initial.over_instruction().as_deref(), Some("P1 is 3,001 characters; the limit is 2,800.\nP2 is 1,301 characters; the limit is 1,200.\nP3 is 451 characters; the limit is 400."));
    assert_eq!(initial.finish(None), Err(ReplyError::RequiredForms));
}

#[test]
fn invalid_rewrite_of_one_named_form_discards_all_rewrites() {
    let initial = reply(&"x".repeat(3400)).replace("second", &"y".repeat(1400));
    for rewrite in [
        "=== P1 ===\nreplacement only",
        "=== P1 ===\nreplacement\n=== P2 ===\none\n=== P2 ===\ntwo",
        "=== P1 ===\nreplacement\n=== P2 ===\nbad range 5501-5500",
        "=== P1 ===\nreplacement\n=== P2 ===\n  ",
    ] {
        let forms = parse(&initial, FIRST, LAST)
            .unwrap()
            .finish(Some(rewrite))
            .unwrap();
        assert_eq!(
            forms,
            [None, None, Some("third".into()), Some("fourth".into())]
        );
    }
    let forms = parse(&initial, FIRST, LAST)
        .unwrap()
        .finish(Some(&format!(
            "=== P1 ===\nreplacement\n=== P2 ===\n{}",
            "y".repeat(1301)
        )))
        .unwrap();
    // Over length by itself does not discard a valid rewrite of another form.
    assert_eq!(
        forms,
        [
            Some("replacement".into()),
            None,
            Some("third".into()),
            Some("fourth".into())
        ]
    );
}
