use std::{
    collections::HashSet,
    future::Future,
    ops::Deref,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use async_nats::{connection::State, Client, ConnectOptions, Event, ServerAddr, ServerError};
use cortexkit_bus_naming::federation::{module_deliver_prefix, BoxId, HUB_API_PREFIX};
use mc_share::hub::{Hub, SessionId, Unavailable};
use tokio::{
    sync::{oneshot, watch, Mutex},
    time::{sleep, timeout},
};

pub(crate) const REQUEST: Duration = Duration::from_secs(10);
pub(crate) const UPLOAD: Duration = Duration::from_secs(30);
const HANDSHAKE_POLL: Duration = Duration::from_millis(25);
const DISCONNECT_BACKSTOP: Duration = Duration::from_secs(5);
const MODULE: &str = "magic-context";

/// A single hub address and fresh authentication/TLS options for one dial.
pub struct Dial {
    pub address: ServerAddr,
    pub options: ConnectOptions,
}

/// Factory and owner of the current connection. Opening another one retires
/// the old one; a session ID never follows that replacement.
pub struct NatsHub {
    pub(crate) box_id: BoxId,
    pub(crate) inbox: String,
    dial: Box<dyn FnMut() -> Result<Dial, Unavailable> + Send>,
    observer: Arc<dyn Fn(Event) + Send + Sync>,
    connection: Option<Connection>,
    thread: Option<SessionThread>,
    generation: u64,
    arrivals: watch::Sender<u64>,
    mailbox_missing: bool,
}

impl NatsHub {
    /// Use the exact inbox granted by the credential for requests and subscriptions.
    pub fn with_inbox_prefix(mut self, inbox: String) -> Self {
        self.inbox = inbox;
        self
    }

    /// The factory supplies authentication, TLS and exactly one address. The
    /// transport owns inbox routing, queue bounds, timeouts, event dispatch
    /// and reconnection settings; it sets those options after the factory.
    /// Authentication runs on the connection's runtime: callbacks must not
    /// block it or start tasks that need to outlive the session.
    pub fn new(
        box_id: BoxId,
        dial: impl FnMut() -> Result<Dial, Unavailable> + Send + 'static,
    ) -> Self {
        let inbox =
            module_deliver_prefix(&box_id, MODULE).expect("fixed module and validated box ID");
        Self {
            box_id,
            inbox,
            dial: Box::new(dial),
            observer: Arc::new(|_| {}),
            connection: None,
            thread: None,
            generation: 0,
            arrivals: watch::channel(0).0,
            mailbox_missing: false,
        }
    }

    /// True only when JetStream said the mailbox stream did not exist.
    pub fn mailbox_missing(&self) -> bool {
        self.mailbox_missing
    }

    /// Observe client events without replacing the transport's own callback.
    /// This observer runs on the connection's runtime and must not block it.
    #[must_use]
    pub fn with_event_observer(mut self, observer: impl Fn(Event) + Send + Sync + 'static) -> Self {
        self.observer = Arc::new(observer);
        self
    }

    /// Subscribe once for wakeups when mail arrives or a session ends.
    /// A change means "look at the hub", not a message count or sequence.
    /// Your own messages count, too. Bursts may coalesce, and the
    /// subscription follows new sessions.
    pub fn arrivals(&self) -> watch::Receiver<u64> {
        self.arrivals.subscribe()
    }

    /// Ends the session, if there is one, and returns when its thread and runtime are gone.
    /// This also cancels a connection whose opening was interrupted.
    pub async fn close(&mut self) {
        self.connection = None;
        if let Some(thread) = self.thread.as_mut() {
            thread.stop().await;
        }
        if let Some(thread) = self.thread.take() {
            // The thread has already shut down the runtime; join now only
            // to account for the remainder of the thread's exit.
            let _ = thread.join.join();
        }
    }
}

impl Hub for NatsHub {
    type Connection<'a> = NatsSession<'a>;

    async fn connect(&mut self) -> Result<SessionId, Unavailable> {
        self.close().await;
        self.mailbox_missing = false;
        let generation = self
            .generation
            .checked_add(1)
            .ok_or(Unavailable::NoAnswer)?;
        let dial = (self.dial)()?;
        let (thread, opened) = SessionThread::start(
            dial,
            self.inbox.clone(),
            self.observer.clone(),
            self.arrivals.clone(),
            crate::witness::HEARTBEAT,
        )?;
        // Store the stop and completion handles before waiting for the dial.
        // Dropping this connect future must not detach its session thread.
        self.thread = Some(thread);
        let connection = match timeout(REQUEST * 2, opened).await {
            Ok(Ok(Some(connection))) => connection,
            result => {
                self.mailbox_missing = matches!(result, Ok(Ok(None)));
                self.close().await;
                return Err(Unavailable::NoAnswer);
            }
        };
        self.generation = generation;
        self.connection = Some(connection);
        Ok(SessionId(self.generation))
    }

    fn session(&mut self, id: SessionId) -> NatsSession<'_> {
        NatsSession {
            connection: (id == SessionId(self.generation))
                .then_some(self.connection.as_ref())
                .flatten(),
            box_id: &self.box_id,
            inbox: &self.inbox,
        }
    }
}

/// A borrowed handle restricted to one connection incarnation.
pub struct NatsSession<'a> {
    connection: Option<&'a Connection>,
    pub(crate) box_id: &'a BoxId,
    pub(crate) inbox: &'a str,
}

impl NatsSession<'_> {
    pub(crate) fn connection(&self) -> Result<&Connection, Unavailable> {
        self.connection
            .filter(|connection| connection.live())
            .ok_or(Unavailable::SessionOver)
    }
}

pub(crate) struct Connection {
    wire: Arc<Wire>,
    witness: String,
}

pub(crate) struct Wire {
    pub(crate) client: Client,
    pub(crate) jetstream: async_nats::jetstream::Context,
    ended: watch::Sender<bool>,
    denials: watch::Receiver<HashSet<String>>,
    unconfirmed_write: Mutex<bool>,
}

impl Deref for Connection {
    type Target = Wire;

    fn deref(&self) -> &Wire {
        &self.wire
    }
}

struct SessionThread {
    stop: Option<oneshot::Sender<()>>,
    stopped: oneshot::Receiver<()>,
    join: std::thread::JoinHandle<()>,
}

impl SessionThread {
    fn start(
        dial: Dial,
        inbox: String,
        observer: Arc<dyn Fn(Event) + Send + Sync>,
        arrivals: watch::Sender<u64>,
        witness_heartbeat: Duration,
    ) -> Result<(Self, oneshot::Receiver<Option<Connection>>), Unavailable> {
        let (stop, stopping) = oneshot::channel();
        let (ready, opened) = oneshot::channel();
        let (end, _) = watch::channel(false);
        let (done, stopped) = oneshot::channel();
        let (denied, denials) = watch::channel(HashSet::new());
        let join = std::thread::Builder::new()
            .name("mc-share-nats".into())
            .spawn(move || {
                // Both async-nats tasks are spawned on this current-thread runtime.
                // Stopping it cancels the handler (including its old socket and
                // queued commands), not just the caller waiting for the reply.
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                let mut announced = false;
                runtime.block_on(async {
                    let serve = async {
                        let client = timeout(
                            REQUEST,
                            establish(dial, inbox, observer, denied, end.clone()),
                        )
                        .await
                        .ok()
                        .and_then(Result::ok);
                        let Some(client) = client else { return };
                        let wire = Arc::new(Wire {
                            jetstream: async_nats::jetstream::with_prefix(
                                client.clone(),
                                HUB_API_PREFIX,
                            ),
                            client,
                            ended: end,
                            denials,
                            unconfirmed_write: Mutex::new(false),
                        });
                        let witness = match crate::witness::create(&wire).await {
                            Ok(Some(witness)) => witness,
                            Ok(None) => { let _ = ready.send(None); return; }
                            Err(_) => return,
                        };
                        if ready
                            .send(Some(Connection {
                                wire: wire.clone(),
                                witness: witness.name.clone(),
                            }))
                            .is_err()
                        {
                            return;
                        }
                        announced = true;
                        tokio::select! {
                            _ = wire.closed() => {},
                            _ = crate::witness::monitor(&wire, witness, &arrivals, witness_heartbeat) => {},
                        }
                    };
                    tokio::select! { biased; _ = stopping => {}, _ = serve => {} }
                });
                runtime.shutdown_background();
                if announced {
                    signal_arrival(&arrivals);
                }
                let _ = done.send(());
            })
            .map_err(|_| Unavailable::NoAnswer)?;
        Ok((
            Self {
                stop: Some(stop),
                stopped,
                join,
            },
            opened,
        ))
    }

    async fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        // Borrowing the receiver keeps the same completion wait alive if
        // the caller cancels close and later calls it again.
        let _ = (&mut self.stopped).await;
    }
}

impl Connection {
    pub(crate) async fn require_witness(&self) -> Result<(), Unavailable> {
        crate::witness::check(self, &self.witness).await
    }
}

pub(crate) fn signal_arrival(arrivals: &watch::Sender<u64>) {
    arrivals.send_modify(|count| *count = count.saturating_add(1));
}

impl Wire {
    pub(crate) fn end(&self) {
        self.ended.send_replace(true);
    }

    async fn closed(&self) {
        wait_for_disconnect(&self.ended, || self.client.connection_state()).await;
    }

    fn live(&self) -> bool {
        !*self.ended.borrow() && self.client.connection_state() == State::Connected
    }

    pub(crate) async fn wait<T>(
        &self,
        subjects: &[&str],
        limit: Duration,
        work: impl Future<Output = Result<T, Unavailable>>,
    ) -> Result<T, Unavailable> {
        if !self.live() {
            return Err(Unavailable::SessionOver);
        }
        let mut ended = self.ended.subscribe();
        let mut denials = self.denials.clone();
        let result = tokio::select! {
            biased;
            _ = ended.wait_for(|ended| *ended) => Err(Unavailable::SessionOver),
            _ = denials.wait_for(|denials| subjects.iter().any(|subject| denials.contains(*subject))) => Err(Unavailable::NoAnswer),
            result = timeout(limit, work) => result.unwrap_or(Err(Unavailable::NoAnswer)),
        };
        if self.live() {
            result
        } else {
            Err(Unavailable::SessionOver)
        }
    }

    pub(crate) async fn request(
        &self,
        subject: String,
        payload: &[u8],
        headers: Option<async_nats::HeaderMap>,
        limit: Duration,
    ) -> Result<async_nats::Message, Unavailable> {
        let inbox = self.client.new_inbox();
        let mapped = mapped_subject(&subject);
        let subjects = [
            &subject[..],
            &inbox[..],
            mapped.as_deref().unwrap_or(&subject),
        ];
        self.wait(&subjects, limit, async {
            let mut unconfirmed_write = self.unconfirmed_write.lock().await;
            // After a timeout or cancellation the last write can still be
            // in the client's buffer. Wait for it to leave that buffer before
            // copying a replacement, without assuming the server applied it.
            if *unconfirmed_write {
                self.client
                    .flush()
                    .await
                    .map_err(|_| Unavailable::NoAnswer)?;
            }
            let mut request = async_nats::Request::new()
                .inbox(inbox.clone())
                .payload(payload.to_vec().into());
            if let Some(headers) = headers {
                request = request.headers(headers);
            }
            *unconfirmed_write = true;
            let reply = self
                .client
                .send_request(subject.clone(), request)
                .await
                .map_err(|_| Unavailable::NoAnswer)?;
            *unconfirmed_write = false;
            Ok(reply)
        })
        .await
    }
}

async fn wait_for_disconnect(ended: &watch::Sender<bool>, state: impl Fn() -> State) {
    let mut events = ended.subscribe();
    let backstop = async {
        // The client can drop events when its bounded queue fills. Its
        // connection state cannot return to Connected in this session.
        while state() == State::Connected {
            sleep(DISCONNECT_BACKSTOP).await;
        }
        ended.send_replace(true);
    };
    tokio::select! { _ = events.wait_for(|ended| *ended) => {}, _ = backstop => {} }
}

fn mapped_subject(subject: &str) -> Option<String> {
    let suffix = subject.strip_prefix(HUB_API_PREFIX)?.strip_prefix('.')?;
    Some(if suffix.starts_with("$KV.") {
        suffix.to_owned()
    } else {
        format!("$JS.API.{suffix}")
    })
}

async fn establish(
    dial: Dial,
    inbox: String,
    observer: Arc<dyn Fn(Event) + Send + Sync>,
    denied: watch::Sender<HashSet<String>>,
    ended: watch::Sender<bool>,
) -> Result<Client, async_nats::ConnectError> {
    let first = AtomicBool::new(true);
    // async-nats 0.50 resets its attempt counter after success, and treats
    // max_reconnects(0) as unlimited. The default selector calls the delay
    // hook before every dial. With one address, discovery off and no custom
    // selector, only the first call can dial; after disconnect the handler
    // parks until its runtime is stopped, so it cannot replay queued commands.
    let options = dial
        .options
        .ignore_discovered_servers()
        .reconnect_to_server_callback(|_, _| async { None })
        .reconnect_delay_callback(move |_| {
            if first.swap(false, Ordering::Relaxed) {
                Duration::ZERO
            } else {
                Duration::MAX
            }
        })
        .custom_inbox_prefix(inbox)
        .client_capacity(1)
        .subscription_capacity(1)
        .request_timeout(None)
        .event_callback(move |event| {
            if matches!(event, Event::Disconnected | Event::Closed) {
                ended.send_replace(true);
            }
            if let Event::ServerError(ServerError::Other(text)) = &event {
                if let Some(subject) = denied_subject(text) {
                    denied.send_if_modified(|subjects| {
                        if !subjects.insert(subject.to_owned()) {
                            return false;
                        }
                        tracing::warn!(%subject, "shared-memory hub permission refused");
                        true
                    });
                }
            }
            (observer)(event);
            std::future::ready(())
        });
    let client = options.connect(dial.address).await?;
    // With retry_on_initial_connect the handle can precede the handshake.
    while client.connection_state() == State::Pending {
        sleep(HANDSHAKE_POLL).await;
    }
    Ok(client)
}

fn denied_subject(error: &str) -> Option<&str> {
    let tail = error.strip_prefix("Permissions Violation for ")?;
    let quoted = tail
        .strip_prefix("Publish to ")
        .or_else(|| tail.strip_prefix("Subscription to "))?;
    let (subject, _) = quoted.strip_prefix('"')?.split_once('"')?;
    Some(subject)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test]
    async fn a_dropped_close_keeps_its_thread_completion_handle() {
        let mut hub = NatsHub::new(BoxId::parse(&"0".repeat(32)).unwrap(), || {
            Err(Unavailable::NoAnswer)
        });
        let (stop, mut stopping) = oneshot::channel();
        let (done, stopped) = oneshot::channel();
        let (release, exiting) = std::sync::mpsc::channel();
        let join = std::thread::spawn(move || {
            exiting.recv().unwrap();
            let _ = done.send(());
        });
        hub.thread = Some(SessionThread {
            stop: Some(stop),
            stopped,
            join,
        });
        tokio::select! {
            _ = hub.close() => panic!("close completed before the thread exited"),
            signal = &mut stopping => signal.unwrap(),
        }
        let second = hub.close();
        tokio::pin!(second);
        tokio::select! {
            biased;
            _ = &mut second => panic!("the second close lost the completion handle"),
            _ = std::future::ready(()) => {},
        }
        release.send(()).unwrap();
        timeout(REQUEST, second).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn state_backstop_notifies_waiters_when_disconnect_event_is_lost() {
        let connected = Cell::new(true);
        let (ended, mut request) = watch::channel(false);
        let monitor = wait_for_disconnect(&ended, || {
            if connected.get() {
                State::Connected
            } else {
                State::Disconnected
            }
        });
        tokio::pin!(monitor);
        tokio::select! {
            biased;
            _ = &mut monitor => panic!("a live connection ended"),
            _ = std::future::ready(()) => {},
        }

        connected.set(false);
        // Unlike the state change, no event updates the request's watch.
        tokio::select! {
            _ = sleep(Duration::from_secs(4)) => {},
            _ = &mut monitor => panic!("the state backstop ran before five seconds"),
        }
        assert!(!*request.borrow());

        timeout(Duration::from_millis(1100), monitor)
            .await
            .expect("the state backstop did not run at five seconds");
        assert!(*request.borrow_and_update());
    }
}

#[cfg(test)]
mod guards;
