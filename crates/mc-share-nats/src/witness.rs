use std::{future::Future, time::Duration};

use async_nats::{
    jetstream::{consumer, ErrorCode},
    Message, StatusCode, Subscriber,
};
use cortexkit_bus_naming::federation::HUB_MEMORY_BOX_STREAM;
use futures_util::{Stream, StreamExt};
use mc_share::hub::Unavailable;
use serde_json::json;
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};

use crate::{
    connection::{signal_arrival, Wire, REQUEST},
    protocol::{api, Reply},
};

// JetStream push heartbeats must be at least 100 ms. Its inactivity limit
// is separate and runs when delivery loses subscription interest; keeping
// it longer than three beats lets a briefly cut leaf keep its witness.
pub(crate) const HEARTBEAT: Duration = Duration::from_secs(60);
const INACTIVE_THRESHOLD: Duration = Duration::from_secs(10 * 60);
const UNREACHABLE: Duration = Duration::from_secs(10 * 60);

pub(crate) struct Witness {
    pub(crate) name: String,
    messages: Subscriber,
}

pub(crate) async fn create(wire: &Wire) -> Result<Option<Witness>, Unavailable> {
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
            inactive_threshold: INACTIVE_THRESHOLD,
            ..Default::default()
        };
        let reply = api::<consumer::Info>(
            wire,
            format!("CONSUMER.CREATE.{HUB_MEMORY_BOX_STREAM}"),
            json!({"stream_name": HUB_MEMORY_BOX_STREAM, "config": config, "action": "create"}),
        )
        .await?;
        let info = match reply {
            Reply::Error { error }
                if error.error_code() == async_nats::jetstream::ErrorCode::STREAM_NOT_FOUND =>
            {
                return Ok(None)
            }
            reply => reply.value()?,
        };
        if info.name.is_empty()
            || info.config.durable_name.is_some()
            || !info.config.memory_storage
            || info.config.deliver_subject.as_deref() != Some(&deliver)
            || info.config.idle_heartbeat != HEARTBEAT
            || info.config.inactive_threshold != INACTIVE_THRESHOLD
        {
            return Err(Unavailable::NoAnswer);
        }
        Ok(Some(Witness {
            name: info.name,
            messages,
        }))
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

pub(crate) async fn monitor(
    wire: &Wire,
    mut witness: Witness,
    arrivals: &watch::Sender<u64>,
    heartbeat: Duration,
) {
    watch_witness(
        &mut witness.messages,
        arrivals,
        heartbeat,
        UNREACHABLE,
        || check(wire, &witness.name),
    )
    .await;
    wire.end();
}

async fn watch_witness<F: Future<Output = Result<(), Unavailable>>>(
    messages: &mut (impl Stream<Item = Message> + Unpin),
    arrivals: &watch::Sender<u64>,
    heartbeat: Duration,
    unreachable: Duration,
    mut probe: impl FnMut() -> F,
) {
    loop {
        match timeout(heartbeat * 3, alive(messages, arrivals)).await {
            Ok(true) => continue,
            Ok(false) => break,
            Err(_) => {}
        }
        let recovering = async {
            let mut backoff = Duration::from_secs(1);
            loop {
                tokio::select! {
                    result = probe() => match result {
                        Ok(()) => return true,
                        Err(Unavailable::SessionOver) => return false,
                        Err(Unavailable::NoAnswer) => {},
                    },
                    result = alive(messages, arrivals) => return result,
                }
                tokio::select! {
                    result = alive(messages, arrivals) => return result,
                    _ = sleep(backoff) => {},
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        };
        if !timeout(unreachable, recovering).await.unwrap_or(false) {
            break;
        }
    }
}

async fn alive(
    messages: &mut (impl Stream<Item = Message> + Unpin),
    arrivals: &watch::Sender<u64>,
) -> bool {
    while let Some(message) = messages.next().await {
        match message.status {
            None => {
                signal_arrival(arrivals);
                return true;
            }
            Some(StatusCode::IDLE_HEARTBEAT) => return true,
            Some(_) => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn witness_probes_after_three_missed_beats_then_gives_up_without_an_answer() {
        let heartbeat = Duration::from_millis(20);
        let unreachable = Duration::from_millis(80);
        let (arrivals, _) = watch::channel(0);
        let first_probe = Cell::new(None);
        let started = Instant::now();
        timeout(
            Duration::from_secs(1),
            watch_witness(
                &mut futures_util::stream::pending(),
                &arrivals,
                heartbeat,
                unreachable,
                || {
                    first_probe.set(Some(started.elapsed()));
                    std::future::ready(Err(Unavailable::NoAnswer))
                },
            ),
        )
        .await
        .expect("the witness should give up after its unanswered probe");
        let first_probe = first_probe.get().unwrap();
        assert!((heartbeat * 3..heartbeat * 4).contains(&first_probe));
        assert!(
            (first_probe + unreachable..first_probe + unreachable + heartbeat)
                .contains(&started.elapsed())
        );
        assert_eq!(*arrivals.borrow(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn witness_retries_back_off_but_mail_wakes_the_session_without_waiting() {
        let (send, mut receive) = tokio::sync::mpsc::channel(1);
        let mut messages = futures_util::stream::poll_fn(|cx| receive.poll_recv(cx));
        let (arrivals, mut wakeup) = watch::channel(0);
        let started = Instant::now();
        let probes = RefCell::new(Vec::new());
        let monitor = watch_witness(
            &mut messages,
            &arrivals,
            Duration::from_secs(1),
            UNREACHABLE,
            || {
                probes.borrow_mut().push(started.elapsed().as_secs());
                std::future::ready(Err(Unavailable::NoAnswer))
            },
        );
        tokio::select! {
            _ = monitor => panic!("the witness ended during a recoverable gap"),
            _ = async {
                sleep(Duration::from_secs(96)).await;
                assert_eq!(*probes.borrow(), [3, 4, 6, 10, 18, 34, 64, 94]);
                send.send(Message {
                    subject: "fixture".into(), reply: None, payload: Default::default(),
                    headers: None, status: None, description: None, length: 0,
                }).await.unwrap();
                timeout(Duration::from_millis(100), wakeup.changed()).await.unwrap().unwrap();
                assert_eq!(*wakeup.borrow(), 1);
            } => {},
        }
    }
}
