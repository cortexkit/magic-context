//! Reservations for legacy chat imports, including partial copies found at startup.

use std::sync::Arc;

use cortexkit_role_compaction::wire::Refusal;

use super::{Gate, Index, LocalMove, PendingChange};

pub(crate) type ChatName = (String, String);

pub(crate) struct ImportClaim {
    pub durable: Option<String>,
    pub requested: String,
}

impl ImportClaim {
    pub(crate) fn names_id(&self, session: &str) -> bool {
        self.requested == session || self.durable.as_deref() == Some(session)
    }
}

pub(crate) fn chat_held() -> Refusal {
    Refusal::new(
        "chat_held",
        "Another operation holds an import chat; retry after it ends.",
        None,
    )
}

#[derive(Debug)]
pub(super) struct ImportHold {
    owner: Option<String>,
    durable: Option<String>,
    requested: Option<String>,
    replacement_previous: Option<String>,
}

impl ImportHold {
    fn ids(&self) -> impl Iterator<Item = &str> {
        self.durable
            .iter()
            .chain(&self.requested)
            .chain(&self.replacement_previous)
            .map(String::as_str)
    }

    fn holds(&self, source: &ChatName, harness: &str, session: &str) -> bool {
        (source.0 == harness && source.1 == session) || self.ids().any(|id| id == session)
    }
}

impl Index {
    pub(super) fn import_held(&self, harness: &str, session: &str) -> bool {
        self.imports
            .iter()
            .any(|(source, hold)| hold.holds(source, harness, session))
    }

    pub(super) fn active_import_holds_id(&self, session: &str) -> bool {
        self.imports.iter().any(|(source, hold)| {
            hold.owner.is_some() && (source.1 == session || hold.ids().any(|id| id == session))
        })
    }

    pub(super) fn import_names(&self) -> impl Iterator<Item = ChatName> + '_ {
        self.imports
            .iter()
            .flat_map(|(source, hold)| import_names(source, hold))
    }
}

fn import_names<'a>(
    source: &ChatName,
    hold: &'a ImportHold,
) -> impl Iterator<Item = ChatName> + 'a {
    std::iter::once(source.clone()).chain(hold.ids().map(|id| (String::new(), id.to_owned())))
}

impl Gate {
    pub(crate) fn import_held(&self, harness: &str, session: &str) -> bool {
        self.any.load(super::Ordering::Acquire)
            && self
                .index
                .read()
                .expect("agent-data gate")
                .import_held(harness, session)
    }

    /// Called under the journal lock, after checking durable import claims and
    /// the journal's active cuts. Both the old and new targets stay reserved
    /// until cleanup and the new record commit; a refusal leaves the old one.
    pub(crate) fn hold_import(
        self: &Arc<Self>,
        source: ChatName,
        key: &str,
        claim: ImportClaim,
    ) -> Option<(ImportGuard, PendingChange)> {
        let mut hold = ImportHold {
            owner: Some(key.to_owned()),
            durable: claim.durable,
            requested: Some(claim.requested),
            replacement_previous: None,
        };
        if hold.ids().any(|id| self.retired(id).is_some()) {
            return None;
        }
        let mut index = self.index.write().expect("agent-data gate");
        if index.imports.iter().any(|(other, other_hold)| {
            if other == &source {
                return other_hold.owner.is_some() || other_hold.durable != hold.durable;
            }
            other_hold.holds(other, &source.0, &source.1)
                || hold
                    .ids()
                    .any(|id| other.1 == id || other_hold.ids().any(|other_id| other_id == id))
        }) || index
            .switch
            .keys()
            .any(|(h, id)| hold.holds(&source, h, id))
            || index.local.iter().any(|(name, entry)| {
                matches!(entry, LocalMove::Moving { .. } | LocalMove::Away { .. })
                    && super::chat_name(name).is_some_and(|(h, id)| hold.holds(&source, h, id))
            })
        {
            return None;
        }
        hold.replacement_previous = index
            .imports
            .get(&source)
            .and_then(|previous| previous.replacement_previous.clone());
        let names = import_names(&source, &hold).collect();
        index.imports.insert(source.clone(), hold);
        self.any.store(true, super::Ordering::Release);
        drop(index);
        Some((
            ImportGuard {
                gate: self.clone(),
                source,
                done: false,
            },
            self.switch_pending(names),
        ))
    }

    pub(crate) fn load_orphan_import(&self, source: ChatName, target: String) {
        self.load_orphan_replacement(source, target, None);
    }

    pub(crate) fn load_orphan_replacement(
        &self,
        source: ChatName,
        target: String,
        previous: Option<String>,
    ) {
        let mut index = self.index.write().expect("agent-data gate");
        index.imports.insert(
            source,
            ImportHold {
                owner: None,
                durable: Some(target),
                requested: None,
                replacement_previous: previous,
            },
        );
        self.any.store(true, super::Ordering::Release);
    }

    pub(super) fn release_retired_imports(&self, session: &str) {
        if !self.any.load(super::Ordering::Acquire) {
            return;
        }
        let mut index = self.index.write().expect("agent-data gate");
        let mut released = Vec::new();
        index.imports.retain(|source, hold| {
            let ended = hold.owner.is_none() && hold.durable.as_deref() == Some(session);
            if ended {
                released.push(source.clone());
            }
            !ended
        });
        self.any.store(index.any(), super::Ordering::Release);
        drop(index);
        self.switch_changed(released);
    }
}

pub(crate) struct ImportGuard {
    gate: Arc<Gate>,
    source: ChatName,
    done: bool,
}

impl ImportGuard {
    /// The new record owns any subsequent partial rows. Its predecessor's
    /// destination no longer carries partial rows and can now be served.
    pub(crate) fn recorded(&self) {
        self.record(false);
    }

    pub(crate) fn recorded_replacement(&self) {
        self.record(true);
    }

    fn record(&self, reversible: bool) {
        let mut index = self.gate.index.write().expect("agent-data gate");
        let hold = index
            .imports
            .get_mut(&self.source)
            .expect("owned import hold");
        let before = std::mem::replace(&mut hold.durable, hold.requested.take());
        let mut released = before.filter(|old| hold.durable.as_ref() != Some(old));
        if reversible {
            hold.replacement_previous = released.take().or(hold.replacement_previous.take());
        }
        drop(index);
        if let Some(id) = released {
            self.gate.switch_changed(vec![(String::new(), id)]);
        }
    }

    pub(crate) fn done(mut self) {
        self.done = true;
    }
}

impl Drop for ImportGuard {
    fn drop(&mut self) {
        let mut index = self.gate.index.write().expect("agent-data gate");
        let mut hold = index
            .imports
            .remove(&self.source)
            .expect("owned import hold");
        let names = import_names(&self.source, &hold).collect();
        if !self.done && hold.durable.is_some() {
            hold.owner = None;
            hold.requested = None;
            index.imports.insert(self.source.clone(), hold);
        }
        self.gate.any.store(index.any(), super::Ordering::Release);
        drop(index);
        self.gate.switch_changed(names);
    }
}
