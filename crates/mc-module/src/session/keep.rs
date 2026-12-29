use super::*;
use cortexkit_role_compaction::part::Part;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct KeepCall {
    ordinal: u64,
    mid: String,
    part: String,
}

impl KeepCall {
    pub(super) fn latest(index: &Index) -> Option<Self> {
        let entry = lanes::keep_call(index)?;
        let part = crate::neutral::carried_parts(entry).rfind(|part| Self::is_keep(part))?;
        Some(Self {
            ordinal: entry.ordinal,
            mid: entry.mid.clone(),
            part: part.id.clone(),
        })
    }

    fn is_keep(part: &Part) -> bool {
        matches!(&part.body, PartBody::Tool(tool) if lanes::normalize_tool_name(&tool.name) == "ctx_keep")
    }

    fn still_indexed(&self, index: &Index) -> bool {
        index.at(self.ordinal).is_some_and(|entry| {
            entry.mid == self.mid
                && crate::neutral::carried_parts(entry)
                    .any(|p| p.id == self.part && Self::is_keep(p))
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum KeepWait {
    Indexed(KeepCall),
    Next,
    After {
        call: KeepCall,
        indexed_through: u64,
    },
    Legacy {
        indexed_through: Option<u64>,
    },
}

/// Transcript markers stored with a keep selection.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KeepCheckpoint {
    handled: Option<KeepCall>,
    waiting: Option<KeepWait>,
}

impl Session {
    pub(super) fn keep_boundary(&self) -> KeepWait {
        match KeepCall::latest(&self.index) {
            Some(call) if self.handled_keep_call.as_ref() == Some(&call) => KeepWait::After {
                indexed_through: self
                    .index
                    .entries()
                    .last()
                    .map_or(call.ordinal, |last| last.ordinal),
                call,
            },
            Some(call) => KeepWait::Indexed(call),
            None => KeepWait::Next,
        }
    }

    pub(super) fn keep_checkpoint(&self) -> Option<KeepCheckpoint> {
        let waiting = self
            .pending_keep
            .as_ref()
            .and(self.pending_keep_after.as_ref())
            .cloned();
        (self.handled_keep_call.is_some() || waiting.is_some()).then(|| KeepCheckpoint {
            handled: self.handled_keep_call.clone(),
            waiting,
        })
    }

    pub(super) fn restore_keep_checkpoint(&mut self, checkpoint: Option<KeepCheckpoint>) {
        let KeepCheckpoint { handled, waiting } = checkpoint.unwrap_or(KeepCheckpoint {
            handled: None,
            waiting: None,
        });
        self.handled_keep_call = handled;
        self.pending_keep_after =
            self.pending_keep
                .as_ref()
                .and(waiting.or(Some(KeepWait::Legacy {
                    indexed_through: None,
                })));
    }

    pub(super) fn note_keep_index(&mut self) {
        if self
            .handled_keep_call
            .as_ref()
            .is_some_and(|call| !call.still_indexed(&self.index))
        {
            self.handled_keep_call = None;
        }
        match self.pending_keep_after.as_mut() {
            Some(KeepWait::Indexed(call) | KeepWait::After { call, .. })
                if !call.still_indexed(&self.index) =>
            {
                self.clear_keep_wait()
            }
            Some(KeepWait::Legacy { indexed_through }) => {
                // Old checkpoints did not record which call was used. Do not
                // take a call that was already present when we rebuilt the index.
                indexed_through.get_or_insert_with(|| {
                    self.index.entries().last().map_or(0, |last| last.ordinal)
                });
            }
            _ => {}
        }
    }

    pub(super) fn revert_keep_from(&mut self, ordinal: u64) {
        if self
            .handled_keep_call
            .as_ref()
            .is_some_and(|call| ordinal <= call.ordinal)
        {
            self.handled_keep_call = None;
        }
        // A selection with no indexed call belongs to the branch being
        // replaced. An indexed call survives only if it precedes the revert.
        let survives = |wait: Option<&KeepWait>| matches!(wait, Some(KeepWait::Indexed(call)) if call.ordinal < ordinal);
        if !survives(self.pending_keep_after.as_ref()) {
            self.clear_keep_wait();
        }
        for pending in &mut self.unconfirmed {
            if !survives(pending.before.pending_keep_after.as_ref()) {
                pending.before.pending_keep = None;
                pending.before.pending_keep_after = None;
            }
        }
    }

    pub(crate) fn expire_legacy_keep(&mut self) -> bool {
        let mut expired = false;
        if matches!(self.pending_keep_after, Some(KeepWait::Legacy { .. })) {
            self.clear_keep_wait();
            expired = true;
        }
        for pending in &mut self.unconfirmed {
            if pending.before.pending_keep.is_some()
                && matches!(
                    pending.before.pending_keep_after,
                    None | Some(KeepWait::Legacy { .. })
                )
            {
                pending.before.pending_keep = None;
                pending.before.pending_keep_after = None;
                expired = true;
            }
        }
        expired
    }

    fn clear_keep_wait(&mut self) {
        self.pending_keep = None;
        self.pending_keep_after = None;
    }

    pub(super) fn ready_keep(&self, after_notice: bool) -> Option<&BTreeSet<lanes::PartKey>> {
        let kept = self.pending_keep.as_ref()?;
        let call = KeepCall::latest(&self.index)?;
        let ready = match self.pending_keep_after.as_ref() {
            None | Some(KeepWait::Next) => true,
            Some(KeepWait::Indexed(expected)) => call == *expected,
            Some(KeepWait::After {
                call: previous,
                indexed_through,
            }) => {
                previous.still_indexed(&self.index)
                    && (call != *previous
                    // Some hosts do not write a separate message for this tool.
                    // A notice with newer history can use the last known call.
                    || (after_notice && self.index.entries().last().is_some_and(|last| last.ordinal > *indexed_through)))
            }
            Some(KeepWait::Legacy { indexed_through }) => {
                indexed_through.is_some_and(|through| call.ordinal > through)
            }
        };
        (!self.latest_unknown && ready).then_some(kept)
    }
}
