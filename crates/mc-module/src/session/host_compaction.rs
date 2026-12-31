//! Catch up with a summary the host has already put in the request.

use super::*;
use crate::app_read::summarizer::{Ending, Wrapup};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Boundary {
    mid: String,
    // A refusal only names a message id. Until it can be placed, a cut at
    // a different message can't be proved to reach it.
    ordinal: Option<u64>,
}

impl Session {
    pub(super) fn note_host_compaction(
        &mut self,
        cursor: Option<&Cursor>,
        applied: Option<&AppliedView>,
    ) {
        if let Some(cursor) = cursor {
            self.host_compaction = Some(Boundary {
                mid: cursor.mid.clone(),
                ordinal: Some(cursor.ordinal),
            });
        } else if let Some(floor) = self.host_compaction.take() {
            if self
                .wrapup_target
                .as_ref()
                .is_some_and(|target| target.host)
            {
                let ours = applied.is_some_and(|applied| {
                    self.latest.as_ref().is_some_and(|view| {
                        view.version == applied.version
                            && view.checksum == applied.checksum
                            && self.view_reaches_host_boundary(view, &floor)
                    })
                });
                let ending = if ours {
                    Ending::Finished {
                        through_message_id: floor.mid,
                    }
                } else {
                    Ending::HistoryChanged
                };
                self.end_wrapup(ending, user_commands::wall_now());
            }
        }
    }

    pub(super) fn take_host_refusal(&mut self, refusal: &ViewRefusal) -> bool {
        let ViewRefusal::CutBeforeHostCompaction { compacted_through } = refusal else {
            return false;
        };
        if !self.management.managed() {
            return true;
        }
        if self
            .host_compaction
            .as_ref()
            .is_none_or(|floor| floor.mid != *compacted_through)
        {
            self.host_compaction = Some(Boundary {
                mid: compacted_through.clone(),
                ordinal: self.index.ordinal_of(compacted_through),
            });
        }
        self.place_host_wrapup();
        true
    }

    pub(super) fn host_compaction_ordinal(&self) -> Option<u64> {
        self.host_compaction
            .as_ref()
            .and_then(|floor| floor.ordinal)
    }

    pub(super) async fn drop_view_overtaken_by_host<C: RunnerClient>(
        &mut self,
        client: &C,
        version: u64,
    ) {
        // The notice itself proves the runner dropped the applied view. A
        // newer offer that reaches the host's cut may still be waiting there.
        if self
            .latest
            .as_ref()
            .is_some_and(|view| view.version != version && self.view_reaches_host_floor(view))
        {
            return;
        }
        self.install_applied_view(client, AppliedViewAnswer::new())
            .await;
        // Reuse lost-view recovery. Its attempted view must still pass the
        // host's floor, which stands until the app's summary is withdrawn.
        self.rebuild_when_runner_lost_view(Some(version));
    }

    pub(super) fn place_host_wrapup(&mut self) {
        let Some(floor) = &mut self.host_compaction else {
            return;
        };
        let Some(ordinal) = floor.ordinal.or_else(|| self.index.ordinal_of(&floor.mid)) else {
            return;
        };
        floor.ordinal = Some(ordinal);
        let until = ordinal + 1;
        if !self.features.summarizer
            || self
                .wrapup_target
                .as_ref()
                .is_some_and(|target| target.until > until || target.same_end(until, &floor.mid))
        {
            return;
        }
        self.wrapup_target = Some(wrapup::Target {
            until,
            last_mid: floor.mid.clone(),
            switch: false,
            host: true,
        });
        self.wrapup_history = None;
        let now = user_commands::wall_now();
        let from = self.summarized_through().map_or(1, |n| n + 1);
        self.summarizer_status.get_or_insert_default().wrapup =
            Some(Wrapup::new(now, from, until.saturating_sub(from)));
        self.wrapup_retry = Some(wrapup_retry::Retry::new(now));
        self.wrapup_attempt = false;
        if let Some(follow) = &mut self.following_restart {
            follow.wrapup = false;
        }
        self.no_progress = None;
        self.wrapup_timer_ready = true;
    }

    pub(super) fn short_of_host_floor(&self) -> bool {
        self.host_compaction.as_ref().is_some_and(|floor| {
            floor
                .ordinal
                .is_none_or(|required| self.summarized_through().unwrap_or(0) < required)
        })
    }

    pub(super) fn view_reaches_host_floor(&self, view: &View) -> bool {
        self.host_compaction
            .as_ref()
            .is_none_or(|floor| self.view_reaches_host_boundary(view, floor))
    }

    fn view_reaches_host_boundary(&self, view: &View, floor: &Boundary) -> bool {
        move_floor::cut_of(view).is_some_and(|mid| {
            mid == floor.mid
                || floor.ordinal.is_some_and(|required| {
                    self.index
                        .ordinal_of(mid)
                        .is_some_and(|actual| actual >= required)
                })
        })
    }

    pub(super) fn wrapup_handover_pending(&self) -> bool {
        self.switch_view_pending()
            || (self
                .wrapup_target
                .as_ref()
                .is_some_and(|target| target.host)
                && !self.short_of_host_floor())
    }

    pub(crate) fn host_handover_due(&self) -> bool {
        self.host_compaction.is_some()
            && !self.short_of_host_floor()
            && !self
                .latest
                .as_ref()
                .is_some_and(|view| self.view_reaches_host_floor(view))
    }

    pub(crate) async fn hand_over_host_view<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
    ) {
        if self.host_handover_due() && self.switch_unmanaged().is_none() {
            // The host already changed the prompt. Catch up without waiting
            // for pressure or spending a second rebuild on the same prefix.
            self.publish_switch_view(client, settings).await;
        }
    }

    pub(crate) fn host_setup_summary(&mut self, settings: &Settings) -> Option<run::Request> {
        self.host_compaction.as_ref()?;
        self.resumed_wrapup_summary(settings, user_commands::wall_now())
    }
}
