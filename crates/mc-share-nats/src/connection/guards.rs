use super::*;
use cortexkit_bus_naming::federation::HUB_MEMORY_BOX_STREAM;
use serde_json::json;
use std::collections::HashMap;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

async fn listener() -> (Dial, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("nats://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    (
        Dial {
            address,
            options: ConnectOptions::new(),
        },
        listener,
    )
}

async fn handshake(listener: TcpListener) -> BufReader<TcpStream> {
    let (mut socket, _) = listener.accept().await.unwrap();
    socket
        .write_all(b"INFO {\"server_id\":\"fixture\",\"max_payload\":33554432}\r\n")
        .await
        .unwrap();
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    loop {
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "PING\r\n" {
            break;
        }
        line.clear();
    }
    socket.get_mut().write_all(b"PONG\r\n").await.unwrap();
    socket
}

async fn hub_that_loses_its_witness(listener: TcpListener) {
    let mut socket = handshake(listener).await;
    let mut subscriptions = HashMap::new();
    let create = format!("{HUB_API_PREFIX}.CONSUMER.CREATE.{HUB_MEMORY_BOX_STREAM}");
    let info = format!("{HUB_API_PREFIX}.CONSUMER.INFO.{HUB_MEMORY_BOX_STREAM}.witness");
    let mut line = String::new();
    loop {
        line.clear();
        if socket.read_line(&mut line).await.unwrap() == 0 {
            break;
        }
        let fields = line.split_whitespace().collect::<Vec<_>>();
        match fields.as_slice() {
            ["PING"] => socket.get_mut().write_all(b"PONG\r\n").await.unwrap(),
            ["SUB", subject, sid] => {
                subscriptions.insert((*subject).to_owned(), (*sid).to_owned());
            }
            ["UNSUB", ..] => {}
            ["PUB", subject, reply, length] => {
                let length = length.parse::<usize>().unwrap();
                let mut payload = vec![0; length + 2];
                socket.read_exact(&mut payload).await.unwrap();
                let request: serde_json::Value =
                    serde_json::from_slice(&payload[..length]).unwrap();
                let response = if *subject == create {
                    json!({
                        "stream_name": HUB_MEMORY_BOX_STREAM, "name": "witness", "created": "2025-01-01T00:00:00Z",
                        "config": request["config"],
                        "delivered": {"consumer_seq":0,"stream_seq":0}, "ack_floor": {"consumer_seq":0,"stream_seq":0},
                        "num_ack_pending":0, "num_redelivered":0, "num_waiting":0, "num_pending":0
                    })
                } else {
                    assert_eq!(*subject, info);
                    json!({"error":{"code":404,"err_code":10014,"description":"consumer not found"}})
                }.to_string();
                let sid = &subscriptions[*reply];
                let packet = format!("MSG {reply} {sid} {}\r\n{response}\r\n", response.len());
                socket.get_mut().write_all(packet.as_bytes()).await.unwrap();
            }
            _ => panic!("unexpected NATS fixture command: {line}"),
        }
    }
}

#[tokio::test]
async fn the_session_thread_ends_when_the_hub_loses_its_witness() {
    let (dial, listener) = listener().await;
    let peer = tokio::spawn(hub_that_loses_its_witness(listener));
    let (arrivals, mut wakeup) = watch::channel(0);
    let (mut thread, opened) = SessionThread::start(
        dial,
        "_INBOX".into(),
        Arc::new(|_| {}),
        arrivals,
        Duration::from_millis(20),
    )
    .unwrap();
    let connection = timeout(REQUEST, opened).await.unwrap().unwrap().unwrap();
    timeout(REQUEST, wakeup.wait_for(|count| *count > 0))
        .await
        .unwrap()
        .unwrap();
    assert!(
        !connection.live(),
        "the socket remained open until the monitor ended it"
    );
    thread.stop().await;
    thread.join.join().unwrap();
    peer.await.unwrap();
}

async fn idle_wire() -> (Wire, oneshot::Sender<()>, watch::Receiver<bool>) {
    let (dial, listener) = listener().await;
    let (disconnect, disconnected) = oneshot::channel();
    tokio::spawn(async move {
        let _socket = handshake(listener).await;
        let _ = disconnected.await;
    });
    let (denied, denials) = watch::channel(HashSet::new());
    // Keep the event signal separate from the wire's watch so tests can
    // exercise a changed connection state whose event never reached it.
    let (event, seen) = watch::channel(false);
    let client = timeout(
        REQUEST,
        establish(dial, "_INBOX".into(), Arc::new(|_| {}), denied, event),
    )
    .await
    .unwrap()
    .unwrap();
    let wire = Wire {
        jetstream: async_nats::jetstream::with_prefix(client.clone(), HUB_API_PREFIX),
        client,
        ended: watch::channel(false).0,
        denials,
        unconfirmed_write: Mutex::new(false),
    };
    (wire, disconnect, seen)
}

#[tokio::test]
async fn a_reply_that_finishes_with_the_session_is_not_returned() {
    let (wire, _keep_open, _) = idle_wire().await;
    let answer = wire
        .wait(&[], REQUEST, async {
            wire.end();
            Ok("server answer")
        })
        .await;
    assert_eq!(answer, Err(Unavailable::SessionOver));
}

#[tokio::test]
async fn a_request_is_not_polled_after_the_socket_ends_even_without_the_event() {
    let (wire, disconnect, mut seen) = idle_wire().await;
    disconnect.send(()).unwrap();
    timeout(REQUEST, seen.wait_for(|ended| *ended))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wire.client.connection_state(), State::Disconnected);
    assert!(!*wire.ended.borrow());

    let answer: Result<(), Unavailable> = wire
        .wait(&[], REQUEST, async {
            panic!("a request started on an ended socket");
        })
        .await;
    assert_eq!(answer, Err(Unavailable::SessionOver));
}

#[tokio::test]
async fn a_second_request_is_not_queued_behind_a_write_that_is_still_buffered() {
    let (dial, listener) = listener().await;
    let (first_seen, first_written) = oneshot::channel();
    let (resume, wait_for_resume) = oneshot::channel();
    let peer = tokio::spawn(async move {
        let mut socket = handshake(listener).await;
        let mut forwarded = Vec::new();
        let mut pause = Some((first_seen, wait_for_resume));
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
            let fields: Vec<_> = line.split_whitespace().collect();
            match fields.as_slice() {
                ["PING"] => socket.get_mut().write_all(b"PONG\r\n").await.unwrap(),
                ["PUB", subject, _, length] => {
                    forwarded.push((*subject).to_owned());
                    if let Some((seen, resume)) = pause.take() {
                        seen.send(()).unwrap();
                        resume.await.unwrap();
                    }
                    let length = length.parse::<u64>().unwrap() + 2;
                    let read =
                        tokio::io::copy(&mut (&mut socket).take(length), &mut tokio::io::sink())
                            .await
                            .unwrap();
                    assert_eq!(read, length);
                    if *subject == "third" {
                        return forwarded;
                    }
                }
                ["SUB" | "UNSUB", ..] => {}
                _ => panic!("unexpected NATS fixture command: {line}"),
            }
        }
    });
    let (denied, denials) = watch::channel(HashSet::new());
    let ended = watch::channel(false).0;
    let client = establish(
        dial,
        "_INBOX".into(),
        Arc::new(|_| {}),
        denied,
        ended.clone(),
    )
    .await
    .unwrap();
    let wire = Wire {
        jetstream: async_nats::jetstream::with_prefix(client.clone(), HUB_API_PREFIX),
        client,
        ended,
        denials,
        unconfirmed_write: Mutex::new(false),
    };
    // The test peer stops reading after PUB, leaving this oversized fixture
    // write in the client's buffer. Real request bodies are much smaller.
    let body = vec![0; 24 * 1024 * 1024];
    tokio::select! {
        seen = first_written => seen.unwrap(),
        result = wire.request("first".into(), &body, None, REQUEST) => panic!("the first request completed: {result:?}"),
    }
    assert!(matches!(
        wire.request(
            "second".into(),
            b"blocked",
            None,
            Duration::from_millis(100)
        )
        .await,
        Err(Unavailable::NoAnswer)
    ));
    resume.send(()).unwrap();
    tokio::select! {
        messages = peer => assert_eq!(messages.unwrap(), ["first", "third"]),
        result = wire.request("third".into(), b"after flush", None, REQUEST) => panic!("the peer did not see the third write: {result:?}"),
    }
}
