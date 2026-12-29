use super::*;
use crate::reads::Limits;
use cortexkit_role_compaction::read::ReadName;
use cortexkit_role_compaction::ride::RideCause;
use cortexkit_role_compaction::setup::{Limits as Stated, PageLimits, WindowLimits};

fn stated() -> Stated {
    Stated::new()
        .with_page(PageLimits::new().with_max_entries(2).with_max_bytes(100))
        .with_select_max(256)
        .with_window(WindowLimits::new().with_entries(4).with_bytes(1024))
}

#[test]
fn compaction_limits_capability_is_declared() {
    for agent_data in [false, true] {
        let manifest = crate::transport::manifest_for(crate::MODULE_ID, agent_data);
        let claims = &manifest.capabilities.unwrap().provides;
        assert!(cortexkit_role_compaction::provides_limits(claims));
        assert!(claims.iter().any(|claim| claim == "compaction-limits/v1"));
    }
}

#[test]
fn limits_absent_partial_full_and_larger_than_our_request_sizes() {
    let absent = Limits::from_setup(None);
    assert_eq!(absent, Limits::default());
    let request = absent.after(None, None, Detail::Full);
    assert_eq!(
        request.select,
        Select::After {
            after_ordinal: None,
            limit: None
        }
    );
    assert_eq!(request.max_bytes, Some(1 << 20));
    assert_eq!((absent.window_entries, absent.window_bytes), (None, None));
    let partial = Limits::from_setup(Some(&Stated::new().with_select_max(3)));
    assert_eq!(partial.select_max, Some(3));
    assert_eq!(partial.page_entries, None);
    assert_eq!(partial.window_bytes, None);
    let full = Limits::from_setup(Some(&stated()));
    assert_eq!(full.page_entries, Some(2));
    assert_eq!(full.page_bytes, Some(100));
    assert_eq!(full.window_entries, Some(4));
    assert_eq!(full.window_bytes, Some(1024));
    assert_eq!(
        full.after(None, Some(10), Detail::Compact).select,
        Select::After {
            after_ordinal: None,
            limit: Some(2)
        }
    );
    let larger = Limits::from_setup(Some(
        &Stated::new().with_page(PageLimits::new().with_max_bytes(2 << 20)),
    ));
    assert_eq!(
        larger.after(None, None, Detail::Full).max_bytes,
        Some(1 << 20)
    );
}

#[test]
fn compaction_037_wire_vectors_decode() {
    fn vector(name: &str) -> Value {
        let base =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/compaction-0.3.7");
        serde_json::from_slice(&std::fs::read(base.join(name)).unwrap()).unwrap()
    }
    for name in [
        "setup-limits-request.json",
        "setup-limits-legacy-request.json",
    ] {
        let setup: SetupRequest = serde_json::from_value(vector(name)["params"].clone()).unwrap();
        let limits = Limits::from_setup(setup.limits.as_ref());
        assert_eq!(limits.page_entries, Some(512));
        assert_eq!(limits.page_bytes, Some(1 << 20));
        assert_eq!(limits.select_max, Some(256));
        assert_eq!(
            (limits.window_entries, limits.window_bytes),
            (Some(8_000), Some(64 << 20))
        );
    }
    let notice: NoticeRequest =
        serde_json::from_value(vector("notice-window-over-budget-request.json")["params"].clone())
            .unwrap();
    assert_eq!(notice.conditions.window_over_budget, Some(true));
    let ride: RideRequest =
        serde_json::from_value(vector("ride-window-over-budget-request.json")["params"].clone())
            .unwrap();
    assert_eq!(ride.causes, vec![RideCause::WindowOverBudget]);
    for (name, expected) in [
        (
            "entries-unanswered-mids.json",
            ReadName::Mid("message-b".into()),
        ),
        ("entries-unanswered-tags.json", ReadName::Tag(2)),
    ] {
        let page: ReadPage = serde_json::from_value(vector(name)).unwrap();
        assert_eq!(page.unanswered, Some(vec![expected]));
    }
    let refusal: cortexkit_role_compaction::wire::Refusal =
        serde_json::from_value(vector("refusal-select-too-many.json")).unwrap();
    assert_eq!(refusal.code, "invalid_params");
    assert_eq!(refusal.detail.unwrap()["max"], 256);
}

fn pages(client: &Client, entries: &[Entry], size: usize) {
    let mut head = Head::new();
    head.newest = entries.last().map(cursor);
    for chunk in entries.chunks(size) {
        let mut page = ReadPage::new(chunk.to_vec(), head.clone());
        if chunk.last().unwrap().ordinal != entries.last().unwrap().ordinal {
            page.next_after = Some(chunk.last().unwrap().ordinal);
        }
        client.pages.lock().unwrap().push_back(Ok(page));
    }
}

#[tokio::test]
async fn repeated_setup_refreshes_a_tool_result_on_a_later_page() {
    use cortexkit_role_compaction::part::{ToolPart, ToolStatus};

    let (mut session, client, route, mut setup, settings) = fixture();
    let tool = |status| {
        let mut call = ToolPart::new(
            "call",
            "read",
            serde_json::json!({"path":"file.rs"}),
            status,
        );
        if call.status == ToolStatus::Completed {
            call.output_bytes = Some(4096);
        }
        let part = Part::new("result", PartBody::Tool(call)).with_tag(3);
        Entry::new(3, "m3", Role::Assistant, 3, vec![part])
    };
    let mut entries = vec![
        text(1, "m1"),
        assistant_text(2, "m2"),
        tool(ToolStatus::Running),
        text(4, "m4"),
        keep_call(5, "bash"),
        keep_call(6, "bash"),
        keep_call(7, "bash"),
        text(8, "m8"),
    ];
    setup.limits = Some(Stated::new().with_page(PageLimits::new().with_max_entries(2)));
    setup.newest = entries.last().map(cursor);
    pages(&client, &entries, 2);
    session
        .setup(&client, &settings, &route, &setup, session.features)
        .await;
    assert!(session.index_ready);
    assert_eq!(client.reads.lock().unwrap().len(), 4);
    assert_eq!(
        session
            .ctx_reduce(&client, &serde_json::json!({"drop":"3"}))
            .await
            .unwrap(),
        "1 tag stamped."
    );
    entries[2] = tool(ToolStatus::Completed);
    pages(&client, &entries, 2);
    session
        .setup(&client, &settings, &route, &setup, session.features)
        .await;
    assert!(session.index_ready);
    assert_eq!(session.index.at(3).unwrap().digest, entries[2].digest);
    let view = session.build(&settings, None, true, None).0.unwrap();
    assert!(view_edits_message(&view, "m3"));
    assert_eq!(client.reads.lock().unwrap().len(), 8);
}

#[tokio::test]
async fn setup_stops_at_the_first_page_head_while_the_transcript_grows() {
    let (mut session, client, route, mut setup, settings) = fixture();
    let entries: Vec<_> = (1..=9).map(|n| text(n, &format!("m{n}"))).collect();
    setup.limits = Some(stated());
    setup.newest = Some(cursor(&entries[2]));
    for (chunk, newest) in entries.chunks(2).zip([5, 7, 9]) {
        let mut head = Head::new();
        head.newest = Some(cursor(&entries[newest - 1]));
        let mut page = ReadPage::new(chunk.to_vec(), head);
        page.next_after = chunk.last().map(|entry| entry.ordinal);
        client.pages.lock().unwrap().push_back(Ok(page));
    }
    session
        .setup(&client, &settings, &route, &setup, session.features)
        .await;
    assert!(session.index_ready);
    assert_eq!(session.index.cursor(), Some(cursor(&entries[4])));
    assert_eq!(client.reads.lock().unwrap().len(), 3);

    let mut next = notice(&session, 1, Some(cursor(&entries[5])));
    next.entries = vec![entries[5].clone()];
    session.notice(&client, &settings, next).await;
    assert_eq!(session.index.cursor(), Some(cursor(&entries[5])));
    assert_eq!(client.reads.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn repeated_setup_restarts_if_it_finds_a_replaced_message_on_a_later_page() {
    let (mut session, client, route, mut setup, settings) = fixture();
    let mut entries: Vec<_> = (1..=5).map(|n| text(n, &format!("m{n}"))).collect();
    setup.newest = entries.last().map(cursor);
    pages(&client, &entries, 2);
    session
        .setup(&client, &settings, &route, &setup, session.features)
        .await;
    let before = client.reads.lock().unwrap().len();
    assert_eq!(before, 3);

    entries[2] = text(3, "replacement");
    let mut head = Head::new();
    head.newest = setup.newest.clone();
    for chunk in entries[..4].chunks(2) {
        let mut page = ReadPage::new(chunk.to_vec(), head.clone());
        page.next_after = chunk.last().map(|entry| entry.ordinal);
        client.pages.lock().unwrap().push_back(Ok(page));
    }
    pages(&client, &entries, 2);
    session
        .setup(&client, &settings, &route, &setup, session.features)
        .await;
    assert!(session.index_ready);
    assert_eq!(session.index.at(3).unwrap().mid, "replacement");
    let reads = client.reads.lock().unwrap();
    let after: Vec<_> = reads[before..]
        .iter()
        .map(|read| match read.select {
            Select::After { after_ordinal, .. } => after_ordinal,
            _ => panic!("the refresh reads pages in ordinal order"),
        })
        .collect();
    assert_eq!(after, [None, Some(2), None, Some(2), Some(4)]);
}

#[tokio::test]
async fn setup_refuses_a_page_that_repeats_its_continuation_cursor() {
    let (mut session, client, route, mut setup, settings) = fixture();
    let entries: Vec<_> = (1..=3).map(|n| text(n, &format!("m{n}"))).collect();
    let mut head = Head::new();
    head.newest = entries.last().map(cursor);
    setup.newest = head.newest.clone();
    let mut page = ReadPage::new(entries[..2].to_vec(), head);
    page.next_after = Some(2);
    client
        .pages
        .lock()
        .unwrap()
        .extend([Ok(page.clone()), Ok(page)]);

    session
        .setup(&client, &settings, &route, &setup, session.features)
        .await;
    assert!(!session.index_ready);
    assert_eq!(client.reads.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn after_three_pages_obey_setup_limits_and_first_notice_is_delta() {
    let (mut session, client, route, mut setup, settings) = fixture();
    let entries: Vec<_> = (1..=7).map(|n| text(n, &format!("m{n}"))).collect();
    setup.limits = Some(stated());
    setup.newest = Some(cursor(&entries[4]));
    pages(&client, &entries[..5], 2);
    session
        .setup(&client, &settings, &route, &setup, session.features)
        .await;
    assert!(session.index_ready);
    let requests = client.reads.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    for (request, after) in requests.iter().zip([None, Some(2), Some(4)]) {
        assert_eq!(
            request.select,
            Select::After {
                after_ordinal: after,
                limit: Some(2)
            }
        );
        assert_eq!(request.max_bytes, Some(100));
    }
    let mut delta = notice(&session, 1, Some(cursor(&entries[6])));
    delta.entries = entries[5..].to_vec();
    assert!(session.notice(&client, &settings, delta).await.is_none());
    assert_eq!(session.index.entries(), entries.as_slice());
    assert_eq!(
        client.reads.lock().unwrap().len(),
        3,
        "first delta does not replay history"
    );
    setup.limits = None;
    *client.entries.lock().unwrap() = entries;
    setup.newest = client.entries.lock().unwrap().last().map(cursor);
    session
        .setup(&client, &settings, &route, &setup, session.features)
        .await;
    assert_eq!(
        session.limits,
        Limits::default(),
        "each Setup replaces every stated limit"
    );
}

#[tokio::test]
async fn full_after_three_pages_obey_limits_and_next_after() {
    let (_, client, route, _, _) = fixture();
    let entries: Vec<_> = (1..=5).map(|n| text(n, &format!("m{n}"))).collect();
    pages(&client, &entries, 2);
    let got = crate::reads::full_range(
        &client,
        &route.session,
        1,
        6,
        Limits::from_setup(Some(&stated())),
        crate::reads::Purpose::Expand,
        |_| false,
    )
    .await
    .unwrap();
    assert_eq!(got, entries);
    for (request, after) in client
        .reads
        .lock()
        .unwrap()
        .iter()
        .zip([Some(0), Some(2), Some(4)])
    {
        assert_eq!(
            request.select,
            Select::After {
                after_ordinal: after,
                limit: Some(2)
            }
        );
        assert_eq!(request.max_bytes, Some(100));
    }
}

#[tokio::test]
async fn named_600_mids_retry_exact_unanswered_in_order() {
    let (_, client, route, _, _) = fixture();
    // Request order differs from transcript order and must survive continuation.
    let entries: Vec<_> = (1..=600).rev().map(|n| text(n, &format!("m{n}"))).collect();
    let mut first = ReadPage::new(entries[..250].to_vec(), Head::new());
    first.unanswered = Some(
        entries[250..256]
            .iter()
            .map(|e| ReadName::Mid(e.mid.clone()))
            .collect(),
    );
    client.pages.lock().unwrap().extend([
        Ok(first),
        Ok(ReadPage::new(entries[250..256].to_vec(), Head::new())),
        Ok(ReadPage::new(entries[256..512].to_vec(), Head::new())),
        Ok(ReadPage::new(entries[512..].to_vec(), Head::new())),
    ]);
    let got = crate::reads::named(
        &client,
        &route.session,
        entries.iter().map(|e| e.mid.clone()).collect(),
        Limits::from_setup(Some(&stated())),
        |mids| Select::Mids { mids },
    )
    .await
    .unwrap();
    assert_eq!(got, entries);
    let reads = client.reads.lock().unwrap();
    assert_eq!(reads.len(), 4);
    for (request, range) in reads.iter().zip([0..256, 250..256, 256..512, 512..600]) {
        assert_eq!(
            request.select,
            Select::Mids {
                mids: entries[range].iter().map(|e| e.mid.clone()).collect()
            }
        );
    }
}

#[tokio::test]
async fn named_tags_smaller_larger_zero_limits_and_missing_names() {
    for (ceiling, sizes) in [
        (Some(2), vec![2, 2, 1]),
        (Some(1000), vec![5]),
        (None, vec![5]),
    ] {
        let (_, client, route, _, _) = fixture();
        // A missing name not listed as unanswered is not retried.
        for _ in &sizes {
            client
                .pages
                .lock()
                .unwrap()
                .push_back(Ok(ReadPage::new(vec![], Head::new())));
        }
        let limits = Limits {
            select_max: ceiling,
            ..Limits::default()
        };
        assert!(
            crate::reads::by_tags(&client, &route.session, (1..=5).collect(), limits)
                .await
                .unwrap()
                .is_empty()
        );
        let reads = client.reads.lock().unwrap();
        assert_eq!(reads.len(), sizes.len());
        let mut offset = 1;
        for (request, size) in reads.iter().zip(sizes) {
            assert_eq!(
                request.select,
                Select::Tags {
                    tags: (offset..offset + size).collect()
                }
            );
            offset += size;
        }
    }
    let (_, client, route, _, _) = fixture();
    let mut page = ReadPage::new(vec![text(1, "m1")], Head::new());
    page.unanswered = Some(vec![ReadName::Tag(3), ReadName::Tag(2)]);
    client.pages.lock().unwrap().extend([
        Ok(page),
        Ok(ReadPage::new(
            vec![text(3, "m3"), text(2, "m2")],
            Head::new(),
        )),
    ]);
    let got = crate::reads::by_tags(&client, &route.session, vec![1, 3, 2], Limits::default())
        .await
        .unwrap();
    assert_eq!(
        got.iter().map(|e| e.ordinal).collect::<Vec<_>>(),
        vec![1, 3, 2]
    );
    assert_eq!(
        client.reads.lock().unwrap()[1].select,
        Select::Tags { tags: vec![3, 2] }
    );
    let zero = Limits {
        select_max: Some(0),
        ..Limits::default()
    };
    assert!(
        crate::reads::by_tags(&client, &route.session, vec![1], zero)
            .await
            .is_err()
    );
    assert_eq!(client.reads.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn runner_fault_empty_continuing_page_fails_compact_and_full_reads_once() {
    let capture = crate::test_log::capture();
    for compact in [true, false] {
        let (mut session, client, _, _, _) = fixture();
        let mut page = ReadPage::new(vec![], Head::new());
        page.next_after = Some(9);
        client.pages.lock().unwrap().push_back(Ok(page));
        if compact {
            assert!(!session.read_until_from(&client, None, true, Some(7)).await);
        } else {
            assert!(crate::reads::full_range(
                &client,
                &session.key,
                8,
                20,
                Limits::default(),
                crate::reads::Purpose::Expand,
                |_| false
            )
            .await
            .is_err());
        }
        assert_eq!(client.reads.lock().unwrap().len(), 1);
    }
    let log = capture.text();
    let faults: Vec<_> = log
        .lines()
        .filter(|line| line.contains("empty read page"))
        .collect();
    assert_eq!(faults.len(), 2);
    assert!(faults
        .iter()
        .all(|line| line.contains("WARN") && line.contains("s1") && line.contains('7')));
}

#[tokio::test]
async fn runner_fault_named_all_unanswered_after_retry_fails_for_mids_and_tags() {
    let capture = crate::test_log::capture();
    for mids in [true, false] {
        let (_, client, route, _, _) = fixture();
        let mut page = ReadPage::new(vec![], Head::new());
        page.unanswered = Some(if mids {
            vec![ReadName::Mid("m1".into())]
        } else {
            vec![ReadName::Tag(1)]
        });
        client
            .pages
            .lock()
            .unwrap()
            .extend([Ok(page.clone()), Ok(page)]);
        if mids {
            assert!(crate::reads::named(
                &client,
                &route.session,
                vec!["m1".to_owned()],
                Limits::default(),
                |mids| Select::Mids { mids }
            )
            .await
            .is_err());
        } else {
            assert!(
                crate::reads::by_tags(&client, &route.session, vec![1], Limits::default())
                    .await
                    .is_err()
            );
        }
        assert_eq!(client.reads.lock().unwrap().len(), 2);
    }
    assert_eq!(
        capture
            .text()
            .lines()
            .filter(|line| line.contains("WARN")
                && line.contains("s1")
                && line.contains("left names unanswered after their retry"))
            .count(),
        2
    );
}

#[tokio::test]
async fn window_flag_logs_once_per_crossing_without_index_bytes_and_changes_no_policy() {
    let capture = crate::test_log::capture();
    let (mut session, client, _, _, settings) = fixture();
    session.features.summarizer = true;
    session.index.extend([text(1, "one")]);
    session.index_ready = true;
    session.limits = Limits::from_setup(Some(&stated()));
    // Settle the ordinary first-render reason before testing a budget signal.
    let view = shown_head(&mut session, &settings);
    let version = view.version;
    session.accept(view);
    session.runner_holds(version);
    let applied = session
        .latest
        .as_ref()
        .map(|v| AppliedView::new(v.version, v.checksum.clone()));
    session.settle_unconfirmed(applied.as_ref(), &[]);
    let before = serde_json::to_value(session.durable()).unwrap();
    for (i, flag) in [Some(true), Some(true), None, Some(true)]
        .into_iter()
        .enumerate()
    {
        let mut n = notice(&session, i as u64 + 1, session.index.cursor());
        n.conditions.window_over_budget = flag;
        n.applied_view = session.latest.as_ref().map(|v| {
            cortexkit_role_compaction::view::AppliedView::new(v.version, v.checksum.clone())
        });
        n.entries = session.index.entries().to_vec();
        assert!(
            session.notice(&client, &settings, n).await.is_none(),
            "no summary trigger"
        );
        assert!(
            !session.rebuild_permitted(&settings),
            "no rebuild permission"
        );
        assert_eq!(session.cut, None);
        assert!(client.offered.lock().unwrap().is_empty(), "no view");
    }
    // Conditions record the runner's latest report; the flag changes no policy state.
    session.conditions.window_over_budget = None;
    assert_eq!(serde_json::to_value(session.durable()).unwrap(), before);
    let log = capture.text();
    let crossings: Vec<_> = log
        .lines()
        .filter(|line| {
            line.contains("INFO")
                && line.contains("window_over_budget (None means no bound stated)")
        })
        .collect();
    assert_eq!(crossings.len(), 2);
    assert!(crossings.iter().all(|line| line.ends_with(
        "ck-mc: session: window_over_budget (None means no bound stated) session=s1 entry_count=1 max_entries=Some(4) max_bytes=Some(1024)"
    )), "{log}");
    let mut ride = RideRequest::new(
        vec![RideCause::WindowOverBudget],
        1000,
        session.conditions.clone(),
    );
    ride.applied_view = session
        .latest
        .as_ref()
        .map(|v| cortexkit_role_compaction::view::AppliedView::new(v.version, v.checksum.clone()));
    assert!(
        session.ride(&settings, &ride).is_none(),
        "nothing is valid without an independent rebuild reason"
    );
    let (mut session, _, _, _, _) = fixture();
    let dir = scratch_dir("window-budget");
    with_docs(&mut session, dir.path());
    session.features.summarizer = true;
    session.index.extend([text(1, "one")]);
    session.index_ready = true;
    session.head_stale = true;
    ride.conditions = session.conditions.clone();
    ride.applied_view = None;
    assert!(
        session.ride(&settings, &ride).is_some(),
        "independently due work still lands"
    );
}

#[tokio::test]
async fn flag_without_a_stated_window_budget_logs_fault_and_still_does_nothing() {
    let capture = crate::test_log::capture();
    let (mut session, client, _, _, settings) = fixture();
    session.index_ready = true;
    let mut n = notice(&session, 1, None);
    n.conditions.window_over_budget = Some(true);
    assert!(session.notice(&client, &settings, n).await.is_none());
    assert!(client.offered.lock().unwrap().is_empty());
    assert!(!session.rebuild_permitted(&settings));
    let log = capture.text();
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("INFO")
                && line.contains("window_over_budget (None means no bound stated)")
                && line.contains("max_entries=None max_bytes=None"))
            .count(),
        1
    );
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("WARN") && line.contains("without a stated window budget"))
            .count(),
        1
    );
}

#[tokio::test]
async fn named_mids_and_tags_use_stated_select_max_or_256_if_absent() {
    for mids in [true, false] {
        for (ceiling, count, sizes) in [
            (Some(2), 5, vec![2, 2, 1]),
            (Some(1000), 600, vec![600]),
            (None, 600, vec![256, 256, 88]),
        ] {
            let (_, client, route, _, _) = fixture();
            for _ in &sizes {
                client
                    .pages
                    .lock()
                    .unwrap()
                    .push_back(Ok(ReadPage::new(vec![], Head::new())));
            }
            let limits = Limits {
                select_max: ceiling,
                ..Limits::default()
            };
            if mids {
                crate::reads::named(
                    &client,
                    &route.session,
                    (1..=count).map(|n| format!("m{n}")).collect(),
                    limits,
                    |mids| Select::Mids { mids },
                )
                .await
                .unwrap();
            } else {
                crate::reads::by_tags(&client, &route.session, (1..=count).collect(), limits)
                    .await
                    .unwrap();
            }
            let reads = client.reads.lock().unwrap();
            assert_eq!(reads.len(), sizes.len());
            let mut offset = 1;
            for (request, size) in reads.iter().zip(sizes) {
                let expected = if mids {
                    Select::Mids {
                        mids: (offset..offset + size).map(|n| format!("m{n}")).collect(),
                    }
                } else {
                    Select::Tags {
                        tags: (offset..offset + size).collect(),
                    }
                };
                assert_eq!(request.select, expected);
                offset += size;
            }
        }
    }
}

#[tokio::test]
async fn named_all_unanswered_retries_once_for_mids_and_tags() {
    for mids in [true, false] {
        let (_, client, route, _, _) = fixture();
        let mut page = ReadPage::new(vec![], Head::new());
        page.unanswered = Some(if mids {
            vec![ReadName::Mid("m1".into())]
        } else {
            vec![ReadName::Tag(1)]
        });
        let entry = text(1, "m1");
        client.pages.lock().unwrap().extend([
            Ok(page),
            Ok(ReadPage::new(vec![entry.clone()], Head::new())),
        ]);
        let entries = if mids {
            crate::reads::named(
                &client,
                &route.session,
                vec!["m1".into()],
                Limits::default(),
                |mids| Select::Mids { mids },
            )
            .await
            .unwrap()
        } else {
            crate::reads::by_tags(&client, &route.session, vec![1], Limits::default())
                .await
                .unwrap()
        };
        assert_eq!(entries, vec![entry]);
        let reads = client.reads.lock().unwrap();
        assert_eq!(reads.len(), 2);
        assert_eq!(reads[0], reads[1]);
    }
}

#[tokio::test]
async fn named_repeated_unanswered_refuses_even_when_reply_makes_progress() {
    for mids in [true, false] {
        let (_, client, route, _, _) = fixture();
        let mut first = ReadPage::new(vec![text(1, "m1")], Head::new());
        first.unanswered = Some(if mids {
            vec![ReadName::Mid("m3".into()), ReadName::Mid("m2".into())]
        } else {
            vec![ReadName::Tag(3), ReadName::Tag(2)]
        });
        let mut retry = ReadPage::new(vec![text(3, "m3")], Head::new());
        retry.unanswered = Some(if mids {
            vec![ReadName::Mid("m2".into())]
        } else {
            vec![ReadName::Tag(2)]
        });
        client.pages.lock().unwrap().extend([
            Ok(first),
            Ok(retry),
            Ok(ReadPage::new(vec![text(2, "m2")], Head::new())),
        ]);
        let error = if mids {
            crate::reads::named(
                &client,
                &route.session,
                vec!["m1".into(), "m3".into(), "m2".into()],
                Limits::default(),
                |mids| Select::Mids { mids },
            )
            .await
            .unwrap_err()
            .message
        } else {
            crate::reads::by_tags(&client, &route.session, vec![1, 3, 2], Limits::default())
                .await
                .unwrap_err()
        };
        assert!(error.contains("unanswered after their retry"), "{error}");
        assert_eq!(
            client.reads.lock().unwrap().len(),
            2,
            "never ask a name a third time"
        );
    }
}

#[tokio::test]
async fn named_runner_fault_in_a_view_build_warns_only_once() {
    let capture = crate::test_log::capture();
    let (mut session, client, _, _, settings) = fixture();
    let entries = vec![super::named_read_tests::image_result(1)];
    super::named_read_tests::hold_compact_images(&mut session, &entries);
    let mut page = ReadPage::new(vec![], Head::new());
    page.unanswered = Some(vec![ReadName::Mid(entries[0].mid.clone())]);
    client
        .pages
        .lock()
        .unwrap()
        .extend([Ok(page.clone()), Ok(page)]);
    session.build_now(&client, &settings).await;
    assert_eq!(client.reads.lock().unwrap().len(), 2);
    assert!(session.image_outputs.is_empty());
    assert_eq!(
        capture
            .text()
            .lines()
            .filter(|line| line.contains("WARN"))
            .count(),
        1
    );
}
