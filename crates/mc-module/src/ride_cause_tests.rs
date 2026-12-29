//! Rides and their causes: which ones let a rebuild land.
//!
//! A ride whose causes only say the provider forgot its cache (expiry, a
//! chain reset, an account switch, an unknown cause) permits nothing
//! by itself: resending the same bytes keeps signed thinking valid and the
//! re-read is paid either way. When the request's bytes before the
//! conversation change (`surface_change`, `model_change`, `effort_change`),
//! the provider writes the whole request again anyway: the summary history at
//! the start of the conversation is rebuilt and every queued reduction is
//! applied in that rewrite. The same goes for another service priority
//! (`tier_change`), for which the provider keeps a cache of its own, except
//! while heavy signed thinking of the turn holds a rewrite back. `over_limit`
//! keeps its own pressure handling.

use super::*;

/// The causes that only say the provider forgot its cache.
fn forgotten_causes() -> Vec<RideCause> {
    vec![
        RideCause::CacheExpired,
        RideCause::ChainReset,
        RideCause::AccountChange,
        RideCause::Unknown("provider_flush".into()),
    ]
}

fn ride(session: &Session, causes: Vec<RideCause>, prompt: u64) -> RideRequest {
    let mut conditions = session.conditions.clone();
    conditions.last_prompt_tokens = Some(prompt);
    RideRequest::new(causes, 1_000, conditions)
}

/// Below the execute threshold (64,350 of the fixture's 99,000 usable).
const BELOW: u64 = 20_000;
/// At the execute threshold, below the force band.
const EXECUTE: u64 = 70_000;

/// Whether the view drops or rewrites the named part, or drops its whole
/// message.
fn touches(view: &View, mid: &str, part: &str) -> bool {
    view.edits.iter().any(|edit| match &edit.op {
        EditOp::Drop { mid: m, part: None } => m == mid,
        EditOp::Drop {
            mid: m,
            part: Some(p),
        }
        | EditOp::Replace {
            mid: m, part: p, ..
        } => m == mid && p == part,
        _ => false,
    })
}

fn m0(view: &View) -> Option<EditOp> {
    view.edits.iter().find_map(|edit| match &edit.op {
        EditOp::Insert { message, .. } if message.id == head::M0_ID => Some(edit.op.clone()),
        _ => None,
    })
}

fn m1_text(view: &View) -> String {
    view.edits
        .iter()
        .find_map(|edit| match &edit.op {
            EditOp::Insert { message, .. } if message.id == head::M1_ID => {
                Some(message.texts.join("\n"))
            }
            _ => None,
        })
        .unwrap_or_default()
}

fn tools(ordinal: u64, mid: &str, parts: &[(&str, u64)]) -> Entry {
    Entry::new(
        ordinal,
        mid,
        Role::Assistant,
        ordinal,
        parts
            .iter()
            .map(|(id, tag)| output_part(id, *tag))
            .collect(),
    )
}

/// A worker with two large old outputs (`old`/`p`, `old`/`p2`) outside the
/// protected tail, and three newer calls inside it.
fn worker() -> (Session, Client, Settings) {
    let (mut session, client, _, _, settings) = fixture();
    let entries = vec![
        text(1, "task"),
        tools(2, "old", &[("p", 10), ("p2", 11)]),
        text(3, "next"),
        tools(4, "newer", &[("q", 12), ("r", 13), ("s", 14)]),
        text(5, "go on"),
    ];
    session.index.extend(entries.clone());
    *client.entries.lock().unwrap() = entries;
    session.index_ready = true;
    (session, client, settings)
}

/// The transcript has grown to 82k tokens, but the last served request was
/// only 10k. Five tool outputs can shrink it after a provider refusal.
fn head_with_unmeasured_growth() -> (Session, Settings) {
    use cortexkit_role_compaction::tokens::PartTokens;

    let (mut session, _, _, _, settings) = fixture();
    session.preset = crate::catalog::Preset::Head;
    session.features = crate::preset::features(session.preset.as_str()).unwrap();
    session.conditions.last_prompt_tokens = Some(10_000);
    let mut task = text(1, "task");
    task.parts[0].tokens = Some(PartTokens::count(2_000));
    let mut entries = vec![task];
    for ordinal in 2..=6 {
        let mut part = output_part("p", ordinal);
        part.tokens = Some(PartTokens::tool(0, 16_000));
        entries.push(Entry::new(
            ordinal,
            format!("tool-{ordinal}"),
            Role::Assistant,
            ordinal,
            vec![part],
        ));
    }
    session.index.extend_counted(entries, Some("family"));
    session.index_ready = true;
    (session, settings)
}

fn reclaimed_tools(view: Option<&View>) -> usize {
    view.into_iter()
        .flat_map(|view| &view.edits)
        .filter(|edit| match &edit.op {
            EditOp::Drop { mid, .. } => mid.starts_with("tool-"),
            EditOp::Replace {
                mid, field, value, ..
            } => {
                mid.starts_with("tool-")
                    && field == "output"
                    && value
                        .as_str()
                        .is_some_and(|output| output.starts_with("[dropped §"))
            }
            _ => false,
        })
        .count()
}

#[test]
fn audit_views_fit_reclaim_above_execute_fixed_cost() {
    use cortexkit_role_compaction::tokens::PartTokens;

    let (mut session, _, _, _, settings) = fixture();
    let mut tool = output_part("p", 2);
    tool.tokens = Some(PartTokens::tool(0, 20_000));
    session.index.extend_counted(
        [
            text(1, "task"),
            Entry::new(2, "tool", Role::Assistant, 0, vec![tool]),
            text(3, "next"),
        ],
        Some("family"),
    );
    session.conditions.last_prompt_tokens = Some(100_000);
    let ride = RideRequest::new(
        vec![RideCause::OverLimit],
        1_000,
        session.conditions.clone(),
    )
    .with_request_tokens(100_000);
    let view = session
        .ride(&settings, &ride)
        .expect("dropping a 20k tool result can fit 100k into a 99k window");
    assert!(touches(&view, "tool", "p"));
}

#[test]
fn review_probe_over_limit_below_execute_fixed_cost_keeps_minimum_batch() {
    let (mut session, _, _, _, settings) = fixture();
    session.index.extend([
        text(1, "task"),
        tools(2, "tools", &[("a", 2), ("b", 3), ("c", 4)]),
        text(3, "next"),
    ]);
    // The indexed transcript is larger than the supplied count, so fixed
    // cost is zero. The target is then 30% of the 64,350-token execute
    // ceiling, only 695 tokens below the ride's estimate.
    let ride = RideRequest::new(
        vec![RideCause::OverLimit],
        1_000,
        session.conditions.clone(),
    )
    .with_request_tokens(20_000);
    assert!(
        session.ride(&settings, &ride).is_none(),
        "the old target still requires a meaningful batch"
    );
}

#[test]
fn audit_views_emergency_excludes_previously_refused_tool() {
    let (mut session, settings) = head_with_unmeasured_growth();
    let ride = RideRequest::new(
        vec![RideCause::OverLimit],
        1_000,
        session.conditions.clone(),
    )
    .with_request_tokens(99_100);
    let first = session.ride(&settings, &ride).unwrap();
    assert!(touches(&first, "tool-2", "p"));
    session.settle_refused(&[(
        first.version,
        ViewRefusal::RunningTool {
            mid: "tool-2".into(),
            part: "p".into(),
        },
    )]);
    assert!(session
        .failed_parts
        .contains(&("tool-2".into(), "p".into())));
    let second = session.ride(&settings, &ride).unwrap();
    assert!(
        !touches(&second, "tool-2", "p"),
        "the ride retried an edit that was already refused"
    );
    assert!(touches(&second, "tool-3", "p"));
}

#[test]
fn ride_over_limit_without_a_count_uses_the_usable_window() {
    let logs = crate::test_log::capture();
    let (mut session, settings) = head_with_unmeasured_growth();
    let request = RideRequest::new(
        vec![RideCause::OverLimit],
        1_000,
        session.conditions.clone(),
    );
    assert_eq!(request.request_tokens, None);
    let view = session.ride(&settings, &request);
    assert!(
        reclaimed_tools(view.as_ref()) > 0,
        "a provider refusal without a count kept every tool output"
    );
    assert!(logs.text().contains(
        "ck-mc: session: over_limit without request_tokens; using a request floor session=s1 floor_tokens=99000"
    ));

    let (mut session, _) = head_with_unmeasured_growth();
    let mut ordinary = request;
    ordinary.causes.clear();
    let view = session.ride(&settings, &ordinary);
    assert_eq!(reclaimed_tools(view.as_ref()), 0);
}

#[test]
fn ride_over_limit_floor_reclaims_the_final_tool_output() {
    let (mut session, settings) = head_with_unmeasured_growth();
    let request = RideRequest::new(
        vec![RideCause::OverLimit],
        1_000,
        session.conditions.clone(),
    );
    let view = session
        .ride(&settings, &request)
        .expect("the count-less floor reclaims tool outputs");
    assert!(view.edits.iter().any(|edit| matches!(&edit.op,
        EditOp::Replace { mid, part, field, value, .. }
            if mid == "tool-6" && part == "p" && field == "output"
                && value == "[dropped §6§]"
    )));
    assert_eq!(reclaimed_tools(Some(&view)), 5);
}

#[test]
fn ride_over_limit_keeps_a_stated_count_below_the_window() {
    let logs = crate::test_log::capture();
    let (mut session, settings) = head_with_unmeasured_growth();
    let request = RideRequest::new(
        vec![RideCause::OverLimit],
        1_000,
        session.conditions.clone(),
    )
    .with_request_tokens(70_000);
    let view = session
        .ride(&settings, &request)
        .expect("the stated count reclaims four outputs");
    // The 70k count is below the 82k transcript, so fixed overhead is zero:
    // target = 0.3 * 64,350 = 19,305, reclaim = 50,695, or four 16k outputs.
    // A 99k floor implies 17k fixed: target = 17k + 0.3 * (64,350 - 17k)
    // = 31,205, reclaim = 67,795, taking all five. Count the final output's
    // placeholder too, and prove the stated count leaves that output intact.
    assert_eq!(reclaimed_tools(Some(&view)), 4);
    assert!(!touches(&view, "tool-6", "p"));
    assert!(!logs.text().contains("using a request floor"));
}

#[test]
fn ride_over_limit_without_a_count_never_floors_below_the_last_reading() {
    let logs = crate::test_log::capture();
    let (mut session, settings) = head_with_unmeasured_growth();
    session.conditions.last_prompt_tokens = Some(120_000);
    let request = RideRequest::new(
        vec![RideCause::OverLimit],
        1_000,
        session.conditions.clone(),
    );
    let view = session.ride(&settings, &request);
    assert!(reclaimed_tools(view.as_ref()) > 0);
    assert!(logs.text().contains(
        "ck-mc: session: over_limit without request_tokens; using a request floor session=s1 floor_tokens=120000"
    ));
}

#[test]
fn ride_over_limit_without_a_count_uses_the_same_basis_for_workers_and_readers() {
    use cortexkit_role_compaction::tokens::SurfaceTokens;

    for preset in [
        crate::catalog::Preset::Worker,
        crate::catalog::Preset::Reader,
    ] {
        let logs = crate::test_log::capture();
        let (mut session, settings) = head_with_unmeasured_growth();
        session.preset = preset;
        session.features = crate::preset::features(preset.as_str()).unwrap();
        session.conditions.context_window = 51_000;
        session.surface_tokens = (
            Some(SurfaceTokens::new(500, true)),
            Some(SurfaceTokens::new(100, false)),
        );
        let request = RideRequest::new(
            vec![RideCause::OverLimit],
            1_000,
            session.conditions.clone(),
        );
        let view = session.ride(&settings, &request).unwrap();
        // The 50k window alone would reclaim just three of the five outputs.
        assert_eq!(reclaimed_tools(Some(&view)), 5, "{preset:?}");
        assert!(
            logs.text()
                .contains("floor_tokens=82600 own_tokens=82600 own_fixed_tokens=600"),
            "{preset:?}: {}",
            logs.text(),
        );
    }
}

#[test]
fn ride_over_limit_does_not_infer_fixed_overhead_from_calibrated_replacement_text() {
    use cortexkit_role_compaction::{part::FileMedia, setup::ModelRef};

    let logs = crate::test_log::capture();
    let (mut session, settings) = head_with_unmeasured_growth();
    session.preset = crate::catalog::Preset::Worker;
    session.features = crate::preset::features(session.preset.as_str()).unwrap();
    session.conditions.context_window = 11_000;
    session.conditions.model = ModelRef::new("meta", "muse-spark");
    let file = Part::new(
        "file",
        PartBody::File(FileMedia::inline("image/png", Some(100))),
    );
    let expect = file.digest.clone();
    session
        .index
        .extend([Entry::new(7, "image", Role::User, 7, vec![file])]);
    let replacement = "word ".repeat(12_000);
    let locally_counted =
        crate::count::Counter::for_model(Some("meta/muse-spark")).count(&replacement);
    let replacement_tokens = (locally_counted as f64 * 0.923366).ceil() as u64;
    assert!(replacement_tokens >= 8_000 && replacement_tokens != locally_counted);
    let served = session.seal_unchecked(vec![EditOp::Replace {
        mid: "image".into(),
        part: "file".into(),
        field: "text".into(),
        value: serde_json::Value::String(replacement),
        expect,
    }]);
    session.accept(served.clone());
    session.runner_holds(served.version);
    let mut request = ride(&session, vec![RideCause::OverLimit], 3_000);
    request.applied_view = Some(served.applied());
    let view = session.ride(&settings, &request).unwrap();
    // The selector excludes this replaced part from its uncovered transcript.
    // Its served text would fill the safety margin if misread as fixed cost.
    assert_eq!(reclaimed_tools(Some(&view)), 5);
    let expected = 82_000 + replacement_tokens;
    assert!(logs.text().contains(&format!(
        "floor_tokens={expected} own_tokens={expected} own_fixed_tokens=0"
    )));
}

/// A head whose served view shows one summary in `m[0]`, with a newer summary
/// published since and not yet shown: a fold would move it into `m[0]`.
/// Returns the session and the `m[0]` the runner was served.
fn head_with_a_newer_summary(dir: &std::path::Path) -> (Session, Settings, EditOp) {
    let (mut session, _, _, _, settings) = fixture();
    with_summary(&mut session, dir, "b");
    session.index.extend(vec![
        text(1, "a"),
        text(2, "b"),
        text(3, "c"),
        tools(4, "old", &[("p", 10), ("p2", 11)]),
        tools(5, "newer", &[("q", 12), ("r", 13), ("s", 14)]),
        text(6, "d"),
    ]);
    session.index_ready = true;
    let (view, _) = session.build(&settings, None, false, None);
    let view = view.expect("the first view renders the head");
    let served = m0(&view).expect("the head has m[0]");
    session.accept(view);
    assert!(!session.fold_due);
    session.db.as_ref().unwrap().with_connection(|conn| {
        conn.execute("INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, p1, created_at, harness) VALUES ('s1', 2, 3, 3, 'c', 'c', 'newer', 'newer summary text', 'newer summary text', 2, 'mock')", [])
            .map_err(|e| e.to_string())
    }).unwrap();
    session.load_summaries();
    session.summary_unshown = true;
    (session, settings, served)
}

/// A ChatGPT chain reset below the threshold is no reason to rewrite: the
/// ride answers nothing and the model's queued drops keep waiting. At the
/// execute threshold the same ride is an execute pass like a notice's, and
/// they land.
#[test]
fn ride_a_chain_reset_below_the_threshold_answers_nothing_and_keeps_the_drops() {
    let (mut session, _, settings) = worker();
    session.queued.insert(("old".into(), "p".into()));
    let answer = session.ride(
        &settings,
        &ride(&session, vec![RideCause::ChainReset], BELOW),
    );
    assert!(
        answer.is_none(),
        "a chain reset below the threshold rewrote: {answer:?}"
    );
    assert!(session.queued.contains(&("old".into(), "p".into())));
    assert!(!session.fold_due);

    let view = session
        .ride(
            &settings,
            &ride(&session, vec![RideCause::ChainReset], EXECUTE),
        )
        .expect("an execute pass lands the queued drop");
    assert!(touches(&view, "old", "p"), "{view:?}");
}

/// An expired cache does not fold `m[0]` on a head: below the threshold the
/// ride answers nothing, and on an execute pass the head refreshes `m[1]`
/// with the newer summary while `m[0]` stays byte-identical.
#[test]
fn ride_an_expired_cache_never_folds_the_head() {
    let dir = scratch("ride-expiry-keeps-m0");
    let (mut session, settings, served) = head_with_a_newer_summary(&dir);
    let answer = session.ride(
        &settings,
        &ride(&session, vec![RideCause::CacheExpired], BELOW),
    );
    assert!(answer.is_none(), "an expiry rewrote the head: {answer:?}");
    assert!(!session.fold_due);

    let view = session
        .ride(
            &settings,
            &ride(&session, vec![RideCause::CacheExpired], EXECUTE),
        )
        .expect("an execute pass shows the newer summary");
    assert_eq!(m0(&view), Some(served), "the expiry ride folded m[0]");
    assert!(
        m1_text(&view).contains("newer summary text"),
        "{}",
        m1_text(&view)
    );
    drop(session);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A prefix change folds the newer summary into `m[0]` and lands the queued
/// drop even below the execute threshold.
fn assert_ride_folds_and_lands_queued_drops(cause: RideCause, scratch_name: &str) {
    let dir = scratch(scratch_name);
    let (mut session, settings, served) = head_with_a_newer_summary(&dir);
    session.queued.insert(("old".into(), "p".into()));
    let request = ride(&session, vec![cause], BELOW);
    let view = session
        .ride(&settings, &request)
        .expect("a prefix-changing ride rebuilds even below the execute threshold");
    let folded = m0(&view).expect("the view carries m[0]");
    assert_ne!(folded, served, "the ride did not fold m[0]");
    assert!(
        serde_json::to_string(&folded)
            .unwrap()
            .contains("newer summary text"),
        "{folded:?}"
    );
    assert!(touches(&view, "old", "p"), "{view:?}");
    session.accept(view);
    assert!(!session.queued.contains(&("old".into(), "p".into())));
    drop(session);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn ride_a_surface_change_folds_and_lands_queued_drops() {
    assert_ride_folds_and_lands_queued_drops(RideCause::SurfaceChange, "ride-surface-folds");
}

#[test]
fn ride_an_effort_change_folds_and_lands_queued_drops() {
    let cause = serde_json::from_str(r#""effort_change""#).expect("a wire ride cause");
    assert_ride_folds_and_lands_queued_drops(cause, "ride-effort-folds");
    assert_ride_folds_and_lands_queued_drops(RideCause::ModelChange, "ride-model-folds");
}

/// A person who switches the chat's service priority, there or back, makes
/// the provider read everything anew, like a changed model. So the same waiting
/// work lands. The rides are Model Runner's recorded ones.
#[test]
fn ride_a_priority_change_folds_and_lands_queued_drops() {
    use RideCause::{ModelChange, TierChange};
    macro_rules! recorded {
        ($path:literal) => {
            include_str!(concat!("../testdata/broca-priority-v1/", $path, ".json"))
        };
    }
    let recorded: [(&str, &[RideCause], Option<&str>); 6] = [
        (recorded!("public/r2"), &[TierChange], Some("fast")),
        (recorded!("public/r4"), &[TierChange], Some("standard")),
        (
            recorded!("public/r6"),
            &[ModelChange, TierChange],
            Some("fast"),
        ),
        (recorded!("proposed/r2"), &[TierChange], Some("fast")),
        // The provider's default has no name of its own.
        (recorded!("proposed/r4"), &[TierChange], None),
        (
            recorded!("proposed/r6"),
            &[ModelChange, TierChange],
            Some("fast"),
        ),
    ];
    for (ride, causes, tier) in recorded {
        let ride: RideRequest = serde_json::from_str(ride).unwrap();
        assert_eq!(ride.causes, causes);
        assert!(ride.cache_lost());
        assert_eq!(ride.conditions.model.service_tier.as_deref(), tier);
    }
    assert_ride_folds_and_lands_queued_drops(RideCause::TierChange, "ride-tier-folds");
}

/// On a model that binds its thinking to the bytes before it, the turn's heavy
/// thinking outweighs the waiting work: the same bytes keep it valid under the
/// new priority, too. A changed model has no such choice, and light thinking
/// holds nothing. An account switch stays a forgotten cache.
#[test]
fn ride_a_priority_change_waits_for_heavy_signed_thinking() {
    use super::stale_reading_tests::heavy_thinking_with_a_pending_fold;
    for (cause, reasoning_tokens, lands) in [
        (RideCause::TierChange, 2_000, false),
        (RideCause::TierChange, 100, true),
        (RideCause::ModelChange, 2_000, true),
        (RideCause::AccountChange, 2_000, false),
    ] {
        let (mut session, _, settings) = heavy_thinking_with_a_pending_fold(reasoning_tokens);
        let request = ride(&session, vec![cause.clone()], BELOW);
        session.ride(&settings, &request);
        let folded =
            session.baseline.as_ref().unwrap().shape == Some(session.head_shape(&settings));
        assert_eq!(
            session.fold_due || folded,
            lands,
            "{cause:?} after {reasoning_tokens} reasoning tokens"
        );
    }
}

/// With a request over the limit, a changed priority folds the head in the
/// same rewrite, where a forgotten cache leaves it as served.
#[test]
fn ride_a_priority_change_folds_in_an_over_limit_rewrite() {
    let dir = scratch("ride-over-limit-tier");
    let (mut session, settings, served) = head_with_a_newer_summary(&dir);
    let causes = vec![RideCause::OverLimit, RideCause::TierChange];
    let view = after(&mut session, &settings, causes).view.unwrap();
    assert_ne!(m0(&view).expect("the view carries m[0]"), served);
    drop(session);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The same change in OpenCode 2 and Pi, as Third-Party Harnesses asks for it.
#[test]
fn a_priority_change_in_opencode_and_pi_is_read_as_a_rewrite_that_happens_anyway() {
    let recorded = include_str!("../testdata/thalamus-tier-ride-v1/priority.json");
    let rides: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_str(recorded).unwrap();
    let tiers: Vec<_> = rides
        .iter()
        .map(|(name, ride)| {
            assert_eq!(ride["method"], "compaction.ride");
            let ride: RideRequest = serde_json::from_value(ride["params"].clone()).unwrap();
            assert_eq!(ride.causes, [RideCause::TierChange]);
            assert!(ride.cache_lost());
            assert_eq!(ride.conditions.model.variant.as_deref(), Some("high"));
            (name.as_str(), ride.conditions.model.service_tier)
        })
        .collect();
    let fast = Some("priority".to_owned());
    assert_eq!(
        tiers,
        [
            ("opencode2-0", fast.clone()),
            ("opencode2-1", None),
            ("pi-0", fast),
            ("pi-1", None),
        ]
    );
}

/// What one ride leaves behind, for comparing two rides.
#[derive(Debug, PartialEq)]
struct After {
    view: Option<View>,
    fold_due: bool,
    emergency_latched: bool,
    queued: BTreeSet<lanes::PartKey>,
}

fn after(session: &mut Session, settings: &Settings, causes: Vec<RideCause>) -> After {
    let request = ride(session, causes, 95_000).with_request_tokens(100_000);
    let view = session.ride(settings, &request);
    if let Some(view) = &view {
        session.accept(view.clone());
    }
    After {
        view,
        fold_due: session.fold_due,
        emergency_latched: session.emergency_latched,
        queued: session.queued.clone(),
    }
}

/// A forgotten cache adds nothing to an over-limit ride: `[over_limit, X]`
/// leaves the same view and state as `[over_limit]` for every such X. The
/// pressure work still lands, the head does not fold (that would invalidate
/// signed thinking, and the request fits without it), and a spent emergency
/// episode stays spent.
#[test]
fn ride_a_forgotten_cache_adds_nothing_to_an_over_limit_ride() {
    for cause in forgotten_causes() {
        // A head: the pressure work lands, and `m[0]` stays as served.
        let alone_dir = scratch("ride-over-limit-alone");
        let both_dir = scratch("ride-over-limit-both");
        let (mut alone, settings, served) = head_with_a_newer_summary(&alone_dir);
        let (mut both, _, _) = head_with_a_newer_summary(&both_dir);
        let expected = after(&mut alone, &settings, vec![RideCause::OverLimit]);
        let actual = after(
            &mut both,
            &settings,
            vec![RideCause::OverLimit, cause.clone()],
        );
        assert_eq!(actual, expected, "over_limit with {cause:?}");
        let view = actual
            .view
            .expect("the over-limit ride lands pressure work");
        assert!(
            touches(&view, "old", "p") || touches(&view, "old", "p2"),
            "no emergency drop with {cause:?}: {view:?}"
        );
        assert_eq!(m0(&view), Some(served), "{cause:?} folded m[0]");
        drop(alone);
        std::fs::remove_dir_all(alone_dir).unwrap();
        drop(both);
        std::fs::remove_dir_all(both_dir).unwrap();

        // A worker whose spent emergency episode has nothing left to drop:
        // the forgotten cause must not rearm it.
        let latched = || {
            let (mut session, _, _, _, settings) = fixture();
            session.index.extend(vec![text(1, "task")]);
            session.index_ready = true;
            session.emergency_latched = true;
            (session, settings)
        };
        let (mut alone, settings) = latched();
        let (mut both, _) = latched();
        let expected = after(&mut alone, &settings, vec![RideCause::OverLimit]);
        let actual = after(
            &mut both,
            &settings,
            vec![RideCause::OverLimit, cause.clone()],
        );
        assert_eq!(actual, expected, "over_limit with {cause:?}");
        assert!(actual.emergency_latched, "{cause:?} rearmed the episode");
        assert!(!actual.fold_due, "{cause:?} left a fold due");
    }
}

/// `over_limit` next to a chain reset still lands the pressure work: the
/// emergency drop and the queued drops, whatever the usage.
#[test]
fn ride_over_limit_with_a_chain_reset_lands_the_pressure_work() {
    let (mut session, _, settings) = worker();
    session.queued.insert(("old".into(), "p2".into()));
    let request = ride(
        &session,
        vec![RideCause::OverLimit, RideCause::ChainReset],
        BELOW,
    )
    .with_request_tokens(100_000);
    let view = session
        .ride(&settings, &request)
        .expect("an over-limit request must shrink");
    assert!(touches(&view, "old", "p"), "no emergency drop: {view:?}");
    assert!(touches(&view, "old", "p2"), "queued drop held: {view:?}");
}

/// A `ctx_keep` waiting for the next notice is not lost on a ride that
/// answers nothing: it stays pending, and the next notice carries it out.
#[tokio::test]
async fn ride_a_pending_keep_survives_a_forgotten_cache_ride_and_lands_later() {
    let (mut session, client, settings) = worker();
    // The model's `ctx_keep` call: everything before it except the kept part
    // goes once the keep is carried out.
    let mut call: Part = serde_json::from_value(serde_json::json!({
        "id":"k", "kind":"tool", "call_id":"k", "name":"ctx_keep", "input":{"tags": "12"},
        "status":"completed", "output":"Keeping §12§", "output_bytes":12, "digest":""
    }))
    .unwrap();
    call.tag = Some(15);
    let call = Entry::new(6, "keep", Role::Assistant, 6, vec![call]);
    session.index.extend(vec![call.clone()]);
    client.entries.lock().unwrap().push(call);
    let kept: BTreeSet<lanes::PartKey> = BTreeSet::from([("newer".into(), "q".into())]);
    session.pending_keep = Some(kept.clone());
    for cause in forgotten_causes() {
        assert!(session
            .ride(&settings, &ride(&session, vec![cause.clone()], BELOW))
            .is_none());
        assert_eq!(
            session.pending_keep,
            Some(kept.clone()),
            "{cause:?} took the keep"
        );
    }
    assert!(client.offered.lock().unwrap().is_empty());

    let newest = client.entries.lock().unwrap().last().map(cursor);
    let request = notice(&session, 1, newest);
    session.notice(&client, &settings, request).await;
    assert!(session.pending_keep.is_none());
    let offered = client.offered.lock().unwrap();
    let view = offered.last().expect("the notice carried out the keep");
    assert!(touches(view, "old", "p"), "{view:?}");
    assert!(!touches(view, "newer", "q"), "{view:?}");
}

/// Each cause is classified by what it does to the coming request's bytes.
#[test]
fn ride_causes_are_classified_by_what_they_do_to_the_request() {
    use pass::RideCauseKind;
    for cause in forgotten_causes() {
        assert_eq!(
            pass::ride_cause_kind(&cause),
            RideCauseKind::Forgotten,
            "{cause:?}"
        );
    }
    for cause in [RideCause::SurfaceChange, RideCause::ModelChange] {
        assert_eq!(
            pass::ride_cause_kind(&cause),
            RideCauseKind::PrefixChanges,
            "{cause:?}"
        );
    }
    assert_eq!(
        pass::ride_cause_kind(&RideCause::TierChange),
        RideCauseKind::PriorityChanges
    );
    assert_eq!(
        pass::ride_cause_kind(&RideCause::OverLimit),
        RideCauseKind::OverLimit
    );
}
