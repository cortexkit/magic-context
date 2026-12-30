use super::*;
use crate::summary::stretch::write::schedule::{ChildOptions, Plan};

impl Session {
    pub(crate) fn note_stretch_check(&mut self) {
        if !self.personal() && self.db.is_some() && self.features.summarizer {
            self.stretch_check_pending = true;
        }
    }

    pub(super) fn note_stretch_publication(&mut self, published_compartments: bool) {
        if self.personal() {
            // Opening or folding existing history must not spend the person's
            // subscription. Only a summary that stored new history pays for a check.
            if published_compartments && self.supports_stretch_writes() {
                self.stretch_check_pending = true;
            }
        } else {
            self.note_stretch_check();
        }
    }

    pub(crate) fn take_stretch_check(&mut self) -> bool {
        std::mem::take(&mut self.stretch_check_pending)
    }

    pub(crate) fn supports_stretch_writes(&self) -> bool {
        crate::personal::way(self.personal(), crate::personal::Work::Stretch).available()
            && self.management.managed()
            && self.db.is_some()
            && self.features.summarizer
            && self.compacting()
    }

    /// Used only by the worker's background job, not by a request or a fold.
    /// Never starts an ordinary run or changes its admission state.
    pub(crate) fn stretch_write_admitted(&mut self, settings: &Settings) -> bool {
        crate::personal::way(self.personal(), crate::personal::Work::Stretch).available()
            && self.management.managed()
            && !pass::at_execute(&self.pressure(), settings)
            && !self.summaries_wait_for_account()
            && !self.automatic_summary_startable(settings)
            && !self.summarizing
            && !self.has_pending_publication()
    }

    fn automatic_summary_startable(&mut self, settings: &Settings) -> bool {
        !self.summarizing
            && !self.has_pending_publication()
            && !self.summaries_wait_for_account()
            && self.plan_automatic_summary(settings, true, false).is_some()
    }

    pub(crate) fn stretch_plan(&self, settings: &Settings) -> Plan {
        let model = &self.conditions.model;
        let model = format!("{}/{}", model.provider, model.model);
        let budget = super::super::history_head::history_local_budget(
            self.head_shape(settings).history_budget_tokens,
            &model,
        );
        Plan {
            model,
            budget,
            summaries: self.summaries.clone(),
        }
    }

    pub(crate) fn stretch_child_options(&self, settings: &Settings) -> ChildOptions {
        ChildOptions {
            harness: self.child_harness.clone(),
            project_root: self.workdir.clone(),
            project: self.project.as_ref().map(|project| project.id.clone()),
            payer: self.summary_payer(),
            agent_id: self.agent_id.clone(),
            keep_subagents: settings.keep_subagents,
        }
    }
}

#[cfg(test)]
#[path = "owner_tests.rs"]
mod tests;
