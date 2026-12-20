use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit};

use super::{Inner, Job, Module, Session, SessionRef, SetUp, Slot, Store};
use crate::agent_data::gate::{Gate, GateChange};
use crate::client::RunnerClient;
use crate::routing::Router;
use crate::session::QuietCarry;
use crate::tool_views::read::{Read, ReadError};
use crate::view_reads::{self, Lead, Request, MAX_KEYS};

pub(super) const CONCURRENT_READS: usize = 8;

pub(super) struct Probe {
    reply: oneshot::Sender<Option<Lead>>,
    _permit: Arc<OwnedSemaphorePermit>,
}

impl Probe {
    pub(super) fn answer<C>(
        self,
        inner: &Inner<C>,
        key: &SessionRef,
        session: Option<&Session>,
        carry: Option<&QuietCarry>,
        caught_up: bool,
    ) {
        // A Setup held by a move or unread summaries can still be waiting
        // even when a new job sees an open gate. Do not speak for its scope.
        if self.reply.is_closed() || !caught_up || inner.journal.gate().check(key).is_err() {
            return;
        }
        let lead = match (session, carry) {
            (Some(session), _) => session.view_read_lead(),
            (_, Some(carry)) => carry.view_read_lead(),
            _ => None,
        };
        let _ = self.reply.send(lead);
    }
}

struct Registry {
    key: SessionRef,
    setup: Option<Arc<()>>,
    worker: Worker,
}

enum Worker {
    Running(mpsc::WeakUnboundedSender<Job>),
    Quiet,
    Saved,
}

impl Registry {
    fn agrees(&self, other: &Self) -> bool {
        self.key == other.key
            && match (&self.setup, &other.setup) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
            && match (&self.worker, &other.worker) {
                (Worker::Running(a), Worker::Running(b)) => a
                    .upgrade()
                    .zip(b.upgrade())
                    .is_some_and(|(a, b)| a.same_channel(&b)),
                (Worker::Quiet, Worker::Quiet) | (Worker::Saved, Worker::Saved) => true,
                _ => false,
            }
    }
}

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// Only call after verifying the display caller on the provider surface.
    /// The call runner below identifies the subject, not the current caller.
    /// `refresh` rechecks display authority and returns a synchronous fence
    /// to test once the session has been revalidated.
    pub(crate) async fn read_authorized_view<F, Live>(
        &self,
        read: Read,
        arguments: Value,
        refresh: F,
    ) -> Result<Vec<u8>, ReadError>
    where
        F: Future<Output = Result<Live, ReadError>>,
        Live: FnOnce() -> bool,
    {
        let started = tokio::time::Instant::now();
        let pending =
            tokio::time::timeout(view_reads::DEADLINE, self.prepare_view(read, arguments))
                .await
                .map_err(|_| ReadError::ScopeUnavailable)
                .and_then(|result| result);
        let remaining = view_reads::DEADLINE.saturating_sub(started.elapsed());

        // Refresh display authority before rechecking the chat, including
        // for refusals: a stale display provider must not learn page errors.
        let display_is_live = refresh.await?;
        let answer = match pending {
            Ok(recheck) => tokio::time::timeout(remaining, recheck)
                .await
                .map_err(|_| ReadError::ScopeUnavailable)
                .and_then(|result| result),
            Err(error) => Err(error),
        };
        if !display_is_live() {
            return Err(ReadError::Denied);
        }
        answer
    }

    async fn prepare_view(
        &self,
        read: Read,
        arguments: Value,
    ) -> Result<impl Future<Output = Result<Vec<u8>, ReadError>> + '_, ReadError> {
        let mut request = Request::parse(arguments)?;
        let permit = Arc::new(
            self.inner
                .view_read_slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| ReadError::ScopeUnavailable)?,
        );
        let (context, store) = self.store_paths().ok_or(ReadError::ScopeUnavailable)?;
        let gate = self.inner.journal.gate();
        let mut moves = gate.subscribe_changes();
        let keys = self.view_keys(&request.session, &store, &permit).await?;
        let (registry, lead) = self
            .view_lead(&request, &keys, read, &store, &permit)
            .await?;
        let verified = view_reads::current_scope(
            &self.inner.client,
            &self.inner.packs,
            &registry.key,
            &lead,
            &self.inner.config,
            read,
        )
        .await?;
        let key = registry.key.clone();
        let owned_scope = verified.clone();
        let ids = std::mem::take(&mut request.ids);
        let body = view_reads::on_disk(&permit, move || {
            view_reads::items(&context, read, &key, &owned_scope, ids)
        })
        .await?;
        Ok(async move {
            // Text and size refusals are both private until the access and
            // session fences have been checked after the display refresh.
            let current_scope = view_reads::current_scope(
                &self.inner.client,
                &self.inner.packs,
                &registry.key,
                &lead,
                &self.inner.config,
                read,
            )
            .await?;
            if !verified.same_access(&current_scope) {
                return Err(ReadError::ScopeUnavailable);
            }
            let keys = self.view_keys(&request.session, &store, &permit).await?;
            let (current, current_lead) = self
                .view_lead(&request, &keys, read, &store, &permit)
                .await?;
            if !registry.agrees(&current) || lead != current_lead {
                return Err(ReadError::ScopeUnavailable);
            }

            let set_up = self.inner.set_up.lock().expect("setup sessions");
            let workers = self.inner.workers.lock().expect("worker map");
            let now = registry_for(&request, &keys, read, gate, &set_up, &workers)?;
            if !current.agrees(&now) || move_changed(&mut moves, &registry.key.session) {
                return Err(ReadError::ScopeUnavailable);
            }
            body
        })
    }

    async fn view_keys(
        &self,
        session: &str,
        store: &std::path::Path,
        permit: &Arc<OwnedSemaphorePermit>,
    ) -> Result<HashSet<SessionRef>, ReadError> {
        let app = self.inner.app_read.view_keys(session, permit);
        let disk = {
            let session = session.to_owned();
            let store = store.to_owned();
            view_reads::on_disk(permit, move || Store::view_read_keys(&store, &session))
        };
        let (app, disk) = tokio::join!(app, disk);
        let mut keys = app.ok_or(ReadError::ScopeUnavailable)?;
        keys.extend(disk?);
        Ok(keys)
    }

    async fn view_lead(
        &self,
        request: &Request,
        keys: &HashSet<SessionRef>,
        read: Read,
        store: &std::path::Path,
        permit: &Arc<OwnedSemaphorePermit>,
    ) -> Result<(Registry, Lead), ReadError> {
        let (registry, resident) = {
            let set_up = self.inner.set_up.lock().expect("setup sessions");
            let workers = self.inner.workers.lock().expect("worker map");
            let registry = registry_for(
                request,
                keys,
                read,
                self.inner.journal.gate(),
                &set_up,
                &workers,
            )?;
            let (reply, result) = oneshot::channel();
            let resident = match workers.get(&registry.key) {
                Some(Slot::Running(worker)) => {
                    worker
                        .send(Job::ViewScope(Probe {
                            reply,
                            _permit: permit.clone(),
                        }))
                        .map_err(|_| ReadError::ScopeUnavailable)?;
                    Some(result)
                }
                Some(Slot::Quiet(quiet)) => {
                    let _ = reply.send(quiet.carry.view_read_lead());
                    Some(result)
                }
                None => None,
            };
            (registry, resident)
        };
        let lead = match resident {
            Some(result) => result.await.map_err(|_| ReadError::ScopeUnavailable)?,
            None => {
                let key = registry.key.clone();
                let path = store.to_owned();
                view_reads::on_disk(permit, move || Store::view_read_lead(&path, &key)).await?
            }
        }
        .ok_or(ReadError::ScopeUnavailable)?;
        Ok((registry, lead))
    }
}

fn registry_for(
    request: &Request,
    saved: &HashSet<SessionRef>,
    read: Read,
    gate: &Gate,
    set_up: &HashMap<SessionRef, SetUp>,
    workers: &HashMap<SessionRef, Slot>,
) -> Result<Registry, ReadError> {
    let mut keys: HashSet<_> = saved.iter().collect();
    for key in set_up
        .keys()
        .chain(workers.keys())
        .filter(|key| key.session == request.session)
    {
        keys.insert(key);
        if keys.len() > MAX_KEYS {
            return Err(ReadError::ScopeUnavailable);
        }
    }
    if keys.len() > MAX_KEYS {
        return Err(ReadError::ScopeUnavailable);
    }
    let mut candidates = keys
        .iter()
        .copied()
        .filter(|key| key.runner == request.runner);
    let key = candidates.next().ok_or(ReadError::ScopeUnavailable)?;
    if candidates.next().is_some() || key.harness.is_empty() || gate.check(key).is_err() {
        return Err(ReadError::ScopeUnavailable);
    }
    if matches!(read, Read::Notes)
        && (gate.check_any_runner(&key.harness, &key.session).is_err()
            || keys
                .iter()
                .any(|other| other.harness == key.harness && other.runner != key.runner))
    {
        return Err(ReadError::ScopeUnavailable);
    }
    let setup = set_up.get(key).map(|setup| setup.view_generation.clone());
    let worker = match workers.get(key) {
        Some(Slot::Running(worker)) if !worker.is_closed() => Worker::Running(worker.downgrade()),
        Some(Slot::Quiet(_)) => Worker::Quiet,
        None if setup.is_none() => Worker::Saved,
        _ => return Err(ReadError::ScopeUnavailable),
    };
    Ok(Registry {
        key: key.clone(),
        setup,
        worker,
    })
}

fn move_changed(moves: &mut tokio::sync::broadcast::Receiver<GateChange>, session: &str) -> bool {
    use tokio::sync::broadcast::error::TryRecvError;
    // A changed claim for the same bare id may also change ambiguity. If
    // unrelated moves keep filling the buffer, fail closed rather than spin.
    for _ in 0..64 {
        match moves.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Ok(GateChange::Names(names)) if names.iter().all(|(_, id)| id != session) => (),
            Ok(GateChange::ChatId(id)) if id != session => (),
            _ => return true,
        }
    }
    true
}
