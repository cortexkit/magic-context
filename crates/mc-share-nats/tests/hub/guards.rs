use async_nats::jetstream::{
    consumer::{self, AckPolicy},
    ErrorCode,
};
use cortexkit_bus_naming::federation::{
    hub_memory_box_consumer_name, hub_memory_box_streams, hub_memory_box_subject,
    hub_memory_file_part_subject, module_deliver_prefix, HUB_MEMORY_BOX_STREAM,
    HUB_MEMORY_FILE_SUBJECT,
};
use futures_util::StreamExt;
use mc_share::hub::{Hub, Published, Session, Unavailable};

use super::{box_id, connect, executable, part, until, Proxy, Server};

#[tokio::test]
async fn replacing_a_live_session_closes_its_original_socket() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let proxy = Proxy::new(server.port).await;
    let mut hub = server.hub_at(proxy.port, 0);
    let original = connect(&mut hub).await;
    assert_eq!(hub.session(original).head().await, Ok(None));
    assert_eq!(proxy.closes(), 0);

    let replacement = connect(&mut hub).await;
    assert_ne!(replacement, original);
    until(|| proxy.closes() == 1).await;
    assert_eq!(proxy.connects(), 2);
    assert_eq!(
        hub.session(original).head().await,
        Err(Unavailable::SessionOver)
    );
    assert_eq!(hub.session(replacement).head().await, Ok(None));
}

#[tokio::test]
async fn ended_and_foreign_publishers_are_rejected_without_sending_requests() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let proxy = Proxy::new(server.port).await;
    let mut hub = server.hub_at(proxy.port, 0);
    let id = connect(&mut hub).await;
    let foreign = box_id(1);
    let sent = proxy.traffic().0;
    assert_eq!(
        hub.session(id)
            .publish(foreign.as_str(), "foreign", b"record")
            .await,
        Err(Unavailable::NoAnswer)
    );
    assert_eq!(
        proxy.traffic().0,
        sent,
        "the foreign subject should not reach the server"
    );

    let mut wakeups = hub.arrivals();
    proxy.cut();
    tokio::time::timeout(super::PROBE, wakeups.changed())
        .await
        .unwrap()
        .unwrap();
    // Keep using the current ID, but pass a box that local validation
    // would reject differently if it ran before the connection guard.
    assert_eq!(
        hub.session(id)
            .publish(foreign.as_str(), "foreign", b"record")
            .await,
        Err(Unavailable::SessionOver)
    );
    assert_eq!(proxy.traffic().0, sent);
}

async fn remove_witness(server: &Server) {
    let admin = server.admin().await;
    let mailbox = admin.get_stream(HUB_MEMORY_BOX_STREAM).await.unwrap();
    let mut names = mailbox.consumer_names();
    let witness = names.next().await.unwrap().unwrap();
    assert!(names.next().await.is_none());
    let info = mailbox.consumer_info(&witness).await.unwrap();
    assert!(info.config.memory_storage && info.config.durable_name.is_none());
    assert!(mailbox.delete_consumer(&witness).await.unwrap().success);
}

#[tokio::test]
async fn a_missing_witness_prevents_head_replacement() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let mut hub = server.hub(0);
    let id = connect(&mut hub).await;
    let head = hub
        .session(id)
        .replace_head(None, b"original")
        .await
        .unwrap();
    let Published::Accepted(number) = head else {
        panic!("initial head: {head:?}")
    };
    remove_witness(&server).await;
    assert_eq!(
        hub.session(id)
            .replace_head(Some(number), b"replacement")
            .await,
        Err(Unavailable::SessionOver)
    );
    let fresh = connect(&mut hub).await;
    assert_eq!(
        hub.session(fresh).head().await.unwrap().unwrap().bytes,
        b"original"
    );
}

#[tokio::test]
async fn a_missing_witness_prevents_part_purge() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let mut hub = server.hub(0);
    let id = connect(&mut hub).await;
    assert_eq!(
        hub.session(id).upload(&part(0), b"survivor").await,
        Ok(Published::Accepted(1))
    );
    remove_witness(&server).await;
    assert_eq!(
        hub.session(id).purge_part(&part(0)).await,
        Err(Unavailable::SessionOver)
    );
    let fresh = connect(&mut hub).await;
    assert_eq!(
        hub.session(fresh).part(&part(0)).await,
        Ok(Some(b"survivor".to_vec()))
    );
}

#[tokio::test]
async fn a_missing_witness_prevents_implicitly_creating_a_missing_reader() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let mut hub = server.hub(0);
    let id = connect(&mut hub).await;
    remove_witness(&server).await;
    assert_eq!(
        hub.session(id).next(box_id(0).as_str(), 1, false).await,
        Err(Unavailable::SessionOver)
    );
    let mailbox = server
        .admin()
        .await
        .get_stream(HUB_MEMORY_BOX_STREAM)
        .await
        .unwrap();
    assert!(mailbox.consumer_names().next().await.is_none());
}

#[tokio::test]
async fn a_store_refusal_other_than_its_byte_limit_is_not_full() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    let admin = server.admin().await;
    for spec in hub_memory_box_streams() {
        let mut config = super::support::stream_config(spec);
        if config.name == HUB_MEMORY_BOX_STREAM {
            config.max_messages_per_subject = 1;
            config.discard_new_per_subject = true;
        }
        admin.create_stream(config).await.unwrap();
    }
    let mut hub = server.hub(0);
    let id = connect(&mut hub).await;
    let host = box_id(0);
    let mut session = hub.session(id);
    assert_eq!(
        session.publish(host.as_str(), "a", b"record").await,
        Ok(Published::Accepted(1))
    );
    let response = admin
        .client()
        .request(hub_memory_box_subject(&host), b"new".as_slice().into())
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&response.payload).unwrap();
    let error: async_nats::jetstream::Error =
        serde_json::from_value(json["error"].clone()).unwrap();
    assert_eq!(error.error_code(), ErrorCode::STREAM_STORE_FAILED);
    assert!(error.to_string().contains("per subject"), "{error}");
    assert_eq!(
        session.publish(host.as_str(), "b", b"record").await,
        Err(Unavailable::NoAnswer)
    );
    assert_eq!(session.message(1).await.unwrap().unwrap().id, "a");
}

#[tokio::test]
async fn a_foreign_file_subject_is_not_a_part() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let admin = server.admin().await;
    let legitimate = hub_memory_file_part_subject("fixture", 0).unwrap();
    let prefix = HUB_MEMORY_FILE_SUBJECT.strip_suffix('>').unwrap();
    let foreign = format!(
        "{prefix}foreign.{}",
        legitimate.strip_prefix(prefix).unwrap()
    );
    assert_eq!(
        admin
            .publish(foreign, Default::default())
            .await
            .unwrap()
            .await
            .unwrap()
            .sequence,
        1
    );
    let mut hub = server.hub(0);
    let id = connect(&mut hub).await;
    assert_eq!(
        hub.session(id).list_parts().await,
        Err(Unavailable::NoAnswer)
    );
}

#[tokio::test]
async fn next_rejects_each_incompatible_reader_shape() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let admin = server.admin().await;
    let mailbox = admin.get_stream(HUB_MEMORY_BOX_STREAM).await.unwrap();
    for (index, field) in ["subject", "group", "acknowledgement", "pending"]
        .into_iter()
        .enumerate()
    {
        let host = box_id(index);
        let name = hub_memory_box_consumer_name(&host);
        let inbox = module_deliver_prefix(&host, "magic-context").unwrap();
        let mut config = consumer::Config {
            name: Some(name.clone()),
            durable_name: Some(name.clone()),
            deliver_subject: Some(format!("{inbox}.{name}")),
            deliver_group: Some(name.clone()),
            ack_policy: AckPolicy::Explicit,
            max_ack_pending: 1,
            ..Default::default()
        };
        match field {
            "subject" => config.deliver_subject = Some(format!("{inbox}.foreign")),
            "group" => config.deliver_group = Some("foreign".into()),
            "acknowledgement" => config.ack_policy = AckPolicy::All,
            "pending" => config.max_ack_pending = 2,
            _ => unreachable!(),
        }
        let created = mailbox.create_consumer(config.clone()).await.unwrap();
        let actual = &created.cached_info().config;
        assert_eq!(actual.deliver_subject, config.deliver_subject, "{field}");
        assert_eq!(actual.deliver_group, config.deliver_group, "{field}");
        assert_eq!(actual.ack_policy, config.ack_policy, "{field}");
        assert_eq!(actual.max_ack_pending, config.max_ack_pending, "{field}");
        let mut hub = server.hub(index);
        let id = connect(&mut hub).await;
        assert_eq!(
            hub.session(id).next(host.as_str(), 1, false).await,
            Err(Unavailable::NoAnswer),
            "{field}"
        );
    }
}
