//! The module's connection to the bus ([`Bus`]), and its `docs_proposal` v1
//! notices, which say that a project has a new docs-upkeep proposal
//! ([`crate::docs_proposals`]). The same connection carries the
//! `memory_changed` wakes ([`crate::memory_changed`]), the watch on
//! Entorhinal's change markers ([`crate::entorhinal_changes`]) and the
//! reader of the runners' run-end events ([`crate::run_ends`]).
//!
//! The daemon serves no call that publishes a module's event, so the module
//! publishes to the bus itself: it opens a route to ck-bus
//! (`ckbus`, the NATS credential module) through the CortexKit daemon, has it issue a NATS
//! credential, connects with it (ck-bus signs each connection nonce), and
//! renews it before it expires. Credential material is never logged, and
//! each credential's `Debug` leaves it out. ck-bus keeps one live credential
//! per module per plane: issuing a second revokes the first and closes its
//! connections. Local users share the session [`Bus`] holds. The memory
//! replica's hub client owns a separate credential in the federation account.
//!
//! A notice carries no body. Its subject is
//! `ck.<account>.event.magic-context.docs_proposal.v1`, its message id the
//! event key, its digest the SHA-256 of the body `events_get` serves, and its
//! headers exactly the ones the manifest's declaration lists (`event_key`,
//! `project_id`, and `agent` when Entorhinal reports one head for the project).
//! The proposal's row is the outbox: `published_at` stays null until the bus
//! acknowledges the notice. The dreamer's minute tick tries to publish each
//! pending, unsent row ([`DocsNotices::publish`]). A row that stops being
//! pending before it is sent is never sent. A bus outage or a missing ck-bus
//! leaves the rows unsent, as does a failed head lookup for the round.
//!
//! A runner's run-end event carries no body on the bus either; it names its
//! session in a `session_ref` header, which is all the reader needs. The
//! reader uses a checked JetStream cursor on the shared session's connection.
//! It verifies the durable and subject before decoding and acknowledges one
//! event at a time ([`spawn_run_end_reader`]).
//!
//! The `attribution_fact` v1 event is the one ck-mc event with a body: its
//! payload is the fact ([`crate::attribution`]), which Astrocyte reads off
//! the bus. `cortexkit-bus-nats` publishes headers only, so it is published
//! with async-nats directly on the shared session's connection, as a
//! JetStream publish whose acknowledgement is awaited, with the headers that
//! library would write: `Nats-Msg-Id` (the fact id, so a fact sent again is
//! the same message) and `Ck-Content-Digest` (the payload's SHA-256 as
//! lowercase hex). The fact's row is its outbox, as a proposal's is: a new
//! fact wakes the publisher right after its commit, and the dreamer's minute
//! tick publishes any still unsent ([`AttributionEvents`]).

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use cortexkit_bus_naming::AccountNames;
use cortexkit_bus_nats::{
    ConnectConfig, NatsConnection, NatsConnectionEvent, NatsConnectionState, NatsStreamCursor,
    Pulled,
};
use cortexkit_bus_trait::{
    BusError, ContentDigest, DurableOwner, Headers, PublishReceipt, Register, RegisterWatch,
    Stream, StreamCursor,
};
use serde::Deserialize;
use serde_json::{json, Value};
use subc_client_rs::{CallError, CallOptions, ConsumerOptions, SubcConsumer};
use subc_protocol::{BindIdentity, RouteTarget};

use crate::attribution;
use crate::client::RunnerClient;
use crate::context_db::ContextDb;
use crate::docs_proposals::heads::{self, ProjectHeads};
use crate::docs_proposals::{self as proposals, Proposal};
use crate::dreamer::tasks::keeper::daily_list;
use crate::run_ends::{self, RunEnds};

#[path = "bus_lease.rs"]
mod lease;
#[path = "bus_reachability.rs"]
mod reachability;
#[path = "bus_retirement.rs"]
mod retirement;
pub(crate) mod routing_changes;
use lease::{LeaseOwner, LocalLease, SocketStatus};

/// The module ck-bus runs as.
const CKBUS: &str = "ckbus";
/// The most pending notices one round publishes.
const BATCH: usize = 50;
/// A credential this close to its expiry, in seconds, is renewed first.
const RENEW_WITHIN_S: i64 = 300;
pub(crate) const SHUTTING_DOWN: &str = "bus_shutting_down";

pub(crate) fn log_publish_during_shutdown(kind: &str) {
    tracing::debug!(kind, "ck-mc: bus: skipping a publish during shutdown");
}

fn zeroizing_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<zeroize::Zeroizing<String>, D::Error> {
    String::deserialize(deserializer).map(zeroize::Zeroizing::new)
}

fn now_ms() -> i64 {
    crate::memory_writes::now_ms()
}

/// A NATS credential ck-bus issued through the daemon. Its secret parts
/// (`jwt`, `credential_public`) are left out of `Debug`.
#[derive(Clone, Deserialize)]
pub struct Credential {
    #[serde(deserialize_with = "zeroizing_string")]
    pub jwt: zeroize::Zeroizing<String>,
    pub exp: i64,
    pub acct: String,
    pub account_public: String,
    pub inbox_prefix: String,
    pub server_url: String,
    pub credential_public: String,
    pub user_jwt_id: String,
    pub spawn_generation: u64,
    pub credential_epoch: u64,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("acct", &self.acct)
            .field("account_public", &self.account_public)
            .field("server_url", &self.server_url)
            .field("user_jwt_id", &self.user_jwt_id)
            .field("spawn_generation", &self.spawn_generation)
            .field("credential_epoch", &self.credential_epoch)
            .field("exp", &self.exp)
            .finish_non_exhaustive()
    }
}

impl Credential {
    /// Refuse a credential for an invalid account or key, another inbox, a
    /// server that isn't on this machine's loopback, or one already expired.
    pub fn validate(&self) -> Result<(), String> {
        AccountNames::derive(&self.acct).map_err(|_| "ckbus_invalid_account")?;
        let config =
            ConnectConfig::new(&self.credential_public).map_err(|_| "ckbus_invalid_key")?;
        if config.inbox_prefix() != self.inbox_prefix {
            return Err("ckbus inbox prefix mismatch".into());
        }
        let address = self
            .server_url
            .parse::<async_nats::ServerAddr>()
            .map_err(|_| "ckbus_invalid_server_url")?;
        let is_local = address.scheme() == "nats"
            && address.username().is_none()
            && address.password().is_none()
            && matches!(address.host(), "127.0.0.1" | "localhost" | "::1");
        if !is_local {
            return Err("ckbus server must be local loopback".into());
        }
        if self.exp <= now_ms() / 1000 {
            return Err("expired ckbus credential".into());
        }
        Ok(())
    }

    fn apply(&mut self, renew: Renewal) -> Result<(), String> {
        if renew.credential_public != self.credential_public
            || renew.spawn_generation != self.spawn_generation
            || renew.credential_epoch != self.credential_epoch
            || renew.exp <= self.exp
        {
            return Err("ckbus renewal identity or expiry mismatch".into());
        }
        self.jwt = renew.jwt;
        self.exp = renew.exp;
        self.user_jwt_id = renew.user_jwt_id;
        Ok(())
    }
}

/// A renewed credential's new parts. Its token is left out of `Debug`.
#[derive(Deserialize)]
pub(crate) struct Renewal {
    #[serde(deserialize_with = "zeroizing_string")]
    jwt: zeroize::Zeroizing<String>,
    exp: i64,
    credential_public: String,
    user_jwt_id: String,
    spawn_generation: u64,
    credential_epoch: u64,
}

impl fmt::Debug for Renewal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Renewal")
            .field("exp", &self.exp)
            .finish_non_exhaustive()
    }
}

/// A management failure keeps its provenance, never its peer-supplied message.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CredentialError {
    Answer(String),
    Transport(String),
    Invalid(String),
}

impl CredentialError {
    fn answer(code: Option<&str>) -> Self {
        Self::Answer(safe_code(code).to_owned())
    }

    fn call(error: CallError) -> Self {
        match error {
            CallError::Module(body) => Self::answer(Some(&body.code)),
            other => Self::Transport(safe_code(other.code()).to_owned()),
        }
    }

    fn code(&self) -> &str {
        match self {
            Self::Answer(code) | Self::Transport(code) | Self::Invalid(code) => code,
        }
    }
}

fn safe_code(code: Option<&str>) -> &str {
    code.filter(|code| {
        !code.is_empty()
            && code.len() <= 64
            && code
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
    })
    .unwrap_or("ckbus_refused")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefusalClass {
    Fresh,
    Retry,
    Terminal,
    Transport,
}

// ck-bus alone knows whether it still holds the key. A new code is not
// evidence for issuing; the lease owner gives unclassified refusals time.
fn refusal_class(error: &CredentialError) -> Option<RefusalClass> {
    use RefusalClass::*;
    match error {
        CredentialError::Answer(code) => match code.as_str() {
            "ckbus_credential_superseded"
            | "ckbus_credential_revoked"
            | "ckbus_generation_not_live" => Some(Fresh),
            "ckbus_spawn_snapshot_unavailable" | "ckbus_not_ready" | "ckbus_signing_failed" => {
                Some(Retry)
            }
            "ckbus_principal_direct"
            | "ckbus_bad_request"
            | "ckbus_grant_refused"
            | "naming-constructor-absent" => Some(Terminal),
            "route_busy" | "module_reloading" => Some(Transport),
            _ => None,
        },
        CredentialError::Transport(_) => Some(Transport),
        CredentialError::Invalid(_) => None,
    }
}

fn credential_result(value: Value) -> Result<Value, CredentialError> {
    if let Some(error) = value.get("error") {
        return Err(CredentialError::answer(
            error.get("code").and_then(Value::as_str),
        ));
    }
    value
        .get("result")
        .cloned()
        .ok_or_else(|| CredentialError::Invalid("ckbus_missing_result".into()))
}

fn nats_refused(error: &async_nats::ServerError) -> bool {
    match error {
        async_nats::ServerError::AuthorizationViolation => true,
        async_nats::ServerError::Other(text) => {
            text.eq_ignore_ascii_case("User Authentication Expired")
                || text.eq_ignore_ascii_case("User Authentication Revoked")
        }
        _ => false,
    }
}

fn nats_connect_refused(error: &async_nats::ConnectError) -> bool {
    use std::error::Error as _;
    error.kind() == async_nats::ConnectErrorKind::AuthorizationViolation
        || error
            .source()
            .and_then(|source| source.downcast_ref())
            .is_some_and(nats_refused)
}

/// The route to ck-bus's management surface, which issues and renews
/// credentials and signs connection nonces. ck-bus issues a credential only
/// to the module the daemon attests on the route, and the SDK's connection
/// carries that attestation: a self claim when ck-mc registered over the
/// daemon's registration channel, its launch nonce when it dialled the
/// daemon. The call itself names no caller.
pub struct CredentialRoute {
    consumer: SubcConsumer,
    identity: BindIdentity,
}

impl CredentialRoute {
    /// Connect to the daemon at `path` as this module.
    pub async fn connect(path: &Path) -> Result<Self, String> {
        let consumer = tokio::time::timeout(
            Duration::from_secs(2),
            SubcConsumer::connect(path, ConsumerOptions::default()),
        )
        .await
        .map_err(|_| "ckbus route connect timeout".to_string())?
        .map_err(|error| error.to_string())?;
        Ok(Self {
            consumer,
            identity: BindIdentity::new(crate::MODULE_ID, "bus"),
        })
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, CredentialError> {
        let body = serde_json::to_vec(&json!({"method": method, "params": params}))
            .map_err(|_| CredentialError::Invalid("ckbus_request_encode_failed".into()))?;
        let reply = self
            .consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: CKBUS.into(),
                },
                self.identity.clone(),
                body,
                CallOptions {
                    timeout: Duration::from_secs(2),
                    ..Default::default()
                },
            )
            .await
            .map_err(CredentialError::call)?;
        let value: Value = serde_json::from_slice(&reply)
            .map_err(|_| CredentialError::Invalid("ckbus_invalid_json".into()))?;
        credential_result(value)
    }

    pub async fn issue(&self) -> Result<Credential, String> {
        CredentialProvider::issue(self)
            .await
            .map_err(|error| error.code().to_owned())
    }

    pub async fn sign(&self, key: &str, nonce: &[u8]) -> Result<Vec<u8>, String> {
        self.sign_credential(key, nonce)
            .await
            .map_err(|error| error.code().to_owned())
    }

    async fn sign_credential(&self, key: &str, nonce: &[u8]) -> Result<Vec<u8>, CredentialError> {
        let value = self
            .call(
                "ckbus.nonce_sign",
                json!({
                    "credential_public": key,
                    "nonce_b64": base64::engine::general_purpose::STANDARD.encode(nonce),
                }),
            )
            .await?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(
                value["signature_b64"]
                    .as_str()
                    .ok_or_else(|| CredentialError::Invalid("ckbus signature absent".into()))?,
            )
            .map_err(|_| CredentialError::Invalid("ckbus_invalid_signature".into()))?;
        if bytes.len() != 64 {
            return Err(CredentialError::Invalid(
                "ckbus signature must be 64 bytes".into(),
            ));
        }
        Ok(bytes)
    }
}

type SignFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Vec<u8>, CredentialError>> + Send + Sync + 'a>,
>;

/// What signs a connection nonce for a credential's key.
trait NonceSigner: Send + Sync {
    fn sign<'a>(&'a self, key: &'a str, nonce: &'a [u8]) -> SignFuture<'a>;
}

impl NonceSigner for CredentialRoute {
    fn sign<'a>(&'a self, key: &'a str, nonce: &'a [u8]) -> SignFuture<'a> {
        // The consumer's call future is Send but not Sync, and NATS needs its
        // auth future to be both: lock it only while polling, so cancelling
        // still drops it.
        let future = Mutex::new(Box::pin(self.sign_credential(key, nonce)));
        Box::pin(std::future::poll_fn(move |cx| {
            future
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_mut()
                .poll(cx)
        }))
    }
}

#[async_trait]
#[allow(clippy::double_must_use)]
trait CredentialProvider: NonceSigner {
    async fn issue(&self) -> Result<Credential, CredentialError>;
    async fn renewal(&self, credential: &Credential) -> Result<Renewal, CredentialError>;
}

#[async_trait]
impl CredentialProvider for CredentialRoute {
    async fn issue(&self) -> Result<Credential, CredentialError> {
        let credential: Credential =
            serde_json::from_value(self.call("ckbus.credential", json!({})).await?)
                .map_err(|_| CredentialError::Invalid("ckbus_invalid_credential".into()))?;
        credential.validate().map_err(CredentialError::Invalid)?;
        Ok(credential)
    }
    async fn renewal(&self, credential: &Credential) -> Result<Renewal, CredentialError> {
        let value = self
            .call(
                "ckbus.credential_renew",
                json!({"credential_public": credential.credential_public}),
            )
            .await?;
        serde_json::from_value(value)
            .map_err(|_| CredentialError::Invalid("ckbus_invalid_renewal".into()))
    }
}

async fn connect_with_signer(
    lease: Arc<LocalLease>,
) -> Result<(NatsConnection, AccountNames), String> {
    let credential = lease.credential.lock().unwrap().clone();
    credential.validate()?;
    crate::tls::ensure_provider();
    let key = credential.credential_public.clone();
    let jwt = credential.jwt.clone();
    let callback_lease = lease.clone();
    let options = async_nats::ConnectOptions::with_auth_callback(move |nonce| {
        let lease = callback_lease.clone();
        let key = key.clone();
        let jwt = jwt.clone();
        async move {
            if lease.refuses_nonce() {
                return Err(async_nats::AuthError::new("bus_nonce_not_attempted"));
            }
            // Retry failed signing through the lease owner, not inside the
            // auth callback where all connection backoff would be bypassed.
            match lease.route.sign(&key, &nonce).await {
                Ok(signature) => {
                    lease.record_sign(None);
                    let mut auth = async_nats::Auth::new();
                    auth.jwt = Some(jwt.to_string());
                    auth.signature = Some(signature);
                    Ok(auth)
                }
                Err(error) => {
                    // async-nats logs AuthError text itself. Leave the named
                    // terminal error to the lease owner's once-only diagnostic.
                    let code = if refusal_class(&error) == Some(RefusalClass::Terminal) {
                        "bus_nonce_refused"
                    } else {
                        error.code()
                    }
                    .to_owned();
                    lease.record_sign(Some(error));
                    Err(async_nats::AuthError::new(code))
                }
            }
        }
    })
    // Let async-nats reconnect once. If its connection handler stops, Bus
    // opens a replacement socket; only ck-bus decides whether it needs a new key.
    .max_reconnects(1)
    .ignore_discovered_servers()
    .connection_timeout(Duration::from_secs(10));
    let observed = lease.clone();
    let connection = NatsConnection::connect_observed(
        &credential.server_url,
        options,
        ConnectConfig::new(&credential.credential_public).map_err(|e| e.to_string())?,
        None,
        move |event| {
            let refused = match event {
                NatsConnectionEvent::Event(async_nats::Event::Connected) => {
                    observed.record_connected();
                    false
                }
                NatsConnectionEvent::Event(
                    async_nats::Event::Disconnected | async_nats::Event::Closed,
                ) => {
                    observed.record_disconnected();
                    false
                }
                NatsConnectionEvent::Event(async_nats::Event::ServerError(error)) => {
                    nats_refused(error)
                }
                NatsConnectionEvent::ConnectFailed(error) => nats_connect_refused(error),
                _ => false,
            };
            if refused {
                observed.record_nats_refusal();
            }
        },
    )
    .await
    .map_err(|_| lease.dial_error())?;
    let account = AccountNames::derive(&credential.acct).map_err(|e| e.to_string())?;
    Ok((connection, account))
}

/// What publishes a notice on the bus.
#[async_trait]
#[allow(clippy::double_must_use)]
pub trait EventPublisher: Send + Sync {
    async fn publish(
        &self,
        subject: &str,
        id: &str,
        digest: ContentDigest,
        headers: Headers,
    ) -> Result<PublishReceipt, String>;
}

/// The JetStream publisher of `cortexkit-bus-nats`.
pub struct NatsEventPublisher {
    pub connection: NatsConnection,
    pub stream_name: String,
}

#[async_trait]
impl EventPublisher for NatsEventPublisher {
    async fn publish(
        &self,
        subject: &str,
        id: &str,
        digest: ContentDigest,
        headers: Headers,
    ) -> Result<PublishReceipt, String> {
        self.connection
            .stream(&self.stream_name)
            .publish(subject, id, digest, headers)
            .await
            .map_err(|error| {
                match error {
                    BusError::Denied { .. } | BusError::Absent { .. } => "nats_publish_refused",
                    BusError::Clamped { .. } => "nats_publish_clamped",
                    BusError::Unavailable {
                        exhausted_limit: Some(_),
                        ..
                    } => "nats_publish_capacity",
                    _ => "nats_publish_failed",
                }
                .into()
            })
    }
}

/// What publishes an event that carries a body: one JetStream publish of
/// `body` on `subject` with exactly `headers`, returning once the stream
/// acknowledged it. Whether the stream already held a message with the same
/// `Nats-Msg-Id`.
#[async_trait]
#[allow(clippy::double_must_use)]
pub(crate) trait PayloadPublisher: Send + Sync {
    async fn publish(&self, subject: &str, headers: &Headers, body: &[u8]) -> Result<bool, String>;
}

/// The JetStream publish of async-nats on the session's own connection.
struct NatsPayloadPublisher(async_nats::Client);

#[async_trait]
impl PayloadPublisher for NatsPayloadPublisher {
    async fn publish(&self, subject: &str, headers: &Headers, body: &[u8]) -> Result<bool, String> {
        let mut map = async_nats::HeaderMap::new();
        for (name, value) in headers {
            map.insert(name.as_str(), value.as_str());
        }
        // Only fixed codes leave: a NATS error can name the subject.
        let ack = async_nats::jetstream::new(self.0.clone())
            .publish_with_headers(subject.to_owned(), map, body.to_vec().into())
            .await
            .map_err(|_| "nats_publish_failed".to_owned())?
            .await
            .map_err(|_| "nats_publish_unacknowledged".to_owned())?;
        Ok(ack.duplicate)
    }
}

/// One notice, ready for the bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notice {
    pub subject: String,
    /// The bus's message id, which it deduplicates by: the event key.
    pub id: String,
    pub digest: ContentDigest,
    pub headers: Headers,
}

/// The headers of `proposal`'s notice: exactly the names the event's
/// declaration lists, so a notice never carries a label the manifest doesn't
/// promise. A header without a value is left out, never sent empty.
pub(crate) fn notice_headers(proposal: &Proposal, agent: Option<&str>) -> Result<Headers, String> {
    declared_headers(
        &proposals::event_declaration(),
        &proposal.event_key(),
        &proposal.project,
        agent,
    )
}

fn declared_headers(
    declaration: &subc_protocol::manifest::EventDeclaration,
    key: &str,
    project: &str,
    agent: Option<&str>,
) -> Result<Headers, String> {
    let mut headers = BTreeMap::new();
    for name in &declaration.headers {
        let value = match name.as_str() {
            "agent" => agent.unwrap_or_default().to_owned(),
            "event_key" => key.to_owned(),
            "project_id" => project.to_owned(),
            other => {
                return Err(format!(
                    "event_header_unmapped: {} declares header {other} with no publisher mapping",
                    declaration.name
                ))
            }
        };
        if value.is_empty() {
            continue;
        }
        if value.chars().any(char::is_control) {
            return Err("header_invalid".into());
        }
        headers.insert(name.clone(), value);
    }
    Ok(headers)
}

/// The notice of `proposal` in `account`.
pub(crate) fn notice(
    account: &AccountNames,
    proposal: &Proposal,
    agent: Option<&str>,
) -> Result<Notice, String> {
    let subject = account
        .event_subject(
            crate::MODULE_ID,
            proposals::EVENT_NAME,
            proposals::EVENT_VERSION,
        )
        .map_err(|error| format!("event_subject: {error}"))?;
    Ok(Notice {
        subject,
        id: proposal.event_key(),
        digest: ContentDigest::of_bytes(proposal.body.as_bytes()),
        headers: notice_headers(proposal, agent)?,
    })
}

/// Publish the notice of every pending proposal not yet on the bus, oldest
/// first, at most [`BATCH`]; how many went out. Each proposal is checked
/// against its documents first, and one no longer pending is not sent. The
/// first failed publish ends the round; the rows sent before it stay sent.
pub(crate) async fn publish_pending(
    db: &ContextDb,
    account: &AccountNames,
    publisher: &(impl EventPublisher + ?Sized),
    heads: &ProjectHeads,
) -> Result<usize, String> {
    let rows = db
        .with_connection(|conn| proposals::unpublished(conn, BATCH, now_ms()))
        .map_err(|error| format!("reading unsent notices: {error}"))?;
    let mut published = 0;
    for row in rows {
        let row = proposals::refresh(db, row)
            .map_err(|error| format!("checking proposal before its notice: {error}"))?;
        if row.status != proposals::PENDING {
            continue;
        }
        let notice = notice(account, &row, heads.unique_head(&row.project))?;
        let receipt = publisher
            .publish(&notice.subject, &notice.id, notice.digest, notice.headers)
            .await?;
        if receipt.duplicate() {
            // Sent before a crash kept its row from being marked: the bus
            // holds the one message already.
            tracing::debug!(
                proposal_id = %row.id,
                "ck-mc: bus: a docs proposal notice was already on the bus"
            );
        }
        db.with_connection(|conn| proposals::mark_published(conn, &row, now_ms()))
            .map_err(|error| format!("recording proposal {}'s notice: {error}", row.id))?;
        published += 1;
    }
    Ok(published)
}

async fn publish_keeper_pending(
    db: &ContextDb,
    account: &AccountNames,
    publisher: &(impl EventPublisher + ?Sized),
    heads: &ProjectHeads,
) -> Result<(), String> {
    let rows = db
        .with_connection(|conn| daily_list::unpublished(conn, BATCH, now_ms()))
        .map_err(|error| format!("reading unsent keeper lists: {error}"))?;
    for row in rows {
        let key = row.key();
        let declaration = daily_list::event_declaration();
        let subject = account
            .event_subject(
                crate::MODULE_ID,
                daily_list::EVENT_NAME,
                daily_list::EVENT_VERSION,
            )
            .map_err(|error| format!("event_subject: {error}"))?;
        let headers = declared_headers(
            &declaration,
            &key,
            &row.project,
            heads.unique_head(&row.project),
        )?;
        // A duplicate also acknowledges these bytes: this key is never used
        // for a different body once the date is sealed.
        let _receipt = publisher
            .publish(
                &subject,
                &key,
                ContentDigest::of_bytes(row.body.as_bytes()),
                headers,
            )
            .await?;
        db.with_connection(|conn| daily_list::mark_published(conn, &row))
            .map_err(|error| format!("recording keeper list {key}'s notice: {error}"))?;
    }
    Ok(())
}

/// What opens a watch on one key of another module's KV bucket.
#[async_trait]
#[allow(clippy::double_must_use)]
pub(crate) trait Registers: Send + Sync {
    /// Watch `key` of the bucket named `bucket`. The watch first delivers
    /// the key's current value, then each change.
    async fn watch(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Box<dyn RegisterWatch>, RegisterFailure>;
}

#[derive(Debug)]
pub(crate) struct RegisterFailure {
    pub(crate) code: String,
    pub(crate) detail: Option<(&'static str, BusError)>,
}

impl RegisterFailure {
    fn at(step: &'static str, error: BusError) -> Self {
        Self {
            code: match &error {
                BusError::Denied { .. } | BusError::Absent { .. } => "nats_watch_refused",
                _ => "nats_watch_failed",
            }
            .into(),
            detail: Some((step, error)),
        }
    }

    pub(crate) fn kind(error: &BusError) -> &'static str {
        match error {
            BusError::Unavailable { .. } => "unavailable",
            BusError::Denied { .. } => "denied",
            BusError::Absent { .. } => "absent",
            BusError::Clamped { .. } => "clamped",
        }
    }
}

impl From<String> for RegisterFailure {
    fn from(code: String) -> Self {
        Self { code, detail: None }
    }
}

impl From<&str> for RegisterFailure {
    fn from(code: &str) -> Self {
        code.to_owned().into()
    }
}

/// The KV buckets of a NATS connection.
struct NatsRegisters(NatsConnection);

#[async_trait]
impl Registers for NatsRegisters {
    async fn watch(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Box<dyn RegisterWatch>, RegisterFailure> {
        let register = self
            .0
            .register(bucket)
            .await
            .map_err(|error| RegisterFailure::at("bucket_lookup", error))?;
        let watch = register
            .watch(key)
            .await
            .map_err(|error| RegisterFailure::at("watch_setup", error))?;
        Ok(Box::new(watch))
    }
}

/// A session with no KV buckets, for tests that only publish.
#[cfg(test)]
struct NoRegisters;

#[cfg(test)]
#[async_trait]
impl Registers for NoRegisters {
    async fn watch(&self, _: &str, _: &str) -> Result<Box<dyn RegisterWatch>, RegisterFailure> {
        Err("register_absent".into())
    }
}

/// A connection to the bus with the credential it was opened with.
pub(crate) struct BusSession {
    lease: Option<Arc<LocalLease>>,
    pub(crate) account: AccountNames,
    pub(crate) publisher: Box<dyn EventPublisher>,
    registers: Arc<dyn Registers>,
    /// The NATS connection itself, for the run-end reader; a test's session
    /// has none.
    connection: Option<NatsConnection>,
    /// What publishes an event with a payload (the attribution facts); a
    /// test's session has one only when the test gives it.
    payloads: Option<Box<dyn PayloadPublisher>>,
}

impl BusSession {
    /// A session over `publisher` in `account`, with no credential to renew
    /// and no KV buckets.
    #[cfg(test)]
    pub(crate) fn fixed(account: AccountNames, publisher: Box<dyn EventPublisher>) -> Self {
        Self {
            lease: None,
            account,
            publisher,
            registers: Arc::new(NoRegisters),
            connection: None,
            payloads: None,
        }
    }

    /// The same session, with `payloads` publishing its events with a body.
    #[cfg(test)]
    pub(crate) fn with_payloads(mut self, payloads: Box<dyn PayloadPublisher>) -> Self {
        self.payloads = Some(payloads);
        self
    }

    /// The same session, with `registers` as its KV buckets.
    #[cfg(test)]
    pub(crate) fn with_registers(mut self, registers: Box<dyn Registers>) -> Self {
        self.registers = registers.into();
        self
    }

    #[cfg(test)]
    pub(crate) async fn watch(
        &self,
        owner: &str,
        name: &str,
        key: &str,
    ) -> Result<Box<dyn RegisterWatch>, RegisterFailure> {
        self.register_bucket(owner, name)?.watch(key).await
    }

    /// Capture a bucket binding without keeping the session locked during
    /// the network round trips to open its watch and read its snapshot.
    pub(crate) fn register_bucket(
        &self,
        owner: &str,
        name: &str,
    ) -> Result<RegisterBucket, String> {
        let bucket = self
            .account
            .module_bucket_name(owner, name)
            .map_err(|error| format!("bucket_name: {error}"))?;
        Ok(RegisterBucket {
            registers: self.registers.clone(),
            bucket,
        })
    }
}

pub(crate) struct RegisterBucket {
    registers: Arc<dyn Registers>,
    bucket: String,
}

impl RegisterBucket {
    pub(crate) async fn watch(&self, key: &str) -> Result<Box<dyn RegisterWatch>, RegisterFailure> {
        self.registers.watch(&self.bucket, key).await
    }
}

/// Where sessions come from: ck-bus over the daemon, or a test's bus.
#[async_trait]
#[allow(clippy::double_must_use)]
pub(crate) trait SessionFactory: Send + Sync {
    async fn open(&self) -> Result<BusSession, String>;
    /// False means credential maintenance kept the still-usable socket.
    async fn replace(&self, session: &mut BusSession, probe: SocketProbe) -> Result<bool, String>;
}

pub(crate) struct SocketProbe {
    connection: Option<NatsConnection>,
    lease: Option<Arc<LocalLease>>,
    reachability: reachability::Reachability,
}

impl SocketProbe {
    fn status(&self) -> SocketStatus {
        let refused = self
            .lease
            .as_ref()
            .and_then(|lease| lease.nats_refused_at());
        if refused.is_none()
            && !self.lease.as_ref().is_some_and(|lease| lease.key_refused())
            && self.connection.as_ref().is_some_and(|connection| {
                connection.client().connection_state() == async_nats::connection::State::Connected
                    && *connection.connection_state().borrow() != NatsConnectionState::Closed
            })
        {
            return SocketStatus::Usable;
        }
        SocketStatus::Down(
            refused
                .into_iter()
                .chain(self.reachability.outage_since())
                .min(),
        )
    }
}

/// Local session ownership is independent of the installed socket.
struct ProductionSessions {
    path: PathBuf,
    runtime: crate::dreamer::runtime::OnRuntime,
    lease: Arc<tokio::sync::Mutex<LeaseOwner>>,
}

async fn build_session(lease: Arc<LocalLease>) -> Result<BusSession, String> {
    let (connection, account) = connect_with_signer(lease.clone()).await?;
    let stream_name = account.streams().event.clone();
    Ok(BusSession {
        lease: Some(lease),
        account,
        registers: Arc::new(NatsRegisters(connection.clone())),
        publisher: Box::new(NatsEventPublisher {
            connection: connection.clone(),
            stream_name,
        }),
        payloads: Some(Box::new(NatsPayloadPublisher(connection.client()))),
        connection: Some(connection),
    })
}

impl ProductionSessions {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            runtime: crate::dreamer::runtime::OnRuntime::try_current(),
            lease: Arc::default(),
        }
    }

    async fn open_with(
        &self,
        provider: impl Future<Output = Result<Arc<dyn CredentialProvider>, String>> + Send + 'static,
        probe: Option<SocketProbe>,
    ) -> Result<Option<BusSession>, String> {
        let cached = self.lease.clone();
        self.runtime
            .run(async move {
                cached
                    .lock()
                    .await
                    .open(provider, build_session, || {
                        probe
                            .as_ref()
                            .map_or(SocketStatus::Down(None), SocketProbe::status)
                    })
                    .await
            })
            .await
            .map_err(|error| format!("bus session open interrupted: {error}"))?
    }

    async fn open_ckbus(&self, probe: Option<SocketProbe>) -> Result<Option<BusSession>, String> {
        let path = self.path.clone();
        self.open_with(
            async move { Ok(Arc::new(CredentialRoute::connect(&path).await?) as _) },
            probe,
        )
        .await
    }
}

#[async_trait]
impl SessionFactory for ProductionSessions {
    async fn open(&self) -> Result<BusSession, String> {
        Ok(self
            .open_ckbus(None)
            .await?
            .expect("no installed socket to keep"))
    }

    async fn replace(&self, session: &mut BusSession, probe: SocketProbe) -> Result<bool, String> {
        let Some(next) = self.open_ckbus(Some(probe)).await? else {
            return Ok(false);
        };
        *session = next;
        Ok(true)
    }
}

/// The box id a bus account `box_<box id>` names.
pub(crate) fn box_of_account(account: &str) -> Result<String, String> {
    account
        .strip_prefix("box_")
        .and_then(|id| cortexkit_bus_naming::federation::BoxId::parse(id).ok())
        .map(|id| id.as_str().to_owned())
        .ok_or_else(|| format!("the bus account {account} names no box"))
}

/// The module's one local bus connection: docs-proposal notices ([`DocsNotices`]),
/// attribution events, memory wakes ([`crate::memory_changed`]), Entorhinal's
/// markers ([`crate::entorhinal_changes`]) and the run-end reader
/// ([`spawn_run_end_reader`]) share it. It opens on first use and renews before
/// its credential expires.
pub struct Bus {
    factory: Arc<dyn SessionFactory>,
    session: tokio::sync::Mutex<Option<BusSession>>,
    reachability: reachability::Reachability,
    /// Advances each time the session gets a new connection, opened or
    /// renewed. Readers and marker watches can follow the replacement.
    generation: AtomicU64,
    /// The held key's lineage survives a temporarily unadvertised socket.
    continuity: AtomicU64,
    current: tokio::sync::watch::Sender<Option<BusGeneration>>,
    retirements: retirement::Retirements,
}

/// A newly installed connection and when consumers could start moving to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BusGeneration {
    pub(crate) id: u64,
    pub(crate) installed: tokio::time::Instant,
    /// The first connection opened with this session's key. Replacing a
    /// socket on the same key preserves it, even after an outage.
    pub(crate) continuity: u64,
}

/// The bus's open session, held until dropped.
pub(crate) struct SessionGuard<'a>(
    tokio::sync::MutexGuard<'a, Option<BusSession>>,
    #[cfg(test)] &'a Bus,
);

impl std::ops::Deref for SessionGuard<'_> {
    type Target = BusSession;

    fn deref(&self) -> &BusSession {
        self.0.as_ref().expect("a guard holds an open session")
    }
}

#[cfg(test)]
impl SessionGuard<'_> {
    /// Simulate an interrupted handoff while old socket users still hold it.
    pub(crate) fn discard(mut self) {
        self.1.discard_session(&mut self.0);
    }
}

fn retirement_of(session: &BusSession) -> Option<(NatsConnection, i64)> {
    Some((
        session.connection.clone()?,
        session.lease.as_ref()?.expires(),
    ))
}

impl Bus {
    /// The bus through ck-bus, reached over the daemon whose connection file
    /// is `path`. If built on the module runtime, open and renew its shared
    /// connection there so maintenance cannot stall its socket tasks.
    pub fn through_ckbus(path: PathBuf, started: tokio::time::Instant) -> Self {
        Self::new(Arc::new(ProductionSessions::new(path)), started)
    }

    #[cfg(test)]
    pub(crate) fn with_factory(factory: Arc<dyn SessionFactory>) -> Self {
        Self::new(factory, tokio::time::Instant::now())
    }

    fn new(factory: Arc<dyn SessionFactory>, started: tokio::time::Instant) -> Self {
        Self {
            factory,
            session: tokio::sync::Mutex::new(None),
            reachability: reachability::Reachability::new(started),
            generation: AtomicU64::new(0),
            continuity: AtomicU64::new(0),
            current: tokio::sync::watch::channel(None).0,
            retirements: retirement::Retirements::new(),
        }
    }

    pub(crate) fn health(&self) -> (bool, bool) {
        self.reachability.health()
    }

    #[cfg(test)]
    pub(crate) fn is_connected(&self) -> bool {
        self.health().0
    }

    /// The open session: opened first when there is none, and renewed when
    /// its credential is about to expire. Replace a closed socket with the
    /// same credential unless ck-bus refuses its key. Renewal needs no separate timer:
    /// even on an idle bus the run-end reader calls this before each pull,
    /// and each pull has a two-second server expiry.
    pub(crate) async fn session(&self) -> Result<SessionGuard<'_>, String> {
        let mut session = self.session.lock().await;
        if self.retirements.is_stopping() {
            return Err(SHUTTING_DOWN.into());
        }
        let ready = async {
            let mut connected = false;
            let mut replaced = None;
            let mut handoff = false;
            match session.as_mut() {
                None => {
                    *session = Some(self.factory.open().await?);
                    connected = true;
                }
                Some(active) => {
                    let auth_failed = active
                        .lease
                        .as_ref()
                        .is_some_and(|lease| lease.auth_failed());
                    let closed = active.connection.as_ref().is_some_and(|connection| {
                        *connection.connection_state().borrow() == NatsConnectionState::Closed
                    });
                    let renew = active
                        .lease
                        .as_ref()
                        .is_some_and(|lease| lease.needs_renewal());
                    if auth_failed || closed || renew || self.current.borrow().is_none() {
                        handoff = !auth_failed && !closed;
                        replaced = retirement_of(active);
                        // Only a fresh issue can change the key; renewal preserves it.
                        let previous = active.lease.clone();
                        let probe = SocketProbe {
                            connection: active.connection.clone(),
                            lease: previous.clone(),
                            reachability: self.reachability.clone(),
                        };
                        if self.factory.replace(active, probe).await? {
                            if let (Some(previous), Some(current)) = (previous, &active.lease) {
                                handoff = previous.same_key(current);
                            }
                            connected = true;
                        } else {
                            // A failed handoff did not replace the usable socket.
                            replaced = None;
                            handoff = true;
                            connected = self.current.borrow().is_none();
                        }
                    }
                }
            }
            if connected {
                let active = session.as_ref().expect("opened session");
                self.reachability
                    .install(active.connection.as_ref(), active.lease.as_ref());
                let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
                let continuity = if handoff {
                    self.continuity.load(Ordering::Relaxed)
                } else {
                    self.continuity.store(generation, Ordering::Relaxed);
                    generation
                };
                self.current.send_replace(Some(BusGeneration {
                    id: generation,
                    installed: tokio::time::Instant::now(),
                    continuity,
                }));
            }
            if let Some((connection, expires)) = replaced {
                self.retirements.park(connection, expires);
            }
            Ok::<(), String>(())
        }
        .await;
        match ready {
            Ok(()) => Ok(SessionGuard(
                session,
                #[cfg(test)]
                self,
            )),
            Err(error) => {
                // Advertise the outage without throwing away the installed
                // session or its key. A later caller retries the same handoff.
                self.reachability.unpublish();
                self.current.send_replace(None);
                Err(error)
            }
        }
    }

    pub(crate) fn generations(&self) -> tokio::sync::watch::Receiver<Option<BusGeneration>> {
        self.current.subscribe()
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Start closing all retired sockets immediately on module shutdown,
    /// and await their closes before the runtime exits.
    pub async fn close_retiring(&self) {
        self.retirements.finish().await;
    }

    #[cfg(test)]
    fn discard_session(&self, session: &mut Option<BusSession>) {
        self.reachability.discard();
        if let Some(previous) = session.take() {
            self.current.send_replace(None);
            if let Some((connection, expires)) = retirement_of(&previous) {
                self.retirements.park(connection, expires);
            }
        }
    }

    /// This computer's box id, as ck-bus names it in the module's bus
    /// account (`box_<box id>`); modules never derive it themselves. It
    /// names this computer as the writer of the memories it shares
    /// ([`crate::replica`]).
    pub(crate) async fn box_id(&self) -> Result<String, String> {
        let session = self.session().await?;
        box_of_account(session.account.account())
    }

    /// Capture the generation while the connection is still locked.
    pub(crate) async fn session_with_generation(&self) -> Result<(SessionGuard<'_>, u64), String> {
        let session = self.session().await?;
        Ok((session, self.generation.load(Ordering::SeqCst)))
    }

    /// Simulate loss of the current installed session, not a newer one.
    #[cfg(test)]
    pub(crate) async fn forget(&self, generation: u64) -> bool {
        let mut session = self.session.lock().await;
        if self.generation.load(Ordering::SeqCst) != generation {
            return false;
        }
        self.discard_session(&mut session);
        true
    }
}

/// The publisher for docs proposals and keeper lists, kept across dreamer rounds.
pub struct DocsNotices {
    bus: Arc<Bus>,
    /// Whether the current outage was logged, so it is logged once.
    logged: AtomicBool,
    keeper_logged: AtomicBool,
}

impl DocsNotices {
    /// Notices published through `bus`.
    pub fn over(bus: Arc<Bus>) -> Self {
        Self {
            bus,
            logged: AtomicBool::new(false),
            keeper_logged: AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_factory(factory: Arc<dyn SessionFactory>) -> Self {
        Self::over(Arc::new(Bus::with_factory(factory)))
    }

    /// Send unsent proposal and list notices, opening or renewing the bus
    /// session as needed. Resolve heads at publication, not at sealing.
    pub async fn publish(&self, db: &ContextDb, client: &impl RunnerClient) {
        self.publish_with_heads(db, heads::lookup(client)).await;
        self.publish_keeper(db, heads::lookup(client)).await;
    }

    async fn publish_keeper(
        &self,
        db: &ContextDb,
        lookup: impl Future<Output = Result<ProjectHeads, String>>,
    ) {
        let result = async {
            let has_work = db
                .with_connection(|conn| daily_list::unpublished(conn, 1, now_ms()))
                .map_err(|error| format!("reading unsent keeper lists: {error}"))?;
            if has_work.is_empty() {
                return Ok(());
            }
            let heads = lookup.await?;
            let session = self.bus.session().await?;
            publish_keeper_pending(db, &session.account, session.publisher.as_ref(), &heads).await
        }
        .await;
        match result {
            Ok(()) => self.keeper_logged.store(false, Ordering::Relaxed),
            Err(error) if error == SHUTTING_DOWN => {
                log_publish_during_shutdown(daily_list::EVENT_NAME)
            }
            Err(error) => {
                if !self.keeper_logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!(%error, "ck-mc: bus: keeper lists wait unsent until publication can retry");
                }
            }
        }
    }

    async fn publish_with_heads(
        &self,
        db: &ContextDb,
        lookup: impl Future<Output = Result<ProjectHeads, String>>,
    ) {
        let has_work = db
            .with_connection(|conn| proposals::unpublished(conn, 1, now_ms()))
            .map(|rows| !rows.is_empty())
            .unwrap_or(false);
        if !has_work {
            return;
        }
        let heads = match lookup.await {
            Ok(heads) => heads,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "ck-mc: bus: docs proposal notices wait unsent until Entorhinal answers"
                );
                return;
            }
        };
        let result = async {
            let session = self.bus.session().await?;
            publish_pending(db, &session.account, session.publisher.as_ref(), &heads).await
        }
        .await;
        match result {
            Ok(published) => {
                if published > 0 {
                    tracing::info!(
                        published_count = %published,
                        "ck-mc: bus: published docs proposal notices"
                    );
                }
                self.logged.store(false, Ordering::Relaxed);
            }
            Err(error) if error == SHUTTING_DOWN => log_publish_during_shutdown("docs_proposal"),
            Err(error) => {
                if !self.logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        %error,
                        "ck-mc: bus: docs proposal notices wait unsent until the bus is reachable"
                    );
                }
            }
        }
    }
}

/// The headers an attribution fact's event carries: the bus's message id,
/// which is the fact id, and the SHA-256 of the payload as lowercase hex.
pub(crate) fn fact_headers(fact_id: &str, body: &str) -> Headers {
    BTreeMap::from([
        ("Nats-Msg-Id".to_owned(), fact_id.to_owned()),
        (
            "Ck-Content-Digest".to_owned(),
            ContentDigest::of_bytes(body.as_bytes()).to_string(),
        ),
    ])
}

/// The subject of the attribution facts' events in `account`.
pub(crate) fn fact_subject(account: &AccountNames) -> Result<String, String> {
    account
        .event_subject(
            crate::MODULE_ID,
            attribution::EVENT_NAME,
            attribution::EVENT_VERSION,
        )
        .map_err(|error| format!("event_subject: {error}"))
}

/// Publish the event of every fact not yet on the bus, oldest first, at
/// most [`BATCH`]; how many went out. Each is marked once the stream
/// acknowledged it. The first failed publish ends the round; the facts sent
/// before it stay sent.
pub(crate) async fn publish_unsent_facts(
    db: &ContextDb,
    account: &AccountNames,
    publisher: &dyn PayloadPublisher,
) -> Result<usize, String> {
    let rows = db
        .with_connection(|conn| attribution::unpublished(conn, BATCH))
        .map_err(|error| format!("reading unsent attribution facts: {error}"))?;
    if rows.is_empty() {
        return Ok(0);
    }
    let subject = fact_subject(account)?;
    let mut published = 0;
    for row in rows {
        let headers = fact_headers(&row.fact_id, &row.body);
        let duplicate = publisher
            .publish(&subject, &headers, row.body.as_bytes())
            .await?;
        if duplicate {
            // Sent before a crash kept its row from being marked: the bus
            // holds the one message already.
            tracing::debug!(
                fact_id = %row.fact_id,
                "ck-mc: bus: an attribution fact was already on the bus"
            );
        }
        db.with_connection(|conn| attribution::mark_published(conn, row.seq, now_ms()))
            .map_err(|error| format!("recording fact {}'s event: {error}", row.fact_id))?;
        published += 1;
    }
    Ok(published)
}

/// The module's publisher of `attribution_fact` events, woken after each
/// commit that stores a fact and called again on the dreamer's minute tick.
pub struct AttributionEvents {
    bus: Arc<Bus>,
    /// Whether the current outage was logged, so it is logged once.
    logged: AtomicBool,
    /// Serializes rounds, so the wake and the minute tick never send one
    /// fact twice at once.
    round: tokio::sync::Mutex<()>,
}

impl AttributionEvents {
    /// Events published through `bus`.
    pub fn over(bus: Arc<Bus>) -> Self {
        Self {
            bus,
            logged: AtomicBool::new(false),
            round: tokio::sync::Mutex::new(()),
        }
    }

    /// Publish every unsent fact's event, a batch at a time, opening or
    /// renewing the session first. A failure leaves the rest unsent and is
    /// logged once until a round gets through.
    pub async fn publish(&self, db: &ContextDb) {
        let _round = self.round.lock().await;
        let has_work = db
            .with_connection(|conn| attribution::unpublished(conn, 1))
            .map(|rows| !rows.is_empty())
            .unwrap_or(false);
        if !has_work {
            return;
        }
        let result = async {
            let mut total = 0;
            loop {
                // Let consumers of runner completion events and other
                // publishers use the connection between batches.
                let session = self.bus.session().await?;
                let Some(payloads) = session.payloads.as_deref() else {
                    return Err("nats_connection_absent".to_owned());
                };
                let published = publish_unsent_facts(db, &session.account, payloads).await?;
                total += published;
                if published < BATCH {
                    return Ok(total);
                }
            }
        }
        .await;
        match result {
            Ok(published) => {
                if published > 0 {
                    tracing::debug!(
                        published_count = %published,
                        "ck-mc: bus: published attribution fact events"
                    );
                }
                self.logged.store(false, Ordering::Relaxed);
            }
            Err(error) if error == SHUTTING_DOWN => log_publish_during_shutdown("attribution_fact"),
            Err(error) => {
                if !self.logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        %error,
                        "ck-mc: bus: attribution fact events wait unsent until the bus is reachable"
                    );
                }
            }
        }
    }
}

/// Publish the attribution facts' events each time `wake` is signalled,
/// which a commit that stores a fact does, for as long as the process runs.
/// A signal that arrives during a round starts another one after it.
pub(crate) async fn run_attribution_events(
    events: Arc<AttributionEvents>,
    db: Arc<ContextDb>,
    wake: Arc<tokio::sync::Notify>,
) {
    loop {
        wake.notified().await;
        events.publish(&db).await;
    }
}

/// Read the run-end events of ck-mc's child runs over `bus`, the process's
/// one bus session, and wake the waits in `ends` ([`crate::run_ends`]), for
/// as long as the process runs.
pub fn spawn_run_end_reader(bus: Arc<Bus>, ends: Arc<RunEnds>) {
    tokio::spawn(run_ends::read(ends, Arc::new(RunEndDurable { bus })));
}

/// The run-end durable, bound over the bus's connection.
pub(crate) struct RunEndDurable {
    pub(crate) bus: Arc<Bus>,
}

#[async_trait]
impl run_ends::Durable for RunEndDurable {
    async fn bind(&self) -> Result<Box<dyn run_ends::Cursor>, String> {
        Ok(Box::new(RunEndCursor {
            bus: self.bus.clone(),
            binding: bind_run_ends(&self.bus).await?,
        }))
    }
}

struct RunEndBinding {
    generation: u64,
    #[cfg(test)]
    connection: NatsConnection,
    cursor: NatsStreamCursor,
    subjects: run_ends::RunEndSubjects,
}

/// Keep the expected subjects with their connection so a rebind also
/// updates the account against which we check deliveries.
async fn bind_run_ends(bus: &Bus) -> Result<RunEndBinding, String> {
    let (generation, connection, account) = {
        let session = bus.session().await?;
        let active: &BusSession = &session;
        let connection = active.connection.clone().ok_or("nats_connection_absent")?;
        (
            bus.generation.load(Ordering::SeqCst),
            connection,
            active.account.clone(),
        )
    };
    // The cursor adds `m_` to this token, addressing the existing suffixed
    // durable rather than ck-mc's separate compaction consumer.
    let owner = run_ends::DURABLE
        .strip_prefix("m_")
        .expect("module durable");
    let cursor = connection
        .stream(&account.streams().event)
        .consumer(DurableOwner::Module(owner))
        .await
        .map_err(|error| match error {
            BusError::Denied { .. } => "nats_consumer_refused",
            _ => "nats_consumer_bind_failed",
        })?;
    Ok(RunEndBinding {
        generation,
        #[cfg(test)]
        connection,
        cursor,
        subjects: run_ends::RunEndSubjects::new(&account),
    })
}

/// The run-end durable, bound on one connection of the bus's session.
struct RunEndCursor {
    bus: Arc<Bus>,
    binding: RunEndBinding,
}

#[async_trait]
impl run_ends::Cursor for RunEndCursor {
    fn subjects(&self) -> &run_ends::RunEndSubjects {
        &self.binding.subjects
    }

    async fn next(&mut self) -> Result<Option<run_ends::Delivery>, String> {
        loop {
            let (_, current) = self.bus.session_with_generation().await?;
            if current != self.binding.generation {
                self.binding = bind_run_ends(&self.bus).await?;
            }
            let pulled = self.pull().await;
            if pulled.is_err() && self.rebind_after_failed_pull().await? {
                continue;
            }
            return pulled;
        }
    }

    async fn ack(&mut self) -> Result<(), String> {
        if self.binding.cursor.ack().await.is_ok() {
            return Ok(());
        }
        Err("nats_ack_failed".into())
    }
}

impl RunEndCursor {
    /// Retry a failed pull immediately if its connection was replaced.
    async fn rebind_after_failed_pull(&mut self) -> Result<bool, String> {
        let replaced = self.bus.generation() != self.binding.generation;
        if replaced {
            self.binding = bind_run_ends(&self.bus).await?;
        }
        Ok(replaced)
    }

    /// Pull a delivery, using the shared connection's request timeout.
    async fn pull(&mut self) -> Result<Option<run_ends::Delivery>, String> {
        loop {
            let pulled = self
                .binding
                .cursor
                .next_or_undecodable()
                .await
                .map_err(|_| "nats_pull_failed".to_owned())?;
            match pulled {
                None => return Ok(None),
                Some(Pulled::Delivery(delivery)) => {
                    return Ok(Some(run_ends::Delivery {
                        id: Some(delivery.message.id),
                        subject: delivery.message.subject,
                        headers: delivery.message.headers,
                    }));
                }
                // The cursor has already checked that this message came from
                // our own durable, but its bus headers (message id, content
                // digest) can't be decoded, so no wait can match it. Left
                // unsettled, the server would deliver it again after every
                // ack wait; terminating it stops that, and the next pull
                // moves on. A summary or dreamer run it might have woken still
                // finishes waiting, because the run-end reader also checks
                // every waiting run every 15 seconds without an event.
                Some(Pulled::Undecodable(undecodable)) => {
                    tracing::warn!(
                        seq = %undecodable.stream_seq,
                        subject = %undecodable.subject,
                        delivery_count = %undecodable.delivery_count,
                        error = %undecodable.error,
                        "ck-mc: run ends: terminating an undecodable event"
                    );
                    self.binding
                        .cursor
                        .term(Some("undecodable bus headers"))
                        .await
                        .map_err(|_| "nats_term_failed".to_owned())?;
                }
                // `Pulled` may grow variants this build doesn't know. Hand
                // such a message back for redelivery a minute later rather
                // than settle it for good, and report the pull as failed.
                Some(_) => {
                    let _ = self.binding.cursor.nak(Duration::from_secs(60)).await;
                    return Err("nats_pull_unrecognized".to_owned());
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "bus_tests.rs"]
pub(crate) mod tests;
