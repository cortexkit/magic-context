#[path = "hub/close.rs"]
mod close;
#[path = "hub/courses.rs"]
mod courses;
#[path = "hub/guards.rs"]
mod guards;
use mc_share_nats::test_support as support;

use std::time::Duration;

use cortexkit_bus_naming::federation::{
    hub_memory_file_part_subject, module_deliver_prefix, HUB_API_PREFIX, HUB_MEMORY_BOX_STREAM,
    HUB_MEMORY_FILE_STREAM,
};
use mc_share::{
    hub::{Hub, PartName, Published, Session, Unavailable},
    test_support::FakeHub,
};
use support::{
    box_id, connect, executable,
    proxy::{Gate, Proxy},
    Server, PROBE,
};

async fn until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(PROBE, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("condition did not arrive");
}

fn part(index: u32) -> PartName {
    PartName {
        file: "fixture".into(),
        index,
    }
}

#[tokio::test]
async fn scoped_login_distinguishes_a_missing_mailbox_from_a_failed_session() {
    let Some(binary) = executable() else {
        return;
    };
    let server = Server::new(binary, None).await;
    let mut hub = server.hub(1);
    assert!(hub.connect().await.is_err());
    assert!(hub.mailbox_missing());
    server.provision(None, None).await;
    hub.connect().await.unwrap();
    assert!(!hub.mailbox_missing());
    hub.close().await;
}

#[tokio::test]
async fn disconnect_event_ends_an_open_request_before_the_state_backstop() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let proxy = Proxy::new(server.port).await;
    let mut hub = server.hub_at(proxy.port, 0);
    let id = connect(&mut hub).await;
    proxy.hold_upstream_subject(format!(
        "{HUB_API_PREFIX}.STREAM.MSG.GET.{HUB_MEMORY_FILE_STREAM}"
    ));
    let mut session = hub.session(id);
    let request = session.head();
    tokio::pin!(request);
    tokio::select! {
        _ = until(|| proxy.held_up() != 0) => {},
        answer = &mut request => panic!("the held request finished before the cut: {answer:?}"),
    }
    proxy.cut();
    let answer = tokio::time::timeout(Duration::from_millis(750), request)
        .await
        .expect("the disconnect event did not wake the request");
    assert_eq!(answer, Err(Unavailable::SessionOver));
}

#[tokio::test]
async fn arrivals_wake_for_mail_and_session_end_across_connections() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let proxy = Proxy::new(server.port).await;
    let mut hub = server.hub_at(proxy.port, 0);
    let mut wakeups = hub.arrivals();
    let host = box_id(1);
    let mut writer = server.hub(1);
    let writer_id = connect(&mut writer).await;
    let mut writer = writer.session(writer_id);
    let first = connect(&mut hub).await;
    assert_eq!(*wakeups.borrow_and_update(), 0);

    assert_eq!(
        writer.publish(host.as_str(), "first", b"record").await,
        Ok(Published::Accepted(1))
    );
    let arrived = *tokio::time::timeout(PROBE, wakeups.wait_for(|count| *count > 0))
        .await
        .expect("mail did not wake the session")
        .unwrap();

    proxy.cut();
    let ended = *tokio::time::timeout(PROBE, wakeups.wait_for(|count| *count > arrived))
        .await
        .expect("ending the session did not wake the receiver")
        .unwrap();
    assert_eq!(
        hub.session(first).mailbox().await,
        Err(Unavailable::SessionOver)
    );

    let second = connect(&mut hub).await;
    assert_ne!(first, second);
    assert_eq!(
        hub.session(second)
            .publish(box_id(0).as_str(), "second", b"record")
            .await,
        Ok(Published::Accepted(2))
    );
    tokio::time::timeout(PROBE, wakeups.wait_for(|count| *count > ended))
        .await
        .expect("the same receiver should see the next session's mail")
        .unwrap();
}

#[tokio::test]
async fn held_request_cannot_cross_a_restore() {
    let Some(binary) = executable() else { return };
    let mut server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let mut direct = server.hub(0);
    let direct_id = connect(&mut direct).await;
    let host = box_id(0);
    assert_eq!(
        direct
            .session(direct_id)
            .publish(host.as_str(), "saved", b"only backup copy")
            .await,
        Ok(Published::Accepted(1))
    );
    server.stop();
    server.save();
    server.start().await;

    let proxy = Proxy::new(server.port).await;
    let mut old = server.hub_at(proxy.port, 0);
    let old_id = connect(&mut old).await;
    proxy.hold_upstream_subject(format!(
        "{HUB_API_PREFIX}.STREAM.PURGE.{HUB_MEMORY_BOX_STREAM}"
    ));
    let mut old_session = old.session(old_id);
    let (result, ()) = tokio::join!(old_session.purge_mailbox(1), async {
        until(|| proxy.held_up() != 0).await;
        server.stop();
        server.replace_data(true);
        server.start().await;
        let admin = server.admin().await;
        let mailbox = admin.get_stream(HUB_MEMORY_BOX_STREAM).await.unwrap();
        let restored = mailbox
            .get_raw_message(1)
            .await
            .expect("the backup must contain the record before the proxy is released");
        assert_eq!(restored.payload, b"only backup copy".as_slice());
        proxy.cut();
        // The proxy forwards to the local broker, which has a fresh leaf
        // now. Keep the gate held until the old sockets are actually gone.
        until(|| proxy.closes() == 1).await;
        proxy.upstream(Gate::Pass);
    });
    assert_eq!(result, Err(Unavailable::SessionOver));
    assert_eq!(
        old.session(old_id).head().await,
        Err(Unavailable::SessionOver)
    );
    assert_eq!(
        old.session(old_id)
            .publish("invalid", "old", b"must not get far")
            .await,
        Err(Unavailable::SessionOver)
    );
    assert_eq!(
        proxy.connects(),
        1,
        "the client must not open another socket itself"
    );
    let new_id = connect(&mut old).await;
    assert_ne!(old_id, new_id);
    assert_eq!(proxy.connects(), 2);
    assert_eq!(
        old.session(new_id).message(1).await.unwrap().unwrap().bytes,
        b"only backup copy"
    );
}

#[tokio::test]
async fn lost_publish_answer_reuses_the_number_in_this_session() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let proxy = Proxy::new(server.port).await;
    let mut hub = server.hub_at(proxy.port, 0);
    let id = connect(&mut hub).await;
    let host = box_id(0);
    let mut session = hub.session(id);
    proxy.downstream(Gate::Hold);
    let (answer, ()) = tokio::join!(session.publish(host.as_str(), "flight", b"record"), async {
        until(|| proxy.held_down() != 0).await;
        proxy.downstream(Gate::Discard);
    });
    assert_eq!(answer, Err(Unavailable::NoAnswer));
    proxy.downstream(Gate::Pass);
    assert_eq!(
        session.publish(host.as_str(), "flight", b"record").await,
        Ok(Published::Accepted(1))
    );
    assert_eq!(session.mailbox().await.unwrap().last, 1);
    assert_eq!(proxy.connects(), 1);
}

#[tokio::test]
async fn lost_publish_answer_with_a_new_id_in_a_new_session_adds_a_record() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let proxy = Proxy::new(server.port).await;
    let mut hub = server.hub_at(proxy.port, 0);
    let id = connect(&mut hub).await;
    let host = box_id(0);
    let mut session = hub.session(id);
    proxy.downstream(Gate::Hold);
    let (answer, ()) = tokio::join!(session.publish(host.as_str(), "before", b"record"), async {
        until(|| proxy.held_down() != 0).await;
        proxy.cut();
    });
    assert_eq!(answer, Err(Unavailable::SessionOver));
    proxy.downstream(Gate::Pass);
    let id2 = connect(&mut hub).await;
    assert_ne!(id, id2);
    let mut session = hub.session(id2);
    assert_eq!(
        session.publish(host.as_str(), "after", b"record").await,
        Ok(Published::Accepted(2))
    );
    assert_eq!(session.message(1).await.unwrap().unwrap().id, "before");
    assert_eq!(session.message(2).await.unwrap().unwrap().id, "after");
}

#[tokio::test]
async fn full_mailbox_refuses_without_displacing_a_record() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(Some(512), None).await;
    let mut hub = server.hub(0);
    let id = connect(&mut hub).await;
    let mut session = hub.session(id);
    let host = box_id(0);
    let bytes = [1; 300];
    assert_eq!(
        session.publish(host.as_str(), "first", &bytes).await,
        Ok(Published::Accepted(1))
    );
    assert_eq!(
        session.publish(host.as_str(), "second", &bytes).await,
        Ok(Published::Full)
    );
    assert_eq!(
        session.publish(host.as_str(), "first", &bytes).await,
        Ok(Published::Accepted(1))
    );
    assert_eq!(session.message(1).await.unwrap().unwrap().bytes, bytes);
    assert_eq!(session.mailbox().await.unwrap().last, 1);
}

#[tokio::test]
async fn full_file_store_refuses_without_replacing_parts() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, Some(512)).await;
    let mut hub = server.hub(0);
    let id = connect(&mut hub).await;
    let mut session = hub.session(id);
    let bytes = [1; 300];
    assert_eq!(
        session.upload(&part(0), &bytes).await,
        Ok(Published::Accepted(1))
    );
    assert_eq!(
        session.upload(&part(0), &bytes).await,
        Ok(Published::Accepted(1))
    );
    assert_eq!(
        session.upload(&part(0), b"overwrite").await,
        Ok(Published::Conflict)
    );
    assert_eq!(session.upload(&part(1), &bytes).await, Ok(Published::Full));
    assert_eq!(session.part(&part(0)).await.unwrap().unwrap(), bytes);
    assert_eq!(session.part(&part(1)).await, Ok(None));
}

#[tokio::test]
async fn replace_head_compares_only_the_heads_number() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let mut writer = server.hub(0);
    let a = connect(&mut writer).await;
    let mut other = server.hub(1);
    let b = connect(&mut other).await;
    assert_eq!(writer.session(a).head().await, Ok(None));
    assert_eq!(
        writer.session(a).upload(&part(0), b"part").await,
        Ok(Published::Accepted(1))
    );
    assert_eq!(
        writer.session(a).replace_head(None, b"first").await,
        Ok(Published::Accepted(2))
    );
    let seen = writer.session(a).head().await.unwrap().unwrap();
    assert_eq!(
        other.session(b).upload(&part(1), b"new part").await,
        Ok(Published::Accepted(3))
    );
    assert_eq!(
        other
            .session(b)
            .replace_head(Some(seen.number), b"second")
            .await,
        Ok(Published::Accepted(4))
    );
    assert_eq!(
        writer
            .session(a)
            .replace_head(Some(seen.number), b"stale")
            .await,
        Ok(Published::Conflict)
    );
    assert_eq!(
        writer.session(a).head().await.unwrap().unwrap().bytes,
        b"second"
    );
    writer.session(a).purge_part(&part(0)).await.unwrap();
    assert_eq!(writer.session(a).list_parts().await, Ok(vec![part(1)]));
}

#[tokio::test]
async fn list_parts_reads_ten_thousand_subjects_through_a_default_leaf() {
    const PARTS: u32 = 10_000;
    fn name(index: u32) -> PartName {
        PartName {
            file: format!("{index:032x}"),
            index: 0,
        }
    }
    let subject = |index| hub_memory_file_part_subject(&name(index).file, 0).unwrap();
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let admin = server.admin().await;
    for index in 0..PARTS - 1 {
        admin
            .client()
            .publish(subject(index), Default::default())
            .await
            .unwrap();
    }
    let last = admin
        .publish(subject(PARTS - 1), Default::default())
        .await
        .unwrap()
        .await
        .unwrap();
    assert_eq!(last.sequence, u64::from(PARTS));
    assert_eq!(
        admin
            .get_stream(HUB_MEMORY_FILE_STREAM)
            .await
            .unwrap()
            .cached_info()
            .state
            .messages,
        u64::from(PARTS)
    );
    let mut hub = server.hub(0);
    let id = connect(&mut hub).await;
    assert_eq!(
        hub.session(id).list_parts().await.unwrap(),
        (0..PARTS).map(name).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn missing_list_reply_is_not_an_empty_list() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let proxy = Proxy::new(server.port).await;
    let mut hub = server.hub_at(proxy.port, 0);
    let id = connect(&mut hub).await;
    let mut session = hub.session(id);
    assert_eq!(
        session.upload(&part(0), b"listed").await,
        Ok(Published::Accepted(1))
    );
    proxy.downstream(Gate::Hold);
    let (answer, ()) = tokio::join!(session.list_parts(), async {
        until(|| proxy.held_down() != 0).await;
        proxy.downstream(Gate::Discard);
    });
    assert_eq!(answer, Err(Unavailable::NoAnswer));
    proxy.downstream(Gate::Pass);
    assert_eq!(session.list_parts().await, Ok(vec![part(0)]));
}

#[tokio::test]
async fn emptied_mailbox_keeps_its_creation_and_last_assigned_number() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let mut hub = server.hub(0);
    let id = connect(&mut hub).await;
    let mut session = hub.session(id);
    let initial = session.mailbox().await.unwrap();
    assert_eq!((initial.first, initial.last, initial.bytes), (1, 0, 0));
    assert_eq!(initial.first_at, None);
    let host = box_id(0);
    for (number, name) in [(1, "first"), (2, "second")] {
        assert_eq!(
            session.publish(host.as_str(), name, b"record").await,
            Ok(Published::Accepted(number))
        );
    }
    let first_at = session.mailbox().await.unwrap().first_at.unwrap();
    assert!(first_at >= (initial.created / 1_000_000) as i64);
    session.purge_mailbox(1).await.unwrap();
    let second = session.mailbox().await.unwrap();
    assert_eq!(second.first, 2);
    assert!(second.first_at.unwrap() >= first_at);
    session.purge_mailbox(100).await.unwrap();
    let empty = session.mailbox().await.unwrap();
    assert_eq!(empty.first_at, None);
    assert_eq!(
        (empty.created, empty.first, empty.last, empty.bytes),
        (initial.created, 3, 2, 0)
    );
    assert_eq!(session.message(2).await, Ok(None));
    assert_eq!(session.next(host.as_str(), 2, true).await, Ok(None));
    assert_eq!(
        session.publish(host.as_str(), "third", b"record").await,
        Ok(Published::Accepted(3))
    );
}

#[tokio::test]
async fn shared_reader_returns_stream_numbers_and_can_restart() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let mut first = server.hub(0);
    let a = connect(&mut first).await;
    let mut second = server.hub(0);
    let b = connect(&mut second).await;
    let host = box_id(0);
    for name in ["one", "two", "three"] {
        first
            .session(a)
            .publish(host.as_str(), name, b"record")
            .await
            .unwrap();
    }
    assert_eq!(
        first
            .session(a)
            .next(host.as_str(), 1, true)
            .await
            .unwrap()
            .unwrap()
            .number,
        1
    );
    assert_eq!(
        second
            .session(b)
            .next(host.as_str(), 1, false)
            .await
            .unwrap()
            .unwrap()
            .number,
        2
    );
    assert_eq!(
        first
            .session(a)
            .next(host.as_str(), 2, false)
            .await
            .unwrap()
            .unwrap()
            .number,
        3
    );
    assert_eq!(
        first.session(a).message(2).await.unwrap().unwrap().id,
        "two"
    );
    assert_eq!(
        first
            .session(a)
            .next(host.as_str(), 2, true)
            .await
            .unwrap()
            .unwrap()
            .number,
        2
    );
}

#[tokio::test]
async fn missing_permission_returns_promptly_without_ending_the_session() {
    let Some(binary) = executable() else { return };
    let subject = format!("{HUB_API_PREFIX}.STREAM.INFO.{HUB_MEMORY_BOX_STREAM}");
    let server = Server::new(binary, Some(&subject)).await;
    server.provision(None, None).await;
    let mut hub = server.hub(0);
    let id = connect(&mut hub).await;
    let mut session = hub.session(id);
    let response = tokio::time::timeout(PROBE, session.mailbox())
        .await
        .expect("permission refusal waited for the request timeout");
    assert_eq!(response, Err(Unavailable::NoAnswer));
    assert_eq!(session.mailbox().await, Err(Unavailable::NoAnswer));
    assert_eq!(session.head().await, Ok(None));
}

#[tokio::test]
async fn a_missing_stream_is_not_a_missing_record() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    let mut hub = server.hub(0);
    assert_eq!(hub.connect().await, Err(Unavailable::NoAnswer));
    server.provision(None, None).await;
    let id = connect(&mut hub).await;
    server
        .admin()
        .await
        .delete_stream(HUB_MEMORY_FILE_STREAM)
        .await
        .unwrap();
    let mut session = hub.session(id);
    assert_eq!(session.head().await, Err(Unavailable::NoAnswer));
    assert_eq!(session.part(&part(0)).await, Err(Unavailable::NoAnswer));
    assert_eq!(session.list_parts().await, Err(Unavailable::NoAnswer));
}

#[tokio::test]
async fn hub_restart_ends_a_session_whose_local_socket_stays_open() {
    let Some(binary) = executable() else { return };
    let mut server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let proxy = Proxy::new(server.port).await;
    let mut hub = server.hub_at(proxy.port, 0);
    let id = connect(&mut hub).await;
    server.stop();
    server.start().await;
    assert_eq!(
        hub.session(id).next(box_id(0).as_str(), 1, true).await,
        Err(Unavailable::SessionOver)
    );
    assert_eq!(hub.session(id).head().await, Err(Unavailable::SessionOver));
    assert_eq!(proxy.connects(), 1);
}

#[tokio::test]
async fn restore_cannot_reinstate_a_witness_created_before_the_backup() {
    let Some(binary) = executable() else { return };
    let mut server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let mut hub = server.hub(0);
    let id = connect(&mut hub).await;
    let host = box_id(0);
    assert_eq!(
        hub.session(id)
            .publish(host.as_str(), "covered", b"backup copy")
            .await,
        Ok(Published::Accepted(1))
    );
    server.stop();
    server.save();
    server.replace_data(true);
    server.start().await;
    assert_eq!(
        hub.session(id).purge_mailbox(1).await,
        Err(Unavailable::SessionOver)
    );
    let current = connect(&mut hub).await;
    assert_eq!(
        hub.session(current)
            .message(1)
            .await
            .unwrap()
            .unwrap()
            .bytes,
        b"backup copy"
    );
}

#[tokio::test]
async fn a_request_to_a_cut_leaf_is_not_replayed_when_the_leaf_returns() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let mut hub = server.hub(0);
    let id = connect(&mut hub).await;
    let host = box_id(0);
    assert_eq!(
        hub.session(id)
            .publish(host.as_str(), "covered", b"still here")
            .await,
        Ok(Published::Accepted(1))
    );
    let client = server
        .module_options(0)
        .custom_inbox_prefix(module_deliver_prefix(&host, "magic-context").unwrap())
        .request_timeout(Some(PROBE))
        .connect(support::address(server.port))
        .await
        .unwrap();
    server.leaf.downstream(Gate::Hold);
    server.leaf.cut();
    tokio::time::timeout(PROBE, async {
        while server.leaf_count().await != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("old leaf links did not close");
    assert_eq!(
        hub.session(id).purge_mailbox(1).await,
        Err(Unavailable::NoAnswer)
    );
    // Send the mutation without the adapter's fence to prove the local
    // server cannot queue it during the outage and forward it on reconnect.
    let refused = client
        .request(
            format!("{HUB_API_PREFIX}.STREAM.PURGE.{HUB_MEMORY_BOX_STREAM}"),
            br#"{"seq":2}"#.as_slice().into(),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.kind(), async_nats::RequestErrorKind::NoResponders);
    server.leaf.downstream(Gate::Pass);
    tokio::time::timeout(PROBE, async {
        // A connected leaf may not have forwarded subject interest yet.
        // This condition cannot match; a conflict proves both the witness
        // and the head publication route answer through the old session.
        loop {
            match hub
                .session(id)
                .replace_head(Some(u64::MAX), b"leaf probe")
                .await
            {
                Ok(Published::Conflict) => break,
                Err(Unavailable::NoAnswer) => tokio::time::sleep(Duration::from_millis(10)).await,
                result => panic!("the head probe should not change the hub: {result:?}"),
            }
        }
    })
    .await
    .expect("the leaf did not recover interest in the hub subjects");
    assert_eq!(
        hub.session(id).replace_head(None, b"same hub").await,
        Ok(Published::Accepted(1))
    );
    assert_eq!(
        hub.session(id).message(1).await.unwrap().unwrap().bytes,
        b"still here"
    );
}

#[tokio::test]
async fn generated_trait_calls_match_the_memory_hub() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let mut live = server.hub(0);
    let live_id = connect(&mut live).await;
    let mut actual = live.session(live_id);
    let mailbox = actual.mailbox().await.unwrap();
    let space = actual.file_space().await.unwrap();
    let mut model = FakeHub::new(mailbox.created, mailbox.capacity, space.capacity);
    let model_id = connect(&mut model).await;
    let mut expected = model.session(model_id);
    let host = box_id(0);
    for seed in 1200..1208 {
        use mc_share::{test_support::SimTime, Runtime};
        let mut random = SimTime::seed(seed);
        let mut token = None;
        for step in 0..80 {
            let draw = random.random() as u64;
            let number = draw % 24 + 1;
            let name = part((draw % 23) as u32);
            let bytes = (draw % 17).to_le_bytes();
            let publication = format!("{seed}-{}", draw % 28);
            macro_rules! same {
                ($method:ident($($arg:expr),*)) => {{
                    let result = actual.$method($($arg),*).await;
                    assert_eq!(result, expected.$method($($arg),*).await, "seed {seed}, step {step}, {}", stringify!($method));
                    result
                }};
            }
            match draw % 13 {
                0 => {
                    assert!(same!(publish(host.as_str(), &publication, &bytes)).is_ok());
                }
                1 => {
                    assert!(same!(next(host.as_str(), number, draw & 32 == 0)).is_ok());
                }
                2 => {
                    assert!(same!(message(number)).is_ok());
                }
                3 => {
                    assert!(same!(purge_mailbox(number)).is_ok());
                }
                4 => {
                    token = same!(head()).unwrap().map(|head| head.number);
                }
                5 => {
                    assert!(same!(replace_head(token, &bytes)).is_ok());
                }
                6 => {
                    assert!(same!(upload(&name, &bytes)).is_ok());
                }
                7 => {
                    assert!(same!(part(&name)).is_ok());
                }
                8 => {
                    assert!(same!(list_parts()).is_ok());
                }
                9 => {
                    assert!(same!(purge_part(&name)).is_ok());
                }
                10 | 11 => {
                    let a = actual.mailbox().await.unwrap();
                    let b = expected.mailbox().await.unwrap();
                    assert_eq!(
                        (a.created, a.first, a.last, a.capacity),
                        (b.created, b.first, b.last, b.capacity)
                    );
                    // The model counts payloads; the server also counts subject
                    // names, publication headers, and record framing.
                    assert!(a.bytes >= b.bytes);
                    assert_eq!(a.bytes == 0, b.bytes == 0);
                }
                _ => {
                    let a = actual.file_space().await.unwrap();
                    let b = expected.file_space().await.unwrap();
                    assert_eq!(a.capacity, b.capacity);
                    assert!(a.used >= b.used);
                    assert_eq!(a.used == 0, b.used == 0);
                }
            }
        }
    }
}
