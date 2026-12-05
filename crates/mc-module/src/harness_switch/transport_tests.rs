//! The `mc-harness-switch/v1` service on the wire: the manifest, the bind,
//! and the dispatch of its requests. Only prefrontal's module binds.

use super::*;
use subc_client_rs::RouteHandle;

fn handler() -> Handler {
    Handler::new(Module::with_journal(
        SubcRunnerClient::new(
            PathBuf::from("unused-connection-file"),
            Arc::new(ChildScopes::new("ck-mc-test")),
        ),
        crate::pass::Settings::default(),
        None,
        None,
        Arc::new(crate::agent_data::Journal::in_memory()),
        false,
    ))
}

fn bind(channel: u16, module: &str, principal: Option<Principal>) -> RouteBindRequest {
    let mut request = RouteBindRequest::new(
        RouteHandle::detached(channel, 1),
        RouteTarget::InternalService {
            module_id: module.into(),
            service_id: crate::harness_switch::SERVICE_ID.into(),
        },
        BindIdentity::new("prefrontal", "switch"),
    );
    request.principal = principal;
    request
}

fn reserved(module_id: &str) -> Option<Principal> {
    Some(Principal::Reserved {
        module_id: module_id.into(),
    })
}

/// A request every bound route answers without any store: an unknown op.
fn unknown_op() -> Vec<u8> {
    wire::encode("move.abort", &json!({}))
}

#[test]
fn the_manifest_declares_the_harness_switch_service_with_or_without_agent_data() {
    for agent_data in [false, true] {
        let manifest = serde_json::to_value(manifest_for("magic-context", agent_data)).unwrap();
        let roles: Vec<&Value> = manifest["provides"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|role| role["service_id"] == crate::harness_switch::SERVICE_ID)
            .collect();
        assert_eq!(
            roles,
            [&json!({
                "role": "internal_service",
                "service_id": "mc-harness-switch/v1",
                "transport": "bulk",
                "agent_facing": false,
                "operations": ["move.check", "move.run", "wrapup.start", "summarizer.read", "summarizer.watch", "summarizer.unwatch"],
            })]
        );
    }
}

/// Only `reserved:prefrontal` binds, by the principal the daemon stamped;
/// every other caller is refused `caller_forbidden` and its channel reaches
/// nothing. A bound route's requests go to the service before any other
/// handler.
#[tokio::test]
async fn only_prefrontal_binds_the_harness_switch_and_its_requests_go_to_the_service() {
    let handler = handler();
    let accepted = handler
        .on_bind(&bind(5, crate::MODULE_ID, reserved("prefrontal")))
        .await;
    assert!(
        !format!("{accepted:?}").contains("caller_forbidden"),
        "{accepted:?}"
    );
    assert!(handler.switch_bound.lock().unwrap().contains(&5));
    assert!(handler.app_bound.lock().unwrap().is_empty());
    assert!(handler.bound.lock().unwrap().is_empty());
    let answer = handler.harness_switch(5, &unknown_op()).await.unwrap();
    assert_eq!(answer.unwrap_err().code, codes::UNKNOWN_METHOD);

    for principal in [
        None,
        Some(Principal::Direct),
        Some(Principal::Unverified),
        reserved("entorhinal"),
        reserved("callosum"),
        reserved("broca"),
        reserved("thalamus"),
        reserved("prefrontal-core"),
        reserved(crate::MODULE_ID),
    ] {
        let refused = handler
            .on_bind(&bind(6, crate::MODULE_ID, principal.clone()))
            .await;
        assert!(
            format!("{refused:?}").contains("caller_forbidden"),
            "{principal:?}: {refused:?}"
        );
        assert!(handler.harness_switch(6, &unknown_op()).await.is_none());
        assert!(handler.app_bound.lock().unwrap().is_empty());
    }
    // Prefrontal's route to another module's service of that name is not ours.
    let refused = handler
        .on_bind(&bind(6, "broca", reserved("prefrontal")))
        .await;
    assert!(format!("{refused:?}").contains("caller_forbidden"));
    assert!(handler.harness_switch(6, &unknown_op()).await.is_none());
    // A channel bound again for something else is no longer a switch route.
    let mut app = bind(5, crate::MODULE_ID, Some(Principal::Direct));
    app.target = RouteTarget::InternalService {
        module_id: crate::MODULE_ID.into(),
        service_id: crate::app_read::ROLE.0.into(),
    };
    handler
        .on_bind(&operator_app_tests::with_desktop_stamp(app))
        .await;
    assert!(handler.harness_switch(5, &unknown_op()).await.is_none());
}

/// A `summarizer.watch` on a route ends on `summarizer.unwatch` of its chat
/// there (which answers whether one was ended), and when the channel is
/// bound again; a watch of another chat or on another route stays.
#[tokio::test]
async fn a_summarizer_watch_ends_on_unwatch_and_when_its_route_is_bound_again() {
    let handler = handler();
    let chat = |session: &str| crate::harness_switch::Chat {
        harness: "opencode2".into(),
        session: session.into(),
        runner: "thalamus".into(),
    };
    handler
        .on_bind(&bind(5, crate::MODULE_ID, reserved("prefrontal")))
        .await;
    let (mut watched, _watched) = handler.switch_watch_register(5, &chat("a"));
    let (mut other_chat, _other_chat) = handler.switch_watch_register(5, &chat("b"));
    let (mut other_route, _other_route) = handler.switch_watch_register(6, &chat("a"));
    assert!(handler.switch_unwatch(5, &chat("a")));
    assert_eq!(
        watched.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
    assert!(!handler.switch_unwatch(5, &chat("a")));
    assert_eq!(
        other_chat.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    );
    assert_eq!(
        other_route.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    );
    // The unwatch answer as the route sends it.
    let body = wire::encode(
        crate::harness_switch::SUMMARIZER_UNWATCH,
        &json!({"chat": chat("b")}),
    );
    let (watch, named) = crate::harness_switch::watch_params(&body).unwrap();
    assert!(!watch);
    assert!(handler.switch_unwatch(5, &named.unwrap()));
    assert_eq!(
        other_chat.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
    // Channel 6 is bound again (as any route): its watch ends.
    handler
        .on_bind(&bind(6, crate::MODULE_ID, reserved("prefrontal")))
        .await;
    assert_eq!(
        other_route.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
}

/// Every way a `summarizer.watch` stream ends removes its entry from the
/// handler's watch map at once: cancelled, `summarizer.unwatch`, the route
/// bound again, the watch ending (its subscription ended, or a hint could
/// not be sent because the caller's connection is gone), and the stream's
/// future dropped unfinished. A watch replaced by a newer one of the same
/// chat on the same route leaves the newer entry in place.
#[tokio::test]
async fn every_way_a_summarizer_watch_ends_removes_its_entry() {
    let handler = handler();
    handler
        .on_bind(&bind(5, crate::MODULE_ID, reserved("prefrontal")))
        .await;
    let chat = crate::harness_switch::Chat {
        harness: "opencode2".into(),
        session: "watched".into(),
        runner: "thalamus".into(),
    };
    let entries = || handler.switch_watches.lock().unwrap().len();
    let (h, c) = (&handler, &chat);
    // Run `stream` until its entry is in the map, then `end` it, and wait
    // for the stream to finish.
    async fn ends<S: std::future::Future<Output = ()>, E: std::future::Future>(
        entries: impl Fn() -> usize,
        stream: S,
        end: impl FnOnce() -> E,
    ) {
        let ending = async {
            while entries() == 0 {
                tokio::task::yield_now().await;
            }
            end().await;
        };
        tokio::join!(stream, ending);
    }

    // 1. Cancelled.
    let (_feed, subscription) = crate::app_read::Subscription::for_tests();
    let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
    ends(
        entries,
        handler.stream_switch_watch(5, &chat, subscription, cancelled, |_| async { true }),
        || async move { cancel.send(()).unwrap() },
    )
    .await;
    assert_eq!(entries(), 0, "cancelled");

    // 2. Unwatched.
    let (_feed, subscription) = crate::app_read::Subscription::for_tests();
    ends(
        entries,
        handler.stream_switch_watch(
            5,
            &chat,
            subscription,
            std::future::pending::<()>(),
            |_| async { true },
        ),
        || async move { assert!(h.switch_unwatch(5, c)) },
    )
    .await;
    assert_eq!(entries(), 0, "unwatched");

    // 3. The route bound again.
    let (_feed, subscription) = crate::app_read::Subscription::for_tests();
    ends(
        entries,
        handler.stream_switch_watch(
            5,
            &chat,
            subscription,
            std::future::pending::<()>(),
            |_| async { true },
        ),
        || async move {
            h.on_bind(&bind(5, crate::MODULE_ID, reserved("prefrontal")))
                .await
        },
    )
    .await;
    assert_eq!(entries(), 0, "bound again");

    // 4. The watch ended: its subscription ended.
    let (feed, subscription) = crate::app_read::Subscription::for_tests();
    ends(
        entries,
        handler.stream_switch_watch(
            5,
            &chat,
            subscription,
            std::future::pending::<()>(),
            |_| async { true },
        ),
        || async move { drop(feed) },
    )
    .await;
    assert_eq!(entries(), 0, "subscription ended");

    // 5. The caller's connection is gone: a real change of the gate (a move
    // hold on the chat) makes the watch send a hint, which fails.
    let (_feed, subscription) = crate::app_read::Subscription::for_tests();
    let mut hold = None;
    let slot = &mut hold;
    ends(
        entries,
        handler.stream_switch_watch(
            5,
            &chat,
            subscription,
            std::future::pending::<()>(),
            |_| async { false },
        ),
        || async move {
            *slot = h.module.journal().hold_for_switch(
                &[(c.harness.clone(), c.session.clone())],
                crate::agent_data::gate::SwitchKind::Run,
                &SessionRef::new("thalamus-harness", "claude-code", "cc-synthetic"),
            );
            assert!(slot.is_some());
        },
    )
    .await;
    assert_eq!(entries(), 0, "the hint could not be sent");
    drop(hold);

    // 6. The stream's future dropped unfinished (the handler's task ended
    // with the caller's connection).
    let (_feed, subscription) = crate::app_read::Subscription::for_tests();
    {
        let stream = handler.stream_switch_watch(
            5,
            &chat,
            subscription,
            std::future::pending::<()>(),
            |_| async { true },
        );
        let mut stream = Box::pin(stream);
        while entries() == 0 {
            assert!(futures_util::poll!(stream.as_mut()).is_pending());
        }
    }
    assert_eq!(entries(), 0, "dropped");

    // A newer watch of the same chat on the route ends the older one and
    // keeps its own entry.
    let (_old_feed, old) = crate::app_read::Subscription::for_tests();
    let (_new_feed, new) = crate::app_read::Subscription::for_tests();
    let older =
        handler.stream_switch_watch(5, &chat, old, std::future::pending::<()>(), |_| async {
            true
        });
    let mut older = Box::pin(older);
    while entries() == 0 {
        assert!(futures_util::poll!(older.as_mut()).is_pending());
    }
    let newer =
        handler.stream_switch_watch(5, &chat, new, std::future::pending::<()>(), |_| async {
            true
        });
    let mut newer = Box::pin(newer);
    let _ = futures_util::poll!(newer.as_mut());
    // The older one sees its stop sender dropped and ends.
    assert!(futures_util::poll!(older.as_mut()).is_ready());
    drop(older);
    assert_eq!(entries(), 1, "the newer watch keeps its entry");
    drop(newer);
    assert_eq!(entries(), 0);
}

/// Two distinct chats whose colon-joined names are identical must not end
/// one another's watches. The map key has to retain the three fields, not
/// just their ambiguous concatenation.
#[test]
fn independent_distinct_chats_with_ambiguous_colons_keep_independent_watches() {
    let handler = handler();
    let first = crate::harness_switch::Chat {
        runner: "runner:part".into(),
        harness: "harness".into(),
        session: "chat".into(),
    };
    let second = crate::harness_switch::Chat {
        runner: "runner".into(),
        harness: "part:harness".into(),
        session: "chat".into(),
    };
    // The two chats differ, but joined with colons (the watch map's old
    // key) they are spelled alike.
    let joined = |chat: &crate::harness_switch::Chat| {
        format!("{}:{}:{}", chat.runner, chat.harness, chat.session)
    };
    assert_ne!(first, second);
    assert_eq!(
        joined(&first),
        joined(&second),
        "the fixture must exercise the ambiguous encoding"
    );
    let (mut first_stopped, _first_registration) = handler.switch_watch_register(5, &first);
    let (mut second_stopped, _second_registration) = handler.switch_watch_register(5, &second);
    assert_eq!(
        first_stopped.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        "watching the second chat ended the first chat's watch"
    );
    assert_eq!(
        second_stopped.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    );
    assert_eq!(handler.switch_watches.lock().unwrap().len(), 2);
    assert!(handler.switch_unwatch(5, &first));
    assert_eq!(
        second_stopped.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        "unwatching the first chat ended the second chat's watch"
    );
}
