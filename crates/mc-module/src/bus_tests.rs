//! The `docs_proposal` notice: its subject, headers and digest, and the
//! outbox rounds that publish it once and only while its proposal is
//! pending.

use std::sync::atomic::AtomicUsize;

use super::*;
use crate::docs_proposals::tests::proposed;
use crate::dreamer::tasks::maintain_docs::tests::PROJECT;
use crate::dreamer_joined_tests::proposal_tests::flow_read;

/// A publisher that records what it was given.
#[derive(Default)]
struct Recording {
    sent: Mutex<Vec<(String, String, ContentDigest, Headers)>>,
    fail: AtomicBool,
    lose_ack: AtomicBool,
}

#[async_trait]
impl EventPublisher for Recording {
    async fn publish(
        &self,
        subject: &str,
        id: &str,
        digest: ContentDigest,
        headers: Headers,
    ) -> Result<PublishReceipt, String> {
        if self.fail.load(Ordering::Relaxed) {
            return Err("nats_publish_failed".into());
        }
        let mut sent = self.sent.lock().unwrap();
        sent.push((subject.into(), id.into(), digest, headers));
        if self.lose_ack.load(Ordering::Relaxed) {
            return Err("ack_lost".into());
        }
        Ok(PublishReceipt::new(sent.len() as u64, false))
    }
}

/// A publisher onto the in-memory bus, as JetStream takes a notice.
struct Memory(cortexkit_bus_inmemory::InMemoryBus);

#[async_trait]
impl EventPublisher for Memory {
    async fn publish(
        &self,
        subject: &str,
        id: &str,
        digest: ContentDigest,
        headers: Headers,
    ) -> Result<PublishReceipt, String> {
        Stream::publish(&self.0, subject, id, digest, headers)
            .await
            .map_err(|error| error.to_string())
    }
}

fn account() -> AccountNames {
    AccountNames::derive("box_test").unwrap()
}

async fn publish_pending_without_heads(
    db: &ContextDb,
    account: &AccountNames,
    publisher: &impl EventPublisher,
) -> Result<usize, String> {
    publish_pending(db, account, publisher, &ProjectHeads::default()).await
}

async fn publish_without_heads(notices: &DocsNotices, db: &ContextDb) {
    notices
        .publish_with_heads(db, std::future::ready(Ok(ProjectHeads::default())))
        .await;
}

#[test]
fn a_notice_carries_only_its_declared_headers() {
    let (fixture, id) = proposed();
    let proposal = fixture.proposal(id);
    let headers = notice_headers(&proposal, Some("agent_alfonso")).unwrap();
    assert_eq!(
        headers.keys().map(String::as_str).collect::<Vec<_>>(),
        crate::docs_proposals::EVENT_HEADERS
    );
    assert_eq!(headers["agent"], "agent_alfonso");
    assert_eq!(headers["event_key"], format!("{PROJECT}:{id}"));
    assert_eq!(headers["project_id"], PROJECT);
}

#[tokio::test]
async fn a_notice_names_the_event_and_carries_the_digest_events_get_serves() {
    let (fixture, id) = proposed();
    let proposal = fixture.proposal(id);
    let notice = notice(&account(), &proposal, Some("agent_alfonso")).unwrap();
    assert_eq!(
        notice.subject,
        "ck.box_test.event.magic-context.docs_proposal.v1"
    );
    assert_eq!(notice.id, format!("{PROJECT}:{id}"));
    let served = flow_read(
        &fixture.db,
        PROJECT,
        &json!({"method": "events_get", "params": {
            "event_key": notice.id, "event_name": "docs_proposal", "version": 1,
        }}),
    )
    .await
    .unwrap();
    assert_eq!(notice.digest.to_string(), served["result"]["digest"]);
    assert_eq!(
        notice.digest,
        ContentDigest::of_bytes(served["result"]["body"].as_str().unwrap().as_bytes())
    );
}

#[tokio::test]
async fn a_pending_proposal_is_published_once_and_marked() {
    let (fixture, id) = proposed();
    let publisher = Recording::default();
    assert_eq!(
        publish_pending_without_heads(&fixture.db, &account(), &publisher)
            .await
            .unwrap(),
        1
    );
    let published_at = fixture.proposal(id).published_at;
    assert!(published_at.is_some());
    assert_eq!(
        publish_pending_without_heads(&fixture.db, &account(), &publisher)
            .await
            .unwrap(),
        0,
        "a sent notice is not sent again"
    );
    {
        let sent = publisher.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1, format!("{PROJECT}:{id}"));
    }
    // events_get reports when it went out.
    let served = get_proposal_event(&fixture.db, PROJECT, PROJECT, id)
        .await
        .unwrap();
    assert_eq!(served["published_at"], json!(published_at));
}

const JOINED_PROJECT: &str = "pj-joined";

async fn get_proposal_event(
    db: &ContextDb,
    key_project: &str,
    head_project: &str,
    id: i64,
) -> Result<Value, subc_protocol::ErrorBody> {
    flow_read(
        db,
        head_project,
        &json!({"method": "events_get", "params": {
            "event_key": format!("{key_project}:{id}"), "event_name": "docs_proposal", "version": 1,
        }}),
    )
    .await
    .map(|mut reply| reply["result"].take())
}

#[tokio::test]
async fn fleet_join_publishes_an_unsent_proposal_once_under_the_new_project() {
    let (fixture, id) = proposed();
    let publisher = Recording::default();
    crate::legacy_projects::joins::apply_project_join_for_test(
        &fixture.db,
        PROJECT,
        JOINED_PROJECT,
    );
    fixture.db.with_connection(|conn| {
        assert!(proposals::pending_of(conn, PROJECT).unwrap().is_none());
        assert_eq!(
            proposals::pending_of(conn, JOINED_PROJECT)
                .unwrap()
                .unwrap()
                .id,
            id
        );
    });
    assert_eq!(
        publish_pending_without_heads(&fixture.db, &account(), &publisher)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        publish_pending_without_heads(&fixture.db, &account(), &publisher)
            .await
            .unwrap(),
        0
    );
    let served = get_proposal_event(&fixture.db, JOINED_PROJECT, JOINED_PROJECT, id)
        .await
        .unwrap();
    let sent = publisher.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1, format!("{JOINED_PROJECT}:{id}"));
    assert_eq!(sent[0].3["project_id"], JOINED_PROJECT);
    let body = served["body"].as_str().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap()["project_id"],
        JOINED_PROJECT
    );
    assert_eq!(ContentDigest::of_bytes(body.as_bytes()), sent[0].2);
}

#[tokio::test]
async fn fleet_join_keeps_a_published_proposals_original_event_readable() {
    let (fixture, id) = proposed();
    let publisher = Recording::default();
    assert_eq!(
        publish_pending_without_heads(&fixture.db, &account(), &publisher)
            .await
            .unwrap(),
        1
    );
    let before = get_proposal_event(&fixture.db, PROJECT, PROJECT, id)
        .await
        .unwrap();
    crate::legacy_projects::joins::apply_project_join_for_test(
        &fixture.db,
        PROJECT,
        JOINED_PROJECT,
    );
    assert_eq!(fixture.proposal(id).project, JOINED_PROJECT);
    assert_eq!(
        get_proposal_event(&fixture.db, PROJECT, JOINED_PROJECT, id)
            .await
            .unwrap(),
        before
    );
    let new_key = get_proposal_event(&fixture.db, JOINED_PROJECT, JOINED_PROJECT, id)
        .await
        .unwrap();
    assert_eq!(new_key["event_key"], format!("{JOINED_PROJECT}:{id}"));
    assert_eq!(new_key["body"], before["body"]);
    assert_eq!(
        new_key["digest"],
        publisher.sent.lock().unwrap()[0].2.to_string()
    );
    assert_eq!(
        get_proposal_event(&fixture.db, "pj-unrelated", JOINED_PROJECT, id)
            .await
            .unwrap_err()
            .code,
        "event_not_visible"
    );
    assert_eq!(
        publish_pending_without_heads(&fixture.db, &account(), &publisher)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn fleet_join_stales_only_the_source_when_both_projects_have_pending_proposals() {
    let (fixture, id) = proposed();
    let target = fixture.db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO docs_proposals(project, created_at, checkout, base_commit,
                changes_json, dropped_json, status, status_at, body)
             VALUES (?1, 1, '/absent', 'tip', '[]', '[]', 'pending', 1, '{}')",
            [JOINED_PROJECT],
        )
        .unwrap();
        conn.last_insert_rowid()
    });
    crate::legacy_projects::joins::apply_project_join_for_test(
        &fixture.db,
        PROJECT,
        JOINED_PROJECT,
    );
    let source = fixture.proposal(id);
    assert_eq!(source.project, JOINED_PROJECT);
    assert_eq!(source.status, proposals::STALE);
    assert!(source.status_at > source.created_at);
    assert_eq!(fixture.proposal(target).status, proposals::PENDING);
    let publisher = Recording::default();
    assert_eq!(
        publish_pending_without_heads(&fixture.db, &account(), &publisher)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        publisher.sent.lock().unwrap()[0].1,
        format!("{JOINED_PROJECT}:{target}")
    );
    assert!(fixture.proposal(id).published_at.is_none());
}

struct MoveDuringPublish<'a> {
    db: &'a ContextDb,
    sent: Recording,
    lose_ack: bool,
}

#[async_trait]
impl EventPublisher for MoveDuringPublish<'_> {
    async fn publish(
        &self,
        subject: &str,
        id: &str,
        digest: ContentDigest,
        headers: Headers,
    ) -> Result<PublishReceipt, String> {
        let receipt = self.sent.publish(subject, id, digest, headers).await?;
        crate::legacy_projects::joins::apply_project_join_for_test(
            self.db,
            PROJECT,
            JOINED_PROJECT,
        );
        if self.lose_ack {
            return Err("ack_lost".into());
        }
        Ok(receipt)
    }
}

#[tokio::test]
async fn fleet_join_an_in_flight_or_lost_ack_does_not_suppress_the_corrected_notice() {
    for lose_ack in [false, true] {
        let (fixture, id) = proposed();
        let racing = MoveDuringPublish {
            db: &fixture.db,
            sent: Recording::default(),
            lose_ack,
        };
        let first = publish_pending_without_heads(&fixture.db, &account(), &racing).await;
        assert_eq!(
            first,
            if lose_ack {
                Err("ack_lost".into())
            } else {
                Ok(1)
            }
        );
        assert_eq!(fixture.proposal(id).published_at, None);

        let publisher = Recording::default();
        assert_eq!(
            publish_pending_without_heads(&fixture.db, &account(), &publisher)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            publish_pending_without_heads(&fixture.db, &account(), &publisher)
                .await
                .unwrap(),
            0
        );
        assert!(fixture.proposal(id).published_at.is_some());
        let old = get_proposal_event(&fixture.db, PROJECT, JOINED_PROJECT, id)
            .await
            .unwrap();
        let new = get_proposal_event(&fixture.db, JOINED_PROJECT, JOINED_PROJECT, id)
            .await
            .unwrap();
        assert_ne!(
            old["digest"],
            racing.sent.sent.lock().unwrap()[0].2.to_string()
        );
        let sent = publisher.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1, format!("{JOINED_PROJECT}:{id}"));
        assert_eq!(new["digest"], sent[0].2.to_string());
    }
}

#[tokio::test]
async fn the_in_memory_bus_takes_the_notice_and_a_retry_is_a_duplicate() {
    use cortexkit_bus_inmemory::{InMemoryBus, InMemoryConfig};
    let (fixture, id) = proposed();
    let bus = Memory(InMemoryBus::new(InMemoryConfig::default()));
    assert_eq!(
        publish_pending_without_heads(&fixture.db, &account(), &bus)
            .await
            .unwrap(),
        1
    );
    // A notice sent again after a crash before its row was marked is the
    // same message to the bus.
    let notice = notice(&account(), &fixture.proposal(id), None).unwrap();
    let receipt = bus
        .publish(&notice.subject, &notice.id, notice.digest, notice.headers)
        .await
        .unwrap();
    assert!(receipt.duplicate());
}

#[tokio::test]
async fn a_proposal_that_stopped_being_pending_is_never_sent() {
    let (fixture, id) = proposed();
    fixture
        .repo
        .write(&[("STRUCTURE.md", "# Structure\n\nChanged by hand.\n")]);
    let publisher = Recording::default();
    assert_eq!(
        publish_pending_without_heads(&fixture.db, &account(), &publisher)
            .await
            .unwrap(),
        0
    );
    assert!(publisher.sent.lock().unwrap().is_empty());
    let proposal = fixture.proposal(id);
    assert_eq!(proposal.status, "stale");
    assert_eq!(proposal.published_at, None);
}

/// Sessions over a shared recording publisher, or none while `down`.
struct Sessions {
    publisher: Arc<Recording>,
    down: AtomicBool,
    opened: AtomicUsize,
}

struct Shared(Arc<Recording>);

#[async_trait]
impl EventPublisher for Shared {
    async fn publish(
        &self,
        subject: &str,
        id: &str,
        digest: ContentDigest,
        headers: Headers,
    ) -> Result<PublishReceipt, String> {
        self.0.publish(subject, id, digest, headers).await
    }
}

#[async_trait]
impl SessionFactory for Sessions {
    async fn open(&self) -> Result<BusSession, String> {
        if self.down.load(Ordering::Relaxed) {
            return Err("ckbus_refused".into());
        }
        self.opened.fetch_add(1, Ordering::Relaxed);
        Ok(BusSession::fixed(
            account(),
            Box::new(Shared(self.publisher.clone())),
        ))
    }

    async fn replace(
        &self,
        _session: &mut BusSession,
        _probe: SocketProbe,
    ) -> Result<bool, String> {
        Ok(true)
    }
}

fn docs_publisher() -> (Arc<Sessions>, DocsNotices) {
    let sessions = Arc::new(Sessions {
        publisher: Arc::new(Recording::default()),
        down: AtomicBool::new(false),
        opened: AtomicUsize::new(0),
    });
    let notices = DocsNotices::with_factory(sessions.clone());
    (sessions, notices)
}

fn fleet(agents: Value) -> Option<Result<Vec<u8>, crate::client::EntorhinalRefusal>> {
    Some(Ok(serde_json::to_vec(&json!({"result": {
        "incarnation": "0123456789abcdef", "generation": 1, "logPosition": 1,
        "token": "0123456789abcdef:1", "unchanged": false, "agents": agents,
    }}))
    .unwrap()))
}

#[tokio::test]
async fn keeper_list_publishes_only_to_a_unique_head_and_retries_the_same_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let (sessions, notices) = docs_publisher();
    daily_list::on_tick(&db, "2026-12-10".parse().unwrap(), |_| false).unwrap();
    notices
        .publish_keeper(&db, async {
            panic!("a fresh disabled keeper has no event work")
        })
        .await;
    assert_eq!(sessions.opened.load(Ordering::Relaxed), 0);

    for (count, date) in [(0, "2026-12-10"), (1, "2026-12-11"), (2, "2026-12-12")] {
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO keeper_list_items(project_id,pass_date,kind,payload_json)
             VALUES ('p',?1,'undecided','{\"id\":1,\"reason\":\"no proof\"}')",
                [date],
            )
        })
        .unwrap();
        daily_list::seal(&db, "p", date.parse().unwrap(), true).unwrap();
        let agents = (0..count)
            .map(|id| json!({"agentId":format!("head-{id}"),"role":"head","project":{"id":"p"}}));
        let mut agents = agents.collect::<Vec<_>>();
        agents.push(json!({"agentId":"foreign","role":"head","project":{"id":"other"}}));
        agents.push(json!({"agentId":"worker","role":"worker","project":{"id":"p"}}));
        let heads = || std::future::ready(heads::decode_answer(fleet(json!(agents))));
        let key = format!("p:{date}");
        let request = json!({"method": "events_get", "params": {
            "event_key":key,"event_name":"memory_keeper_list","version":1,
        }});
        // The reader uses the current head even if there was none at publication.
        let get = || flow_read(&db, "p", &request);
        sessions.publisher.lose_ack.store(true, Ordering::Relaxed);
        notices.publish_keeper(&db, heads()).await;
        assert_eq!(
            get().await.unwrap()["result"]["publication_state"],
            "pending"
        );
        sessions.publisher.lose_ack.store(false, Ordering::Relaxed);
        notices.publish_keeper(&db, heads()).await;
        notices
            .publish_keeper(&db, async {
                panic!("published rows should not look up heads again")
            })
            .await;
        let served = &get().await.unwrap()["result"];
        assert_eq!(served["publication_state"], "published");
        let expected = ContentDigest::of_bytes(served["body"].as_str().unwrap().as_bytes());
        assert_eq!(served["digest"], expected.to_string());
        let mut sent = sessions.publisher.sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        for (subject, id, digest, headers) in sent.drain(..) {
            assert_eq!(
                subject,
                "ck.box_test.event.magic-context.memory_keeper_list.v1"
            );
            assert_eq!(id, key);
            assert_eq!(digest, expected);
            assert_eq!(headers["event_key"], key);
            assert_eq!(headers["project_id"], "p");
            assert_eq!(
                headers.get("agent").map(String::as_str),
                (count == 1).then_some("head-0")
            );
            assert_eq!(headers.len(), if count == 1 { 3 } else { 2 });
        }
    }
}

#[tokio::test]
async fn docs_notice_names_the_only_live_head_of_its_project() {
    let (fixture, id) = proposed();
    let (sessions, notices) = docs_publisher();
    let answer = fleet(json!([
        {"agentId": "agent_head", "role": "head", "project": {"id": PROJECT}},
        {"agentId": "agent_other", "role": "head", "project": {"id": "pj-other"}},
        {"agentId": "agent_workspace", "role": "workspace_head", "project": {"id": PROJECT}},
        {"agentId": "agent_unplaced", "role": "head"},
    ]));
    notices
        .publish_with_heads(&fixture.db, async { heads::decode_answer(answer) })
        .await;
    let sent = sessions.publisher.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].3["agent"], "agent_head");
    assert_eq!(sent[0].3["project_id"], PROJECT);
    assert!(fixture.proposal(id).published_at.is_some());
}

#[tokio::test]
async fn docs_notice_omits_agent_when_no_head_is_home_there() {
    let (fixture, id) = proposed();
    let (sessions, notices) = docs_publisher();
    let answer = fleet(json!([
        {"agentId": "agent_assistant", "role": "assistant", "project": {"id": PROJECT}},
        {"agentId": "agent_other", "role": "head", "project": {"id": "pj-other"}},
    ]));
    notices
        .publish_with_heads(&fixture.db, async { heads::decode_answer(answer) })
        .await;
    assert!(fixture.proposal(id).published_at.is_some());
    notices
        .publish_with_heads(&fixture.db, async { panic!("a sent row needs no lookup") })
        .await;
    let sent = sessions.publisher.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].3.contains_key("agent"));
}

#[tokio::test]
async fn docs_notice_omits_agent_when_several_heads_are_home_there() {
    let (fixture, id) = proposed();
    let (sessions, notices) = docs_publisher();
    let answer = fleet(json!([
        {"agentId": "agent_one", "role": "head", "project": {"id": PROJECT}},
        {"agentId": "agent_two", "role": "head", "project": {"id": PROJECT}},
        {"agentId": "agent_three", "role": "head", "project": {"id": PROJECT}},
    ]));
    notices
        .publish_with_heads(&fixture.db, async { heads::decode_answer(answer) })
        .await;
    assert!(fixture.proposal(id).published_at.is_some());
    let sent = sessions.publisher.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].3.contains_key("agent"));
}

#[tokio::test]
async fn docs_notice_waits_when_entorhinal_does_not_answer_or_refuses() {
    let (fixture, id) = proposed();
    let (sessions, notices) = docs_publisher();
    let log = crate::test_log::capture();
    for (round, answer) in [
        None,
        Some(Err(crate::client::EntorhinalRefusal {
            code: "not_ready".into(),
            message: "not ready".into(),
            detail: None,
        })),
        Some(Ok(br#"{"result":{"unchanged":true}}"#.to_vec())),
    ]
    .into_iter()
    .enumerate()
    {
        notices
            .publish_with_heads(&fixture.db, async { heads::decode_answer(answer) })
            .await;
        assert_eq!(fixture.proposal(id).published_at, None);
        assert!(sessions.publisher.sent.lock().unwrap().is_empty());
        assert_eq!(
            log.count("docs proposal notices wait unsent until Entorhinal answers"),
            round + 1
        );
    }
    let answer = fleet(json!([
        {"agentId": "agent_recovered", "role": "head", "project": {"id": PROJECT}},
    ]));
    notices
        .publish_with_heads(&fixture.db, async { heads::decode_answer(answer) })
        .await;
    assert!(fixture.proposal(id).published_at.is_some());
    let sent = sessions.publisher.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].3["agent"], "agent_recovered");
}

#[tokio::test]
async fn docs_notice_retry_after_a_lost_ack_uses_the_head_of_the_new_round() {
    let (fixture, id) = proposed();
    let (sessions, notices) = docs_publisher();
    let body = fixture.proposal(id).body;
    sessions.publisher.lose_ack.store(true, Ordering::Relaxed);
    for agent in ["agent_previous", "agent_replacement"] {
        let answer = fleet(json!([
            {"agentId": agent, "role": "head", "project": {"id": PROJECT}},
        ]));
        notices
            .publish_with_heads(&fixture.db, async { heads::decode_answer(answer) })
            .await;
        if agent == "agent_previous" {
            assert_eq!(fixture.proposal(id).published_at, None);
            sessions.publisher.lose_ack.store(false, Ordering::Relaxed);
        }
    }
    let sent = sessions.publisher.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].3["agent"], "agent_previous");
    assert_eq!(sent[1].3["agent"], "agent_replacement");
    assert_eq!(sent[0].1, sent[1].1);
    assert_eq!(sent[0].2, sent[1].2);
    assert_eq!(fixture.proposal(id).body, body);
    assert!(fixture.proposal(id).published_at.is_some());
}

#[tokio::test]
async fn a_bus_that_is_down_leaves_the_row_unsent_until_a_later_round() {
    let (fixture, id) = proposed();
    let sessions = Arc::new(Sessions {
        publisher: Arc::new(Recording::default()),
        down: AtomicBool::new(true),
        opened: AtomicUsize::new(0),
    });
    let notices = DocsNotices::with_factory(sessions.clone());
    publish_without_heads(&notices, &fixture.db).await;
    publish_without_heads(&notices, &fixture.db).await;
    assert_eq!(fixture.proposal(id).published_at, None);
    assert!(notices.logged.load(Ordering::Relaxed), "logged once");
    sessions.down.store(false, Ordering::Relaxed);
    publish_without_heads(&notices, &fixture.db).await;
    assert!(fixture.proposal(id).published_at.is_some());
    assert!(!notices.logged.load(Ordering::Relaxed));
    // A failed publish is not an authentication refusal. Keep the row unsent
    // and publish it on the existing session when the stream is reachable.
    sessions.publisher.fail.store(true, Ordering::Relaxed);
    let (second, second_id) = proposed();
    publish_without_heads(&notices, &second.db).await;
    assert_eq!(second.proposal(second_id).published_at, None);
    sessions.publisher.fail.store(false, Ordering::Relaxed);
    publish_without_heads(&notices, &second.db).await;
    assert!(second.proposal(second_id).published_at.is_some());
    assert_eq!(sessions.opened.load(Ordering::Relaxed), 1);
    assert_eq!(sessions.publisher.sent.lock().unwrap().len(), 2);
}

#[test]
fn a_credential_never_shows_its_secrets() {
    let credential: Credential = serde_json::from_value(json!({
        "jwt": "secret-jwt-token",
        "exp": 4_102_444_800_i64,
        "acct": "box_test",
        "account_public": "APUBLIC",
        "inbox_prefix": "_INBOX",
        "server_url": "nats://127.0.0.1:4222",
        "credential_public": "UCREDENTIALPUBLICKEY",
        "user_jwt_id": "jti",
        "spawn_generation": 1,
        "credential_epoch": 1,
    }))
    .unwrap();
    let shown = format!("{credential:?}");
    assert!(!shown.contains("secret-jwt-token"), "{shown}");
    assert!(!shown.contains("UCREDENTIALPUBLICKEY"), "{shown}");
    assert!(shown.contains("box_test"));
}

#[test]
fn only_identifier_codes_and_never_ckbus_messages_leave_the_module() {
    assert_eq!(
        credential_result(
            json!({"error": {"code": "ckbus_credential_revoked", "message": "jwt=abc"}})
        )
        .unwrap_err()
        .code(),
        "ckbus_credential_revoked"
    );
    assert_eq!(
        credential_result(json!({"error": {"code": "jwt=abc"}}))
            .unwrap_err()
            .code(),
        "ckbus_refused"
    );
    assert_eq!(
        credential_result(json!({"result": {"a": 1}})).unwrap(),
        json!({"a": 1})
    );
    for code in ["future-ckbus_code2026", "naming-constructor-absent"] {
        assert_eq!(
            credential_result(json!({"error":{"code":code}}))
                .unwrap_err()
                .code(),
            code
        );
    }
    for code in ["A".to_owned(), "".to_owned(), "a".repeat(65)] {
        assert_eq!(
            credential_result(json!({"error":{"code":code}}))
                .unwrap_err()
                .code(),
            "ckbus_refused"
        );
    }
}

#[test]
fn daemon_route_death_is_not_a_ckbus_key_refusal() {
    let error = CredentialError::call(CallError::RouteDead(Box::new(
        subc_protocol::ErrorBody::new("ckbus_credential_revoked", "credential=SECRET"),
    )));
    assert_eq!(error.code(), "ckbus_credential_revoked");
    assert!(matches!(
        refusal_class(&error),
        Some(RefusalClass::Transport)
    ));
    assert!(!format!("{error:?}").contains("SECRET"));
}

/// One notice the test bus's stream took: subject, message id, digest,
/// headers, and whether the stream had it already.
pub(crate) type Sent = (String, String, ContentDigest, Headers, bool);

/// One event with a body the test bus's stream took: subject, headers, body,
/// and whether the stream had a message with its id already.
pub(crate) type SentPayload = (String, Headers, Vec<u8>, bool);

type PayloadPause = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

/// A bus for other modules' tests. Notices go to an in-memory stream and are
/// recorded as the bus took them; KV buckets are a second in-memory bus.
/// `down` refuses every session, as a bus that is down or a missing ck-bus
/// does.
pub(crate) struct TestBus {
    account: AccountNames,
    pub stream: cortexkit_bus_inmemory::InMemoryBus,
    pub kv: cortexkit_bus_inmemory::InMemoryBus,
    pub sent: Mutex<Vec<Sent>>,
    /// The events with a body the stream acknowledged, in order.
    pub payloads: Mutex<Vec<SentPayload>>,
    /// Fails every publish of an event with a body, as a stream that never
    /// acknowledges it.
    pub refuse_payloads: AtomicBool,
    pub(crate) pause_payload: Mutex<Option<PayloadPause>>,
    pub down: AtomicBool,
    pub opened: AtomicUsize,
    /// The bucket names watches were opened on.
    pub watched: Mutex<Vec<String>>,
    /// Completes a test's wait for the watch handshake, rather than asking the
    /// scheduler to run the watcher often enough for a state poll to observe it.
    watch_opened: tokio::sync::Notify,
    watch_failures: Mutex<BTreeMap<String, RegisterFailure>>,
    /// Signalled to end every watch open now.
    cut: tokio::sync::watch::Sender<WatchEnd>,
}

#[derive(Clone, Copy)]
enum WatchEnd {
    Cut,
    Panic,
    BucketReset,
}

impl TestBus {
    pub(crate) fn new() -> Arc<Self> {
        Self::with_account(account())
    }

    pub(crate) fn on_computer(id: &str) -> Arc<Self> {
        Self::with_account(AccountNames::derive(&format!("box_{id}")).unwrap())
    }

    fn with_account(account: AccountNames) -> Arc<Self> {
        use cortexkit_bus_inmemory::{InMemoryBus, InMemoryConfig};
        Arc::new(Self {
            account,
            stream: InMemoryBus::new(InMemoryConfig::default()),
            kv: InMemoryBus::new(InMemoryConfig::default()),
            sent: Mutex::new(Vec::new()),
            payloads: Mutex::new(Vec::new()),
            refuse_payloads: AtomicBool::new(false),
            pause_payload: Mutex::new(None),
            down: AtomicBool::new(false),
            opened: AtomicUsize::new(0),
            watched: Mutex::new(Vec::new()),
            watch_opened: tokio::sync::Notify::new(),
            watch_failures: Mutex::default(),
            cut: tokio::sync::watch::channel(WatchEnd::Cut).0,
        })
    }

    /// End every watch open now, as a lost connection does.
    pub(crate) fn cut_watches(&self) {
        self.cut.send_replace(WatchEnd::Cut);
    }

    /// Unwind each watch from its next poll, as a bus client panic does.
    pub(crate) fn panic_watches(&self) {
        self.cut.send_replace(WatchEnd::Panic);
    }

    /// End each watch as if its bucket was deleted and recreated.
    pub(crate) fn reset_watches(&self) {
        self.cut.send_replace(WatchEnd::BucketReset);
    }

    pub(crate) fn fail_watch_once(&self, key: &str, step: &'static str) {
        self.watch_failures.lock().unwrap().insert(
            key.into(),
            RegisterFailure::at(step, BusError::unavailable("fixture watch failure")),
        );
    }

    /// The module's bus over this one.
    pub(crate) fn bus(self: &Arc<Self>) -> Arc<Bus> {
        Arc::new(Bus::with_factory(Arc::new(TestSessions(self.clone()))))
    }

    /// The notices the stream took, in order: message id and headers.
    pub(crate) fn notices(&self) -> Vec<(String, Headers)> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, id, _, headers, _)| (id.clone(), headers.clone()))
            .collect()
    }
}

struct TestSessions(Arc<TestBus>);

struct TestPublisher(Arc<TestBus>);

#[async_trait]
impl EventPublisher for TestPublisher {
    async fn publish(
        &self,
        subject: &str,
        id: &str,
        digest: ContentDigest,
        headers: Headers,
    ) -> Result<PublishReceipt, String> {
        if self.0.down.load(Ordering::Relaxed) {
            return Err("nats_publish_failed".into());
        }
        let receipt = Stream::publish(&self.0.stream, subject, id, digest, headers.clone())
            .await
            .map_err(|error| error.to_string())?;
        self.0.sent.lock().unwrap().push((
            subject.into(),
            id.into(),
            digest,
            headers,
            receipt.duplicate(),
        ));
        Ok(receipt)
    }
}

struct TestRegisters(Arc<TestBus>);

/// Publishes events with a body to the test bus: refused while the bus is
/// down or refuses them, otherwise recorded, a repeated `Nats-Msg-Id`
/// reported as a duplicate the way JetStream reports it.
struct TestPayloads(Arc<TestBus>);

#[async_trait]
impl PayloadPublisher for TestPayloads {
    async fn publish(&self, subject: &str, headers: &Headers, body: &[u8]) -> Result<bool, String> {
        if self.0.down.load(Ordering::Relaxed) || self.0.refuse_payloads.load(Ordering::Relaxed) {
            return Err("nats_publish_unacknowledged".into());
        }
        let pause = self.0.pause_payload.lock().unwrap().take();
        if let Some((started, release)) = pause {
            started.notify_one();
            release.notified().await;
        }
        let mut payloads = self.0.payloads.lock().unwrap();
        let id = headers.get("Nats-Msg-Id");
        let duplicate = payloads
            .iter()
            .any(|(_, sent, _, _)| sent.get("Nats-Msg-Id") == id);
        payloads.push((subject.into(), headers.clone(), body.to_vec(), duplicate));
        Ok(duplicate)
    }
}

#[async_trait]
impl Registers for TestRegisters {
    async fn watch(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Box<dyn RegisterWatch>, RegisterFailure> {
        if let Some(error) = self.0.watch_failures.lock().unwrap().remove(key) {
            return Err(error);
        }
        if self.0.down.load(Ordering::Relaxed) {
            return Err("nats_watch_failed".into());
        }
        self.0.watched.lock().unwrap().push(bucket.into());
        let watch = Register::watch(&self.0.kv, key)
            .await
            .map_err(|error| error.to_string())?;
        self.0.watch_opened.notify_one();
        Ok(Box::new(TestWatch {
            watch,
            cut: self.0.cut.subscribe(),
        }))
    }
}

/// An in-memory watch that ends when the test bus cuts its watches.
struct TestWatch {
    watch: cortexkit_bus_inmemory::InMemoryRegisterWatch,
    cut: tokio::sync::watch::Receiver<WatchEnd>,
}

#[async_trait]
impl RegisterWatch for TestWatch {
    async fn next(&mut self) -> cortexkit_bus_trait::BusResult<cortexkit_bus_trait::WatchEvent> {
        tokio::select! {
            event = self.watch.next() => event,
            _ = self.cut.changed() => {
                match *self.cut.borrow_and_update() {
                    WatchEnd::Cut => Err(BusError::unavailable("register watch cut")),
                    WatchEnd::Panic => panic!("register watch panicked"),
                    WatchEnd::BucketReset => Err(BusError::unavailable("register watch bucket CK_BOX_TEST_ENTORHINAL_CHANGES reset")),
                }
            }
        }
    }

    fn has_snapshot(&self) -> bool {
        self.watch.has_snapshot()
    }
}

#[async_trait]
impl SessionFactory for TestSessions {
    async fn open(&self) -> Result<BusSession, String> {
        if self.0.down.load(Ordering::Relaxed) {
            return Err("ckbus_refused".into());
        }
        self.0.opened.fetch_add(1, Ordering::Relaxed);
        Ok(BusSession::fixed(
            self.0.account.clone(),
            Box::new(TestPublisher(self.0.clone())),
        )
        .with_registers(Box::new(TestRegisters(self.0.clone())))
        .with_payloads(Box::new(TestPayloads(self.0.clone()))))
    }

    async fn replace(
        &self,
        _session: &mut BusSession,
        _probe: SocketProbe,
    ) -> Result<bool, String> {
        Ok(true)
    }
}

/// ck-bus revokes a module's credential when it issues another, so every
/// user of the bus in the process goes through the one session.
#[tokio::test(start_paused = true)]
async fn every_user_of_the_bus_shares_one_session() {
    let test_bus = TestBus::new();
    let bus = test_bus.bus();
    // The run-end reader opens the session. A test's session has no NATS
    // connection, so binding stops there.
    let refused = run_ends::Durable::bind(&RunEndDurable { bus: bus.clone() })
        .await
        .err()
        .unwrap();
    assert_eq!(refused, "nats_connection_absent");
    // The memory wakes publish on it.
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    let wakes = Arc::new(crate::memory_changed::MemoryWakes::default());
    let mut publisher = crate::memory_changed::publisher_for(&db, bus.clone(), &wakes);
    crate::memory_changed::tests::agent_save(&db, "pj-a", "Views are immutable.");
    assert_eq!(publisher.round(&db, wakes.take()).await.len(), 1);
    // The watch on Entorhinal's changes opens its watch on it.
    let state = Arc::new(crate::entorhinal_changes::WatchState::default());
    let watch_opened = test_bus.watch_opened.notified();
    let follow = crate::entorhinal_changes::spawn_marker(
        bus.clone(),
        state,
        crate::entorhinal_changes::KEY,
        || {},
    );
    watch_opened.await;
    drop(follow);
    // The docs notices publish on it.
    let (fixture, id) = proposed();
    publish_without_heads(&DocsNotices::over(bus), &fixture.db).await;
    assert!(fixture.proposal(id).published_at.is_some());
    assert_eq!(test_bus.opened.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn run_ends_does_not_ack_a_delivery_for_another_durable() {
    let account = account();
    let stream = account.streams().event.clone();
    let filter = format!("ck.{}.{}", account.account(), run_ends::SUBJECTS[0]);
    let durable = run_ends::DURABLE;
    let (delivery, acks, connection) = pull_one_run_end(vec![
        PeerDelivery::new(&filter, "other_durable", true),
        PeerDelivery::new(
            &format!("ck.{}.event.broca.run.started.v1", account.account()),
            durable,
            true,
        ),
        PeerDelivery::new(&filter, durable, true),
    ])
    .await;

    assert_eq!(
        acks.iter()
            .map(|(subject, _)| subject.as_str())
            .collect::<Vec<_>>(),
        [format!("$JS.ACK.{stream}.{durable}.1.3.3.0.0")],
        "only the delivery matching both the bound durable and its filter may be acknowledged"
    );
    assert_eq!(delivery.id.as_deref(), Some("event-3"));
    assert_eq!(connection.forged_deliveries_dropped(), 2);
}

#[tokio::test]
async fn run_ends_terminates_an_undecodable_event_from_its_own_durable_and_reads_on() {
    let account = account();
    let stream = account.streams().event.clone();
    let filter = format!("ck.{}.{}", account.account(), run_ends::SUBJECTS[0]);
    let durable = run_ends::DURABLE;
    let (delivery, acks, connection) = pull_one_run_end(vec![
        PeerDelivery::new(&filter, durable, false),
        PeerDelivery::new(&filter, durable, true),
    ])
    .await;

    assert_eq!(acks.len(), 2, "{acks:?}");
    assert_eq!(acks[0].0, format!("$JS.ACK.{stream}.{durable}.1.1.1.0.0"));
    assert!(
        acks[0].1.starts_with("+TERM"),
        "the undecodable event is terminated, so the server stops redelivering it: {acks:?}"
    );
    assert_eq!(acks[1].0, format!("$JS.ACK.{stream}.{durable}.1.2.2.0.0"));
    assert!(!acks[1].1.starts_with("+TERM"), "{acks:?}");
    assert_eq!(delivery.id.as_deref(), Some("event-2"));
    assert_eq!(connection.forged_deliveries_dropped(), 0);
}

/// Bind the real run-end cursor against a local peer that hands out
/// `deliveries`, one per pull, then pull one delivery and acknowledge it.
/// Returns that delivery, every `$JS.ACK` publish the peer saw with its
/// payload, and the connection, whose `forged_deliveries_dropped` counts the
/// deliveries the cursor discarded because they didn't come from its own
/// durable and filter.
async fn pull_one_run_end(
    deliveries: Vec<PeerDelivery>,
) -> (run_ends::Delivery, Vec<(String, String)>, NatsConnection) {
    use tokio::net::TcpListener;

    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(run_end_pull_peer(listener, deliveries, None));
    crate::tls::ensure_provider();
    let connection = NatsConnection::connect(
        addr.to_string(),
        async_nats::ConnectOptions::new(),
        ConnectConfig::new("UTEST").unwrap(),
    )
    .await
    .unwrap();
    let test_bus = TestBus::new();
    let bus = test_bus.bus();
    let mut session = BusSession::fixed(account(), Box::new(TestPublisher(test_bus)));
    session.connection = Some(connection.clone());
    bus.session.lock().await.replace(session);
    let mut cursor = run_ends::Durable::bind(&RunEndDurable { bus })
        .await
        .unwrap();
    let delivery = tokio::time::timeout(Duration::from_secs(5), cursor.next())
        .await
        .expect("the reader pulls again after the rejected deliveries")
        .unwrap()
        .unwrap();
    cursor.ack().await.unwrap();
    (delivery, server.await.unwrap(), connection)
}

#[tokio::test]
async fn routing_changes_follow_the_shared_socket_without_opening_a_session() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    crate::tls::ensure_provider();
    let fixture = TestBus::new();
    let bus = fixture.bus();
    let (wake, mut wakes) = tokio::sync::mpsc::unbounded_channel();
    let reader = tokio::spawn({
        let bus = bus.clone();
        async move { routing_changes::follow(&bus, move |at| wake.send(at).unwrap()).await }
    });
    let expected = format!(
        "ck.{}.live.striatum.preferences_changed.v1",
        account().account()
    );
    let mut peers = Vec::new();
    for id in 1..=2 {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let subject = expected.clone();
        peers.push(tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (read, mut write) = socket.into_split();
            let mut lines = BufReader::new(read).lines();
            write.write_all(b"INFO {\"server_id\":\"test\",\"version\":\"2.15.0\",\"proto\":1,\"headers\":true,\"max_payload\":1048576}\r\n").await.unwrap();
            while let Some(line) = lines.next_line().await.unwrap() {
                match line.split_ascii_whitespace().collect::<Vec<_>>().as_slice() {
                    ["PING"] => write.write_all(b"PONG\r\n").await.unwrap(),
                    ["SUB", name, sid] if *name == subject => {
                        let data = format!(r#"{{"revision":"{id:032x}"}}"#);
                        let frame = format!("MSG {subject} {sid} {}\r\n{data}\r\n",data.len());
                        write.write_all(frame.as_bytes()).await.unwrap();
                    }
                    _ => {}
                }
            }
        }));
        let connection = NatsConnection::connect(
            address.to_string(),
            async_nats::ConnectOptions::new(),
            ConnectConfig::new("UTEST").unwrap(),
        )
        .await
        .unwrap();
        let mut session = BusSession::fixed(account(), Box::new(TestPublisher(fixture.clone())));
        session.connection = Some(connection);
        {
            let mut guard = bus.session.lock().await;
            if id == 1 {
                assert!(guard.is_none());
            }
            guard.replace(session);
            bus.generation
                .store(id, std::sync::atomic::Ordering::SeqCst);
            bus.current.send_replace(Some(BusGeneration {
                id,
                installed: tokio::time::Instant::now(),
                continuity: 1,
            }));
        }
        assert!(tokio::time::timeout(Duration::from_secs(10), wakes.recv())
            .await
            .unwrap()
            .is_some());
    }
    reader.abort();
    assert!(reader.await.unwrap_err().is_cancelled());
    for peer in peers {
        peer.abort();
    }
}

/// One message the local peer hands out on a pull: its subject, the durable
/// its ack reply names, and whether it carries the bus headers (message id
/// and content digest) the cursor needs to decode it.
struct PeerDelivery {
    subject: String,
    consumer: String,
    decodable: bool,
}

struct PausedPull {
    waiting: tokio::sync::oneshot::Sender<()>,
    resume: tokio::sync::oneshot::Receiver<()>,
}

impl PeerDelivery {
    fn new(subject: &str, consumer: &str, decodable: bool) -> Self {
        Self {
            subject: subject.to_owned(),
            consumer: consumer.to_owned(),
            decodable,
        }
    }
}

/// A local peer hands out `deliveries`, one per pull, and records every
/// `$JS.ACK` publish with its payload until the first one that isn't a
/// terminate. No NATS service, credentials, or store are needed to exercise
/// the real cursor.
async fn run_end_pull_peer(
    listener: tokio::net::TcpListener,
    deliveries: Vec<PeerDelivery>,
    mut paused: Option<PausedPull>,
) -> Vec<(String, String)> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let (socket, _) = listener.accept().await.unwrap();
    let (read, mut write) = tokio::io::split(socket);
    let mut read = BufReader::new(read);
    write
        .write_all(b"INFO {\"server_id\":\"test\",\"version\":\"2.15.0\",\"proto\":1,\"headers\":true,\"max_payload\":1048576}\r\n")
        .await
        .unwrap();
    let account = account();
    let stream = &account.streams().event;
    let durable = run_ends::DURABLE;
    let info_subject = format!("$JS.API.CONSUMER.INFO.{stream}.{durable}");
    let pull_subject = format!("$JS.API.CONSUMER.MSG.NEXT.{stream}.{durable}");
    let filters = run_ends::SUBJECTS.map(|subject| format!("ck.{}.{subject}", account.account()));
    let sequence = json!({"consumer_seq": 0, "stream_seq": 0});
    let info = json!({
        "stream_name": stream, "name": durable, "created": "2025-01-01T00:00:00Z",
        "config": {"durable_name": durable, "filter_subjects": filters, "deliver_policy": "all"},
        "delivered": sequence, "ack_floor": sequence,
        "num_ack_pending": 0, "num_redelivered": 0, "num_waiting": 0, "num_pending": 0,
    })
    .to_string();
    let mut subscriptions = BTreeMap::new();
    let mut pulls = 0;
    let mut acks = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(
            read.read_line(&mut line).await.unwrap(),
            0,
            "peer closed early"
        );
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        match fields.as_slice() {
            ["CONNECT" | "UNSUB", ..] => {}
            ["PING"] => write.write_all(b"PONG\r\n").await.unwrap(),
            ["SUB", subject, sid] => {
                subscriptions.insert((*subject).to_owned(), (*sid).to_owned());
            }
            // A settle published without a reply inbox.
            ["PUB", subject, len] => {
                let mut payload = vec![0; len.parse::<usize>().unwrap() + 2];
                read.read_exact(&mut payload).await.unwrap();
                assert!(
                    subject.starts_with("$JS.ACK."),
                    "unexpected publish on {subject}"
                );
                let payload = String::from_utf8_lossy(&payload).trim_end().to_owned();
                let settled = !payload.starts_with("+TERM");
                acks.push(((*subject).to_owned(), payload));
                if settled {
                    return acks;
                }
            }
            ["PUB", subject, reply, len] => {
                let mut payload = vec![0; len.parse::<usize>().unwrap() + 2];
                read.read_exact(&mut payload).await.unwrap();
                // async-nats multiplexes API request replies on one wildcard subscription.
                let sid = subscriptions
                    .get(*reply)
                    .or_else(|| {
                        subscriptions.iter().find_map(|(pattern, sid)| {
                            pattern
                                .strip_suffix('*')
                                .filter(|prefix| reply.starts_with(prefix))
                                .map(|_| sid)
                        })
                    })
                    .expect("a subscribed reply inbox");
                if *subject == info_subject {
                    write
                        .write_all(
                            format!("MSG {reply} {sid} {}\r\n{info}\r\n", info.len()).as_bytes(),
                        )
                        .await
                        .unwrap();
                } else if *subject == pull_subject {
                    if let Some(pause) = paused.take() {
                        pause.waiting.send(()).unwrap();
                        pause.resume.await.unwrap();
                        let headers = "NATS/1.0 409 Consumer Deleted\r\n\r\n";
                        let len = headers.len();
                        write
                            .write_all(
                                format!("HMSG {reply} {sid} {len} {len}\r\n{headers}\r\n")
                                    .as_bytes(),
                            )
                            .await
                            .unwrap();
                        return acks;
                    }
                    pulls += 1;
                    let next = deliveries
                        .get(pulls - 1)
                        .unwrap_or_else(|| panic!("unexpected pull {pulls}"));
                    let (subject, consumer) = (&next.subject, &next.consumer);
                    let ack = format!("$JS.ACK.{stream}.{consumer}.1.{pulls}.{pulls}.0.0");
                    let digest = ContentDigest::of_bytes(b"");
                    let headers = if next.decodable {
                        format!("NATS/1.0\r\nNats-Msg-Id: event-{pulls}\r\nCk-Content-Digest: {digest}\r\nsession_ref: test\r\n\r\n")
                    } else {
                        format!(
                            "NATS/1.0\r\nNats-Msg-Id: event-{pulls}\r\nsession_ref: test\r\n\r\n"
                        )
                    };
                    let len = headers.len();
                    write
                        .write_all(
                            format!("HMSG {subject} {sid} {ack} {len} {len}\r\n{headers}\r\n")
                                .as_bytes(),
                        )
                        .await
                        .unwrap();
                } else {
                    assert!(
                        subject.starts_with("$JS.ACK."),
                        "unexpected request on {subject}"
                    );
                    write
                        .write_all(format!("MSG {reply} {sid} 0\r\n\r\n").as_bytes())
                        .await
                        .unwrap();
                    let payload = String::from_utf8_lossy(&payload).trim_end().to_owned();
                    let settled = !payload.starts_with("+TERM");
                    acks.push(((*subject).to_owned(), payload));
                    if settled {
                        return acks;
                    }
                }
            }
            _ => panic!("unexpected peer command: {line:?}"),
        }
    }
}

/// The run-end reader forgets a session whose connection it lost, but never
/// one that got a new connection since it bound, which other users may
/// already be on.
#[tokio::test]
async fn a_lost_connection_forgets_only_the_session_it_was_on() {
    let test_bus = TestBus::new();
    let bus = test_bus.bus();
    drop(bus.session().await.unwrap());
    let first = bus.generation.load(Ordering::SeqCst);
    // Another user dropped the session and the next one opened a new one.
    bus.forget(first).await;
    drop(bus.session().await.unwrap());
    let second = bus.generation.load(Ordering::SeqCst);
    assert_ne!(first, second);
    bus.forget(first).await;
    drop(bus.session().await.unwrap());
    assert_eq!(test_bus.opened.load(Ordering::Relaxed), 2, "kept");
    bus.forget(second).await;
    drop(bus.session().await.unwrap());
    assert_eq!(test_bus.opened.load(Ordering::Relaxed), 3, "reopened");
}

#[tokio::test(start_paused = true)]
async fn an_old_register_watch_cannot_discard_the_replacement_connection() {
    let test_bus = TestBus::new();
    let bus = test_bus.bus();
    let state = Arc::new(crate::entorhinal_changes::WatchState::default());
    let _watch = crate::entorhinal_changes::spawn_marker(
        Arc::clone(&bus),
        Arc::clone(&state),
        "marker",
        || {},
    );
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(state.is_up());
    bus.forget(bus.generation.load(Ordering::SeqCst)).await;
    drop(bus.session().await.unwrap());
    assert_eq!(test_bus.opened.load(Ordering::Relaxed), 2);

    test_bus.cut_watches();
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(state.is_up(), "the marker watch reopened");
    assert_eq!(test_bus.watched.lock().unwrap().len(), 2);
    assert_eq!(
        test_bus.opened.load(Ordering::Relaxed),
        2,
        "reused the replacement"
    );
}

#[tokio::test]
async fn health_bus_state_is_readable_with_a_session_in_use() {
    let bus = TestBus::new().bus();
    assert!(!bus.is_connected());
    let session = bus.session().await.unwrap();
    assert!(bus.is_connected());
    session.discard();
    assert!(!bus.is_connected());
}

#[path = "bus_renewal_tests.rs"]
mod renewal;

#[tokio::test]
async fn publishers_warn_for_an_outage_but_not_for_normal_shutdown() {
    use crate::memory_changed::{Owner, Publisher};
    use cortexkit_role_compaction::read::SessionRef;
    let (fixture, proposal) = proposed();
    let parent = SessionRef::new("broca", "pi", "ses_head");
    let child = SessionRef::new("broca", "pi", "ses_head:mc-summary:shutdown");
    let purpose = attribution::Purpose::summary(&parent, Some("agent_alfonso"), Some("pj-a"));
    attribution::test_support::put(&fixture.db, &child, &purpose, 1);
    crate::memory_changed::tests::agent_save(&fixture.db, "pj-a", "A pending memory wake.");
    let owners = std::collections::BTreeSet::from([Owner::of("project", "pj-a").unwrap()]);
    for stopping in [false, true] {
        let transport = TestBus::new();
        transport.down.store(true, Ordering::Relaxed);
        let bus = transport.bus();
        if stopping {
            bus.close_retiring().await;
        }
        let notices = DocsNotices::over(bus.clone());
        let facts = AttributionEvents::over(bus.clone());
        let mut wakes = Publisher::new(bus, 0);
        let log = crate::test_log::capture();
        publish_without_heads(&notices, &fixture.db).await;
        facts.publish(&fixture.db).await;
        assert!(wakes.round(&fixture.db, owners.clone()).await.is_empty());
        let text = log.text();
        for warning in [
            "docs proposal notices wait unsent until the bus is reachable",
            "attribution fact events wait unsent until the bus is reachable",
            "memory change wakes are dropped until the bus is reachable",
        ] {
            assert_eq!(
                text.lines()
                    .any(|line| line.trim_start().starts_with("WARN") && line.contains(warning)),
                !stopping,
                "{text}"
            );
        }
        assert!(fixture.proposal(proposal).published_at.is_none());
        assert!(attribution::test_support::rows(&fixture.db)[0].2.is_none());
    }
}
