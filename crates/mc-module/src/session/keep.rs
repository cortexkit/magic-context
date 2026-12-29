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
pub(crate) struct KeepTip {
    ordinal: u64,
    mid: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum KeepWait {
    Indexed(KeepCall),
    Next {
        tip: Option<KeepTip>,
        #[serde(default)]
        check_tip: bool,
    },
    After {
        call: KeepCall,
        indexed_through: u64,
        #[serde(default)]
        require_new_call: bool,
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
    /// Only a new, usable reading below the threshold ends a pressure stay.
    /// Refusing an earlier view cannot put a finished stay back.
    pub(super) fn end_pressure_stay_below(&mut self, settings: &Settings, standing: Standing) {
        if standing != Standing::Current
            || self.reading_stale
            || pass::usage(&self.conditions).is_none()
            || pass::at_execute(&self.conditions, settings)
        {
            return;
        }
        self.swept_this_stay = false;
        self.keep_due = None;
        self.keep_requested = false;
        for pending in &mut self.unconfirmed {
            pending.before.swept_this_stay = false;
            pending.before.keep_due = None;
        }
    }

    pub(super) fn keep_boundary(&self) -> KeepWait {
        match KeepCall::latest(&self.index) {
            Some(call) if self.handled_keep_call.as_ref() == Some(&call) => KeepWait::After {
                indexed_through: self
                    .index
                    .entries()
                    .last()
                    .map_or(call.ordinal, |last| last.ordinal),
                call,
                require_new_call: false,
            },
            Some(call) => KeepWait::Indexed(call),
            None => KeepWait::Next {
                tip: self.index.entries().last().map(|entry| KeepTip {
                    ordinal: entry.ordinal,
                    mid: entry.mid.clone(),
                }),
                check_tip: false,
            },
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
        self.prune_kept_parts();
        if self
            .handled_keep_call
            .as_ref()
            .is_some_and(|call| !call.still_indexed(&self.index))
        {
            self.handled_keep_call = None;
        }
        if Self::keep_boundary_lost(&self.index, &mut self.pending_keep_after)
            || Self::keep_parts_lost(&self.index, &mut self.pending_keep)
        {
            self.clear_keep_wait();
        }
        // A view that never reached the runner puts its selection back, so the
        // copies follow the transcript as the waiting one does.
        for pending in &mut self.unconfirmed {
            let before = &mut pending.before;
            // A cut can temporarily hide the parts a refused view restores.
            // Check the parts again when that part of the chat is read back.
            if self.cut == before.cut {
                Self::retain_kept_parts(&self.index, &mut before.kept_parts, before.cut);
            }
            if Self::keep_boundary_lost(&self.index, &mut before.pending_keep_after)
                || Self::keep_parts_lost(&self.index, &mut before.pending_keep)
            {
                before.pending_keep = None;
                before.pending_keep_after = None;
            }
        }
    }

    /// Take the parts that are gone out of `kept`, and answer whether that
    /// leaves nothing of what it named. An empty selection can be intentional
    /// and is not lost.
    fn keep_parts_lost(index: &Index, kept: &mut Option<BTreeSet<lanes::PartKey>>) -> bool {
        let Some(kept) = kept else { return false };
        let had_parts = !kept.is_empty();
        Self::retain_kept_parts(index, kept, None);
        had_parts && kept.is_empty()
    }

    pub(super) fn prune_kept_parts(&mut self) {
        if self.index_ready {
            Self::retain_kept_parts(&self.index, &mut self.kept_parts, self.cut);
        }
    }

    fn retain_kept_parts(index: &Index, kept: &mut BTreeSet<lanes::PartKey>, cut: Option<u64>) {
        kept.retain(|(mid, part)| {
            index.find(mid, part).is_some_and(|(entry, part)| {
                // The cut message is indexed as an anchor even though the
                // runner no longer sends its parts.
                cut.is_none_or(|cut| entry.ordinal > cut) && crate::neutral::carries_part(part)
            })
        });
    }

    fn keep_boundary_lost(index: &Index, wait: &mut Option<KeepWait>) -> bool {
        match wait {
            Some(KeepWait::Indexed(call) | KeepWait::After { call, .. }) => {
                !call.still_indexed(index)
            }
            Some(KeepWait::Next { tip, check_tip }) => {
                std::mem::take(check_tip)
                    && !tip.as_ref().is_some_and(|tip| {
                        index
                            .at(tip.ordinal)
                            .is_some_and(|entry| entry.mid == tip.mid)
                    })
            }
            Some(KeepWait::Legacy { indexed_through }) => {
                // Old checkpoints did not record which call was used. Do not
                // take a call that was already present when we rebuilt the index.
                indexed_through
                    .get_or_insert_with(|| index.entries().last().map_or(0, |last| last.ordinal));
                false
            }
            _ => false,
        }
    }

    pub(super) fn note_keep_transcript_change(&mut self, from: u64) {
        // A settlement can report the same event as an undo. Read the
        // replacement suffix before deciding whether it took the wait's tip.
        match &mut self.pending_keep_after {
            Some(KeepWait::Next { tip, check_tip }) => {
                *check_tip |= tip.as_ref().is_none_or(|tip| from <= tip.ordinal);
            }
            Some(KeepWait::After {
                indexed_through,
                require_new_call,
                ..
            }) => {
                // Replacement history can pass the previous tip without
                // including the new call. It can't make the old call ready.
                *require_new_call |= from <= *indexed_through;
            }
            _ => {}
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
            None => true,
            Some(KeepWait::Next { tip, check_tip }) => {
                !check_tip && tip.as_ref().is_none_or(|tip| call.ordinal > tip.ordinal)
            }
            Some(KeepWait::Indexed(expected)) => call == *expected,
            Some(KeepWait::After {
                call: previous,
                indexed_through,
                require_new_call,
            }) => {
                previous.still_indexed(&self.index)
                    && (call != *previous
                    // Some hosts do not write a separate message for this tool.
                    // A notice with newer history can use the last known call.
                    || (after_notice && !require_new_call && self.index.entries().last().is_some_and(|last| last.ordinal > *indexed_through)))
            }
            Some(KeepWait::Legacy { indexed_through }) => {
                indexed_through.is_some_and(|through| call.ordinal > through)
            }
        };
        (!self.latest_unknown && ready).then_some(kept)
    }
}
