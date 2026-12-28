//! Review witnesses for the cached summary due-check at the session level.
//! Two sessions take the same notices; one evaluates with the cached window,
//! the other with the unindexed evaluator. Unlike the plain appends,
//! truncations and settings changes in `summary_due_differential_tests.rs`,
//! these notices also carry runner counts under a token family that
//! switches, tool results that reach older messages, attribution and host facts
//! backfilled on older messages, summaries that move the start of unsummarized
//! history forward and back, and runs that stay outstanding over several notices.

use super::*;
use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
use cortexkit_role_compaction::read::HostPart;
use cortexkit_role_compaction::tokens::PartTokens;

#[test]
fn host_parts_backfill_invalidates_the_cached_due_check() {
    let (_, _, route, mut setup, settings) = fixture();
    setup.preset = "head".into();
    let features = crate::preset::features("head").unwrap();
    for model in [
        ModelRef::new("test", "unknown"),
        ModelRef::new("anthropic", "claude-opus-5-5"),
    ] {
        setup.model = model;
        let mut cached = Session::new(&route, &setup, features, None);
        let mut legacy = cached.clone();
        legacy.use_legacy_summary_scan(true);
        let retry = text(2, "Continue…");
        for session in [&mut cached, &mut legacy] {
            session.conditions.last_prompt_tokens = Some(65_000);
            session.reading_stale = true;
            session
                .index
                .extend(vec![text(1, "real prompt"), retry.clone()]);
            let _ = crate::test_log::logged(|| session.summary_due(&settings));
        }
        let mut backfilled = retry;
        backfilled.host_parts = vec![HostPart::new("p")];
        for session in [&mut cached, &mut legacy] {
            session.index.extend(vec![backfilled.clone()]);
            session.floor_pending_for = Some((2, "Continue…".into()));
        }
        let (a, a_log) = crate::test_log::logged(|| cached.summary_due(&settings));
        let (b, b_log) = crate::test_log::logged(|| legacy.summary_due(&settings));
        assert!(
            legacy.floor_pending_for.is_none(),
            "backfilled host text is not the prompt"
        );
        assert_eq!(cached.floor_pending_for, legacy.floor_pending_for);
        assert_eq!(format!("{a:?}"), format!("{b:?}"));
        assert_eq!(
            crate::test_log::without_timings(&a_log),
            crate::test_log::without_timings(&b_log)
        );
    }
}

/// A run reads no more than the quota has left. A run for pressure alone does
/// not start for a remnant that gives back less than 2% of the 100,000 token
/// window; a run for any other reason still takes it.
#[test]
fn audit_historian_read_range_obeys_remaining_drain_quota() {
    for (prompt_tokens, remnant, trigger) in [
        (70_000, 2_000, Some("proactive")),
        (70_000, 1_000, None),
        (90_000, 1_000, Some("force")),
    ] {
        let (_, _, route, mut setup, settings) = fixture();
        setup.preset = "head".into();
        let mut session = Session::new(
            &route,
            &setup,
            crate::preset::features("head").unwrap(),
            None,
        );
        session.conditions.last_prompt_tokens = Some(prompt_tokens);
        let window = crate::pass::usable_window(&session.conditions);
        let usage = prompt_tokens as f64 / window as f64 * 100.0;
        let threshold = settings.execute_threshold_percentage;
        let cap = crate::summary::trigger::per_run_cap(window, threshold, usage);
        let limit = crate::summary::drain::window_budget(
            usage,
            (window as f64 * threshold / 100.0).round() as u64,
            cap,
        );
        session.drain.spent = limit - remnant;
        let entries = (1..=50).map(|n| {
            let part = Part::new(
                "p",
                PartBody::Text {
                    text: "work ".repeat(800).into(),
                },
            );
            Entry::new(n, format!("m{n}"), Role::User, n, vec![part])
        });
        session.index.extend(entries);
        session.drain.window_started_at = session.clock();
        let job = session.summary_due(&settings);
        assert_eq!(
            job.as_ref().and_then(|job| job.trigger),
            trigger,
            "{remnant} left at {usage}%"
        );
        let Some(job) = job else {
            assert_eq!(session.drain.spent, limit - remnant);
            assert!(session.reservation.is_none());
            continue;
        };
        let reserved = session.reservation.unwrap().tokens;
        assert_eq!(reserved, remnant);
        let requested: u64 = session
            .index
            .entries()
            .iter()
            .filter(|e| e.ordinal >= job.from && e.ordinal < job.until)
            .flat_map(|e| e.parts.iter())
            .map(crate::tokens::removed_by_summary)
            .sum();
        assert_eq!(requested, reserved);
    }
}

#[tokio::test]
async fn live_summarizer_read_after_two_publications_and_a_spent_quota() {
    use crate::summary::drain::Usage;
    use crate::summary::{run, two_pass::turn_two};

    const NOW: i64 = 1_800_000_000_000;
    let dir = tempfile::tempdir().unwrap();
    let (mut session, mut settings) = super::head_fixture(dir.path());
    session.set_memory_context(crate::memory_profile::desk_tests::context());
    session.conditions.last_prompt_tokens = None;
    settings.execute_threshold_percentage = 75.0;
    let client = Client::default();
    let entries: Vec<_> = (61..=65)
        .map(|ordinal| {
            let mut entry = text(ordinal, &format!("m{ordinal}"));
            entry.written_at = NOW as u64;
            entry
        })
        .collect();
    session.index.extend(entries);
    *client.entries.lock().unwrap() = session.index.entries().to_vec();
    let app = crate::app_read::AppRead::new(None, None);
    let key = session.key().clone();
    let mut usage = Usage {
        now: NOW,
        percentage: 75.0,
        threshold: 75.0,
        force: false,
        usable: 654_000,
        per_run_cap: 65_400,
    };

    let read = async |session: &mut Session, at, expected| {
        session.publish_app(&app, false);
        let row = app.summarizer_read_at(&key, at).await;
        assert_eq!(row["state"], expected, "{row}");
        assert!(row.get("wrapup").is_none(), "{row}");
        assert!(row.get("until_ms").is_none(), "{row}");
    };
    read(&mut session, NOW - 1, "idle").await;
    for (from, until, start_ms, end_ms) in [
        (13, 30, NOW, NOW + 15_000),
        (30, 45, NOW + 37_000, NOW + 47_000),
    ] {
        usage.now = start_ms;
        session.reservation = session.drain.reserve(&usage, 65_400);
        assert!(session.reservation.is_some());
        session.begin_summary(&settings, from, until, false, false);
        read(&mut session, start_ms, "running").await;

        let validated = crate::summary::validate::ValidatedChunk {
            compartments: vec![serde_json::from_value(serde_json::json!({
                "sequence": session.summaries.len() + 1,
                "start_message": from, "end_message": until - 1,
                "start_message_id": format!("m{from}"),
                "end_message_id": format!("m{}", until - 1),
                "title": "Earlier work", "content": "Earlier work.", "p1": "Earlier work."
            }))
            .unwrap()],
            ..Default::default()
        };
        let result = run::Summarized {
            validated,
            source: run::PublicationSource::new(from, until, session.index.entries()),
            telemetry: None,
            publication: None,
            continuation: Some(run::Continuation {
                child: crate::client::Child {
                    session: SessionRef::new("test", "mock", "child"),
                    payer: crate::client::Payer::Unnamed,
                    project_root: None,
                },
                telemetry: None,
                model: session.conditions.model.clone(),
                decision_id: "fixture".into(),
                output_tokens: 1_000,
                history: None,
                language: None,
                publication_id: format!("fixture-{from}"),
                prompts: crate::summary::prompts::SummaryPrompts::bundled(),
                keep_child: false,
            }),
        };
        let continuation = session
            .summary_finished(&client, &settings, Ok(Some(result)), end_ms)
            .await
            .expect("a successful first turn leaves a continuation");
        assert_eq!(session.summarized_through(), Some(until - 1));
        let job = session.turn_two_job(&settings, continuation).unwrap();
        read(&mut session, end_ms, "idle").await;
        let outcome = turn_two::run(&client, session.db.as_deref().unwrap(), &job).await;
        assert!(matches!(outcome, turn_two::Outcome::NothingToSend));
        assert_eq!(
            app.summarizer_read_at(&key, end_ms + 9_000).await["state"],
            "idle"
        );
    }

    assert_eq!(session.drain.spent, 130_800);
    let window = crate::pass::usable_window(&session.conditions);
    session.conditions.last_prompt_tokens = Some(window * 3 / 4);
    for after_start_ms in [156_000, 160_000, 193_000] {
        let at = NOW + after_start_ms;
        let (due, log) = crate::test_log::logged(|| session.summary_due(&settings));
        assert!(due.is_none());
        assert!(
            log.contains("the drain quota is spent (130800 tokens this window)"),
            "{log}"
        );
        read(&mut session, at, "idle").await;
    }
    assert!(!session.durable().summarizer_status.unwrap().paused);
    assert!(session.durable().wrapup_retry.is_none());
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        if n == 0 {
            0
        } else {
            self.0 % n
        }
    }
}

fn tool(call: &str, status: ToolStatus, output: Option<u64>) -> Part {
    let mut tool = ToolPart::new(
        call,
        "bash",
        serde_json::json!({"command": format!("git commit -m {call}")}),
        status,
    );
    tool.output_bytes = output;
    Part::new("t", PartBody::Tool(tool))
}

fn summary(sequence: i64, start: u64, end: u64, transcript: &[Entry]) -> StoredCompartment {
    let mid = |ordinal: u64| {
        transcript
            .iter()
            .find(|entry| entry.ordinal == ordinal)
            .map_or_else(|| format!("m{ordinal}"), |entry| entry.mid.clone())
    };
    StoredCompartment {
        sequence,
        start_message: start as i64,
        end_message: end as i64,
        start_message_id: mid(start),
        end_message_id: mid(end),
        title: format!("Summary {sequence}"),
        content: "summary of earlier work".into(),
        importance: 50,
        created_at: sequence,
        ..Default::default()
    }
}

async fn sequence(seed: u64) {
    let (_, new_client, route, mut setup, mut settings) = fixture();
    let (_, old_client, _, _, _) = fixture();
    let features = crate::preset::features("head").unwrap();
    setup.preset = "head".into();
    setup.model = ModelRef::new("anthropic", "claude-opus-5-5");
    let mut new = Session::new(&route, &setup, features, None);
    let mut old = new.clone();
    old.use_legacy_summary_scan(true);
    let mut rng = Rng(seed);
    let mut transcript: Vec<Entry> = Vec::new();
    let mut family = "fam-a";
    let mut hold = 0;
    let (mut due, mut quiet) = (0, 0);
    let (mut host_new, mut host_backfill) = (0, 0);
    for step in 1..=160u64 {
        let choice = rng.below(16);
        // Changes to messages the sessions already hold ride on the notice
        // before the new message, as a runner reports them.
        let mut changed: Vec<Entry> = Vec::new();
        match choice {
            0 if transcript.len() > 3 => {
                // A tool call in an older message gets its result.
                if let Some(at) = transcript.iter().position(|entry| {
                    entry.parts.iter().any(|part| {
                        matches!(&part.body, PartBody::Tool(t) if t.status == ToolStatus::Running)
                    })
                }) {
                    let held = &transcript[at];
                    let PartBody::Tool(running) = &held.parts[0].body else {
                        unreachable!()
                    };
                    let mut done = tool(
                        &running.call_id,
                        ToolStatus::Completed,
                        Some(rng.below(200_000)),
                    );
                    done.tokens = Some(PartTokens::tool(rng.below(400), rng.below(60_000)));
                    let entry = Entry::new(
                        held.ordinal,
                        held.mid.clone(),
                        held.role.clone(),
                        held.written_at,
                        vec![done],
                    );
                    transcript[at] = entry.clone();
                    changed.push(entry);
                }
            }
            1 if transcript.len() > 3 => {
                // Attribution backfilled on an older user message.
                if let Some(at) = transcript
                    .iter()
                    .position(|entry| entry.role == Role::User && entry.speaks_for.is_none())
                {
                    transcript[at].speaks_for = Some(
                        serde_json::from_value(
                            serde_json::json!({"agent_id":"agent-a","name":"Helper"}),
                        )
                        .unwrap(),
                    );
                    changed.push(transcript[at].clone());
                }
            }
            2 if !transcript.is_empty() => {
                // Runner counts arrive late for an older message.
                let at = rng.below(transcript.len() as u64) as usize;
                for part in &mut transcript[at].parts {
                    part.tokens = Some(match part.body {
                        PartBody::Tool(_) => PartTokens::tool(rng.below(400), rng.below(60_000)),
                        _ => PartTokens::count(rng.below(40_000)),
                    });
                }
                changed.push(transcript[at].clone());
            }
            3 => {
                family = if family == "fam-a" { "fam-b" } else { "fam-a" };
            }
            4 if transcript.len() > 4 => {
                // A summary run finished: unsummarized history starts later.
                let through = new.summarized_through().unwrap_or(0);
                let newest = transcript.last().unwrap().ordinal;
                if through + 1 < newest {
                    let end = through + 1 + rng.below(newest - through - 1);
                    let sequence = new.summaries.len() as i64 + 1;
                    for session in [&mut new, &mut old] {
                        session
                            .summaries
                            .push(summary(sequence, through + 1, end, &transcript));
                    }
                }
            }
            5 if !new.summaries.is_empty() => {
                // The newest summary is undone: history starts earlier again.
                let len = new.summaries.len() - 1;
                new.summaries.truncate(len);
                old.summaries.truncate(len);
            }
            6 => {
                // A run stays outstanding over the next few notices.
                hold = 1 + rng.below(4);
            }
            7 => {
                settings.execute_threshold_percentage = [45.0, 65.0, 90.0][rng.below(3) as usize];
                settings.commit_clusters = Some(rng.below(3) + 1);
            }
            8 => {
                setup.model = if rng.below(2) == 0 {
                    ModelRef::new("test", "unknown")
                } else {
                    ModelRef::new("anthropic", "claude-opus-5-5")
                };
                let newest = transcript.last().map(cursor);
                setup.newest = newest;
                *new_client.entries.lock().unwrap() = transcript.clone();
                *old_client.entries.lock().unwrap() = transcript.clone();
                let (a, a_log) = crate::test_log::logged_async(new.setup(
                    &new_client,
                    &settings,
                    &route,
                    &setup,
                    features,
                ))
                .await;
                let (b, b_log) = crate::test_log::logged_async(old.setup(
                    &old_client,
                    &settings,
                    &route,
                    &setup,
                    features,
                ))
                .await;
                assert_eq!(format!("{a:?}"), format!("{b:?}"), "Setup step {step}");
                assert_eq!(
                    crate::test_log::without_timings(&a_log),
                    crate::test_log::without_timings(&b_log),
                    "Setup logs at step {step}"
                );
            }
            9 => {
                if let Some(entry) = transcript.iter_mut().find(|entry| {
                    entry.host_parts.is_empty()
                        && entry
                            .parts
                            .iter()
                            .all(|part| matches!(part.body, PartBody::Text { .. }))
                }) {
                    entry.host_parts = entry
                        .parts
                        .iter()
                        .map(|part| HostPart::new(&part.id))
                        .collect();
                    host_backfill += 1;
                    changed.push(entry.clone());
                }
            }
            _ => {}
        }
        let ordinal = transcript.len() as u64 + 1;
        let kind = rng.below(8);
        let parts = match kind {
            0 => vec![tool(&format!("c{ordinal}"), ToolStatus::Running, None)],
            1 => vec![tool(
                &format!("c{ordinal}"),
                ToolStatus::Completed,
                Some(rng.below(100_000)),
            )],
            _ => vec![Part::new(
                "p",
                PartBody::Text {
                    text: "Preserve the prefix. Committed abc1234; run the focused tests. "
                        .repeat(if kind == 2 { 300 } else { 25 })
                        .into(),
                },
            )],
        };
        let role = if kind >= 5 {
            Role::User
        } else {
            Role::Assistant
        };
        let mut entry = Entry::new(ordinal, format!("m{step}-{ordinal}"), role, step, parts);
        if kind >= 3 && rng.below(4) == 0 {
            entry.host_parts = vec![HostPart::new("p")];
            host_new += 1;
        }
        if rng.below(3) == 0 {
            for part in &mut entry.parts {
                part.tokens = Some(match part.body {
                    PartBody::Tool(_) => PartTokens::tool(rng.below(400), rng.below(60_000)),
                    _ => PartTokens::count(rng.below(30_000)),
                });
            }
        }
        transcript.push(entry.clone());
        *new_client.entries.lock().unwrap() = transcript.clone();
        *old_client.entries.lock().unwrap() = transcript.clone();
        let newest = Some(cursor(&entry));
        setup.newest = newest.clone();
        let usage = [10_000, 65_000, 86_000, 96_000][rng.below(4) as usize];
        for session in [&mut new, &mut old] {
            session.conditions.last_prompt_tokens = Some(usage);
            if hold > 0 {
                session.summarizing = true;
            }
        }
        hold = hold.saturating_sub(1);
        let mut entries = changed;
        entries.push(entry);
        let mut a_notice = notice(&new, step, newest.clone());
        a_notice.entries = entries.clone();
        a_notice.token_family = Some(family.into());
        let mut b_notice = notice(&old, step, newest);
        b_notice.entries = entries;
        b_notice.token_family = Some(family.into());

        let (a, a_log) =
            crate::test_log::logged_async(new.notice(&new_client, &settings, a_notice)).await;
        let (b, b_log) =
            crate::test_log::logged_async(old.notice(&old_client, &settings, b_notice)).await;
        due += usize::from(a.is_some());
        quiet += usize::from(a.is_none());
        assert_eq!(
            format!("{a:?}"),
            format!("{b:?}"),
            "request at step {step} (seed {seed:#x})"
        );
        assert_eq!(
            crate::test_log::without_timings(&a_log),
            crate::test_log::without_timings(&b_log),
            "logs at step {step} (seed {seed:#x})"
        );
        assert_eq!(new.floor_pending_for, old.floor_pending_for);
        assert_eq!(new.floor_lifted_for, old.floor_lifted_for);
        assert_eq!(new.summarizing, old.summarizing);
        if hold == 0 {
            new.summarizing = false;
            old.summarizing = false;
        }
    }
    assert!(
        due > 0 && quiet > 0,
        "exercise both summary decisions: {due}/{quiet}"
    );
    assert!(
        host_new > 0 && host_backfill > 0,
        "exercise fresh and backfilled host facts"
    );
}

#[tokio::test]
async fn review_counts_tool_results_backfill_and_summaries_match_the_original_due_check() {
    for seed in [0x51de_cafe_0001u64, 0x0ddb_0a11_0002, 0x7e57_5eed_0003] {
        sequence(seed).await;
    }
}
