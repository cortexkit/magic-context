//! What a provider reading measured, and what came after it.
//!
//! A runner reports a request's size once its reply exists. The reading then
//! holds the messages before that reply, but not the reply, its tool results
//! or a later message. The emergency lane must add those to the request it
//! serves instead of taking them off the reading, which would hide a fixed
//! part that no drop can help with.

use super::*;
use cortexkit_role_compaction::read::StepUsage;
use cortexkit_role_compaction::tokens::PartTokens;

const PARTS: &str = "p";

fn person(ordinal: u64, tokens: u64) -> Entry {
    let mut entry = text(ordinal, &format!("person-{ordinal}"));
    entry.parts[0].tokens = Some(PartTokens::count(tokens));
    entry
}

/// One step: an assistant message with one finished shell call, whose request
/// the provider measured at `prompt` tokens.
fn step(ordinal: u64, tokens: u64, prompt: Option<u64>) -> Entry {
    let mut part: Part = serde_json::from_value(serde_json::json!({
        "id":PARTS, "kind":"tool", "call_id":format!("c{ordinal}"), "name":"bash",
        "input":{}, "status":"completed", "output":"result",
        "output_bytes":tokens * 4, "digest":""
    }))
    .unwrap();
    part.tag = Some(ordinal);
    part.tokens = Some(PartTokens::tool(0, tokens));
    let mut entry = Entry::new(
        ordinal,
        format!("step-{ordinal}"),
        Role::Assistant,
        ordinal,
        vec![part],
    );
    entry.usage = prompt.map(usage);
    entry
}

fn usage(prompt: u64) -> StepUsage {
    let mut usage = StepUsage::default();
    usage.prompt_tokens = Some(prompt);
    usage
}

fn index_of(entries: Vec<Entry>) -> Index {
    let mut index = Index::default();
    index.extend_counted(entries, Some("family"));
    index
}

#[test]
fn emergency_reading_the_boundary_is_the_reply_the_reading_belongs_to() {
    let first = |entries, reading| lanes::first_after_reading(&index_of(entries), reading);
    // One step, several steps, and a person's message after the last step.
    assert_eq!(
        first(vec![person(1, 10), step(2, 10, Some(500))], 500),
        Some(2)
    );
    assert_eq!(
        first(
            vec![
                person(1, 10),
                step(2, 10, Some(500)),
                step(3, 10, Some(600)),
                person(4, 10),
            ],
            600
        ),
        Some(3)
    );
    // The newest step ended without a reading, so the reading still belongs
    // to the step before it.
    assert_eq!(
        first(
            vec![person(1, 10), step(2, 10, Some(500)), step(3, 10, None)],
            500
        ),
        Some(2)
    );
    // No reply names its request's size: the newest one with content.
    let mut dead = step(4, 10, None);
    dead.parts.clear();
    assert_eq!(
        first(
            vec![person(1, 10), step(2, 10, None), step(3, 10, None), dead],
            500
        ),
        Some(3)
    );
    assert_eq!(first(vec![person(1, 10), person(2, 10)], 500), None);
}

/// A 2k task, twenty 2k shell results (42k in all with the task), then the
/// step the reading belongs to, with a 20k result in the protected tail.
fn twenty_results_and_a_newer_one() -> Index {
    let mut entries = vec![person(1, 2_000)];
    entries.extend((2..=21).map(|ordinal| step(ordinal, 2_000, None)));
    entries.push(step(22, 20_000, None));
    index_of(entries)
}

/// How many results a 65k ceiling and a 100k window drop at this reading,
/// below the over-limit case.
fn dropped(index: &Index, reading: u64, removed_tokens: u64) -> usize {
    let edited = lanes::Edited::of(None, index, None);
    let context = lanes::Context {
        index,
        edited: &edited,
        protected_tools: &Default::default(),
        keep_first_message: false,
        signed_floor: None,
    };
    let emergency = lanes::Emergency {
        prompt_tokens: reading,
        request_tokens: None,
        notes: Default::default(),
        ceiling_tokens: 65_000,
        usable_tokens: 100_000,
        over_limit: false,
        priced: true,
        removed_tokens,
    };
    lanes::emergency_drop(&context, Some(22), &emergency, &BTreeSet::new()).len()
}

#[test]
fn emergency_reading_newer_results_add_to_the_request_and_not_to_the_fixed_part() {
    let index = twenty_results_and_a_newer_one();
    // 70k - 42k = 28k fixed; the request served is 90k. The target is
    // 28k + 30% of 37k = 39.1k, so all twenty results go. Without the newer
    // 20k the lane would stop after sixteen.
    assert_eq!(dropped(&index, 70_000, 0), 20);
    // 110k: 68k fixed is over the ceiling, so no drop can help. Counting the
    // newer result as part of the reading would show 48k and drop them all.
    assert_eq!(dropped(&index, 110_000, 0), 0);
}

#[test]
fn emergency_reading_too_small_for_its_own_transcript_stays_the_size_to_work_from() {
    let index = twenty_results_and_a_newer_one();
    // 30k can't hold the 42k before the reply: 30k with nothing fixed, target
    // 19.5k, so 10.5k goes. Adding the newer 20k would take sixteen.
    assert_eq!(dropped(&index, 30_000, 0), 6);
    // A reading of exactly the older 42k is large enough: 62k served, target
    // 19.5k, 42.5k to free.
    assert_eq!(dropped(&index, 42_000, 0), 20);
    assert_eq!(dropped(&index, 41_999, 0), 12);
}

#[test]
fn emergency_reading_without_a_reply_holds_the_whole_transcript() {
    // Person messages carry the results here, so no message is a reply.
    let mut entries = vec![person(1, 2_000)];
    entries.extend((2..=21).map(|ordinal| {
        let mut entry = step(ordinal, 2_000, None);
        entry.role = Role::User;
        entry
    }));
    // 60k - 42k = 18k fixed, 60k served, target 32.1k: 27.9k to free.
    assert_eq!(dropped(&index_of(entries), 60_000, 0), 14);
}

/// The lane works on the request without the drops the same pass lands, and
/// never credits more than the reading holds beyond its own transcript.
#[test]
fn emergency_reading_credits_queued_drops_against_the_reading_only() {
    let index = twenty_results_and_a_newer_one();
    // 110k less 45k removed leaves 23k fixed. Without the credit 68k would
    // look fixed, over the ceiling, and nothing would go.
    assert_eq!(dropped(&index, 110_000, 45_000), 20);
    // 50k holds 8k beyond the 42k, so only 8k of the 20k counts: nothing
    // fixed, 62k served, target 19.5k.
    assert_eq!(dropped(&index, 50_000, 20_000), 20);
}

fn loaded(entries: &[Entry]) -> (Session, Client, Settings) {
    let (mut session, client, _, _, settings) = fixture();
    session.conditions.output_reserve = 0;
    session.index_ready = true;
    *client.entries.lock().unwrap() = entries.to_vec();
    (session, client, settings)
}

/// The view a worker gets from a notice that carries `entries` with a 90k
/// reading, in the force band of the 100k window.
async fn force_band_notice(entries: Vec<Entry>) -> Option<View> {
    let (mut session, client, settings) = loaded(&entries);
    let mut request = notice(&session, 1, entries.last().map(cursor));
    request.conditions.last_prompt_tokens = Some(90_000);
    request.entries = entries;
    request.token_family = Some("family".into());
    session.notice(&client, &settings, request).await;
    let view = client.offered.lock().unwrap().last().cloned();
    view
}

fn results_touched(view: Option<&View>) -> BTreeSet<&str> {
    view.into_iter()
        .flat_map(|view| &view.edits)
        .filter_map(|edit| match &edit.op {
            EditOp::Replace { mid, .. } | EditOp::Drop { mid, .. } if mid.starts_with("step-") => {
                Some(mid.as_str())
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn emergency_reading_a_notice_keeps_results_when_the_fixed_part_is_over_the_ceiling() {
    // The reading belongs to step 9. Before it stand 16k of messages, so 74k
    // is fixed, over the 65k ceiling. The 30k that step 9 and the person's
    // next message added were never in the reading.
    let conversation = |older: u64| {
        let mut entries = vec![person(1, 2_000)];
        entries.extend((2..=8).map(|ordinal| step(ordinal, older, None)));
        entries.push(step(9, 25_000, Some(90_000)));
        entries.push(person(10, 5_000));
        entries
    };
    let kept = force_band_notice(conversation(2_000)).await;
    assert_eq!(results_touched(kept.as_ref()), BTreeSet::new());

    // With 72k before it only 18k is fixed, and the lane drops as before.
    let dropped = force_band_notice(conversation(10_000)).await;
    assert!(results_touched(dropped.as_ref()).contains("step-2"));
}

/// A view can bring a later request back to the size of an earlier one, so
/// two replies carry the same number. The reading is the newer one's.
#[tokio::test]
async fn emergency_reading_belongs_to_the_newer_of_two_replies_of_one_size() {
    let mut entries = vec![person(1, 2_000), step(2, 10_000, Some(90_000))];
    entries.extend((3..=8).map(|ordinal| step(ordinal, 10_000, None)));
    entries.push(step(9, 25_000, Some(90_000)));
    // 72k stand before step 9, so 18k is fixed and the lane drops. Before
    // step 2 stand only 2k: 88k would look fixed, and nothing would go.
    let dropped = force_band_notice(entries).await;
    assert!(results_touched(dropped.as_ref()).contains("step-2"));
}

#[test]
fn emergency_reading_a_queued_drop_newer_than_the_reading_takes_nothing_off_it() {
    // Step 3 ended without a reading, so step 2's reading holds neither.
    let entries = vec![
        person(1, 40_000),
        step(2, 10_000, Some(90_000)),
        step(3, 1_000, None),
        step(4, 1_000, None),
        step(5, 1_000, None),
    ];
    let (mut session, _, _) = loaded(&entries);
    session.index = index_of(entries);
    let newer_from = lanes::first_after_reading(&session.index, 90_000);
    assert_eq!(newer_from, Some(2));
    let drop = |mid: &str| {
        [EditOp::Drop {
            mid: mid.into(),
            part: Some(PARTS.into()),
        }]
    };
    let credit = |mid| session.emergency_removed_before(&[], &drop(mid), newer_from);
    assert_eq!(credit("step-2"), 0);
    assert_eq!(credit("person-1"), 40_000);
    // A refused request held everything, so there the same drop counts.
    assert_eq!(
        session.emergency_removed_tokens(&[], &drop("step-2")),
        10_000
    );
}

#[test]
fn emergency_reading_a_refused_request_held_its_newest_results_too() {
    // 130k refused: 21k of tasks and small results, a 40k result the model
    // asked to drop, and 69k fixed. The reading belongs to that result's own
    // step, but the refused request held it.
    let mut entries = vec![person(1, 6_000), step(2, 40_000, Some(60_000))];
    entries.extend((3..=7).map(|ordinal| step(ordinal, 3_000, None)));
    entries.push(person(8, 10));
    let (mut session, _, settings) = loaded(&entries);
    session.index = index_of(entries);
    session.conditions.last_prompt_tokens = Some(60_000);
    session.queued.insert(("step-2".into(), PARTS.into()));
    let view = session
        .build(&settings, Some(130_000), false, None)
        .0
        .expect("an over-limit pass lands the queued drop");
    assert!(results_touched(Some(&view)).contains("step-2"));
    // Taking nothing off for the queued drop would show 109k fixed, over the
    // window, and the emergency lane would drop nothing.
    assert!(session.next_latch, "the emergency lane dropped nothing");
}
