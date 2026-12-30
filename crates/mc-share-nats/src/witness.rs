use std::time::Duration;

use async_nats::{
    jetstream::{consumer, ErrorCode},
    StatusCode, Subscriber,
};
use cortexkit_bus_naming::federation::HUB_MEMORY_BOX_STREAM;
use futures_util::StreamExt;
use mc_share::hub::Unavailable;
use serde_json::json;
use tokio::time::{sleep, timeout};

use crate::{
    connection::{Wire, REQUEST},
    protocol::{api, Reply},
};

const HEARTBEAT: Duration = Duration::from_secs(5);
const UNREACHABLE: Duration = Duration::from_secs(30);

pub(crate) struct Witness {
    pub(crate) name: String,
    messages: Subscriber,
}

pub(crate) async fn create(wire: &Wire) -> Result<Witness, Unavailable> {
    let deliver = wire.client.new_inbox();
    wire.wait(&[&deliver], REQUEST, async {
        let messages = wire
            .client
            .subscribe(deliver.clone())
            .await
            .map_err(|_| Unavailable::NoAnswer)?;
        // Keep this separate from the durable reader. The reader can be
        // recreated to repair its cursor without changing the hub witness.
        let config = consumer::Config {
            deliver_subject: Some(deliver.clone()),
            deliver_policy: consumer::DeliverPolicy::New,
            ack_policy: consumer::AckPolicy::None,
            headers_only: true,
            memory_storage: true,
            idle_heartbeat: HEARTBEAT,
            inactive_threshold: UNREACHABLE,
            ..Default::default()
        };
        let info: consumer::Info = api(
            wire,
            format!("CONSUMER.CREATE.{HUB_MEMORY_BOX_STREAM}"),
            json!({"stream_name": HUB_MEMORY_BOX_STREAM, "config": config, "action": "create"}),
        )
        .await?
        .value()?;
        if info.name.is_empty()
            || info.config.durable_name.is_some()
            || !info.config.memory_storage
            || info.config.deliver_subject.as_deref() != Some(&deliver)
        {
            return Err(Unavailable::NoAnswer);
        }
        Ok(Witness {
            name: info.name,
            messages,
        })
    })
    .await
}

/// A leaf connection can be replaced without ending the module's socket.
/// Check the volatile reader before a write that can remove or replace data.
/// The check and the write are separate requests: they do not fence a hub
/// replacement that manages to fit between a positive reply and the write.
pub(crate) async fn check(wire: &Wire, name: &str) -> Result<(), Unavailable> {
    match api::<consumer::Info>(
        wire,
        format!("CONSUMER.INFO.{HUB_MEMORY_BOX_STREAM}.{name}"),
        json!({}),
    )
    .await?
    {
        Reply::Value(info) if info.name == name && info.config.memory_storage => Ok(()),
        Reply::Error { error }
            if matches!(
                error.error_code(),
                ErrorCode::CONSUMER_NOT_FOUND | ErrorCode::STREAM_NOT_FOUND
            ) =>
        {
            wire.end();
            Err(Unavailable::SessionOver)
        }
        _ => Err(Unavailable::NoAnswer),
    }
}

pub(crate) async fn monitor(wire: &Wire, mut witness: Witness) {
    loop {
        match timeout(HEARTBEAT * 3, alive(&mut witness.messages)).await {
            Ok(true) => continue,
            Ok(false) => break,
            Err(_) => {}
        }
        let recovering = async {
            loop {
                tokio::select! {
                    result = check(wire, &witness.name) => match result {
                        Ok(()) => return true,
                        Err(Unavailable::SessionOver) => return false,
                        Err(Unavailable::NoAnswer) => {},
                    },
                    result = alive(&mut witness.messages) => return result,
                }
                sleep(Duration::from_secs(1)).await;
            }
        };
        if !timeout(UNREACHABLE, recovering).await.unwrap_or(false) {
            break;
        }
    }
    wire.end();
}

async fn alive(messages: &mut Subscriber) -> bool {
    while let Some(message) = messages.next().await {
        if matches!(message.status, None | Some(StatusCode::IDLE_HEARTBEAT)) {
            return true;
        }
    }
    false
}
