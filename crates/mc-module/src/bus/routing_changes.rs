//! A live hint only. The scheduler owns each wait and its ordinary retry timer.
use super::{Bus, BusGeneration};
use futures_util::{Stream, StreamExt};
use std::{collections::VecDeque, time::Duration};
use tokio::{sync::watch, time::Instant};

const BURST: Duration = Duration::from_millis(100);
static SUBJECT_DROPS: crate::bus_subject::SubjectDrops = crate::bus_subject::SubjectDrops::new();

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Hint<'a> {
    revision: &'a str,
}

#[derive(Default)]
struct Revisions(VecDeque<u128>);

impl Revisions {
    fn accept(&mut self, expected: &str, subject: &str, payload: &[u8]) -> bool {
        if !SUBJECT_DROPS.accepts(&[expected], subject)
            || payload.len() > 256
            || payload.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{')
        {
            return false;
        }
        let Ok(Hint { revision }) = serde_json::from_slice(payload) else {
            return false;
        };
        if revision.len() != 32
            || !revision
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return false;
        }
        let Ok(id) = u128::from_str_radix(revision, 16) else {
            return false;
        };
        if self.0.contains(&id) {
            return false;
        }
        // Remember recent deliveries across connection changes.
        // There is no replay on this subscription.
        if self.0.len() == 4096 {
            self.0.pop_front();
        }
        self.0.push_back(id);
        true
    }
}

async fn listen(
    mut messages: impl Stream<Item = async_nats::Message> + Unpin,
    expected: &str,
    generations: &mut watch::Receiver<Option<BusGeneration>>,
    seen: &mut Revisions,
    changed: &impl Fn(i64),
) {
    let mut pending = None;
    let timer = tokio::time::sleep(BURST);
    tokio::pin!(timer);
    loop {
        tokio::select! {
            biased;
            _ = generations.changed() => return,
            _ = &mut timer, if pending.is_some() => {
                if let Some(at) = pending.take() {
                    changed(at);
                }
            }
            message = messages.next() => {
                let Some(message) = message else { return };
                if seen.accept(expected, message.subject.as_str(), &message.payload) {
                    // Bound the delay even if changes keep arriving. Only waits that
                    // already existed at the last accepted hint may be reconsidered.
                    if pending.replace(crate::summary::account_wait::now_ms()).is_none() {
                        timer.as_mut().reset(Instant::now() + BURST);
                    }
                }
            }
        }
    }
}

pub(crate) async fn follow(bus: &Bus, changed: impl Fn(i64) + Sync) {
    let mut generations = bus.generations();
    let mut seen = Revisions::default();
    loop {
        // Reuse the module's connection. Never hold the session lock across a
        // network operation or request a second credential for this reader.
        if generations.wait_for(Option::is_some).await.is_err() {
            return;
        }
        let binding = bus.session.lock().await.as_ref().and_then(|session| {
            let subject = session
                .account
                .live_subject("striatum", "preferences_changed", 1)
                .ok()?;
            Some((
                session.connection.as_ref()?.client(),
                subject,
                bus.generation(),
            ))
        });
        if let Some((client, subject, generation)) = binding {
            if generations.borrow_and_update().as_ref().map(|g| g.id) != Some(generation) {
                continue;
            }
            let subscribed = tokio::select! {
                _ = generations.changed() => continue,
                result = tokio::time::timeout(Duration::from_secs(5), client.subscribe(subject.clone())) => result,
            };
            if let Ok(Ok(messages)) = subscribed {
                listen(messages, &subject, &mut generations, &mut seen, &changed).await;
                if bus.generation() != generation {
                    continue;
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(15)) => {},
            _ = generations.changed() => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SAMPLE: &[u8] = br#"{"revision":"0123456789abcdef0123456789abcdef"}"#;

    #[test]
    fn only_a_live_subject_and_one_lowercase_revision_are_admitted() {
        let account = cortexkit_bus_naming::AccountNames::derive("box_test").unwrap();
        let subject = account
            .live_subject("striatum", "preferences_changed", 1)
            .unwrap();
        assert_eq!(
            subject,
            format!(
                "ck.{}.live.striatum.preferences_changed.v1",
                account.account()
            )
        );
        let mut seen = Revisions::default();
        assert!(!seen.accept(&subject, "event.striatum.preferences_changed.v1", SAMPLE));
        for payload in [
            br#"["0123456789abcdef0123456789abcdef"]"#.as_slice(),
            br#"{"revision":"0123456789abcdef0123456789abcdef","other":1}"#,
            br#"{"revision":"0123456789abcdef0123456789abcdef","revision":"0123456789abcdef0123456789abcdef"}"#,
            br#"{"revision":"0123456789abcdef0123456789abcdeF"}"#,
            br#"{"revision":"0123456789abcdef0123456789abcde"}"#,
            br#"{"revision":"+123456789abcdef0123456789abcdef"}"#,
            &[0xff],
        ] { assert!(!seen.accept(&subject, &subject, payload)); }
        assert!(seen.accept(&subject, &subject, SAMPLE));
        assert!(!seen.accept(&subject, &subject, SAMPLE));
    }

    #[tokio::test(start_paused = true)]
    async fn coalesces_changes_and_drops_an_old_subscription() {
        let (generation, mut changes) = watch::channel(None);
        let mut seen = Revisions::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let messages = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
        let send = |data: &'static [u8]| {
            tx.send(async_nats::Message {
                subject: "test".into(),
                reply: None,
                payload: data.into(),
                headers: None,
                status: None,
                description: None,
                length: data.len(),
            })
            .unwrap()
        };
        let count = std::cell::Cell::new(0);
        let changed = |_| count.set(count.get() + 1);
        let watch = listen(messages, "test", &mut changes, &mut seen, &changed);
        tokio::pin!(watch);
        let other = br#"{"revision":"00000000000000000000000000000000"}"#;
        send(SAMPLE);
        send(other);
        tokio::select! { _=&mut watch=>panic!(), _=tokio::time::sleep(BURST*2)=>{} }
        assert_eq!(count.get(), 1);
        send(SAMPLE);
        tokio::select! { _=&mut watch=>panic!(), _=tokio::time::sleep(BURST*2)=>{} }
        assert_eq!(count.get(), 1);
        generation.send_replace(None);
        send(br#"{"revision":"11111111111111111111111111111111"}"#);
        watch.await;
        assert_eq!(count.get(), 1);
    }
}
