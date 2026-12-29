use super::*;

use crate::child_scopes::{scope_record_outcome, ChildScopes};
use crate::route::ChatScope;
use std::sync::atomic::AtomicBool;
use subc_client_rs::async_trait;
use subc_protocol::scope::{ScopeAttributes, ScopeRecordOutcome, ScopeRecordResult};

struct EndedFeed(Vec<ScopeWatchState>);

impl ParentFeed for EndedFeed {
    fn initial(&self) -> &[ScopeWatchState] {
        &self.0
    }

    async fn next_event(&mut self) -> Option<ScopeWatchPush> {
        std::future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn the_scope_watch_backs_off_for_a_parent_that_stays_ended() {
    let daemon = Arc::new(Daemon::default());
    daemon.billing.store(true, Ordering::Release);
    let parent = parent_of(&ChatScope::from_stamp(&parent(None, true)));
    let (targets, desired) = watch::channel(vec![selector(&parent)]);
    let (snapshots, _) = watch::channel(Vec::new());
    let opened = Arc::new(Mutex::new(Vec::new()));
    let history = opened.clone();
    let start = tokio::time::Instant::now();
    let watching = tokio::spawn(watch_parents(
        move |selectors: Vec<ScopeWatchSelector>| {
            history.lock().unwrap().push(start.elapsed().as_secs());
            std::future::ready(Ok(EndedFeed(
                selectors
                    .into_iter()
                    .map(|selector| ScopeWatchState {
                        scope_ref: selector.scope_ref,
                        epoch: selector.epoch,
                        status: ScopeWatchStatus::Ended,
                        by_epoch: None,
                    })
                    .collect(),
            )))
        },
        serial::Serial::default(),
        daemon,
        std::sync::Weak::new(),
        desired,
        snapshots,
    ));

    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(
        *opened.lock().unwrap(),
        [0, 1, 3, 8, 18, 48, 108, 168, 228, 288, 348, 408, 468, 528, 588]
    );

    // Reconnecting to the daemon requests a new watch with the same
    // selectors. It must not inherit the minute-long wait.
    targets.send_modify(|_| {});
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(&opened.lock().unwrap()[15..], &[600, 601]);
    drop(targets);
    watching.await.unwrap();
}

#[tokio::test]
async fn upgrade_drains_old_publications_before_admitting_a_new_one() {
    let gate = Arc::new(PublicationGate::default());
    let active = gate.begin().unwrap();
    let pausing = gate.clone();
    let pause = tokio::spawn(async move { pausing.pause().await });
    tokio::time::timeout(Duration::from_secs(30), async {
        while gate.state.load(Ordering::Acquire) & PAUSED == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        !pause.is_finished(),
        "the previous connection still has a publication"
    );
    assert!(gate.begin().is_err());
    drop(active);
    pause.await.unwrap();
    assert!(
        gate.begin().is_err(),
        "the replacement must advertise before a sync can start"
    );
    gate.resume();
    assert!(gate.begin().is_ok());
}

#[derive(Default)]
struct Daemon {
    billing: AtomicBool,
    parent: Mutex<Option<ScopeStamp>>,
    described: Notify,
    descriptions: AtomicUsize,
    sent: Mutex<Vec<ScopeRecord>>,
    sync_sizes: Mutex<Vec<usize>>,
    refuse: AtomicBool,
    refuse_one: Mutex<Option<(String, &'static str)>>,
}

#[async_trait]
impl ScopePublisher for Daemon {
    fn supports_billing(&self) -> bool {
        self.billing.load(Ordering::Acquire)
    }

    async fn describe(&self, _: &ScopeParent) -> Result<Option<ScopeStamp>, ScopeError> {
        let parent = self.parent.lock().unwrap().clone();
        self.descriptions.fetch_add(1, Ordering::Relaxed);
        self.described.notify_one();
        Ok(parent)
    }

    async fn sync(
        &self,
        _: u64,
        records: Vec<ScopeRecord>,
    ) -> Result<Vec<Result<(), ScopeError>>, ScopeError> {
        let refuse_one = self.refuse_one.lock().unwrap();
        let answer = records
            .iter()
            .map(|record| {
                let refusal = refuse_one
                    .as_ref()
                    .and_then(|(name, code)| (name == &record.scope_ref).then_some(*code));
                let refusal = refusal
                    .or_else(|| self.refuse.load(Ordering::Acquire).then_some(NOT_PERMITTED));
                if let Some(code) = refusal.filter(|_| record.billed_to_parent) {
                    Err(ScopeError {
                        code: code.into(),
                        message: "not a listed child owner".into(),
                    })
                } else {
                    Ok(())
                }
            })
            .collect();
        self.sync_sizes.lock().unwrap().push(records.len());
        *self.sent.lock().unwrap() = records;
        Ok(answer)
    }
}

fn parent(agent: Option<&str>, authorized: bool) -> ScopeStamp {
    ScopeStamp::new(
        Principal::Reserved {
            module_id: "coordination".into(),
        },
        "head",
        1,
        ScopeKind::Ephemeral,
    )
    .with_project_id(Some("project-a".into()))
    .with_owner_authorized(authorized)
    .with_attributes(ScopeAttributes::default().with_agent_id(agent.map(str::to_owned)))
}

fn child(folder: &Path, parent: &ScopeStamp, name: &str) -> Child {
    let mut chat = ChatScope::from_stamp(parent);
    chat.session_id = Some("head-session".into());
    Child {
        session: SessionRef::new("broca", "test", name),
        project_root: folder.to_str().map(str::to_owned),
        payer: Payer::Chat(chat),
    }
}

fn billing_daemon(parent: Option<ScopeStamp>) -> Arc<Daemon> {
    Arc::new(Daemon {
        billing: AtomicBool::new(true),
        parent: Mutex::new(parent),
        ..Daemon::default()
    })
}

fn open_scopes(path: &Path, daemon: &Arc<Daemon>) -> ChildScopes {
    let scopes = ChildScopes::open("mc-test", path).unwrap();
    scopes.set_publisher(daemon.clone());
    scopes
}

#[tokio::test]
async fn setup_and_parent_watch_publish_one_batch_per_parent_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let _db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let mut stamp = parent(Some("agent-a"), true);
    let daemon = billing_daemon(Some(stamp.clone()));
    let scopes = open_scopes(&path, &daemon);
    let publisher: Arc<dyn ScopePublisher> = daemon.clone();
    let head = SessionRef::new("broca", "test", "head-session");
    let scope_ref = ScopeRef {
        owner: stamp.owner.clone(),
        scope_ref: stamp.scope_ref.clone(),
    };
    let mut prior = 0;
    for n in [8, 32, 64] {
        for i in prior..n {
            let side_chat = child(dir.path(), &stamp, &format!("summary-{i}"));
            scopes
                .for_session_with_billing(&side_chat, ChildUse::FirstSend, true)
                .await
                .unwrap();
            scopes.finish_link(&side_chat.session, false).await;
        }
        prior = n;
        for from_watch in [false, true] {
            let old = stamp.scope_epoch;
            stamp.scope_epoch += 1;
            *daemon.parent.lock().unwrap() = Some(stamp.clone());
            daemon.sync_sizes.lock().unwrap().clear();
            if from_watch {
                refresh_watched(
                    &scopes.serial,
                    &publisher,
                    &std::sync::Weak::new(),
                    &scope_ref,
                    old,
                    Some(stamp.scope_epoch),
                )
                .await;
            } else {
                scopes
                    .note_chat_scope(&head, &ChatScope::from_stamp(&stamp))
                    .await;
            }
            assert_eq!(*daemon.sync_sizes.lock().unwrap(), [n]);
            assert!(daemon.sent.lock().unwrap().iter().all(|wire| wire
                .parent
                .as_ref()
                .is_some_and(|parent| parent.scope_epoch == stamp.scope_epoch)));
        }
    }
}

#[tokio::test]
async fn refreshing_one_parent_keeps_accepted_links_and_does_not_restore_a_refused_payer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let _db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let mut stamp = parent(Some("agent-a"), true);
    let daemon = billing_daemon(Some(stamp.clone()));
    let scopes = open_scopes(&path, &daemon);
    let refused = child(dir.path(), &stamp, "refused");
    let accepted = child(dir.path(), &stamp, "accepted");
    let first = scopes
        .for_session_with_billing(&refused, ChildUse::FirstSend, true)
        .await
        .unwrap();
    let second = scopes
        .for_session_with_billing(&accepted, ChildUse::FirstSend, true)
        .await
        .unwrap();
    *daemon.refuse_one.lock().unwrap() = Some((first.scope_ref.clone(), NOT_PERMITTED));

    stamp.scope_epoch += 1;
    *daemon.parent.lock().unwrap() = Some(stamp.clone());
    scopes
        .note_chat_scope(
            &SessionRef::new("broca", "test", "head-session"),
            &ChatScope::from_stamp(&stamp),
        )
        .await;

    let accepted_scope = scopes
        .for_session_with_billing(&accepted, ChildUse::ContinueSend, true)
        .await
        .unwrap();
    assert_eq!(accepted_scope.scope_ref, second.scope_ref);
    let reopened = open_scopes(&path, &daemon);
    let names = [first.scope_ref, second.scope_ref];
    let epochs = reopened
        .serial
        .run(move |state| async move {
            let records = state.linked_records();
            let epochs = names.map(|name| {
                records[name.as_str()]
                    .1
                    .wire
                    .parent
                    .as_ref()
                    .unwrap()
                    .scope_epoch
            });
            (state, epochs)
        })
        .await
        .unwrap();
    assert_eq!(epochs, [stamp.scope_epoch; 2]);
    let error = reopened
        .for_session_with_billing(&refused, ChildUse::ContinueSend, true)
        .await
        .unwrap_err();
    assert_eq!(error.code, NOT_PERMITTED);
}

#[tokio::test]
async fn a_billing_identity_refusal_during_refresh_closes_only_that_link() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let _db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let mut stamp = parent(Some("agent-a"), true);
    let daemon = billing_daemon(Some(stamp.clone()));
    let scopes = open_scopes(&path, &daemon);
    let refused = child(dir.path(), &stamp, "refused");
    let accepted = child(dir.path(), &stamp, "accepted");
    let first = scopes
        .for_session_with_billing(&refused, ChildUse::FirstSend, true)
        .await
        .unwrap();
    let second = scopes
        .for_session_with_billing(&accepted, ChildUse::FirstSend, true)
        .await
        .unwrap();
    *daemon.refuse_one.lock().unwrap() = Some((first.scope_ref, IDENTITY_CHANGED));
    stamp.scope_epoch += 1;
    *daemon.parent.lock().unwrap() = Some(stamp.clone());
    scopes
        .note_chat_scope(
            &SessionRef::new("broca", "test", "head-session"),
            &ChatScope::from_stamp(&stamp),
        )
        .await;
    *daemon.refuse_one.lock().unwrap() = None;
    drop(scopes);

    let reopened = open_scopes(&path, &daemon);
    assert_eq!(
        reopened
            .for_session(&refused, ChildUse::Resume)
            .await
            .unwrap_err()
            .code,
        IDENTITY_CHANGED
    );
    assert_eq!(
        reopened
            .for_session(&accepted, ChildUse::Resume)
            .await
            .unwrap()
            .scope_ref,
        second.scope_ref
    );
}

#[tokio::test]
async fn a_refreshed_parent_must_be_described_before_resuming_its_child() {
    let dir = tempfile::tempdir().unwrap();
    let mut stamp = parent(Some("agent-a"), true);
    let daemon = billing_daemon(Some(stamp.clone()));
    let scopes = ChildScopes::new("mc-test");
    scopes.set_publisher(daemon.clone());
    let side_chat = child(dir.path(), &stamp, "summary");
    scopes
        .for_session_with_billing(&side_chat, ChildUse::FirstSend, true)
        .await
        .unwrap();

    stamp.scope_epoch += 1;
    *daemon.parent.lock().unwrap() = Some(stamp.clone());
    scopes
        .note_chat_scope(
            &SessionRef::new("broca", "test", "head-session"),
            &ChatScope::from_stamp(&stamp),
        )
        .await;
    let before = daemon.descriptions.load(Ordering::Relaxed);
    scopes
        .for_session(&side_chat, ChildUse::Resume)
        .await
        .unwrap();
    assert_eq!(daemon.descriptions.load(Ordering::Relaxed), before + 1);
}

#[tokio::test(start_paused = true)]
async fn a_first_send_cannot_bind_an_older_parent_epoch_than_setup_named() {
    let dir = tempfile::tempdir().unwrap();
    let old = parent(Some("agent-a"), true);
    let daemon = billing_daemon(Some(old.clone()));
    let scopes = ChildScopes::new("mc-test");
    scopes.set_publisher(daemon.clone());

    let mut setup = old;
    setup.scope_epoch = 2;
    let side_chat = child(dir.path(), &setup, "summary");
    let error = scopes
        .for_session_with_billing(&side_chat, ChildUse::FirstSend, true)
        .await
        .expect_err("an older parent cannot pay for this side chat");
    assert_eq!(error.code, PENDING);
    assert!(daemon.sent.lock().unwrap().is_empty());
}

async fn assert_a_link_cannot_change_payer(mut other: ScopeStamp) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let _db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let mut original = parent(Some("agent-a"), true);
    let daemon = billing_daemon(Some(original.clone()));
    let side_chat = child(dir.path(), &original, "summary");
    let scopes = open_scopes(&path, &daemon);
    let initial = scopes
        .for_session_with_billing(&side_chat, ChildUse::FirstSend, true)
        .await
        .unwrap();

    other.scope_epoch = 2;
    *daemon.parent.lock().unwrap() = Some(other);
    let error = scopes
        .for_session_with_billing(&side_chat, ChildUse::ContinueSend, true)
        .await
        .expect_err("the existing side chat cannot continue with a different payer");
    assert_eq!(error.code, IDENTITY_CHANGED);
    let sent = daemon.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].scope_ref, initial.scope_ref);
    assert_eq!(sent[0].parent.as_ref().unwrap().scope_epoch, 1);

    // Even the original payer returning cannot make this ref usable again.
    original.scope_epoch = 3;
    *daemon.parent.lock().unwrap() = Some(original);
    let error = scopes
        .for_session(&side_chat, ChildUse::Resume)
        .await
        .unwrap_err();
    assert_eq!(error.code, IDENTITY_CHANGED);
    drop(scopes);

    let reopened = open_scopes(&path, &daemon);
    assert!(reopened.is_linked(&side_chat.session).await.unwrap());
    let error = reopened
        .for_session_with_billing(&side_chat, ChildUse::ContinueSend, true)
        .await
        .unwrap_err();
    assert_eq!(error.code, IDENTITY_CHANGED);
    assert_eq!(*daemon.sent.lock().unwrap(), sent);
}

#[tokio::test]
async fn a_link_cannot_continue_under_a_different_agent() {
    assert_a_link_cannot_change_payer(parent(Some("agent-b"), true)).await;
}

#[tokio::test]
async fn a_link_cannot_continue_under_the_same_agent_in_a_different_project() {
    assert_a_link_cannot_change_payer(
        parent(Some("agent-a"), true).with_project_id(Some("project-b".into())),
    )
    .await;
}

#[tokio::test]
async fn a_closed_link_cannot_be_used_even_with_its_original_live_parent() {
    let dir = tempfile::tempdir().unwrap();
    let original = parent(Some("agent-a"), true);
    let daemon = billing_daemon(Some(original.clone()));
    let side_chat = child(dir.path(), &original, "summary");
    let scopes = ChildScopes::new("mc-test");
    scopes.set_publisher(daemon.clone());
    let initial = scopes
        .for_session_with_billing(&side_chat, ChildUse::FirstSend, true)
        .await
        .unwrap();
    scopes
        .serial
        .run(move |mut state| async move {
            let saved = state
                .chats
                .iter()
                .find(|saved| saved.scope_ref == initial.scope_ref)
                .unwrap()
                .clone();
            let key = state
                .records
                .iter()
                .find(|(_, record)| record.wire.scope_ref == initial.scope_ref)
                .unwrap()
                .0
                .clone();
            state.close_link(key, saved).await.unwrap();
            (state, ())
        })
        .await
        .unwrap();

    let error = scopes
        .for_session(&side_chat, ChildUse::Resume)
        .await
        .unwrap_err();
    assert_eq!(error.code, IDENTITY_CHANGED);
}

#[tokio::test]
async fn a_full_sync_does_not_republish_a_closed_billing_link() {
    let dir = tempfile::tempdir().unwrap();
    let stamp = parent(Some("agent-a"), true);
    let daemon = billing_daemon(Some(stamp.clone()));
    let scopes = ChildScopes::new("mc-test");
    scopes.set_publisher(daemon.clone());
    let side_chat = child(dir.path(), &stamp, "closed");
    let closed = scopes
        .for_session_with_billing(&side_chat, ChildUse::FirstSend, true)
        .await
        .unwrap();
    let mut stamp = parent(Some("agent-b"), true);
    stamp.scope_epoch += 1;
    *daemon.parent.lock().unwrap() = Some(stamp.clone());
    scopes
        .note_chat_scope(
            &SessionRef::new("broca", "test", "head-session"),
            &ChatScope::from_stamp(&stamp),
        )
        .await;
    assert_eq!(
        scopes
            .for_session(&side_chat, ChildUse::Resume)
            .await
            .unwrap_err()
            .code,
        IDENTITY_CHANGED,
    );

    let other = child(dir.path(), &stamp, "open");
    let open = scopes
        .for_session_with_billing(&other, ChildUse::FirstSend, true)
        .await
        .unwrap();
    let records = daemon.sent.lock().unwrap();
    assert!(records
        .iter()
        .any(|record| record.scope_ref == open.scope_ref));
    assert!(!records
        .iter()
        .any(|record| record.scope_ref == closed.scope_ref));
}

#[tokio::test]
async fn a_link_admitted_for_a_send_never_falls_back_to_an_ordinary_scope() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let _db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let original = parent(None, true);
    let daemon = billing_daemon(Some(original.clone()));
    let side_chat = child(dir.path(), &original, "summary");
    let scopes = open_scopes(&path, &daemon);
    let initial = scopes
        .for_session_with_billing(&side_chat, ChildUse::FirstSend, true)
        .await
        .unwrap();

    daemon.refuse.store(true, Ordering::Release);
    scopes.forget_sync().await;
    let reopened = open_scopes(&path, &daemon);
    for registry in [&scopes, &reopened] {
        let error = registry
            .for_session_with_billing(&side_chat, ChildUse::FirstSend, true)
            .await
            .expect_err("a later refusal cannot change an admitted side chat's scope");
        assert_eq!(error.code, NOT_PERMITTED);
        assert!(registry.is_linked(&side_chat.session).await.unwrap());
        let sent = daemon.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].billed_to_parent);
        assert_eq!(sent[0].scope_ref, initial.scope_ref);
    }
}

#[test]
fn a_billed_sync_acknowledgment_must_explicitly_say_the_parent_is_linked() {
    for (parent_state, expected_error) in [
        (None, Some(PENDING)),
        (Some(ParentState::Pending), Some(PENDING)),
        (Some(ParentState::Ended), Some(ENDED)),
        (Some(ParentState::Linked), None),
    ] {
        let answer = ScopeRecordResult {
            scope_ref: "summary".into(),
            scope_epoch: 1,
            outcome: ScopeRecordOutcome::Created,
            code: None,
            message: None,
            version: Some(1),
            parent_state,
        };
        assert_eq!(
            scope_record_outcome(answer, true)
                .err()
                .as_ref()
                .map(|error| error.code.as_str()),
            expected_error,
            "scope.sync reported {parent_state:?} for the billed record"
        );
    }
}

#[tokio::test]
async fn a_chat_with_no_setup_fact_waits_instead_of_using_an_ordinary_scope() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = billing_daemon(None);
    let scopes = ChildScopes::new("mc-test");
    scopes.set_publisher(daemon.clone());
    let side_chat = Child {
        session: SessionRef::new("broca", "test", "summary"),
        project_root: dir.path().to_str().map(str::to_owned),
        payer: Payer::UnknownChat("head-session".into()),
    };
    let error = scopes
        .for_session_with_billing(&side_chat, ChildUse::FirstSend, true)
        .await
        .expect_err("the payer of an unobserved chat is not known to be unnamed");
    assert_eq!(error.code, PENDING);
    assert!(daemon.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_first_send_waits_until_its_parent_is_live() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Arc::new(Daemon::default());
    daemon.billing.store(true, Ordering::Release);
    let scopes = Arc::new(ChildScopes::new("mc-test"));
    scopes.set_publisher(daemon.clone());
    let live = parent(Some("agent-a"), true);
    let pending_child = child(dir.path(), &live, "first-summary");
    let sending = tokio::spawn(async move {
        scopes
            .for_session_with_billing(&pending_child, ChildUse::FirstSend, true)
            .await
    });
    let guard = Duration::from_secs(30);
    tokio::time::timeout(guard, daemon.described.notified())
        .await
        .unwrap();
    assert!(
        daemon.sent.lock().unwrap().is_empty(),
        "the pending parent sends no ordinary or linked record"
    );
    *daemon.parent.lock().unwrap() = Some(live);
    let scope = tokio::time::timeout(guard, sending)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let sent = daemon.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].billed_to_parent);
    assert_eq!(sent[0].scope_ref, scope.scope_ref);
    assert_eq!(sent[0].project_id, None, "the service derives the project");
    assert_eq!(
        sent[0].attributes.agent_id, None,
        "ck-mc must not name a payer"
    );
}

#[tokio::test]
async fn a_downgrade_keeps_linked_bindings_but_excludes_them_from_the_full_sync() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let _db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let daemon = Arc::new(Daemon::default());
    daemon.billing.store(true, Ordering::Release);
    let live = parent(Some("agent-a"), true);
    *daemon.parent.lock().unwrap() = Some(live.clone());
    let summary = child(dir.path(), &live, "existing-summary");
    let scopes = ChildScopes::open("mc-test", &path).unwrap();
    scopes.set_publisher(daemon.clone());
    let linked = scopes
        .for_session_with_billing(&summary, ChildUse::FirstSend, true)
        .await
        .unwrap();
    daemon.billing.store(false, Ordering::Release);
    scopes.forget_sync().await;
    scopes
        .for_child(dir.path().to_str().unwrap())
        .await
        .unwrap();
    assert!(daemon
        .sent
        .lock()
        .unwrap()
        .iter()
        .all(|record| !record.billed_to_parent));
    assert_eq!(
        scopes
            .for_session(&summary, ChildUse::Resume)
            .await
            .unwrap_err()
            .code,
        PENDING
    );
    drop(scopes);

    let fresh = ChildScopes::open("mc-test", &path).unwrap();
    fresh.set_publisher(daemon.clone());
    assert_eq!(
        fresh
            .for_session(&summary, ChildUse::Resume)
            .await
            .unwrap_err()
            .code,
        PENDING
    );
    daemon.billing.store(true, Ordering::Release);
    fresh.forget_sync().await;
    assert_eq!(
        fresh.for_session(&summary, ChildUse::Resume).await.unwrap(),
        linked
    );
    assert_eq!(
        fresh
            .for_session_with_billing(&summary, ChildUse::ContinueSend, false)
            .await
            .unwrap_err()
            .code,
        PENDING
    );
}

#[tokio::test]
async fn an_idle_link_is_not_kept_in_the_set_without_work_to_follow() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let _db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let daemon = Arc::new(Daemon::default());
    daemon.billing.store(true, Ordering::Release);
    let live = parent(Some("agent-a"), true);
    *daemon.parent.lock().unwrap() = Some(live.clone());
    let summary = child(dir.path(), &live, "idle-summary");
    let scopes = ChildScopes::open("mc-test", &path).unwrap();
    scopes.set_publisher(daemon.clone());
    let selected = scopes
        .for_session_with_billing(&summary, ChildUse::FirstSend, true)
        .await
        .unwrap();
    {
        let mut state = scopes.serial.state.lock().await;
        state.chats[0].last_used_ms = 0;
    }
    scopes
        .for_child(dir.path().to_str().unwrap())
        .await
        .unwrap();
    assert!(daemon
        .sent
        .lock()
        .unwrap()
        .iter()
        .all(|record| record.scope_ref != selected.scope_ref));
    let restored = ChildScopes::open("mc-test", &path).unwrap();
    assert!(!restored.is_linked(&summary.session).await.unwrap());
}

#[tokio::test]
async fn a_parent_refusal_only_uses_an_ordinary_scope_for_a_chat_with_no_known_agent() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Arc::new(Daemon::default());
    daemon.billing.store(true, Ordering::Release);
    daemon.refuse.store(true, Ordering::Release);
    let scopes = ChildScopes::new("mc-test");
    scopes.set_publisher(daemon.clone());
    for (name, agent, authorized, expected_project) in [
        ("known", Some("agent-a"), true, None),
        ("approved", None, true, Some("project-a")),
        ("unapproved", None, false, None),
    ] {
        let live = parent(agent, authorized);
        *daemon.parent.lock().unwrap() = Some(live.clone());
        let summary = child(dir.path(), &live, name);
        let selected = scopes
            .for_session_with_billing(&summary, ChildUse::FirstSend, true)
            .await;
        if agent.is_some() {
            assert_eq!(selected.unwrap_err().code, NOT_PERMITTED);
        } else {
            let selected = selected.unwrap();
            let sent = daemon.sent.lock().unwrap();
            let record = sent
                .iter()
                .find(|record| record.scope_ref == selected.scope_ref)
                .unwrap();
            assert!(!record.billed_to_parent);
            assert_eq!(record.project_id.as_deref(), expected_project);
        }
    }
}
