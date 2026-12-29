use super::*;

/// A notice proves that its app has reopened, not that any app's settings
/// have changed. The worker keeps the refusal itself; this only queues wakes.
#[derive(Default)]
pub(super) struct Summaries(Mutex<HashMap<SessionRef, bool>>);

impl Summaries {
    pub(super) fn record(&self, key: &SessionRef, notice: Option<bool>) {
        let mut waiting = self.0.lock().expect("own app summary waits");
        if let Some(notice) = notice {
            waiting.insert(key.clone(), notice);
        } else {
            waiting.remove(key);
        }
    }

    fn take_other(&self, key: &SessionRef, setup: bool) -> Vec<SessionRef> {
        let mut waiting = self.0.lock().expect("own app summary waits");
        let mut woke = Vec::new();
        waiting.retain(|chat, notice| {
            if chat != key && chat.harness == key.harness && (setup || *notice) {
                woke.push(chat.clone());
                false
            } else {
                true
            }
        });
        woke
    }
}

pub(super) fn opened<C: RunnerClient + Router>(
    inner: &Arc<Inner<C>>,
    key: &SessionRef,
    setup: bool,
) {
    let now = now_ms();
    inner
        .personal_activity
        .lock()
        .expect("personal activity")
        .insert(key.clone(), now);
    if let (Some(db), Some(dreamer)) = (&inner.db, &inner.app_dreamer) {
        if (setup || dreamer.app_closed_waiting(&key.harness))
            && inner.config.personal_dreamer().is_some()
        {
            dreamer.app_activity(db, &key.harness, setup, now);
        }
    }
    let chats = inner.app_summary_waits.take_other(key, setup);
    if chats.is_empty() {
        return;
    }
    let module = Module {
        inner: inner.clone(),
        stretch_lifetime: None,
    };
    for chat in chats {
        let _ = module.send(&chat, Job::OwnAppOpened { setup });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_summary_wake_matches_app_and_requires_setup_for_settings() {
        let chat = |harness, id| SessionRef::new("thalamus-harness", harness, id);
        let closed = chat("pi", "closed");
        let settings = chat("pi", "settings");
        let other = chat("opencode2", "other");
        let caller = chat("pi", "caller");
        let waits = Summaries::default();
        waits.record(&closed, Some(true));
        waits.record(&settings, Some(false));
        assert!(waits.take_other(&other, false).is_empty());
        assert!(waits.take_other(&other, true).is_empty());
        assert_eq!(waits.take_other(&caller, false), vec![closed]);
        assert!(waits.take_other(&caller, false).is_empty());
        assert_eq!(waits.take_other(&caller, true), vec![settings]);
        assert!(waits.take_other(&caller, true).is_empty());
    }
}
