//! A load never waits for a load that waits for it: a pack whose chain of
//! parents leads back to itself, in one request or across requests at
//! once, is refused with a reason, and no load stays in flight once its
//! callers have left. Every wait runs on tokio's paused clock.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::Instant;

use super::*;
use crate::memory_profile::consumer;
use crate::memory_profile::pack_fixtures::{legal, Built, Fake};

const BASE: &str = "@cortexkit/memory-base";

/// How many loads are in flight and how many failures are remembered.
fn counts(loader: &Loader) -> (usize, usize) {
    let state = loader.lock();
    (state.inflight.len(), state.refused.len())
}

fn failure(outcome: Outcome) -> Failure {
    match outcome {
        Ok(_) => panic!("the pack loaded"),
        Err(failure) => failure,
    }
}

/// The legal fixture renamed to `name` 1.0.0, built on `parent` (any
/// version 1.x). Built on the base pack, it is the fixture as it is.
fn named(name: &str, parent: &str) -> Built {
    legal(|env| {
        env["name"] = json!(name);
        env["version"] = json!("1.0.0");
        if parent != BASE {
            env["body"]["extends"] = json!(parent);
            env["requires"]["packages"] = json!({ parent: "^1.0.0" });
        }
    })
}

/// Serves a fake, holding each read of one archive's `ck.json` back for
/// that archive's delay first, so a test decides which load reaches its
/// parent first.
struct Delayed {
    inner: Arc<Fake>,
    delays: HashMap<String, Duration>,
}

#[async_trait::async_trait]
impl PackSource for Delayed {
    async fn member(
        &self,
        archive: &str,
        path: &str,
        offset: u64,
        length: u64,
    ) -> Result<Chunk, ReadError> {
        if let Some(delay) = self.delays.get(archive).filter(|_| path == "ck.json") {
            tokio::time::sleep(*delay).await;
        }
        self.inner.member(archive, path, offset, length).await
    }
}

fn package(pack: &PackRef, root: bool) -> Value {
    json!({
        "name": pack.id.name,
        "version": pack.id.version,
        "kind": consumer::KIND,
        "manifest_sha256": pack.id.manifest_sha256,
        "archive_sha256": pack.archive_sha256,
        "root": root,
    })
}

const LOOP: &str = "the chain of packs it builds on leads back to itself";

#[tokio::test(start_paused = true)]
async fn a_pack_that_extends_itself_is_refused_and_nothing_stays_in_flight() {
    let pack = named("@acme/memory-self", "@acme/memory-self");
    let fake = Fake::serving(&[&pack]);
    let loader: Arc<Loader> = Arc::default();
    let start = Instant::now();
    let refused = failure(
        loader
            .get(
                fake.clone(),
                &pack.pack,
                std::slice::from_ref(&pack.pack),
                start + consumer::LOAD_BOUND,
            )
            .await,
    );
    assert_eq!(refused.code, "profile_chain_invalid");
    assert_eq!(
        refused.reason,
        format!("@acme/memory-self 1.0.0: {LOOP}"),
        "the reason says why"
    );
    assert!(refused.remembered, "a fault of the pack is remembered");
    assert!(
        start.elapsed() < consumer::LOAD_BOUND,
        "refused, not timed out"
    );
    assert_eq!(counts(&loader), (0, 1));
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(counts(&loader).0, 0, "nothing in flight an hour later");
}

#[tokio::test(start_paused = true)]
async fn two_packs_extending_each_other_in_one_request_are_refused() {
    let a = named("@acme/memory-a", "@acme/memory-b");
    let b = named("@acme/memory-b", "@acme/memory-a");
    let fake = Fake::serving(&[&a, &b]);
    for method in consumer::OPS {
        let loader: Arc<Loader> = Arc::default();
        let start = Instant::now();
        let params = if method == consumer::CHECK {
            json!({"plan_id": "p", "packages": [package(&a.pack, true), package(&b.pack, false)]})
        } else {
            json!({"generation_id": "g", "packages": [package(&a.pack, true), package(&b.pack, false)]})
        };
        let answer = consumer::answer(&loader, fake.clone(), method, params)
            .await
            .unwrap();
        assert!(
            start.elapsed() < consumer::LOAD_BOUND,
            "{method}: refused, not timed out"
        );
        assert!(
            answer["ok"] == false || answer["ready"] == false,
            "{method}: {answer}"
        );
        let reasons: Vec<&str> = answer["refusals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|refusal| refusal["reason"].as_str().unwrap())
            .collect();
        // B, loaded as A's parent, finds that A waits for it: B is refused,
        // and A with it, as the pack built on B.
        assert_eq!(
            reasons,
            [
                format!(
                    "@acme/memory-a 1.0.0: its parent @acme/memory-b could not be loaded: @acme/memory-b 1.0.0: {LOOP}"
                ),
                format!("@acme/memory-b 1.0.0: {LOOP}"),
            ],
            "{method}"
        );
        assert_eq!(
            counts(&loader),
            (0, 1),
            "{method}: only B's fault is remembered"
        );
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert_eq!(
            counts(&loader).0,
            0,
            "{method}: nothing in flight an hour later"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn two_packs_extending_each_other_from_two_requests_at_once_are_refused_in_either_order() {
    let a = named("@acme/memory-a", "@acme/memory-b");
    let b = named("@acme/memory-b", "@acme/memory-a");
    let closure = vec![a.pack.clone(), b.pack.clone()];
    // Whichever load reads its ck.json first reaches its parent first and
    // records its wait; the other then closes the loop and is refused.
    for (first, second) in [(&a, &b), (&b, &a)] {
        let source = Arc::new(Delayed {
            inner: Fake::serving(&[&a, &b]),
            delays: HashMap::from([(second.pack.archive_sha256.clone(), Duration::from_secs(1))]),
        });
        let loader: Arc<Loader> = Arc::default();
        let start = Instant::now();
        let callers: Vec<_> = [&a, &b]
            .into_iter()
            .map(|pack| {
                let (loader, source, closure) = (loader.clone(), source.clone(), closure.clone());
                let pack = pack.pack.clone();
                tokio::spawn(async move {
                    let deadline = Instant::now() + consumer::LOAD_BOUND;
                    loader.get(source, &pack, &closure, deadline).await
                })
            })
            .collect();
        let mut outcomes = Vec::new();
        for caller in callers {
            outcomes.push(failure(caller.await.unwrap()));
        }
        assert!(
            start.elapsed() < consumer::LOAD_BOUND,
            "refused, not timed out"
        );
        let (first_name, second_name) = (&first.id().name, &second.id().name);
        let looped = format!("{second_name} 1.0.0: {LOOP}");
        let mut reasons: Vec<String> = outcomes.iter().map(|f| f.reason.clone()).collect();
        reasons.sort();
        let mut expected = vec![
            format!("{first_name} 1.0.0: its parent {second_name} could not be loaded: {looped}"),
            looped.clone(),
        ];
        expected.sort();
        assert_eq!(reasons, expected, "{first_name} registered its wait first");
        assert!(outcomes.iter().all(|f| f.code == "profile_chain_invalid"));
        assert_eq!(
            counts(&loader),
            (0, 1),
            "only the second pack's fault is remembered"
        );
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert_eq!(counts(&loader).0, 0, "nothing in flight an hour later");
    }
}

/// splitmix64: a fixed sequence of numbers, so each run checks the same
/// graphs.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, end: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % end
    }
}

#[tokio::test(start_paused = true)]
async fn whatever_packs_extend_whichever_nothing_stays_in_flight_once_every_caller_left() {
    let mut numbers = Numbers(1207);
    for case in 0..48 {
        // Up to four packs, each built on the base pack or on any of them,
        // itself included.
        let count = 1 + numbers.below(4) as usize;
        let names: Vec<String> = (0..count).map(|i| format!("@acme/memory-p{i}")).collect();
        let packs: Vec<Built> = names
            .iter()
            .map(|name| {
                let parent = numbers.below(count as u64 + 1) as usize;
                named(name, names.get(parent).map_or(BASE, String::as_str))
            })
            .collect();
        let delays: HashMap<String, Duration> = packs
            .iter()
            .map(|pack| {
                let delay = Duration::from_millis(250 * numbers.below(8));
                (pack.pack.archive_sha256.clone(), delay)
            })
            .collect();
        let source = Arc::new(Delayed {
            inner: Fake::serving(&packs.iter().collect::<Vec<_>>()),
            delays,
        });
        let closure: Vec<PackRef> = packs.iter().map(|pack| pack.pack.clone()).collect();
        let loader: Arc<Loader> = Arc::default();
        // Up to four callers at once, each for any of the packs, arriving
        // in any order within the first two seconds.
        let callers: Vec<_> = (0..1 + numbers.below(4))
            .map(|_| {
                let pack = closure[numbers.below(count as u64) as usize].clone();
                let arrives = Duration::from_millis(500 * numbers.below(5));
                let (loader, source, closure) = (loader.clone(), source.clone(), closure.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(arrives).await;
                    let deadline = Instant::now() + consumer::LOAD_BOUND;
                    loader.get(source, &pack, &closure, deadline).await
                })
            })
            .collect();
        for caller in callers {
            if let Err(failure) = caller.await.unwrap() {
                assert_ne!(
                    failure.code, "loading",
                    "case {case}: a loop was waited out"
                );
            }
        }
        // A load whose last caller left ends once the read it is in returns;
        // no read here takes longer than two seconds.
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            counts(&loader).0,
            0,
            "case {case}: nothing in flight once every caller left"
        );
    }
}
