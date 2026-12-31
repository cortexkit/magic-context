use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use super::{
    control::{Answer, State, Step},
    Management,
};

#[derive(Debug)]
pub(crate) enum ScriptedCall {
    ReadOld,
    ReadNotHub,
    ReadChanged(i64),
    Seal(i64),
    Delete,
}

#[derive(Clone)]
pub(crate) struct ScriptedManagement {
    caps: Arc<Mutex<VecDeque<Option<bool>>>>,
    calls: Arc<Mutex<VecDeque<ScriptedCall>>>,
}

impl ScriptedManagement {
    pub(crate) fn new(
        caps: impl IntoIterator<Item = Option<bool>>,
        calls: impl IntoIterator<Item = ScriptedCall>,
    ) -> Self {
        Self {
            caps: Arc::new(Mutex::new(caps.into_iter().collect())),
            calls: Arc::new(Mutex::new(calls.into_iter().collect())),
        }
    }

    pub(crate) fn manager(&self) -> Management {
        let mut manager = Management::new(crate::transport::SharedConsumer::to(
            "unused-test-bus".into(),
        ));
        manager.script = Some(self.clone());
        manager
    }

    pub(crate) fn assert_consumed(&self) {
        let caps = self.caps.lock().unwrap();
        assert!(caps.is_empty(), "unasked capability replies: {caps:?}");
        let calls = self.calls.lock().unwrap();
        assert!(calls.is_empty(), "unasked management replies: {calls:?}");
    }

    pub(super) fn capability(&self) -> Option<bool> {
        self.caps
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected capability check")
    }

    pub(super) fn call(&self, step: Step) -> Answer {
        // Do not keep the lock across an expectation failure.
        let next = self.calls.lock().unwrap().pop_front();
        Answer::State(match (step, next) {
            (Step::Read, Some(ScriptedCall::ReadOld)) => State::Old,
            (Step::Read, Some(ScriptedCall::ReadNotHub)) => State::NotHub,
            (Step::Read, Some(ScriptedCall::ReadChanged(changed_at_ms)))
            | (Step::ChangeOver, Some(ScriptedCall::Seal(changed_at_ms))) => {
                State::Changed { changed_at_ms }
            }
            (Step::DeleteOld, Some(ScriptedCall::Delete)) => State::OldDeleted,
            (step, next) => panic!("expected {next:?}, received {step:?}"),
        })
    }
}
