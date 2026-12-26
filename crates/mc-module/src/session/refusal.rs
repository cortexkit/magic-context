//! A request that did not fit, kept until it is known to be answered.
//!
//! An `over_limit` ride says the runner could not send a request, or that the
//! provider refused it for its size. The ride's view removes what it can. When
//! the request still doesn't fit, only a summary makes more room, and nothing
//! else would start one: the runner ends the turn, and every later notice
//! repeats the last reading, which is from before the refusal and can be far
//! below every threshold. So such a refusal asks for a summary itself, at
//! emergency usage ([`Session::refusal_summary`]), and the finished summary is
//! shown at once ([`Session::refused_request_over`]).
//!
//! The refusal stays open until a new reading shows that a request went
//! through, the transcript changes under it, the model or its token counts
//! change, or a new Setup arrives. It is kept in memory only: after a restart
//! the next ride carries the newer view.
//!
//! While it is open, a runner can ride again with the same count, before the
//! first request of its next run. That count holds neither the person's new
//! message nor what a newer view has removed since, so it is corrected by the
//! change in the module's own count.

use super::views::RefusalBasis;
use super::*;
use cortexkit_role_compaction::setup::ModelRef;

#[derive(Clone, Debug)]
pub(super) struct OpenRefusal {
    /// The count the ride stated, the provider's or the runner's own.
    stated: Option<u64>,
    /// The refused request's size, stated or estimated.
    size: u64,
    /// The module's own count of the same request.
    own: u64,
    /// The newest reading when the request was refused.
    reading: (Option<u64>, Option<u64>),
    /// What `own` was counted for: another model or token family counts the
    /// same transcript differently.
    model: ModelRef,
    family: Option<String>,
    /// A repeat of the stated count was taken as fitting once.
    fit_assumed: bool,
}

impl OpenRefusal {
    #[cfg(test)]
    pub(super) fn size(&self) -> u64 {
        self.size
    }

    #[cfg(test)]
    pub(super) fn fit_assumed(&self) -> bool {
        self.fit_assumed
    }
}

impl Session {
    /// What an over-limit ride's emergency drop works from. `None` when the
    /// ride only repeats the count of a refusal that the runner's current
    /// view has answered since.
    pub(super) fn judge_refusal(
        &mut self,
        ride: &RideRequest,
        standing: Standing,
    ) -> Option<RefusalBasis> {
        let basis = |session: &Self| {
            ride.request_tokens
                .map_or_else(|| session.estimate_refused_request(), RefusalBasis::Total)
        };
        // A late ride can name a request built on another view than ck-mc's
        // newest: its size says nothing about what the runner sends now.
        let late = matches!(standing, Standing::Older { .. })
            && ride.applied_view != self.latest.as_ref().map(View::applied);
        if late || self.latest_unknown {
            return Some(basis(self));
        }
        self.close_answered_refusal();
        let own = self.own_count(self.view_in_force());
        let usable = pass::usable_window(&self.conditions);
        let repeated = self
            .open_refusal
            .as_mut()
            .filter(|open| open.stated.is_some() && open.stated == ride.request_tokens)
            .filter(|open| !open.fit_assumed);
        if let Some(open) = repeated {
            open.size = (open.size + own).saturating_sub(open.own);
            open.own = own;
            // Only a stated count can be told from a new refusal, and only
            // once: if the module's own count is too low, a second "it fits"
            // would leave the chat refused for good.
            if open.size < usable {
                open.fit_assumed = true;
                tracing::info!(
                    session = %self.key.session,
                    request_tokens = ?ride.request_tokens,
                    corrected_tokens = %open.size,
                    usable_tokens = %usable,
                    "ck-mc: session: over_limit repeats the count of a request refused before the current view; the request fits now"
                );
                return None;
            }
            let size = open.size;
            self.refusal_unjudged = true;
            return Some(RefusalBasis::Total(size));
        }
        let basis = basis(self);
        self.open_refusal = Some(OpenRefusal {
            stated: ride.request_tokens,
            size: basis.tokens(),
            own,
            reading: reading_of(&self.conditions),
            model: self.conditions.model.clone(),
            family: self.index.token_family().map(str::to_owned),
            fit_assumed: false,
        });
        self.refusal_unjudged = true;
        Some(basis)
    }

    /// After the ride: a request that still doesn't fit, with the ride's view
    /// or without one, asks for a summary.
    pub(super) fn settle_refusal(&mut self) {
        self.refusal_summary_due = std::mem::take(&mut self.refusal_unjudged)
            && self.features.summarizer
            && self.refused_request_over();
        if self.refusal_summary_due {
            tracing::info!(
                session = %self.key.session,
                usable_tokens = %pass::usable_window(&self.conditions),
                "ck-mc: session: a refused request does not fit after its ride either; checking whether a summary can start"
            );
        }
    }

    /// The summary an over-limit ride asked for, if one can start. It goes
    /// through the ordinary decision with every wait and limit, and counts
    /// the refusal as emergency usage for that decision alone.
    ///
    /// The worker asks after every ride, once its answer has left. The view
    /// is saved before that, so this is also where a slow ride is logged:
    /// writing the line keeps no runner waiting.
    pub(crate) fn refusal_summary(&mut self, settings: &Settings) -> Option<run::Request> {
        crate::build_timing::saved("ride", &self.key, None);
        if !std::mem::take(&mut self.refusal_summary_due) {
            return None;
        }
        self.summary_due_after(settings, true)
    }

    /// Whether the refused request would still not fit under ck-mc's newest
    /// view: its size, plus what the module's own count has changed since.
    pub(super) fn refused_request_over(&mut self) -> bool {
        self.close_answered_refusal();
        let Some(open) = &self.open_refusal else {
            return false;
        };
        let now = self.own_count(self.latest.as_ref());
        (open.size + now).saturating_sub(open.own) >= pass::usable_window(&self.conditions)
    }

    /// Forget a refusal once a later request was measured, or once its counts
    /// can't be compared with new ones.
    pub(super) fn close_answered_refusal(&mut self) {
        let answered = self.open_refusal.as_ref().is_some_and(|open| {
            // The conditions hold only readings that were current when they
            // came, so another one was measured after the refusal.
            let reading = reading_of(&self.conditions);
            let measured = reading.0.is_some() && reading != open.reading;
            measured
                || open.model != self.conditions.model
                || open.family.as_deref() != self.index.token_family()
        });
        if answered {
            self.forget_refusal();
        }
    }

    /// The transcript or the runner's whole state changed under the refusal.
    pub(super) fn forget_refusal(&mut self) {
        self.open_refusal = None;
        self.refusal_summary_due = false;
    }

    /// The view the runner renders its requests with.
    fn view_in_force(&self) -> Option<&View> {
        (self.newest_applied > 0)
            .then(|| self.applied_copy().or(self.latest.as_ref()))
            .flatten()
    }

    fn own_count(&self, view: Option<&View>) -> u64 {
        let rendered = self.rendered_view(view);
        self.size_served_request(rendered.iter().flat_map(|v| &v.edits).map(|e| &e.op), 0)
            .prompt_tokens
    }
}
