//! When the host compacts, ck-mc can prepend project documents, memories and
//! the user profile, but never edits the transcript.

use super::*;
use crate::app_read::summarizer::Ending;
use crate::management::Management;
use cortexkit_role_compaction::view::{Edit, InsertAt};

fn additive(op: &EditOp) -> bool {
    matches!(
        op,
        EditOp::Insert {
            at: InsertAt::Start,
            ..
        }
    )
}

impl Session {
    pub(crate) fn take_management(&mut self, management: Management) {
        if self.management == management {
            if !management.managed() {
                self.summaries = Default::default();
                self.summaries_unread = false;
            }
            return;
        }
        self.management = management;
        self.latest = None;
        self.latest_unknown = false;
        self.unconfirmed.clear();
        self.newest_applied = 0;
        self.reoffer_pending = false;
        self.lost_view_due = false;
        self.head_summaries = None;
        self.baseline = None;
        self.cut = None;
        self.witness = None;
        self.transcript_behind = None;
        self.adoption_retry = None;
        self.reverted_summaries = None;
        self.index = Index::starting_at(1);
        self.index_ready = false;
        self.fold_due = true;
        if management.managed() {
            self.load_summaries();
            self.marker_possible = !self.summaries.is_empty();
            return;
        }
        self.queued.clear();
        self.caveman = Default::default();
        self.pending_keep = None;
        self.kept_parts.clear();
        self.keep_due = None;
        self.reclaim_bookmark = 0;
        self.swept_this_stay = false;
        self.keep_requested = false;
        self.pending_publication = None;
        self.host_compaction = None;
        self.prepared_view = None;
        self.end_wrapup(Ending::SummarizerOff, user_commands::wall_now());
        // Keep the stored rows for a subsequent change back to managed mode.
        self.summaries = Default::default();
        self.summaries_unread = false;
    }

    pub(super) fn mode_allows_view(&self, view: &View) -> bool {
        match self.management {
            Management::Managed => true,
            Management::HeadOnly => view.edits.iter().all(|edit| additive(&edit.op)),
            Management::Nothing => false,
        }
    }

    pub(super) async fn setup_host_mode<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        setup: &SetupRequest,
    ) {
        // A runner that got `host_compacts` drops the applied view itself. One
        // that can't compact got `ready`, and keeps it: an empty view would
        // make it send the whole history, which may not fit.
        if self.management == Management::Nothing {
            return;
        }
        self.index_ready = self
            .refresh_at_setup(client, setup.newest.as_ref(), true, None)
            .await;
        self.search_reconcile_from = Some(self.index.base());
        if setup.applied_view.is_some() && self.latest_unknown {
            self.adopt_runner_view(client).await;
        } else if setup.applied_view.is_none() {
            self.latest_unknown = false;
        }
        self.offer_additive_head(client, settings).await;
    }

    pub(super) async fn notice_host_mode<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        notice: NoticeRequest,
    ) {
        self.seq = notice.seq;
        if self.management == Management::Nothing {
            return;
        }
        let changed = notice
            .events
            .iter()
            .filter_map(|event| match event {
                Event::TranscriptChanged { from_ordinal } => Some(*from_ordinal),
                _ => None,
            })
            .min();
        if let Some(from) = changed {
            self.index.truncate(from);
            self.search_dirty_from = Some(self.search_dirty_from.map_or(from, |old| old.min(from)));
        }
        self.search_reconcile_from = notice.entries.first().map(|entry| entry.ordinal);
        let extended = self
            .index
            .extend_counted(notice.entries, notice.token_family.as_deref());
        if extended == Extend::Diverged {
            self.index = Index::starting_at(1);
        }
        self.index_ready = self.sync(client, notice.newest.as_ref()).await;
        if self.latest.is_none() {
            self.offer_additive_head(client, settings).await;
        }
    }

    async fn offer_additive_head<C: RunnerClient>(&mut self, client: &C, settings: &Settings) {
        if self.latest.is_some() || !self.index_ready {
            return;
        }
        if let Some(view) = self.additive_head(settings) {
            self.version = view.version;
            self.publish(client, view).await;
        }
    }

    pub(super) fn ride_additive_head(
        &mut self,
        settings: &Settings,
        ride: &RideRequest,
    ) -> Option<View> {
        if self.management != Management::HeadOnly
            || !self.index_ready
            || self.suspended
            || !(ride.has(RideCause::ModelChange) || ride.has(RideCause::SurfaceChange))
        {
            return None;
        }
        let Some(standing @ Standing::Current) = self.standing(&ride.conditions) else {
            return None;
        };
        // The app already changed bytes before the additive head. A notice
        // of more messages or a cache miss with unchanged bytes cannot refresh it.
        self.take_conditions("ride", standing, &ride.conditions);
        let fold_due = std::mem::replace(&mut self.fold_due, true);
        let view = self.additive_head(settings);
        self.fold_due = fold_due;
        view.and_then(|view| self.accept_ride(view))
    }

    fn additive_head(&mut self, settings: &Settings) -> Option<View> {
        let ops = self.render_head_for(settings, false);
        let empty = ops.is_empty() || head::is_empty_head(&ops);
        if (empty && self.latest.is_none())
            || ops.iter().any(|op| !additive(op))
            || self
                .latest
                .as_ref()
                .is_some_and(|latest| latest.edits.iter().map(|edit| &edit.op).eq(&ops))
        {
            self.next_baseline = None;
            return None;
        }
        let version = self.version + 1;
        Some(View::seal(
            version,
            if empty {
                Vec::new()
            } else {
                ops.into_iter().map(|op| Edit::new(version, op)).collect()
            },
        ))
    }
}
