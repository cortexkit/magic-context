use super::*;

const NOW: i64 = 1_800_000_000_000;

fn chat() -> (
    Session,
    Client,
    Settings,
    Arc<crate::diagnostics_findings::Events>,
) {
    let (mut session, client, settings) = refusal_fixture();
    let mut db = crate::context_db::ContextDb::in_memory_lab().unwrap();
    db.diagnostics = Arc::new(crate::diagnostics_findings::Events::at_test_time(NOW));
    let evidence = db.diagnostics.clone();
    session.db = Some(Arc::new(db));
    (session, client, settings, evidence)
}

fn seal(session: &mut Session, part: &str) -> View {
    session
        .seal(
            vec![EditOp::Drop {
                mid: "old".into(),
                part: Some(part.into()),
            }],
            &[],
        )
        .expect("an old output can be dropped")
}

async fn report(
    session: &mut Session,
    client: &Client,
    settings: &Settings,
    seq: u64,
    applied: Option<&View>,
    refusals: Vec<Event>,
) {
    let newest = client.entries.lock().unwrap().last().map(cursor);
    let mut request = notice(session, seq, newest);
    request.applied_view = applied.map(View::applied);
    request.events = refusals;
    session.notice(client, settings, request).await;
}

fn refusal(view: &View, refusal: ViewRefusal) -> Event {
    Event::ViewRefused {
        version: view.version,
        refusal,
    }
}

fn assert_refusals(
    evidence: &crate::diagnostics_findings::Events,
    code: &str,
    severity: &str,
    versions: &[u64],
) {
    let findings = evidence.test_findings();
    let finding = findings
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["key"] == serde_json::to_string(&["test", "mock", code]).unwrap())
        .unwrap_or_else(|| panic!("missing {code} evidence: {findings}"));
    assert_eq!(finding["severity"], severity, "{findings}");
    assert_eq!(finding["count"], versions.len(), "{findings}");
    assert_eq!(finding["first_seen_ms"], NOW);
    assert_eq!(
        finding["samples"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (
                s["view_version"].as_u64().unwrap(),
                s["chat_id"].as_str().unwrap(),
                s["code"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        versions
            .iter()
            .map(|&v| (v, "s1", code))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn diagnostics_records_refusals_on_handover_and_reoffer() {
    let (mut session, client, settings, evidence) = chat();
    let first = seal(&mut session, "p");
    *client.refuse.lock().unwrap() = true;
    *client.refusal.lock().unwrap() = Some(ViewRefusal::BadChecksum);
    assert!(!session.publish(&client, first.clone()).await);
    assert_refusals(&evidence, "bad_checksum", "warn", &[first.version]);

    let second = seal(&mut session, "p2");
    *client.lose_apply_answers.lock().unwrap() = 1;
    assert!(session.publish(&client, second.clone()).await);
    assert_refusals(&evidence, "bad_checksum", "warn", &[first.version]);
    session.conditions.last_prompt_tokens = Some(20_000);
    report(&mut session, &client, &settings, 1, None, vec![]).await;
    let offers = client.offered.lock().unwrap();
    assert_eq!(
        offers.iter().map(|v| v.version).collect::<Vec<_>>(),
        [first.version, second.version, second.version]
    );
    assert_refusals(
        &evidence,
        "bad_checksum",
        "warn",
        &[first.version, second.version],
    );
}

#[tokio::test]
async fn diagnostics_records_step_boundary_and_render_refusals_once() {
    let (mut session, client, settings, evidence) = chat();
    let view = seal(&mut session, "p");
    assert!(session.publish(&client, view.clone()).await);
    for _ in 0..2 {
        report(
            &mut session,
            &client,
            &settings,
            1,
            None,
            vec![
                refusal(&view, ViewRefusal::BadSince),
                refusal(
                    &view,
                    ViewRefusal::RenderFailed {
                        mid: Some("old".into()),
                        part: Some("p".into()),
                        field: Some("private runner detail".into()),
                    },
                ),
            ],
        )
        .await;
    }
    assert_refusals(&evidence, "bad_since", "warn", &[view.version]);
    assert_refusals(&evidence, "render_failed", "warn", &[view.version]);
    assert!(!evidence
        .test_findings()
        .to_string()
        .contains("private runner detail"));
}

struct Streak {
    session: Session,
    client: Client,
    settings: Settings,
    evidence: Arc<crate::diagnostics_findings::Events>,
    old: View,
    applied: View,
}

impl Streak {
    async fn new() -> Self {
        let (mut session, client, settings, evidence) = chat();
        let old = seal(&mut session, "p");
        assert!(session.publish(&client, old.clone()).await);
        let applied = seal(&mut session, "p2");
        assert!(session.publish(&client, applied.clone()).await);
        report(&mut session, &client, &settings, 1, Some(&applied), vec![]).await;
        assert_eq!(session.newest_applied, applied.version);
        for seq in 2..=4 {
            report(
                &mut session,
                &client,
                &settings,
                seq,
                Some(&applied),
                vec![refusal(&old, ViewRefusal::BadSince)],
            )
            .await;
        }
        let streak = Self {
            session,
            client,
            settings,
            evidence,
            old,
            applied,
        };
        streak.assert_streak("error");
        streak
    }

    fn assert_streak(&self, severity: &str) {
        assert_refusals(
            &self.evidence,
            "bad_since",
            severity,
            &[self.old.version; 3],
        );
    }

    async fn offer_without_answer(&mut self, part: &str) -> View {
        let view = seal(&mut self.session, part);
        *self.client.lose_apply_answers.lock().unwrap() = 1;
        assert!(self.session.publish(&self.client, view.clone()).await);
        self.assert_streak("error");
        view
    }
}

#[tokio::test]
async fn diagnostics_handover_acceptance_ends_the_streak_but_repeating_the_applied_view_does_not() {
    let mut f = Streak::new().await;
    report(
        &mut f.session,
        &f.client,
        &f.settings,
        5,
        Some(&f.applied),
        vec![],
    )
    .await;
    f.assert_streak("error");
    let accepted = seal(&mut f.session, "queued-a");
    assert!(f.session.publish(&f.client, accepted).await);
    f.assert_streak("warn");
}

#[tokio::test]
async fn diagnostics_an_accepted_reoffer_ends_the_streak() {
    let mut f = Streak::new().await;
    let pending = f.offer_without_answer("queued-a").await;
    report(
        &mut f.session,
        &f.client,
        &f.settings,
        5,
        Some(&f.applied),
        vec![],
    )
    .await;
    let offers = f.client.offered.lock().unwrap();
    assert_eq!(
        offers
            .iter()
            .filter(|v| v.version == pending.version)
            .count(),
        2
    );
    f.assert_streak("warn");
}

#[tokio::test]
async fn diagnostics_a_newly_applied_view_in_a_notice_ends_the_streak() {
    let mut f = Streak::new().await;
    let pending = f.offer_without_answer("queued-a").await;
    let offer_count = f.client.offered.lock().unwrap().len();
    report(
        &mut f.session,
        &f.client,
        &f.settings,
        5,
        Some(&pending),
        vec![],
    )
    .await;
    assert_eq!(f.session.newest_applied, pending.version);
    assert_eq!(
        f.client.offered.lock().unwrap().len(),
        offer_count,
        "recovery came from the notice, not another apply reply"
    );
    f.assert_streak("warn");
}

#[tokio::test]
async fn diagnostics_a_newly_applied_view_does_not_clear_a_streak_if_that_notice_refuses_it_or_a_newer_view(
) {
    for newer in [false, true] {
        let mut f = Streak::new().await;
        let pending = f.offer_without_answer("queued-a").await;
        let refused = if newer {
            f.offer_without_answer("queued-b").await
        } else {
            pending.clone()
        };
        let offer_count = f.client.offered.lock().unwrap().len();
        report(
            &mut f.session,
            &f.client,
            &f.settings,
            5,
            Some(&pending),
            vec![refusal(&refused, ViewRefusal::BadSince)],
        )
        .await;
        assert_eq!(f.client.offered.lock().unwrap().len(), offer_count);
        assert_refusals(
            &f.evidence,
            "bad_since",
            "error",
            &[f.old.version, f.old.version, f.old.version, refused.version],
        );
    }
}

#[tokio::test]
async fn diagnostics_render_failure_in_an_applied_view_notice_does_not_end_the_streak() {
    let mut f = Streak::new().await;
    let pending = f.offer_without_answer("queued-a").await;
    report(
        &mut f.session,
        &f.client,
        &f.settings,
        5,
        Some(&pending),
        vec![refusal(
            &pending,
            ViewRefusal::RenderFailed {
                mid: Some("old".into()),
                part: Some("queued-a".into()),
                field: None,
            },
        )],
    )
    .await;
    f.assert_streak("error");
    assert_refusals(&f.evidence, "render_failed", "warn", &[pending.version]);
}

#[tokio::test]
async fn diagnostics_a_render_failure_of_an_older_view_does_not_hide_a_recovery() {
    let mut f = Streak::new().await;
    let older = f.offer_without_answer("queued-a").await;
    let newer = f.offer_without_answer("queued-b").await;
    report(
        &mut f.session,
        &f.client,
        &f.settings,
        5,
        Some(&newer),
        vec![refusal(
            &older,
            ViewRefusal::RenderFailed {
                mid: Some("old".into()),
                part: Some("queued-a".into()),
                field: None,
            },
        )],
    )
    .await;
    f.assert_streak("warn");
}
