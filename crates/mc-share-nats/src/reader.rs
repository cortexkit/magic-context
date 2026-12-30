use std::time::Duration;

use async_nats::jetstream::{self, consumer, ErrorCode};
use cortexkit_bus_naming::federation::{
    hub_memory_box_consumer_name, BoxId, HUB_MEMORY_BOX_STREAM,
};
use futures_util::StreamExt;
use mc_share::hub::{Message, Unavailable};
use serde_json::json;

use crate::{
    connection::{Connection, REQUEST},
    protocol::{api, Reply},
    streams::message,
};

pub(crate) async fn next(
    connection: &Connection,
    inbox: &str,
    box_id: &BoxId,
    from: u64,
    restart: bool,
) -> Result<Option<Message>, Unavailable> {
    let name = hub_memory_box_consumer_name(box_id);
    let deliver = format!("{inbox}.{name}");
    connection
        .wait(&[&deliver], REQUEST, async {
            if restart {
                connection.require_witness().await?;
                let reply = api::<jetstream::stream::DeleteStatus>(
                    connection,
                    format!("CONSUMER.DELETE.{HUB_MEMORY_BOX_STREAM}.{name}"),
                    json!({}),
                )
                .await?;
                match reply {
                    Reply::Value(status) if status.success => {}
                    Reply::Error { error }
                        if error.error_code() == ErrorCode::CONSUMER_NOT_FOUND => {}
                    _ => return Err(Unavailable::NoAnswer),
                }
            }

            // The hub grants named push readers, not CONSUMER.MSG.NEXT. A queue
            // subscription lets two local copies share progress. Only one record
            // can be outstanding, and only while a next() call is listening.
            let mut subscription = connection
                .client
                .queue_subscribe(deliver.clone(), name.clone())
                .await
                .map_err(|_| Unavailable::NoAnswer)?;
            let reader = if restart {
                create(connection, &name, &deliver, from).await?
            } else {
                match api(
                    connection,
                    format!("CONSUMER.INFO.{HUB_MEMORY_BOX_STREAM}.{name}"),
                    json!({}),
                )
                .await?
                {
                    Reply::Value(info) => info,
                    Reply::Error { error }
                        if error.error_code() == ErrorCode::CONSUMER_NOT_FOUND =>
                    {
                        connection.require_witness().await?;
                        create(connection, &name, &deliver, from).await?
                    }
                    Reply::Error { .. } => return Err(Unavailable::NoAnswer),
                }
            };
            if reader.config.deliver_subject.as_deref() != Some(&deliver)
                || reader.config.deliver_group.as_deref() != Some(&name)
                || reader.config.ack_policy != consumer::AckPolicy::Explicit
                || reader.config.max_ack_pending != 1
            {
                return Err(Unavailable::NoAnswer);
            }
            if reader.num_pending == 0 && reader.num_ack_pending == 0 {
                return Ok(None);
            }

            let received = subscription.next().await.ok_or(Unavailable::NoAnswer)?;
            // Stop listening before acknowledging: the ACK releases the next
            // record, which must not be delivered into this call's subscription.
            subscription
                .unsubscribe()
                .await
                .map_err(|_| Unavailable::NoAnswer)?;
            let received = jetstream::Message {
                message: received,
                context: connection.jetstream.clone(),
            };
            let info = received.info().map_err(|_| Unavailable::NoAnswer)?;
            if info.stream != HUB_MEMORY_BOX_STREAM
                || info.consumer != name
                || received.status.is_some()
            {
                return Err(Unavailable::NoAnswer);
            }
            let ack = received
                .reply
                .as_ref()
                .ok_or(Unavailable::NoAnswer)?
                .to_string();
            let record = message(
                received.subject.as_str(),
                info.stream_sequence,
                received.headers.as_ref().ok_or(Unavailable::NoAnswer)?,
                &received.payload,
            )?;
            drop(received);
            let receipt = connection.request(ack, b"+ACK", None, REQUEST).await?;
            if receipt.status.is_some() {
                return Err(Unavailable::NoAnswer);
            }
            Ok(Some(record))
        })
        .await
}

async fn create(
    connection: &Connection,
    name: &str,
    deliver: &str,
    from: u64,
) -> Result<consumer::Info, Unavailable> {
    let config = consumer::Config {
        name: Some(name.into()),
        durable_name: Some(name.into()),
        deliver_subject: Some(deliver.into()),
        deliver_group: Some(name.into()),
        deliver_policy: consumer::DeliverPolicy::ByStartSequence {
            start_sequence: from.max(1),
        },
        ack_policy: consumer::AckPolicy::Explicit,
        ack_wait: Duration::from_secs(1),
        max_ack_pending: 1,
        ..Default::default()
    };
    match api(
        connection,
        format!("CONSUMER.CREATE.{HUB_MEMORY_BOX_STREAM}.{name}"),
        json!({"stream_name": HUB_MEMORY_BOX_STREAM, "config": config, "action": "create"}),
    )
    .await?
    {
        Reply::Value(info) => Ok(info),
        Reply::Error { .. } => Err(Unavailable::NoAnswer),
    }
}
