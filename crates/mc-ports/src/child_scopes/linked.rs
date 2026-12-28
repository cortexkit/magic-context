//! Side-chat links carry a parent selector only. The daemon stamps and pins
//! their billing identity; the local copy is only a guard against reusing a
//! ref after a daemon restart has forgotten that pin.

use super::{
    hex, serial, Child, ChildUse, Kind, Payer, Record, SavedScope, ScopeError, ScopeKey,
    ScopePublisher, State, CARRIERS, LAST_USE_MS,
};
use cortexkit_role_compaction::read::SessionRef;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use subc_client_rs::{
    ModuleHandle, ScopeCallError, ScopeRef, ScopeSubscription, ScopeWatchEvent, ScopeWatchPush,
    ScopeWatchSelector, ScopeWatchState, ScopeWatchStatus,
};
use subc_protocol::scope::{
    ParentState, ScopeCarrier, ScopeKind, ScopeParent, ScopeRecord, ScopeSelector, ScopeStamp,
};
use subc_protocol::Principal;
use tokio::sync::{watch, Notify};

pub(super) const PENDING: &str = "scope_parent_pending";
pub(super) const ENDED: &str = "scope_parent_ended";
pub(super) const NOT_PERMITTED: &str = "scope_parent_not_permitted";
pub(super) const IDENTITY_CHANGED: &str = "scope_billing_identity_changed";

pub(super) fn pending() -> ScopeError {
    ScopeError {
        code: PENDING.into(),
        message: "the side chat's payer is not available".into(),
    }
}

pub(super) fn ended() -> ScopeError {
    ScopeError {
        code: ENDED.into(),
        message: "the side chat's parent scope ended".into(),
    }
}

fn identity_changed() -> ScopeError {
    ScopeError {
        code: IDENTITY_CHANGED.into(),
        message: "the side chat's billing identity changed".into(),
    }
}

/// A capability check and a sync must use the same connection. The SDK fences
/// the old socket before this hook, and waits for the hook before allowing
/// sends on the new one. Drain calls that already checked the old
/// connection's advertised capabilities first.
#[derive(Default)]
pub(super) struct PublicationGate {
    state: AtomicUsize,
    drained: Notify,
}

const PAUSED: usize = 1 << (usize::BITS - 1);

impl PublicationGate {
    pub(super) fn begin(&self) -> Result<Publication<'_>, ScopeError> {
        let mut current = self.state.load(Ordering::Acquire);
        loop {
            if current & PAUSED != 0 {
                return Err(pending());
            }
            match self.state.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(Publication(self)),
                Err(updated) => current = updated,
            }
        }
    }

    pub(super) async fn pause(&self) {
        self.state.fetch_or(PAUSED, Ordering::AcqRel);
        while self.state.load(Ordering::Acquire) != PAUSED {
            self.drained.notified().await;
        }
    }

    pub(super) fn resume(&self) {
        self.state.fetch_and(!PAUSED, Ordering::Release);
    }
}

pub(super) struct Publication<'a>(&'a PublicationGate);

impl Drop for Publication<'_> {
    fn drop(&mut self) {
        if self.0.state.fetch_sub(1, Ordering::AcqRel) == PAUSED + 1 {
            self.0.drained.notify_one();
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Binding {
    pub(super) parent_session: Option<String>,
    identity: Identity,
    #[serde(default = "already_bound")]
    ready: bool,
    #[serde(default)]
    closed: bool,
    #[serde(default)]
    ended_logged: bool,
}

fn already_bound() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    agent: Option<String>,
    project: Option<String>,
}

impl Identity {
    fn of(stamp: &ScopeStamp) -> Self {
        Self {
            agent: crate::route::ChatScope::paying_agent(stamp).map(str::to_owned),
            project: stamp.project_id.clone(),
        }
    }
}

pub(super) fn parent_of(chat: &crate::route::ChatScope) -> ScopeParent {
    ScopeParent::new(chat.owner.clone(), &chat.scope_ref, chat.scope_epoch)
}

impl State {
    fn linked_records(&self) -> HashMap<&str, (&ScopeKey, &Record)> {
        self.records
            .iter()
            .filter_map(|(key, record)| match &key.1 {
                Kind::Linked(scope_ref) => Some((scope_ref.as_str(), (key, record))),
                _ => None,
            })
            .collect()
    }

    pub(super) fn closed_links(&self) -> HashSet<&str> {
        self.chats
            .iter()
            .filter(|saved| saved.link.as_ref().is_some_and(|link| link.closed))
            .map(|saved| saved.scope_ref.as_str())
            .collect()
    }

    pub(super) fn save_links(
        &self,
        pending: Option<(&ScopeRecord, &SavedScope)>,
    ) -> Result<(), ScopeError> {
        let Some(store) = &self.durable else {
            return Ok(());
        };
        let replacing = pending.map(|(wire, _)| &wire.scope_ref);
        let records = self.linked_records();
        let linked = self
            .chats
            .iter()
            .filter(|chat| chat.link.is_some() && replacing != Some(&chat.scope_ref));
        store.save_links(
            linked
                .filter_map(|chat| {
                    let (_, record) = records.get(chat.scope_ref.as_str())?;
                    Some((&record.wire, chat))
                })
                .chain(pending),
        )
    }

    fn put_link(
        &mut self,
        key: ScopeKey,
        wire: ScopeRecord,
        chat: SavedScope,
    ) -> Result<(), ScopeError> {
        self.save_links(Some((&wire, &chat)))?;
        if let Some(saved) = self
            .chats
            .iter_mut()
            .find(|saved| saved.session == chat.session)
        {
            *saved = chat;
        } else {
            self.chats.push(chat);
        }
        self.records.insert(key, Record { wire, worker: None });
        self.synced = false;
        Ok(())
    }

    pub(super) fn payer_log(&mut self, session: &str, reason: &'static str) {
        if self.payer_logs.insert((session.to_owned(), reason)) {
            if reason == "parent_not_permitted" {
                tracing::warn!(target: "mc_module::child_scopes", %session,
                    "ck-mc: the parent did not permit a side chat billing link");
            } else {
                tracing::info!(target: "mc_module::child_scopes", %session, reason,
                    "ck-mc: side chat payer is not available for linking");
            }
        }
    }

    pub(super) fn use_wait(&mut self, child: &Child, reason: &'static str) {
        let session = match &child.payer {
            Payer::Chat(parent) => parent.session_id.as_deref(),
            Payer::UnknownChat(session) => Some(session.as_str()),
            _ => self
                .chats
                .iter()
                .find(|saved| saved.session == child.session)
                .and_then(|saved| saved.link.as_ref()?.parent_session.as_deref()),
        };
        if let Some(session) = session.map(str::to_owned) {
            self.payer_log(&session, reason);
        }
    }
}

pub(super) struct Selection {
    pub(super) scope: ScopeSelector,
    pub(super) parent: ScopeParent,
}

pub(super) struct WaitingParent {
    selector: ScopeParent,
    expires: tokio::time::Instant,
}

impl WaitingParent {
    pub(super) fn alive(&self) -> bool {
        self.expires > tokio::time::Instant::now()
    }

    pub(super) fn repoint(&mut self, parent: ScopeParent) {
        if self.alive() {
            self.selector = parent;
        }
    }
}

impl State {
    pub(super) async fn watch_open_links(&mut self, watch: &Watch) {
        if !self.chats.iter().any(|saved| saved.link.is_some()) {
            return;
        }
        let open = serial::disk(self, |state| {
            state
                .durable
                .as_ref()
                .and_then(|store| store.open_stages().ok())
                .unwrap_or_default()
        })
        .await;
        let records = self.linked_records();
        watch.update(|active| {
            for saved in self
                .chats
                .iter()
                .filter(|saved| open.contains(&saved.session.session))
            {
                if let Some(parent) = watched_parent(saved, &records) {
                    active.insert(saved.scope_ref.clone(), selector(parent));
                }
            }
        });
    }

    pub(super) async fn select_link(
        &mut self,
        child: &Child,
        purpose: ChildUse,
        new_links: bool,
        publisher: &dyn ScopePublisher,
        (module, incarnation): (&str, &str),
    ) -> Result<Option<Selection>, ScopeError> {
        let now = crate::wall_clock::now_ms();
        if self.chats.iter().any(|chat| chat.link.is_some()) && now >= self.sweep_after {
            serial::disk(self, move |state| state.sweep(now)).await;
        }
        let saved = self
            .chats
            .iter()
            .find(|saved| saved.session == child.session)
            .cloned();
        let capable = publisher.supports_billing();
        let (key, mut parent, saved) = if let Some(saved) = saved {
            let Some(link) = &saved.link else {
                return Ok(None);
            };
            if link.closed {
                return Err(identity_changed());
            }
            if !capable
                || (!new_links && matches!(purpose, ChildUse::FirstSend | ChildUse::ContinueSend))
            {
                self.use_wait(
                    child,
                    if capable {
                        "older_runner"
                    } else {
                        "older_service"
                    },
                );
                return Err(pending());
            }
            let (key, record) = self
                .records
                .iter()
                .find(|(_, record)| record.wire.scope_ref == saved.scope_ref)
                .expect("a linked binding has a record");
            (
                key.clone(),
                record.wire.parent.clone().expect("linked parent"),
                saved,
            )
        } else {
            if purpose != ChildUse::FirstSend {
                return Ok(None);
            }
            if !capable || !new_links {
                self.use_wait(child, "link_unavailable");
                return Ok(None);
            }
            let Payer::Chat(chat) = &child.payer else {
                return if matches!(child.payer, Payer::UnknownChat(_)) {
                    self.use_wait(child, "awaiting_setup");
                    Err(pending())
                } else {
                    Ok(None)
                };
            };
            let folder = child.project_root.as_deref().unwrap_or("");
            if !Path::new(folder).is_absolute() {
                return Err(ScopeError {
                    code: "child_scope_invalid_workdir".into(),
                    message: "the side chat has no absolute folder".into(),
                });
            }
            let parent = chat
                .session_id
                .as_ref()
                .and_then(|session| self.waiting_parents.get(session))
                .filter(|waiting| waiting.alive())
                .map_or_else(|| parent_of(chat), |waiting| waiting.selector.clone());
            let live = match live_parent(publisher, &parent).await {
                Ok(live) => live,
                Err(error) => {
                    if let Some(session) = &chat.session_id {
                        if !self
                            .waiting_parents
                            .get(session)
                            .is_some_and(WaitingParent::alive)
                        {
                            self.waiting_parents.insert(
                                session.clone(),
                                WaitingParent {
                                    selector: parent,
                                    expires: tokio::time::Instant::now() + Duration::from_secs(60),
                                },
                            );
                        }
                    }
                    self.use_wait(child, "waiting_for_parent");
                    return Err(error);
                }
            };
            if let Some(session) = &chat.session_id {
                self.waiting_parents.remove(session);
            }
            let parent = ScopeParent::new(parent.owner, &parent.scope_ref, live.scope_epoch);
            self.link_counter += 1;
            let side_chat =
                serde_json::to_vec(&child.session).expect("session identity serializes");
            let digest = hex(&Sha256::digest(side_chat));
            let scope_ref = format!(
                "mc-child-chat-{incarnation}{:x}-{digest}",
                self.link_counter
            );
            let key = (folder.to_owned(), Kind::Linked(scope_ref.clone()));
            let wire = ScopeRecord::new(&scope_ref, 1, ScopeKind::Ephemeral)
                .with_workdir(Some(folder.to_owned()))
                .with_carriers(
                    CARRIERS
                        .map(|module_id| {
                            ScopeCarrier::new(Principal::Reserved {
                                module_id: module_id.into(),
                            })
                        })
                        .into(),
                )
                .with_parent(Some(parent.clone()))
                .with_billed_to_parent(true);
            let saved = SavedScope {
                session: child.session.clone(),
                scope_ref,
                last_used_ms: crate::wall_clock::now_ms(),
                link: Some(Binding {
                    parent_session: chat.session_id.clone(),
                    identity: Identity::of(&live),
                    ready: false,
                    closed: false,
                    ended_logged: false,
                }),
            };
            let (store_key, binding) = (key.clone(), saved.clone());
            serial::disk(self, move |state| state.put_link(store_key, wire, binding)).await?;
            self.publish_preserving_ordinary(publisher, None, false)
                .await
                .map_err(as_link_wait)?;
            if self
                .refused
                .get(&key)
                .is_some_and(|error| error.code == NOT_PERMITTED)
                && chat.agent_id.is_none()
                && saved
                    .link
                    .as_ref()
                    .is_some_and(|link| link.identity.agent.is_none())
            {
                self.use_wait(child, "parent_not_permitted");
                serial::disk(self, move |state| state.remove_unready_link(key, saved)).await?;
                return Ok(None);
            }
            if let Some(error) = self.refused.get(&key).cloned() {
                self.use_wait(
                    child,
                    if error.code == NOT_PERMITTED {
                        "parent_not_permitted"
                    } else {
                        "waiting_for_parent"
                    },
                );
                return Err(error);
            }
            return self.used_link(module, saved, parent).await.map(Some);
        };

        if matches!(purpose, ChildUse::Resume | ChildUse::Preflight)
            && self.synced
            && self.checked_links.contains(&saved.scope_ref)
            && !self.refused.contains_key(&key)
        {
            return self.used_link(module, saved, parent).await.map(Some);
        }

        let live = match live_parent(publisher, &parent).await {
            Ok(live) => live,
            Err(error)
                if purpose == ChildUse::Resume
                    && matches!(error.code.as_str(), PENDING | ENDED) =>
            {
                // An in-process caller can still have a live route that is
                // draining. Only an observation may try it while the payer
                // is unavailable; a fresh route will get the daemon refusal.
                return Ok(Some(selection(module, saved.scope_ref, parent)));
            }
            Err(error) => {
                self.use_wait(child, "waiting_for_parent");
                return Err(error);
            }
        };
        if Identity::of(&live) != saved.link.as_ref().expect("linked binding").identity {
            self.close_link(key, saved).await?;
            return Err(identity_changed());
        }
        if live.scope_epoch != parent.scope_epoch {
            parent.scope_epoch = live.scope_epoch;
            self.repoint(publisher, key.clone(), saved.clone(), &parent)
                .await?;
        } else if !self.synced || self.refused.contains_key(&key) {
            self.publish_preserving_ordinary(publisher, None, false)
                .await
                .map_err(as_link_wait)?;
            if let Some(error) = self.refused.get(&key).cloned() {
                if error.code == NOT_PERMITTED
                    && purpose == ChildUse::FirstSend
                    && matches!(&child.payer, Payer::Chat(chat) if chat.agent_id.is_none())
                    && saved
                        .link
                        .as_ref()
                        .is_some_and(|link| !link.ready && link.identity.agent.is_none())
                {
                    self.use_wait(child, "parent_not_permitted");
                    serial::disk(self, move |state| state.remove_unready_link(key, saved)).await?;
                    return Ok(None);
                }
                return Err(error);
            }
        }
        self.used_link(module, saved, parent).await.map(Some)
    }

    fn remove_unready_link(&mut self, key: ScopeKey, saved: SavedScope) -> Result<(), ScopeError> {
        self.chats.retain(|other| other.session != saved.session);
        if let Err(error) = self.save_links(None) {
            self.chats.push(saved);
            return Err(error);
        }
        self.records.remove(&key);
        self.synced = false;
        Ok(())
    }

    async fn used_link(
        &mut self,
        module: &str,
        saved: SavedScope,
        parent: ScopeParent,
    ) -> Result<Selection, ScopeError> {
        if !saved.link.as_ref().expect("linked binding").ready {
            let session = saved.session.clone();
            // Once the selector can reach a send, the side chat may never
            // switch to an ordinary scope, even after a later refusal.
            serial::disk(self, move |state| {
                let Some(index) = state
                    .chats
                    .iter()
                    .position(|binding| binding.session == session)
                else {
                    return Err(ended());
                };
                state.chats[index]
                    .link
                    .as_mut()
                    .expect("linked binding")
                    .ready = true;
                if let Err(error) = state.save_links(None) {
                    state.chats[index]
                        .link
                        .as_mut()
                        .expect("linked binding")
                        .ready = false;
                    return Err(error);
                }
                Ok(())
            })
            .await?;
        }
        self.checked_links.insert(saved.scope_ref.clone());
        let now = crate::wall_clock::now_ms();
        if now.saturating_sub(saved.last_used_ms) >= LAST_USE_MS {
            let (session, scope_ref) = (saved.session.clone(), saved.scope_ref.clone());
            serial::disk(self, move |state| state.remember(&session, &scope_ref, now)).await?;
        }
        Ok(selection(module, saved.scope_ref, parent))
    }

    async fn close_link(&mut self, key: ScopeKey, mut saved: SavedScope) -> Result<(), ScopeError> {
        saved.link.as_mut().expect("linked binding").closed = true;
        self.checked_links.remove(&saved.scope_ref);
        if self.records.contains_key(&key) {
            if let Some(binding) = self
                .chats
                .iter_mut()
                .find(|binding| binding.session == saved.session)
            {
                *binding = saved;
            }
            // A disk failure cannot reopen admission in this process.
            serial::disk(self, |state| state.save_links(None)).await?;
        }
        Ok(())
    }

    async fn repoint(
        &mut self,
        publisher: &dyn ScopePublisher,
        key: ScopeKey,
        saved: SavedScope,
        parent: &ScopeParent,
    ) -> Result<(), ScopeError> {
        let Some(record) = self.records.get_mut(&key) else {
            return Err(ended());
        };
        let wire = &mut record.wire;
        let previous = wire.parent.replace(parent.clone());
        let answer = self
            .publish_preserving_ordinary(publisher, None, false)
            .await
            .map_err(as_link_wait)
            .and_then(|()| {
                if !publisher.supports_billing() {
                    return Err(pending());
                }
                if !self.records.contains_key(&key) {
                    return Err(ended());
                }
                self.refused.get(&key).cloned().map_or(Ok(()), Err)
            });
        if let Err(error) = answer {
            if let Some(record) = self.records.get_mut(&key) {
                record.wire.parent = previous;
            }
            if error.code == IDENTITY_CHANGED {
                self.close_link(key, saved).await?;
            }
            return Err(error);
        }
        if let Some(session) = saved
            .link
            .as_ref()
            .and_then(|link| link.parent_session.as_deref())
        {
            log_repoint(session, parent.scope_epoch);
        }
        serial::disk(self, |state| state.save_links(None)).await
    }
}

fn log_repoint(session: &str, epoch: u64) {
    tracing::info!(target: "mc_module::child_scopes", %session, epoch,
        "ck-mc: the parent's epoch reached the side chat link");
}

fn selection(module: &str, scope_ref: String, parent: ScopeParent) -> Selection {
    let owner = Principal::Reserved {
        module_id: module.to_owned(),
    };
    Selection {
        scope: ScopeSelector::new(owner, scope_ref, Some(1)),
        parent,
    }
}

pub(super) fn as_link_wait(error: ScopeError) -> ScopeError {
    match error.code.as_str() {
        NOT_PERMITTED | IDENTITY_CHANGED | PENDING | ENDED => error,
        subc_protocol::error_codes::SCOPE_EPOCH_ENDED => ended(),
        _ => pending(),
    }
}

async fn live_parent(
    publisher: &dyn ScopePublisher,
    parent: &ScopeParent,
) -> Result<ScopeStamp, ScopeError> {
    let Some(live) = publisher.describe(parent).await.map_err(as_link_wait)? else {
        return Err(pending());
    };
    if live.scope_epoch < parent.scope_epoch
        || (live.billed_to_parent && live.parent_state == Some(ParentState::Pending))
    {
        return Err(pending());
    }
    if live.billed_to_parent && live.parent_state == Some(ParentState::Ended) {
        return Err(ended());
    }
    Ok(live)
}

impl State {
    pub(super) async fn refresh_links(
        &mut self,
        publisher: &dyn ScopePublisher,
        old: Option<&ScopeParent>,
        session: Option<&str>,
        parent: &ScopeParent,
    ) -> Result<(), ScopeError> {
        if !publisher.supports_billing() {
            return Err(pending());
        }
        let records = self.linked_records();
        let matches: Vec<_> = self
            .chats
            .iter()
            .enumerate()
            .filter_map(|(index, saved)| {
                let link = saved.link.as_ref()?;
                if link.closed
                    || session
                        .is_some_and(|session| link.parent_session.as_deref() != Some(session))
                {
                    return None;
                }
                let &(key, record) = records.get(saved.scope_ref.as_str())?;
                let prior = record.wire.parent.as_ref()?;
                if old.is_some_and(|old| old != prior) {
                    return None;
                }
                if session.is_some()
                    && parent.owner == prior.owner
                    && parent.scope_ref == prior.scope_ref
                    && parent.scope_epoch < prior.scope_epoch
                {
                    return None;
                }
                Some((index, key.clone(), prior.clone()))
            })
            .collect();
        if matches.is_empty() {
            return Ok(());
        }
        let live = live_parent(publisher, parent).await?;
        let current = ScopeParent::new(parent.owner.clone(), &parent.scope_ref, live.scope_epoch);
        let identity = Identity::of(&live);
        let mut changed = Vec::new();
        let mut failure = None;
        for (index, key, prior) in matches {
            if &prior == parent && current == prior {
                continue;
            }
            let saved = &mut self.chats[index];
            let link = saved.link.as_mut().expect("linked binding");
            self.checked_links.remove(&saved.scope_ref);
            if link.identity != identity {
                link.closed = true;
                failure = Some(identity_changed());
            } else {
                self.records
                    .get_mut(&key)
                    .expect("linked record")
                    .wire
                    .parent = Some(current.clone());
                changed.push((key, saved.scope_ref.clone(), link.parent_session.clone()));
            }
        }
        if changed.is_empty() && failure.is_none() {
            return Ok(());
        }
        let synced = self
            .publish_preserving_ordinary(publisher, None, false)
            .await;
        let mut closed = HashSet::new();
        for (key, scope_ref, session) in changed {
            let result = synced
                .as_ref()
                .map_err(|error| as_link_wait(error.clone()))
                .and_then(|_| {
                    if !publisher.supports_billing() {
                        Err(pending())
                    } else if !self.records.contains_key(&key) {
                        Err(ended())
                    } else {
                        self.refused.get(&key).cloned().map_or(Ok(()), Err)
                    }
                });
            match result {
                Ok(()) => {
                    if let Some(session) = session {
                        log_repoint(&session, current.scope_epoch);
                    }
                }
                Err(error) => {
                    // Retry with the updated billing link, not the old payer. A
                    // different billing identity cannot use this link again.
                    if error.code == IDENTITY_CHANGED {
                        closed.insert(scope_ref);
                    }
                    failure = Some(error);
                }
            }
        }
        for saved in &mut self.chats {
            if closed.contains(&saved.scope_ref) {
                saved.link.as_mut().expect("linked binding").closed = true;
            }
        }
        serial::disk(self, |state| state.save_links(None)).await?;
        failure.map_or(Ok(()), Err)
    }

    pub(super) async fn finish_link(
        &mut self,
        session: &SessionRef,
        watch: &Watch,
        payer_changed: bool,
    ) {
        let Some(mut saved) = self
            .chats
            .iter()
            .find(|saved| &saved.session == session && saved.link.is_some())
            .cloned()
        else {
            return;
        };
        watch.finish(&saved.scope_ref);
        let link = saved.link.as_mut().expect("linked binding");
        if !payer_changed || link.ended_logged {
            return;
        }
        if let Some(session) = &link.parent_session {
            tracing::info!(target: "mc_module::child_scopes", %session,
                "ck-mc: billing_owner_changed ended the side chat run");
        }
        link.ended_logged = true;
        if let Some(key) = self
            .records
            .iter()
            .find(|(_, record)| record.wire.scope_ref == saved.scope_ref)
            .map(|(key, _)| key.clone())
        {
            let _ = self.close_link(key, saved).await;
        }
    }
}

fn watched_parent<'a>(
    saved: &SavedScope,
    records: &HashMap<&str, (&ScopeKey, &'a Record)>,
) -> Option<&'a ScopeParent> {
    saved.link.as_ref().filter(|link| !link.closed)?;
    records
        .get(saved.scope_ref.as_str())?
        .1
        .wire
        .parent
        .as_ref()
}

fn selector(parent: &ScopeParent) -> ScopeWatchSelector {
    ScopeWatchSelector {
        scope_ref: ScopeRef {
            owner: parent.owner.clone(),
            scope_ref: parent.scope_ref.clone(),
        },
        epoch: parent.scope_epoch,
    }
}

fn parent_of_selector(scope_ref: &ScopeRef, epoch: u64) -> ScopeParent {
    ScopeParent::new(scope_ref.owner.clone(), &scope_ref.scope_ref, epoch)
}

/// A fixed watch for the distinct parents of currently used side chats.
/// Replacing its selector set drops the old subscription, cancelling it.
pub(super) struct Watch {
    active: Mutex<BTreeMap<String, ScopeWatchSelector>>,
    desired: watch::Sender<Vec<ScopeWatchSelector>>,
    ready: watch::Receiver<Vec<ScopeWatchState>>,
}

impl Watch {
    pub(super) fn start(
        handle: ModuleHandle,
        serial: serial::Serial,
        publisher: Arc<dyn ScopePublisher>,
    ) -> Arc<Self> {
        let (desired, targets) = watch::channel(Vec::new());
        let (snapshots, ready) = watch::channel(Vec::new());
        let this = Arc::new(Self {
            active: Mutex::default(),
            desired,
            ready,
        });
        tokio::spawn(watch_parents(
            move |scopes| {
                let handle = handle.clone();
                async move { handle.scope_watch(scopes).await }
            },
            serial,
            publisher,
            Arc::downgrade(&this),
            targets,
            snapshots,
        ));
        this
    }

    fn update(&self, edit: impl FnOnce(&mut BTreeMap<String, ScopeWatchSelector>)) {
        let mut active = self.active.lock().expect("active parent selectors");
        edit(&mut active);
        let mut distinct = Vec::new();
        for parent in active.values() {
            if !distinct.contains(parent) && distinct.len() < 256 {
                distinct.push(parent.clone());
            }
        }
        self.desired.send_if_modified(|previous| {
            if distinct.len() == previous.len()
                && distinct.iter().all(|parent| previous.contains(parent))
            {
                return false;
            }
            *previous = distinct;
            true
        });
    }

    pub(super) fn active(&self, selection: &Selection) -> Result<(), ScopeError> {
        let wanted = selector(&selection.parent);
        let mut added = false;
        self.update(|active| {
            // Keep every already watched parent on the subscription. A new
            // parent waits if all selectors are in use.
            let mut other = Vec::new();
            for (child, parent) in active.iter() {
                if child != &selection.scope.scope_ref && !other.contains(&parent) {
                    other.push(parent);
                }
            }
            if other.len() < 256 || other.contains(&&wanted) {
                active.insert(selection.scope.scope_ref.clone(), wanted);
                added = true;
            }
        });
        added.then_some(()).ok_or_else(pending)
    }

    pub(super) async fn opened(&self, parent: &ScopeParent) -> Result<(), ScopeError> {
        let wanted = selector(parent);
        if !self.desired.borrow().contains(&wanted) {
            return Err(pending());
        }
        let mut ready = self.ready.clone();
        let mut desired = self.desired.subscribe();
        let snapshot = tokio::select! {
            ready = ready.wait_for(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.scope_ref == wanted.scope_ref && entry.epoch == wanted.epoch)
            }) => ready.map_err(|_| pending())?,
            _ = desired.wait_for(|entries| !entries.contains(&wanted)) => return Err(pending()),
        };
        match snapshot
            .iter()
            .find(|entry| entry.scope_ref == wanted.scope_ref && entry.epoch == wanted.epoch)
            .map(|entry| &entry.status)
        {
            Some(ScopeWatchStatus::Live) => Ok(()),
            Some(ScopeWatchStatus::Ended) => Err(ended()),
            _ => Err(pending()),
        }
    }

    pub(super) fn finish(&self, scope_ref: &str) {
        self.update(|active| {
            active.remove(scope_ref);
        });
    }

    pub(super) fn reconnect(&self) {
        self.desired.send_modify(|_| {});
    }

    pub(super) fn reconcile(&self, state: &State) {
        let records = state.linked_records();
        let parents: HashMap<_, _> = state
            .chats
            .iter()
            .filter_map(|saved| Some((saved.scope_ref.as_str(), watched_parent(saved, &records)?)))
            .collect();
        self.update(|active| {
            active.retain(|scope_ref, parent| {
                if let Some(updated) = parents.get(scope_ref.as_str()) {
                    *parent = selector(updated);
                    true
                } else {
                    false
                }
            });
        });
    }
}

trait ParentFeed {
    fn initial(&self) -> &[ScopeWatchState];
    fn next_event(&mut self) -> impl Future<Output = Option<ScopeWatchPush>> + Send;
}

impl ParentFeed for ScopeSubscription {
    fn initial(&self) -> &[ScopeWatchState] {
        &self.initial.scopes
    }

    async fn next_event(&mut self) -> Option<ScopeWatchPush> {
        self.next().await.ok().flatten()
    }
}

const WATCH_REOPEN_SECONDS: [u64; 6] = [1, 2, 5, 10, 30, 60];

fn watch_retry_deadline(retry: usize) -> tokio::time::Instant {
    let seconds = WATCH_REOPEN_SECONDS[retry.min(WATCH_REOPEN_SECONDS.len() - 1)];
    tokio::time::Instant::now() + Duration::from_secs(seconds)
}

async fn watch_parents<F, W>(
    mut open: impl FnMut(Vec<ScopeWatchSelector>) -> F,
    serial: serial::Serial,
    publisher: Arc<dyn ScopePublisher>,
    watch: std::sync::Weak<Watch>,
    mut targets: watch::Receiver<Vec<ScopeWatchSelector>>,
    snapshots: watch::Sender<Vec<ScopeWatchState>>,
) where
    F: Future<Output = Result<W, ScopeCallError>>,
    W: ParentFeed,
{
    let mut retry = 0usize;
    let mut previously_live = Vec::new();
    loop {
        snapshots.send_replace(Vec::new());
        let scopes = targets.borrow_and_update().clone();
        if scopes.is_empty() || !publisher.supports_billing() {
            if targets.changed().await.is_err() {
                return;
            }
            retry = 0;
            previously_live.clear();
            continue;
        }
        let opened = tokio::select! {
            result = open(scopes) => result,
            changed = targets.changed() => {
                if changed.is_err() { return; }
                retry = 0;
                previously_live.clear();
                continue;
            }
        };
        let mut deadline = watch_retry_deadline(retry);
        if let Ok(mut feed) = opened {
            let initial = feed.initial().to_vec();
            snapshots.send_replace(initial.clone());
            let live: Vec<_> = initial
                .iter()
                .filter(|entry| entry.status == ScopeWatchStatus::Live)
                .map(|entry| (entry.scope_ref.clone(), entry.epoch))
                .collect();
            if live.iter().any(|entry| !previously_live.contains(entry)) {
                retry = 0;
                deadline = watch_retry_deadline(retry);
            }
            previously_live = live;
            for entry in &initial {
                if matches!(
                    entry.status,
                    ScopeWatchStatus::Superseded
                        | ScopeWatchStatus::UnknownScope
                        | ScopeWatchStatus::Ended
                ) {
                    refresh_watched(
                        &serial,
                        &publisher,
                        &watch,
                        &entry.scope_ref,
                        entry.epoch,
                        entry.by_epoch,
                    )
                    .await;
                }
            }
            // A terminal selector cannot report the next live epoch. Keep
            // watching the other parents. Reopen for a fresh snapshot as a
            // fallback, with fewer probes while the parent remains away.
            let mut needs_snapshot = initial
                .iter()
                .any(|entry| entry.status != ScopeWatchStatus::Live);
            let reopen = tokio::time::sleep_until(deadline);
            tokio::pin!(reopen);
            let mut targets_changed = false;
            loop {
                tokio::select! {
                    () = &mut reopen, if needs_snapshot => {
                        break;
                    }
                    changed = targets.changed() => {
                        if changed.is_err() { return; }
                        targets_changed = true;
                        break;
                    }
                    event = feed.next_event() => {
                        let Some(event) = event else { break; };
                        retry = 0;
                        deadline = watch_retry_deadline(retry);
                        reopen.as_mut().reset(deadline);
                        if !matches!(event.event, ScopeWatchEvent::Superseded | ScopeWatchEvent::Ended) { continue; }
                        needs_snapshot = true;
                        previously_live.retain(|(scope, epoch)| scope != &event.scope_ref || *epoch != event.epoch);
                        snapshots.send_modify(|states| {
                            if let Some(state) = states.iter_mut().find(|state| state.scope_ref == event.scope_ref && state.epoch == event.epoch) {
                                state.status = if event.event == ScopeWatchEvent::Superseded { ScopeWatchStatus::Superseded } else { ScopeWatchStatus::Ended };
                            }
                        });
                        refresh_watched(&serial, &publisher, &watch, &event.scope_ref, event.epoch, event.by_epoch).await;
                    }
                }
            }
            // Dropping the SDK subscription cancels it before the next open.
            drop(feed);
            if targets_changed || targets.has_changed().is_ok_and(|changed| changed) {
                retry = 0;
                previously_live.clear();
                continue;
            }
        }
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => retry = retry.saturating_add(1),
            changed = targets.changed() => {
                if changed.is_err() { return; }
                retry = 0;
                previously_live.clear();
            }
        }
    }
}

async fn refresh_watched(
    serial: &serial::Serial,
    publisher: &Arc<dyn ScopePublisher>,
    watch: &std::sync::Weak<Watch>,
    scope_ref: &ScopeRef,
    epoch: u64,
    by_epoch: Option<u64>,
) {
    let old = parent_of_selector(scope_ref, epoch);
    let new = parent_of_selector(scope_ref, by_epoch.unwrap_or(epoch));
    let publisher = publisher.clone();
    let active = watch.clone();
    let _ = serial
        .run(move |mut state| async move {
            let _ = state
                .refresh_links(publisher.as_ref(), Some(&old), None, &new)
                .await;
            if let Some(active) = active.upgrade() {
                active.reconcile(&state);
            }
            (state, ())
        })
        .await;
}

#[cfg(test)]
#[path = "linked_tests.rs"]
mod tests;
