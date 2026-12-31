use super::*;
use mc_ports::own_app::{OwnApp, Target};

pub(super) type AppSummary<C> = Arc<OwnApp<C>>;

pub(super) fn app<C>(client: &Arc<C>, key: &SessionRef) -> AppSummary<C> {
    Arc::new(OwnApp::new(
        Arc::clone(client),
        Target::Chat(key.clone()),
        crate::routing::SUMMARY_CONSUMER,
    ))
}

/// A worker admits one first turn or deferred publication at a time. Once
/// published, its adapter leaves this slot with the work, not with the chat.
pub(super) struct SummaryWork<C>(Option<(Stage, AppSummary<C>)>);

enum Stage {
    Running(Arc<()>),
    Publication(Arc<()>),
}

impl<C: RunnerClient> SummaryWork<C> {
    pub(super) fn new() -> Self {
        Self(None)
    }

    pub(super) fn begin(
        &mut self,
        client: &Arc<C>,
        session: &Session,
    ) -> Option<(Arc<()>, AppSummary<C>)> {
        // The worker has already admitted this run. A disconnect can prevent
        // the next one, but cannot turn this personal run into an agent run.
        let next = session
            .personal()
            .then(|| (Arc::new(()), app(client, session.key())));
        let slot = next
            .as_ref()
            .map(|(id, app)| (Stage::Running(Arc::clone(id)), Arc::clone(app)));
        if let Some((_, displaced)) = std::mem::replace(&mut self.0, slot) {
            tracing::error!(session = %session.key().session,
                "ck-mc: session: a new summary displaced unsettled work in the app");
            tokio::spawn(async move { displaced.finish_work().await });
        }
        next
    }

    /// Old completions cannot take the adapter or change the newer run's state.
    pub(super) fn completed(&mut self, id: Option<&Arc<()>>) -> Result<Option<AppSummary<C>>, ()> {
        match (id, &self.0) {
            (None, None) => Ok(None),
            (Some(id), Some((Stage::Running(active), _))) if Arc::ptr_eq(id, active) => {
                Ok(self.0.take().map(|(_, app)| app))
            }
            _ => Err(()),
        }
    }

    pub(super) fn hold_publication(&mut self, id: Arc<()>, app: AppSummary<C>) {
        debug_assert!(self.0.is_none(), "the completion took its slot");
        self.0 = Some((Stage::Publication(id), app));
    }

    pub(super) fn publishing(&self) -> Option<Arc<()>> {
        match &self.0 {
            Some((Stage::Publication(id), _)) => Some(Arc::clone(id)),
            _ => None,
        }
    }

    pub(super) fn published(&mut self, id: Option<&Arc<()>>) -> Option<AppSummary<C>> {
        if matches!((&self.0, id), (Some((Stage::Publication(active), _)), Some(id))
            if Arc::ptr_eq(active, id))
        {
            self.0.take().map(|(_, app)| app)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_ports::own_app::test_support::Owner;

    #[test]
    fn late_personal_summary_cannot_take_a_newer_runs_adapter() {
        let client = Arc::new(Owner::new(|method, _| panic!("unexpected call {method}")));
        let key = SessionRef::new("thalamus-harness", "pi", "personal");
        let next = app(&client, &key);
        let previous_id = Arc::new(());
        let next_id = Arc::new(());
        let mut work = SummaryWork(Some((Stage::Running(next_id.clone()), next.clone())));

        assert!(work.completed(Some(&previous_id)).is_err());
        assert!(work.completed(None).is_err());
        let completed = work.completed(Some(&next_id)).unwrap().unwrap();
        assert!(Arc::ptr_eq(&completed, &next));
        work.hold_publication(next_id.clone(), completed);
        assert!(work.published(Some(&previous_id)).is_none());
        assert!(Arc::ptr_eq(&work.published(Some(&next_id)).unwrap(), &next));
        assert!(work.published(Some(&next_id)).is_none());
    }
}
